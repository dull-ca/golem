# `enact_one` doc says a `Noop` writes no step

- **Site** — `apps/golemd/src/foreman.rs:Foreman::enact_one`.
- **Missing knowledge** — The doc says a `Noop` touches nothing and writes no step. This is now wrong for a `systemdService` glyph. A `Noop` service is probed. If the unit is down, golem starts it and writes a `converge:<unit>` step with `Inverse::Nothing`. The prior `Done` and its inverse still stay the latest applied record for the glyph key, because the converge step uses a different key and action. A reader also does not learn that a converge does not fire `notifies` reloads.
- **Why code cannot carry it** — The match arm routes a `Noop` service to `enact_converge`, so the code shows the routing. It cannot show why the install inverse must stay the latest record, or why the start is never reversed. The stale sentence actively misleads.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, Decision and Consequences.
