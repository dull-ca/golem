# `reverse_target` doc omits `Converge`

- **Site** — `apps/golemd/src/foreman.rs:Foreman::reverse_target`.
- **Missing knowledge** — The doc says only the `Restart` arm is unreachable. The match arm now also covers `Reload` and `Converge`. A reader of the doc does not learn that a `Converge` step can never reach this function.
- **Why code cannot carry it** — The `unreachable!` message names all three actions. The doc above it names one, so the doc and the code disagree. The code holds the fact. The stale doc text is the defect.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, Decision.
