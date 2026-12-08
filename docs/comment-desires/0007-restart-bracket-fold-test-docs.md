# `restart_bracket_fold` test docs predate the in-unit restart

- **Site** — `apps/golemd/src/testing.rs`: the `MemoryHost` doc comment (it moved there from the `RestartHost` fake in `apps/golemd/tests/restart_bracket_fold.rs`). `apps/golemd/tests/restart_bracket_fold.rs`: the doc comment on `dropping_a_restarted_service_reverses_with_the_real_inverse`.
- **Missing knowledge** — The `MemoryHost` doc does not say that the fake now restores a file on reverse, records the files at each restart, and can fail or crash a restart while a file holds a given text. The doc also does not say that the fake stops and starts units, fails a start on request while a file holds a given text, refuses a line that is not resolved, observes files, and fails a reverse on request. The test doc says that the config change fires a propagate restart. The leaf declares the unit, so the restart is now an in-unit restart, not a propagate restart.
- **Why code cannot carry it** — The method names show each ability of the fake. The doc comments state a closed description, and the description is now wrong.
- **Source** — `docs/adr/0063-a-declared-unit-restarts-inside-its-units-failure-domain.md`, Decision.
