mod actions;
mod compose;
pub(crate) mod http;
mod protocol;
mod read;
mod schema;
pub mod service;
mod tools;

pub use service::{Service, Status};

use crate::{
    backend::{accounts, connections::Connections, mail_sync::InventorySync, storage::Storage},
    models::{
        Account, Message, action_target::ActionTarget, search::html_text, senders,
        settings::Settings,
    },
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use gtk::glib;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, BufReader},
    path::{Path, PathBuf},
};

pub fn is_mcp_invocation() -> bool {
    matches!(std::env::args().nth(1).as_deref(), Some("--mcp" | "mcp"))
}

pub fn is_mcp_info_invocation() -> bool {
    matches!(
        std::env::args().nth(1).as_deref(),
        Some("--mcp-info" | "mcp-info")
    )
}

pub fn run_info() -> Result<()> {
    println!("{}", service::read_info_json()?);
    Ok(())
}

pub fn run() -> Result<()> {
    let db_path = glib::user_data_dir().join("brevlada/emails.db");
    let settings_path = glib::user_config_dir().join("brevlada/settings.json");
    let mut server = Server::open(db_path, settings_path)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    protocol::serve(BufReader::new(stdin.lock()), stdout.lock(), |name, args| {
        tools::dispatch(&mut server, name, args)
    })
}

pub(crate) struct Server {
    pub storage: Storage,
    pub connections: Connections,
    pub settings_path: PathBuf,
    accounts: Option<Vec<Account>>,
    discover: Box<dyn Fn() -> Result<Vec<Account>> + Send>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Recipients {
    Single(String),
    Multiple(Vec<String>),
}

impl Recipients {
    pub fn into_header(self) -> String {
        match self {
            Self::Single(value) => value.trim().to_owned(),
            Self::Multiple(values) => values
                .into_iter()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct AttachmentInput {
    pub path: Option<String>,
    pub filename: Option<String>,
    pub content_base64: Option<String>,
    pub mime_type: Option<String>,
}

pub(crate) struct SyncSummary {
    pub validity: u32,
    pub mode: &'static str,
    pub fetched_headers: usize,
    pub remaining_headers: usize,
    pub unread: bool,
}

impl Server {
    pub fn open(db_path: PathBuf, settings_path: PathBuf) -> Result<Self> {
        Ok(Self {
            storage: Storage::open(&db_path)?,
            connections: Connections::default(),
            settings_path,
            accounts: None,
            discover: Box::new(accounts::discover),
        })
    }

    #[cfg(test)]
    pub fn with_accounts(db_path: PathBuf, settings_path: PathBuf, list: Vec<Account>) -> Self {
        let discovered = list.clone();
        Self {
            storage: Storage::open(&db_path).unwrap(),
            connections: Connections::default(),
            settings_path,
            accounts: Some(list),
            discover: Box::new(move || Ok(discovered.clone())),
        }
    }

    pub fn settings(&self) -> Result<Settings> {
        Settings::load(&self.settings_path)
    }

    pub fn accounts(&mut self, refresh: bool) -> Result<Vec<Account>> {
        if refresh || self.accounts.is_none() {
            self.accounts = Some((self.discover)()?);
        }
        Ok(self.accounts.clone().unwrap_or_default())
    }

    pub fn resolve_account(&mut self, selector: Option<&str>) -> Result<Account> {
        let mut list = self.accounts(false)?;
        if let Some(account) = match_account(&list, selector)? {
            return Ok(account);
        }
        list = self.accounts(true)?;
        if let Some(account) = match_account(&list, selector)? {
            return Ok(account);
        }
        if list.is_empty() {
            bail!("No email accounts configured in GNOME Online Accounts");
        }
        let available = list
            .iter()
            .map(|account| account.email.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        match selector {
            Some(value) => bail!("Account '{value}' not found. Available accounts: {available}"),
            None => bail!("Multiple accounts configured; specify 'account' (one of: {available})"),
        }
    }

    pub fn sync_folder_internal(
        &mut self,
        account: &Account,
        folder: &str,
        max_new_headers: usize,
    ) -> Result<SyncSummary> {
        let limit = max_new_headers.clamp(1, 500);
        let revision = self.storage.read_revision()?;
        let previous = self.storage.folder_sync(&account.email, folder)?;
        let outcome = self
            .connections
            .execute(account, |mail| mail.inventory_delta(folder, previous))?;
        let summary = match outcome {
            InventorySync::Unchanged { validity, unread } => SyncSummary {
                validity,
                mode: "unchanged",
                fetched_headers: 0,
                remaining_headers: 0,
                unread,
            },
            InventorySync::Incremental {
                validity,
                changed,
                unread,
                checkpoint,
            } => {
                let missing = self.storage.inventory_incremental(
                    &account.email,
                    folder,
                    validity,
                    &changed,
                    unread,
                    revision,
                )?;
                let fetched =
                    self.fetch_missing_headers(account, folder, validity, &missing, limit)?;
                let complete = missing.len() <= limit;
                if let Some(checkpoint) = checkpoint {
                    self.storage
                        .store_folder_sync(&account.email, folder, checkpoint, complete)?;
                }
                SyncSummary {
                    validity,
                    mode: "incremental",
                    fetched_headers: fetched,
                    remaining_headers: missing.len().saturating_sub(limit),
                    unread,
                }
            }
            InventorySync::Full {
                validity,
                flags,
                checkpoint,
            } => {
                let missing = self.storage.inventory_since(
                    &account.email,
                    folder,
                    validity,
                    &flags,
                    revision,
                )?;
                let fetched =
                    self.fetch_missing_headers(account, folder, validity, &missing, limit)?;
                let complete = missing.len() <= limit;
                if let Some(checkpoint) = checkpoint {
                    self.storage
                        .store_folder_sync(&account.email, folder, checkpoint, complete)?;
                }
                SyncSummary {
                    validity,
                    mode: "full",
                    fetched_headers: fetched,
                    remaining_headers: missing.len().saturating_sub(limit),
                    unread: flags.iter().any(|item| !item.read),
                }
            }
        };
        self.storage
            .store_unread(&account.email, folder, summary.unread)?;
        Ok(summary)
    }

    fn fetch_missing_headers(
        &mut self,
        account: &Account,
        folder: &str,
        validity: u32,
        missing: &[u32],
        limit: usize,
    ) -> Result<usize> {
        let to_fetch: Vec<u32> = missing.iter().take(limit).copied().collect();
        if to_fetch.is_empty() {
            return Ok(0);
        }
        let mut fetched_count = 0usize;
        for chunk in to_fetch.chunks(200) {
            let batch = self.connections.execute(account, |mail| {
                mail.header_batch_with_sizes(folder, validity, chunk)
            })?;
            fetched_count += batch.messages.len();
            self.storage.store_headers_with_sizes(
                &account.email,
                folder,
                validity,
                &batch.messages,
                &batch.sizes,
            )?;
        }
        Ok(fetched_count)
    }

    pub fn load_message(
        &mut self,
        account: &Account,
        folder: &str,
        uid: u32,
        load_body: bool,
    ) -> Result<Message> {
        let mut cached = self.storage.message(&account.email, folder, uid)?;
        if let Some(ref message) = cached
            && (!load_body || message.body_loaded)
        {
            return Ok(message.clone());
        }
        if load_body
            && let Some(ref existing) = cached
            && let Some(copy) = self
                .storage
                .cached_body_copy(&account.email, existing, false)?
        {
            let validity = existing
                .uid_validity
                .or(self.storage.validity(&account.email, folder)?);
            if let Some(stored) =
                self.storage
                    .store_body(&account.email, folder, validity, &copy)?
            {
                return Ok(stored);
            }
            return Ok(copy);
        }
        let validity = cached
            .as_ref()
            .and_then(|message| message.uid_validity)
            .or(self.storage.validity(&account.email, folder)?);
        let size_hint = self.storage.message_size(&account.email, folder, uid)?;
        let fetched = self.connections.execute(account, |mail| {
            mail.body_with_validity_hint(folder, uid, validity, false, size_hint)
        })?;
        if let Some(ref existing) = cached {
            let target_validity = fetched.uid_validity.or(existing.uid_validity).or(validity);
            if let Some(stored) =
                self.storage
                    .store_body(&account.email, folder, target_validity, &fetched)?
            {
                return Ok(stored);
            }
        } else if let Some(target_validity) = fetched.uid_validity {
            let _ = self.storage.store_headers(
                &account.email,
                folder,
                target_validity,
                std::slice::from_ref(&fetched),
            );
            if let Some(stored) =
                self.storage
                    .store_body(&account.email, folder, Some(target_validity), &fetched)?
            {
                cached = Some(stored);
            }
        }
        Ok(cached.unwrap_or(fetched))
    }

    pub fn resolve_action_target(
        &mut self,
        account: &Account,
        folder: &str,
        uids: Option<Vec<u32>>,
        sender: Option<String>,
    ) -> Result<(ActionTarget, Option<u32>)> {
        let sender = sender
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let uids = uids.filter(|list| !list.is_empty());
        ensure!(
            uids.is_some() ^ sender.is_some(),
            "Specify either 'uids' or 'sender' (not both)"
        );
        if let Some(sender) = sender {
            let normalized = senders::address(&sender);
            ensure!(!normalized.is_empty(), "Invalid sender email address");
            return Ok((ActionTarget::Sender(normalized), None));
        }
        let uids = uids.unwrap();
        let mut validity = self.storage.validity(&account.email, folder)?;
        let mut pairs = Vec::with_capacity(uids.len());
        let mut missing = Vec::new();
        for uid in &uids {
            if let Some(message) = self.storage.message(&account.email, folder, *uid)? {
                validity = validity.or(message.uid_validity);
                pairs.push((*uid, message.message_id));
            } else {
                missing.push(*uid);
            }
        }
        if !missing.is_empty() {
            let fetched_validity = match validity {
                Some(validity) => validity,
                None => self.sync_folder_internal(account, folder, 1)?.validity,
            };
            validity = Some(fetched_validity);
            for chunk in missing.chunks(200) {
                let headers = self.connections.execute(account, |mail| {
                    mail.header_batch(folder, fetched_validity, chunk)
                })?;
                for header in headers {
                    pairs.push((header.uid, header.message_id));
                }
            }
        }
        ensure!(
            !pairs.is_empty(),
            "None of the specified UIDs were found in '{folder}'"
        );
        Ok((ActionTarget::Messages(pairs), validity))
    }

    pub fn resolve_drafts_folder(
        &mut self,
        account: &Account,
        explicit: Option<&str>,
    ) -> Result<String> {
        if let Some(folder) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
            return Ok(folder.to_owned());
        }
        self.connections
            .execute(account, |mail| mail.sync_folders())?
            .drafts
            .context("This account has no Drafts folder")
    }
}

fn match_account(list: &[Account], selector: Option<&str>) -> Result<Option<Account>> {
    match selector.map(str::trim).filter(|value| !value.is_empty()) {
        None => {
            if list.len() == 1 {
                Ok(Some(list[0].clone()))
            } else {
                Ok(None)
            }
        }
        Some(value) => {
            if let Some(exact) = list
                .iter()
                .find(|account| account.email.eq_ignore_ascii_case(value))
            {
                return Ok(Some(exact.clone()));
            }
            let by_name: Vec<_> = list
                .iter()
                .filter(|account| account.name.eq_ignore_ascii_case(value))
                .collect();
            if by_name.len() == 1 {
                return Ok(Some(by_name[0].clone()));
            }
            Ok(None)
        }
    }
}

pub(crate) fn parse_timestamp(value: &str, end_of_day: bool) -> Result<i64> {
    let trimmed = value.trim();
    if let Ok(epoch) = trimmed.parse::<i64>() {
        return Ok(epoch);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.timestamp());
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Ok(Utc.from_utc_datetime(&dt).timestamp());
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let time = if end_of_day {
            date.and_hms_opt(23, 59, 59)
        } else {
            date.and_hms_opt(0, 0, 0)
        }
        .context("Invalid calendar date")?;
        return Ok(Utc.from_utc_datetime(&time).timestamp());
    }
    bail!(
        "Invalid date/timestamp '{value}'; expected ISO-8601 (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ) or Unix timestamp"
    )
}

pub(crate) fn encode_attachments(items: &[AttachmentInput]) -> Result<(Vec<String>, Vec<String>)> {
    let mut encoded = Vec::with_capacity(items.len());
    let mut names = Vec::with_capacity(items.len());
    for item in items {
        let (name, bytes) = match (&item.path, &item.content_base64) {
            (Some(path), None) => {
                let file_path = Path::new(path);
                let bytes = std::fs::read(file_path)
                    .with_context(|| format!("Could not read attachment file '{path}'"))?;
                let name = item
                    .filename
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        file_path
                            .file_name()
                            .map(|value| value.to_string_lossy().into_owned())
                    })
                    .unwrap_or_else(|| "attachment".into());
                (name, bytes)
            }
            (None, Some(b64)) => {
                let name = item
                    .filename
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .context("Attachment with 'content_base64' requires 'filename'")?
                    .to_owned();
                let clean: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
                let bytes = STANDARD
                    .decode(clean)
                    .context("Invalid base64 attachment content")?;
                (name, bytes)
            }
            (Some(_), Some(_)) => {
                bail!("Specify either 'path' or 'content_base64' per attachment, not both")
            }
            (None, None) => bail!("Each attachment requires either 'path' or 'content_base64'"),
        };
        let mime = item
            .mime_type
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| guess_mime(&name));
        encoded.push(crate::backend::attachments::encode(&name, mime, &bytes)?);
        names.push(name);
    }
    crate::backend::attachments::validate(&encoded)?;
    Ok((encoded, names))
}

pub(crate) fn guess_mime(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("txt" | "log" | "md") => "text/plain",
        Some("html" | "htm") => "text/html",
        Some("csv") => "text/csv",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("zip") => "application/zip",
        Some("gz" | "tgz") => "application/gzip",
        Some("ics") => "text/calendar",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

pub(crate) fn message_summary(
    account: &str,
    folder: &str,
    message: &Message,
    preview: &str,
) -> Value {
    json!({
        "account": account,
        "folder": folder,
        "uid": message.uid,
        "uid_validity": message.uid_validity,
        "message_id": message.message_id,
        "subject": message.subject,
        "from": message.sender,
        "to": message.recipients,
        "cc": message.cc,
        "date": message.date,
        "timestamp": message.timestamp,
        "is_read": message.is_read,
        "is_flagged": message.is_flagged,
        "is_draft": message.is_draft,
        "is_spam": message.is_spam,
        "has_attachments": !message.attachments.is_empty(),
        "attachments": message.attachments,
        "preview": preview,
    })
}

pub(crate) fn message_full(
    account: &str,
    folder: &str,
    message: &Message,
    include_html: bool,
) -> Value {
    let body_text = if !message.body_text.trim().is_empty() {
        message.body_text.clone()
    } else if !message.body_html.is_empty() {
        html_text(&message.body_html)
    } else {
        String::new()
    };
    let attachments: Vec<Value> = message
        .attachments
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let details = message.attachment_details.get(index);
            json!({
                "index": index,
                "name": name,
                "mime": details.map(|d| d.mime.as_str()).unwrap_or("application/octet-stream"),
                "size": details.map(|d| d.size),
            })
        })
        .collect();
    let mut obj = json!({
        "account": account,
        "folder": folder,
        "uid": message.uid,
        "uid_validity": message.uid_validity,
        "message_id": message.message_id,
        "subject": message.subject,
        "from": message.sender,
        "reply_to": message.reply_to,
        "to": message.recipients,
        "cc": message.cc,
        "in_reply_to": message.in_reply_to,
        "references": message.references,
        "date": message.date,
        "timestamp": message.timestamp,
        "is_read": message.is_read,
        "is_flagged": message.is_flagged,
        "is_draft": message.is_draft,
        "is_spam": message.is_spam,
        "body_loaded": message.body_loaded,
        "body_text": body_text,
        "has_html": !message.body_html.is_empty(),
        "attachments": attachments,
    });
    let map = obj.as_object_mut().unwrap();
    if include_html {
        map.insert("body_html".into(), Value::String(message.body_html.clone()));
    }
    if let Some(ref unsubscribe) = message.unsubscribe {
        map.insert(
            "unsubscribe".into(),
            json!({
                "url": unsubscribe.url,
                "one_click": unsubscribe.one_click
            }),
        );
    }
    if !message.calendar_events.is_empty() {
        map.insert(
            "calendar_events".into(),
            serde_json::to_value(&message.calendar_events).unwrap_or(Value::Null),
        );
    }
    if !message.tickets.is_empty() {
        map.insert(
            "tickets".into(),
            serde_json::to_value(&message.tickets).unwrap_or(Value::Null),
        );
    }
    if !message.parcels.is_empty() {
        map.insert(
            "parcels".into(),
            serde_json::to_value(&message.parcels).unwrap_or(Value::Null),
        );
    }
    if !message.receipts.is_empty() {
        map.insert(
            "receipts".into(),
            serde_json::to_value(&message.receipts).unwrap_or(Value::Null),
        );
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn account(email: &str, name: &str) -> Account {
        Account {
            path: format!("/org/gnome/OnlineAccounts/Accounts/{email}"),
            email: email.into(),
            name: name.into(),
            host: "imap.example.com".into(),
            username: email.into(),
            port: 993,
            ssl: true,
            tls: false,
            oauth2: false,
            smtp: None,
        }
    }

    fn call_tool(server: &mut Server, name: &str, args: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        });
        let line = format!("{req}\n");
        let mut out = Vec::new();
        protocol::serve(Cursor::new(line.as_bytes()), &mut out, |tool, arguments| {
            tools::dispatch(server, tool, arguments)
        })
        .unwrap();
        let response: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(response["result"]["isError"], false, "{response}");
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn end_to_end_stdio_reads_accounts_folders_messages_search_and_threads() {
        let temp_dir =
            std::env::temp_dir().join(format!("brevlada-mcp-test-{}", glib::uuid_string_random()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db = temp_dir.join("emails.db");
        let settings = temp_dir.join("settings.json");
        let mut server =
            Server::with_accounts(db, settings, vec![account("alice@example.com", "Alice")]);
        server
            .storage
            .store(
                "alice@example.com",
                "INBOX",
                &Message {
                    uid: 10,
                    uid_validity: Some(5),
                    message_id: "root@example.com".into(),
                    subject: "Contract Review".into(),
                    sender: "Bob <bob@partner.com>".into(),
                    recipients: "alice@example.com".into(),
                    cc: "legal@partner.com".into(),
                    date: "Wed, 16 Dec 2026 10:00:00 +0000".into(),
                    timestamp: 1_797_415_200,
                    is_read: false,
                    body_loaded: true,
                    body_html: "<p>Please review the <b>attached</b> contract.</p>".into(),
                    attachments: vec!["contract.pdf".into()],
                    ..Default::default()
                },
            )
            .unwrap();
        server
            .storage
            .store(
                "alice@example.com",
                "Sent",
                &Message {
                    uid: 20,
                    uid_validity: Some(9),
                    message_id: "reply@example.com".into(),
                    in_reply_to: Some("root@example.com".into()),
                    references: vec!["root@example.com".into()],
                    subject: "Re: Contract Review".into(),
                    sender: "Alice <alice@example.com>".into(),
                    recipients: "bob@partner.com".into(),
                    date: "Wed, 16 Dec 2026 11:00:00 +0000".into(),
                    timestamp: 1_797_418_800,
                    is_read: true,
                    body_loaded: true,
                    body_text: "Looks good to me!".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        let accounts = call_tool(&mut server, "list_accounts", json!({}));
        assert_eq!(accounts["count"], 1);
        assert_eq!(accounts["accounts"][0]["email"], "alice@example.com");

        let folders = call_tool(&mut server, "list_folders", json!({ "sync": false }));
        assert_eq!(folders["count"], 2);
        assert_eq!(folders["folders"][0]["name"], "INBOX");
        assert_eq!(folders["folders"][0]["cached_unread"], 1);

        let listed = call_tool(
            &mut server,
            "list_messages",
            json!({ "folder": "INBOX", "sync": false, "unread_only": true }),
        );
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["messages"][0]["uid"], 10);

        let searched = call_tool(
            &mut server,
            "search_messages",
            json!({ "query": "attached contract", "has_attachments": true }),
        );
        assert_eq!(searched["returned"], 1);
        assert_eq!(searched["messages"][0]["uid"], 10);

        let msg = call_tool(&mut server, "read_message", json!({ "uid": 10 }));
        assert_eq!(msg["subject"], "Contract Review");
        assert!(msg["body_text"].as_str().unwrap().contains("attached"));
        assert!(msg.get("body_html").is_none());
        assert_eq!(msg["has_html"], true);
        assert_eq!(msg["attachments"][0]["name"], "contract.pdf");

        let msg_html = call_tool(
            &mut server,
            "read_message",
            json!({ "uid": 10, "include_html": true }),
        );
        assert!(
            msg_html["body_html"]
                .as_str()
                .unwrap()
                .contains("<b>attached</b>")
        );

        let thread = call_tool(
            &mut server,
            "read_thread",
            json!({ "folder": "INBOX", "uid": 10, "load_bodies": false }),
        );
        assert_eq!(thread["returned"], 2);
        assert_eq!(thread["messages"][0]["message_id"], "root@example.com");
        assert_eq!(thread["messages"][1]["message_id"], "reply@example.com");

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn parses_timestamps_recipients_attachments_and_imap_search_queries() {
        assert_eq!(parse_timestamp("1700000000", false).unwrap(), 1_700_000_000);
        assert!(
            parse_timestamp("2026-12-17", false).unwrap()
                < parse_timestamp("2026-12-17", true).unwrap()
        );
        assert!(parse_timestamp("2026-12-17T12:30:00Z", false).is_ok());
        assert!(parse_timestamp("not-a-date", false).is_err());

        let single: Recipients = serde_json::from_value(json!("a@b.com, c@d.com")).unwrap();
        assert_eq!(single.into_header(), "a@b.com, c@d.com");
        let multi: Recipients = serde_json::from_value(json!(["a@b.com", " c@d.com "])).unwrap();
        assert_eq!(multi.into_header(), "a@b.com, c@d.com");

        let (encoded, names) = encode_attachments(&[AttachmentInput {
            path: None,
            filename: Some("note.txt".into()),
            content_base64: Some(STANDARD.encode(b"hello world")),
            mime_type: None,
        }])
        .unwrap();
        assert_eq!(names, vec!["note.txt"]);
        assert!(encoded[0].contains("Content-Type: text/plain"));

        let query = read::build_imap_search_query(
            Some("invoice \"42\""),
            Some("billing@vendor.com"),
            None,
            Some("Q4"),
            true,
            true,
            Some(1_767_225_600),
            None,
        )
        .unwrap();
        assert_eq!(
            query,
            "TEXT \"invoice \\\"42\\\"\" FROM \"billing@vendor.com\" SUBJECT \"Q4\" UNSEEN FLAGGED SINCE 01-Jan-2026"
        );
        assert!(
            read::build_imap_search_query(
                Some("bad\r\nALL"),
                None,
                None,
                None,
                false,
                false,
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn requires_explicit_account_when_multiple_accounts_are_configured() {
        let temp_dir =
            std::env::temp_dir().join(format!("brevlada-mcp-multi-{}", glib::uuid_string_random()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let mut server = Server::with_accounts(
            temp_dir.join("emails.db"),
            temp_dir.join("settings.json"),
            vec![
                account("work@example.com", "Work"),
                account("personal@example.com", "Personal"),
            ],
        );
        assert!(server.resolve_account(None).is_err());
        assert_eq!(
            server
                .resolve_account(Some("WORK@example.com"))
                .unwrap()
                .email,
            "work@example.com"
        );
        assert_eq!(
            server.resolve_account(Some("Personal")).unwrap().email,
            "personal@example.com"
        );
        let _ = std::fs::remove_dir_all(temp_dir);
    }
}
