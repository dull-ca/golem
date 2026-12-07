# `plan_vanished_removes` doc omits the held-unit skip

- **Site** — `apps/golemd/src/foreman.rs:Foreman::plan_vanished_removes`.
- **Missing knowledge** — The function skips each `Remove` whose recorded `unit_path` belongs to a held unit. The reason is not obvious. A `lineInFile` key includes the line text. An unresolved line differs from the applied, resolved line, so without the skip the glyph shows as vanished and golem removes it.
- **Why code cannot carry it** — The `held` argument shows that a skip exists. It cannot show the `lineInFile` key case that makes the skip necessary.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Consequences.
