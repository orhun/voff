# Roadmap v2: supervisor, worker sessions, work graph, messages, routing and a benchmark (phases 0–5)

This draft brings the whole roadmap v2 branch into main as one change. It
is large: about 105 commits, 155 files, +42k/−0.9k lines. CONTRIBUTING asks
for an issue before a change of this size; this draft is opened so the
direction can be discussed on concrete code, and it can be split if
maintainers prefer.

## How to review

Every phase was merged into `roadmap/v2` with its own merge commit, after
its acceptance tests passed. Review one phase at a time:

```bash
git log --first-parent --oneline main..roadmap-v2   # one line per phase merge
git show --stat <merge>                              # what a phase changed
git diff <merge>^1 <merge>                           # a phase's full diff
```

| Phase | Merge commit(s) | Local tag |
|---|---|---|
| 0: supervisor, budgets, recovery | `d099eaf`, `bb7b358` (closeout) | `phase-0-done` |
| 1: worker sessions, policy, prechecks | `8c4347f`, `d3fc194` (closeout), `cda59af` (notes) | `phase-1-done` |
| 2: milestones and the work graph | `cfb7212` | `phase-2-done` |
| 3: typed messages and contracts | `4ed105c` | `phase-3-done` |
| 4: organization, routing, token ledger | `3899893` | `phase-4-done` |
| 5: benchmark and hardening (partial) | `149639a`, then two commits on top | `phase-5-partial` |

The tags are local and are not pushed. `docs/phase-notes.md` records, for
each phase, the items carried forward to the next one and how they were
closed.

## Summary

### Phase 0: work keeps moving, and stops when it should

- **Supervisor.** The engine owns a supervisor loop that runs on every
  event and every few seconds, so work continues without a key press. A
  temporary review failure no longer stalls a run.
- **Budgets.** Each task has a budget: at most 3 automatic repairs and 40
  turns. Past it, the task fails and an `Escalated` event is recorded.
- **Failure propagation.**
  - A Blocked dependency leaves its dependents waiting instead of failing
    them.
  - A task failed by a dependency is recoverable.
  - A Blocked parent is reviewed again when a child completes.
- **Loop detection and restarts.**
  - Repeated identical actions, and attempts that bring no new evidence,
    are detected and escalated.
  - Every repair is reviewed first.
  - Tasks left Running at startup become runnable again.
  - A task waiting for a person says so (`AwaitingHumanDecision`).

### Phase 1: fewer, richer model calls

- **Worker sessions.**
  - Each worker keeps one session, stored in SQLite.
  - Tool results return into that session instead of a fresh prompt
    every turn.
  - Long sessions are condensed in place, never deleted.
  - A session resumes from its stored transcript after a restart.
- **Protocol feedback and editing.**
  - Protocol mistakes (a read and a patch in one response, a repeated
    read) become feedback to the model instead of engine errors.
  - Files are edited with search/replace blocks.
- **Prechecks.** Ownership, diff size and the project's own parse/lint
  command run before any LLM review.
- **Policy table and storage reads.**
  - `.voff/policy.json` (generated at onboarding) drives automatic
    approval, LLM review or a person's approval.
  - Storage reads are scoped by task.

### Phase 2: projects bigger than one plan

- **Ordering and projections.** Every event carries a per-session `seq`.
  Task state is an incremental projection of the event log.
- **Milestones and work items.**
  - Work items have owned paths, dependencies, checks and budgets, and
    belong to milestones with gate checks.
  - `plan.amend` lets the planner add, split, cancel or re-order items.
  - It is validated for cycles and overlapping ownership.
- **Worktrees and delivery.**
  - Each delegated item runs in its own git worktree under
    `.voff/worktrees`, merged into a run integration branch.
  - A conflict becomes an integration item.
  - Delivery to the user's branch always asks the user.
- **Root acceptance.** The root completes only after the last gate
  passes, through an acceptance turn with evidence.

### Phase 3: agents talk to each other

- **Typed messages.**
  - Kinds: question, answer, blocker, interface change proposal,
    decision, status.
  - Routing, size limits, ping-pong detection and deadlock detection.
  - Message content is treated as untrusted data and never widens
    permissions.
- **Unanswered questions.**
  - A blocking question waits without spending recovery.
  - Unanswered, it goes to the planner, which answers or records a
    revertible assumption.
  - Only critical categories reach a person, who can answer from the TUI.
- **Contracts.** Versioned contracts live under `contracts/`. Workers
  propose changes, and an accepted change re-verifies the items that
  depend on it.
- **Item checks** run in the item's worktree.

### Phase 4: the team fits the project, and every token is accounted for

- **Token ledger.** Every call is attributed to its run, milestone, item,
  role and category. It reconciles with provider usage, and item token
  budgets are enforced.
- **Tools and routing.**
  - Each role is offered only the tools it can use.
  - Model tiers: strong, mid, small.
  - Escalation ladder: retry → stronger model → another agent → re-plan
    → person.
- **Dynamic organization.** Agents are created from capability templates
  when the team lacks a capability. Idle agents retire, and concurrency
  is capped.
- **Language defaults and critical questions.**
  - Default checks and allowed commands for Go, Java/Kotlin,
    Dart/Flutter, C#, Swift, PHP, Ruby and C/C++.
  - Commands guessed from project files stay inactive until a person
    approves them.
  - Critical questions are classified by the referenced action's policy
    rule, not by keywords.

### Phase 5 (partial): a benchmark harness and hardening

- **Benchmark harness.**
  - `voff bench <tier>` runs voff with no person in the loop and judges
    it with hidden acceptance tests. Specs and hidden tests were
    committed before any run.
  - It measures completion, false completion, silent stalls, tokens by
    category and billed cost (prices from a file).
- **Security.**
  - Provider keys move to the system keychain.
  - Agents' processes run without network by default.
  - Person-only actions show their rule and category in the TUI.
  - Only a rejected assumption can reopen a completed root.
- **Dependencies.** A manifest change is a dependency change only when
  dependency fields change. `allowed_dependencies` pre-approves packages,
  and a denial explains which rule blocked what.
- **Optional extras.** Condensing can use a small-tier summary (opt-in).
  The Claude CLI keeps its system prompt stable across calls so it can be
  cached.

## Breaking changes and migration

- **Provider keys move from SQLite to the system keychain.** macOS uses
  the Keychain; Linux uses the Secret Service, so it needs gnome-keyring,
  KWallet or similar.
  - **Existing installs.** On first start, each key stored in SQLite is
    copied to the keychain and read back. It is removed from SQLite only
    if the copy matches. If the keychain is unavailable or the read-back
    differs, nothing is deleted, the key keeps working from SQLite, and
    the startup notice says so.
  - **New keys** are written only to the keychain. On a machine without
    one (for example headless Linux), saving a key from the TUI fails.
    Use the provider's environment variable instead; it is still read
    first.
  - Keychain accounts are per workspace database:
    `"<reference> @ <database path>"`, service `voff`.
- **Agents' processes have no network by default.** This uses
  `sandbox-exec` on macOS and `bwrap --unshare-net` on Linux.
  - Commands that need the network must be listed under
    `network_commands` in `.voff/policy.json`.
  - If isolation is unavailable (for example Linux without bubblewrap),
    voff says so at startup. Network-needing commands are then left to
    the person-approval rule.
- **`.voff/policy.json`.**
  - Onboarding writes a default policy for the detected language:
    `allowed_commands`, `checks`, `network_commands`,
    `allowed_dependencies` and `questions`.
  - An existing file is never overwritten. Models cannot read or write
    `.voff`. See `docs/project-policy.md`.
- **Git worktrees by default.** In a git workspace, delegated items run in
  worktrees under `.voff/worktrees` (excluded from `git status`).
  - Finished runs are merged into the user's branch only after the user
    approves.
  - Delivery never happens over uncommitted changes of the user's.
  - In a workspace that is not a git repository, voff stops and asks
    before running `git init`.
- **SQLite.** The schema is migrated in place when an existing database
  is opened:
  - `events` gains a `seq` column (backfilled) with a unique
    `(session_id, seq)` index.
  - New `transcripts` and `milestones` tables.
  - New indexes on `approvals(task_id)`, `artifacts(task_id)` and
    `milestones(root_task)`.

  A database created at `phase-1-done` is kept as a test fixture and
  opens and resumes.
- **Model tiers and routing.** A new optional `[models]` table in
  `.voff/config.toml` has `strong`, `mid` and `small` (each names an
  agent whose provider and model it uses), plus `pin`, `purpose` and
  `condense_with_model`. Without it, every call uses its agent's own
  model as before. See `docs/model-routing.md`.
- **Event and task model.**
  - New event kinds: messages, milestones, ledger entries, escalations,
    `PersonApprovalRequested` and others.
  - New task statuses and transitions: `WaitingMessage`, and limited
    `Failed → Queued` and `Blocked → Failed`.
  - `Completed → Running` is no longer a general transition: only a
    rejected assumption can reopen a completed root.

## Manual testing

On a Mac with stable Rust and a provider you are signed in to (for
example the Claude CLI):

```bash
git fetch origin roadmap-v2 && git switch roadmap-v2
cargo build --release
mkdir -p ~/tmp/voff-try && cd ~/tmp/voff-try && git init -q && git commit -q --allow-empty -m start
/path/to/voff/target/release/voff
```

1. **Onboarding.** Go through it. If the workspace already has files in a
   recognized language when onboarding runs (for example a
   `package.json`), `.voff/policy.json` is written with that language's
   default checks and commands. In an empty workspace no policy is
   written.
2. **Keys.** Add a provider key. It should be stored in the Keychain
   ("voff" in Keychain Access), not in SQLite. Restart: the key still
   works.
3. **A small task.** Ask for something small, for example "a Node script
   that prints the date, with a test".
   - The supervisor should keep the work moving without key presses.
   - Patches inside ownership are approved by policy.
   - At the end, voff asks you to approve delivery to your branch.
4. **Person-only actions.** Ask for something that needs a new package
   or the network. The approval popup should name the rule and the
   category; `y` approves and `n` denies.
5. **Existing installs.** Start voff in a workspace with an older
   database and stored keys. The startup notice should say the keys
   moved to the keychain.

`voff bench` is optional. It spends real provider quota and is not needed
to try voff.

```bash
voff bench a --config bench/configs/single-claude.toml --runs 1 --budget-tokens 200000
```

## Known gaps

- **Root acceptance is still structural.** Each acceptance criterion
  needs cited evidence and an explanation. Nothing checks "every
  requirement of the specification is implemented" against the
  specification: there is no independent verifier and no traceability
  from requirements to evidence.
- **The tier C measurement problem is unsolved.**
  - Both tier C runs report completion, with every structure test
    passing and every server test failing (team 105/200, single 17/200).
  - The single agent's code, copied during its run, passes all 200
    hidden tests when run by hand.
  - The hidden tests evidently never connected to the server in the run,
    and the cause was not found. These two lines are committed as
    recorded and marked unverified.
- **The benchmark numbers are not representative.** There are one or two
  runs per configuration, and only tiers A and C ran. Tiers B and D, the
  five-run series and the team-versus-single comparison did not run.
- **Not built or tested on Linux or Windows here.** Development and every
  check ran on macOS (aarch64). The Linux paths (bubblewrap, Secret
  Service) are untested until CI runs; the network-isolation tests skip
  themselves where isolation is unavailable.

## Overlap with #40

- #40 defers parent recovery while independent siblings are still
  pending. Phase 0 covers that case:
  - a Blocked dependency leaves dependents waiting;
  - a Blocked parent is reviewed again when a child completes;
  - children of a Blocked parent start from the heartbeat.

  Tests: `a_blocked_parent_is_reviewed_again_when_a_child_completes` and
  `children_of_a_blocked_parent_start_from_the_heartbeat`.
- **Conflict.** #40 also treats a Blocked prerequisite as settled and
  propagates failure through the whole dependency chain in one pass. That
  conflicts with this branch: here Blocked is not a failure, so
  dependents wait in Queued until it is recovered, and a task failed by a
  dependency becomes runnable again (`Failed → Queued`) once the
  dependency recovers.
- **If both land.** #40's transitive Blocked→Failed propagation should be
  dropped in favor of this behavior.

## Tests

All run on macOS (aarch64), stable Rust 1.99:

```bash
cargo build --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

- `cargo test`: 659 passed, 0 failed. A few tests that need a real
  provider or a real keychain are `#[ignore]` and run by hand.
- Each new behavior has a test that was checked to fail with the fix
  turned off.
- The phase acceptance tests are in `crates/voff-engine/tests/`, for
  example `audit_experiments.rs`, `worker_sessions.rs`,
  `escalation_ladder.rs`, `person_approvals.rs` and `network_policy.rs`.
