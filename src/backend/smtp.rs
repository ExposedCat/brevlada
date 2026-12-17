use super::accounts;
use crate::models::{Account, Draft, Message, SmtpSettings};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use mailparse::MailAddr;
use native_tls::TlsConnector;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

struct Client<S: Read + Write>(BufReader<S>);

impl<S: Read + Write> Client<S> {
    fn new(stream: S) -> Self {
        Self(BufReader::new(stream))
    }

    fn response(&mut self, expected: u16) -> Result<String> {
        let mut response = String::new();
        loop {
            let mut line = String::new();
            ensure!(
                self.0.read_line(&mut line)? != 0,
                "SMTP server closed the connection"
            );
            ensure!(line.len() >= 4, "Invalid SMTP response");
            let code = line[..3].parse::<u16>().context("Invalid SMTP status")?;
            response.push_str(&line);
            if line.as_bytes()[3] == b' ' {
                ensure!(
                    code == expected || (expected == 250 && code == 251),
                    "SMTP server: {}",
                    response.trim()
                );
                return Ok(response);
            }
            ensure!(line.as_bytes()[3] == b'-', "Invalid SMTP response");
        }
    }

    fn command(&mut self, line: &str, expected: u16) -> Result<String> {
        self.0.get_mut().write_all(line.as_bytes())?;
        self.0.get_mut().write_all(b"\r\n")?;
        self.0.get_mut().flush()?;
        self.response(expected)
    }

    fn write_data(&mut self, data: &str) -> Result<()> {
        for line in data.split("\r\n") {
            if line.starts_with('.') {
                self.0.get_mut().write_all(b".")?;
            }
            self.0.get_mut().write_all(line.as_bytes())?;
            self.0.get_mut().write_all(b"\r\n")?;
        }
        self.0.get_mut().write_all(b".\r\n")?;
        self.0.get_mut().flush()?;
        self.response(250)?;
        Ok(())
    }
}

pub fn send(account: &Account, draft: &Draft) -> Result<Message> {
    send_with_bcc(account, draft, "")
}

pub fn send_with_bcc(account: &Account, draft: &Draft, bcc: &str) -> Result<Message> {
    super::attachments::validate(&draft.attachments)?;
    let settings = account
        .smtp
        .as_ref()
        .context("Sending is unavailable for this account")?;
    ensure!(!settings.host.is_empty(), "SMTP server is not configured");
    ensure!(
        settings.ssl || settings.tls,
        "SMTP encryption is not enabled in Online Accounts"
    );
    let to = addresses(&draft.to)?;
    let cc = addresses(&draft.cc)?;
    let bcc = addresses(bcc)?;
    ensure!(
        !to.is_empty() || (!bcc.is_empty() && draft.to.trim().is_empty()),
        "Enter a recipient"
    );
    let from = addresses(&account.email)?;
    ensure!(from.len() == 1, "Account email address is invalid");
    ensure!(
        !draft.subject.trim().is_empty() && !draft.text.trim().is_empty(),
        "Enter a subject and message"
    );
    let message = message(account, draft, &to, &cc)?;
    let socket = (settings.host.as_str(), settings.port)
        .to_socket_addrs()?
        .find_map(|address| TcpStream::connect_timeout(&address, Duration::from_secs(15)).ok())
        .context("Could not connect to the SMTP server")?;
    socket.set_read_timeout(Some(Duration::from_secs(30)))?;
    socket.set_write_timeout(Some(Duration::from_secs(30)))?;
    let tls = TlsConnector::new()?;
    if settings.ssl {
        let mut client = Client::new(tls.connect(&settings.host, socket)?);
        client.response(220)?;
        deliver(
            &mut client,
            account,
            settings,
            &from[0],
            &to,
            &cc,
            &bcc,
            &message,
        )?;
    } else {
        let mut client = Client::new(socket);
        client.response(220)?;
        let greeting = client.command("EHLO localhost", 250)?;
        ensure!(
            greeting.to_ascii_uppercase().contains("STARTTLS"),
            "SMTP server does not support STARTTLS"
        );
        client.command("STARTTLS", 220)?;
        let stream = client.0.into_inner();
        let mut client = Client::new(tls.connect(&settings.host, stream)?);
        deliver(
            &mut client,
            account,
            settings,
            &from[0],
            &to,
            &cc,
            &bcc,
            &message,
        )?;
    }
    let message = super::parser::parse(0, message.as_bytes(), true, true)?;
    if let Err(error) =
        super::attachment_cache::remember_parts(&account.email, "", &message, &draft.attachments)
    {
        eprintln!("Could not remember sent attachment paths: {error}");
    }
    Ok(message)
}

#[allow(clippy::too_many_arguments)]
fn deliver<S: Read + Write>(
    client: &mut Client<S>,
    account: &Account,
    settings: &SmtpSettings,
    from: &str,
    to: &[String],
    cc: &[String],
    bcc: &[String],
    message: &str,
) -> Result<()> {
    client.command("EHLO localhost", 250)?;
    if settings.auth {
        let username = if settings.username.is_empty() {
            &account.email
        } else {
            &settings.username
        };
        if settings.xoauth2 {
            let token = accounts::token(account)?;
            let payload =
                STANDARD.encode(format!("user={username}\x01auth=Bearer {token}\x01\x01"));
            client.command(&format!("AUTH XOAUTH2 {payload}"), 235)?;
        } else {
            let password = accounts::smtp_password(account)?;
            if settings.plain {
                let payload = STANDARD.encode(format!("\0{username}\0{password}"));
                client.command(&format!("AUTH PLAIN {payload}"), 235)?;
            } else if settings.login {
                client.command("AUTH LOGIN", 334)?;
                client.command(&STANDARD.encode(username), 334)?;
                client.command(&STANDARD.encode(password), 235)?;
            } else {
                bail!("SMTP account has no supported authentication method");
            }
        }
    }
    client.command(&format!("MAIL FROM:<{from}>"), 250)?;
    for recipient in to.iter().chain(cc).chain(bcc) {
        client.command(&format!("RCPT TO:<{recipient}>"), 250)?;
    }
    client.command("DATA", 354)?;
    client.write_data(message)?;
    let _ = client.command("QUIT", 221);
    Ok(())
}

fn addresses(input: &str) -> Result<Vec<String>> {
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for address in mailparse::addrparse(input)
        .context("Invalid email address")?
        .iter()
    {
        match address {
            MailAddr::Single(single) => result.push(single.addr.clone()),
            MailAddr::Group(group) => {
                result.extend(group.addrs.iter().map(|item| item.addr.clone()))
            }
        }
    }
    for address in &result {
        ensure!(
            address.contains('@')
                && !address
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || "<>:,;".contains(c)),
            "Invalid email address: {address}"
        );
    }
    Ok(result)
}

fn encoded(value: &str) -> String {
    let mut words = Vec::new();
    let mut chunk = String::new();
    for character in value.chars() {
        if chunk.len() + character.len_utf8() > 42 {
            words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(&chunk)));
            chunk.clear();
        }
        chunk.push(character);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(chunk)));
    }
    words.join("\r\n ")
}

fn part(content_type: &str, body: &str) -> String {
    let mut result = format!(
        "Content-Type: {content_type}; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"
    );
    let encoded = STANDARD.encode(body);
    for line in encoded.as_bytes().chunks(76) {
        result.push_str(std::str::from_utf8(line).unwrap());
        result.push_str("\r\n");
    }
    result
}

pub(super) fn draft_message(account: &Account, draft: &Draft) -> Result<String> {
    ensure!(
        addresses(&account.email)?.len() == 1,
        "Account email address is invalid"
    );
    ensure!(
        !draft.to.contains(['\r', '\n']) && !draft.cc.contains(['\r', '\n']),
        "Invalid recipient headers"
    );
    // Drafts may contain unfinished addresses, or no recipients, subject or body.
    let cc = if draft.cc.is_empty() {
        Vec::new()
    } else {
        vec![draft.cc.clone()]
    };
    message(account, draft, std::slice::from_ref(&draft.to), &cc)
}

fn message(account: &Account, draft: &Draft, to: &[String], cc: &[String]) -> Result<String> {
    ensure!(!draft.subject.contains(['\r', '\n']), "Invalid subject");
    let from = &account.email;
    let sender = if account.name.trim().is_empty() {
        from.to_owned()
    } else {
        format!("{} <{from}>", encoded(&account.name))
    };
    let to_header = if to.is_empty() && cc.is_empty() {
        "undisclosed-recipients:;".to_owned()
    } else {
        to.join(", ")
    };
    let mut output = format!("From: {sender}\r\nTo: {to_header}\r\n");
    if !cc.is_empty() {
        output.push_str(&format!("Cc: {}\r\n", cc.join(", ")));
    }
    let domain = from
        .rsplit_once('@')
        .map(|(_, domain)| domain)
        .context("Account email address is invalid")?;
    output.push_str(&format!(
        "Subject: {}\r\nDate: {}\r\nMessage-ID: <{}.{}@{}>\r\nMIME-Version: 1.0\r\n",
        encoded(draft.subject.trim()),
        chrono::Utc::now().to_rfc2822(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
        std::process::id(),
        domain
    ));
    if let Some(reply) = &draft.in_reply_to {
        let reply = super::parser::normalize_message_id(reply);
        ensure!(valid_message_id(reply), "Invalid reply message ID");
        output.push_str(&format!("In-Reply-To: <{reply}>\r\n"));
    }
    if !draft.references.is_empty() {
        let mut references = Vec::new();
        for reference in &draft.references {
            let reference = super::parser::normalize_message_id(reference);
            ensure!(valid_message_id(reference), "Invalid referenced message ID");
            if !references.contains(&reference) {
                references.push(reference);
            }
        }
        output.push_str(&format!(
            "References: {}\r\n",
            references
                .iter()
                .map(|id| format!("<{id}>"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if let Some(html) = &draft.html {
        let boundary = format!(
            "brevlada-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        output.push_str(&format!(
            "Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n"
        ));
        output.push_str(&part("text/plain", &draft.text));
        output.push_str(&format!("--{boundary}\r\n"));
        output.push_str(&part("text/html", html));
        output.push_str(&format!("--{boundary}--\r\n"));
    } else {
        output.push_str(&part("text/plain", &draft.text));
    }
    if !draft.attachments.is_empty() {
        let boundary = format!(
            "brevlada-mixed-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let split = output
            .find("\r\nContent-Type:")
            .context("Missing message content type")?;
        let body = output[split + 2..].to_owned();
        output.truncate(split);
        output.push_str(&format!("\r\nContent-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n{body}"));
        for attachment in &draft.attachments {
            output.push_str(&format!("--{boundary}\r\n{attachment}"));
        }
        output.push_str(&format!("--{boundary}--\r\n"));
    }
    Ok(output)
}

fn valid_message_id(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "<>".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_reply_round_trips_with_thread_headers() {
        let account = Account {
            path: String::new(),
            email: "me@example.com".into(),
            name: "Me".into(),
            host: String::new(),
            username: String::new(),
            port: 993,
            ssl: true,
            tls: false,
            oauth2: false,
            smtp: None,
        };
        let draft = Draft {
            attachments_loaded: true,
            to: "other@example.com".into(),
            cc: String::new(),
            subject: "Re: topic".into(),
            text: "Reply".into(),
            html: Some("<p>Reply</p>".into()),
            attachments: Vec::new(),
            attachment_names: Vec::new(),
            removed_attachments: Vec::new(),
            attachment_source: None,
            in_reply_to: Some("incoming@example.com".into()),
            references: vec!["original@example.com".into(), "incoming@example.com".into()],
        };
        let bytes = message(&account, &draft, std::slice::from_ref(&draft.to), &[]).unwrap();
        let parsed = super::super::parser::parse(0, bytes.as_bytes(), true, true).unwrap();
        assert!(parsed.message_id.contains("@example.com"));
        assert!(
            parsed
                .references
                .contains(&"incoming@example.com".to_owned())
        );
        assert!(
            parsed
                .references
                .contains(&"original@example.com".to_owned())
        );
        assert_eq!(parsed.body_text.trim(), "Reply");
        assert_eq!(parsed.body_html.trim(), "<p>Reply</p>");

        let unfinished = Draft {
            to: "Other <unfinished".into(),
            cc: "Copy <copy@example.com>".into(),
            subject: String::new(),
            text: String::new(),
            attachments: vec!["Content-Type: application/octet-stream; name=report.bin\r\nContent-Disposition: attachment; filename=report.bin\r\nContent-Transfer-Encoding: base64\r\n\r\nAP8K\r\n".into()],
            ..draft
        };
        let raw = draft_message(&account, &unfinished).unwrap();
        let parsed = super::super::parser::parse(0, raw.as_bytes(), true, true).unwrap();
        assert_eq!(parsed.recipients, unfinished.to);
        assert!(parsed.subject.is_empty());
        assert!(parsed.body_text.trim().is_empty());
        assert_eq!(parsed.body_html.trim(), "<p>Reply</p>");
        assert_eq!(parsed.attachments, ["report.bin"]);
        assert_eq!(
            mailparse::parse_mail(raw.as_bytes()).unwrap().subparts[1]
                .get_body_raw()
                .unwrap(),
            [0, 255, 10]
        );
        assert!(parsed.references.contains(&"incoming@example.com".into()));
        use mailparse::MailHeaderMap;
        assert_eq!(
            mailparse::parse_mail(raw.as_bytes())
                .unwrap()
                .headers
                .get_first_value("Cc"),
            Some(unfinished.cc.clone())
        );
        let injection = Draft {
            to: "other@example.com\r\nBcc: hidden@example.com".into(),
            ..unfinished
        };
        assert!(draft_message(&account, &injection).is_err());
    }

    #[test]
    fn delivers_bcc_recipients_without_leaking_bcc_header() {
        use std::{
            io::Cursor,
            sync::{Arc, Mutex},
        };

        struct MockSmtp {
            read: Cursor<Vec<u8>>,
            written: Arc<Mutex<Vec<u8>>>,
        }
        impl Read for MockSmtp {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.read.read(buf)
            }
        }
        impl Write for MockSmtp {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.written.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let account = Account {
            path: String::new(),
            email: "me@example.com".into(),
            name: "Me".into(),
            host: String::new(),
            username: String::new(),
            port: 993,
            ssl: true,
            tls: false,
            oauth2: false,
            smtp: None,
        };
        let settings = SmtpSettings {
            host: "smtp.example.com".into(),
            port: 465,
            username: String::new(),
            ssl: true,
            tls: false,
            auth: false,
            login: false,
            plain: false,
            xoauth2: false,
        };
        let draft = Draft {
            attachments_loaded: true,
            to: "to@example.com".into(),
            cc: "cc@example.com".into(),
            subject: "Update".into(),
            text: "Hello team".into(),
            html: None,
            attachments: Vec::new(),
            attachment_names: Vec::new(),
            removed_attachments: Vec::new(),
            attachment_source: None,
            in_reply_to: None,
            references: Vec::new(),
        };
        let to = addresses(&draft.to).unwrap();
        let cc = addresses(&draft.cc).unwrap();
        let bcc = addresses("hidden1@example.com, hidden2@example.com").unwrap();
        let raw = message(&account, &draft, &to, &cc).unwrap();
        assert!(!raw.contains("hidden1@example.com"));
        assert!(!raw.contains("hidden2@example.com"));
        assert!(!raw.to_ascii_lowercase().contains("\r\nbcc:"));

        let written = Arc::new(Mutex::new(Vec::new()));
        let responses = "250 ok\r\n250 ok\r\n250 ok\r\n250 ok\r\n250 ok\r\n250 ok\r\n354 go\r\n250 sent\r\n221 bye\r\n";
        let mut client = Client::new(MockSmtp {
            read: Cursor::new(responses.as_bytes().to_vec()),
            written: written.clone(),
        });
        deliver(
            &mut client,
            &account,
            &settings,
            "me@example.com",
            &to,
            &cc,
            &bcc,
            &raw,
        )
        .unwrap();
        let wire = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(wire.contains("RCPT TO:<to@example.com>\r\n"));
        assert!(wire.contains("RCPT TO:<cc@example.com>\r\n"));
        assert!(wire.contains("RCPT TO:<hidden1@example.com>\r\n"));
        assert!(wire.contains("RCPT TO:<hidden2@example.com>\r\n"));

        let bcc_only = message(&account, &draft, &[], &[]).unwrap();
        assert!(bcc_only.contains("To: undisclosed-recipients:;\r\n"));
    }
}
