# Plan room test docs still describe their own wrapper types

- **Site** — `apps/golemd/src/foreman.rs` (the `#[cfg(test)]` module): the doc comments on `room_gated_on_latest_attempt`, `room_committing_a_revision_on_wal_read` and `room_committing_an_attempt_on_revision_read`.
- **Missing knowledge** — Each doc comment was written for a hand-made `PlanRoom` type. Those types are now one shared `golemd::testing::HookedPlanRoom` with a hook, and the functions return the room and a `Tripwire`. The first doc names `Self::arm`, which does not exist on a function. The tests arm the returned `Tripwire` instead.
- **Why code cannot carry it** — The function names say which read the hook fires on. They do not say why the test needs that read window, and that is what the doc comments explain.
- **Source** — `apps/golemd/src/testing.rs` (`HookedPlanRoom`, `Tripwire`).
