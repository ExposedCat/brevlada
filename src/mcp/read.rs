use super::{Server, message_full, message_summary, parse_timestamp};
use crate::{
    backend::{attachments, storage::mcp::MessageFilter},
    models::attachment,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::DateTime;
use gtk::glib;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf};

const MAX_INLINE_ATTACHMENT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
pub(crate) struct ListFoldersArgs {
    pub account: Option<String>,
    #[serde(default = "default_true")]
    pub sync: bool,
    #[serde(default)]
    pub include_counts: bool,
}

#[derive(Deserialize)]
pub(crate) struct SyncFolderArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    #[serde(default = "default_sync_limit")]
    pub max_new_headers: usize,
}

#[derive(Deserialize)]
pub(crate) struct ListMessagesArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub unread_only: bool,
    #[serde(default)]
    pub flagged_only: bool,
    #[serde(default)]
    pub has_attachments: bool,
    pub from: Option<String>,
    pub since: Option<String>,
    pub before: Option<String>,
    #[serde(default = "default_true")]
    pub sync: bool,
}

#[derive(Deserialize)]
pub(crate) struct SearchMessagesArgs {
    pub account: Option<String>,
    pub folder: Option<String>,
    pub query: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    #[serde(default)]
    pub unread_only: bool,
    #[serde(default)]
    pub flagged_only: bool,
    #[serde(default)]
    pub has_attachments: bool,
    pub since: Option<String>,
    pub before: Option<String>,
    #[serde(default = "default_cache")]
    pub source: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Deserialize)]
pub(crate) struct ReadMessageArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uid: u32,
    #[serde(default)]
    pub mark_read: bool,
    #[serde(default)]
    pub include_html: bool,
}

#[derive(Deserialize)]
pub(crate) struct ReadThreadArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uid: u32,
    #[serde(default = "default_true")]
    pub load_bodies: bool,
    #[serde(default)]
    pub include_html: bool,
    #[serde(default = "default_thread_limit")]
    pub limit: usize,
}

#[derive(Deserialize)]
pub(crate) struct GetAttachmentArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uid: u32,
    pub index: usize,
    pub save_path: Option<String>,
    pub return_content: Option<bool>,
}

fn default_true() -> bool {
    true
}

fn default_inbox() -> String {
    "INBOX".into()
}

fn default_cache() -> String {
    "cache".into()
}

fn default_limit() -> usize {
    30
}

fn default_sync_limit() -> usize {
    100
}

fn default_thread_limit() -> usize {
    20
}

pub(crate) fn list_accounts(server: &mut Server) -> Result<Value> {
    let accounts = server.accounts(true)?;
    let settings = server.settings().unwrap_or_default();
    let items: Vec<Value> = accounts
        .iter()
        .map(|account| {
            let unread_folders: Vec<String> = server
                .storage
                .unread(&account.email)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(folder, unread)| unread.then_some(folder))
                .collect();
            json!({
                "email": account.email,
                "name": account.name,
                "imap_host": account.host,
                "imap_port": account.port,
                "oauth2": account.oauth2,
                "can_send": account.smtp.is_some(),
                "archive_folder": settings
                    .accounts
                    .get(&account.email)
                    .and_then(|s| s.archive_folder.as_deref()),
                "unread_folders": unread_folders,
            })
        })
        .collect();
    Ok(json!({
        "count": items.len(),
        "accounts": items
    }))
}

pub(crate) fn list_folders(server: &mut Server, args: ListFoldersArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let stats_map: HashMap<_, _> = server
        .storage
        .folder_stats(&account.email)?
        .into_iter()
        .map(|stat| (stat.folder.clone(), stat))
        .collect();
    let unread_map: HashMap<_, _> = server.storage.unread(&account.email)?.into_iter().collect();
    if args.sync {
        let folders = server
            .connections
            .execute(&account, |mail| mail.folder_details(args.include_counts))?;
        let names: Vec<String> = folders.iter().map(|item| item.name.clone()).collect();
        let _ = server.storage.store_folders(&account.email, &names);
        let items: Vec<Value> = folders
            .into_iter()
            .map(|folder| {
                let stat = stats_map.get(&folder.name);
                let has_unread = folder
                    .unread
                    .map(|count| count > 0)
                    .or_else(|| unread_map.get(&folder.name).copied())
                    .unwrap_or(false);
                json!({
                    "name": folder.name,
                    "role": folder.role,
                    "has_unread": has_unread,
                    "server_total": folder.total,
                    "server_unread": folder.unread,
                    "cached_count": stat.map(|s| s.cached_count).unwrap_or(0),
                    "cached_unread": stat.map(|s| s.unread_count).unwrap_or(0),
                })
            })
            .collect();
        return Ok(json!({
            "account": account.email,
            "source": "imap",
            "count": items.len(),
            "folders": items,
        }));
    }
    let mut folders: Vec<String> = stats_map.keys().cloned().collect();
    folders.sort();
    let items: Vec<Value> = folders
        .into_iter()
        .map(|name| {
            let stat = &stats_map[&name];
            let has_unread = unread_map
                .get(&name)
                .copied()
                .unwrap_or(stat.unread_count > 0);
            json!({
                "name": name,
                "role": Value::Null,
                "has_unread": has_unread,
                "cached_count": stat.cached_count,
                "cached_unread": stat.unread_count,
            })
        })
        .collect();
    Ok(json!({
        "account": account.email,
        "source": "cache",
        "count": items.len(),
        "folders": items,
    }))
}

pub(crate) fn sync_folder(server: &mut Server, args: SyncFolderArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let summary = server.sync_folder_internal(&account, &args.folder, args.max_new_headers)?;
    Ok(json!({
        "account": account.email,
        "folder": args.folder,
        "uid_validity": summary.validity,
        "mode": summary.mode,
        "fetched_headers": summary.fetched_headers,
        "remaining_headers": summary.remaining_headers,
        "has_unread": summary.unread,
    }))
}

pub(crate) fn list_messages(server: &mut Server, args: ListMessagesArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let limit = args.limit.clamp(1, 200);
    let mut sync_warning = None;
    if args.sync
        && let Err(error) = server.sync_folder_internal(
            &account,
            &args.folder,
            (args.offset + limit).clamp(100, 500),
        )
    {
        sync_warning = Some(format!("{error:#}"));
    }
    let since = args
        .since
        .as_deref()
        .map(|value| parse_timestamp(value, false))
        .transpose()?;
    let before = args
        .before
        .as_deref()
        .map(|value| parse_timestamp(value, true))
        .transpose()?;
    let filter = MessageFilter {
        folder: Some(args.folder.clone()),
        from: args.from,
        unread_only: args.unread_only,
        flagged_only: args.flagged_only,
        has_attachments: args.has_attachments,
        since,
        before,
        limit,
        offset: args.offset,
        ..Default::default()
    };
    let (items, total) =
        server
            .storage
            .list_messages_page(&account.email, &args.folder, &filter)?;
    let messages: Vec<Value> = items
        .iter()
        .map(|item| message_summary(&item.account, &item.folder, &item.message, &item.preview))
        .collect();
    let mut response = json!({
        "account": account.email,
        "folder": args.folder,
        "total": total,
        "offset": args.offset,
        "returned": messages.len(),
        "has_more": args.offset + messages.len() < total,
        "messages": messages,
    });
    if let Some(warning) = sync_warning {
        response["sync_warning"] = Value::String(warning);
    }
    Ok(response)
}

pub(crate) fn search_messages(server: &mut Server, args: SearchMessagesArgs) -> Result<Value> {
    let limit = args.limit.clamp(1, 200);
    let since = args
        .since
        .as_deref()
        .map(|value| parse_timestamp(value, false))
        .transpose()?;
    let before = args
        .before
        .as_deref()
        .map(|value| parse_timestamp(value, true))
        .transpose()?;
    match args.source.as_str() {
        "cache" => {
            let accounts: Vec<String> = match args.account.as_deref() {
                Some(_) => vec![server.resolve_account(args.account.as_deref())?.email],
                None => server
                    .accounts(false)?
                    .into_iter()
                    .map(|account| account.email)
                    .collect(),
            };
            let filter = MessageFilter {
                folder: args.folder.clone(),
                query: args.query,
                from: args.from,
                to: args.to,
                subject: args.subject,
                unread_only: args.unread_only,
                flagged_only: args.flagged_only,
                has_attachments: args.has_attachments,
                since,
                before,
                limit,
                offset: args.offset,
            };
            let items = server.storage.search_messages_cached(&accounts, &filter)?;
            let messages: Vec<Value> = items
                .iter()
                .map(|item| {
                    message_summary(&item.account, &item.folder, &item.message, &item.preview)
                })
                .collect();
            Ok(json!({
                "source": "cache",
                "accounts": accounts,
                "folder": args.folder,
                "offset": args.offset,
                "returned": messages.len(),
                "messages": messages,
            }))
        }
        "imap" => {
            let account = server.resolve_account(args.account.as_deref())?;
            let folder = args.folder.unwrap_or_else(default_inbox);
            let imap_query = build_imap_search_query(
                args.query.as_deref(),
                args.from.as_deref(),
                args.to.as_deref(),
                args.subject.as_deref(),
                args.unread_only,
                args.flagged_only,
                since,
                before,
            )?;
            let (validity, all_uids) = server
                .connections
                .execute(&account, |mail| mail.search_uids(&folder, &imap_query))?;
            let total = all_uids.len();
            let page_uids: Vec<u32> = all_uids.into_iter().skip(args.offset).take(limit).collect();
            let mut messages = Vec::with_capacity(page_uids.len());
            if !page_uids.is_empty() {
                let mut by_uid = HashMap::new();
                let mut missing = Vec::new();
                for &uid in &page_uids {
                    if let Some(cached) = server.storage.message(&account.email, &folder, uid)?
                        && cached.uid_validity == Some(validity)
                    {
                        by_uid.insert(uid, cached);
                    } else {
                        missing.push(uid);
                    }
                }
                if !missing.is_empty() {
                    let fetched = server.connections.execute(&account, |mail| {
                        mail.header_batch(&folder, validity, &missing)
                    })?;
                    for message in fetched {
                        by_uid.insert(message.uid, message);
                    }
                }
                for uid in page_uids {
                    if let Some(message) = by_uid.remove(&uid) {
                        let preview = crate::components::preview::short_text(&message.body_text);
                        messages.push(message_summary(&account.email, &folder, &message, &preview));
                    }
                }
            }
            Ok(json!({
                "source": "imap",
                "account": account.email,
                "folder": folder,
                "imap_query": imap_query,
                "total": total,
                "offset": args.offset,
                "returned": messages.len(),
                "has_more": args.offset + messages.len() < total,
                "messages": messages,
            }))
        }
        other => bail!("Invalid search source '{other}'; expected 'cache' or 'imap'"),
    }
}

pub(crate) fn read_message(server: &mut Server, args: ReadMessageArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let mut message = server.load_message(&account, &args.folder, args.uid, true)?;
    if args.mark_read && !message.is_read {
        let validity = message
            .uid_validity
            .or(server.storage.validity(&account.email, &args.folder)?);
        server.connections.execute(&account, |mail| {
            mail.mark_read(&args.folder, args.uid, validity)
        })?;
        let _ = server
            .storage
            .mark_read_cached(&account.email, &args.folder, validity, args.uid);
        message.is_read = true;
    }
    message.prepare_display();
    Ok(message_full(
        &account.email,
        &args.folder,
        &message,
        args.include_html,
    ))
}

pub(crate) fn read_thread(server: &mut Server, args: ReadThreadArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let limit = args.limit.clamp(1, 50);
    let anchor = server.load_message(&account, &args.folder, args.uid, args.load_bodies)?;
    let related = server.storage.related_messages(
        &account.email,
        &args.folder,
        std::slice::from_ref(&anchor),
        false,
    )?;
    let mut thread: Vec<(String, crate::models::Message)> = Vec::with_capacity(related.len() + 1);
    thread.push((args.folder.clone(), anchor));
    for item in related {
        thread.push((item.folder, item.message));
    }
    thread.sort_by_key(|(_, message)| (message.timestamp, message.uid));
    let total = thread.len();
    if thread.len() > limit {
        thread = thread.split_off(thread.len() - limit);
    }
    let mut items = Vec::with_capacity(thread.len());
    for (folder, mut message) in thread {
        if args.load_bodies
            && !message.body_loaded
            && !folder.is_empty()
            && message.uid != 0
            && let Ok(loaded) = server.load_message(&account, &folder, message.uid, true)
        {
            message = loaded;
        }
        message.prepare_display();
        items.push(message_full(
            &account.email,
            &folder,
            &message,
            args.include_html,
        ));
    }
    Ok(json!({
        "account": account.email,
        "total": total,
        "returned": items.len(),
        "messages": items,
    }))
}

pub(crate) fn get_attachment(server: &mut Server, args: GetAttachmentArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let message = server.load_message(&account, &args.folder, args.uid, true)?;
    let name = message
        .attachments
        .get(args.index)
        .context("Attachment index out of range")?
        .clone();
    let mime = message
        .attachment_details
        .get(args.index)
        .map(|details| details.mime.clone())
        .unwrap_or_else(|| super::guess_mime(&name).to_owned());
    let bytes = attachments::download(&account, &args.folder, &message, args.index)?;
    let return_content = args.return_content.unwrap_or(args.save_path.is_none());
    let saved_to = if let Some(path) = args.save_path {
        let target = PathBuf::from(&path);
        if let Some(parent) = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, &bytes)?;
        Some(target.to_string_lossy().into_owned())
    } else if !return_content {
        let dir = glib::user_special_dir(glib::UserDirectory::Downloads)
            .unwrap_or_else(std::env::temp_dir)
            .join("Brevlada");
        std::fs::create_dir_all(&dir)?;
        let target = dir.join(attachment::safe_name(&name));
        std::fs::write(&target, &bytes)?;
        Some(target.to_string_lossy().into_owned())
    } else {
        None
    };
    let mut result = json!({
        "account": account.email,
        "folder": args.folder,
        "uid": args.uid,
        "index": args.index,
        "name": name,
        "mime": mime,
        "size": bytes.len(),
    });
    let map = result.as_object_mut().unwrap();
    if let Some(path) = saved_to {
        map.insert("saved_to".into(), Value::String(path));
    }
    if return_content {
        ensure!(
            bytes.len() <= MAX_INLINE_ATTACHMENT_BYTES,
            "Attachment is {} bytes (exceeds {} byte inline limit); pass 'save_path' to write it to disk",
            bytes.len(),
            MAX_INLINE_ATTACHMENT_BYTES
        );
        if is_text_mime(&mime)
            && let Ok(text) = String::from_utf8(bytes.clone())
        {
            map.insert("encoding".into(), Value::String("utf-8".into()));
            map.insert("content".into(), Value::String(text));
        } else {
            map.insert("encoding".into(), Value::String("base64".into()));
            map.insert("content".into(), Value::String(STANDARD.encode(&bytes)));
        }
    }
    Ok(result)
}

fn is_text_mime(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-yaml"
                | "image/svg+xml"
        )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_imap_search_query(
    query: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    subject: Option<&str>,
    unread_only: bool,
    flagged_only: bool,
    since: Option<i64>,
    before: Option<i64>,
) -> Result<String> {
    let mut terms = Vec::new();
    let quote = |value: &str| -> Result<String> {
        ensure!(
            !value.chars().any(char::is_control),
            "Search filter contains invalid control characters"
        );
        Ok(format!(
            "\"{}\"",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        ))
    };
    if let Some(value) = query.map(str::trim).filter(|v| !v.is_empty()) {
        terms.push(format!("TEXT {}", quote(value)?));
    }
    if let Some(value) = from.map(str::trim).filter(|v| !v.is_empty()) {
        terms.push(format!("FROM {}", quote(value)?));
    }
    if let Some(value) = to.map(str::trim).filter(|v| !v.is_empty()) {
        terms.push(format!("TO {}", quote(value)?));
    }
    if let Some(value) = subject.map(str::trim).filter(|v| !v.is_empty()) {
        terms.push(format!("SUBJECT {}", quote(value)?));
    }
    if unread_only {
        terms.push("UNSEEN".into());
    }
    if flagged_only {
        terms.push("FLAGGED".into());
    }
    if let Some(ts) = since {
        let dt = DateTime::from_timestamp(ts, 0).context("Invalid 'since' timestamp")?;
        terms.push(format!("SINCE {}", dt.format("%d-%b-%Y")));
    }
    if let Some(ts) = before {
        let dt = DateTime::from_timestamp(ts.saturating_add(86_400), 0)
            .context("Invalid 'before' timestamp")?;
        terms.push(format!("BEFORE {}", dt.format("%d-%b-%Y")));
    }
    if terms.is_empty() {
        Ok("ALL".into())
    } else {
        Ok(terms.join(" "))
    }
}
