//! Structured diagnostic formatting (text and JSON) with `Error::prose`
//! preservation and POSIX exit-code mapping shared by CLI and MCP hosts.

mod hints;

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::Path;

use runvil_journal::JournalError;
use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::{Map, Value, json};

use self::hints::Stage;
use crate::redact::Redactor;
use crate::runner::{HostError, HostFailure};

/// Closed set of process exit codes documented in `docs/cli.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitKind {
    /// Runtime, Lua, tool, unmet runtime requirement, or journal I/O error (`1`).
    Runtime = 1,
    /// Usage, parse, schema, or `--check` failure (`2`).
    UsageOrCheck = 2,
    /// Provider configuration, authentication, or transport failure (`3`).
    Provider = 3,
    /// Canceled by `--timeout`, `SIGINT`, `SIGTERM`, or explicit cancel (`4`).
    Canceled = 4,
    /// Plugin discovery or C-ABI load failure (`5`).
    Plugin = 5,
}

impl ExitKind {
    /// Returns the numeric POSIX exit code (`1..=5`).
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }
}

/// Source code location and snippet for a [`Diagnostic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpan {
    /// Display path of the offending file.
    pub file: String,
    /// 1-based starting line number.
    pub line: u32,
    /// 1-based starting column number.
    pub column: u32,
    /// Optional 1-based ending line number.
    pub end_line: Option<u32>,
    /// Optional 1-based ending column number.
    pub end_column: Option<u32>,
    /// Optional source line text rendered with a caret underline.
    pub source_line: Option<String>,
    /// Optional inline label next to the caret underline.
    pub label: Option<String>,
}

/// Structured, secret-redactable failure diagnostic carrying error code,
/// source location, model-facing `prose`, facts, and an actionable `fix` hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    inner: Box<DiagnosticInner>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticInner {
    exit: ExitKind,
    code: String,
    message: String,
    prose: String,
    span: Option<SourceSpan>,
    notes: Vec<(String, String)>,
    facts: BTreeMap<String, Value>,
    fix: String,
}

impl Diagnostic {
    /// Constructs a [`Diagnostic`] with explicit exit category, machine code,
    /// message, model-facing prose, and fix hint.
    #[must_use]
    pub fn new(
        exit: ExitKind,
        code: impl Into<String>,
        message: impl Into<String>,
        prose: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            inner: Box::new(DiagnosticInner {
                exit,
                code: code.into(),
                message: message.into(),
                prose: prose.into(),
                span: None,
                notes: Vec::new(),
                facts: BTreeMap::new(),
                fix: fix.into(),
            }),
        }
    }

    /// Exit code category (`1..=5`).
    #[must_use]
    pub fn exit_kind(&self) -> ExitKind {
        self.inner.exit
    }

    /// Stable machine-readable diagnostic code.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.inner.code
    }

    /// Human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.inner.message
    }

    /// Model-facing error prose preserved from `runvil_types::Error::prose`.
    #[must_use]
    pub fn prose(&self) -> &str {
        &self.inner.prose
    }

    /// Actionable remediation instruction.
    #[must_use]
    pub fn fix(&self) -> &str {
        &self.inner.fix
    }

    /// Additional labeled context notes attached to this diagnostic.
    #[must_use]
    pub fn notes(&self) -> &[(String, String)] {
        &self.inner.notes
    }

    /// Attaches a source code span.
    #[must_use]
    pub fn with_span(mut self, span: SourceSpan) -> Self {
        self.inner.span = Some(span);
        self
    }

    /// Attaches a structured key-value fact.
    #[must_use]
    pub fn with_fact(mut self, key: impl Into<String>, value: Value) -> Self {
        self.inner.facts.insert(key.into(), value);
        self
    }

    /// Builds a `journal.not_found` diagnostic for a missing SQLite journal.
    #[must_use]
    pub fn journal_not_found(path: &Path) -> Self {
        Self::new(
            ExitKind::UsageOrCheck,
            "journal.not_found",
            format!("journal file does not exist: {}", path.display()),
            "The requested run journal file does not exist.",
            "Run a prompt with `--journal <PATH>` first, or pass `--journal <PATH>` pointing to an existing journal.",
        )
    }

    /// Builds a diagnostic from a [`JournalError`].
    #[must_use]
    pub fn from_journal_error(code: &'static str, error: &JournalError) -> Self {
        if matches!(error, JournalError::InUse) {
            return Self::new(
                ExitKind::Runtime,
                "journal.in_use",
                error.to_string(),
                "Another session is currently writing to this run journal.",
                "Wait for the active `runvil` session using this journal to finish, or pass a separate `--journal <PATH>`.",
            );
        }
        Self::new(
            ExitKind::Runtime,
            code,
            error.to_string(),
            "The run journal operation failed.",
            "Verify the `--journal` file path, run id, and cutoff point (`runvil runs` lists available runs).",
        )
    }

    /// Converts a [`HostFailure`] into a structured [`Diagnostic`].
    #[must_use]
    pub fn from_host_failure(failure: &HostFailure) -> Self {
        let offline = failure.offline();
        let prompt_display = failure.prompt_display();
        let mut diagnostic = match failure.kind() {
            HostError::Parse {
                error,
                notes,
                extra_facts,
            } => from_runvil_error(
                error,
                Stage::Parse,
                offline,
                prompt_display,
                notes,
                extra_facts,
            ),
            HostError::Plugin {
                error,
                notes,
                extra_facts,
            } => from_runvil_error(
                error,
                Stage::Plugin,
                offline,
                prompt_display,
                notes,
                extra_facts,
            ),
            HostError::Runtime { error, notes } => {
                from_runvil_error(error, Stage::Runtime, offline, prompt_display, notes, &[])
            }
            HostError::Journal { code, source } => Self::from_journal_error(code, source),
            HostError::JournalNotFound(path) => Self::journal_not_found(path),
            HostError::TimedOut { seconds } => Self::new(
                ExitKind::Canceled,
                "run.timeout",
                format!("run exceeded wall-clock timeout of {seconds}s and was canceled"),
                ErrorCode::Canceled.prose(),
                "Increase `--timeout <SECONDS>`, simplify the prompt workflow, or inspect `--trace` to find the slow step.",
            )
            .with_fact("timeout_seconds", Value::from(*seconds)),
            HostError::Interrupted { signal } => Self::new(
                ExitKind::Canceled,
                "run.canceled",
                format!("run canceled by {signal}"),
                ErrorCode::Canceled.prose(),
                "Inspect `--trace` for partial progress up to cancellation.",
            )
            .with_fact("signal", Value::from(*signal)),
        };
        if let Some((id, path)) = failure.recording() {
            let id = id.get();
            diagnostic = diagnostic
                .with_fact("run_id", Value::from(id))
                .with_fact("journal", Value::from(path.to_string_lossy().into_owned()));
            if diagnostic.code() == "lua.runtime" {
                diagnostic.inner.fix = format!(
                    "Check the Lua code at the reported location. Use `runvil inspect {id} --events --effects` with the recorded `--journal` path to see preceding steps."
                );
            }
        }
        if failure.checkpoint_pending() {
            diagnostic = diagnostic.with_fact("checkpoint_pending", Value::Bool(true));
            diagnostic
                .inner
                .notes
                .push(("journal".into(), crate::runner::CHECKPOINT_PENDING.into()));
        }
        diagnostic
    }

    /// Renders a human-readable rustc-style redacted text diagnostic.
    #[must_use]
    pub fn render_text(&self, redactor: &Redactor) -> String {
        let code = redactor.redact_str(&self.inner.code);
        let message = redactor.redact_str(&self.inner.message);
        let prose = redactor.redact_str(&self.inner.prose);
        let fix = redactor.redact_str(&self.inner.fix);

        // Keep the recording visible even if MCP truncates a long traceback.
        let mut out = String::new();
        if let (Some(Value::Number(id)), Some(Value::String(path))) = (
            self.inner.facts.get("run_id"),
            self.inner.facts.get("journal"),
        ) {
            let _ = writeln!(out, "recorded: run {id} in {}", redactor.redact_str(path));
        }
        let _ = write!(out, "error[{code}]: {message}");
        if let Some(span) = &self.inner.span {
            render_span(&mut out, span, redactor);
        }
        for (key, value) in &self.inner.notes {
            let clean_value = redactor.redact_str(value);
            let _ = write!(out, "\n   = {key}: {clean_value}");
        }
        if !prose.is_empty() {
            let _ = write!(out, "\n   = prose: {prose}");
        }
        if !fix.is_empty() {
            let _ = write!(out, "\n   = fix: {fix}");
        }
        out
    }

    /// Builds a secret-redacted JSON object matching the CLI and MCP diagnostic schema.
    #[must_use]
    pub fn to_json_value(&self, redactor: &Redactor) -> Value {
        let mut facts_map = Map::new();
        for (key, value) in &self.inner.facts {
            facts_map.insert(key.clone(), value.clone());
        }
        for (key, value) in &self.inner.notes {
            facts_map
                .entry(key.clone())
                .or_insert_with(|| Value::String(value.clone()));
        }

        let (file, line, column) = match &self.inner.span {
            Some(span) => (
                Value::String(span.file.clone()),
                Value::from(span.line),
                Value::from(span.column),
            ),
            None => (Value::Null, Value::Null, Value::Null),
        };

        let payload = json!({
            "code": self.inner.code,
            "file": file,
            "line": line,
            "column": column,
            "message": self.inner.message,
            "prose": self.inner.prose,
            "facts": Value::Object(facts_map),
            "fix": self.inner.fix,
        });

        redactor.redact_json(&payload)
    }

    /// Renders a single-line secret-redacted JSON string.
    #[must_use]
    pub fn render_json(&self, redactor: &Redactor) -> String {
        let redacted = self.to_json_value(redactor);
        serde_json::to_string(&redacted).unwrap_or_else(|_| String::from("{}"))
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.inner.message)
    }
}

impl std::error::Error for Diagnostic {}

fn from_runvil_error(
    error: &Error,
    stage: Stage,
    offline: bool,
    prompt_display: &str,
    extra_notes: &[(&'static str, String)],
    extra_facts: &[(&'static str, Value)],
) -> Diagnostic {
    let missing_include = hints::is_missing_include(error, stage);
    let (exit, code, fix) = hints::classify_runvil(error, stage, offline, prompt_display);
    let message = if missing_include {
        let missing = error
            .facts
            .get(&ErrorFact::Name)
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        format!("included prompt {missing:?} not found")
    } else {
        error.message.clone()
    };

    let reason = error.facts.get(&ErrorFact::Reason).and_then(Value::as_str);
    let is_json_syntax = reason == Some("invalid_json");

    let mut facts = BTreeMap::new();
    for (key, value) in &error.facts {
        if is_json_syntax && *key == ErrorFact::Anchor {
            continue;
        }
        facts.insert(String::from(fact_name(*key)), value.clone());
    }
    for (key, value) in extra_facts {
        facts.insert((*key).to_owned(), value.clone());
    }

    let notes = extra_notes
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect();
    let inline_snippet = is_json_syntax
        .then(|| error.facts.get(&ErrorFact::Anchor).and_then(Value::as_str))
        .flatten()
        .map(str::to_owned);
    let label = span_label(error, missing_include, is_json_syntax);
    let span = error
        .at
        .as_ref()
        .map(|at| build_source_span(at, inline_snippet, label));

    Diagnostic {
        inner: Box::new(DiagnosticInner {
            exit,
            code,
            message,
            prose: error.prose.clone(),
            span,
            notes,
            facts,
            fix,
        }),
    }
}

fn render_span(out: &mut String, span: &SourceSpan, redactor: &Redactor) {
    let file = redactor.redact_str(&span.file);
    let line_num = span.line;
    let col_num = span.column.max(1);
    let _ = write!(out, "\n  --> {file}:{line_num}:{col_num}");

    if let Some(raw_line) = &span.source_line {
        let source_line = redactor.redact_str(raw_line);
        let line_label = line_num.to_string();
        let gutter = " ".repeat(line_label.len());
        let (caret_offset, caret_len) = caret_range(&source_line, span);
        let padding = " ".repeat(caret_offset);
        let carets = "^".repeat(caret_len.max(1));

        let _ = write!(out, "\n{gutter} |");
        let _ = write!(out, "\n{line_label} | {source_line}");
        let _ = write!(out, "\n{gutter} | {padding}{carets}");
        if let Some(label) = &span.label {
            let clean_label = redactor.redact_str(label);
            let _ = write!(out, " {clean_label}");
        }
        let _ = write!(out, "\n{gutter} |");
    }
}

fn fact_name(fact: ErrorFact) -> &'static str {
    match fact {
        ErrorFact::Path => "path",
        ErrorFact::Name => "name",
        ErrorFact::Task => "task",
        ErrorFact::Tasks => "tasks",
        ErrorFact::Anchor => "anchor",
        ErrorFact::Count => "count",
        ErrorFact::Limit => "limit",
        ErrorFact::Rule => "rule",
        ErrorFact::ValidUpTo => "valid_up_to",
        ErrorFact::Reason => "reason",
        ErrorFact::FinishReason => "finish_reason",
        ErrorFact::HttpStatus => "http_status",
        ErrorFact::Section => "section",
        ErrorFact::Chain => "chain",
        ErrorFact::Run => "run",
    }
}

fn span_label(error: &Error, missing_include: bool, is_json_syntax: bool) -> Option<String> {
    if is_json_syntax {
        return Some(String::from("JSON syntax error"));
    }
    if missing_include {
        return Some(String::from("referenced in front-matter `prompts:` list"));
    }
    if error.code == ErrorCode::LuaCompile {
        let section = error.facts.get(&ErrorFact::Section).and_then(Value::as_str);
        return Some(match section {
            Some(name) if !name.is_empty() => format!("Lua parse error in section {name:?}"),
            _ => String::from("Lua parse error"),
        });
    }
    None
}

fn build_source_span(
    at: &runvil_types::SourceSpan,
    inline_snippet: Option<String>,
    label: Option<String>,
) -> SourceSpan {
    let source_line =
        inline_snippet.or_else(|| read_line_from_file(Path::new(&at.file), at.start_line.get()));
    SourceSpan {
        file: at.file.clone(),
        line: at.start_line.get(),
        column: at.start_column.get(),
        end_line: Some(at.end_line.get()),
        end_column: Some(at.end_column.get()),
        source_line,
        label,
    }
}

fn read_line_from_file(path: &Path, line_number: u32) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    let index = usize::try_from(line_number.checked_sub(1)?).ok()?;
    contents
        .lines()
        .nth(index)
        .map(|line| line.trim_end_matches('\r').to_owned())
}

fn caret_range(source_line: &str, span: &SourceSpan) -> (usize, usize) {
    let char_count = source_line.chars().count();
    let col_idx = usize::try_from(span.column.saturating_sub(1)).unwrap_or(0);

    if span.end_line == Some(span.line)
        && let Some(end_col) = span.end_column
        && end_col > span.column
    {
        let len = usize::try_from(end_col - span.column).unwrap_or(1);
        return (col_idx.min(char_count), len);
    }

    if span.column <= 1 {
        let leading = source_line
            .chars()
            .take_while(|ch| ch.is_whitespace())
            .count();
        let trimmed_len = source_line.trim().chars().count();
        if trimmed_len > 0 {
            return (leading, trimmed_len);
        }
    }

    let offset = col_idx.min(char_count);
    let token_len = source_line
        .chars()
        .skip(offset)
        .take_while(|ch| !ch.is_whitespace())
        .count()
        .max(1);
    (offset, token_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_status_fact_serializes_as_number_in_json_diagnostics() {
        let mut error = Error::new(ErrorCode::Unavailable, "rejected", "rejected");
        error
            .facts
            .insert(ErrorFact::Reason, Value::from("provider_rejected_key"));
        error.facts.insert(ErrorFact::HttpStatus, Value::from(403));
        let diagnostic = from_runvil_error(&error, Stage::Runtime, false, "prompt.md", &[], &[]);
        let payload = diagnostic.to_json_value(&Redactor::default());
        assert_eq!(payload["facts"]["http_status"], Value::from(403));
        assert!(payload["facts"]["http_status"].is_u64());
    }
}
