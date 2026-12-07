# `unit_schedule` puts the restart after the service step

- **Site** — `apps/golemd/src/foreman.rs:unit_schedule` and `DeclaredRestart::runs_after`.
- **Missing knowledge** — Why the restart runs after the service step and not right after the file. Before the service step, a fresh install fails with "Unit not found". After it, the ADR 0057 verbs still make sure that the new contents run.
- **Why code cannot carry it** — `runs_after` names the position, not the reason.
- **Source** — `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Decision.
