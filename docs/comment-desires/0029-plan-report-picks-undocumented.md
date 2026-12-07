# `PlanReport.picks` and `unresolved` have no docs

- **Site** — `apps/golemd/src/plan_report.rs:PlanReport` (fields `picks` and `unresolved`).
- **Missing knowledge** — `picks` lists each image, range, and chosen tag. `unresolved` lists each held unit with its reason. Both are left out of the JSON when empty, so a plan without ranges serializes as before. `golemctl` reads both with `serde(default)`. The `reality` field next to them has a doc that explains its absence rule; these two do not.
- **Why code cannot carry it** — `skip_serializing_if` shows the rule. It cannot say that the rule keeps the wire compatible with older clients.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Decision.
