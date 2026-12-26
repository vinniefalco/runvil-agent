//! Exercise Host routing with synthetic credentials and a private environment.

use std::process::Command;

use runvil_journal::ForkPoint;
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
            resolved.routes.trace_origin().as_deref(),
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
    let fast = &selection.role_models[&runvil_types::ModelRole::Fast];
    assert_eq!((fast.server(), fast.name()), ("unsloth", "quick"));

    options.offline = true;
    options.brave_key = Some("ignored-key".into());
    options.stored_brave_url = Some("invalid".into());
    let offline = resolve(&options, Some("openai/needs-a-key")).unwrap();
    assert!(matches!(offline.routes, metadata::Routes::Offline));
    assert!(offline.web_search.is_none());
    assert!(offline.broker.model_selection().role_models.is_empty());
}

#[test]
fn incompatible_archived_routes_are_never_reinterpreted_as_direct() {
    let models = (BTreeMap::new(), runvil_types::ModelCatalog::empty());
    for kind in ["gateway", "unknown", "direct"] {
        let agent = serde_json::json!({
            "version": 1,
            "routes": {
                "kind": kind,
                "targets": [],
                "endpoint": {"origin":"https://old.invalid", "route_id":"saved"}
            }
        });
        let error = metadata::Routes::restore(&agent, &models, &ModelOptions::default())
            .err()
            .unwrap();
        assert_eq!(error.facts[&ErrorFact::Reason], "replay_route");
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
async fn pinned_replay_validates_search_rps_without_credentials() {
    if !isolated(
        "pinned_replay_validates_search_rps_without_credentials",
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
    for (rate, expected) in [(None, 2.0), (Some(0.5), 0.5)] {
        request.model.search_rps = rate;
        let RunOutcome::Completed {
            run_id: Some(id), ..
        } = runtime.execute(request.clone()).await.unwrap()
        else {
            panic!("expected replay");
        };
        let journal = Journal::open_existing(&path).await.unwrap().unwrap();
        let manifest = journal.manifest(id).await.unwrap().unwrap();
        let activation = &manifest["agent"]["activation"];
        assert_eq!(activation["catalog"], "recorded");
        assert_eq!(activation["search_rps"], expected);
    }
}
