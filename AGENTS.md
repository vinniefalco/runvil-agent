# Runvil Agent

Standalone CLI Host workspace for running, checking, recording, replaying, and debugging Runvil `.md` prompts on top of `runvil-core`.

- For reading, writing, and debugging Runvil `.md` prompts (frontmatter, sections, Lua 5.5 sandbox, `models`/`messages`/`tools`/`store`/`tasks`, built-in Packs, and errors), run `runvil doc engine` (or `runvil doc all`).
- For operating `runvil` (all subcommands, flags, breakpoints, prefix replay, store inspection, credentials, roles, exit codes, and debugging workflows), load `docs/cli.md` or run `runvil doc cli` (`runvil --help-model` prints the entry card from `docs/model-card.md`).
- Documentation sync rule: whenever CLI flags, subcommands, exit codes, or workflows change in `crates/runvil-agent`, update `docs/cli.md` and `docs/model-card.md` in the same change.

## Workspace Structure & Rules

The repository is a Cargo workspace (`members = ["crates/*"]`, `resolver = "3"`) enforced by `crates/build-checks`:

- `crates/agent-auth`: re-exports Core's `runvil-keys` store and provider catalog. Keep persistence, keyring and vault formats, and the `runvil:config` codec in Core. Agent owns live model discovery, credential verification, OpenRouter OAuth PKCE and the local Credentials Console. Depends on zero workspace crates and forbids `clap`.
- `crates/agent-host`: headless execution host (prompt/plugin discovery, input `args` validation, `Redactor`, JSONL `TraceRecorder`, `SharedRuntime` shared Core broker and journal lock guard, `RunCancel`/`RunProgress`, shared `Diagnostic` + fix hints, windowed journal JSON forensics, and direct provider and Brave routing). Exposes a pure single-item `pub use` facade in `src/lib.rs`, depends on zero workspace crates, and forbids `clap`.
- `crates/agent-service`: loopback daemon discovery (`daemon.json` with active-job-safe forward-only `build_id` upgrades), stale-reclaiming `daemon.lock`, raw `TcpStream` HTTP/1.1 `/health` + `/internal/shutdown` probes, zero-flash detached auto-start, and Windows/macOS/Linux OS user logon services. Exposes a pure `pub use` facade in `src/lib.rs`, depends on zero workspace crates, and forbids `clap`, `reqwest`, and `hyper`.
- `crates/agent-mcp`: localhost `127.0.0.1` `hyper` Streamable HTTP MCP daemon (`/mcp`, `/health`, `/internal/shutdown`), multi-hour detached `JobRegistry`, 12 sorted tools + `runvil://` resources + MCP `tasks/*`, and lightweight `stdio`-to-HTTP bridge (`runvil mcp`). Exposes a pure `pub use` facade in `src/lib.rs` and forbids `clap` and direct plugin dependencies.
- `crates/runvil-agent`: binary-only CLI shell (`src/main.rs` with private `auth_cmd`, `cli`, `diagnostics`, `inspect`, and `mcp_cmd` modules, zero `src/lib.rs` surface). Sole crate permitted to depend on `clap`; plugins stay quarantined inside `agent-host`.
- `crates/build-checks`: structural `#[test]` suite verifying the dependency matrix, pure re-export `src/lib.rs` facades (`agent-host`, `agent-service`, `agent-mcp`), `[lints] workspace = true` inheritance, `//! ## Invariants` headers, and type-size limits (**25** inherent methods and **12** named fields, apart from documented CLI flag tables in `ALLOWED`). Functions stay within **100** lines and **7** arguments (`clippy.toml`).

## Model selection and replay

Supply a direct `endpoint/model` or a role binding for live execution. Missing selections return `provider.config` (exit 3). Use `--offline` for model-free runs. Let Core initialize `RunSetup` from the broker. Replay uses recorded decisions and answers. Resolve new calls from current settings, including unanswered requests at a cutoff. Keep `Launch.model` and each answer’s provider and model labels for inspection only. Trace only `model_origin`, never API paths.

## Direct Brave Search

CLI and MCP jobs use the same version 1 `runvil/web-search` resource. Agent resolves credentials once per application startup. Restart the daemon to pick up key changes. All trusted Plugins receive the startup document. All trusted Plugins receiving the resource can read its key. Keep credentials and private API paths out of diagnostics, traces and journal metadata.

The loaded Web Plugin owns the Core search client. Clones share one limiter per Brave key across Hosts and prompts, including retries and cooldowns. Resolve the current rate before installing the Plugin. A running server uses that startup rate across jobs.

## Verification

For shared interface changes, run `cargo local-check-all` from the Agent root after editing and `cargo local-test-all` before handoff, in addition to the pinned checks below. See [CONTRIBUTING.md](CONTRIBUTING.md) for the sibling layout and local workflow.

Run before every commit:

- `cargo fmt --all --check`
- `CARGO_BUILD_WARNINGS=deny cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`
- `cargo test --locked --workspace --all-targets --all-features`
- `RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --all-features --document-private-items`
- `cargo deny check`
