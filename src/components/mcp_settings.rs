use crate::{
    mcp,
    models::settings::{DEFAULT_MCP_PORT, McpSettings},
};
use adw::prelude::*;
use std::{cell::Cell, rc::Rc};

pub struct McpSettingsPage {
    pub page: adw::PreferencesPage,
    pub enabled: adw::SwitchRow,
    pub autostart: adw::SwitchRow,
    pub port: adw::SpinRow,
    pub endpoint: adw::ActionRow,
    pub discovery: adw::ActionRow,
    pub copy_endpoint: gtk::Button,
    pub copy_discovery: gtk::Button,
    pub copy_prompt: gtk::Button,
    status: gtk::Label,
    pub updating: Cell<bool>,
}

impl McpSettingsPage {
    pub fn new() -> Rc<Self> {
        let page = adw::PreferencesPage::builder()
            .title("MCP server")
            .icon_name("network-server-symbolic")
            .build();

        let server_group = adw::PreferencesGroup::builder()
            .title("HTTP server")
            .description("Allow local AI agents to read, search, organize, and send mail via Model Context Protocol.")
            .build();
        let enabled = adw::SwitchRow::builder()
            .title("Enable MCP server")
            .subtitle("Listen on 127.0.0.1 using Streamable HTTP")
            .active(false)
            .build();
        let autostart = adw::SwitchRow::builder()
            .title("Start automatically")
            .subtitle("Launch the MCP server whenever Brevlada starts, including at login")
            .active(true)
            .build();
        let adjustment =
            gtk::Adjustment::new(f64::from(DEFAULT_MCP_PORT), 1024.0, 65535.0, 1.0, 10.0, 0.0);
        let port = adw::SpinRow::builder()
            .title("Port")
            .subtitle("Localhost port (default 38471)")
            .adjustment(&adjustment)
            .numeric(true)
            .digits(0)
            .build();
        server_group.add(&enabled);
        server_group.add(&autostart);
        server_group.add(&port);
        page.add(&server_group);

        let connection_group = adw::PreferencesGroup::builder()
            .title("Connection")
            .description(
                "Agents can read the connection file to auto-discover the current URL and port.",
            )
            .build();
        let status = gtk::Label::builder()
            .label("Stopped")
            .valign(gtk::Align::Center)
            .css_classes(["dim-label", "caption"])
            .build();
        let copy_endpoint = super::button("edit-copy-symbolic", "Copy endpoint URL");
        let endpoint = adw::ActionRow::builder()
            .title("Endpoint")
            .subtitle(format!("http://127.0.0.1:{DEFAULT_MCP_PORT}/mcp"))
            .subtitle_selectable(true)
            .build();
        endpoint.add_suffix(&status);
        endpoint.add_suffix(&copy_endpoint);

        let copy_discovery = super::button("edit-copy-symbolic", "Copy connection file path");
        let discovery = adw::ActionRow::builder()
            .title("Connection file")
            .subtitle_selectable(true)
            .build();
        discovery.add_suffix(&copy_discovery);

        let copy_prompt = super::button("edit-copy-symbolic", "Copy agent setup prompt");
        let setup = adw::ActionRow::builder()
            .title("Agent setup prompt")
            .subtitle("Copy a ready prompt so your AI agent connects to Brevlada automatically")
            .build();
        setup.add_suffix(&copy_prompt);

        connection_group.add(&endpoint);
        connection_group.add(&discovery);
        connection_group.add(&setup);
        page.add(&connection_group);

        Rc::new(Self {
            page,
            enabled,
            autostart,
            port,
            endpoint,
            discovery,
            copy_endpoint,
            copy_discovery,
            copy_prompt,
            status,
            updating: Cell::new(false),
        })
    }

    pub fn sync(&self, config: &McpSettings, status: &mcp::Status) {
        self.updating.set(true);
        self.enabled.set_active(status.running);
        self.autostart.set_active(config.autostart);
        self.port.set_value(f64::from(status.port));
        self.endpoint.set_subtitle(&status.url);
        self.discovery
            .set_subtitle(&status.info_path.display().to_string());
        self.status.remove_css_class("success");
        self.status.remove_css_class("error");
        self.status.remove_css_class("dim-label");
        if status.running {
            self.status.set_label("Running");
            self.status.add_css_class("success");
        } else if status.error.is_some() {
            self.status.set_label("Error");
            self.status.add_css_class("error");
        } else {
            self.status.set_label("Stopped");
            self.status.add_css_class("dim-label");
        }
        self.updating.set(false);
    }
}
