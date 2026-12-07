# `next_reversible` doc omits `Converge`

- **Site** — `apps/golemd/src/foreman.rs:next_reversible`.
- **Missing knowledge** — The doc says a rollback never picks up a `Restart` or `Reload` step. A `Converge` step is also never picked up. The reason is different: golem does not undo a start, because the start restores the declared state and is not a new edit.
- **Why code cannot carry it** — The `Apply | Reverse` allow-list already excludes `Converge`. The code shows the exclusion. It cannot show why a start must not be reversed.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, "A converge never enters the applied fold or rollback".
