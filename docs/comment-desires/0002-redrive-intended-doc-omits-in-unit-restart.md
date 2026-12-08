# `redrive_intended` doc omits the in-unit restart

- **Site** — `apps/golemd/src/foreman.rs:Foreman::redrive_intended` (doc comment).
- **Missing knowledge** — The doc says that an interrupted `Restart` runs again. An in-unit restart is now marked `Failed` and does not run again. Recovery rolls the attempt back and restarts the unit on the restored file. If recovery ran the restart first, the unit would start the bad contents. The doc is stale.
- **Why code cannot carry it** — `is_in_unit_restart` names the case. No name gives the reason to roll back instead of running the restart again.
- **Source** — `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Decision.
