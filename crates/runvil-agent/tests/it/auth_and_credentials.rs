//! End-to-end integration tests for `runvil auth` subcommands, vault-backed
//! credential resolution, trace redaction of stored secrets, `--no-keyring`,
//! per-provider `url_env` overrides, and direct-provider HTTP 401 attribution.

use std::fs;
use std::io::Write as _;
use std::process::Stdio;

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::isolated_bin;
use crate::common::{MockBraveServer, MockHttpServer, bin, http_ok_response, read_http_request};

#[test]
fn openai_discovery_lists_both_routes_and_custom_responses_survives_reload() {
    let temp = TempDir::new().unwrap();
    let creds = temp.path().join("creds");
    let server = MockHttpServer::start(|mut stream| {
        let Some((headers, bytes)) = read_http_request(&mut stream) else {
            return;
        };
        if headers.starts_with("GET /v1/models") {
            let _ = stream.write_all(&http_ok_response(
                "application/json",
                r#"{"data":[{"id":"gpt-5.4-mini"}]}"#,
            ));
            return;
        }
        let data: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["stream"], true);
        let text = if headers.starts_with("POST /v1/responses") {
            assert_eq!(data["store"], false);
            assert_eq!(data["input"][0]["content"][0]["text"], "ping");
            let route = if headers.contains("Bearer custom-for-test") {
                "custom"
            } else {
                "native"
            };
            let response = json!({"type":"response.completed","response":{"status":"completed","error":null,
                "output":[{"type":"message","role":"assistant","id":"msg","content":[{"type":"output_text","text":route}]}]}});
            format!("data: {response}\n\n")
        } else {
            assert!(headers.starts_with("POST /v1/chat/completions"));
            let response =
                json!({"choices":[{"index":0,"delta":{"content":"chat"},"finish_reason":"stop"}]});
            format!("data: {response}\n\ndata: [DONE]\n\n")
        };
        let _ = stream.write_all(&http_ok_response("text/event-stream", &text));
    });
    let root = format!("http://{}/v1", server.addr());
    let mut config = isolated_bin(&creds)
        .args([
            "auth",
            "add-endpoint",
            "lab",
            "--url",
            &root,
            "--dialect",
            "openai-responses",
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    config
        .stdin
        .take()
        .unwrap()
        .write_all(b"custom-for-test\n")
        .unwrap();
    assert!(config.wait().unwrap().success());
    let command = || {
        let mut cmd = isolated_bin(&creds);
        cmd.env("OPENAI_BASE_URL", &root)
            .env("OPENAI_API_KEY", "builtin-for-test");
        cmd
    };
    let list = command()
        .args(["models", "--provider", "openai", "--json"])
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let listing: Value = serde_json::from_slice(&list.stdout).unwrap();
    let models = listing[0]["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    let prompt = temp.path().join("ask.md");
    fs::write(&prompt,"---\nname: ask\ndescription: Ask\nrunvil: 0\n---\n\n## Ask\n\n```lua\nreturn models.infer('ping')\n```\n").unwrap();
    for (endpoint, expected) in [
        ("openai", "chat"),
        ("openai-responses", "native"),
        ("lab", "custom"),
    ] {
        let slug = format!("{endpoint}/gpt-5.4-mini");
        if endpoint != "lab" {
            assert!(models.iter().any(|m| m["slug"] == slug));
        }
        let output = command()
            .arg(&prompt)
            .args(["--model", &slug, "--no-user-plugins", "--no-system-plugins"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn shared_store_errors_preserve_cli_diagnostics_and_redaction() {
    let temp = TempDir::new().unwrap();
    let creds = temp.path();
    let diagnose = |args: &[&str], exit: i32, code: &str| {
        let output = bin()
            .args(args)
            .args(["--error-format", "json"])
            .env("RUNVIL_CREDENTIALS_DIR", creds)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(exit), "{stderr}");
        let diag: Value = serde_json::from_str(&stderr).unwrap();
        assert_eq!(diag["code"], code);
        assert!(!stderr.contains("private-marker"));
    };

    diagnose(
        &["auth", "remove", "private-marker"],
        2,
        "auth.unknown_provider",
    );
    diagnose(
        &["models", "role", "other", "openai/test"],
        2,
        "auth.invalid_input",
    );
    let vault = creds.join("credentials.vault.toml");
    let damaged = "[[key]]\nsealed = \"private-marker\n";
    fs::write(&vault, damaged).unwrap();
    diagnose(&["auth", "status"], 3, "auth.store_error");
    assert_eq!(fs::read_to_string(vault).unwrap(), damaged);
}

#[test]
fn auth_set_status_test_and_remove_round_trip_with_masked_hints() {
    let temp = TempDir::new().unwrap();
    let creds_dir = temp.path().join("creds");
    let gemini_secret = "AIzaSyVaultStoredGeminiSecretKey7777";

    let mock_gemini = MockHttpServer::start(|mut stream| {
        let Some((headers, _)) = read_http_request(&mut stream) else {
            return;
        };
        if headers.contains("x-goog-api-key: AIzaSyVaultStoredGeminiSecretKey7777") {
            let body = r#"{"models":[{"name":"models/gemini-2.5-pro"}]}"#;
            let _ = stream.write_all(&http_ok_response("application/json", body));
        } else {
            let _ = stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{\"error\":\"invalid api key\"}",
            );
        }
    });
    let gemini_base = format!("http://{}/v1beta", mock_gemini.addr());

    // Test the explicit destination, even if the process has a different default.
    let mut child = bin()
        .args(["auth", "set", "google", "--stdin", "--verify"])
        .arg("--url")
        .arg(&gemini_base)
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .env("GEMINI_BASE_URL", "http://127.0.0.1:1/unused")
        .env_remove("GEMINI_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{gemini_secret}\n").as_bytes())
        .unwrap();
    let set_out = child.wait_with_output().unwrap();
    assert_eq!(
        set_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&set_out.stderr)
    );

    // 2. `runvil auth status --json` masks secret and reports `vault`
    let status_out = bin()
        .args(["auth", "status", "--json"])
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_raw = String::from_utf8(status_out.stdout).unwrap();
    assert!(
        !status_raw.contains(gemini_secret),
        "status JSON leaked raw secret: {status_raw}"
    );
    let status_json: Value = serde_json::from_str(&status_raw).unwrap();
    let gemini_row = status_json["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "gemini")
        .unwrap();
    assert_eq!(gemini_row["source"], json!("vault"));
    assert_eq!(gemini_row["hint"], json!("AIz…7777"));

    // A failed replacement must leave both the original key and URL usable.
    reject_gemini_update(&creds_dir);
    let test_out = bin()
        .args(["auth", "test", "gemini", "--json"])
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .env_remove("GEMINI_BASE_URL")
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert_eq!(test_out.status.code(), Some(0));
    let test_json: Value =
        serde_json::from_str(&String::from_utf8(test_out.stdout).unwrap()).unwrap();
    assert_eq!(test_json[0]["outcome"]["status"], json!("valid"));

    // 4. `runvil auth remove gemini`
    let rm_out = bin()
        .args(["auth", "remove", "gemini"])
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .output()
        .unwrap();
    assert_eq!(rm_out.status.code(), Some(0));

    mock_gemini.stop();
}

fn reject_gemini_update(creds: &std::path::Path) {
    let rejected = MockHttpServer::start(|mut stream| {
        if read_http_request(&mut stream).is_some() {
            stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        }
    });
    let mut update = bin()
        .args(["auth", "set", "gemini", "--stdin", "--verify", "--url"])
        .arg(format!("http://{}/v1beta", rejected.addr()))
        .env("RUNVIL_CREDENTIALS_DIR", creds)
        .env_remove("GEMINI_BASE_URL")
        .env_remove("GEMINI_API_KEY")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    update
        .stdin
        .take()
        .unwrap()
        .write_all(b"rejected-test-key\n")
        .unwrap();
    let result = update.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert!(!String::from_utf8_lossy(&result.stderr).contains("rejected-test-key"));
    rejected.stop();

    // Without verification the store must still reject the empty key before
    // writing the new URL. The caller probes the original server next.
    let result = isolated_bin(creds)
        .args([
            "auth",
            "set",
            "gemini",
            "--stdin",
            "--url",
            "http://127.0.0.1:1/rejected",
            "--error-format",
            "json",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    let diagnostic: Value = serde_json::from_slice(&result.stderr).unwrap();
    assert_eq!(diagnostic["code"], "auth.invalid_input");
}

#[test]
fn stored_credentials_power_direct_run_redact_trace_and_honor_no_keyring() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let creds_dir = dir.join("creds");
    let trace_path = dir.join("trace.jsonl");
    let stored_gemini = "AIzaSyStoredOnlySecretForRun8888";
    let stored_brave = "BSAStoredOnlyBraveSecretForRun6666";

    store_stdin_key(&creds_dir, "gemini", stored_gemini);
    store_stdin_key(&creds_dir, "brave", stored_brave);

    let brave_server = MockBraveServer::start();
    let search_prompt = dir.join("search_from_vault.md");
    fs::write(
        &search_prompt,
        "---\nname: s\ndescription: Search\nrunvil: 0\nuses: [web]\n---\n\n\
         ## Run\n\n```lua\n\
         log('echo: ' .. args.text)\n\
         local raw = tools.call('web/search', { query = 'vault check', count = 1 })\n\
         return json.decode(raw).results[1].title\n\
         ```\n",
    )
    .unwrap();

    let run_ok = bin()
        .arg(&search_prompt)
        .arg("--model")
        .arg("gemini/gemini-2.5-pro")
        .arg("--input")
        .arg(format!("leak={stored_gemini}:{stored_brave}"))
        .arg("--trace")
        .arg(&trace_path)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .env("BRAVE_SEARCH_BASE_URL", brave_server.base_url())
        .env_remove("GEMINI_API_KEY")
        .env_remove("BRAVE_API_KEY")
        .output()
        .unwrap();
    assert_eq!(
        run_ok.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run_ok.stderr)
    );
    assert_eq!(String::from_utf8(run_ok.stdout).unwrap(), "Rust & Lua\n");
    assert_eq!(brave_server.last_request().1, stored_brave);

    let trace = fs::read_to_string(&trace_path).unwrap();
    assert!(
        !trace.contains(stored_gemini),
        "trace leaked stored gemini key"
    );
    assert!(
        !trace.contains(stored_brave),
        "trace leaked stored brave key"
    );

    let no_kr = bin()
        .arg(&search_prompt)
        .arg("--model")
        .arg("gemini/gemini-2.5-pro")
        .arg("--no-keyring")
        .arg("--error-format")
        .arg("json")
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .env_remove("GEMINI_API_KEY")
        .env_remove("GEMINI_BASE_URL")
        .env_remove("BRAVE_API_KEY")
        .output()
        .unwrap();
    assert_eq!(no_kr.status.code(), Some(3));
    let no_kr_diag: Value =
        serde_json::from_str(&String::from_utf8(no_kr.stderr).unwrap()).unwrap();
    assert_eq!(no_kr_diag["code"], json!("provider.auth_failed"));
    assert!(no_kr_diag["fix"].as_str().unwrap().contains("runvil auth"));

    brave_server.stop();
}

#[test]
fn direct_provider_401_via_url_env_reports_provider_auth_failed_with_key_env() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let creds_dir = dir.join("creds");
    store_stdin_key(&creds_dir, "gemini", "AIzaSyExpiredGeminiKey0000");

    let reject_server = MockHttpServer::start(|mut stream| {
        let _ = read_http_request(&mut stream);
        let _ = stream.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 31\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"expired\"}}",
        );
    });
    let chat_prompt = dir.join("chat.md");
    fs::write(
        &chat_prompt,
        "---\nname: c\ndescription: Chat\nrunvil: 0\n---\n\n## Ask\n\n```lua\nreturn models.infer('hi')\n```\n",
    )
    .unwrap();

    let rejected = bin()
        .arg(&chat_prompt)
        .arg("--model")
        .arg("gemini/gemini-2.5-pro")
        .arg("--error-format")
        .arg("json")
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .env(
            "GEMINI_BASE_URL",
            format!("http://{}/v1beta", reject_server.addr()),
        )
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(3));
    let rej_diag: Value =
        serde_json::from_str(&String::from_utf8(rejected.stderr).unwrap()).unwrap();
    assert_eq!(rej_diag["code"], json!("provider.auth_failed"));
    assert!(
        rej_diag["fix"].as_str().unwrap().contains("GEMINI_API_KEY"),
        "{rej_diag}"
    );

    reject_server.stop();
}

#[test]
fn multiple_custom_endpoints_and_unsloth_route_live_completions_from_store() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let creds_dir = dir.join("creds");

    let sse_server_1 = MockHttpServer::start(|mut stream| {
        let Some((headers, _)) = read_http_request(&mut stream) else {
            return;
        };
        assert!(headers.contains("authorization: Bearer rpa_custom_ep1_secret"));
        let sse = "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"from-ep-1\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let _ = stream.write_all(&http_ok_response("text/event-stream", sse));
    });
    let sse_server_2 = MockHttpServer::start(|mut stream| {
        let Some((headers, _)) = read_http_request(&mut stream) else {
            return;
        };
        assert!(headers.contains("authorization: Bearer sk-unsloth-ep2-secret"));
        let sse = "data: {\"id\":\"2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"from-ep-2\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let _ = stream.write_all(&http_ok_response("text/event-stream", sse));
    });

    for (id, url, key) in [
        (
            "runpod-alpha",
            format!("http://{}/v1", sse_server_1.addr()),
            "rpa_custom_ep1_secret",
        ),
        (
            "unsloth-beta",
            format!("http://{}/v1", sse_server_2.addr()),
            "sk-unsloth-ep2-secret",
        ),
    ] {
        let mut child = bin()
            .args(["auth", "add-endpoint", id, "--url", &url, "--stdin"])
            .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{key}\n").as_bytes())
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(0));
    }

    let prompt = dir.join("ask.md");
    fs::write(
        &prompt,
        "---\nname: ask\ndescription: Ask\nrunvil: 0\n---\n\n## Go\n\n```lua\nreturn models.infer('ping')\n```\n",
    )
    .unwrap();

    for (model_slug, expected) in [
        ("runpod-alpha/qwen-72b", "from-ep-1\n"),
        ("unsloth-beta/gemma-27b", "from-ep-2\n"),
    ] {
        let out = bin()
            .arg(&prompt)
            .arg("--model")
            .arg(model_slug)
            .arg("--no-user-plugins")
            .arg("--no-system-plugins")
            .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }

    sse_server_1.stop();
    sse_server_2.stop();
}

fn add_test_endpoint(creds_dir: &std::path::Path, id: &str, url: &str, key: &str) {
    let mut child = bin()
        .args(["auth", "add-endpoint", id, "--url", url, "--stdin"])
        .env("RUNVIL_CREDENTIALS_DIR", creds_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{key}\n").as_bytes())
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn brave_verification_uses_the_search_api_and_redacts_the_key() {
    let dir = TempDir::new().unwrap();
    let server = MockBraveServer::start();
    let key = "BSAOnlyForVerification1234";
    let output = bin()
        .args(["auth", "test", "brave", "--json"])
        .env("RUNVIL_CREDENTIALS_DIR", dir.path())
        .env("BRAVE_API_KEY", key)
        .env("BRAVE_SEARCH_BASE_URL", server.base_url())
        .output()
        .unwrap();
    let (path, token) = server.last_request();
    server.stop();
    assert!(output.status.success());
    assert!(path.starts_with("/res/v1/web/search?"));
    assert_eq!(token, key);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains(key));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(key));
    let rows: Vec<Value> = serde_json::from_str(&text).unwrap();
    assert_eq!(rows[0]["id"], "brave");
    assert_eq!(rows[0]["outcome"]["status"], "valid");
}

#[test]
fn models_reports_invalid_credentials_without_losing_other_providers() {
    let dir = TempDir::new().unwrap();
    let server = MockHttpServer::start(|mut stream| {
        if let Some((headers, _)) = read_http_request(&mut stream) {
            assert!(headers.starts_with("GET /v1/models "));
            let body = r#"{"data":[{"id":"available"}]}"#;
            stream
                .write_all(&http_ok_response("application/json", body))
                .unwrap();
        }
    });
    let url = format!("http://{}/v1", server.addr());
    let mut cmd = bin();
    for entry in agent_auth::catalog() {
        cmd.env_remove(&entry.key_env).env_remove(&entry.url_env);
    }
    let output = cmd
        .args(["models", "--json"])
        .env("RUNVIL_CREDENTIALS_DIR", dir.path())
        .env("OPENAI_BASE_URL", &url)
        .env("OPENAI_API_KEY", "test-only")
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_API_KEY", "invalid\nprivate-marker")
        .env("BRAVE_SEARCH_BASE_URL", &url)
        .env("BRAVE_API_KEY", "search-only")
        .output()
        .unwrap();
    server.stop();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("private-marker"));
    let rows: Vec<Value> = serde_json::from_str(&text).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["provider_id"], "anthropic");
    assert_eq!(rows[0]["models"], json!([]));
    assert!(
        rows[0]["error"]
            .as_str()
            .unwrap()
            .contains("control characters")
    );
    assert_eq!(rows[1]["provider_id"], "openai");
    assert_eq!(rows[1]["models"][0]["slug"], "openai-responses/available");
    assert_eq!(rows[1]["models"][1]["slug"], "openai/available");
    assert!(rows[1]["error"].is_null());
}

#[test]
fn doc_cli_renders_as_builtin_pack() {
    let doc_out = bin()
        .args(["doc", "cli", "--no-user-plugins", "--no-system-plugins"])
        .output()
        .unwrap();
    assert_eq!(doc_out.status.code(), Some(0));
    let doc_text = String::from_utf8(doc_out.stdout).unwrap();
    assert!(doc_text.contains("# `runvil/cli`"), "{doc_text}");
    assert!(doc_text.contains("--role <ROLE=MODEL>"), "{doc_text}");
}

#[test]
fn multi_provider_roles_and_models_available_run_in_one_prompt() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let creds_dir = dir.join("creds");

    let strong_srv = MockHttpServer::start(|mut stream| {
        let Some((headers, _)) = read_http_request(&mut stream) else {
            return;
        };
        if headers.starts_with("GET /v1/models") {
            let body = r#"{"data":[{"id":"opus-strong"}]}"#;
            let _ = stream.write_all(&http_ok_response("application/json", body));
        } else {
            let sse = "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"STRONG_OK\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let _ = stream.write_all(&http_ok_response("text/event-stream", sse));
        }
    });
    let fast_srv = MockHttpServer::start(|mut stream| {
        let Some(_) = read_http_request(&mut stream) else {
            return;
        };
        let sse = "data: {\"id\":\"2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"FAST_OK\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let _ = stream.write_all(&http_ok_response("text/event-stream", sse));
    });

    add_test_endpoint(
        &creds_dir,
        "ep-strong",
        &format!("http://{}/v1", strong_srv.addr()),
        "sk-strong-111",
    );
    add_test_endpoint(
        &creds_dir,
        "ep-fast",
        &format!("http://{}/v1", fast_srv.addr()),
        "sk-fast-222",
    );

    // Also bind `creative` to a provider whose key is unconfigured ("openai/gpt-5")
    // and verify that an unused stored role does not break the run!
    for (role, slug) in [
        ("default", "ep-fast/flash-1"),
        ("strong", "ep-strong/opus-strong"),
        ("fast", "ep-fast/flash-1"),
        ("creative", "openai/gpt-5"),
    ] {
        let set_role = bin()
            .args(["models", "role", role, slug])
            .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
            .output()
            .unwrap();
        assert_eq!(set_role.status.code(), Some(0));
    }

    let list_models = bin()
        .args(["models", "--provider", "ep-strong", "--json"])
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .output()
        .unwrap();
    assert_eq!(list_models.status.code(), Some(0));
    let listed: Value =
        serde_json::from_str(&String::from_utf8(list_models.stdout).unwrap()).unwrap();
    assert_eq!(
        listed[0]["models"][0]["slug"],
        json!("ep-strong/opus-strong")
    );

    let prompt = dir.join("multi_role.md");
    fs::write(
        &prompt,
        "---\nname: mr\ndescription: Multi-role\nrunvil: 0\n---\n\n\
         ## Step\n\n```lua\n\
         local avail = models.available('chat')\n\
         assert(#avail == 2, 'expected 2 available models, got ' .. tostring(#avail))\n\
         local a = models.infer(models.get('strong'), 'q1')\n\
         local b = models.infer(models.get('fast'), 'q2')\n\
         return a .. '+' .. b\n\
         ```\n",
    )
    .unwrap();

    let run_out = bin()
        .arg(&prompt)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .env("RUNVIL_CREDENTIALS_DIR", &creds_dir)
        .env_remove("RUNVIL_MODEL")
        .output()
        .unwrap();
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(
        String::from_utf8(run_out.stdout).unwrap(),
        "STRONG_OK+FAST_OK\n"
    );

    strong_srv.stop();
    fast_srv.stop();
}

fn store_stdin_key(creds_dir: &std::path::Path, provider: &str, secret: &str) {
    let mut child = bin()
        .args(["auth", "set", provider, "--stdin"])
        .env("RUNVIL_CREDENTIALS_DIR", creds_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{secret}\n").as_bytes())
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
