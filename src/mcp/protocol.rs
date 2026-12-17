use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_VERSION: &str = "2025-06-18";

const INSTRUCTIONS: &str = "Brevlada mail MCP server connected to GNOME Online Accounts and Brevlada's local SQLite cache. \
Call list_accounts first when multiple accounts exist; if only one account is configured, the account parameter may be omitted. \
Message operations identify messages by (account, folder, uid). \
Use list_messages or search_messages to discover UIDs, read_message or read_thread to inspect content, and get_attachment to inspect or save attachments. \
Destructive operations (delete_messages with permanent=true, manage_folder delete) permanently remove data on the IMAP server.";

#[derive(Deserialize)]
struct Request {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct Response {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Serialize)]
struct RpcError {
    code: i32,
    message: String,
}

#[derive(Deserialize)]
struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    protocol_version: Option<String>,
}

#[derive(Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

pub enum DispatchError {
    InvalidParams(String),
    ToolFailed(String),
}

pub fn serve<R: BufRead, W: Write, F>(mut reader: R, mut writer: W, mut dispatch: F) -> Result<()>
where
    F: FnMut(&str, Value) -> std::result::Result<Value, DispatchError>,
{
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handle_line(trimmed, &mut dispatch).0 {
            serde_json::to_writer(&mut writer, &response)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

pub(crate) fn handle_value<F>(value: Value, dispatch: &mut F) -> (Option<Value>, bool)
where
    F: FnMut(&str, Value) -> std::result::Result<Value, DispatchError>,
{
    let request: Request = match serde_json::from_value(value) {
        Ok(request) => request,
        Err(error) => {
            return (
                Some(
                    serde_json::to_value(error_response(
                        Value::Null,
                        -32600,
                        format!("Invalid Request: {error}"),
                    ))
                    .unwrap(),
                ),
                false,
            );
        }
    };
    let is_init = request.method == "initialize";
    let response =
        handle_request(request, dispatch).map(|response| serde_json::to_value(response).unwrap());
    (response, is_init)
}

fn handle_line<F>(line: &str, dispatch: &mut F) -> (Option<Response>, bool)
where
    F: FnMut(&str, Value) -> std::result::Result<Value, DispatchError>,
{
    let request: Request = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(error) => {
            return (
                Some(error_response(
                    Value::Null,
                    -32700,
                    format!("Parse error: {error}"),
                )),
                false,
            );
        }
    };
    let is_init = request.method == "initialize";
    (handle_request(request, dispatch), is_init)
}

fn handle_request<F>(request: Request, dispatch: &mut F) -> Option<Response>
where
    F: FnMut(&str, Value) -> std::result::Result<Value, DispatchError>,
{
    let id = request.id?;
    Some(match request.method.as_str() {
        "initialize" => {
            let params: InitializeParams =
                serde_json::from_value(request.params).unwrap_or(InitializeParams {
                    protocol_version: None,
                });
            let version = params
                .protocol_version
                .as_deref()
                .filter(|version| SUPPORTED_VERSIONS.contains(version))
                .unwrap_or(DEFAULT_VERSION);
            ok_response(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "brevlada",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": INSTRUCTIONS
                }),
            )
        }
        "ping" => ok_response(id, json!({})),
        "tools/list" => ok_response(id, json!({ "tools": super::schema::tools() })),
        "tools/call" => match serde_json::from_value::<ToolCallParams>(request.params) {
            Ok(params) => {
                let arguments = if params.arguments.is_null() {
                    json!({})
                } else {
                    params.arguments
                };
                match dispatch(&params.name, arguments) {
                    Ok(value) => ok_response(
                        id,
                        json!({
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                            }],
                            "isError": false
                        }),
                    ),
                    Err(DispatchError::InvalidParams(message)) => {
                        error_response(id, -32602, message)
                    }
                    Err(DispatchError::ToolFailed(message)) => ok_response(
                        id,
                        json!({
                            "content": [{
                                "type": "text",
                                "text": message
                            }],
                            "isError": true
                        }),
                    ),
                }
            }
            Err(error) => error_response(id, -32602, format!("Invalid tool call params: {error}")),
        },
        other => error_response(id, -32601, format!("Method not found: {other}")),
    })
}

fn ok_response(id: Value, result: Value) -> Response {
    Response {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    }
}

fn error_response(id: Value, code: i32, message: String) -> Response {
    Response {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(RpcError { code, message }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn run_exchange(input: &str) -> Vec<Value> {
        let mut output = Vec::new();
        serve(
            Cursor::new(input.as_bytes()),
            &mut output,
            |name, args| match name {
                "echo" => Ok(json!({ "echo": args })),
                "fail" => Err(DispatchError::ToolFailed("imap offline".into())),
                other => Err(DispatchError::InvalidParams(format!(
                    "Unknown tool: {other}"
                ))),
            },
        )
        .unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn handles_mcp_handshake_notifications_tools_and_errors() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"echo\",\"arguments\":{\"x\":1}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"fail\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",\"params\":{\"name\":\"missing\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"unknown/method\"}\n",
            "not valid json\n",
        );
        let responses = run_exchange(input);
        assert_eq!(responses.len(), 8);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(responses[0]["result"]["serverInfo"]["name"], "brevlada");
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));
        assert_eq!(responses[2]["id"], 3);
        assert!(responses[2]["result"]["tools"].as_array().unwrap().len() >= 20);
        assert_eq!(responses[3]["id"], 4);
        assert_eq!(responses[3]["result"]["isError"], false);
        assert!(
            responses[3]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("\"x\": 1")
        );
        assert_eq!(responses[4]["id"], 5);
        assert_eq!(responses[4]["result"]["isError"], true);
        assert_eq!(responses[4]["result"]["content"][0]["text"], "imap offline");
        assert_eq!(responses[5]["id"], 6);
        assert_eq!(responses[5]["error"]["code"], -32602);
        assert_eq!(responses[6]["id"], 7);
        assert_eq!(responses[6]["error"]["code"], -32601);
        assert_eq!(responses[7]["error"]["code"], -32700);
    }
}
