//! Live HTTP credential verification and parallel `/models` discovery built
//! on [`runvil_client::Client::fetch_models`].

use std::num::NonZeroU64;
use std::time::Duration;

use reqwest::Client;
use runvil_client::{BaseUrl, Client as ProviderClient, Endpoint};
use runvil_keys::{
    ModelSourceState, ProbeKind, ProviderEntry, ProviderKind, validate_http_base, validate_secret,
};
use runvil_types::{Error, ErrorCode, ModelDescriptor, SecretString};
use serde::Serialize;

use crate::CredentialStore;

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
}
