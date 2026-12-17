# Prompt caching through the Claude CLI

Phase 5, item B6. Question: can the Claude CLI provider keep a session or a
process between turns so the provider's prompt cache is used? This note was
written from the code and the CLI's `--help` (Claude Code 2.1.334). No
provider calls were made for it.

## How a call works today

Each model call starts a new `claude -p` process in a new, empty temporary
directory, with `--no-session-persistence`. The whole Voff request (system
message, transcript, tool list) is written to stdin as one JSON text, so the
CLI sees it as one user message after its own system prompt.

The provider's cache matches a request prefix at block boundaries. That
gives three parts to look at:

1. The CLI's own system prompt.
2. Voff's static instructions at the start of the user message.
3. The rest of the transcript.

## What the trial runs show

The Part A trial runs (`bench/results/`) did read from the cache, but only a
small share:

| Run | Input tokens | Cached input |
|---|---|---|
| single, 2nd run | 60,988 | 10,520 (17%) |
| team, 2nd run | 144,167 | 23,190 (16%) |

## Finding 1: the CLI's system prompt changed on every call

By default the CLI puts per-machine sections in its system prompt: the
working directory, environment information and git status. Voff runs every
call in a new temporary directory, so this text was different on every
call. Nothing after the first such section could be read from the cache.

The CLI has a flag for this: `--exclude-dynamic-system-prompt-sections`. It
moves those sections into the first user message.

**Implemented.** Voff now passes the flag whenever the installed CLI's
`--help` offers it, and works as before with a CLI that doesn't. Test:
`the_claude_cli_keeps_its_system_prompt_the_same_on_every_call`. It fails
when the flag is dropped, and when the flag is sent without checking the
help.

**Not measured.** Showing how much cache reuse this gives takes real calls.
Those wait for budget approval.

## Finding 2: a session kept between turns does not fit Voff

The transcript (part 3) would only be cached if earlier turns arrived as
separate messages. Two CLI mechanisms could do that. Neither fits:

- **`--resume <session-id>`** needs session persistence. The CLI would then
  write every prompt to its own store on disk (under `~/.claude/projects`).
  Voff turns that off on purpose (`--no-session-persistence`), because
  prompts can contain workspace content. Turning it on would widen where
  data is kept, which is not allowed without the user deciding to.
- **One long-lived process per task** (`--input-format stream-json`, with
  each turn sent as a new user message) conflicts with Voff in three ways:
  - `--json-schema` is fixed when the process starts. Voff's output schema
    lists the tools offered on that turn, and those change from turn to
    turn (role tool sets, Phase 4 A2).
  - Condensing rewrites earlier entries in place. A process that holds the
    old history would keep sending them unchanged.
  - Restart recovery rebuilds a session from SQLite. A process's memory does
    not survive a restart.

  It could only work with one schema for all turns, and a new process after
  every condensing and every restart. That is a larger change than B6, so
  it was not made.

## Not done

**`--system-prompt` (replacing the CLI's own system prompt).** This would
cut the extra tokens the CLI adds to every call: the real-provider
measurement in Phase 4 sent about 3 times the scripted estimate. But it
changes the instructions the model works under, so it is a separate
decision.

## Measurement needed (not run)

This would show whether Finding 1 pays off:

1. Two runs of tier A, single agent, one with the flag and one without.
2. Compare `cached_input / input` between them.

Spend at the measured tier A single-agent size is about 75k tokens a run,
150k for both. That is more than the 99,704 trial tokens left.

A smaller probe would use three calls of about 10k input tokens each, with
the flag on and off: about 60k tokens.
