# The step failure record and the planroom migration have no explanation

- **Site** — `apps/golemd/src/journal.rs:WalStep::failure`, `StepFailure` and `StepFailureClass`; `apps/golemd/src/planroom.rs:SqlitePlanRoom` (its doc comment), `add_wal_step_failure_column` and the `failure` read in `row_to_wal_step`.
- **Missing knowledge** —
  - `failure` is present on a `Failed` row and absent on every other row. The plan room refuses a row that breaks this rule.
  - Rows written before the column existed read as `None`.
  - `StepFailureClass` records how the failure ended, not only what the reconciler said:
    - `Transient` means the reconciler said a retry could help. The last `Transient` row of a step that is still failing means the round loop stopped at a limit. The report shows `retries-exhausted`. The stored token is not `retryable`, because the report uses `retryable` for a held unit.
    - `Held` means the unit was not run because its image range did not resolve. The report shows `retryable`.
    - An end-of-apply reload or restart and a restart onto the restored config are not retried, so they are stored as `Fatal`.
  - `round` is the round of that row. For a retryable failure it is the report's `attempts`.
  - The class is stored as a serde token inside the JSON `failure` column. Renaming a variant breaks rows already written.
  - A `failure` value that does not decode reads as `None`, like `unit_path`. It is a report label, and it must never make the WAL unreadable for recovery or rollback (ADR 0031 §6).
  - `add_wal_step_failure_column` runs its check and its `ALTER TABLE` in one `BEGIN IMMEDIATE` transaction, so two processes that open the same database cannot both add the column.
  - The `SqlitePlanRoom` doc says `CREATE TABLE IF NOT EXISTS` makes reopening an older database a no-op. That is now incomplete: `add_wal_step_failure_column` adds the `failure` column to an older `wal_step` table with `ALTER TABLE`.
- **Why code cannot carry it** — The names say what the types are. They do not say why `Transient` maps to `retries-exhausted`, why a bad `failure` value is ignored, or why the migration takes a write lock. They do not say why reload failures are stored as `Fatal`, or that a rename breaks old rows.
- **Source** — `.superpowers/sdd/2026-12-07-review-fixes/task-2-report.md` for `feat/image-version-ranges`.
