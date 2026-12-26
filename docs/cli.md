# `runvil` Command-Line Reference

Use `runvil --version` or `runvil -V` to check the Agent version and UTC build time. MCP clients can read both in `serverInfo.version` and the `runvil_doc` tool description.

## Choosing a prompt

Run a standalone file by path. Use `runvil -` for one complete UTF-8 document on stdin. Supply input separately from stdin in that case. MCP clients pass `prompt` or `source` to check and run. Inline source has no implicit filesystem lookup.

Use `runvil --workspace DIR main.md` for a directory of Markdown prompts and an optional `runvil.toml`. The separate `--workdir DIR` mounts project files for this run. Run `runvil doc workspaces` for a two-file example, file permissions, model defaults and the complete MCP workflow. A child always inherits the same role bindings. The largest required context for each role applies throughout the linked graph.

## Subcommands

```text
runvil [run] <PROMPT_FILE|-> [OPTIONS]
runvil [run] --workspace DIR <PROMPT_NAME> [OPTIONS]
runvil <replay|step|continue> <RUN_ID> [PROMPT_FILE] [OPTIONS]
runvil runs [--journal <PATH>] [--json]
runvil inspect <RUN_ID> [INSPECT_OPTIONS]
runvil <login|auth|models|serve|mcp|service> --help
runvil --help-model
runvil doc [TOPIC...] [PLUGIN_OPTIONS]
```

`runvil doc` lists installed topics. `--help-model` adds a worked example. Request `all`, `cli`, `engine`, a Pack (`std` or `runvil/std`) or one tool (`std/read`). Combine topics: `runvil doc engine/language engine/models`.

## Inspect a recording or run it again

`runs` and `inspect` need only the read-only journal. Repeat custom paths:

```sh
runvil runs --journal runs.db
runvil inspect 1 --journal runs.db --manifest --json
runvil inspect 1 --journal runs.db --source report.md
runvil inspect 1 --journal runs.db --rounds --tail 3
runvil inspect 1 --journal runs.db --details --from-seq 10 --limit 5
```

`replay`, `continue` and `step` **fork a child run** in a writable journal. Lua restarts, rebuilds stores and checks requests and events against the recorded prefix. Mismatches stop replay. The child reuses recorded answers through the cutoff, then runs live.

- Omit the prompt to reuse archived sources and input. Replay requires a complete setup and prefix, even for inspectable older journals.
- Pass `--prompt report.md` or a positional file to replace the entire graph, including in-place edits.
- If `fast` used A yesterday and uses B today, replay returns A’s saved replies. The first new `fast` request goes to B. New requests can send earlier messages and tool results to the current provider. To repeat **all** work, including writes, use `--until-record 0`.
- Replay checks the requested role, settings, messages and tools. It reproduces earlier selection failures and compaction decisions. A prompt that explicitly reads `models.available()` sees the current local catalog, empty when unavailable. A prompt that branches on model details can therefore diverge.

Resupply trusted Plugins for setup and preludes. Replay skips discovery, inference, renders and tool calls, restoring successful memory filesystem writes. After skipping an external Plugin call or render, Agent blocks live calls and renders across that Plugin's Packs because private state may differ. Bundled Plugins support continuation.

An unanswered request at the cutoff can run live. New calls use current model and role settings, credentials and search service. A provider can reject incompatible conversation data, such as a signed turn from another service. `--offline` permits recorded answers, tools and writes. Repeat `--workdir` for live access to disk as it is now.

## Debug a prompt in stages

Suppose Prepare reads input, Format saves a draft and Publish writes it. Use a scratch directory, your IDs and the pause's `run.paused_at_seq` (here 16).

```sh
runvil report.md --input hi --check --error-format json
runvil report.md --input hi --offline --workdir . --stop-after Prepare
runvil step 1 --offline --workdir .
runvil inspect 2 --json
runvil inspect 2 --at 16 --store --events --effects
runvil continue 2 --offline --workdir .
```

Follow each child ID. The default cutoff is the parent's clean pause or end. `step` stops after the next live section; `step 2 --effect` targets the next live answer except renders and drops.

`--at 16` shows records 0 through 15, excluding later cleanup. Inspection can look inside calls. Breakpoints wait for safety across all tasks, even with `--task`. Unsafe cutoffs suggest alternatives. Check which writes would repeat.

After editing Format, replace `continue 2` with:

```sh
runvil replay 2 --prompt report.md --until-before Format --offline --workdir .
```

For failures, use `facts.run_id` and `facts.journal` from JSON diagnostics. `run.result` precedes any `--output` write failure.

## Prompt, Input, Output, and Execution Flags (`run`, `replay`, `step`, `continue`)

| Flag | Meaning |
|---|---|
| `<PROMPT_FILE>`, `--prompt <PATH>` | Entry `.md` file. |
| `--input <TEXT>` | JSON object or text for the sole string parameter or `text`. |
| `--input-file <PATH>` | Instead supply a UTF-8 JSON object from file or `-` (stdin). |
| `-o, --output <PATH>` | Atomic file output instead of stdout. |
| `--include-dir`, `--prompts-dir` | Repeatable paths between prompt directory and `RUNVIL_INCLUDE_DIRS`. |
| `--workdir <DIR>` | Mount as `/` instead of isolated memory. Lua `store` stays separate. |
| `--check` | `run` only. Offline validation of prompts, Plugins and supplied input before execution or journaling. Every linked prompt including the entry needs `runvil: 0`. |
| `--offline` | Disable live inference, Brave search and outbound MCP calls. Fresh runs get an empty catalog. |
| `--model <NAME>` | Override `RUNVIL_MODEL` and stored `default` with `endpoint/model`. |
| `--role <ROLE=MODEL>` | Repeatable, e.g. `--role strong=anthropic/claude-opus-4-6`. |
| `--no-keyring` | Use flags and environment only. |
| `--timeout <SECONDS>` | Request cancellation. Cleanup can take longer. |
| `--error-format <text\|json>` | Stderr diagnostics (default `text`). |

## Model Routing, Role Bindings, and `runvil models`

Run `runvil models --provider gemini` for live IDs. Bind `--model gemini/gemini-2.5-flash` directly. Roles can mix providers and share pacing per host and key. In `openrouter/google/model`, `openrouter` selects the endpoint and `google/model` names the model.

For a fresh live run, supply `--model`, set `RUNVIL_MODEL`, or bind at least one role on the command line or in the credential store. An explicit `--role default=...` takes precedence over `--model`. A key alone leaves the model unspecified and returns `provider.config` (exit 3). Use `--offline` for model-free prompts.

For an OpenAI-compatible server, register the API root with `runvil auth add-endpoint local --url http://127.0.0.1:8080/v1 --dialect openai` and select `--model local/my-model`. Native Anthropic and Gemini endpoints use their own dialects.

Use `runvil models --provider openai` to list both OpenAI selectors. Choose `--model openai/gpt-5.4-mini` for Chat Completions or `--model openai-responses/gpt-5.4-mini` for Responses. Both use the same credential and API root override. A listing identifies available models. Check that the selected model and server support the requested protocol.

For a custom Responses service, register its API root with `--dialect openai-responses`. Choose a separate endpoint ID and supply that service's own credential. Runvil sends the selected conversation each round with provider storage disabled. Private Responses history stays bound to the original endpoint ID and API root.

Loopback requests can omit keys. Set `UNSLOTH_BASE_URL` to the API root (e.g. `http://127.0.0.1:9999/v1`) for another port or keyless discovery.

Built-in direct provider prefixes (from `providers.toml` in `runvil-keys`):

| Prefix | Env Var |
|---|---|
| `anthropic/<model>` | `ANTHROPIC_API_KEY` |
| `openai/<model>` | `OPENAI_API_KEY` |
| `openai-responses/<model>` | `OPENAI_API_KEY` |
| `gemini/<model>` (alias `google/<model>`) | `GEMINI_API_KEY` |
| `openrouter/<model>` | `OPENROUTER_API_KEY` |
| `xai/<model>` | `XAI_API_KEY` |
| `deepseek/<model>` | `DEEPSEEK_API_KEY` |
| `groq/<model>` | `GROQ_API_KEY` |
| `mistral/<model>` | `MISTRAL_API_KEY` |
| `cohere/<model>` | `COHERE_API_KEY` |
| `qwen/<model>` | `DASHSCOPE_API_KEY` |
| `moonshot/<model>` | `MOONSHOT_API_KEY` |
| `minimax/<model>` | `MINIMAX_API_KEY` |
| `nvidia/<model>` | `NVIDIA_API_KEY` |
| `stepfun/<model>` | `STEPFUN_API_KEY` |
| `unsloth/<model>` (aliases `unsloth-studio/`, `unsloth-desktop/`) | `UNSLOTH_STUDIO_AUTH_TOKEN` (`http://127.0.0.1:8888/v1` default) |
| `runpod/<endpoint_id>/<model>` (or `runpod/<model>` with saved Base URL) | `RUNPOD_API_KEY` |
| `<custom-id>/<model>` | `RUNVIL_CUSTOM_<ID>_API_KEY` |

`runvil models [--provider <ID>] [--json]` queries configured providers. `runvil models role [--json]` lists stored bindings. Use `runvil models role fast gemini/gemini-2.5-flash` to save one. Replace the ID with `--clear` to inherit `default`, as unbound `strong`, `fast`, `small` and `creative` do.

### Reasoning and token limits

Check `runvil doc engine/models` for your binary. `models.use("strong", {max_tokens = 8192})` switches models and caps generation. Support for `effort` and `thinking_budget` depends on the selected deployment's profile.

```lua
local review = models.get("strong", {effort = "highest", max_tokens = 8192})
return models.infer(review, prose)
```

`get` leaves the current model unchanged; `use` switches it. Choose an exact `effort_levels` entry or `lowest`/`highest`. `review.effort` reports the resolved level, for example `high` for `highest` on Carbon. `default_effort` describes the active level when enabled, even if the model defaults to off.

For numeric routes, replace `effort` with a positive `thinking_budget` within `budget_range.min` and `.max` (inclusive). This requests reasoning tokens, not a fixed spend. Combine controls only where both work independently. `thinking = false` requires actual off. Role requirements still apply. Unknown capabilities can allow plain calls but block explicit controls.

`max_tokens` caps each generation, including reasoning where counted. Check `max_output` separately from `context`. With `context_kind = "shared"`, input plus reserved output must fit the window; `independent` limits apply separately. A local server can load a smaller window than the model supports. Discovery alone proves neither limits nor controls.

## Credentials & OS Keyring (`login`, `auth`)

Keys, roles and endpoints use the OS keyring or encrypted fallback `~/.runvil/credentials.vault.toml`.

Edit settings in one Agent process at a time. Prompts can run concurrently using their startup settings. In the console, click Save, then Done. Done waits for pending saves before returning to the terminal or retrying setup. If a save fails, correct it and retry. The next CLI launch reads the saved settings. Restart a running daemon to pick them up.

When changing a server and key together, supply both in one save. Agent validates both before writing. For model and search servers it removes the previous stored key before publishing a changed address. If storage fails, check the saved address and key status before retrying. If the address was saved but the replacement key failed, retry just the key. The console verifies a new key after saving it, so a failed verification can mean the saved key needs correction.

| Command | Meaning |
|---|---|
| `login [PROVIDER] [--no-open]` | Local credentials console or OpenRouter OAuth. |
| `auth [ui] [--focus PROVIDER] [--no-open]` | Local browser console. |
| `auth status [--json]` | Backend, source and masked hints. |
| `auth set PROVIDER [--url URL] [--stdin] [--verify]` | Masked input or stdin. Verification tests the supplied or effective URL before saving changes. |
| `auth add-endpoint ID --url URL [--name TITLE] [--dialect openai\|openai-responses\|anthropic\|gemini] [--stdin]` | Configure `--model ID/MODEL`. |
| `auth remove PROVIDER` | Remove key and any custom endpoint. |
| `auth test [PROVIDER] [--json]` | Probe model, search or Hub credentials. |
| `auth login openrouter [--no-open]` | Save an OAuth PKCE key. Ctrl+C exits `4`. |

### Hugging Face Hub

Use `runvil auth --focus hf` to open Hugging Face Hub under **Search & Downloads**. Public assets can be downloaded anonymously. Save an optional read token with `runvil auth set hf` or use `HF_TOKEN`. The Hub supplies assets and does not appear in model discovery.

To use a mirror, pass its HTTPS root with `--url` or set `HF_ENDPOINT`. Without `--url`, `auth set hf` saves the current Hub root, including any `HF_ENDPOINT` override, alongside the token. To configure a mirror and token entirely through the environment, set both variables. Changing only the URL leaves a saved token inactive at the new destination. You can still remove it or re-enter it for that Hub. `runvil auth test hf` checks `/api/whoami-v2` at the configured Hub.

## Run-local retrieval

Declare `uses: [rag]`. Use `runvil doc rag` for examples and `runvil doc rag/query` for filters and result fields. Index names are shared across sections and concurrent tasks in a single run. Replaying a query returns its saved answer. On resume, the linked Pack observes completed mutations and the first live search waits for reconstruction. Clearing an index leaves document text and search results in the journal.

The default hybrid mode uses CPU inference. Agent looks for ONNX Runtime in `runvil-runtime/` beside its executable and stores verified BGE-small-en-v1.5 data under `~/.runvil/embeddings`. Set `RUNVIL_EMBEDDINGS_DIR` to an absolute cache path and `RUNVIL_ONNX_RUNTIME` to an absolute trusted library path to override these locations. Windows x64, Linux x64 and Apple silicon archives include the library. Other targets require a compatible library or lexical mode.

Starting a daemon or a fresh online run starts background verification and, if needed, a resumable download of the model and tokenizer (about 35 MB). Semantic and hybrid searches wait for size and SHA-256 verification. Lexical search can proceed immediately. `--offline` requires a preinstalled cache for live semantic work. Check, help and recorded playback never initiate a download. See [runtime setup](https://github.com/cppalliance/runvil-plugin-rag/blob/master/NATIVE.md) for preinstallation. Use `rag.create("sources", {method="lexical"})` to work without either asset.

## Plugins, Web Search, Journal, and Inspection

Install only trusted native Plugins. Every loaded Plugin can read the complete startup credentials. A directory of prompts never supplies libraries. Configure trusted locations at launch. MCP calls cannot add Plugin paths or change the daemon keyring policy.

The outbound `mcp` Plugin reads enabled servers from the keystore configured through the `runvil auth` **MCP Servers** tab (and **MCP Registry** search tab). Setting `RUNVIL_MCP_CONFIG` selects that JSON file alone instead of keystore entries, even with `--no-keyring`. Automatic `~/.runvil/mcp.json` loading is removed; point `RUNVIL_MCP_CONFIG` at an existing file to keep using it, or add servers in `runvil auth`. A running daemon snapshots MCP settings at startup, so restart it after editing or toggling servers. If a workspace `runvil.toml` explicitly lists a disabled server in `[mcp].servers`, opening that workspace fails until the server is re-enabled or removed from `runvil.toml`. This is separate from clients connecting to Agent. For example, an explicit `RUNVIL_MCP_CONFIG` file configures a local server and an HTTP server as follows.

```json
{"mcpServers":{"notes":{"command":"notes-server","args":["--stdio"]},"issues":{"url":"https://example.org/mcp","headers":{"Authorization":"Bearer ${env:ISSUES_TOKEN}"}}}}
```

Use a direct executable, optional literal arguments, an optional fixed `cwd` and explicit `env` entries. Do not use shell command lines. The process receives only the configured environment. Connections and server state are shared by workspaces in this application. Use `runvil doc mcp` for the prelude.

| Flag / Subcommand | Meaning |
|---|---|
| `--brave-key KEY`, `--search-rps RPS` | Direct search key and positive finite requests per second. |
| `--plugins-dir DIR`, `--plugin PATH` | Repeatable search directory or allowlist file replacing defaults and built-ins. |
| `--no-user-plugins`, `--no-system-plugins`, `--no-default-plugins` | Disable user, system or all defaults. |
| `--journal PATH` | Record in SQLite. Overrides `RUNVIL_JOURNAL`. Breakpoints, dumps and replay default to `.runvil/journal.db`; ordinary runs default to unrecorded. |
| `--stop-before SECTION`, `--stop-after SECTION`, `--step-section`, `--step-effect` | One live breakpoint, optionally restricted by `--task ID`. |
| `--until-before SECTION`, `--until-after SECTION`, `--until-record N` | Replay to a section (`--until-task ID`, `--occurrence N` starting at 1) or reuse the first N records. |
| `--dump-store DIR` | Export unredacted `store/<chain>/` and `vfs/` files. Also on `inspect`. |
| `--trace [PATH]` | Redacted JSONL to file or stderr (omitted or `-`). `model_origin` shows only the scheme, host and port of the first model route. |

### Inspection options

- `--manifest` shows saved setup, workspace permissions and prepared Plugins. `--sources` previews prompts; `--source NAME` selects from `source_index`.
- `--rounds --json` pairs each request with `attribution` when an answer is in view. It shows the configured provider, requested model, status and the model name reported by the service when available. These labels help explain a result. The provider may change the implementation behind a name. A copied request can have a different provider on its answer if the cutoff came between them.
- `--rounds --json` shows tools and `request.binding`. `--details --json` pairs payloads with typed details. Model answers contain the ordered output the prompt received, including tool calls and the data needed to continue the conversation. Live previews and network debugging copies stay outside the journal. In recordings with reasoning controls, `payload.Chat` stores requested `effort` and `thinking_budget` alongside resolved `effective` settings. Compare `detail.Chat.binding.requested_options` with resolved `options` and the role constraint `required_thinking`. Older journals may omit these fields.
- For either view use `--from-seq N` (inclusive) and `--limit N` or `--tail N` (default 50, maximum 200). `--max-bytes N` bounds previews per field or payload (default 32768).
- `--usage`, `--top N`, `--diff RUN_ID`: section totals, costly calls and same-journal comparisons. `--events`, `--effects`: events and compact requests/answers. Filter with `--task ID` or `--at N` (exclusive).
- `--store`, `--vfs`: known UTF-8 files at finish or pause. `--at` rebuilds confirmed changes. Appending to unknown content can populate `manifest.vfs_unavailable`.

Protect journals, side files and exports. Sources, messages, tools and debug data can expose secrets beyond display redaction.

### Close and copy a journal

Let cancellation finish. After interruption keep the database, `-wal` and `-shm` together. Inspect before recording again: a fresh run marks a stale unfinished latest row failed.

`journal checkpoint pending` or `facts.checkpoint_pending` means committed data may still be in the WAL. End old reads, then retry `Journal::checkpoint` or `PRAGMA main.wal_checkpoint(TRUNCATE)` on the original. Copy the main file alone only after success (`0, 0, 0`) with writers idle. For live journals use SQLite's backup API. Verify with `runs` and `inspect`.

## MCP Server, `stdio` Bridge, and OS Service (`serve`, `mcp`, `service`)

`runvil serve` runs a foreground loopback daemon (`/mcp`, `/health`, `~/.runvil/run/daemon.json`). `runvil mcp` bridges stdio and discovers or starts it (`--url`, `--no-autostart`). Both take `--idle-timeout SECONDS`, `--port PORT`, `--search-rps RPS` and `--no-keyring`.

`runvil service install` accepts `--port`, `--search-rps` and `--no-keyring`, registers and starts a login service and prints client config. Use `service status`, `start`, `stop` or `uninstall`. Service commands accept `--json`.

CLI and MCP direct Web searches share pacing per Brave key including retries. The current search rate applies to new searches during replay too. Flags override `RUNVIL_SEARCH_RPS`, which defaults to 1 request per second. Changing root or rate preserves pending waits. Keys resolve from flags, `BRAVE_API_KEY`, then saved credentials. Trusted Plugins receiving the resource can read it. The daemon snapshots the rate, credentials and role defaults at startup. Restart it to pick up changes.

Choose one `.cursor/mcp.json` configuration:

- **Always-on OS service (HTTP URL, 1 process total):**
  ```json
  { "mcpServers": { "runvil": { "url": "http://127.0.0.1:8190/mcp" } } }
  ```
- **On-demand auto-start (`stdio` bridge):**
  ```json
  { "mcpServers": { "runvil": { "command": "runvil", "args": ["mcp"] } } }
  ```

### Author and debug with MCP

For a collection, read `runvil://docs/workspaces`. Create files with your editor, then call `runvil_open` with `directory`. Query the returned `workspace` with `runvil_get_workspace` for prompt names and properties. Pass that ID with `prompt` for check, run and replay. A closed, expired or foreign ID fails. Open again after edits. Use `runvil_close` to release a handle. Admitted jobs retain the old collection.

1. Call `runvil_doc` for the index, then pass `{"topics":["engine/models"]}` or read `runvil://docs/engine/models`. Try `runvil://docs/model-card`, `runvil_models` and `runvil_check`.
2. For `runvil_run`, pass `model` as `endpoint/model`, supply `roles`, use the daemon's configured bindings or set `offline: true`. Set `journal` to record. Required journals default to `RUNVIL_JOURNAL`, then workdir, prompt parent or daemon run directory. `:memory:` lasts one execution. Separate concurrent writers.
3. `wait_seconds: 0` returns immediately (default 25, max 120). Jobs survive disconnects. Poll `runvil_inspect` by `job_id`, even after `runvil_cancel`. Check `warnings` before shutdown.
4. Inspect by `journal` and `run_id`. Set `at` to `pause_seq` and choose `view`: `summary`, `usage`, `events`, `effects`, `manifest`, `sources`, `rounds` or `details`. Select with `source`, `tail`, `read_store` or `read_vfs`.
5. `runvil_replay` takes edits via `prompt` and cutoffs `until_before`, `until_after` or `until_seq` (0 repeats everything). `runvil_step` and `runvil_continue` fork at pause or end. Repeat `workdir` for disk access.

Resources include `runvil://docs/index`, `runvil://docs/{topic}` and `runvil://models/roles`. The server also supports MCP `tasks/get`, `tasks/result`, `tasks/cancel` and `tasks/list`.

## Environment Variables & Exit Codes

- `RUNVIL_MODEL`, `BRAVE_API_KEY`, `RUNVIL_SEARCH_RPS`, `BRAVE_SEARCH_BASE_URL`, `<PROVIDER>_BASE_URL`, `RUNVIL_CREDENTIALS_DIR`, `RUNVIL_JOURNAL`, `RUNVIL_INCLUDE_DIRS`, `RUNVIL_SERVE_PORT`, `RUNVIL_RUN_DIR`.
- Exit codes: `0` success/paused, `1` runtime error, `2` CLI usage/parse/`--check` failure, `3` provider auth/config/transport failure, `4` timeout or signal cancel, `5` plugin load failure.
