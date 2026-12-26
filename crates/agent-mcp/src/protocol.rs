//! MCP JSON-RPC 2.0 protocol dispatcher (`2024-11-05` through `2025-11-25`),
//! session tracking, dual-channel response formatting, and safe JSON encoding.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::jobs::ProgressFrame;
use crate::resources;
use crate::tools::{self, ToolContext, ToolOutcome};

/// Latest MCP protocol revision advertised by this server.
pub(crate) const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

const SUPPORTED_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

const MAX_ERROR_TEXT_CHARS: usize = 9_500;
const MAX_INLINE_TEXT_CHARS: usize = 200_000;

/// Concise (<1,500 chars) server instructions sent in `initialize.result.instructions`
/// so deferred MCP Tool Search clients immediately discover Runvil workflows.
const SERVER_INSTRUCTIONS: &str = "Runvil authors, checks, runs and debugs Markdown prompts.\n\
1. Call `runvil_doc` with no topics for the index. Read `engine/language` for syntax and `practices` for design when listed.\n\
2. Use `runvil_check` for offline validation. Execute with `runvil_run`. Set `journal` for replay or later inspection. Ordinary runs are unrecorded by default.\n\
3. Set `wait_seconds` to 0 for background work (default 25). Poll `runvil_inspect` with job_id and wait_seconds. Disconnecting leaves jobs running. Use `runvil_cancel` to stop one.\n\
4. Inspect a recording with journal and run_id. For a pause, pass pause_seq as at. Use view=rounds to see who answered. Use `runvil_replay` with until_before for edits. Repeat workdir for disk access.\n\
5. Replay, step and continue reuse saved answers. New calls may send prior conversation to the current provider. Use `runvil_models` for active roles. The daemon sets role defaults, credentials and search rate at startup. Set offline to block live inference, Brave search and outbound MCP calls.\n\
6. Single prompts need no workspace. For a directory read runvil_doc with topics [\"workspaces\"]. Call runvil_open with directory. Pass the returned workspace to runvil_get_workspace for prompts and settings. Use workspace and a listed prompt in runvil_check and runvil_run. Release with runvil_close.";

/// Metadata stored per active `Mcp-Session-Id`.
#[derive(Debug, Clone)]
pub(crate) struct SessionRecord {
    pub(crate) workspaces: Arc<Mutex<BTreeMap<String, agent_host::Workspace>>>,
    touched: std::time::Instant,
    pub(crate) protocol_version: String,
}

/// Thread-safe map of active Streamable HTTP MCP sessions.
#[derive(Debug, Default)]
pub(crate) struct SessionStore {
    sessions: Mutex<BTreeMap<String, SessionRecord>>,
}

impl SessionStore {
    pub(crate) fn create(&self, protocol_version: String) -> String {
        let mut raw = [0_u8; 16];
        for b in &mut raw {
            *b = rand::random();
        }
        let mut id = String::with_capacity(32);
        for b in raw {
            use std::fmt::Write as _;
            let _ = write!(id, "{b:02x}");
        }
        let mut guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let evicted = if guard.len() >= 256 {
            let oldest = guard
                .iter()
                .min_by_key(|(_, r)| r.touched)
                .map(|(id, _)| id.clone());
            oldest.and_then(|key| guard.remove(&key))
        } else {
            None
        };
        guard.insert(
            id.clone(),
            SessionRecord {
                protocol_version,
                workspaces: Arc::default(),
                touched: std::time::Instant::now(),
            },
        );
        drop(guard);
        drop(evicted);
        id
    }

    pub(crate) fn get(&self, id: &str) -> Option<SessionRecord> {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let record = sessions.get_mut(id)?;
        if record.touched.elapsed() > std::time::Duration::from_secs(3600) {
            let old = sessions.remove(id);
            drop(sessions);
            drop(old);
            return None;
        }
        record.touched = std::time::Instant::now();
        Some(record.clone())
    }

    pub(crate) fn remove(&self, id: &str) -> bool {
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        removed.is_some()
    }
}

/// Outcome of handling one JSON-RPC 2.0 frame.
#[derive(Debug)]
pub(crate) enum RpcReply {
    /// JSON-RPC notification (no `id`) -> HTTP `202 Accepted` with empty body.
    Accepted,
    /// Standard JSON-RPC response payload plus optional newly minted session id.
    Response {
        body: Value,
        new_session_id: Option<String>,
    },
}

/// Returns `true` when `header_val` is a supported `MCP-Protocol-Version`.
#[must_use]
pub(crate) fn is_supported_protocol_version(header_val: &str) -> bool {
    SUPPORTED_VERSIONS.contains(&header_val.trim())
}

/// Negotiates a protocol revision: echoes `requested` when supported, or
/// downgrades newer versions (such as `2026-07-28`) to [`LATEST_PROTOCOL_VERSION`].
#[must_use]
pub(crate) fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        let trimmed = req.trim();
        for &supported in SUPPORTED_VERSIONS {
            if supported == trimmed {
                return supported;
            }
        }
    }
    LATEST_PROTOCOL_VERSION
}

/// Serializes JSON as compact single-line UTF-8, escaping literal `U+2028` and
/// `U+2029` line separators so strict JS/browser harnesses never stall.
#[must_use]
pub(crate) fn serialize_json_safe(value: &Value) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| String::from("{}"));
    if raw.contains('\u{2028}') || raw.contains('\u{2029}') {
        raw.replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029")
    } else {
        raw
    }
}

/// Extracts `_meta.progressToken` from a JSON-RPC request `params` object.
#[must_use]
pub(crate) fn extract_progress_token(request: &Value) -> Option<Value> {
    request
        .get("params")
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get("progressToken"))
        .filter(|tok| tok.is_string() || tok.is_number())
        .cloned()
}

/// Returns `true` when `request` is a potentially long-waiting `tools/call`
/// that benefits from SSE progress streaming when requested.
#[must_use]
pub(crate) fn is_streaming_tool_call(request: &Value) -> bool {
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return false;
    }
    matches!(
        request
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str),
        Some("runvil_run" | "runvil_replay" | "runvil_step" | "runvil_continue" | "runvil_inspect")
    )
}

/// Builds a JSON-RPC 2.0 `notifications/progress` frame.
#[must_use]
pub(crate) fn progress_notification(token: &Value, frame: &ProgressFrame) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": token,
            "progress": frame.progress,
            "message": frame.message,
        }
    })
}

/// Dispatches one parsed JSON-RPC 2.0 request or notification.
pub(crate) async fn dispatch_rpc(
    request: &Value,
    session_version: &str,
    sessions: &Arc<SessionStore>,
    ctx: &Arc<ToolContext>,
    progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
) -> RpcReply {
    let id = request.get("id").cloned();
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        let err_id = id.unwrap_or(Value::Null);
        return RpcReply::Response {
            body: jsonrpc_error(err_id, -32600, "invalid JSON-RPC request: missing `method`"),
            new_session_id: None,
        };
    };
    let params = request.get("params");

    // Notifications omit `id`.
    if id.is_none() || method.starts_with("notifications/") {
        return RpcReply::Accepted;
    }
    let req_id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => handle_initialize(req_id, params, sessions),
        "ping" => RpcReply::Response {
            body: jsonrpc_ok(req_id, json!({})),
            new_session_id: None,
        },
        "tools/list" => RpcReply::Response {
            body: jsonrpc_ok(req_id, tools::list_tools()),
            new_session_id: None,
        },
        "tools/call" => {
            let body = handle_tools_call(req_id, params, session_version, ctx, progress_tx).await;
            RpcReply::Response {
                body,
                new_session_id: None,
            }
        }
        "resources/list" => RpcReply::Response {
            body: jsonrpc_ok(req_id, resources::list_resources()),
            new_session_id: None,
        },
        "resources/templates/list" => RpcReply::Response {
            body: jsonrpc_ok(req_id, resources::list_resource_templates()),
            new_session_id: None,
        },
        "resources/read" => {
            let body = handle_resources_read(req_id, params, ctx).await;
            RpcReply::Response {
                body,
                new_session_id: None,
            }
        }
        "tasks/list" => RpcReply::Response {
            body: jsonrpc_ok(req_id, ctx.jobs.mcp_task_list()),
            new_session_id: None,
        },
        "tasks/get" => {
            let body = handle_task_get(req_id, params, ctx);
            RpcReply::Response {
                body,
                new_session_id: None,
            }
        }
        "tasks/cancel" => {
            let body = handle_task_cancel(req_id, params, ctx);
            RpcReply::Response {
                body,
                new_session_id: None,
            }
        }
        "tasks/result" => {
            let body = handle_task_result(req_id, params, session_version, ctx, progress_tx).await;
            RpcReply::Response {
                body,
                new_session_id: None,
            }
        }
        // Always echo the incoming request `id` on unknown methods (including
        // pre-initialize `server/discover` probes from 2026-era clients).
        other => RpcReply::Response {
            body: jsonrpc_error(req_id, -32601, &format!("method not found: `{other}`")),
            new_session_id: None,
        },
    }
}

fn handle_initialize(
    req_id: Value,
    params: Option<&Value>,
    sessions: &Arc<SessionStore>,
) -> RpcReply {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let negotiated = negotiate_protocol_version(requested);
    let session_id = sessions.create(String::from(negotiated));

    let result = json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
            "tasks": {
                "list": {},
                "cancel": {},
                "requests": { "tools": { "call": {} } }
            }
        },
        "serverInfo": {
            "name": "runvil",
            "title": "Runvil Prompt Daemon",
            "version": agent_host::DISPLAY_VERSION,
        },
        "instructions": format!("Runvil {}. {SERVER_INSTRUCTIONS}", agent_host::DISPLAY_VERSION),
    });

    RpcReply::Response {
        body: jsonrpc_ok(req_id, result),
        new_session_id: Some(session_id),
    }
}

async fn handle_tools_call(
    req_id: Value,
    params: Option<&Value>,
    session_version: &str,
    ctx: &Arc<ToolContext>,
    progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
) -> Value {
    let Some(name) = params.and_then(|p| p.get("name")).and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing required `params.name`");
    };
    let raw_args = params.and_then(|p| p.get("arguments"));
    let Some(outcome) = tools::dispatch_tool(ctx, name, raw_args, progress_tx).await else {
        return jsonrpc_error(req_id, -32601, &format!("unknown tool `{name}`"));
    };
    jsonrpc_ok(req_id, format_tool_result(outcome, session_version))
}

async fn handle_resources_read(req_id: Value, params: Option<&Value>, ctx: &ToolContext) -> Value {
    let Some(uri) = params.and_then(|p| p.get("uri")).and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing required `params.uri`");
    };
    match resources::read_resource(uri, ctx.no_keyring, &ctx.runtime).await {
        Ok((mime, text)) => jsonrpc_ok(
            req_id,
            json!({
                "contents": [
                    {
                        "uri": uri,
                        "mimeType": mime,
                        "text": text,
                    }
                ]
            }),
        ),
        Err(msg) => jsonrpc_error(req_id, -32002, &msg),
    }
}

fn handle_task_get(req_id: Value, params: Option<&Value>, ctx: &Arc<ToolContext>) -> Value {
    let Some(task_id) = params.and_then(|p| p.get("taskId")).and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing required `params.taskId`");
    };
    match ctx.jobs.mcp_task_get(task_id) {
        Some(task) => jsonrpc_ok(req_id, task),
        None => jsonrpc_error(req_id, -32602, &format!("unknown taskId `{task_id}`")),
    }
}

fn handle_task_cancel(req_id: Value, params: Option<&Value>, ctx: &Arc<ToolContext>) -> Value {
    let Some(task_id) = params.and_then(|p| p.get("taskId")).and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing required `params.taskId`");
    };
    if ctx.jobs.cancel_job(task_id).is_none() {
        return jsonrpc_error(req_id, -32602, &format!("unknown taskId `{task_id}`"));
    }
    match ctx.jobs.mcp_task_get(task_id) {
        Some(task) => jsonrpc_ok(req_id, task),
        None => jsonrpc_error(req_id, -32602, &format!("unknown taskId `{task_id}`")),
    }
}

async fn handle_task_result(
    req_id: Value,
    params: Option<&Value>,
    session_version: &str,
    ctx: &Arc<ToolContext>,
    progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
) -> Value {
    let Some(task_id) = params.and_then(|p| p.get("taskId")).and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing required `params.taskId`");
    };
    match ctx
        .jobs
        .wait_job(task_id, Duration::from_secs(25), progress_tx)
        .await
    {
        Some((payload, is_error)) => jsonrpc_ok(
            req_id,
            format_tool_result(ToolOutcome { payload, is_error }, session_version),
        ),
        None => jsonrpc_error(req_id, -32602, &format!("unknown taskId `{task_id}`")),
    }
}

fn format_tool_result(outcome: ToolOutcome, session_version: &str) -> Value {
    let supports_structured = matches!(session_version, "2025-06-18" | "2025-11-25");

    // Text-only clients get the human-readable diagnostic or Markdown.
    // On newer versions keep the structured object for errors as well.
    let inline = if outcome.is_error {
        outcome.payload.get("error_text")
    } else if outcome.payload.as_object().is_some_and(|m| m.len() == 1) {
        outcome.payload.get("markdown")
    } else {
        None
    };
    let raw_text = inline.and_then(Value::as_str).map_or_else(
        || serde_json::to_string_pretty(&outcome.payload).unwrap_or_else(|_| String::from("{}")),
        str::to_owned,
    );
    let mut result = Map::new();
    let cap = if outcome.is_error {
        result.insert(String::from("isError"), Value::Bool(true));
        MAX_ERROR_TEXT_CHARS
    } else {
        MAX_INLINE_TEXT_CHARS
    };
    let text = truncate_chars(&raw_text, cap);
    result.insert(
        String::from("content"),
        json!([{ "type": "text", "text": text }]),
    );
    if supports_structured && outcome.payload.is_object() {
        result.insert(String::from("structuredContent"), outcome.payload);
    }
    Value::Object(result)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n... [truncated]");
    out
}

pub(crate) fn jsonrpc_ok(id: Value, result: Value) -> Value {
    let mut obj = Map::with_capacity(3);
    obj.insert(String::from("jsonrpc"), Value::String(String::from("2.0")));
    obj.insert(String::from("id"), id);
    obj.insert(String::from("result"), result);
    Value::Object(obj)
}

pub(crate) fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    let mut obj = Map::with_capacity(3);
    obj.insert(String::from("jsonrpc"), Value::String(String::from("2.0")));
    obj.insert(String::from("id"), id);
    obj.insert(
        String::from("error"),
        json!({ "code": code, "message": message }),
    );
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_responses_preserve_diagnostics_on_structured_protocols() {
        for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
            let payload = json!({"error_text":"failed", "diagnostic":{"code":"lua.runtime"}});
            let result = format_tool_result(
                ToolOutcome {
                    payload: payload.clone(),
                    is_error: true,
                },
                version,
            );
            assert_eq!(result["isError"], true);
            assert_eq!(result["content"][0]["text"], "failed");
            if matches!(version, "2025-06-18" | "2025-11-25") {
                assert_eq!(result["structuredContent"], payload);
            } else {
                assert!(result.get("structuredContent").is_none());
            }
        }
    }
}
