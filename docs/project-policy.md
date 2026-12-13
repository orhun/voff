# Project policy

Voff reads the project's policy from `.voff/policy.json` in the
workspace. You own this file. `.voff` is a protected path, so agents can
neither read nor change it, and nothing in it comes from a model.

## What the file controls

```json
{
  "checks": [
    {"extensions": ["js"], "program": "node", "args": ["--check", "{file}"]}
  ],
  "allowed_commands": [["node", "app.js"], ["cargo", "test", "*"]],
  "max_patch_lines": 400
}
```

- **`checks`**: Parse or lint commands. Each runs on every proposed file
  with one of its extensions, before anyone reviews the patch. `{file}`
  is replaced by a private copy of the proposed content. A failing check
  stops the patch; its output goes back to the agent.
- **`allowed_commands`**: Build and test commands that run without a
  review. Each entry is an exact argv; a final `"*"` allows any further
  arguments.
- **`max_patch_lines`**: The most changed lines one patch set may contain.
  The default is 400.

Checks run before the approval lock is taken, so a slow check does
not hold up other agents' approvals. Under the lock Voff only compares
the checked files with the workspace; if one changed meanwhile, the
check runs again.

No entry may be a shell. A malformed file stops Voff from starting, so
it never runs without the checks you wrote.

## The default policy

When setup finishes and the workspace has no `.voff/policy.json`, Voff
writes one for the languages it finds. It never changes an existing
file, so your edits stay. If no known language is found, nothing is
written.

| Found | Checks | Allowed commands |
|---|---|---|
| `Cargo.toml` | none | `cargo check *`, `cargo test *` |
| `tsconfig.json` | `node --check` on `.js`, `.mjs`, `.cjs` | `npx --no-install tsc --noEmit` |
| `package.json` | `node --check` on `.js`, `.mjs`, `.cjs` | `npm test` |
| `pyproject.toml`, `requirements.txt` or `setup.py` | `ruff check` if ruff is configured, else `python3 -m py_compile`, on `.py` | `python3 -m pytest *` |

A check runs on a private copy of one proposed file, before the patch
is applied. `cargo check` and `tsc --noEmit` judge the whole project,
so they cannot see a patch that is not applied yet. They are allowed
commands instead: an agent runs them after its patch is applied,
without a review. Rust and TypeScript patches therefore go to the Team
Lead.

A check is added only when its program is installed. A missing program
would fail every patch it covers.

## Who approves what

Each proposed action goes through a fixed rule table. The first matching
rule wins.

| Action | Approved by |
| --- | --- |
| Writes outside the workspace, secrets, dependency changes, network access, deletion, unreadable or unknown actions | **A person, always** |
| Reads, plans and delegation | Automatic |
| A patch whose **every** file is covered by a check, which it passed | Automatic |
| A command on `allowed_commands` | Automatic |
| `task.complete`, reviewed with its full diff and evidence | Team Lead |
| A patch with any file no check covers | Team Lead |
| A command not on `allowed_commands` | Team Lead |

Person-only rules come before every automatic rule. Allow-listing a
command or passing a check never lifts them.

### Patches no check covers go to the Team Lead

Only a patch whose every file is covered by a check is approved
automatically. Ownership and size limits alone are not enough: they say
where a change goes and how big it is, not whether it is valid. A patch
with a file no check covers has not passed any check of its own, so the
Team Lead reviews it.

Without a policy file there are no checks, so the Team Lead reviews every
patch, as before policies existed.
