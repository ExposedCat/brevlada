use super::{Storage, messages};
use crate::models::{Message, search};
use anyhow::Result;
use rusqlite::{params, types::Value as SqlValue};

#[derive(Clone, Debug, Default)]
pub struct MessageFilter {
    pub folder: Option<String>,
    pub query: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    pub unread_only: bool,
    pub flagged_only: bool,
    pub has_attachments: bool,
    pub since: Option<i64>,
    pub before: Option<i64>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub struct StoredMessage {
    pub account: String,
    pub folder: String,
    pub message: Message,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderStats {
    pub folder: String,
    pub cached_count: usize,
    pub unread_count: usize,
    pub uid_validity: Option<u32>,
}

impl Storage {
    pub fn folder_stats(&self, account: &str) -> Result<Vec<FolderStats>> {
        let mut statement = self.0.prepare_cached(
            "SELECT f.folder,
                    coalesce(c.total, 0),
                    coalesce(c.unread, 0),
                    f.uid_validity
             FROM (
                 SELECT folder, uid_validity FROM rust_folders WHERE account_id=?1
                 UNION
                 SELECT folder, NULL FROM rust_headers
                 WHERE account_id=?1 AND folder IS NOT NULL
                 AND folder NOT IN (SELECT folder FROM rust_folders WHERE account_id=?1)
             ) f
             LEFT JOIN (
                 SELECT folder, COUNT(*) AS total,
                        SUM(CASE WHEN NOT is_read THEN 1 ELSE 0 END) AS unread
                 FROM rust_headers
                 WHERE account_id=?1 AND folder IS NOT NULL
                 GROUP BY folder
             ) c ON c.folder=f.folder
             ORDER BY f.folder",
        )?;
        let rows = statement.query_map([account], |row| {
            Ok(FolderStats {
                folder: row.get(0)?,
                cached_count: row.get::<_, i64>(1)? as usize,
                unread_count: row.get::<_, i64>(2)? as usize,
                uid_validity: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_messages_page(
        &self,
        account: &str,
        folder: &str,
        filter: &MessageFilter,
    ) -> Result<(Vec<StoredMessage>, usize)> {
        let mut clauses = vec!["h.account_id = ?".to_owned(), "h.folder = ?".to_owned()];
        let mut bind: Vec<SqlValue> = vec![
            SqlValue::Text(account.to_owned()),
            SqlValue::Text(folder.to_owned()),
        ];
        if filter.unread_only {
            clauses.push("NOT h.is_read".into());
        }
        if filter.flagged_only {
            clauses.push("h.is_flagged".into());
        }
        if filter.has_attachments {
            clauses.push("h.attachments <> '[]'".into());
        }
        if let Some(since) = filter.since {
            clauses.push("h.timestamp >= ?".into());
            bind.push(SqlValue::Integer(since));
        }
        if let Some(before) = filter.before {
            clauses.push("h.timestamp <= ?".into());
            bind.push(SqlValue::Integer(before));
        }
        let sender_needle = filter
            .from
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(search::lowercase);
        let where_sql = clauses.join(" AND ");
        if sender_needle.is_none() {
            let count_sql = format!("SELECT COUNT(*) FROM rust_headers h WHERE {where_sql}");
            let total: i64 =
                self.0
                    .query_row(&count_sql, rusqlite::params_from_iter(bind.iter()), |row| {
                        row.get(0)
                    })?;
            let mut page_bind = bind;
            page_bind.push(SqlValue::Integer(filter.limit as i64));
            page_bind.push(SqlValue::Integer(filter.offset as i64));
            let sql = format!(
                "{} WHERE {where_sql} ORDER BY h.timestamp DESC, h.uid DESC LIMIT ? OFFSET ?",
                messages::select!("coalesce(b.body_text, ''), '', '[]', coalesce(b.html_text, '')")
            );
            let mut statement = self.0.prepare(&sql)?;
            let rows =
                statement.query_map(rusqlite::params_from_iter(page_bind.iter()), |row| {
                    let message = messages::decode(row)?;
                    let html_text = row.get_ref(29)?.as_str()?;
                    let preview = build_preview(&message.body_text, html_text);
                    Ok(StoredMessage {
                        account: account.to_owned(),
                        folder: folder.to_owned(),
                        message,
                        preview,
                    })
                })?;
            return Ok((rows.collect::<rusqlite::Result<_>>()?, total as usize));
        }
        let needle = sender_needle.unwrap();
        let sql = format!(
            "SELECT h.id, h.sender FROM rust_headers h WHERE {where_sql} ORDER BY h.timestamp DESC, h.uid DESC"
        );
        let mut statement = self.0.prepare(&sql)?;
        let mut fetch_full = self.0.prepare_cached(concat!(
            messages::select!("coalesce(b.body_text, ''), '', '[]', coalesce(b.html_text, '')"),
            " WHERE h.id=?1"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(bind.iter()))?;
        let mut total = 0usize;
        let mut page = Vec::new();
        while let Some(row) = rows.next()? {
            if !contains_ci(row.get_ref(1)?.as_str()?, &needle) {
                continue;
            }
            if total >= filter.offset && page.len() < filter.limit {
                let id: i64 = row.get(0)?;
                let (message, preview) = fetch_full.query_row([id], |full| {
                    let message = messages::decode(full)?;
                    let html_text = full.get_ref(29)?.as_str()?;
                    let preview = build_preview(&message.body_text, html_text);
                    Ok((message, preview))
                })?;
                page.push(StoredMessage {
                    account: account.to_owned(),
                    folder: folder.to_owned(),
                    message,
                    preview,
                });
            }
            total += 1;
        }
        Ok((page, total))
    }

    pub fn search_messages_cached(
        &self,
        accounts: &[String],
        filter: &MessageFilter,
    ) -> Result<Vec<StoredMessage>> {
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; accounts.len()].join(",");
        let mut clauses = vec![
            format!("h.account_id IN ({placeholders})"),
            "h.folder IS NOT NULL".into(),
        ];
        let mut bind: Vec<SqlValue> = accounts.iter().cloned().map(SqlValue::Text).collect();
        if let Some(folder) = filter.folder.as_deref().filter(|v| !v.is_empty()) {
            clauses.push("h.folder = ?".into());
            bind.push(SqlValue::Text(folder.to_owned()));
        }
        if filter.unread_only {
            clauses.push("NOT h.is_read".into());
        }
        if filter.flagged_only {
            clauses.push("h.is_flagged".into());
        }
        if filter.has_attachments {
            clauses.push("h.attachments <> '[]'".into());
        }
        if let Some(since) = filter.since {
            clauses.push("h.timestamp >= ?".into());
            bind.push(SqlValue::Integer(since));
        }
        if let Some(before) = filter.before {
            clauses.push("h.timestamp <= ?".into());
            bind.push(SqlValue::Integer(before));
        }
        let query_needle = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(search::lowercase);
        let from_needle = filter
            .from
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(search::lowercase);
        let to_needle = filter
            .to
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(search::lowercase);
        let subject_needle = filter
            .subject
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(search::lowercase);

        let where_sql = clauses.join(" AND ");
        let scan_sql = format!(
            "SELECT h.id, h.account_id, h.folder, h.subject, h.sender, h.reply_to, h.recipients, h.cc
             FROM rust_headers h
             WHERE {where_sql}
             ORDER BY h.timestamp DESC, h.uid DESC"
        );
        let mut scan = self.0.prepare(&scan_sql)?;
        let mut fetch_body = self
            .0
            .prepare_cached("SELECT body_text, html_text FROM rust_bodies WHERE id=?1")?;
        let mut fetch_full = self.0.prepare_cached(concat!(
            messages::select!("coalesce(b.body_text, ''), '', '[]', coalesce(b.html_text, '')"),
            " WHERE h.id=?1"
        ))?;
        let mut rows = scan.query(rusqlite::params_from_iter(bind.iter()))?;
        let mut matched = 0usize;
        let mut results = Vec::new();
        while let Some(row) = rows.next()? {
            let subject = row.get_ref(3)?.as_str()?;
            let sender = row.get_ref(4)?.as_str()?;
            let reply_to = row.get_ref(5)?.as_str()?;
            let recipients = row.get_ref(6)?.as_str()?;
            let cc = row.get_ref(7)?.as_str()?;
            if let Some(ref needle) = from_needle
                && !contains_ci(sender, needle)
                && !contains_ci(reply_to, needle)
            {
                continue;
            }
            if let Some(ref needle) = to_needle
                && !contains_ci(recipients, needle)
                && !contains_ci(cc, needle)
            {
                continue;
            }
            if let Some(ref needle) = subject_needle
                && !contains_ci(subject, needle)
            {
                continue;
            }
            let id: i64 = row.get(0)?;
            if let Some(ref needle) = query_needle {
                let header_hit = contains_ci(subject, needle)
                    || contains_ci(sender, needle)
                    || contains_ci(reply_to, needle)
                    || contains_ci(recipients, needle)
                    || contains_ci(cc, needle);
                if !header_hit {
                    use rusqlite::OptionalExtension;
                    let body_hit = fetch_body
                        .query_row([id], |body| {
                            Ok(contains_ci(body.get_ref(0)?.as_str()?, needle)
                                || contains_ci(body.get_ref(1)?.as_str()?, needle))
                        })
                        .optional()?
                        .unwrap_or(false);
                    if !body_hit {
                        continue;
                    }
                }
            }
            if matched >= filter.offset {
                let account: String = row.get(1)?;
                let folder: String = row.get(2)?;
                let (message, preview) = fetch_full.query_row([id], |full| {
                    let message = messages::decode(full)?;
                    let html_text = full.get_ref(29)?.as_str()?;
                    let preview = build_preview(&message.body_text, html_text);
                    Ok((message, preview))
                })?;
                results.push(StoredMessage {
                    account,
                    folder,
                    message,
                    preview,
                });
                if results.len() >= filter.limit {
                    break;
                }
            }
            matched += 1;
        }
        Ok(results)
    }

    pub fn remove_folder_cache(&mut self, account: &str, folder: &str) -> Result<()> {
        self.write(|transaction| {
            transaction.execute(
                "DELETE FROM rust_headers WHERE account_id=?1 AND folder=?2",
                params![account, folder],
            )?;
            transaction.execute(
                "DELETE FROM rust_folders WHERE account_id=?1 AND folder=?2",
                params![account, folder],
            )?;
            transaction.execute(
                "DELETE FROM rust_folder_sync WHERE account_id=?1 AND folder=?2",
                params![account, folder],
            )?;
            transaction.execute(
                "DELETE FROM rust_unread WHERE account_id=?1 AND folder=?2",
                params![account, folder],
            )?;
            transaction.execute(
                "DELETE FROM rust_message_sizes WHERE account_id=?1 AND folder=?2",
                params![account, folder],
            )?;
            transaction.execute(
                "DELETE FROM rust_removed_messages WHERE account_id=?1 AND folder=?2",
                params![account, folder],
            )?;
            transaction.execute(
                "DELETE FROM rust_mailboxes WHERE account_id=?1 AND folder=?2",
                params![account, folder],
            )?;
            Ok(())
        })?;
        self.2
            .borrow_mut()
            .remove(&(account.to_owned(), folder.to_owned()));
        Ok(())
    }

    pub fn rename_folder_cache(&mut self, account: &str, from: &str, to: &str) -> Result<()> {
        self.write(|transaction| {
            transaction.execute(
                "UPDATE rust_headers SET folder=?3 WHERE account_id=?1 AND folder=?2",
                params![account, from, to],
            )?;
            transaction.execute(
                "UPDATE OR REPLACE rust_folders SET folder=?3 WHERE account_id=?1 AND folder=?2",
                params![account, from, to],
            )?;
            transaction.execute(
                "UPDATE OR REPLACE rust_folder_sync SET folder=?3 WHERE account_id=?1 AND folder=?2",
                params![account, from, to],
            )?;
            transaction.execute(
                "UPDATE OR REPLACE rust_unread SET folder=?3 WHERE account_id=?1 AND folder=?2",
                params![account, from, to],
            )?;
            transaction.execute(
                "UPDATE OR REPLACE rust_message_sizes SET folder=?3 WHERE account_id=?1 AND folder=?2",
                params![account, from, to],
            )?;
            transaction.execute(
                "UPDATE OR REPLACE rust_removed_messages SET folder=?3 WHERE account_id=?1 AND folder=?2",
                params![account, from, to],
            )?;
            transaction.execute(
                "UPDATE OR REPLACE rust_mailboxes SET folder=?3 WHERE account_id=?1 AND folder=?2",
                params![account, from, to],
            )?;
            Ok(())
        })?;
        self.2
            .borrow_mut()
            .remove(&(account.to_owned(), from.to_owned()));
        self.2
            .borrow_mut()
            .remove(&(account.to_owned(), to.to_owned()));
        Ok(())
    }
}

fn contains_ci(haystack: &str, lowercase_needle: &str) -> bool {
    if lowercase_needle.is_empty() {
        return true;
    }
    if haystack.len() < lowercase_needle.len() {
        return false;
    }
    if lowercase_needle.is_ascii() {
        let needle = lowercase_needle.as_bytes();
        let bytes = haystack.as_bytes();
        let first_lo = needle[0];
        let first_hi = first_lo.to_ascii_uppercase();
        let last_start = bytes.len() - needle.len();
        let mut index = 0;
        while index <= last_start {
            let byte = bytes[index];
            if (byte == first_lo || byte == first_hi)
                && bytes[index..index + needle.len()].eq_ignore_ascii_case(needle)
            {
                return true;
            }
            index += 1;
        }
        return false;
    }
    search::lowercase(haystack).contains(lowercase_needle)
}

fn build_preview(body_text: &str, html_text: &str) -> String {
    let source = if !html_text.is_empty() {
        html_text
    } else {
        body_text
    };
    crate::components::preview::short_text(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn lists_paginated_filtered_messages_and_searches_across_accounts() {
        let mut storage = Storage::open(Path::new(":memory:")).unwrap();
        storage
            .store(
                "a@example.com",
                "INBOX",
                &Message {
                    uid: 1,
                    timestamp: 100,
                    subject: "Invoice Q1".into(),
                    sender: "Billing <billing@vendor.com>".into(),
                    recipients: "a@example.com".into(),
                    is_read: false,
                    is_flagged: true,
                    attachments: vec!["q1.pdf".into()],
                    body_loaded: true,
                    body_text: "Total amount 420 EUR".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        storage
            .store(
                "a@example.com",
                "INBOX",
                &Message {
                    uid: 2,
                    timestamp: 200,
                    subject: "Lunch".into(),
                    sender: "Bob <bob@example.com>".into(),
                    recipients: "a@example.com".into(),
                    is_read: true,
                    body_loaded: true,
                    body_html: "<p>Meet at noon</p>".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        storage
            .store(
                "b@example.com",
                "Work",
                &Message {
                    uid: 9,
                    timestamp: 300,
                    subject: "Project invoice".into(),
                    sender: "Alice <alice@corp.com>".into(),
                    recipients: "b@example.com".into(),
                    cc: "team@corp.com".into(),
                    body_loaded: true,
                    body_text: "Attached details".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        let (page, total) = storage
            .list_messages_page(
                "a@example.com",
                "INBOX",
                &MessageFilter {
                    unread_only: true,
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(page[0].message.uid, 1);
        assert_eq!(page[0].preview, "Total amount 420 EUR");

        let found = storage
            .search_messages_cached(
                &["a@example.com".into(), "b@example.com".into()],
                &MessageFilter {
                    query: Some("invoice".into()),
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].account, "b@example.com");
        assert_eq!(found[1].account, "a@example.com");

        let cc_match = storage
            .search_messages_cached(
                &["b@example.com".into()],
                &MessageFilter {
                    to: Some("team@corp.com".into()),
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(cc_match.len(), 1);
        assert_eq!(cc_match[0].message.uid, 9);

        let stats = storage.folder_stats("a@example.com").unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].cached_count, 2);
        assert_eq!(stats[0].unread_count, 1);

        storage
            .rename_folder_cache("b@example.com", "Work", "Projects")
            .unwrap();
        assert!(
            storage
                .message("b@example.com", "Projects", 9)
                .unwrap()
                .is_some()
        );
        storage
            .remove_folder_cache("b@example.com", "Projects")
            .unwrap();
        assert!(
            storage
                .message("b@example.com", "Projects", 9)
                .unwrap()
                .is_none()
        );
    }
}
