# `LeafUnit` doc omits `poll_secs`

- **Site** — `libs/scroll-format/src/scroll.rs:LeafUnit` and `Scroll::leaf_units`.
- **Missing knowledge** — The doc lists the fields of a leaf unit and does not list `poll_secs`. `poll_secs` arrives resolved (nearest wins), but `policy_chain` arrives unresolved. The doc explains why `policy_chain` is unresolved: the consumer adds a `golemd.toml` fallback. `poll_secs` has no fallback, so it is resolved here.
- **Why code cannot carry it** — The two fields use the same nearest-wins rule but have different shapes. Without the reason, a reader can think one of the two shapes is a mistake.
- **Source** — `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Decision; `docs/adr/0031-recursive-scroll-grouping-and-failure-isolation.md`.
