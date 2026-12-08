# `WalAction::Rollback` is a marker, and nothing says so

- **Site** — `apps/golemd/src/journal.rs:WalAction::Rollback`, and `apps/golemd/src/foreman.rs:Foreman::journal_rollback_decision`.
- **Missing knowledge** — A `Rollback` row records that golemd decided to roll one leaf unit back (`on_exhaust = rollback`). golemd writes it once, as `Done`, before `rollback_unit`, and never writes an `Intended` row for it. So recovery never runs it again, and rollback never reverses it. Its key is `rollback:<unit path>`, so it never becomes the latest row for a real glyph key in `wal::applied_outcomes`. Its op is the op that caused the rollback, and only for the record. It exists because a rollback with no step to reverse leaves no other row, and the rebuilt report needs it to show the unit as rolled back.
- **Why code cannot carry it** — The variant name says what was decided. It cannot say which folds must skip the row, why the key must differ from every glyph key, or why the row has no `Intended` row.
- **Source** — `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Consequences; `docs/adr/0020-write-ahead-reconcile-log.md` §1.
