use super::Server;
use crate::{
    backend::{sender_actions, unsubscribe},
    models::sender_action::SenderAction,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub(crate) struct TargetArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uids: Option<Vec<u32>>,
    pub sender: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct DeleteArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uids: Option<Vec<u32>>,
    pub sender: Option<String>,
    #[serde(default)]
    pub permanent: bool,
}

#[derive(Deserialize)]
pub(crate) struct MoveArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub destination: String,
    pub uids: Option<Vec<u32>>,
    pub sender: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct CopyArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub destination: String,
    pub uids: Vec<u32>,
}

#[derive(Deserialize)]
pub(crate) struct MarkArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub action: String,
    pub uids: Option<Vec<u32>>,
    pub sender: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ManageFolderArgs {
    pub account: Option<String>,
    pub action: String,
    pub folder: String,
    pub new_name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct UnsubscribeArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uid: u32,
}

fn default_inbox() -> String {
    "INBOX".into()
}

pub(crate) fn archive_messages(server: &mut Server, args: TargetArgs) -> Result<Value> {
    apply_sender_action(
        server,
        args.account.as_deref(),
        &args.folder,
        args.uids,
        args.sender,
        SenderAction::Archive,
        "archive",
    )
}

pub(crate) fn delete_messages(server: &mut Server, args: DeleteArgs) -> Result<Value> {
    if !args.permanent {
        return apply_sender_action(
            server,
            args.account.as_deref(),
            &args.folder,
            args.uids,
            args.sender,
            SenderAction::Delete,
            "delete",
        );
    }
    let account = server.resolve_account(args.account.as_deref())?;
    let (target, validity) =
        server.resolve_action_target(&account, &args.folder, args.uids, args.sender)?;
    let storage = &mut server.storage;
    let outcome = server.connections.execute(&account, |mail| {
        sender_actions::expunge_headless(mail, &account, &args.folder, &target, storage, validity)
    })?;
    let mut result = json!({
        "account": account.email,
        "folder": args.folder,
        "action": "permanent_delete",
        "affected_count": outcome.affected_uids.len(),
        "affected_uids": outcome.affected_uids,
    });
    if let Some(warning) = outcome.cache_warning {
        result["cache_warning"] = Value::String(warning);
    }
    Ok(result)
}

pub(crate) fn move_messages(server: &mut Server, args: MoveArgs) -> Result<Value> {
    ensure!(
        !args.destination.trim().is_empty(),
        "Destination folder is required"
    );
    apply_sender_action(
        server,
        args.account.as_deref(),
        &args.folder,
        args.uids,
        args.sender,
        SenderAction::MoveTo(args.destination),
        "move",
    )
}

pub(crate) fn copy_messages(server: &mut Server, args: CopyArgs) -> Result<Value> {
    ensure!(!args.uids.is_empty(), "At least one UID is required");
    ensure!(
        !args.destination.trim().is_empty(),
        "Destination folder is required"
    );
    let account = server.resolve_account(args.account.as_deref())?;
    let validity = server.storage.validity(&account.email, &args.folder)?;
    server.connections.execute(&account, |mail| {
        mail.copy_uids(&args.folder, validity, &args.uids, &args.destination)
    })?;
    Ok(json!({
        "account": account.email,
        "folder": args.folder,
        "destination": args.destination,
        "copied_count": args.uids.len(),
        "copied_uids": args.uids,
    }))
}

pub(crate) fn mark_messages(server: &mut Server, args: MarkArgs) -> Result<Value> {
    let action = match args.action.as_str() {
        "read" => SenderAction::MarkRead,
        "unread" => SenderAction::MarkUnread,
        "star" => SenderAction::Star,
        "unstar" => SenderAction::Unstar,
        "spam" => SenderAction::Spam,
        "unspam" => SenderAction::Unspam,
        "restore" => SenderAction::Restore,
        other => bail!(
            "Invalid mark action '{other}'; expected one of: read, unread, star, unstar, spam, unspam, restore"
        ),
    };
    apply_sender_action(
        server,
        args.account.as_deref(),
        &args.folder,
        args.uids,
        args.sender,
        action,
        &args.action,
    )
}

pub(crate) fn manage_folder(server: &mut Server, args: ManageFolderArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    match args.action.as_str() {
        "create" => {
            server
                .connections
                .execute(&account, |mail| mail.create_folder(&args.folder))?;
            let _ = server
                .storage
                .store_folders(&account.email, std::slice::from_ref(&args.folder));
            Ok(json!({
                "account": account.email,
                "action": "create",
                "folder": args.folder,
            }))
        }
        "rename" => {
            let new_name = args
                .new_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .context("'new_name' is required for folder rename")?;
            server
                .connections
                .execute(&account, |mail| mail.rename_folder(&args.folder, new_name))?;
            let _ = server
                .storage
                .rename_folder_cache(&account.email, &args.folder, new_name);
            Ok(json!({
                "account": account.email,
                "action": "rename",
                "folder": args.folder,
                "new_name": new_name,
            }))
        }
        "delete" => {
            server
                .connections
                .execute(&account, |mail| mail.delete_folder(&args.folder))?;
            let _ = server
                .storage
                .remove_folder_cache(&account.email, &args.folder);
            Ok(json!({
                "account": account.email,
                "action": "delete",
                "folder": args.folder,
            }))
        }
        other => bail!("Invalid folder action '{other}'; expected create, rename, or delete"),
    }
}

pub(crate) fn unsubscribe(server: &mut Server, args: UnsubscribeArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let message = server.load_message(&account, &args.folder, args.uid, false)?;
    let outcome = unsubscribe::execute(
        &account,
        &args.folder,
        args.uid,
        &message.message_id,
        &server.storage,
        &mut server.connections,
    )?;
    match outcome {
        unsubscribe::Outcome::Done => Ok(json!({
            "account": account.email,
            "folder": args.folder,
            "uid": args.uid,
            "status": "unsubscribed",
        })),
        unsubscribe::Outcome::Open(url) => Ok(json!({
            "account": account.email,
            "folder": args.folder,
            "uid": args.uid,
            "status": "requires_browser",
            "url": url,
        })),
    }
}

fn apply_sender_action(
    server: &mut Server,
    account_selector: Option<&str>,
    folder: &str,
    uids: Option<Vec<u32>>,
    sender: Option<String>,
    action: SenderAction,
    label: &str,
) -> Result<Value> {
    let account = server.resolve_account(account_selector)?;
    let (target, validity) = server.resolve_action_target(&account, folder, uids, sender)?;
    let settings = server.settings()?;
    let storage = &mut server.storage;
    let outcome = server.connections.execute(&account, |mail| {
        sender_actions::execute_headless(
            mail,
            &account,
            folder,
            &target,
            action.clone(),
            &settings,
            storage,
            validity,
        )
    })?;
    let mut result = json!({
        "account": account.email,
        "folder": folder,
        "action": label,
        "affected_count": outcome.affected_uids.len(),
        "affected_uids": outcome.affected_uids,
    });
    if let Some(destination) = outcome.destination {
        result["destination"] = Value::String(destination);
    }
    if let Some(warning) = outcome.cache_warning {
        result["cache_warning"] = Value::String(warning);
    }
    Ok(result)
}
