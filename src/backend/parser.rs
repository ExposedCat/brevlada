use super::mime;
use crate::models::{InlineMedia, Message, Unsubscribe, html::Html};
use anyhow::Result;
use base64::Engine;

pub fn parse(uid: u32, bytes: &[u8], is_read: bool, body_loaded: bool) -> Result<Message> {
    parse_inner(uid, bytes, is_read, body_loaded, false)
}

pub fn parse_with_inline(uid: u32, bytes: &[u8], is_read: bool) -> Result<Message> {
    parse_inner(uid, bytes, is_read, true, true)
}

fn parse_inner(
    uid: u32,
    bytes: &[u8],
    is_read: bool,
    body_loaded: bool,
    inline: bool,
) -> Result<Message> {
    let mail = mime::parse(bytes)?;
    let mut date = String::new();
    let mut message_id_raw = String::new();
    let mut subject = String::new();
    let mut sender = String::new();
    let mut reply_to = String::new();
    let mut recipients = String::new();
    let mut cc = String::new();
    let mut in_reply_to_raw = String::new();
    let mut references_raw = String::new();
    let mut list_unsubscribe = String::new();
    let mut list_unsubscribe_post = String::new();
    let mut seen = 0u16;
    const ALL_HEADERS: u16 = (1 << 11) - 1;
    for header in &mail.headers {
        let key = header.get_key_raw();
        let (bit, slot): (u16, &mut String) = match key.len() {
            2 if key.eq_ignore_ascii_case(b"to") => (1 << 0, &mut recipients),
            2 if key.eq_ignore_ascii_case(b"cc") => (1 << 1, &mut cc),
            4 if key.eq_ignore_ascii_case(b"date") => (1 << 2, &mut date),
            4 if key.eq_ignore_ascii_case(b"from") => (1 << 3, &mut sender),
            7 if key.eq_ignore_ascii_case(b"subject") => (1 << 4, &mut subject),
            8 if key.eq_ignore_ascii_case(b"reply-to") => (1 << 5, &mut reply_to),
            10 if key.eq_ignore_ascii_case(b"message-id") => (1 << 6, &mut message_id_raw),
            10 if key.eq_ignore_ascii_case(b"references") => (1 << 7, &mut references_raw),
            11 if key.eq_ignore_ascii_case(b"in-reply-to") => (1 << 8, &mut in_reply_to_raw),
            16 if key.eq_ignore_ascii_case(b"list-unsubscribe") => (1 << 9, &mut list_unsubscribe),
            21 if key.eq_ignore_ascii_case(b"list-unsubscribe-post") => {
                (1 << 10, &mut list_unsubscribe_post)
            }
            _ => continue,
        };
        if seen & bit == 0 {
            *slot = header.get_value();
            seen |= bit;
            if seen == ALL_HEADERS {
                break;
            }
        }
    }
    let references: Vec<String> = references_raw
        .split_whitespace()
        .chain(in_reply_to_raw.split_whitespace())
        .map(|s| s.trim_matches(['<', '>']).to_owned())
        .collect();
    let in_reply_to = {
        let id = normalize_message_id(&in_reply_to_raw);
        (!id.is_empty()).then(|| id.to_owned())
    };
    let mut message = Message {
        uid,
        message_id: normalize_message_id(&message_id_raw).to_owned(),
        subject,
        sender,
        reply_to,
        recipients,
        cc,
        in_reply_to,
        timestamp: if date.is_empty() {
            0
        } else {
            mailparse::dateparse(&date).unwrap_or_default()
        },
        date,
        references,
        is_read,
        body_loaded,
        unsubscribe: unsubscribe(&list_unsubscribe, &list_unsubscribe_post),
        ..Default::default()
    };
    if body_loaded {
        message.inline_media_loaded = inline;
        bodies(&mail, &mut message, inline)?;
        let html = Html::new(&message.body_html);
        message.calendar_events = crate::models::calendar::events_in(&message, &html);
        message.tickets = crate::models::ticket::parse(&html);
    }
    Ok(message)
}

fn unsubscribe(value: &str, post: &str) -> Option<Unsubscribe> {
    if value.is_empty() {
        return None;
    }
    let mut mailto = None;
    let mut https = None;
    for part in value.split(',') {
        let Some(url) = part.trim().strip_prefix('<')?.strip_suffix('>') else {
            continue;
        };
        if url.starts_with("https://") {
            https = Some(url);
            break;
        } else if mailto.is_none() && url.starts_with("mailto:") {
            mailto = Some(url);
        }
    }
    let url = https.or(mailto)?;
    Some(Unsubscribe {
        url: url.to_owned(),
        one_click: Some(https.is_some() && post.trim() == "List-Unsubscribe=One-Click"),
    })
}

pub fn normalize_message_id(value: &str) -> &str {
    value.trim().trim_matches(['<', '>']).trim()
}

fn bodies(mail: &mime::Part<'_>, message: &mut Message, inline: bool) -> Result<()> {
    if inline
        && matches!(
            mail.ctype.mimetype.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        )
    {
        let content_id = mail.header("Content-ID").unwrap_or_default();
        let content_id = content_id
            .trim()
            .trim_matches(['<', '>'])
            .to_ascii_lowercase();
        if !content_id.is_empty() {
            let bytes = mail.body_raw()?;
            let current: usize = message
                .inline_media
                .iter()
                .map(|part| part.data.len())
                .sum();
            if current + bytes.len() * 4 / 3 <= 8 * 1024 * 1024 {
                message.inline_media.push(InlineMedia {
                    content_id,
                    mime: mail.ctype.mimetype.clone(),
                    data: base64::engine::general_purpose::STANDARD.encode(bytes),
                });
            }
        }
    }
    let disposition = mail.disposition();
    let mut calendar_rendered = false;
    if mail.ctype.mimetype == "text/calendar"
        || (mail.ctype.mimetype == "application/ics")
        || mail
            .ctype
            .params
            .get("name")
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"))
        || disposition
            .params
            .get("filename")
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"))
    {
        let events = crate::models::calendar::parse_ical(&mail.calendar_body()?);
        calendar_rendered = !events.is_empty();
        message.calendar_events.extend(events);
    }
    if let Some(name) =
        crate::models::attachment::part_name(&disposition, &mail.ctype, &mail.headers)
    {
        message.attachments.push(name);
        message
            .attachment_details
            .push(crate::models::attachment::Details {
                mime: mail.ctype.mimetype.clone(),
                size: mail.body_len()? as u64,
                calendar_rendered: Some(calendar_rendered),
            });
        return Ok(());
    }
    if !mail.subparts.is_empty() {
        for part in &mail.subparts {
            bodies(part, message, inline)?;
        }
    } else if mail.ctype.mimetype == "text/html" {
        message.body_html.push_str(&mail.body()?);
    } else if mail.ctype.mimetype == "text/plain" {
        if !message.body_text.is_empty() {
            message.body_text.push('\n');
        }
        message.body_text.push_str(&mail.body()?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_payloads_survive_caching_and_old_bodies_are_hydrated() {
        let raw = b"Content-Type: text/html\r\n\r\n<script type='application/ld+json'>{\"@type\":\"TrainReservation\",\"reservationNumber\":\"one\",\"reservationFor\":{\"@type\":\"TrainTrip\",\"name\":\"Express\",\"departureTime\":\"2026-10-08T13:00:00+02:00\"},\"reservedTicket\":{\"@type\":\"Ticket\",\"ticketNumber\":\"two\"}}</script>";
        let message = parse(1, raw, false, true).unwrap();
        assert_eq!(message.tickets.len(), 1);
        let mut value = serde_json::to_value(&message).unwrap();
        let restored: Message = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(restored.tickets, message.tickets);
        value.as_object_mut().unwrap().remove("tickets");
        let mut legacy: Message = serde_json::from_value(value).unwrap();
        legacy.prepare_display();
        assert_eq!(legacy.tickets, message.tickets);
        assert_eq!(legacy.list_header(true).tickets, message.tickets);
        legacy.prepare_display();
        assert_eq!(legacy.tickets.len(), 1);
    }

    #[test]
    fn lists_unnamed_and_explicit_inline_attachments_without_treating_them_as_body() {
        let raw = b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nHello\r\n--x\r\nContent-Type: text/plain\r\nContent-Disposition: attachment\r\n\r\nAttached text\r\n--x\r\nContent-Type: image/png; name=logo.png\r\nContent-ID: <logo>\r\n\r\nPNG\r\n--x\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=photo.png\r\nContent-ID: <photo>\r\n\r\nPHOTO\r\n--x--\r\n";
        let message = parse_with_inline(3, raw, false).unwrap();
        assert_eq!(message.body_text.trim(), "Hello");
        assert_eq!(message.attachments, ["Unnamed attachment", "photo.png"]);
        assert_eq!(message.attachment_details[0].mime, "text/plain");
        assert_eq!(message.attachment_details[1].size, 5);
    }

    #[test]
    fn decodes_multipart_bodies_and_attachment_names() {
        let raw = b"From: =?UTF-8?Q?J=C3=B6rg?= <j@example.com>\r\nSubject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe?=\r\nMessage-ID: <one>\r\nReferences: <parent>\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\nSGVsbG8=\r\n--x\r\nContent-Type: text/html\r\n\r\n<b>Hello</b>\r\n--x\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=report.pdf\r\n\r\nPDF\r\n--x--\r\n";
        let message = parse(7, raw, false, true).unwrap();
        assert_eq!(message.subject, "Grüße");
        assert!(message.sender.contains("Jörg"));
        assert_eq!(message.body_text.trim(), "Hello");
        assert!(message.body_html.contains("<b>Hello</b>"));
        assert_eq!(message.attachments, ["report.pdf"]);
        assert_eq!(message.references, ["parent"]);
        assert!(message.body_loaded);
    }

    #[test]
    fn extracts_calendar_parts_before_attachment_handling() {
        for mime in ["text/calendar; method=REQUEST", "application/octet-stream"] {
            let raw = format!("Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nInvitation\r\n--x\r\nContent-Type: {mime}\r\nContent-Disposition: attachment; filename=invite.ics\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--x--\r\n", base64::engine::general_purpose::STANDARD.encode("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:meeting@example.com\r\nDTSTART:20261002T120000Z\r\nSUMMARY:Lunch\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"));
            let message = parse(7, raw.as_bytes(), false, true).unwrap();
            assert_eq!(message.attachments, ["invite.ics"]);
            assert_eq!(message.calendar_events.len(), 1);
            assert!(crate::models::attachment::rendered_calendar(&message, 0));
            assert_eq!(message.calendar_events[0].name, "Lunch");
            assert!(message.calendar_events[0].invitation);
            assert!(
                parse(7, raw.as_bytes(), false, false)
                    .unwrap()
                    .calendar_events
                    .is_empty()
            );
        }
    }

    #[test]
    fn multiple_invitations_keep_other_attachment_indices() {
        let mut raw = "Content-Type: multipart/mixed; boundary=x\r\n\r\n".to_owned();
        for uid in ["first", "second"] {
            raw.push_str(&format!("--x\r\nContent-Type: text/calendar; method=REQUEST\r\nContent-Disposition: attachment; filename={uid}.ics\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20261001T120000Z\r\nDTSTART:20261002T120000Z\r\nSUMMARY:{uid}\r\nORGANIZER:mailto:host@example.com\r\nATTENDEE:mailto:me@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"));
            if uid == "first" {
                raw.push_str("--x\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=notes.txt\r\n\r\nNotes\r\n");
            }
        }
        raw.push_str("--x\r\nContent-Type: text/calendar\r\nContent-Disposition: attachment; filename=invalid.ics\r\n\r\nInvalid calendar\r\n--x--\r\n");
        let message = parse(1, raw.as_bytes(), false, true).unwrap();
        assert_eq!(message.calendar_events.len(), 2);
        assert_eq!(
            message.attachments,
            ["first.ics", "notes.txt", "second.ics", "invalid.ics"]
        );
        assert!(crate::models::attachment::rendered_calendar(&message, 0));
        assert!(!crate::models::attachment::rendered_calendar(&message, 1));
        assert!(crate::models::attachment::rendered_calendar(&message, 2));
        assert!(!crate::models::attachment::rendered_calendar(&message, 3));
    }

    #[test]
    fn headers_remain_lazy() {
        let message = parse(9, b"Subject: Test\r\n\r\n", true, false).unwrap();
        assert!(!message.body_loaded);
        assert!(message.is_read);
    }

    #[test]
    fn retains_decoded_reply_to_and_cc_in_headers_and_bodies() {
        let raw = b"From: Sender <sender@example.com>\r\nReply-To: =?UTF-8?Q?J=C3=B6rg?= <support@example.com>,\r\n backup@example.com\r\nCc: copy@example.com\r\n\r\nHello";
        for body_loaded in [false, true] {
            let message = parse(9, raw, false, body_loaded).unwrap();
            assert_eq!(
                message.reply_to,
                "Jörg <support@example.com>, backup@example.com"
            );
            assert_eq!(message.cc, "copy@example.com");
        }
    }

    #[test]
    fn reads_unsubscribe_headers_without_loading_body() {
        let raw = b"List-Unsubscribe: <mailto:leave@example.org>, <https://example.org/u/1>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
        let message = parse(4, raw, false, false).unwrap();
        assert_eq!(
            message.unsubscribe,
            Some(Unsubscribe {
                url: "https://example.org/u/1".into(),
                one_click: Some(true),
            })
        );
        assert!(!message.body_loaded);
    }

    #[test]
    fn keeps_browser_and_mailto_unsubscribe_links_without_one_click() {
        for (headers, url) in [
            (
                "List-Unsubscribe: <https://example.org/preferences>",
                "https://example.org/preferences",
            ),
            (
                "List-Unsubscribe: <https://example.org/preferences>\r\nList-Unsubscribe-Post: something-else",
                "https://example.org/preferences",
            ),
            (
                "List-Unsubscribe: <mailto:leave@example.org>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click",
                "mailto:leave@example.org",
            ),
        ] {
            let raw = format!("{headers}\r\n\r\n");
            let message = parse(4, raw.as_bytes(), false, false).unwrap();
            assert_eq!(
                message.unsubscribe,
                Some(Unsubscribe {
                    url: url.into(),
                    one_click: Some(false)
                })
            );
        }
    }

    #[test]
    fn distinguishes_legacy_cached_unsubscribe_links_from_get_links() {
        let unsubscribe: Unsubscribe =
            serde_json::from_str(r#"{"url":"https://example.org/u/1"}"#).unwrap();
        assert_eq!(unsubscribe.one_click, None);
        let raw = b"List-Unsubscribe: <https://example.org/u/1>\r\n\r\n";
        let message = parse(4, raw, false, false).unwrap();
        assert_eq!(message.unsubscribe.unwrap().one_click, Some(false));
    }

    #[test]
    fn keeps_inline_cid_images_from_multipart_mail() {
        let raw = b"MIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=x\r\n\r\n--x\r\nContent-Type: text/html\r\n\r\n<img src='cid:logo@example.org'>\r\n--x\r\nContent-Type: image/png\r\nContent-ID: <logo@example.org>\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--x--\r\n";
        let message = parse_with_inline(3, raw, false).unwrap();
        assert!(message.inline_media_loaded);
        assert_eq!(message.inline_media.len(), 1);
        assert_eq!(message.inline_media[0].data, "aGVsbG8=");
        let background = parse(3, raw, false, true).unwrap();
        assert!(!background.inline_media_loaded);
        assert!(background.inline_media.is_empty());
    }

    #[test]
    fn normalizes_folded_message_ids_consistently() {
        let header = parse(66, b"Message-ID: <same@example.com>\r\n\r\n", false, false).unwrap();
        let body = parse(
            66,
            b"Message-ID: \r\n <same@example.com>\r\n\r\nHello",
            false,
            true,
        )
        .unwrap();
        assert_eq!(header.message_id, "same@example.com");
        assert_eq!(header.message_id, body.message_id);
        assert_eq!(
            normalize_message_id(" <same@example.com> "),
            header.message_id
        );
        assert_ne!(
            normalize_message_id("<other@example.com>"),
            header.message_id
        );
    }

    mod mailparse_reference {
        use super::super::{normalize_message_id, unsubscribe};
        use crate::models::{InlineMedia, Message};
        use anyhow::Result;
        use base64::Engine;
        use mailparse::{MailHeaderMap, ParsedMail};

        pub fn parse(
            uid: u32,
            bytes: &[u8],
            is_read: bool,
            body_loaded: bool,
            inline: bool,
        ) -> Result<Message> {
            let mail = mailparse::parse_mail(bytes)?;
            let header = |name| mail.headers.get_first_value(name).unwrap_or_default();
            let date = header("Date");
            let references = format!("{} {}", header("References"), header("In-Reply-To"));
            let mut message = Message {
                uid,
                message_id: normalize_message_id(&header("Message-ID")).to_string(),
                subject: header("Subject"),
                sender: header("From"),
                reply_to: header("Reply-To"),
                recipients: header("To"),
                cc: header("Cc"),
                in_reply_to: {
                    let value = header("In-Reply-To");
                    let id = normalize_message_id(&value);
                    (!id.is_empty()).then(|| id.to_owned())
                },
                timestamp: mailparse::dateparse(&date).unwrap_or_default(),
                date,
                references: references
                    .split_whitespace()
                    .map(|s| s.trim_matches(['<', '>']).to_string())
                    .collect(),
                is_read,
                body_loaded,
                unsubscribe: unsubscribe(
                    &header("List-Unsubscribe"),
                    &header("List-Unsubscribe-Post"),
                ),
                ..Default::default()
            };
            if body_loaded {
                message.inline_media_loaded = inline;
                bodies(&mail, &mut message, inline)?;
                message.calendar_events = crate::models::calendar::events(&message);
                message.tickets = crate::models::ticket::parse(&crate::models::html::Html::new(
                    &message.body_html,
                ));
            }
            Ok(message)
        }

        fn bodies(mail: &ParsedMail<'_>, message: &mut Message, inline: bool) -> Result<()> {
            if inline
                && matches!(
                    mail.ctype.mimetype.as_str(),
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                )
            {
                let content_id = mail
                    .headers
                    .get_first_value("Content-ID")
                    .unwrap_or_default();
                let content_id = content_id
                    .trim()
                    .trim_matches(['<', '>'])
                    .to_ascii_lowercase();
                if !content_id.is_empty() {
                    let bytes = mail.get_body_raw()?;
                    let current: usize = message
                        .inline_media
                        .iter()
                        .map(|part| part.data.len())
                        .sum();
                    if current + bytes.len() * 4 / 3 <= 8 * 1024 * 1024 {
                        message.inline_media.push(InlineMedia {
                            content_id,
                            mime: mail.ctype.mimetype.clone(),
                            data: base64::engine::general_purpose::STANDARD.encode(bytes),
                        });
                    }
                }
            }
            let mut calendar_rendered = false;
            if mail.ctype.mimetype == "text/calendar"
                || (mail.ctype.mimetype == "application/ics")
                || mail
                    .ctype
                    .params
                    .get("name")
                    .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"))
                || mail
                    .get_content_disposition()
                    .params
                    .get("filename")
                    .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"))
            {
                let events = crate::models::calendar::parse_ical(&mail.get_body()?);
                calendar_rendered = !events.is_empty();
                message.calendar_events.extend(events);
            }
            if let Some(name) = crate::models::attachment::name(mail) {
                message.attachments.push(name);
                message
                    .attachment_details
                    .push(crate::models::attachment::Details {
                        mime: mail.ctype.mimetype.clone(),
                        size: mail.get_body_raw()?.len() as u64,
                        calendar_rendered: Some(calendar_rendered),
                    });
                return Ok(());
            }
            if !mail.subparts.is_empty() {
                for part in &mail.subparts {
                    bodies(part, message, inline)?;
                }
            } else if mail.ctype.mimetype == "text/html" {
                message.body_html.push_str(&mail.get_body()?);
            } else if mail.ctype.mimetype == "text/plain" {
                if !message.body_text.is_empty() {
                    message.body_text.push('\n');
                }
                message.body_text.push_str(&mail.get_body()?);
            }
            Ok(())
        }
    }

    fn assert_matches_mailparse(label: &str, raw: &[u8]) {
        let serialize = |parsed: Result<Message>| {
            parsed
                .map(|message| serde_json::to_string(&message).unwrap())
                .map_err(|error| format!("{error:#}"))
        };
        for (body_loaded, inline) in [(false, false), (true, false), (true, true)] {
            assert_eq!(
                serialize(parse_inner(5, raw, true, body_loaded, inline)),
                serialize(mailparse_reference::parse(
                    5,
                    raw,
                    true,
                    body_loaded,
                    inline
                )),
                "{label} (body_loaded: {body_loaded}, inline: {inline})"
            );
        }
    }

    #[test]
    fn matches_mailparse_on_unusual_messages() {
        for raw in [
            &b"Subject: caf\xe9 =?ISO-8859-1?Q?Gr=FC=DFe?=\r\nFrom: =?windows-1251?B?z/Do4uXy?= <a@example.com>\r\nDate: Thu, 8 Oct 2026 13:00:00 +0200\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain; charset=koi8-r\r\nContent-Transfer-Encoding: 8bit\r\n\r\n\xf0\xd2\xc9\xd7\xc5\xd4\r\n--x\r\nContent-Type: text/html; charset=windows-1251\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n<b>=CF=F0=E8=E2=E5=F2</b>=\r\n\r\n--x\r\nContent-Type: application/pdf; name=a.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\nJSVFT0YK\r\n--x\r\nContent-Type: image/png\r\nContent-ID: <Logo>\r\nContent-Transfer-Encoding: base64\r\n\r\naGVs bG8=\r\n--x--\r\n"[..],
            b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Disposition: attachment; filename=bad.bin\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8\r\n--x--\r\n",
            b"Content-Type: multipart/related; boundary=x\r\n\r\n--x\r\nContent-Type: image/gif\r\nContent-ID: <bad>\r\nContent-Transfer-Encoding: base64\r\n\r\nR0lGOD!h\r\n--x--\r\n",
            b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/calendar\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nBEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20261002T120000Z\r\nSUMMARY:Lunch =E2=82=AC\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n--x--\r\n",
            b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n Overhang: x\r\n\r\nbody\r\n--x--\r\n",
        ] {
            assert_matches_mailparse(&String::from_utf8_lossy(raw), raw);
        }
    }

    #[test]
    #[ignore = "Parity check: set BREVLADA_CORPUS to a directory of .eml files"]
    fn matches_mailparse_across_corpus() {
        let corpus = std::env::var("BREVLADA_CORPUS").unwrap();
        let mut count = 0;
        for entry in std::fs::read_dir(corpus).unwrap() {
            let path = entry.unwrap().path();
            assert_matches_mailparse(&path.display().to_string(), &std::fs::read(&path).unwrap());
            count += 1;
        }
        println!("{count} messages match");
    }
}
