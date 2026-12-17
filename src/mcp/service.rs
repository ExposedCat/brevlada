use super::{Server, http::HttpServer};
use crate::models::settings::{DEFAULT_MCP_PORT, McpSettings, Settings};
use anyhow::Result;
use gtk::glib;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveryInfo {
    pub running: bool,
    pub transport: String,
    pub url: String,
    pub host: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub version: String,
    pub stdio: StdioCommands,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StdioCommands {
    pub flatpak: Vec<String>,
    pub native: Vec<String>,
}

impl Default for StdioCommands {
    fn default() -> Self {
        Self {
            flatpak: vec![
                "flatpak".into(),
                "run".into(),
                "com.chipichapa.Brevlada".into(),
                "--mcp".into(),
            ],
            native: vec!["brevlada".into(), "--mcp".into()],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub running: bool,
    pub port: u16,
    pub url: String,
    pub info_path: PathBuf,
    pub error: Option<String>,
}

pub struct Service {
    db_path: PathBuf,
    settings_path: PathBuf,
    info_path: PathBuf,
    http: RefCell<Option<HttpServer>>,
    last_error: RefCell<Option<String>>,
    configured_port: RefCell<u16>,
}

impl Service {
    pub fn new(db_path: PathBuf, settings_path: PathBuf, info_path: PathBuf) -> Self {
        let port = Settings::load(&settings_path)
            .map(|settings| valid_port(settings.mcp.port))
            .unwrap_or(DEFAULT_MCP_PORT);
        Self {
            db_path,
            settings_path,
            info_path,
            http: RefCell::new(None),
            last_error: RefCell::new(None),
            configured_port: RefCell::new(port),
        }
    }

    pub fn default_paths() -> (PathBuf, PathBuf, PathBuf) {
        let data = glib::user_data_dir().join("brevlada");
        let config = glib::user_config_dir().join("brevlada");
        (
            data.join("emails.db"),
            config.join("settings.json"),
            data.join("mcp.json"),
        )
    }

    pub fn info_path(&self) -> &Path {
        &self.info_path
    }

    pub fn start_if_configured(&self) {
        match Settings::load(&self.settings_path) {
            Ok(settings) => {
                let port = valid_port(settings.mcp.port);
                *self.configured_port.borrow_mut() = port;
                if settings.mcp.enabled && settings.mcp.autostart {
                    if let Err(error) = self.start_on(port) {
                        eprintln!("Could not autostart MCP HTTP server: {error:#}");
                    }
                } else {
                    self.write_discovery(false, port);
                }
            }
            Err(error) => eprintln!("Could not read MCP settings on startup: {error}"),
        }
    }

    pub fn apply(&self, config: McpSettings) -> Result<Status> {
        let port = valid_port(config.port);
        *self.configured_port.borrow_mut() = port;
        if config.enabled {
            let already_on_port = self
                .http
                .borrow()
                .as_ref()
                .is_some_and(|server| server.port() == port);
            if !already_on_port {
                self.stop_inner();
                self.start_on(port)?;
            }
        } else {
            self.stop_inner();
            *self.last_error.borrow_mut() = None;
            self.write_discovery(false, port);
        }
        Ok(self.status())
    }

    pub fn status(&self) -> Status {
        let http = self.http.borrow();
        let (running, port, url) = match http.as_ref() {
            Some(server) => (true, server.port(), server.url()),
            None => {
                let port = *self.configured_port.borrow();
                (false, port, format!("http://127.0.0.1:{port}/mcp"))
            }
        };
        Status {
            running,
            port,
            url,
            info_path: self.info_path.clone(),
            error: self.last_error.borrow().clone(),
        }
    }

    pub fn stop(&self) {
        self.stop_inner();
        let port = *self.configured_port.borrow();
        self.write_discovery(false, port);
    }

    fn start_on(&self, port: u16) -> Result<()> {
        let server = Server::open(self.db_path.clone(), self.settings_path.clone())?;
        match HttpServer::start(port, server) {
            Ok(http) => {
                let bound_port = http.port();
                *self.configured_port.borrow_mut() = bound_port;
                *self.http.borrow_mut() = Some(http);
                *self.last_error.borrow_mut() = None;
                self.write_discovery(true, bound_port);
                Ok(())
            }
            Err(error) => {
                let message = format!("{error:#}");
                *self.last_error.borrow_mut() = Some(message);
                self.write_discovery(false, port);
                Err(error)
            }
        }
    }

    fn stop_inner(&self) {
        if let Some(mut http) = self.http.borrow_mut().take() {
            http.stop();
        }
    }

    fn write_discovery(&self, running: bool, port: u16) {
        let info = discovery_info(running, port);
        if let Some(parent) = self.info_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&info)
            && let Err(error) = glib::file_set_contents(&self.info_path, &bytes)
        {
            eprintln!("Could not write MCP discovery file: {error}");
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn discovery_info(running: bool, port: u16) -> DiscoveryInfo {
    let port = valid_port(port);
    DiscoveryInfo {
        running,
        transport: "streamable-http".into(),
        url: format!("http://127.0.0.1:{port}/mcp"),
        host: "127.0.0.1".into(),
        port,
        pid: running.then(std::process::id),
        version: env!("CARGO_PKG_VERSION").into(),
        stdio: StdioCommands::default(),
    }
}

pub fn read_info_json() -> Result<String> {
    let (_, settings_path, info_path) = Service::default_paths();
    if let Ok(raw) = std::fs::read_to_string(&info_path)
        && let Ok(parsed) = serde_json::from_str::<DiscoveryInfo>(&raw)
    {
        return Ok(serde_json::to_string_pretty(&parsed)?);
    }
    let port = Settings::load(&settings_path)
        .map(|settings| valid_port(settings.mcp.port))
        .unwrap_or(DEFAULT_MCP_PORT);
    Ok(serde_json::to_string_pretty(&discovery_info(false, port))?)
}

pub fn agent_setup_prompt(info_path: &Path) -> String {
    format!(
        "Read {} to get Brevlada's local MCP server endpoint and configure it as an MCP server so you have access to my email.",
        info_path.display()
    )
}

fn valid_port(port: u16) -> u16 {
    if port < 1024 { DEFAULT_MCP_PORT } else { port }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_starts_stops_updates_discovery_file_and_switches_ports() {
        let dir = std::env::temp_dir().join(format!(
            "brevlada-mcp-service-{}",
            glib::uuid_string_random()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("emails.db");
        let settings = dir.join("settings.json");
        let info = dir.join("mcp.json");

        let service = Service::new(db, settings, info.clone());
        service.start_if_configured();
        assert!(!service.status().running);
        let initial: DiscoveryInfo =
            serde_json::from_slice(&std::fs::read(&info).unwrap()).unwrap();
        assert!(!initial.running);
        assert_eq!(initial.port, DEFAULT_MCP_PORT);

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let free_port = listener.local_addr().unwrap().port();
        drop(listener);

        let started = service
            .apply(McpSettings {
                enabled: true,
                autostart: true,
                port: free_port,
            })
            .unwrap();
        assert!(started.running);
        assert_eq!(started.port, free_port);
        assert_eq!(started.url, format!("http://127.0.0.1:{free_port}/mcp"));
        let live: DiscoveryInfo = serde_json::from_slice(&std::fs::read(&info).unwrap()).unwrap();
        assert!(live.running);
        assert_eq!(live.port, free_port);
        assert_eq!(live.url, started.url);
        assert!(live.pid.is_some());

        service.stop();
        assert!(!service.status().running);
        let stopped: DiscoveryInfo =
            serde_json::from_slice(&std::fs::read(&info).unwrap()).unwrap();
        assert!(!stopped.running);
        assert!(stopped.pid.is_none());

        let _ = std::fs::remove_dir_all(dir);
    }
}
