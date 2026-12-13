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

### 1. Item checks are recorded but not run

Plan items may carry checks. They are validated against the allow-list and
stored on the item, but only milestone gate checks run. A repair item
carries its failing gate check the same way. The `task.delegate` schema no
longer advertises item checks, because nothing runs them.

- **Phase 3:** run an item's checks before its completion is accepted, and
  advertise them again.

### 2. EXP-6 is at the edge of its character budget

EXP-6 uses 4 model calls and 33,165 input characters. The Phase 2 limit is
33,167, 10% over Phase 1's 30,152. The root's acceptance turn is a fifth of
that total, and most of it is the Lead's static tool definitions (5.5k
characters), sent again in each Lead turn. Any growth of the static prompt
or tool schemas breaks the limit.

- **Phase 3:** decide how the acceptance turn is measured against the
  prompt cache, or give a turn only the tools it can use without breaking
  the shared prefix.

### 3. The planner has no turn inside a milestone

The supervisor gives the Lead a turn at milestone boundaries: after a gate
passes, or in recovery. `plan.amend` changes the current milestone, but in
normal runs the Lead rarely has a turn while that milestone runs. The tests
of amendments give it one by hand.

- **Phase 3:** decide when the planner gets a turn inside a milestone, for
  example when an item is blocked or a gate fails, so amendments can follow
  what is learned.

### 4. Withdrawn criteria are matched by text

A withdrawn item's criteria count as met only when a completed item of the
root carries the same criterion text. A reworded criterion does not count,
and the root stays refused until the Lead copies the text.

- **Phase 3:** map the root's criteria to the items that meet them in the
  plan itself, if the schema cost can be paid (see 2).

### 5. Sibling patches void verification in the shared working tree

Without worktrees, any patch in the session voids every earlier
verification, a parallel sibling's patch included, so items check again.
In worktree mode each item has its own tree, so this does not happen.

- **Phase 3:** consider worktrees as the default wherever the workspace is
  a git repository.

### 6. A changed event shape

`ItemWithdrawn` now carries a reason; it had no fields before. Events
written by earlier, unreleased Phase 2 builds do not read back. The
`phase-1-done` fixture is not affected, because it has no such events.
