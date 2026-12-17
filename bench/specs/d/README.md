# Tier D: faults

Agents get the tier A specification unchanged (spec.md is a copy). The
benchmark puts a fault proxy in front of the model provider, which
injects, once each: a rate-limit error, a timeout, a malformed tool call,
a false "done" claim (task.complete with no evidence), and a conflicting
interface change proposal. The hidden tests are tier A's.

This file is for people reading the benchmark; it is not given to agents.
