//! Live HTTP credential verification and parallel `/models` discovery built
//! on [`runvil_client::Client::fetch_models`].

use std::num::NonZeroU64;
use std::time::Duration;

use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use runvil_client::{BaseUrl, Client as ProviderClient, Endpoint};
use runvil_keys::{
    ModelSourceState, ProbeKind, ProviderEntry, ProviderKind, ResolvedMcpHttp, validate_http_base,
    validate_secret,
};
use runvil_types::{Error, ErrorCode, ModelDescriptor, SecretString};
use serde::Serialize;
use serde_json::{Value, json};

use crate::CredentialStore;

const MCP_MODERN_VERSION: &str = "2026-07-28";
const MCP_LEGACY_VERSION: &str = "2025-11-25";
const MCP_PING_DEADLINE: Duration = Duration::from_secs(10);
const MCP_CLEANUP_DEADLINE: Duration = Duration::from_secs(2);
const MAX_PING_BODY_BYTES: usize = 64 * 1024;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_MODELS_BYTES: NonZeroU64 = {
    let Some(v) = NonZeroU64::new(8 * 1024 * 1024) else {
        panic!("8 MiB cap is non-zero");
    };
    v
};

/// Result of probing an upstream provider endpoint with a candidate API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VerifyOutcome {
    /// Upstream accepted the credential (`2xx`).
    Valid {
        /// Short summary message.
        message: String,
    },
    /// Upstream accepted the credential (`429`), though the account is rate-limited.
    ValidRateLimited {
        /// Short summary message.
        message: String,
    },
    /// Upstream rejected the credential (`401` or `403`).
    InvalidCredentials {
        /// HTTP status code (`401` or `403`).
        http_status: u16,
        /// Sanitized upstream failure message.
        message: String,
    },
    /// Network, DNS, TLS, or upstream `5xx` error prevented verification.
    Unreachable {
        /// Sanitized transport or server message.
        message: String,
    },
}

impl VerifyOutcome {
    /// Returns `true` when the credential was accepted (`Valid` or `ValidRateLimited`).
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid { .. } | Self::ValidRateLimited { .. })
    }
}

/// Summary of one discovered upstream model returned by [`discover_models`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredModel {
    /// Full `<provider>/<model_id>` slug usable in `--model` or `--role`.
    pub slug: String,
    /// Upstream model identifier (`"claude-sonnet-4-6"`).
    pub model_id: String,
    /// Human-readable model title/description.
    pub description: String,
    /// Workload kind (`"chat"`, `"embedding"`, `"speech"`, etc.).
    pub kind: String,
    /// Context window in tokens when reported.
    pub context: Option<u32>,
    /// Maximum output tokens when reported.
    pub max_output: Option<u32>,
}

/// Result of enumerating `/models` for one configured provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderModels {
    /// Canonical provider id (`"anthropic"`, `"unsloth"`).
    pub provider_id: String,
    /// Human-readable provider display name.
    pub display_name: String,
    /// Discovered models sorted by `slug`.
    pub models: Vec<DiscoveredModel>,
    /// Sanitized error from preparing or querying this provider.
    pub error: Option<String>,
}

impl ProviderModels {
    fn failed(entry: ProviderEntry, message: String) -> Self {
        Self {
            provider_id: entry.id,
            display_name: entry.display_name,
            models: Vec::new(),
            error: Some(message),
        }
    }
}

/// Probes `entry` at the caller's resolved URL using [`ProviderClient::fetch_models`],
/// OpenRouter `/auth/key`, Brave Search, or Hugging Face Hub `/api/whoami-v2`.
///
/// # Errors
/// Returns an error for an invalid key, URL or client configuration.
pub async fn verify_credential(
    entry: &ProviderEntry,
    raw_secret: &str,
    base_url: &str,
) -> Result<VerifyOutcome, Error> {
    let secret = validate_secret(raw_secret)?;
    let base = validate_http_base(base_url)?;

    if entry.kind != ProviderKind::Model || entry.probe == ProbeKind::OpenrouterKey {
        return probe_special_http(entry, base.url(), secret).await;
    }
    let key = SecretString::new(secret)?;
    let endpoint = Endpoint::new(&entry.id, entry.model_provider()?, base, Some(key))?;
    let client =
        ProviderClient::new(endpoint)?.with_request_limits(VERIFY_TIMEOUT, MAX_MODELS_BYTES);
    Ok(outcome_from_models_result(
        &entry.display_name,
        client.fetch_models().await,
    ))
}

/// Queries `/models` in parallel across configured model providers, optionally
/// limited to `provider_filter`. Keyless discovery requires an explicitly
/// configured loopback model endpoint.
///
/// # Errors
/// Returns an error for an unknown explicit filter, a failed status listing
/// or a failed discovery task. Individual provider errors stay in the results.
pub async fn discover_models(
    store: &CredentialStore,
    provider_filter: Option<&str>,
) -> Result<Vec<ProviderModels>, Error> {
    let mut out = Vec::new();
    let mut tasks = tokio::task::JoinSet::new();
    if let Some(filter) = provider_filter {
        let provider = store.provider(filter)?;
        if provider.entry().kind != ProviderKind::Model {
            return Ok(Vec::new());
        }
        let entry = provider.entry().clone();
        match provider.model_endpoint() {
            Ok(Some(endpoint)) => {
                tasks.spawn(fetch_provider_models(entry, endpoint));
            }
            Ok(None) => {
                let message = format!("`{}` is not configured yet", entry.key_env);
                out.push(ProviderModels::failed(entry, message));
            }
            Err(err) => {
                out.push(ProviderModels::failed(entry, err.prose));
            }
        }
    } else {
        for source in store.model_sources()? {
            match source.state {
                ModelSourceState::Ready(endpoint) => {
                    tasks.spawn(fetch_provider_models(source.entry, endpoint));
                }
                ModelSourceState::Unconfigured => {}
                ModelSourceState::Invalid(err) => {
                    out.push(ProviderModels::failed(source.entry, err.prose));
                }
            }
        }
    }

    while let Some(joined) = tasks.join_next().await {
        out.push(
            joined.map_err(|_| {
                Error::from_text(ErrorCode::Internal, "model discovery task failed")
            })?,
        );
    }
    out.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
    Ok(out)
}

async fn fetch_provider_models(entry: ProviderEntry, endpoint: Endpoint) -> ProviderModels {
    let client = match ProviderClient::new(endpoint)
        .map(|client| client.with_request_limits(VERIFY_TIMEOUT, MAX_MODELS_BYTES))
    {
        Ok(client) => client,
        Err(err) => return ProviderModels::failed(entry, err.message),
    };

    match client.fetch_route_models().await {
        Ok(infos) => {
            let mut models: Vec<DiscoveredModel> = infos.into_iter().map(to_discovered).collect();
            models.sort_by(|a, b| a.slug.cmp(&b.slug));
            ProviderModels {
                provider_id: entry.id,
                display_name: entry.display_name,
                models,
                error: None,
            }
        }
        Err(err) => ProviderModels::failed(entry, err.message),
    }
}

fn to_discovered(info: ModelDescriptor) -> DiscoveredModel {
    let provider_id = info.id().server();
    let model_id = info.id().name().to_owned();
    let slug = format!("{provider_id}/{model_id}");
    let kind = info
        .kind
        .map_or_else(|| String::from("chat"), |k| k.as_str().to_owned());
    DiscoveredModel {
        slug,
        model_id,
        description: info.description,
        kind,
        context: info.context.map(std::num::NonZeroU32::get),
        max_output: info.max_output.map(std::num::NonZeroU32::get),
    }
}

fn outcome_from_models_result(
    display_name: &str,
    res: Result<Vec<ModelDescriptor>, Error>,
) -> VerifyOutcome {
    match res {
        Ok(list) => VerifyOutcome::Valid {
            message: format!(
                "{display_name} accepted the API key ({} model(s) listed)",
                list.len()
            ),
        },
        Err(err) => {
            if let Some(code) = err.provider_rejection_status() {
                VerifyOutcome::InvalidCredentials {
                    http_status: code,
                    message: format!("{display_name} rejected the API key (HTTP {code})"),
                }
            } else if matches!(err.code, ErrorCode::RateLimited | ErrorCode::QuotaExhausted) {
                VerifyOutcome::ValidRateLimited {
                    message: format!("{display_name} accepted the API key (HTTP 429 rate-limited)"),
                }
            } else {
                VerifyOutcome::Unreachable {
                    message: format!("could not verify {display_name}: {}", err.message),
                }
            }
        }
    }
}

async fn probe_special_http(
    entry: &ProviderEntry,
    base: &str,
    secret: &str,
) -> Result<VerifyOutcome, Error> {
    let client = Client::builder()
        .timeout(VERIFY_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| {
            Error::from_text(
                ErrorCode::Transport,
                "could not create the credential verification client",
            )
        })?;

    let req = if entry.probe == ProbeKind::OpenrouterKey {
        client.get(format!("{base}/auth/key")).bearer_auth(secret)
    } else if entry.probe == ProbeKind::BraveSearch {
        client
            .get(format!("{base}/web/search"))
            .header("x-subscription-token", secret)
            .query(&[("q", "runvil"), ("count", "1")])
    } else if entry.id == "huggingface" {
        if !base.starts_with("https://") && !BaseUrl::new(base)?.is_loopback() {
            return Err(Error::setup(
                "invalid_url",
                "use HTTPS or a loopback URL for Hub tokens",
            ));
        }
        client
            .get(format!("{base}/api/whoami-v2"))
            .bearer_auth(secret)
    } else {
        return Err(Error::setup(
            "invalid_provider",
            "unsupported credential probe",
        ));
    };

    let response = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            let scrubbed = err.without_url().to_string().replace(secret, "[REDACTED]");
            return Ok(VerifyOutcome::Unreachable {
                message: format!("could not reach {}: {scrubbed}", entry.display_name),
            });
        }
    };
    let code = response.status().as_u16();
    match code {
        200..=299 => Ok(VerifyOutcome::Valid {
            message: format!("{} accepted the API key (HTTP {code})", entry.display_name),
        }),
        429 if entry.id == "huggingface" => Ok(VerifyOutcome::Unreachable {
            message: "Hugging Face Hub rate limited verification (HTTP 429). Retry later.".into(),
        }),
        429 => Ok(VerifyOutcome::ValidRateLimited {
            message: format!(
                "{} accepted the API key (HTTP 429 rate-limited)",
                entry.display_name
            ),
        }),
        401 | 403 => Ok(VerifyOutcome::InvalidCredentials {
            http_status: code,
            message: format!("{} rejected the API key (HTTP {code})", entry.display_name),
        }),
        other => Ok(VerifyOutcome::Unreachable {
            message: format!(
                "{} returned unexpected HTTP {other} during verification",
                entry.display_name
            ),
        }),
    }
}

/// Performs a lightweight reachability and authentication probe against a
/// resolved remote HTTP MCP endpoint without running `tools/list`.
///
/// Prefers MCP `2026-07-28` `server/discover`, reports recognized modern
/// errors directly, and falls back to legacy `initialize` only on an HTTP 400
/// response lacking a recognized modern error.
pub(crate) async fn ping_mcp_http(target: ResolvedMcpHttp) -> VerifyOutcome {
    let result = tokio::time::timeout(MCP_PING_DEADLINE, ping_mcp_inner(&target)).await;
    match result {
        Ok(outcome) => outcome,
        Err(_) => VerifyOutcome::Unreachable {
            message: String::from("MCP endpoint timed out during reachability check"),
        },
    }
}

async fn ping_mcp_inner(target: &ResolvedMcpHttp) -> VerifyOutcome {
    let Ok(client) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return VerifyOutcome::Unreachable {
            message: String::from("could not create the MCP probe HTTP client"),
        };
    };
    let headers = match build_mcp_headers(target) {
        Ok(headers) => headers,
        Err(message) => return VerifyOutcome::Unreachable { message },
    };

    let resp = match send_discover(&client, &target.url, &headers, MCP_MODERN_VERSION).await {
        Ok(resp) => resp,
        Err(err) => {
            return VerifyOutcome::Unreachable {
                message: format!("could not reach MCP endpoint: {}", scrub_err(err, target)),
            };
        }
    };
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        return classify_ping_2xx(resp, status, "server/discover", target).await;
    }
    if matches!(status, 401 | 403) {
        return VerifyOutcome::InvalidCredentials {
            http_status: status,
            message: format!("MCP endpoint rejected credentials (HTTP {status})"),
        };
    }
    if status == 429 {
        return VerifyOutcome::ValidRateLimited {
            message: String::from("Endpoint answered (HTTP 429 rate-limited). Tools not checked."),
        };
    }
    if status != 400 {
        return VerifyOutcome::Unreachable {
            message: format!("MCP endpoint returned HTTP {status}"),
        };
    }
    let body = read_bounded_body(resp).await.unwrap_or_default();
    if let Some(modern_err) = parse_modern_error(&body) {
        let detail = if modern_err.code == -32022 && !modern_err.supported.is_empty() {
            let joined = modern_err.supported.join(", ");
            let scrubbed = scrub_text(&joined, target);
            let bounded: String = scrubbed.chars().take(120).collect();
            format!("; server supports: {bounded}")
        } else {
            String::new()
        };
        return VerifyOutcome::Unreachable {
            message: format!(
                "MCP server rejected probe (JSON-RPC error {}{detail})",
                modern_err.code
            ),
        };
    }
    ping_legacy_initialize(&client, target, &headers).await
}

async fn ping_legacy_initialize(
    client: &Client,
    target: &ResolvedMcpHttp,
    base_headers: &HeaderMap,
) -> VerifyOutcome {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_LEGACY_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "Runvil", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let resp = match client
        .post(&target.url)
        .headers(base_headers.clone())
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            return VerifyOutcome::Unreachable {
                message: format!("could not reach MCP endpoint: {}", scrub_err(err, target)),
            };
        }
    };
    let status = resp.status().as_u16();
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let outcome = if (200..300).contains(&status) {
        classify_ping_2xx(resp, status, "initialize", target).await
    } else if matches!(status, 401 | 403) {
        VerifyOutcome::InvalidCredentials {
            http_status: status,
            message: format!("MCP endpoint rejected credentials (HTTP {status})"),
        }
    } else if status == 429 {
        VerifyOutcome::ValidRateLimited {
            message: String::from("Endpoint answered (HTTP 429 rate-limited). Tools not checked."),
        }
    } else {
        VerifyOutcome::Unreachable {
            message: format!("MCP endpoint returned HTTP {status} during legacy fallback"),
        }
    };
    if let Some(sid) = session_id {
        let _ = tokio::time::timeout(
            MCP_CLEANUP_DEADLINE,
            client
                .delete(&target.url)
                .headers(base_headers.clone())
                .header("Mcp-Session-Id", sid)
                .send(),
        )
        .await;
    }
    outcome
}

async fn send_discover(
    client: &Client,
    url: &str,
    base_headers: &HeaderMap,
    version: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {
                    "name": "Runvil",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }
    });
    client
        .post(url)
        .headers(base_headers.clone())
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", version)
        .header("Mcp-Method", "server/discover")
        .json(&payload)
        .send()
        .await
}

async fn classify_ping_2xx(
    resp: reqwest::Response,
    status: u16,
    method: &str,
    target: &ResolvedMcpHttp,
) -> VerifyOutcome {
    let body = read_bounded_body(resp).await.unwrap_or_default();
    if let Some((code, msg)) = parse_jsonrpc_error(&body) {
        let suffix = msg
            .map(|m| {
                let scrubbed = scrub_text(&m, target);
                let bounded: String = scrubbed.chars().take(160).collect();
                format!(": {bounded}")
            })
            .unwrap_or_default();
        return VerifyOutcome::Unreachable {
            message: scrub_text(
                &format!(
                    "MCP endpoint returned JSON-RPC error {code} (HTTP {status}, {method}){suffix}"
                ),
                target,
            ),
        };
    }
    VerifyOutcome::Valid {
        message: format!("Endpoint answered. Tools not checked. (HTTP {status}, {method})"),
    }
}

struct ModernError {
    code: i64,
    supported: Vec<String>,
}

fn parse_modern_error(body: &[u8]) -> Option<ModernError> {
    let value: Value = parse_json_or_sse(body)?;
    let err = value.get("error")?;
    let code = err.get("code")?.as_i64()?;
    let recognized = (-32099..=-32000).contains(&code) || code == -32601;
    if !recognized {
        return None;
    }
    let supported = err
        .get("data")
        .and_then(|d| d.get("supported"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Some(ModernError { code, supported })
}

fn parse_jsonrpc_error(body: &[u8]) -> Option<(i64, Option<String>)> {
    let value: Value = parse_json_or_sse(body)?;
    let err = value.get("error")?;
    let code = err.get("code")?.as_i64()?;
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((code, message))
}

fn parse_json_or_sse(body: &[u8]) -> Option<Value> {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        return Some(value);
    }
    let text = std::str::from_utf8(body).ok()?;
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data:")
            && let Ok(value) = serde_json::from_str::<Value>(data.trim())
        {
            return Some(value);
        }
    }
    None
}

fn build_mcp_headers(target: &ResolvedMcpHttp) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (k, v) in &target.headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|_| format!("invalid MCP header name `{k}`"))?;
        let mut value = HeaderValue::from_str(v.expose_secret())
            .map_err(|_| format!("invalid MCP header value for `{k}`"))?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

async fn read_bounded_body(mut resp: reqwest::Response) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_PING_BODY_BYTES.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        out.extend_from_slice(&chunk[..take]);
        if out.len() >= MAX_PING_BODY_BYTES {
            break;
        }
    }
    Some(out)
}

fn scrub_err(err: reqwest::Error, target: &ResolvedMcpHttp) -> String {
    scrub_text(&err.without_url().to_string(), target)
}

fn scrub_text(text: &str, target: &ResolvedMcpHttp) -> String {
    let mut out = text.replace(&target.url, "[URL]");
    for secret in target.headers.values() {
        let raw = secret.expose_secret();
        if !raw.is_empty() {
            out = out.replace(raw, "[REDACTED]");
            if let Some((_, token)) = raw.split_once(' ')
                && !token.is_empty()
            {
                out = out.replace(token, "[REDACTED]");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{VerifyOutcome, outcome_from_models_result};
    use crate::{CredentialStore, find_provider};
    use runvil_types::{Error, ErrorCode, ErrorFact};
    use serde_json::json;

    #[test]
    fn outcome_uses_numeric_provider_rejection_status_regardless_of_message() {
        for status in [401_u16, 403_u16] {
            let mut err = Error::new(ErrorCode::Unavailable, "rewritten wording", "rewritten");
            err.facts
                .insert(ErrorFact::Reason, json!("provider_rejected_key"));
            err.facts.insert(ErrorFact::HttpStatus, json!(status));
            assert_eq!(
                outcome_from_models_result("Example", Err(err)),
                VerifyOutcome::InvalidCredentials {
                    http_status: status,
                    message: format!("Example rejected the API key (HTTP {status})"),
                }
            );
        }

        let rate_limited = Error::new(ErrorCode::RateLimited, "busy", "busy");
        assert!(matches!(
            outcome_from_models_result("Example", Err(rate_limited)),
            VerifyOutcome::ValidRateLimited { .. }
        ));

        let plain_unavailable = Error::new(
            ErrorCode::Unavailable,
            "did not accept the credentials (status 403)",
            "did not accept the credentials (status 403)",
        );
        assert!(matches!(
            outcome_from_models_result("Example", Err(plain_unavailable)),
            VerifyOutcome::Unreachable { .. }
        ));
    }

    #[test]
    fn keyless_discovery_requires_an_explicit_loopback_url() {
        let store = CredentialStore::in_memory();
        let entry = find_provider("unsloth").unwrap();
        let provider = store.provider(&entry.id).unwrap();

        assert!(
            store
                .resolver()
                .with_environment(|_| None)
                .model_endpoint(&provider)
                .unwrap()
                .is_none()
        );

        // Saving the exact catalog default loopback URL enables keyless discovery.
        provider.set_base_url(Some(&entry.base_url)).unwrap();
        let ep = store
            .resolver()
            .with_environment(|_| None)
            .model_endpoint(&provider)
            .unwrap()
            .unwrap();
        assert!(ep.base_url().is_loopback());
        assert!(ep.key().is_none());

        provider
            .set_base_url(Some("http://[::1]:12345/v1"))
            .unwrap();
        let ep = store
            .resolver()
            .with_environment(|_| None)
            .model_endpoint(&provider)
            .unwrap()
            .unwrap();
        assert!(ep.base_url().is_loopback());
        assert!(ep.key().is_none());

        provider
            .set_base_url(Some("https://localhost.example.test/v1"))
            .unwrap();
        assert!(
            store
                .resolver()
                .with_environment(|_| None)
                .model_endpoint(&provider)
                .unwrap()
                .is_none()
        );
    }

    async fn serve_ping_seq(
        replies: Vec<(
            &'static str,
            &'static str,
            &'static str,
            Option<&'static str>,
        )>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_clone = std::sync::Arc::clone(&seen);
        let task = tokio::spawn(async move {
            for (status, ctype, body, sid) in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                seen_clone
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let sid_hdr = sid
                    .map(|s| format!("Mcp-Session-Id: {s}\r\n"))
                    .unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n{sid_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (url, seen, task)
    }

    fn ping_target(url: String) -> super::ResolvedMcpHttp {
        super::ResolvedMcpHttp {
            url,
            headers: std::collections::BTreeMap::from([(
                String::from("Authorization"),
                runvil_types::SecretString::new("Bearer tok-secret").unwrap(),
            )]),
            warnings: Vec::new(),
        }
    }

    #[tokio::test]
    async fn ping_mcp_http_handles_modern_discover_and_errors() {
        let (url, seen, task) = serve_ping_seq(vec![(
            "200 OK",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete"}}"#,
            None,
        )])
        .await;
        let out = super::ping_mcp_http(ping_target(url)).await;
        assert!(out.is_valid());
        assert!(
            matches!(out, VerifyOutcome::Valid { ref message } if message.contains("Tools not checked"))
        );
        let first_req = seen.lock().unwrap()[0].clone();
        assert!(
            first_req.contains("mcp-method: server/discover")
                || first_req.contains("Mcp-Method: server/discover")
        );
        assert!(first_req.contains("2026-07-28"));
        task.await.unwrap();

        let (url, seen, task) = serve_ping_seq(vec![(
            "400 Bad Request",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32020,"message":"Header mismatch"}}"#,
            None,
        )])
        .await;
        let out = super::ping_mcp_http(ping_target(url)).await;
        assert!(
            matches!(out, VerifyOutcome::Unreachable { ref message } if message.contains("-32020"))
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        task.await.unwrap();

        let (url, seen, task) = serve_ping_seq(vec![(
            "400 Bad Request",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32022,"message":"Unsupported version","data":{"supported":["2026-09-01"]}}}"#,
            None,
        )])
        .await;
        let out = super::ping_mcp_http(ping_target(url)).await;
        assert!(matches!(
            out,
            VerifyOutcome::Unreachable { ref message }
                if message.contains("-32022") && message.contains("2026-09-01")
        ));
        assert_eq!(seen.lock().unwrap().len(), 1);
        task.await.unwrap();

        let (url, _seen, task) = serve_ping_seq(vec![(
            "200 OK",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Invalid params tok-secret"}}"#,
            None,
        )])
        .await;
        let out = super::ping_mcp_http(ping_target(url)).await;
        assert!(matches!(
            out,
            VerifyOutcome::Unreachable { ref message }
                if message.contains("-32602")
                    && message.contains("Invalid params")
                    && !message.contains("tok-secret")
        ));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn ping_mcp_http_falls_back_to_legacy_and_scrubs_secrets() {
        let (url, seen, task) = serve_ping_seq(vec![
            ("400 Bad Request", "text/plain", "legacy only", None),
            (
                "200 OK",
                "application/json",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
                Some("sess-42"),
            ),
            ("200 OK", "text/plain", "", None),
        ])
        .await;
        let out = super::ping_mcp_http(ping_target(url)).await;
        assert!(
            matches!(out, VerifyOutcome::Valid { ref message } if message.contains("initialize"))
        );
        let reqs = seen.lock().unwrap().clone();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[1].contains("\"method\":\"initialize\""));
        assert!(reqs[2].starts_with("DELETE /mcp HTTP/1.1"));
        assert!(
            reqs[2]
                .to_ascii_lowercase()
                .contains("mcp-session-id: sess-42")
        );
        task.await.unwrap();

        let (url, _seen, task) = serve_ping_seq(vec![(
            "401 Unauthorized",
            "text/plain",
            "Bearer tok-secret rejected",
            None,
        )])
        .await;
        let out = super::ping_mcp_http(ping_target(url)).await;
        assert!(matches!(
            out,
            VerifyOutcome::InvalidCredentials {
                http_status: 401,
                ..
            }
        ));
        assert!(!format!("{out:?}").contains("tok-secret"));
        task.await.unwrap();
    }
}
