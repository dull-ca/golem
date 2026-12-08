# `WalAction` doc omits `Converge`

- **Site** — `apps/golemd/src/journal.rs:WalAction` (the doc comment above the enum).
- **Missing knowledge** — The doc names `Restart` and `Reload` as the only non-fold actions. It does not name `Converge`. A reader does not learn that a `Converge` step is also outside `wal::applied_outcomes` and outside rollback. A reader does not learn that the converge step is written only when golem starts a unit or the start fails. A reader does not learn that recovery re-runs an orphan `Intended` converge step.
- **Why code cannot carry it** — The variant name says what the step does. It cannot say which folds exclude it, or why the install inverse must stay the latest record for the unit. The existing comment is now stale, so it misleads more than no comment.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, Decision.
