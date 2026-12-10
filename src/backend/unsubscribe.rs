use super::worker::{Command, Event};
use super::{connections::Connections, parser::normalize_message_id, smtp, storage::Storage};
use crate::models::{Account, Draft};
use anyhow::{Context, Result, bail, ensure};
use std::{path::PathBuf, sync::mpsc};

pub enum Outcome {
    Open(String),
    Done,
}

pub fn start(
    path: PathBuf,
    requests: mpsc::Receiver<Command>,
    events: async_channel::Sender<Event>,
) {
    std::thread::spawn(move || {
        let mut connections = Connections::default();
        let mut storage = None;
        while let Ok(command) = requests.recv() {
            let Command::Unsubscribe {
                account,
                folder,
                uid,
                message_id,
            } = command
            else {
                unreachable!("unsubscribe worker only accepts unsubscribe requests")
            };
            let result = (|| {
                if storage.is_none() {
                    storage = Some(Storage::open(&path)?);
                }
                execute(
                    &account,
                    &folder,
                    uid,
                    &message_id,
                    storage.as_ref().unwrap(),
                    &mut connections,
                )
            })()
            .map_err(|error| error.to_string());
            if events
                .send_blocking(Event::Unsubscribe {
                    account: account.email,
                    folder,
                    uid,
                    message_id,
                    result,
                })
                .is_err()
            {
                break;
            }
        }
    });
}

pub fn execute(
    account: &Account,
    folder: &str,
    uid: u32,
    message_id: &str,
    storage: &Storage,
    connections: &mut Connections,
) -> Result<Outcome> {
    let message = storage
        .message(&account.email, folder, uid)?
        .context("Message is no longer cached")?;
    ensure!(
        normalize_message_id(&message.message_id) == normalize_message_id(message_id),
        "The mailbox changed. Reload the folder."
    );
    let mut unsubscribe = message
        .unsubscribe
        .context("No unsubscribe link in this message")?;
    if unsubscribe.one_click.is_none() {
        let validity = storage.validity(&account.email, folder)?;
        let header = connections.execute(account, |mail| {
            mail.header_with_validity(folder, uid, validity)
        })?;
        ensure!(
            normalize_message_id(&header.message_id) == normalize_message_id(message_id),
            "The mailbox changed. Reload the folder."
        );
        storage.store_unsubscribe(&account.email, folder, validity, &header)?;
        unsubscribe = header
            .unsubscribe
            .context("No unsubscribe link in this message")?;
    }
    if unsubscribe.one_click == Some(true) {
        match super::http::unsubscribe(&unsubscribe.url)? {
            super::http::UnsubscribeResponse::Done => Ok(Outcome::Done),
            super::http::UnsubscribeResponse::UseBrowser => Ok(Outcome::Open(unsubscribe.url)),
        }
    } else if is_mailto(&unsubscribe.url) {
        let draft = mailto_draft(&unsubscribe.url)?;
        smtp::send(account, &draft)?;
        Ok(Outcome::Done)
    } else {
        Ok(Outcome::Open(unsubscribe.url))
    }
}

fn is_mailto(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
}

fn percent_decode(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            ensure!(
                index + 2 < bytes.len(),
                "Invalid escape in unsubscribe address"
            );
            let high = char::from(bytes[index + 1])
                .to_digit(16)
                .context("Invalid escape in unsubscribe address")?;
            let low = char::from(bytes[index + 2])
                .to_digit(16)
                .context("Invalid escape in unsubscribe address")?;
            decoded.push((high << 4 | low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).context("Invalid UTF-8 in unsubscribe address")
}

fn mailto_draft(url: &str) -> Result<Draft> {
    ensure!(is_mailto(url), "Expected a mailto unsubscribe address");
    let (raw_to, query) = url[7..].split_once('?').unwrap_or((&url[7..], ""));
    let mut to = percent_decode(raw_to)?;
    let mut cc = String::new();
    let mut subject = String::new();
    let mut body = String::new();
    for field in query.split('&').filter(|field| !field.is_empty()) {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        let value = percent_decode(value)?;
        match percent_decode(key)?.to_ascii_lowercase().as_str() {
            "to" => {
                if !to.is_empty() && !value.is_empty() {
                    to.push(',');
                }
                to.push_str(&value);
            }
            "cc" => cc = value,
            "subject" => subject = value,
            "body" => body = value,
            _ => {}
        }
    }
    if [&to, &cc, &subject]
        .iter()
        .any(|field| field.contains(['\r', '\n', '\0']))
    {
        bail!("Unsubscribe address contains invalid line breaks");
    }
    ensure!(!to.trim().is_empty(), "Missing unsubscribe recipient");
    if subject.trim().is_empty() {
        subject = "Unsubscribe".into();
    }
    if body.trim().is_empty() {
        body = "Unsubscribe".into();
    }
    Ok(Draft {
        attachments_loaded: true,
        to,
        cc,
        subject,
        text: body,
        html: None,
        attachments: Vec::new(),
        attachment_names: Vec::new(),
        removed_attachments: Vec::new(),
        attachment_source: None,
        in_reply_to: None,
        references: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Message;

    #[test]
    fn opens_https_get_links_handles_mailto_via_smtp_and_rejects_replaced_messages() {
        let account = Account {
            path: String::new(),
            email: "a@example.org".into(),
            name: String::new(),
            host: String::new(),
            username: String::new(),
            port: 993,
            ssl: true,
            tls: false,
            oauth2: false,
            smtp: None,
        };
        let storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        let raw =
            b"Message-ID: <same>\r\nList-Unsubscribe: <https://example.org/preferences>\r\n\r\n";
        let message = super::super::parser::parse(2, raw, false, false).unwrap();
        storage.store("a@example.org", "INBOX", &message).unwrap();
        let result = execute(
            &account,
            "INBOX",
            2,
            "same",
            &storage,
            &mut Connections::default(),
        )
        .unwrap();
        assert!(matches!(result, Outcome::Open(link) if link == "https://example.org/preferences"));
        storage
            .store(
                "a@example.org",
                "INBOX",
                &Message {
                    message_id: "different".into(),
                    ..message
                },
            )
            .unwrap();
        assert!(
            execute(
                &account,
                "INBOX",
                2,
                "same",
                &storage,
                &mut Connections::default(),
            )
            .is_err()
        );

        let mailto_raw = b"Message-ID: <mail>\r\nList-Unsubscribe: <mailto:unsubscribe@unsub.spmta.com?subject=unsubscribe:token%7Cabc>\r\n\r\n";
        let mailto_msg = super::super::parser::parse(3, mailto_raw, false, false).unwrap();
        storage
            .store("a@example.org", "INBOX", &mailto_msg)
            .unwrap();
        let err = execute(
            &account,
            "INBOX",
            3,
            "mail",
            &storage,
            &mut Connections::default(),
        )
        .err()
        .expect("mailto unsubscribe must send via SMTP instead of opening composer");
        assert!(err.to_string().contains("Sending is unavailable"));
    }

    #[test]
    fn parses_mailto_unsubscribe_into_background_draft_with_defaults() {
        let draft = mailto_draft(
            "mailto:unsubscribe+1@unsub.spmta.com?subject=unsubscribe%3A4b7ohsU~%7CeyAicmNwdCI%3D",
        )
        .unwrap();
        assert_eq!(draft.to, "unsubscribe+1@unsub.spmta.com");
        assert_eq!(draft.subject, "unsubscribe:4b7ohsU~|eyAicmNwdCI=");
        assert_eq!(draft.text, "Unsubscribe");

        let bare = mailto_draft("mailto:leave@example.org").unwrap();
        assert_eq!(bare.to, "leave@example.org");
        assert_eq!(bare.subject, "Unsubscribe");
        assert_eq!(bare.text, "Unsubscribe");

        assert!(mailto_draft("mailto:leave@example.org?subject=bad%0D%0Aheader").is_err());
        assert!(mailto_draft("mailto:?subject=nobody").is_err());
    }
}
