//! Agent model selection, direct broker snapshots and Brave Search.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fmt;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use harness_client::{DEFAULT_BRAVE_BASE_URL, RateLimit, WebSearchResource};
use runvil::harness::RunModels;
use runvil_client::{Broker, BrokerConfig, BrokerPool, Endpoint};
use runvil_journal::JournalError;
use runvil_types::{
    Error, ErrorCode, ErrorFact, InferenceBroker, ModelId, ModelRole, OfflineBroker, SecretString,
    with_fact,
};
use url::Url;

use super::live::CredentialPolicy;
use super::plugin_sets::{HostScopeId, PluginSets};
use crate::progress::RunCancel;
use crate::redact::Redactor;

/// Process-wide shared runtime state hoisted across concurrent
/// [`crate::execute_shared`] prompt runs:
/// - After [`Self::start`], standalone requests share a default Host and each
///   open workspace retains its own Host. Unstarted callers can opt into
///   shared attachments with [`Self::open_host_scope`].
/// - One direct broker for the current defaults. Overrides and replay share
///   its HTTP connections and credential-scoped pacing through [`BrokerPool`].
/// - A started application shares Plugin instances and credentials across Hosts.
///   Workspaces restrict access when they attach. Each run gets its own catalog.
/// - In-process active SQLite journal path guard preventing intra-process
///   lock races when two concurrent runs target the same journal file.
#[derive(Clone, Default)]
pub struct SharedRuntime {
    pub(super) plugins: Arc<PluginSets>,
    pub(super) application: Option<Arc<super::workspace::Application>>,
    pub(super) scope: Option<Arc<HostScopeId>>,
    pub(super) credentials: Option<CredentialPolicy>,
    pub(super) pool: BrokerPool,
    pub(super) default_broker: Arc<tokio::sync::Mutex<Option<Arc<Broker>>>>,
    active_journals: Arc<Mutex<HashSet<PathBuf>>>,
}

impl fmt::Debug for SharedRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_journals = self
            .active_journals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("SharedRuntime")
            .field("pool", &self.pool)
            .field("active_journals", &active_journals)
            .field("scoped", &self.scope.is_some())
            .finish_non_exhaustive()
    }
}

impl SharedRuntime {
    /// Creates an empty [`SharedRuntime`] pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn acquire_journal_path(
        &self,
        path: &Path,
    ) -> Result<JournalPathGuard, JournalError> {
        if path.as_os_str() == ":memory:" {
            return Ok(JournalPathGuard {
                set: Arc::clone(&self.active_journals),
                key: None,
            });
        }
        let key = normalize_journal_key(path);
        let mut guard = self
            .active_journals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.insert(key.clone()) {
            return Err(JournalError::InUse);
        }
        Ok(JournalPathGuard {
            set: Arc::clone(&self.active_journals),
            key: Some(key),
        })
    }
}

pub(super) struct JournalPathGuard {
    set: Arc<Mutex<HashSet<PathBuf>>>,
    key: Option<PathBuf>,
}

impl Drop for JournalPathGuard {
    fn drop(&mut self) {
        if let Some(ref key) = self.key {
            let mut guard = self.set.lock().unwrap_or_else(PoisonError::into_inner);
            guard.remove(key);
        }
    }
}

fn normalize_journal_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

const MODEL_RECEIVE_TIMEOUT: Duration = Duration::from_secs(300);
const MODEL_MAX_RESPONSE_BYTES: NonZeroU64 = {
    let Some(bytes) = NonZeroU64::new(16 * 1024 * 1024) else {
        panic!("16 MiB response cap is non-zero");
    };
    bytes
};

/// Model routing, role bindings, and web-search configuration supplied by the caller.
#[derive(Clone, Default, PartialEq)]
pub struct ModelOptions {
    /// Run with [`OfflineBroker`] (zero model calls).
    pub offline: bool,
    /// Explicit `--model` override (`<endpoint>/<model>`).
    pub model: Option<String>,
    /// Explicit `--role` CLI overrides (`role_name -> <endpoint>/<model>`).
    pub role_models: BTreeMap<String, String>,
    /// Stored role bindings from the credential store (`role_name -> <provider>/<model>`).
    pub stored_role_models: BTreeMap<String, String>,
    /// Explicit `--brave-key` override for direct Brave Search.
    pub brave_key: Option<String>,
    /// Effective Brave API root for this run, including an environment override.
    pub stored_brave_url: Option<String>,
    /// Explicit `--search-rps` positive finite rate limit override.
    pub search_rps: Option<f64>,
    /// Resolved direct routes, selected by the first segment of a model slug.
    pub endpoints: Vec<Endpoint>,
    /// Routes that must fail locally instead of falling back to another server.
    pub invalid_endpoint_urls: Vec<String>,
    /// Hub root and optional bearer token from the startup credential snapshot.
    pub hub: Option<(String, Option<SecretString>)>,
}

impl fmt::Debug for ModelOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelOptions")
            .field("offline", &self.offline)
            .field("explicit_model", &self.model.is_some())
            .field("roles", &self.role_models.len())
            .field("stored_roles", &self.stored_role_models.len())
            .field("endpoints", &self.endpoints.len())
            .field("search_rps", &self.search_rps)
            .finish_non_exhaustive()
    }
}

impl ModelOptions {
    // Standalone callers use the environment at the first live lookup.
    pub(super) fn capture_brave_env(&mut self, read: impl Fn(&str) -> Option<String>) {
        self.brave_key = self.brave_key.take().or_else(|| read("BRAVE_API_KEY"));
        self.stored_brave_url =
            read("BRAVE_SEARCH_BASE_URL").or_else(|| self.stored_brave_url.take());
    }
}

pub(super) struct BrokerResolution {
    pub(super) broker: Arc<dyn InferenceBroker>,
    pub(super) model_origin: Option<String>,
    pub(super) web_search: Option<WebSearchResource>,
}

pub(super) fn resolve_broker(
    options: &ModelOptions,
    raw_model: Option<&str>,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    runtime: &SharedRuntime,
    default: Option<tokio::sync::MutexGuard<'_, Option<Arc<Broker>>>>,
    cancel: Option<&RunCancel>,
) -> Result<BrokerResolution, Error> {
    if options.offline {
        parse_role_entries(&options.role_models)?;
        return Ok(BrokerResolution {
            broker: Arc::new(OfflineBroker),
            model_origin: None,
            web_search: None,
        });
    }

    let current = default.as_deref().and_then(Option::as_ref);
    let broker = prepare_broker(options, raw_model, redactor, runtime, current)?;
    // API paths can contain secrets. Trace only the validated HTTP(S) origin.
    let model_origin = broker
        .routes()
        .next()
        .and_then(|(_, _, endpoint)| Url::parse(endpoint.base_url().url()).ok())
        .map(|url| url.origin().ascii_serialization());
    let web_search = direct_search(options, search_rps, redactor)?;
    // Publish only after every part of this run's configuration succeeded.
    if let Some(mut slot) = default {
        let next = Arc::clone(&broker);
        if let Some(cancel) = cancel {
            // Drop the old broker after releasing the cancellation lock.
            cancel.while_active(|| slot.replace(next))?;
        } else {
            *slot = Some(next);
        }
    }
    Ok(BrokerResolution {
        broker,
        model_origin,
        web_search,
    })
}

pub(super) fn prepare_broker(
    options: &ModelOptions,
    raw_model: Option<&str>,
    redactor: &mut Redactor,
    runtime: &SharedRuntime,
    current: Option<&Arc<Broker>>,
) -> Result<Arc<Broker>, Error> {
    let config = direct_config(options, raw_model, &options.role_models, Resolution::Live)?;
    let broker = runtime.pool.prepare(config, current)?;
    for (_, _, endpoint) in broker.routes() {
        if let Some(key) = endpoint.key() {
            redactor.add_secret(key.expose_secret());
        }
    }
    Ok(broker)
}

/// Match the Harness's default: explicit role, selected model, then first entry.
pub(super) fn local_models(
    defaults: &ModelOptions,
    raw_model: Option<&str>,
    roles: &BTreeMap<String, String>,
) -> Result<RunModels, Error> {
    let config = direct_config(defaults, raw_model, roles, Resolution::Local)?;
    let (selection, catalog) = config.local_models()?;
    let mut resolved = BTreeMap::new();
    for (role, id) in selection.role_models {
        if let Some(info) = catalog.get(&id) {
            resolved.insert(role, info.clone());
        }
    }
    if let Some(default) = selection
        .selected_model
        .as_ref()
        .and_then(|id| catalog.get(id))
        .or_else(|| catalog.models().first())
    {
        resolved
            .entry(ModelRole::Default)
            .or_insert_with(|| default.clone());
    }
    Ok((resolved, catalog))
}

pub(super) fn parse_role_entries(
    raw_roles: &BTreeMap<String, String>,
) -> Result<Vec<(ModelRole, String)>, Error> {
    let mut out = Vec::with_capacity(raw_roles.len());
    for (role_str, target) in raw_roles {
        let trimmed_target = target.trim();
        if trimmed_target.is_empty() {
            continue;
        }
        let Some(role) = ModelRole::ALL
            .into_iter()
            .find(|r| r.as_str().eq_ignore_ascii_case(role_str.trim()))
        else {
            let err = Error::setup(
                "provider_config",
                format!(
                    "unknown model role `{role_str}` (expected default, strong, small, fast, or creative)"
                ),
            )
            .with_prose(ErrorCode::InvalidValue.prose());
            return Err(with_fact(err, ErrorFact::Reason, "provider_config"));
        };
        out.push((role, trimmed_target.to_owned()));
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum Resolution {
    Local,
    Live,
}

fn direct_config(
    options: &ModelOptions,
    raw_model: Option<&str>,
    role_models: &BTreeMap<String, String>,
    resolution: Resolution,
) -> Result<BrokerConfig, Error> {
    let cli_roles = parse_role_entries(role_models)?;
    let stored_roles = parse_role_entries(&options.stored_role_models)?;
    let stored = stored_roles.iter().filter(|(role, _)| {
        (*role != ModelRole::Default || raw_model.is_none())
            && !cli_roles.iter().any(|(r, _)| r == role)
    });
    let mut config = match resolution {
        Resolution::Local => {
            // Keep custom names, dialects and deployment roots. Core can
            // describe built-ins without reading environment keys or a vault.
            let endpoints = options.endpoints.iter().map(|ep| {
                Endpoint::new(
                    ep.id(),
                    Arc::clone(ep.provider()),
                    ep.base_url().clone(),
                    None,
                )
            });
            BrokerConfig::new(endpoints.collect::<Result<_, _>>()?)
        }
        Resolution::Live => {
            let selectors = raw_model.into_iter().chain(
                cli_roles
                    .iter()
                    .chain(stored.clone())
                    .map(|(_, slug)| slug.as_str()),
            );
            fresh_config(options, selectors)?
        }
    };
    if let Some(slug) = raw_model {
        check_endpoint_url(options, slug)?;
        config = config.with_model(slug);
    }
    let mut has_selection = raw_model.is_some() || !cli_roles.is_empty();
    let mut fallback = None;
    for (role, slug) in stored {
        // Skip an unavailable optional role only if another route works.
        // A conflicting endpoint or deployment must always fail the run.
        let check = match resolution {
            Resolution::Live => inspect_route(options, &config, slug).map(|_| ()),
            Resolution::Local => check_endpoint_url(options, slug).and_then(|()| {
                config
                    .clone()
                    .with_role(*role, slug)
                    .local_models()
                    .map(|_| ())
            }),
        };
        if let Err(err) = check {
            if *role == ModelRole::Default
                || err
                    .facts
                    .get(&ErrorFact::Reason)
                    .is_some_and(|r| r == "ambiguous_route")
            {
                return Err(err);
            }
            fallback.get_or_insert(err);
            continue;
        }
        config = config.with_role(*role, slug);
        has_selection = true;
    }
    for (role, slug) in cli_roles {
        check_endpoint_url(options, &slug)?;
        config = config.with_role(role, slug);
    }
    if !has_selection {
        return Err(fallback.unwrap_or_else(|| Error::setup(
            "provider_config",
            "Select a live model with `--model <endpoint>/<model>`, RUNVIL_MODEL or a role binding, or pass `--offline` for a model-free run.",
        )));
    }
    Ok(config)
}

pub(super) fn direct_parts(slug: &str) -> Option<(&str, &str)> {
    BrokerConfig::selector_parts(slug)
}

fn canonical_server(id: &str) -> &str {
    runvil_keys::catalog()
        .iter()
        .find(|entry| {
            entry
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(id))
        })
        .map_or(id, |entry| entry.id.as_str())
}

fn limited_config(endpoints: Vec<Endpoint>) -> BrokerConfig {
    BrokerConfig::new(endpoints)
        .with_request_limits(MODEL_RECEIVE_TIMEOUT, MODEL_MAX_RESPONSE_BYTES)
}

fn fresh_config<'a>(
    options: &ModelOptions,
    selectors: impl IntoIterator<Item = &'a str>,
) -> Result<BrokerConfig, Error> {
    let servers = selectors
        .into_iter()
        .filter_map(|slug| direct_parts(slug).map(|(id, _)| id));
    Ok(limited_config(snapshot_endpoints(options, servers)?))
}

pub(super) fn snapshot_endpoints<'a>(
    options: &ModelOptions,
    servers: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Endpoint>, Error> {
    let mut endpoints = options.endpoints.clone();
    // Standalone callers may supply just a built-in slug and an environment
    // key. A resolved endpoint, even one missing a key, takes precedence.
    for id in servers {
        if !endpoints
            .iter()
            .any(|ep| canonical_server(ep.id()).eq_ignore_ascii_case(id))
            && !invalid_url(options, id)
            && let Some(spec) = harness_client::provider_by_name(id)
        {
            let key = non_empty_env(&spec.key_env)
                .map(SecretString::new)
                .transpose()?;
            endpoints.push(Endpoint::from_provider(spec, key)?);
        }
    }
    Ok(endpoints)
}

fn inspect_route(
    options: &ModelOptions,
    config: &BrokerConfig,
    slug: &str,
) -> Result<(Endpoint, ModelId), Error> {
    check_endpoint_url(options, slug)?;
    config.resolve_model(slug)
}

fn invalid_url(options: &ModelOptions, id: &str) -> bool {
    options
        .invalid_endpoint_urls
        .iter()
        .any(|bad| canonical_server(bad).eq_ignore_ascii_case(id))
}

fn check_endpoint_url(options: &ModelOptions, slug: &str) -> Result<(), Error> {
    if let Some((id, _)) = direct_parts(slug)
        && invalid_url(options, id)
    {
        return Err(Error::setup(
            "provider_config",
            format!("invalid base URL for endpoint `{id}`"),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn resolve_endpoint(
    options: &ModelOptions,
    slug: &str,
) -> Result<(Endpoint, ModelId), Error> {
    inspect_route(options, &fresh_config(options, [slug])?, slug)
}

pub(super) fn resolve_search_rps(cli_rps: Option<f64>) -> Result<Option<f64>, Error> {
    resolve_search_rps_with(cli_rps, non_empty_env)
}

pub(super) fn resolve_search_rps_with(
    cli_rps: Option<f64>,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<f64>, Error> {
    if let Some(rps) = cli_rps {
        RateLimit::per_second(rps).map_err(|mut err| {
            err.message =
                format!("invalid --search-rps value: {rps:?} (must be a positive finite number)");
            with_fact(err, ErrorFact::Reason, "cli_search_rps")
        })?;
        return Ok(Some(rps));
    }
    let Some(raw) = read_env("RUNVIL_SEARCH_RPS") else {
        return Ok(None);
    };
    let Ok(rps) = raw.parse::<f64>() else {
        return Err(env_rps_error(format!(
            "invalid RUNVIL_SEARCH_RPS value: {raw:?} (must be a positive finite number)"
        )));
    };
    if !rps.is_finite() {
        return Err(env_rps_error(format!(
            "invalid RUNVIL_SEARCH_RPS value: {raw:?} (must be a positive finite number)"
        )));
    }
    if rps <= 0.0 {
        return Err(env_rps_error(format!(
            "RUNVIL_SEARCH_RPS must be greater than 0, got {raw:?}"
        )));
    }
    RateLimit::per_second(rps).map_err(|mut err| {
        err.message = format!("RUNVIL_SEARCH_RPS value out of range: {raw:?}");
        with_fact(err, ErrorFact::Reason, "env_search_rps")
    })?;
    Ok(Some(rps))
}

fn env_rps_error(message: String) -> Error {
    Error::setup("env_search_rps", message).with_prose(ErrorCode::InvalidValue.prose())
}

pub(super) fn brave_base_url_error(mut err: Error) -> Error {
    err.message = format!("invalid BRAVE_SEARCH_BASE_URL: {}", err.message);
    let err = with_fact(err, ErrorFact::Name, DEFAULT_BRAVE_BASE_URL);
    with_fact(err, ErrorFact::Reason, "brave_base_url")
}

pub(super) fn direct_search(
    options: &ModelOptions,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
) -> Result<Option<WebSearchResource>, Error> {
    let Some(raw_key) = options.brave_key.as_deref() else {
        return Ok(None);
    };
    let secret = SecretString::new(raw_key)
        .map_err(|err| with_fact(err, ErrorFact::Reason, "brave_auth"))?;
    redactor.add_secret(secret.expose_secret());
    let mut resource = WebSearchResource::brave(secret);
    if let Some(base_url) = options.stored_brave_url.as_deref() {
        resource = resource
            .with_base_url(base_url)
            .map_err(brave_base_url_error)?;
    }
    apply_max_rps(resource, search_rps).map(Some)
}

fn apply_max_rps(
    resource: WebSearchResource,
    search_rps: Option<f64>,
) -> Result<WebSearchResource, Error> {
    let Some(rps) = search_rps else {
        return Ok(resource);
    };
    resource
        .with_max_rps(rps)
        .map_err(|err| with_fact(err, ErrorFact::Reason, "cli_search_rps"))
}

pub(super) fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use runvil_types::InferenceRequest;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    async fn request_error(
        broker: &dyn InferenceBroker,
        listener: &TcpListener,
        delay: u64,
        response: &[u8],
    ) -> Error {
        let model = broker.model_selection().selected_model.unwrap();
        let mut reply = broker.infer(InferenceRequest::prompt(model, "hi"), None);
        let serve = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("POST /v1/chat/completions "));
            let mut length = None;
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            stream
                .read_exact(&mut vec![0; length.unwrap()])
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(delay)).await;
            stream.write_all(response).await.unwrap();
            stream
        };
        tokio::select! {
            result = &mut reply => result.unwrap_err(),
            _stream = serve => reply.await.unwrap_err(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_and_deferred_keep_agent_limits_and_recovery_facts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let resolved = runvil_keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|key| match key {
                "OPENAI_BASE_URL" => Some(format!("http://{}/v1", listener.local_addr().unwrap())),
                "OPENAI_API_KEY" => Some("secret-echo".into()),
                _ => None,
            })
            .resolve()
            .unwrap();
        let options = ModelOptions {
            endpoints: resolved.endpoints,
            role_models: BTreeMap::from([("fast".into(), "openai/fast".into())]),
            ..Default::default()
        };
        let runtime = SharedRuntime::new();
        let mut redactor = Redactor::default();
        let fresh = resolve_broker(
            &options,
            Some("OPENAI/team/model"),
            None,
            &mut redactor,
            &runtime,
            None,
            None,
        )
        .unwrap();
        assert_eq!(redactor.redact_str("secret-echo"), "[REDACTED]");
        let deferred: Arc<dyn InferenceBroker> = prepare_broker(
            &options,
            Some("openai/team/model"),
            &mut redactor,
            &runtime,
            None,
        )
        .unwrap();
        assert_eq!(deferred.local_catalog().models().len(), 2);
        for (broker, slug) in [
            (fresh.broker, "OPENAI/team/model"),
            (deferred, "openai/team/model"),
        ] {
            let rejected = b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 11\r\n\r\nsecret-echo";
            let error = request_error(&*broker, &listener, 0, rejected).await;
            assert_eq!(
                error
                    .facts
                    .get(&ErrorFact::Reason)
                    .and_then(serde_json::Value::as_str),
                Some("provider_rejected_key"),
                "{error:?}"
            );
            assert_eq!(error.facts[&ErrorFact::Name], "OPENAI_API_KEY");
            assert_eq!(error.facts[&ErrorFact::Path], slug);
            assert!(!format!("{error:?}").contains("secret-echo"));

            let oversized = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 16777217\r\n\r\n";
            let error = request_error(&*broker, &listener, 0, oversized).await;
            assert_eq!(error.code, ErrorCode::MalformedResponse, "{error:?}");
            assert!(error.message.contains("16777216-byte limit"));

            let error = request_error(&*broker, &listener, 301, rejected).await;
            assert_eq!(error.code, ErrorCode::Timeout);
        }
    }

    #[tokio::test]
    async fn optional_routes_can_fail_but_search_must_succeed_before_publication() {
        let runtime = SharedRuntime::new();
        let mut options = ModelOptions {
            endpoints: runvil_keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|_| None)
                .resolve()
                .unwrap()
                .endpoints,
            invalid_endpoint_urls: vec!["gemini".into()],
            stored_role_models: BTreeMap::from([
                ("default".into(), "unsloth/model".into()),
                ("strong".into(), "openai/needs-key".into()),
                ("fast".into(), "google/bad-url".into()),
            ]),
            brave_key: Some(String::new()),
            ..Default::default()
        };
        let mut redactor = Redactor::default();
        let error = resolve_broker(
            &options,
            None,
            None,
            &mut redactor,
            &runtime,
            Some(runtime.default_broker.lock().await),
            None,
        )
        .err()
        .unwrap();
        assert_eq!(error.facts[&ErrorFact::Reason], "brave_auth");
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
        options.brave_key = None;
        let resolved = resolve_broker(
            &options,
            None,
            None,
            &mut redactor,
            &runtime,
            Some(runtime.default_broker.lock().await),
            None,
        )
        .unwrap();
        let roles = resolved.broker.model_selection().role_models;
        assert_eq!(roles.len(), 1);
        assert_eq!(roles[&ModelRole::Default].server(), "unsloth");
        assert!(runtime.default_broker.try_lock().unwrap().is_some());
    }

    #[test]
    fn current_runpod_deployments_must_be_valid_and_unambiguous() {
        let mut options = ModelOptions {
            endpoints: runvil_keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|name| (name == "RUNPOD_API_KEY").then(|| "key".to_owned()))
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let runtime = SharedRuntime::new();
        let live = |options: &ModelOptions, slug: &str| {
            prepare_broker(
                options,
                Some(slug),
                &mut Redactor::default(),
                &runtime,
                None,
            )
        };
        let local = |options: &ModelOptions, slug: &str| {
            local_models(options, Some(slug), &options.role_models)
        };
        for slug in ["runpod//team/model", "runpod/../model", "runpod/model"] {
            assert!(local(&options, slug).is_err());
            assert!(live(&options, slug).is_err());
        }
        let slug = "runpod/a/team/model";
        let (roles, _) = local(&options, slug).unwrap();
        let id = roles[&ModelRole::Default].id();
        assert_eq!(id.name(), "team/model");
        assert_eq!(
            live(&options, slug)
                .unwrap()
                .model_selection()
                .selected_model
                .as_ref(),
            Some(id)
        );

        options
            .stored_role_models
            .insert("fast".into(), "runpod/b/team/model".into());
        assert!(local(&options, slug).is_err());
        assert!(live(&options, slug).is_err());
    }
}
