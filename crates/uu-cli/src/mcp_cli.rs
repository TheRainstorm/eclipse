//! Minimal local stdio MCP server for controlling live Eclipse stream windows.
//!
//! The server never accepts a network address or launches a shell. Every tool
//! call is forwarded through the same private, HMAC-authenticated local
//! workspace endpoint used by the GUI's single-instance handoff.
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use uu_core::{
    local_workspace::{call_control, ControlCommand, ControlRequest, ControlResponse},
    Config,
};

const DEFAULT_PROTOCOL: &str = "2024-11-05";
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

pub fn run(config: Config) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line.context("读取 MCP stdin 失败")?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                write_message(
                    &mut stdout,
                    &json!({"jsonrpc":"2.0","id":Value::Null,"error":{"code":-32700,"message":error.to_string()}}),
                )?;
                continue;
            }
        };
        let Some(id) = request.get("id").cloned() else {
            // MCP notifications, including notifications/initialized, have no response.
            continue;
        };
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        let response = match method {
            "initialize" => {
                let protocol = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PROTOCOL);
                json!({
                    "protocolVersion": protocol,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "eclipse-local", "version": env!("CARGO_PKG_VERSION")}
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": tools()}),
            "tools/call" => match call_tool(&config, &params) {
                Ok((text, is_error)) => json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": is_error
                }),
                Err(error) => json!({
                    "content": [{"type": "text", "text": error.to_string()}],
                    "isError": true
                }),
            },
            _ => {
                write_message(
                    &mut stdout,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not found"}}),
                )?;
                continue;
            }
        };
        write_message(&mut stdout, &json!({"jsonrpc":"2.0","id":id,"result":response}))?;
    }
    Ok(())
}

fn write_message(stdout: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *stdout, value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "eclipse_list_sessions",
            "description": "List live Eclipse stream sessions and whether their file-transfer direct channel is available.",
            "inputSchema": {"type":"object","additionalProperties":false}
        }),
        json!({
            "name": "eclipse_list_transfers",
            "description": "List file transfers for a live stream session.",
            "inputSchema": {"type":"object","properties":{"session":{"type":"integer","minimum":1}},"additionalProperties":false}
        }),
        json!({
            "name": "eclipse_send_file",
            "description": "Send an absolute local file path from the controller to the current remote host.",
            "inputSchema": {
                "type":"object",
                "properties":{
                    "path":{"type":"string","description":"Absolute local file path"},
                    "session":{"type":"integer","minimum":1}
                },
                "required":["path"],
                "additionalProperties":false
            }
        }),
        json!({
            "name": "eclipse_dismiss_finished",
            "description": "Remove all completed, cancelled and failed transfer rows from the HUD.",
            "inputSchema": {"type":"object","properties":{"session":{"type":"integer","minimum":1}},"additionalProperties":false}
        }),
        json!({
            "name": "eclipse_wait_transfer",
            "description": "Wait until a transfer reaches a terminal state, then return its final snapshot.",
            "inputSchema": {
                "type":"object",
                "properties":{
                    "session":{"type":"integer","minimum":1},
                    "transfer_id":{"type":"integer","minimum":1},
                    "timeout_ms":{"type":"integer","minimum":100,"maximum":600000}
                },
                "required":["transfer_id"],
                "additionalProperties":false
            }
        }),
    ]
}

fn call_tool(config: &Config, params: &Value) -> Result<(String, bool)> {
    let name = params.get("name").and_then(Value::as_str).context("tools/call 缺少 name")?;
    let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    match name {
        "eclipse_list_sessions" => {
            let sessions = list_sessions(config)?;
            Ok((serde_json::to_string(&sessions)?, false))
        }
        "eclipse_list_transfers" => {
            let session = requested_session(&arguments)?;
            let (workspace, id) = resolve_session(config, session)?;
            let response = control(
                &workspace,
                ControlCommand::ListTransfers { session: Some(id) },
            )?;
            Ok((serde_json::to_string(&response)?, !response.ok))
        }
        "eclipse_send_file" => {
            let path = arguments.get("path").and_then(Value::as_str).context("send_file 缺少 path")?;
            let path = PathBuf::from(path);
            anyhow::ensure!(path.is_absolute(), "path 必须是绝对路径");
            let session = requested_session(&arguments)?;
            let (workspace, id) = resolve_session(config, session)?;
            let response = control(
                &workspace,
                ControlCommand::SendFile { session: Some(id), path },
            )?;
            Ok((serde_json::to_string(&response)?, !response.ok))
        }
        "eclipse_dismiss_finished" => {
            let session = requested_session(&arguments)?;
            let (workspace, id) = resolve_session(config, session)?;
            let response = control(
                &workspace,
                ControlCommand::DismissFinished { session: Some(id) },
            )?;
            Ok((serde_json::to_string(&response)?, !response.ok))
        }
        "eclipse_wait_transfer" => {
            let transfer_id = arguments.get("transfer_id").and_then(Value::as_u64).context("wait_transfer 缺少 transfer_id")?;
            let timeout_ms = arguments.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000).clamp(100, 600_000);
            let session = requested_session(&arguments)?;
            let (workspace, id) = resolve_session(config, session)?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                let response = control(&workspace, ControlCommand::ListTransfers { session: Some(id) })?;
                if !response.ok {
                    return Ok((serde_json::to_string(&response)?, true));
                }
                if let Some(transfer) = response.result.get("transfers").and_then(Value::as_array).and_then(|items| items.iter().find(|item| item.get("transfer_id").and_then(Value::as_u64) == Some(transfer_id))) {
                    if terminal(transfer.get("status")) {
                        return Ok((serde_json::to_string(transfer)?, false));
                    }
                }
                anyhow::ensure!(Instant::now() < deadline, "等待文件传输超时");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        _ => anyhow::bail!("未知工具：{name}"),
    }
}

fn requested_session(arguments: &Value) -> Result<Option<u64>> {
    match arguments.get("session") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).context("session 必须是整数"),
    }
}

fn terminal(status: Option<&Value>) -> bool {
    let Some(status) = status else { return false; };
    status.as_str().is_some_and(|value| value.eq_ignore_ascii_case("completed") || value.eq_ignore_ascii_case("cancelled") || value.eq_ignore_ascii_case("failed"))
        || status.as_object().is_some_and(|map| ["Completed", "Cancelled", "Failed"].iter().any(|key| map.contains_key(*key)))
}

fn control(directory: &Path, command: ControlCommand) -> Result<ControlResponse> {
    let request = ControlRequest {
        request_id: NEXT_REQUEST.fetch_add(1, Ordering::AcqRel),
        command,
    };
    call_control(directory, &request)
}

fn workspaces(config: &Config) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(&config.data_dir) else {
        return Ok(found);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("stream-workspace-v3-") && entry.path().join("endpoint.json").is_file() {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

fn list_sessions(config: &Config) -> Result<Value> {
    let mut sessions = Vec::new();
    for workspace in workspaces(config)? {
        let Ok(response) = control(&workspace, ControlCommand::Status) else { continue; };
        if !response.ok {
            continue;
        }
        if let Some(items) = response.result.get("sessions").and_then(Value::as_array) {
            for item in items {
                let mut item = item.clone();
                if let Some(map) = item.as_object_mut() {
                    map.insert("workspace".into(), json!(workspace.display().to_string()));
                }
                sessions.push(item);
            }
        }
    }
    Ok(json!({"sessions": sessions}))
}

fn resolve_session(config: &Config, requested: Option<u64>) -> Result<(PathBuf, u64)> {
    let sessions = list_sessions(config)?;
    let items = sessions.get("sessions").and_then(Value::as_array).context("读取活动会话失败")?;
    let candidates: Vec<_> = items.iter().filter_map(|item| {
        let id = item.get("session")?.as_u64()?;
        let workspace = item.get("workspace")?.as_str()?;
        (requested.is_none() || requested == Some(id)).then(|| (PathBuf::from(workspace), id))
    }).collect();
    match candidates.as_slice() {
        [(workspace, id)] => Ok((workspace.clone(), *id)),
        [] if requested.is_some() => anyhow::bail!("指定的会话不存在"),
        [] => anyhow::bail!("没有活动的串流会话"),
        _ => anyhow::bail!("存在多个活动会话，请指定 session"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_have_stable_unique_names_and_bounded_wait_schema() {
        let tools = tools();
        let names: Vec<_> = tools.iter().filter_map(|tool| tool.get("name").and_then(Value::as_str)).collect();
        assert_eq!(names, ["eclipse_list_sessions", "eclipse_list_transfers", "eclipse_send_file", "eclipse_dismiss_finished", "eclipse_wait_transfer"]);
        let wait = tools.iter().find(|tool| tool["name"] == "eclipse_wait_transfer").unwrap();
        assert_eq!(wait["inputSchema"]["properties"]["timeout_ms"]["maximum"], 600000);
    }

    #[test]
    fn terminal_states_cover_both_legacy_and_enum_json_shapes() {
        assert!(terminal(Some(&json!("Completed"))));
        assert!(terminal(Some(&json!("Cancelled"))));
        assert!(terminal(Some(&json!({"Failed":{"reason":"generated"}}))));
        assert!(!terminal(Some(&json!("Transferring"))));
        assert!(!terminal(None));
    }
}
