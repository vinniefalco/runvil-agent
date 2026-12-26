//! A completed journal must be portable across CLI processes and source trees.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

use crate::common::{MockHttpServer, chat_reply, isolated_bin, read_http_request, usage};

#[test]
fn reasoning_only_responses_keep_the_finish_reason_in_lua() {
    use serde_json::json;
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("empty.md"),
        r#"---
name: empty
description: Check termination
runvil: 0
---

## Ask

```lua
local function failure(f)
  local ok, err = pcall(f)
  assert(not ok)
  return err.kind .. "|" .. tostring(err.finish_reason)
end
local one = failure(function() models.infer("a") end)
messages:user("b")
local two = failure(function() models.loop() end)
return one .. "," .. two
```
"#,
    )
    .unwrap();
    for (status, reason) in [("completed", "stop"), ("incomplete", "length")] {
        let server = MockHttpServer::start(move |mut stream| {
            if read_http_request(&mut stream).is_none() {
                return;
            }
            let mut reply = json!({"status":status,"output":[{"type":"reasoning","id":"r","summary":[],"encrypted_content":"private-marker"}]});
            if status == "incomplete" {
                reply["incomplete_details"] = json!({"reason":"max_output_tokens"});
            }
            let event = json!({"type":format!("response.{status}"),"response":reply});
            let sse = format!("data: {event}\n\n");
            stream
                .write_all(&crate::common::http_ok_response("text/event-stream", &sse))
                .unwrap();
        });
        let result = isolated_bin(dir.path())
            .current_dir(dir.path())
            .args([
                "run",
                "empty.md",
                "--model",
                "openai-responses/gpt-5.4-mini",
                "--no-default-plugins",
            ])
            .env("OPENAI_BASE_URL", format!("http://{}/v1", server.addr()))
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(
            String::from_utf8(result.stdout).unwrap().trim(),
            format!("empty_model_reply|{reason},empty_model_reply|{reason}")
        );
    }
}

#[test]
fn responses_tool_batch_round_trips_private_items_and_replays_offline() {
    use serde_json::json;
    let dir = TempDir::new().unwrap();
    let prompt = dir.path().join("tools.md");
    fs::write(
        &prompt,
        r#"---
name: tools
description: Exercise a tool batch
runvil: 0
---

## Ask

```lua
local count = 0
local echo = tools.adhoc({
  name = "echo", description = "Echo a value", parameters = { value = "string" }
}, function(args)
  count = count + 1
  return args.value
end)
tools.offer(echo)
messages:user("read both")
models.loop()
assert(count == 2)
assert(#messages[2].tool_calls == 2)
assert(messages[2].content == "working")
messages:replace(2, 2, messages[2])
messages:user("confirm")
models.loop()
assert(count == 2)
return messages[#messages].content
```
"#,
    )
    .unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&requests);
    let server = MockHttpServer::start(move |mut stream| {
        let Some((headers, bytes)) = read_http_request(&mut stream) else {
            return;
        };
        assert!(headers.starts_with("POST /v1/responses"));
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let step = calls.fetch_add(1, Ordering::SeqCst);
        let output = if step == 0 {
            json!([
                {"type":"reasoning","id":"r","summary":[],"encrypted_content":"private-marker"},
                {"type":"message","role":"assistant","id":"note","phase":"commentary","content":[{"type":"output_text","text":"working"}]},
                {"type":"function_call","id":"f1","call_id":"a","name":"echo","arguments":"{\"value\":\"one\"}"},
                {"type":"function_call","id":"f2","call_id":"b","name":"echo","arguments":"{\"value\":\"two\"}"}
            ])
        } else {
            let input = body["input"].as_array().unwrap();
            let start = input.iter().position(|part| part["id"] == "r").unwrap();
            assert_eq!(input[start]["encrypted_content"], "private-marker");
            assert_eq!(input[start + 1]["phase"], "commentary");
            for (i, id, value) in [(4, "a", "one"), (5, "b", "two")] {
                assert_eq!(input[start + i]["type"], "function_call_output");
                assert_eq!(input[start + i]["call_id"], id);
                assert!(input[start + i]["output"].to_string().contains(value));
            }
            json!([{"type":"message","role":"assistant","id":format!("answer-{step}"),
                "content":[{"type":"output_text","text":"done"}]}])
        };
        let terminal = json!({"type":"response.completed","response":{"status":"completed","error":null,"output":output}});
        let sse = format!("data: {terminal}\n\n");
        stream
            .write_all(&crate::common::http_ok_response("text/event-stream", &sse))
            .unwrap();
    });
    let run = |args: &[&str]| {
        let result = isolated_bin(dir.path())
            .current_dir(dir.path())
            .args(args)
            .args(["--no-default-plugins", "--journal", "tools.db"])
            .env("OPENAI_BASE_URL", format!("http://{}/v1", server.addr()))
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(result.stdout, b"done\n");
        assert!(!String::from_utf8_lossy(&result.stderr).contains("private-marker"));
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    };
    run(&[
        "run",
        "tools.md",
        "--model",
        "openai-responses/gpt-5.4-mini",
    ]);
    run(&["replay", "1", "--offline", "--no-keyring"]);
}

fn write_app(dir: &Path, version: &str) -> PathBuf {
    let entry = dir.join("app.md");
    fs::write(
        &entry,
        "\
---
name: app
description: Publish a linked value
runvil: 0
prompts: [wrapper.md]
---

## Prepare

```lua
store.write('report.md', args.text)
```

## Link

```lua
var.linked = execute('wrapper.md', {})
```

## Publish

```lua
store.append('report.md', ':' .. var.linked)
return 'result:' .. store.read('report.md')
```
",
    )
    .unwrap();
    fs::write(
        dir.join("wrapper.md"),
        "---\nname: wrapper\ndescription: Call leaf\nrunvil: 0\nprompts: [leaf.md, unused.md]\n---\n\n\
         ## Wrap\n\n```lua\nreturn 'linked-' .. execute('leaf.md', {})\n```\n",
    )
    .unwrap();
    fs::write(
        dir.join("leaf.md"),
        format!(
            "---\nname: leaf\ndescription: Return version\nrunvil: 0\n---\n\n\
             ## Value\n\n```lua\nreturn '{version}'\n```\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("unused.md"),
        "---\nname: unused\ndescription: Parsed only\nrunvil: 0\n---\n\n## Unused\n\nNever called.\n",
    )
    .unwrap();
    entry
}

fn stdout(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{:?}: {}",
        cmd.get_args().collect::<Vec<_>>(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn standalone_journal_replays_deleted_graph_and_preserves_edited_fork() {
    let original = TempDir::new().unwrap();
    let archive = TempDir::new().unwrap();
    let credentials = TempDir::new().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&connections);
    let provider = MockHttpServer::start(move |_| {
        hits.fetch_add(1, Ordering::SeqCst);
    });
    let cli = |dir: &Path, args: &[&str]| {
        let mut cmd = isolated_bin(credentials.path());
        cmd.current_dir(dir)
            .env("OPENAI_BASE_URL", format!("http://{}/v1", provider.addr()))
            .env("RUNVIL_MODEL", "openai/mock-model")
            .args(args)
            .args(["--journal", "runs.db"]);
        cmd
    };
    let replay = |id: &str| cli(archive.path(), &["replay", id, "--no-default-plugins"]);
    let inspect = |id: &str, expected: &str| {
        let mut cmd = cli(
            archive.path(),
            &["inspect", id, "--json", "--events", "--effects", "--store"],
        );
        let info: Value = serde_json::from_str(&stdout(&mut cmd)).unwrap();
        assert_eq!(info["run"]["status"], "completed");
        assert_eq!(info["run"]["result"], format!("result:{expected}"));
        assert_eq!(info["stores"]["0"]["report.md"]["text"], expected);
        info
    };

    let entry = write_app(original.path(), "A");
    let mut run = cli(
        original.path(),
        &["run", "--offline", "--no-default-plugins"],
    );
    assert_eq!(
        stdout(run.arg(entry).args(["--input", "draft"])),
        "result:draft:linked-A\n"
    );
    fs::copy(
        original.path().join("runs.db"),
        archive.path().join("runs.db"),
    )
    .unwrap();
    original.close().unwrap();

    let parent = inspect("1", "draft:linked-A");
    assert_eq!(stdout(&mut replay("1")), "result:draft:linked-A\n");
    let copy = inspect("2", "draft:linked-A");
    assert_eq!(copy["run"]["parent_run_id"], 1);
    assert_eq!(
        copy["run"]["replayed_records"],
        parent["run"]["record_count"]
    );

    // Only the transitive leaf changes. Its return is local to the replayed
    // prefix, and Publish must see that new value and the rebuilt draft.
    let edited = TempDir::new().unwrap();
    let replacement = write_app(edited.path(), "B");
    assert_eq!(
        stdout(
            replay("1")
                .args(["--offline", "--until-before", "Publish", "--prompt"])
                .arg(replacement)
        ),
        "result:draft:linked-B\n"
    );
    edited.close().unwrap();
    let child = inspect("3", "draft:linked-B");
    assert_eq!(child["run"]["parent_run_id"], 1);
    let prefix = child["run"]["replayed_records"].as_u64().unwrap();
    assert!(prefix > 0 && prefix < parent["run"]["record_count"].as_u64().unwrap());

    // A full replay must work even if live credential resolution would fail.
    fs::write(credentials.path().join("credentials.vault.toml"), "[").unwrap();
    assert_eq!(stdout(&mut replay("3")), "result:draft:linked-B\n");
    let grandchild = inspect("4", "draft:linked-B");
    assert_eq!(grandchild["run"]["parent_run_id"], 3);
    assert_eq!(
        grandchild["run"]["replayed_records"],
        child["run"]["record_count"]
    );
    assert_eq!(stdout(&mut replay("1")), "result:draft:linked-A\n");
    assert_eq!(inspect("1", "draft:linked-A"), parent);
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

#[test]
fn replay_reads_the_current_local_model_catalog() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("catalog.md"),
        "\
---
name: catalog
description: Count locally available chat models
runvil: 0
---

## Catalog

```lua
var.count = #models.available('chat')
```

## Report

```lua
return tostring(var.count)
```
",
    )
    .unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&connections);
    let provider = MockHttpServer::start(move |_| {
        hits.fetch_add(1, Ordering::SeqCst);
    });
    let run = |args: &[&str]| {
        stdout(
            isolated_bin(dir.path())
                .current_dir(dir.path())
                .env("OPENAI_BASE_URL", format!("http://{}/v1", provider.addr()))
                .args(args)
                .args([
                    "--no-keyring",
                    "--no-default-plugins",
                    "--journal",
                    "catalog.db",
                ]),
        )
    };
    assert_eq!(
        run(&[
            "run",
            "catalog.md",
            "--model",
            "openai/primary",
            "--role",
            "fast=openai/secondary",
        ]),
        "2\n"
    );

    // Read the catalog inside the replayed prefix, then report the count
    // outside it so a changed result does not itself cause divergence.
    let selected = run(&[
        "replay",
        "1",
        "--until-after",
        "Catalog",
        "--model",
        "openai/primary",
    ]);
    let unavailable = run(&["replay", "1", "--until-after", "Catalog", "--offline"]);
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    assert_eq!([selected, unavailable], ["1\n", "0\n"]);
}

const DIRECT_PROMPT: &str = "\
---
name: direct
description: Chain three direct model answers
runvil: 0
---

## First

```lua
var.first = models.infer('first')
```

## Second

```lua
var.second = models.infer(models.get('default'), 'second:' .. var.first)
```

## Third

```lua
return models.infer('original:' .. var.first .. ':' .. var.second)
```
";

fn direct_server(requests: Arc<Mutex<Vec<(String, Value)>>>) -> MockHttpServer {
    MockHttpServer::start(move |mut stream| {
        let timeout = Some(Duration::from_secs(5));
        stream.set_read_timeout(timeout).unwrap();
        stream.set_write_timeout(timeout).unwrap();
        // Count even an unexpected catalog lookup or a connection closed before HTTP.
        let (headers, body) = read_http_request(&mut stream).unwrap_or_default();
        let round = {
            let mut log = requests.lock().unwrap();
            log.push((headers, serde_json::from_slice(&body).unwrap_or_default()));
            log.len()
        };
        let delta = serde_json::json!({"content": format!("answer-{round}")});
        let _ = stream.write_all(&chat_reply(&delta, &usage(10, 3)));
    })
}

fn assert_direct_redacted(text: &str) {
    for canary in [
        "dummy-parent",
        "dummy-unused",
        "dummy-rotated",
        "dummy-replacement",
        "/original/v1",
        "/other/v1",
        "/unused/v1",
    ] {
        assert!(!text.contains(canary), "leaked {canary}");
    }
}

async fn direct_output(cmd: &mut tokio::process::Command) -> Output {
    let output = tokio::time::timeout(Duration::from_secs(15), cmd.kill_on_drop(true).output())
        .await
        .expect("direct CLI timed out")
        .unwrap();
    assert_direct_redacted(&String::from_utf8_lossy(&output.stderr));
    if output.status.success() {
        let dir = cmd.as_std().get_current_dir().unwrap();
        let trace = fs::read_to_string(dir.join("direct.jsonl")).unwrap();
        assert!(trace.contains("run_end"));
        assert_direct_redacted(&trace);
    }
    output
}

fn assert_direct_chat(
    (headers, body): &(String, Value),
    path: &str,
    model: &str,
    key: &str,
    prompt: &str,
) {
    assert!(
        headers.starts_with(&format!("POST /{path}/v1/chat/completions ")),
        "{headers}"
    );
    let auth = headers.lines().filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim())
    });
    assert_eq!(auth.collect::<Vec<_>>(), [format!("Bearer {key}")]);
    assert_eq!(body["model"], model);
    assert_eq!(body["messages"][0]["content"], prompt);
}

async fn record_direct_parent(dir: &Path, cmd: &mut tokio::process::Command, unused_url: &str) {
    let store = agent_auth::CredentialStore::open_vault_only(dir.into());
    store.set("openai", "dummy-unused").unwrap();
    let parent = direct_output(
        cmd.args([
            "--model",
            "runpod/mock-model",
            "--role",
            "fast=openai/unused",
        ])
        .env("RUNPOD_API_KEY", "dummy-parent")
        .env("OPENAI_BASE_URL", unused_url),
    )
    .await;
    assert!(parent.status.success(), "{parent:?}");
    assert_eq!(parent.stdout, b"answer-3\n");

    let manifest: Value = serde_json::from_str(&stdout(isolated_bin(dir).current_dir(dir).args([
        "inspect",
        "1",
        "--journal",
        "direct.db",
        "--manifest",
        "--json",
    ])))
    .unwrap();
    assert_direct_redacted(&manifest.to_string());
    let agent = manifest["manifest"]["agent"].as_object().unwrap();
    for field in ["provenance", "routes", "activation"] {
        assert!(!agent.contains_key(field), "{field}");
    }
    // Only the parent has the loopback override (loopback permits keyless access).
    assert!(store.remove("openai").unwrap());
}

async fn assert_fast_key_required(cmd: &mut tokio::process::Command, prompt: &Path, edited: &str) {
    let fast = edited.replace(
        "return models.infer(",
        "return models.infer(models.get('fast'), ",
    );
    fs::write(prompt, fast).unwrap();
    let missing =
        direct_output(cmd.args(["--role", "fast=openai/unused", "--error-format", "json"])).await;
    assert_eq!(missing.status.code(), Some(3), "{missing:?}");
    let diagnostic: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(diagnostic["code"], "provider.auth_failed", "{diagnostic}");
    assert_eq!(
        diagnostic["facts"]["name"], "OPENAI_API_KEY",
        "{diagnostic}"
    );
}

fn direct_cli(dir: &Path, endpoint: &str, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::from(isolated_bin(dir));
    cmd.current_dir(dir)
        .env("RUNPOD_BASE_URL", endpoint)
        .args(args)
        .args(["--no-default-plugins", "--journal", "direct.db"])
        .args(["--trace", "direct.jsonl"]);
    cmd
}

async fn assert_vault_needed_only_for_live_work(
    dir: &Path,
    endpoint: &str,
    mut fork: tokio::process::Command,
) {
    let broken = TempDir::new().unwrap();
    fs::write(broken.path().join("credentials.vault.toml"), "[").unwrap();
    for args in [
        &["replay", "1", "--offline", "--role", "fast=openai/unused"][..],
        &["replay", "1"],
    ] {
        let mut cmd = direct_cli(dir, endpoint, args);
        let copy = direct_output(cmd.env("RUNVIL_CREDENTIALS_DIR", broken.path())).await;
        assert!(copy.status.success(), "{copy:?}");
        assert_eq!(copy.stdout, b"answer-3\n");
    }
    let blocked = direct_output(
        fork.env("RUNVIL_CREDENTIALS_DIR", broken.path())
            .args(["--error-format", "json"]),
    )
    .await;
    assert_eq!(blocked.status.code(), Some(3), "{blocked:?}");
    let diagnostic: Value = serde_json::from_slice(&blocked.stderr).unwrap();
    assert_eq!(diagnostic["code"], "auth.store_error", "{diagnostic}");
}

#[tokio::test]
async fn direct_replay_uses_current_model_endpoint_and_key_only_for_edited_suffix() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("direct.md");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = direct_server(Arc::clone(&requests));
    let endpoint = format!("http://{}/original/v1", server.addr());
    let cli = |args: &[&str]| direct_cli(dir, &endpoint, args);
    fs::write(&prompt, DIRECT_PROMPT).unwrap();
    record_direct_parent(
        dir,
        &mut cli(&["run", "direct.md"]),
        &format!("http://{}/unused/v1", server.addr()),
    )
    .await;
    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 3);
        for (request, text) in
            log.iter()
                .zip(["first", "second:answer-1", "original:answer-1:answer-2"])
        {
            assert_direct_chat(request, "original", "mock-model", "dummy-parent", text);
        }
    }

    // Without --prompt the archive must win even with the edited source on disk.
    let edited = DIRECT_PROMPT.replace("original:", "edited:");
    fs::write(&prompt, &edited).unwrap();
    let fork = || {
        let mut cmd = cli(&[
            "replay",
            "1",
            "--prompt",
            "direct.md",
            "--until-after",
            "Second",
        ]);
        cmd.env("RUNPOD_API_KEY", "dummy-rotated")
            .env("RUNVIL_MODEL", "runpod/mock-model");
        cmd
    };
    assert_vault_needed_only_for_live_work(dir, &endpoint, fork()).await;
    assert_eq!(requests.lock().unwrap().len(), 3);

    let text = "edited:answer-1:answer-2";
    for (count, path, model) in [(4, "original", "mock-model"), (5, "other", "current")] {
        let mut cmd = fork();
        if path == "other" {
            cmd.env(
                "RUNPOD_BASE_URL",
                format!("http://{}/other/v1", server.addr()),
            )
            .args(["--model", "runpod/current"]);
        }
        let child = direct_output(&mut cmd).await;
        assert!(child.status.success(), "{child:?}");
        assert_eq!(child.stdout, format!("answer-{count}\n").as_bytes());
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), count);
        assert_direct_chat(&log[count - 1], path, model, "dummy-rotated", text);
    }

    let replacements = Arc::new(Mutex::new(Vec::new()));
    let other = direct_server(Arc::clone(&replacements));
    let reroute = || {
        let mut cmd = fork();
        cmd.env(
            "OPENAI_BASE_URL",
            format!("http://{}/other/v1", other.addr()),
        )
        .env("OPENAI_API_KEY", "dummy-replacement")
        .args(["--role", "default=openai/replacement"]);
        cmd
    };
    let child = direct_output(&mut reroute()).await;
    assert!(child.status.success(), "{child:?}");
    assert_eq!(child.stdout, b"answer-1\n");
    {
        let log = replacements.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_direct_chat(&log[0], "other", "replacement", "dummy-replacement", text);
    }

    assert_fast_key_required(&mut fork(), &prompt, &edited).await;
    for changed in [
        edited.replace("second:", "diverged:"),
        edited.replace("get('default')", "get('default', {max_tokens = 32})"),
    ] {
        fs::write(&prompt, changed).unwrap();
        let diverged = direct_output(&mut reroute()).await;
        assert_eq!(diverged.status.code(), Some(1), "{diverged:?}");
        assert!(
            String::from_utf8_lossy(&diverged.stderr).contains("replay diverged at record"),
            "{diverged:?}"
        );
        assert_eq!(requests.lock().unwrap().len(), 5);
        assert_eq!(replacements.lock().unwrap().len(), 1);
    }
}
