use super::*;
use models::settings::{McpSettings, Settings};
use std::path::PathBuf;

impl State {
    pub(super) fn connect_mcp_settings(
        self: &Rc<Self>,
        settings_window: &ui::settings::SettingsWindow,
        path: PathBuf,
    ) {
        let Some(service) = self.mcp.borrow().clone() else {
            return;
        };
        let page = settings_window.mcp.clone();
        let toasts = settings_window.toasts.clone();
        let initial = self.settings.borrow().mcp.clone();
        page.sync(&initial, &service.status());

        let apply_change = {
            let weak = Rc::downgrade(self);
            let service = service.clone();
            let page = page.clone();
            let toasts = toasts.clone();
            let path = path.clone();
            Rc::new(move |next: McpSettings, notify: bool| {
                let Some(state) = weak.upgrade() else { return };
                match service.apply(next.clone()) {
                    Ok(status) => {
                        let persisted = McpSettings {
                            enabled: status.running,
                            autostart: next.autostart,
                            port: status.port,
                        };
                        state.settings.borrow_mut().mcp = persisted.clone();
                        if let Err(error) = Settings::update(&path, |saved| {
                            saved.mcp = persisted.clone();
                        }) {
                            eprintln!("Could not save MCP settings: {error}");
                            toasts.add_toast(adw::Toast::new("Could not save MCP settings"));
                        } else if notify {
                            toasts.add_toast(adw::Toast::new(if status.running {
                                "MCP server running"
                            } else {
                                "MCP server stopped"
                            }));
                        }
                        page.sync(&persisted, &status);
                    }
                    Err(error) => {
                        let status = service.status();
                        let fallback = McpSettings {
                            enabled: status.running,
                            autostart: next.autostart,
                            port: next.port,
                        };
                        state.settings.borrow_mut().mcp = fallback.clone();
                        page.sync(&fallback, &status);
                        toasts.add_toast(adw::Toast::new(&format!(
                            "Could not start MCP server: {error}"
                        )));
                    }
                }
            })
        };

        let apply_enabled = apply_change.clone();
        let page_enabled = page.clone();
        let weak_enabled = Rc::downgrade(self);
        page.enabled.connect_active_notify(move |row| {
            if page_enabled.updating.get() {
                return;
            }
            let Some(state) = weak_enabled.upgrade() else {
                return;
            };
            let mut next = state.settings.borrow().mcp.clone();
            next.enabled = row.is_active();
            next.port = page_enabled.port.value().round() as u16;
            apply_enabled(next, true);
        });

        let page_autostart = page.clone();
        let weak_autostart = Rc::downgrade(self);
        let path_autostart = path.clone();
        let toasts_autostart = toasts.clone();
        page.autostart.connect_active_notify(move |row| {
            if page_autostart.updating.get() {
                return;
            }
            let Some(state) = weak_autostart.upgrade() else {
                return;
            };
            let autostart = row.is_active();
            state.settings.borrow_mut().mcp.autostart = autostart;
            if let Err(error) = Settings::update(&path_autostart, |saved| {
                saved.mcp.autostart = autostart;
            }) {
                eprintln!("Could not save MCP autostart setting: {error}");
                toasts_autostart.add_toast(adw::Toast::new("Could not save MCP settings"));
            }
        });

        let pending_port: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let page_port = page.clone();
        let weak_port = Rc::downgrade(self);
        let apply_port = apply_change.clone();
        page.port.connect_value_notify(move |row| {
            if page_port.updating.get() {
                return;
            }
            if let Some(source) = pending_port.borrow_mut().take() {
                source.remove();
            }
            let new_port = row.value().round() as u16;
            let pending = pending_port.clone();
            let weak = weak_port.clone();
            let apply = apply_port.clone();
            let source = glib::timeout_add_local_once(Duration::from_millis(350), move || {
                pending.borrow_mut().take();
                let Some(state) = weak.upgrade() else { return };
                let mut next = state.settings.borrow().mcp.clone();
                if next.port == new_port {
                    return;
                }
                next.port = new_port;
                apply(next, false);
            });
            *pending_port.borrow_mut() = Some(source);
        });

        let service_endpoint = service.clone();
        let toasts_endpoint = toasts.clone();
        page.copy_endpoint.connect_clicked(move |button| {
            button.clipboard().set_text(&service_endpoint.status().url);
            toasts_endpoint.add_toast(adw::Toast::new("Copied MCP endpoint URL"));
        });

        let info_path = service.info_path().to_path_buf();
        let toasts_discovery = toasts.clone();
        page.copy_discovery.connect_clicked(move |button| {
            button
                .clipboard()
                .set_text(&info_path.display().to_string());
            toasts_discovery.add_toast(adw::Toast::new("Copied connection file path"));
        });

        let prompt_path = service.info_path().to_path_buf();
        page.copy_prompt.connect_clicked(move |button| {
            let prompt = crate::mcp::service::agent_setup_prompt(&prompt_path);
            button.clipboard().set_text(&prompt);
            toasts.add_toast(adw::Toast::new("Copied agent setup prompt"));
        });
    }
}
