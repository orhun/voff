# Phase notes

Open items carried from one roadmap phase to the next. Each entry says what
falls short today and how the later phase is expected to close it.

## Carried from Phase 1 to Phase 2

### 1. Storage reads per model call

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

### 2. Rust and TypeScript patches go to the Lead

Prechecks run on a private copy of the single proposed file.
`cargo check` and `tsc --noEmit` check the whole project, so they cannot see
an unapplied patch. The default policy therefore lists them as allowed
commands rather than checks, and Rust or TypeScript patches fall outside
check coverage and go to the Lead (see `docs/project-policy.md`).

- **Phase 2:** apply the patch inside an isolated worktree, run
  `cargo check` or `tsc --noEmit` there, and use the result as the
  deterministic check.

### 3. The precheck digest ignores configuration files

Checks run outside the approval lock. Under the lock, only the digests of
the files a check examined are compared again. A check's verdict can also
depend on configuration files such as `ruff.toml`, `pyproject.toml`,
`tsconfig.json` or `Cargo.toml`. A change to one of those between the check
and the approval goes unnoticed, and the earlier verdict is reused.

- **Phase 2:** include each check's configuration files in the digest that
  is compared under the lock.

### 4. Codex and OpenAI do not report a context limit

The condense threshold comes from the context limit the provider reports
for the model. Anthropic and OpenRouter or Ollama report one. Codex and
OpenAI do not, so their sessions use the default window of 400,000
characters.

- **Phase 2:** obtain a context limit for these providers, for example from
  configuration or a known-model table.
