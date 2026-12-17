use super::{AttachmentInput, Recipients, Server, encode_attachments};
use crate::{
    backend::{calendar, draft_save, drafts, smtp},
    models::{
        Draft, Message,
        calendar::Response as CalendarResponse,
        draft::Target,
        response::{self, Action as ResponseAction},
        search::html_text,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub(crate) struct SendEmailArgs {
    pub account: Option<String>,
    pub to: Option<Recipients>,
    pub cc: Option<Recipients>,
    pub bcc: Option<Recipients>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
}

#[derive(Deserialize)]
pub(crate) struct ReplyEmailArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uid: u32,
    #[serde(default)]
    pub reply_all: bool,
    pub text: Option<String>,
    pub html: Option<String>,
    #[serde(default = "default_true")]
    pub quote_original: bool,
    pub to: Option<Recipients>,
    pub cc: Option<Recipients>,
    pub extra_cc: Option<Recipients>,
    pub bcc: Option<Recipients>,
    pub subject: Option<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
}

#[derive(Deserialize)]
pub(crate) struct ForwardEmailArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uid: u32,
    pub to: Recipients,
    pub cc: Option<Recipients>,
    pub bcc: Option<Recipients>,
    pub text: Option<String>,
    pub html: Option<String>,
    pub subject: Option<String>,
    #[serde(default = "default_true")]
    pub include_attachments: bool,
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
}

#[derive(Deserialize)]
pub(crate) struct SaveDraftArgs {
    pub account: Option<String>,
    pub to: Option<Recipients>,
    pub cc: Option<Recipients>,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub text: String,
    pub html: Option<String>,
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
    pub replace_uid: Option<u32>,
    pub drafts_folder: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct SendDraftArgs {
    pub account: Option<String>,
    pub folder: Option<String>,
    pub uid: u32,
    pub bcc: Option<Recipients>,
}

#[derive(Deserialize)]
pub(crate) struct DeleteDraftArgs {
    pub account: Option<String>,
    pub folder: Option<String>,
    pub uid: u32,
}

#[derive(Deserialize)]
pub(crate) struct ReplyCalendarArgs {
    pub account: Option<String>,
    #[serde(default = "default_inbox")]
    pub folder: String,
    pub uid: u32,
    pub response: String,
    #[serde(default)]
    pub event_index: usize,
}

fn default_inbox() -> String {
    "INBOX".into()
}

fn default_true() -> bool {
    true
}

pub(crate) fn send_email(server: &mut Server, args: SendEmailArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let to = args.to.map(Recipients::into_header).unwrap_or_default();
    let cc = args.cc.map(Recipients::into_header).unwrap_or_default();
    let bcc = args.bcc.map(Recipients::into_header).unwrap_or_default();
    ensure!(
        !to.trim().is_empty() || !bcc.trim().is_empty(),
        "Specify at least one recipient in 'to' or 'bcc'"
    );
    let (text, html) = normalize_body(args.text, args.html)?;
    let (encoded_attachments, attachment_names) = encode_attachments(&args.attachments)?;
    let draft = Draft {
        attachments_loaded: true,
        to,
        cc,
        subject: args.subject,
        text,
        html,
        attachments: encoded_attachments,
        attachment_names,
        removed_attachments: Vec::new(),
        attachment_source: None,
        in_reply_to: args.in_reply_to,
        references: args.references,
    };
    let sent = smtp::send_with_bcc(&account, &draft, &bcc)?;
    let _ = server.storage.store_sent(&account.email, &sent);
    Ok(json!({
        "account": account.email,
        "message_id": sent.message_id,
        "to": sent.recipients,
        "cc": sent.cc,
        "bcc_count": count_addresses(&bcc),
        "subject": sent.subject,
        "attachments": sent.attachments,
        "date": sent.date,
    }))
}

pub(crate) fn reply_email(server: &mut Server, args: ReplyEmailArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let original = server.load_message(&account, &args.folder, args.uid, true)?;
    let action = if args.reply_all {
        ResponseAction::ReplyAll
    } else {
        ResponseAction::Reply
    };
    let (auto_to, auto_cc) = response::recipients(&original, &account.email, action);
    let to = args
        .to
        .map(Recipients::into_header)
        .filter(|value| !value.is_empty())
        .unwrap_or(auto_to);
    let mut cc = args.cc.map(Recipients::into_header).unwrap_or(auto_cc);
    if let Some(extra) = args.extra_cc.map(Recipients::into_header)
        && !extra.is_empty()
    {
        if cc.is_empty() {
            cc = extra;
        } else {
            cc.push_str(", ");
            cc.push_str(&extra);
        }
    }
    let bcc = args.bcc.map(Recipients::into_header).unwrap_or_default();
    ensure!(
        !to.trim().is_empty() || !bcc.trim().is_empty(),
        "Could not determine a reply recipient; specify 'to'"
    );
    let subject = args
        .subject
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| response::subject(&original, action));
    let (mut text, mut html) = normalize_body(args.text, args.html)?;
    if args.quote_original {
        let quoted_plain = quote_text(&original);
        text = format!("{text}\n\n{quoted_plain}");
        if let Some(html_body) = html {
            let quoted_html = format!(
                "<blockquote style=\"border-left:2px solid #ccc;padding-left:10px;margin-left:0\">{}</blockquote>",
                escape_html(&quoted_plain).replace('\n', "<br>")
            );
            html = Some(format!("{html_body}<br><br>{quoted_html}"));
        }
    }
    let (in_reply_to, references) = thread_headers(&original);
    let (encoded_attachments, attachment_names) = encode_attachments(&args.attachments)?;
    let draft = Draft {
        attachments_loaded: true,
        to,
        cc,
        subject,
        text,
        html,
        attachments: encoded_attachments,
        attachment_names,
        removed_attachments: Vec::new(),
        attachment_source: None,
        in_reply_to,
        references,
    };
    let sent = smtp::send_with_bcc(&account, &draft, &bcc)?;
    let _ = server.storage.store_sent(&account.email, &sent);
    let _ = server.connections.execute(&account, |mail| {
        mail.mark_answered(&args.folder, args.uid, original.uid_validity)
    });
    Ok(json!({
        "account": account.email,
        "reply_to_uid": args.uid,
        "reply_all": args.reply_all,
        "message_id": sent.message_id,
        "in_reply_to": sent.in_reply_to,
        "to": sent.recipients,
        "cc": sent.cc,
        "bcc_count": count_addresses(&bcc),
        "subject": sent.subject,
        "attachments": sent.attachments,
        "date": sent.date,
    }))
}

pub(crate) fn forward_email(server: &mut Server, args: ForwardEmailArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let original = server.load_message(&account, &args.folder, args.uid, true)?;
    let to = args.to.into_header();
    ensure!(!to.trim().is_empty(), "Forward recipient 'to' is required");
    let cc = args.cc.map(Recipients::into_header).unwrap_or_default();
    let bcc = args.bcc.map(Recipients::into_header).unwrap_or_default();
    let subject = args
        .subject
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| response::subject(&original, ResponseAction::Forward));
    let forward_hdr = response::forward_header(&original);
    let original_text = original_plain_body(&original);
    let note_text = args
        .text
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| args.html.as_deref().map(html_text))
        .unwrap_or_default();
    let text = if note_text.is_empty() {
        format!("{forward_hdr}{original_text}")
    } else {
        format!("{note_text}\n\n{forward_hdr}{original_text}")
    };
    let html = match (args.html, !original.body_html.is_empty()) {
        (Some(note_html), true) => Some(format!(
            "{note_html}<br><br><pre>{}</pre>{}",
            escape_html(&forward_hdr),
            original.body_html
        )),
        (Some(note_html), false) => Some(format!(
            "{note_html}<br><br><pre>{}</pre>",
            escape_html(&format!("{forward_hdr}{original_text}"))
        )),
        (None, true) => {
            let prefix = if note_text.is_empty() {
                String::new()
            } else {
                format!(
                    "<p>{}</p><br>",
                    escape_html(&note_text).replace('\n', "<br>")
                )
            };
            Some(format!(
                "{prefix}<pre>{}</pre>{}",
                escape_html(&forward_hdr),
                original.body_html
            ))
        }
        (None, false) => None,
    };
    let (encoded_attachments, attachment_names) = encode_attachments(&args.attachments)?;
    let include_original = args.include_attachments && !original.attachments.is_empty();
    let draft = Draft {
        attachments_loaded: !include_original,
        to,
        cc,
        subject,
        text,
        html,
        attachments: encoded_attachments,
        attachment_names,
        removed_attachments: Vec::new(),
        attachment_source: include_original.then(|| Target::new(&args.folder, &original)),
        in_reply_to: None,
        references: Vec::new(),
    };
    let prepared = drafts::prepare_send(&account, &draft, None)?;
    let sent = smtp::send_with_bcc(&account, &prepared, &bcc)?;
    let _ = server.storage.store_sent(&account.email, &sent);
    Ok(json!({
        "account": account.email,
        "forwarded_uid": args.uid,
        "message_id": sent.message_id,
        "to": sent.recipients,
        "cc": sent.cc,
        "bcc_count": count_addresses(&bcc),
        "subject": sent.subject,
        "attachments": sent.attachments,
        "date": sent.date,
    }))
}

pub(crate) fn save_draft(server: &mut Server, args: SaveDraftArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let target = if let Some(uid) = args.replace_uid {
        let folder = server.resolve_drafts_folder(&account, args.drafts_folder.as_deref())?;
        let existing = server.load_message(&account, &folder, uid, false)?;
        Some(Target::new(&folder, &existing))
    } else {
        None
    };
    let (encoded_attachments, attachment_names) = encode_attachments(&args.attachments)?;
    let text = if args.text.trim().is_empty()
        && let Some(ref html) = args.html
    {
        html_text(html)
    } else {
        args.text
    };
    let draft = Draft {
        attachments_loaded: true,
        to: args.to.map(Recipients::into_header).unwrap_or_default(),
        cc: args.cc.map(Recipients::into_header).unwrap_or_default(),
        subject: args.subject,
        text,
        html: args.html,
        attachments: encoded_attachments,
        attachment_names,
        removed_attachments: Vec::new(),
        attachment_source: None,
        in_reply_to: args.in_reply_to,
        references: args.references,
    };
    let saved = draft_save::save(
        &account,
        &account,
        &draft,
        target.as_ref(),
        &mut server.storage,
    )?;
    let mut result = json!({
        "account": account.email,
        "folder": saved.item.folder,
        "uid": saved.item.message.uid,
        "uid_validity": saved.item.message.uid_validity,
        "message_id": saved.item.message.message_id,
        "to": saved.item.message.recipients,
        "cc": saved.item.message.cc,
        "subject": saved.item.message.subject,
        "attachments": saved.item.message.attachments,
    });
    if let Some(error) = saved.cleanup_error {
        result["cleanup_warning"] = Value::String(error);
    }
    Ok(result)
}

pub(crate) fn send_draft(server: &mut Server, args: SendDraftArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let folder = server.resolve_drafts_folder(&account, args.folder.as_deref())?;
    let message = server.load_message(&account, &folder, args.uid, true)?;
    let target = Target::new(&folder, &message);
    let draft = Draft::from(&message);
    let bcc = args.bcc.map(Recipients::into_header).unwrap_or_default();
    let prepared = drafts::prepare_send(&account, &draft, Some(&target))?;
    let sent = smtp::send_with_bcc(&account, &prepared, &bcc)?;
    let _ = server.storage.store_sent(&account.email, &sent);
    let cleanup_error = drafts::delete(&account, &target, &mut server.storage)
        .err()
        .map(|error| error.to_string());
    let mut result = json!({
        "account": account.email,
        "draft_folder": folder,
        "draft_uid": args.uid,
        "message_id": sent.message_id,
        "to": sent.recipients,
        "cc": sent.cc,
        "bcc_count": count_addresses(&bcc),
        "subject": sent.subject,
        "attachments": sent.attachments,
        "date": sent.date,
    });
    if let Some(warning) = cleanup_error {
        result["cleanup_warning"] = Value::String(warning);
    }
    Ok(result)
}

pub(crate) fn delete_draft(server: &mut Server, args: DeleteDraftArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let folder = server.resolve_drafts_folder(&account, args.folder.as_deref())?;
    let message = server.load_message(&account, &folder, args.uid, false)?;
    let target = Target::new(&folder, &message);
    drafts::delete(&account, &target, &mut server.storage)?;
    Ok(json!({
        "account": account.email,
        "folder": folder,
        "uid": args.uid,
        "deleted": true,
    }))
}

pub(crate) fn reply_calendar_invite(server: &mut Server, args: ReplyCalendarArgs) -> Result<Value> {
    let account = server.resolve_account(args.account.as_deref())?;
    let response = match args.response.as_str() {
        "accepted" => CalendarResponse::Accepted,
        "tentative" => CalendarResponse::Tentative,
        "declined" => CalendarResponse::Declined,
        other => {
            bail!("Invalid calendar response '{other}'; expected accepted, tentative, or declined")
        }
    };
    let mut message = server.load_message(&account, &args.folder, args.uid, true)?;
    message.prepare_display();
    let event = message
        .calendar_events
        .get(args.event_index)
        .context("No calendar invitation found at that event_index")?;
    let sent = calendar::send_reply(&account, &message, event, response)?;
    let _ = server.storage.store_sent(&account.email, &sent);
    Ok(json!({
        "account": account.email,
        "event": event.name,
        "event_uid": event.uid,
        "response": args.response,
        "message_id": sent.message_id,
        "to": sent.recipients,
    }))
}

fn normalize_body(text: Option<String>, html: Option<String>) -> Result<(String, Option<String>)> {
    let text = text.unwrap_or_default();
    let html = html.filter(|value| !value.trim().is_empty());
    let plain = if text.trim().is_empty() {
        html.as_deref().map(html_text).unwrap_or_default()
    } else {
        text
    };
    ensure!(
        !plain.trim().is_empty(),
        "Provide a non-empty 'text' or 'html' body"
    );
    Ok((plain, html))
}

fn original_plain_body(message: &Message) -> String {
    if !message.body_text.trim().is_empty() {
        message.body_text.clone()
    } else if !message.body_html.is_empty() {
        html_text(&message.body_html)
    } else {
        String::new()
    }
}

fn quote_text(message: &Message) -> String {
    let body = original_plain_body(message);
    let quoted_lines = body
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "On {}, {} wrote:\n{}",
        message.date, message.sender, quoted_lines
    )
}

fn thread_headers(original: &Message) -> (Option<String>, Vec<String>) {
    let in_reply_to = (!original.message_id.is_empty()).then(|| original.message_id.clone());
    let mut references = original.references.clone();
    if let Some(ref id) = in_reply_to
        && !references.contains(id)
    {
        references.push(id.clone());
    }
    (in_reply_to, references)
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn count_addresses(header: &str) -> usize {
    if header.trim().is_empty() {
        return 0;
    }
    mailparse::addrparse(header)
        .map(|list| {
            list.iter()
                .map(|item| match item {
                    mailparse::MailAddr::Single(_) => 1,
                    mailparse::MailAddr::Group(group) => group.addrs.len(),
                })
                .sum()
        })
        .unwrap_or(0)
}
