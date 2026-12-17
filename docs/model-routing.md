# Model routing

Voff can send each model call to a model chosen for what the call is for.
Configure it in the workspace's `.voff/config.toml` (or `voff.toml`) with a
`[models]` table. Each entry names an agent from the `[[agent]]` list; the
call then uses that agent's provider and model, so no new credentials or
provider settings are needed.

```toml
[[agent]]
name = "Lead"
provider = "anthropic"
model = "claude-opus-5-5"

[[agent]]
name = "Builder"
provider = "anthropic"
model = "claude-sonnet-5-5"
reports_to = "Lead"

[[agent]]
name = "Helper"
provider = "anthropic"
model = "claude-haiku-5-5"
reports_to = "Lead"

[models]
strong = "Lead"
mid = "Builder"
small = "Helper"

# Optional: a role (an agent's name or role) that always uses one model.
[models.pin]
Builder = "Lead"

# Optional: a purpose on another tier than its default (planning,
# implementation, review, sensitive_review, condense, status).
[models.purpose]
planning = "mid"
```

## Which tier answers which call

| Call | Tier |
|---|---|
| Planner turns: planning, amending the plan, deciding after a milestone gate, accepting the root | strong |
| Implementation items | mid |
| LLM review of an action or a recovery | mid |
| LLM review of a patch to a security-sensitive path | strong |
| Condensing a transcript, status summaries | small |

A security-sensitive path is one with a component about authentication,
secrets, credentials, passwords, cryptography, tokens, permissions,
certificates or TLS, an `.env` file, a key or certificate file (`.pem`,
`.key`, `.p12`, `.pfx`, `.crt`, `.jks`), or a CI workflow under
`.github/workflows`.

Condensing shortens old tool results in place without a model. With
`condense_with_model = true` under `[models]` (off by default), it also asks
the small tier once, each time it condenses, for a summary of the entries it
shortened. The summary is kept in the first of those entries, marked as
model-written data, and the call is in the token ledger as `condense`. If
the call fails, condensing goes on without a summary. Status summaries are
still done without a model.

```toml
[models]
small = "Helper"
condense_with_model = true
```

## Fallbacks and pins

- A pinned role keeps its model whatever the call, including the stronger
  model step of the escalation ladder.
- A missing tier falls back to the nearest configured one: strong → mid →
  small, mid → strong → small, small → mid → strong. With a single tier
  configured, every call uses that model.
- Without a `[models]` table, every agent uses its own provider and model.
- A tier or pin that names an unknown agent is a configuration error; so
  is an unknown purpose or tier under `[models.purpose]`.

## The stronger model step

The escalation ladder's first step moves a failing task to the strong
tier. An item is moved from its implementation tier; a root task's Planner
from its planning tier. When the task already runs on the strongest
configured model (planning is on the strong tier by default), or its role
is pinned, the step is skipped with that reason and the next one is taken.
A root task then continues in a new session that starts from a short
handoff instead of its transcript, and only after that a person decides.
