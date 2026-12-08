# `Expr::Scroll` doc omits `poll`

- **Site** — `apps/emet/src/ast.rs:Expr::Scroll`.
- **Missing knowledge** — The doc shows the surface fields of a scroll literal and does not show `poll`. `poll` is optional, is an `Int` of seconds, must be at least 60, and cascades nearest-wins to the leaves below, as `policy` does.
- **Why code cannot carry it** — The field type is `Option<Box<Spanned<Expr>>>`, the same as `policy` and `notifies`. The type does not show the unit, the minimum, or the inheritance rule.
- **Source** — `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Decision.
