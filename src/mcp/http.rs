use super::{Server, protocol, tools};
use anyhow::{Context, Result, bail, ensure};
use gtk::glib;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_HEADER_LINES: usize = 128;

pub(crate) struct HttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HttpServer {
    pub fn start(port: u16, server: Server) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .with_context(|| format!("Could not bind MCP HTTP server to 127.0.0.1:{port}"))?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let state = Arc::new(Mutex::new(server));
        let sessions = Arc::new(Mutex::new(HashSet::<String>::new()));
        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(stream) = incoming else {
                    continue;
                };
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let state = state.clone();
                let sessions = sessions.clone();
                let bound_port = addr.port();
                thread::spawn(move || {
                    let _ = handle_connection(stream, bound_port, &state, &sessions);
                });
            }
        });
        Ok(Self {
            addr,
            stop,
            thread: Some(handle),
        })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.addr.port())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn handle_connection(
    stream: TcpStream,
    port: u16,
    server: &Arc<Mutex<Server>>,
    sessions: &Arc<Mutex<HashSet<String>>>,
) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_nodelay(true);
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let request = match read_request(&mut reader) {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(error) => {
            write_response(
                &mut writer,
                400,
                "Bad Request",
                &[],
                Some((
                    "application/json",
                    json!({ "error": error.to_string() }).to_string().as_bytes(),
                )),
            )?;
            return Ok(());
        }
    };
    if !allowed_host(request.headers.get("host").map(String::as_str), port)
        || !allowed_origin(request.headers.get("origin").map(String::as_str))
    {
        write_response(
            &mut writer,
            403,
            "Forbidden",
            &[],
            Some((
                "application/json",
                br#"{"error":"Forbidden host or origin"}"#,
            )),
        )?;
        return Ok(());
    }
    let path = request
        .path
        .split('?')
        .next()
        .unwrap_or(request.path.as_str());
    match (request.method.as_str(), path) {
        ("GET", "/health") => {
            let payload = json!({
                "status": "ok",
                "name": "brevlada",
                "version": env!("CARGO_PKG_VERSION"),
                "transport": "streamable-http",
                "port": port,
                "url": format!("http://127.0.0.1:{port}/mcp"),
            })
            .to_string();
            write_response(
                &mut writer,
                200,
                "OK",
                &[],
                Some(("application/json", payload.as_bytes())),
            )?;
        }
        ("GET", "/mcp" | "/") => {
            write_response(
                &mut writer,
                405,
                "Method Not Allowed",
                &[("Allow", "POST, DELETE")],
                Some((
                    "application/json",
                    br#"{"error":"SSE stream not offered; use POST /mcp"}"#,
                )),
            )?;
        }
        ("DELETE", "/mcp" | "/") => {
            if let Some(session_id) = request.headers.get("mcp-session-id")
                && let Ok(mut guard) = sessions.lock()
            {
                guard.remove(session_id);
            }
            write_response(&mut writer, 204, "No Content", &[], None)?;
        }
        ("POST", "/mcp" | "/") => {
            handle_mcp_post(&mut writer, &request, server, sessions)?;
        }
        _ => {
            write_response(
                &mut writer,
                404,
                "Not Found",
                &[],
                Some(("application/json", br#"{"error":"Not found"}"#)),
            )?;
        }
    }
    Ok(())
}

fn handle_mcp_post(
    writer: &mut TcpStream,
    request: &HttpRequest,
    server: &Arc<Mutex<Server>>,
    sessions: &Arc<Mutex<HashSet<String>>>,
) -> Result<()> {
    let payload: Value = match serde_json::from_slice(&request.body) {
        Ok(value) => value,
        Err(error) => {
            let body = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": -32700,
                    "message": format!("Parse error: {error}")
                }
            })
            .to_string();
            write_response(
                writer,
                400,
                "Bad Request",
                &[],
                Some(("application/json", body.as_bytes())),
            )?;
            return Ok(());
        }
    };
    let mut created_session: Option<String> = None;
    let response_body: Option<Value> = {
        let mut guard = server
            .lock()
            .map_err(|error| anyhow::anyhow!("MCP server lock poisoned: {error}"))?;
        let mut dispatch = |name: &str, args: Value| tools::dispatch(&mut guard, name, args);
        match payload {
            Value::Array(items) => {
                let mut responses = Vec::new();
                for item in items {
                    let (response, is_init) = protocol::handle_value(item, &mut dispatch);
                    if is_init && created_session.is_none() {
                        created_session = Some(new_session(sessions));
                    }
                    if let Some(response) = response {
                        responses.push(response);
                    }
                }
                (!responses.is_empty()).then_some(Value::Array(responses))
            }
            single => {
                let (response, is_init) = protocol::handle_value(single, &mut dispatch);
                if is_init {
                    created_session = Some(new_session(sessions));
                }
                response
            }
        }
    };
    let mut extra_headers: Vec<(&str, String)> = Vec::new();
    if let Some(session_id) = created_session {
        extra_headers.push(("MCP-Session-Id", session_id));
    } else if let Some(session_id) = request.headers.get("mcp-session-id") {
        extra_headers.push(("MCP-Session-Id", session_id.clone()));
    }
    let header_refs: Vec<(&str, &str)> = extra_headers
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    match response_body {
        Some(value) => {
            let serialized = serde_json::to_vec(&value)?;
            write_response(
                writer,
                200,
                "OK",
                &header_refs,
                Some(("application/json", &serialized)),
            )?;
        }
        None => {
            write_response(writer, 202, "Accepted", &header_refs, None)?;
        }
    }
    Ok(())
}

fn new_session(sessions: &Arc<Mutex<HashSet<String>>>) -> String {
    let id = glib::uuid_string_random().to_string();
    if let Ok(mut guard) = sessions.lock() {
        guard.insert(id.clone());
    }
    id
}

fn read_request<R: BufRead>(reader: &mut R) -> Result<Option<HttpRequest>> {
    let mut start = String::new();
    if reader.read_line(&mut start)? == 0 {
        return Ok(None);
    }
    let start = start.trim_end_matches(['\r', '\n']);
    if start.is_empty() {
        return Ok(None);
    }
    let mut parts = start.split_whitespace();
    let method = parts.next().context("Missing HTTP method")?.to_owned();
    let path = parts.next().context("Missing HTTP path")?.to_owned();
    let version = parts.next().context("Missing HTTP version")?;
    ensure!(version.starts_with("HTTP/1."), "Unsupported HTTP version");

    let mut headers = HashMap::new();
    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        ensure!(
            reader.read_line(&mut line)? > 0,
            "Unexpected EOF in headers"
        );
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let (key, value) = trimmed.split_once(':').context("Malformed HTTP header")?;
        headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
    }

    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked(reader)?
    } else if let Some(length) = headers.get("content-length") {
        let length: usize = length.parse().context("Invalid Content-Length")?;
        ensure!(length <= MAX_BODY_BYTES, "Request body too large");
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        body
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn read_chunked<R: BufRead>(reader: &mut R) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        ensure!(
            reader.read_line(&mut line)? > 0,
            "Unexpected EOF in chunked body"
        );
        let size_str = line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16).context("Invalid chunk size")?;
        if size == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        ensure!(
            body.len().saturating_add(size) <= MAX_BODY_BYTES,
            "Chunked body too large"
        );
        let offset = body.len();
        body.resize(offset + size, 0);
        reader.read_exact(&mut body[offset..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            bail!("Malformed chunk terminator");
        }
    }
    Ok(body)
}

fn write_response(
    writer: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: Option<(&str, &[u8])>,
) -> Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    match body {
        Some((content_type, bytes)) => {
            head.push_str(&format!(
                "Content-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                bytes.len()
            ));
            writer.write_all(head.as_bytes())?;
            writer.write_all(bytes)?;
        }
        None => {
            head.push_str("Content-Length: 0\r\n\r\n");
            writer.write_all(head.as_bytes())?;
        }
    }
    writer.flush()?;
    Ok(())
}

fn allowed_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return true;
    };
    let lower = host.trim().to_ascii_lowercase();
    lower == format!("127.0.0.1:{port}")
        || lower == format!("localhost:{port}")
        || lower == format!("[::1]:{port}")
        || lower == "127.0.0.1"
        || lower == "localhost"
        || lower == "[::1]"
}

fn allowed_origin(origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let lower = origin.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1:")
        || lower == "http://127.0.0.1"
        || lower.starts_with("http://localhost:")
        || lower == "http://localhost"
        || lower.starts_with("http://[::1]:")
        || lower == "http://[::1]"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Account, Message};
    use std::io::Read;

    fn http_exchange(port: u16, raw: &str) -> (u16, HashMap<String, String>, String) {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        let status_line = lines.next().unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        (status, headers, body.to_owned())
    }

    #[test]
    fn streamable_http_handles_mcp_lifecycle_security_and_shutdown() {
        let temp_dir =
            std::env::temp_dir().join(format!("brevlada-mcp-http-{}", glib::uuid_string_random()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let server = Server::with_accounts(
            temp_dir.join("emails.db"),
            temp_dir.join("settings.json"),
            vec![Account {
                path: String::new(),
                email: "me@example.com".into(),
                name: "Me".into(),
                host: "imap.example.com".into(),
                username: "me@example.com".into(),
                port: 993,
                ssl: true,
                tls: false,
                oauth2: false,
                smtp: None,
            }],
        );
        server
            .storage
            .store(
                "me@example.com",
                "INBOX",
                &Message {
                    uid: 7,
                    subject: "HTTP MCP Test".into(),
                    sender: "friend@example.com".into(),
                    body_loaded: true,
                    body_text: "Works over Streamable HTTP".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        let mut http = HttpServer::start(0, server).unwrap();
        let port = http.port();

        let (status, _, body) = http_exchange(
            port,
            &format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(status, 200);
        let health: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["port"], port);

        let (status, _, _) = http_exchange(
            port,
            "POST /mcp HTTP/1.1\r\nHost: evil.example.com\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert_eq!(status, 403);

        let (status, _, _) = http_exchange(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example.com\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        );
        assert_eq!(status, 403);

        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
        let (status, headers, body) = http_exchange(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        );
        assert_eq!(status, 200);
        let session_id = headers["mcp-session-id"].clone();
        assert!(!session_id.is_empty());
        let init: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "brevlada");

        let notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let (status, _, _) = http_exchange(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost:{port}\r\nMCP-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{notif}",
                notif.len()
            ),
        );
        assert_eq!(status, 202);

        let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_message","arguments":{"uid":7}}}"#;
        let (status, _, body) = http_exchange(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nMCP-Session-Id: {session_id}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{call}\r\n0\r\n\r\n",
                call.len()
            ),
        );
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let msg: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(msg["subject"], "HTTP MCP Test");
        assert_eq!(msg["body_text"], "Works over Streamable HTTP");

        let (status, headers, _) = http_exchange(
            port,
            &format!("GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(status, 405);
        assert_eq!(headers["allow"], "POST, DELETE");

        let (status, _, _) = http_exchange(
            port,
            &format!(
                "DELETE /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nMCP-Session-Id: {session_id}\r\n\r\n"
            ),
        );
        assert_eq!(status, 204);

        http.stop();
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
        let _ = std::fs::remove_dir_all(temp_dir);
    }
}
