//! End-to-end prompt verification, recording, replay, and execution driver.

mod broker;
mod journal;
mod live;
mod metadata;
mod output;
mod plugin_sets;
mod rag;
mod workspace;
pub use workspace::{FileGrants, Origin, Startup, Workspace, WorkspaceInfo};
#[cfg(test)]
mod routing_tests;

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use runvil::harness::{RunId, RunRecorder};
use runvil::plugin::{Pack, PackInfo, ToolContext};
use runvil::vfs::{RealBackend, VfsRef};
use runvil::{Harness, HelpScope, Host, Prompt, RunControl, RunReport, RunSetup};
use runvil_journal::{
    BreakpointHit, Journal, JournalError, Launch, RecordObserver, Session, TokenTotals,
};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ToolDescriptor, ToolOutput, make_failure_error,
    with_fact,
};
use serde_json::Value;

use crate::args::{self, InputSource, OmittedArgsPolicy};
use crate::plugins::{
    DiscoveredPlugins, PluginOptions, PluginSearchConfig, default_user_plugin_dir, discover_plugins,
};
use crate::progress::{ProgressObserver, ProgressRecorder, RunCancel, RunProgress};
use crate::prompts::{AgentPromptFinder, PromptDiscovery};
use crate::redact::Redactor;
use crate::sys;
use crate::trace::{NoopRecorder, TraceRecorder, TraceRunHeader, TraceTarget};

pub use self::broker::{ModelOptions, SharedRuntime};
pub use self::journal::{
    JournalOptions, ReplaySpec, configured_journal_path, resolve_journal_path,
};
use self::plugin_sets::{Approved, Selection};

const CANCEL_GRACE_WINDOW: Duration = Duration::from_secs(2);
const DROP_GRACE_WINDOW: Duration = Duration::from_millis(250);
pub(crate) const CHECKPOINT_PENDING: &str =
    "journal checkpoint pending; keep the WAL files with the database until checkpointing succeeds";

/// Request parameters for executing, checking, or replaying a Runvil prompt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunRequest {
    /// How to interpret the prompt name. The default is an ordinary file.
    pub origin: Origin,
    /// Entry `.md` prompt path (`Some` on `run`; optional override on `replay`).
    pub prompt: Option<PathBuf>,
    /// Validate prompts (including their versions), plugins, and input without running.
    pub check: bool,
    /// Prompt `args:` input source.
    pub input: Option<InputSource>,
    /// Optional destination path for atomic markdown output writing.
    pub output: Option<PathBuf>,
    /// Extra directories searched for `prompts:` includes.
    pub include_dirs: Vec<PathBuf>,
    /// Real filesystem directory mounted as `/` for tool VFS operations.
    pub workdir: Option<PathBuf>,
    /// Hard wall-clock timeout in seconds.
    pub timeout: Option<NonZeroU64>,
    /// Optional JSONL trace destination.
    pub trace: Option<TraceTarget>,
    /// Plugin search and allowlist options.
    pub plugins: PluginOptions,
    /// Model, provider, and web-search options.
    pub model: ModelOptions,
    /// SQLite journal, breakpoint, store-dump, and replay options.
    pub journal: JournalOptions,
}

impl RunRequest {
    /// Apply the Host's credential sources before launching a CLI or daemon run.
    /// An explicit model takes priority over a stored default role.
    ///
    /// # Errors
    /// Returns a store error if settings or credentials cannot be resolved.
    pub fn resolve_credentials(
        &mut self,
        store: &runvil_keys::KeyStore,
        no_keyring: bool,
    ) -> Result<(), Error> {
        if self.check {
            return Ok(());
        }
        self.model.resolve_credentials(store, no_keyring)
    }

    /// Scrub job metadata and diagnostics with the same configured credentials.
    #[must_use]
    pub fn redactor(&self) -> Redactor {
        let mut redactor = Redactor::from_env(None);
        self.model.add_secrets(&mut redactor);
        redactor
    }
}

impl ModelOptions {
    fn resolve_credentials(
        &mut self,
        store: &runvil_keys::KeyStore,
        no_keyring: bool,
    ) -> Result<(), Error> {
        self.resolve_credentials_with(store, no_keyring, broker::non_empty_env)
    }

    fn resolve_credentials_with(
        &mut self,
        store: &runvil_keys::KeyStore,
        no_keyring: bool,
        read_env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), Error> {
        if self.offline {
            return Ok(());
        }
        let explicit_key = self.brave_key.clone();
        if explicit_key.as_deref() == Some("") {
            let err = runvil_types::SecretString::new("")
                .map_err(|err| with_fact(err, ErrorFact::Reason, "brave_auth"));
            err?;
        }
        let caller_url = self.stored_brave_url.clone();
        let resolved_env = |name: &str| match name {
            "BRAVE_API_KEY" if explicit_key.is_some() => explicit_key.clone(),
            "BRAVE_SEARCH_BASE_URL" => read_env(name).or_else(|| caller_url.clone()),
            _ => read_env(name),
        };
        let lookup = if no_keyring {
            store.resolver().environment_only()
        } else {
            store.resolver()
        };
        let resolved = lookup.with_environment(resolved_env).resolve()?;
        self.hub = resolved
            .huggingface
            .as_ref()
            .map(|hub| (hub.base_url.url().to_owned(), hub.token.clone()));
        self.endpoints.clone_from(&resolved.endpoints);
        self.invalid_endpoint_urls
            .clone_from(&resolved.invalid_endpoint_urls);
        if let Some(error) = resolved.endpoint_error("brave") {
            if explicit_key.is_some() || resolved.brave_key_configured() {
                return Err(broker::brave_base_url_error(error.clone()));
            }
            self.brave_key = None;
            self.stored_brave_url = None;
        } else if let Some(brave) = resolved.brave() {
            if explicit_key.is_none() {
                self.brave_key = brave.key.as_ref().map(|s| s.expose_secret().to_owned());
            }
            if self.brave_key.is_some() {
                self.stored_brave_url = Some(brave.base_url.url().to_owned());
            }
        }
        if no_keyring {
            return Ok(());
        }
        let explicit = self.model.is_some() || read_env("RUNVIL_MODEL").is_some();
        for (role, target) in &resolved.role_models {
            if role != "default" || !explicit {
                self.stored_role_models
                    .entry(role.clone())
                    .or_insert_with(|| target.clone());
            }
        }
        Ok(())
    }

    fn add_secrets(&self, redactor: &mut Redactor) {
        if let Some((_, Some(token))) = &self.hub {
            redactor.add_secret(token.expose_secret());
        }
        if let Some(key) = &self.brave_key {
            redactor.add_secret(key);
        }
        for key in self.endpoints.iter().filter_map(|ep| ep.key()) {
            redactor.add_secret(key.expose_secret());
        }
    }
}

/// Successful completion state of [`execute`].
#[derive(Debug, PartialEq)]
pub enum RunOutcome {
    /// `--check` validation succeeded without executing model or tool calls.
    CheckPassed {
        /// Entry prompt filename.
        prompt_name: String,
        /// Number of transitive `prompts:` includes parsed.
        included_prompts: usize,
        /// Number of active plugins loaded into the Host.
        plugins_loaded: usize,
        /// Non-fatal duplicate prompt or plugin warnings.
        warnings: Vec<String>,
    },
    /// Prompt executed to completion.
    Completed {
        /// Final output text when not written directly to `request.output`.
        output: Option<String>,
        /// Recorded SQLite run id when journaling was active.
        run_id: Option<RunId>,
        /// Aggregated model token and timing totals when journaling was active.
        usage: Option<TokenTotals>,
        /// Materialized store/VFS export directory if `--dump-store` ran.
        dumped_dir: Option<PathBuf>,
        /// Count of exported files under `dumped_dir`.
        dumped_files: usize,
        /// Non-fatal warnings emitted during discovery or journal startup.
        warnings: Vec<String>,
    },
    /// Execution paused cleanly at a configured section or effect breakpoint.
    Paused {
        /// Recorded SQLite run id of the paused run.
        run_id: RunId,
        /// Parent run id when forked via `replay`, `step`, or `continue`.
        parent_run_id: Option<RunId>,
        /// Number of prefix records replayed from `parent_run_id`.
        replayed_records: u64,
        /// Breakpoint hit metadata.
        hit: BreakpointHit,
        /// Materialized store/VFS export directory if `--dump-store` ran.
        dumped_dir: Option<PathBuf>,
        /// Count of exported files under `dumped_dir`.
        dumped_files: usize,
        /// Non-fatal warnings emitted during discovery or journal startup.
        warnings: Vec<String>,
    },
}

/// Categorized failure produced by [`execute`], preserving [`runvil_types::Error`]
/// and its model-facing `Error::prose` text.
#[derive(Debug)]
pub enum HostError {
    /// Parse, input-validation, or configuration failure before execution.
    Parse {
        /// Underlying Runvil error with `at` resolved to local prompt paths.
        error: Box<Error>,
        /// Extra diagnostic notes (`searched`, `installed_packs`, etc.).
        notes: Vec<(&'static str, String)>,
        /// Extra JSON facts (`installed_packs`, `searched_plugin_dirs`).
        extra_facts: Vec<(&'static str, Value)>,
    },
    /// Plugin discovery or C-ABI load failure.
    Plugin {
        /// Underlying plugin load error.
        error: Box<Error>,
        /// Extra diagnostic notes (`plugin`, `additional_plugin_error`).
        notes: Vec<(&'static str, String)>,
        /// Extra JSON facts.
        extra_facts: Vec<(&'static str, Value)>,
    },
    /// Live runtime, model, tool, VFS, recorder, or output failure.
    Runtime {
        /// Underlying Runvil error with `at` resolved to local prompt paths.
        error: Box<Error>,
        /// Extra diagnostic notes (`installed_packs`, `searched_plugin_dirs`).
        notes: Vec<(&'static str, String)>,
    },
    /// SQLite journal open, read, fork, or export failure.
    Journal {
        /// Stable CLI diagnostic code (`journal.open_failed`, etc.).
        code: &'static str,
        /// Underlying journal error.
        source: Box<JournalError>,
    },
    /// Expected existing SQLite journal file did not exist on `replay`.
    JournalNotFound(PathBuf),
    /// Run exceeded `--timeout` seconds and was canceled.
    TimedOut {
        /// Configured timeout in seconds.
        seconds: u64,
    },
    /// Run was interrupted by `SIGINT` or `SIGTERM`.
    Interrupted {
        /// Signal name (`"SIGINT"` or `"SIGTERM"`).
        signal: &'static str,
    },
}

/// Failure bundle returned by [`execute`], pairing [`HostError`] with the
/// active secret [`Redactor`] and display context.
#[derive(Debug)]
pub struct HostFailure(Box<HostFailureInner>);

#[derive(Debug)]
struct HostFailureInner {
    kind: HostError,
    recording: Option<(RunId, PathBuf)>,
    checkpoint_pending: bool,
    redactor: Redactor,
    prompt_display: String,
    offline: bool,
}

impl HostFailure {
    /// Builds a [`HostFailure`] with its error kind, redactor, and prompt context.
    #[must_use]
    pub fn new(kind: HostError, redactor: Redactor, prompt_display: String, offline: bool) -> Self {
        Self(Box::new(HostFailureInner {
            kind,
            recording: None,
            checkpoint_pending: false,
            redactor,
            prompt_display,
            offline,
        }))
    }

    /// The run and journal available for inspection after a failed execution.
    #[must_use]
    pub fn recording(&self) -> Option<(RunId, &Path)> {
        self.0
            .recording
            .as_ref()
            .map(|(id, path)| (*id, path.as_path()))
    }

    fn with_recording(mut self, state: &JournalState) -> Self {
        if let Some(path) = &state.durable_path
            && let Some(id) = state.session.as_ref().and_then(Session::run_id)
        {
            self.0.recording = Some((id, path.clone()));
            self.0.checkpoint_pending = state.checkpoint_pending();
        }
        self
    }

    pub(crate) fn checkpoint_pending(&self) -> bool {
        self.0.checkpoint_pending
    }

    /// Categorized host failure.
    #[must_use]
    pub fn kind(&self) -> &HostError {
        &self.0.kind
    }

    /// Secret redactor populated with CLI, environment, and stored keys.
    #[must_use]
    pub fn redactor(&self) -> &Redactor {
        &self.0.redactor
    }

    /// Entry prompt display path for fix-hint rendering.
    #[must_use]
    pub fn prompt_display(&self) -> &str {
        &self.0.prompt_display
    }

    /// Whether `--offline` was enabled on the request.
    #[must_use]
    pub fn offline(&self) -> bool {
        self.0.offline
    }

    /// Returns the underlying [`runvil_types::Error`] (including model-facing
    /// `error.prose`) when this failure originated from a Runvil error.
    #[must_use]
    pub fn error(&self) -> Option<&Error> {
        match &self.0.kind {
            HostError::Parse { error, .. }
            | HostError::Plugin { error, .. }
            | HostError::Runtime { error, .. } => Some(error),
            HostError::Journal { .. }
            | HostError::JournalNotFound(_)
            | HostError::TimedOut { .. }
            | HostError::Interrupted { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelCause {
    Timeout(u64),
    Signal(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostDropMode {
    WaitGracefully,
    BoundedTimeout,
}

struct PreparedAssets {
    discovery: PromptDiscovery,
    plugins: Arc<Approved>,
    searched_plugin_dirs: Vec<PathBuf>,
    warnings: Vec<String>,
    raw_model: Option<String>,
}

#[derive(Default)]
struct JournalState {
    durable_path: Option<PathBuf>,
    handle: Option<Journal>,
    session: Option<Session>,
    pinned: Option<journal::Pinned>,
    abandon_pending: bool,
    pre_resolved_args: Option<String>,
    _path_guard: Option<broker::JournalPathGuard>,
}

impl JournalState {
    fn checkpoint_pending(&self) -> bool {
        self.abandon_pending
            || self
                .session
                .as_ref()
                .is_some_and(Session::checkpoint_pending)
    }

    async fn abandon(&mut self, reason: &str) {
        if let (Some(journal), Some(id)) = (
            &self.handle,
            self.session.as_ref().and_then(Session::run_id),
        ) {
            // A forced close goes through Journal, not Session. The first
            // checkpoint can report busy even when abandon itself succeeds.
            self.abandon_pending = match journal.abandon(id, reason).await {
                Ok(()) => !matches!(journal.checkpoint().await, Ok(true)),
                Err(JournalError::RunEnded(_)) => false,
                Err(_) => true,
            };
        }
    }
}

struct SharedHooks {
    runtime: SharedRuntime,
    cancel: Option<RunCancel>,
    progress: Option<RunProgress>,
}

struct ExecEnv {
    request: RunRequest,
    assets: PreparedAssets,
    jstate: JournalState,
    redactor: Redactor,
    hooks: SharedHooks,
}

const CLI_DOC_PACK: PackInfo = PackInfo::new("runvil/cli")
    .description("Command-line flags, subcommands, roles, credentials, and debugging workflows")
    .help(include_str!("../../../docs/cli.md"));

#[derive(Debug)]
struct CliDocPack;

impl Pack for CliDocPack {
    fn tools(&self) -> Vec<ToolDescriptor> {
        Vec::new()
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(async {
            let message = "runvil/cli offers no tools";
            Err(Error::new(ErrorCode::ToolBackend, message, message))
        })
    }
}

/// Renders Markdown documentation for `topics` (defaulting an empty slice to
/// [`HelpScope::Index`]) over the Plugins configured by `plugins`.
///
/// # Errors
/// Returns [`HostFailure`] if plugin discovery fails or any requested help
/// scope is unknown or unavailable.
pub fn render_help(plugins: &PluginOptions, topics: &[String]) -> Result<String, HostFailure> {
    SharedRuntime::new().render_help(plugins, topics)
}

impl SharedRuntime {
    /// Renders documentation from an approved selection without attaching a Host.
    ///
    /// # Errors
    /// Returns a failure for plugin discovery, loading or unknown help topics.
    pub fn render_help(
        &self,
        plugins: &PluginOptions,
        topics: &[String],
    ) -> Result<String, HostFailure> {
        let redactor = Redactor::from_env(None);
        self.check_scope()
            .map_err(|error| parse_failure(error, redactor.clone(), String::new(), true))?;

        let approved = if let Some(app) = &self.application {
            app.approved.clone()
        } else {
            let discovered = discover_plugins(&PluginSearchConfig {
                prompt_dir: None,
                cli_dirs: plugins.dirs.clone(),
                cli_files: plugins.files.clone(),
                user_dir: default_user_plugin_dir(),
                system_dir: sys::default_system_plugin_dir(),
                allow_user_dir: !plugins.no_user && !plugins.no_default,
                allow_system_dir: !plugins.no_system && !plugins.no_default,
                allow_builtins: !plugins.no_default,
            })
            .map_err(|error| {
                HostFailure::new(
                    HostError::Plugin {
                        error: Box::new(error),
                        notes: Vec::new(),
                        extra_facts: Vec::new(),
                    },
                    redactor.clone(),
                    String::new(),
                    true,
                )
            })?;
            Selection::new(discovered.files, discovered.load_builtins)
                .and_then(|selection| selection.install(serde_json::Map::default()))
                .map_err(|errors| {
                    HostFailure::new(
                        plugin_failure(errors, None),
                        redactor.clone(),
                        String::new(),
                        true,
                    )
                })?
        };
        let all = topics.iter().any(|t| t == "all");
        let index = topics.is_empty() || topics.iter().any(|t| t == "index");
        let scopes: Vec<_> = topics
            .iter()
            .filter(|t| !matches!(t.as_str(), "cli" | "workspaces"))
            .map(|t| HelpScope::from(t.as_str()))
            .collect();
        let mut markdown = if scopes.is_empty() && !index {
            String::new()
        } else {
            approved.set.help(&scopes).map_err(|error| {
                let error = if error.code == ErrorCode::InvalidValue {
                    with_fact(error, ErrorFact::Reason, "help_scope")
                } else {
                    error
                };
                HostFailure::new(
                    HostError::Parse {
                        error: Box::new(error),
                        notes: Vec::new(),
                        extra_facts: Vec::new(),
                    },
                    redactor,
                    String::new(),
                    true,
                )
            })?
        };
        if index {
            markdown.push_str("\n- `runvil/cli` (documentation only) — use `cli` for commands and flags.\n- `workspaces` — create a directory of prompts and open, query, check, run or close it with MCP.\n");
        }
        if all || topics.iter().any(|t| t == "cli") {
            markdown.push_str(if all { "\n### " } else { "\n# " });
            markdown.push_str("`runvil/cli` (documentation only)\n\n");
            markdown.push_str(include_str!("../../../docs/cli.md"));
        }
        if all || topics.iter().any(|t| t == "workspaces") {
            markdown.push('\n');
            markdown.push_str(include_str!("../../../docs/workspaces.md"));
        }
        Ok(markdown.split_inclusive('\n').map(pack_heading).collect())
    }

    /// Executes a request using this application and OS signal cancellation.
    ///
    /// # Errors
    /// Returns the same failures as [`execute`].
    pub async fn execute(&self, request: RunRequest) -> Result<RunOutcome, HostFailure> {
        execute_with_hooks(
            request,
            SharedHooks {
                runtime: self.clone(),
                cancel: None,
                progress: None,
            },
        )
        .await
    }
}

/// CLI documentation exists only while rendering help. Older Harness versions
/// also print scalar declarations, but prompt frontmatter requires a list.
fn pack_heading(line: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;

    let Some((prefix, rest)) = line.split_once(" `") else {
        return Cow::Borrowed(line);
    };
    if !matches!(prefix, "-" | "#" | "###") {
        return Cow::Borrowed(line);
    }
    let Some((fqn, declaration)) = rest.split_once("` (`uses: ") else {
        return Cow::Borrowed(line);
    };
    let Some((value, tail)) = declaration.split_once('`') else {
        return Cow::Borrowed(line);
    };
    if fqn == CLI_DOC_PACK.fqn {
        return Cow::Owned(format!("{prefix} `{fqn}` (documentation only{tail}"));
    }
    let Some((vendor, id)) = fqn.split_once('/') else {
        return Cow::Borrowed(line);
    };
    if value != id {
        return Cow::Borrowed(line);
    }
    let name = if vendor == "runvil" { id } else { fqn };
    Cow::Owned(format!("{prefix} `{fqn}` (`uses: [{name}]`{tail}"))
}

/// Executes, checks, or replays a Runvil prompt according to `request`.
///
/// # Errors
/// Returns [`HostFailure`] if CLI/environment setup, prompt or plugin
/// discovery, journal opening/forking, prompt parsing, model/tool execution,
/// or output writing fails, or if the run is canceled by timeout or signal.
pub async fn execute(request: RunRequest) -> Result<RunOutcome, HostFailure> {
    SharedRuntime::new().execute(request).await
}

/// Executes, checks, or replays a Runvil prompt using a process-wide
/// [`SharedRuntime`] (sharing the direct broker, loaded Plugins and
/// in-process journal path locking), external [`RunCancel`], and
/// optional live [`RunProgress`] observer.
///
/// Unlike [`execute`], this does not install per-run OS signal cancellation
/// listeners; callers steer cancellation explicitly via `cancel`.
///
/// # Errors
/// Returns [`HostFailure`] on setup, parse, plugin, journal, runtime, timeout,
/// or explicit cancellation failure.
pub async fn execute_shared(
    request: RunRequest,
    runtime: &SharedRuntime,
    cancel: RunCancel,
    progress: Option<RunProgress>,
) -> Result<RunOutcome, HostFailure> {
    let hooks = SharedHooks {
        runtime: runtime.clone(),
        cancel: Some(cancel),
        progress,
    };
    execute_with_hooks(request, hooks).await
}

async fn execute_with_hooks(
    request: RunRequest,
    hooks: SharedHooks,
) -> Result<RunOutcome, HostFailure> {
    let (host, env) = prepare_host_and_env(request, hooks).await?;
    let (result, drop_mode) = execute_with_host(&host, env).await;
    drop_host(host, drop_mode).await;
    result
}

fn request_redactor(request: &RunRequest, hooks: &SharedHooks) -> Redactor {
    let mut redactor = hooks
        .progress
        .as_ref()
        .and_then(|progress| progress.redactor.clone())
        .unwrap_or_else(|| Redactor::from_env(None));
    request.model.add_secrets(&mut redactor);
    redactor
}

async fn prepare_host_and_env(
    mut request: RunRequest,
    mut hooks: SharedHooks,
) -> Result<(Arc<Host>, ExecEnv), HostFailure> {
    let mut redactor = request_redactor(&request, &hooks);
    let offline = request.model.offline;
    let initial_display = request
        .prompt
        .as_ref()
        .map_or_else(String::new, |p| p.to_string_lossy().into_owned());

    if let Err(error) = hooks.runtime.check_scope() {
        return Err(parse_failure(error, redactor, initial_display, offline));
    }
    let (mut replay_preflight, replay_guard) = match request.journal.replay.clone() {
        Some(spec) => {
            let jpath = journal::resolve_journal_path(request.journal.journal.as_deref());
            let guard = match hooks.runtime.acquire_journal_path(&jpath) {
                Ok(g) => Some(g),
                Err(source) => {
                    return Err(HostFailure::new(
                        HostError::Journal {
                            code: "journal.in_use",
                            source: Box::new(source),
                        },
                        redactor,
                        initial_display,
                        offline,
                    ));
                }
            };
            request.journal.journal = Some(jpath);
            match journal::load_replay_preflight(
                request.journal.journal.as_deref(),
                spec,
                request.prompt.is_some(),
            )
            .await
            {
                Ok(pre) => (Some(pre), guard),
                Err(kind) => {
                    return Err(HostFailure::new(kind, redactor, initial_display, offline));
                }
            }
        }
        None => (None, None),
    };

    let mut archived = replay_preflight
        .as_mut()
        .and_then(|pre| pre.archived.take());
    if let Some(preflight) = &replay_preflight {
        preflight.constrain_plugins(&mut request.plugins);
    }
    if hooks.runtime.application.is_none()
        && hooks.runtime.credentials.is_some()
        && replay_preflight.is_some()
    {
        let startup = if offline || replay_preflight.as_ref().is_some_and(|p| p.playback) {
            Startup::Offline
        } else {
            Startup::Continuation
        };
        hooks.runtime = hooks
            .runtime
            .start(request.plugins.clone(), request.model.clone(), startup)
            .await
            .map_err(|error| {
                parse_failure(error, redactor.clone(), initial_display.clone(), offline)
            })?;
    }
    let app = hooks.runtime.application.as_deref();
    if let Some(app) = app {
        app.model.add_secrets(&mut redactor);
    }
    if let Err(error) = workspace::resolve(&hooks.runtime, &mut request, &mut archived).await {
        return Err(parse_failure(error, redactor, initial_display, offline));
    }
    let prompt_display = archived
        .as_ref()
        .map_or(initial_display, |a| a.prompt_display.clone());
    let (discovery, discovered_plugins) = match discover_all(
        app.is_some(),
        request.prompt.clone(),
        archived,
        request.include_dirs.clone(),
        request.plugins.clone(),
    )
    .await
    {
        Ok(pair) => pair,
        Err(kind) => return Err(HostFailure::new(kind, redactor, prompt_display, offline)),
    };

    assemble_host(
        request,
        discovery,
        discovered_plugins,
        (replay_preflight, replay_guard),
        redactor,
        hooks,
    )
    .await
}

async fn assemble_host(
    request: RunRequest,
    discovery: PromptDiscovery,
    discovered_plugins: DiscoveredPlugins,
    replay: (
        Option<journal::ReplayPreflight>,
        Option<broker::JournalPathGuard>,
    ),
    redactor: Redactor,
    hooks: SharedHooks,
) -> Result<(Arc<Host>, ExecEnv), HostFailure> {
    let offline = request.model.offline;
    let mut warnings = discovery.warnings.clone();
    warnings.extend(discovered_plugins.warnings.clone());
    let raw_model = hooks.runtime.default_model(&request.model);
    let jstate = match prepare_journal_state(
        &request,
        &discovery,
        raw_model.as_deref(),
        replay.0,
        replay.1,
        &hooks.runtime,
    )
    .await
    {
        Ok((state, j_warns)) => {
            warnings.extend(j_warns);
            state
        }
        Err(kind) => {
            return Err(HostFailure::new(
                kind,
                redactor,
                discovery.prompt_display,
                offline,
            ));
        }
    };

    let searched_plugin_dirs = hooks
        .runtime
        .application
        .as_ref()
        .map_or(discovered_plugins.searched_dirs, |app| {
            app.searched_dirs.clone()
        });
    let runtime = hooks.runtime.clone();
    let origin = request.origin.clone();
    let (host, plugins) = match tokio::task::spawn_blocking(move || {
        if let Some(app) = runtime.application {
            let host = if let Origin::Workspace(ws) = origin {
                ws.execution_host(offline).map_err(|err| vec![err])?
            } else {
                app.execution_host(offline)
            };
            return Ok((host, app.approved.clone()));
        }
        let selection = Selection::new(discovered_plugins.files, discovered_plugins.load_builtins)?;
        runtime.host_for_policy(&selection, !offline)
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(errors)) => {
            return Err(HostFailure::new(
                plugin_failure(errors, Some(&discovery)),
                redactor,
                discovery.prompt_display,
                offline,
            ));
        }
        Err(join_err) => {
            let err = make_failure_error(
                ErrorCode::Internal,
                format!("host initialization failed: {join_err}"),
            );
            return Err(HostFailure::new(
                HostError::Runtime {
                    error: Box::new(with_fact(err, ErrorFact::Reason, "host_init")),
                    notes: Vec::new(),
                },
                redactor,
                discovery.prompt_display,
                offline,
            ));
        }
    };

    warnings.extend_from_slice(&plugins.warnings);
    let assets = PreparedAssets {
        discovery,
        plugins,
        searched_plugin_dirs,
        warnings,
        raw_model,
    };
    Ok((
        host,
        ExecEnv {
            request,
            assets,
            jstate,
            redactor,
            hooks,
        },
    ))
}

async fn drop_host(host: Arc<Host>, mode: HostDropMode) {
    match mode {
        HostDropMode::WaitGracefully => {
            let _ = tokio::task::spawn_blocking(move || drop(host)).await;
        }
        HostDropMode::BoundedTimeout => {
            let _ = tokio::time::timeout(
                DROP_GRACE_WINDOW,
                tokio::task::spawn_blocking(move || drop(host)),
            )
            .await;
        }
    }
}

async fn discover_all(
    installed: bool,
    prompt: Option<PathBuf>,
    archived: Option<PromptDiscovery>,
    include_dirs: Vec<PathBuf>,
    plugins: PluginOptions,
) -> Result<(PromptDiscovery, DiscoveredPlugins), HostError> {
    tokio::task::spawn_blocking(move || {
        let discovery = match archived {
            Some(graph) => graph,
            None => AgentPromptFinder::discover(&prompt.unwrap_or_default(), &include_dirs)
                .map_err(|error| HostError::Parse {
                    error: Box::new(error),
                    notes: Vec::new(),
                    extra_facts: Vec::new(),
                })?,
        };
        if installed {
            return Ok((
                discovery,
                DiscoveredPlugins {
                    files: Vec::new(),
                    searched_dirs: Vec::new(),
                    warnings: Vec::new(),
                    load_builtins: false,
                },
            ));
        }
        let discovered = discover_plugins(&PluginSearchConfig {
            prompt_dir: None,
            cli_dirs: plugins.dirs,
            cli_files: plugins.files,
            user_dir: default_user_plugin_dir(),
            system_dir: sys::default_system_plugin_dir(),
            allow_user_dir: !plugins.no_user && !plugins.no_default,
            allow_system_dir: !plugins.no_system && !plugins.no_default,
            allow_builtins: !plugins.no_default,
        })
        .map_err(|error| HostError::Plugin {
            error: Box::new(error),
            notes: Vec::new(),
            extra_facts: Vec::new(),
        })?;
        Ok((discovery, discovered))
    })
    .await
    .map_err(|join_err| HostError::Runtime {
        error: Box::new(with_fact(
            make_failure_error(
                ErrorCode::Internal,
                format!("discovery task failed: {join_err}"),
            ),
            ErrorFact::Reason,
            "host_init",
        )),
        notes: Vec::new(),
    })?
}

async fn prepare_journal_state(
    request: &RunRequest,
    discovery: &PromptDiscovery,
    raw_model: Option<&str>,
    replay_preflight: Option<journal::ReplayPreflight>,
    replay_guard: Option<broker::JournalPathGuard>,
    runtime: &SharedRuntime,
) -> Result<(JournalState, Vec<String>), HostError> {
    let explicit_journal = journal::configured_journal_path(request.journal.journal.as_deref());
    let needs_journal = !request.check
        && (explicit_journal.is_some()
            || request.journal.stop.is_some()
            || request.journal.dump_store.is_some()
            || replay_preflight.is_some());
    if !needs_journal {
        return Ok((JournalState::default(), Vec::new()));
    }

    let finder = Arc::clone(&discovery.finder);
    let entry_name = discovery.entry_name.clone();
    let pre_parsed = tokio::task::spawn_blocking(move || Prompt::parse(&*finder, &entry_name))
        .await
        .map_err(|join_err| HostError::Runtime {
            error: Box::new(with_fact(
                make_failure_error(
                    ErrorCode::Internal,
                    format!("prompt parse task failed: {join_err}"),
                ),
                ErrorFact::Reason,
                "host_parse",
            )),
            notes: Vec::new(),
        })?
        .map_err(|error| enrich_parse_error(error, discovery, &[], &[]))?;

    let resolved_args = resolve_run_args(
        &pre_parsed,
        request.input.as_ref(),
        replay_preflight
            .as_ref()
            .map(|pre| pre.fallback_args.as_str()),
        OmittedArgsPolicy::Validate,
    )
    .map_err(|error| enrich_parse_error(error, discovery, &[], &[]))?;

    let jpath = explicit_journal.unwrap_or_else(journal::default_journal_path);
    let path_guard = if replay_guard.is_some() {
        replay_guard
    } else {
        Some(
            runtime
                .acquire_journal_path(&jpath)
                .map_err(|source| HostError::Journal {
                    code: "journal.in_use",
                    source: Box::new(source),
                })?,
        )
    };

    let launch = Launch {
        prompt: discovery.prompt_display.clone(),
        args: resolved_args.clone(),
        model: replay_preflight
            .as_ref()
            .filter(|pre| pre.spec.fork_point != runvil_journal::ForkPoint::Record(0))
            .map_or_else(
                || raw_model.map(str::to_owned),
                |pre| pre.model_from_parent.clone(),
            ),
    };
    let opened = journal::start_or_fork_session(
        &jpath,
        replay_preflight,
        launch,
        request.journal.stop.clone(),
    )
    .await?;

    Ok((
        JournalState {
            durable_path: (jpath.as_os_str() != ":memory:").then_some(jpath),
            handle: Some(opened.journal),
            session: Some(opened.session),
            pinned: opened.pinned,
            abandon_pending: false,
            pre_resolved_args: Some(resolved_args),
            _path_guard: path_guard,
        },
        opened.warnings,
    ))
}

async fn execute_with_host(
    host: &Arc<Host>,
    mut env: ExecEnv,
) -> (Result<RunOutcome, HostFailure>, HostDropMode) {
    let prompt_display = env.assets.discovery.prompt_display.clone();
    let offline = env.request.model.offline;
    let fail = |kind: HostError, redactor: Redactor| {
        (
            Err(HostFailure::new(
                kind,
                redactor,
                prompt_display.clone(),
                offline,
            )),
            HostDropMode::WaitGracefully,
        )
    };

    let parsed = match parse_with_host(host, &env.assets).await {
        Ok(prompt) => prompt,
        Err(kind) => return fail(kind, env.redactor),
    };

    if env.request.check
        && let Err(error) = check_prompt_versions(&parsed)
    {
        let kind = enrich_parse_error(error, &env.assets.discovery, &[], &[]);
        return fail(kind, env.redactor);
    }

    let included_prompts = parsed.linked().count();
    let args_json = match resolve_or_take_args(
        &env.request,
        &parsed,
        &mut env.jstate,
        &env.assets.discovery,
    ) {
        Ok(json) => json,
        Err(kind) => return fail(kind, env.redactor),
    };

    if env.request.check {
        return (
            Ok(RunOutcome::CheckPassed {
                prompt_name: env.assets.discovery.entry_name,
                included_prompts,
                plugins_loaded: env.assets.plugins.active.len(),
                warnings: env.assets.warnings,
            }),
            HostDropMode::WaitGracefully,
        );
    }

    let (setup, recorder) =
        match build_run_setup(host, &mut env, &parsed, included_prompts, args_json).await {
            Ok(pair) => pair,
            Err(kind) => return fail(kind, env.redactor),
        };

    drive_and_finalize(host, parsed, setup, recorder, env).await
}

/// Mirror the Engine's start check without stepping a run. `linked()` already
/// covers the transitive closure in the order the Engine checks it.
fn check_prompt_versions(root: &Prompt) -> Result<(), Error> {
    for prompt in std::iter::once(root).chain(root.linked().map(Arc::as_ref)) {
        let frontmatter = prompt.frontmatter();
        let (code, message, advice) = match frontmatter.runvil() {
            Some(0) => continue,
            Some(version) => (
                ErrorCode::UnsupportedVersion,
                format!("unsupported runvil version: {version} (this build supports major 0)"),
                ErrorCode::UnsupportedVersion.prose(),
            ),
            None => (
                ErrorCode::StructureInvalid,
                String::from("not a runvil prompt: no runvil version"),
                "Add `runvil: 0` to the frontmatter.",
            ),
        };
        // The public Prompt API exposes the file but no frontmatter key spans.
        let prose = format!("{}: {message}. {advice}", prompt.file());
        let error = with_fact(
            Error::new(code, message, prose),
            ErrorFact::Name,
            frontmatter.name(),
        );
        return Err(with_fact(error, ErrorFact::Path, prompt.file()));
    }
    Ok(())
}

async fn parse_with_host(
    host: &Arc<Host>,
    assets: &PreparedAssets,
) -> Result<Arc<Prompt>, HostError> {
    let parse_host = Arc::clone(host);
    let parse_name = assets.discovery.entry_name.clone();
    let finder = Arc::clone(&assets.discovery.finder);
    let parsed_result =
        tokio::task::spawn_blocking(move || parse_host.parse_with(&*finder, &parse_name))
            .await
            .map_err(|join_err| HostError::Runtime {
                error: Box::new(with_fact(
                    make_failure_error(
                        ErrorCode::Internal,
                        format!("prompt parse task failed: {join_err}"),
                    ),
                    ErrorFact::Reason,
                    "host_parse",
                )),
                notes: Vec::new(),
            })?;
    parsed_result.map_err(|error| {
        let installed_packs = collect_pack_fqns(host);
        enrich_parse_error(
            error,
            &assets.discovery,
            &assets.searched_plugin_dirs,
            &installed_packs,
        )
    })
}

fn resolve_or_take_args(
    request: &RunRequest,
    parsed: &Prompt,
    jstate: &mut JournalState,
    discovery: &PromptDiscovery,
) -> Result<String, HostError> {
    if let Some(resolved) = jstate.pre_resolved_args.take() {
        return Ok(resolved);
    }
    let policy = if request.check {
        OmittedArgsPolicy::AllowEmpty
    } else {
        OmittedArgsPolicy::Validate
    };
    resolve_run_args(parsed, request.input.as_ref(), None, policy)
        .map_err(|error| enrich_parse_error(error, discovery, &[], &[]))
}

async fn build_run_setup(
    host: &Host,
    env: &mut ExecEnv,
    parsed: &Prompt,
    included_prompts: usize,
    args_json: String,
) -> Result<(RunSetup, Option<Arc<TraceRecorder>>), HostError> {
    let vfs = live::vfs(env)
        .map_err(|error| enrich_parse_error(error, &env.assets.discovery, &[], &[]))?;
    let routing = live::Routing::new(env).await.map_err(|error| {
        if error.code == ErrorCode::Canceled {
            return HostError::Interrupted { signal: "CANCEL" };
        }
        let packs = collect_pack_fqns(host);
        enrich_parse_error(
            error,
            &env.assets.discovery,
            &env.assets.searched_plugin_dirs,
            &packs,
        )
    })?;

    let resources = if env.hooks.runtime.application.is_some() {
        Ok(runvil::harness::HostResources::new())
    } else {
        routing.resources()
    }
    .map_err(|error| plugin_failure(vec![error], Some(&env.assets.discovery)))?;
    let (routes, search_rps) = routing.metadata();
    if let Some(session) = &env.jstate.session {
        let metadata = metadata::snapshot(env, routes, search_rps);
        session
            .set_metadata(metadata)
            .map_err(|source| HostError::Journal {
                code: "journal.metadata_failed",
                source: Box::new(source),
            })?;
    }
    let trace_recorder = open_trace_recorder(
        env,
        parsed.frontmatter().name(),
        included_prompts,
        routes.trace_origin(),
    )
    .map_err(|error| HostError::Runtime {
        error: Box::new(error),
        notes: Vec::new(),
    })?;

    if let Some(ref session) = env.jstate.session {
        let trace_obs = trace_recorder
            .as_ref()
            .map(|rec| Arc::clone(rec) as Arc<dyn RecordObserver>);
        if let Some(ref prog) = env.hooks.progress {
            session.set_observer(Arc::new(ProgressObserver::new(
                trace_obs,
                prog.clone(),
                env.redactor.clone(),
            )));
        } else if let Some(obs) = trace_obs {
            session.set_observer(obs);
        }
    }
    let recorder = || -> Arc<dyn RunRecorder> {
        let base_recorder: Arc<dyn RunRecorder> = match &trace_recorder {
            Some(recorder) => Arc::clone(recorder) as Arc<dyn RunRecorder>,
            None => Arc::new(NoopRecorder::new()),
        };
        match &env.hooks.progress {
            Some(prog) => Arc::new(ProgressRecorder::new(
                base_recorder,
                prog.clone(),
                env.redactor.clone(),
            )),
            None => base_recorder,
        }
    };
    let setup = routing
        .setup(env.jstate.session.as_ref(), recorder, args_json)
        .map_err(|error| enrich_parse_error(error, &env.assets.discovery, &[], &[]))?;
    let setup = if env.request.model.offline
        && env.jstate.pinned.is_none()
        && env.hooks.runtime.application.is_some()
    {
        setup.live_services(Arc::new(workspace::Offline))
    } else {
        setup
    };
    Ok((setup.vfs(vfs).resources(resources), trace_recorder))
}

async fn drive_and_finalize(
    host: &Arc<Host>,
    parsed: Arc<Prompt>,
    setup: RunSetup,
    trace_recorder: Option<Arc<TraceRecorder>>,
    mut env: ExecEnv,
) -> (Result<RunOutcome, HostFailure>, HostDropMode) {
    let prompt_display = env.assets.discovery.prompt_display.clone();
    let offline = env.request.model.offline;
    let harness = Harness::new(Arc::clone(host), parsed, setup);
    let control = harness.control();

    let mut run_future = Box::pin(harness.run());
    let timeout = env
        .request
        .timeout
        .map(|secs| Duration::from_secs(secs.get()));
    let external_cancel = env.hooks.cancel.clone();
    let report_result =
        match drive_with_limits(&mut run_future, &control, timeout, external_cancel.as_ref()).await
        {
            Ok(res) => res,
            Err(cause) => {
                return handle_cancel(cause, run_future, trace_recorder.as_ref(), env).await;
            }
        };
    drop(run_future);

    let report = match report_result {
        Ok(report) => report,
        Err(error) => {
            let reason = env.redactor.redact_str(&error.message);
            env.jstate.abandon(&reason).await;
            let kind = enrich_runtime_error(error, host, &env.assets);
            return (
                Err(
                    HostFailure::new(kind, env.redactor, prompt_display, offline)
                        .with_recording(&env.jstate),
                ),
                HostDropMode::WaitGracefully,
            );
        }
    };

    for warning in &mut env.assets.warnings {
        *warning = env.redactor.redact_str(warning).into_owned();
    }
    let outcome = finalize_report(report, host, &env.request, env.assets, &env.jstate).await;
    let mapped = outcome.map_err(|kind| {
        HostFailure::new(kind, env.redactor, prompt_display, offline).with_recording(&env.jstate)
    });
    (mapped, HostDropMode::WaitGracefully)
}

async fn handle_cancel<F>(
    cause: CancelCause,
    mut run_future: Pin<Box<F>>,
    trace_recorder: Option<&Arc<TraceRecorder>>,
    mut env: ExecEnv,
) -> (Result<RunOutcome, HostFailure>, HostDropMode)
where
    F: std::future::Future<Output = Result<RunReport, Error>>,
{
    let prompt_display = env.assets.discovery.prompt_display;
    let offline = env.request.model.offline;
    let grace = tokio::time::timeout(CANCEL_GRACE_WINDOW, &mut run_future).await;
    drop(run_future);
    if let Some(recorder) = trace_recorder {
        let reason = match cause {
            CancelCause::Timeout(_) => "timeout",
            CancelCause::Signal(name) => name,
        };
        recorder.emit_forced_cancel(reason);
    }
    let (kind, abandon_msg) = match cause {
        CancelCause::Timeout(seconds) => (
            HostError::TimedOut { seconds },
            format!("run exceeded wall-clock timeout of {seconds}s and was canceled"),
        ),
        CancelCause::Signal(signal) => (
            HostError::Interrupted { signal },
            format!("run canceled by {signal}"),
        ),
    };
    if !matches!(grace, Ok(Ok(_))) {
        env.jstate.abandon(&abandon_msg).await;
    }
    let drop_mode = if grace.is_ok() {
        HostDropMode::WaitGracefully
    } else {
        HostDropMode::BoundedTimeout
    };
    (
        Err(
            HostFailure::new(kind, env.redactor, prompt_display, offline)
                .with_recording(&env.jstate),
        ),
        drop_mode,
    )
}

async fn finalize_report(
    report: RunReport,
    host: &Host,
    request: &RunRequest,
    mut assets: PreparedAssets,
    jstate: &JournalState,
) -> Result<RunOutcome, HostError> {
    if jstate.checkpoint_pending() {
        assets.warnings.push(CHECKPOINT_PENDING.into());
    }
    if let Some(ref session) = jstate.session
        && let Some(hit) = session.breakpoint_hit()
    {
        let run_id = report.run_id;
        let pause_cutoff = usize::try_from(hit.pause_seq).ok();
        let dump_fut = journal::maybe_dump_store(
            jstate.handle.as_ref(),
            run_id,
            pause_cutoff,
            request.journal.dump_store.as_deref(),
        );
        let info_fut = async {
            match jstate.handle.as_ref() {
                Some(journal) => journal.run_info(run_id).await.map_or((None, 0), |info| {
                    (info.parent_run_id, info.replayed_records)
                }),
                None => (None, 0),
            }
        };
        let (dumped_res, (parent_run_id, replayed_records)) = tokio::join!(dump_fut, info_fut);
        let (dumped_dir, dumped_files) = dumped_res?;
        return Ok(RunOutcome::Paused {
            run_id,
            parent_run_id,
            replayed_records,
            hit,
            dumped_dir,
            dumped_files,
            warnings: assets.warnings,
        });
    }

    let recorded_run_id = jstate.session.as_ref().and_then(Session::run_id);
    let output = match report.result {
        Ok(output) => output,
        Err(error) => {
            // Documented best-effort store export on runtime failure so the primary
            // runtime error is always surfaced cleanly.
            if let Some(run_id) = recorded_run_id {
                let _ = journal::maybe_dump_store(
                    jstate.handle.as_ref(),
                    run_id,
                    None,
                    request.journal.dump_store.as_deref(),
                )
                .await;
            }
            return Err(enrich_runtime_error(error, host, &assets));
        }
    };

    let dump_fut = async {
        match recorded_run_id {
            Some(run_id) => {
                journal::maybe_dump_store(
                    jstate.handle.as_ref(),
                    run_id,
                    None,
                    request.journal.dump_store.as_deref(),
                )
                .await
            }
            None => Ok((None, 0)),
        }
    };
    let usage_fut = async {
        match (jstate.handle.as_ref(), recorded_run_id) {
            (Some(journal), Some(run_id)) => journal
                .usage_report(run_id, None, None)
                .await
                .ok()
                .map(|rep| rep.totals),
            _ => None,
        }
    };
    let (dumped_res, usage) = tokio::join!(dump_fut, usage_fut);
    let (dumped_dir, dumped_files) = dumped_res?;

    let output = if let Some(output_path) = &request.output {
        output::write_output_atomic_async(output_path.clone(), output)
            .await
            .map_err(|error| HostError::Runtime {
                error: Box::new(error),
                notes: Vec::new(),
            })?;
        None
    } else {
        Some(output)
    };

    Ok(RunOutcome::Completed {
        output,
        run_id: recorded_run_id,
        usage,
        dumped_dir,
        dumped_files,
        warnings: assets.warnings,
    })
}

fn open_trace_recorder(
    env: &ExecEnv,
    prompt_name: &str,
    included_prompts: usize,
    model_origin: Option<String>,
) -> Result<Option<Arc<TraceRecorder>>, Error> {
    let Some(target) = env.request.trace.as_ref() else {
        return Ok(None);
    };
    let active_plugins = &env.assets.plugins.active;
    let plugins = active_plugins
        .iter()
        .map(|plugin| format!("{}@{}", plugin.name(), plugin.version()))
        .collect::<Vec<_>>();
    let header = TraceRunHeader {
        prompt: env.assets.discovery.prompt_display.clone(),
        model_origin,
        offline: env.request.model.offline,
        plugins,
    };
    let recorder = TraceRecorder::open(target, env.redactor.clone(), header)?;
    for plugin in active_plugins {
        recorder.emit_plugin_loaded(plugin.name(), plugin.version(), plugin.source())?;
    }
    recorder.emit_prompt_parsed(
        &env.assets.discovery.prompt_display,
        prompt_name,
        included_prompts,
    )?;
    Ok(Some(Arc::new(recorder)))
}

fn resolve_run_args(
    prompt: &Prompt,
    input: Option<&InputSource>,
    fallback_args: Option<&str>,
    policy: OmittedArgsPolicy,
) -> Result<String, Error> {
    if input.is_none()
        && let Some(raw_json) = fallback_args
    {
        return args::resolve_args(
            prompt,
            Some(&InputSource::Inline(raw_json.to_owned())),
            policy,
        );
    }
    args::resolve_args(prompt, input, policy)
}

fn plugin_failure(errors: Vec<Error>, discovery: Option<&PromptDiscovery>) -> HostError {
    let mut failures = errors.into_iter();
    let mut primary = failures
        .next()
        .unwrap_or_else(|| Error::specific(ErrorCode::Internal, "missing plugin error"));
    if let Some(discovery) = discovery {
        resolve_error_file_in_place(&mut primary, &discovery.finder.to_prompt_paths());
    }
    let mut notes = Vec::new();
    if let Some(path) = primary.facts.get(&ErrorFact::Path).and_then(Value::as_str) {
        notes.push(("plugin", path.to_owned()));
    }
    for extra in failures {
        notes.push(("additional_plugin_error", extra.message));
    }
    HostError::Plugin {
        error: Box::new(primary),
        notes,
        extra_facts: Vec::new(),
    }
}

fn enrich_parse_error(
    mut error: Error,
    discovery: &PromptDiscovery,
    searched_plugin_dirs: &[PathBuf],
    installed_packs: &[String],
) -> HostError {
    let prompt_paths = discovery.finder.to_prompt_paths();
    resolve_error_file_in_place(&mut error, &prompt_paths);

    let is_missing_include = error.code == ErrorCode::NotFound
        && error.at.is_some()
        && error.facts.contains_key(&ErrorFact::Name);
    let mut notes = Vec::new();
    let mut extra_facts = Vec::new();

    if is_missing_include && !discovery.searched_dirs.is_empty() {
        let searched = discovery
            .searched_dirs
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        notes.push(("searched", searched));
    }

    append_pack_notes(
        &error,
        searched_plugin_dirs,
        installed_packs,
        &mut notes,
        &mut extra_facts,
    );

    HostError::Parse {
        error: Box::new(error),
        notes,
        extra_facts,
    }
}

fn enrich_runtime_error(error: Error, host: &Host, assets: &PreparedAssets) -> HostError {
    let mut error = error;
    let prompt_paths = assets.discovery.finder.to_prompt_paths();
    resolve_error_file_in_place(&mut error, &prompt_paths);

    let installed_packs = collect_pack_fqns(host);
    let mut notes = Vec::new();
    let mut extra_facts = Vec::new();
    append_pack_notes(
        &error,
        &assets.searched_plugin_dirs,
        &installed_packs,
        &mut notes,
        &mut extra_facts,
    );
    HostError::Runtime {
        error: Box::new(error),
        notes,
    }
}

fn append_pack_notes(
    error: &Error,
    searched_plugin_dirs: &[PathBuf],
    installed_packs: &[String],
    notes: &mut Vec<(&'static str, String)>,
    extra_facts: &mut Vec<(&'static str, Value)>,
) {
    let show = !installed_packs.is_empty()
        && ((error.code == ErrorCode::RequirementsUnmet
            && error.facts.get(&ErrorFact::Reason).and_then(Value::as_str)
                != Some("model_absent"))
            || error.code == ErrorCode::UnboundTool);
    if !show {
        return;
    }
    extra_facts.push((
        "installed_packs",
        Value::Array(installed_packs.iter().cloned().map(Value::String).collect()),
    ));
    notes.push(("installed_packs", installed_packs.join(", ")));

    if !searched_plugin_dirs.is_empty() {
        let dirs: Vec<String> = searched_plugin_dirs
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect();
        let joined = dirs.join(", ");
        extra_facts.push((
            "searched_plugin_dirs",
            Value::Array(dirs.into_iter().map(Value::String).collect()),
        ));
        notes.push(("searched_plugin_dirs", joined));
    }
}

fn resolve_error_file_in_place(error: &mut Error, prompt_paths: &BTreeMap<String, PathBuf>) {
    if let Some(at) = &mut error.at
        && let Some(resolved) = prompt_paths.get(&at.file)
    {
        at.file = resolved.to_string_lossy().into_owned();
    }
}

fn parse_failure(
    error: Error,
    redactor: Redactor,
    prompt_display: String,
    offline: bool,
) -> HostFailure {
    HostFailure::new(
        HostError::Parse {
            error: Box::new(error),
            notes: Vec::new(),
            extra_facts: Vec::new(),
        },
        redactor,
        prompt_display,
        offline,
    )
}

fn collect_pack_fqns(host: &Host) -> Vec<String> {
    host.packs().map(|pack| pack.fqn.to_string()).collect()
}

fn build_vfs(workdir: Option<&Path>) -> Result<VfsRef, Error> {
    let Some(workdir) = workdir else {
        return Ok(VfsRef::default());
    };
    let backend = RealBackend::rooted(workdir).map_err(|vfs_err| {
        let err = make_failure_error(
            ErrorCode::InvalidPath,
            format!("invalid --workdir {}: {vfs_err}", workdir.display()),
        );
        let err = with_fact(err, ErrorFact::Path, workdir.to_string_lossy().into_owned());
        with_fact(err, ErrorFact::Reason, "workdir_invalid")
    })?;
    Ok(VfsRef::builder().mount("/", backend).build())
}

async fn drive_with_limits<F, T>(
    run_future: &mut Pin<Box<F>>,
    control: &RunControl,
    timeout: Option<Duration>,
    external_cancel: Option<&RunCancel>,
) -> Result<T, CancelCause>
where
    F: std::future::Future<Output = T>,
{
    let timeout_secs = timeout.map_or(0, |duration| duration.as_secs());
    let sleep = async {
        match timeout {
            Some(duration) => tokio::time::sleep(duration).await,
            None => std::future::pending::<()>().await,
        }
    };

    if let Some(cancel) = external_cancel {
        tokio::select! {
            biased;
            result = &mut *run_future => Ok(result),
            () = cancel.canceled() => {
                control.cancel();
                Err(CancelCause::Signal("CANCEL"))
            }
            () = sleep => {
                control.cancel();
                Err(CancelCause::Timeout(timeout_secs))
            }
        }
    } else {
        tokio::select! {
            biased;
            result = &mut *run_future => Ok(result),
            () = sleep => {
                control.cancel();
                Err(CancelCause::Timeout(timeout_secs))
            }
            signal = sys::shutdown_signal() => {
                control.cancel();
                Err(CancelCause::Signal(signal))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use runvil_journal::{ForkPoint, StopCondition};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn runs_model_free_prompt_with_inline_input_and_check_mode() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("diligence.md");
        fs::write(
            &prompt,
            "---\nname: diligence\ndescription: Echo input\nrunvil: 0\n---\n\n## Answer\n\n```lua\nreturn 'Target: ' .. args.text\n```\n",
        )
        .unwrap();

        let mut check_req = test_request(prompt.clone());
        check_req.check = true;
        check_req.input = Some(InputSource::Inline(String::from("Alphabet Inc.")));
        let checked = execute(check_req).await.unwrap();
        assert_eq!(
            checked,
            RunOutcome::CheckPassed {
                prompt_name: String::from("diligence.md"),
                included_prompts: 0,
                plugins_loaded: 5,
                warnings: Vec::new(),
            }
        );

        let mut run_req = test_request(prompt);
        run_req.model.offline = true;
        run_req.input = Some(InputSource::Inline(String::from("Alphabet Inc.")));
        let ran = execute(run_req).await.unwrap();
        assert_eq!(
            ran,
            RunOutcome::Completed {
                output: Some(String::from("Target: Alphabet Inc.")),
                run_id: None,
                usage: None,
                dumped_dir: None,
                dumped_files: 0,
                warnings: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn scoped_runs_isolate_root_linked_prompts_workdirs_and_journals() {
        let temp = TempDir::new().unwrap();
        let runtime = SharedRuntime::new().open_host_scope();
        let run = |name: &'static str| {
            let dir = temp.path().join(name);
            fs::create_dir(&dir).unwrap();
            let prompt = dir.join("main.md");
            fs::write(&prompt, format!(
                "---\nname: main\ndescription: Main\nrunvil: 0\nuses: [std]\nprompts: [worker.md]\n---\n\n\
                 ## Run\n\n```lua\nlocal child = execute('worker.md', {{}})\nlocal text = tools.call('std/read', {{ path = '/note.txt' }})\nreturn '{name}:' .. child .. ':' .. text\n```\n"
            )).unwrap();
            fs::write(dir.join("worker.md"), format!(
                "---\nname: worker\ndescription: Worker\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn '{name}'\n```\n"
            )).unwrap();
            fs::write(dir.join("note.txt"), name).unwrap();
            let mut req = test_request(prompt);
            req.model.offline = true;
            req.journal.journal = Some(dir.join("journal.db"));
            req.workdir = Some(dir);
            let runtime = runtime.clone();
            async move {
                let journal = req.journal.journal.clone();
                let RunOutcome::Completed {
                    output,
                    run_id: Some(id),
                    ..
                } = execute_shared(req, &runtime, RunCancel::new(), None)
                    .await
                    .unwrap()
                else {
                    panic!("expected recorded completion");
                };
                assert_eq!(output.unwrap(), format!("{name}:{name}:{name}"));
                let query = crate::inspect::InspectQuery::summary(id, journal);
                let summary = crate::inspect::inspect_run_json(&query, &Redactor::default())
                    .await
                    .unwrap();
                assert_eq!(summary["usage"]["tool_calls"], 1);
            }
        };
        tokio::join!(run("left"), run("right"));
    }

    #[tokio::test]
    async fn help_check_retry_and_active_run_share_an_owner_but_not_credentials() {
        if !routing_tests::isolated_test(
            "runner::tests::help_check_retry_and_active_run_share_an_owner_but_not_credentials",
            &[],
        ) {
            return;
        }
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("search.md");
        fs::write(
            &prompt,
            "---\nname: search\ndescription: Search\nrunvil: 0\nuses: [web]\n---\n\n\
             ## Run\n\n```lua\nreturn tools.call('web/search', { query = 'local' })\n```\n",
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut req = test_request(prompt);
        req.model.endpoints = runvil_keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints;
        req.model.model = Some("unsloth/unused".into());
        req.model.stored_brave_url =
            Some(format!("http://{}/res/v1", listener.local_addr().unwrap()));
        let app = SharedRuntime::new();
        let scope = app.open_host_scope();
        let other = app.open_host_scope();
        let help = scope
            .render_help(&req.plugins, &[String::from("web/search")])
            .unwrap();
        assert!(help.contains("web/search"));
        req.check = true;
        scope.execute(req.clone()).await.unwrap();
        req.check = false;

        let brave = async {
            use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

            for key in ["bad", "first", "second"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
                }
                let headers = headers.to_ascii_lowercase();
                assert!(headers.contains(&format!("x-subscription-token: {key}\r\n")));
                assert!(!headers.contains("authorization:"));
                assert!(headers.starts_with("get /res/v1/web/search?"));
                assert!(headers.contains("q=local"));
                let (status, body) = if key == "bad" {
                    ("401 Unauthorized", json!({"error": {"message": "retry"}}))
                } else {
                    if key == "second" {
                        scope.close_host_scope();
                    }
                    (
                        "200 OK",
                        json!({"web":{"results":[{"url":"https://example.org", "title":key,"description":"ok"}]}}),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.to_string().len()
                );
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        };
        let exercise = async {
            req.model.brave_key = Some(String::from("bad"));
            assert!(scope.execute(req.clone()).await.is_err());
            for key in ["first", "second"] {
                req.model.brave_key = Some(key.to_owned());
                let RunOutcome::Completed {
                    output: Some(text), ..
                } = scope.execute(req.clone()).await.unwrap()
                else {
                    panic!("expected search output");
                };
                assert!(text.contains(key));
            }
            req.check = true;
            assert!(scope.execute(req.clone()).await.is_err());
            other.execute(req).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(brave, Box::pin(exercise));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn resolves_include_dirs_in_cli_priority_order_with_duplicate_warning() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        let entry_dir = dir.join("entry");
        let first_inc = dir.join("inc1");
        let second_inc = dir.join("inc2");
        for sub in [&entry_dir, &first_inc, &second_inc] {
            fs::create_dir_all(sub).unwrap();
        }

        fs::write(
            first_inc.join("worker.md"),
            "---\nname: worker\ndescription: First\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'from-first'\n```\n",
        )
        .unwrap();
        fs::write(
            second_inc.join("worker.md"),
            "---\nname: worker\ndescription: Second\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'from-second'\n```\n",
        )
        .unwrap();
        let main = entry_dir.join("main.md");
        fs::write(
            &main,
            "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [worker.md]\n---\n\n## Run\n\n```lua\nreturn execute('worker.md', {})\n```\n",
        )
        .unwrap();

        let mut req = test_request(main);
        req.model.offline = true;
        req.include_dirs = vec![first_inc.clone(), second_inc.clone()];
        let RunOutcome::Completed {
            output, warnings, ..
        } = execute(req).await.unwrap()
        else {
            panic!("expected Completed");
        };
        assert_eq!(output, Some(String::from("from-first")));
        assert_eq!(
            warnings,
            vec![format!(
                "duplicate prompt \"worker.md\" found in {}; using {}",
                second_inc.to_string_lossy(),
                first_inc.to_string_lossy(),
            )]
        );
    }

    #[tokio::test]
    async fn streams_redacted_jsonl_trace_and_writes_output_atomically() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        let workdir = dir.join("work");
        fs::create_dir_all(&workdir).unwrap();
        fs::write(workdir.join("note.txt"), "hello world").unwrap();

        let prompt = dir.join("main.md");
        fs::write(
            &prompt,
            "---\nname: main\ndescription: Uses plugins\nrunvil: 0\nuses: [std, urls, lexical]\n---\n\n## Run\n\n```lua\nlocal parsed = urls.parse('https://abc.xyz/investor')\nassert(lexical.normalize('  a\u{2014}b  ') == 'a - b')\nlocal text = tools.call('std/read', { path = '/note.txt' })\ntools.call('std/write', { path = '/secret.txt', contents = 'super-secret-key-xyz' })\nlocal sec = tools.call('std/read', { path = '/secret.txt' })\nreturn parsed.host .. '|' .. text .. '|' .. (sec:find('super-secret', 1, true) and 'ok' or 'no')\n```\n",
        )
        .unwrap();

        let out_path = dir.join("out/report.md");
        let trace_path = dir.join("traces/run.jsonl");

        let mut req = test_request(prompt);
        req.model.offline = true;
        req.output = Some(out_path.clone());
        req.trace = Some(TraceTarget::File(trace_path.clone()));
        req.workdir = Some(workdir);
        req.model.brave_key = Some(String::from("super-secret-key-xyz"));
        let outcome = execute(req).await.unwrap();
        assert!(matches!(
            outcome,
            RunOutcome::Completed { output: None, .. }
        ));
        assert_eq!(
            fs::read_to_string(&out_path).unwrap(),
            "abc.xyz|hello world|ok"
        );

        let trace_text = fs::read_to_string(&trace_path).unwrap();
        assert!(!trace_text.contains("super-secret-key-xyz"), "{trace_text}");
        let records: Vec<Value> = trace_text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.first().unwrap()["kind"], json!("plugin_loaded"));
        assert_eq!(records.last().unwrap()["kind"], json!("run_end"));
        assert_eq!(
            records.last().unwrap()["payload"]["status"],
            json!("succeeded")
        );
    }

    #[tokio::test]
    async fn explicit_plugin_failure_surfaces_plugin_load_error_and_prose() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("p.md");
        fs::write(
            &prompt,
            "---\nname: p\ndescription: P\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();

        let mut req = test_request(prompt);
        req.check = true;
        req.plugins.files = vec![temp.path().join("missing_plugin.dylib")];
        let failure = execute(req).await.unwrap_err();
        assert!(matches!(failure.kind(), HostError::Plugin { .. }));
        let err = failure.error().unwrap();
        assert_eq!(err.code, ErrorCode::PluginLoadFailed);
        assert!(!err.prose.is_empty());
    }

    #[test]
    fn direct_provider_slug_without_api_key_preserves_prose() {
        let options = ModelOptions {
            endpoints: runvil_keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|_| None)
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let err = broker::resolve_endpoint(&options, "stepfun/step-2").unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidValue);
        assert!(err.message.contains("STEPFUN_API_KEY"));
        assert!(!err.prose.is_empty());
    }

    #[test]
    fn invalid_override_rejects_only_the_selected_endpoint_including_aliases() {
        let options = ModelOptions {
            invalid_endpoint_urls: vec!["gemini".into(), "lab".into()],
            ..Default::default()
        };
        for slug in ["gemini/test", "google/test", "lab/private"] {
            let err = broker::resolve_endpoint(&options, slug).unwrap_err();
            assert_eq!(err.facts[&ErrorFact::Reason], "provider_config");
            assert!(err.message.contains("URL"));
        }
    }

    #[test]
    fn endpoint_routes_keep_model_paths_and_local_ports() {
        let options = ModelOptions {
            endpoints: runvil_keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|key| match key {
                    "UNSLOTH_BASE_URL" => Some("http://localhost:9999/v1".into()),
                    "GEMINI_API_KEY" | "OPENROUTER_API_KEY" | "RUNPOD_API_KEY" => {
                        Some("test-only".into())
                    }
                    _ => None,
                })
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let route = |slug| broker::resolve_endpoint(&options, slug).unwrap();
        let (local, model) = route("unsloth-desktop/qwen3");
        assert_eq!((local.id(), model.name()), ("unsloth", "qwen3"));
        assert_eq!(local.base_url().url(), "http://localhost:9999/v1");
        assert!(local.key().is_none());
        assert_eq!(route("google/model").0.id(), "gemini");
        assert_eq!(route("openrouter/google/model").1.name(), "google/model");
        let (pod, model) = route("runpod/lab/team/model");
        assert_eq!(
            pod.base_url().url(),
            "https://api.runpod.ai/v2/lab/openai/v1"
        );
        assert_eq!(model.name(), "team/model");
        assert!(broker::resolve_endpoint(&options, "runpod/model").is_err());
        assert!(!format!("{options:?}").contains("test-only"));
    }

    #[tokio::test]
    async fn records_journal_pauses_at_breakpoint_dumps_store_and_replays_single_open() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        let journal_path = dir.join("runs.db");
        let dump_dir = dir.join("snap");
        let prompt = dir.join("pipe.md");
        fs::write(
            &prompt,
            "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
             ## Step1\n\n```lua\nstore.write('s1.md', 'stage-1-ok')\nvar.s1 = 'stage-1-ok'\n```\n\n\
             ## Step2\n\n```lua\nstore.write('s2.md', var.s1 .. '+stage-2')\nvar.s2 = store.read('s2.md')\n```\n\n\
             ## Step3\n\n```lua\nstore.write('s3.md', 'old-step-3')\nreturn store.read('s3.md')\n```\n",
        )
        .unwrap();

        let mut pause_req = test_request(prompt.clone());
        pause_req.model.offline = true;
        pause_req.journal.journal = Some(journal_path.clone());
        pause_req.journal.stop = Some(StopCondition::AfterSection {
            section: String::from("Step2"),
            task_id: None,
        });
        pause_req.journal.dump_store = Some(dump_dir.clone());
        let RunOutcome::Paused {
            run_id,
            hit,
            dumped_files,
            ..
        } = execute(pause_req).await.unwrap()
        else {
            panic!("expected Paused");
        };
        assert_eq!(hit.section.as_deref(), Some("Step2"));
        assert_eq!(dumped_files, 2);
        assert_eq!(
            fs::read_to_string(dump_dir.join("store/0/s1.md")).unwrap(),
            "stage-1-ok"
        );
        assert!(!dump_dir.join("store/0/s3.md").exists());

        fs::write(
            &prompt,
            "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
             ## Step1\n\n```lua\nstore.write('s1.md', 'stage-1-ok')\nvar.s1 = 'stage-1-ok'\n```\n\n\
             ## Step2\n\n```lua\nstore.write('s2.md', var.s1 .. '+stage-2')\nvar.s2 = store.read('s2.md')\n```\n\n\
             ## Step3\n\n```lua\nstore.write('s3.md', store.read('s2.md') .. '+EDITED-3')\nreturn store.read('s3.md')\n```\n",
        )
        .unwrap();

        // Only an explicit prompt selects the edited source.
        let mut replay_req = test_request(prompt);
        replay_req.model.offline = true;
        replay_req.journal.journal = Some(journal_path);
        replay_req.journal.dump_store = Some(dump_dir.clone());
        replay_req.journal.replay = Some(ReplaySpec {
            parent_run_id: run_id,
            fork_point: ForkPoint::PauseOrEnd,
        });
        let RunOutcome::Completed {
            output,
            run_id: run2_id,
            dumped_files: files2,
            ..
        } = execute(replay_req).await.unwrap()
        else {
            panic!("expected Completed");
        };
        assert_ne!(run2_id, Some(run_id));
        assert_eq!(output.as_deref(), Some("stage-1-ok+stage-2+EDITED-3"));
        assert_eq!(files2, 3);
    }

    #[tokio::test]
    async fn archived_roles_survive_missing_credentials_and_reject_conflicting_overrides() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("local.md");
        fs::write(
            &prompt,
            "---\nname: local\ndescription: Test\nrunvil: 0\n---\n\n## Answer\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();
        let path = temp.path().join("local.db");
        let mut req = test_request(prompt);
        req.journal.journal = Some(path.clone());
        let trace = temp.path().join("live.jsonl");
        req.trace = Some(TraceTarget::File(trace.clone()));
        req.model.endpoints = runvil_keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|k| match k {
                "GEMINI_API_KEY" => Some("private-test-key".into()),
                "GEMINI_BASE_URL" => Some("https://test.invalid/private-path".into()),
                _ => None,
            })
            .resolve()
            .unwrap()
            .endpoints;
        req.model.model = Some("google/selected".into());
        req.model
            .role_models
            .insert("fast".into(), "google/fast".into());
        req.model
            .stored_role_models
            .insert("default".into(), "google/test".into());
        let RunOutcome::Completed {
            run_id: Some(id), ..
        } = execute(req.clone()).await.unwrap()
        else {
            panic!("expected recording");
        };
        let metadata = async |run| {
            let journal = Journal::open_existing(&path).await.unwrap().unwrap();
            journal.manifest(run).await.unwrap().unwrap()["agent"].clone()
        };
        let parent = metadata(id).await;
        for text in [
            parent.to_string(),
            fs::read_to_string(trace).unwrap(),
            format!("{:?}", req.model),
        ] {
            assert!(!text.contains("private-test-key") && !text.contains("private-path"));
        }
        assert_eq!(parent["routes"]["kind"], "direct");
        assert_eq!(parent["routes"]["targets"][0]["server"], "gemini");
        req.trace = None;
        req.prompt = None;
        req.model = ModelOptions {
            offline: true,
            ..ModelOptions::default()
        };
        req.journal.replay = Some(ReplaySpec {
            parent_run_id: id,
            fork_point: ForkPoint::PauseOrEnd,
        });
        req.model.model = Some("gemini/test".into());
        let RunOutcome::Completed {
            run_id: Some(child),
            ..
        } = execute(req.clone()).await.unwrap()
        else {
            panic!("expected replay");
        };
        assert_eq!(metadata(child).await["routes"], parent["routes"]);
        req.model.model = Some("gemini/selected".into());
        execute(req.clone()).await.unwrap();
        req.model.model = Some("gemini/fast".into());
        assert!(execute(req.clone()).await.is_err());
        req.model.model = None;
        req.model
            .role_models
            .insert("default".into(), "google/other".into());
        assert!(execute(req.clone()).await.is_err());
        req.model.role_models.clear();
        req.model.model = Some("openai/selected".into());
        assert!(execute(req).await.is_err());
    }

    #[test]
    fn rejects_alias_collision_before_attaching_a_provider() {
        let defaults = runvil_keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap();
        let gemini = defaults
            .endpoints
            .into_iter()
            .find(|ep| ep.id() == "gemini")
            .unwrap();
        let google = runvil_client::Endpoint::new(
            "google",
            Arc::clone(gemini.provider()),
            runvil_client::BaseUrl::new("http://localhost:7890/v1").unwrap(),
            None,
        )
        .unwrap();
        let mut options = ModelOptions {
            endpoints: vec![google, gemini],
            ..Default::default()
        };
        for slug in ["google/test", "gemini/test"] {
            let error = broker::resolve_endpoint(&options, slug).unwrap_err();
            assert!(error.message.contains("multiple endpoints"), "{error}");
            options.endpoints.reverse();
        }
    }

    #[test]
    fn refuses_ambiguous_runpod_deployments_even_for_stored_roles() {
        let options = ModelOptions {
            endpoints: runvil_keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|k| (k == "RUNPOD_API_KEY").then(|| "private-test-key".into()))
                .resolve()
                .unwrap()
                .endpoints,
            stored_role_models: BTreeMap::from([("fast".into(), "runpod/b/model".into())]),
            ..Default::default()
        };
        assert!(
            broker::resolve_broker(
                &options,
                Some("runpod/a/model"),
                None,
                &mut Redactor::default(),
                &SharedRuntime::new(),
                None,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn pinned_direct_requires_the_same_endpoint_and_accepts_rotated_keys() {
        let options = |base: &str, key: &str| ModelOptions {
            endpoints: runvil_keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|name| match name {
                    "GEMINI_BASE_URL" => Some(base.to_owned()),
                    "GEMINI_API_KEY" => Some(key.to_owned()),
                    _ => None,
                })
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let original = options("https://test.invalid/private-marker", "old-key");
        let (endpoint, id) = broker::resolve_endpoint(&original, "google/model").unwrap();
        let target = metadata::Target::new("google/model", &id, &endpoint).unwrap();
        let text = serde_json::to_string(&target).unwrap();
        assert!(!text.contains("old-key") && !text.contains("private-marker"));
        let runtime = SharedRuntime::new();
        let mut redactor = Redactor::default();
        let observer = redactor.clone();
        let changed = options("https://test.invalid/different", "changed-key");
        assert!(broker::pinned_direct(&target, &changed, &mut redactor, &runtime).is_err());
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
        let rotated = options("https://test.invalid/private-marker", "rotated-key");
        assert!(broker::pinned_direct(&target, &rotated, &mut redactor, &runtime).is_ok());
        assert_eq!(observer.redact_str("rotated-key"), "[REDACTED]");
    }

    #[test]
    fn validates_search_rps_from_cli_and_env() {
        assert_eq!(
            broker::resolve_search_rps_with(None, |_| None).unwrap(),
            None
        );
        assert_eq!(
            broker::resolve_search_rps_with(None, |k| {
                (k == "RUNVIL_SEARCH_RPS").then(|| String::from("0.5"))
            })
            .unwrap(),
            Some(0.5)
        );
        assert_eq!(
            broker::resolve_search_rps_with(Some(2.0), |k| {
                (k == "RUNVIL_SEARCH_RPS").then(|| String::from("0"))
            })
            .unwrap(),
            Some(2.0)
        );

        for bad_cli in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let err = broker::resolve_search_rps_with(Some(bad_cli), |_| None).unwrap_err();
            assert_eq!(
                err.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
                Some("cli_search_rps")
            );
        }

        for bad_env in ["0", "-1", "NaN", "inf", "abc", "1e300", "1e-300"] {
            let err = broker::resolve_search_rps_with(None, |k| {
                (k == "RUNVIL_SEARCH_RPS").then(|| String::from(bad_env))
            })
            .unwrap_err();
            assert_eq!(
                err.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
                Some("env_search_rps"),
                "env={bad_env}"
            );
        }
    }

    #[test]
    fn resolves_brave_web_search_and_redacts_cli_and_env_secrets() {
        let env_red = Redactor::from_env_with(Some("cli-brave-tok-1"), |k| match k {
            "BRAVE_API_KEY" => Some(String::from("env-brave-tok-2")),
            _ => None,
        });
        assert_eq!(
            env_red.redact_str("cli=cli-brave-tok-1 env=env-brave-tok-2"),
            "cli=[REDACTED] env=[REDACTED]"
        );

        let mut redactor = Redactor::default();
        let mut options = ModelOptions::default();
        assert!(
            broker::direct_search(&options, None, &mut redactor)
                .unwrap()
                .is_none()
        );
        options.brave_key = Some("override-brave-key-99".into());
        options.stored_brave_url = Some("https://saved.invalid".into());
        options.capture_brave_env(|k| match k {
            "BRAVE_API_KEY" => Some("ignored-env-brave-key".into()),
            "BRAVE_SEARCH_BASE_URL" => Some("http://127.0.0.1:18080/res/v1/".into()),
            _ => None,
        });
        let resource = broker::direct_search(&options, Some(3.0), &mut redactor)
            .unwrap()
            .expect("expected brave resource");
        assert_eq!(
            redactor.redact_str("leaked override-brave-key-99!"),
            "leaked [REDACTED]!"
        );
        let serialized = serde_json::to_value(&resource).unwrap();
        assert_eq!(serialized["provider"], json!("brave"));
        assert_eq!(serialized["base_url"], "http://127.0.0.1:18080/res/v1");
        assert_eq!(serialized["api_key"], "override-brave-key-99");
        assert_eq!(serialized["max_rps"], json!(3.0));

        options.stored_brave_url = Some("ftp://bad.example.com".into());
        let bad_base = broker::direct_search(&options, None, &mut redactor).unwrap_err();
        assert!(!bad_base.prose.is_empty());
    }

    #[tokio::test]
    async fn offline_mode_keeps_web_search_disabled_and_redacts_brave_key_in_trace() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("offline_search.md");
        let trace_path = temp.path().join("trace.jsonl");
        let secret = "offline-brave-secret-token-777";
        fs::write(
            &prompt,
            format!(
                "---\nname: offline_search\ndescription: Offline search\nrunvil: 0\nuses: [web]\n---\n\n\
                 ## Run\n\n```lua\nlog('using {secret}')\nlocal ok, err = pcall(tools.call, 'web/search', {{ query = 'rust' }})\nassert(not ok)\nreturn tostring(err)\n```\n"
            ),
        )
        .unwrap();

        let mut req = test_request(prompt);
        req.model.offline = true;
        req.trace = Some(TraceTarget::File(trace_path.clone()));
        req.model.brave_key = Some(String::from(secret));
        req.model.search_rps = Some(5.0);
        let RunOutcome::Completed { output, .. } = execute(req).await.unwrap() else {
            panic!("expected Completed");
        };
        assert!(
            output
                .unwrap()
                .contains("web_search: the host offers no web search right now")
        );
        let trace_text = fs::read_to_string(&trace_path).unwrap();
        assert!(!trace_text.contains(secret), "{trace_text}");
    }

    #[tokio::test]
    async fn shared_runtime_tracks_progress_guards_journal_and_inspects_failure_digest() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("fail_after_write.md");
        let journal = temp.path().join("j.db");
        fs::write(
            &prompt,
            "---\nname: fail_probe\ndescription: Fail probe\nrunvil: 0\n---\n\n\
             ## Step1\n\n```lua\nstore.write('notes.txt', 'hello from step 1')\nlog('step1 done')\n```\n\n\
             ## Step2\n\n```lua\nerror('boom in step 2')\n```\n",
        )
        .unwrap();

        let runtime = SharedRuntime::new();
        let progress = RunProgress::new();
        let mut req = test_request(prompt);
        req.model.offline = true;
        req.journal.journal = Some(journal.clone());

        // Guard rejects duplicate in-process journal writer on same path.
        let held = runtime.acquire_journal_path(&journal).expect("first lock");
        let err = execute_shared(req.clone(), &runtime, RunCancel::new(), None)
            .await
            .unwrap_err();
        let diag = crate::diagnostics::Diagnostic::from_host_failure(&err);
        assert_eq!(diag.code(), "journal.in_use");
        drop(held);

        // Now run cleanly to failure and inspect live progress + failure digest + store file.
        let err = execute_shared(req, &runtime, RunCancel::new(), Some(progress.clone()))
            .await
            .unwrap_err();
        let diag = crate::diagnostics::Diagnostic::from_host_failure(&err);
        assert_eq!(diag.code(), "lua.runtime");
        let snap = progress.snapshot();
        assert!(snap.sequence >= 2);
        assert_eq!(snap.current_section.as_deref(), Some("Step2"));

        let runs = crate::inspect::list_runs_json(Some(&journal), &Redactor::default())
            .await
            .expect("list runs");
        assert_eq!(runs.as_array().unwrap().len(), 1);
        let run_id = RunId::from_raw(runs[0]["run_id"].as_i64().unwrap());

        let mut query = crate::inspect::InspectQuery::summary(run_id, Some(journal.clone()));
        query.read_store = Some(String::from("notes.txt"));
        let summary = crate::inspect::inspect_run_json(&query, &Redactor::default())
            .await
            .expect("summary");
        assert_eq!(summary["failure"]["failing_section"], "Step2");
        assert!(
            summary["failure"]["replay_hint"]
                .as_str()
                .unwrap()
                .contains("until_before=\"Step2\"")
        );
        assert_eq!(summary["store_file"]["text"], "hello from step 1");

        let mut tail_q = crate::inspect::InspectQuery::summary(run_id, Some(journal));
        tail_q.kind = crate::inspect::InspectKind::Events;
        tail_q.tail = Some(2);
        let events = crate::inspect::inspect_run_json(&tail_q, &Redactor::default())
            .await
            .expect("events");
        assert_eq!(events["events"]["returned"], 2);
    }

    #[tokio::test]
    async fn canceled_shared_job_never_publishes_a_default() {
        let dir = TempDir::new().unwrap();
        let prompt = dir.path().join("cancel.md");
        fs::write(
            &prompt,
            "---\nname: cancel\ndescription: Cancel before inference\nrunvil: 0\n---\n\n## Step\n\n```lua\nreturn 'done'\n```\n",
        ).unwrap();
        let mut request = test_request(prompt);
        request.model.endpoints = runvil_keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints;
        request
            .model
            .stored_role_models
            .insert("default".into(), "unsloth/test".into());
        let runtime = SharedRuntime::new();
        let cancel = RunCancel::new();
        cancel.cancel();
        let result = execute_shared(request, &runtime, cancel, None).await;
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
        assert!(matches!(
            result.unwrap_err().kind(),
            HostError::Interrupted { signal: "CANCEL" }
        ));
    }

    fn test_request(prompt: PathBuf) -> RunRequest {
        RunRequest {
            prompt: Some(prompt),
            plugins: PluginOptions {
                no_user: true,
                no_system: true,
                ..PluginOptions::default()
            },
            ..RunRequest::default()
        }
    }
}
