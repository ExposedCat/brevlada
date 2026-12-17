use super::mail::{Mail, SessionState};
use crate::models::Message;
use anyhow::{Context, Result};
use imap::types::{Flag, NameAttribute, StatusAttribute, UnsolicitedResponse};

pub struct Folders {
    pub all: Vec<String>,
    pub sync: Vec<String>,
    pub sent: Option<String>,
    pub drafts: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncCheckpoint {
    pub validity: u32,
    pub uid_next: Option<u32>,
    pub exists: u32,
    pub highest_modseq: u64,
}

#[derive(Debug)]
pub enum InventorySync {
    Unchanged {
        validity: u32,
        unread: bool,
    },
    Incremental {
        validity: u32,
        changed: Vec<Flags>,
        unread: bool,
        checkpoint: Option<SyncCheckpoint>,
    },
    Full {
        validity: u32,
        flags: Vec<Flags>,
        checkpoint: Option<SyncCheckpoint>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FolderStatus {
    messages: Option<u32>,
    uid_next: Option<u32>,
    uid_validity: Option<u32>,
    unseen: Option<u32>,
    highest_modseq: Option<u64>,
}

fn status_sync<T: std::io::Read + std::io::Write>(
    session: &mut imap::Session<T>,
    folder: &str,
) -> Result<FolderStatus> {
    for _ in session.unsolicited_responses.try_iter() {}
    session.status(
        folder,
        "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN HIGHESTMODSEQ)",
    )?;
    let mut status = FolderStatus::default();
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
                    StatusAttribute::Messages(value) => status.messages = Some(value),
                    StatusAttribute::UidNext(value) => status.uid_next = Some(value),
                    StatusAttribute::UidValidity(value) => status.uid_validity = Some(value),
                    StatusAttribute::Unseen(value) => status.unseen = Some(value),
                    StatusAttribute::HighestModSeq(value) => status.highest_modseq = Some(value),
                    StatusAttribute::Recent(_) => {}
                }
            }
        }
    }
    Ok(status)
}

fn parse_flags(
    fetched: &imap::types::ZeroCopy<Vec<imap::types::Fetch>>,
    folder: &str,
    drafts: Option<&str>,
) -> Result<Vec<Flags>> {
    fetched
        .iter()
        .filter(|item| item.uid.is_some())
        .map(|item| {
            Ok(Flags {
                uid: item.uid.context("Missing message UID")?,
                read: item.flags().contains(&Flag::Seen),
                flagged: item.flags().contains(&Flag::Flagged),
                draft: is_draft(folder, item.flags(), drafts),
            })
        })
        .collect()
}

pub(super) fn inventory_delta<T: std::io::Read + std::io::Write>(
    session: &mut imap::Session<T>,
    state: &mut SessionState,
    folder: &str,
    drafts: Option<&str>,
    previous: Option<SyncCheckpoint>,
) -> Result<InventorySync> {
    let condstore = state.supports_condstore(session).unwrap_or(false);
    let status = if condstore {
        status_sync(session, folder).ok()
    } else {
        None
    };
    if let (Some(prev), Some(st)) = (previous, status)
        && prev.highest_modseq > 0
        && let (Some(validity), Some(exists), Some(modseq)) =
            (st.uid_validity, st.messages, st.highest_modseq)
        && modseq > 0
        && validity == prev.validity
    {
        if exists == prev.exists
            && st.uid_next.is_some()
            && st.uid_next == prev.uid_next
            && modseq == prev.highest_modseq
        {
            return Ok(InventorySync::Unchanged {
                validity,
                unread: st.unseen.unwrap_or(0) > 0,
            });
        }
        if modseq > prev.highest_modseq
            && exists >= prev.exists
            && let (Some(prev_next), Some(curr_next)) = (prev.uid_next, st.uid_next)
            && curr_next >= prev_next
        {
            let selected = state.ensure_selected(
                session,
                folder,
                true,
                Some(validity),
                "Mailbox changed during incremental sync",
            );
            if selected.is_ok()
                && let Ok(fetched) = session.uid_fetch(
                    "1:*",
                    format!("(UID FLAGS) (CHANGEDSINCE {})", prev.highest_modseq),
                )
            {
                let changed = parse_flags(&fetched, folder, drafts)?;
                let arrivals = changed.iter().filter(|item| item.uid >= prev_next).count() as u32;
                if prev.exists.saturating_add(arrivals) == exists {
                    return Ok(InventorySync::Incremental {
                        validity,
                        changed,
                        unread: st.unseen.unwrap_or(0) > 0,
                        checkpoint: Some(SyncCheckpoint {
                            validity,
                            uid_next: st.uid_next,
                            exists,
                            highest_modseq: modseq,
                        }),
                    });
                }
            }
        }
    }
    let mailbox = state.select_fresh(session, folder)?;
    let validity = mailbox.uid_validity.context("Missing UIDVALIDITY")?;
    let flags = if mailbox.exists == 0 {
        Vec::new()
    } else {
        let fetched = session.uid_fetch("1:*", "(UID FLAGS)")?;
        parse_flags(&fetched, folder, drafts)?
    };
    let checkpoint = status.and_then(|st| {
        let modseq = st.highest_modseq.filter(|&m| m > 0)?;
        (st.uid_validity == Some(validity)
            && st.messages == Some(mailbox.exists)
            && st.uid_next == mailbox.uid_next)
            .then_some(SyncCheckpoint {
                validity,
                uid_next: mailbox.uid_next,
                exists: mailbox.exists,
                highest_modseq: modseq,
            })
    });
    Ok(InventorySync::Full {
        validity,
        flags,
        checkpoint,
    })
}

pub(super) fn inventory<T: std::io::Read + std::io::Write>(
    session: &mut imap::Session<T>,
    folder: &str,
    drafts: Option<&str>,
) -> Result<(u32, Vec<Flags>)> {
    let mailbox = session.select(folder)?;
    let validity = mailbox.uid_validity.context("Missing UIDVALIDITY")?;
    if mailbox.exists == 0 {
        return Ok((validity, Vec::new()));
    }
    let fetched = session.uid_fetch("1:*", "(UID FLAGS)")?;
    Ok((validity, parse_flags(&fetched, folder, drafts)?))
}

fn named_folder(folder: &str, names: &[&str]) -> bool {
    names.contains(
        &folder
            .rsplit(['/', '.'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
    )
}

fn has_special_use(attributes: &[NameAttribute<'_>], value: &str) -> bool {
    attributes.iter().any(|attribute| {
        matches!(attribute, NameAttribute::Custom(name) if name.eq_ignore_ascii_case(value))
    })
}

fn is_draft(folder: &str, flags: &[Flag<'_>], drafts: Option<&str>) -> bool {
    flags.contains(&Flag::Draft)
        || drafts == Some(folder)
        || named_folder(folder, &["draft", "drafts"])
}

pub(super) fn apply_flags(
    message: &mut Message,
    folder: &str,
    flags: &[Flag<'_>],
    drafts: Option<&str>,
) {
    message.is_flagged = flags.contains(&Flag::Flagged);
    message.is_spam = flags
        .iter()
        .any(|flag| matches!(flag, Flag::Custom(value) if value.eq_ignore_ascii_case("$Junk")))
        || named_folder(
            folder,
            &["spam", "junk", "junk mail", "junk e-mail", "bulk mail"],
        );
    message.is_draft = is_draft(folder, flags, drafts);
    ensure_draft_id(message, folder);
}

pub(super) fn ensure_draft_id(message: &mut Message, folder: &str) {
    if message.is_draft && message.message_id.is_empty() {
        // Some clients do not assign a Message-ID until the draft is sent.
        message.message_id = format!("brevlada-draft:{}:{}", folder, message.uid);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags {
    pub uid: u32,
    pub read: bool,
    pub flagged: bool,
    pub draft: bool,
}

impl Mail {
    pub fn sync_folders(&mut self) -> Result<Folders> {
        let listed = self.session.list(None, Some("*"))?;
        let special = |attribute: &str, names: &[&str]| {
            listed
                .iter()
                .filter(|folder| !folder.attributes().contains(&NameAttribute::NoSelect))
                .find(|folder| has_special_use(folder.attributes(), attribute))
                .or_else(|| {
                    listed
                        .iter()
                        .filter(|folder| !folder.attributes().contains(&NameAttribute::NoSelect))
                        .find(|folder| named_folder(folder.name(), names))
                })
                .map(|folder| folder.name().to_owned())
        };
        let sent = special(
            "\\Sent",
            &["sent", "sent mail", "sent items", "sent messages"],
        );
        let drafts = special("\\Drafts", &["draft", "drafts"]);
        self.drafts_folder = drafts.clone();
        let excluded: Vec<_> = listed
            .iter()
            .filter(|folder| excluded_folder(folder.name(), folder.attributes()))
            .map(|folder| (folder.name(), folder.delimiter()))
            .collect();
        let mut all = Vec::new();
        let mut sync = Vec::new();
        for folder in listed.iter() {
            if folder.attributes().contains(&NameAttribute::NoSelect) {
                continue;
            }
            let name = folder.name().to_owned();
            if !excluded.iter().any(|(parent, delimiter)| {
                name == *parent
                    || delimiter
                        .is_some_and(|delimiter| name.starts_with(&format!("{parent}{delimiter}")))
            }) {
                sync.push(name.clone());
            }
            all.push(name);
        }
        all.sort();
        sync.sort();
        Ok(Folders {
            all,
            sync,
            sent,
            drafts,
        })
    }

    pub fn inventory(&mut self, folder: &str) -> Result<(u32, Vec<Flags>)> {
        self.state.invalidate();
        let (validity, flags) =
            inventory(&mut self.session, folder, self.drafts_folder.as_deref())?;
        self.state.record_selected(folder, Some(validity), true);
        Ok((validity, flags))
    }

    pub fn inventory_delta(
        &mut self,
        folder: &str,
        previous: Option<SyncCheckpoint>,
    ) -> Result<InventorySync> {
        inventory_delta(
            &mut self.session,
            &mut self.state,
            folder,
            self.drafts_folder.as_deref(),
            previous,
        )
    }

    pub fn header_batch(
        &mut self,
        folder: &str,
        validity: u32,
        uids: &[u32],
    ) -> Result<Vec<Message>> {
        Ok(self
            .header_batch_with_sizes(folder, validity, uids)?
            .messages)
    }

    pub(crate) fn header_batch_with_sizes(
        &mut self,
        folder: &str,
        validity: u32,
        uids: &[u32],
    ) -> Result<super::mail_headers::HeaderBatch> {
        self.state.ensure_selected(
            &mut self.session,
            folder,
            false,
            Some(validity),
            "Mailbox changed during sync",
        )?;
        super::mail_headers::fetch_with_sizes(
            &mut self.session,
            folder,
            self.drafts_folder.as_deref(),
            validity,
            uids,
        )
    }
}

pub(super) fn excluded_folder(name: &str, attributes: &[NameAttribute<'_>]) -> bool {
    attributes.iter().any(|attribute| {
        matches!(attribute, NameAttribute::Custom(value)
        if value.eq_ignore_ascii_case("\\Trash") || value.eq_ignore_ascii_case("\\Junk"))
    }) || name.split(['/', '.']).any(|part| {
        matches!(
            part.to_lowercase().as_str(),
            "trash"
                | "spam"
                | "junk"
                | "junk e-mail"
                | "junk email"
                | "deleted items"
                | "deleted messages"
                | "bin"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::parser;

    #[test]
    fn recognizes_drafts_and_gives_idless_headers_a_stable_identity() {
        assert!(has_special_use(
            &[NameAttribute::from("\\drafts")],
            "\\Drafts"
        ));
        assert!(is_draft("Entwürfe", &[], Some("Entwürfe")));
        assert!(is_draft("Work", &[Flag::Draft], None));
        assert!(is_draft("[Gmail]/Drafts", &[], None));
        assert!(!is_draft("Drafts research", &[], None));
        let mut header = parser::parse(7, b"To: other@example.com\r\n\r\n", false, false).unwrap();
        apply_flags(&mut header, "Entwürfe", &[], Some("Entwürfe"));
        let mut body =
            parser::parse(7, b"To: other@example.com\r\n\r\nHello", false, true).unwrap();
        apply_flags(&mut body, "Entwürfe", &[Flag::Draft], None);
        assert!(header.is_draft);
        assert!(!header.message_id.is_empty());
        assert_eq!(header.message_id, body.message_id);
    }

    #[test]
    fn excludes_server_special_use_and_common_nested_names() {
        assert!(excluded_folder(
            "Papierkorb",
            &[NameAttribute::from("\\Trash")]
        ));
        assert!(excluded_folder(
            "Unwanted",
            &[NameAttribute::from("\\Junk")]
        ));
        assert!(excluded_folder("[Gmail]/Spam", &[]));
        assert!(excluded_folder("INBOX.Trash.Old", &[]));
        assert!(!excluded_folder("Work/Spam research", &[]));
        assert!(!excluded_folder("INBOX", &[]));
    }

    #[derive(Debug)]
    struct RecordingStream {
        read: std::io::Cursor<Vec<u8>>,
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl std::io::Read for RecordingStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.read.read(buf)
        }
    }

    impl std::io::Write for RecordingStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn mock_session(
        responses: &str,
    ) -> (
        imap::Session<RecordingStream>,
        std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    ) {
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let session = imap::Client::new(RecordingStream {
            read: std::io::Cursor::new(format!("a1 OK login\r\n{responses}").into_bytes()),
            written: written.clone(),
        })
        .login("u", "p")
        .unwrap();
        (session, written)
    }

    #[test]
    fn condstore_skips_fetch_when_unchanged_and_uses_changedsince_on_delta() {
        let responses = concat!(
            "* CAPABILITY IMAP4rev1 CONDSTORE\r\na2 OK CAPABILITY\r\n",
            "* STATUS INBOX (MESSAGES 10 UIDNEXT 11 UIDVALIDITY 7 UNSEEN 2 HIGHESTMODSEQ 500)\r\na3 OK STATUS\r\n",
            "* STATUS INBOX (MESSAGES 11 UIDNEXT 12 UIDVALIDITY 7 UNSEEN 3 HIGHESTMODSEQ 505)\r\na4 OK STATUS\r\n",
            "* 11 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n* OK [UIDNEXT 12]\r\na5 OK SELECT\r\n",
            "* 3 FETCH (UID 3 FLAGS (\\Seen) MODSEQ (504))\r\n* 11 FETCH (UID 11 FLAGS () MODSEQ (505))\r\na6 OK FETCH\r\n",
        );
        let (mut session, written) = mock_session(responses);
        let mut state = SessionState::default();
        let prev = SyncCheckpoint {
            validity: 7,
            uid_next: Some(11),
            exists: 10,
            highest_modseq: 500,
        };
        let first = inventory_delta(&mut session, &mut state, "INBOX", None, Some(prev)).unwrap();
        assert!(matches!(
            first,
            InventorySync::Unchanged {
                validity: 7,
                unread: true
            }
        ));
        let second = inventory_delta(&mut session, &mut state, "INBOX", None, Some(prev)).unwrap();
        let InventorySync::Incremental {
            validity,
            changed,
            unread,
            checkpoint,
        } = second
        else {
            panic!("Expected incremental CONDSTORE sync");
        };
        assert_eq!(validity, 7);
        assert!(unread);
        assert_eq!(changed.len(), 2);
        assert_eq!(changed[0].uid, 3);
        assert!(changed[0].read);
        assert_eq!(changed[1].uid, 11);
        assert!(!changed[1].read);
        assert_eq!(checkpoint.unwrap().highest_modseq, 505);
        let wire = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(wire.contains("CHANGEDSINCE 500"));
        assert!(!wire.contains("UID FETCH 1:* (UID FLAGS)\r\n"));
    }

    #[test]
    fn condstore_falls_back_to_full_inventory_when_expunge_detected() {
        let responses = concat!(
            "* CAPABILITY IMAP4rev1 CONDSTORE\r\na2 OK CAPABILITY\r\n",
            "* STATUS INBOX (MESSAGES 10 UIDNEXT 12 UIDVALIDITY 7 UNSEEN 1 HIGHESTMODSEQ 505)\r\na3 OK STATUS\r\n",
            "* 10 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n* OK [UIDNEXT 12]\r\na4 OK SELECT\r\n",
            "* 10 FETCH (UID 11 FLAGS () MODSEQ (505))\r\na5 OK FETCH\r\n",
            "* 10 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n* OK [UIDNEXT 12]\r\na6 OK SELECT\r\n",
            "* 1 FETCH (UID 2 FLAGS (\\Seen))\r\n* 2 FETCH (UID 11 FLAGS ())\r\na7 OK FETCH\r\n",
        );
        let (mut session, _) = mock_session(responses);
        let mut state = SessionState::default();
        let prev = SyncCheckpoint {
            validity: 7,
            uid_next: Some(11),
            exists: 10,
            highest_modseq: 500,
        };
        // 1 new message (uid 11) + 1 expunged old message -> exists stayed 10 instead of 11!
        let outcome = inventory_delta(&mut session, &mut state, "INBOX", None, Some(prev)).unwrap();
        let InventorySync::Full {
            validity,
            flags,
            checkpoint,
        } = outcome
        else {
            panic!("Expected full fallback when expunge detected");
        };
        assert_eq!(validity, 7);
        assert_eq!(flags.len(), 2);
        assert_eq!(checkpoint.unwrap().highest_modseq, 505);
    }

    #[test]
    fn non_condstore_server_uses_full_inventory() {
        let responses = concat!(
            "* CAPABILITY IMAP4rev1 UIDPLUS\r\na2 OK CAPABILITY\r\n",
            "* 1 EXISTS\r\n* OK [UIDVALIDITY 4]\r\na3 OK SELECT\r\n",
            "* 1 FETCH (UID 9 FLAGS (\\Seen))\r\na4 OK FETCH\r\n",
        );
        let (mut session, _) = mock_session(responses);
        let mut state = SessionState::default();
        let outcome = inventory_delta(&mut session, &mut state, "INBOX", None, None).unwrap();
        let InventorySync::Full {
            validity,
            flags,
            checkpoint,
        } = outcome
        else {
            panic!("Expected full inventory");
        };
        assert_eq!(validity, 4);
        assert_eq!(flags.len(), 1);
        assert_eq!(checkpoint, None);
    }
}
