# `poll_tick` keeps units due on a busy host without a reason

- **Site** — `apps/golemd/src/foreman.rs:Foreman::poll_tick`.
- **Missing knowledge** — When the host is busy, the gate refuses, or the plan fails or panics, the tick calls `return_unpolled` and does not mark the units polled. The units and their requests stay due for the next tick. Only a quiet plan or an opened attempt marks them polled. A reader cannot tell that this is the rule, not an accident of the error paths.
- **Why code cannot carry it** — The rule is spread over four match arms. The names `mark_polled` and `return_unpolled` show what each arm does, not why a skipped tick must not reset the interval.
- **Source** — `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Decision: "The units stay due for the next tick" and "A plan that panics keeps the units due".
