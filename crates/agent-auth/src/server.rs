//! Local `127.0.0.1` HTTP/1.1 console server and direct OpenRouter PKCE login
//! listener.

mod mcp;
mod registry;

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runvil_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time;
use url::Url;

use crate::browser::open_browser;
use crate::error::io_error;
use crate::pkce::{PkceSession, constant_time_str_eq};
use crate::random;
use crate::verify::{ProviderModels, VerifyOutcome, discover_models, verify_credential};
use crate::{
    ConfigUsage, CredentialStatus, CredentialStore, Dialect, McpServerStatus, Provider,
    StorageKind, find_provider,
};

const UI_HTML: &str = include_str!("ui.html");
const MCP_JS: &str = include_str!("mcp.js");
const REGISTRY_JS: &str = include_str!("registry.js");
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 32 * 1024;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(15);
const CSP_HEADER: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'";

/// Configuration options for [`run_console`].
#[derive(Debug, Clone)]
pub struct ConsoleOptions {
    /// Optional provider id (`"gemini"`) to scroll and focus on page load.
    pub focus: Option<String>,
    /// Whether to open the default browser automatically once bound.
    pub open_browser: bool,
    /// Maximum idle lifetime before the local server shuts down automatically.
    pub idle_timeout: Duration,
    /// Optional override for OpenRouter's OAuth authorize URL (used in tests).
    pub oauth_authorize_override: Option<String>,
    /// Optional override for OpenRouter's OAuth token URL (used in tests).
    pub oauth_token_override: Option<String>,
}

impl Default for ConsoleOptions {
    fn default() -> Self {
        Self {
            focus: None,
            open_browser: true,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            oauth_authorize_override: None,
            oauth_token_override: None,
        }
    }
}

/// Running loopback console handle for programmatic inspection and tests.
pub(crate) struct ConsoleHandle {
    #[cfg(test)]
    addr: SocketAddr,
    #[cfg(test)]
    session_token: String,
    url: String,
    shutdown_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl ConsoleHandle {
    #[cfg(test)]
    pub(crate) const fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[cfg(test)]
    pub(crate) fn session_token(&self) -> &str {
        &self.session_token
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    async fn shutdown(self) -> Result<(), tokio::task::JoinError> {
        let _ = self.shutdown_tx.send(true);
        self.join.await
    }
}

#[derive(Clone)]
struct ServerState {
    store: CredentialStore,
    port: u16,
    session_token: String,
    focus: Option<String>,
    oauth_authorize_override: Option<String>,
    oauth_token_override: Option<String>,
    registry_origin: Option<Url>,
    pkce: Arc<Mutex<Option<PkceSession>>>,
    shutdown_tx: watch::Sender<bool>,
}

struct RawRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    extra_headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Serialize)]
struct StatusPayload {
    storage_kind: StorageKind,
    storage_label: &'static str,
    focus: Option<String>,
    providers: Vec<CredentialStatus>,
    roles: BTreeMap<String, String>,
    config_usage: Option<ConfigUsage>,
    mcp_servers: Vec<McpServerStatus>,
    mcp_override_active: bool,
}

#[derive(Deserialize)]
struct RolesUpdateRequest {
    #[serde(default)]
    roles: Option<BTreeMap<String, String>>,
    #[serde(default)]
    updates: Option<BTreeMap<String, Option<String>>>,
}

#[derive(Serialize)]
struct ModelsPayload {
    providers: Vec<ProviderModels>,
}

#[derive(Deserialize)]
struct SaveRequest {
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    verify: bool,
}

#[derive(Deserialize)]
struct CreateCustomRequest {
    id: String,
    #[serde(default)]
    display_name: String,
    base_url: String,
    #[serde(default)]
    dialect: Dialect,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    verify: bool,
}

#[derive(Serialize)]
struct SavePayload {
    stored_in: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    settings_stored_in: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_stored_in: Option<&'static str>,
    status: CredentialStatus,
    verify: Option<VerifyOutcome>,
}

#[derive(Serialize)]
struct DeletePayload {
    removed: bool,
}

#[derive(Deserialize, Default)]
struct VerifyRequest {
    value: Option<String>,
    base_url: Option<String>,
}

#[derive(Serialize)]
struct OAuthStartPayload {
    authorize_url: String,
}

async fn bind_loopback() -> Result<(TcpListener, SocketAddr), Error> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(io_error("could not bind the loopback listener"))?;
    let addr = listener
        .local_addr()
        .map_err(io_error("could not read the loopback address"))?;
    Ok((listener, addr))
}

pub(crate) async fn start_console(
    store: CredentialStore,
    options: ConsoleOptions,
) -> Result<ConsoleHandle, Error> {
    let session_token = random::session_token()?;

    let focus = match options.focus.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(store.provider(raw)?.entry().id.clone()),
        _ => None,
    };

    let (listener, addr) = bind_loopback().await?;
    let port = addr.port();

    let url = match &focus {
        Some(id) => format!("http://127.0.0.1:{port}/#token={session_token}&focus={id}"),
        None => format!("http://127.0.0.1:{port}/#token={session_token}"),
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = ServerState {
        store,
        port,
        session_token: session_token.clone(),
        focus,
        oauth_authorize_override: options.oauth_authorize_override,
        oauth_token_override: options.oauth_token_override,
        registry_origin: None,
        pkce: Arc::new(Mutex::new(None)),
        shutdown_tx: shutdown_tx.clone(),
    };

    if options.open_browser {
        let _ = open_browser(&url);
    }

    let idle_timeout = options.idle_timeout;
    let join = tokio::spawn(accept_loop(listener, state, shutdown_rx, idle_timeout));

    Ok(ConsoleHandle {
        #[cfg(test)]
        addr,
        #[cfg(test)]
        session_token,
        url,
        shutdown_tx,
        join,
    })
}

/// Runs the local browser console until the user clicks Done, `Ctrl+C` arrives,
/// or `options.idle_timeout` elapses. Prints the clickable URL to `stderr`.
///
/// # Errors
/// Returns an error if the console cannot resolve its focus, start or finish a session.
pub async fn run_console(store: CredentialStore, options: ConsoleOptions) -> Result<(), Error> {
    let mut handle = start_console(store, options).await?;
    eprintln!("Runvil Credentials Console listening at:");
    eprintln!("  {}", handle.url());
    eprintln!("Press Ctrl+C or click Done in the browser when finished.");

    tokio::select! {
        result = &mut handle.join => result,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nClosing Runvil Credentials Console.");
            handle.shutdown().await
        }
    }
    .map_err(|_| Error::from_text(ErrorCode::Io, "credential console stopped unexpectedly"))
}

/// Runs a standalone 1-click OpenRouter OAuth PKCE browser login and stores the
/// minted key under `OPENROUTER_API_KEY`.
///
/// # Errors
/// Returns an error on socket, timeout, CSRF state, exchange or storage failure.
pub async fn login_openrouter_pkce(
    store: &CredentialStore,
    auto_open: bool,
    authorize_override: Option<&str>,
    token_override: Option<&str>,
) -> Result<StorageKind, Error> {
    let entry = find_provider("openrouter")?;
    let Some(oauth) = &entry.oauth else {
        return Err(Error::from_text(
            ErrorCode::Unavailable,
            "OpenRouter OAuth metadata missing from providers.toml",
        ));
    };
    let authorize_base = authorize_override.unwrap_or(&oauth.authorize_url);
    let token_url = token_override.unwrap_or(&oauth.token_url).to_owned();

    let (listener, addr) = bind_loopback().await?;
    let port = addr.port();
    let callback_base = format!("http://127.0.0.1:{port}/oauth/openrouter/callback");

    let session = PkceSession::generate(token_url)?;
    let auth_url = session.authorize_url(authorize_base, &callback_base)?;

    eprintln!("Open this URL in your browser to mint an OpenRouter API key:");
    eprintln!("  {auth_url}");
    if auto_open {
        let _ = open_browser(&auth_url);
    }

    let deadline = time::Instant::now() + Duration::from_mins(5);
    loop {
        let accept_fut = listener.accept();
        let (mut stream, _) = tokio::select! {
            res = time::timeout_at(deadline, accept_fut) => {
                res.map_err(|_| Error::from_text(ErrorCode::Timeout, "timed out waiting for browser callback"))?
                    .map_err(io_error("could not accept browser callback"))?
            }
            _ = tokio::signal::ctrl_c() => {
                return Err(Error::canceled());
            }
        };

        let Ok(Some(req)) = read_http_request(&mut stream).await else {
            continue;
        };
        let Some(parsed) = parse_target_url(port, &req.target) else {
            continue;
        };
        if parsed.path() != "/oauth/openrouter/callback" {
            let resp = html_response(404, "Not Found", "<p>Not found.</p>");
            let _ = write_http_response(&mut stream, &resp).await;
            continue;
        }
        let params: BTreeMap<_, _> = parsed.query_pairs().into_owned().collect();
        let Some(code) = params.get("code").filter(|c| !c.trim().is_empty()) else {
            let resp = html_response(
                400,
                "Bad Request",
                "<p>Missing authorization code. Waiting for approval callback...</p>",
            );
            let _ = write_http_response(&mut stream, &resp).await;
            continue;
        };
        if !session.matches_state(params.get("state").map(String::as_str)) {
            let resp = html_response(
                400,
                "Bad Request",
                "<p>State mismatch on callback. Waiting for matching session...</p>",
            );
            let _ = write_http_response(&mut stream, &resp).await;
            continue;
        }

        match session
            .exchange(code, params.get("state").map(String::as_str))
            .await
        {
            Ok(minted_key) => {
                let kind = store.set("openrouter", &minted_key)?;
                let resp = html_response(
                    200,
                    "OK",
                    "<!DOCTYPE html><html><body style=\"background:#181818;color:#F0F0F0;font-family:sans-serif;display:grid;place-items:center;height:100vh;margin:0;\"><div><h2 style=\"margin:0 0 8px;color:#3FA266;\">OpenRouter Connected</h2><p style=\"color:#F0F0F0BD;margin:0;\">API key saved to your keystore. You can close this tab.</p></div></body></html>",
                );
                let _ = write_http_response(&mut stream, &resp).await;
                return Ok(kind);
            }
            Err(err) => {
                let resp = html_response(
                    502,
                    "Bad Gateway",
                    "<p>Key exchange failed. Check terminal output for details.</p>",
                );
                let _ = write_http_response(&mut stream, &resp).await;
                return Err(err);
            }
        }
    }
}

async fn accept_loop(
    listener: TcpListener,
    state: ServerState,
    mut shutdown_rx: watch::Receiver<bool>,
    idle_timeout: Duration,
) {
    let mut deadline = Box::pin(time::sleep(idle_timeout));
    let mut handlers = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            () = &mut deadline => break,
            _ = handlers.join_next(), if !handlers.is_empty() => {}
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    break;
                };
                deadline.as_mut().reset(time::Instant::now() + idle_timeout);
                let handler = handle_connection(stream, state.clone(), shutdown_rx.clone());
                handlers.spawn(time::timeout(CONNECTION_TIMEOUT, handler));
            }
        }
    }
    // Stop admitting work, including on browser preconnects, then finish dispatched
    // requests before an interactive retry reads the store.
    drop(listener);
    let _ = state.shutdown_tx.send(true);
    while handlers.join_next().await.is_some() {}
}

async fn handle_connection(
    mut stream: TcpStream,
    state: ServerState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let request = tokio::select! {
        biased;
        _ = shutdown_rx.changed() => return Ok(()),
        request = read_http_request(&mut stream) => request?,
    };
    let Some(req) = request else {
        return Ok(());
    };
    let response = dispatch_request(&req, &state).await;
    write_http_response(&mut stream, &response).await
}

async fn dispatch_request(req: &RawRequest, state: &ServerState) -> HttpResponse {
    if !valid_host_header(&req.headers, state.port) {
        return json_error(403, "Forbidden", "invalid Host header");
    }
    let Some(target_url) = parse_target_url(state.port, &req.target) else {
        return json_error(400, "Bad Request", "malformed request URI");
    };
    let path = target_url.path();

    if req.method == "GET" && path == "/" {
        return html_response(200, "OK", UI_HTML);
    }
    if req.method == "GET" && path == "/mcp.js" {
        return js_response(MCP_JS);
    }
    if req.method == "GET" && path == "/registry.js" {
        return js_response(REGISTRY_JS);
    }
    if req.method == "GET" && path == "/favicon.ico" {
        return HttpResponse {
            status: 204,
            reason: "No Content",
            content_type: "text/plain; charset=utf-8",
            extra_headers: Vec::new(),
            body: Vec::new(),
        };
    }
    if req.method == "GET" && path == "/oauth/openrouter/callback" {
        return handle_oauth_callback(&target_url, state).await;
    }

    if let Err(resp) = check_api_csrf(req, state) {
        return resp;
    }

    dispatch_authenticated_api(req, &target_url, state).await
}

fn check_api_csrf(req: &RawRequest, state: &ServerState) -> Result<(), HttpResponse> {
    let expected_origin = format!("http://127.0.0.1:{}", state.port);
    if let Some(origin) = req.headers.get("origin")
        && origin != &expected_origin
    {
        return Err(json_error(403, "Forbidden", "cross-origin request denied"));
    }
    if let Some(fetch_site) = req.headers.get("sec-fetch-site")
        && !matches!(fetch_site.as_str(), "same-origin" | "none")
    {
        return Err(json_error(403, "Forbidden", "cross-site request denied"));
    }
    let Some(supplied_token) = req.headers.get("x-runvil-token") else {
        return Err(json_error(403, "Forbidden", "missing X-Runvil-Token"));
    };
    if !constant_time_str_eq(supplied_token.as_bytes(), state.session_token.as_bytes()) {
        return Err(json_error(403, "Forbidden", "invalid X-Runvil-Token"));
    }
    Ok(())
}

async fn handle_status(state: &ServerState) -> HttpResponse {
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let providers = store.list_status()?;
        let roles = store.roles()?;
        let config_usage = store.config_usage().ok();
        let mcp_servers = store.mcp_servers().unwrap_or_default();
        Ok::<_, Error>((providers, roles, config_usage, mcp_servers))
    })
    .await;
    match result {
        Ok(Ok((providers, roles, config_usage, mcp_servers))) => json_ok(&StatusPayload {
            storage_kind: state.store.storage_kind(),
            storage_label: state.store.storage_kind().label(),
            focus: state.focus.clone(),
            providers,
            roles,
            config_usage,
            mcp_servers,
            mcp_override_active: mcp::override_active(),
        }),
        Ok(Err(err)) => json_error(500, "Internal Server Error", &err.to_string()),
        Err(_) => json_error(500, "Internal Server Error", "status read task failed"),
    }
}

async fn dispatch_authenticated_api(
    req: &RawRequest,
    target_url: &Url,
    state: &ServerState,
) -> HttpResponse {
    let path = target_url.path();
    if req.method == "GET" && path == "/api/status" {
        return handle_status(state).await;
    }

    if path == "/api/mcp-servers" || path == "/api/mcp-servers/verify" {
        return mcp::handle_mcp_api(req, target_url, state).await;
    }

    if req.method == "GET" && path == "/api/mcp-registry" {
        return registry::handle_registry_search(target_url, state).await;
    }

    if req.method == "GET" && path == "/api/models" {
        return match discover_models(&state.store, None).await {
            Ok(providers) => json_ok(&ModelsPayload { providers }),
            Err(err) => json_error(500, "Internal Server Error", &err.to_string()),
        };
    }

    if req.method == "PUT" && path == "/api/roles" {
        let Ok(parsed) = serde_json::from_slice::<RolesUpdateRequest>(&req.body) else {
            return json_error(400, "Bad Request", "malformed roles JSON");
        };
        let result = if let Some(updates) = parsed.updates {
            let mut typed = Vec::with_capacity(updates.len());
            for (name, value) in &updates {
                match crate::parse_role(name) {
                    Ok(role) => typed.push((role, value.as_deref())),
                    Err(err) => return json_error(400, "Bad Request", &err.to_string()),
                }
            }
            state.store.update_roles(typed)
        } else if let Some(roles) = parsed.roles {
            state.store.replace_roles(&roles)
        } else {
            return json_error(400, "Bad Request", "provide `updates` or `roles`");
        };
        if let Err(err) = result {
            return json_error(400, "Bad Request", &err.to_string());
        }
        return match state.store.roles() {
            Ok(roles) => json_ok(&serde_json::json!({ "roles": roles })),
            Err(err) => json_error(500, "Internal Server Error", &err.to_string()),
        };
    }

    if req.method == "POST" && path == "/api/done" {
        let _ = state.shutdown_tx.send(true);
        return json_ok(&serde_json::json!({ "ok": true }));
    }

    if req.method == "POST" && path == "/api/oauth/openrouter/start" {
        return handle_oauth_start(state);
    }

    if req.method == "POST" && path == "/api/custom-endpoints" {
        return handle_create_custom(&req.body, state).await;
    }

    if let Some(rest) = path.strip_prefix("/api/credentials/") {
        if let Some(id) = rest.strip_suffix("/verify")
            && req.method == "POST"
        {
            return handle_verify_credential(id, &req.body, state).await;
        }
        if !rest.contains('/') {
            return match req.method.as_str() {
                "PUT" => handle_put_credential(rest, &req.body, state).await,
                "DELETE" => handle_delete_credential(rest, state),
                _ => json_error(405, "Method Not Allowed", "unsupported method"),
            };
        }
    }

    json_error(404, "Not Found", "unknown API endpoint")
}

async fn handle_create_custom(body: &[u8], state: &ServerState) -> HttpResponse {
    let Ok(parsed) = serde_json::from_slice::<CreateCustomRequest>(body) else {
        return json_error(400, "Bad Request", "malformed custom endpoint JSON");
    };
    let saved = match state.store.upsert_custom_endpoint(
        &parsed.id,
        &parsed.display_name,
        &parsed.base_url,
        parsed.dialect,
        parsed.value.as_deref(),
    ) {
        Ok(saved) => saved,
        Err(err) => return json_error(400, "Bad Request", &err.to_string()),
    };
    let provider = match state.store.provider(&saved.entry.key_env) {
        Ok(provider) => provider,
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    let key = parsed
        .value
        .filter(|v| parsed.verify && !v.trim().is_empty());
    let stored_kind = saved.key_storage.unwrap_or(saved.settings_storage);
    saved_response(
        &provider,
        stored_kind,
        Some(saved.settings_storage),
        saved.key_storage,
        key.as_deref(),
        Some(&saved.entry.base_url),
    )
    .await
}

async fn handle_put_credential(id: &str, body: &[u8], state: &ServerState) -> HttpResponse {
    let provider = match state.store.provider(id) {
        Ok(provider) => provider,
        Err(err)
            if err
                .facts
                .get(&runvil_types::ErrorFact::Reason)
                .and_then(serde_json::Value::as_str)
                == Some("unknown_provider") =>
        {
            return json_error(404, "Not Found", "unknown provider");
        }
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    let entry = provider.entry();
    let Ok(mut parsed) = serde_json::from_slice::<SaveRequest>(body) else {
        return json_error(400, "Bad Request", "expected JSON object");
    };
    let trimmed_val = parsed
        .value
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if entry.kind == runvil_keys::ProviderKind::Asset
        && trimmed_val.is_some()
        && parsed.base_url.is_none()
    {
        parsed.base_url = match provider.resolve() {
            Ok(resolved) => Some(resolved.base_url.into()),
            Err(err) => return json_error(400, "Bad Request", &err.message),
        };
    }
    let saved = match (trimmed_val, parsed.base_url.as_deref()) {
        (Some(secret), Some(url)) => provider
            .set_key_and_base_url(secret, url)
            .map(|(settings, key)| (settings, Some(key))),
        (Some(secret), None) => provider.set_key(secret).map(|key| (None, Some(key))),
        (None, Some(url)) => provider
            .set_base_url(Some(url))
            .map(|settings| (settings, None)),
        (None, None) => {
            return json_error(400, "Bad Request", "provide an API key or Base URL to save");
        }
    };
    let (url_storage, key_storage) = match saved {
        Ok(locations) => locations,
        Err(err) => return json_error(400, "Bad Request", &err.message),
    };
    let stored_kind = key_storage
        .or(url_storage)
        .unwrap_or_else(|| state.store.storage_kind());
    // A URL-only edit never authorizes sending a retained Hub token.
    let stored =
        if parsed.verify && trimmed_val.is_none() && entry.kind != runvil_keys::ProviderKind::Asset
        {
            match provider.resolve() {
                Ok(resolved) => resolved.key.map(|secret| secret.expose_secret().to_owned()),
                Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
            }
        } else {
            None
        };
    let key = trimmed_val.or(stored.as_deref()).filter(|_| parsed.verify);
    saved_response(
        &provider,
        stored_kind,
        url_storage,
        key_storage,
        key,
        parsed.base_url.as_deref(),
    )
    .await
}

async fn saved_response(
    provider: &Provider,
    stored_kind: StorageKind,
    settings_storage: Option<StorageKind>,
    key_storage: Option<StorageKind>,
    key_for_probe: Option<&str>,
    submitted_url: Option<&str>,
) -> HttpResponse {
    let entry = provider.entry();
    let status = match provider.status() {
        Ok(status) => status,
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    // The submitted destination can differ from the environment override
    // shown in status. A test of the submitted key belongs to that destination.
    let probe_url = match submitted_url {
        Some(url) if !url.trim().is_empty() => url,
        Some(_) if entry.kind == runvil_keys::ProviderKind::Asset => &entry.base_url,
        _ => &status.effective_base_url,
    };
    let verify = match key_for_probe {
        Some(key) => Some(
            verify_credential(entry, key, probe_url)
                .await
                .unwrap_or_else(|err| VerifyOutcome::Unreachable { message: err.prose }),
        ),
        None => None,
    };
    json_ok(&SavePayload {
        stored_in: stored_kind.label(),
        settings_stored_in: settings_storage.map(StorageKind::label),
        key_stored_in: key_storage.map(StorageKind::label),
        status,
        verify,
    })
}

fn handle_delete_credential(id: &str, state: &ServerState) -> HttpResponse {
    let provider = match state.store.provider(id) {
        Ok(provider) => provider,
        Err(err)
            if err
                .facts
                .get(&runvil_types::ErrorFact::Reason)
                .and_then(serde_json::Value::as_str)
                == Some("unknown_provider") =>
        {
            return json_error(404, "Not Found", "unknown provider");
        }
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    let result = if provider.is_custom() {
        provider.remove_custom_endpoint()
    } else {
        provider.clear_key()
    };
    match result {
        Ok(removed) => json_ok(&DeletePayload { removed }),
        Err(err) => json_error(500, "Internal Server Error", &err.to_string()),
    }
}

async fn handle_verify_credential(id: &str, body: &[u8], state: &ServerState) -> HttpResponse {
    let provider = match state.store.provider(id) {
        Ok(provider) => provider,
        Err(err)
            if err
                .facts
                .get(&runvil_types::ErrorFact::Reason)
                .and_then(serde_json::Value::as_str)
                == Some("unknown_provider") =>
        {
            return json_error(404, "Not Found", "unknown provider");
        }
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    let entry = provider.entry();
    let parsed = if body.is_empty() {
        VerifyRequest::default()
    } else {
        match serde_json::from_slice::<VerifyRequest>(body) {
            Ok(req) => req,
            Err(_) => return json_error(400, "Bad Request", "malformed JSON body"),
        }
    };
    let has_base_url = parsed.base_url.is_some();
    let explicit_value = parsed.value.filter(|v| !v.trim().is_empty());
    let explicit_url = parsed.base_url.filter(|u| !u.trim().is_empty());
    let needs_default_url =
        explicit_url.is_none() && !(has_base_url && entry.kind == runvil_keys::ProviderKind::Asset);
    let resolved = if explicit_value.is_none() || needs_default_url {
        match provider.resolve() {
            Ok(resolved) => Some(resolved),
            Err(err) => return json_error(400, "Bad Request", &err.to_string()),
        }
    } else {
        None
    };
    let candidate = match explicit_value {
        Some(val) => val,
        None if entry.kind == runvil_keys::ProviderKind::Asset && has_base_url => {
            return json_error(
                400,
                "Bad Request",
                "enter a token to test a different Hub URL",
            );
        }
        None => match resolved.as_ref().and_then(|r| r.key.as_ref()) {
            Some(secret) => secret.expose_secret().to_owned(),
            None => {
                return json_error(400, "Bad Request", "credential is not configured yet");
            }
        },
    };
    let base_url = match explicit_url {
        Some(url) => url,
        None if has_base_url && entry.kind == runvil_keys::ProviderKind::Asset => {
            entry.base_url.clone()
        }
        None => match resolved {
            Some(r) => r.base_url.into(),
            None => entry.base_url.clone(),
        },
    };
    match verify_credential(entry, &candidate, &base_url).await {
        Ok(outcome) => json_ok(&outcome),
        Err(err) => json_error(400, "Bad Request", &err.to_string()),
    }
}

fn handle_oauth_start(state: &ServerState) -> HttpResponse {
    let Ok(entry) = find_provider("openrouter") else {
        return json_error(500, "Internal Server Error", "openrouter missing");
    };
    let Some(oauth) = &entry.oauth else {
        return json_error(500, "Internal Server Error", "openrouter oauth missing");
    };
    let authorize_url = state
        .oauth_authorize_override
        .as_deref()
        .unwrap_or(&oauth.authorize_url);
    let token_url = state
        .oauth_token_override
        .clone()
        .unwrap_or_else(|| oauth.token_url.clone());

    let session = match PkceSession::generate(token_url) {
        Ok(session) => session,
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    let callback_base = format!("http://127.0.0.1:{}/oauth/openrouter/callback", state.port);
    let redirect = match session.authorize_url(authorize_url, &callback_base) {
        Ok(url) => url,
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    {
        let mut slot = state
            .pkce
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(session);
    }
    json_ok(&OAuthStartPayload {
        authorize_url: redirect,
    })
}

async fn handle_oauth_callback(target_url: &Url, state: &ServerState) -> HttpResponse {
    let params: BTreeMap<_, _> = target_url.query_pairs().into_owned().collect();
    let Some(code) = params.get("code").filter(|c| !c.trim().is_empty()) else {
        return redirect_to_console(state, "openrouter_err");
    };
    let returned_state = params.get("state").map(String::as_str);
    let session = {
        let mut slot = state
            .pkce
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|pending| pending.matches_state(returned_state))
        {
            slot.take()
        } else {
            None
        }
    };
    let Some(session) = session else {
        return redirect_to_console(state, "openrouter_err");
    };
    match session.exchange(code, returned_state).await {
        Ok(minted) => {
            if state.store.set("openrouter", &minted).is_ok() {
                redirect_to_console(state, "openrouter_ok")
            } else {
                redirect_to_console(state, "openrouter_err")
            }
        }
        Err(_) => redirect_to_console(state, "openrouter_err"),
    }
}

fn redirect_to_console(state: &ServerState, notice: &str) -> HttpResponse {
    let location = format!(
        "http://127.0.0.1:{}/#token={}&focus=openrouter&oauth={notice}",
        state.port, state.session_token
    );
    HttpResponse {
        status: 302,
        reason: "Found",
        content_type: "text/plain; charset=utf-8",
        extra_headers: vec![(String::from("Location"), location)],
        body: b"Redirecting...".to_vec(),
    }
}

fn valid_host_header(headers: &BTreeMap<String, String>, port: u16) -> bool {
    let Some(host) = headers.get("host") else {
        return false;
    };
    host == &format!("127.0.0.1:{port}")
}

fn parse_target_url(port: u16, target: &str) -> Option<Url> {
    if !target.starts_with('/') {
        return None;
    }
    Url::parse(&format!("http://127.0.0.1:{port}{target}")).ok()
}

fn html_response(status: u16, reason: &'static str, html: &str) -> HttpResponse {
    HttpResponse {
        status,
        reason,
        content_type: "text/html; charset=utf-8",
        extra_headers: vec![(
            String::from("Content-Security-Policy"),
            String::from(CSP_HEADER),
        )],
        body: html.as_bytes().to_vec(),
    }
}

fn js_response(script: &str) -> HttpResponse {
    HttpResponse {
        status: 200,
        reason: "OK",
        content_type: "text/javascript; charset=utf-8",
        extra_headers: Vec::new(),
        body: script.as_bytes().to_vec(),
    }
}

fn json_ok<T: Serialize>(payload: &T) -> HttpResponse {
    let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    HttpResponse {
        status: 200,
        reason: "OK",
        content_type: "application/json; charset=utf-8",
        extra_headers: Vec::new(),
        body: bytes,
    }
}

fn json_error(status: u16, reason: &'static str, message: &str) -> HttpResponse {
    let bytes = serde_json::to_vec(&serde_json::json!({ "error": message }))
        .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec());
    HttpResponse {
        status,
        reason,
        content_type: "application/json; charset=utf-8",
        extra_headers: Vec::new(),
        body: bytes,
    }
}

async fn read_http_request(stream: &mut TcpStream) -> io::Result<Option<RawRequest>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0_u8; 2048];
    let header_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete HTTP request headers",
            ));
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP request headers exceed 16 KiB limit",
            ));
        }
    };

    let mut headers_storage = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut headers_storage);
    let status = parsed
        .parse(&buf[..header_end])
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if status.is_partial() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "partial HTTP headers",
        ));
    }

    let method = parsed.method.unwrap_or("GET").to_owned();
    let target = parsed.path.unwrap_or("/").to_owned();
    let mut headers = BTreeMap::new();
    for header in parsed.headers.iter() {
        if let Ok(val) = std::str::from_utf8(header.value) {
            headers.insert(header.name.to_ascii_lowercase(), val.trim().to_owned());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > MAX_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP request body exceeds 32 KiB limit",
        ));
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated HTTP request body",
            ));
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_len);

    Ok(Some(RawRequest {
        method,
        target,
        headers,
        body,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

async fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len()
    );
    for (name, val) in &resp.extra_headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(val);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&resp.body).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::Client;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;
    use url::Url;

    use super::{ConsoleOptions, saved_response, start_console};
    use crate::{CredentialStore, Dialect, discover_models};

    #[tokio::test]
    async fn discovers_custom_loopback_models_without_authentication() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let store = CredentialStore::in_memory();
        let id = format!("test-discovery-{}", addr.port());
        store
            .upsert_custom_endpoint(
                &id,
                "Local",
                &format!("http://{addr}/v1/"),
                Dialect::OpenAi,
                None,
            )
            .unwrap();
        let probe = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = super::read_http_request(&mut stream)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.target, "/v1/models");
            for header in ["authorization", "x-api-key", "x-goog-api-key"] {
                assert!(!request.headers.contains_key(header));
            }
            let response = super::json_ok(&serde_json::json!({"data": [{"id": "tiny"}]}));
            super::write_http_response(&mut stream, &response)
                .await
                .unwrap();
        });
        let results = discover_models(&store, Some(&id)).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].error, None);
        assert_eq!(results[0].models[0].slug, format!("{id}/tiny"));
        probe.await.unwrap();
    }

    #[tokio::test]
    async fn save_probes_the_submitted_url_even_when_status_reports_a_different_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let probe = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = super::read_http_request(&mut stream)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.target, "/v1/models");
            assert_eq!(request.headers["authorization"], "Bearer test-only");
            let response = super::json_ok(&serde_json::json!({"data": []}));
            super::write_http_response(&mut stream, &response)
                .await
                .unwrap();
        });
        let store = CredentialStore::in_memory();
        let saved = store
            .upsert_custom_endpoint(
                "local-probe",
                "Local",
                "http://127.0.0.1:1/unselected",
                Dialect::OpenAi,
                None,
            )
            .unwrap();
        let provider = store.provider(&saved.entry.key_env).unwrap();
        let response = saved_response(
            &provider,
            saved.settings_storage,
            Some(saved.settings_storage),
            saved.key_storage,
            Some("test-only"),
            Some(&base),
        )
        .await;
        let result: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(result["verify"]["status"], "valid");
        assert_eq!(result["settings_stored_in"], saved.settings_storage.label());
        assert!(result.get("key_stored_in").is_none());
        probe.await.unwrap();
    }

    #[tokio::test]
    async fn saved_response_reports_split_settings_and_key_storage_locations() {
        use super::StorageKind;

        let store = CredentialStore::in_memory();
        store.set("openai", "test-key").unwrap();
        let provider = store.provider("openai").unwrap();
        let split = saved_response(
            &provider,
            StorageKind::WindowsCredentialManager,
            Some(StorageKind::EncryptedVault),
            Some(StorageKind::WindowsCredentialManager),
            None,
            None,
        )
        .await;
        let body: Value = serde_json::from_slice(&split.body).unwrap();
        assert_eq!(
            body["stored_in"],
            StorageKind::WindowsCredentialManager.label()
        );
        assert_eq!(
            body["settings_stored_in"],
            StorageKind::EncryptedVault.label()
        );
        assert_eq!(
            body["key_stored_in"],
            StorageKind::WindowsCredentialManager.label()
        );
    }

    #[tokio::test]
    async fn verify_explicit_hub_token_without_base_url_uses_configured_mirror() {
        use super::{Arc, Mutex, ServerState, watch};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mirror = format!("http://{}/hub", listener.local_addr().unwrap());
        let probe = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = super::read_http_request(&mut stream)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.target, "/hub/api/whoami-v2");
            assert_eq!(request.headers["authorization"], "Bearer hf_explicit_only");
            let response = super::json_ok(&serde_json::json!({"name": "ok"}));
            super::write_http_response(&mut stream, &response)
                .await
                .unwrap();
        });

        let store = CredentialStore::in_memory();
        store.set_base_url("huggingface", Some(&mirror)).unwrap();
        let (shutdown_tx, _) = watch::channel(false);
        let state = ServerState {
            store,
            port: 0,
            session_token: String::from("tok"),
            focus: None,
            oauth_authorize_override: None,
            oauth_token_override: None,
            registry_origin: None,
            pkce: Arc::new(Mutex::new(None)),
            shutdown_tx,
        };
        let body = serde_json::to_vec(&serde_json::json!({"value": "hf_explicit_only"})).unwrap();
        let response = super::handle_verify_credential("huggingface", &body, &state).await;
        assert_eq!(response.status, 200);
        let payload: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(payload["status"], "valid");
        probe.await.unwrap();
    }

    enum Stop {
        Done,
        Idle,
        Interrupt,
    }

    #[tokio::test]
    async fn shutdown_drains_dispatched_saves_but_closes_idle_connections() {
        for stop in [Stop::Done, Stop::Idle, Stop::Interrupt] {
            timeout(Duration::from_secs(5), shutdown_during_save(stop))
                .await
                .expect("shutdown must not wait for the connection timeout");
        }
    }

    async fn shutdown_during_save(stop: Stop) {
        let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hub", hub.local_addr().unwrap());
        let store = CredentialStore::in_memory();
        let label = store.storage_kind().label();
        let handle = start_console(
            store,
            ConsoleOptions {
                open_browser: false,
                idle_timeout: if matches!(stop, Stop::Idle) {
                    Duration::from_millis(500)
                } else {
                    Duration::from_secs(30)
                },
                ..ConsoleOptions::default()
            },
        )
        .await
        .unwrap();
        let addr = handle.addr();
        let mut idle = TcpStream::connect(addr).await.unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let save = tokio::spawn(
            client
                .put(format!("http://{addr}/api/credentials/huggingface"))
                .header("X-Runvil-Token", handle.session_token())
                .json(&serde_json::json!({
                    "value": "hf_test_only", "base_url": url, "verify": true,
                }))
                .send(),
        );
        // Hold verification open after the paired edit has reached storage.
        let (mut probe, _) = hub.accept().await.unwrap();
        let request = super::read_http_request(&mut probe).await.unwrap().unwrap();
        assert_eq!(request.target, "/hub/api/whoami-v2");
        assert_eq!(request.headers["authorization"], "Bearer hf_test_only");
        if matches!(stop, Stop::Done) {
            let done = client
                .post(format!("http://{addr}/api/done"))
                .header("X-Runvil-Token", handle.session_token())
                .send()
                .await
                .unwrap();
            assert_eq!(done.json::<Value>().await.unwrap()["ok"], true);
        }
        let closed = tokio::spawn(async move {
            match stop {
                Stop::Interrupt => handle.shutdown().await,
                Stop::Done | Stop::Idle => handle.join.await,
            }
        });
        assert_eq!(idle.read(&mut [0]).await.unwrap(), 0);
        assert!(TcpStream::connect(addr).await.is_err());
        assert!(!closed.is_finished(), "the save is still in progress");
        super::write_http_response(
            &mut probe,
            &super::json_ok(&serde_json::json!({"name":"ok"})),
        )
        .await
        .unwrap();
        let response = save.await.unwrap().unwrap();
        let result: Value = response.json().await.unwrap();
        assert_eq!(result["verify"]["status"], "valid");
        assert_eq!(result["key_stored_in"], label);
        assert_eq!(result["settings_stored_in"], label);
        closed.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn console_enforces_csrf_token_host_origin_and_never_echoes_raw_secrets() {
        let store = CredentialStore::in_memory();
        let raw_secret = "AIzaSySuperSecretKeyNeverEchoed9876";
        store.set("gemini", raw_secret).expect("seed gemini");

        let handle = start_console(
            store.clone(),
            ConsoleOptions {
                focus: Some(String::from("google")),
                open_browser: false,
                idle_timeout: Duration::from_secs(30),
                oauth_authorize_override: None,
                oauth_token_override: None,
            },
        )
        .await
        .expect("start console");

        let base = format!("http://127.0.0.1:{}", handle.addr().port());
        let token = handle.session_token().to_owned();
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");

        // 1. UI HTML loads without X-Runvil-Token.
        let html_res = client.get(format!("{base}/")).send().await.expect("GET /");
        assert_eq!(html_res.status().as_u16(), 200);
        let html_text = html_res.text().await.expect("html text");
        assert!(html_text.contains("Runvil Credentials"));

        // 2. Missing X-Runvil-Token on /api/status is denied (403).
        let unauth = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .expect("unauth");
        assert_eq!(unauth.status().as_u16(), 403);

        // 3. Cross-origin Origin header is denied even with valid token (403).
        let bad_origin = client
            .get(format!("{base}/api/status"))
            .header("X-Runvil-Token", &token)
            .header("Origin", "https://evil.example.com")
            .send()
            .await
            .expect("bad origin");
        assert_eq!(bad_origin.status().as_u16(), 403);

        // 4. Authenticated /api/status succeeds, resolves focus="gemini", and masks secret.
        let ok_res = client
            .get(format!("{base}/api/status"))
            .header("X-Runvil-Token", &token)
            .send()
            .await
            .expect("ok status");
        assert_eq!(ok_res.status().as_u16(), 200);
        let raw_body = ok_res.text().await.expect("status body");
        assert!(
            !raw_body.contains(raw_secret),
            "status payload must never contain raw secret"
        );
        let json: Value = serde_json::from_str(&raw_body).expect("json");
        assert_eq!(json["focus"], "gemini");

        // 5. PUT + DELETE round-trip via API.
        let put_res = client
            .put(format!("{base}/api/credentials/brave"))
            .header("X-Runvil-Token", &token)
            .json(&serde_json::json!({ "value": "BSANewBraveKey123456", "verify": false }))
            .send()
            .await
            .expect("put brave");
        assert_eq!(put_res.status().as_u16(), 200);

        let del_res = client
            .delete(format!("{base}/api/credentials/brave"))
            .header("X-Runvil-Token", &token)
            .send()
            .await
            .expect("delete brave");
        assert_eq!(del_res.status().as_u16(), 200);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn console_openrouter_pkce_flow_mints_and_stores_key_end_to_end() {
        let mock_or = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock openrouter");
        let mock_port = mock_or.local_addr().expect("addr").port();
        let mock_task = tokio::spawn(async move {
            let (mut stream, _) = mock_or.accept().await.expect("accept");
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).await.expect("read");
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(req_text.contains("POST /api/v1/auth/keys"));
            assert!(req_text.contains("code_verifier"));
            let body = r#"{"key":"sk-or-v1-minted-pkce-secret-9999"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.expect("write");
        });

        let store = CredentialStore::in_memory();
        let handle = start_console(
            store.clone(),
            ConsoleOptions {
                focus: None,
                open_browser: false,
                idle_timeout: Duration::from_secs(30),
                oauth_authorize_override: Some(format!("http://127.0.0.1:{mock_port}/auth")),
                oauth_token_override: Some(format!(
                    "http://127.0.0.1:{mock_port}/api/v1/auth/keys"
                )),
            },
        )
        .await
        .expect("start console");

        let base = format!("http://127.0.0.1:{}", handle.addr().port());
        let token = handle.session_token().to_owned();
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");

        let start: Value = client
            .post(format!("{base}/api/oauth/openrouter/start"))
            .header("X-Runvil-Token", &token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("oauth start")
            .json()
            .await
            .expect("json");
        let auth_url = Url::parse(start["authorize_url"].as_str().expect("url")).expect("parse");
        let auth_q: std::collections::BTreeMap<_, _> =
            auth_url.query_pairs().into_owned().collect();
        let cb_url = Url::parse(auth_q.get("callback_url").expect("cb")).expect("parse cb");
        let state_param = cb_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .expect("state");

        let cb_res = client
            .get(format!(
                "{base}/oauth/openrouter/callback?code=auth-code-123&state={state_param}"
            ))
            .send()
            .await
            .expect("callback");
        assert_eq!(cb_res.status().as_u16(), 302);
        let loc = cb_res
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(loc.contains("oauth=openrouter_ok"));

        mock_task.await.expect("mock task");
        let resolved = store
            .resolver()
            .with_environment(|_| None)
            .resolve()
            .expect("resolve");
        assert_eq!(
            resolved
                .endpoints
                .iter()
                .find(|endpoint| endpoint.id() == "openrouter")
                .and_then(runvil_client::Endpoint::key)
                .map(runvil_types::SecretString::expose_secret),
            Some("sk-or-v1-minted-pkce-secret-9999")
        );

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn console_mcp_crud_toggle_verify_and_config_usage_round_trip() {
        let store = CredentialStore::in_memory();
        let handle = start_console(
            store.clone(),
            ConsoleOptions {
                open_browser: false,
                idle_timeout: Duration::from_secs(30),
                ..ConsoleOptions::default()
            },
        )
        .await
        .expect("start console");
        let base = format!("http://127.0.0.1:{}", handle.addr().port());
        let token = handle.session_token().to_owned();
        let client = Client::builder().no_proxy().build().unwrap();

        // Create remote HTTP server with secret header; never echoed in status.
        let secret = "Bearer super-secret-mcp-token-xyz";
        let created: Value = client
            .post(format!("{base}/api/mcp-servers"))
            .header("X-Runvil-Token", &token)
            .json(&serde_json::json!({
                "name": "my/api server",
                "transport": "remote",
                "url": "https://example.test/mcp/",
                "headers": [{ "key": "Authorization", "value": secret }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(created["server"]["name"], "my/api server");
        assert!(created["server"]["spec"]["enabled"].as_bool().unwrap());

        let status_raw = client
            .get(format!("{base}/api/status"))
            .header("X-Runvil-Token", &token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!status_raw.contains("super-secret-mcp-token-xyz"));
        let status: Value = serde_json::from_str(&status_raw).unwrap();
        assert!(status["config_usage"]["used_bytes"].as_u64().unwrap() > 0);
        assert_eq!(status["config_usage"]["limit_bytes"], 2560);

        // Verify refuses retained header when URL changes (trailing slash counts).
        let bad_verify = client
            .post(format!("{base}/api/mcp-servers/verify"))
            .header("X-Runvil-Token", &token)
            .json(&serde_json::json!({
                "name": "my/api server",
                "url": "https://example.test/mcp",
                "headers": [{ "key": "Authorization", "value": null }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_verify.status().as_u16(), 400);

        // Toggle disabled via PATCH preserves secret account.
        let toggled: Value = client
            .patch(format!("{base}/api/mcp-servers?name=my%2Fapi%20server"))
            .header("X-Runvil-Token", &token)
            .json(&serde_json::json!({ "enabled": false }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!toggled["server"]["spec"]["enabled"].as_bool().unwrap());
        assert!(toggled["server"]["secret_hints"]["Authorization"].is_string());

        // Delete removes definition and secrets.
        let del: Value = client
            .delete(format!("{base}/api/mcp-servers?name=my%2Fapi%20server"))
            .header("X-Runvil-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(del["removed"], true);
        assert!(store.mcp_servers().unwrap().is_empty());

        handle.shutdown().await.unwrap();
    }
}
