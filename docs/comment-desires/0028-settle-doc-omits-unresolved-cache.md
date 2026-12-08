# `settle` doc omits that the cache keeps the unresolved scroll

- **Site** — `apps/golemd/src/foreman.rs:Foreman::settle`.
- **Missing knowledge** — `settle` receives the original `SelectedScroll`, with its `Resolve` chunks, and not the resolved scroll. This is deliberate. The next reconcile of the stored scroll resolves again and can find a newer tag. The WAL outcomes hold the resolved content ids.
- **Why code cannot carry it** — The argument type is the same for a resolved and an unresolved scroll. A reader can pass the resolved scroll and break re-resolution with no type error.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Decision.
