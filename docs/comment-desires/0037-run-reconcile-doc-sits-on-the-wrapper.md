# `run_reconcile` doc sits on the wrapper

- **Site** — `apps/golemd/src/foreman.rs:Foreman::run_reconcile` and `Foreman::run_reconcile_scoped`.
- **Missing knowledge** — The doc on `run_reconcile` describes the four phases and the worker pool. That body now lives in `run_reconcile_scoped`, which has no doc. `run_reconcile` only calls it with `ReconcileScope::All`. A reader of `run_reconcile_scoped` also cannot learn what `Units` changes: units outside the set are not diffed, vanished units are not removed, and `settle` keeps the cached scroll and its content id.
- **Why code cannot carry it** — The doc is stale by location, not by content. The phase order and the scope rules come from ADRs; the names `run_reconcile_scoped` and `ReconcileScope::Units` do not show that a scoped run never removes.
- **Source** — `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Decision, "A poll reconcile is scoped to the due units"; ADR 0034 §3.
