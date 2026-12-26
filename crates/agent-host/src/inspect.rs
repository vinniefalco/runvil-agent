//! Windowed, secret-redacted SQLite journal inspection with automatic
//! failure forensics for MCP and programmatic callers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use runvil::harness::{Record, RecordKind, RunId};
use runvil_journal::{
    Journal, MaterializedFiles, RunInfo, RunStatus, RunUsageReport, SectionSpan, StoredRecord,
    TokenTotals,
};
use runvil_types::Timestamp;
use serde_json::{Map, Value, json};

use crate::diagnostics::{Diagnostic, ExitKind};
use crate::redact::Redactor;
use crate::runner::resolve_journal_path;

const DEFAULT_WINDOW_LIMIT: usize = 50;
const MAX_WINDOW_LIMIT: usize = 200;
const DEFAULT_MAX_BYTES: usize = 32 * 1024;
const MAX_FAILURE_ANOMALIES: usize = 6;

impl Redactor {
    /// Scrubs the display copy before a text formatter shortens it. The
    /// journal stores input JSON as a string, so the outer JSON redactor
    /// alone cannot recognize sensitive keys inside it.
    pub fn redact_run_info(&self, info: &mut RunInfo) {
        for text in std::iter::once(&mut info.launch.args).chain(info.result.as_mut()) {
            if text.trim_start().starts_with(['{', '['])
                && let Ok(json) = serde_json::from_str::<Value>(text)
            {
                let clean = self.redact_json(&json);
                if clean != json {
                    *text = clean.to_string();
                }
            }
            if let std::borrow::Cow::Owned(clean) = self.redact_str(text) {
                *text = clean;
            }
        }
    }
}

/// View selector for [`inspect_run_json`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum InspectKind {
    /// Run metadata, timeline, usage summary, store/vfs index, and failure digest.
    #[default]
    Summary,
    /// Full per-call usage table (plus optional top-N calls).
    Usage,
    /// Windowed event records (`from_seq`, `limit`, or `tail`).
    Events,
    /// Windowed effect and answer records (`from_seq`, `limit`, or `tail`).
    Effects,
    /// Recorded setup, Plugin permissions, startup state and source sizes.
    Manifest,
    /// Archived prompt text keyed by exact finder name.
    Sources,
    /// One archived source, looked up by name without resolving a path.
    Source(String),
    /// Windowed model requests, including binding and tool sets.
    Rounds,
    /// Windowed compact records with their complete persisted details.
    Details,
}

/// Parameters for [`inspect_run_json`] (kept <= 12 fields for `build-checks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectQuery {
    /// Recorded run identifier to inspect.
    pub run_id: RunId,
    /// Optional explicit SQLite journal file path.
    pub journal: Option<PathBuf>,
    /// Selected view.
    pub kind: InspectKind,
    /// Optional exclusive record cutoff for time-travel inspection.
    pub at: Option<usize>,
    /// Optional task filter (`"0"`, `"0.1"`).
    pub task: Option<String>,
    /// Optional inclusive start sequence for windowed records.
    pub from_seq: Option<usize>,
    /// Maximum records returned in windowed views (default 50, capped at 200).
    pub limit: Option<usize>,
    /// Return the final `N` matching records instead of starting at `from_seq`.
    pub tail: Option<usize>,
    /// Optional baseline run id to diff token usage against.
    pub diff: Option<RunId>,
    /// Optional single `store` file path (`"draft.md"` or `"chain:draft.md"`) to read.
    pub read_store: Option<String>,
    /// Optional single `vfs` file path to read.
    pub read_vfs: Option<String>,
    /// Byte limit per file, source, manifest field or detailed payload (default 32 KiB).
    pub max_bytes: Option<usize>,
}

impl InspectQuery {
    /// Creates a default summary [`InspectQuery`] for `run_id`.
    #[must_use]
    pub fn summary(run_id: RunId, journal: Option<PathBuf>) -> Self {
        Self {
            run_id,
            journal,
            kind: InspectKind::Summary,
            at: None,
            task: None,
            from_seq: None,
            limit: None,
            tail: None,
            diff: None,
            read_store: None,
            read_vfs: None,
            max_bytes: None,
        }
    }

    /// Keep the event sequence and context while reserving debug bodies and
    /// model reasoning for the explicit detail view. Apply to a display copy
    /// after extracting any requested full details.
    pub fn compact_events(records: &mut [StoredRecord]) {
        for stored in records {
            if stored.record.kind != RecordKind::Event {
                continue;
            }
            if let Some(event) = stored.record.payload.as_object_mut() {
                match event.get("kind").and_then(Value::as_str) {
                    Some("thinking") => {
                        event.remove("text");
                    }
                    Some("request" | "response") => {
                        event.remove("body");
                        event.remove("reasoning_content");
                    }
                    _ => {}
                }
            }
        }
    }

    /// Keep visible conversation blocks in compact effects. A later round
    /// can repeat reasoning and provider replay data from earlier turns.
    /// Apply only to display copies after extracting full details.
    pub fn compact_effects(records: &mut [StoredRecord]) {
        for stored in records {
            if stored.record.kind != RecordKind::Effect {
                continue;
            }
            let Some(Value::Array(messages)) = stored.record.payload.pointer_mut("/Chat/messages")
            else {
                continue;
            };
            for message in messages.iter_mut().filter_map(Value::as_object_mut) {
                message.remove("replay");
                let Some(Value::Array(blocks)) = message.get_mut("blocks") else {
                    continue;
                };
                for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
                    block.remove("replay");
                    if matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("reasoning" | "opaque")
                    ) {
                        block.retain(|key, _| key == "type");
                    }
                }
            }
        }
    }

    /// Reads the saved terminal snapshot, including the clean prefix of a pause.
    /// Explicit cutoffs and runs predating snapshots use the recorded operations.
    ///
    /// # Errors
    /// Returns a diagnostic for unreadable snapshots or inconsistent file history.
    pub async fn files(
        &self,
        journal: &Journal,
        records: &[Record],
    ) -> Result<MaterializedFiles, Diagnostic> {
        if self.at.is_none()
            && let Some(files) = journal
                .outputs(self.run_id)
                .await
                .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?
        {
            return Ok(files);
        }
        MaterializedFiles::from_records(records, self.at)
            .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))
    }

    /// Renders the requested archive sections for CLI and MCP callers. The
    /// CLI can combine sections, so fetch the source graph at most once.
    ///
    /// # Errors
    /// Returns a diagnostic for a damaged archive or an unknown source name.
    pub async fn archive_fields(
        &self,
        journal: &Journal,
        stored: &[StoredRecord],
        views: &[InspectKind],
        redactor: &Redactor,
    ) -> Result<Map<String, Value>, Diagnostic> {
        let mut fields = Map::new();
        let max_bytes = self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES).max(1);
        let metadata = views.contains(&InspectKind::Manifest);
        let source = views.iter().find_map(|view| match view {
            InspectKind::Source(name) => Some(name.as_str()),
            _ => None,
        });
        let sources = source.is_some() || views.contains(&InspectKind::Sources);
        if metadata || sources {
            let mut manifest = journal
                .manifest(self.run_id)
                .await
                .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?
                .unwrap_or(Value::Null);
            let graph = manifest
                .as_object_mut()
                .and_then(|obj| obj.remove("sources"))
                .unwrap_or(Value::Null);
            if metadata {
                if let Some(entries) = graph.as_object() {
                    let index = entries.iter().map(|(name, text)| {
                        (name.clone(), Value::from(text.as_str().map_or(0, str::len)))
                    });
                    fields.insert(
                        "source_index".into(),
                        redactor.redact_json(&Value::Object(index.collect())),
                    );
                }
                fields.insert(
                    "manifest".into(),
                    bounded_fields(&manifest, redactor, max_bytes),
                );
            }
            if sources {
                let selected = select_sources(graph, source)?;
                fields.insert(
                    "sources".into(),
                    bounded_fields(&selected, redactor, max_bytes),
                );
            }
        }
        let cutoff = self.at.unwrap_or(stored.len()).min(stored.len());
        let records = &stored[..cutoff];
        if views.contains(&InspectKind::Rounds) {
            // A request can be on another page, or copied from a parent
            // before this run dispatches it to a different provider.
            let answers: BTreeMap<_, _> = records
                .iter()
                .filter(|row| row.record.kind == RecordKind::Answer)
                .filter_map(|row| {
                    let target = row.answer.as_ref()?.get("attribution")?;
                    Some(((row.record.task_id.as_str(), row.record.effect_id?), target))
                })
                .collect();
            let rounds = windowed_records(
                records,
                self,
                |rec| rec.kind == RecordKind::Effect && rec.payload.get("Chat").is_some(),
                |seq, sr| {
                    let target = sr
                        .record
                        .effect_id
                        .and_then(|id| answers.get(&(sr.record.task_id.as_str(), id)).copied());
                    round_json(seq, sr, target, redactor, max_bytes)
                },
            );
            fields.insert("rounds".into(), rounds);
        }
        if views.contains(&InspectKind::Details) {
            let details = windowed_records(
                records,
                self,
                |_| true,
                |seq, sr| detail_json(seq, sr, redactor, max_bytes),
            );
            fields.insert("details".into(), details);
        }
        Ok(fields)
    }
}

fn select_sources(mut graph: Value, name: Option<&str>) -> Result<Value, Diagnostic> {
    if let Some(name) = name {
        let Some(entries) = graph
            .as_object_mut()
            .filter(|entries| entries.contains_key(name))
        else {
            return Err(Diagnostic::new(
                ExitKind::UsageOrCheck,
                "inspect.source_not_found",
                format!("source {name:?} was not archived for this run"),
                "Source lookup uses the recorded finder name.",
                "Check `source_index` in the manifest view.",
            ));
        };
        entries.retain(|key, _| key == name);
    }
    Ok(graph)
}

fn bounded_fields(fields: &Value, redactor: &Redactor, max_bytes: usize) -> Value {
    let mut clean = redactor.redact_json(fields);
    if let Some(entries) = clean.as_object_mut() {
        for value in entries.values_mut() {
            *value = bounded(value.take(), max_bytes);
        }
    }
    clean
}

// Always redact before slicing: a cutoff inside a token must not leak its prefix.
fn bounded(value: Value, max_bytes: usize) -> Value {
    let mut preview = match value {
        Value::String(text) if text.len() > max_bytes => text,
        Value::Array(_) | Value::Object(_) => {
            let json = value.to_string();
            if json.len() <= max_bytes {
                return value;
            }
            json
        }
        _ => return value,
    };
    let total_bytes = preview.len();
    preview.truncate(preview.floor_char_boundary(max_bytes));
    json!({"truncated": true, "total_bytes": total_bytes, "preview": preview})
}

fn round_json(
    seq: usize,
    sr: &StoredRecord,
    attribution: Option<&Value>,
    redactor: &Redactor,
    max_bytes: usize,
) -> Value {
    let compact = &sr.record.payload["Chat"];
    let mut row = record_header(
        seq,
        &sr.record,
        redactor.redact_str(&sr.record.task_id).into_owned(),
    );
    if let Some(target) = attribution {
        row.insert(
            "attribution".into(),
            bounded(redactor.redact_json(target), max_bytes),
        );
    }
    // Old journals contain only the compact offer. Never resolve a missing
    // binding against a current model catalog or reconstruct tool definitions.
    let chat = sr.answer.as_ref().and_then(|request| request.get("Chat"));
    if let Some(round) = compact.get("round").or_else(|| chat?.get("round")) {
        row.insert(
            "round".into(),
            bounded(redactor.redact_json(round), max_bytes),
        );
    }
    if let Some(alias) = compact
        .get("alias")
        .or_else(|| chat?.pointer("/binding/alias"))
    {
        row.insert(
            "alias".into(),
            bounded(redactor.redact_json(alias), max_bytes),
        );
    }
    if let Some(chat) = chat {
        // Only the detail view opts in to conversation and wire bodies, even
        // if a future journal stores them alongside the model/tool offer.
        let mut request = Map::new();
        for key in ["binding", "round", "origin", "tools", "frozen_tools"] {
            if let Some(value) = chat.get(key) {
                request.insert(key.into(), bounded(redactor.redact_json(value), max_bytes));
            }
        }
        row.insert("request".into(), Value::Object(request));
    } else {
        row.insert("request".into(), Value::Null);
        for key in ["model", "tools", "temperature", "max_tokens", "thinking"] {
            if let Some(value) = compact.get(key) {
                row.insert(key.into(), bounded(redactor.redact_json(value), max_bytes));
            }
        }
    }
    Value::Object(row)
}

fn detail_json(seq: usize, sr: &StoredRecord, redactor: &Redactor, max_bytes: usize) -> Value {
    let mut row = record_header(
        seq,
        &sr.record,
        redactor.redact_str(&sr.record.task_id).into_owned(),
    );
    row.insert(
        "payload".into(),
        bounded(redactor.redact_json(&sr.record.payload), max_bytes),
    );
    row.insert(
        "detail".into(),
        sr.answer.as_ref().map_or(Value::Null, |value| {
            bounded(redactor.redact_json(value), max_bytes)
        }),
    );
    Value::Object(row)
}

/// Lists all runs recorded in `journal_path` (or default `.runvil/journal.db`)
/// as a secret-redacted JSON array.
///
/// # Errors
/// Returns [`Diagnostic`] if opening or reading the SQLite journal fails.
pub async fn list_runs_json(
    journal_path: Option<&Path>,
    redactor: &Redactor,
) -> Result<Value, Diagnostic> {
    let path = resolve_journal_path(journal_path);
    let Some(journal) = Journal::open_read_only(&path)
        .await
        .map_err(|err| Diagnostic::from_journal_error("journal.open_failed", &err))?
    else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut runs = journal
        .runs()
        .await
        .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?;
    for info in &mut runs {
        redactor.redact_run_info(info);
    }
    let items: Vec<Value> = runs.iter().map(run_info_json).collect();
    Ok(redactor.redact_json(&Value::Array(items)))
}

/// Inspects a single recorded run according to `query`, returning a compact,
/// secret-redacted JSON object suitable for MCP tools and automation.
///
/// # Errors
/// Returns [`Diagnostic`] if the journal or run id does not exist or cannot be read.
pub async fn inspect_run_json(
    query: &InspectQuery,
    redactor: &Redactor,
) -> Result<Value, Diagnostic> {
    let path = resolve_journal_path(query.journal.as_deref());
    let Some(journal) = Journal::open_read_only(&path)
        .await
        .map_err(|err| Diagnostic::from_journal_error("journal.open_failed", &err))?
    else {
        return Err(Diagnostic::journal_not_found(&path));
    };

    let (mut info, mut all_stored) = tokio::try_join!(
        journal.run_info(query.run_id),
        journal.stored_records(query.run_id),
    )
    .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?;

    redactor.redact_run_info(&mut info);
    let cutoff = query
        .at
        .map_or(all_stored.len(), |seq| seq.min(all_stored.len()));
    match query.kind {
        InspectKind::Events => InspectQuery::compact_events(&mut all_stored[..cutoff]),
        InspectKind::Effects => InspectQuery::compact_effects(&mut all_stored[..cutoff]),
        _ => {}
    }
    let stored_slice = &all_stored[..cutoff];
    let plain_slice: Vec<Record> = stored_slice.iter().map(|s| s.record.clone()).collect();
    let timeline = runvil_journal::section_timeline(&plain_slice);
    let files = query.files(&journal, &plain_slice).await?;
    let usage = runvil_journal::summarize_usage(&all_stored, Some(cutoff), query.task.as_deref())
        .with_replayed_records(info.replayed_records);

    let mut root = Map::new();
    root.insert(String::from("run"), run_info_json(&info));
    root.insert(
        String::from("journal"),
        Value::String(path.to_string_lossy().into_owned()),
    );
    root.insert(
        String::from("usage"),
        usage_json(&usage, query.kind == InspectKind::Usage),
    );
    root.insert(
        String::from("timeline"),
        timeline_json(&timeline, query.task.as_deref()),
    );

    if let Some(base_id) = query.diff {
        let base = journal
            .usage_report(base_id, None, query.task.as_deref())
            .await
            .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?;
        root.insert(
            String::from("diff"),
            usage_diff_json(base_id.get(), &usage.totals, &base.totals),
        );
    }

    if matches!(info.status, RunStatus::Failed | RunStatus::Canceled) {
        root.insert(
            String::from("failure"),
            build_failure_digest(&info, stored_slice, &timeline, &path),
        );
    }

    if matches!(query.kind, InspectKind::Events | InspectKind::Effects) {
        let events = query.kind == InspectKind::Events;
        let records = windowed_records(
            stored_slice,
            query,
            |rec| (rec.kind == RecordKind::Event) == events,
            |seq, sr| record_json(seq, &sr.record, sr.metrics_json()),
        );
        root.insert(
            String::from(if events { "events" } else { "effects" }),
            records,
        );
    }

    insert_file_indices_and_reads(&mut root, &files, query, redactor)?;
    let mut result = redactor.redact_json(&Value::Object(root));
    let archive = query
        .archive_fields(
            &journal,
            stored_slice,
            std::slice::from_ref(&query.kind),
            redactor,
        )
        .await?;
    if let Value::Object(output) = &mut result {
        output.extend(archive);
    }
    Ok(result)
}

fn windowed_records(
    stored: &[StoredRecord],
    query: &InspectQuery,
    matches: impl Fn(&Record) -> bool,
    render: impl Fn(usize, &StoredRecord) -> Value,
) -> Value {
    let matching = stored.iter().enumerate().filter(|(_, sr)| {
        matches(&sr.record) && task_matches(query.task.as_deref(), &sr.record.task_id)
    });
    let total = matching.clone().count();
    let limit = query
        .tail
        .or(query.limit)
        .unwrap_or(DEFAULT_WINDOW_LIMIT)
        .clamp(1, MAX_WINDOW_LIMIT);
    let (from, skip) = if query.tail.is_some() {
        (0, total.saturating_sub(limit))
    } else {
        (query.from_seq.unwrap_or(0), 0)
    };
    let mut page = matching.skip_while(|(seq, _)| *seq < from).skip(skip);
    let mut next = None;
    let records: Vec<Value> = page
        .by_ref()
        .take(limit)
        .map(|(seq, sr)| {
            next = Some(seq + 1);
            render(seq, sr)
        })
        .collect();
    let has_more = page.next().is_some();
    let mut window = json!({
        "total_records": total,
        "returned": records.len(),
        "has_more": has_more,
        "next_from_seq": if has_more { next } else { None },
    });
    window["records"] = Value::Array(records);
    window
}

fn build_failure_digest(
    info: &RunInfo,
    stored: &[StoredRecord],
    timeline: &[SectionSpan],
    journal_path: &Path,
) -> Value {
    let mut terminal_event: Option<Value> = None;
    let mut failing_task: Option<String> = None;
    let mut failing_seq: Option<usize> = None;
    let mut anomalies: Vec<Value> = Vec::new();

    for (seq, sr) in stored.iter().enumerate() {
        let rec = &sr.record;
        if rec.kind == RecordKind::Event {
            let kind = rec
                .payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(
                kind,
                "run_failed"
                    | "section_failed"
                    | "lua_chunk_failed"
                    | "model_turn_failed"
                    | "tool_call_failed"
            ) {
                failing_task = Some(rec.task_id.clone());
                failing_seq = Some(seq);
                terminal_event = Some(record_json(seq, rec, sr.metrics_json()));
                anomalies.push(record_json(seq, rec, sr.metrics_json()));
            }
        } else if rec.kind == RecordKind::Answer && is_error_answer(&rec.payload) {
            anomalies.push(record_json(seq, rec, sr.metrics_json()));
        }
    }

    if anomalies.len() > MAX_FAILURE_ANOMALIES {
        let start = anomalies.len() - MAX_FAILURE_ANOMALIES;
        anomalies.drain(..start);
    }

    let failing_section = failing_seq.and_then(|seq| {
        timeline
            .iter()
            .rev()
            .find(|span| {
                span.start_seq <= seq
                    && failing_task
                        .as_deref()
                        .is_none_or(|t| t == span.task_id.as_str())
            })
            .map(|span| span.section.clone())
    });

    let replay_hint = failing_section.as_deref().map(|section| {
        format!(
            "Edit the prompt and call `runvil_replay` with run_id={}, journal=\"{}\", until_before=\"{section}\" to skip earlier stages.",
            info.id.get(),
            journal_path.display()
        )
    });

    json!({
        "status": info.status.as_str(),
        "result": info.result,
        "failing_seq": failing_seq,
        "failing_task": failing_task,
        "failing_section": failing_section,
        "terminal_event": terminal_event,
        "recent_errors": anomalies,
        "replay_hint": replay_hint,
    })
}

fn is_error_answer(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    obj.values().any(|inner| {
        inner.get("Err").is_some()
            || inner.get("Error").is_some()
            || inner.get("Dropped").is_some()
            || inner.as_str() == Some("Dropped")
    })
}

fn insert_file_indices_and_reads(
    root: &mut Map<String, Value>,
    files: &MaterializedFiles,
    query: &InspectQuery,
    redactor: &Redactor,
) -> Result<(), Diagnostic> {
    let mut stores_index = Map::new();
    for (chain, entries) in &files.stores {
        stores_index.insert(chain.clone(), index_map(entries));
    }
    root.insert(String::from("store_index"), Value::Object(stores_index));
    root.insert(String::from("vfs_index"), index_map(&files.vfs));

    let max_bytes = query.max_bytes.unwrap_or(DEFAULT_MAX_BYTES).max(1);
    if let Some(ref target) = query.read_store {
        let bytes = lookup_store_file(&files.stores, target).ok_or_else(|| {
            Diagnostic::new(
                ExitKind::UsageOrCheck,
                "inspect.file_not_found",
                format!("store file `{target}` was not found at this sequence"),
                "The requested store file does not exist at the inspected point.",
                "Inspect `store_index` in the summary output for available file paths.",
            )
        })?;
        root.insert(
            String::from("store_file"),
            render_file_slice(target, bytes, max_bytes, redactor),
        );
    }
    if let Some(ref target) = query.read_vfs {
        let normalized = target.trim_start_matches('/');
        let bytes = files
            .vfs
            .get(target)
            .or_else(|| files.vfs.get(normalized))
            .ok_or_else(|| {
                Diagnostic::new(
                    ExitKind::UsageOrCheck,
                    "inspect.file_not_found",
                    format!("vfs file `{target}` was not found at this sequence"),
                    "The requested VFS file does not exist at the inspected point.",
                    "Inspect `vfs_index` in the summary output for available file paths.",
                )
            })?;
        root.insert(
            String::from("vfs_file"),
            render_file_slice(target, bytes, max_bytes, redactor),
        );
    }
    Ok(())
}

fn lookup_store_file<'a>(
    stores: &'a BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    target: &str,
) -> Option<&'a [u8]> {
    if let Some((chain, path)) = target.split_once(':')
        && let Some(entries) = stores.get(chain)
        && let Some(bytes) = entries
            .get(path)
            .or_else(|| entries.get(path.trim_start_matches('/')))
    {
        return Some(bytes.as_slice());
    }
    let normalized = target.trim_start_matches('/');
    for entries in stores.values() {
        if let Some(bytes) = entries.get(target).or_else(|| entries.get(normalized)) {
            return Some(bytes.as_slice());
        }
    }
    None
}

fn render_file_slice(path: &str, bytes: &[u8], max_bytes: usize, redactor: &Redactor) -> Value {
    let total_bytes = bytes.len();
    // Only invalid bytes inside the window make it binary. Redact the entire
    // valid prefix so secrets crossing the window boundary still match.
    let text = bytes.utf8_chunks().next().map_or("", |chunk| chunk.valid());
    if text.len() < total_bytes.min(max_bytes) {
        return json!({
            "path": path,
            "total_bytes": total_bytes,
            "binary": true,
        });
    }
    let clean = redactor.redact_str(text);
    let end = clean.floor_char_boundary(max_bytes);
    json!({
        "path": path,
        "total_bytes": total_bytes,
        "truncated": text.len() < total_bytes || end < clean.len(),
        "text": &clean[..end],
    })
}

fn index_map(entries: &BTreeMap<String, Vec<u8>>) -> Value {
    let mut map = Map::with_capacity(entries.len());
    for (path, bytes) in entries {
        map.insert(path.clone(), Value::from(bytes.len()));
    }
    Value::Object(map)
}

fn task_matches(filter: Option<&str>, task_id: &str) -> bool {
    filter.is_none_or(|wanted| wanted == task_id)
}

fn run_info_json(info: &RunInfo) -> Value {
    json!({
        "run_id": info.id.get(),
        "status": info.status.as_str(),
        "prompt": info.launch.prompt,
        "args": info.launch.args,
        "model": info.launch.model,
        "started_at_ms": info.started_at.unix_millis(),
        "ended_at_ms": info.ended_at.map(Timestamp::unix_millis),
        "parent_run_id": info.parent_run_id.map(RunId::get),
        "replayed_records": info.replayed_records,
        "paused_at_seq": info.paused_at_seq,
        "record_count": info.record_count,
        "result": info.result,
    })
}

fn timeline_json(timeline: &[SectionSpan], task_filter: Option<&str>) -> Value {
    Value::Array(
        timeline
            .iter()
            .filter(|span| task_matches(task_filter, &span.task_id))
            .map(|span| {
                json!({
                    "task_id": span.task_id,
                    "section": span.section,
                    "start_seq": span.start_seq,
                    "end_seq": span.end_seq,
                    "model_rounds": span.model_rounds,
                    "tool_calls": span.tool_calls,
                    "store_writes": span.store_writes,
                })
            })
            .collect(),
    )
}

fn usage_json(usage: &RunUsageReport, include_calls: bool) -> Value {
    let mut obj = Map::new();
    obj.insert(String::from("tasks"), Value::from(usage.tasks));
    obj.insert(String::from("tool_calls"), Value::from(usage.tool_calls));
    obj.insert(
        String::from("replayed_calls"),
        Value::from(usage.replayed_calls),
    );
    obj.insert(String::from("live_calls"), Value::from(usage.live_calls));
    obj.insert(String::from("totals"), totals_json(&usage.totals));
    if include_calls {
        let calls: Vec<Value> = usage
            .calls
            .iter()
            .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
            .collect();
        obj.insert(String::from("calls"), Value::Array(calls));
    }
    Value::Object(obj)
}

fn totals_json(totals: &TokenTotals) -> Value {
    json!({
        "calls": totals.calls,
        "prompt_tokens": totals.prompt_tokens,
        "completion_tokens": totals.completion_tokens,
        "total_tokens": totals.total_tokens,
        "cached_tokens": totals.cached_tokens,
        "reasoning_tokens": totals.reasoning_tokens,
        "model_ms": totals.model_ms,
    })
}

fn usage_diff_json(base_id: i64, current: &TokenTotals, base: &TokenTotals) -> Value {
    let delta = |a: u64, b: u64| i128::from(a) - i128::from(b);
    json!({
        "base_run_id": base_id,
        "calls_delta": delta(current.calls, base.calls),
        "prompt_tokens_delta": delta(current.prompt_tokens, base.prompt_tokens),
        "completion_tokens_delta": delta(current.completion_tokens, base.completion_tokens),
        "total_tokens_delta": delta(current.total_tokens, base.total_tokens),
    })
}

fn record_header(seq: usize, record: &Record, task_id: String) -> Map<String, Value> {
    let mut obj = Map::with_capacity(7);
    obj.insert(String::from("seq"), Value::from(seq));
    obj.insert(String::from("task_id"), Value::String(task_id));
    obj.insert(String::from("task_seq"), Value::from(record.task_seq));
    obj.insert(
        String::from("kind"),
        Value::String(String::from(record.kind.as_str())),
    );
    obj.insert(
        String::from("effect_id"),
        record.effect_id.map_or(Value::Null, Value::from),
    );
    obj
}

fn record_json(seq: usize, record: &Record, metrics: Option<&Value>) -> Value {
    let mut obj = record_header(seq, record, record.task_id.clone());
    obj.insert(String::from("payload"), record.payload.clone());
    if let Some(metrics) = metrics {
        obj.insert(String::from("metrics"), metrics.clone());
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_chat_keeps_visible_text_and_block_positions_without_replay_data() {
        let mut rows = [StoredRecord {
            record: Record {
                task_id: "0".into(),
                task_seq: 1,
                effect_id: Some(1),
                kind: RecordKind::Effect,
                payload: json!({"Chat":{"messages":[{"role":"assistant", "replay":"private", "blocks":[
                    {"type":"reasoning","text":"private"},
                    {"type":"opaque","payload":"private"},
                    {"type":"text","text":"answer","replay":"private"}
                ]}]}}),
            },
            answer: None,
        }];
        InspectQuery::compact_effects(&mut rows);
        assert_eq!(
            rows[0].record.payload["Chat"]["messages"][0],
            json!({"role":"assistant", "blocks":[
                {"type":"reasoning"}, {"type":"opaque"}, {"type":"text","text":"answer"}
            ]})
        );
    }

    #[test]
    fn file_preview_classifies_only_visible_bytes_and_respects_char_boundaries() {
        let bytes = b"ab\xc3\xa9\xff";
        let preview = |limit| render_file_slice("note", bytes, limit, &Redactor::default());
        assert_eq!(preview(3)["text"], "ab");
        assert_eq!(
            preview(4),
            json!({"path": "note", "total_bytes": 5, "truncated": true, "text": "abé"})
        );
        assert_eq!(
            preview(5),
            json!({"path": "note", "total_bytes": 5, "binary": true})
        );
    }

    #[test]
    fn file_preview_redacts_across_cutoff_before_invalid_tail() {
        let redactor = Redactor::new(["opaque-provider-value".into()]);
        let bytes = b"value: opaque-provider-value\xff";
        let preview = render_file_slice("note", bytes, 12, &redactor);
        assert_eq!(preview["text"], "value: [REDA");
        assert_eq!(preview["truncated"], true);
    }
}
