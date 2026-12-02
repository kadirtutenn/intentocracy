# taskgraph suite

Fixture plans for the task-graph scheduler (`taskgraph::load_plan` + `run_to_idle`), run by `evalkit::run("taskgraph", ..)`.
Shapes follow public multi-step benchmarks (SWE-bench Lite: localize/reproduce/patch; Terminal-Bench: build/test/serve; GAIA:
multi-hop lookups with a join). The plans are hand-written in those shapes; they are not the benchmarks' own data.

`cases.jsonl` line: `{id, source, task, plan:[{key, description, deps, scope, value, acceptance, verification}], fail:[keys that never
succeed], flaky:[keys that fail their first attempt], expect:{ran:[executed sequence incl. retries], by_state:{...}}}`.
Scores: dependency order, failure containment (nothing downstream of a BLOCKED step runs), retry recovery, pinned expectations.
