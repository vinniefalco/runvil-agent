//! Integration tests for run recording, prefix replay, interactive stepping,
//! breakpoints, divergence handling, lock contention, and token usage inspection.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use harness_client::TokioTimer;
use runvil::{Harness, Host};
use runvil_journal::{Journal, Launch};
use runvil_types::OfflineBroker;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{
    MockBraveServer, MockHttpServer, MockOpenAi, bin, http_ok_response, isolated_bin,
    read_http_request,
};

const PIPELINE_PROMPT: &str = "\
---
name: pipeline
description: Four-step LLM pipeline
runvil: 0
---

## Step1

```lua
local r1 = models.infer('p1')
store.write('stage1.md', r1)
var.r1 = r1
```

## Step2

```lua
local r2 = models.infer('p2:' .. var.r1)
store.write('stage2.md', r2)
var.r2 = r2
```

## Step3

```lua
local r3 = models.infer('p3-old:' .. var.r2)
store.write('stage3.md', r3)
var.r3 = r3
```

## Step4

```lua
local r4 = models.infer('p4:' .. var.r3)
store.write('stage4.md', r4)
return store.read('stage1.md') .. '|' .. store.read('stage2.md') .. '|' .. store.read('stage3.md') .. '|' .. r4
```
";

const USAGE_FAN_PROMPT_V1: &str = "\
---
name: fan_eval
description: Fanout plus synthesis with deterministic token usage
runvil: 0
uses: [urls]
---

## Gather

```lua
local _ = urls.canonical('https://example.com/path')
local res = tasks.fanout('../Worker', {
  'usage:2000:500:300:100:arm-a',
  'usage:5000:1000:900:600:arm-b',
  'usage:3000:2500:200:50:arm-c',
})
local parts = {}
for i, r in ipairs(res) do
  parts[i] = r.text
end
var.gathered = table.concat(parts, '|')
```

## Synthesis

```lua
return models.infer('usage:8000:0:1600:1000:synth-v1')
```

## Worker

```lua
return models.infer(item)
```
";

#[test]
fn end_to_end_pipeline_stop_inspect_edit_and_prefix_replay_with_zero_llm_reexecution() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let journal = dir.join("runs.db");
    let prompt = dir.join("pipeline.md");
    let server = MockOpenAi::start();

    seed_pipeline_journal(dir, &journal, &prompt, &server);
    verify_prefix_replay(dir, &journal, &prompt, &server);

    server.stop();
}

#[test]
fn only_new_inference_needs_a_current_model_and_uses_the_current_endpoint() {
    let temp = TempDir::new().unwrap();
    let journal = temp.path().join("roles.db");
    let prompt = temp.path().join("pipeline.md");
    fs::write(&prompt, PIPELINE_PROMPT).unwrap();
    let server = MockOpenAi::start();
    let other = MockOpenAi::start();
    let parent = server
        .command(temp.path())
        .current_dir(temp.path())
        .arg(&prompt)
        .args(["--role", "default=openai/mock-model"])
        .arg("--no-default-plugins")
        .arg("--journal")
        .arg(&journal)
        .output()
        .unwrap();
    assert!(parent.status.success(), "{parent:?}");
    assert_eq!(server.chat_count(), 4);
    fs::rename(&prompt, temp.path().join("removed.md")).unwrap();
    let replay = || {
        let mut cmd = other.command(temp.path());
        cmd.current_dir(temp.path())
            .args(["replay", "1", "--journal"])
            .arg(&journal)
            .env("RUNVIL_INCLUDE_DIRS", temp.path().join("missing"));
        cmd
    };
    let suffix = ["--until-before", "Step4"];
    let missing = replay()
        .args(suffix)
        .args(["--error-format", "json"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(3), "{missing:?}");
    let error: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(error["code"], "provider.config", "{error}");
    let failed = inspect_rounds(temp.path(), "2", &["--usage"]);
    assert_eq!(failed["run"]["status"], "failed");
    assert_eq!(failed["usage"]["replayed_calls"], 3);
    let rounds = failed["rounds"]["records"].as_array().unwrap();
    assert_eq!(rounds.len(), 4);
    assert!(rounds[3].get("attribution").is_none());
    assert_eq!((server.chat_count(), other.chat_count()), (4, 0));

    let child = replay()
        .args(suffix)
        .env("RUNVIL_MODEL", "openai/mock-model")
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert_eq!(
        child.stdout,
        b"llm-1:p1|llm-2:p2:llm-1:p1|llm-3:p3-old:llm-2:p2:llm-1:p1|llm-1:p4:llm-3:p3-old:llm-2:p2:llm-1:p1\n"
    );
    let current = inspect_rounds(temp.path(), "3", &[]);
    assert_eq!(current["run"]["model"], "openai/mock-model");
    assert_eq!((server.chat_count(), other.chat_count()), (4, 1));

    fs::write(temp.path().join("credentials.vault.toml"), "[").unwrap();
    for selection in [
        &[][..],
        &["--offline", "--model", "openai/mock-model"],
        &["--role", "default=openai/different-model"],
    ] {
        let copied = replay().args(selection).output().unwrap();
        assert!(copied.status.success(), "{copied:?}");
        assert_eq!(copied.stdout, parent.stdout);
        assert_eq!((server.chat_count(), other.chat_count()), (4, 1));
    }
    server.stop();
    other.stop();
}

fn inspect_rounds(dir: &Path, run: &str, args: &[&str]) -> Value {
    let output = isolated_bin(dir)
        .current_dir(dir)
        .args([
            "inspect",
            run,
            "--journal",
            "roles.db",
            "--json",
            "--rounds",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

// Both arms have asked. Keep whichever answer arrived first, regardless of task order.
fn parallel_cut(parent: &Value) -> (u64, usize) {
    let rounds = parent["rounds"]["records"].as_array().unwrap();
    assert_eq!(rounds.len(), 2);
    let answers: Vec<_> = parent["effects"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["kind"] == "answer" && row["payload"].get("Chat").is_some())
        .collect();
    assert_eq!(answers.len(), 2);
    for row in rounds {
        assert!(row["seq"].as_u64().unwrap() < answers[0]["seq"].as_u64().unwrap());
        assert_eq!(
            row["attribution"],
            json!({
                "provider": "openai", "requested_model": "mock-model",
                "reported_model": "mock-model", "status": "answered"
            })
        );
    }
    let pending = answers[1];
    let index = rounds
        .iter()
        .position(|row| {
            row["task_id"] == pending["task_id"] && row["effect_id"] == pending["effect_id"]
        })
        .unwrap();
    (pending["seq"].as_u64().unwrap(), index)
}

fn assert_mixed_rounds(dir: &Path, parent: &Value, cut: u64, pending: usize) {
    let original = &parent["rounds"]["records"];
    let early = inspect_rounds(dir, "2", &["--at", &cut.to_string()]);
    let visible = &early["rounds"]["records"];
    assert_eq!(visible.as_array().unwrap().len(), 2);
    assert_eq!(visible[1 - pending], original[1 - pending]);
    assert!(visible[pending].get("attribution").is_none());

    let child = inspect_rounds(dir, "2", &["--usage"]);
    assert_eq!(child["run"]["replayed_records"], cut);
    assert_eq!(child["usage"]["replayed_calls"], 1);
    assert_eq!(child["usage"]["live_calls"], 1);
    let rows = &child["rounds"]["records"];
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[1 - pending], original[1 - pending]);
    let resumed = &rows[pending];
    assert_eq!(resumed["request"], original[pending]["request"]);
    assert_eq!(resumed["request"]["binding"]["id"]["name"], "mock-model");
    assert_eq!(
        resumed["attribution"],
        json!({
            "provider": "runpod", "requested_model": "current-fast",
            "reported_model": "served-revision", "status": "answered"
        })
    );
    let seq = resumed["seq"].to_string();
    let page = inspect_rounds(dir, "2", &["--from-seq", &seq, "--limit", "1"]);
    assert_eq!(page["rounds"]["records"], json!([resumed]));
    let copy = inspect_rounds(dir, "3", &[]);
    assert_eq!(copy["run"]["parent_run_id"], 2);
    assert_eq!(copy["rounds"]["records"], *rows);
    assert_eq!(
        inspect_rounds(dir, "1", &[])["rounds"]["records"],
        *original
    );
}

#[test]
fn only_the_unanswered_parallel_arm_uses_the_current_workspace_role() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("roles.md"),
        "---\nname: roles\ndescription: Parallel replies\nrunvil: 0\n---\n\n\
         ## Draft\n\n```lua\nlocal r = tasks.fanout('../Worker', {'left', 'right'})\n\
         return r[1].text .. '|' .. r[2].text\n```\n\n\
         ## Worker\n\n```lua\nreturn models.infer(models.get('fast'), item)\n```\n",
    )
    .unwrap();
    let config = dir.join("runvil.toml");
    let roles = "[models]\ndefault = 'openai/mock-model'\nfast = 'openai/mock-model'\n";
    fs::write(&config, roles).unwrap();
    let original = MockOpenAi::start();
    let (tx, requests) = mpsc::channel();
    let current = MockHttpServer::start(move |mut stream| {
        let (headers, body) = read_http_request(&mut stream).unwrap_or_default();
        tx.send((headers, body)).unwrap();
        let reply = json!({"model":"served-revision","choices":[{
            "index":0,"delta":{"content":"new-answer"},"finish_reason":"stop"
        }], "usage":crate::common::usage(10, 3)});
        let sse = format!("data: {reply}\n\ndata: [DONE]\n\n");
        let _ = stream.write_all(&http_ok_response("text/event-stream", &sse));
    });
    let run = |args: &[&str]| {
        original
            .command(dir)
            .current_dir(dir)
            .env("RUNPOD_BASE_URL", format!("http://{}/v1", current.addr()))
            .env("RUNPOD_API_KEY", "current-role-key")
            .args(args)
            .args([
                "--workspace",
                ".",
                "--no-default-plugins",
                "--journal",
                "roles.db",
            ])
            .output()
            .unwrap()
    };
    let first = run(&["run", "roles.md"]);
    assert!(first.status.success(), "{first:?}");
    assert_eq!(original.chat_count(), 2);
    assert_eq!(requests.try_iter().count(), 0);
    let parent = inspect_rounds(dir, "1", &["--effects"]);
    let (cut, pending) = parallel_cut(&parent);
    let changed = roles.replace("fast = 'openai/mock-model'", "fast = 'runpod/current-fast'");
    fs::write(&config, &changed).unwrap();
    let fork = ["replay", "1", "--until-record", &cut.to_string()];
    let child = run(&fork);
    assert!(child.status.success(), "{child:?}");
    let sent: Vec<_> = requests.try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].0.starts_with("POST /v1/chat/completions "));
    let body: Value = serde_json::from_slice(&sent[0].1).unwrap();
    assert_eq!(body["model"], "current-fast");
    let item = body["messages"][0]["content"].as_str().unwrap();
    assert!(matches!(item, "left" | "right"));
    let pending_seq = &parent["rounds"]["records"][pending]["seq"];
    let request = parent["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| &row["seq"] == pending_seq)
        .unwrap();
    assert!(
        request["payload"]["Chat"]["messages"]
            .to_string()
            .contains(item)
    );
    let before = String::from_utf8(first.stdout).unwrap();
    let replaced = before
        .trim()
        .split('|')
        .find(|text| text.ends_with(item))
        .unwrap();
    assert_eq!(
        child.stdout,
        before.replace(replaced, "new-answer").as_bytes()
    );

    fs::write(dir.join("credentials.vault.toml"), "[").unwrap();
    let copy = run(&["replay", "2"]);
    assert!(copy.status.success(), "{copy:?}");
    assert_eq!(copy.stdout, child.stdout);
    assert_mixed_rounds(dir, &parent, cut, pending);

    fs::write(&config, format!("{changed}[files]\nread = ['docs']\n")).unwrap();
    let denied = run(&["replay", "1", "--offline"]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("workspace permissions changed"));
    assert_eq!(original.chat_count(), 2);
    assert_eq!(requests.try_iter().count(), 0);
}

#[test]
fn failed_and_dropped_live_attempts_name_the_current_model_without_a_reported_name() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    fs::write(dir.join("pipeline.md"), PIPELINE_PROMPT).unwrap();
    let original = MockOpenAi::start();
    let first = original
        .command(dir)
        .current_dir(dir)
        .args(["run", "pipeline.md", "--model", "openai/mock-model"])
        .args(["--no-default-plugins", "--journal", "roles.db"])
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    assert_eq!(original.chat_count(), 4);

    for (run, status, exit) in [("2", "failed", 3), ("3", "dropped", 4)] {
        let (tx, requests) = mpsc::channel();
        let current = MockHttpServer::start(move |mut stream| {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let (headers, body) = read_http_request(&mut stream).unwrap_or_default();
            tx.send((headers, body)).unwrap();
            if status == "failed" {
                let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 11\r\nConnection: close\r\n\r\nsecret-echo");
            } else {
                // Hold this request until the CLI cancels it and closes the connection.
                let _ = stream.read_exact(&mut [0]);
            }
        });
        let mut cmd = isolated_bin(dir);
        cmd.current_dir(dir)
            .env("OPENAI_BASE_URL", format!("http://{}/v1", current.addr()))
            .env("OPENAI_API_KEY", "secret-echo")
            .args([
                "replay",
                "1",
                "--until-before",
                "Step4",
                "--model",
                "openai/replacement",
            ])
            .args(["--journal", "roles.db", "--error-format", "json"]);
        if status == "dropped" {
            cmd.args(["--timeout", "2"]);
        }
        let result = cmd.output().unwrap();
        assert_eq!(result.status.code(), Some(exit), "{result:?}");
        assert!(!String::from_utf8_lossy(&result.stderr).contains("secret-echo"));
        let diagnostic: Value = serde_json::from_slice(&result.stderr).unwrap();
        let code = if status == "failed" {
            "provider.auth_failed"
        } else {
            "run.timeout"
        };
        assert_eq!(diagnostic["code"], code, "{diagnostic}");
        let sent: Vec<_> = requests.try_iter().collect();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0.starts_with("POST /v1/chat/completions "));
        let body: Value = serde_json::from_slice(&sent[0].1).unwrap();
        assert_eq!(body["model"], "replacement");
        assert_eq!(
            body["messages"][0]["content"],
            "p4:llm-3:p3-old:llm-2:p2:llm-1:p1"
        );
        let view = inspect_rounds(dir, run, &["--tail", "1"]);
        assert!(!view.to_string().contains("secret-echo"));
        assert_eq!(
            view["rounds"]["records"][0]["attribution"],
            json!({
                "provider": "openai", "requested_model": "replacement", "status": status
            })
        );
        assert_eq!(original.chat_count(), 4);
    }
}

const BRAVE_PATH: &str = "private-brave-deployment-canary";
const ORIGINAL_KEY: &str = "BSA-original-brave-canary";
const ROTATED_KEY: &str = "BSA-rotated-brave-canary";

fn assert_brave_redacted(text: &str) {
    for canary in [ORIGINAL_KEY, ROTATED_KEY, BRAVE_PATH] {
        assert!(!text.contains(canary), "leaked {canary}");
    }
}

fn brave_recorder(tx: mpsc::Sender<String>) -> MockHttpServer {
    MockHttpServer::start(move |mut stream| {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (headers, _) = read_http_request(&mut stream).unwrap_or_default();
        tx.send(headers).unwrap();
        let body = r#"{"web":{"results":[]}}"#;
        let _ = stream.write_all(&http_ok_response("application/json", body));
    })
}

fn assert_brave_requests(requests: &mpsc::Receiver<String>, expected: &[(&str, &str)]) {
    let sent: Vec<_> = requests.try_iter().collect();
    assert_eq!(sent.len(), expected.len());
    for (headers, &(query, key)) in sent.iter().zip(expected) {
        let line = headers.lines().next().unwrap();
        assert!(line.starts_with(&format!("GET /{BRAVE_PATH}/web/search?")));
        assert!(line.contains(&format!("q={query}")));
        let token = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("x-subscription-token")
                .then(|| value.trim())
        });
        assert_eq!(token, Some(key));
    }
}

#[tokio::test]
async fn an_interrupted_inference_can_continue_to_a_new_search_after_offline_startup() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("interrupted.md"),
        "---\nname: interrupted\ndescription: Continue after interruption\nrunvil: 0\nuses: [web]\n---\n\n\
         ## Run\n\n```lua\nlocal answer = models.infer('one')\n\
         return answer .. ':' .. json.decode(tools.call('web/search', {query = 'next'})).query\n```\n",
    ).unwrap();
    let (tx, pending) = mpsc::channel();
    let stalled = MockHttpServer::start(move |mut stream| {
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        if read_http_request(&mut stream).is_some() {
            tx.send(()).unwrap();
            let _ = stream.read_exact(&mut [0]);
        }
    });
    let args = [
        "--journal",
        "resume.db",
        "--no-user-plugins",
        "--no-system-plugins",
    ];
    let mut parent = isolated_bin(dir)
        .current_dir(dir)
        .env("OPENAI_BASE_URL", format!("http://{}/v1", stalled.addr()))
        .args(["run", "interrupted.md", "--model", "openai/original"])
        .args(args)
        .spawn()
        .unwrap();
    // Interrupt only this test's CLI after it durably recorded the request.
    let received = pending.recv_timeout(Duration::from_secs(15));
    let _ = parent.kill();
    parent.wait().unwrap();
    received.unwrap();
    stalled.stop();
    {
        let journal = Journal::open_existing(&dir.join("resume.db"))
            .await
            .unwrap()
            .unwrap();
        let (id, _) = journal.unfinished().await.unwrap().unwrap();
        journal.abandon(id, "interrupted").await.unwrap();
    }
    let model = MockOpenAi::start();
    let (tx, searches) = mpsc::channel();
    let brave = brave_recorder(tx);
    let replay = |id: &str| {
        model
            .command(dir)
            .current_dir(dir)
            .env(
                "BRAVE_SEARCH_BASE_URL",
                format!("http://{}/{BRAVE_PATH}", brave.addr()),
            )
            .env("BRAVE_API_KEY", ROTATED_KEY)
            .args(["replay", id, "--model", "openai/mock-model"])
            .args(args)
            .output()
            .unwrap()
    };
    let child = replay("1");
    assert_brave_redacted(&String::from_utf8_lossy(&child.stderr));
    assert!(child.status.success(), "{child:?}");
    assert_eq!(child.stdout, b"llm-1:one:next\n");
    assert_eq!(model.chat_count(), 1);
    assert_brave_requests(&searches, &[("next", ROTATED_KEY)]);
    let copy = replay("2");
    assert!(copy.status.success(), "{copy:?}");
    assert_eq!(copy.stdout, child.stdout);
    assert_eq!(model.chat_count(), 1);
    assert_brave_requests(&searches, &[]);
}

#[tokio::test]
async fn direct_brave_replay_defers_credentials_and_uses_runtime_rate() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("brave.md"),
        "---\nname: brave\ndescription: Replay direct search\nrunvil: 0\nuses: [web]\n---\n\n\
         ## Saved\n\n```lua\nvar.first = json.decode(tools.call('web/search', {query = 'first'})).query\n```\n\n\
         ## Suffix\n\n```lua\nreturn var.first .. ':' .. json.decode(tools.call('web/search', {query = 'second'})).query\n```\n",
    ).unwrap();
    let (tx, requests) = mpsc::channel();
    let server = brave_recorder(tx);
    let origin = format!("http://{}", server.addr());
    let endpoint = format!("{origin}/{BRAVE_PATH}");
    let run = |args: &[&str], vault: &Path, url: &str, error: Option<&str>| {
        let output = isolated_bin(vault)
            .current_dir(dir)
            .env("BRAVE_SEARCH_BASE_URL", url)
            .env("OPENAI_BASE_URL", format!("{origin}/unused/v1"))
            .env("RUNVIL_SEARCH_RPS", "2")
            .args(args)
            .args(["--no-user-plugins", "--no-system-plugins"])
            .args(["--error-format", "json"])
            .args(["--journal", "brave.db", "--trace", "trace.jsonl"])
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_brave_redacted(&stderr);
        assert_eq!(output.status.success(), error.is_none(), "{stderr}");
        if let Some(code) = error {
            let diagnostic: Value = serde_json::from_str(&stderr).unwrap();
            assert_eq!(diagnostic["code"], code, "{stderr}");
        } else {
            assert_eq!(output.stdout, b"first:second\n");
        }
        let trace = fs::read_to_string(dir.join("trace.jsonl")).unwrap();
        assert!(trace.contains("run_end"));
        assert_brave_redacted(&trace);
    };

    let store = agent_auth::CredentialStore::open_vault_only(dir.into());
    store.set("brave", ORIGINAL_KEY).unwrap();
    let record = ["run", "brave.md", "--model=openai/unused", "--search-rps=5"];
    run(&record, dir, &endpoint, None);
    assert_brave_requests(
        &requests,
        &[("first", ORIGINAL_KEY), ("second", ORIGINAL_KEY)],
    );

    let broken = TempDir::new().unwrap();
    fs::write(broken.path().join("credentials.vault.toml"), "[").unwrap();
    run(&["replay", "1"], broken.path(), &endpoint, None);
    assert_brave_requests(&requests, &[]);

    let suffix = ["replay", "1", "--until-before", "Suffix"];
    store.set("brave", ROTATED_KEY).unwrap();
    let (tx, current_requests) = mpsc::channel();
    let current = brave_recorder(tx);
    let changed = format!("http://{}/{BRAVE_PATH}", current.addr());
    let overridden = [&suffix[..], &["--search-rps=8"]].concat();
    for args in [&suffix[..], &overridden] {
        run(args, dir, &changed, None);
        assert_brave_requests(&current_requests, &[("second", ROTATED_KEY)]);
        assert_brave_requests(&requests, &[]);
    }
    run(&suffix, broken.path(), &changed, Some("auth.store_error"));
    assert_brave_requests(&current_requests, &[]);
    assert_brave_requests(&requests, &[]);

    let journal = Journal::open_existing(&dir.join("brave.db"))
        .await
        .unwrap()
        .unwrap();
    for run in journal.runs().await.unwrap() {
        let manifest = journal.manifest(run.id).await.unwrap().unwrap();
        assert_brave_redacted(&manifest.to_string());
        assert_brave_redacted(run.result.as_deref().unwrap_or_default());
        let agent = manifest["agent"].as_object().unwrap();
        for field in ["provenance", "routes", "activation"] {
            assert!(!agent.contains_key(field), "{field}");
        }
        assert!(!manifest.to_string().contains("search_rps"));
    }
}

#[test]
fn replay_guards_model_and_web_calls_and_does_not_repeat_writes() {
    let temp = TempDir::new().unwrap();
    let prompt = temp.path().join("guard.md");
    let marker = temp.path().join("marker.txt");
    fs::write(
        &prompt,
        "\
---\nname: guard\ndescription: Test replay dispatch\nrunvil: 0\nuses: [std, web]\n---\n\n\
## Saved\n\n```lua\n\
tools.call('std/write', {path = '/marker.txt', contents = 'initial'})\n\
var.first = json.decode(tools.call('web/search', {query = 'first'})).query\n\
var.answer = models.infer(models.get('fast'), 'one')\n\
```\n\n\
## Suffix\n\n```lua\n\
local second = json.decode(tools.call('web/search', {query = 'second'})).query\n\
local next = models.infer(models.get('default'), 'two')\n\
return var.first .. ':' .. var.answer .. ':' .. second .. ':' .. next\n\
```\n",
    )
    .unwrap();
    let provider = MockOpenAi::start();
    let brave = MockBraveServer::start();
    let command = |args: &[&str]| {
        let mut cmd = provider.command(temp.path());
        cmd.current_dir(temp.path())
            .env("BRAVE_SEARCH_BASE_URL", brave.base_url())
            .env("BRAVE_API_KEY", ORIGINAL_KEY)
            .args(args)
            .args(["--journal", "guard.db", "--workdir", "."]);
        cmd
    };
    let parent = command(&[
        "run",
        "guard.md",
        "--model",
        "openai/mock-model",
        "--role",
        "fast=openai/mock-model",
        "--search-rps",
        "20",
        "--no-user-plugins",
        "--no-system-plugins",
    ])
    .output()
    .unwrap();
    assert!(parent.status.success(), "{parent:?}");
    assert_eq!(parent.stdout, b"first:llm-1:one:second:llm-2:two\n");
    assert_eq!((brave.search_count(), provider.chat_count()), (2, 2));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "initial");
    fs::write(&marker, "outside").unwrap();
    fs::rename(prompt, temp.path().join("moved.md")).unwrap();
    let suffix = command(&["replay", "1", "--until-before", "Suffix"])
        .args(["--model", "openai/mock-model"])
        .output()
        .unwrap();
    assert!(suffix.status.success(), "{suffix:?}");
    assert_eq!(suffix.stdout, b"first:llm-1:one:second:llm-3:two\n");
    assert_eq!((brave.search_count(), provider.chat_count()), (3, 3));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "outside");

    let source = fs::read_to_string(temp.path().join("moved.md")).unwrap();
    fs::write(
        temp.path().join("guard.md"),
        source.replace("'first'", "'changed'"),
    )
    .unwrap();
    let diverged = command(&["replay", "1", "--until-before", "Suffix"])
        .args(["--prompt", "guard.md", "--model", "openai/mock-model"])
        .output()
        .unwrap();
    assert_eq!(diverged.status.code(), Some(1), "{diverged:?}");
    assert!(String::from_utf8_lossy(&diverged.stderr).contains("replay diverged at record"));
    assert_eq!((brave.search_count(), provider.chat_count()), (3, 3));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "outside");
    fs::write(temp.path().join("credentials.vault.toml"), "[").unwrap();
    for args in [&["replay", "2", "--offline"][..], &["replay", "2"]] {
        let copy = command(args).output().unwrap();
        assert!(copy.status.success(), "{copy:?}");
        assert_eq!(copy.stdout, suffix.stdout);
    }
    let denied = command(&["replay", "1", "--offline", "--until-before", "Suffix"])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert_eq!((brave.search_count(), provider.chat_count()), (3, 3));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "outside");
    provider.stop();
    brave.stop();
}

fn seed_pipeline_journal(dir: &Path, journal: &Path, prompt: &Path, server: &MockOpenAi) {
    let first_snap = dir.join("snap_one");
    fs::write(prompt, PIPELINE_PROMPT).unwrap();

    // Run through Step3 and pause before Step4, dumping store files.
    let first_run = server
        .command(dir)
        .arg(prompt)
        .args(["--model", "openai/mock-model"])
        .arg("--journal")
        .arg(journal)
        .arg("--stop-after")
        .arg("Step3")
        .arg("--dump-store")
        .arg(&first_snap)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let first_err = String::from_utf8(first_run.stderr).unwrap();
    assert_eq!(first_run.status.code(), Some(0), "{first_err}");
    assert!(first_err.contains("paused: run 1"), "{first_err}");
    assert!(first_err.contains("Step3"), "{first_err}");
    assert_eq!(server.chat_count(), 3);
    assert_eq!(
        fs::read_to_string(first_snap.join("store/0/stage1.md")).unwrap(),
        "llm-1:p1"
    );
    assert_eq!(
        fs::read_to_string(first_snap.join("store/0/stage2.md")).unwrap(),
        "llm-2:p2:llm-1:p1"
    );
    assert_eq!(
        fs::read_to_string(first_snap.join("store/0/stage3.md")).unwrap(),
        "llm-3:p3-old:llm-2:p2:llm-1:p1"
    );
    assert!(!first_snap.join("store/0/stage4.md").exists());

    // Inspect run 1 in JSON mode with timeline, events, effects, and store contents.
    let inspected = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(journal)
        .arg("--events")
        .arg("--effects")
        .arg("--store")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(inspected.status.code(), Some(0));
    let info =
        serde_json::from_str::<Value>(&String::from_utf8(inspected.stdout).unwrap()).unwrap();
    assert_eq!(info["run"]["status"], json!("paused"));
    assert_cutoff_help(&info);
    assert_eq!(info["stores"]["0"]["stage1.md"]["text"], json!("llm-1:p1"));
    assert!(!info["events"].as_array().unwrap().is_empty());
    assert!(!info["effects"].as_array().unwrap().is_empty());
}

fn assert_cutoff_help(info: &Value) {
    let field = "run.paused_at_seq";
    assert!(info["run"]["paused_at_seq"].is_u64());
    for args in [
        &["--help-model"][..],
        &["doc", "cli"],
        &["inspect", "--help"],
    ] {
        let help = bin().args(args).output().unwrap();
        assert!(help.status.success());
        assert!(
            String::from_utf8(help.stdout).unwrap().contains(field),
            "{args:?} should identify {field} in inspection JSON"
        );
    }
}

fn verify_prefix_replay(dir: &Path, journal: &Path, prompt: &Path, server: &MockOpenAi) {
    let replay_snap = dir.join("snap_two");
    let edited_prompt = PIPELINE_PROMPT.replace("p3-old:", "p3-FIXED:");
    fs::write(prompt, edited_prompt).unwrap();
    server.reset_chat_count();

    // Replay run 1 through Step2 and execute edited Step3 plus Step4 live.
    let replay_run = server
        .command(dir)
        .arg("replay")
        .arg("1")
        .arg("--prompt")
        .arg(prompt)
        .arg("--journal")
        .arg(journal)
        .arg("--until-after")
        .arg("Step2")
        .args(["--model", "openai/mock-model"])
        .arg("--dump-store")
        .arg(&replay_snap)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let replay_stdout = String::from_utf8(replay_run.stdout).unwrap();
    let replay_stderr = String::from_utf8(replay_run.stderr).unwrap();
    assert_eq!(replay_run.status.code(), Some(0), "{replay_stderr}");
    // Only Step3 (edited) and Step4 hit the live provider.
    assert_eq!(server.chat_count(), 2);
    assert_eq!(
        replay_stdout.trim(),
        "llm-1:p1|llm-2:p2:llm-1:p1|llm-1:p3-FIXED:llm-2:p2:llm-1:p1|llm-2:p4:llm-1:p3-FIXED:llm-2:p2:llm-1:p1"
    );
    assert_eq!(
        fs::read_to_string(replay_snap.join("store/0/stage3.md")).unwrap(),
        "llm-1:p3-FIXED:llm-2:p2:llm-1:p1"
    );
    assert!(replay_snap.join("store/0/stage4.md").exists());

    let listed_runs = bin()
        .arg("runs")
        .arg("--journal")
        .arg(journal)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(listed_runs.status.code(), Some(0));
    let listed =
        serde_json::from_str::<Value>(&String::from_utf8(listed_runs.stdout).unwrap()).unwrap();
    let arr = listed.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["status"], json!("paused"));
    assert_eq!(arr[1]["status"], json!("completed"));
    assert_eq!(arr[1]["parent_run_id"], json!(1));
    assert!(arr[1]["replayed_records"].as_u64().unwrap() > 0);
}

#[test]
fn end_to_end_step_and_continue_loop_across_processes() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let journal = dir.join("step.db");
    let snap = dir.join("snap");
    let prompt = dir.join("steps.md");

    let workdir = dir.join("work");
    fs::create_dir_all(&workdir).unwrap();
    fs::write(workdir.join("one.txt"), "one").unwrap();
    fs::write(workdir.join("two.txt"), "two").unwrap();
    fs::write(
        &prompt,
        "---\nname: steps\ndescription: Multi-step offline with std plugin\nrunvil: 0\nuses: [std]\n---\n\n\
         ## Step1\n\n```lua\nlocal a = tools.call('std/read', { path = '/one.txt' })\nstore.write('a.md', a)\nvar.a = a\n```\n\n\
         ## Step2\n\n```lua\nlocal b = tools.call('std/read', { path = '/two.txt' })\nstore.write('b.md', var.a .. '+' .. b)\nvar.b = store.read('b.md')\n```\n\n\
         ## Step3\n\n```lua\nstore.write('c.md', var.b .. '+three')\nreturn store.read('c.md')\n```\n",
    )
    .unwrap();

    // Step first section only.
    let first_step = bin()
        .arg("run")
        .arg(&prompt)
        .arg("--offline")
        .arg("--workdir")
        .arg(&workdir)
        .arg("--journal")
        .arg(&journal)
        .arg("--step-section")
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let first_err = String::from_utf8(first_step.stderr).unwrap();
    assert_eq!(first_step.status.code(), Some(0), "{first_err}");
    assert!(first_err.contains("paused: run 1"), "{first_err}");
    assert!(first_err.contains("Step1"), "{first_err}");

    // Step one more section (Step2).
    let second_step = bin()
        .arg("step")
        .arg("1")
        .arg("--offline")
        .arg("--workdir")
        .arg(&workdir)
        .arg("--journal")
        .arg(&journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let second_err = String::from_utf8(second_step.stderr).unwrap();
    assert_eq!(second_step.status.code(), Some(0), "{second_err}");
    assert!(
        second_err.contains("paused: run 2 (parent 1"),
        "{second_err}"
    );
    assert!(second_err.contains("Step2"), "{second_err}");

    // Continue to completion and dump store.
    let final_continue = bin()
        .arg("continue")
        .arg("2")
        .arg("--offline")
        .arg("--workdir")
        .arg(&workdir)
        .arg("--journal")
        .arg(&journal)
        .arg("--dump-store")
        .arg(&snap)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let final_out = String::from_utf8(final_continue.stdout).unwrap();
    let final_err = String::from_utf8(final_continue.stderr).unwrap();
    assert_eq!(final_continue.status.code(), Some(0), "{final_err}");
    assert!(final_out.contains("one"), "{final_out}");
    assert!(final_out.contains("two"), "{final_out}");
    assert!(final_out.contains("three"), "{final_out}");
    assert!(snap.join("store/0/a.md").exists());
    assert!(snap.join("store/0/b.md").exists());
    assert!(snap.join("store/0/c.md").exists());
}

#[test]
fn end_to_end_fanout_task_breakpoint_and_time_travel_inspect() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let journal = dir.join("fanout.db");
    let prompt = dir.join("fan.md");

    fs::write(
        &prompt,
        "---\nname: fan\ndescription: Fanout breakpoint\nrunvil: 0\n---\n\n\
         ## Main\n\n```lua\nstore.write('before.md', 'ready')\nlocal res = tasks.fanout('../Worker', { 'x', 'y', 'z' })\nreturn tostring(#res)\n```\n\n\
         ## Worker\n\n```lua\nstore.write('item_' .. tostring(sys.index) .. '.md', item)\nreturn item\n```\n",
    )
    .unwrap();

    let paused_out = bin()
        .arg(&prompt)
        .arg("--offline")
        .arg("--journal")
        .arg(&journal)
        .arg("--stop-before")
        .arg("Worker")
        .arg("--task")
        .arg("0.1")
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let stderr = String::from_utf8(paused_out.stderr).unwrap();
    assert_eq!(paused_out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("paused: run 1"), "{stderr}");
    assert!(stderr.contains("0.1"), "{stderr}");

    // Inspect filtered strictly to task 0.1.
    let task_view = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(&journal)
        .arg("--task")
        .arg("0.1")
        .arg("--events")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(task_view.status.code(), Some(0));
    let task_json =
        serde_json::from_str::<Value>(&String::from_utf8(task_view.stdout).unwrap()).unwrap();
    let events = task_json["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events.iter().all(|ev| ev["task_id"] == json!("0.1")));

    // Time-travel inspect at record 1 (before before.md was written) has an empty store.
    let early = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(&journal)
        .arg("--at")
        .arg("1")
        .arg("--store")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(early.status.code(), Some(0));
    let early_json =
        serde_json::from_str::<Value>(&String::from_utf8(early.stdout).unwrap()).unwrap();
    assert!(early_json["stores"].as_object().unwrap().is_empty());

    // Text inspect also succeeds cleanly.
    let text_view = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(&journal)
        .output()
        .unwrap();
    assert_eq!(text_view.status.code(), Some(0));
    let text = String::from_utf8(text_view.stdout).unwrap();
    assert!(text.contains("run 1 [paused]"), "{text}");
    assert!(text.contains("before.md"), "{text}");
}

#[test]
fn diverged_replay_marks_child_failed_and_allows_immediate_subsequent_run() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let journal = dir.join("runs.db");
    let prompt = dir.join("pipe.md");

    fs::write(
        &prompt,
        "---\nname: pipe\ndescription: Two-step pipeline\nrunvil: 0\n---\n\n\
         ## Step1\n\n```lua\nstore.write('s1.md', 'orig-1')\n```\n\n\
         ## Step2\n\n```lua\nstore.write('s2.md', 'orig-2')\nreturn store.read('s1.md') .. '+' .. store.read('s2.md')\n```\n",
    )
    .unwrap();

    let first_run = bin()
        .arg(&prompt)
        .arg("--offline")
        .arg("--journal")
        .arg(&journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let first_err = String::from_utf8(first_run.stderr).unwrap();
    assert_eq!(first_run.status.code(), Some(0), "{first_err}");
    assert_eq!(
        String::from_utf8(first_run.stdout).unwrap(),
        "orig-1+orig-2\n"
    );
    assert!(first_err.contains("recorded: run 1"), "{first_err}");

    // Edit Step1 prior to the Step1 replay cutoff so replay diverges.
    fs::write(
        &prompt,
        "---\nname: pipe\ndescription: Two-step pipeline\nrunvil: 0\n---\n\n\
         ## Step1\n\n```lua\nstore.write('s1.md', 'edited-1')\n```\n\n\
         ## Step2\n\n```lua\nstore.write('s2.md', 'orig-2')\nreturn store.read('s1.md') .. '+' .. store.read('s2.md')\n```\n",
    )
    .unwrap();

    let diverged = bin()
        .arg("replay")
        .arg("1")
        .arg("--prompt")
        .arg(&prompt)
        .arg("--until-after")
        .arg("Step1")
        .arg("--offline")
        .arg("--journal")
        .arg(&journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let div_stderr = String::from_utf8(diverged.stderr).unwrap();
    assert_eq!(diverged.status.code(), Some(1), "{div_stderr}");
    assert!(
        div_stderr.contains("replay diverged at record"),
        "{div_stderr}"
    );

    assert_fresh_run_after_divergence(&prompt, &journal);
}

fn assert_fresh_run_after_divergence(prompt: &Path, journal: &Path) {
    let runs_after_div = bin()
        .arg("runs")
        .arg("--journal")
        .arg(journal)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(runs_after_div.status.code(), Some(0));
    let listed =
        serde_json::from_str::<Value>(&String::from_utf8(runs_after_div.stdout).unwrap()).unwrap();
    let arr = listed.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["run_id"], json!(1));
    assert_eq!(arr[0]["status"], json!("completed"));
    assert_eq!(arr[1]["run_id"], json!(2));
    assert_eq!(arr[1]["parent_run_id"], json!(1));
    assert_eq!(arr[1]["status"], json!("failed"));
    assert!(arr[1]["ended_at_ms"].is_i64());
    assert!(
        arr[1]["result"]
            .as_str()
            .unwrap()
            .contains("replay diverged"),
        "{}",
        arr[1]
    );

    // A fresh run on the same journal file succeeds cleanly.
    let fresh_run = bin()
        .arg(prompt)
        .arg("--offline")
        .arg("--journal")
        .arg(journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let fresh_err = String::from_utf8(fresh_run.stderr).unwrap();
    assert_eq!(fresh_run.status.code(), Some(0), "{fresh_err}");
    assert_eq!(
        String::from_utf8(fresh_run.stdout).unwrap(),
        "edited-1+orig-2\n"
    );
    assert!(!fresh_err.contains("warning:"), "{fresh_err}");
    assert!(fresh_err.contains("recorded: run 3"), "{fresh_err}");

    let final_runs = bin()
        .arg("runs")
        .arg("--journal")
        .arg(journal)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(final_runs.status.code(), Some(0));
    let final_doc =
        serde_json::from_str::<Value>(&String::from_utf8(final_runs.stdout).unwrap()).unwrap();
    let final_arr = final_doc.as_array().unwrap();
    assert_eq!(final_arr.len(), 3);
    assert_eq!(final_arr[2]["run_id"], json!(3));
    assert_eq!(final_arr[2]["status"], json!("completed"));
}

#[test]
fn stale_unfinished_run_and_forced_timeout_keep_journal_ready_while_live_lock_surfaces_in_use() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let journal = dir.join("heal.db");
    let ok_prompt = dir.join("ok.md");
    let slow_prompt = dir.join("slow.md");

    fs::write(
        &ok_prompt,
        "---\nname: ok\ndescription: Quick offline prompt\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'recovered-ok'\n```\n",
    )
    .unwrap();
    fs::write(
        &slow_prompt,
        "---\nname: slow\ndescription: Forced timeout prompt\nrunvil: 0\n---\n\n## Run\n\n```lua\nlocal t = tasks.spawn('Wait')\ntasks.join_any({ t }, { timeout = 5 })\ntasks.cancel(t)\nreturn 'done'\n```\n\n### Wait\n\n```lua\nreturn tasks.receive()\n```\n",
    )
    .unwrap();

    park_unfinished_run(&journal, &ok_prompt);
    assert_stale_heal_and_timeout_recovery(&journal, &ok_prompt, &slow_prompt);
}

fn park_unfinished_run(journal: &Path, ok_prompt: &Path) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let opened = Journal::open(journal).await.unwrap();
        let session = opened.start(Launch {
            prompt: String::from("park.md"),
            args: String::from("{}"),
            model: None,
        });
        let finder: Arc<dyn runvil::PromptFinder> = Arc::new(|_: &str| {
            Ok(String::from(
                "---\nname: park\ndescription: Park\nrunvil: 0\n---\n\n## Wait\n\n```lua\nreturn tasks.receive()\n```\n",
            ))
        });
        let setup = session.setup(Arc::new(OfflineBroker), Arc::new(TokioTimer));
        let host = Host::builder(finder).build();
        let parsed_prompt = host.parse("park.md").unwrap();
        let harness = Harness::new(host, parsed_prompt, setup);
        let mut run_future = Box::pin(harness.run());

        tokio::select! {
            _ = &mut run_future => panic!("parked prompt should stay parked on tasks.receive()"),
            () = async {
                while session.run_id().is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }

        // Active live session holds the journal lock file, so concurrent run surfaces journal.in_use.
        let contended = bin()
            .arg(ok_prompt)
            .arg("--offline")
            .arg("--journal")
            .arg(journal)
            .arg("--no-user-plugins")
            .arg("--no-system-plugins")
            .arg("--error-format")
            .arg("json")
            .output()
            .unwrap();
        assert_eq!(contended.status.code(), Some(1));
        let contended_diag =
            serde_json::from_str::<Value>(&String::from_utf8(contended.stderr).unwrap()).unwrap();
        assert_eq!(contended_diag["code"], json!("journal.in_use"));
        assert!(
            contended_diag["message"]
                .as_str()
                .unwrap()
                .contains("another session writes to this journal"),
            "{contended_diag}"
        );

        // Dropping run_future releases the lock file while keeping run 1 in running state.
        drop(run_future);
    });
}

fn assert_stale_heal_and_timeout_recovery(journal: &Path, ok_prompt: &Path, slow_prompt: &Path) {
    let stale_runs = bin()
        .arg("runs")
        .arg("--journal")
        .arg(journal)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(stale_runs.status.code(), Some(0));
    let stale_doc =
        serde_json::from_str::<Value>(&String::from_utf8(stale_runs.stdout).unwrap()).unwrap();
    let stale_arr = stale_doc.as_array().unwrap();
    assert_eq!(stale_arr.len(), 1);
    assert_eq!(stale_arr[0]["status"], json!("running"));

    // Next run abandons stale run 1 with a stderr warning and records run 2 cleanly.
    let healed = bin()
        .arg(ok_prompt)
        .arg("--offline")
        .arg("--journal")
        .arg(journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let healed_err = String::from_utf8(healed.stderr).unwrap();
    assert_eq!(healed.status.code(), Some(0), "{healed_err}");
    assert_eq!(String::from_utf8(healed.stdout).unwrap(), "recovered-ok\n");
    assert!(
        healed_err
            .contains("warning: abandoned unfinished run 1 from a prior interrupted invocation"),
        "{healed_err}"
    );
    assert!(healed_err.contains("recorded: run 2"), "{healed_err}");

    // Forced wall-clock timeout on the journal marks run 3 ended so run 4 starts cleanly.
    let timed_out = bin()
        .arg(slow_prompt)
        .arg("--offline")
        .arg("--timeout")
        .arg("1")
        .arg("--journal")
        .arg(journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(timed_out.status.code(), Some(4));
    let timeout_diag =
        serde_json::from_str::<Value>(&String::from_utf8(timed_out.stderr).unwrap()).unwrap();
    assert_eq!(timeout_diag["code"], json!("run.timeout"));

    let fourth_run = bin()
        .arg(ok_prompt)
        .arg("--offline")
        .arg("--journal")
        .arg(journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let fourth_err = String::from_utf8(fourth_run.stderr).unwrap();
    assert_eq!(fourth_run.status.code(), Some(0), "{fourth_err}");
    assert!(!fourth_err.contains("warning:"), "{fourth_err}");
    assert!(fourth_err.contains("recorded: run 4"), "{fourth_err}");

    let final_runs = bin()
        .arg("runs")
        .arg("--journal")
        .arg(journal)
        .arg("--json")
        .output()
        .unwrap();
    let final_doc =
        serde_json::from_str::<Value>(&String::from_utf8(final_runs.stdout).unwrap()).unwrap();
    let final_arr = final_doc.as_array().unwrap();
    assert_eq!(final_arr.len(), 4);
    assert_eq!(final_arr[0]["status"], json!("failed"));
    assert_eq!(final_arr[1]["status"], json!("completed"));
    assert!(matches!(
        final_arr[2]["status"].as_str(),
        Some("failed" | "canceled")
    ));
    assert!(final_arr[2]["ended_at_ms"].is_i64());
    assert_eq!(final_arr[3]["status"], json!("completed"));
}

#[test]
fn inspect_usage_top_diff_effects_metrics_and_recorded_footer_end_to_end() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let journal = dir.join("usage.db");
    let prompt = dir.join("fan_eval.md");
    let server = MockOpenAi::start();

    seed_usage_runs(dir, &journal, &prompt, &server);
    assert_inspect_diff_json(&journal);

    server.stop();
}

fn seed_usage_runs(dir: &Path, journal: &Path, prompt: &Path, server: &MockOpenAi) {
    fs::write(prompt, USAGE_FAN_PROMPT_V1).unwrap();

    // Run 1: 3 Worker arms + 1 Synthesis = 4 calls.
    let first_run = server
        .command(dir)
        .arg(prompt)
        .args(["--model", "openai/mock-model"])
        .arg("--journal")
        .arg(journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let first_err = String::from_utf8(first_run.stderr).unwrap();
    assert_eq!(first_run.status.code(), Some(0), "{first_err}");
    assert!(
        first_err.contains(
            "recorded: run 1 (4 calls, 14,000 uncached + 4,000 cached in [22.2%], 3,000 out [1,750 reasoning],"
        ),
        "{first_err}"
    );

    assert_run_one_inspect_views(journal);

    // Edit Synthesis to cut uncached prompt tokens and add cached hit, then replay after Gather.
    let edited_prompt = USAGE_FAN_PROMPT_V1.replace(
        "usage:8000:0:1600:1000:synth-v1",
        "usage:6000:5000:600:250:synth-v2",
    );
    fs::write(prompt, edited_prompt).unwrap();
    server.reset_chat_count();

    let replay_run = server
        .command(dir)
        .arg("replay")
        .arg("1")
        .arg("--prompt")
        .arg(prompt)
        .arg("--until-after")
        .arg("Gather")
        .args(["--model", "openai/mock-model"])
        .arg("--journal")
        .arg(journal)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let replay_err = String::from_utf8(replay_run.stderr).unwrap();
    assert_eq!(replay_run.status.code(), Some(0), "{replay_err}");
    assert_eq!(server.chat_count(), 1);
    assert!(
        replay_err.contains(
            "recorded: run 2 (4 calls, 7,000 uncached + 9,000 cached in [56.2%], 2,000 out [1,000 reasoning],"
        ),
        "{replay_err}"
    );
}

fn assert_run_one_inspect_views(journal: &Path) {
    // Default inspect 1 shows usage header, usage table, sections, and files.
    let default_inspect = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(journal)
        .output()
        .unwrap();
    assert_eq!(default_inspect.status.code(), Some(0));
    let def_text = String::from_utf8(default_inspect.stdout).unwrap();
    assert!(def_text.contains("usage: 4 calls"), "{def_text}");
    assert!(def_text.contains("SECTION"), "{def_text}");
    assert!(def_text.contains("Worker"), "{def_text}");
    assert!(def_text.contains("Synthesis"), "{def_text}");
    assert!(def_text.contains("TOTAL"), "{def_text}");
    assert!(def_text.contains("sections:"), "{def_text}");

    // Focused usage top 2 omits sections and files and ranks Synthesis ahead of arm-b.
    let usage_top = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(journal)
        .arg("--usage")
        .arg("--top")
        .arg("2")
        .output()
        .unwrap();
    assert_eq!(usage_top.status.code(), Some(0));
    let top_text = String::from_utf8(usage_top.stdout).unwrap();
    assert!(
        top_text.contains("top calls (top 2 of 4 by uncached_in + out):"),
        "{top_text}"
    );
    assert!(!top_text.contains("\nsections:"), "{top_text}");
    let (_, top_block) = top_text
        .split_once("top calls (top 2 of 4 by uncached_in + out):")
        .expect("top calls header present");
    let synth_pos = top_block.find("Synthesis").expect("Synthesis in top block");
    let worker_pos = top_block.find("0.1").expect("arm 0.1 in top block");
    assert!(synth_pos < worker_pos, "{top_text}");

    // Stored metrics (usage and client) appear in both JSON and text effects views.
    let json_effects_out = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(journal)
        .arg("--effects")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(json_effects_out.status.code(), Some(0));
    let eff_doc =
        serde_json::from_str::<Value>(&String::from_utf8(json_effects_out.stdout).unwrap())
            .unwrap();
    let chat_answers = eff_doc["effects"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == json!("answer") && e["payload"].get("Chat").is_some())
        .collect::<Vec<_>>();
    assert_eq!(chat_answers.len(), 4);
    for ans in &chat_answers {
        assert!(ans["metrics"]["usage"]["prompt_tokens"].as_u64().unwrap() > 0);
        assert!(ans["metrics"]["client"]["e2e_ms"].is_f64());
    }

    let text_effects_out = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(journal)
        .arg("--effects")
        .output()
        .unwrap();
    let eff_text = String::from_utf8(text_effects_out.stdout).unwrap();
    assert!(eff_text.contains("uncached_in=8,000"), "{eff_text}");
    assert!(eff_text.contains("reasoning=1,000"), "{eff_text}");
}

fn assert_inspect_diff_json(journal: &Path) {
    let diff_text_out = bin()
        .arg("inspect")
        .arg("2")
        .arg("--journal")
        .arg(journal)
        .arg("--usage")
        .arg("--diff")
        .arg("1")
        .output()
        .unwrap();
    assert_eq!(diff_text_out.status.code(), Some(0));
    let diff_text = String::from_utf8(diff_text_out.stdout).unwrap();
    assert!(diff_text.contains("3 replayed, 1 live"), "{diff_text}");
    assert!(diff_text.contains("diff vs run 1:"), "{diff_text}");
    assert!(diff_text.contains("-7,000 (-50.0%)"), "{diff_text}");
    assert!(diff_text.contains("+5,000 (+125.0%)"), "{diff_text}");
    assert!(diff_text.contains("-1,000 (-33.3%)"), "{diff_text}");

    let diff_json_out = bin()
        .arg("inspect")
        .arg("2")
        .arg("--journal")
        .arg(journal)
        .arg("--usage")
        .arg("--top")
        .arg("2")
        .arg("--diff")
        .arg("1")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(diff_json_out.status.code(), Some(0));
    let jdoc =
        serde_json::from_str::<Value>(&String::from_utf8(diff_json_out.stdout).unwrap()).unwrap();
    assert_eq!(jdoc["usage"]["replayed_calls"], json!(3));
    assert_eq!(jdoc["usage"]["live_calls"], json!(1));
    assert_eq!(
        jdoc["usage"]["totals"]["uncached_prompt_tokens"],
        json!(7000)
    );
    assert_eq!(jdoc["usage"]["totals"]["cached_tokens"], json!(9000));
    assert_eq!(jdoc["usage"]["calls"].as_array().unwrap().len(), 4);
    assert_eq!(jdoc["usage"]["top_calls"].as_array().unwrap().len(), 2);
    assert_eq!(jdoc["diff"]["base_run_id"], json!(1));
    assert_eq!(
        jdoc["diff"]["totals"]["uncached_prompt_tokens_delta"],
        json!(-7000)
    );
    assert_eq!(jdoc["diff"]["totals"]["cached_tokens_delta"], json!(5000));
    assert_eq!(
        jdoc["diff"]["totals"]["completion_tokens_delta"],
        json!(-1000)
    );

    // Zero top count exits with code 2 and cli.usage.
    let bad_top = bin()
        .arg("inspect")
        .arg("1")
        .arg("--journal")
        .arg(journal)
        .arg("--top")
        .arg("0")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(bad_top.status.code(), Some(2));
    let bad_diag =
        serde_json::from_str::<Value>(&String::from_utf8(bad_top.stderr).unwrap()).unwrap();
    assert_eq!(bad_diag["code"], json!("cli.usage"));
}
