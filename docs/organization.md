# Dynamic organization

The team grows and shrinks with the project. The user's own team, as
onboarding configured it, always comes first; voff creates agents only for
capabilities the team lacks, and retires them when their milestone is over.

## Items name capabilities

A plan item may name its agent, or leave the choice to voff with
`"target_agent": "auto"`. Either way it may list the capabilities it needs:

```json
{"target_agent": "auto", "objective": "schema", "owned_paths": ["db"],
 "acceptance_criteria": ["schema written"], "capabilities": ["database"]}
```

An agent has a capability when it is one of its tools (`file.patch`), a
word of its role (`Backend developer` has `backend`) or a word of its name
(`Backend Agent` has `backend`). A named agent that lacks a listed
capability is refused when the plan is checked; so is an `auto` item that
neither the team nor any capability template could ever take.

## Who takes an item

An `auto` item gets its agent when it becomes ready, in this order:

1. an agent of the user's team that has the capabilities, idle before busy,
   then the one with the fewest open items;
2. an idle agent voff created earlier that has them;
3. a new agent from a capability template, while fewer agents than the
   limit are at work;
4. a busy agent voff created that has them, after its current work.

The `ItemAssigned` event records the choice and its reason;
`AgentSpawned` records an agent voff created and the capability it was
created for.

## Templates

A template is a role prompt, tools and a model tier. The defaults are
`implementation`, `backend`, `frontend`, `database`, `testing` and
`documentation`: each may read, patch and test inside its item's paths, and
none may delegate. A created agent uses its template's tier when model tiers
are configured (see [model-routing.md](model-routing.md)), else its
Planner's provider and model.

## Limits and retirement

At most `max_agents` agents work at once (default 6): an agent is at work
while one of its items runs or waits on an approval or a message. Ready
work beyond the limit waits for the next wave. Set it in
`.voff/config.toml`:

```toml
[organization]
max_agents = 4
```

An agent voff created is retired (disabled, `AgentRetired`) once it is idle
and every milestone it worked in has finished. Agents of the user's team are
never retired.

## The escalation ladder

The ladder's "another agent" step uses the same choice, excluding the
item's current and earlier owners: the team first by capability and load,
then a new agent from a template. The step is skipped only when the limit
of agents at work stops a new one, and the skipped step records that reason.
Like every repair, the repair a ladder step starts waits for a recovery
review of its own.
