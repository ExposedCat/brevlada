mod notifications;

use crate::{
    backend::worker::{self, Command, Event},
    mcp,
    models::settings::Settings,
    theme,
};
use adw::prelude::*;
use gtk::{gio, glib};
use std::{cell::RefCell, collections::HashSet, rc::Rc, time::Duration};

type Listener = Box<dyn Fn(Event)>;

pub struct Engine {
    pub worker: Rc<worker::Worker>,
    pub mcp: Rc<mcp::Service>,
    listener: RefCell<Option<Listener>>,
    timer: RefCell<Option<glib::SourceId>>,
    notified: RefCell<HashSet<(String, String, u32, u32)>>,
    accounts: RefCell<HashSet<String>>,
    app: glib::WeakRef<adw::Application>,
}

impl Engine {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let (db_path, settings_path, info_path) = mcp::Service::default_paths();
        let (worker, events) = worker::start(db_path.clone());
        let mcp = Rc::new(mcp::Service::new(db_path, settings_path, info_path));
        mcp.start_if_configured();
        let engine = Rc::new(Self {
            worker: Rc::new(worker),
            mcp,
            listener: RefCell::default(),
            timer: RefCell::default(),
            notified: RefCell::default(),
            accounts: RefCell::default(),
            app: app.downgrade(),
        });
        notifications::install_actions(app, &engine);
        let weak = Rc::downgrade(&engine);
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(engine) = weak.upgrade() else { break };
                engine.event(event);
            }
        });
        let weak = Rc::downgrade(&engine);
        *engine.timer.borrow_mut() = Some(glib::timeout_add_local(
            Duration::from_secs(theme::SYNC_SECONDS),
            move || {
                let Some(engine) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let _ = engine.worker.send(Command::Discover);
                engine.worker.sync();
                glib::ControlFlow::Continue
            },
        ));
        let _ = engine.worker.send(Command::Discover);
        engine
    }

    pub fn attach(&self, listener: impl Fn(Event) + 'static) {
        *self.listener.borrow_mut() = Some(Box::new(listener));
    }

    pub fn detach(&self) {
        self.listener.borrow_mut().take();
        self.worker.select(self.worker.next_request());
        crate::components::body_renderer::clear();
    }

    pub fn stop(&self) {
        self.detach();
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.remove();
        }
        self.mcp.stop();
        self.worker.stop();
    }

    pub fn flush_notifications(&self) {
        let _ = self.worker.send(Command::FlushNotifications);
    }

    fn event(&self, event: Event) {
        match &event {
            Event::Accounts(accounts) => {
                self.worker.retain_accounts(accounts);
                *self.accounts.borrow_mut() = accounts
                    .iter()
                    .map(|account| account.email.clone())
                    .collect();
                for account in accounts {
                    self.worker.register(account.clone(), false);
                }
            }
            Event::SidebarReady if self.listener.borrow().is_none() => self.worker.sync(),
            Event::NotificationActionFinished(account, validity, uid, error) => {
                if let Some(app) = self.app.upgrade() {
                    if let Some(error) = error {
                        let notification = gio::Notification::new("Could not update message");
                        notification.set_body(Some(error));
                        app.send_notification(Some("notification-action-error"), &notification);
                    } else {
                        app.withdraw_notification(&format!("new-mail-{account}-{validity}-{uid}"));
                    }
                }
            }
            _ => {}
        }
        if let Event::NewMail {
            account,
            folder,
            validity,
            messages,
            icons,
        } = event
        {
            if let Some(app) = self.app.upgrade()
                && !app.is_action_enabled("background")
            {
                return;
            }
            let uids: Vec<_> = messages.iter().map(|message| message.uid).collect();
            let fresh: Vec<_> = messages
                .iter()
                .filter(|message| {
                    self.notified.borrow_mut().insert((
                        account.clone(),
                        folder.clone(),
                        validity,
                        message.uid,
                    ))
                })
                .collect();
            if let Some(app) = self.app.upgrade()
                && !fresh.is_empty()
                && self.accounts.borrow().contains(&account)
            {
                for delivery in notifications::deliveries(&account, validity, &fresh) {
                    let notification = delivery.notification(&account, validity, &icons);
                    app.send_notification(Some(&delivery.id), &notification);
                }
            }
            let _ = self.worker.send(Command::NotificationsHandled {
                account,
                folder,
                validity,
                uids,
            });
        } else if let Some(listener) = self.listener.borrow().as_ref() {
            listener(event);
        }
    }
}

pub fn settings() -> anyhow::Result<Settings> {
    Settings::load(&glib::user_config_dir().join("brevlada/settings.json"))
}

pub fn save_background(keep_checking: bool, start_at_login: bool) -> anyhow::Result<()> {
    let path = glib::user_config_dir().join("brevlada/settings.json");
    Settings::update(&path, |settings| {
        settings.background_service = keep_checking;
        settings.start_at_login = start_at_login;
    })
}
