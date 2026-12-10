use super::{
    connections::Connections,
    mail_sync::InventorySync,
    storage::Storage,
    sync_progress::Inventory,
    sync_queue::{Job, SyncQueue, Task, WORKERS},
    worker::Event,
};
use crate::theme;
use anyhow::Result;
use std::{path::PathBuf, sync::Arc};

const HEADER_BATCH: usize = 100;
const BODY_BATCH: usize = 128;
const BODY_FETCH_BATCH: usize = 10;

pub fn start(path: PathBuf, queue: SyncQueue, events: async_channel::Sender<Event>) {
    for _ in 0..WORKERS {
        let (path, queue, events) = (path.clone(), queue.clone(), events.clone());
        std::thread::spawn(move || {
            let mut connections = Connections::default();
            let mut storage = match Storage::open(&path) {
                Ok(storage) => storage,
                Err(error) => {
                    eprintln!("Could not open background mail cache: {error}");
                    return;
                }
            };
            while let Some(batch) = queue.pop_batch(BODY_FETCH_BATCH) {
                let result = if matches!(batch[0].task, Task::Body { .. }) {
                    execute_body_batch(&mut storage, &queue, &events, &mut connections, &batch)
                } else {
                    execute(&mut storage, &queue, &events, &mut connections, &batch[0])
                };
                if let Err(error) = &result
                    && queue.checkpoint_batch(&batch).is_ok()
                {
                    eprintln!(
                        "Background mail sync failed for {} / {}: {error}",
                        batch[0].account.email, batch[0].folder
                    );
                }
                queue.finish_batch(&batch, result.is_ok());
            }
        });
    }
}

fn execute_body_batch(
    storage: &mut Storage,
    queue: &SyncQueue,
    events: &async_channel::Sender<Event>,
    connections: &mut Connections,
    jobs: &[Job],
) -> Result<()> {
    queue.checkpoint_batch(jobs)?;
    let (account, folder) = (&jobs[0].account, &jobs[0].folder);
    let Task::Body { validity, .. } = jobs[0].task else {
        return Ok(());
    };
    if queue.headers_only(&account.email, folder)
        || storage.validity(&account.email, folder)? != Some(validity)
    {
        return Ok(());
    }
    let mut to_store = Vec::new();
    let mut to_fetch = Vec::new();
    for job in jobs {
        let Task::Body { uid, .. } = job.task else {
            continue;
        };
        let Some(message) = storage.message(&account.email, folder, uid)? else {
            continue;
        };
        if message.body_loaded {
            queue.body_cached(&account.email, folder, validity, uid);
            continue;
        }
        match storage.cached_body_copy(&account.email, &message, false)? {
            Some(cached) => to_store.push(cached),
            None => to_fetch.push(uid),
        }
    }
    if !to_fetch.is_empty() {
        let fetched = connections.execute_body(account, &queue.cancellation, 0, |mail| {
            mail.cached_bodies(folder, validity, &to_fetch)
        })?;
        queue.checkpoint_batch(jobs)?;
        to_store.extend(fetched);
    }
    if !to_store.is_empty() {
        let stored = storage.store_bodies(&account.email, folder, Some(validity), &to_store)?;
        let visible = queue.visible(&account.email, folder);
        for mut message in stored {
            queue.body_cached(&account.email, folder, validity, message.uid);
            if visible || !message.calendar_events.is_empty() || !message.tickets.is_empty() {
                message.prepare_display();
                events.send_blocking(Event::CacheBody(
                    account.email.clone(),
                    folder.clone(),
                    message,
                ))?;
            }
        }
    }
    Ok(())
}

fn execute(
    storage: &mut Storage,
    queue: &SyncQueue,
    events: &async_channel::Sender<Event>,
    connections: &mut Connections,
    job: &Job,
) -> Result<()> {
    queue.checkpoint(job)?;
    let (account, folder) = (&job.account, &job.folder);
    match &job.task {
        Task::Discover => {
            let discovered = connections
                .execute_body(account, &queue.cancellation, 0, |mail| mail.sync_folders())?;
            queue.checkpoint(job)?;
            storage.store_folders(&account.email, &discovered.all)?;
            let folders = queue.discovered(
                &account.email,
                &discovered.sync,
                discovered.sent.as_deref(),
                discovered.drafts.as_deref(),
            );
            events.send_blocking(Event::Folders(account.email.clone(), discovered.all))?;
            for folder in folders
                .into_iter()
                .filter(|folder| !folder.eq_ignore_ascii_case("INBOX"))
            {
                queue.push(Job {
                    account: account.clone(),
                    folder,
                    task: Task::Scan,
                });
            }
        }
        Task::Scan => {
            let revision = storage.read_revision()?;
            let previous = storage.folder_sync(&account.email, folder)?;
            let outcome = connections.execute_body(account, &queue.cancellation, 0, |mail| {
                mail.inventory_delta(folder, previous)
            })?;
            queue.checkpoint(job)?;
            let (validity, missing, live, unread, changed_list) = match outcome {
                InventorySync::Unchanged { validity, unread } => {
                    storage.store_unread(&account.email, folder, unread)?;
                    let live = storage.live_uids(&account.email, folder)?;
                    (validity, Vec::new(), live, unread, false)
                }
                InventorySync::Incremental {
                    validity,
                    changed,
                    unread,
                    checkpoint,
                } => {
                    let missing = storage.inventory_incremental(
                        &account.email,
                        folder,
                        validity,
                        &changed,
                        unread,
                        revision,
                    )?;
                    if let Some(checkpoint) = checkpoint {
                        storage.store_folder_sync(
                            &account.email,
                            folder,
                            checkpoint,
                            missing.is_empty(),
                        )?;
                    }
                    let mut live = storage.live_uids(&account.email, folder)?;
                    live.extend(missing.iter().copied());
                    (validity, missing, live, unread, !changed.is_empty())
                }
                InventorySync::Full {
                    validity,
                    flags,
                    checkpoint,
                } => {
                    let missing = storage.inventory_since(
                        &account.email,
                        folder,
                        validity,
                        &flags,
                        revision,
                    )?;
                    if let Some(checkpoint) = checkpoint {
                        storage.store_folder_sync(
                            &account.email,
                            folder,
                            checkpoint,
                            missing.is_empty(),
                        )?;
                    }
                    let live = flags.iter().map(|flag| flag.uid).collect();
                    let unread = flags.iter().any(|item| !item.read);
                    (validity, missing, live, unread, true)
                }
            };
            let mut needed = storage.uncached_uids(&account.email, folder)?;
            needed.extend(missing.iter().copied());
            queue.inventory(
                &account.email,
                folder,
                Inventory {
                    validity,
                    live,
                    needed,
                    headers_cached: missing.is_empty(),
                },
            );
            events.send_blocking(Event::Unread(
                account.email.clone(),
                vec![(folder.clone(), unread)],
            ))?;
            if changed_list {
                publish_list(storage, queue, events, job)?;
                if queue.is_outgoing(&account.email, folder) {
                    events.send_blocking(Event::SentCacheChanged(account.email.clone()))?;
                }
            }
            if missing.is_empty() {
                publish_notifications(storage, events, job, validity)?;
                if !queue.headers_only(&account.email, folder) {
                    enqueue_bodies(storage, queue, job, validity, None)?;
                }
            } else {
                queue.push(Job {
                    task: Task::Headers {
                        validity,
                        uids: Arc::new(missing),
                        offset: 0,
                    },
                    ..job.clone()
                });
            }
        }
        Task::Headers {
            validity,
            uids,
            offset,
        } => {
            let end = (*offset + HEADER_BATCH).min(uids.len());
            let batch = connections.execute_body(account, &queue.cancellation, 0, |mail| {
                mail.header_batch_with_sizes(folder, *validity, &uids[*offset..end])
            })?;
            queue.checkpoint(job)?;
            storage.store_headers_with_sizes(
                &account.email,
                folder,
                *validity,
                &batch.messages,
                &batch.sizes,
            )?;
            publish_notifications(storage, events, job, *validity)?;
            if end == uids.len() {
                storage.mark_folder_sync_complete(&account.email, folder, *validity)?;
                queue.headers_cached(&account.email, folder, *validity);
                if queue.is_outgoing(&account.email, folder) {
                    events.send_blocking(Event::SentCacheChanged(account.email.clone()))?;
                }
            }
            if *offset == 0 || end == uids.len() {
                publish_list(storage, queue, events, job)?;
                if !queue.headers_only(&account.email, folder) {
                    enqueue_bodies(storage, queue, job, *validity, None)?;
                }
            }
            if end < uids.len() {
                queue.push(Job {
                    task: Task::Headers {
                        validity: *validity,
                        uids: uids.clone(),
                        offset: end,
                    },
                    ..job.clone()
                });
            }
        }
        Task::Bodies { validity, before } => {
            if storage.validity(&account.email, folder)? == Some(*validity) {
                enqueue_bodies(storage, queue, job, *validity, Some(*before))?;
            }
        }
        Task::Body { .. } => {
            execute_body_batch(
                storage,
                queue,
                events,
                connections,
                std::slice::from_ref(job),
            )?;
        }
    }
    Ok(())
}

fn publish_notifications(
    storage: &Storage,
    events: &async_channel::Sender<Event>,
    job: &Job,
    validity: u32,
) -> Result<()> {
    let messages = storage.pending_notifications(&job.account.email, &job.folder, validity)?;
    if !messages.is_empty() {
        let icons = storage.notification_icons(&messages);
        events.send_blocking(Event::NewMail {
            account: job.account.email.clone(),
            folder: job.folder.clone(),
            validity,
            messages,
            icons,
        })?;
    }
    Ok(())
}

fn publish_list(
    storage: &Storage,
    queue: &SyncQueue,
    events: &async_channel::Sender<Event>,
    job: &Job,
) -> Result<()> {
    if !queue.visible(&job.account.email, &job.folder) {
        events.send_blocking(Event::CacheChanged(
            job.account.email.clone(),
            job.folder.clone(),
        ))?;
        return Ok(());
    }
    events.send_blocking(Event::CacheList(
        job.account.email.clone(),
        job.folder.clone(),
        storage.sender_headers(&job.account.email, &job.folder)?,
    ))?;
    Ok(())
}

fn enqueue_bodies(
    storage: &Storage,
    queue: &SyncQueue,
    job: &Job,
    validity: u32,
    before: Option<(i64, u32)>,
) -> Result<()> {
    if queue.headers_only(&job.account.email, &job.folder) {
        return Ok(());
    }
    let messages = storage.pending_bodies(&job.account.email, &job.folder, before, BODY_BATCH)?;
    for (index, message) in messages.iter().enumerate() {
        queue.push(Job {
            task: Task::Body {
                validity,
                uid: message.uid,
                preview: before.is_none() && index < theme::MESSAGE_LIMIT,
                timestamp: message.timestamp,
            },
            ..job.clone()
        });
    }
    if messages.len() == BODY_BATCH
        && let Some(last) = messages.last()
    {
        queue.push(Job {
            task: Task::Bodies {
                validity,
                before: (last.timestamp, last.uid),
            },
            ..job.clone()
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Account, Message};

    fn fixture_account() -> Account {
        Account {
            path: "a".into(),
            email: "a".into(),
            name: String::new(),
            host: String::new(),
            username: String::new(),
            port: 993,
            ssl: true,
            tls: false,
            oauth2: false,
            smtp: None,
        }
    }

    #[test]
    fn sync_reuses_another_folders_cached_body_without_connecting() {
        let mut storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        storage
            .store(
                "a",
                "All Mail",
                &Message {
                    uid: 999,
                    message_id: "same@example.com".into(),
                    body_text: "Cached in All Mail".into(),
                    body_loaded: true,
                    is_read: true,
                    ..Default::default()
                },
            )
            .unwrap();
        storage
            .reconcile(
                "a",
                "INBOX",
                7,
                vec![Message {
                    uid: 3,
                    message_id: "same@example.com".into(),
                    ..Default::default()
                }],
                &[3],
            )
            .unwrap();
        let queue = SyncQueue::default();
        queue.restore_folders("a", vec!["INBOX".into()]);
        queue.focus("a", "INBOX");
        queue.push(Job {
            account: fixture_account(),
            folder: "INBOX".into(),
            task: Task::Body {
                validity: 7,
                uid: 3,
                preview: true,
                timestamp: 0,
            },
        });
        let job = queue.pop().unwrap();
        let (events, received) = async_channel::unbounded();
        queue.set_folders("a", Vec::new());
        execute(
            &mut storage,
            &queue,
            &events,
            &mut Connections::default(),
            &job,
        )
        .unwrap();
        assert!(received.is_empty());
        assert!(
            !storage
                .message("a", "INBOX", 3)
                .unwrap()
                .unwrap()
                .body_loaded
        );
        queue.set_folders("a", vec!["INBOX".into()]);
        execute(
            &mut storage,
            &queue,
            &events,
            &mut Connections::default(),
            &job,
        )
        .unwrap();
        queue.finish(&job, true);
        let Event::CacheBody(account, folder, message) = received.try_recv().unwrap() else {
            panic!("Expected cached body notification");
        };
        assert_eq!(account, "a");
        assert_eq!(folder, "INBOX");
        assert_eq!(message.uid, 3);
        assert_eq!(message.uid_validity, Some(7));
        assert_eq!(message.body_text, "Cached in All Mail");
        assert!(message.body_loaded && !message.is_read);
        assert!(storage.uncached_uids("a", "INBOX").unwrap().is_empty());
        assert_eq!(queue.status().unwrap().failed, 0);
        queue.close();
    }

    #[test]
    fn background_destination_cache_changes_refresh_search_without_loading_the_folder() {
        let storage = Storage::open(std::path::Path::new(":memory:")).unwrap();
        let queue = SyncQueue::default();
        queue.focus("a", "INBOX");
        let job = Job {
            account: fixture_account(),
            folder: "All Mail".into(),
            task: Task::Scan,
        };
        let (events, received) = async_channel::unbounded();
        publish_list(&storage, &queue, &events, &job).unwrap();
        assert!(
            matches!(received.try_recv().unwrap(), Event::CacheChanged(account, folder) if account == "a" && folder == "All Mail")
        );
        queue.focus("a", "All Mail");
        publish_list(&storage, &queue, &events, &job).unwrap();
        assert!(
            matches!(received.try_recv().unwrap(), Event::CacheList(account, folder, messages) if account == "a" && folder == "All Mail" && messages.is_empty())
        );
        queue.close();
    }

    #[test]
    fn large_mailboxes_fill_a_bounded_queue_and_resume_after_restart() {
        let directory =
            std::env::temp_dir().join(format!("brevlada-sync-{}", gtk::glib::uuid_string_random()));
        let path = directory.join("cache.db");
        let mut storage = Storage::open(&path).unwrap();
        let job = Job {
            account: fixture_account(),
            folder: "INBOX".into(),
            task: Task::Scan,
        };
        let flags: Vec<_> = (1..=300)
            .map(|uid| super::super::mail_sync::Flags {
                uid,
                read: false,
                flagged: false,
                draft: false,
            })
            .collect();
        storage.inventory("a", "INBOX", 1, &flags).unwrap();
        let messages: Vec<_> = (1..=300)
            .map(|uid| Message {
                uid,
                timestamp: uid as i64,
                ..Default::default()
            })
            .collect();
        storage.store_headers("a", "INBOX", 1, &messages).unwrap();
        let queue = SyncQueue::default();
        enqueue_bodies(&storage, &queue, &job, 1, None).unwrap();
        assert_eq!(queue.queued_len(), 0);
        queue.restore_folders("a", vec!["INBOX".into()]);
        enqueue_bodies(&storage, &queue, &job, 1, None).unwrap();
        assert_eq!(queue.queued_len(), BODY_BATCH + 1);
        let first = queue.pop().unwrap();
        assert!(matches!(
            first.task,
            Task::Body {
                uid: 300,
                preview: true,
                ..
            }
        ));
        storage
            .store_body(
                "a",
                "INBOX",
                Some(1),
                &Message {
                    body_loaded: true,
                    body_text: "Persisted".into(),
                    ..messages[299].clone()
                },
            )
            .unwrap();
        queue.finish(&first, true);
        queue.close();
        drop(storage);
        let mut storage = Storage::open(&path).unwrap();
        assert!(
            storage
                .inventory("a", "INBOX", 1, &flags)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            storage
                .message("a", "INBOX", 300)
                .unwrap()
                .unwrap()
                .body_text,
            "Persisted"
        );
        let queue = SyncQueue::default();
        queue.restore_folders("a", vec!["INBOX".into()]);
        enqueue_bodies(&storage, &queue, &job, 1, None).unwrap();
        let mut seen = std::collections::HashSet::new();
        while queue.queued_len() > 0 {
            assert!(queue.queued_len() <= BODY_BATCH + 1);
            let next = queue.pop().unwrap();
            match next.task {
                Task::Body { uid, .. } => {
                    assert!(seen.insert(uid));
                }
                Task::Bodies { validity, before } => {
                    enqueue_bodies(&storage, &queue, &next, validity, Some(before)).unwrap()
                }
                _ => panic!("Expected cached-body work"),
            }
            queue.finish(&next, true);
        }
        assert_eq!(seen.len(), 299);
        assert!(!seen.contains(&300));
        queue.close();
        drop(storage);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
