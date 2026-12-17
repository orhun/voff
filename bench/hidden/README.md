# Hidden acceptance tests

These tests decide whether a benchmark run delivered its specification
(`bench/specs/<tier>/spec.md`). They are never copied into a run's
workspace, and no agent is told where they are. `voff bench` runs them
from here, against the workspace, only after the run has finished.

- `lib.mjs`: shared helpers. The tests start the project with
  `node server.js` (PORT and DATABASE_PATH set) and talk to it over HTTP.
- `<tier>/*.test.mjs`: the tests. Tier D uses tier A's.
- `<tier>/expected.json`: how many tests the tier has. A test that does not
  run (for example because the server never starts) counts as failed.
- `<tier>/reference/`: an implementation that passes every test, to show
  the tests can be passed. It is not given to agents either.

Check a tier against its reference:

    WORKSPACE=$PWD/bench/hidden/a/reference node --test bench/hidden/a/*.test.mjs

These files were committed before any benchmark run, so they were not
tuned to its results.
