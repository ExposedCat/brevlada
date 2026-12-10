use super::body_queue::BodyQueue;
use super::sync_progress::{Inventory, Tracker};
use crate::models::{
    Account,
    sync::{Activity, Status},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Condvar, Mutex},
    time::SystemTime,
};

pub const WORKERS: usize = 4;
const PER_ACCOUNT: usize = 2;

#[derive(Clone)]
pub enum Task {
    Discover,
    Scan,
    Headers {
        validity: u32,
        uids: Arc<Vec<u32>>,
        offset: usize,
    },
    Body {
        validity: u32,
        uid: u32,
        preview: bool,
        timestamp: i64,
    },
    Bodies {
        validity: u32,
        before: (i64, u32),
    },
}

#[derive(Clone)]
pub struct Job {
    pub account: Account,
    pub folder: String,
    pub task: Task,
}

type Key = (String, String, u8, u32, usize);

impl Job {
    fn key(&self) -> Key {
        let (kind, validity, item) = match &self.task {
            Task::Discover => (0, 0, 0),
            Task::Scan => (1, 0, 0),
            Task::Headers {
                validity, offset, ..
            } => (2, *validity, *offset),
            Task::Body { validity, uid, .. } => (3, *validity, *uid as usize),
            Task::Bodies { validity, before } => (4, *validity, before.1 as usize),
        };
        (
            self.account.email.clone(),
            self.folder.clone(),
            kind,
            validity,
            item,
        )
    }

    fn priority(&self, expanded: &HashSet<String>) -> (u8, u8, std::cmp::Reverse<i64>) {
        let (phase, timestamp) = match self.task {
            Task::Body {
                preview, timestamp, ..
            } => (if preview { 1 } else { 3 }, timestamp),
            Task::Bodies { before, .. } => (3, before.0),
            Task::Headers { offset, .. } if offset > 0 => (2, 0),
            _ => (0, 0),
        };
        let folder =
            if self.folder.eq_ignore_ascii_case("INBOX") || matches!(self.task, Task::Discover) {
                0
            } else if expanded.contains(&self.account.email) {
                1
            } else {
                2
            };
        (folder, phase, std::cmp::Reverse(timestamp))
    }
}

#[derive(Default)]
struct Pending {
    accounts: HashMap<String, Account>,
    removed_accounts: HashSet<String>,
    expanded: HashSet<String>,
    folders: HashMap<String, Vec<String>>,
    sent: HashMap<String, String>,
    drafts: HashMap<String, String>,
    jobs: Vec<Job>,
    known: HashSet<Key>,
    active: HashMap<String, usize>,
    closed: bool,
    paused: bool,
    interrupted: HashSet<Key>,
    visible: Option<(String, String)>,
    running: HashMap<Key, Job>,
    rescan: HashSet<(String, String)>,
    failed: usize,
    last_started: Option<SystemTime>,
    progress: Tracker,
}

impl Pending {
    fn next(&self) -> Option<usize> {
        if self.paused {
            return None;
        }
        let inbox_pending = self
            .jobs
            .iter()
            .chain(self.running.values())
            .any(|job| job.folder.eq_ignore_ascii_case("INBOX"));
        self.jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| {
                self.active.get(&job.account.email).copied().unwrap_or(0) < PER_ACCOUNT
                    && (!inbox_pending
                        || job.folder.eq_ignore_ascii_case("INBOX")
                        || matches!(job.task, Task::Discover | Task::Scan))
            })
            .min_by_key(|(_, job)| job.priority(&self.expanded))
            .map(|(index, _)| index)
    }

    fn enqueue(&mut self, job: Job) {
        if self.closed || self.removed_accounts.contains(&job.account.email) {
            return;
        }
        if matches!(job.task, Task::Scan)
            && self.known.iter().any(|key| {
                key.0 == job.account.email && key.1 == job.folder && matches!(key.2, 1 | 2)
            })
        {
            return;
        }
        if self.known.is_empty() {
            self.failed = 0;
            self.progress = Tracker::default();
        }
        if self.known.insert(job.key()) {
            self.jobs.push(job);
        }
    }
}

#[derive(Clone, Default)]
pub struct SyncQueue {
    state: Arc<(Mutex<Pending>, Condvar)>,
    pub cancellation: BodyQueue,
}

impl SyncQueue {
    // A cancelled job must yield even if foreground work finished in the meantime.
    pub fn checkpoint(&self, job: &Job) -> anyhow::Result<()> {
        self.checkpoint_batch(std::slice::from_ref(job))
    }

    pub fn checkpoint_batch(&self, jobs: &[Job]) -> anyhow::Result<()> {
        let state = self.state.0.lock().unwrap();
        anyhow::ensure!(
            !state.closed
                && !state.paused
                && jobs
                    .iter()
                    .all(|job| !state.interrupted.contains(&job.key())),
            "Background sync interrupted by opened messages"
        );
        Ok(())
    }

    pub fn pause_for_opened(&self, paused: bool) {
        let mut state = self.state.0.lock().unwrap();
        if state.paused == paused {
            return;
        }
        state.paused = paused;
        if paused {
            let running: Vec<_> = state.running.keys().cloned().collect();
            state.interrupted.extend(running);
            self.cancellation.select(1);
        } else {
            self.cancellation.select(0);
        }
        self.state.1.notify_all();
    }

    pub fn status(&self) -> Option<Status> {
        let state = self.state.0.try_lock().ok()?;
        let job = state
            .running
            .values()
            .min_by_key(|job| job.priority(&state.expanded))
            .or_else(|| state.jobs.first());
        Some(Status {
            activity: job.map(|job| Activity {
                description: match job.task {
                    Task::Discover => "Syncing folders",
                    Task::Scan | Task::Headers { .. } => "Syncing message lists",
                    Task::Body { preview: true, .. } => "Syncing previews",
                    Task::Body { .. } | Task::Bodies { .. } => "Syncing messages",
                },
                folder: job.folder.clone(),
                progress: state
                    .progress
                    .overall(state.accounts.keys().map(String::as_str)),
            }),
            active: state.running.len(),
            queued: state.jobs.len(),
            failed: state.failed,
            last_started: state.last_started,
        })
    }
    pub fn restore_started(&self, started: Option<SystemTime>) {
        self.state.0.lock().unwrap().last_started = started;
    }
    pub fn needs_start_time(&self) -> bool {
        let state = self.state.0.lock().unwrap();
        !state.closed && !state.accounts.is_empty() && state.known.is_empty()
    }
    pub fn restore_folders(&self, account: &str, folders: Vec<String>) {
        self.state
            .0
            .lock()
            .unwrap()
            .folders
            .insert(account.into(), folders);
    }
    pub fn set_folders(&self, account: &str, folders: Vec<String>) {
        let mut state = self.state.0.lock().unwrap();
        let removed: HashSet<_> = state
            .jobs
            .iter()
            .filter(|job| {
                job.account.email == account
                    && matches!(job.task, Task::Body { .. } | Task::Bodies { .. })
                    && !folders.contains(&job.folder)
            })
            .map(Job::key)
            .collect();
        state.jobs.retain(|job| !removed.contains(&job.key()));
        for key in removed {
            state.known.remove(&key);
        }
        state.folders.insert(account.into(), folders);
        self.state.1.notify_all();
    }
    pub fn discovered(
        &self,
        account: &str,
        folders: &[String],
        sent: Option<&str>,
        drafts: Option<&str>,
    ) -> Vec<String> {
        let mut state = self.state.0.lock().unwrap();
        if let Some(sent) = sent {
            state.sent.insert(account.to_owned(), sent.to_owned());
        } else {
            state.sent.remove(account);
        }
        if let Some(drafts) = drafts {
            state.drafts.insert(account.to_owned(), drafts.to_owned());
        } else {
            state.drafts.remove(account);
        }
        let mut selected: Vec<_> = folders
            .iter()
            .filter(|folder| {
                (sent.is_some_and(|sent| sent == folder.as_str())
                    || drafts.is_some_and(|drafts| drafts == folder.as_str()))
                    || state.folders.get(account).is_some_and(|selected| {
                        selected.iter().any(|item| {
                            item == *folder
                                || (item.eq_ignore_ascii_case("INBOX")
                                    && folder.eq_ignore_ascii_case("INBOX"))
                        })
                    })
            })
            .map(|folder| {
                if folder.eq_ignore_ascii_case("INBOX") {
                    "INBOX".into()
                } else {
                    folder.clone()
                }
            })
            .collect();
        selected.dedup();
        state.progress.discovered(account, &selected);
        selected
    }

    pub fn sent_folder(&self, account: &str) -> Option<String> {
        self.state.0.lock().unwrap().sent.get(account).cloned()
    }

    pub fn sent_folders(&self) -> HashMap<String, String> {
        self.state.0.lock().unwrap().sent.clone()
    }

    pub fn set_sent_folder(&self, account: &str, folder: &str) {
        self.state
            .0
            .lock()
            .unwrap()
            .sent
            .insert(account.into(), folder.into());
    }

    pub fn headers_only(&self, account: &str, folder: &str) -> bool {
        let state = self.state.0.lock().unwrap();
        !state
            .folders
            .get(account)
            .is_some_and(|selected| selected.iter().any(|item| item == folder))
    }

    pub fn is_outgoing(&self, account: &str, folder: &str) -> bool {
        let state = self.state.0.lock().unwrap();
        state.sent.get(account).is_some_and(|sent| sent == folder)
            || state
                .drafts
                .get(account)
                .is_some_and(|drafts| drafts == folder)
    }
    pub fn inventory(&self, account: &str, folder: &str, inventory: Inventory) {
        self.state
            .0
            .lock()
            .unwrap()
            .progress
            .inventory(account, folder, inventory);
    }
    pub fn body_cached(&self, account: &str, folder: &str, validity: u32, uid: u32) {
        self.state
            .0
            .lock()
            .unwrap()
            .progress
            .body_cached(account, folder, validity, uid);
    }
    pub fn headers_cached(&self, account: &str, folder: &str, validity: u32) {
        self.state
            .0
            .lock()
            .unwrap()
            .progress
            .headers_cached(account, folder, validity);
    }
    pub fn focus(&self, account: &str, folder: &str) {
        self.state.0.lock().unwrap().visible = Some((account.into(), folder.into()));
    }

    pub fn visible(&self, account: &str, folder: &str) -> bool {
        self.state
            .0
            .lock()
            .unwrap()
            .visible
            .as_ref()
            .is_some_and(|(a, f)| a == account && f == folder)
    }

    #[cfg(test)]
    pub fn queued_len(&self) -> usize {
        self.state.0.lock().unwrap().jobs.len()
    }

    pub fn register(&self, account: Account, expanded: bool) {
        self.expanded(&account.email, expanded);
        let mut state = self.state.0.lock().unwrap();
        state.removed_accounts.remove(&account.email);
        state.accounts.insert(account.email.clone(), account);
    }

    pub fn retain_accounts(&self, accounts: &[Account]) {
        let live: HashSet<_> = accounts
            .iter()
            .map(|account| account.email.as_str())
            .collect();
        let mut state = self.state.0.lock().unwrap();
        let removed: Vec<_> = state
            .accounts
            .keys()
            .filter(|email| !live.contains(email.as_str()))
            .cloned()
            .collect();
        state.removed_accounts.extend(removed);
        state
            .accounts
            .retain(|email, _| live.contains(email.as_str()));
        state.expanded.retain(|email| live.contains(email.as_str()));
        state
            .folders
            .retain(|email, _| live.contains(email.as_str()));
        state.sent.retain(|email, _| live.contains(email.as_str()));
        state
            .drafts
            .retain(|email, _| live.contains(email.as_str()));
        state
            .rescan
            .retain(|(email, _)| live.contains(email.as_str()));
        state
            .jobs
            .retain(|job| live.contains(job.account.email.as_str()));
        let running: HashSet<_> = state.running.keys().cloned().collect();
        state
            .known
            .retain(|key| live.contains(key.0.as_str()) || running.contains(key));
        self.state.1.notify_all();
    }

    pub fn expanded(&self, email: &str, expanded: bool) {
        let mut state = self.state.0.lock().unwrap();
        if expanded {
            state.expanded.insert(email.into());
        } else {
            state.expanded.remove(email);
        }
        self.state.1.notify_all();
    }

    pub fn refresh(&self) {
        let mut state = self.state.0.lock().unwrap();
        let accounts: Vec<_> = state.accounts.values().cloned().collect();
        for account in &accounts {
            if !state.folders.get(&account.email).is_some_and(|folders| {
                folders
                    .iter()
                    .any(|folder| folder.eq_ignore_ascii_case("INBOX"))
            }) {
                continue;
            }
            state.enqueue(Job {
                account: account.clone(),
                folder: "INBOX".into(),
                task: Task::Scan,
            });
        }
        for account in accounts {
            state.enqueue(Job {
                account,
                folder: String::new(),
                task: Task::Discover,
            });
        }
        self.state.1.notify_all();
    }

    pub fn push(&self, job: Job) {
        let mut state = self.state.0.lock().unwrap();
        state.enqueue(job);
        self.state.1.notify_all();
    }

    pub fn refresh_folder(&self, account: &Account, folder: &str) {
        let mut state = self.state.0.lock().unwrap();
        if state.closed || state.removed_accounts.contains(&account.email) {
            return;
        }
        if state
            .known
            .iter()
            .any(|key| key.0 == account.email && key.1 == folder && matches!(key.2, 1 | 2))
        {
            state.rescan.insert((account.email.clone(), folder.into()));
        } else {
            state.enqueue(Job {
                account: account.clone(),
                folder: folder.into(),
                task: Task::Scan,
            });
        }
        self.state.1.notify_all();
    }

    #[cfg(test)]
    pub fn pop(&self) -> Option<Job> {
        self.pop_batch(1).and_then(|mut batch| batch.pop())
    }

    pub fn pop_batch(&self, max_bodies: usize) -> Option<Vec<Job>> {
        let mut state = self.state.0.lock().unwrap();
        loop {
            if state.closed {
                return None;
            }
            let next = state.next();
            if let Some(index) = next {
                let first = state.jobs.remove(index);
                *state.active.entry(first.account.email.clone()).or_default() += 1;
                state.running.insert(first.key(), first.clone());
                let mut batch = vec![first];
                if max_bodies > 1
                    && let Task::Body {
                        validity, preview, ..
                    } = batch[0].task
                {
                    let account_email = batch[0].account.email.clone();
                    let folder = batch[0].folder.clone();
                    while batch.len() < max_bodies {
                        let next_body = state
                            .jobs
                            .iter()
                            .enumerate()
                            .filter(|(_, job)| {
                                job.account.email == account_email
                                    && job.folder == folder
                                    && matches!(
                                        job.task,
                                        Task::Body {
                                            validity: v,
                                            preview: p,
                                            ..
                                        } if v == validity && p == preview
                                    )
                            })
                            .min_by_key(|(_, job)| job.priority(&state.expanded))
                            .map(|(idx, _)| idx);
                        let Some(idx) = next_body else {
                            break;
                        };
                        let job = state.jobs.remove(idx);
                        state.running.insert(job.key(), job.clone());
                        batch.push(job);
                    }
                }
                return Some(batch);
            }
            state = self.state.1.wait(state).unwrap();
        }
    }

    #[cfg(test)]
    pub fn finish(&self, job: &Job, success: bool) {
        self.finish_batch(std::slice::from_ref(job), success);
    }

    pub fn finish_batch(&self, jobs: &[Job], success: bool) {
        let Some(first) = jobs.first() else {
            return;
        };
        let mut state = self.state.0.lock().unwrap();
        let mut any_failed = false;
        for job in jobs {
            let key = job.key();
            state.known.remove(&key);
            state.running.remove(&key);
            let interrupted = state.interrupted.remove(&key);
            if !success && !interrupted {
                any_failed = true;
            }
            if interrupted
                && !success
                && !state.closed
                && !state.removed_accounts.contains(&job.account.email)
            {
                state.known.insert(key);
                state.jobs.push(job.clone());
            }
        }
        state.failed += usize::from(any_failed);
        *state.active.get_mut(&first.account.email).unwrap() -= 1;
        if !state.known.iter().any(|key| {
            key.0 == first.account.email && key.1 == first.folder && matches!(key.2, 1 | 2)
        }) && state
            .rescan
            .remove(&(first.account.email.clone(), first.folder.clone()))
        {
            state.enqueue(Job {
                task: Task::Scan,
                ..first.clone()
            });
        }
        self.state.1.notify_all();
    }

    pub fn close(&self) {
        let mut state = self.state.0.lock().unwrap();
        state.closed = true;
        state.jobs.clear();
        self.cancellation.close();
        self.state.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_selected_folders_drops_pending_downloads_only_for_that_account() {
        let queue = SyncQueue::default();
        queue.restore_folders("a", vec!["INBOX".into(), "Archive".into()]);
        let task = Task::Body {
            validity: 1,
            uid: 1,
            preview: false,
            timestamp: 0,
        };
        queue.push(job("a", "Archive", task.clone()));
        queue.push(job(
            "a",
            "Archive",
            Task::Bodies {
                validity: 1,
                before: (0, 1),
            },
        ));
        queue.push(job("a", "INBOX", task.clone()));
        queue.push(job("b", "Archive", task.clone()));
        queue.push(job("a", "Sent", Task::Scan));
        queue.set_folders("a", vec!["INBOX".into()]);
        assert_eq!(queue.queued_len(), 3);
        assert!(queue.headers_only("a", "Archive"));
        assert!(!queue.headers_only("a", "INBOX"));
        queue.set_folders("a", vec!["Archive".into()]);
        queue.push(job("a", "Archive", task));
        assert_eq!(queue.queued_len(), 3);
        assert!(
            queue
                .state
                .0
                .lock()
                .unwrap()
                .jobs
                .iter()
                .any(|job| job.account.email == "a" && job.folder == "Archive")
        );
        queue.close();
    }

    fn job(email: &str, folder: &str, task: Task) -> Job {
        Job {
            account: Account {
                path: email.into(),
                email: email.into(),
                name: String::new(),
                host: String::new(),
                username: String::new(),
                port: 993,
                ssl: true,
                tls: false,
                oauth2: false,
                smtp: None,
            },
            folder: folder.into(),
            task,
        }
    }

    #[test]
    fn foreground_loads_interrupt_and_requeue_background_jobs_without_failures() {
        let queue = SyncQueue::default();
        let first = job("a", "INBOX", Task::Scan);
        queue.push(first);
        let running = queue.pop().unwrap();
        assert!(queue.checkpoint(&running).is_ok());
        queue.pause_for_opened(true);
        assert!(queue.checkpoint(&running).is_err());
        queue.pause_for_opened(false);
        assert!(queue.checkpoint(&running).is_err());
        queue.pause_for_opened(true);
        assert!(queue.state.0.lock().unwrap().next().is_none());
        queue.finish(&running, false);
        assert_eq!(queue.queued_len(), 1);
        assert_eq!(queue.state.0.lock().unwrap().failed, 0);
        queue.pause_for_opened(false);
        let resumed = queue.pop().unwrap();
        assert!(queue.checkpoint(&resumed).is_ok());
        assert_eq!(resumed.key(), running.key());
        queue.finish(&resumed, true);
        queue.close();
    }

    #[test]
    fn schedules_selected_folders_and_sent_without_changing_selection() {
        let queue = SyncQueue::default();
        for (account, folders) in [
            ("default", vec!["INBOX".into()]),
            ("custom", vec!["Archive".into()]),
            ("empty", vec![]),
        ] {
            queue.restore_folders(account, folders);
            queue.register(job(account, "", Task::Discover).account, false);
        }
        queue.refresh();
        let available = vec!["INBOX".into(), "Archive".into(), "Sent".into()];
        let mut scanned = Vec::new();
        while queue.queued_len() > 0 {
            let next = queue.pop().unwrap();
            match next.task {
                Task::Discover => {
                    let selected =
                        queue.discovered(&next.account.email, &available, Some("Sent"), None);
                    for folder in selected.into_iter().filter(|folder| folder != "INBOX") {
                        queue.push(job(&next.account.email, &folder, Task::Scan));
                    }
                }
                Task::Scan => scanned.push((next.account.email.clone(), next.folder.clone())),
                _ => panic!("Unexpected work"),
            }
            queue.finish(&next, true);
        }
        scanned.sort();
        assert_eq!(
            scanned,
            vec![
                ("custom".into(), "Archive".into()),
                ("custom".into(), "Sent".into()),
                ("default".into(), "INBOX".into()),
                ("default".into(), "Sent".into()),
                ("empty".into(), "Sent".into())
            ]
        );
        queue.close();
    }

    #[test]
    fn implicit_sent_sync_fetches_headers_only() {
        let queue = SyncQueue::default();
        queue.restore_folders("account", vec!["INBOX".into()]);
        queue.discovered(
            "account",
            &["INBOX".into(), "Sent".into()],
            Some("Sent"),
            None,
        );
        assert_eq!(queue.sent_folder("account").as_deref(), Some("Sent"));
        assert_eq!(queue.sent_folder("other"), None);
        assert!(queue.headers_only("account", "Sent"));
        assert!(!queue.headers_only("account", "INBOX"));
        queue.restore_folders("account", vec!["INBOX".into(), "Sent".into()]);
        assert!(!queue.headers_only("account", "Sent"));
        queue.close();
    }

    #[test]
    fn moved_mail_refreshes_unselected_destination_headers_without_changing_sync_settings() {
        let queue = SyncQueue::default();
        let selected = vec!["INBOX".into()];
        queue.restore_folders("account", selected.clone());
        let account = job("account", "INBOX", Task::Scan).account;
        let mut outcome = crate::backend::sender_actions::Outcome {
            messages: None,
            removed: Vec::new(),
            error: None,
            destination: Some("All Mail".into()),
        };
        outcome.refresh_destination(&account, &queue);
        assert_eq!(queue.queued_len(), 1);
        assert!(queue.headers_only("account", "All Mail"));
        let next = queue.pop().unwrap();
        assert_eq!(next.folder, "All Mail");
        assert!(matches!(next.task, Task::Scan));
        queue.finish(&next, true);
        assert_eq!(queue.state.0.lock().unwrap().folders["account"], selected);
        outcome.destination = None;
        outcome.refresh_destination(&account, &queue);
        assert_eq!(queue.queued_len(), 0);
        queue.close();
    }

    #[test]
    fn moves_during_destination_sync_rescan_after_the_last_header_batch() {
        let queue = SyncQueue::default();
        let account = job("account", "All Mail", Task::Scan).account;
        queue.refresh_folder(&account, "All Mail");
        let scan = queue.pop().unwrap();
        queue.refresh_folder(&account, "All Mail");
        queue.refresh_folder(&account, "All Mail");
        queue.push(job(
            "account",
            "All Mail",
            Task::Headers {
                validity: 7,
                uids: Arc::new(vec![1]),
                offset: 0,
            },
        ));
        queue.finish(&scan, true);
        assert_eq!(queue.queued_len(), 1);
        let headers = queue.pop().unwrap();
        assert!(matches!(headers.task, Task::Headers { .. }));
        queue.finish(&headers, true);
        assert_eq!(queue.queued_len(), 1);
        let rescan = queue.pop().unwrap();
        assert!(matches!(rescan.task, Task::Scan));
        queue.finish(&rescan, true);
        assert_eq!(queue.queued_len(), 0);
        queue.close();
    }

    #[test]
    fn syncs_drafts_implicitly_without_changing_selected_folders() {
        let queue = SyncQueue::default();
        let selected = vec!["INBOX".into()];
        queue.restore_folders("account", selected.clone());
        let available = vec!["INBOX".into(), "Sent".into(), "Entwürfe".into()];
        assert_eq!(
            queue.discovered("account", &available, Some("Sent"), Some("Entwürfe")),
            available
        );
        assert!(queue.headers_only("account", "Entwürfe"));
        assert!(queue.is_outgoing("account", "Entwürfe"));
        assert_eq!(queue.state.0.lock().unwrap().folders["account"], selected);
        queue.restore_folders("account", vec!["INBOX".into(), "Entwürfe".into()]);
        assert!(!queue.headers_only("account", "Entwürfe"));
        queue.discovered("account", &available, Some("Sent"), None);
        assert!(!queue.is_outgoing("account", "Entwürfe"));
        queue.close();
    }

    #[test]
    fn status_preserves_sync_start_time_after_completion_failure_or_cancellation() {
        let queue = SyncQueue::default();
        assert!(queue.status().unwrap().last_started.is_none());
        let started = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        queue.restore_started(Some(started));
        queue.push(job("a", "INBOX", Task::Scan));
        queue.push(job("b", "INBOX", Task::Scan));
        assert_eq!(queue.status().unwrap().queued, 2);
        let first = queue.pop().unwrap();
        let second = queue.pop().unwrap();
        assert_eq!(queue.status().unwrap().active, 2);
        queue.finish(&first, true);
        assert!(queue.status().unwrap().activity.is_some());
        assert_eq!(queue.status().unwrap().last_started, Some(started));
        queue.finish(&second, true);
        let completed = queue.status().unwrap().last_started.unwrap();
        assert!(queue.status().unwrap().activity.is_none());
        queue.push(job("a", "INBOX", Task::Scan));
        let failed = queue.pop().unwrap();
        queue.finish(&failed, false);
        assert_eq!(queue.status().unwrap().failed, 1);
        assert_eq!(queue.status().unwrap().last_started, Some(completed));
        queue.push(job("a", "INBOX", Task::Scan));
        assert_eq!(queue.status().unwrap().failed, 0);
        let cancelled = queue.pop().unwrap();
        queue.close();
        queue.finish(&cancelled, true);
        assert_eq!(queue.status().unwrap().last_started, Some(completed));
    }

    #[test]
    fn prioritizes_inboxes_then_expanded_accounts_and_orders_work_within_each_tier() {
        let queue = SyncQueue::default();
        queue.push(job("a", "Archive", Task::Scan));
        queue.push(job("b", "Work", Task::Scan));
        queue.push(job(
            "a",
            "INBOX",
            Task::Body {
                validity: 1,
                uid: 1,
                preview: false,
                timestamp: 1,
            },
        ));
        queue.push(job(
            "a",
            "INBOX",
            Task::Body {
                validity: 1,
                uid: 2,
                preview: true,
                timestamp: 2,
            },
        ));
        queue.push(job("c", "INBOX", Task::Scan));
        queue.expanded("b", true);
        let expected = [
            ("c", "INBOX"),
            ("a", "INBOX"),
            ("a", "INBOX"),
            ("b", "Work"),
            ("a", "Archive"),
        ];
        for (index, (email, folder)) in expected.into_iter().enumerate() {
            let job = queue.pop().unwrap();
            assert_eq!(
                (job.account.email.as_str(), job.folder.as_str()),
                (email, folder)
            );
            if index == 1 {
                assert!(matches!(job.task, Task::Body { preview: true, .. }));
            }
            queue.finish(&job, true);
        }
        queue.close();
        assert!(queue.pop().is_none());
    }

    #[test]
    fn other_folders_wait_for_running_inboxes_across_accounts() {
        let queue = SyncQueue::default();
        queue.push(job(
            "a",
            "INBOX",
            Task::Body {
                validity: 1,
                uid: 1,
                preview: false,
                timestamp: 1,
            },
        ));
        queue.push(job(
            "b",
            "Archive",
            Task::Body {
                validity: 1,
                uid: 2,
                preview: true,
                timestamp: 100,
            },
        ));
        let inbox_a = queue.pop().unwrap();
        assert_eq!(inbox_a.folder, "INBOX");
        assert!(queue.state.0.lock().unwrap().next().is_none());
        queue.push(job("b", "Work", Task::Scan));
        let inventory = queue.pop().unwrap();
        assert!(matches!(inventory.task, Task::Scan));
        queue.finish(&inventory, true);
        queue.push(job("b", "INBOX", Task::Scan));
        let inbox_b = queue.pop().unwrap();
        assert_eq!(inbox_b.folder, "INBOX");
        queue.push(job(
            "b",
            "INBOX",
            Task::Body {
                validity: 1,
                uid: 3,
                preview: true,
                timestamp: 2,
            },
        ));
        queue.finish(&inbox_b, true);
        let body_b = queue.pop().unwrap();
        assert_eq!(body_b.folder, "INBOX");
        queue.finish(&inbox_a, true);
        assert!(queue.state.0.lock().unwrap().next().is_none());
        queue.finish(&body_b, true);
        let archive = queue.pop().unwrap();
        assert_eq!(archive.folder, "Archive");
        queue.finish(&archive, true);
        queue.close();
    }

    #[test]
    fn deduplicates_active_work_and_caps_parallel_requests_per_account() {
        let queue = SyncQueue::default();
        let first = job("a", "INBOX", Task::Scan);
        queue.push(first.clone());
        queue.push(first.clone());
        let active = queue.pop().unwrap();
        queue.push(first);
        queue.push(job("a", "Work", Task::Scan));
        queue.push(job("a", "Archive", Task::Scan));
        let second = queue.pop().unwrap();
        queue.push(job("b", "Archive", Task::Scan));
        let third = queue.pop().unwrap();
        assert_eq!(third.account.email, "b");
        queue.finish(&active, true);
        assert_eq!(queue.pop().unwrap().folder, "Archive");
        queue.finish(&second, true);
        queue.finish(&third, true);
        queue.close();
    }

    #[test]
    fn pop_batch_coalesces_same_folder_bodies_and_requeues_on_interrupt() {
        let queue = SyncQueue::default();
        for uid in 1..=5 {
            queue.push(job(
                "a",
                "INBOX",
                Task::Body {
                    validity: 7,
                    uid,
                    preview: true,
                    timestamp: uid as i64,
                },
            ));
        }
        queue.push(job(
            "a",
            "INBOX",
            Task::Body {
                validity: 7,
                uid: 99,
                preview: false,
                timestamp: 99,
            },
        ));
        let batch = queue.pop_batch(4).unwrap();
        let uids: Vec<u32> = batch
            .iter()
            .map(|j| match j.task {
                Task::Body { uid, .. } => uid,
                _ => panic!("expected body"),
            })
            .collect();
        assert_eq!(uids, vec![5, 4, 3, 2]);
        assert!(queue.checkpoint_batch(&batch).is_ok());
        queue.pause_for_opened(true);
        assert!(queue.checkpoint_batch(&batch).is_err());
        queue.finish_batch(&batch, false);
        assert_eq!(queue.status().unwrap().failed, 0);
        assert_eq!(queue.queued_len(), 6);
        queue.pause_for_opened(false);
        let resumed = queue.pop_batch(10).unwrap();
        assert_eq!(resumed.len(), 5);
        queue.finish_batch(&resumed, true);
        let non_preview = queue.pop_batch(10).unwrap();
        assert_eq!(non_preview.len(), 1);
        queue.finish_batch(&non_preview, true);
        assert_eq!(queue.queued_len(), 0);
        queue.close();
    }
}
