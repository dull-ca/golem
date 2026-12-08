# `run_reconcile` doc omits the resolve step and held units

- **Site** — `apps/golemd/src/foreman.rs:Foreman::run_reconcile`.
- **Missing knowledge** — The doc lists four phases. Before them, golemd now resolves image tags, outside the write lock. A unit that does not resolve is held: it gets no ops, writes an `Intended` and a `Failed` WAL row for each glyph, and reports `Partial`. Vanished removes and config propagation run on the resolved scroll.
- **Why code cannot carry it** — The order of the calls shows the resolve step. It cannot say why resolution must run before the lock, or why a held unit writes a WAL pair and not a single `Failed` row.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Decision and Consequences.
