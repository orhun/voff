# Phase notes

Open items carried from one roadmap phase to the next. Each entry says what
falls short today and how the later phase is expected to close it.

## Carried from Phase 1 to Phase 2

### 1. Storage reads per model call — closed in Phase 2

The EXP-6 benchmark reads 502 storage rows per model call. The Phase 1
baseline was 418 (`bench/phase1-result.json`, `session_task_id_cache`).

- The count no longer depends on other sessions' history, and the session's
  task IDs are cached.
- The remaining rows come from functions that each read the whole session
  event log: `coordinate_pending`, `finalize_parent_tasks`,
  `validate_completion`, `reconcile_dependency_failures` and others.
- **Phase 2:** replace these scans with event-sourced projections of the
  session event log. Define one ordering guarantee first. Today the in-memory
  repository returns events in append order, while SQLite returns them by
  `created_at`, then `rowid`. A shared cache must not depend on which backend
  is in use.
- **Closed:** every session event has a monotonic sequence number that both
  repositories order by (A1). Task and work state come from an incremental
  projection of the log (A2). EXP-6 now reads 130 rows per model call,
  independent of other sessions (`bench/phase2-result.json`).

### 2. Rust and TypeScript patches go to the Lead — closed in Phase 2

Prechecks run on a private copy of the single proposed file.
`cargo check` and `tsc --noEmit` check the whole project, so they cannot see
an unapplied patch. The default policy therefore lists them as allowed
commands rather than checks, and Rust or TypeScript patches fall outside
check coverage and go to the Lead (see `docs/project-policy.md`).

- **Phase 2:** apply the patch inside an isolated worktree, run
  `cargo check` or `tsc --noEmit` there, and use the result as the
  deterministic check.
- **Closed:** whole-project checks run in a private copy of the task's
  working tree with the patch applied (B2). The default policy adds them as
  checks: a valid Rust patch is approved without the Lead, and one that
  does not compile never reaches a reviewer.

### 3. The precheck digest ignores configuration files — closed in Phase 2

Checks run outside the approval lock. Under the lock, only the digests of
the files a check examined are compared again. A check's verdict can also
depend on configuration files such as `ruff.toml`, `pyproject.toml`,
`tsconfig.json` or `Cargo.toml`. A change to one of those between the check
and the approval goes unnoticed, and the earlier verdict is reused.

- **Phase 2:** include each check's configuration files in the digest that
  is compared under the lock.
- **Closed:** the digest compared under the lock covers the project's check
  configuration (`Cargo.toml`, `Cargo.lock`, `package.json` and its
  lockfiles, `tsconfig.json`, `pyproject.toml`, `ruff.toml`, `setup.cfg`
  and others). If any of them changed, the check runs again (B3).

### 4. Codex and OpenAI do not report a context limit — closed in Phase 2

The condense threshold comes from the context limit the provider reports
for the model. Anthropic and OpenRouter or Ollama report one. Codex and
OpenAI do not, so their sessions use the default window of 400,000
characters.

- **Phase 2:** obtain a context limit for these providers, for example from
  configuration or a known-model table.
- **Closed:** the limit comes from configuration first, then from the
  limit the provider reports, then from a known-model table, and only then
  from the default (B6).

## Carried from Phase 2 to Phase 3

### 1. Item checks are recorded but not run — closed in Phase 3

Plan items may carry checks. They are validated against the allow-list and
stored on the item, but only milestone gate checks run. A repair item
carries its failing gate check the same way. The `task.delegate` schema no
longer advertises item checks, because nothing runs them.

- **Phase 3:** run an item's checks before its completion is accepted, and
  advertise them again.

**Closed (4d2de1f):** an item's checks run in its own worktree (or the
shared tree) when it completes, and a failure goes back to the worker as a
tool result; checks that are also gates of its milestone are left to the
gate. Plan items advertise `checks` again. Proven by `tests/item_checks.rs`.

### 2. EXP-6 is at the edge of its character budget — closed in Phase 3

EXP-6 uses 4 model calls and 33,165 input characters. The Phase 2 limit is
33,167, 10% over Phase 1's 30,152. The root's acceptance turn is a fifth of
that total, and most of it is the Lead's static tool definitions (5.5k
characters), sent again in each Lead turn. Any growth of the static prompt
or tool schemas breaks the limit.

- **Phase 3:** decide how the acceptance turn is measured against the
  prompt cache, or give a turn only the tools it can use without breaking
  the shared prefix.

**Closed (18d183b):** Phase 3 set a new target: at most 5 calls and at most
15% over Phase 2. EXP-6 uses 4 calls and 37,816 characters (+14.0%, limit
38,139). The growth comes from the `message.send` tool and its fields. A
single delegation no longer carries the plan-item fields it never used
(b42e9f7). No text was cut. The new reference point is
`bench/phase3-result.json`.

### 3. The planner has no turn inside a milestone — closed in Phase 3

The supervisor gives the Lead a turn at milestone boundaries: after a gate
passes, or in recovery. `plan.amend` changes the current milestone, but in
normal runs the Lead rarely has a turn while that milestone runs. The tests
of amendments give it one by hand.

- **Phase 3:** decide when the planner gets a turn inside a milestone, for
  example when an item is blocked or a gate fails, so amendments can follow
  what is learned.

**Closed (1f8267c):** a message to a Planner (other than a status report)
gives it a turn inside the milestone. The amendment and gate-protection
tests are now driven by an item's question rather than by hand.

### 4. Withdrawn criteria are matched by text — closed in Phase 3

A withdrawn item's criteria count as met only when a completed item of the
root carries the same criterion text. A reworded criterion does not count,
and the root stays refused until the Lead copies the text.

- **Phase 3:** map the root's criteria to the items that meet them in the
  plan itself, if the schema cost can be paid (see 2).

**Closed (b42e9f7):** criteria are tracked by id (`c0`, `c1`, …). Items
name the root criteria they deliver (`covers`). Withdrawal and root
acceptance work by id. Old `ItemWithdrawn` events still read back.

### 5. Sibling patches void verification in the shared working tree — closed in Phase 3

Without worktrees, any patch in the session voids every earlier
verification, a parallel sibling's patch included, so items check again.
In worktree mode each item has its own tree, so this does not happen.

- **Phase 3:** consider worktrees as the default wherever the workspace is
  a git repository.

**Closed (43888a0):** worktree mode is the default in a git repository.
There, only patches in the same tree void a verification. The shared tree
is the fallback outside git.

### 6. A changed event shape — closed in Phase 3

`ItemWithdrawn` now carries a reason; it had no fields before. Events
written by earlier, unreleased Phase 2 builds do not read back. The
`phase-1-done` fixture is not affected, because it has no such events.

**Closed (b42e9f7):** the old shape (`"ItemWithdrawn"` with no fields)
reads back with the reason "no reason was recorded", from memory and from
SQLite.

## Carried from Phase 3 to Phase 4

### 1. Language support — closed in Phase 4

Default checks for common languages:

- Go: `go vet` / `go build`
- Java and Kotlin: Maven / Gradle
- Dart and Flutter: `dart analyze` / `flutter analyze`
- C#: `dotnet build`
- Swift: `swift build`
- PHP: `php -l`
- Ruby: `ruby -c`
- C/C++: CMake

For languages Voff does not recognize, it should suggest build and test
commands from the project's own files: Makefile, `package.json` scripts,
CI configuration. The model cannot add commands to the allow-list itself.

**Closed (3c4511b):** onboarding writes default checks and allowed
commands for each listed language, only when its program is installed;
whole-project checks run offline in a private copy of the working tree.
Other projects get `suggested_commands` read from the Makefile,
`package.json` scripts and CI files; the policy never allows them until a
person moves one to `allowed_commands`, and the model cannot write `.voff`.

### 2. Critical questions are recognized by words — closed in Phase 4

Which questions only a person may answer is decided by phrases in the
question and in an assumption: deletion, network access, dependency
changes, secrets, deploys, writes outside the workspace and irreversible
changes (`policy::person_topic`). A question phrased without those words
still reaches the Planner. One that only mentions them goes to a person.
The actions themselves still go through the rule table, so nothing gets
past a person's approval this way.

- **Phase 4:** let the asker or the Planner name the category in the
  message, check it against the action the item then proposes, and
  measure how often the phrases are wrong.

**Closed (796bb3f):** a question or an assumption names its `category`
(one of the person-only kinds, or none) and may refer to the `action` it is
about, as a tool and its arguments. Voff routes that action through the
rule table; if a person must approve it, the question is a person's call
whatever category was given, and an unreadable action counts as
irreversible. The words of a message are no longer searched
(`person_topic` is gone).

### 3. A rejected assumption has no undo for finished work — closed in Phase 4

The user can reject an assumption only while the plan runs; once the root
has finished, the rejection is refused. Rejecting one rechecks the asker
and the items built against the question's contract. It cannot find other
work that relied on the decision without naming that contract.

- **Phase 4:** decide what rejecting an assumption after acceptance means
  (a new milestone, or a new task), and whether a decision should name the
  items it affects.

**Closed (be01754):** rejecting an assumption after the root completed
reopens the root with an "Assumption correction" milestone, gated by the
checks of the affected items' milestones. Only the affected items are
verified again; other completed work is left as it is, and the root is
accepted again. A cancelled or failed plan is not reopened.

### 4. The three-milestone measurement uses estimated tokens — partly closed in Phase 4

The scripted provider reports no usage, so `bench/phase3-result.json`
counts input characters and estimates tokens at 3.5 characters per token.
It also leaves out output tokens.

- **Phase 4:** measure with the token counts a real provider reports,
  output included, when a recorded run is available.

**Partly closed:** every call is now in the token ledger, output included,
attributed to its run, milestone, item, role and category; the scripted
provider reports synthetic usage, and the ledger matches it within 0%
(`bench/phase4-result.json`). EXP-6 ran once against a real provider (the
Claude CLI, its default model), by hand with
`tests/real_provider.rs`: it completed in 4 calls, and the ledger matched
the provider's reported usage exactly (28,992 input and 1,080 output
tokens, `bench/phase4-real-provider.json`). The three-milestone project
has not run against a real provider (Phase 5, item 2).

## Carried from Phase 4 to Phase 5

### 1. Measure billed cost, not raw characters — closed in Phase 5

The token limits compare raw input characters (and tokens estimated from
them). The static prompt and tool schemas are a prefix providers can cache,
so raw characters make them look more expensive than they are: Phase 4's
B3 raised the three-milestone project 1.05% over Phase 3 only through the
cached tool schema, and its limit was raised to 1.5% for it.

- **Phase 5:** the token measure should be the billed cost, with cached
  input priced separately, measured with a real provider's usage.

### 2. A real provider for the three-milestone project — open

Only EXP-6 has run against a real provider. The Claude CLI started a
fresh process per call with no session persistence, so it reported no
cached input: prompt caching was not exercised. Its 28,992 input tokens
are almost three times the scripted estimate (10,491), because the CLI
adds its own instructions to every call.

- **Phase 5:** run the three-milestone project against a real provider
  that caches prompts (an API provider), and compare billed cost per
  milestone with the scripted estimate.

### 3. The small tier has no caller yet — partly closed in Phase 5

Model routing sends condensing and status summaries to the small tier, but
neither makes a model call today: condensing is mechanical and status
summaries are written by Voff.

- **Phase 5:** decide whether condensing should summarize with a model;
  if it does, route it to the small tier and add it to the ledger.

## Phase 5: closed as partial (tag `phase-5-partial`)

Phase 5 was closed before its benchmark was complete, so that every phase
could be proposed to main in one pull request. Its acceptance criteria are
not all met.

### Done

- **Benchmark infrastructure (A1–A4).**
  - Specifications for tiers A to D (`bench/specs`), with hidden
    acceptance tests (`bench/hidden`) committed before any run. They are
    kept outside the run's workspace, and tests prove agents cannot see
    or read them.
  - `voff bench <tier>` runs voff with no person in the loop and judges
    the result with the hidden tests.
  - Each run records completion, full delivery, false completion, silent
    stalls, interventions, tokens by category, model calls and duration.
  - Billed cost uses prices from `bench/prices.toml`, with cached input
    and each model at its own price (Phase 4, item 1).
  - Single-agent and team configurations, routed by model tier.
- **Package policy.**
  - A manifest change counts as a dependency change only when its
    dependency fields change.
  - `allowed_dependencies` in `.voff/policy.json` lets a person approve
    packages up front.
  - A person's denial tells the agent the rule, the subject and how to
    avoid it, and the same request sent again is stopped.
- **Security (B1–B4).**
  - Provider keys move from SQLite to the system keychain, verified
    before the SQLite copy is removed.
  - Agents' processes run without the network by default (`sandbox-exec`
    on macOS, `bwrap` on Linux), except commands named in
    `network_commands`.
  - Actions only a person may approve are shown in the TUI with their
    rule and category.
  - Only a rejected assumption can reopen a completed root.
- **Small tier (B5).** Condensing can ask the small tier for a summary
  (`condense_with_model`, off by default).
- **CLI prompt cache (B6).** The Claude CLI is asked to keep per-machine
  sections out of its system prompt, so that prompt is the same on every
  call. Resuming CLI sessions was not turned on. See
  `docs/design/cli-prompt-cache.md`.
- **Infrastructure interruptions.**
  - A spent usage limit or a lost CLI login is reported as such.
  - A bench run cut short by one is marked `infrastructure_interrupted`,
    left out of the metrics and run again.
- **Trial runs.**
  - Tier A, single agent and team, all hidden tests passing
    (`bench/results/a-*.jsonl`).
  - Tier C, team and single agent, once each (`bench/results/c-*.jsonl`).

### Not done

- **The full benchmark (C1–C3) did not run.**
  - Missing: five runs per tier and configuration, the B5 comparison
    (`condense_with_model` on and off), the Opus-only single agent,
    `bench/phase5-result.json` and `docs/benchmark-results.md`.
- **The tier C results are not valid.**
  - Both runs say they completed, with all 17 structure tests passing
    and every server test failing (team 105/200, single 17/200).
  - The single agent's code, copied during the run, passes all 200
    hidden tests when run by hand, also in a copy of the delivered
    workspace. The hidden tests evidently never connected to the server
    during the run, and the cause was not found.
  - Next step: record each failing hidden test with its message and the
    server's stderr, keep the workspace of any false completion, and run
    one tier C run again.
- **Root acceptance is still structural.**
  - Each criterion needs a cited artifact and an explanation; nothing
    checks "every requirement of the specification is implemented"
    against the specification.
  - Next step: an independent verifier and traceability from
    requirements to evidence.
- **The effect of B6 on caching is not measured.**
  - Tier C runs with the flag on read 17.6% (team) and 21.8% (single) of
    their input from the cache.
  - The tier A trial without the flag read 16–17%.
  - The tiers differ, so this is not a measurement of B6.
- **No acceptance criterion of the benchmark is proven:**
  - no false completions;
  - the team beating the single agent on tier C;
  - recovery from most injected faults on tier D.

