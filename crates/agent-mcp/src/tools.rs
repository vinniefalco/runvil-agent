//! MCP tool catalog (12 deterministically sorted tools with flat <5 KB schemas
//! and explicit `ToolAnnotations`) and tool execution handlers.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_auth::{CredentialStore, discover_models};
use agent_host::{
    Diagnostic, InputSource, InspectKind, InspectQuery, JournalOptions, ModelOptions,
    PluginOptions, Redactor, ReplaySpec, RunOutcome, RunRequest, SharedRuntime, inspect_run_json,
    list_runs_json,
};
use runvil::harness::RunId;
use runvil_journal::{ForkPoint, StopCondition};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::jobs::{JobRegistry, JobSpec, ProgressFrame};

const DEFAULT_WAIT_SECONDS: u64 = 25;
const MAX_WAIT_SECONDS: u64 = 120;

/// Context shared across tool calls inside one daemon process.
mod workspaces;

#[derive(Clone)]
pub(crate) struct ToolContext {
    pub(crate) session: Option<crate::protocol::SessionRecord>,
    pub(crate) origin: agent_host::Origin,
    // Detached jobs can outlive a transport session. Share approved Plugins
    // across calls but give each check and job its own Host.
    pub(crate) runtime: SharedRuntime,
    pub(crate) jobs: Arc<JobRegistry>,
    pub(crate) no_keyring: bool,
    pub(crate) default_search_rps: Option<f64>,
    pub(crate) credentials_dir: Option<PathBuf>,
}

impl ToolContext {
    fn run_runtime(&self, _args: &Map<String, Value>) -> SharedRuntime {
        self.runtime.clone()
    }

    fn open_store(&self) -> CredentialStore {
        match &self.credentials_dir {
            Some(dir) => CredentialStore::open_vault_only(dir.clone()),
            None => CredentialStore::open_default(),
        }
    }
}

/// Result returned by one tool execution.
#[derive(Debug)]
pub(crate) struct ToolOutcome {
    pub(crate) payload: Value,
    pub(crate) is_error: bool,
}

impl ToolOutcome {
    fn ok(payload: Value) -> Self {
        Self {
            payload,
            is_error: false,
        }
    }

    fn err(code: &str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            payload: json!({
                "code": code,
                "message": message.into(),
                "fix": fix.into(),
            }),
            is_error: true,
        }
    }
}

fn workspace_id_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "workspace": { "type": "string", "description": "Exact workspace ID returned by runvil_open in this session." }
        },
        "required": ["workspace"],
        "additionalProperties": false
    })
}

/// Returns the 12 Runvil MCP tools in deterministic alphabetical order.
/// Every schema stays flat (<5 KB), has zero `$defs`/`$ref`/`anyOf`/`oneOf`,
/// omits optional fields from `required`, and populates all 4 `ToolAnnotations`.
#[must_use]
pub(crate) fn list_tools() -> Value {
    json!({
        "tools": [
            tool_def(
                "runvil_cancel",
                "Cancel Running Job",
                "Explicitly cancel a running background Runvil prompt job by job_id.",
                hints_destructive_local(),
                json!({
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string", "description": "Active job_id returned by runvil_run, runvil_replay, runvil_step, or runvil_continue." }
                    },
                    "required": ["job_id"]
                }),
            ),
            tool_def(
                "runvil_check",
                "Static Check Prompt",
                "Validate syntax, includes, plugins, input and Lua compilation without executing the prompt or calling a model. The entry prompt and every linked prompt must declare `runvil: 0`.",
                hints_read_local(),
                json!({
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string", "description": "File path or exact indexed filename with workspace. Omit when using source." },
                        "workdir": { "type": "string", "description": "Optional base directory for resolving relative paths." },
                        "input": { "description": "Optional inline text or JSON object argument to validate against args: schema." },
                        "include_dirs": { "type": "array", "items": { "type": "string" }, "description": "Additional prompt search directories for prompts: includes." },
                    }
                }),
            ),
            tool_def("runvil_close","Close Workspace","Release a workspace ID. Admitted jobs continue. Use runvil_cancel to stop a job.",ToolProfile::Workspace,workspace_id_schema()),
            tool_def(
                "runvil_continue",
                "Continue Paused Run",
                "Create a child run from a pause and continue to completion or the next breakpoint.",
                hints_run_workflow(),
                continue_schema(),
            ),
            tool_def(
                "runvil_doc",
                "Read Runvil Docs",
                &format!("Runvil {}. Read Markdown help. Omit topics for the index. Read workspaces to create and run a collection. The quick-start card is a separate resource at runvil://docs/model-card.", agent_host::DISPLAY_VERSION),
                hints_read_local(),
                json!({
                    "type": "object",
                    "properties": {
                        "topics": { "type": "array", "items": { "type": "string" }, "description": "Combine topics in one call, e.g. [\"engine/language\", \"engine/models\"]. Use \"urls\" for a Pack, \"std/read\" for a tool, \"cli\" for commands or \"all\" for the manual." }
                    }
                }),
            ),
            tool_def("runvil_get_workspace","Get Workspace","Read an open snapshot. Returns prompts, directory, config, models, plugins, packs, MCP servers and file permissions. Use a listed prompt with this workspace.",hints_read_local(),workspace_id_schema()),
            tool_def(
                "runvil_inspect",
                "Inspect Job or Journal Run",
                "List active/recent jobs and recorded runs, long-poll a running job_id, or probe a recorded SQLite run_id with failure forensics, windowed events/effects, and single-file store/vfs reads.",
                hints_read_local(),
                inspect_schema(),
            ),
            tool_def(
                "runvil_models",
                "List Models and Roles",
                "List active model role bindings and optionally query configured providers for live <provider>/<model> slugs (read-only).",
                hints_read_network(),
                json!({
                    "type": "object",
                    "properties": {
                        "provider": { "type": "string", "description": "Optional provider id filter (e.g. anthropic, gemini, unsloth)." },
                        "discover": { "type": "boolean", "description": "When true (default), query upstream /models endpoints live." }
                    }
                }),
            ),
            tool_def("runvil_open","Open Workspace","Open an existing directory of Markdown prompts and optional runvil.toml. Read runvil_doc topic workspaces. Returns workspace and prompts for this session.",ToolProfile::Workspace,json!({
                "type":"object","properties":{"directory":{"type":"string","description":"Directory containing .md prompts."}},"required":["directory"],"additionalProperties":false
            })),
            tool_def(
                "runvil_replay",
                "Prefix-Replay Recorded Run",
                "Reuse recorded decisions and answers up to the cutoff, then continue with current services. Pass prompt for edits or omit it to use archived sources. models.available() reads the current local catalog.",
                hints_run_workflow(),
                replay_schema(),
            ),
            tool_def(
                "runvil_run",
                "Run Runvil Prompt",
                "Execute a file, source or workspace prompt. Set journal to record it. Returns a job_id if still running after wait_seconds (default 25).",
                hints_run_workflow(),
                run_schema(),
            ),
            tool_def(
                "runvil_step",
                "Step Recorded Run",
                "Create a child run one section or effect past the pause. Use the child's run_id to advance again.",
                hints_run_workflow(),
                step_schema(),
            ),
        ]
    })
}

#[derive(Clone, Copy)]
enum ToolProfile {
    Workspace,
    ReadLocal,
    ReadNetwork,
    RunWorkflow,
    DestructiveLocal,
}

fn tool_def(
    name: &str,
    title: &str,
    description: &str,
    profile: ToolProfile,
    input_schema: Value,
) -> Value {
    let (read_only, destructive, idempotent, open_world) = match profile {
        ToolProfile::Workspace => (false, false, false, false),
        ToolProfile::ReadLocal => (true, false, true, false),
        ToolProfile::ReadNetwork => (true, false, true, true),
        ToolProfile::RunWorkflow => (false, false, false, true),
        ToolProfile::DestructiveLocal => (false, true, true, false),
    };
    let mut obj = Map::with_capacity(5);
    obj.insert(String::from("name"), Value::String(name.to_owned()));
    obj.insert(String::from("title"), Value::String(title.to_owned()));
    obj.insert(
        String::from("description"),
        Value::String(description.to_owned()),
    );
    obj.insert(
        String::from("annotations"),
        json!({
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "idempotentHint": idempotent,
            "openWorldHint": open_world,
        }),
    );
    let mut schema = input_schema;
    if matches!(
        name,
        "runvil_run" | "runvil_check" | "runvil_replay" | "runvil_step" | "runvil_continue"
    ) {
        schema["properties"]["workspace"] = json!({"type":"string","description":"Workspace ID returned by runvil_open in this session. Pass a listed prompt name. Omit include_dirs."});
        if matches!(name, "runvil_run" | "runvil_check") {
            schema["properties"]["source"] = json!({"type":"string","description":"Complete standalone Markdown instead of prompt. Omit workspace and include_dirs."});
        }
    }
    obj.insert(String::from("inputSchema"), schema);
    Value::Object(obj)
}

const fn hints_read_local() -> ToolProfile {
    ToolProfile::ReadLocal
}

const fn hints_read_network() -> ToolProfile {
    ToolProfile::ReadNetwork
}

const fn hints_run_workflow() -> ToolProfile {
    ToolProfile::RunWorkflow
}

const fn hints_destructive_local() -> ToolProfile {
    ToolProfile::DestructiveLocal
}

fn run_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": { "type": "string", "description": "File path or exact indexed filename with workspace. Omit when using source." },
            "input": { "description": "Optional inline text string or JSON object matching the prompt's args: schema." },
            "workdir": { "type": "string", "description": "Optional directory mounted as / for tool calls and base for relative paths." },
            "include_dirs": { "type": "array", "items": { "type": "string" }, "description": "Additional prompt search directories." },
            "model": { "type": "string", "description": "Select endpoint/model, for example openai/gpt-5. Live runs require a model or role binding from arguments or configuration." },
            "roles": { "type": "object", "description": "Map default/strong/fast/small/creative to endpoint/model. A role can be supplied without a model override." },
            "offline": { "type": "boolean", "description": OFFLINE_HELP },
            "no_keyring": { "type": "boolean", "description": "Must match daemon startup policy. Omit for normal use." },
            "timeout": { "type": "integer", "description": "Optional hard wall-clock timeout in seconds (omit for multi-hour runs)." },
            "wait_seconds": { "type": "integer", "description": "Inline wait budget in seconds before returning background job_id (default 25, 0..=120)." },
            "journal": { "type": "string", "description": "Set a SQLite path for reliable inspection and replay. Otherwise recording requires a breakpoint, dump_store or RUNVIL_JOURNAL." },
            "stop_before": { "type": "string", "description": "Pause before the named section." },
            "stop_after": { "type": "string", "description": "Pause after the named section." },
            "dump_store": { "type": "string", "description": "Export reconstructed store and VFS files to this directory." },
            "output": { "type": "string", "description": "Write final Markdown output atomically to this file path." }
        },
        "additionalProperties":false
    })
}

const OFFLINE_HELP: &str = "Disable live inference, Brave search and outbound MCP calls. Recorded answers still play back.";
const REPLAY_MODEL_HELP: &str = "Set the default endpoint/model for new requests. The current provider may receive prior conversation content.";
const REPLAY_ROLES_HELP: &str = "Map roles such as fast to endpoint/model for new requests. Omit to use current workspace and daemon defaults.";

fn replay_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "run_id": { "type": "integer", "description": "Recorded parent run id from the journal." },
            "prompt": { "type": "string", "description": "Explicit edited prompt path. Omit to use the archived sources." },
            "workdir": { "type": "string", "description": "Repeat to mount this directory at / for tools and resolve relative paths." },
            "offline": { "type": "boolean", "description": OFFLINE_HELP },
            "no_keyring": { "type": "boolean", "description": "Must match daemon startup policy. Omit for normal use." },
            "input": { "description": "Optional JSON object or text input override." },
            "journal": { "type": "string", "description": "SQLite journal path." },
            "until_before": { "type": "string", "description": "Replay prefix up to before this section name." },
            "until_after": { "type": "string", "description": "Replay prefix up to after this section name." },
            "until_seq": { "type": "integer", "description": "Reuse the first N records. Zero repeats all work, including writes." },
            "stop_before": { "type": "string", "description": "Pause before the named section." },
            "stop_after": { "type": "string", "description": "Pause after the named section." },
            "dump_store": { "type": "string", "description": "Directory to dump store/VFS snapshot." },
            "model": { "type": "string", "description": REPLAY_MODEL_HELP },
            "roles": { "type": "object", "description": REPLAY_ROLES_HELP },
            "timeout": { "type": "integer", "description": "Optional wall-clock timeout in seconds." },
            "wait_seconds": { "type": "integer", "description": "Inline wait budget in seconds (default 25, 0..=120)." }
        },
        "required": ["run_id"]
    })
}

fn step_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "run_id": { "type": "integer", "description": "Recorded parent run id to step from." },
            "prompt": { "type": "string", "description": "Explicit edited prompt path. Omit to use the archived sources." },
            "workdir": { "type": "string", "description": "Repeat to mount this directory at / for tools and resolve relative paths." },
            "offline": { "type": "boolean", "description": OFFLINE_HELP },
            "no_keyring": { "type": "boolean", "description": "Must match daemon startup policy. Omit for normal use." },
            "effect": { "type": "boolean", "description": "When true, step one effect answer instead of one section." },
            "journal": { "type": "string", "description": "SQLite journal path." },
            "dump_store": { "type": "string", "description": "Directory to dump store/VFS snapshot." },
            "model": { "type": "string", "description": REPLAY_MODEL_HELP },
            "roles": { "type": "object", "description": REPLAY_ROLES_HELP },
            "timeout": { "type": "integer", "description": "Optional wall-clock timeout in seconds." },
            "wait_seconds": { "type": "integer", "description": "Inline wait budget in seconds (default 25, 0..=120)." }
        },
        "required": ["run_id"]
    })
}

fn continue_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "run_id": { "type": "integer", "description": "Paused parent run id to continue." },
            "prompt": { "type": "string", "description": "Explicit edited prompt path. Omit to use the archived sources." },
            "workdir": { "type": "string", "description": "Repeat to mount this directory at / for tools and resolve relative paths." },
            "offline": { "type": "boolean", "description": OFFLINE_HELP },
            "no_keyring": { "type": "boolean", "description": "Must match daemon startup policy. Omit for normal use." },
            "journal": { "type": "string", "description": "SQLite journal path." },
            "stop_before": { "type": "string", "description": "Pause before the named section." },
            "stop_after": { "type": "string", "description": "Pause after the named section." },
            "dump_store": { "type": "string", "description": "Directory to dump store/VFS snapshot." },
            "model": { "type": "string", "description": REPLAY_MODEL_HELP },
            "roles": { "type": "object", "description": REPLAY_ROLES_HELP },
            "timeout": { "type": "integer", "description": "Optional wall-clock timeout in seconds." },
            "wait_seconds": { "type": "integer", "description": "Inline wait budget in seconds (default 25, 0..=120)." }
        },
        "required": ["run_id"]
    })
}

fn inspect_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "job_id": { "type": "string", "description": "Daemon job_id to inspect or long-poll." },
            "wait_seconds": { "type": "integer", "description": "When inspecting a running job_id, long-poll up to this many seconds (default 0, max 120)." },
            "run_id": { "type": "integer", "description": "Recorded SQLite journal run id to inspect." },
            "journal": { "type": "string", "description": "Pass alone to list recorded runs or with run_id to inspect one. Omit for job_id." },
            "workdir": { "type": "string", "description": "Optional base directory for resolving a relative journal path." },
            "view": { "type": "string", "enum": ["summary", "usage", "events", "effects", "manifest", "sources", "rounds", "details"], "description": "Default summary. Manifest shows startup metadata and source sizes. Sources returns prompt text. Rounds shows requests, tools and recorded answer attribution (provider, requested model, reported model when available, status) through the cutoff. Details includes full record payloads. Archive views may contain sensitive content." },
            "source": { "type": "string", "description": "With view=sources, return only this exact archived finder name." },
            "at": { "type": "integer", "description": "Exclusive record cutoff. Pass the paused result's pause_seq unchanged." },
            "task": { "type": "string", "description": "Optional task id filter (e.g. \"0\" or \"0.1\")." },
            "from_seq": { "type": "integer", "description": "Inclusive record sequence for events, effects, rounds or details." },
            "limit": { "type": "integer", "description": "Maximum records for events, effects, rounds or details (default 50, max 200)." },
            "tail": { "type": "integer", "description": "Return the final N matching events, effects, rounds or details." },
            "diff": { "type": "integer", "description": "Optional baseline run_id to diff token usage against." },
            "read_store": { "type": "string", "description": "Read one materialized store file path (or chain:path) at sequence `at`." },
            "read_vfs": { "type": "string", "description": "Read one materialized VFS file path at sequence `at`." },
            "max_bytes": { "type": "integer", "description": "Limit per file, source, manifest or round field, or detail payload (default 32768 bytes). Increase to expand truncated previews." }
        }
    })
}

/// Executes one MCP `tools/call` by name. Returns `None` ONLY when `name` is
/// unknown (so the protocol layer returns JSON-RPC `-32601` / `-32602`).
pub(crate) async fn dispatch_tool(
    ctx: &ToolContext,
    name: &str,
    raw_args: Option<&Value>,
    progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
) -> Option<ToolOutcome> {
    let mut args = match raw_args {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Some(ToolOutcome::err(
                "mcp.invalid_arguments",
                "tool arguments must be a JSON object",
                "Pass a JSON object matching the tool's inputSchema.",
            ));
        }
    };

    if matches!(
        name,
        "runvil_open" | "runvil_close" | "runvil_get_workspace"
    ) {
        return Some(workspaces::handle(ctx, name, &args).await);
    }
    let bound;
    let ctx = if matches!(
        name,
        "runvil_run" | "runvil_check" | "runvil_replay" | "runvil_step" | "runvil_continue"
    ) {
        let origin = match workspaces::select(ctx, name, &mut args) {
            Ok(origin) => origin,
            Err(out) => return Some(out),
        };
        bound = ToolContext {
            origin,
            ..ctx.clone()
        };
        &bound
    } else {
        ctx
    };
    match name {
        "runvil_doc" => Some(handle_doc(ctx, &args).await),
        "runvil_check" => Some(handle_check(ctx, &args).await),
        "runvil_models" => Some(handle_models(ctx, &args).await),
        "runvil_cancel" => Some(handle_cancel(ctx, &args)),
        "runvil_inspect" => Some(handle_inspect(ctx, &args, progress_tx).await),
        "runvil_run" => Some(handle_run(ctx, &args, progress_tx).await),
        "runvil_replay" => {
            Some(handle_replay_like(ctx, &args, ReplayKind::Replay, progress_tx).await)
        }
        "runvil_step" => Some(handle_replay_like(ctx, &args, ReplayKind::Step, progress_tx).await),
        "runvil_continue" => {
            Some(handle_replay_like(ctx, &args, ReplayKind::Continue, progress_tx).await)
        }
        _ => None,
    }
}

async fn handle_doc(ctx: &ToolContext, args: &Map<String, Value>) -> ToolOutcome {
    let topics = string_array(args, "topics");
    let runtime = ctx.runtime.clone();
    let res = tokio::task::spawn_blocking(move || {
        runtime.render_help(&PluginOptions::default(), &topics)
    })
    .await;
    match res {
        Ok(Ok(markdown)) => ToolOutcome::ok(json!({ "markdown": markdown })),
        Ok(Err(failure)) => failure_outcome(&failure),
        Err(join_err) => ToolOutcome::err(
            "mcp.internal",
            format!("doc worker panicked: {join_err}"),
            "Retry `runvil_doc` with a valid scope such as `cli` or `engine`.",
        ),
    }
}

async fn handle_check(ctx: &ToolContext, args: &Map<String, Value>) -> ToolOutcome {
    let workdir = optional_path(args, "workdir");
    let Some(prompt_raw) = optional_str(args, "prompt") else {
        return ToolOutcome::err(
            "cli.usage",
            "missing required parameter `prompt`",
            "Pass `prompt` pointing to a Runvil `.md` file.",
        );
    };
    let prompt = workspaces::path(ctx, workdir.as_deref(), prompt_raw);
    let include_dirs = string_array(args, "include_dirs")
        .into_iter()
        .map(|d| resolve_rel(workdir.as_deref(), Path::new(&d)))
        .collect();
    let request = RunRequest {
        origin: ctx.origin.clone(),
        prompt: Some(prompt),
        check: true,
        input: parse_input_value(args.get("input")),
        include_dirs,
        ..Default::default()
    };

    match ctx.runtime.execute(request).await {
        Ok(RunOutcome::CheckPassed {
            prompt_name,
            included_prompts,
            plugins_loaded,
            warnings,
        }) => ToolOutcome::ok(json!({
            "ok": true,
            "prompt": prompt_name,
            "included_prompts": included_prompts,
            "plugins_loaded": plugins_loaded,
            "warnings": warnings,
        })),
        Ok(_) => ToolOutcome::ok(json!({ "ok": true })),
        Err(failure) => failure_outcome(&failure),
    }
}

async fn handle_models(ctx: &ToolContext, args: &Map<String, Value>) -> ToolOutcome {
    if ctx.no_keyring {
        return ToolOutcome::ok(json!({
            "storage": "disabled (--no-keyring)",
            "roles": {},
            "providers": [],
        }));
    }
    let store = ctx.open_store();
    let roles = ctx.runtime.role_defaults();
    let discover = optional_bool(args, "discover").unwrap_or(true);
    let provider_filter = optional_str(args, "provider");
    let providers = if discover {
        match discover_models(&store, provider_filter).await {
            Ok(list) => serde_json::to_value(list).unwrap_or_else(|_| Value::Array(Vec::new())),
            Err(err) => {
                return ToolOutcome::err(
                    "auth.discovery_error",
                    err.to_string(),
                    "Verify provider id via `runvil auth status` or omit `provider`.",
                );
            }
        }
    } else {
        Value::Array(Vec::new())
    };
    ToolOutcome::ok(json!({
        "storage": store.storage_kind().label(),
        "roles": roles,
        "providers": providers,
    }))
}

fn handle_cancel(ctx: &ToolContext, args: &Map<String, Value>) -> ToolOutcome {
    let Some(job_id) = optional_str(args, "job_id") else {
        return ToolOutcome::err(
            "cli.usage",
            "missing required parameter `job_id`",
            "Call `runvil_inspect` with no arguments to list active job ids.",
        );
    };
    match ctx.jobs.cancel_job(job_id) {
        Some(snap) => ToolOutcome::ok(snap),
        None => ToolOutcome::err(
            "job.not_found",
            format!("no daemon job found with id `{job_id}`"),
            "Call `runvil_inspect` with no arguments to list active and recently completed jobs.",
        ),
    }
}

async fn handle_inspect(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
) -> ToolOutcome {
    if let Some(job_id) = optional_str(args, "job_id") {
        let wait_secs = optional_u64(args, "wait_seconds")
            .unwrap_or(0)
            .min(MAX_WAIT_SECONDS);
        return match ctx
            .jobs
            .wait_job(job_id, Duration::from_secs(wait_secs), progress_tx)
            .await
        {
            Some((payload, is_error)) => ToolOutcome { payload, is_error },
            None => ToolOutcome::err(
                "job.not_found",
                format!("no daemon job found with id `{job_id}`"),
                "Call `runvil_inspect` without `job_id` to list active and recent jobs.",
            ),
        };
    }

    let workdir = optional_path(args, "workdir");
    let journal = journal_argument(args, workdir.as_deref());
    let redactor = Redactor::from_env(None);

    if let Some(raw_run_id) = optional_i64(args, "run_id") {
        if raw_run_id <= 0 {
            return ToolOutcome::err(
                "cli.usage",
                format!("run_id must be positive, got {raw_run_id}"),
                "Pass a positive run_id from `runvil_inspect`.",
            );
        }
        let kind = match optional_str(args, "view").unwrap_or("summary") {
            "summary" => InspectKind::Summary,
            "usage" => InspectKind::Usage,
            "events" => InspectKind::Events,
            "effects" => InspectKind::Effects,
            "manifest" => InspectKind::Manifest,
            "sources" => match args.get("source") {
                None => InspectKind::Sources,
                Some(Value::String(name)) if !name.is_empty() => InspectKind::Source(name.clone()),
                Some(_) => {
                    return ToolOutcome::err(
                        "cli.usage",
                        "source must be a nonempty finder name",
                        "Use a name from `source_index` or omit `source` to see all sources.",
                    );
                }
            },
            "rounds" => InspectKind::Rounds,
            "details" => InspectKind::Details,
            other => {
                return ToolOutcome::err(
                    "cli.usage",
                    format!("unknown inspect view `{other}`"),
                    "Use summary, usage, events, effects, manifest, sources, rounds or details.",
                );
            }
        };
        let query = InspectQuery {
            run_id: RunId::from_raw(raw_run_id),
            journal,
            kind,
            at: optional_usize(args, "at"),
            task: optional_str(args, "task").map(str::to_owned),
            from_seq: optional_usize(args, "from_seq"),
            limit: optional_usize(args, "limit"),
            tail: optional_usize(args, "tail"),
            diff: optional_i64(args, "diff")
                .filter(|v| *v > 0)
                .map(RunId::from_raw),
            read_store: optional_str(args, "read_store").map(str::to_owned),
            read_vfs: optional_str(args, "read_vfs").map(str::to_owned),
            max_bytes: optional_usize(args, "max_bytes"),
        };
        return match inspect_run_json(&query, &redactor).await {
            Ok(val) => ToolOutcome::ok(val),
            Err(diag) => diagnostic_outcome(&diag, &redactor),
        };
    }

    let jobs = ctx.jobs.list_jobs();
    let runs = match journal.as_deref() {
        Some(jpath) => match list_runs_json(Some(jpath), &redactor).await {
            Ok(v) => v,
            Err(diag) => return diagnostic_outcome(&diag, &redactor),
        },
        None => Value::Array(Vec::new()),
    };
    ToolOutcome::ok(json!({
        "jobs": jobs,
        "recorded_runs": runs,
    }))
}

async fn handle_run(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
) -> ToolOutcome {
    let workdir = optional_path(args, "workdir");
    let Some(prompt_raw) = optional_str(args, "prompt") else {
        return ToolOutcome::err(
            "cli.usage",
            "missing required parameter `prompt`",
            "Pass `prompt` pointing to a Runvil `.md` file.",
        );
    };
    let prompt = workspaces::path(ctx, workdir.as_deref(), prompt_raw);
    let stop = match parse_stop_condition(args, false) {
        Ok(s) => s,
        Err(out) => return out,
    };
    let required = stop.is_some() || optional_str(args, "dump_store").is_some();
    let effective_journal = job_journal(args, workdir.as_deref(), Some(&prompt), required);
    let no_journal_note = effective_journal.is_none().then(|| {
        String::from(
            "Started without a journal argument. A null run_id on completion means there is no recording. For future runs, set journal explicitly and reuse that path for replay.",
        )
    });

    let request = match build_run_request(
        ctx,
        args,
        Some(prompt.clone()),
        workdir,
        effective_journal.clone(),
        stop,
        None,
    ) {
        Ok(req) => req,
        Err(out) => return out,
    };
    let wait_secs = optional_u64(args, "wait_seconds")
        .unwrap_or(DEFAULT_WAIT_SECONDS)
        .min(MAX_WAIT_SECONDS);
    let job_id = ctx.jobs.spawn_run(
        request,
        ctx.run_runtime(args),
        JobSpec {
            label: prompt.to_string_lossy().into_owned(),
            journal_path: effective_journal.map(|p| p.to_string_lossy().into_owned()),
            no_journal_note,
        },
    );

    match ctx
        .jobs
        .wait_job(&job_id, Duration::from_secs(wait_secs), progress_tx)
        .await
    {
        Some((payload, is_error)) => ToolOutcome { payload, is_error },
        None => ToolOutcome::err(
            "mcp.internal",
            format!("spawned job `{job_id}` vanished"),
            "Retry the run.",
        ),
    }
}

#[derive(Clone, Copy)]
enum ReplayKind {
    Replay,
    Step,
    Continue,
}

async fn handle_replay_like(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    kind: ReplayKind,
    progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
) -> ToolOutcome {
    let Some(raw_run_id) = optional_i64(args, "run_id").filter(|v| *v > 0) else {
        return ToolOutcome::err(
            "cli.usage",
            "missing or non-positive required parameter `run_id`",
            "Pass a positive `run_id` recorded in the journal.",
        );
    };
    let workdir = optional_path(args, "workdir");
    let prompt = optional_str(args, "prompt").map(|p| workspaces::path(ctx, workdir.as_deref(), p));
    let journal = job_journal(args, workdir.as_deref(), prompt.as_deref(), true);

    let fork_point = match kind {
        ReplayKind::Replay => match parse_fork_point(args) {
            Ok(fp) => fp,
            Err(out) => return out,
        },
        ReplayKind::Step | ReplayKind::Continue => ForkPoint::PauseOrEnd,
    };
    let stop = match kind {
        ReplayKind::Step => {
            if optional_bool(args, "effect").unwrap_or(false) {
                Some(StopCondition::NextEffect { task_id: None })
            } else {
                Some(StopCondition::NextSection { task_id: None })
            }
        }
        ReplayKind::Replay | ReplayKind::Continue => match parse_stop_condition(args, false) {
            Ok(s) => s,
            Err(out) => return out,
        },
    };

    let replay_spec = ReplaySpec {
        parent_run_id: RunId::from_raw(raw_run_id),
        fork_point,
    };
    let label = prompt.as_ref().map_or_else(
        || format!("run #{raw_run_id}"),
        |p| p.to_string_lossy().into_owned(),
    );

    let request = match build_run_request(
        ctx,
        args,
        prompt,
        workdir,
        journal.clone(),
        stop,
        Some(replay_spec),
    ) {
        Ok(req) => req,
        Err(out) => return out,
    };
    let wait_secs = optional_u64(args, "wait_seconds")
        .unwrap_or(DEFAULT_WAIT_SECONDS)
        .min(MAX_WAIT_SECONDS);
    let job_id = ctx.jobs.spawn_run(
        request,
        ctx.run_runtime(args),
        JobSpec {
            label,
            journal_path: journal.map(|p| p.to_string_lossy().into_owned()),
            no_journal_note: None,
        },
    );

    match ctx
        .jobs
        .wait_job(&job_id, Duration::from_secs(wait_secs), progress_tx)
        .await
    {
        Some((payload, is_error)) => ToolOutcome { payload, is_error },
        None => ToolOutcome::err(
            "mcp.internal",
            format!("spawned job `{job_id}` vanished"),
            "Retry the replay.",
        ),
    }
}

fn build_run_request(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    prompt: Option<PathBuf>,
    workdir: Option<PathBuf>,
    journal: Option<PathBuf>,
    stop: Option<StopCondition>,
    replay: Option<ReplaySpec>,
) -> Result<RunRequest, ToolOutcome> {
    let include_dirs = string_array(args, "include_dirs")
        .into_iter()
        .map(|d| resolve_rel(workdir.as_deref(), Path::new(&d)))
        .collect();
    let dump_store =
        optional_str(args, "dump_store").map(|p| resolve_rel(workdir.as_deref(), Path::new(p)));
    let output =
        optional_str(args, "output").map(|p| resolve_rel(workdir.as_deref(), Path::new(p)));
    let timeout = match optional_u64(args, "timeout") {
        Some(0) => {
            return Err(ToolOutcome::err(
                "cli.usage",
                "timeout must be a positive integer",
                "Pass a positive number of seconds or omit `timeout` for multi-hour runs.",
            ));
        }
        Some(secs) => NonZeroU64::new(secs),
        None => None,
    };

    let mut role_models = BTreeMap::new();
    if let Some(roles_obj) = args.get("roles").and_then(Value::as_object) {
        for (k, v) in roles_obj {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                role_models.insert(k.clone(), s.to_owned());
            }
        }
    }

    Ok(RunRequest {
        origin: ctx.origin.clone(),
        prompt,
        check: false,
        input: parse_input_value(args.get("input")),
        output,
        include_dirs,
        workdir,
        timeout,
        trace: None,
        plugins: PluginOptions::default(),
        model: ModelOptions {
            offline: optional_bool(args, "offline").unwrap_or(false),
            model: optional_str(args, "model").map(str::to_owned),
            role_models,
            search_rps: ctx.default_search_rps,
            ..ModelOptions::default()
        },
        journal: JournalOptions {
            journal,
            stop,
            dump_store,
            replay,
        },
    })
}

fn parse_stop_condition(
    args: &Map<String, Value>,
    allow_none_only: bool,
) -> Result<Option<StopCondition>, ToolOutcome> {
    if allow_none_only {
        return Ok(None);
    }
    let before = optional_str(args, "stop_before");
    let after = optional_str(args, "stop_after");
    match (before, after) {
        (Some(_), Some(_)) => Err(ToolOutcome::err(
            "cli.usage",
            "cannot specify both `stop_before` and `stop_after`",
            "Pass only one of `stop_before` or `stop_after`.",
        )),
        (Some(section), None) => Ok(Some(StopCondition::BeforeSection {
            section: section.to_owned(),
            task_id: None,
        })),
        (None, Some(section)) => Ok(Some(StopCondition::AfterSection {
            section: section.to_owned(),
            task_id: None,
        })),
        (None, None) => Ok(None),
    }
}

fn parse_fork_point(args: &Map<String, Value>) -> Result<ForkPoint, ToolOutcome> {
    let before = optional_str(args, "until_before");
    let after = optional_str(args, "until_after");
    let seq = optional_usize(args, "until_seq");
    let count =
        usize::from(before.is_some()) + usize::from(after.is_some()) + usize::from(seq.is_some());
    if count > 1 {
        return Err(ToolOutcome::err(
            "cli.usage",
            "specify at most one of `until_before`, `until_after`, or `until_seq`",
            "Choose a single replay cutoff point.",
        ));
    }
    if let Some(section) = before {
        return Ok(ForkPoint::BeforeSection {
            section: section.to_owned(),
            task_id: None,
            occurrence: 1,
        });
    }
    if let Some(section) = after {
        return Ok(ForkPoint::AfterSection {
            section: section.to_owned(),
            task_id: None,
            occurrence: 1,
        });
    }
    if let Some(rec) = seq {
        return Ok(ForkPoint::Record(rec));
    }
    Ok(ForkPoint::PauseOrEnd)
}

fn journal_argument(args: &Map<String, Value>, workdir: Option<&Path>) -> Option<PathBuf> {
    optional_str(args, "journal").map(|name| match name {
        ":memory:" => PathBuf::from(name),
        _ => resolve_rel(workdir, Path::new(name)),
    })
}

/// Use the same path for the Host request and the job result. An absolute
/// path can be passed back even when the next call changes workdir.
fn job_journal(
    args: &Map<String, Value>,
    workdir: Option<&Path>,
    prompt: Option<&Path>,
    required: bool,
) -> Option<PathBuf> {
    let explicit = journal_argument(args, workdir);
    let path = agent_host::configured_journal_path(explicit.as_deref())
        .or_else(|| required.then(|| anchor_default_journal(workdir, prompt)))?;
    if path.as_os_str() == ":memory:" {
        return Some(path);
    }
    Some(std::path::absolute(&path).unwrap_or(path))
}

fn anchor_default_journal(workdir: Option<&Path>, prompt: Option<&Path>) -> PathBuf {
    if let Some(wd) = workdir {
        return wd.join(".runvil").join("journal.db");
    }
    if let Some(parent) = prompt
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return parent.join(".runvil").join("journal.db");
    }
    agent_service::run_dir().join("journal.db")
}

fn resolve_rel(base: Option<&Path>, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match base {
        Some(dir) => dir.join(path),
        None => path.to_path_buf(),
    }
}

fn parse_input_value(val: Option<&Value>) -> Option<InputSource> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(InputSource::Inline(s.clone())),
        Some(other) => Some(InputSource::Inline(other.to_string())),
    }
}

fn failure_outcome(failure: &agent_host::HostFailure) -> ToolOutcome {
    let diag = Diagnostic::from_host_failure(failure);
    diagnostic_outcome(&diag, failure.redactor())
}

fn diagnostic_outcome(diag: &Diagnostic, redactor: &Redactor) -> ToolOutcome {
    ToolOutcome {
        payload: json!({
            "diagnostic": diag.to_json_value(redactor),
            "error_text": diag.render_text(redactor),
        }),
        is_error: true,
    }
}

fn optional_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn optional_path(map: &Map<String, Value>, key: &str) -> Option<PathBuf> {
    optional_str(map, key).map(PathBuf::from)
}

fn optional_bool(map: &Map<String, Value>, key: &str) -> Option<bool> {
    map.get(key).and_then(Value::as_bool)
}

fn optional_u64(map: &Map<String, Value>, key: &str) -> Option<u64> {
    map.get(key).and_then(Value::as_u64)
}

fn optional_i64(map: &Map<String, Value>, key: &str) -> Option<i64> {
    map.get(key).and_then(Value::as_i64)
}

fn optional_usize(map: &Map<String, Value>, key: &str) -> Option<usize> {
    optional_u64(map, key).and_then(|v| usize::try_from(v).ok())
}

fn string_array(map: &Map<String, Value>, key: &str) -> Vec<String> {
    map.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inspect_redacts_opaque_provider_keys() -> Result<(), Box<dyn std::error::Error>> {
        const KEY: &str = "opaque-provider-value";
        // Give only this test process a provider key, never the parallel test runner.
        if std::env::var("OPENAI_API_KEY").as_deref() != Ok(KEY) {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "tools::tests::inspect_redacts_opaque_provider_keys",
                ])
                .env("OPENAI_API_KEY", KEY)
                .output()?;
            assert!(child.status.success(), "{child:?}");
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let prompt = dir.path().join("note.md");
        let journal = dir.path().join("note.db");
        std::fs::write(
            &prompt,
            format!(
                "---\nname: note\ndescription: Save a note\nrunvil: 0\n---\n\n\
                 ## Save\n\n```lua\nstore.write('note', 'value: {KEY}')\nreturn 'ok'\n```\n"
            ),
        )?;
        let ctx = ToolContext {
            runtime: SharedRuntime::new(),
            session: None,
            origin: agent_host::Origin::File,
            jobs: JobRegistry::new(),
            no_keyring: true,
            default_search_rps: None,
            credentials_dir: Some(dir.path().join("credentials")),
        };
        let mut args = Map::new();
        args.insert("journal".into(), json!(journal));
        args.insert("prompt".into(), json!(prompt));
        args.insert("offline".into(), json!(true));
        let run = handle_run(&ctx, &args, None).await;
        assert!(!run.is_error, "{run:?}");

        args.remove("prompt");
        args.remove("offline");
        args.insert("run_id".into(), json!(1));
        args.insert("read_store".into(), json!("note"));
        let result = handle_inspect(&ctx, &args, None).await;
        assert!(!result.is_error, "{result:?}");
        assert_eq!(result.payload["store_file"]["text"], "value: [REDACTED]");
        Ok(())
    }

    #[test]
    fn memory_journal_is_never_a_disk_path() {
        let mut args = Map::new();
        args.insert("journal".into(), json!(":memory:"));
        for base in [None, Some(Path::new("work"))] {
            assert_eq!(
                job_journal(&args, base, None, false),
                Some(PathBuf::from(":memory:"))
            );
        }
    }
}
