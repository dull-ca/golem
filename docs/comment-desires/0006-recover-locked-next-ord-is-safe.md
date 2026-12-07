# `recover_locked` takes the next ord without a reservation

- **Site** — `apps/golemd/src/foreman.rs:Foreman::recover_locked` (the `next_ord` computation).
- **Missing knowledge** — Why the ord after the highest ord of the attempt is safe in recovery but not in a live apply. Recovery has one thread, so no unit reserves ords at the same time.
- **Why code cannot carry it** — The name says what the value is, not why it is safe.
- **Source** — No ADR holds this fact. It follows from ADR 0034 §3 (each unit reserves a disjoint block of ords) and from recovery running before any apply.
