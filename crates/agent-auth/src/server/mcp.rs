//! Authenticated loopback API handlers for outbound MCP server settings and probes.

use serde::{Deserialize, Serialize};
use url::Url;

use super::{DeletePayload, HttpResponse, RawRequest, ServerState, json_error, json_ok};
use crate::verify::ping_mcp_http;
use crate::{McpKeyValue, McpServerInput, McpServerStatus, StorageKind, VerifyOutcome};

#[derive(Serialize)]
struct McpListPayload {
    override_active: bool,
    servers: Vec<McpServerStatus>,
}

#[derive(Deserialize)]
struct CreateMcpRequest {
    name: String,
    #[serde(flatten)]
    input: McpServerInput,
}

#[derive(Deserialize)]
struct PatchEnabledRequest {
    enabled: bool,
}

#[derive(Deserialize)]
struct VerifyMcpRequest {
    #[serde(default)]
    name: Option<String>,
    url: String,
    #[serde(default)]
    headers: Vec<McpKeyValue>,
}

#[derive(Serialize)]
struct SaveMcpPayload {
    stored_in: &'static str,
    settings_stored_in: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    secrets_stored_in: Option<&'static str>,
    server: McpServerStatus,
}

#[derive(Serialize)]
struct ToggleMcpPayload {
    stored_in: &'static str,
    server: McpServerStatus,
}

#[derive(Serialize)]
struct VerifyMcpPayload {
    outcome: VerifyOutcome,
    warnings: Vec<String>,
}

pub(super) fn override_active() -> bool {
    std::env::var_os("RUNVIL_MCP_CONFIG").is_some()
}

pub(super) async fn handle_mcp_api(
    req: &RawRequest,
    target_url: &Url,
    state: &ServerState,
) -> HttpResponse {
    let path = target_url.path();
    if path == "/api/mcp-servers/verify" {
        if req.method != "POST" {
            return json_error(405, "Method Not Allowed", "unsupported method");
        }
        return handle_verify_mcp(&req.body, state).await;
    }
    match req.method.as_str() {
        "GET" => handle_list_mcp(state).await,
        "POST" => handle_create_mcp(&req.body, state).await,
        "PUT" => handle_update_mcp(target_url, &req.body, state).await,
        "PATCH" => handle_toggle_mcp(target_url, &req.body, state).await,
        "DELETE" => handle_delete_mcp(target_url, state).await,
        _ => json_error(405, "Method Not Allowed", "unsupported method"),
    }
}

fn query_name(target_url: &Url) -> Option<String> {
    target_url
        .query_pairs()
        .find(|(k, _)| k == "name")
        .map(|(_, v)| v.into_owned())
}

async fn handle_list_mcp(state: &ServerState) -> HttpResponse {
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || store.mcp_servers()).await;
    match result {
        Ok(Ok(servers)) => json_ok(&McpListPayload {
            override_active: override_active(),
            servers,
        }),
        Ok(Err(err)) => json_error(500, "Internal Server Error", &err.message),
        Err(_) => json_error(500, "Internal Server Error", "MCP listing task failed"),
    }
}

async fn handle_create_mcp(body: &[u8], state: &ServerState) -> HttpResponse {
    let Ok(parsed) = serde_json::from_slice::<CreateMcpRequest>(body) else {
        return json_error(400, "Bad Request", "malformed MCP server JSON");
    };
    let store = state.store.clone();
    let result =
        tokio::task::spawn_blocking(move || store.add_mcp_server(&parsed.name, &parsed.input))
            .await;
    match result {
        Ok(Ok(saved)) => json_ok(&SaveMcpPayload {
            stored_in: saved
                .secrets_storage
                .unwrap_or(saved.settings_storage)
                .label(),
            settings_stored_in: saved.settings_storage.label(),
            secrets_stored_in: saved.secrets_storage.map(StorageKind::label),
            server: saved.status,
        }),
        Ok(Err(err)) => json_error(400, "Bad Request", &err.message),
        Err(_) => json_error(500, "Internal Server Error", "MCP create task failed"),
    }
}

async fn handle_update_mcp(target_url: &Url, body: &[u8], state: &ServerState) -> HttpResponse {
    let Some(name) = query_name(target_url) else {
        return json_error(
            400,
            "Bad Request",
            "missing MCP server name query parameter",
        );
    };
    let Ok(input) = serde_json::from_slice::<McpServerInput>(body) else {
        return json_error(400, "Bad Request", "malformed MCP server JSON");
    };
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let handle = store.mcp_server(&name)?;
        handle.update(&input)
    })
    .await;
    match result {
        Ok(Ok(saved)) => json_ok(&SaveMcpPayload {
            stored_in: saved
                .secrets_storage
                .unwrap_or(saved.settings_storage)
                .label(),
            settings_stored_in: saved.settings_storage.label(),
            secrets_stored_in: saved.secrets_storage.map(StorageKind::label),
            server: saved.status,
        }),
        Ok(Err(err)) => json_error(400, "Bad Request", &err.message),
        Err(_) => json_error(500, "Internal Server Error", "MCP update task failed"),
    }
}

async fn handle_toggle_mcp(target_url: &Url, body: &[u8], state: &ServerState) -> HttpResponse {
    let Some(name) = query_name(target_url) else {
        return json_error(
            400,
            "Bad Request",
            "missing MCP server name query parameter",
        );
    };
    let Ok(parsed) = serde_json::from_slice::<PatchEnabledRequest>(body) else {
        return json_error(400, "Bad Request", "malformed toggle JSON");
    };
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let handle = store.mcp_server(&name)?;
        let kind = handle.set_enabled(parsed.enabled)?;
        let status = handle.status()?;
        Ok::<_, runvil_types::Error>((kind, status))
    })
    .await;
    match result {
        Ok(Ok((kind, server))) => json_ok(&ToggleMcpPayload {
            stored_in: kind.label(),
            server,
        }),
        Ok(Err(err)) => json_error(400, "Bad Request", &err.message),
        Err(_) => json_error(500, "Internal Server Error", "MCP toggle task failed"),
    }
}

async fn handle_delete_mcp(target_url: &Url, state: &ServerState) -> HttpResponse {
    let Some(name) = query_name(target_url) else {
        return json_error(
            400,
            "Bad Request",
            "missing MCP server name query parameter",
        );
    };
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let handle = store.mcp_server(&name)?;
        handle.remove()
    })
    .await;
    match result {
        Ok(Ok(removed)) => json_ok(&DeletePayload { removed }),
        Ok(Err(err)) => json_error(400, "Bad Request", &err.message),
        Err(_) => json_error(500, "Internal Server Error", "MCP delete task failed"),
    }
}

async fn handle_verify_mcp(body: &[u8], state: &ServerState) -> HttpResponse {
    let Ok(draft) = serde_json::from_slice::<VerifyMcpRequest>(body) else {
        return json_error(400, "Bad Request", "malformed verify JSON");
    };
    let store = state.store.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        store.resolve_mcp_http_draft(draft.name.as_deref(), &draft.url, &draft.headers)
    })
    .await;
    let target = match resolved {
        Ok(Ok(target)) => target,
        Ok(Err(err)) => return json_error(400, "Bad Request", &err.message),
        Err(_) => return json_error(500, "Internal Server Error", "MCP verify task failed"),
    };
    let warnings = target.warnings.clone();
    let outcome = ping_mcp_http(target).await;
    json_ok(&VerifyMcpPayload { outcome, warnings })
}
