# `group_units` doc special-cases only restart and reload rows

- **Site** — `apps/golemd/src/projection.rs:group_units`.
- **Missing knowledge** — The doc says that restart and reload rows carry a `GlyphOp::Noop`, so their verb comes from the row's `WalAction` and not from its op. It names only restart and reload. A converge row also carries a `Noop` op, and its verb must read `start`/`applied` (or `failed`), never `noop`/`unchanged`. A converge row belongs to the leaf unit that declares the service, not to the synthetic `<reloads>` group. A reader who trusts the doc does not know that converge rows take the same `WalAction` path.
- **Why code cannot carry it** — `action_tag` and `glyph_action` show the mapping. The doc presents restart and reload as the only exceptions, and the code cannot say that the list must stay in step with every non-apply `WalAction`.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, Decision. See also `docs/adr/0036-plan-verb-and-unit-notifies-reload.md`.
