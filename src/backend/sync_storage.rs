use super::{
    Storage,
    messages::{self, Mailbox},
};
use crate::{
    backend::{
        mail_sync::{Flags, SyncCheckpoint},
        parser::normalize_message_id,
    },
    models::Message,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;

impl Storage {
    pub fn uncached_uids(&self, account: &str, folder: &str) -> Result<Vec<u32>> {
        let mut statement = self.0.prepare_cached(
            "SELECT uid FROM rust_headers WHERE account_id=?1 AND folder=?2 AND NOT body_loaded
             ORDER BY timestamp DESC, uid DESC",
        )?;
        Ok(statement
            .query_map(params![account, folder], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    #[cfg(test)]
    pub fn messages(&self, account: &str, folder: &str) -> Result<Vec<Message>> {
        self.messages_with_limit(account, folder, crate::theme::MESSAGE_LIMIT)
    }

    #[cfg(test)]
    pub fn messages_with_limit(
        &self,
        account: &str,
        folder: &str,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let mut statement = self.0.prepare(concat!(
            messages::select!(),
            " WHERE h.account_id=?1 AND h.folder=?2
             ORDER BY h.timestamp DESC, h.uid DESC LIMIT ?3"
        ))?;
        Ok(statement
            .query_map(params![account, folder, limit as i64], messages::decode)?
            .collect::<rusqlite::Result<_>>()?)
    }

    #[cfg(test)]
    pub fn sender_page(
        &self,
        account: &str,
        folder: &str,
        sender: &str,
        before: Option<(i64, u32)>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        self.correspondent_page(account, folder, sender, before, limit, &Default::default())
    }

    #[cfg(test)]
    pub fn recipient_page(
        &self,
        account: &str,
        folder: &str,
        recipient: &str,
        before: Option<(i64, u32)>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        self.correspondent_page(
            account,
            folder,
            recipient,
            before,
            limit,
            &crate::models::senders::Correspondence {
                outgoing: true,
                ..Default::default()
            },
        )
    }

    pub fn correspondent_page(
        &self,
        account: &str,
        folder: &str,
        recipient: &str,
        before: Option<(i64, u32)>,
        limit: usize,
        scope: &crate::models::senders::Correspondence,
    ) -> Result<Vec<Message>> {
        let (timestamp, uid) = before
            .map(|(timestamp, uid)| (timestamp, i64::from(uid)))
            .unwrap_or((i64::MAX, i64::MAX));
        let decode_page_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Message> {
            let mut message = messages::decode(row)?;
            message.inline_media_loaded = false;
            let has_body_row: bool = row.get(29)?;
            if has_body_row {
                if message.tickets.is_empty() {
                    message.tickets = messages::json_vec(row, 31)?;
                }
                if message.body_loaded {
                    if message.parcels.is_empty() {
                        message.parcels = messages::json_vec(row, 32)?;
                    }
                    if message.receipts.is_empty() {
                        message.receipts = messages::json_vec(row, 33)?;
                    }
                    if !message.calendar_events.is_empty() || message.body_html.contains("Event") {
                        let html = crate::models::html::Html::new(&message.body_html);
                        message.calendar_events =
                            crate::models::calendar::events_in(&message, &html);
                    }
                }
                let html_text = row.get_ref(30)?.as_str()?;
                if message.body_loaded
                    || !message.body_text.is_empty()
                    || !message.body_html.is_empty()
                {
                    message.list_preview = Some(
                        if !message.is_draft
                            && !message.calendar_events.is_empty()
                            && message
                                .calendar_events
                                .iter()
                                .all(|event| event.method.as_deref() == Some("REPLY"))
                        {
                            String::new()
                        } else if !message.body_html.is_empty() {
                            crate::components::preview::short_text(html_text)
                        } else {
                            crate::components::preview::short_text(&message.body_text)
                        },
                    );
                }
                message.remote_media = Some(crate::components::html::has_remote_media(&message));
                message.display_prepared = true;
            } else {
                message.prepare_display();
            }
            Ok(message)
        };
        let mut page = Vec::new();
        if !scope.outgoing && scope.own.is_empty() {
            let mut statement = self.0.prepare_cached(concat!(
                "SELECT ",
                messages::columns!(),
                ", coalesce(b.body_text, ''), coalesce(b.body_html, ''), '[]', \
                 b.id IS NOT NULL, coalesce(b.html_text, ''), coalesce(b.html_tickets, '[]'), \
                 coalesce(i.parcel_data, '[]'), coalesce(i.receipt_data, '[]') \
                 FROM rust_headers h \
                 LEFT JOIN rust_bodies b ON b.id=h.id \
                 LEFT JOIN rust_message_items i ON i.header_id=h.id \
                 WHERE h.account_id=?1 AND h.folder=?2 AND h.sender_key=?3 \
                 AND (h.timestamp, h.uid) < (?4, ?5) \
                 ORDER BY h.timestamp DESC, h.uid DESC LIMIT ?6"
            ))?;
            page = statement
                .query_map(
                    params![account, folder, recipient, timestamp, uid, limit as i64],
                    decode_page_row,
                )?
                .collect::<rusqlite::Result<_>>()?;
        } else if !scope.outgoing {
            let mut keys: Vec<&str> = Vec::with_capacity(scope.own.len() + 1);
            keys.push(recipient);
            for own in &scope.own {
                if own != recipient {
                    keys.push(own.as_str());
                }
            }
            let mut candidates = self.0.prepare_cached(
                "SELECT id, sender_key, recipients FROM rust_headers
                 WHERE account_id=?1 AND folder=?2
                 AND sender_key IN (SELECT value FROM json_each(?5))
                 AND (timestamp, uid) < (?3, ?4)
                 ORDER BY timestamp DESC, uid DESC",
            )?;
            let mut rows = candidates.query(params![
                account,
                folder,
                timestamp,
                uid,
                serde_json::to_string(&keys)?
            ])?;
            let mut statement = self.0.prepare_cached(concat!(
                "SELECT ",
                messages::columns!(),
                ", coalesce(b.body_text, ''), coalesce(b.body_html, ''), '[]', \
                 b.id IS NOT NULL, coalesce(b.html_text, ''), coalesce(b.html_tickets, '[]'), \
                 coalesce(i.parcel_data, '[]'), coalesce(i.receipt_data, '[]') \
                 FROM rust_headers h \
                 LEFT JOIN rust_bodies b ON b.id=h.id \
                 LEFT JOIN rust_message_items i ON i.header_id=h.id \
                 WHERE h.id=?1"
            ))?;
            while page.len() < limit
                && let Some(row) = rows.next()?
            {
                let sender_key = row.get_ref(1)?.as_str()?;
                let matched = if scope.own.contains(sender_key) {
                    crate::models::senders::has_recipient(row.get_ref(2)?.as_str()?, recipient)
                } else {
                    sender_key == recipient
                };
                if matched {
                    let id: i64 = row.get(0)?;
                    page.push(statement.query_row([id], decode_page_row)?);
                }
            }
        } else {
            let mut candidates = self.0.prepare_cached(
                "SELECT id, recipients FROM rust_headers
                 WHERE account_id=?1 AND folder=?2
                 AND (timestamp, uid) < (?3, ?4)
                 ORDER BY timestamp DESC, uid DESC",
            )?;
            let mut rows = candidates.query(params![account, folder, timestamp, uid])?;
            let mut statement = self.0.prepare_cached(concat!(
                "SELECT ",
                messages::columns!(),
                ", coalesce(b.body_text, ''), coalesce(b.body_html, ''), '[]', \
                 b.id IS NOT NULL, coalesce(b.html_text, ''), coalesce(b.html_tickets, '[]'), \
                 coalesce(i.parcel_data, '[]'), coalesce(i.receipt_data, '[]') \
                 FROM rust_headers h \
                 LEFT JOIN rust_bodies b ON b.id=h.id \
                 LEFT JOIN rust_message_items i ON i.header_id=h.id \
                 WHERE h.id=?1"
            ))?;
            while page.len() < limit
                && let Some(row) = rows.next()?
            {
                if crate::models::senders::has_recipient(row.get_ref(1)?.as_str()?, recipient) {
                    let id: i64 = row.get(0)?;
                    page.push(statement.query_row([id], decode_page_row)?);
                }
            }
        }
        Ok(page)
    }

    pub fn pending_bodies(
        &self,
        account: &str,
        folder: &str,
        before: Option<(i64, u32)>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let mut statement = self.0.prepare_cached(concat!(
            messages::select!("'', '', coalesce(b.inline_media, '[]')"),
            " WHERE h.account_id=?1 AND h.folder=?2 AND NOT h.body_loaded
             AND (?3 IS NULL OR (h.timestamp, h.uid) < (?3, ?4))
             ORDER BY h.timestamp DESC, h.uid DESC LIMIT ?5"
        ))?;
        let rows = statement.query_map(
            params![
                account,
                folder,
                before.map(|b| b.0),
                before.map(|b| b.1),
                limit as i64
            ],
            |row| {
                let mut message = messages::decode(row)?;
                message.attachments.clear();
                message.calendar_events.clear();
                message.tickets.clear();
                Ok(message)
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn validity(&self, account: &str, folder: &str) -> Result<Option<u32>> {
        Self::folder_validity(&self.0, account, folder)
    }

    pub fn folder_sync(&self, account: &str, folder: &str) -> Result<Option<SyncCheckpoint>> {
        Ok(self
            .0
            .prepare_cached(
                "SELECT s.uid_validity, s.uid_next, s.exists_count, s.highest_modseq
                 FROM rust_folder_sync s
                 JOIN rust_folders f ON f.account_id=s.account_id AND f.folder=s.folder
                 WHERE s.account_id=?1 AND s.folder=?2
                 AND s.headers_complete=1 AND f.uid_validity=s.uid_validity
                 AND NOT EXISTS (
                     SELECT 1 FROM rust_removed_messages r
                     WHERE r.account_id=s.account_id AND r.folder=s.folder
                     AND r.uid_validity=s.uid_validity
                 )",
            )?
            .query_row(params![account, folder], |row| {
                let modseq: i64 = row.get(3)?;
                Ok(SyncCheckpoint {
                    validity: row.get(0)?,
                    uid_next: row.get(1)?,
                    exists: row.get(2)?,
                    highest_modseq: modseq as u64,
                })
            })
            .optional()?)
    }

    pub fn store_folder_sync(
        &mut self,
        account: &str,
        folder: &str,
        checkpoint: SyncCheckpoint,
        headers_complete: bool,
    ) -> Result<()> {
        self.write(|transaction| {
            transaction.execute(
                "INSERT OR REPLACE INTO rust_folder_sync VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    account,
                    folder,
                    checkpoint.validity,
                    checkpoint.uid_next,
                    checkpoint.exists,
                    checkpoint.highest_modseq as i64,
                    headers_complete
                ],
            )?;
            Ok(())
        })
    }

    pub fn mark_folder_sync_complete(
        &mut self,
        account: &str,
        folder: &str,
        validity: u32,
    ) -> Result<()> {
        self.write(|transaction| {
            transaction.execute(
                "UPDATE rust_folder_sync SET headers_complete=1
                 WHERE account_id=?1 AND folder=?2 AND uid_validity=?3",
                params![account, folder, validity],
            )?;
            Ok(())
        })
    }

    pub fn live_uids(&self, account: &str, folder: &str) -> Result<Vec<u32>> {
        let Some(mailbox) = self.mailbox(account, folder)? else {
            return Ok(Vec::new());
        };
        let mut statement = self
            .0
            .prepare_cached("SELECT uid FROM rust_headers WHERE id BETWEEN ?1 AND ?2")?;
        Ok(statement
            .query_map(params![mailbox.first(), mailbox.last()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn inventory_incremental(
        &mut self,
        account: &str,
        folder: &str,
        validity: u32,
        changed: &[Flags],
        unread: bool,
        snapshot_revision: i64,
    ) -> Result<Vec<u32>> {
        let missing = self.write(|transaction| {
            let revision = Self::next_read_revision(transaction)?;
            let mailbox = Mailbox::ensure(transaction, account, folder)?;
            ensure!(
                Self::folder_validity(transaction, account, folder)? == Some(validity),
                "Mailbox changed during incremental sync"
            );
            let reads = Self::reads_since(
                transaction,
                mailbox,
                account,
                folder,
                validity,
                snapshot_revision,
            )?;
            let starred = Self::flags_since(
                transaction,
                mailbox,
                account,
                folder,
                validity,
                snapshot_revision,
            )?;
            let read = |item: &Flags| reads.get(&item.uid).copied().unwrap_or(item.read);
            let removed = Self::removed_in(transaction, account, folder, validity)?;
            Self::observe_notifications_delta(
                transaction,
                mailbox,
                account,
                folder,
                validity,
                &changed
                    .iter()
                    .filter(|item| !removed.contains(&item.uid))
                    .map(|item| (item.uid, !read(item) && !item.draft))
                    .collect::<Vec<_>>(),
            )?;
            let mut update = transaction.prepare_cached(
                "UPDATE rust_headers SET is_read=?2, is_flagged=?3, is_draft=?4, read_revision=?5,
                 flag_revision=?5 WHERE id=?1",
            )?;
            let mut missing = Vec::new();
            for item in changed.iter().filter(|item| !removed.contains(&item.uid)) {
                let updated = update.execute(params![
                    mailbox.id(item.uid),
                    read(item),
                    starred.get(&item.uid).copied().unwrap_or(item.flagged),
                    item.draft,
                    revision
                ])?;
                if updated == 0 {
                    missing.push(item.uid);
                }
            }
            transaction.execute(
                "INSERT OR REPLACE INTO rust_unread VALUES (?1,?2,?3)",
                params![account, folder, unread],
            )?;
            Ok(missing)
        })?;
        let mut missing = missing;
        missing.sort_unstable_by(|a, b| b.cmp(a));
        Ok(missing)
    }

    pub(super) fn folder_validity(
        connection: &Connection,
        account: &str,
        folder: &str,
    ) -> Result<Option<u32>> {
        Ok(connection
            .prepare_cached(
                "SELECT uid_validity FROM rust_folders WHERE account_id=?1 AND folder=?2",
            )?
            .query_row(params![account, folder], |r| r.get(0))
            .optional()?
            .flatten())
    }

    #[cfg(test)]
    pub fn inventory(
        &mut self,
        account: &str,
        folder: &str,
        validity: u32,
        flags: &[Flags],
    ) -> Result<Vec<u32>> {
        self.inventory_since(account, folder, validity, flags, self.read_revision()?)
    }

    pub fn inventory_since(
        &mut self,
        account: &str,
        folder: &str,
        validity: u32,
        flags: &[Flags],
        snapshot_revision: i64,
    ) -> Result<Vec<u32>> {
        let (existing, live) = self.write(|transaction| {
            let revision = Self::next_read_revision(transaction)?;
            let mailbox = Mailbox::ensure(transaction, account, folder)?;
            let reads = Self::reads_since(
                transaction,
                mailbox,
                account,
                folder,
                validity,
                snapshot_revision,
            )?;
            let starred = Self::flags_since(
                transaction,
                mailbox,
                account,
                folder,
                validity,
                snapshot_revision,
            )?;
            let read = |item: &Flags| reads.get(&item.uid).copied().unwrap_or(item.read);
            let previous = Self::folder_validity(transaction, account, folder)?;
            Self::observe_notifications(
                transaction,
                mailbox,
                account,
                folder,
                validity,
                previous,
                &flags
                    .iter()
                    .map(|item| (item.uid, !read(item) && !item.draft))
                    .collect::<Vec<_>>(),
            )?;
            if previous != Some(validity) {
                transaction.execute(
                    "DELETE FROM rust_headers WHERE id BETWEEN ?1 AND ?2",
                    params![mailbox.first(), mailbox.last()],
                )?;
                transaction.execute(
                    "DELETE FROM rust_folder_sync WHERE account_id=?1 AND folder=?2",
                    params![account, folder],
                )?;
                transaction.execute(
                    "DELETE FROM rust_message_sizes WHERE account_id=?1 AND folder=?2",
                    params![account, folder],
                )?;
            }
            let existing = Self::uids(transaction, mailbox)?;
            let removed = Self::removed_in(transaction, account, folder, validity)?;
            let live: HashSet<_> = flags
                .iter()
                .map(|item| item.uid)
                .filter(|uid| !removed.contains(uid))
                .collect();
            for uid in existing.difference(&live) {
                transaction
                    .prepare_cached("DELETE FROM rust_headers WHERE id=?1")?
                    .execute([mailbox.id(*uid)])?;
            }
            let mut update = transaction.prepare_cached(
                "UPDATE rust_headers SET is_read=?2, is_flagged=?3, is_draft=?4, read_revision=?5,
                 flag_revision=?5 WHERE id=?1",
            )?;
            for item in flags.iter().filter(|item| existing.contains(&item.uid)) {
                update.execute(params![
                    mailbox.id(item.uid),
                    read(item),
                    starred.get(&item.uid).copied().unwrap_or(item.flagged),
                    item.draft,
                    revision
                ])?;
            }
            transaction.execute(
                "INSERT OR REPLACE INTO rust_folders VALUES (?1,?2,?3)",
                params![account, folder, validity],
            )?;
            transaction.execute(
                "INSERT OR REPLACE INTO rust_unread VALUES (?1,?2,?3)",
                params![
                    account,
                    folder,
                    flags.iter().any(|f| !read(f) && !removed.contains(&f.uid))
                ],
            )?;
            Ok((existing, live))
        })?;
        let mut missing: Vec<_> = live.difference(&existing).copied().collect();
        missing.sort_unstable_by(|a, b| b.cmp(a));
        Ok(missing)
    }

    pub fn message_size(&self, account: &str, folder: &str, uid: u32) -> Result<Option<u32>> {
        Ok(self
            .0
            .prepare_cached(
                "SELECT size FROM rust_message_sizes WHERE account_id=?1 AND folder=?2 AND uid=?3",
            )?
            .query_row(params![account, folder, uid], |row| row.get(0))
            .optional()?)
    }

    pub fn store_headers(
        &mut self,
        account: &str,
        folder: &str,
        validity: u32,
        messages: &[Message],
    ) -> Result<()> {
        self.store_headers_with_sizes(account, folder, validity, messages, &[])
    }

    pub fn store_headers_with_sizes(
        &mut self,
        account: &str,
        folder: &str,
        validity: u32,
        messages: &[Message],
        sizes: &[(u32, u32)],
    ) -> Result<()> {
        self.write(|transaction| {
            let revision = Self::next_read_revision(transaction)?;
            let current = Self::folder_validity(transaction, account, folder)?;
            ensure!(current == Some(validity), "Mailbox changed during sync");
            let mailbox = Mailbox::ensure(transaction, account, folder)?;
            let removed = Self::removed_in(transaction, account, folder, validity)?;
            for message in messages
                .iter()
                .filter(|message| !removed.contains(&message.uid))
            {
                let mut message = message.clone();
                message.read_revision = revision;
                message.flag_revision = revision;
                messages::add(
                    transaction,
                    mailbox.id(message.uid),
                    account,
                    Some(folder),
                    &message,
                )?;
            }
            if !sizes.is_empty() {
                let mut insert_size = transaction.prepare_cached(
                    "INSERT OR REPLACE INTO rust_message_sizes VALUES (?1,?2,?3,?4)",
                )?;
                for &(uid, size) in sizes {
                    if !removed.contains(&uid) {
                        insert_size.execute(params![account, folder, uid, size])?;
                    }
                }
            }
            Ok(())
        })
    }

    fn store_body_in_tx(
        transaction: &rusqlite::Transaction<'_>,
        mailbox: Mailbox,
        account: &str,
        validity: Option<u32>,
        fetched: &Message,
    ) -> Result<Option<Message>> {
        let id = mailbox.id(fetched.uid);
        let Some(mut message) = (if fetched.inline_media_loaded {
            transaction
                .prepare_cached(concat!(
                    "SELECT ",
                    messages::columns!(),
                    ", '', '', '[]' FROM rust_headers WHERE id=?1"
                ))?
                .query_row([id], messages::decode)
                .optional()?
        } else {
            transaction
                .prepare_cached(concat!(
                    messages::select!("'', '', coalesce(b.inline_media, '[]')"),
                    " WHERE h.id=?1"
                ))?
                .query_row([id], messages::decode)
                .optional()?
        }) else {
            return Ok(None);
        };
        if !normalize_message_id(&message.message_id).is_empty()
            && !(message.is_draft && fetched.message_id.is_empty())
            && normalize_message_id(&message.message_id)
                != normalize_message_id(&fetched.message_id)
        {
            return Ok(None);
        }
        let had_body = message.body_loaded;
        let mut reindex_conversation = false;
        if message.is_draft && message.message_id.is_empty() && !fetched.message_id.is_empty() {
            message.message_id = fetched.message_id.clone();
            reindex_conversation = true;
        }
        if message.in_reply_to != fetched.in_reply_to || message.references != fetched.references {
            reindex_conversation = true;
        }
        message.uid_validity = validity;
        message.reply_to = fetched.reply_to.clone();
        message.cc = fetched.cc.clone();
        message.in_reply_to = fetched.in_reply_to.clone();
        message.references = fetched.references.clone();
        message.body_text = fetched.body_text.clone();
        message.body_html = fetched.body_html.clone();
        message.attachments = fetched.attachments.clone();
        message.attachment_details = fetched.attachment_details.clone();
        if fetched.inline_media_loaded {
            message.inline_media = fetched.inline_media.clone();
            message.inline_media_loaded = true;
        }
        message.unsubscribe = fetched.unsubscribe.clone().or(message.unsubscribe);
        message.parcels = fetched.parcels.clone();
        message.calendar_events = fetched.calendar_events.clone();
        message.tickets = fetched.tickets.clone();
        message.body_loaded = fetched.body_loaded;
        messages::store_fetched(
            transaction,
            id,
            account,
            &message,
            reindex_conversation,
            had_body,
        )?;
        Ok(Some(message))
    }

    pub fn store_bodies(
        &mut self,
        account: &str,
        folder: &str,
        validity: Option<u32>,
        fetched: &[Message],
    ) -> Result<Vec<Message>> {
        if fetched.is_empty() {
            return Ok(Vec::new());
        }
        let cached_mailbox = self
            .2
            .borrow()
            .get(&(account.to_owned(), folder.to_owned()))
            .copied();
        let (stored, discovered) = self.write(|transaction| {
            if Self::folder_validity(transaction, account, folder)? != validity {
                return Ok((Vec::new(), None));
            }
            let Some(mailbox) = (match cached_mailbox {
                Some(mailbox) => Some(mailbox),
                None => Mailbox::find(transaction, account, folder)?,
            }) else {
                return Ok((Vec::new(), None));
            };
            let mut results = Vec::with_capacity(fetched.len());
            for item in fetched {
                if let Some(message) =
                    Self::store_body_in_tx(transaction, mailbox, account, validity, item)?
                {
                    results.push(message);
                }
            }
            Ok((results, Some(mailbox)))
        })?;
        if cached_mailbox.is_none()
            && let Some(mailbox) = discovered
        {
            self.2
                .borrow_mut()
                .insert((account.to_owned(), folder.to_owned()), mailbox);
        }
        Ok(stored)
    }

    pub fn store_body(
        &mut self,
        account: &str,
        folder: &str,
        validity: Option<u32>,
        fetched: &Message,
    ) -> Result<Option<Message>> {
        Ok(self
            .store_bodies(account, folder, validity, std::slice::from_ref(fetched))?
            .into_iter()
            .next())
    }

    pub fn store_unsubscribe(
        &self,
        account: &str,
        folder: &str,
        validity: Option<u32>,
        header: &Message,
    ) -> Result<()> {
        let _write = self.1.lock()?;
        let current = self
            .message(account, folder, header.uid)?
            .ok_or_else(|| anyhow::anyhow!("Message is no longer cached"))?;
        ensure!(
            normalize_message_id(&current.message_id) == normalize_message_id(&header.message_id),
            "The mailbox changed. Reload the folder."
        );
        let updated = self.0.execute(
            "UPDATE rust_headers SET unsubscribe=?4 WHERE id=?3
             AND (SELECT uid_validity FROM rust_folders WHERE account_id=?1 AND folder=?2) IS ?5
             AND message_id=?6",
            params![
                account,
                folder,
                Mailbox::ensure(&self.0, account, folder)?.id(header.uid),
                serde_json::to_string(&header.unsubscribe)?,
                validity,
                current.message_id
            ],
        )?;
        ensure!(
            updated == 1,
            "Mailbox changed while loading unsubscribe headers"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshes_legacy_unsubscribe_headers_without_overwriting_cached_body_or_flags() {
        let storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        let legacy = Message {
            uid: 2,
            message_id: "same".into(),
            body_loaded: true,
            body_text: "Cached body".into(),
            is_read: true,
            is_flagged: true,
            unsubscribe: Some(crate::models::Unsubscribe {
                url: "https://example.org/u".into(),
                one_click: None,
            }),
            ..Default::default()
        };
        storage.store("a", "INBOX", &legacy).unwrap();
        let header = Message {
            unsubscribe: Some(crate::models::Unsubscribe {
                url: "https://example.org/u".into(),
                one_click: Some(true),
            }),
            body_loaded: false,
            body_text: String::new(),
            is_read: false,
            is_flagged: false,
            ..legacy.clone()
        };
        storage
            .store_unsubscribe("a", "INBOX", None, &header)
            .unwrap();
        assert_eq!(
            storage.message("a", "INBOX", 2).unwrap().unwrap(),
            Message {
                unsubscribe: header.unsubscribe.clone(),
                ..legacy
            }
        );
        assert!(
            storage
                .store_unsubscribe("a", "INBOX", Some(99), &header)
                .is_err()
        );
        assert!(
            storage
                .store_unsubscribe(
                    "a",
                    "INBOX",
                    None,
                    &Message {
                        message_id: "replaced".into(),
                        ..header
                    }
                )
                .is_err()
        );
        assert_eq!(
            storage
                .message("a", "INBOX", 2)
                .unwrap()
                .unwrap()
                .unsubscribe
                .unwrap()
                .one_click,
            Some(true)
        );
    }

    #[test]
    fn resumes_missing_work_and_rejects_obsolete_bodies() {
        let mut storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        let flags = [
            Flags {
                uid: 1,
                read: false,
                flagged: false,
                draft: false,
            },
            Flags {
                uid: 2,
                read: false,
                flagged: false,
                draft: false,
            },
        ];
        assert_eq!(
            storage.inventory("a", "INBOX", 7, &flags).unwrap(),
            vec![2, 1]
        );
        let header = Message {
            uid: 2,
            message_id: "new".into(),
            ..Default::default()
        };
        storage
            .store_headers("a", "INBOX", 7, std::slice::from_ref(&header))
            .unwrap();
        assert_eq!(storage.inventory("a", "INBOX", 7, &flags).unwrap(), vec![1]);
        let fetched = Message {
            body_loaded: true,
            body_text: "Cached body".into(),
            tickets: vec![crate::models::ticket::Reservation {
                name: "Express".into(),
                kind: crate::models::ticket::Kind::Train,
                number: Some("booking-one".into()),
                ..Default::default()
            }],
            ..header.clone()
        };
        let read = Message {
            is_read: true,
            is_flagged: true,
            ..header.clone()
        };
        storage.store("a", "INBOX", &read).unwrap();
        let stored = storage
            .store_body("a", "INBOX", Some(7), &fetched)
            .unwrap()
            .unwrap();
        assert!(stored.is_read && stored.is_flagged && stored.body_loaded);
        assert_eq!(stored.tickets, fetched.tickets);
        let marked = storage
            .mark_read_cached("a", "INBOX", Some(7), 2)
            .unwrap()
            .unwrap();
        assert!(marked.is_read && marked.is_flagged && marked.body_loaded);
        assert!(
            storage
                .mark_read_cached("a", "INBOX", Some(8), 2)
                .unwrap()
                .is_none()
        );
        assert!(
            storage
                .pending_bodies("a", "INBOX", None, 128)
                .unwrap()
                .is_empty()
        );
        storage.inventory("a", "INBOX", 8, &flags).unwrap();
        assert!(
            storage
                .store_body("a", "INBOX", Some(7), &fetched)
                .unwrap()
                .is_none()
        );
        storage.store_headers("a", "INBOX", 8, &[header]).unwrap();
        storage.inventory("a", "INBOX", 8, &[]).unwrap();
        assert!(
            storage
                .store_body("a", "INBOX", Some(8), &fetched)
                .unwrap()
                .is_none()
        );
        assert!(storage.messages("a", "INBOX").unwrap().is_empty());
    }

    #[test]
    fn folder_sync_checkpoint_and_incremental_inventory_track_changes_and_sizes() {
        let mut storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        let initial = [
            Flags {
                uid: 1,
                read: false,
                flagged: false,
                draft: false,
            },
            Flags {
                uid: 2,
                read: true,
                flagged: false,
                draft: false,
            },
        ];
        assert_eq!(
            storage.inventory("a", "INBOX", 7, &initial).unwrap(),
            vec![2, 1]
        );
        let cp = SyncCheckpoint {
            validity: 7,
            uid_next: Some(3),
            exists: 2,
            highest_modseq: 100,
        };
        storage.store_folder_sync("a", "INBOX", cp, false).unwrap();
        // Not eligible for CONDSTORE skip until headers finish downloading.
        assert_eq!(storage.folder_sync("a", "INBOX").unwrap(), None);
        let headers = [
            Message {
                uid: 1,
                message_id: "m1".into(),
                ..Default::default()
            },
            Message {
                uid: 2,
                message_id: "m2".into(),
                ..Default::default()
            },
        ];
        storage
            .store_headers_with_sizes("a", "INBOX", 7, &headers, &[(1, 1200), (2, 250_000)])
            .unwrap();
        storage.mark_folder_sync_complete("a", "INBOX", 7).unwrap();
        assert_eq!(storage.folder_sync("a", "INBOX").unwrap(), Some(cp));
        assert_eq!(storage.message_size("a", "INBOX", 1).unwrap(), Some(1200));
        assert_eq!(
            storage.message_size("a", "INBOX", 2).unwrap(),
            Some(250_000)
        );
        let rev = storage.read_revision().unwrap();
        let delta = [
            Flags {
                uid: 1,
                read: true,
                flagged: true,
                draft: false,
            },
            Flags {
                uid: 3,
                read: false,
                flagged: false,
                draft: false,
            },
        ];
        let missing = storage
            .inventory_incremental("a", "INBOX", 7, &delta, true, rev)
            .unwrap();
        assert_eq!(missing, vec![3]);
        let m1 = storage.message("a", "INBOX", 1).unwrap().unwrap();
        assert!(m1.is_read && m1.is_flagged);
        // Batched body storage persists multiple messages in one transaction.
        let stored = storage
            .store_bodies(
                "a",
                "INBOX",
                Some(7),
                &[
                    Message {
                        uid: 1,
                        message_id: "m1".into(),
                        body_loaded: true,
                        body_text: "Body 1".into(),
                        ..Default::default()
                    },
                    Message {
                        uid: 2,
                        message_id: "m2".into(),
                        body_loaded: true,
                        body_text: "Body 2".into(),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(
            storage.message("a", "INBOX", 1).unwrap().unwrap().body_text,
            "Body 1"
        );
        assert_eq!(
            storage.message("a", "INBOX", 2).unwrap().unwrap().body_text,
            "Body 2"
        );
    }
}
