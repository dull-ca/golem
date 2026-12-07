# `GlyphAction` doc lists the tags but omits `start`

- **Site** — `apps/golemd/src/report.rs:GlyphAction`.
- **Missing knowledge** — The doc lists the serialized tags that the fleet CLI matches on: `install`, `replace`, `remove`, `noop`, `restart`, and `reload`. It does not list `start`. A `start` line is a converge of a `Noop` `systemdService` glyph whose unit is down. Apply reports it, and `plan --against-host` predicts it. It is not a `GlyphOp`, and it is not an end-of-apply propagation step under `<reloads>`. A reader who trusts the list does not know that a CLI must also match `start`.
- **Why code cannot carry it** — The variant `Start` is in the enum, but the doc presents its list as complete. The code cannot say which consumers match on the tags or where a `start` line comes from. The stale list actively misleads.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, Decision.
