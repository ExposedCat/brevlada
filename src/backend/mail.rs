use super::{accounts, parser};
use crate::models::{Account, Message};
use anyhow::{Context, Result, bail};
use imap::{Authenticator, Session};
use native_tls::{TlsConnector, TlsStream};
use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedMailbox {
    folder: String,
    uid_validity: Option<u32>,
    writable: bool,
}

#[derive(Default)]
pub(super) struct SessionState {
    selected: Option<SelectedMailbox>,
    condstore: Option<bool>,
}

impl SessionState {
    fn same_folder(left: &str, right: &str) -> bool {
        left == right || (left.eq_ignore_ascii_case("INBOX") && right.eq_ignore_ascii_case("INBOX"))
    }

    pub(super) fn invalidate(&mut self) {
        self.selected = None;
    }

    pub(super) fn record_selected(
        &mut self,
        folder: &str,
        uid_validity: Option<u32>,
        writable: bool,
    ) {
        self.selected = Some(SelectedMailbox {
            folder: folder.to_owned(),
            uid_validity,
            writable,
        });
    }

    pub(super) fn select_fresh<T: Read + Write>(
        &mut self,
        session: &mut Session<T>,
        folder: &str,
    ) -> Result<imap::types::Mailbox> {
        self.selected = None;
        let mailbox = session.select(folder)?;
        self.record_selected(folder, mailbox.uid_validity, true);
        Ok(mailbox)
    }

    pub(super) fn ensure_selected<T: Read + Write>(
        &mut self,
        session: &mut Session<T>,
        folder: &str,
        writable: bool,
        expected_validity: Option<u32>,
        mismatch_error: &str,
    ) -> Result<Option<u32>> {
        if let Some(current) = &self.selected
            && Self::same_folder(&current.folder, folder)
            && (!writable || current.writable)
            && (expected_validity.is_none() || current.uid_validity == expected_validity)
        {
            return Ok(current.uid_validity);
        }
        self.selected = None;
        let mailbox = if writable {
            session.select(folder)?
        } else {
            session.examine(folder)?
        };
        self.record_selected(folder, mailbox.uid_validity, writable);
        anyhow::ensure!(
            expected_validity.is_none() || mailbox.uid_validity == expected_validity,
            "{mismatch_error}"
        );
        Ok(mailbox.uid_validity)
    }

    pub(super) fn supports_condstore<T: Read + Write>(
        &mut self,
        session: &mut Session<T>,
    ) -> Result<bool> {
        if let Some(supported) = self.condstore {
            return Ok(supported);
        }
        let supported = session.capabilities()?.has_str("CONDSTORE");
        self.condstore = Some(supported);
        Ok(supported)
    }
}

pub struct Mail {
    pub(super) session: Session<TlsStream<TcpStream>>,
    socket: TcpStream,
    pub(super) drafts_folder: Option<String>,
    pub(super) state: SessionState,
}

struct OAuth(String);
impl Authenticator for OAuth {
    type Response = String;
    fn process(&self, challenge: &[u8]) -> String {
        if challenge.is_empty() {
            self.0.clone()
        } else {
            String::new()
        }
    }
}

impl Mail {
    pub fn connect(account: &Account) -> Result<Self> {
        Self::connect_with(account, |_| Ok(()))
    }

    pub fn cancellation_socket(&self) -> Result<TcpStream> {
        Ok(self.socket.try_clone()?)
    }

    pub fn connect_with(
        account: &Account,
        mut watch: impl FnMut(TcpStream) -> Result<()>,
    ) -> Result<Self> {
        if !account.ssl && !account.tls {
            bail!("This account needs SSL or STARTTLS enabled in Online Accounts");
        }
        let addresses = (account.host.as_str(), account.port).to_socket_addrs()?;
        let mut stream = None;
        for address in addresses {
            if let Ok(socket) = TcpStream::connect_timeout(&address, Duration::from_secs(15)) {
                stream = Some(socket);
                break;
            }
        }
        let socket = stream.context("Could not connect to the mail server")?;
        let _ = socket.set_nodelay(true);
        socket.set_read_timeout(Some(Duration::from_secs(30)))?;
        socket.set_write_timeout(Some(Duration::from_secs(30)))?;
        let cancellation = socket.try_clone()?;
        watch(socket.try_clone()?)?;
        let tls = TlsConnector::new()?;
        let client = if account.ssl {
            let mut client = imap::Client::new(tls.connect(&account.host, socket)?);
            client.read_greeting()?;
            client
        } else {
            let mut client = imap::Client::new(socket);
            client.read_greeting()?;
            client.secure(&account.host, &tls)?
        };
        let session = if account.oauth2 {
            let token = accounts::token(account)?;
            client
                .authenticate(
                    "XOAUTH2",
                    &OAuth(format!(
                        "user={}\x01auth=Bearer {}\x01\x01",
                        account.username, token
                    )),
                )
                .map_err(|(error, _)| error)?
        } else {
            client
                .login(&account.username, accounts::password(account)?)
                .map_err(|(error, _)| error)?
        };
        Ok(Self {
            session,
            socket: cancellation,
            drafts_folder: None,
            state: SessionState::default(),
        })
    }

    pub fn folders(&mut self) -> Result<Vec<String>> {
        let folders = self.session.list(None, Some("*"))?;
        let mut names: Vec<String> = folders
            .iter()
            .filter(|f| {
                !f.attributes()
                    .contains(&imap::types::NameAttribute::NoSelect)
            })
            .map(|f| f.name().to_string())
            .collect();
        names.sort();
        Ok(names)
    }

    pub fn has_unread(&mut self, folder: &str) -> Result<bool> {
        has_unread(&mut self.session, folder)
    }

    pub fn delivery_uids(
        &mut self,
        folder: &str,
        validity: Option<u32>,
        sender: &str,
        order: &str,
    ) -> Result<Vec<u32>> {
        let query = delivery_query(sender, order)?;
        self.state.ensure_selected(
            &mut self.session,
            folder,
            false,
            validity,
            "Mailbox changed while searching delivery updates",
        )?;
        let mut uids: Vec<_> = self.session.uid_search(query)?.into_iter().collect();
        uids.sort_unstable();
        Ok(uids)
    }

    pub(crate) fn body_with_validity(
        &mut self,
        folder: &str,
        uid: u32,
        validity: Option<u32>,
        inline: bool,
    ) -> Result<Message> {
        self.body_with_validity_hint(folder, uid, validity, inline, None)
    }

    pub(crate) fn body_with_validity_hint(
        &mut self,
        folder: &str,
        uid: u32,
        validity: Option<u32>,
        inline: bool,
        size_hint: Option<u32>,
    ) -> Result<Message> {
        let uid_validity = self.state.ensure_selected(
            &mut self.session,
            folder,
            true,
            validity,
            "Mailbox changed while loading message",
        )?;
        super::mail_body::fetch_one(
            &mut self.session,
            folder,
            self.drafts_folder.as_deref(),
            uid_validity,
            uid,
            inline,
            size_hint,
        )
    }

    pub(super) fn cached_bodies(
        &mut self,
        folder: &str,
        validity: u32,
        uids: &[u32],
    ) -> Result<Vec<Message>> {
        let uid_validity = self.state.ensure_selected(
            &mut self.session,
            folder,
            false,
            Some(validity),
            "Mailbox changed while loading message",
        )?;
        super::mail_body::fetch_batch(
            &mut self.session,
            folder,
            self.drafts_folder.as_deref(),
            uid_validity,
            uids,
            false,
        )
    }

    pub fn header_with_validity(
        &mut self,
        folder: &str,
        uid: u32,
        validity: Option<u32>,
    ) -> Result<Message> {
        self.state.ensure_selected(
            &mut self.session,
            folder,
            false,
            validity,
            "Mailbox changed while loading unsubscribe headers",
        )?;
        let query = format!("(UID FLAGS {})", super::mail_headers::HEADER_FIELDS_QUERY);
        let fetched = self.session.uid_fetch(uid.to_string(), query)?;
        let item = fetched
            .iter()
            .find(|item| item.uid == Some(uid) && item.header().is_some())
            .context("Message is no longer on the server")?;
        parser::parse(
            uid,
            item.header().context("Missing message headers")?,
            item.flags().contains(&imap::types::Flag::Seen),
            false,
        )
    }

    pub fn mark_read(&mut self, folder: &str, uid: u32, validity: Option<u32>) -> Result<()> {
        self.state.ensure_selected(
            &mut self.session,
            folder,
            true,
            validity,
            "Mailbox changed while marking message read",
        )?;
        self.session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Seen)")?;
        Ok(())
    }

    pub(crate) fn mark_answered(
        &mut self,
        folder: &str,
        uid: u32,
        validity: Option<u32>,
    ) -> Result<()> {
        self.state.ensure_selected(
            &mut self.session,
            folder,
            true,
            validity,
            "Mailbox changed while marking message answered",
        )?;
        self.session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Answered)")?;
        Ok(())
    }

    pub(crate) fn folder_details(&mut self, include_counts: bool) -> Result<Vec<FolderInfo>> {
        folder_details(&mut self.session, include_counts)
    }

    pub(crate) fn create_folder(&mut self, name: &str) -> Result<()> {
        anyhow::ensure!(
            !name.trim().is_empty() && !name.chars().any(char::is_control),
            "Invalid folder name"
        );
        self.session.create(name)?;
        Ok(())
    }

    pub(crate) fn rename_folder(&mut self, from: &str, to: &str) -> Result<()> {
        anyhow::ensure!(
            !from.trim().is_empty()
                && !to.trim().is_empty()
                && !from.chars().any(char::is_control)
                && !to.chars().any(char::is_control),
            "Invalid folder name"
        );
        self.state.invalidate();
        self.session.rename(from, to)?;
        Ok(())
    }

    pub(crate) fn delete_folder(&mut self, name: &str) -> Result<()> {
        anyhow::ensure!(
            !name.trim().is_empty() && !name.chars().any(char::is_control),
            "Invalid folder name"
        );
        anyhow::ensure!(
            !name.eq_ignore_ascii_case("INBOX"),
            "INBOX cannot be deleted"
        );
        self.state.invalidate();
        self.session.delete(name)?;
        Ok(())
    }

    pub(crate) fn copy_uids(
        &mut self,
        folder: &str,
        validity: Option<u32>,
        uids: &[u32],
        destination: &str,
    ) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        let folders = self.session.list(None, Some("*"))?;
        anyhow::ensure!(
            folders.iter().any(|item| {
                item.name() == destination
                    && !item
                        .attributes()
                        .contains(&imap::types::NameAttribute::NoSelect)
            }),
            "Destination folder is not selectable"
        );
        self.state.ensure_selected(
            &mut self.session,
            folder,
            false,
            validity,
            "Mailbox changed while copying messages",
        )?;
        let target = super::special_use::quoted(destination)?;
        for chunk in uids.chunks(200) {
            let sequence = chunk
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            self.session.uid_copy(&sequence, &target)?;
        }
        Ok(())
    }

    pub(crate) fn search_uids(&mut self, folder: &str, query: &str) -> Result<(u32, Vec<u32>)> {
        anyhow::ensure!(
            !query.trim().is_empty() && !query.chars().any(char::is_control),
            "Invalid IMAP search query"
        );
        let validity = self
            .state
            .ensure_selected(
                &mut self.session,
                folder,
                false,
                None,
                "Mailbox changed while searching",
            )?
            .context("Missing UIDVALIDITY")?;
        let mut uids: Vec<u32> = self.session.uid_search(query)?.into_iter().collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        Ok((validity, uids))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FolderInfo {
    pub name: String,
    pub role: Option<String>,
    pub total: Option<u32>,
    pub unread: Option<u32>,
}

fn folder_role(name: &str, attributes: &[imap::types::NameAttribute<'_>]) -> Option<String> {
    if name.eq_ignore_ascii_case("INBOX") {
        return Some("inbox".into());
    }
    for attribute in attributes {
        if let imap::types::NameAttribute::Custom(value) = attribute {
            let role = match value.to_ascii_lowercase().as_str() {
                "\\sent" => Some("sent"),
                "\\drafts" => Some("drafts"),
                "\\trash" => Some("trash"),
                "\\junk" => Some("spam"),
                "\\archive" => Some("archive"),
                "\\all" => Some("all"),
                "\\flagged" => Some("flagged"),
                "\\important" => Some("important"),
                _ => None,
            };
            if let Some(role) = role {
                return Some(role.into());
            }
        }
    }
    None
}

fn folder_counts<T: Read + Write>(
    session: &mut Session<T>,
    folder: &str,
) -> Result<(Option<u32>, Option<u32>)> {
    use imap::types::{StatusAttribute, UnsolicitedResponse};

    for _ in session.unsolicited_responses.try_iter() {}
    session.status(folder, "(MESSAGES UNSEEN)")?;
    let mut total = None;
    let mut unread = None;
    for response in session.unsolicited_responses.try_iter() {
        if let UnsolicitedResponse::Status {
            mailbox,
            attributes,
        } = response
            && (mailbox == folder
                || (mailbox.eq_ignore_ascii_case("INBOX") && folder.eq_ignore_ascii_case("INBOX")))
        {
            for attribute in attributes {
                match attribute {
                    StatusAttribute::Messages(value) => total = Some(value),
                    StatusAttribute::Unseen(value) => unread = Some(value),
                    _ => {}
                }
            }
        }
    }
    Ok((total, unread))
}

fn folder_details<T: Read + Write>(
    session: &mut Session<T>,
    include_counts: bool,
) -> Result<Vec<FolderInfo>> {
    let listed = session.list(None, Some("*"))?;
    let mut folders = Vec::new();
    for item in listed.iter() {
        if item
            .attributes()
            .contains(&imap::types::NameAttribute::NoSelect)
        {
            continue;
        }
        let name = item.name().to_owned();
        let role = folder_role(&name, item.attributes());
        folders.push(FolderInfo {
            name,
            role,
            total: None,
            unread: None,
        });
    }
    folders.sort_by(|a, b| a.name.cmp(&b.name));
    if include_counts {
        for folder in &mut folders {
            if let Ok((total, unread)) = folder_counts(session, &folder.name) {
                folder.total = total;
                folder.unread = unread;
            }
        }
    }
    Ok(folders)
}

impl Drop for Mail {
    fn drop(&mut self) {
        let _ = self.session.logout();
    }
}

fn has_unread<T: Read + Write>(session: &mut Session<T>, folder: &str) -> Result<bool> {
    use imap::types::{StatusAttribute, UnsolicitedResponse};

    // imap 2.4 routes STATUS attributes through unsolicited_responses; the
    // returned Mailbox.unseen is only populated by SELECT/EXAMINE response codes.
    // Discard earlier notifications so only this request can supply the count.
    for _ in session.unsolicited_responses.try_iter() {}
    session.status(folder, "(UNSEEN)")?;
    let mut count = None;
    for response in session.unsolicited_responses.try_iter() {
        if let UnsolicitedResponse::Status {
            mailbox,
            attributes,
        } = response
            && (mailbox == folder
                || (mailbox.eq_ignore_ascii_case("INBOX") && folder.eq_ignore_ascii_case("INBOX")))
        {
            for attribute in attributes {
                if let StatusAttribute::Unseen(value) = attribute {
                    count = Some(value);
                }
            }
        }
    }
    Ok(count.context("Mail server did not return an unread count for the requested folder")? > 0)
}

fn delivery_query(sender: &str, order: &str) -> Result<String> {
    let quote = |value: &str| -> Result<String> {
        anyhow::ensure!(
            !value.trim().is_empty() && !value.chars().any(char::is_control),
            "Invalid delivery search value"
        );
        Ok(format!(
            "\"{}\"",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        ))
    };
    Ok(format!("FROM {} TEXT {}", quote(sender)?, quote(order)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    #[test]
    fn delivery_search_quotes_values_and_rejects_missing_ids_and_controls() {
        assert_eq!(
            delivery_query("shop@example.com", "123").unwrap(),
            "FROM \"shop@example.com\" TEXT \"123\""
        );
        assert_eq!(
            delivery_query("shop@example.com", "a\"b\\c").unwrap(),
            "FROM \"shop@example.com\" TEXT \"a\\\"b\\\\c\""
        );
        for order in ["", "  ", "123\r\nALL"] {
            assert!(delivery_query("shop@example.com", order).is_err());
        }
    }

    #[derive(Debug)]
    struct MockStream(Cursor<Vec<u8>>);

    impl Read for MockStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Write for MockStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn session(responses: &str) -> Session<MockStream> {
        imap::Client::new(MockStream(Cursor::new(
            format!("a1 OK Logged in\r\n{responses}").into_bytes(),
        )))
        .login("fixture", "fixture")
        .unwrap()
    }

    #[test]
    fn reads_status_counts_from_the_imap_response_channel() {
        let mut session = session(
            "* STATUS INBOX (UNSEEN 3)\r\na2 OK STATUS completed\r\n\
             * STATUS INBOX (UNSEEN 0)\r\na3 OK STATUS completed\r\n",
        );
        assert!(has_unread(&mut session, "inbox").unwrap());
        assert!(!has_unread(&mut session, "INBOX").unwrap());
    }

    #[test]
    fn ignores_stale_counts_and_other_mailboxes() {
        let mut session = session(
            "* STATUS INBOX (UNSEEN 5)\r\na2 OK STATUS completed\r\n\
             * STATUS Other (UNSEEN 9)\r\n\
             * STATUS INBOX (MESSAGES 7)\r\na3 OK STATUS completed\r\n",
        );
        session.status("INBOX", "(UNSEEN)").unwrap();
        assert!(has_unread(&mut session, "INBOX").is_err());
    }

    #[derive(Debug)]
    struct RecordingStream {
        read: Cursor<Vec<u8>>,
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl Read for RecordingStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.read.read(buffer)
        }
    }

    impl Write for RecordingStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.written.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn caches_selected_mailbox_and_upgrades_read_only_to_read_write() {
        let responses = concat!(
            "a1 OK Logged in\r\n",
            "* 5 EXISTS\r\n* OK [UIDVALIDITY 7]\r\na2 OK [READ-ONLY] EXAMINE completed\r\n",
            "* 5 EXISTS\r\n* OK [UIDVALIDITY 7]\r\na3 OK [READ-WRITE] SELECT completed\r\n",
            "* 2 EXISTS\r\n* OK [UIDVALIDITY 9]\r\na4 OK [READ-ONLY] EXAMINE completed\r\n",
        );
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut session = imap::Client::new(RecordingStream {
            read: Cursor::new(responses.as_bytes().to_vec()),
            written: written.clone(),
        })
        .login("fixture", "fixture")
        .unwrap();
        let mut state = SessionState::default();
        assert_eq!(
            state
                .ensure_selected(&mut session, "INBOX", false, Some(7), "mismatch")
                .unwrap(),
            Some(7)
        );
        assert_eq!(
            state
                .ensure_selected(&mut session, "inbox", false, Some(7), "mismatch")
                .unwrap(),
            Some(7)
        );
        assert_eq!(
            state
                .ensure_selected(&mut session, "INBOX", true, Some(7), "mismatch")
                .unwrap(),
            Some(7)
        );
        assert_eq!(
            state
                .ensure_selected(&mut session, "INBOX", true, Some(7), "mismatch")
                .unwrap(),
            Some(7)
        );
        assert_eq!(
            state
                .ensure_selected(&mut session, "INBOX", false, Some(7), "mismatch")
                .unwrap(),
            Some(7)
        );
        assert_eq!(
            state
                .ensure_selected(&mut session, "Archive", false, Some(9), "mismatch")
                .unwrap(),
            Some(9)
        );
        let wire = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert_eq!(wire.matches("EXAMINE ").count(), 2);
        assert_eq!(wire.matches("SELECT ").count(), 1);
    }

    #[test]
    fn reads_folder_special_use_roles_and_optional_status_counts() {
        let mut session = session(concat!(
            "* LIST (\\HasNoChildren) \"/\" INBOX\r\n",
            "* LIST (\\Sent) \"/\" Sent\r\n",
            "* LIST (\\Noselect) \"/\" Container\r\n",
            "* LIST (\\Archive) \"/\" Archive\r\n",
            "a2 OK LIST completed\r\n",
            "* STATUS Archive (MESSAGES 42 UNSEEN 0)\r\na3 OK STATUS completed\r\n",
            "* STATUS INBOX (MESSAGES 10 UNSEEN 3)\r\na4 OK STATUS completed\r\n",
            "* STATUS Sent (MESSAGES 7 UNSEEN 0)\r\na5 OK STATUS completed\r\n",
        ));
        let folders = folder_details(&mut session, true).unwrap();
        assert_eq!(folders.len(), 3);
        assert_eq!(folders[0].name, "Archive");
        assert_eq!(folders[0].role.as_deref(), Some("archive"));
        assert_eq!(folders[0].total, Some(42));
        assert_eq!(folders[0].unread, Some(0));
        assert_eq!(folders[1].name, "INBOX");
        assert_eq!(folders[1].role.as_deref(), Some("inbox"));
        assert_eq!(folders[1].total, Some(10));
        assert_eq!(folders[1].unread, Some(3));
        assert_eq!(folders[2].name, "Sent");
        assert_eq!(folders[2].role.as_deref(), Some("sent"));
        assert_eq!(folders[2].total, Some(7));
    }
}
