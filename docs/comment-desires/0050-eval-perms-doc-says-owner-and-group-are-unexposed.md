# The `perms_from_mode` doc says owner and group are not exposed

- **Site** — `apps/emet/src/eval.rs:perms_from_mode`, the doc comment above it.
- **Missing knowledge** — The doc says the surface constructors do not expose `owner` and `group`. This is now false. `file` and `directory` take optional `owner` and `group` string fields. `perms_from_mode` now receives both names. `symlink` still has neither field.
- **Why code cannot carry it** — The code is correct. The old comment is wrong. No agent may edit comment text.
- **Source** — `.superpowers/sdd/2026-12-07-golemusersd/task-1-report.md`.
