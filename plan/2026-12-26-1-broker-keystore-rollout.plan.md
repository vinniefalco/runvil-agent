---
name: Broker, KeyStore and rollout
overview: Make individually tested commits in Core, then migrate and test each affected repository. Open one pull request per repository, work through GitHub Actions and review replies, and fast-forward upstream in dependency order so every pinned commit is available.
todos:
  - id: rollout-preflight
    content: Verify the affected repositories, fork and upstream branches, existing work and dependency pins. Start Core's tracked plan copy.
    status: pending
  - id: broker-regressions
    content: Reproduce the wrong output limit after a refresh and when two models with the same ID disagree. Keep the failing tests local until fixed.
    status: pending
  - id: broker-config
    content: Make the broker tests pass with one calculation and comparison, then commit the fix and tests together.
    status: pending
  - id: broker-gate
    content: Verify that fresh and refreshed brokers behave alike, including when a caller changes a copy of a model.
    status: pending
  - id: keystore-writes
    content: Test and commit protection against lost edits through clones of one store.
    status: pending
  - id: keystore-recovery
    content: Test and commit accurate save locations, partial failure reporting and recovery.
    status: pending
  - id: provider-identity
    content: Keep the user's selected account through status, editing, key removal and server deletion.
    status: pending
  - id: settings-resolution
    content: Resolve each service's address, credential and source together under the caller's settings policy.
    status: pending
  - id: keystore-discovery
    content: Give the model picker a result for each provider, including unconfigured servers and invalid addresses.
    status: pending
  - id: role-edits
    content: Use typed model roles and let a settings screen save only the choices the user changed.
    status: pending
  - id: verify-flow
    content: Commit the end-to-end Core test, finish the guides and run Core's full checks. Record the tested Core commit.
    status: pending
  - id: migrate-web
    content: Pin the Web Plugin to that Core commit, test it and commit the manifest and lockfile.
    status: pending
  - id: migrate-agent
    content: Update Agent's Core and Web pins, CLI, console, discovery and run setup in tested commits.
    status: pending
  - id: migrate-workshop
    content: Update Workshop's Core and Web pins, model picker and search settings in tested commits.
    status: pending
  - id: check-consumers
    content: Finish any other confirmed consumers and verify every repository against the exact commits it names.
    status: pending
  - id: open-prs
    content: Push the tested branches to the forks and open or update one upstream pull request per affected repository.
    status: pending
  - id: settle-core
    content: Watch all pull requests, triage replies and fix checks. Fast-forward Core upstream at the reviewed commit once settled.
    status: pending
  - id: settle-web
    content: Confirm Core is fetchable, refresh pins and restart blocked checks. Settle and fast-forward the Web Plugin.
    status: pending
  - id: settle-consumers
    content: Verify the final pins, restart blocked checks, address replies and fast-forward each remaining reviewed commit.
    status: pending
  - id: confirm-delivery
    content: Confirm upstream commits and clean pinned builds, check final GitHub Actions results and report the pull requests and commits.
    status: pending
isProject: false
---

# Refactor the broker and KeyStore, then land every affected repository

Finish `runvil-core` first. Then update the applications and Plugin that use it. Prepare and test all the changes locally before opening the pull requests. Open them together so reviewers can see how the new API works in real applications.

The repositories name exact Git commits in their dependency files. These references are called **pins**. A build on GitHub may fail to download a new pin until its commit reaches the upstream repository. Land Core first, then the Web Plugin, then Agent and Workshop. The last two can proceed in parallel because neither depends on the other.

## How to make the commits

- Check the current branches, upstream tips, fork owners and outstanding changes before starting. Use the existing `master` or `develop` branch. Keep unrelated work out of the commits, including the existing edits to `crates-client/api-review.md`. If a branch contains unrelated unpublished work, isolate the plan from a clean upstream base before publishing anything.
- In each affected repository, make the first commit the approved plan copy at `plan/YYYY-MM-DD-N-words.plan.md`, using the next free number for that date. Check the copy and run the repository's required pre-commit checks. Write each commit message from its staged diff and finish it with `Plan: /plan/<file>` naming that repository's copy.
- Make one tested commit per numbered Core change below. Split step 2 into concurrent writes and save recovery. Include the tests, affected callers and relevant documentation with each behavior change. The failing reproduction belongs in the commit that fixes it. Keep each commit buildable and independently reviewable.
- Before every commit, run the tests that prove that change and all checks the repository requires before committing. Check the staged diff for unrelated work. Record the commit ID and passing checks. Apply this rule to fixes prompted by CI or review, too. Run the full repository checks before publishing each branch.

Steps 1 through 6 and their file links refer to `runvil-core`. The Rust examples show what callers should be able to write.

## 1. Check requests against the latest model limits

Suppose an application asks a model to “Summarize this report.” Along with that text it can send a number specifying how much the model may generate for this answer. Providers measure that amount in tokens. A token is often a word or part of a word.

Runvil's broker keeps track of the available models and sends each request to the chosen model. When the application specifies a maximum for an answer, Runvil checks that number against both the server's maximum and the application's own limit for that model.

### Why a refresh can miss a change

1. The server reports a maximum of 8,192 tokens per answer. The application limits summaries to 1,024. Runvil correctly uses 1,024.
2. The application fetches the model list again. The server now reports 2,048. Runvil compares only the lower number from each pair. Both give 1,024, so it reuses the broker that remembers 8,192.
3. For one report the application takes a copy of the model, raises its own limit on that copy to 4,096 and requests up to 4,096 tokens. Runvil accepts the request. A broker built from scratch with the updated list rejects it because 4,096 exceeds 2,048.

Here `current` is the original broker and `updated` contains the new model description with the same 1,024-token application limit. Passing `Some(&current)` allows reuse. Passing `None` builds a fresh broker for comparison.

```rust
let next = pool.prepare(updated.clone(), Some(&current))?;
let fresh = pool.prepare(updated, None)?;
let limit = NonZeroU32::new(4096).unwrap();
let model = next.model(&id)?.with_max_output(limit);
let options = InferenceOptions::default().with_max_tokens(limit);
let result = model.infer("Summarize this report.").options(options).await;
```

`with_max_output` changes the application's limit on the retrieved copy. `with_max_tokens` sets the maximum requested for this one answer. The prompt text stays the same.

**Expected result:** Both brokers still list 1,024. After raising the application limit on a copy from each broker, both copies report 2,048. Check that a request for exactly 2,048 passes local validation and one for 4,096 fails before sending. Checking only the failure would miss an implementation that got stuck at 1,024.

### What to change and test

- Start with [broker tests](crates-client/runvil-client/src/broker-tests.rs). Test the reverse case too: while the server allows 2,048, raise the application limit from 4,096 to 8,192. Give the retrieved copy a new server description allowing 16,384 using `with_model_info`. It should now report 8,192. Repeat for the context window, the amount of conversation the model can accept at once, by checking the reported window.
- In [direct.rs](crates-client/runvil-client/src/direct.rs), keep the original model description and the application's limits together in one private value. Derive the current limits from those inputs. Keep the existing public `Model` and `BrokerConfig` methods, including the settings Workshop supplies for individual models.
- In [broker.rs](crates-client/runvil-client/src/broker.rs), turn names and configured models into that same value. Apply overrides for the exact model ID once. Compare both inputs, the server address, credentials and HTTP limits when deciding whether two choices agree. Reuse additionally requires the same connection pool, roles, selections and original spelling used in errors.
- Give two separately configured models the same ID and a 1,024-token application limit but different server maxima. Assign one as the ordinary choice and the other to Fast, the role for quick tasks. Reject the conflict in both orders. Accept equivalent choices under different spellings.

**Before starting Keys:** Run the client and Harness tests. Verify that named choices use the supplied server settings, existing models retain their own credentials, and a failed refresh leaves earlier requests working. Check shared rate limits and replay of recorded runs. Explain both token settings in [the inference guide](docs/inference.md).

## 2. Keep simultaneous saves from erasing each other

`KeyStore` saves API keys, server addresses and model preferences. Suppose the user chooses one model for quick tasks (Fast) and another for difficult tasks (Strong). If both saves read the same old preferences, each adds one choice to its own copy and replaces the entire list. Both saves report success, but only the last choice survives.

In [store.rs](crates-client/runvil-keys/src/store.rs), give clones of one `KeyStore` a shared lock. Hold it for the whole edit, from the first lookup through validation, saving and cleanup. Include key writes because [the vault](crates-client/runvil-keys/src/vault.rs) rewrites one file for several accounts. Keep the four ways of opening a store. Independently opened stores and separate processes need their own coordination.

### What should the settings screen say after a failure?

Creating a custom server saves its definition first and its optional key second. If the second step fails, the server may already appear in the menu. A different failure can occur after saving a new value, while removing an old copy from the other storage location.

- Document what `KeyBackend` promises after a failed write or removal. Use stable reasons on the existing `Error` to distinguish a rejected edit, a known partial save and an uncertain outcome. Offer a key-only retry when the definition was saved and the key write is known to have failed before committing. If the outcome is uncertain, tell the caller to reload before retrying.
- Report where each changed value actually went. `storage_kind()` describes the primary store, which can differ from the location that accepted a write. Keep the key and settings locations separate in a combined save result.
- Keep key deletion before custom server deletion. Clearing the last setting takes the lock only once. Reset must still work with unreadable settings and retain separately stored keys. In [codec.rs](crates-client/runvil-keys/src/codec.rs), advise reducing an oversized edit instead of resetting working settings.

**Test:** In [the Keys integration tests](crates-client/runvil-keys/tests/it/main.rs), pause the first edit after reading, start the second, then release the first. Check both choices survive. Repeat for an address and a role, two accounts in a temporary vault, and a key alongside a settings edit. Force failures before writing, after writing and during cleanup. Compare the reported outcome with what a reopened store reads.

## 3. Edit the exact account the user selected

A user may have saved a custom server called `google` before Runvil recognized that name as an alias for Gemini. An application can find the custom account by its unique key variable, then accidentally select Gemini by looking up `google` again to remove the key.

```rust
let provider = store.provider(query)?;
let status = provider.status()?;
// After the user confirms which key to clear:
provider.clear_key()?;
```

Return a provider handle that remembers the store and exact account, including whether it was built in or added by the user. Use it for `status`, `set_key`, `set_base_url` and `clear_key`. Give deletion of a custom server and its key a distinct `remove_custom_endpoint()` operation. Recheck the account under the write lock before editing. Reject an obsolete selection instead of falling back to another account.

Keep [catalog metadata](crates-client/runvil-keys/src/catalog.rs) separate from identity. Changing a display name must never affect which saved address applies. Let `CredentialStatus` identify the service kind and whether the address was explicitly configured. Keep status safe to display and keep actual credentials in the results used by the application.

**Test:** Extend the existing `google` and `openai` name collision cases. Display, edit and clear the selected account, verify its server definition remains, then delete the custom server. Check the built-in account after each operation.

## 4. Choose the address and credential together

An application can supply its own environment variables and ask Runvil to ignore saved settings. Today it still has to read the Brave Search key and address separately. That second lookup can use different inputs from the first.

```rust
let settings = store.resolve()?;
let search = settings.brave();
let hub = settings.huggingface();
```

Use one set of rules for a single provider, the settings screen and a complete run. `store.resolve()` uses the environment first, then saved settings. For a caller that wants only its supplied environment, offer `store.resolver().environment_only().with_environment(read_env).resolve()`. Replace the public boolean switches with named choices. Apply the same choices to individual lookups and model discovery.

- `provider.resolve()` reads only that provider. Return a validated address, an optional `SecretString` and the credential source together. Distinguish an invalid address from a missing key.
- Return complete Brave settings using [the Hub download settings](crates-client/runvil-keys/src/assets.rs) as the example. Keep the address available when the application supplies its own key. Preserve the Hub rule that a saved token applies only to its approved destination.
- If Runvil can't read the shared settings record, `store.resolve()` fails. If one provider has an invalid address, return the other providers and keep the error with that provider. Never substitute another address. A missing key is a separate state so a run can explain which key the user needs.

**Test:** Read each relevant input once. An environment-only lookup must never read storage. Verify saved and overridden addresses, an anonymous Hub download, a token saved for a different address, and a bad setting for one service alongside a working service.

## 5. Let the model picker explain missing providers

Runvil suggests an address for Unsloth, a local model server. A suggestion alone is not a reason to contact it. Saving that exact address is a deliberate choice. An application comparing the two addresses cannot tell the difference.

Agent also lets a user ask about just one provider. It needs to explain whether that provider is unknown, unconfigured or has a bad address. A list containing only working servers can't answer that question.

```rust
let provider = store.provider(query)?;
match provider.model_endpoint()? {
    Some(endpoint) => discover(endpoint).await?,
    None => show_not_configured(),
}
```

The application supplies `discover` and `show_not_configured`. An unknown name fails lookup. An invalid address returns an error. Ask for the model list only when the provider has a key or the user explicitly configured a local address through a saved setting, custom entry or environment variable.

For the whole menu, expose `store.model_sources()` for a model-only lookup and `settings.model_sources()` to reuse a run's settings without reading them again. Each item pairs the exact provider with its endpoint, its unconfigured state or its error. An application can show an error beside one provider and still list the others. Keep the full list of routes for running prompts, including routes that need a key. Preserve `KeyStore::endpoints()` for callers that want one bad model address to fail the whole operation.

**Test:** Check the suggested address before saving, after saving it unchanged, after reopening and after clearing it. Repeat with an environment override and a broken unrelated provider. A filtered lookup must skip unrelated credentials. One OpenAI listing supplies both Chat Completions and Responses choices; an invalid shared address must explain the failure for both.

Agent's console currently disables Save for an unchanged address. The Agent changes below will let the user explicitly choose that address and show the result when the model list refreshes.

## 6. Save only the roles the user changed

Two browser tabs can open the same preferences, edit different roles and submit their entire copies one after another. A write lock won't help: the second tab is asking to replace the whole list. Let the application send only what changed.

```rust
store.set_role(ModelRole::Fast, Some("lab/small"))?;
let selected = store.role(ModelRole::Fast)?;
store.update_roles([(ModelRole::Strong, Some("lab/large")), (ModelRole::Fast, None)])?;
```

Use [ModelRole](crates/runvil-types/src/model/selection.rs) for programmatic reads and edits. Apply a batch under the lock from step 2. Omitted roles stay unchanged; `None` clears a choice. Keep `replace_roles` for intentional replacement. At text input, normalize role names once and reject conflicting spellings before building the map. Preserve the existing saved format and `VALID_ROLES` for display.

Finish the [public helpers](crates-client/runvil-keys/src/lib.rs) by returning `BaseUrl` from `validate_http_base`, using the existing name `Dialect` for custom protocols and retaining `validate_secret` and `secret_hint` for entry and display.

**Test:** Apply edits from two old forms in sequence. Both changes must survive. Test clearing, deliberate replacement, mixed case, spaces, duplicate names and an invalid edit that leaves the previous settings intact.

## Finish and test Core before changing its callers

Add a local server test under [runvil-client](crates-client/runvil-client), with `runvil-keys` as a test-only dependency in [Cargo.toml](crates-client/runvil-client/Cargo.toml).

1. Save the test server's address in an in-memory store. Find it through `model_sources()`, fetch its models and select one with `client.model_from_info`. Start with a server maximum of 8,192 and an application limit of 1,024.
2. Have the server report 2,048 on the next listing. Use that new description, keep the application limit at 1,024 and pass the first broker to `pool.prepare` so it has the opportunity to reuse it.
3. Raise the limit on a retrieved copy to 4,096. Verify the copy reports 2,048, accepts exactly 2,048 in local validation and rejects the 4,096-token request. Only the two model listings should reach the server.

Commit this integration test separately. Check [the Keys guide](crates-client/runvil-keys/README.md), [the Host decisions](decisions/harness-and-host.md), affected Core callers and API listings against the new behavior. Document how to migrate from name-based edits, separate URL and key lookups, and whole-form role saves. Preserve redacted diagnostics and explicit approval before sending a retained credential to a different destination.

Run [Core's full checks](AGENTS.md#verification). Record the exact tested commit that the other repositories will use. A later fix to Core changes this commit ID and requires updating its consumers again.

## Update and commit the other repositories

Recheck the dependency files on each repository's committed base before starting. The current rollout covers `runvil-plugin-web`, `runvil-agent` and `runvil-workshop`. Agent and Workshop depend on Core directly and through the Web Plugin. Their lockfiles currently contain two Core revisions. Update both paths so one version of the client is used throughout.

**Testing before upstream has the commits.** Point every tracked dependency at its normal `cppalliance` URL and the exact new commit. Use isolated local Git sources containing those commits for Cargo's initial locked builds. Keep any temporary source configuration, local paths and development lockfiles out of the commits. Check that the tracked `Cargo.toml` and `Cargo.lock` agree. Repeat the locked builds from upstream after publication.

1. **Web Plugin.** Update the Core pin and lockfile together. Run [the Plugin checks](../runvil-plugin-web/AGENTS.md#verification), including the release library build and search tests. Commit the tested revision and record its ID for both applications.
2. **Agent.** Update every Core dependency and the Web Plugin pin. Migrate the credential commands, console, model listing, run setup and MCP callers. Keep account selection exact through edits and deletion. Let users save the suggested local address, submit only changed roles and see what was saved after a partial failure. Test the startup choice of search credentials, model selection and replay. Follow [Agent's verification rules](../runvil-agent/AGENTS.md#verification) and [local integration instructions](../runvil-agent/CONTRIBUTING.md). Run `cargo local-check-all`, `cargo local-test-all`, the credential console browser tests with a temporary vault, and the pinned checks. Confirm the console tests actually ran.
3. **Workshop.** In parallel with Agent, update its Core and Web Plugin pins. Use the resolved settings for the model menu and Brave Search. Keep the selected model's exact ID and capabilities. Test one OpenAI listing with both protocols, a saved local address, a broken unrelated provider, saved roles and a failed refresh. Run [Workshop's split test and lint suites](../runvil-workshop/AGENTS.md#verification), including its single-Core-pin check.

In each application, commit the pin, lockfile and minimum caller migration together if separating them would break the build. Commit independently testable behavior changes separately. Include any required record of test results in the repository's plan copy before recording the final commit ID. Run each repository's full checks at that commit. Keep the dependency changes limited to the intended revisions.

**Scope check:** TeachPad's Core dependency currently exists only in uncommitted tutor work. If that dependency reaches its base branch before execution, include TeachPad as another Core consumer, follow [its plan and test rules](../teachpad/AGENTS.md#plans) and land it after Core. Otherwise preserve that work. The `runvil` installer builds a [separately selected Workshop release](../runvil/Cargo.toml). Advancing it would also pick up 13 earlier Workshop commits. Keep that release decision separate unless a committed dependency actually requires a change. Apply the same tested-commit and review process to any additional affected repository found during the check.

## Open one pull request per affected repository

After all local migrations pass, push each tested branch to the user's fork. Verify remote URLs first: Workshop uses `fork` for the user's copy and `origin` for `cppalliance`. Core, Agent and the Web Plugin use `origin` for the user's fork and `upstream` for `cppalliance`.

Use `gh` to find a matching open pull request or create one against the verified upstream base. Check for unrelated open pull requests from that same fork branch before pushing to it. Write each description from the full change against its base, include the tests run and link the related pull requests. Explain which upstream commits each build needs. Record the head commit of each pull request.

## Work through GitHub Actions and review replies

Start following all pull requests as soon as they open. On each pass, read the current head, base, mergeability, reviews, open threads, general comments and check results. Address conflicts first, then actionable replies, then failing checks. While waiting, watch GitHub Actions and incoming reviews and keep working on the other repositories.

- Read the actual failure log. If it shows an unavailable dependency commit, record which upstream push will unblock it. Fix independent failures now. Retry transient failures with evidence. Keep the tests and required checks intact.
- Triage human and automated comments, including CodeRabbit. For a valid finding, make a tested follow-up commit, push it to the fork and reply with the fix and its commit ID. Explain why a mistaken or outdated finding needs no change. Resolve answered threads when permitted. Bring consequential choices or conflicting requests to the user.
- After any push, check the new head again and refresh the pull request description. Repeat until the current commit has passing applicable workflows, including `ci-green`, required approvals, completed review and all active feedback addressed. Follow the workspace exception for Markdown-only pull requests. A missing dependency can explain a pending downstream build, but it cannot count as a pass.

**When a review changes a dependency:** If Core changes, first update, test and commit the Web Plugin against that exact Core commit. Then update both pins and the lockfile together in each application. If only the Plugin changes, update its pin and the lockfiles in both applications. Retest and push those commits to the existing pull requests. Repeat whenever a dependency's commit ID changes.

## Land the reviewed commits in dependency order

1. **Core first.** Once Core settles, verify its current pull request head is exactly the tested and reviewed commit. Confirm the upstream base can fast-forward to it. Push that commit upstream and verify the upstream branch now points to it.
2. **Restart downstream checks.** Confirm a clean checkout can fetch Core's landed commit from `cppalliance`. Correct any stale pins in the order above. A new commit starts new checks. For unchanged pins, use `gh run rerun` on the current head's failed runs that were waiting for Core. Verify that checks actually started. Address new failures and replies. Track any job still waiting on the Web Plugin.
3. **Web Plugin next.** When its latest commit is green and reviewed against the published Core revision, fast-forward its upstream branch. Verify the published commit. Check both applications' Web Plugin pins again and restart the runs that were waiting for it.
4. **Agent and Workshop.** Run clean locked builds using only the published pins. Verify each dependency graph contains the intended Core revision, including the Web Plugin's copy. Work through the remaining GitHub Actions failures and replies independently. Fast-forward each application only when its own latest commit is green and reviewed. A direct Core consumer such as TeachPad can finish independently of the Web Plugin.

**Before each push upstream**, reread the upstream branch and pull request head. If the base advanced and is no longer an ancestor of the reviewed commit, stop the landing. Replay only this plan's commits on the updated base, retest, refresh dependent pins and obtain fresh checks and review. Ask before replacing published fork history or resolving a conflict that changes behavior.

For every landing, use `git push upstream <reviewed-sha>:refs/heads/<base>` with the verified upstream destination. For Workshop, map the verified `cppalliance` remote to `upstream` for the command. Preserve the reviewed commit IDs. Never force-push upstream, create a merge commit or use GitHub's merge controls. If an upstream push is rejected, stop and report it.

**Done:** Verify each upstream branch, pull request state and final GitHub Actions run. Report the pull request links, reviewed and landed commit IDs, final dependency pins, tests and disposition of review feedback. If anything remains blocked, identify the exact repository, check or decision and what is needed to continue.