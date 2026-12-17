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

- **`checks`**: Commands that judge a patch before anyone reviews it.
  Each runs on every patch that changes a file with one of its
  extensions. A check with `{file}` in its arguments judges one file:
  `{file}` is replaced by a private copy of the proposed content. A check
  without `{file}` judges the whole project (`cargo check`,
  `tsc --noEmit`): it runs at the root of a private copy of the agent's
  working tree with the whole patch set applied. Build caches (`target`,
  `node_modules`) are linked into the copy, not copied. A failing check
  stops the patch; its output goes back to the agent.
- **`allowed_commands`**: Build and test commands that run without a
  review. Each entry is an exact argv; a final `"*"` allows any further
  arguments.
- **`max_patch_lines`**: The most changed lines one patch set may contain.
  The default is 400.
- **`network_commands`**: Commands that may reach the network, each an
  argv as in `allowed_commands`. Every other process an agent runs, and
  every check and gate, runs without the network: on macOS under
  `sandbox-exec`, on Linux under `bwrap --unshare-net`. Loopback and
  local sockets stay open, so a project's own test server works. Listing
  a command here only opens the network for it; who approves it does not
  change (a command that looks like network access still needs you). If
  the platform cannot isolate processes (no `bwrap` on Linux, another
  operating system), Voff says so at start and processes run with the
  network; network-looking commands still go to you.
- **`allowed_dependencies`**: Packages you allowed: a manifest change that
  only adds or changes these, from the registry and inside their version
  ranges, needs no approval. Each entry is
  `{"ecosystem": "npm" | "cargo" | "pypi", "name": "...", "version": "^4.18"}`;
  `version` is optional.

Checks run before the approval lock is taken, so a slow check does
not hold up other agents' approvals. Under the lock Voff only compares
the checked files and the project's check configuration (`Cargo.toml`,
`Cargo.lock`, `package.json`, its lockfiles, `tsconfig.json`,
`pyproject.toml`, `ruff.toml`, `setup.cfg` and the like) with what the
check saw; if any of them changed meanwhile, the check runs again.

No entry may be a shell. A malformed file stops Voff from starting, so
it never runs without the checks you wrote.

## The default policy

When setup finishes and the workspace has no `.voff/policy.json`, Voff
writes one for the languages it finds. It never changes an existing
file, so your edits stay. If no known language is found, Voff looks for
suggestions instead (below); if there are none either, nothing is written.

| Found | Checks | Allowed commands |
|---|---|---|
| `Cargo.toml` | `cargo check --quiet --all-targets` on `.rs` | `cargo check *`, `cargo test *` |
| `tsconfig.json` | `npx --no-install tsc --noEmit` on `.ts`, `.tsx`, `.mts`, `.cts`; `node --check` on `.js`, `.mjs`, `.cjs` | `npx --no-install tsc --noEmit` |
| `package.json` | `node --check` on `.js`, `.mjs`, `.cjs` | `npm test` |
| `pyproject.toml`, `requirements.txt` or `setup.py` | `ruff check` if ruff is configured, else `python3 -m py_compile`, on `.py` | `python3 -m pytest *` |
| `go.mod` | `go vet ./...` and `go build ./...` on `.go` | `go vet *`, `go build *`, `go test *` |
| `pom.xml` (Java, Kotlin) | `mvn --offline --quiet compile` on `.java`, `.kt`, `.kts` | `mvn --offline --quiet compile`, `mvn --offline --quiet test *` |
| `build.gradle(.kts)` or `settings.gradle(.kts)` | `gradle --offline --quiet classes` on `.java`, `.kt`, `.kts` | `gradle --offline --quiet classes`, `gradle --offline --quiet test *` |
| `pubspec.yaml` (Dart) | `dart analyze` on `.dart` | `dart analyze`, `dart test *` |
| `pubspec.yaml` with Flutter | `flutter analyze --no-pub` on `.dart` | `flutter analyze --no-pub`, `flutter test --no-pub *` |
| a `.csproj`, `.fsproj` or `.sln` (C#, F#) | `dotnet build --no-restore --nologo` on `.cs`, `.fs` | `dotnet build --no-restore *`, `dotnet test --no-restore *` |
| `Package.swift` | `swift build --disable-automatic-resolution` on `.swift` | `swift build …`, `swift test …` with the same flag |
| `composer.json` or a `.php` file | `php -l` on `.php` | `composer test` (with `composer.json`) |
| `Gemfile`, `Rakefile` or a `.gemspec` | `ruby -c` on `.rb` | `bundle exec rake *` |
| `CMakeLists.txt` (C, C++) | `cmake -S . -B .voff-cmake-check` (configure) on `.c`, `.h`, `.cc`, `.cpp`, `.cxx`, `.hh`, `.hpp`, `.hxx`, `.cmake` | `cmake -S . -B build`, `cmake --build build *`, `ctest --test-dir build *` |

`cargo check` and `tsc --noEmit` judge the whole project, so they run
in a private copy of the working tree with the patch applied. A Rust or
TypeScript patch that passes them is approved without the Team Lead; one
that does not compile never reaches a reviewer. They stay allowed
commands too, so an agent can run them after its patch.

A check is added only when its program is installed. A missing program
would fail every patch it covers.

Allowed commands run without a review, so the defaults stay offline where
the tool allows it (`--offline`, `--no-restore`, `--no-pub`,
`--disable-automatic-resolution`). `go build` may still download modules
that are not in the module cache; remove it from the list if that matters
for your project. A CMake project is only configured by the check:
compiling needs your own build directory, which you run.

### Suggestions for other languages

For a language Voff has no defaults for, it reads the project's own files
for build and test commands: Makefile targets named `build`, `test`,
`check`, `lint`, `compile` or `verify`, `package.json` scripts with those
names, and plain `run:` or `script:` steps of `.github/workflows/*` and
`.gitlab-ci.yml` that name one of them. A step with shell syntax, a
variable or a quote is skipped.

They are written to `suggested_commands`, with where each was found. A
suggestion is not allowed: proposed by an agent, it goes to review like any
other command. You allow one by moving its `argv` to `allowed_commands`.
`.voff` is a sensitive path, so no model can read or change the file, and
no model can allow a command.

## Who approves what

Each proposed action goes through a fixed rule table. The first matching
rule wins.

| Action | Approved by |
| --- | --- |
| Writes outside the workspace, secrets, dependency changes, network access, deletion, unreadable or unknown actions | **A person, always** |
| Setting up a repository, delivering to your branch | **A person, always** |
| A plan amendment that removes or changes a gate check of a milestone that has started | **A person, always** |
| Reads, plans and delegation | Automatic |
| A patch whose **every** file is covered by a check, which it passed | Automatic |
| A command on `allowed_commands` | Automatic |
| A root's acceptance of work it delegated entirely, each part already reviewed, checked by Voff against the root's criteria, its milestone gates and the delegated evidence | Automatic |
| `task.complete`, reviewed with its full diff and evidence | Team Lead |
| A patch with any file no check covers | Team Lead |
| A command not on `allowed_commands` | Team Lead |

Person-only rules come before every automatic rule. Allow-listing a
command or passing a check never lifts them.

### A root is accepted, not assembled

A root is never completed by joining its items' summaries. When its work
is done, the Team Lead gets an acceptance turn and completes the root
against the root's own criteria, citing the delegated work's test
reports. Voff refuses it while any milestone's gate has not passed, and
its own messages to the Lead are not evidence. When the root's work was
all delegated, each part was reviewed on its own, so the acceptance is
not reviewed again by the Lead that wrote it; if the Lead also changed
files itself, it is.

### Plan checks come from the allow-list

The checks of a plan's items and the gate checks of its milestones must
each be on `allowed_commands`; a plan or amendment with any other command
is rejected, so a plan cannot make Voff run a command the project did
not allow. Once a milestone has started, an amendment may add gate
checks on its own, but removing or changing one waits for a person.

### Patches no check covers go to the Team Lead

Only a patch whose every file is covered by a check is approved
automatically. Ownership and size limits alone are not enough: they say
where a change goes and how big it is, not whether it is valid. A patch
with a file no check covers has not passed any check of its own, so the
Team Lead reviews it.

Without a policy file there are no checks, so the Team Lead reviews every
patch, as before policies existed.

## Unanswered questions

A work item can ask a blocking question and wait for the answer. If no
one answers it in time, Voff hands it on instead of leaving the item
waiting:

1. To the Planner of whoever holds it. The Planner answers from its
   brief, the plan's contracts and earlier decisions. If it cannot answer
   for certain, it makes a reversible assumption with its reason. The
   root's acceptance lists every assumption, and you can reject one from
   the task (`p`). Rejecting it makes the work that relied on it verify
   again.
2. If the top Planner does not answer either, it is asked again, once per
   hand-on.
3. Only after the hand-ons are used up is a person asked, as a last
   resort.

Two things skip the wait:

- **Questions only a person may answer.** These are questions about
  deletion, network access, dependency changes, secrets, deploys, writes
  outside the workspace or irreversible changes. They go to a person at
  once, and no agent may answer or assume them. You answer from the task
  (`m`).
- **Deadlocks.** A question that closes a cycle of items waiting on each
  other goes to the Planner at once.

`questions` sets the wait before each hand-on and the number of hand-ons:

```json
{
  "questions": { "timeout_seconds": 600, "handoffs": 2 }
}
```

The defaults are 600 seconds and 2 hand-ons; either key may be left out.
`timeout_seconds` is at most 86400 (one day). `handoffs` is at most 10;
with 0, a person is asked at the first timeout.
