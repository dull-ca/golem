# `enact_unit` note gives the old size of the step-ord block

- **Site** — `apps/golemd/src/foreman.rs:Foreman::enact_unit` (the NOTE above the `fetch_add`).
- **Missing knowledge** — The note says that each unit reserves `ops.len()` step ords. A unit now reserves `ops.len() + 2 * restarts`: one ord for each in-unit restart and one for each restart onto the restored file. The note is stale.
- **Why code cannot carry it** — The note holds the reason why the blocks must not overlap. The new size is visible in the code, but the note still states the old size.
- **Source** — `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Decision.
