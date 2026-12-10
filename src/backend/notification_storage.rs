use super::{
    Storage,
    messages::{self, Mailbox},
};
use crate::models::{Message, senders};
use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};

impl Storage {
    /// Read cached sender images on the mail worker, without delaying alerts
    /// for avatar downloads. Missing images and cache errors use the app icon.
    pub fn notification_icons(&self, messages: &[Message]) -> HashMap<String, Vec<u8>> {
        messages
            .iter()
            .map(senders::key)
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|sender| {
                let image = self.avatar(&sender).ok().flatten()?.image?;
                Some((sender, super::super::notification_icon::rounded(&image)?))
            })
            .collect()
    }

    pub fn notification_folders(&self) -> Result<Vec<(String, String, u32)>> {
        let mut statement = self.0.prepare(
            "SELECT DISTINCT account_id,folder,uid_validity FROM rust_notification_pending",
        )?;
        Ok(statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub(super) fn observe_notifications(
        transaction: &Transaction<'_>,
        mailbox: Mailbox,
        account: &str,
        folder: &str,
        validity: u32,
        previous: Option<u32>,
        flags: &[(u32, bool)],
    ) -> Result<()> {
        if !folder.eq_ignore_ascii_case("INBOX") {
            return Ok(());
        }
        let checkpoint: Option<(u32, u32)> = transaction.query_row(
            "SELECT uid_validity,last_uid FROM rust_notification_folders WHERE account_id=?1 AND folder=?2",
            params![account, folder], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let baseline = match checkpoint {
            Some((epoch, uid)) if epoch == validity => Some(uid),
            Some(_) => None,
            None if previous == Some(validity) => transaction.query_row(
                "SELECT max(uid) FROM rust_headers WHERE id BETWEEN ?1 AND ?2",
                params![mailbox.first(), mailbox.last()],
                |row| row.get::<_, Option<u32>>(0),
            )?,
            None => None,
        };
        let unread: HashSet<_> = flags
            .iter()
            .filter(|(_, unread)| *unread)
            .map(|(uid, _)| *uid)
            .collect();
        let pending: Vec<(u32, u32)> = {
            let mut statement = transaction.prepare(
                "SELECT uid_validity,uid FROM rust_notification_pending WHERE account_id=?1 AND folder=?2",
            )?;
            statement
                .query_map(params![account, folder], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?
        };
        for (epoch, uid) in pending {
            if epoch != validity || !unread.contains(&uid) {
                transaction.execute(
                    "DELETE FROM rust_notification_pending WHERE account_id=?1 AND folder=?2 AND uid_validity=?3 AND uid=?4",
                    params![account, folder, epoch, uid],
                )?;
            }
        }
        if let Some(baseline) = baseline {
            for uid in unread.iter().filter(|uid| **uid > baseline) {
                transaction.execute(
                    "INSERT OR IGNORE INTO rust_notification_pending VALUES (?1,?2,?3,?4)",
                    params![account, folder, validity, uid],
                )?;
            }
        }
        let last_uid = flags
            .iter()
            .map(|(uid, _)| *uid)
            .max()
            .unwrap_or(0)
            .max(baseline.unwrap_or(0));
        transaction.execute(
            "INSERT OR REPLACE INTO rust_notification_folders VALUES (?1,?2,?3,?4)",
            params![account, folder, validity, last_uid],
        )?;
        Ok(())
    }

    pub(super) fn observe_notifications_delta(
        transaction: &Transaction<'_>,
        mailbox: Mailbox,
        account: &str,
        folder: &str,
        validity: u32,
        changed: &[(u32, bool)],
    ) -> Result<()> {
        if !folder.eq_ignore_ascii_case("INBOX") {
            return Ok(());
        }
        let checkpoint: Option<(u32, u32)> = transaction
            .query_row(
                "SELECT uid_validity,last_uid FROM rust_notification_folders WHERE account_id=?1 AND folder=?2",
                params![account, folder],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let baseline = match checkpoint {
            Some((epoch, uid)) if epoch == validity => Some(uid),
            Some(_) => None,
            None => transaction.query_row(
                "SELECT max(uid) FROM rust_headers WHERE id BETWEEN ?1 AND ?2",
                params![mailbox.first(), mailbox.last()],
                |row| row.get::<_, Option<u32>>(0),
            )?,
        };
        for &(uid, unread) in changed {
            if !unread {
                transaction.execute(
                    "DELETE FROM rust_notification_pending WHERE account_id=?1 AND folder=?2 AND uid_validity=?3 AND uid=?4",
                    params![account, folder, validity, uid],
                )?;
            } else if let Some(baseline) = baseline
                && uid > baseline
            {
                transaction.execute(
                    "INSERT OR IGNORE INTO rust_notification_pending VALUES (?1,?2,?3,?4)",
                    params![account, folder, validity, uid],
                )?;
            }
        }
        let last_uid = changed
            .iter()
            .map(|(uid, _)| *uid)
            .max()
            .unwrap_or(0)
            .max(baseline.unwrap_or(0));
        transaction.execute(
            "INSERT OR REPLACE INTO rust_notification_folders VALUES (?1,?2,?3,?4)",
            params![account, folder, validity, last_uid],
        )?;
        Ok(())
    }

    pub fn expect_restored_messages(
        &mut self,
        account: &str,
        folder: &str,
        messages: &[Message],
    ) -> Result<()> {
        if !folder.eq_ignore_ascii_case("INBOX") {
            return Ok(());
        }
        self.write(|transaction| {
            for message in messages {
                transaction.execute(
                    "INSERT OR IGNORE INTO rust_notification_restored VALUES (?1,?2,?3,?4,?5,?6)",
                    params![
                        account,
                        folder,
                        message.message_id,
                        senders::key(message),
                        message.subject,
                        message.timestamp
                    ],
                )?;
            }
            Ok(())
        })
    }

    pub fn pending_notifications(
        &self,
        account: &str,
        folder: &str,
        validity: u32,
    ) -> Result<Vec<Message>> {
        let Some(mailbox) = Mailbox::find(&self.0, account, folder)? else {
            return Ok(Vec::new());
        };
        let mut statement = self.0.prepare(concat!(
            messages::select!(),
            " WHERE h.id IN (SELECT ?1 + n.uid FROM rust_notification_pending n
             JOIN rust_folders f ON f.account_id=n.account_id AND f.folder=n.folder
             AND f.uid_validity=n.uid_validity
             WHERE n.account_id=?2 AND n.folder=?3 AND n.uid_validity=?4)
             AND NOT h.is_read AND NOT h.is_draft
             AND NOT EXISTS (SELECT 1 FROM rust_notification_restored r
                 WHERE r.account_id=h.account_id AND r.folder=h.folder AND r.message_id=h.message_id
                 AND r.sender_key=h.sender_key AND r.subject=h.subject AND r.timestamp=h.timestamp)
             ORDER BY h.uid DESC"
        ))?;
        Ok(statement
            .query_map(
                params![mailbox.first(), account, folder, validity],
                messages::decode,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn acknowledge_notifications(
        &mut self,
        account: &str,
        folder: &str,
        validity: u32,
        uids: &[u32],
    ) -> Result<()> {
        let _write = self.1.lock()?;
        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for uid in uids {
            transaction.execute(
                "DELETE FROM rust_notification_pending WHERE account_id=?1 AND folder=?2 AND uid_validity=?3 AND uid=?4",
                params![account, folder, validity, uid],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mail_sync::Flags;

    #[test]
    fn notification_icons_reuse_normalized_cached_senders_and_ignore_misses() {
        use crate::backend::avatars::Source;

        let storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        storage
            .store_avatar(
                "alice@example.com",
                Source::Gravatar,
                Some(crate::components::avatars::PIXEL),
            )
            .unwrap();
        storage
            .store_avatar("bob@example.com", Source::None, None)
            .unwrap();
        let messages: Vec<_> = [
            "Alice <ALICE@example.com>",
            "Old Alice <alice@example.com>",
            "Bob <bob@example.com>",
            "Unknown <unknown@example.com>",
        ]
        .into_iter()
        .map(|sender| Message {
            sender: sender.into(),
            ..Message::default()
        })
        .collect();
        let icons = storage.notification_icons(&messages);
        assert_eq!(icons.len(), 1);
        assert!(icons.contains_key("alice@example.com"));
        assert_eq!(
            storage
                .avatar("alice@example.com")
                .unwrap()
                .unwrap()
                .image
                .as_deref(),
            Some(crate::components::avatars::PIXEL)
        );
        assert!(storage.notification_icons(&[]).is_empty());
    }

    fn flags(items: &[(u32, bool)]) -> Vec<Flags> {
        items
            .iter()
            .map(|(uid, read)| Flags {
                uid: *uid,
                read: *read,
                flagged: false,
                draft: false,
            })
            .collect()
    }

    fn headers(storage: &mut Storage, validity: u32, uids: &[u32]) {
        let messages: Vec<_> = uids
            .iter()
            .map(|uid| Message {
                uid: *uid,
                uid_validity: Some(validity),
                message_id: format!("message-{validity}-{uid}"),
                subject: format!("Subject {uid}"),
                ..Message::default()
            })
            .collect();
        storage
            .store_headers("account", "INBOX", validity, &messages)
            .unwrap();
    }

    #[test]
    fn undo_does_not_notify_even_if_background_sync_sees_restored_mail_first() {
        let mut storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        storage
            .inventory("account", "INBOX", 7, &flags(&[(1, false)]))
            .unwrap();
        headers(&mut storage, 7, &[1]);
        let original = storage.message("account", "INBOX", 1).unwrap().unwrap();
        storage
            .confirm_action(
                "account",
                "INBOX",
                std::slice::from_ref(&original),
                crate::models::sender_action::SenderAction::Archive,
            )
            .unwrap();
        storage
            .expect_restored_messages("account", "INBOX", std::slice::from_ref(&original))
            .unwrap();
        let restored = Message {
            uid: 91,
            ..original.clone()
        };
        let arrival = Message {
            uid: 92,
            message_id: "new-arrival".into(),
            ..original.clone()
        };
        let inventory = flags(&[(91, false), (92, false)]);
        storage
            .inventory("account", "INBOX", 7, &inventory)
            .unwrap();
        storage
            .store_headers("account", "INBOX", 7, &[restored.clone(), arrival.clone()])
            .unwrap();
        let pending = storage
            .pending_notifications("account", "INBOX", 7)
            .unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|message| message.uid)
                .collect::<Vec<_>>(),
            vec![92]
        );
        storage
            .confirm_restored("account", "INBOX", &restored)
            .unwrap();
        storage
            .inventory("account", "INBOX", 7, &inventory)
            .unwrap();
        assert_eq!(
            storage
                .pending_notifications("account", "INBOX", 7)
                .unwrap()
                .iter()
                .map(|message| message.uid)
                .collect::<Vec<_>>(),
            vec![92]
        );
        assert!(
            !storage
                .message("account", "INBOX", 91)
                .unwrap()
                .unwrap()
                .is_read
        );
    }

    #[test]
    fn incomplete_historical_cache_does_not_notify_but_offline_arrivals_do() {
        let mut storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        storage
            .inventory("account", "INBOX", 1, &flags(&[(1, false), (2, false)]))
            .unwrap();
        headers(&mut storage, 1, &[1]);
        assert!(
            storage
                .pending_notifications("account", "INBOX", 1)
                .unwrap()
                .is_empty()
        );
        let current = flags(&[(1, false), (2, false), (3, false), (4, true)]);
        storage.inventory("account", "INBOX", 1, &current).unwrap();
        headers(&mut storage, 1, &[2, 3]);
        assert_eq!(
            storage
                .pending_notifications("account", "INBOX", 1)
                .unwrap()
                .iter()
                .map(|message| message.uid)
                .collect::<Vec<_>>(),
            [3]
        );
        storage
            .acknowledge_notifications("account", "INBOX", 1, &[3])
            .unwrap();
        storage.inventory("account", "INBOX", 1, &current).unwrap();
        assert!(
            storage
                .pending_notifications("account", "INBOX", 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn upgrading_uses_existing_cache_as_baseline() {
        let mut storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        storage
            .0
            .execute("INSERT INTO rust_folders VALUES ('account','INBOX',1)", [])
            .unwrap();
        headers(&mut storage, 1, &[10]);
        storage
            .inventory(
                "account",
                "INBOX",
                1,
                &flags(&[(9, false), (10, false), (11, false)]),
            )
            .unwrap();
        headers(&mut storage, 1, &[9, 11]);
        assert_eq!(
            storage
                .pending_notifications("account", "INBOX", 1)
                .unwrap()[0]
                .uid,
            11
        );
        assert_eq!(
            storage
                .pending_notifications("account", "INBOX", 1)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn pending_arrivals_survive_restart_and_uid_resets_are_silent() {
        let directory = std::env::temp_dir().join(format!(
            "brevlada-notifications-{}",
            gtk::glib::uuid_string_random()
        ));
        let path = directory.join("emails.db");
        let mut storage = Storage::open(&path).unwrap();
        storage
            .inventory("account", "INBOX", 1, &flags(&[(1, false)]))
            .unwrap();
        headers(&mut storage, 1, &[1]);
        storage
            .inventory("account", "INBOX", 1, &flags(&[(1, false), (2, false)]))
            .unwrap();
        drop(storage);
        let mut storage = Storage::open(&path).unwrap();
        storage
            .inventory("account", "INBOX", 1, &flags(&[(1, false), (2, false)]))
            .unwrap();
        headers(&mut storage, 1, &[2]);
        assert_eq!(
            storage
                .pending_notifications("account", "INBOX", 1)
                .unwrap()[0]
                .uid,
            2
        );
        storage
            .inventory("account", "INBOX", 2, &flags(&[(1, false), (2, false)]))
            .unwrap();
        headers(&mut storage, 2, &[1, 2]);
        assert!(
            storage
                .pending_notifications("account", "INBOX", 2)
                .unwrap()
                .is_empty()
        );
        assert!(storage.notification_folders().unwrap().is_empty());
        drop(storage);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn read_and_removed_arrivals_are_discarded() {
        let mut storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        storage.inventory("account", "INBOX", 1, &[]).unwrap();
        storage
            .inventory("account", "INBOX", 1, &flags(&[(1, false), (2, false)]))
            .unwrap();
        headers(&mut storage, 1, &[1, 2]);
        storage
            .inventory("account", "INBOX", 1, &flags(&[(1, true)]))
            .unwrap();
        assert!(
            storage
                .pending_notifications("account", "INBOX", 1)
                .unwrap()
                .is_empty()
        );
        assert!(storage.notification_folders().unwrap().is_empty());
    }
}
