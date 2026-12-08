# `rebuild_report` doc says the per-glyph outcomes are exact

- **Site** — `apps/golemd/src/projection.rs:rebuild_report` (doc comment).
- **Missing knowledge** — The doc says that the per-glyph outcomes are exact. That is not fully true. A `Noop` op writes no WAL row, so the rebuilt report has no line for it, but the live report shows it as unchanged. A credited op reads as applied, because the credit facts live only in memory. The doc also does not say how the rebuilt report finds a unit rollback and a failure phase. A unit is rolled back when it has a `WalAction::Rollback` marker row or a `Reversed` row. A failure has phase `Reverse` when its op is a `Remove`, or when its failed row comes after the first of those rows. Otherwise its phase is `Enact`.
- **Why code cannot carry it** — `fail_phase` and `rollback_began` name the rules. No name can list which live facts the WAL does not keep, or say that the `Reversed` fallback is there for journals written before the marker existed.
- **Source** — `docs/adr/0033-async-apply-with-live-progress.md` §2 (the report is present once settled); `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Consequences.
