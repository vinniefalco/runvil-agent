---
name: Client API rollout
overview: Fix incomplete listings, search results, validation, Brave key intent, and error reporting in Core. Prepare consumer migrations locally, then publish and fast-forward pull requests sequentially in dependency order (Core, Web Plugin, then Agent and Workshop in parallel).
todos:
  - id: preflight
    content: Confirm upstream bases, fork branches, existing edits, and direct consumers. Start each repository with its tested plan-copy commit.
    status: pending
  - id: model-listings
    content: Test and commit complete pagination, envelope checks, and duplicate identity rejection for both model listing methods.
    status: pending
  - id: search-results
    content: Test and commit the distinction between valid empty and malformed Brave responses.
    status: pending
  - id: search-validation
    content: Unify search argument checks at parsing and send time, including mutation and pacing tests.
    status: pending
  - id: borrowed-validation
    content: Move borrowed history and tool validation to the public encoder and prove parity with owned requests.
    status: pending
  - id: structured-rejections
    content: Share early credential rejection handling, add the numeric accessor, verify negative HTTP-200 controls, check the types listing, and verify journal round-trips.
    status: pending
  - id: search-quota
    content: Preserve the distinction between exhausted quotas and temporary Brave limits on final errors.
    status: pending
  - id: brave-key-intent
    content: Record Brave key presence in Core resolution even when the Brave URL fails validation, without repeating reads or falling back.
    status: pending
  - id: core-verification
    content: Finish affected documentation and listings, run Core's full checks (plus the explicit types listing check), and record the tested Core commit C.
    status: pending
  - id: local-consumers
    content: Prepare and test Web, Agent, and Workshop locally in parallel against C before opening downstream pull requests. Include Agent's exhaustive ErrorFact mapping, Brave snapshot handling, save reporting, and Workshop's model handles, edge-space tests, and partial-discovery warnings.
    status: pending
  - id: land-core
    content: Push Core, open its pull request, nurse GitHub Actions and review replies, and fast-forward Core upstream to the calm commit C. Confirm C is fetchable.
    status: pending
  - id: land-web
    content: Pin Web to the published C, verify locked and release builds, open its pull request, settle checks and review, and fast-forward Web upstream to W. Confirm W is fetchable.
    status: pending
  - id: land-applications
    content: Pin Agent and Workshop to the published C and W (one Core revision per lockfile). Run clean locked builds including Workshop's Node 22 server build, open both pull requests, track CI and Workshop's Bundle workflow, settle reviews, and fast-forward each independently.
    status: pending
  - id: confirm-delivery
    content: Check upstream refs, pull request states, and final workflows. Report commits, dependency pins, tests, and review outcomes.
    status: pending
isProject: false
---

# Client API rollout

A user clicks **Refresh models**. Each provider returns its complete list or a clear warning. A rejected key looks the same whether the user lists models or asks a question. An empty search means the service returned an answer the client could read. Applications handle these outcomes without parsing English messages.

## Scope and commits

- Recheck local changes, fork and upstream tips, open pull requests, and committed dependencies before starting. All four upstream bases are currently `master`. Core is at `baa69041`, the Web Plugin at `a10a45c4`, Agent at `5145b42e`, and Workshop at `2badddb8`. Work on the existing branches. Keep the local [API review](crates-client/api-review.md) edits outside the commits and isolate any unrelated unpublished work.
- The published TeachPad manifest has no Core pin. Leave its local work alone. The [installer](../runvil/Cargo.toml) selects a separate Workshop release. Keep that release decision separate. Recheck for new direct consumers before publication.
- In each affected repository, first commit the approved plan verbatim at `plan/YYYY-MM-DD-N-client-api-rollout.plan.md` using the next available number for that date. For every commit, including review fixes, run the focused tests and required pre-commit checks, inspect the staged diff, write the message from that diff, and end it with `Plan: /plan/<file>` naming that repository's copy. Record the commit and checks. Keep each commit buildable.

## Core: seven tested changes

Reproduce each problem with deterministic fixtures before fixing it. Commit each numbered change with its tests, relevant documentation, and API listings. Links in this section start at the Core root.

1. **Complete model listings.** In [direct.rs](crates-client/runvil-client/src/direct.rs), make `fetch_models` and `fetch_route_models` return `MalformedResponse` for a repeated continuation token, a cycle, an Anthropic page with `has_more` but no usable `last_id`, or a continuation past page 32. Accept a complete page 32. Reject unsupported continuation hints on OpenAI-compatible pages (such as `has_more: true` or `last_id`) and wrong-dialect envelopes (such as a Gemini page carrying `data` instead of `models`). Also reject duplicate normalized model identities across pages (such as `models/m` followed by `m` under distinct cursors), while preserving distinct OpenAI sibling route IDs. Test each failure mode plus a second provider that still lists successfully. Keep the existing return types.
2. **Distinguish malformed Brave replies from empty results.** In [brave.rs](crates-client/runvil-client/src/search/brave.rs), return `ToolBackend` for present null or wrongly typed `web` or `results` containers. Preserve empty arrays, omitted sections, and good hits beside unusable entries. Test each shape separately. Confidence: high for wrong types, medium for omissions because [the Plugin tests](../runvil-plugin-web/crates/plugin-web/src/search-tests-responses.rs) accept `{}` without establishing every live Brave shape.
3. **Use one set of search argument rules.** In [search.rs](crates-client/runvil-client/src/search.rs) and [Brave preparation](crates-client/runvil-client/src/search/brave.rs), put bounds, country, language, and domain checks behind one private preparation operation. `from_args` and `validate` use it; `search` repeats it before pacing because callers can edit public fields. Test invalid arguments before resource lookup and after mutation, with zero requests and no delay for the next valid call.
4. **Validate borrowed requests at the public encoder.** Move history and tool checks from `Model::prepare_parts` to [Endpoint::encode_parts](crates-client/runvil-providers/src/translate.rs), in that order, before model checks. The owned constructor already validates them. Keep the shared private encoder free of duplicate checks. Compare errors for an orphan result, duplicate tools, malformed schemas, and mixed failures. Compare valid JSON and verify synchronous failure at `into_future()` before network activity.
5. **Report provider rejections consistently.** Agent should be able to write `if let Some(status) = error.provider_rejection_status() { return show_rejection(status); }`. Share one early HTTP 401 and 403 path in [direct.rs](crates-client/runvil-client/src/direct.rs) for listing and inference. Keep `Unavailable`, `provider_rejected_key`, the key variable, and original selector when known. Add numeric `ErrorFact::HttpStatus` and the narrow `Option<u16>` accessor in [error.rs](crates/runvil-types/src/error.rs), its [public listing](crates/runvil-types/public-api.txt), and both [journal mappings](crates/runvil-journal/src/answer.rs). Test both statuses, stalled or sensitive bodies, changed wording, unrelated or malformed facts, selector spelling, journal round-trip, and negative controls where HTTP 200 responses embed provider errors (`PERMISSION_DENIED` on Gemini and `authentication_error` on Anthropic) in [translate.rs](crates-client/runvil-providers/src/translate.rs). Note that [build-xtask's API check](crates/build-xtask/src/api/load.rs) covers only `runvil-engine` and `runvil`, so explicitly verify both additions appear in `crates/runvil-types/public-api.txt`.
6. **Explain Brave rate limits.** Share the [existing classification](crates-client/runvil-client/src/retry.rs) between retry policy and [the final error](crates-client/runvil-client/src/search.rs). On HTTP 429 attach `rate_limited` or `quota_exhausted` as `ErrorFact::Reason`, preserving `ToolBackend`, Plugin categories, redaction, and shared waits. Test identical text with different quota headers, body-based classification, terminal attempts, and suppressed retries.
7. **Preserve Brave key intent on an invalid URL.** In [store.rs](crates-client/runvil-keys/src/store.rs) (`resolve_inner`, `ProviderKind::Search`), check key presence in the same single pass even when `parse_base_url` fails, matching how `ProviderKind::Model` reads its key before URL validation. Keep `ResolvedSecrets::brave()` returning `None` and keep `invalid_endpoint_urls` and `endpoint_error("brave")` populated, while exposing a narrow helper (such as `brave_key_configured(&self) -> bool`) so callers know whether Brave was configured without re-reading storage. Propagate storage read errors, record key presence before validating the secret so a bad URL stays the reported error when both fail, and never send a key to a fallback URL. Test invalid Brave URL with a saved-only key, an environment key, no key, and a working Gemini route. Confirm exact read counts and zero storage reads in environment-only mode.

Update the [inference guide](docs/inference.md), [provider guide](crates-client/runvil-providers/README.md), [Keys guide](crates-client/runvil-keys/README.md), and affected [Host decisions](decisions/harness-and-host.md) with the behavior they describe. Run [Core's full verification](AGENTS.md#verification), including the client, types, journal, keys, and Harness suites, both documentation builds, facade API checks, the explicit `crates/runvil-types/public-api.txt` check, structural checks, and lints. Record the final tested Core commit as C.

## Prepare consumers locally in parallel

Develop and test Web, Agent, and Workshop locally against C (and W once ready) using isolated local Git sources or Agent's `cargo local-*` commands while Core is in review. Keep source overrides and development lockfiles out of commits. Tracked manifests always use normal `cppalliance` URLs and exact published commits.

1. **Web Plugin.** Pin [Web](../runvil-plugin-web/Cargo.toml) to C. Exercise [the search tool](../runvil-plugin-web/crates/plugin-web/src/search.rs) with missing, broken, and valid resources. Invalid arguments win in all three cases. Verify empty versus malformed results and unchanged Plugin error categories. Update [embedded search help](../runvil-plugin-web/docs/tools/search.md) with the behavior change. Run [Web's checks](../runvil-plugin-web/AGENTS.md#verification), including the release library build with Core's default features disabled. Record its tested commit as W.
2. **Agent.** Pin [Agent](../runvil-agent/Cargo.toml) to C and W. Make the exhaustive `ErrorFact` match update in the **first** pin commit so Agent compiles immediately:
   - **First pin commit (compile-required):** in [diagnostics.rs](../runvil-agent/crates/agent-host/src/diagnostics.rs), add `ErrorFact::HttpStatus => "http_status"` to `fact_name`, and test that JSON diagnostics emit numeric `facts.http_status`.
   - Replace [credential verification's English matching](../runvil-agent/crates/agent-auth/src/verify.rs) with `error.provider_rejection_status()`. Check CLI and console behavior for 401, 403, rate limits, and connection failures, including altered diagnostic text.
   - Use one [startup settings snapshot](../runvil-agent/crates/agent-host/src/runner.rs) in normal and environment-only modes. Supply Agent's explicit key (when non-empty) and caller-supplied URL override through `Resolver::with_environment` before validation so a malformed shadowed environment key never fails ahead of an explicit key and empty explicit keys still fail. Preserve explicit key over environment over saved key, and environment URL over caller-supplied URL over saved or default URL. When `endpoint_error("brave")` is present and either an explicit key or `resolved.brave_key_configured()` is true, reject search configuration locally with `brave_base_url` (distinct from `credential_store` in [live.rs](../runvil-agent/crates/agent-host/src/runner/live.rs)) instead of silently disabling search or falling back; allow unrelated model runs when Brave has no key. Keep standalone caller capture in `resolve_options`, offline runs, MCP startup, and redaction intact. Note that replay continues to install startup search credentials before `Routing::new` resolves recorded rates; keep vault-free replay, deployment checks, zero sends on rejection, and redaction tested, and leave decoupling recorded replay rate pacing for a separate change. Test invalid URL with explicit, environment, saved-only, and missing keys, shadowed malformed keys, read counts, zero environment-only storage reads, and a changed environment after startup.
   - Pass both actual save destinations through the [console response](../runvil-agent/crates/agent-auth/src/server.rs), [UI](../runvil-agent/crates/agent-auth/src/ui.html), and [CLI](../runvil-agent/crates/runvil-agent/src/auth_cmd.rs). Show one label when equal, both when different, and only the changed value for a single save. Preserve `stored_in` compatibility and partial-failure advice. Test the output and update affected CLI help.
   - Run [Agent's pinned checks](../runvil-agent/AGENTS.md#verification), `cargo local-check-all`, `cargo local-test-all`, and the [temporary-vault browser suite](../runvil-agent/CONTRIBUTING.md#test-the-credentials-console). Verify the catalog test actually ran.
3. **Workshop.** Pin [Workshop](../runvil-workshop/Cargo.toml) to C and W.
   - In the [private server catalog](../runvil-workshop/crates/workshop/server/src/direct.rs), convert each chat descriptor with the listing client's `model_from_info` and store the configured `Model` keyed by its exact menu ID. Use that handle for both `with_model` and `with_role(ModelRole::Default, ...)`, removing redundant `with_model_info`. Keep saved text choices separate, preserve other roles, and expose only display data to the UI.
   - Keep `MenuBus::reconcile_catalog` behavior explicit: any surviving selection (including an automatically chosen default) stays selected across refresh, so changing the saved Default role need not override the active choice. Test both broker selection fields plus a saved Fast role targeting the same model with discovered limits.
   - Surface partial discovery failures: `discover` currently drops per-provider errors with `.ok()` and flattening, hiding a failing provider behind a working one. Keep working models and publish a redacted provider-specific warning with retry guidance. Test mixed success (one provider fails pagination while another succeeds), reconnect, and recovery.
   - Strengthen exact-spelling tests to list **both** `" team/my model "` and `"team/my model"` (edge spaces, since `BrokerConfig::selector_parts` trims only edges), select each through the picker and socket, confirm the exact ID survives, and capture outgoing `/chat/completions` and `/responses` request bodies from one listing. Also test key changes and an in-flight request completing during a failed refresh.
   - Because `workshop-server` is excluded from `default-members` in [Workshop's Cargo.toml](../runvil-workshop/Cargo.toml) and [server/build.rs](../runvil-workshop/crates/workshop/server/build.rs) needs Node 22 plus `npm ci --prefix crates/workshop` per checkout, include both prerequisites and an explicit locked server build alongside [Workshop's split verification suites](../runvil-workshop/AGENTS.md#verification) and single-Core-pin check.

## Publish, nurse, and land in dependency order

Open pull requests sequentially so each published dependency exists upstream before downstream CI runs, matching [Agent's contribution guide](../runvil-agent/CONTRIBUTING.md). Local consumer preparation can finish in parallel while earlier pull requests are in review.

```mermaid
flowchart LR
  CorePR["Core PR"] --> LandCore["Land Core C"]
  LandCore --> WebPR["Web PR (pin C)"]
  WebPR --> LandWeb["Land Web W"]
  LandWeb --> AgentPR["Agent PR"]
  LandWeb --> ShopPR["Workshop PR"]
  AgentPR --> LandApps["Land apps"]
  ShopPR --> LandApps
```

Verify remote URLs before every push. Core, Web, and Agent use `origin` for the fork and `upstream` for `cppalliance`. Workshop uses `fork` for the fork and `origin` for `cppalliance`. Check for unrelated open pull requests using the same branch first.

1. **Core first.** Push the tested Core branch to `origin`, open or update its pull request against `master`, nurse GitHub Actions (including `ci-green`) and review feedback (including CodeRabbit), and fast-forward `upstream` to the calm reviewed commit C. Confirm a clean checkout can fetch C from `cppalliance`.
2. **Web Plugin next.** Repin Web's manifest and lockfile to the published C if C moved during review, re-run Web's locked and release checks, push to `origin`, open or update its pull request against `master`, settle checks and review, and fast-forward `upstream` to the calm reviewed commit W. Confirm W is fetchable from `cppalliance`.
3. **Agent and Workshop in parallel.** Repin both manifests and lockfiles to the published C and W (confirming exactly one Core revision in each lockfile, including Web's copy). Run clean locked builds using only published pins, including Workshop's explicit Node 22 server build. Open or update both pull requests against `master`. In addition to `ci-green`, track Workshop's separate [Bundle workflow](../runvil-workshop/.github/workflows/bundle.yml), which triggers on manifest and lockfile changes across five targets. Settle reviews and checks independently and fast-forward each when calm.

### Operating loop for every pull request

- On every pass refresh head, base, mergeability, reviews, unresolved threads, general comments, and GitHub Actions. Handle conflicts first, then replies, then CI failures.
- Triage human and automated feedback. Fix valid findings in tested commits and reply with the commit ID. Explain moot or incorrect findings with evidence. Resolve answered threads when permitted. Bring consequential policy changes, conflicting requests, or permission blockers to the user.
- Read actual failure logs. Fix regressions, rerun evidenced transient failures, and keep checks intact. Batch related fixes into one push, refresh the PR description from the complete base diff (with linked PRs, tests run, and required pins), and wait for fresh checks and review on the new head.
- If a review change moves C after Web opens, update and land Core first, then repin and retest Web, then update both pins in Agent and Workshop. If only W moves, update W in both applications. Discard approvals or results that no longer apply.

### Fast-forward rule and done criteria

A head is ready when all applicable workflows (including `ci-green`, plus Workshop's Bundle workflow) pass, required approvals are current, reviews have finished, and all active feedback is addressed. Follow the Markdown-only review exception where applicable. Recheck head, feedback, pins, and upstream ancestry immediately before each push.

Use `git push upstream <reviewed-sha>:refs/heads/<base>` with the verified destination (mapping Workshop's `origin` to upstream for that command). Preserve commit IDs. Never force-push upstream, create a merge commit, or use GitHub's merge controls. If the base moved off the reviewed history, pause that landing, reconcile only the plan work, and obtain fresh tests and review. Ask before replacing published fork history. If an upstream push is rejected, stop and report it.

**Done:** verify each upstream ref, pull request state, and final branch workflows. Report linked pull requests, reviewed and landed commits, exact pins, tests, and review outcomes. Leave RunPod API redesign, raw capture, timeout phases, search filtering, replay-rate decoupling, and new adapter abstractions for separate decisions.
