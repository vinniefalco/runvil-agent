<!-- source: 2026-12-18 Runvil Agent planning huddle and runvil-harness crate APIs -->

# Product Specification: `runvil-agent`

- **Document type:** Product specification and CLI contract
- **Repository:** `runvil-agent` (standalone Rust binary crate)
- **Owner:** Kirill (Engine and Harness track, joined by Andy Britto)
- **Primary consumers:** Engine/Harness developers, coding agents authoring Runvil prompts, and Django web backend services (`Agora`, `Paperweight`, `The Herald`, `diligence`)
- **Status:** Draft v1 for initial implementation

## Executive Summary

`runvil-agent` is a standalone Rust command-line **Host** for the Runvil Engine and Harness. Developers use it to test and debug prompts. Applications such as Django can invoke the same binary to run prompts in production.

Fresh runs take a Runvil `.md` file and optional inline text or JSON from a file or `stdin`. Final markdown goes to `stdout` or a target file. `--check` validates prompts offline, diagnostics explain failures and suggest fixes, and `--trace` records redacted Engine events and effects. Replay can reuse archived sources.

## 1. Product Purpose, Users, and Scope Boundaries

`runvil-agent` fills the operational gap between the Runvil Rust libraries (`runvil-harness`) and real workloads. Building a focused CLI before resuming desktop UI work keeps the Engine and Harness scope tight so the team can verify real multi-step prompts in production immediately (Confidence: high - headless CLI invocation exercises every Engine and Harness code path without GUI maintenance overhead).

### 1.1 Primary User Workflows

1. **Engine and Harness development:** Developers run prompts against configured endpoints, capture `--trace` logs, reproduce failures from journals and harden `runvil-engine` and `runvil-harness`.
2. **Agent-driven prompt authoring:** A coding agent (such as Cursor or Claude Code) translates prose-orchestrated workflows like `diligence` into Lua-orchestrated Runvil prompts, running `runvil-agent --check` and full runs in a tight edit-compile-fix loop until the prompt compiles and passes.
3. **Production web execution (Django):** Django web workers spawn `runvil-agent` as a subprocess with a locked-down plugin allowlist, pipe structured JSON input in, enforce a wall-clock timeout, capture markdown from `stdout`, and render or store the output for site features.

### 1.2 Explicit Scope Boundaries

- **Single-shot CLI process:** One run invocation executes one prompt run (or one `--check` pass) and exits with a deterministic status code.
- **Direct inference:** Core routes completions to native Anthropic, Gemini or OpenAI-compatible endpoints. `runvil models` lists models on request. The Web Plugin uses an independent Brave credential.
- **Text and JSON inputs only:** Inputs arrive as UTF-8 CLI text, local JSON files (which may reference or encode attachments such as base64 images), or `stdin` JSON. Audio capture and voice transcription stay outside this binary.

## 2. Architecture and `runvil-harness` Integration

`runvil-agent` is a thin Host binary built directly on the public APIs of `runvil-harness` (pinned by git commit in `Cargo.toml`, matching `runvil-plugin-api` where plugins are linked). Table 1 maps each CLI subsystem to its underlying `runvil-harness` component.

| `runvil-agent` Responsibility | `runvil-harness` / Client Component | Notes |
|---|---|---|
| Prompt discovery and multi-file includes | `runvil::Host::builder(PromptSet)` | Loads the entry prompt plus every file and directory passed via `--include-dir` so `prompts:` references resolve |
| Plugin loading and capability reporting | `HostBuilder::with_*`, `PluginReport`, `HostResources` | Loads C-ABI library plugins from `--plugins-dir` or `--plugin` and binds the Brave resource via `provide_web_search` |
| Offline syntax and compile check (`--check`) | `Host::parse(name)` | Parses the entry prompt and every reachable prompt in its `prompts:` list, returning `runvil_types::Error` with `SourceSpan` before starting a run |
| Live inference and timers | `InferenceBroker`, `TokioTimer` | `RunSetup` takes endpoint and model identities and roles from the broker. Fresh `--offline` runs use `OfflineBroker`. |
| Execution and lifecycle control | `Harness::new`, `RunSetup`, `RunControl`, `RunLimits` | Wires arguments, workspace filesystem root, model override, turn/tool caps, and `SIGINT`/`SIGTERM` cancellation |
| Structured event and effect tracing | Custom `runvil::harness::RunRecorder` | Streams every effect, tool result, model round, stop note, and final outcome into redacted JSONL |

*Table 1: Mapping of Agent features onto Core primitives.*

Keeping `runvil-agent` strictly on the public `runvil` facade ensures the CLI exercises the exact contract external Hosts rely on, exposing ergonomics or diagnostic gaps in `runvil-engine` and `runvil-harness` immediately.

## 3. Command-Line Interface and Stream Contract

### 3.1 Invocation Syntax

The entry prompt file is always a required positional argument (or `--prompt <PATH>` alias if preferred, though a required positional path keeps shell commands concise and readable):

```text
runvil <PROMPT_FILE> [OPTIONS]
```

Typical examples across all three workflows:

```bash
# 1. Fast offline syntax and Lua compile check
runvil prompts/diligence.md --include-dir ./prompts --plugins-dir ./plugins --check

# 2. Quick developer run with short inline input, writing markdown to stdout
runvil prompts/diligence.md --model openai/gpt-5 --input "Alphabet Inc." --trace trace.jsonl

# 3. Structured JSON input from file, markdown written to file
runvil prompts/diligence.md --model openai/gpt-5 --input-file company.json -o report.md --plugins-dir ./plugins

# 4. Headless Django subprocess invocation with stdin JSON and strict timeout
runvil /srv/prompts/paperweight.md \
  --model openai/gpt-5 \
  --include-dir /srv/prompts \
  --plugin /srv/plugins/runvil_plugin_std.so \
  --plugin /srv/plugins/runvil_plugin_web.so \
  --input-file - \
  --timeout 180 \
  --trace /var/log/runvil/run-4821.jsonl
```

### 3.2 CLI Flags Reference

Table 2 covers the main run options. See the [CLI reference](../docs/cli.md) for all commands.

| Flag / Argument | Type / Default | Behavior |
|---|---|---|
| `<PROMPT_FILE>` | Required path | Path to the entry Runvil `.md` prompt file |
| `--input <TEXT>` | Optional string | Short inline text input (mutually exclusive with `--input-file`) |
| `--input-file <PATH>` | Optional path or `-` | Path to a UTF-8 JSON input file, or `-` to read JSON from `stdin` |
| `-o, --output <PATH>` | Optional path (default `stdout`) | Writes final markdown output to `<PATH>` atomically (temp file + rename) instead of `stdout` |
| `--include-dir <DIR>` | Repeatable path | Adds a directory to `PromptSet` so `prompts:` declarations can include other `.md` prompts (the entry prompt's parent directory is searched first by default) |
| `--plugins-dir <DIR>` | Repeatable path | Loads all Runvil C-ABI library plugins found in `<DIR>` |
| `--plugin <PATH>` | Repeatable path | Loads one specific C-ABI plugin binary (preferred for locked-down Django production allowlists) |
| `--check` | Boolean flag | Runs offline parse, include resolution, plugin declaration check, and Lua compile check, then exits |
| `--offline` | Boolean flag | Runs the prompt with `OfflineBroker` (useful for pure-Lua prompts and unit tests that make zero LLM calls) |
| `--trace [PATH]` | Optional path (default `stderr` when flag set without path) | Records every Engine event, effect, answer, and stop note in redacted JSONL |
| `--workdir <DIR>` | Optional path | Directory exposed as the run's filesystem sandbox when a prompt uses file tools (defaults to isolated memory filesystem when omitted) |
| `--model <NAME>` | Optional `endpoint/model` | Overrides `RUNVIL_MODEL` and the saved default |
| `--role <ROLE=MODEL>` | Repeatable binding | Sets a role directly. A live run needs a model or role binding. |
| `--brave-key <KEY>` | Optional string | Overrides `BRAVE_API_KEY` and the saved Brave key |
| `--timeout <SECONDS>` | Optional integer | Hard wall-clock deadline; cancels the run via `RunControl` on expiry |
| `--error-format <FMT>` | `text` (default) or `json` | Formats diagnostics as human/agent-readable plain text or structured JSON on `stderr` |

*Table 2: Command-line interface specification for `runvil-agent`.*

### 3.3 Output Streams and Exit Codes

Strict stream hygiene keeps Django integrations simple and shell pipelines reliable:

- **`stdout`:** Contains only the prompt's final markdown output when `-o` is omitted. Diagnostic text, progress indicators, banners, and traces stay off `stdout`.
- **`stderr`:** Receives all parse/compile diagnostics, runtime errors, warnings, plugin load notices, and trace lines when `--trace` targets `stderr`.

Table 3 defines the process exit codes so callers (shell scripts, coding agents, and Django workers) can branch without parsing prose.

| Exit Code | Meaning | Caller Action |
|---:|---|---|
| `0` | Success (prompt completed or `--check` passed cleanly) | Consume markdown from `stdout` or `-o` path |
| `1` | Runtime execution failure (Lua error, tool error, model failure, limit exceeded) | Inspect `stderr` diagnostic and `--trace` file |
| `2` | CLI usage error, missing file, malformed input JSON, or `--check` compile/syntax failure | Fix command arguments, input JSON, or prompt syntax using diagnostic fix hints |
| `3` | Provider configuration, transport, or authentication failure | Check the model selection, endpoint URL and key |
| `4` | Run canceled by `--timeout`, `SIGINT`, or `SIGTERM` | Retry with larger timeout or inspect partial trace |
| `5` | Plugin load or manifest incompatibility failure | Verify plugin path, ABI commit alignment, or allowlist |

*Table 3: Standardized exit codes for `runvil-agent`.*

## 4. Inputs, Prompt Includes, and Plugin Loading

### 4.1 Structured JSON Inputs and Inline Text Shorthand

Runvil prompts consume structured JSON arguments through `RunSetup::args(...)`. Requiring operators to escape JSON objects by hand on a shell line creates constant friction, so `runvil-agent` provides two clean input paths:

1. **Inline text (`--input "<TEXT>"`):** Designed for quick invocations like `--input "Alphabet Inc."`. If `<TEXT>` is already a valid JSON object (`{...}`), pass it directly. Otherwise, serialize it cleanly into the prompt's expected argument object: when the parsed prompt declares a single input parameter in its front matter, map the string to that parameter; otherwise, wrap it as `{"text": "<TEXT>"}` (matching `runvil`'s `run-prompt` convention, which reads `args.text`) (Confidence: high - keeps quick CLI usage ergonomic while preserving full JSON compatibility with Runvil prompts).
2. **File or `stdin` JSON (`--input-file <PATH>` or `--input-file -`):** Reads UTF-8 JSON for multi-field payloads, nested objects, long documents, and binary/image payloads (such as base64-encoded images). `runvil-agent` validates JSON syntax and root structure before inference, failing fast with exit code `2` and line/column details on malformed JSON.

When neither `--input` nor `--input-file` is passed, `runvil-agent` supplies `{}` so prompts with zero required arguments run cleanly. Passing both `--input` and `--input-file` returns exit code `2` immediately.

### 4.2 Prompt Include Directories (`--include-dir`)

Runvil prompts can compose sub-prompts listed under their `prompts:` front-matter key. To support multi-file prompt libraries (such as a shared `/srv/prompts/` tree in Django or a local `prompts/` folder during development), `runvil-agent` builds `runvil::harness::PromptSet` with deterministic lookup order:

1. The exact entry `<PROMPT_FILE>` and its parent directory.
2. Each `--include-dir <DIR>` in command-line order (repeatable).
3. Any directories listed in `RUNVIL_INCLUDE_DIRS` (platform path-list separated) as a fallback.

If two include directories define the same prompt name, earlier CLI entries win and `runvil-agent` logs a clear warning to `stderr`. During both normal runs and `--check`, `Host::parse` resolves the transitive closure of included prompts so missing or cyclic includes fail before any model token is spent.

### 4.3 Plugin Loading (`--plugins-dir` and `--plugin`)

`runvil-agent` loads C-ABI plugins through `HostBuilder` in deterministic order and inspects every `PluginReport` before starting execution:

- **Directory loading (`--plugins-dir <DIR>`):** Convenient for local development; scans `<DIR>` for platform shared libraries (`.dll`, `.so`, `.dylib`) and registers every valid Runvil plugin.
- **Explicit plugin allowlist (`--plugin <PATH>`):** Recommended for Django production workers so each endpoint exposes only the exact Packs its prompt requires (for example `runvil-plugin-std` and `runvil-plugin-web`, excluding shell plugins like `runvil-plugin-bashkit`) (Confidence: high - explicit allowlisting limits blast radius on web-triggered prompts).
- **Search resource:** `harness_client::provide_web_search` supplies the version 1 `runvil/web-search` resource for direct Brave search. Replay resolves it only when a live search needs it.
- **Fail-fast reporting:** Any plugin that fails to load (ABI mismatch, missing dependency, invalid export) stops execution immediately with exit code `5` and prints the exact path and `PluginReport` failure reason to `stderr`.

## 5. Syntax Check Mode (`--check`) and Agent-Drivable Diagnostics

A major use case for `runvil-agent` is letting a coding agent (such as Cursor or Claude Code) write or translate a Runvil prompt and iteratively test it from the terminal until it works. Making that feedback loop fast and self-correcting requires two tightly coupled features.

### 5.1 Fast Offline Compile and Syntax Check (`--check`)

Running `runvil-agent <PROMPT_FILE> --check` executes the complete static validation pipeline without making network calls or consuming LLM tokens:

1. Verifies that `<PROMPT_FILE>` exists and is valid UTF-8.
2. Loads any specified `--plugins-dir` / `--plugin` binaries so available Packs and tools are known.
3. Calls `Host::parse` across `<PROMPT_FILE>` and every prompt reachable via `prompts:`, checking YAML front matter, Runvil section structure, Lua syntax and compilation, and include resolution.
4. Validates `--input` or `--input-file` JSON syntax and schema compatibility when provided alongside `--check`.
5. Returns exit code `0` with a concise confirmation line on `stderr` (for example: `ok: diligence.md (3 included prompts, 2 plugins loaded)`), or exits with code `2` (or `5` for plugin errors) and prints structured fix guidance.

### 5.2 Actionable Error Diagnostics for Humans and Coding Agents

Standard compiler errors often tell a caller *what* failed without explaining *how* Runvil expects the construct to be written. Because coding agents will run `runvil-agent` repeatedly in an automated loop while authoring Runvil prompts, every error emitted by `runvil-agent` must follow a five-part diagnostic contract:

1. **Error code:** Stable machine-readable identifier (mapped directly from `runvil_types::ErrorCode` or CLI/plugin codes such as `cli.invalid_json`, `plugin.load_failed`).
2. **Source location:** Exact file path, line number, and column from `runvil_types::SourceSpan`, plus the offending source line with a caret underline whenever a file location exists.
3. **What went wrong:** Plain-English explanation of the failure from `runvil_types::Error` and `ErrorFact`.
4. **How to fix it (`fix:`):** Concrete, copy-ready remediation instructions naming the exact Runvil syntax, front-matter key, include flag, or Lua API shape required.
5. **Context / command hint (when relevant):** For missing includes or plugins, suggest the exact `--include-dir` or `--plugin` flag needed.

Example text diagnostic on `stderr`:

```text
error[prompt.missing_include]: included prompt "research-worker.md" not found
  --> prompts/diligence.md:7:3
   |
 7 |   - research-worker.md
   |     ^^^^^^^^^^^^^^^^^^ referenced in front-matter `prompts:` list
   |
   = searched: prompts/, ./shared-prompts/
   = fix: Create "research-worker.md" in one of the searched directories, fix the filename in `prompts:`, or pass `--include-dir <DIR>` pointing to its folder.
```

Example Lua compile diagnostic on `stderr`:

```text
error[lua.compile]: unexpected symbol near 'then'
  --> prompts/diligence.md:42:18
   |
42 | if company == "" then return end
   |                  ^^^^ Lua parse error in section "Validate Input"
   |
   = fix: Check the Lua expression before line 42 for an unclosed string, missing `end`, or invalid operator, then re-run `runvil-agent prompts/diligence.md --check`.
```

When `--error-format json` is passed, `runvil-agent` emits the exact same fields as a single JSON object (`code`, `file`, `line`, `column`, `message`, `facts`, `fix`) on `stderr` so automated harnesses and CI pipelines can parse diagnostics directly. Wherever `runvil-engine` itself lacks a specific fix hint for an `ErrorCode`, `runvil-agent` maps `ErrorCode` + `ErrorFact` to curated fix guidance and feeds those diagnostic improvements back into `runvil-engine` over time (Confidence: high - explicit remediation hints cut agent edit-compile iterations dramatically).

## 6. Debug Trace (`--trace`) and Secret Redaction

Debugging Lua orchestration, sub-agent tool loops, and provider interactions requires seeing the exact sequence of Engine steps without digging through ad-hoc print statements.

### 6.1 Streaming JSONL Trace Format

When `--trace [PATH]` is enabled, `runvil-agent` attaches a streaming `RunRecorder` implementation that flushes one JSON object per line (`JSONL`) immediately as each Engine event occurs. Flushing per line ensures that even if a run crashes or hits `--timeout`, every completed step up to the interruption remains intact on disk.

Each trace record includes:

- `seq`: Monotonic sequence number within the run.
- `ts`: RFC 3339 UTC timestamp from `TokioTimer`.
- `run_id`: Unique run identifier from the Harness.
- `kind`: Event category (`run_start`, `plugin_loaded`, `prompt_parsed`, `lua_step`, `model_request`, `model_response`, `tool_call`, `tool_result`, `stop_note`, `run_end`, `error`).
- `payload`: Structured event data (model name, token counts, latencies, tool names/arguments/outputs, and Engine effects/answers).

### 6.2 Secret Redaction by Default

Secrets must never leak into trace files, error messages, or terminal logs:

- **Automatic secret scrubbing:** A shared redactor masks configured provider and Brave keys, authorization headers and common credential patterns in traces and diagnostics. Observers also see keys resolved at live continuation.
- **Trace headers:** `model_origin` records only the scheme, host and port. The journal distinguishes private API roots with a deployment fingerprint.
- **Trusted Plugins:** Plugins receiving the search resource can read the Brave key. Load trusted Plugins only.

## 7. Production Deployment (Django) and Security Model

Django web workers invoke `runvil-agent` as an isolated child process per job (typically inside a background task worker such as Celery or an async worker pool). Table 4 summarizes the production operating contract.

| Operational Concern | Recommended Production Setting | Rationale |
|---|---|---|
| Input delivery | `--input-file -` over `stdin` pipe | Eliminates temp-file management and file permission races on web servers |
| Output capture | Capture `stdout` directly (or write to job-scoped `-o` path) | `stdout` holds pure markdown with zero log noise |
| Plugin surface | Explicit `--plugin <PATH>` allowlist only | Prevents web-triggered prompts from loading unintended local-shell plugins |
| Filesystem access | Default memory filesystem (omit `--workdir`) or job-scoped temp directory | Prevents prompts from reading Django app code or `.env` files |
| Execution budget | Mandatory `--timeout <SECONDS>` + `RunLimits` caps | Guarantees runaway Lua loops or stalled streams cannot wedge web workers |
| Observability | `--trace <JOB_TRACE_PATH>` with default redaction | Gives post-mortem visibility into failed production runs without leaking keys |

*Table 4: Recommended production contract for Django subprocess invocations.*

On receiving `SIGINT` or `SIGTERM` (for example, when Django cancels a timed-out job), `runvil-agent` signals `RunControl` to cancel the active Harness run, flushes the final `run_end` (`canceled`) trace event, and exits cleanly with code `4` within a short grace window (default 2 seconds before hard exit).

## 8. Companion Deliverable, Phased Milestones, and Verification

### 8.1 Companion Deliverable: The Compact Runvil Rulebook

Alongside `runvil-agent`, the team needs a **Runvil Rulebook** (`runvil-rulebook.md`) designed to load directly into a coding agent's context window so the agent can author valid Runvil prompts (including translating prose-orchestrated tools like `diligence` into Lua-orchestrated Runvil prompts).

To avoid the failure mode of `runvil.org`'s oversized 4 MB documentation, the Runvil Rulebook must follow strict size and density targets:

- **Complete syntax inventory, zero bloat:** Cover every Runvil front-matter field, section rule, Lua API global (`args`, `sys`, model/tool/prompt calls), and common error pattern in a compact reference (target under ~15 to 25 KB so it loads cheaply alongside source code).
- **Tested directly against `runvil-agent --check`:** Every example snippet in the rulebook is verified by running `runvil-agent --check` in CI, guaranteeing the rulebook never drifts from `runvil-engine`.

### 8.2 Phased Implementation Milestones

1. **Milestone 1 - Core CLI Skeleton & `--check` Mode:** Create the `runvil-agent` repository (matching `rust-rulebook.md` conventions), wire `Host::builder(PromptSet)`, `--include-dir`, `--input` / `--input-file`, `-o` / `stdout`, `--offline`, `--check`, and exit codes `0`-`5` with unit and CLI integration tests.
2. **Milestone 2 - Direct execution, Plugins, and redacted `--trace`:** Integrate `InferenceBroker`, `TokioTimer`, `provide_web_search`, `--plugins-dir` and `--plugin` loading with `PluginReport` checks, streaming JSONL `RunRecorder` with secret redaction, `--timeout`, and graceful `SIGINT`/`SIGTERM` cancellation.
3. **Milestone 3 - Agent-Drivable Diagnostics & `diligence` End-to-End Validation:** Add curated `fix:` guidance across all `runvil_types::ErrorCode` and CLI failure paths, implement `--error-format json`, pair with the compact Runvil Rulebook, and validate end-to-end by having a coding agent translate and run a real multi-step prompt (`diligence`) through `runvil-agent` into markdown output.
4. **Milestone 4 - Django Production Hardening:** Verify `stdin` JSON piping, explicit `--plugin` allowlists, memory-filesystem isolation, timeout/signal cleanup, and trace collection under concurrent Django worker runs for `Agora`, `Paperweight`, and `The Herald`.

### 8.3 Acceptance Criteria

`runvil-agent` is ready for team and Django adoption when all five checks pass:

1. Running `runvil-agent <prompt> --check` on a broken prompt exits with code `2`, prints file/line/column plus a concrete `fix:` hint, and completes in under 200 ms with zero network activity.
2. Running `runvil-agent prompts/diligence.md --input "Alphabet Inc."` produces clean markdown on `stdout` (zero log contamination) and a complete, valid JSONL trace when `--trace` is supplied.
3. Inspecting any `--trace` file or `stderr` output after running with a dummy secret key confirms zero occurrences of the raw key string.
4. Multi-file prompts using `prompts:` resolve cleanly across multiple `--include-dir` paths and fail fast during `--check` when a referenced prompt is missing.
5. All Cargo formatting, `clippy`, unit, and end-to-end CLI tests pass cleanly in CI.

*2026-12-18 08:22 - gemini-4-neon*

