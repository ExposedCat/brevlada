use super::{mail_headers, mail_sync, mime, parser};
use crate::models::{InlineMedia, Message, attachment, html::Html};
use anyhow::{Context, Result};
use base64::Engine;
use imap::{Session, types::Flag};
use imap_proto::types::{
    BodyContentCommon, BodyContentSinglePart, BodyParams, BodyStructure, ContentEncoding,
    MessageSection, SectionPath,
};
use std::{
    collections::HashSet,
    io::{Read, Write},
};

pub(super) const SELECTIVE_SIZE_THRESHOLD: u32 = 64 * 1024;
const MIN_SKIPPED_BYTES: u64 = 16 * 1024;
const MAX_SELECTIVE_SECTIONS: usize = 16;
const MAX_INLINE_BASE64: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferEncoding {
    Base64,
    QuotedPrintable,
    Plain,
}

impl TransferEncoding {
    fn from_proto(encoding: &ContentEncoding<'_>) -> Self {
        match encoding {
            ContentEncoding::Base64 => Self::Base64,
            ContentEncoding::QuotedPrintable => Self::QuotedPrintable,
            ContentEncoding::Other(other) if other.eq_ignore_ascii_case("base64") => Self::Base64,
            ContentEncoding::Other(other) if other.eq_ignore_ascii_case("quoted-printable") => {
                Self::QuotedPrintable
            }
            _ => Self::Plain,
        }
    }

    pub(super) fn as_label(self) -> Option<&'static str> {
        match self {
            Self::Base64 => Some("base64"),
            Self::QuotedPrintable => Some("quoted-printable"),
            Self::Plain => None,
        }
    }

    fn decoded_size(self, octets: u32) -> u64 {
        match self {
            Self::Base64 => u64::from(octets) * 3 / 4,
            Self::QuotedPrintable | Self::Plain => u64::from(octets),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum NameSource {
    Literal(String),
    MimeHeader(Vec<u32>),
}

#[derive(Clone, Debug)]
struct AttachmentMeta {
    name: NameSource,
    mime: String,
    size: u64,
}

#[derive(Clone, Debug)]
pub(super) struct AttachmentPart {
    pub(super) section: Vec<u32>,
    pub(super) name: NameSource,
    pub(super) encoding: TransferEncoding,
}

#[derive(Clone, Debug)]
enum PlanStep {
    InlineImage {
        section: Vec<u32>,
        content_id: String,
        mime: String,
        encoding: TransferEncoding,
    },
    Calendar {
        section: Vec<u32>,
        charset: Option<String>,
        encoding: TransferEncoding,
        attachment: Option<AttachmentMeta>,
    },
    Attachment(AttachmentMeta),
    Html {
        section: Vec<u32>,
        charset: String,
        encoding: TransferEncoding,
    },
    Plain {
        section: Vec<u32>,
        charset: String,
        encoding: TransferEncoding,
    },
}

#[derive(Debug)]
struct SelectivePlan {
    steps: Vec<PlanStep>,
    body_sections: Vec<Vec<u32>>,
    mime_sections: Vec<Vec<u32>>,
    skipped_bytes: u64,
}

fn find_param<'a>(params: &'a BodyParams<'a>, key: &str) -> Option<&'a str> {
    params
        .as_ref()?
        .iter()
        .find_map(|(k, v)| k.eq_ignore_ascii_case(key).then_some(*v))
}

fn has_extended_param(params: &BodyParams<'_>, base: &str) -> bool {
    params.as_ref().is_some_and(|list| {
        list.iter().any(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            (lower == base && v.contains("=?"))
                || lower
                    .strip_prefix(base)
                    .is_some_and(|rest| rest.starts_with('*'))
        })
    })
}

fn attachment_name(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
    section: &[u32],
) -> Option<NameSource> {
    let is_attachment = common
        .disposition
        .as_ref()
        .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
    if !is_attachment && other.id.is_some() {
        return None;
    }
    let disp_params = common.disposition.as_ref().map(|d| &d.params);
    if disp_params.is_some_and(|p| has_extended_param(p, "filename"))
        || has_extended_param(&common.ty.params, "name")
    {
        return Some(NameSource::MimeHeader(section.to_vec()));
    }
    let filename = disp_params
        .and_then(|p| find_param(p, "filename"))
        .or_else(|| find_param(&common.ty.params, "name"));
    filename
        .map(|name| NameSource::Literal(name.to_owned()))
        .or_else(|| is_attachment.then(|| NameSource::Literal("Unnamed attachment".into())))
}

fn is_calendar_part(common: &BodyContentCommon<'_>, mimetype: &str) -> bool {
    mimetype == "text/calendar"
        || mimetype == "application/ics"
        || find_param(&common.ty.params, "name")
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"))
        || common
            .disposition
            .as_ref()
            .and_then(|d| find_param(&d.params, "filename"))
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"))
}

fn plan_selective(bs: &BodyStructure<'_>, inline: bool) -> Option<SelectivePlan> {
    let mut plan = SelectivePlan {
        steps: Vec::new(),
        body_sections: Vec::new(),
        mime_sections: Vec::new(),
        skipped_bytes: 0,
    };
    let mut inline_budget = 0usize;
    let mut body_seen = HashSet::new();
    let mut mime_seen = HashSet::new();
    if !collect_plan(
        bs,
        &[],
        inline,
        &mut inline_budget,
        &mut body_seen,
        &mut mime_seen,
        &mut plan,
    ) {
        return None;
    }
    if plan.skipped_bytes < MIN_SKIPPED_BYTES
        || plan.body_sections.len() + plan.mime_sections.len() > MAX_SELECTIVE_SECTIONS
    {
        return None;
    }
    Some(plan)
}

fn collect_plan(
    bs: &BodyStructure<'_>,
    path: &[u32],
    inline: bool,
    inline_budget: &mut usize,
    body_seen: &mut HashSet<Vec<u32>>,
    mime_seen: &mut HashSet<Vec<u32>>,
    plan: &mut SelectivePlan,
) -> bool {
    match bs {
        BodyStructure::Multipart { bodies, .. } => {
            for (index, child) in bodies.iter().enumerate() {
                let mut child_path = path.to_vec();
                child_path.push((index + 1) as u32);
                if !collect_plan(
                    child,
                    &child_path,
                    inline,
                    inline_budget,
                    body_seen,
                    mime_seen,
                    plan,
                ) {
                    return false;
                }
            }
            true
        }
        BodyStructure::Message { .. } => false,
        BodyStructure::Basic { common, other, .. } | BodyStructure::Text { common, other, .. } => {
            let section = if path.is_empty() {
                vec![1]
            } else {
                path.to_vec()
            };
            let mimetype = format!(
                "{}/{}",
                common.ty.ty.to_ascii_lowercase(),
                common.ty.subtype.to_ascii_lowercase()
            );
            let encoding = TransferEncoding::from_proto(&other.transfer_encoding);
            let mut fetched_body = false;

            if inline
                && matches!(
                    mimetype.as_str(),
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                )
                && let Some(raw_id) = other.id
            {
                let content_id = raw_id.trim().trim_matches(['<', '>']).to_ascii_lowercase();
                if !content_id.is_empty() {
                    let est_decoded = encoding.decoded_size(other.octets) as usize;
                    let est_b64 = est_decoded * 4 / 3;
                    if *inline_budget + est_b64 <= MAX_INLINE_BASE64 {
                        *inline_budget += est_b64;
                        if body_seen.insert(section.clone()) {
                            plan.body_sections.push(section.clone());
                        }
                        fetched_body = true;
                        plan.steps.push(PlanStep::InlineImage {
                            section: section.clone(),
                            content_id,
                            mime: mimetype.clone(),
                            encoding,
                        });
                    }
                }
            }

            let calendar = is_calendar_part(common, &mimetype);
            let attach = attachment_name(common, other, &section).map(|name| {
                if let NameSource::MimeHeader(ref sec) = name
                    && mime_seen.insert(sec.clone())
                {
                    plan.mime_sections.push(sec.clone());
                }
                AttachmentMeta {
                    name,
                    mime: mimetype.clone(),
                    size: encoding.decoded_size(other.octets),
                }
            });

            if calendar {
                if body_seen.insert(section.clone()) {
                    plan.body_sections.push(section.clone());
                }
                let charset = find_param(&common.ty.params, "charset").map(str::to_owned);
                plan.steps.push(PlanStep::Calendar {
                    section,
                    charset,
                    encoding,
                    attachment: attach,
                });
                return true;
            }

            if let Some(meta) = attach {
                if !fetched_body {
                    plan.skipped_bytes += u64::from(other.octets);
                }
                plan.steps.push(PlanStep::Attachment(meta));
                return true;
            }

            if mimetype == "text/html" {
                if body_seen.insert(section.clone()) {
                    plan.body_sections.push(section.clone());
                }
                let charset = find_param(&common.ty.params, "charset")
                    .unwrap_or("us-ascii")
                    .to_owned();
                plan.steps.push(PlanStep::Html {
                    section,
                    charset,
                    encoding,
                });
            } else if mimetype == "text/plain" {
                if body_seen.insert(section.clone()) {
                    plan.body_sections.push(section.clone());
                }
                let charset = find_param(&common.ty.params, "charset")
                    .unwrap_or("us-ascii")
                    .to_owned();
                plan.steps.push(PlanStep::Plain {
                    section,
                    charset,
                    encoding,
                });
            } else if !fetched_body {
                plan.skipped_bytes += u64::from(other.octets);
            }
            true
        }
    }
}

pub(super) fn find_attachment_part(bs: &BodyStructure<'_>, index: usize) -> Option<AttachmentPart> {
    let mut parts = Vec::new();
    if !collect_attachments(bs, &[], &mut parts) {
        return None;
    }
    parts.into_iter().nth(index)
}

fn collect_attachments(
    bs: &BodyStructure<'_>,
    path: &[u32],
    parts: &mut Vec<AttachmentPart>,
) -> bool {
    match bs {
        BodyStructure::Multipart { bodies, .. } => {
            for (index, child) in bodies.iter().enumerate() {
                let mut child_path = path.to_vec();
                child_path.push((index + 1) as u32);
                if !collect_attachments(child, &child_path, parts) {
                    return false;
                }
            }
            true
        }
        BodyStructure::Message { .. } => false,
        BodyStructure::Basic { common, other, .. } | BodyStructure::Text { common, other, .. } => {
            let section = if path.is_empty() {
                vec![1]
            } else {
                path.to_vec()
            };
            if let Some(name) = attachment_name(common, other, &section) {
                parts.push(AttachmentPart {
                    section,
                    name,
                    encoding: TransferEncoding::from_proto(&other.transfer_encoding),
                });
            }
            true
        }
    }
}

pub(super) fn format_section(path: &[u32]) -> String {
    path.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

pub(super) fn resolve_name_from_mime(mime_bytes: &[u8]) -> Result<Option<String>> {
    let part = mime::parse(mime_bytes)?;
    let disposition = part.disposition();
    Ok(attachment::part_name(
        &disposition,
        &part.ctype,
        &part.headers,
    ))
}

fn resolve_name(source: &NameSource, item: &imap::types::Fetch) -> Result<String> {
    match source {
        NameSource::Literal(name) => Ok(name.clone()),
        NameSource::MimeHeader(section) => {
            let bytes = item
                .section(&SectionPath::Part(
                    section.clone(),
                    Some(MessageSection::Mime),
                ))
                .context("Missing attachment MIME header")?;
            Ok(resolve_name_from_mime(bytes)?.unwrap_or_else(|| "Unnamed attachment".into()))
        }
    }
}

fn fetch_selective<T: Read + Write>(
    session: &mut Session<T>,
    folder: &str,
    drafts: Option<&str>,
    uid_validity: Option<u32>,
    uid: u32,
    inline: bool,
    plan: &SelectivePlan,
) -> Result<Message> {
    let mut items = vec![
        "UID".to_owned(),
        "FLAGS".to_owned(),
        mail_headers::HEADER_FIELDS_QUERY.to_owned(),
    ];
    for section in &plan.body_sections {
        items.push(format!("BODY.PEEK[{}]", format_section(section)));
    }
    for section in &plan.mime_sections {
        items.push(format!("BODY.PEEK[{}.MIME]", format_section(section)));
    }
    let query = format!("({})", items.join(" "));
    let fetched = session.uid_fetch(uid.to_string(), query)?;
    let item = fetched
        .iter()
        .find(|item| item.uid == Some(uid) && item.header().is_some())
        .context("Message is no longer on the server")?;
    let header_bytes = item.header().context("Missing message headers")?;
    let mut message = parser::parse(uid, header_bytes, item.flags().contains(&Flag::Seen), false)?;
    message.body_loaded = true;
    message.inline_media_loaded = inline;
    message.uid_validity = uid_validity;

    for step in &plan.steps {
        match step {
            PlanStep::InlineImage {
                section,
                content_id,
                mime: mime_type,
                encoding,
            } => {
                let raw = item
                    .section(&SectionPath::Part(section.clone(), None))
                    .context("Missing inline image section")?;
                let bytes = mime::decode_transfer(encoding.as_label(), raw)?;
                let current: usize = message
                    .inline_media
                    .iter()
                    .map(|part| part.data.len())
                    .sum();
                if current + bytes.len() * 4 / 3 <= MAX_INLINE_BASE64 {
                    message.inline_media.push(InlineMedia {
                        content_id: content_id.clone(),
                        mime: mime_type.clone(),
                        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    });
                }
            }
            PlanStep::Calendar {
                section,
                charset,
                encoding,
                attachment: attach,
            } => {
                let raw = item
                    .section(&SectionPath::Part(section.clone(), None))
                    .context("Missing calendar section")?;
                let bytes = mime::decode_transfer(encoding.as_label(), raw)?;
                let text = mime::decode_calendar(charset.as_deref(), &bytes);
                let events = crate::models::calendar::parse_ical(&text);
                let calendar_rendered = !events.is_empty();
                message.calendar_events.extend(events);
                if let Some(meta) = attach {
                    message.attachments.push(resolve_name(&meta.name, item)?);
                    message.attachment_details.push(attachment::Details {
                        mime: meta.mime.clone(),
                        size: bytes.len() as u64,
                        calendar_rendered: Some(calendar_rendered),
                    });
                }
            }
            PlanStep::Attachment(meta) => {
                message.attachments.push(resolve_name(&meta.name, item)?);
                message.attachment_details.push(attachment::Details {
                    mime: meta.mime.clone(),
                    size: meta.size,
                    calendar_rendered: Some(false),
                });
            }
            PlanStep::Html {
                section,
                charset,
                encoding,
            } => {
                let raw = item
                    .section(&SectionPath::Part(section.clone(), None))
                    .context("Missing HTML body section")?;
                let bytes = mime::decode_transfer(encoding.as_label(), raw)?;
                message
                    .body_html
                    .push_str(&mime::decode_text(charset, &bytes));
            }
            PlanStep::Plain {
                section,
                charset,
                encoding,
            } => {
                let raw = item
                    .section(&SectionPath::Part(section.clone(), None))
                    .context("Missing plain body section")?;
                let bytes = mime::decode_transfer(encoding.as_label(), raw)?;
                if !message.body_text.is_empty() {
                    message.body_text.push('\n');
                }
                message
                    .body_text
                    .push_str(&mime::decode_text(charset, &bytes));
            }
        }
    }

    let html = Html::new(&message.body_html);
    message.calendar_events = crate::models::calendar::events_in(&message, &html);
    message.tickets = crate::models::ticket::parse(&html);
    mail_sync::apply_flags(&mut message, folder, item.flags(), drafts);
    Ok(message)
}

fn parse_full(
    item: &imap::types::Fetch,
    folder: &str,
    drafts: Option<&str>,
    uid_validity: Option<u32>,
    inline: bool,
) -> Result<Option<Message>> {
    let (Some(uid), Some(bytes)) = (item.uid, item.body()) else {
        return Ok(None);
    };
    let mut message = if inline {
        parser::parse_with_inline(uid, bytes, item.flags().contains(&Flag::Seen))?
    } else {
        parser::parse(uid, bytes, item.flags().contains(&Flag::Seen), true)?
    };
    message.uid_validity = uid_validity;
    mail_sync::apply_flags(&mut message, folder, item.flags(), drafts);
    Ok(Some(message))
}

pub(super) fn fetch_one<T: Read + Write>(
    session: &mut Session<T>,
    folder: &str,
    drafts: Option<&str>,
    uid_validity: Option<u32>,
    uid: u32,
    inline: bool,
    size_hint: Option<u32>,
) -> Result<Message> {
    if size_hint.is_none_or(|size| size > SELECTIVE_SIZE_THRESHOLD) {
        let probe = session.uid_fetch(uid.to_string(), "(UID RFC822.SIZE BODYSTRUCTURE)")?;
        if let Some(item) = probe.iter().find(|item| item.uid == Some(uid))
            && item.size.is_none_or(|size| size > SELECTIVE_SIZE_THRESHOLD)
            && let Some(bs) = item.bodystructure()
            && let Some(plan) = plan_selective(bs, inline)
            && let Ok(message) =
                fetch_selective(session, folder, drafts, uid_validity, uid, inline, &plan)
        {
            return Ok(message);
        }
    }
    let fetched = session.uid_fetch(uid.to_string(), "(UID FLAGS BODY.PEEK[])")?;
    let item = fetched
        .iter()
        .find(|item| item.uid == Some(uid) && item.body().is_some())
        .context("Message is no longer on the server")?;
    parse_full(item, folder, drafts, uid_validity, inline)?.context("Missing message body")
}

pub(super) fn fetch_batch<T: Read + Write>(
    session: &mut Session<T>,
    folder: &str,
    drafts: Option<&str>,
    uid_validity: Option<u32>,
    uids: &[u32],
    inline: bool,
) -> Result<Vec<Message>> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let requested: HashSet<u32> = uids.iter().copied().collect();
    let sequence = uids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let probe = session.uid_fetch(&sequence, "(UID RFC822.SIZE BODYSTRUCTURE)")?;
    let mut full_uids = Vec::new();
    let mut selective = Vec::new();
    let mut seen = HashSet::new();
    for item in probe.iter() {
        let Some(uid) = item.uid else {
            continue;
        };
        if !requested.contains(&uid) || !seen.insert(uid) {
            continue;
        }
        if item.size.is_none_or(|size| size > SELECTIVE_SIZE_THRESHOLD)
            && let Some(bs) = item.bodystructure()
            && let Some(plan) = plan_selective(bs, inline)
        {
            selective.push((uid, plan));
        } else {
            full_uids.push(uid);
        }
    }
    let mut messages = Vec::with_capacity(seen.len());
    if !full_uids.is_empty() {
        let full_seq = full_uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let fetched = session.uid_fetch(full_seq, "(UID FLAGS BODY.PEEK[])")?;
        for item in fetched.iter() {
            if let Some(uid) = item.uid
                && full_uids.contains(&uid)
                && let Some(message) = parse_full(item, folder, drafts, uid_validity, inline)?
            {
                messages.push(message);
            }
        }
    }
    for (uid, plan) in selective {
        match fetch_selective(session, folder, drafts, uid_validity, uid, inline, &plan) {
            Ok(message) => messages.push(message),
            Err(_) => {
                let fetched = session.uid_fetch(uid.to_string(), "(UID FLAGS BODY.PEEK[])")?;
                if let Some(item) = fetched
                    .iter()
                    .find(|item| item.uid == Some(uid) && item.body().is_some())
                    && let Some(message) = parse_full(item, folder, drafts, uid_validity, inline)?
                {
                    messages.push(message);
                }
            }
        }
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{self, Cursor},
        sync::{Arc, Mutex},
    };

    #[derive(Debug)]
    struct RecordingStream {
        read: Cursor<Vec<u8>>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl Read for RecordingStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.read.read(buf)
        }
    }

    impl Write for RecordingStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn mock_session(responses: &str) -> (Session<RecordingStream>, Arc<Mutex<Vec<u8>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let session = imap::Client::new(RecordingStream {
            read: Cursor::new(format!("a1 OK login\r\n{responses}").into_bytes()),
            written: written.clone(),
        })
        .login("u", "p")
        .unwrap();
        (session, written)
    }

    #[test]
    fn selective_fetch_skips_heavy_pdf_attachment_and_preserves_body_and_metadata() {
        let headers = "From: Billing <bill@example.com>\r\nSubject: Invoice #42\r\nMessage-ID: <inv42@example.com>\r\n\r\n";
        let plain = "See attached invoice.";
        let html = "<p>See <b>attached</b> invoice.</p>";
        let responses = format!(
            "* 1 FETCH (UID 10 RFC822.SIZE 10485760 BODYSTRUCTURE (\
             ((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" {plain_len} 1)\
              (\"TEXT\" \"HTML\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" {html_len} 1) \"ALTERNATIVE\")\
             (\"APPLICATION\" \"PDF\" (\"NAME\" \"invoice.pdf\") NIL NIL \"BASE64\" 10400000 NIL (\"ATTACHMENT\" (\"FILENAME\" \"invoice.pdf\"))) \
             \"MIXED\"))\r\n\
             a2 OK fetch\r\n\
             * 1 FETCH (UID 10 FLAGS (\\Seen) \
             BODY[HEADER.FIELDS (From To Cc Reply-To Subject Date Message-ID In-Reply-To References List-Unsubscribe List-Unsubscribe-Post)] {{{hdr_len}}}\r\n{headers} \
             BODY[1.1] {{{plain_len}}}\r\n{plain} \
             BODY[1.2] {{{html_len}}}\r\n{html})\r\n\
             a3 OK fetch\r\n",
            hdr_len = headers.len(),
            plain_len = plain.len(),
            html_len = html.len(),
        );
        let (mut session, written) = mock_session(&responses);
        let message = fetch_one(
            &mut session,
            "INBOX",
            None,
            Some(7),
            10,
            false,
            Some(10_485_760),
        )
        .unwrap();
        assert_eq!(message.uid, 10);
        assert_eq!(message.subject, "Invoice #42");
        assert_eq!(message.body_text, plain);
        assert_eq!(message.body_html, html);
        assert_eq!(message.attachments, ["invoice.pdf"]);
        assert_eq!(message.attachment_details.len(), 1);
        assert_eq!(message.attachment_details[0].mime, "application/pdf");
        assert_eq!(message.attachment_details[0].size, 10_400_000 * 3 / 4);
        assert!(message.is_read && message.body_loaded);
        let wire = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(wire.contains("BODY.PEEK[1.1]"));
        assert!(wire.contains("BODY.PEEK[1.2]"));
        assert!(!wire.contains("BODY.PEEK[2]"));
        assert!(!wire.contains("BODY.PEEK[]"));
    }

    #[test]
    fn small_message_with_size_hint_uses_single_round_trip() {
        let raw = "From: Alice <a@example.com>\r\nSubject: Hi\r\nMessage-ID: <hi>\r\n\r\nHello!";
        let responses = format!(
            "* 1 FETCH (UID 5 FLAGS () BODY[] {{{}}}\r\n{})\r\na2 OK fetch\r\n",
            raw.len(),
            raw
        );
        let (mut session, written) = mock_session(&responses);
        let message = fetch_one(&mut session, "INBOX", None, Some(7), 5, true, Some(256)).unwrap();
        assert_eq!(message.body_text, "Hello!");
        let wire = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(!wire.contains("BODYSTRUCTURE"));
        assert!(wire.contains("BODY.PEEK[]"));
    }

    #[test]
    fn batch_fetch_combines_small_messages_and_selectively_fetches_large_ones() {
        let small1 = "Subject: Small 1\r\nMessage-ID: <s1>\r\n\r\nOne";
        let small2 = "Subject: Small 2\r\nMessage-ID: <s2>\r\n\r\nTwo";
        let big_hdr = "Subject: Big\r\nMessage-ID: <big>\r\n\r\n";
        let big_plain = "Report attached";
        let responses = format!(
            "* 1 FETCH (UID 1 RFC822.SIZE 100 BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 3 1))\r\n\
             * 2 FETCH (UID 2 RFC822.SIZE 120 BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 3 1))\r\n\
             * 3 FETCH (UID 3 RFC822.SIZE 5000000 BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" {bp_len} 1)(\"APPLICATION\" \"ZIP\" NIL NIL NIL \"BASE64\" 4900000 NIL (\"ATTACHMENT\" (\"FILENAME\" \"archive.zip\"))) \"MIXED\"))\r\n\
             a2 OK probe\r\n\
             * 1 FETCH (UID 1 FLAGS () BODY[] {{{s1_len}}}\r\n{small1})\r\n\
             * 2 FETCH (UID 2 FLAGS (\\Seen) BODY[] {{{s2_len}}}\r\n{small2})\r\n\
             a3 OK small\r\n\
             * 3 FETCH (UID 3 FLAGS () BODY[HEADER.FIELDS (From To Cc Reply-To Subject Date Message-ID In-Reply-To References List-Unsubscribe List-Unsubscribe-Post)] {{{bh_len}}}\r\n{big_hdr} BODY[1] {{{bp_len}}}\r\n{big_plain})\r\n\
             a4 OK big\r\n",
            s1_len = small1.len(),
            s2_len = small2.len(),
            bh_len = big_hdr.len(),
            bp_len = big_plain.len(),
        );
        let (mut session, written) = mock_session(&responses);
        let mut messages =
            fetch_batch(&mut session, "INBOX", None, Some(9), &[1, 2, 3], false).unwrap();
        messages.sort_by_key(|m| m.uid);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].body_text, "One");
        assert_eq!(messages[1].body_text, "Two");
        assert!(messages[1].is_read);
        assert_eq!(messages[2].body_text, "Report attached");
        assert_eq!(messages[2].attachments, ["archive.zip"]);
        let wire = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(wire.contains("UID FETCH 1,2 (UID FLAGS BODY.PEEK[])"));
        assert!(wire.contains("BODY.PEEK[1]"));
        assert!(!wire.contains("BODY.PEEK[2]"));
    }
}
