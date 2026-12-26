//! Single-open SQLite journal lifecycle, replay parent lookup, and store dumps.

use std::io;
use std::path::{Path, PathBuf};

use runvil::harness::{RunId, RunModels};
use runvil_journal::{ForkPoint, Journal, JournalError, Launch, Session, StopCondition};
use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};
use serde_json::Value;

use crate::discovery::ensure_parent_dir;
use crate::plugins::PluginOptions;
use crate::prompts::{AgentPromptFinder, PromptDiscovery};
use crate::runner::HostError;
use crate::runner::broker::non_empty_env;

const DEFAULT_JOURNAL_PATH: &str = ".runvil/journal.db";

/// Replay parent run and cutoff specification (`replay`, `step`, `continue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySpec {
    /// Recorded parent run identifier to fork from.
    pub parent_run_id: RunId,
    /// Replay cutoff point in the parent run.
    pub fork_point: ForkPoint,
}

/// Journal, breakpoint, store-dump, and replay configuration for a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalOptions {
    /// Explicit `--journal <PATH>` override.
    pub journal: Option<PathBuf>,
    /// Optional breakpoint or step stop condition.
    pub stop: Option<StopCondition>,
    /// Optional `--dump-store <DIR>` destination.
    pub dump_store: Option<PathBuf>,
    /// Optional replay parent specification.
    pub replay: Option<ReplaySpec>,
}

pub(super) struct ReplayPreflight {
    pub(super) playback: bool,
    pub(super) journal: Journal,
    pub(super) archived: Option<PromptDiscovery>,
    agent: Value,
    roster: Value,
    pub(super) model_from_parent: Option<String>,
    pub(super) fallback_args: String,
    pub(super) spec: ReplaySpec,
}

impl ReplayPreflight {
    /// Saved policy can narrow the current search. Only paths supplied by
    /// this invocation can add libraries or directories to it.
    pub(super) fn constrain_plugins(&self, plugins: &mut PluginOptions) {
        if self.spec.fork_point == ForkPoint::Record(0) {
            return;
        }
        restrict_discovery(&self.agent, plugins);
    }
}

fn restrict_discovery(agent: &Value, plugins: &mut PluginOptions) {
    let policy = &agent["plugins"]["policy"];
    plugins.no_user |= policy["no_user"] == true;
    plugins.no_system |= policy["no_system"] == true;
    // Older recordings stored the explicit file count separately.
    plugins.no_default |= policy["no_default"] == true
        || policy["allowlist"].as_u64().is_some_and(|count| count != 0);
}

#[test]
fn legacy_allowlist_narrows_discovery_without_importing_settings() {
    let mut plugins = PluginOptions {
        no_system: true,
        ..PluginOptions::default()
    };
    restrict_discovery(
        &serde_json::json!({
            "plugins": {"policy": {"no_user": true, "allowlist": 1, "directories": 4}},
            "activation": {"search_rps": "bad"}
        }),
        &mut plugins,
    );
    assert!(plugins.no_default && plugins.no_user && plugins.no_system);
    assert!(plugins.dirs.is_empty() && plugins.files.is_empty());
}

pub(super) struct OpenedSession {
    pub(super) journal: Journal,
    pub(super) session: Session,
    pub(super) pinned: Option<Pinned>,
    pub(super) warnings: Vec<String>,
}

pub(super) struct Pinned {
    pub(super) agent: Value,
    pub(super) roster: Value,
    pub(super) models: RunModels,
}

impl Pinned {
    fn from_session(session: &Session, agent: Value, roster: Value) -> Result<Option<Self>, Error> {
        // Control inputs can precede the first record. A saved empty
        // catalog is distinct from a fresh selection.
        match session.recorded_models()? {
            Some(models) => Ok(Some(Self {
                agent,
                roster,
                models,
            })),
            None if session.replayed_prefix_len() == 0 => Ok(None),
            None => Err(super::metadata::conflict("missing recorded model catalog")),
        }
    }
}

/// Resolves the SQLite journal file path from an explicit `--journal` flag,
/// `RUNVIL_JOURNAL`, or `.runvil/journal.db`.
#[must_use]
pub fn resolve_journal_path(explicit: Option<&Path>) -> PathBuf {
    configured_journal_path(explicit).unwrap_or_else(|| PathBuf::from(DEFAULT_JOURNAL_PATH))
}

/// Prefer the caller's path over RUNVIL_JOURNAL. Leave defaults to the Host.
#[must_use]
pub fn configured_journal_path(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| non_empty_env("RUNVIL_JOURNAL").map(PathBuf::from))
}

/// Opens an existing journal once on `replay` / `step` / `continue` and reads
/// the parent run's launch metadata on that same SQLite connection.
pub(super) async fn load_replay_preflight(
    explicit_journal: Option<&Path>,
    spec: ReplaySpec,
    replacement: bool,
) -> Result<ReplayPreflight, HostError> {
    let journal_path = resolve_journal_path(explicit_journal);
    let journal = match Journal::open_existing(&journal_path).await {
        Ok(Some(journal)) => journal,
        Ok(None) => return Err(HostError::JournalNotFound(journal_path)),
        Err(source) => {
            return Err(HostError::Journal {
                code: "journal.open_failed",
                source: Box::new(source),
            });
        }
    };
    let parent_info = journal
        .run_info(spec.parent_run_id)
        .await
        .map_err(|source| HostError::Journal {
            code: "journal.read_failed",
            source: Box::new(source),
        })?;
    let mut manifest = journal
        .manifest(spec.parent_run_id)
        .await
        .map_err(|source| HostError::Journal {
            code: "journal.read_failed",
            source: Box::new(source),
        })?
        .unwrap_or_default();
    let archived = if replacement {
        None
    } else {
        Some(
            archived_prompts(&mut manifest).map_err(|error| HostError::Parse {
                error: Box::new(error),
                notes: Vec::new(),
                extra_facts: Vec::new(),
            })?,
        )
    };
    let agent = if manifest["version"] == 1 && manifest["ready"] == true {
        manifest["agent"].take()
    } else {
        Value::Null
    };
    let playback = !replacement
        && spec.fork_point == ForkPoint::PauseOrEnd
        && matches!(
            parent_info.status,
            runvil_journal::RunStatus::Completed
                | runvil_journal::RunStatus::Failed
                | runvil_journal::RunStatus::Canceled
        );
    Ok(ReplayPreflight {
        playback,
        journal,
        archived,
        agent,
        roster: manifest
            .pointer_mut("/packs/roster")
            .map(Value::take)
            .unwrap_or_default(),
        model_from_parent: parent_info.launch.model,
        fallback_args: parent_info.launch.args,
        spec,
    })
}

fn archived_prompts(manifest: &mut Value) -> Result<PromptDiscovery, Error> {
    let invalid = || {
        Error::setup(
            "journal_sources",
            "missing or invalid archived prompt graph; supply an explicit replacement prompt for a new run",
        )
    };
    if manifest["version"] != 1 {
        return Err(invalid());
    }
    let entry = manifest["entry"].as_str().ok_or_else(invalid)?.to_owned();
    let sources = serde_json::from_value(manifest["sources"].take()).map_err(|_| invalid())?;
    AgentPromptFinder::archived(entry, sources)
}

/// Starts a fresh journal session or forks from an already-opened replay
/// journal without re-opening SQLite.
pub(super) async fn start_or_fork_session(
    jpath: &Path,
    replay: Option<ReplayPreflight>,
    launch: Launch,
    stop: Option<StopCondition>,
) -> Result<OpenedSession, HostError> {
    if let Some(preflight) = replay {
        let session = preflight
            .journal
            .fork(
                preflight.spec.parent_run_id,
                preflight.spec.fork_point,
                Some(launch),
            )
            .await
            .map_err(|source| HostError::Journal {
                code: "journal.fork_failed",
                source: Box::new(source),
            })?;
        if let Some(condition) = stop {
            session.set_stop_condition(condition);
        }
        let pinned =
            Pinned::from_session(&session, preflight.agent, preflight.roster).map_err(|error| {
                HostError::Parse {
                    error: Box::new(error),
                    notes: Vec::new(),
                    extra_facts: Vec::new(),
                }
            })?;
        return Ok(OpenedSession {
            journal: preflight.journal,
            session,
            pinned,
            warnings: Vec::new(),
        });
    }

    let journal = open_journal_creating_dir(jpath).await?;
    let mut warnings = Vec::new();
    if let Some((stale_id, _)) =
        journal
            .unfinished()
            .await
            .map_err(|source| HostError::Journal {
                code: "journal.read_failed",
                source: Box::new(source),
            })?
    {
        match journal
            .abandon(
                stale_id,
                "abandoned unfinished run from a prior interrupted invocation",
            )
            .await
        {
            Ok(()) => warnings.push(format!(
                "abandoned unfinished run {} from a prior interrupted invocation",
                stale_id.get()
            )),
            Err(JournalError::RunEnded(_)) => {}
            Err(source) => {
                return Err(HostError::Journal {
                    code: "journal.abandon_failed",
                    source: Box::new(source),
                });
            }
        }
    }
    let session = journal.start(launch);
    if let Some(condition) = stop {
        session.set_stop_condition(condition);
    }
    Ok(OpenedSession {
        journal,
        session,
        pinned: None,
        warnings,
    })
}

async fn open_journal_creating_dir(path: &Path) -> Result<Journal, HostError> {
    if path.as_os_str() != ":memory:" {
        let owned = path.to_path_buf();
        let dir_res = tokio::task::spawn_blocking(move || ensure_parent_dir(&owned))
            .await
            .map_err(|join_err| HostError::Journal {
                code: "journal.io_error",
                source: Box::new(JournalError::Io {
                    context: String::from("join journal directory task"),
                    source: io::Error::other(join_err.to_string()),
                }),
            })?;
        if let Err((parent, error)) = dir_res {
            let err = make_failure_error(
                ErrorCode::Io,
                format!(
                    "cannot create journal directory {}: {error}",
                    parent.display()
                ),
            );
            let err = with_fact(err, ErrorFact::Path, parent.to_string_lossy().into_owned());
            let err = with_fact(err, ErrorFact::Reason, "journal_dir");
            return Err(HostError::Runtime {
                error: Box::new(err),
                notes: Vec::new(),
            });
        }
    }
    Journal::open(path)
        .await
        .map_err(|source| HostError::Journal {
            code: "journal.open_failed",
            source: Box::new(source),
        })
}

/// Materializes and exports store and VFS files on a blocking worker thread.
pub(super) async fn maybe_dump_store(
    journal: Option<&Journal>,
    run_id: RunId,
    cutoff: Option<usize>,
    dump_dir: Option<&Path>,
) -> Result<(Option<PathBuf>, usize), HostError> {
    let (Some(journal), Some(dir)) = (journal, dump_dir) else {
        return Ok((None, 0));
    };
    let files = journal
        .materialize(run_id, cutoff)
        .await
        .map_err(|source| HostError::Journal {
            code: "journal.materialize_failed",
            source: Box::new(source),
        })?;
    let target_dir = dir.to_path_buf();
    let export_dir = target_dir.clone();
    let exported = tokio::task::spawn_blocking(move || files.export(&export_dir))
        .await
        .map_err(|join_err| HostError::Journal {
            code: "journal.export_failed",
            source: Box::new(JournalError::Io {
                context: String::from("join store export task"),
                source: io::Error::other(join_err.to_string()),
            }),
        })?
        .map_err(|source| HostError::Journal {
            code: "journal.export_failed",
            source: Box::new(source),
        })?;
    Ok((Some(target_dir), exported.len()))
}

pub(super) fn default_journal_path() -> PathBuf {
    PathBuf::from(DEFAULT_JOURNAL_PATH)
}
