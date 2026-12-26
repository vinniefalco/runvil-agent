# Operating `runvil` (Model Entry Card)

For one file pass `prompt` to `runvil_run`. For inline Markdown pass `source` alone or pipe it to `runvil -`. For a collection, read `runvil_doc` with `{"topics":["workspaces"]}` or `runvil doc workspaces`. Save the Markdown files, then call `runvil_open` with `directory`. Pass the returned `workspace` to `runvil_get_workspace`. Send that same ID and a listed `prompt` to both `runvil_check` and `runvil_run`. Finish with `runvil_close`. A CLI invocation can use `runvil --workspace ./greetings main.md --offline`.

Use `runvil --version` or `runvil -V` to check the Agent version and UTC build time. MCP clients can read both in `serverInfo.version` and the `runvil_doc` tool description.

Save as `hello.md`.

````markdown
---
name: hello
description: Greet the caller
runvil: 0
---

## Prepare

```lua
var.name = args.text or "world"
```

## Greet

Hello, {{ var.name }}!

```lua
return prose
```
````

```sh
runvil hello.md --input Ada --check --error-format json
runvil hello.md --input Ada --offline
```

This prints `Hello, Ada!`. `var` survives section changes. Every linked prompt needs `runvil: 0`.

Use `runvil models` for IDs. Live runs need `--model endpoint/model`, `RUNVIL_MODEL` or a role binding such as `--role fast=gemini/gemini-2.5-flash`. For `web/search`, set `BRAVE_API_KEY` or use `runvil auth set brave`. `--offline` disables live inference and Brave search.

Use one Agent process at a time to edit credentials. Save the server address and replacement key together. Done waits for pending saves. A fresh CLI launch or a daemon restart picks up the changes. Manage outbound MCP servers in the `runvil auth` **MCP Servers** tab (or search and prefill from **MCP Registry**). `~/.runvil/mcp.json` is no longer loaded automatically; set `RUNVIL_MCP_CONFIG` to keep using a JSON file instead of keystore entries. Disabled servers are excluded from startup and cannot be selected by a workspace manifest.

Replay reuses recorded answers. New calls use the current models, roles and search service, including the current CLI rate or running server’s startup rate. Earlier conversation content can reach the current provider. Check each round’s `attribution` in inspection to see which provider and model answered.

With `uses: [rag]`, create a shared index before research tasks, add fetched pages and keep each receipt ID. Query with that ID when checking a citation. See `runvil doc rag`. The journal retains source text and results. Lexical mode needs no model. For live hybrid retrieval, Agent uses a local CPU library and a verified cache at `~/.runvil/embeddings`. Online startup verifies and downloads the model in the background. Semantic and hybrid work waits for verification. `RUNVIL_ONNX_RUNTIME` and `RUNVIL_EMBEDDINGS_DIR` override the absolute paths. Preinstall assets before an offline run.

For Hugging Face asset access, open `runvil auth --focus hf` or use `runvil auth set hf` and `runvil auth test hf`. Public downloads need no token. Set `HF_TOKEN` and optionally `HF_ENDPOINT` for a Hub mirror. Never include a token in a prompt or URL.

Check `runvil doc engine/models` or `runvil://docs/engine/models` before requesting Lua `effort` or `thinking_budget`. Support depends on the deployment. `max_tokens` caps generation per call.

Use `runvil models --provider openai` to see both routes. Select `openai-responses/gpt-5.4-mini` for Responses with reasoning and function tools or `openai/gpt-5.4-mini` for Chat Completions. Both share the OpenAI credential. A custom Responses endpoint uses `runvil auth add-endpoint ID --url URL --dialect openai-responses`.

Record and inspect with the returned ID:

```sh
runvil hello.md --input Ada --offline --journal runs.db --stop-after Prepare
runvil inspect 1 --journal runs.db --manifest --rounds --json
runvil continue 1 --journal runs.db --offline
```

Use `--at N` with `run.paused_at_seq` to exclude cleanup. `--details --json` shows requested and resolved settings when recorded. Protect journals. Follow child IDs. `--offline` still permits tools and writes. See `runvil doc cli` for replay and `runvil doc engine/language` for syntax.

---

