# Comments still say the WAL never stores why a step failed

- **Site** — `apps/golemd/src/projection.rs:rebuild_report` (its doc comment) and `apps/golemd/src/foreman.rs`, the `NOTE` above `Foreman::hold_unit`.
- **Stale knowledge** — Both comments say the reason for a failed step lives only in memory. The `rebuild_report` doc also says a rebuilt failure has an empty message, the class is unknown, and `attempts` is a count of WAL rounds. That is no longer true. Each `Failed` WAL row now stores a `StepFailure`: its class, its round and its reason. The rebuilt report uses these for `class`, `attempts`, `message` and the glyph line. `details` is still not stored. Rows from before this change still use the old fallback.
- **Why code cannot carry it** — An agent may not edit comments. The text must be corrected by a person.
- **Source** — `.superpowers/sdd/2026-12-07-review-fixes/task-2-report.md` for `feat/image-version-ranges`.
