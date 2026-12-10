use super::{mail::Mail, mail_body, mime, parser};
use crate::models::{Account, Message, attachment};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use imap_proto::types::{MessageSection, SectionPath};

pub const MAX_BYTES: usize = 20 * 1024 * 1024;

pub fn validate(parts: &[String]) -> Result<()> {
    let mut total = 0;
    for part in parts {
        total += mailparse::parse_mail(part.as_bytes())?
            .get_body_raw()?
            .len();
        ensure!(
            total <= MAX_BYTES,
            "Attachments exceed the 20 MB total limit"
        );
    }
    Ok(())
}

pub fn encode(name: &str, mime: &str, bytes: &[u8]) -> Result<String> {
    ensure!(
        bytes.len() <= MAX_BYTES,
        "Attachments must be smaller than 20 MB"
    );
    ensure!(
        mime.contains('/')
            && mime
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/!#$&^_.+-".contains(&c)),
        "Invalid attachment content type"
    );
    let name = attachment::safe_name(name);
    let mut part = format!("Content-Type: {mime}\r\nContent-Disposition: attachment;\r\n");
    let encoded: Vec<String> = name.bytes().map(|byte| format!("%{byte:02X}")).collect();
    for (index, chunk) in encoded.chunks(18).enumerate() {
        if index > 0 {
            part.push_str(";\r\n");
        }
        part.push_str(&format!(
            " filename*{index}*={}{value}",
            if index == 0 { "UTF-8''" } else { "" },
            value = chunk.concat()
        ));
    }
    part.push_str("\r\nContent-Transfer-Encoding: base64\r\n\r\n");
    let encoded = STANDARD.encode(bytes);
    for line in encoded.as_bytes().chunks(76) {
        part.push_str(std::str::from_utf8(line)?);
        part.push_str("\r\n");
    }
    Ok(part)
}

pub fn download(
    account: &Account,
    folder: &str,
    message: &Message,
    index: usize,
) -> Result<Vec<u8>> {
    let mut mail = Mail::connect(account)?;
    let folder = if folder.is_empty() {
        mail.sync_folders()?
            .sent
            .context("This account has no Sent folder")?
    } else {
        folder.to_owned()
    };
    let mailbox = mail.session.examine(&folder)?;
    ensure!(
        message.uid_validity.is_none() || mailbox.uid_validity == message.uid_validity,
        "Mailbox changed; reload the message"
    );
    let uid = if message.uid == 0 {
        ensure!(
            !message.message_id.is_empty() && !message.message_id.chars().any(char::is_control),
            "Message identity is unavailable"
        );
        let id = message
            .message_id
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let found = mail
            .session
            .uid_search(format!("HEADER Message-ID \"{id}\""))?;
        ensure!(
            found.len() == 1,
            "Sent message is missing or ambiguous; refresh the Sent folder"
        );
        *found.iter().next().unwrap()
    } else {
        message.uid
    };
    if let Some(bytes) = download_part(&mut mail.session, uid, message, index)? {
        return Ok(bytes);
    }
    let fetched = mail
        .session
        .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")?;
    let raw = fetched
        .iter()
        .find(|item| item.uid == Some(uid))
        .and_then(|item| item.body())
        .context("Message is no longer on the server")?;
    decode(message, raw, index)
}

fn download_part<T: std::io::Read + std::io::Write>(
    session: &mut imap::Session<T>,
    uid: u32,
    message: &Message,
    index: usize,
) -> Result<Option<Vec<u8>>> {
    let probe = session.uid_fetch(
        uid.to_string(),
        "(UID BODYSTRUCTURE BODY.PEEK[HEADER.FIELDS (Message-ID)])",
    )?;
    let Some(item) = probe.iter().find(|item| item.uid == Some(uid)) else {
        return Ok(None);
    };
    let (Some(bs), Some(hdr)) = (item.bodystructure(), item.header()) else {
        return Ok(None);
    };
    let header = parser::parse(message.uid, hdr, true, false)?;
    ensure!(
        header.message_id == message.message_id,
        "Message changed; reload it before saving attachments"
    );
    let Some(part) = mail_body::find_attachment_part(bs, index) else {
        return Ok(None);
    };
    let section_str = mail_body::format_section(&part.section);
    let query = match &part.name {
        mail_body::NameSource::Literal(name) => {
            if Some(name) != message.attachments.get(index) {
                return Ok(None);
            }
            format!("(UID BODY.PEEK[{section_str}])")
        }
        mail_body::NameSource::MimeHeader(_) => {
            format!("(UID BODY.PEEK[{section_str}.MIME] BODY.PEEK[{section_str}])")
        }
    };
    let fetched = session.uid_fetch(uid.to_string(), query)?;
    let Some(body_item) = fetched.iter().find(|item| item.uid == Some(uid)) else {
        return Ok(None);
    };
    if let mail_body::NameSource::MimeHeader(section) = &part.name {
        let Some(mime_bytes) = body_item.section(&SectionPath::Part(
            section.clone(),
            Some(MessageSection::Mime),
        )) else {
            return Ok(None);
        };
        if mail_body::resolve_name_from_mime(mime_bytes)?.as_ref() != message.attachments.get(index)
        {
            return Ok(None);
        }
    }
    let Some(raw) = body_item.section(&SectionPath::Part(part.section, None)) else {
        return Ok(None);
    };
    Ok(Some(
        mime::decode_transfer(part.encoding.as_label(), raw)?.into_owned(),
    ))
}

fn decode(message: &Message, raw: &[u8], index: usize) -> Result<Vec<u8>> {
    let header = parser::parse(message.uid, raw, true, false)?;
    ensure!(
        header.message_id == message.message_id,
        "Message changed; reload it before saving attachments"
    );
    let parsed = mailparse::parse_mail(raw)?;
    let mut parts = Vec::new();
    collect(&parsed, &mut parts);
    let part = parts
        .get(index)
        .context("Attachment is no longer available")?;
    ensure!(
        attachment::name(part).as_ref() == message.attachments.get(index),
        "Attachment changed; reload the message"
    );
    Ok(part.get_body_raw()?)
}

fn collect<'a, 'b>(
    mail: &'b mailparse::ParsedMail<'a>,
    parts: &mut Vec<&'b mailparse::ParsedMail<'a>>,
) {
    if attachment::name(mail).is_some() {
        parts.push(mail);
    } else {
        for child in &mail.subparts {
            collect(child, parts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_unicode_names_and_binary_data_without_injecting_headers() {
        let name = "résumé \"東京\".bin";
        let raw = encode(name, "application/octet-stream", &[0, 255, 13, 10]).unwrap();
        let parsed = mailparse::parse_mail(raw.as_bytes()).unwrap();
        assert_eq!(attachment::name(&parsed).as_deref(), Some(name));
        assert_eq!(parsed.get_body_raw().unwrap(), [0, 255, 13, 10]);
        let raw = encode("../../evil\r\nBcc: test.txt", "text/plain", b"hello").unwrap();
        let parsed = mailparse::parse_mail(raw.as_bytes()).unwrap();
        assert_eq!(attachment::name(&parsed).unwrap(), "evilBcc: test.txt");
        assert!(encode("test", "text/plain\r\nBcc: bad", b"").is_err());
    }

    #[test]
    fn downloads_duplicate_names_by_position_and_refuses_changed_messages() {
        let first = encode("report.bin", "application/octet-stream", &[0, 255]).unwrap();
        let second = encode("report.bin", "application/octet-stream", &[13, 10]).unwrap();
        let raw = format!(
            "Message-ID: <test@example.com>\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nHello\r\n--x\r\n{first}--x\r\n{second}--x--\r\n"
        );
        let mut message = parser::parse(42, raw.as_bytes(), false, true).unwrap();
        assert_eq!(decode(&message, raw.as_bytes(), 0).unwrap(), [0, 255]);
        assert_eq!(decode(&message, raw.as_bytes(), 1).unwrap(), [13, 10]);
        assert!(decode(&message, raw.as_bytes(), 2).is_err());
        message.attachments[0] = "changed.bin".into();
        assert!(decode(&message, raw.as_bytes(), 0).is_err());
        message.message_id = "other@example.com".into();
        assert!(decode(&message, raw.as_bytes(), 1).is_err());
    }

    #[test]
    fn downloads_single_attachment_section_via_bodystructure_skipping_siblings() {
        use std::{
            io::{self, Cursor, Read, Write},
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

        let hdr = "Message-ID: <multi@example.com>\r\n\r\n";
        let payload = "SGVsbG8=";
        let responses = format!(
            "a1 OK login\r\n\
             * 1 FETCH (UID 42 BODYSTRUCTURE (\
              (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 5 1)\
              (\"APPLICATION\" \"PDF\" NIL NIL NIL \"BASE64\" 10000000 NIL (\"ATTACHMENT\" (\"FILENAME\" \"huge.pdf\")))\
              (\"TEXT\" \"PLAIN\" NIL NIL NIL \"BASE64\" 8 NIL (\"ATTACHMENT\" (\"FILENAME\" \"note.txt\"))) \
              \"MIXED\") BODY[HEADER.FIELDS (Message-ID)] {{{hdr_len}}}\r\n{hdr})\r\n\
             a2 OK probe\r\n\
             * 1 FETCH (UID 42 BODY[3] {{{p_len}}}\r\n{payload})\r\n\
             a3 OK part\r\n",
            hdr_len = hdr.len(),
            p_len = payload.len(),
        );
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut session = imap::Client::new(RecordingStream {
            read: Cursor::new(responses.into_bytes()),
            written: written.clone(),
        })
        .login("u", "p")
        .unwrap();
        let message = Message {
            uid: 42,
            message_id: "multi@example.com".into(),
            attachments: vec!["huge.pdf".into(), "note.txt".into()],
            ..Default::default()
        };
        let bytes = download_part(&mut session, 42, &message, 1)
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"Hello");
        let wire = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(wire.contains("BODY.PEEK[3]"));
        assert!(!wire.contains("BODY.PEEK[2]"));
        assert!(!wire.contains("BODY.PEEK[]"));
    }
}
