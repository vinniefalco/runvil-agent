//! Exercise Host routing with synthetic credentials and a private environment.

use std::process::Command;

use runvil_journal::ForkPoint;
use runvil_types::{InferenceBroker as _, ModelRole};
use tempfile::TempDir;

use super::*;

fn isolated(name: &str, vars: &[(&str, &str)]) -> bool {
    isolated_test(&format!("runner::routing_tests::{name}"), vars)
}

pub(super) fn isolated_test(name: &str, vars: &[(&str, &str)]) -> bool {
    if std::env::var("RUNVIL_TEST_ROUTING").as_deref() == Ok(name) {
        return true;
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .env_clear()
        .envs(
            [
                "PATH",
                "SystemRoot",
                "TEMP",
                "TMP",
                "TMPDIR",
                "LD_LIBRARY_PATH",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ]
            .into_iter()
            .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        )
        .env("RUNVIL_TEST_ROUTING", name)
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{child:?}"
    );
    false
}

#[test]
fn environment_endpoint_uses_configured_key() {
    if isolated(
        "environment_endpoint_uses_configured_key",
        &[("OPENAI_BASE_URL", "https://test.invalid/v1")],
    ) {
        check_provider_key("stored-test-key");
    }
}

#[test]
fn environment_provider_key_overrides_configured_key() {
    if isolated(
        "environment_provider_key_overrides_configured_key",
        &[
            ("OPENAI_BASE_URL", "https://test.invalid/v1"),
            ("OPENAI_API_KEY", "env-test-key"),
        ],
    ) {
        check_provider_key("env-test-key");
    }
}

fn check_provider_key(expected: &str) {
    let store = runvil_keys::KeyStore::in_memory();
    store.set("openai", "stored-test-key").unwrap();
    for no_keyring in [false, true] {
        let mut request = RunRequest::default();
        request.resolve_credentials(&store, no_keyring).unwrap();
        // A fresh redactor only learns the key the broker actually selected.
        let mut redactor = Redactor::default();
        let result = broker::resolve_broker(
            &request.model,
            Some("openai/test"),
            None,
            &mut redactor,
            &SharedRuntime::new(),
            None,
            None,
        );
        if no_keyring && expected == "stored-test-key" {
            assert_eq!(
                result.err().unwrap().facts[&ErrorFact::Reason],
                "provider_auth"
            );
            continue;
        }
        let resolved = result.unwrap();
        assert_eq!(
            resolved.model_origin.as_deref(),
            Some("https://test.invalid")
        );
        assert_eq!(redactor.redact_str(expected), "[REDACTED]");
    }
}

#[test]
fn fresh_runs_require_a_direct_selection_only_when_live() {
    let mut options = ModelOptions {
        endpoints: runvil_keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints,
        ..Default::default()
    };
    let resolve = |options: &ModelOptions, model| {
        broker::resolve_broker(
            options,
            model,
            None,
            &mut Redactor::default(),
            &SharedRuntime::new(),
            None,
            None,
        )
    };
    for raw in [None, Some("bare-model"), Some("unknown/model")] {
        let error = resolve(&options, raw).err().unwrap();
        assert_eq!(
            error.facts[&ErrorFact::Reason],
            "provider_config",
            "{error:?}"
        );
    }
    options
        .role_models
        .insert("fast".into(), "unsloth/quick".into());
    let role_only = resolve(&options, None).unwrap();
    let selection = role_only.broker.model_selection();
    let fast = &selection.role_models[&ModelRole::Fast];
    assert_eq!((fast.server(), fast.name()), ("unsloth", "quick"));
    let (roles, _) = broker::local_models(&options, None, &options.role_models).unwrap();
    assert_eq!(roles[&ModelRole::Default].id(), fast);

    options.offline = true;
    options.brave_key = Some("ignored-key".into());
    options.stored_brave_url = Some("invalid".into());
    let offline = resolve(&options, Some("openai/needs-a-key")).unwrap();
    assert!(offline.model_origin.is_none());
    assert!(offline.web_search.is_none());
    assert!(offline.broker.model_selection().role_models.is_empty());
}

#[tokio::test]
async fn full_playback_describes_current_selections_without_opening_the_vault() {
    if !isolated(
        "full_playback_describes_current_selections_without_opening_the_vault",
        &[("RUNVIL_MODEL", "openai/from-env")],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    let prompt = dir.path().join("catalog.md");
    std::fs::write(
        &prompt,
        "---\nname: catalog\ndescription: Local catalog\nrunvil: 0\n---\n\n## Run\n\n```lua\nassert(#models.available() == 1)\nreturn 'ok'\n```\n",
    )
    .unwrap();
    let mut request = RunRequest::file(&prompt);
    request.plugins.no_default = true;
    request.journal.journal = Some(dir.path().join("catalog.db"));
    request.model.model = Some("unsloth/original".into());
    request
        .resolve_credentials(&runvil_keys::KeyStore::in_memory(), true)
        .unwrap();
    let RunOutcome::Completed {
        run_id: Some(parent_run_id),
        ..
    } = execute(request.clone()).await.unwrap()
    else {
        panic!("expected recording");
    };
    let runtime = SharedRuntime::new().with_run_credentials(false, Some(prompt));
    request.prompt = None;
    request.model.endpoints.clear();
    request.journal.replay = Some(ReplaySpec {
        parent_run_id,
        fork_point: ForkPoint::PauseOrEnd,
    });
    for model in [None, Some("google/explicit")] {
        request.model.model = model.map(str::to_owned);
        let result = runtime.execute(request.clone()).await.unwrap();
        assert!(matches!(result, RunOutcome::Completed { .. }));
    }
    assert!(runtime.default_broker.try_lock().unwrap().is_none());
}

#[tokio::test]
async fn replay_and_fresh_runs_share_workspace_and_request_precedence() {
    if !isolated(
        "replay_and_fresh_runs_share_workspace_and_request_precedence",
        &[("RUNVIL_MODEL", "unsloth/environment")],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("main.md"), "entry").unwrap();
    std::fs::write(
        dir.path().join("runvil.toml"),
        "[models]\ndefault = 'unsloth/workspace'\nfast = 'unsloth/workspace-fast'\n",
    )
    .unwrap();
    let mut options = ModelOptions {
        stored_role_models: BTreeMap::from([
            ("strong".into(), "unsloth/stored".into()),
            ("fast".into(), "unsloth/stored-fast".into()),
        ]),
        ..Default::default()
    };
    options
        .resolve_credentials(&runvil_keys::KeyStore::in_memory(), true)
        .unwrap();
    let runtime = SharedRuntime::new()
        .start(
            PluginOptions {
                no_default: true,
                ..Default::default()
            },
            options,
            Startup::Continuation,
        )
        .await
        .unwrap();
    let ws = runtime.open_workspace(dir.path()).await.unwrap();
    let replay = ReplaySpec {
        parent_run_id: RunId::from_raw(1),
        fork_point: ForkPoint::PauseOrEnd,
    };
    for spec in [None, Some(replay)] {
        for (model, expected) in [(None, "workspace"), (Some("unsloth/request"), "request")] {
            let mut request = ws.prompt("main.md");
            request.journal.replay.clone_from(&spec);
            request.model.model = model.map(str::to_owned);
            request
                .model
                .role_models
                .insert("fast".into(), "unsloth/request-fast".into());
            workspace::resolve(&runtime, &mut request, &mut None)
                .await
                .unwrap();
            let raw = runtime.default_model(&request.model);
            let options = runtime
                .resolve_options(request.model, Redactor::default())
                .await
                .unwrap();
            let (roles, catalog) =
                broker::local_models(&options, raw.as_deref(), &options.role_models).unwrap();
            let broker = broker::prepare_broker(
                &options,
                raw.as_deref(),
                &mut Redactor::default(),
                &runtime,
                None,
            )
            .unwrap();
            assert_eq!(catalog, broker.local_catalog());
            assert_eq!(roles[&ModelRole::Default].id().name(), expected);
            assert_eq!(roles[&ModelRole::Fast].id().name(), "request-fast");
            assert_eq!(roles[&ModelRole::Strong].id().name(), "stored");
        }
    }
}

#[test]
fn direct_search_captures_the_environment_before_stored_brave_settings() {
    let root = "https://env.invalid/private-search";
    if !isolated(
        "direct_search_captures_the_environment_before_stored_brave_settings",
        &[
            ("BRAVE_API_KEY", "env-brave-key"),
            ("BRAVE_SEARCH_BASE_URL", root),
        ],
    ) {
        return;
    }
    let store = runvil_keys::KeyStore::in_memory();
    store.set("brave", "saved-brave-key").unwrap();
    store
        .set_base_url("brave", Some("https://saved.invalid"))
        .unwrap();
    for (no_keyring, explicit, expected) in [
        (false, None, "env-brave-key"),
        (true, None, "env-brave-key"),
        (false, Some("explicit-brave-key"), "explicit-brave-key"),
    ] {
        let mut request = RunRequest::default();
        request.model.brave_key = explicit.map(str::to_owned);
        request.resolve_credentials(&store, no_keyring).unwrap();
        let mut redactor = Redactor::default();
        let resource = broker::direct_search(&request.model, None, &mut redactor)
            .unwrap()
            .unwrap();
        let entry = serde_json::to_value(resource).unwrap();
        assert_eq!(entry["api_key"], expected);
        assert_eq!(entry["base_url"], root);
        assert_eq!(redactor.redact_str(expected), "[REDACTED]");
    }
}

#[tokio::test]
async fn replay_validates_search_rps_without_credentials() {
    if !isolated(
        "replay_validates_search_rps_without_credentials",
        &[("RUNVIL_SEARCH_RPS", "invalid")],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    let prompt = dir.path().join("local.md");
    std::fs::write(
        &prompt,
        "---\nname: local\ndescription: Local\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .unwrap();
    let path = dir.path().join("runs.db");
    let mut request = RunRequest::default();
    request.plugins.no_default = true;
    request.prompt = Some(prompt.clone());
    request.journal.journal = Some(path.clone());
    request.model.offline = true;
    request.model.search_rps = Some(2.0);
    let RunOutcome::Completed {
        run_id: Some(parent_run_id),
        ..
    } = execute(request.clone()).await.unwrap()
    else {
        panic!("expected recorded completion");
    };

    // A regular file cannot be opened as a vault directory.
    let runtime = SharedRuntime::new().with_run_credentials(false, Some(prompt));
    request.prompt = None;
    request.model.offline = false;
    request.journal.replay = Some(ReplaySpec {
        parent_run_id,
        fork_point: ForkPoint::PauseOrEnd,
    });
    for bad in [0.0, f64::NAN, 1e300] {
        request.model.search_rps = Some(bad);
        let failure = runtime.execute(request.clone()).await.unwrap_err();
        assert_eq!(
            failure.error().unwrap().facts[&ErrorFact::Reason],
            "cli_search_rps"
        );
    }
    request.model.search_rps = None;
    let failure = runtime.execute(request.clone()).await.unwrap_err();
    assert_eq!(
        failure.error().unwrap().facts[&ErrorFact::Reason],
        "env_search_rps"
    );
    request.model.search_rps = Some(0.5);
    let RunOutcome::Completed {
        run_id: Some(id), ..
    } = runtime.execute(request).await.unwrap()
    else {
        panic!("expected replay");
    };
    let journal = Journal::open_existing(&path).await.unwrap().unwrap();
    let manifest = journal.manifest(id).await.unwrap().unwrap();
    assert!(manifest["agent"].get("activation").is_none());
    assert_eq!(manifest["agent"]["plugins"]["policy"]["no_default"], true);
}

#[tokio::test]
async fn search_resource_uses_application_rate_across_jobs() {
    if !isolated(
        "search_resource_uses_application_rate_across_jobs",
        &[("RUNVIL_SEARCH_RPS", "2")],
    ) {
        return;
    }
    for (flag, expected) in [(None, 2.0), (Some(5.0), 5.0)] {
        let options = ModelOptions {
            brave_key: Some("test-search".into()),
            search_rps: flag,
            ..Default::default()
        };
        let runtime = SharedRuntime::new()
            .start(
                PluginOptions {
                    no_default: true,
                    ..Default::default()
                },
                options,
                Startup::Continuation,
            )
            .await
            .unwrap();
        let model = &runtime.application.as_ref().unwrap().model;
        let resource = broker::direct_search(model, model.search_rps, &mut Redactor::default())
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::to_value(resource).unwrap()["max_rps"], expected);
        assert_eq!(runtime.search_rate(Some(8.0)).unwrap(), Some(expected));
    }
}

#[test]
fn resolve_credentials_with_preserves_brave_intent_precedence_and_single_snapshot() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingBackend {
        inner: runvil_keys::KeyStore,
        reads: AtomicUsize,
    }
    impl runvil_keys::KeyBackend for CountingBackend {
        fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let _ = (self.inner.storage_kind(), account);
            Ok(None)
        }
        fn set_bytes(&self, _account: &str, _bytes: &[u8]) -> Result<(), Error> {
            Ok(())
        }
        fn remove(&self, _account: &str) -> Result<bool, Error> {
            Ok(false)
        }
    }

    let store = runvil_keys::KeyStore::in_memory();
    store.set("brave", "saved-brave").unwrap();
    store
        .set_base_url("brave", Some("https://saved.invalid/res/v1"))
        .unwrap();

    // Invalid URL + saved key fails locally as brave_base_url.
    let mut saved_bad = ModelOptions::default();
    let err = saved_bad
        .resolve_credentials_with(&store, false, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
            _ => None,
        })
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "brave_base_url");

    // Invalid URL + env key fails locally even in environment-only mode.
    let counting = Arc::new(CountingBackend {
        inner: runvil_keys::KeyStore::in_memory(),
        reads: AtomicUsize::new(0),
    });
    let counting_store = runvil_keys::KeyStore::with_backend(counting.clone());
    let mut env_bad = ModelOptions::default();
    let err = env_bad
        .resolve_credentials_with(&counting_store, true, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
            "BRAVE_API_KEY" => Some("env-key".into()),
            _ => None,
        })
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "brave_base_url");
    assert_eq!(counting.reads.load(Ordering::Relaxed), 0);

    // Invalid URL + no key leaves unrelated model runs working.
    let mut unset_bad = ModelOptions::default();
    unset_bad
        .resolve_credentials_with(&counting_store, false, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
            _ => None,
        })
        .unwrap();
    assert!(unset_bad.brave_key.is_none());
    assert!(unset_bad.stored_brave_url.is_none());

    // Explicit key beats malformed shadowed env key, and caller URL beats saved URL.
    let mut explicit = ModelOptions {
        brave_key: Some("explicit-key".into()),
        stored_brave_url: Some("https://caller.invalid/res/v1".into()),
        ..Default::default()
    };
    explicit
        .resolve_credentials_with(&store, false, |name| match name {
            "BRAVE_API_KEY" => Some("bad\nshadowed".into()),
            _ => None,
        })
        .unwrap();
    assert_eq!(explicit.brave_key.as_deref(), Some("explicit-key"));
    assert_eq!(
        explicit.stored_brave_url.as_deref(),
        Some("https://caller.invalid/res/v1")
    );

    // Env URL beats caller URL and snapshot ignores later env changes.
    let mut env_wins = ModelOptions {
        stored_brave_url: Some("https://caller.invalid/res/v1".into()),
        ..Default::default()
    };
    env_wins
        .resolve_credentials_with(&store, false, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("https://env.invalid/res/v1/".into()),
            _ => None,
        })
        .unwrap();
    assert_eq!(env_wins.brave_key.as_deref(), Some("saved-brave"));
    assert_eq!(
        env_wins.stored_brave_url.as_deref(),
        Some("https://env.invalid/res/v1")
    );

    // Empty explicit key fails immediately as brave_auth.
    let mut empty = ModelOptions {
        brave_key: Some(String::new()),
        ..Default::default()
    };
    let err = empty
        .resolve_credentials_with(&store, false, |_| None)
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "brave_auth");
}
