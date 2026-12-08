# planroom docs omit `pushed_versions`

- **Site** — `apps/golemd/src/planroom.rs`: the module doc, the `PlanRoom` trait doc, and the `SqlitePlanRoom` doc.
- **Missing knowledge** — The module doc says "Three tables". `pushed_versions` is a fourth. The trait doc groups the methods by table and omits `record_push` and `pushed_version`. The `SqlitePlanRoom` doc names only the ADR 0020 tables and `applied_state`. A reader also cannot learn that `pushed_versions`, unlike `applied_state`, is not a cache: it is the only durable copy of a pushed version, and nothing can rebuild it.
- **Why code cannot carry it** — The stale text is in existing doc comments. The table name and the upsert do not show that the row has no other source.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Decision: "The recorded version is durable. The queue is not."
