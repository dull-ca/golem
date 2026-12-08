# The `plan_report` module doc omits the diff layer

- **Site** — `apps/golemd/src/plan_report.rs`: the module doc comment, and the `diff` field of `PlannedOp`.
- **Missing knowledge** — The module doc lists the `--against-host` layer as the only optional layer of the response. `PlannedOp` now carries an optional `diff`, omitted unless the request asked for it, so that a plain plan stays byte-identical. The `observed` field has a comment that states this rule. The `diff` field has none.
- **Why code cannot carry it** — `skip_serializing_if` shows that the field is omitted. It does not show that the omission is a compatibility promise to older clients.
- **Source** — `docs/adr/0066-plan-diff-shows-file-contents-against-what-golem-last-applied.md`, Decision, "The wire change is additive".
