# `enact_declared_restart` skips a failed service step

- **Site** — `apps/golemd/src/foreman.rs:Foreman::enact_declared_restart` (the guard on a failed service step).
- **Missing knowledge** — The restart is skipped when the service step failed. If it ran, the same fault would be reported two times, and each retry round would make a second start attempt.
- **Why code cannot carry it** — The parameter name `service` shows the dependency, not the reason.
- **Source** — `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Decision.
