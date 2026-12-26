<div align="center">

<img src="images/hero-ribbon.jpg" alt="Runvil - Deterministic Prompting Engine" width="100%">

# runvil

**The deterministic prompting engine for humans and coding agents.**

[![CI](https://github.com/cppalliance/runvil-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/cppalliance/runvil-agent/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/cppalliance/runvil-agent?include_prereleases&color=0969da)](https://github.com/cppalliance/runvil-agent/releases)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-1f2328)](#install)
[![GitHub Action](https://img.shields.io/badge/GitHub%20Action-v0-2088FF?logo=githubactions&logoColor=white)](action.yml)
[![Docs](https://img.shields.io/badge/docs-runvil.org-d97706)](https://runvil.org)
[![License](https://img.shields.io/badge/license-BSL--1.0-blue.svg)](https://www.boost.org/LICENSE_1_0.txt)

</div>

Stop hoping a wall of prose follows instructions on the fifth turn. Runvil pairs Markdown prose with sandboxed Lua 5.5 so your prompts run like real software: deterministic control flow, parallel fan-out, time-travel debugging, and hard token accounting in a single standalone binary.

- **Deterministic prompting engine:** Prose drives model reasoning while Lua controls branching, loops, parallel fan-out, tools, and state.
- **Time-travel debugging and rewind:** Record runs in SQLite (`--journal`), pause at breakpoints (`--stop-after`), inspect intermediate state (`inspect`), and prefix-replay (`replay`) downstream edits without re-running prior LLM or web search calls.
- **Token optimization:** Built-in per-section token accounting, top-call attribution, run diffs, and deterministic Lua filtering cut wasted rounds.
- **Automated prompt engineering:** Instant static checks (`--check`), structured JSON diagnostics, self-hosted docs, and a built-in MCP server let your coding agent write, test, debug, and optimize prompts in a tight loop.

## Use Your Existing AI Harness via MCP

You do not need to learn a new IDE or hand-write Runvil prompts from scratch. Connect the built-in Runvil MCP server to the harness you already use - **Cursor**, **Grok Build**, **Claude Code**, **Codex**, or any MCP client - and let your agent do the heavy lifting.

```sh
# Install once as a lightweight background service (or use `runvil mcp` on demand)
runvil service install
```

Add one block to `.cursor/mcp.json` (or your client's MCP config):

```json
{
  "mcpServers": {
    "runvil": { "url": "http://127.0.0.1:8190/mcp" }
  }
}
```

Now just open a chat and say:

> *"Help me write a Runvil prompt that researches a topic, deduplicates sources, and writes a brief."*

Because your harness sees the Runvil MCP tools (`runvil_doc`, `runvil_check`, `runvil_run`, `runvil_inspect`, `runvil_replay`, `runvil_step`, `runvil_models`), it can explore the live documentation on its own, draft the prompt, check syntax, run it against real models, inspect intermediate state and token spend, and iterate in a loop until your prompt is fast, reliable, and tuned for quality.

## Configure Keys and Local Models Once

Run `runvil login` to open the local credentials console in your browser. Paste a key, click **Test**, and you are done. Runvil stores everything securely in your native OS keyring (Windows Credential Manager, macOS Keychain, Linux Secret Service, or an encrypted fallback vault on headless machines) and remembers your setup across every project and MCP session.

<div align="center">
<img src="images/credentials-console.png" alt="Runvil Credentials Console showing Anthropic, OpenAI, Google Gemini, and local Unsloth Studio" width="88%">
</div>

- **Frontier cloud providers:** Anthropic, OpenAI (ChatGPT), Google Gemini, OpenRouter (1-click OAuth PKCE), xAI, DeepSeek, Groq, Mistral, Cohere, and more.
- **Local models and Unsloth:** First-class support for **Unsloth Studio** (`unsloth/<model>`), RunPod, and any custom OpenAI-, Anthropic-, or Gemini-compatible local endpoint.
- **Mix models by role:** Bind `default`, `strong`, `fast`, `small`, and `creative` roles once (for example, Claude Opus for `strong`, Gemini Flash for `fast`, and a local Unsloth model for `small`) and switch providers without touching prompt code.

## Self-Hosted Documentation Built Right In

No hunting through stale wikis or stuffing megabytes of docs into context. Every `runvil` binary ships a compact, scoped help system that both you and your AI harness can query by exact topic (`runvil doc` on the CLI, or `runvil_doc` over MCP):

<div align="center">
<img src="images/docs-preview.png" alt="Terminal preview of runvil doc showing built-in scopes and installed packs" width="88%">
</div>

```sh
runvil --help-model                    # Compact entry card + live scope index
runvil doc engine/language engine/tasks # Pull only the exact topics you need
runvil doc engine/models               # Model options in this binary
```

Over MCP, call `runvil_doc` with `{"topics":["engine/models"]}` or read `runvil://docs/engine/models`. The daemon serves its own embedded help, so check its version if it differs from your CLI.

## Hello World

Save as `hello.md`:

````markdown
---
name: hello
description: Greet a caller using Markdown prose and Lua
runvil: 0
---

## Greet

Reply with a sharp one-line welcome.

```lua
return models.infer(prose .. "\n\nCaller: " .. (args.text or "world"))
```
````

```sh
runvil hello.md --model anthropic/claude-sonnet-4-6 --input "Ada"
```

## Choose a model and reasoning level

`runvil models --provider anthropic` queries live model IDs. For a live run, select `--model endpoint/model`, set `RUNVIL_MODEL`, or bind a role such as `--role strong=anthropic/claude-opus-4-6`. For an OpenAI-compatible server, register its API root with `runvil auth add-endpoint` and use its ID as the endpoint. The Web Plugin uses a separate Brave key for `web/search`. Use `--offline` for model-free runs.

Use `models.use("strong", {max_tokens = 8192})` to switch models and cap generation. For deployments that support reasoning levels, try this replacement for the Lua block above:

```lua
local review = models.get("strong", { effort = "highest", max_tokens = 8192 })
return models.infer(review, prose .. "\n\nCaller: " .. (args.text or "world"))
```

`get` leaves the current model alone. The deployment profile resolves `highest` to an advertised level, available as `review.effort`. On a model with a native token budget, try `thinking_budget = 2048` instead, within its `budget_range`. This requests reasoning tokens, not a fixed spend. Check the deployment's output ceiling and context window separately, especially on smaller local servers.

Add `--journal runs.db` to record. With the returned ID, `runvil inspect 1 --journal runs.db --manifest --rounds --json` shows the saved setup and each round’s provider and model when available. Compare `requested_options` with resolved `options`. Replay reuses saved answers and sends new requests to the currently configured services. See `runvil doc cli` for replay rules.

## Install

One command puts `runvil` on your `PATH` (`x86_64` and `arm64` on Linux, macOS, and Windows, verified with `SHA256SUMS`):

**macOS and Linux**

```sh
sh -c 'script="$(curl -fsSL https://raw.githubusercontent.com/cppalliance/runvil-agent/master/install.sh)" && sh -c "$script"'
```

**Windows (PowerShell)**

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/cppalliance/runvil-agent/master/install.ps1)))
```

<details>
<summary>GitHub Actions, release packages, and building from source</summary>

- **GitHub Actions (`action.yml`):**
  ```yaml
  - uses: cppalliance/runvil-agent@v0
  ```
- **Release packages (all 6 platforms):** Download `.tar.gz` and `.zip` archives plus `SHA256SUMS` from [GitHub Releases](https://github.com/cppalliance/runvil-agent/releases) for Linux (`x86_64`, `aarch64`), macOS (`arm64`, `x86_64`), and Windows (`x86_64`, `aarch64`).
- **Build from source (Rust 2024 / 1.95+):**
  ```sh
  cargo install --locked --git https://github.com/cppalliance/runvil-agent --bin runvil
  ```

</details>

<div align="center">
<img src="images/artifacts-ribbon.jpg" alt="Runvil Robotic Blacksmith Forge" width="100%">
</div>

Full documentation and guides live at **[runvil.org](https://runvil.org)**.
