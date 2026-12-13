//! Stdio MCP for the current user's live Eclipse stream workspaces.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use uu_core::{
    file_transfer::TransferSnapshot,
    local_workspace::{
        call_control, workspace_active, ControlCommand, ControlRequest, ControlResponse,
        WORKSPACE_PREFIX,
    },
    Config,
};
use uuid::Uuid;

mod preview;

const DEFAULT_PROTOCOL: &str = "2025-06-18";
const MAX_REQUEST: usize = 128 * 1024;
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

pub fn run(config: Config, checkout: Option<&Path>) -> Result<()> {
    let runner = checkout.map(preview::runner).transpose()?;
    serve(io::stdin().lock(), io::stdout().lock(), &config, runner.as_deref())
}

fn serve(mut stdin: impl BufRead, mut stdout: impl Write, config: &Config, runner: Option<&Path>) -> Result<()> {
    let mut line = Vec::new();
    let mut negotiated = false;
    loop {
        line.clear();
        let length = (&mut stdin)
            .take(MAX_REQUEST as u64 + 1)
            .read_until(b'\n', &mut line)
            .context("读取 MCP stdin 失败")?;
        if length == 0 {
            return Ok(());
        }
        if length > MAX_REQUEST {
            write_message(
                &mut stdout,
                &rpc_error(&Value::Null, -32600, "MCP 请求过大"),
            )?;
            return Ok(());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let request: Value = match serde_json::from_slice(&line) {
            Ok(value) => value,
            Err(error) => {
                write_message(
                    &mut stdout,
                    &rpc_error(&Value::Null, -32700, &error.to_string()),
                )?;
                continue;
            }
        };
        let id = request.get("id");
        let method = request.get("method").and_then(Value::as_str);
        if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || method.is_none()
            || id.is_some_and(|id| !(id.is_string() || id.is_i64() || id.is_u64()))
        {
            write_message(
                &mut stdout,
                &rpc_error(&Value::Null, -32600, "无效的 JSON-RPC 请求"),
            )?;
            continue;
        }
        let Some(id) = id else {
            continue;
        }; // Notifications have no response.
        let params = request.get("params").unwrap_or(&Value::Null);
        let result = match method.unwrap() {
            "initialize" => {
                let version = params.get("protocolVersion").and_then(Value::as_str);
                let Some(version) = version.filter(|_| !negotiated) else {
                    write_message(
                        &mut stdout,
                        &rpc_error(id, -32602, "无效的 initialize 请求"),
                    )?;
                    continue;
                };
                let protocol = match version {
                    "2024-11-05" | "2025-03-26" | DEFAULT_PROTOCOL => version,
                    _ => DEFAULT_PROTOCOL,
                };
                negotiated = true;
                json!({
                    "protocolVersion": protocol,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "eclipse-local", "version": env!("CARGO_PKG_VERSION")}
                })
            }
            "ping" => json!({}),
            "tools/list" | "tools/call" if !negotiated => {
                write_message(&mut stdout, &rpc_error(id, -32000, "请先初始化 MCP"))?;
                continue;
            }
            "tools/list" => {
                let mut available = tools();
                if runner.is_some() {
                    available.push(preview::tool());
                }
                json!({"tools": available})
            }
            "tools/call" if params["name"] == preview::NAME && runner.is_some() => {
                let options = match preview::Options::parse(&params["arguments"]) {
                    Ok(options) => options,
                    Err(error) => {
                        write_message(&mut stdout, &rpc_error(id, -32602, &error.to_string()))?;
                        continue;
                    }
                };
                match options.render(runner.expect("enabled preview runner")) {
                    Ok(content) => json!({"content": content, "isError": false}),
                    Err(error) => json!({
                        "content": [{"type": "text", "text": format!("{error:#}")}],
                        "isError": true,
                    }),
                }
            }
            "tools/call" => {
                let operation = match Operation::parse(params) {
                    Ok(operation) => operation,
                    Err(error) => {
                        write_message(&mut stdout, &rpc_error(id, -32602, &error.to_string()))?;
                        continue;
                    }
                };
                match operation.execute(config) {
                    Ok(value) => json!({
                        "content": [{"type": "text", "text": serde_json::to_string(&value)?}],
                        "isError": false,
                    }),
                    Err(error) => json!({
                        "content": [{"type": "text", "text": format!("{error:#}")}],
                        "isError": true,
                    }),
                }
            }
            _ => {
                write_message(&mut stdout, &rpc_error(id, -32601, "method not found"))?;
                continue;
            }
        };
        write_message(
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":id,"result":result}),
        )?;
    }
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn write_message(stdout: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *stdout, value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn tools() -> Vec<Value> {
    let target = json!({
        "session": {"type": "integer", "minimum": 1},
        "workspace": {
            "type": "string",
            "format": "uuid",
            "description": "Workspace instance from eclipse_list_sessions; disambiguates overlapping session IDs."
        }
    });
    let tool = |name, description, properties, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object", "properties": properties, "required": required, "additionalProperties": false
            }
        })
    };
    let mut send = target.clone();
    send["path"] = json!({"type":"string","description":"Absolute local file path"});
    let mut transfer = target.clone();
    transfer["transfer_id"] = json!({"type":"integer","minimum":1});
    let mut wait = transfer.clone();
    wait["timeout_ms"] = json!({"type":"integer","minimum":100,"maximum":600000});
    let mut hud = target.clone();
    hud["visible"] = json!({"type":"boolean"});
    vec![
        tool(
            "eclipse_list_sessions",
            "List live Eclipse stream sessions.",
            json!({}),
            &[],
        ),
        tool(
            "eclipse_list_transfers",
            "List file transfers for a live stream session.",
            target.clone(),
            &[],
        ),
        tool(
            "eclipse_send_file",
            "Send an absolute local file path to the selected remote host.",
            send,
            &["path"],
        ),
        tool(
            "eclipse_dismiss_finished",
            "Clear terminal transfer rows without stopping active jobs.",
            target.clone(),
            &[],
        ),
        tool(
            "eclipse_wait_transfer",
            "Wait for a transfer to reach a terminal state.",
            wait,
            &["transfer_id"],
        ),
        tool(
            "eclipse_get_transfer",
            "Read one transfer without waiting for completion.",
            transfer,
            &["transfer_id"],
        ),
        tool(
            "eclipse_get_stream_ui",
            "Read the selected stream's local display, video size, menu and HUD state.",
            target,
            &[],
        ),
        tool(
            "eclipse_set_stats_hud",
            "Show or hide the local statistics HUD for this stream and return its UI state.",
            hud,
            &["visible"],
        ),
    ]
}

#[derive(Default)]
struct Target {
    session: Option<u64>,
    workspace: Option<Uuid>,
}

enum Operation {
    Sessions,
    StreamUi(Target),
    SetStatsHud(Target, bool),
    List(Target),
    Transfer(Target, u64),
    Send(Target, PathBuf),
    Dismiss(Target),
    Wait(Target, u64, Duration),
}

impl Operation {
    fn parse(params: &Value) -> Result<Self> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .context("tools/call 缺少 name")?;
        let empty = Map::new();
        let args = match params.get("arguments") {
            Some(args) => args.as_object().context("arguments 必须是对象")?,
            None => &empty,
        };
        let allowed: &[&str] = match name {
            "eclipse_list_sessions" => &[],
            "eclipse_list_transfers" | "eclipse_dismiss_finished" | "eclipse_get_stream_ui" => {
                &["workspace", "session"]
            }
            "eclipse_set_stats_hud" => &["workspace", "session", "visible"],
            "eclipse_get_transfer" => &["workspace", "session", "transfer_id"],
            "eclipse_send_file" => &["workspace", "session", "path"],
            "eclipse_wait_transfer" => &["workspace", "session", "transfer_id", "timeout_ms"],
            _ => bail!("未知工具：{name}"),
        };
        if let Some(field) = args.keys().find(|key| !allowed.contains(&key.as_str())) {
            bail!("未知参数：{field}");
        }
        let integer = |key| -> Result<Option<u64>> {
            args.get(key)
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|value| *value > 0)
                        .with_context(|| format!("{key} 必须是正整数"))
                })
                .transpose()
        };
        let target = Target {
            session: integer("session")?,
            workspace: args
                .get("workspace")
                .map(|value| {
                    value
                        .as_str()
                        .and_then(|value| Uuid::parse_str(value).ok())
                        .context("workspace 必须是 eclipse_list_sessions 返回的实例 ID")
                })
                .transpose()?,
        };
        Ok(match name {
            "eclipse_list_sessions" => Self::Sessions,
            "eclipse_get_stream_ui" => Self::StreamUi(target),
            "eclipse_set_stats_hud" => Self::SetStatsHud(
                target,
                args.get("visible")
                    .and_then(Value::as_bool)
                    .context("visible 必须是布尔值")?,
            ),
            "eclipse_get_transfer" => Self::Transfer(
                target,
                integer("transfer_id")?.context("get_transfer 缺少 transfer_id")?,
            ),
            "eclipse_list_transfers" => Self::List(target),
            "eclipse_dismiss_finished" => Self::Dismiss(target),
            "eclipse_send_file" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .context("send_file 缺少 path")?;
                ensure!(!path.contains('\0'), "path 包含无效字符");
                let path = PathBuf::from(path);
                ensure!(path.is_absolute(), "path 必须是绝对路径");
                Self::Send(target, path)
            }
            "eclipse_wait_transfer" => {
                let transfer = integer("transfer_id")?.context("wait_transfer 缺少 transfer_id")?;
                let timeout = integer("timeout_ms")?.unwrap_or(30_000);
                ensure!(
                    (100..=600_000).contains(&timeout),
                    "timeout_ms 必须在 100 至 600000 之间"
                );
                Self::Wait(target, transfer, Duration::from_millis(timeout))
            }
            _ => unreachable!("validated tool name"),
        })
    }

    fn execute(self, config: &Config) -> Result<Value> {
        let inventory = Inventory::read(config)?;
        let response = match self {
            Self::Sessions => return Ok(inventory.list()),
            Self::StreamUi(target) => inventory
                .resolve(target)?
                .call(|session| ControlCommand::GetStreamUi { session })?,
            Self::SetStatsHud(target, visible) => inventory
                .resolve(target)?
                .call(|session| ControlCommand::SetStatsHud { session, visible })?,
            Self::Transfer(target, transfer_id) => inventory
                .resolve(target)?
                .call(|session| ControlCommand::GetTransfer { session, transfer_id })?,
            Self::List(target) => inventory
                .resolve(target)?
                .call(|session| ControlCommand::ListTransfers { session })?,
            Self::Send(target, path) => {
                let target = inventory.resolve(target)?;
                let mut receipt =
                    target.call(|session| ControlCommand::SendFile { session, path })?;
                if let Some(receipt) = receipt.as_object_mut() {
                    receipt.insert("workspace".into(), json!(target.workspace.id));
                }
                receipt
            }
            Self::Dismiss(target) => inventory
                .resolve(target)?
                .call(|session| ControlCommand::DismissFinished { session })?,
            Self::Wait(target, transfer_id, timeout) => {
                let target = inventory.resolve(target)?;
                let end = Instant::now() + timeout;
                loop {
                    let response = target.call(|session| ControlCommand::GetTransfer {
                        session,
                        transfer_id,
                    })?;
                    let snapshot: TransferSnapshot = serde_json::from_value(response.clone())?;
                    if snapshot.status.is_terminal() {
                        return Ok(response);
                    }
                    let remaining = end.saturating_duration_since(Instant::now());
                    ensure!(!remaining.is_zero(), "等待文件传输超时");
                    std::thread::sleep(Duration::from_millis(100).min(remaining));
                    ensure!(Instant::now() < end, "等待文件传输超时");
                }
            }
        };
        Ok(response)
    }
}

fn control(
    directory: &Path,
    workspace: Option<Uuid>,
    command: ControlCommand,
) -> Result<ControlResponse> {
    call_control(
        directory,
        &ControlRequest {
            request_id: NEXT_REQUEST.fetch_add(1, Ordering::Relaxed),
            workspace,
            command,
        },
    )
}

#[derive(Deserialize, Serialize)]
struct Session {
    session: u64,
    alias: String,
    file_transfer: Value,
}

#[derive(Deserialize)]
struct Status {
    sessions: Vec<Session>,
}

struct Workspace {
    directory: PathBuf,
    id: Uuid,
    sessions: Vec<Session>,
}

struct Resolved<'a> {
    workspace: &'a Workspace,
    session: u64,
}
impl Resolved<'_> {
    fn call(&self, command: impl FnOnce(Option<u64>) -> ControlCommand) -> Result<Value> {
        let response = control(
            &self.workspace.directory,
            Some(self.workspace.id),
            command(Some(self.session)),
        )
        .context("工作区未确认操作，请查询当前状态")?;
        ensure!(
            response.ok,
            "{}",
            response.error.as_deref().unwrap_or("工作区拒绝操作")
        );
        ensure!(
            response.workspace == Some(self.workspace.id),
            "串流工作区已重新启动，请重新列出会话"
        );
        Ok(response.result)
    }
}

#[derive(Default)]
struct Inventory {
    workspaces: Vec<Workspace>,
    unavailable: usize,
}

impl Inventory {
    fn read(config: &Config) -> Result<Self> {
        let entries = match fs::read_dir(&config.data_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("读取串流工作区目录失败"),
        };
        let mut inventory = Self::default();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if !entry.file_type()?.is_dir()
                || !name
                    .to_str()
                    .and_then(|name| name.strip_prefix(WORKSPACE_PREFIX))
                    .is_some_and(|suffix| {
                        suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                    })
            {
                continue;
            }
            let directory = entry.path();
            if !workspace_active(&directory)? {
                continue;
            }
            let result = control(&directory, None, ControlCommand::Status).and_then(|response| {
                ensure!(response.ok, "工作区拒绝列出会话");
                let id = response.workspace.context("工作区未提供实例 ID")?;
                let status: Status = serde_json::from_value(response.result)?;
                Ok(Workspace {
                    directory,
                    id,
                    sessions: status.sessions,
                })
            });
            match result {
                Ok(workspace) => inventory.workspaces.push(workspace),
                Err(_) => inventory.unavailable += 1,
            }
        }
        inventory
            .workspaces
            .sort_by(|a, b| a.directory.cmp(&b.directory));
        Ok(inventory)
    }

    fn list(&self) -> Value {
        let sessions: Vec<_> = self
            .workspaces
            .iter()
            .flat_map(|workspace| {
                workspace.sessions.iter().map(|session| {
                    json!({
                        "session": session.session,
                        "alias": session.alias,
                        "workspace": workspace.id,
                        "file_transfer": session.file_transfer,
                    })
                })
            })
            .collect();
        json!({"sessions": sessions, "unavailable_workspaces": self.unavailable})
    }

    fn resolve(&self, target: Target) -> Result<Resolved<'_>> {
        ensure!(
            target.workspace.is_some() || self.unavailable == 0,
            "有串流工作区未响应或版本过旧，请从 eclipse_list_sessions 显式指定 workspace"
        );
        let mut matches = self
            .workspaces
            .iter()
            .filter(|workspace| target.workspace.is_none_or(|id| workspace.id == id))
            .flat_map(|workspace| {
                workspace.sessions.iter().filter_map(move |session| {
                    target
                        .session
                        .is_none_or(|id| session.session == id)
                        .then_some(Resolved {
                            workspace,
                            session: session.session,
                        })
                })
            });
        let first = matches.next().with_context(|| {
            if target.session.is_some() || target.workspace.is_some() {
                "指定的会话或工作区不存在"
            } else {
                "没有活动的串流会话"
            }
        })?;
        ensure!(
            matches.next().is_none(),
            "存在多个匹配会话，请同时指定 workspace 和 session"
        );
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(root: &Path) -> Config {
        Config {
            data_dir: root.into(),
            state_dir: root.join("unused"),
            signaling_host: String::new(),
        }
    }

    #[test]
    fn tools_have_stable_unique_names_and_bounded_wait_schema() {
        let tools = tools();
        let names: Vec<_> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            [
                "eclipse_list_sessions",
                "eclipse_list_transfers",
                "eclipse_send_file",
                "eclipse_dismiss_finished",
                "eclipse_wait_transfer",
                "eclipse_get_transfer",
                "eclipse_get_stream_ui",
                "eclipse_set_stats_hud",
            ]
        );
        assert_eq!(
            tools[4]["inputSchema"]["properties"]["timeout_ms"]["maximum"],
            600000
        );
    }

    #[test]
    fn hud_requires_an_explicit_boolean_and_transfer_lookup_never_waits() {
        let set = |args: Value| Operation::parse(&json!({
            "name": "eclipse_set_stats_hud", "arguments": args
        }));
        for args in [json!({}), json!({"visible":1}), json!({"visible":"false"}),
                     json!({"visible":false,"session":0}), json!({"visible":true,"toggle":true})] {
            assert!(set(args).is_err());
        }
        assert!(matches!(set(json!({"visible":false})), Ok(Operation::SetStatsHud(_,false))));
        let get = |args: Value| Operation::parse(&json!({
            "name": "eclipse_get_transfer", "arguments": args
        }));
        assert!(matches!(get(json!({"transfer_id":7})), Ok(Operation::Transfer(_,7))));
        assert!(get(json!({"transfer_id":0})).is_err());
        assert!(get(json!({"transfer_id":1,"timeout_ms":100})).is_err());
    }

    #[test]
    fn stdio_negotiates_and_keeps_invalid_arguments_out_of_tool_dispatch() {
        let root = tempfile::tempdir().unwrap();
        let request = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"unknown\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"eclipse_list_sessions\",\"arguments\":{\"unknown\":1}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"eclipse_wait_transfer\",\"arguments\":{\"transfer_id\":1,\"timeout_ms\":99}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"eclipse_list_sessions\"}}\n",
        );
        let mut out = Vec::new();
        serve(request.as_bytes(), &mut out, &config(root.path()), None).unwrap();
        let lines: Vec<Value> = out
            .as_slice()
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["result"]["protocolVersion"], DEFAULT_PROTOCOL);
        assert_eq!(lines[1]["error"]["code"], -32602);
        assert_eq!(lines[2]["error"]["code"], -32602);
        assert_eq!(lines[3]["result"]["isError"], false);
    }

    #[test]
    fn overlapping_session_ids_require_workspace_selection_and_unknown_owners_fail_closed() {
        let workspace = |id| Workspace {
            directory: PathBuf::new(),
            id,
            sessions: vec![Session {
                session: 2,
                alias: "Generated".into(),
                file_transfer: Value::Null,
            }],
        };
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mut inventory = Inventory {
            workspaces: vec![workspace(a), workspace(b)],
            unavailable: 0,
        };
        assert!(inventory
            .resolve(Target {
                session: Some(2),
                workspace: None
            })
            .is_err());
        let selected = inventory
            .resolve(Target {
                session: Some(2),
                workspace: Some(b),
            })
            .unwrap();
        assert_eq!(selected.workspace.id, b);
        inventory.workspaces.pop();
        inventory.unavailable = 1;
        assert!(inventory.resolve(Target::default()).is_err());
        assert!(inventory
            .resolve(Target {
                session: None,
                workspace: Some(a)
            })
            .is_ok());
    }
}
