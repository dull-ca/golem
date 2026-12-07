# The `create_missing_components` and `write_file_atomic` docs omit ownership

- **Site** — `apps/golemd/src/reconcilers.rs:create_missing_components` and `apps/golemd/src/reconcilers.rs:write_file_atomic`, the doc comments above them.
- **Missing knowledge** — `create_missing_components` now gives each new directory the uid and gid of the nearest existing ancestor. It calls `chown` only when the owner differs. `write_file_atomic` now copies the existing target's uid or gid onto the temporary file for each owner or group the glyph leaves unset. It does this before the rename. `write_file_atomic`, `apply_symlink` and `append_line` now create parent directories through `create_missing_components`. The docs say none of this.
- **Why code cannot carry it** — The helper names say what each step does. They cannot say why: a root-run rewrite must not change the owner of a file the glyph does not own. The `create_missing_components` doc also says it only runs `mkdir`.
- **Source** — `.superpowers/sdd/2026-12-07-golem-usersd/task-2-report.md`.
