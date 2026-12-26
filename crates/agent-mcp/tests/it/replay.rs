//! Replay through the public MCP tools, including across daemon restarts.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use agent_auth::{CredentialStore, Dialect, parse_role};
use agent_mcp::{ServeOptions, ServerHandle, start_server};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    BRAVE_A, BRAVE_B, MockHttp, ORIGINAL_KEY, call_tool, http_ok, init_session, loopback_client,
    read_req, run_isolated_jobs,
};

fn isolated(test: &str) -> bool {
    if std::env::var_os("RUNVIL_TEST_LLM_ORIGIN").is_some() {
        return true;
    }
    // All expected traffic goes to the child's custom endpoints.
    run_isolated_jobs(&format!("replay::{test}"), |calls| {
        assert!(calls.is_empty(), "unexpected OpenAI requests");
    });
    false
}

fn services() -> (MockHttp, mpsc::Receiver<String>) {
    let (send, calls) = mpsc::channel();
    let mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let (headers, body) = raw.split_once("\r\n\r\n").expect("HTTP request");
        let target = headers.split_whitespace().nth(1).expect("request target");
        let response = if headers.starts_with("GET ") {
            let url = reqwest::Url::parse(&format!("http://localhost{target}")).expect("Brave URL");
            let (_, query) = url.query_pairs().find(|(k, _)| k == "q").expect("query");
            let token = headers.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("x-subscription-token")
                    .then(|| v.trim())
            });
            send.send(format!("{} {query} {}", url.path(), token.expect("key")))
                .expect("search");
            http_ok("application/json", r#"{"web":{"results":[]}}"#)
        } else {
            let request: Value = serde_json::from_str(body).expect("chat request");
            let model = request["model"].as_str().expect("model");
            let text = request["messages"][0]["content"].as_str().expect("input");
            send.send(format!("{target} {model} {text}")).expect("chat");
            if model == "refused" {
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nbad request".to_vec()
            } else {
                let chunk = json!({
                    "id": "1", "model": format!("served-{model}"),
                    "choices": [{"index": 0, "delta": {"content": model}, "finish_reason": "stop"}]
                });
                http_ok(
                    "text/event-stream",
                    &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                )
            }
        };
        let _ = stream.write_all(&response);
    });
    (mock, calls)
}

fn add_provider(store: &CredentialStore, mock: &MockHttp, id: &str) {
    store
        .upsert_custom_endpoint(
            id,
            id,
            &format!("http://{}/{id}/v1", mock.addr),
            Dialect::OpenAi,
            Some(ORIGINAL_KEY),
        )
        .expect("model endpoint");
}

struct Daemon {
    handle: ServerHandle,
    client: reqwest::Client,
    sid: String,
    journal: PathBuf,
    id: u32,
}

impl Daemon {
    async fn start(dir: &TempDir, vault: &Path, rate: f64) -> Self {
        let handle = start_server(ServeOptions {
            port: 0,
            credentials_dir: Some(vault.into()),
            search_rps: Some(rate),
            publish_daemon_file: false,
            ..ServeOptions::default()
        })
        .await
        .expect("daemon");
        let client = loopback_client();
        let (sid, _) = init_session(&client, &handle).await;
        Self {
            handle,
            client,
            sid,
            journal: dir.path().join("runs.db"),
            id: 1,
        }
    }

    async fn call(&mut self, name: &str, mut args: Value) -> Value {
        if name != "runvil_open" {
            args["journal"] = json!(self.journal);
        }
        self.id += 1;
        let mut reply = call_tool(&self.client, &self.handle, &self.sid, self.id, name, args).await;
        let body = reply["result"]["structuredContent"].take();
        assert!(body.is_object(), "{name}: {reply}");
        assert_eq!(
            reply["result"]["isError"] == true,
            body["status"] == "failed",
            "{name}: {body}"
        );
        body
    }

    async fn rounds(&mut self, job: &Value, mut window: Value) -> Value {
        window["run_id"] = job["run_id"].clone();
        window["view"] = json!("rounds");
        self.call("runvil_inspect", window).await["rounds"].take()
    }
}

async fn check_answer_history(server: &mut Daemon, child: &Value, retry: &Value, cut: &Value) {
    let early = server
        .rounds(child, json!({"at":cut, "from_seq":retry["seq"], "limit":1}))
        .await;
    let waiting = &early["records"][0];
    assert_eq!(waiting["seq"], retry["seq"]);
    assert!(waiting.get("attribution").is_none());

    let mixed = server.rounds(child, json!({})).await;
    assert_eq!(mixed["returned"], 2);
    for row in mixed["records"].as_array().expect("rounds") {
        let (provider, model) = if row["seq"] == retry["seq"] {
            ("new-ep", "current")
        } else {
            ("old-ep", "former")
        };
        assert_eq!(row["request"]["binding"]["id"]["name"], "former");
        assert_eq!(
            row["attribution"],
            json!({
                "provider":provider, "requested_model":model,
                "reported_model":format!("served-{model}"), "status":"answered"
            })
        );
    }
    let copy = server
        .call(
            "runvil_replay",
            json!({"run_id":child["run_id"], "offline":true}),
        )
        .await;
    assert_eq!(copy["output"], child["output"], "{copy}");
    assert_eq!(server.rounds(&copy, json!({})).await, mixed);
}

#[tokio::test]
async fn only_the_unanswered_parallel_call_uses_the_current_role() {
    if !isolated("only_the_unanswered_parallel_call_uses_the_current_role") {
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let vault = dir.path().join("creds");
    let (mock, calls) = services();
    let store = CredentialStore::open_vault_only(vault.clone());
    add_provider(&store, &mock, "old-ep");
    add_provider(&store, &mock, "new-ep");
    store
        .set_role(parse_role("fast").expect("role"), Some("new-ep/current"))
        .expect("default fast");
    let mut server = Daemon::start(&dir, &vault, 5.0).await;
    let source = "---\nname: roles\ndescription: Parallel replies\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        local r = tasks.fanout('../Worker', {'left', 'right'})\n\
        return r[1].text .. ':' .. r[2].text\n```\n\n\
        ## Worker\n\n```lua\nreturn models.infer(models.get('fast'), item)\n```\n";
    let parent = server
        .call(
            "runvil_run",
            json!({
                "source": source, "roles": {"fast": "old-ep/former"}
            }),
        )
        .await;
    assert_eq!(parent["output"], "former:former", "{parent}");
    let mut sent: Vec<_> = calls.try_iter().collect();
    sent.sort();
    assert_eq!(
        sent,
        [
            "/old-ep/v1/chat/completions former left",
            "/old-ep/v1/chat/completions former right"
        ]
    );

    // Both arms have asked. Cut just before the second answer, whichever arrived last.
    let effects = server
        .call(
            "runvil_inspect",
            json!({"run_id":parent["run_id"], "view":"effects"}),
        )
        .await;
    let chats: Vec<_> = effects["effects"]["records"]
        .as_array()
        .expect("effects")
        .iter()
        .filter(|row| row["payload"].get("Chat").is_some())
        .collect();
    let [left, right, first, pending] = chats[..] else {
        panic!("expected two requests and two answers: {effects}");
    };
    assert!(first.pointer("/payload/Chat/Ok").is_some());
    assert!(pending.pointer("/payload/Chat/Ok").is_some());
    let (retry, arm, expected) = if pending["effect_id"] == left["effect_id"] {
        (left, "left", "current:former")
    } else {
        (right, "right", "former:current")
    };
    assert_eq!(retry["task_id"], pending["task_id"]);
    assert_eq!(retry["effect_id"], pending["effect_id"]);
    let cut = &pending["seq"];
    let mut fork = json!({"run_id":parent["run_id"], "until_seq":cut});
    let child = server.call("runvil_replay", fork.clone()).await;
    assert_eq!(child["output"], expected, "{child}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [format!("/new-ep/v1/chat/completions current {arm}")]
    );
    check_answer_history(&mut server, &child, retry, cut).await;
    assert!(calls.try_iter().next().is_none());

    fork["roles"] = json!({"fast":"new-ep/refused"});
    let failed = server.call("runvil_replay", fork).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let last = server
        .rounds(&failed, json!({"from_seq":retry["seq"], "limit":1}))
        .await;
    assert_eq!(
        last["records"][0]["attribution"],
        json!({
            "provider":"new-ep", "requested_model":"refused", "status":"failed"
        })
    );
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [format!("/new-ep/v1/chat/completions refused {arm}")]
    );
    server.handle.shutdown().await;
    mock.stop();
}

async fn check_replay_guards(server: &mut Daemon, root: &Path, source: &str, mut args: Value) {
    let mut offline = args.clone();
    offline["offline"] = json!(true);
    let blocked = server.call("runvil_replay", offline).await;
    assert_eq!(blocked["status"], "failed", "{blocked}");
    let open = json!({"directory":root});
    for edit in [
        source.replace("'first'", "'other'"),
        source.replace("'saved'", "'edited'"),
        source.replace("max_tokens=64", "max_tokens=32"),
    ] {
        fs::write(root.join("flow.md"), edit).expect("edit");
        let changed = server.call("runvil_open", open.clone()).await;
        let mut edited = args.clone();
        edited["workspace"] = changed["workspace"].clone();
        edited["prompt"] = json!("flow.md");
        let rejected = server.call("runvil_replay", edited).await;
        assert!(
            rejected.to_string().contains("replay diverged"),
            "{rejected}"
        );
    }
    // Use the archived sources again, but change the file grant alone.
    fs::write(root.join("runvil.toml"), "[files]\nread = ['out']\n").expect("narrow grant");
    let changed = server.call("runvil_open", open).await;
    args["workspace"] = changed["workspace"].clone();
    let denied = server.call("runvil_replay", args).await;
    assert!(
        denied.to_string().contains("workspace permissions changed"),
        "{denied}"
    );
}

#[tokio::test]
async fn search_continuation_uses_the_new_daemon_and_preserves_workspace_grants() {
    if !isolated("search_continuation_uses_the_new_daemon_and_preserves_workspace_grants") {
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    let marker = root.join("out/marker.txt");
    fs::create_dir(root.join("out")).expect("output");
    fs::write(root.join("runvil.toml"), "[files]\nwrite = ['out']\n").expect("policy");
    let source = "---\nname: flow\ndescription: Replay services\nrunvil: 0\nuses: [std, web]\n---\n\n\
        ## Saved\n\n```lua\n\
        tools.call('std/write', {path='/out/marker.txt', contents='initial'})\n\
        var.first = json.decode(tools.call('web/search', {query='first'})).query\n\
        var.answer = models.infer(models.get('fast', {max_tokens=64}), 'saved')\n\
        ```\n\n## Next\n\n```lua\n\
        local second = json.decode(tools.call('web/search', {query='second'})).query\n\
        return var.first .. ':' .. var.answer .. ':' .. second\n```\n";
    fs::write(root.join("flow.md"), source).expect("prompt");
    let (mock, calls) = services();
    let search_store = |vault: &Path, path: &str, key: &str| {
        let store = CredentialStore::open_vault_only(vault.into());
        store.set("brave", key).expect("Brave key");
        store
            .set_base_url("brave", Some(&format!("http://{}/{path}", mock.addr)))
            .expect("Brave URL");
        store
    };
    let old = root.join("old");
    add_provider(&search_store(&old, "old", BRAVE_A), &mock, "old-ep");
    let mut server = Daemon::start(&dir, &old, 5.0).await;
    let open = json!({"directory": root});
    let workspace = server.call("runvil_open", open.clone()).await;
    let parent = server
        .call(
            "runvil_run",
            json!({
                "workspace":workspace["workspace"], "workdir":root, "prompt":"flow.md",
                "roles":{"fast":"old-ep/former"}
            }),
        )
        .await;
    assert_eq!(parent["output"], "first:former:second", "{parent}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [
            format!("/old/web/search first {BRAVE_A}"),
            "/old-ep/v1/chat/completions former saved".to_owned(),
            format!("/old/web/search second {BRAVE_A}"),
        ]
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("written file"),
        "initial"
    );
    fs::write(&marker, "outside").expect("external edit");
    server.handle.shutdown().await;

    // Only Brave is configured now. Break the vault after startup so the
    // daemon must use its own snapshot for the one live search.
    let current = root.join("current");
    search_store(&current, "current", BRAVE_B);
    let mut server = Daemon::start(&dir, &current, 8.0).await;
    fs::write(current.join("credentials.vault.toml"), "[").expect("break vault");
    let workspace = server.call("runvil_open", open).await;
    let mut args = json!({
        "workspace":workspace["workspace"], "workdir":root, "run_id":parent["run_id"]
    });
    let copy = server.call("runvil_replay", args.clone()).await;
    assert_eq!(copy["output"], parent["output"], "{copy}");
    assert!(calls.try_iter().next().is_none());
    args["until_before"] = json!("Next");
    let next = server.call("runvil_replay", args.clone()).await;
    assert_eq!(next["output"], parent["output"], "{next}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [format!("/current/web/search second {BRAVE_B}")]
    );

    check_replay_guards(&mut server, root, source, args).await;
    assert_eq!(
        fs::read_to_string(marker).expect("external edit"),
        "outside"
    );
    assert!(calls.try_iter().next().is_none());
    server.handle.shutdown().await;
    mock.stop();
}

#[tokio::test]
async fn step_and_continue_apply_request_overrides_only_to_new_calls() {
    if !isolated("step_and_continue_apply_request_overrides_only_to_new_calls") {
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let vault = dir.path().join("creds");
    let (mock, calls) = services();
    let store = CredentialStore::open_vault_only(vault.clone());
    add_provider(&store, &mock, "old-ep");
    add_provider(&store, &mock, "new-ep");
    let mut server = Daemon::start(&dir, &vault, 5.0).await;
    let source = "---\nname: steps\ndescription: Three replies\nrunvil: 0\n---\n\n\
        ## Saved\n\n```lua\nvar.a = models.infer('one')\n```\n\n\
        ## Middle\n\n```lua\nvar.b = models.infer('two')\n```\n\n\
        ## Finish\n\n```lua\n\
        local c = models.infer(models.get('fast'), 'three')\n\
        return var.a .. ':' .. var.b .. ':' .. c\n```\n";
    let parent = server
        .call(
            "runvil_run",
            json!({
                "source":source, "model":"old-ep/former", "stop_after":"Saved"
            }),
        )
        .await;
    assert_eq!(parent["status"], "paused", "{parent}");
    let step = server
        .call(
            "runvil_step",
            json!({
                "run_id":parent["run_id"], "model":"new-ep/middle"
            }),
        )
        .await;
    assert_eq!(step["status"], "paused", "{step}");
    assert_eq!(step["section"], "Middle");
    let done = server
        .call(
            "runvil_continue",
            json!({
                "run_id":step["run_id"], "roles":{"fast":"new-ep/final"}
            }),
        )
        .await;
    assert_eq!(done["output"], "former:middle:final", "{done}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [
            "/old-ep/v1/chat/completions former one",
            "/new-ep/v1/chat/completions middle two",
            "/new-ep/v1/chat/completions final three",
        ]
    );
    server.handle.shutdown().await;
    mock.stop();
}
