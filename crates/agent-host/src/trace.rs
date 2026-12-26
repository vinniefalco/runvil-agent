//! Secret-redacted JSONL trace recorder and no-op recorder implementations.

use std::fs::{File, OpenOptions};
use std::future;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use harness_client::TokioTimer;
use runvil::event::Event;
use runvil::harness::{
    self, PluginSource, Record, RecordKind, RunId, RunMeta, RunRecorder, StopAt, Timer,
};
use runvil_journal::RecordObserver;
use runvil_types::{BoxFuture, Error, ErrorFact, Timestamp, with_fact};
use serde_json::{Map, Value, json};

use crate::discovery::ensure_parent_dir;
use crate::redact::Redactor;

/// Destination for streaming redacted JSONL trace records (`--trace`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceTarget {
    /// Stream JSONL records to `stderr`.
    Stderr,
    /// Truncate and write JSONL records to a local file.
    File(PathBuf),
}

#[derive(Debug)]
pub(crate) struct TraceRunHeader {
    pub(crate) prompt: String,
    pub(crate) model_origin: Option<String>,
    pub(crate) offline: bool,
    pub(crate) plugins: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct TraceRecorder {
    redactor: Redactor,
    header: TraceRunHeader,
    state: Mutex<TraceState>,
}

#[derive(Debug)]
pub(crate) struct NoopRecorder {
    next_id: AtomicI64,
}

#[derive(Debug)]
enum TraceSink {
    Stderr,
    File(File),
}

#[derive(Debug, Clone, Copy)]
struct EntryMeta<'a> {
    timestamp: Timestamp,
    run_id: Option<i64>,
    kind: &'a str,
    task: Option<&'a str>,
    task_seq: Option<u32>,
    effect: Option<u64>,
}

impl<'a> EntryMeta<'a> {
    fn host(timestamp: Timestamp, run_id: Option<i64>, kind: &'a str) -> Self {
        Self {
            timestamp,
            run_id,
            kind,
            task: None,
            task_seq: None,
            effect: None,
        }
    }

    fn record(timestamp: Timestamp, run: RunId, kind: &'a str, record: &'a Record) -> Self {
        Self {
            timestamp,
            run_id: Some(run.get()),
            kind,
            task: Some(&record.task_id),
            task_seq: Some(record.task_seq),
            effect: record.effect_id,
        }
    }
}

#[derive(Debug)]
struct TraceState {
    sink: TraceSink,
    seq: u64,
    next_run_id: i64,
    active_run_id: Option<RunId>,
    ended: bool,
}

impl TraceRecorder {
    pub(crate) fn open(
        target: &TraceTarget,
        redactor: Redactor,
        header: TraceRunHeader,
    ) -> Result<Self, Error> {
        let sink = match target {
            TraceTarget::Stderr => TraceSink::Stderr,
            TraceTarget::File(path) => {
                ensure_parent_dir(path).map_err(|(parent, error)| {
                    let mut err = harness::make_recorder_error(error);
                    err.message = format!(
                        "cannot create trace directory {}: {}",
                        parent.display(),
                        err.message
                    );
                    let err =
                        with_fact(err, ErrorFact::Path, parent.to_string_lossy().into_owned());
                    with_fact(err, ErrorFact::Reason, "trace_dir")
                })?;
                let file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(path)
                    .map_err(|error| {
                        let io_text = error.to_string();
                        let mut err = harness::make_recorder_error(error);
                        err.message =
                            format!("cannot open trace file {}: {io_text}", path.display());
                        let err =
                            with_fact(err, ErrorFact::Path, path.to_string_lossy().into_owned());
                        with_fact(err, ErrorFact::Reason, "trace_open")
                    })?;
                TraceSink::File(file)
            }
        };

        Ok(Self {
            redactor,
            header,
            state: Mutex::new(TraceState {
                sink,
                seq: 0,
                next_run_id: 1,
                active_run_id: None,
                ended: false,
            }),
        })
    }

    pub(crate) fn emit_plugin_loaded(
        &self,
        name: &str,
        version: &str,
        source: &PluginSource,
    ) -> Result<(), Error> {
        let source_value = match source {
            PluginSource::Library(path) => Value::String(path.to_string_lossy().into_owned()),
            PluginSource::Linked => Value::String(String::from("linked")),
            _ => Value::String(String::from("unknown")),
        };
        let payload = json!({
            "name": name,
            "version": version,
            "source": source_value,
        });
        self.emit_host_event("plugin_loaded", payload)
    }

    pub(crate) fn emit_prompt_parsed(
        &self,
        file: &str,
        name: &str,
        included_count: usize,
    ) -> Result<(), Error> {
        let payload = json!({
            "file": file,
            "name": name,
            "included_prompts": included_count,
        });
        self.emit_host_event("prompt_parsed", payload)
    }

    pub(crate) fn emit_forced_cancel(&self, reason: &str) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        state.ended = true;
        let run_id = state.active_run_id.map(RunId::get);
        let payload = json!({
            "status": "canceled",
            "reason": reason,
        });
        let _ = write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::host(TokioTimer.now(), run_id, "run_end"),
            payload,
        );
    }

    fn emit_host_event(&self, kind: &str, payload: Value) -> Result<(), Error> {
        let mut state = self.lock();
        let run_id = state.active_run_id.map(RunId::get);
        write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::host(TokioTimer.now(), run_id, kind),
            payload,
        )
        .map_err(|error| {
            let io_text = error.to_string();
            let mut err = harness::make_recorder_error(error);
            err.message = format!("cannot write trace record: {io_text}");
            with_fact(err, ErrorFact::Reason, "trace_write")
        })
    }

    fn run_start_payload(&self) -> Value {
        json!({
            "prompt": self.header.prompt,
            "model_origin": self.header.model_origin,
            "offline": self.header.offline,
            "plugins": self.header.plugins,
        })
    }

    fn record_begin_sync(&self, started_at: Timestamp) -> Result<RunId, Error> {
        let mut state = self.lock();
        let id = RunId::from_raw(state.next_run_id);
        state.next_run_id += 1;
        state.active_run_id = Some(id);
        state.ended = false;

        write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::host(started_at, Some(id.get()), "run_start"),
            self.run_start_payload(),
        )
        .map_err(harness::make_recorder_error)?;
        Ok(id)
    }

    fn record_item_sync(&self, run: RunId, kind: &str, mut record: Record) -> Result<(), Error> {
        let payload = std::mem::take(&mut record.payload);
        let mut state = self.lock();
        write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::record(TokioTimer.now(), run, kind, &record),
            payload,
        )
        .map_err(harness::make_recorder_error)
    }

    fn record_stop_sync(&self, run: RunId, stop: &StopAt) -> Result<(), Error> {
        let payload = json!({
            "after": stop.after,
            "check": stop.check,
            "at": stop.at.as_str(),
            "reached": stop.reached,
        });
        let mut state = self.lock();
        write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::host(TokioTimer.now(), Some(run.get()), "stop_note"),
            payload,
        )
        .map_err(harness::make_recorder_error)
    }

    fn record_end_sync(&self, run: RunId, result: &Result<String, Error>) -> Result<(), Error> {
        let mut state = self.lock();
        state.ended = true;
        write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::host(TokioTimer.now(), Some(run.get()), "run_end"),
            run_end_payload(result),
        )
        .map_err(harness::make_recorder_error)
    }

    fn lock(&self) -> MutexGuard<'_, TraceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RunRecorder for TraceRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(future::ready(self.record_begin_sync(meta.started_at)))
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        let kind = classify_record_kind(&record);
        Box::pin(future::ready(self.record_item_sync(run, kind, record)))
    }

    fn append_event<'a>(
        &'a self,
        run: RunId,
        record: Record,
        event: &'a Event,
    ) -> BoxFuture<'a, Result<(), Error>> {
        let kind = classify_event_kind(event);
        Box::pin(future::ready(self.record_item_sync(run, kind, record)))
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(future::ready(self.record_stop_sync(run, &stop)))
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(future::ready(self.record_end_sync(run, &result)))
    }
}

impl RecordObserver for TraceRecorder {
    fn on_run_start(&self, run: RunId, meta: &RunMeta) {
        let mut state = self.lock();
        state.active_run_id = Some(run);
        state.ended = false;
        let _ = write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::host(meta.started_at, Some(run.get()), "run_start"),
            self.run_start_payload(),
        );
    }

    fn on_record(
        &self,
        run: RunId,
        _seq: u64,
        record: &Record,
        event: Option<&Event>,
        replayed: bool,
    ) {
        let kind = event.map_or_else(|| classify_record_kind(record), classify_event_kind);
        let payload = if replayed {
            json!({
                "replayed": true,
                "record": record.payload,
            })
        } else {
            record.payload.clone()
        };
        let mut state = self.lock();
        let _ = write_entry(
            &mut state,
            &self.redactor,
            EntryMeta::record(TokioTimer.now(), run, kind, record),
            payload,
        );
    }

    fn on_run_end(&self, run: RunId, result: &Result<String, Error>) {
        let _ = self.record_end_sync(run, result);
    }
}

impl NoopRecorder {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicI64::new(1),
        }
    }
}

impl RunRecorder for NoopRecorder {
    fn begin_run(&self, _meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        Box::pin(future::ready(Ok(RunId::from_raw(id))))
    }

    fn append(&self, _run: RunId, _record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(future::ready(Ok(())))
    }

    fn end_run(
        &self,
        _run: RunId,
        _result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(future::ready(Ok(())))
    }
}

fn classify_record_kind(record: &Record) -> &'static str {
    match record.kind {
        RecordKind::Effect => {
            if record.payload.get("Chat").is_some() {
                "model_request"
            } else if record.payload.get("ToolCall").is_some() {
                "tool_call"
            } else {
                "effect"
            }
        }
        RecordKind::Answer => {
            if record.payload.get("Chat").is_some() {
                "model_response"
            } else if record.payload.get("ToolCall").is_some() {
                "tool_result"
            } else {
                "answer"
            }
        }
        RecordKind::Event => "event",
    }
}

fn classify_event_kind(event: &Event) -> &'static str {
    match event {
        Event::LuaChunkStarted { .. }
        | Event::LuaChunkSucceeded { .. }
        | Event::LuaChunkFailed { .. }
        | Event::Lua { .. } => "lua_step",
        Event::RunFailed { .. }
        | Event::ModelTurnFailed { .. }
        | Event::ToolCallFailed { .. }
        | Event::LuaLibraryLoadFailed { .. } => "error",
        _ => "event",
    }
}

fn run_end_payload(result: &Result<String, Error>) -> Value {
    match result {
        Ok(output) => json!({
            "status": "succeeded",
            "output_bytes": output.len(),
        }),
        Err(error) if error.is_canceled() => json!({
            "status": "canceled",
            "code": error.code.tag(),
            "message": error.message,
            "prose": error.prose,
        }),
        Err(error) => json!({
            "status": "failed",
            "code": error.code.tag(),
            "message": error.message,
            "prose": error.prose,
        }),
    }
}

fn write_entry(
    state: &mut TraceState,
    redactor: &Redactor,
    meta: EntryMeta<'_>,
    payload: Value,
) -> io::Result<()> {
    state.seq += 1;
    let mut entry = Map::new();
    entry.insert(String::from("seq"), Value::from(state.seq));
    entry.insert(
        String::from("ts"),
        Value::String(meta.timestamp.to_rfc3339()),
    );
    entry.insert(
        String::from("run_id"),
        meta.run_id.map_or(Value::Null, Value::from),
    );
    entry.insert(String::from("kind"), Value::String(String::from(meta.kind)));
    if let Some(task) = meta.task {
        entry.insert(String::from("task"), Value::String(task.to_owned()));
    }
    if let Some(task_seq) = meta.task_seq {
        entry.insert(String::from("task_seq"), Value::from(task_seq));
    }
    if let Some(effect) = meta.effect {
        entry.insert(String::from("effect"), Value::from(effect));
    }
    entry.insert(String::from("payload"), payload);

    let redacted = redactor.redact_json(&Value::Object(entry));
    let mut line = serde_json::to_string(&redacted)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    line.push('\n');

    match &mut state.sink {
        TraceSink::Stderr => {
            let mut stderr = io::stderr().lock();
            stderr.write_all(line.as_bytes())?;
            stderr.flush()
        }
        TraceSink::File(file) => {
            file.write_all(line.as_bytes())?;
            file.flush()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use runvil::harness::FindTextPrompt;
    use runvil::{Harness, Host, RunSetup};
    use runvil_types::{ErrorCode, OfflineBroker};
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn writes_redacted_jsonl_with_error_prose_and_idempotent_forced_cancel() {
        let temp = TempDir::new().unwrap();
        let trace_path = temp.path().join("nested/trace.jsonl");
        let redactor = Redactor::new([String::from("secret-tok-42")]);
        let recorder = Arc::new(
            TraceRecorder::open(
                &TraceTarget::File(trace_path.clone()),
                redactor,
                TraceRunHeader {
                    prompt: String::from("demo.md"),
                    model_origin: None,
                    offline: true,
                    plugins: vec![String::from("std@0.1.0")],
                },
            )
            .unwrap(),
        );

        recorder
            .emit_plugin_loaded("std", "0.1.0", &PluginSource::Linked)
            .unwrap();
        recorder.emit_prompt_parsed("demo.md", "demo", 0).unwrap();

        let source = "---\nname: demo\ndescription: Demo\nrunvil: 0\n---\n\n## Fail\n\n```lua\nerror('boom with secret-tok-42')\n```\n";
        let host = Host::builder(FindTextPrompt::new("demo.md", source)).build();
        let prompt = host.parse("demo.md").unwrap();
        let setup = RunSetup::new(
            Arc::clone(&recorder) as Arc<dyn RunRecorder>,
            Arc::new(OfflineBroker),
            Arc::new(TokioTimer),
        );
        let report = Harness::new(host, prompt, setup).run().await.unwrap();
        assert_eq!(report.run_id.get(), 1);
        assert_eq!(report.result.unwrap_err().code, ErrorCode::LuaRuntime);

        // Second end via forced cancel is ignored once `ended` is set.
        recorder.emit_forced_cancel("timeout");

        let raw = fs::read_to_string(&trace_path).unwrap();
        assert!(!raw.contains("secret-tok-42"), "{raw}");
        let lines: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.first().unwrap()["kind"], json!("plugin_loaded"));
        assert_eq!(lines[1]["kind"], json!("prompt_parsed"));
        assert_eq!(lines[2]["kind"], json!("run_start"));
        let last = lines.last().unwrap();
        assert_eq!(last["kind"], json!("run_end"));
        assert_eq!(last["payload"]["status"], json!("failed"));
        assert!(
            last["payload"]["message"]
                .as_str()
                .unwrap()
                .contains("boom with [REDACTED]")
        );
        assert_eq!(
            last["payload"]["prose"],
            json!(format!(
                "boom with [REDACTED]. {}",
                ErrorCode::LuaRuntime.prose()
            ))
        );
    }

    #[tokio::test]
    async fn noop_recorder_starts_run_ids_at_one() {
        let noop = Arc::new(NoopRecorder::new());
        let source = "---\nname: ok\ndescription: Ok\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'done'\n```\n";
        let host = Host::builder(FindTextPrompt::new("ok.md", source)).build();
        let prompt = host.parse("ok.md").unwrap();

        let setup1 = RunSetup::new(
            Arc::clone(&noop) as Arc<dyn RunRecorder>,
            Arc::new(OfflineBroker),
            Arc::new(TokioTimer),
        );
        let r1 = Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup1)
            .run()
            .await
            .unwrap();
        let setup2 = RunSetup::new(
            noop as Arc<dyn RunRecorder>,
            Arc::new(OfflineBroker),
            Arc::new(TokioTimer),
        );
        let r2 = Harness::new(host, prompt, setup2).run().await.unwrap();
        assert_eq!(r1.run_id.get(), 1);
        assert_eq!(r2.run_id.get(), 2);
    }
}
