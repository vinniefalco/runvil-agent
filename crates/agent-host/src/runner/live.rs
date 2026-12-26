//! Per-run live services. Only the Driver decides if a request is live.

mod continuation;

use std::path::PathBuf;
use std::sync::Arc;

use harness_client::{TokioTimer, WebSearchResource};
use runvil::RunSetup;
use runvil::harness::{HostResources, LiveServices, RunModels, RunRecorder};
use runvil::vfs::{AcquireContext, ExecId, RealBackend, Vfs, VfsAccess, VfsError, VfsRef};
use runvil_journal::Session;
use runvil_keys::KeyStore;
use runvil_types::{BoxFuture, Error, ErrorCode, ErrorFact, InferenceBroker, ToolId, with_fact};
use tokio::sync::OnceCell;

use self::continuation::Continuation;
use super::broker::{self, BrokerResolution};
use super::metadata::conflict;
use super::{ExecEnv, ModelOptions, Redactor, RunCancel, SharedRuntime};

#[derive(Clone)]
pub(super) struct CredentialPolicy {
    pub(super) no_keyring: bool,
    pub(super) vault: Option<PathBuf>,
}

impl SharedRuntime {
    /// Select the credential store before [`Self::start`]. A started application
    /// retains its snapshot for its entire lifetime, including cloned handles.
    #[must_use]
    pub fn with_run_credentials(mut self, no_keyring: bool, vault: Option<PathBuf>) -> Self {
        self.credentials = Some(CredentialPolicy { no_keyring, vault });
        self
    }

    async fn fresh(
        &self,
        options: &mut ModelOptions,
        raw_model: Option<&str>,
        search_rps: Option<f64>,
        redactor: &mut Redactor,
        cancel: Option<&RunCancel>,
        read: impl AsyncFnOnce(ModelOptions, Redactor) -> Result<ModelOptions, Error>,
    ) -> Result<BrokerResolution, Error> {
        // The read belongs inside the publication gate. Otherwise a slow
        // read can overwrite a newer key even if the swap itself is atomic.
        let shared = !options.offline
            && options.model.is_none()
            && options.role_models.is_empty()
            && !self
                .credentials
                .as_ref()
                .is_some_and(|policy| policy.no_keyring);
        let resolve = async {
            let default = if shared {
                Some(self.default_broker.lock().await)
            } else {
                None
            };
            *options = read(std::mem::take(options), redactor.clone()).await?;
            broker::resolve_broker(
                options, raw_model, search_rps, redactor, self, default, cancel,
            )
        };
        let Some(cancel) = cancel else {
            return resolve.await;
        };
        // Stop waiting for the gate or the store. A blocking lookup may
        // finish on its worker, but only this future can publish the result.
        tokio::select! {
            biased;
            () = cancel.canceled() => Err(Error::canceled()),
            result = resolve => result,
        }
    }

    pub(super) async fn resolve_options(
        &self,
        mut options: ModelOptions,
        mut redactor: Redactor,
    ) -> Result<ModelOptions, Error> {
        if options.offline {
            return Ok(options);
        }
        if let Some(app) = self.application.as_deref().filter(|app| app.live) {
            let mut snapshot = app.model.clone();
            snapshot.role_models = options.role_models;
            snapshot.model = options.model;
            if snapshot.model.is_some() || app.model.model.is_some() {
                snapshot.stored_role_models.remove("default");
            }
            snapshot.add_secrets(&mut redactor);
            return Ok(snapshot);
        }
        let Some(policy) = self.credentials.clone() else {
            options.capture_brave_env(broker::non_empty_env);
            return Ok(options);
        };
        tokio::task::spawn_blocking(move || {
            let store = if policy.no_keyring {
                KeyStore::in_memory()
            } else if let Some(dir) = policy.vault {
                KeyStore::open_vault_only(dir)
            } else {
                KeyStore::open_default()
            };
            options
                .resolve_credentials(&store, policy.no_keyring)
                .map_err(|err| {
                    if err
                        .facts
                        .get(&ErrorFact::Reason)
                        .and_then(serde_json::Value::as_str)
                        == Some("brave_base_url")
                        || err
                            .facts
                            .get(&ErrorFact::Reason)
                            .and_then(serde_json::Value::as_str)
                            == Some("brave_auth")
                    {
                        err
                    } else {
                        with_fact(err, ErrorFact::Reason, "credential_store")
                    }
                })?;
            options.add_secrets(&mut redactor);
            Ok(options)
        })
        .await
        .map_err(|_| Error::specific(ErrorCode::Internal, "credential lookup task failed"))?
    }
}

pub(super) enum Routing {
    Fresh { resolved: Box<BrokerResolution> },
    Deferred { services: Arc<Services> },
}

impl Routing {
    pub(super) async fn new(env: &mut ExecEnv) -> Result<Self, Error> {
        let runtime = &env.hooks.runtime;
        let search_rps = runtime.search_rate(env.request.model.search_rps)?;
        if let Some(pinned) = &env.jstate.pinned {
            let continuation = Continuation::for_run(env, &pinned.roster).await?;
            let services = Arc::new(Services::new(
                runtime.clone(),
                env.request.model.clone(),
                env.assets.raw_model.clone(),
                env.redactor.clone(),
                search_rps,
                continuation,
            ));
            return Ok(Self::Deferred { services });
        }
        let resolved = runtime
            .fresh(
                &mut env.request.model,
                env.assets.raw_model.as_deref(),
                search_rps,
                &mut env.redactor,
                env.hooks.cancel.as_ref(),
                async |options, redactor| runtime.resolve_options(options, redactor).await,
            )
            .await?;
        Ok(Self::Fresh {
            resolved: Box::new(resolved),
        })
    }

    pub(super) fn trace_origin(&self) -> Option<String> {
        match self {
            Self::Fresh { resolved } => resolved.model_origin.clone(),
            // The Driver has not requested a live broker at trace startup.
            Self::Deferred { .. } => None,
        }
    }

    pub(super) fn resources(&self) -> Result<HostResources, Error> {
        let mut resources = HostResources::new();
        match self {
            Self::Fresh { resolved } => {
                let current = resolved.web_search.clone();
                harness_client::provide_web_search(&mut resources, move || current.clone())
            }
            Self::Deferred { services } => {
                let live = Arc::clone(services);
                harness_client::provide_web_search(&mut resources, move || {
                    live.search.get()?.as_ref().ok().cloned()
                })
            }
        }
        .map_err(|err| with_fact(err, ErrorFact::Reason, "plugin_resources"))?;
        Ok(resources)
    }

    pub(super) fn setup(
        self,
        session: Option<&Session>,
        recorder: impl FnOnce() -> Arc<dyn RunRecorder>,
        args_json: String,
    ) -> Result<RunSetup, Error> {
        let timer = Arc::new(TokioTimer);
        match self {
            Self::Deferred { services } => {
                let session = session.ok_or_else(|| conflict("missing replay session"))?;
                session.setup_deferred(services, timer)
            }
            Self::Fresh { resolved } => Ok(match session {
                Some(session) => session.setup(resolved.broker, timer),
                None => RunSetup::new(recorder(), resolved.broker, timer).args(args_json),
            }),
        }
    }
}

pub(super) struct Services {
    runtime: SharedRuntime,
    options: ModelOptions,
    raw_model: Option<String>,
    redactor: Redactor,
    search_rps: Option<f64>,
    credentials: OnceCell<Result<ModelOptions, Error>>,
    search: OnceCell<Result<WebSearchResource, Error>>,
    continuation: Continuation,
}

impl Services {
    fn new(
        runtime: SharedRuntime,
        options: ModelOptions,
        raw_model: Option<String>,
        redactor: Redactor,
        search_rps: Option<f64>,
        continuation: Continuation,
    ) -> Self {
        Self {
            runtime,
            options,
            raw_model,
            redactor,
            search_rps,
            credentials: OnceCell::new(),
            search: OnceCell::new(),
            continuation,
        }
    }

    async fn credentials(&self) -> Result<&ModelOptions, Error> {
        self.credentials
            .get_or_init(|| async {
                let mut options = self
                    .runtime
                    .resolve_options(self.options.clone(), self.redactor.clone())
                    .await?;
                // A caller that supplied its own options can still use a
                // built-in provider's environment key. Freeze those keys at
                // the same boundary as store-backed keys, before role use.
                if self.runtime.credentials.is_none() {
                    let servers = self
                        .raw_model
                        .iter()
                        .chain(options.role_models.values())
                        .chain(options.stored_role_models.values())
                        .filter_map(|slug| broker::direct_parts(slug).map(|(id, _)| id));
                    options.endpoints = broker::snapshot_endpoints(&options, servers)?;
                    options.add_secrets(&mut self.redactor.clone());
                }
                Ok(options)
            })
            .await
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn web_search(&self) -> Result<WebSearchResource, Error> {
        if self.options.offline {
            return Err(Error::unavailable());
        }
        broker::direct_search(
            self.credentials().await?,
            self.search_rps,
            &mut self.redactor.clone(),
        )?
        .ok_or_else(Error::unavailable)
    }
}

impl LiveServices for Services {
    fn local_models(&self) -> RunModels {
        let defaults = self
            .runtime
            .application
            .as_deref()
            .filter(|app| app.live)
            .map_or(&self.options, |app| &app.model);
        broker::local_models(
            defaults,
            self.raw_model.as_deref(),
            &self.options.role_models,
        )
        .unwrap_or_default()
    }

    fn prepare_render(&self, packs: &[runvil_types::PackId]) -> Result<(), Error> {
        self.continuation.check(packs)
    }

    fn resolve_broker(&self) -> BoxFuture<'_, Result<Arc<dyn InferenceBroker>, Error>> {
        Box::pin(async move {
            if self.options.offline {
                return Err(Error::unavailable());
            }
            // The Harness shares this lookup across all live roles and rounds.
            let broker: Arc<dyn InferenceBroker> = broker::prepare_broker(
                self.credentials().await?,
                self.raw_model.as_deref(),
                &mut self.redactor.clone(),
                &self.runtime,
                None,
            )?;
            Ok(broker)
        })
    }

    fn prepare_tool<'a>(&'a self, tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.continuation.check(&[tool.pack()])?;
            if self.options.offline && tool.pack().to_string() == "mcp" {
                return Err(Error::unavailable());
            }
            if tool.to_string() == "web/search" {
                self.search
                    .get_or_init(|| self.web_search())
                    .await
                    .as_ref()
                    .map_err(Clone::clone)?;
            }
            Ok(())
        })
    }
}

/// Router acquires the mount only for a real operation, not when creating
/// the Engine's access handle or replaying a recorded file receipt.
struct Workdir {
    path: Option<PathBuf>,
    backend: Option<RealBackend>,
}

impl Vfs for Workdir {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        if let Some(backend) = &mut self.backend {
            return backend.acquire(cx);
        }
        let path = self.path.as_ref().ok_or_else(|| VfsError::Backend {
            message: "supply a workdir to continue live file operations".into(),
        })?;
        self.backend.insert(RealBackend::rooted(path)?).acquire(cx)
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        self.backend
            .as_mut()
            .map_or(Ok(()), |backend| backend.release(id))
    }
}

pub(super) fn vfs(env: &ExecEnv) -> Result<VfsRef, Error> {
    let path = &env.request.workdir;
    if let Some(parent) = &env.jstate.pinned {
        if parent.agent["version"] != 1 {
            return Err(conflict("missing or unsupported Agent metadata"));
        }
        if parent.agent["policy"]["workspace"] != super::workspace::grants(&env.request.origin) {
            return Err(conflict("workspace permissions changed"));
        }
    }
    if let super::Origin::Workspace(ws) = &env.request.origin
        && let Some(vfs) = ws.vfs(path.as_deref())?
    {
        if path.is_none()
            && env
                .jstate
                .pinned
                .as_ref()
                .is_some_and(|parent| parent.agent["policy"]["vfs"] == "workdir")
        {
            return Err(conflict("workspace replay requires the recorded workdir"));
        }
        return Ok(vfs);
    }
    if let Some(parent) = &env.jstate.pinned
        && (path.is_some() || parent.agent["policy"]["vfs"] == "workdir")
    {
        return Ok(VfsRef::builder()
            .mount(
                "/",
                Workdir {
                    path: path.clone(),
                    backend: None,
                },
            )
            .build());
    }
    super::build_vfs(path.as_deref())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use runvil_types::{ModelId, ModelRole};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::trace::{TraceRecorder, TraceRunHeader, TraceTarget};

    fn defaults(key: Option<&str>) -> ModelOptions {
        let resolved = KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|name| {
                (name == "GEMINI_API_KEY")
                    .then_some(key)
                    .flatten()
                    .map(str::to_owned)
            })
            .resolve()
            .unwrap();
        ModelOptions {
            endpoints: resolved.endpoints,
            stored_role_models: BTreeMap::from([("default".into(), "gemini/pro".into())]),
            ..Default::default()
        }
    }

    async fn refresh(
        runtime: &SharedRuntime,
        options: ModelOptions,
        read: impl Future<Output = Result<ModelOptions, Error>>,
    ) -> Result<Arc<dyn InferenceBroker>, Error> {
        let mut request = options;
        let raw = request.model.clone();
        Ok(runtime
            .fresh(
                &mut request,
                raw.as_deref(),
                None,
                &mut Redactor::default(),
                None,
                async |_, _| read.await,
            )
            .await?
            .broker)
    }

    #[tokio::test]
    async fn run_cancel_releases_a_blocked_read_and_prevents_a_late_swap() {
        let runtime = SharedRuntime::new();
        let initial = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("initial")))
        })
        .await
        .unwrap();
        let cancel = RunCancel::new();
        let mut options = ModelOptions::default();
        let mut redactor = Redactor::default();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let pending = runtime.fresh(
            &mut options,
            None,
            None,
            &mut redactor,
            Some(&cancel),
            async |_, _| {
                started.send(()).unwrap();
                std::future::pending().await
            },
        );
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("read returned early: {:?}", result.err()),
            result = waiting => result.unwrap(),
        }
        assert!(runtime.default_broker.try_lock().is_err());
        cancel.cancel();
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), pending)
            .await
            .expect("cancel interrupts the store wait")
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::Canceled);
        assert!(runtime.default_broker.try_lock().is_ok());

        // Cancellation in the same poll as a successful read cannot rely on
        // the select loop getting another chance to observe the token.
        let late = RunCancel::new();
        let error = runtime
            .fresh(
                &mut ModelOptions::default(),
                None,
                None,
                &mut Redactor::default(),
                Some(&late),
                async |_, _| {
                    late.cancel();
                    Ok(defaults(Some("discarded")))
                },
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::Canceled);
        let unchanged = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("initial")))
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&initial, &unchanged));
    }

    #[tokio::test]
    async fn default_gate_covers_the_read_and_reuses_only_the_current_snapshot() {
        let runtime = SharedRuntime::new();
        let (release, wait) = tokio::sync::oneshot::channel();
        let old = refresh(&runtime, ModelOptions::default(), async {
            let old = defaults(Some("old"));
            wait.await.unwrap();
            Ok(old)
        });
        tokio::pin!(old);
        tokio::select! {
            biased;
            _ = &mut old => panic!("read must still be waiting"),
            () = std::future::ready(()) => {}
        }
        let started = std::sync::atomic::AtomicBool::new(false);
        let newer = refresh(&runtime, ModelOptions::default(), async {
            started.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(defaults(Some("new")))
        });
        tokio::pin!(newer);
        tokio::select! {
            biased;
            _ = &mut newer => panic!("a second read overtook the first"),
            () = std::future::ready(()) => {}
        }
        assert!(!started.load(std::sync::atomic::Ordering::SeqCst));
        release.send(()).unwrap();
        let first = old.await.unwrap();
        let second = newer.await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        let again = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("new")))
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&second, &again));
        let current = runtime.default_broker.try_lock().unwrap();
        let endpoint = current.as_ref().unwrap().routes().next().unwrap().2;
        assert_eq!(endpoint.key().unwrap().expose_secret(), "new");
    }

    #[tokio::test]
    async fn failed_removed_and_cancelled_reads_never_serve_a_stale_default() {
        let runtime = SharedRuntime::new();
        let initial = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("initial")))
        })
        .await
        .unwrap();
        {
            let pending = refresh(&runtime, ModelOptions::default(), std::future::pending());
            tokio::pin!(pending);
            tokio::select! {
                biased;
                _ = &mut pending => panic!("read must still be waiting"),
                () = std::future::ready(()) => {}
            }
            assert!(runtime.default_broker.try_lock().is_err());
        }
        assert!(runtime.default_broker.try_lock().is_ok());
        assert!(
            refresh(&runtime, ModelOptions::default(), async {
                Err(Error::unavailable())
            })
            .await
            .is_err()
        );
        for _ in 0..2 {
            let error = refresh(&runtime, ModelOptions::default(), async {
                Ok(defaults(None))
            })
            .await
            .err()
            .unwrap();
            assert_eq!(error.facts[&ErrorFact::Reason], "provider_auth");
        }
        let next = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("replacement")))
        })
        .await
        .unwrap();
        assert!(!Arc::ptr_eq(&initial, &next));
    }

    #[tokio::test]
    async fn overrides_and_environment_only_jobs_leave_the_default_slot_alone() {
        let runtime = SharedRuntime::new();
        let model = ModelOptions {
            model: Some("gemini/flash".into()),
            ..Default::default()
        };
        let roles = ModelOptions {
            role_models: BTreeMap::from([("fast".into(), "gemini/flash".into())]),
            ..Default::default()
        };
        let env = runtime.clone().with_run_credentials(true, None);
        for (source, options) in [
            (&runtime, model),
            (&runtime, roles),
            (&env, ModelOptions::default()),
        ] {
            let mut resolved = defaults(Some("local"));
            resolved.role_models.clone_from(&options.role_models);
            refresh(source, options, async { Ok(resolved) })
                .await
                .unwrap();
            assert!(runtime.default_broker.try_lock().unwrap().is_none());
        }
        let initial = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("saved")))
        })
        .await
        .unwrap();
        assert!(
            refresh(&env, ModelOptions::default(), async { Ok(defaults(None)) })
                .await
                .is_err()
        );
        let again = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("saved")))
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&initial, &again));
    }

    #[tokio::test]
    async fn first_live_model_freezes_credentials_across_a_later_role_change() {
        if !super::super::routing_tests::isolated_test(
            "runner::live::tests::first_live_model_freezes_credentials_across_a_later_role_change",
            &[],
        ) {
            return;
        }
        let dir = TempDir::new().unwrap();
        let store = KeyStore::open_vault_only(dir.path().into());
        let save = |key| {
            store
                .upsert_custom_endpoint(
                    "local-test",
                    "Test",
                    "http://localhost:9988/v1",
                    runvil_client::Dialect::OpenAi,
                    Some(key),
                )
                .unwrap();
        };
        save("first-test-key");
        store
            .set_role(ModelRole::Fast, Some("local-test/two"))
            .unwrap();
        let runtime = SharedRuntime::new().with_run_credentials(false, Some(dir.path().into()));
        let options = ModelOptions {
            model: Some("local-test/one".into()),
            ..Default::default()
        };
        let services = Services::new(
            runtime.clone(),
            options.clone(),
            runtime.default_model(&options),
            Redactor::default(),
            None,
            Continuation::default(),
        );
        let first = ModelId::new("local-test", "one").unwrap();
        let second = ModelId::new("local-test", "two").unwrap();
        assert!(services.local_models().1.models().is_empty());
        assert!(!services.credentials.initialized());
        let resolved = services.resolve_broker().await.unwrap();
        assert_eq!(
            resolved.model_selection().selected_model.as_ref(),
            Some(&first)
        );
        save("second-test-key");
        store
            .set_role(ModelRole::Fast, Some("local-test/three"))
            .unwrap();
        assert_eq!(
            resolved.model_selection().role_models[&ModelRole::Fast],
            second
        );
        assert_eq!(resolved.local_catalog().models().len(), 2);
        let snapshot = services.credentials().await.unwrap();
        let key = |options: &ModelOptions| {
            options
                .endpoints
                .iter()
                .find(|ep| ep.id() == "local-test")
                .unwrap()
                .key()
                .unwrap()
                .expose_secret()
                .to_owned()
        };
        assert_eq!(key(snapshot), "first-test-key");
        let next = runtime
            .resolve_options(ModelOptions::default(), Redactor::default())
            .await
            .unwrap();
        assert_eq!(key(&next), "second-test-key");
        assert_eq!(next.stored_role_models["fast"], "local-test/three");
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn standalone_search_freezes_keys_without_requiring_a_valid_model() {
        if !super::super::routing_tests::isolated_test(
            "runner::live::tests::standalone_search_freezes_keys_without_requiring_a_valid_model",
            &[
                ("OPENAI_API_KEY", "provider-key"),
                ("BRAVE_API_KEY", "search-key"),
            ],
        ) {
            return;
        }
        let runtime = SharedRuntime::new();
        let options = ModelOptions {
            model: Some("unknown/model".into()),
            role_models: BTreeMap::from([("fast".into(), "openai/other".into())]),
            ..Default::default()
        };
        let redactor = Redactor::default();
        let services = Services::new(
            runtime.clone(),
            options.clone(),
            runtime.default_model(&options),
            redactor.clone(),
            None,
            Continuation::default(),
        );
        assert!(services.local_models().1.models().is_empty());
        assert!(!services.credentials.initialized());
        services
            .prepare_tool(&ToolId::parse("web/search").unwrap())
            .await
            .unwrap();
        let snapshot = services.credentials().await.unwrap();
        let provider = snapshot
            .endpoints
            .iter()
            .find(|ep| ep.id() == "openai")
            .unwrap();
        assert_eq!(provider.key().unwrap().expose_secret(), "provider-key");
        assert_eq!(
            redactor.redact_str("provider-key search-key"),
            "[REDACTED] [REDACTED]"
        );
        assert!(services.resolve_broker().await.is_err());
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn offline_replay_allows_local_reads_but_blocks_external_tools_and_models() {
        let services = Services::new(
            SharedRuntime::new(),
            ModelOptions {
                offline: true,
                brave_key: Some("unused".into()),
                ..Default::default()
            },
            Some("openai/current".into()),
            Redactor::default(),
            None,
            Continuation::default(),
        );
        let (roles, _) = services.local_models();
        assert_eq!(roles[&ModelRole::Default].id().name(), "current");
        services
            .prepare_tool(&ToolId::parse("std/read").unwrap())
            .await
            .unwrap();
        for name in ["mcp/call", "web/search"] {
            let err = services
                .prepare_tool(&ToolId::parse(name).unwrap())
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Unavailable);
        }
        let err = services.resolve_broker().await.err().unwrap();
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert!(!services.credentials.initialized());
    }

    #[tokio::test]
    async fn only_authorized_live_requests_open_the_vault_and_update_existing_observers() {
        if !super::super::routing_tests::isolated_test(
            "runner::live::tests::only_authorized_live_requests_open_the_vault_and_update_existing_observers",
            &[],
        ) {
            return;
        }
        let dir = TempDir::new().unwrap();
        let store = KeyStore::open_vault_only(dir.path().into());
        let secret = "late-bound-canary";
        let search_key = "saved-brave-canary";
        let search_root = "http://localhost:9987/private-search";
        store.set("brave", search_key).unwrap();
        store.set_base_url("brave", Some(search_root)).unwrap();
        store
            .upsert_custom_endpoint(
                "local-test",
                "Test",
                "http://localhost:9988/v1",
                runvil_client::Dialect::OpenAi,
                Some(secret),
            )
            .unwrap();
        let redactor = Redactor::default();
        let path = dir.path().join("trace.jsonl");
        let trace = TraceRecorder::open(
            &TraceTarget::File(path.clone()),
            redactor.clone(),
            TraceRunHeader {
                prompt: "test.md".into(),
                model_origin: None,
                offline: false,
                plugins: vec![],
            },
        )
        .unwrap();
        let services = Services::new(
            SharedRuntime::new().with_run_credentials(false, Some(dir.path().into())),
            ModelOptions::default(),
            None,
            redactor.clone(),
            Some(3.0),
            Continuation::default(),
        );
        let local = ToolId::parse("std/read").unwrap();
        let web = ToolId::parse("web/search").unwrap();
        assert!(services.local_models().1.models().is_empty());
        services.prepare_tool(&local).await.unwrap();
        assert!(!services.credentials.initialized());
        assert_eq!(redactor.redact_str(secret), secret);
        assert_eq!(redactor.redact_str(search_key), search_key);
        let (a, b) = tokio::join!(services.prepare_tool(&web), services.prepare_tool(&web));
        a.unwrap();
        b.unwrap();
        assert!(services.credentials.initialized());
        assert_eq!(redactor.redact_str(search_key), "[REDACTED]");
        let search = services.search.get().unwrap().as_ref().unwrap();
        let resource = serde_json::to_value(search).unwrap();
        assert_eq!(resource["api_key"], search_key);
        assert_eq!(resource["base_url"], search_root);
        assert_eq!(resource["max_rps"], 3.0);
        let error = services.resolve_broker().await.err().unwrap();
        assert_eq!(error.facts[&ErrorFact::Reason], "provider_config");
        assert_eq!(
            redactor.redact_json(&json!({"msg": secret}))["msg"],
            "[REDACTED]"
        );
        trace.emit_prompt_parsed("test.md", secret, 0).unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("[REDACTED]") && !text.contains(secret));
    }

    #[tokio::test]
    async fn offline_startup_uses_run_credentials_for_live_replay() {
        if !super::super::routing_tests::isolated_test(
            "runner::live::tests::offline_startup_uses_run_credentials_for_live_replay",
            &[],
        ) {
            return;
        }
        let dir = TempDir::new().unwrap();
        let store = KeyStore::open_vault_only(dir.path().into());
        let model_key = "offline-replay-model-canary";
        let search_key = "offline-replay-brave-canary";
        let search_root = "http://localhost:9986/private-search";
        store.set("brave", search_key).unwrap();
        store.set_base_url("brave", Some(search_root)).unwrap();
        store
            .upsert_custom_endpoint(
                "local-test",
                "Test",
                "http://localhost:9988/v1",
                runvil_client::Dialect::OpenAi,
                Some(model_key),
            )
            .unwrap();
        store
            .set_role(ModelRole::Fast, Some("local-test/fast"))
            .unwrap();
        let runtime = SharedRuntime::new()
            .with_run_credentials(false, Some(dir.path().into()))
            .start(
                crate::PluginOptions {
                    no_default: true,
                    ..Default::default()
                },
                ModelOptions::default(),
                super::super::Startup::Offline,
            )
            .await
            .unwrap();
        assert!(
            runtime
                .application
                .as_ref()
                .unwrap()
                .model
                .endpoints
                .is_empty()
        );
        let redactor = Redactor::default();
        let services = Services::new(
            runtime,
            ModelOptions::default(),
            None,
            redactor.clone(),
            Some(2.0),
            Continuation::default(),
        );
        let resolved = services.resolve_broker().await.unwrap();
        assert_eq!(
            resolved.model_selection().role_models[&ModelRole::Fast],
            ModelId::new("local-test", "fast").unwrap()
        );
        services
            .prepare_tool(&ToolId::parse("web/search").unwrap())
            .await
            .unwrap();
        let search =
            serde_json::to_value(services.search.get().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(search["api_key"], search_key);
        assert_eq!(search["base_url"], search_root);
        assert_eq!(search["max_rps"], 2.0);
        assert_eq!(redactor.redact_str(model_key), "[REDACTED]");
        assert_eq!(redactor.redact_str(search_key), "[REDACTED]");
    }
}
