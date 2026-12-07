# `run_reconcile_guarded` doc names the wrong method

- **Site** — `apps/golemd/src/foreman.rs:Foreman::run_reconcile_guarded` and `Foreman::run_reconcile_contained`.
- **Missing knowledge** — The doc on `run_reconcile_guarded` describes `catch_unwind`, the ERROR event, and `recover`. That work now happens in `run_reconcile_contained`, which has no doc. `run_reconcile_guarded` only calls it with `ReconcileScope::All` and logs an error. The poll tick also calls `run_reconcile_contained`. The doc also says `run_reconcile` holds the write lock; the panic now unwinds out of `run_reconcile_scoped`.
- **Why code cannot carry it** — The behavior did not change; the text points to the wrong method. Why a panic must roll back the `Enacting` attempt comes from ADR 0020 §3 and ADR 0033 §1, not from the code.
- **Source** — ADR 0020 §3; ADR 0033 §1; `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Decision.
