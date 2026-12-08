# `open_poll_attempt` checks the content id again without a reason

- **Site** — `apps/golemd/src/foreman.rs:Foreman::open_poll_attempt`.
- **Missing knowledge** — Under the write lock, the gate checks that the cached content id is the one the plan used. If an apply settled between the plan and the gate, the poll would run against the old cached scroll and partly revert that apply. The check makes the tick skip instead.
- **Why code cannot carry it** — The parameter name `planned_against` shows what is compared, not the race it closes. The race needs an apply on another thread, which the method body does not show.
- **Source** — `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Decision, "One attempt runs at a time per host".
