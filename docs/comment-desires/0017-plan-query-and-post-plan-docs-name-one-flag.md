# Plan request docs name only `against_host`

- **Site** — `apps/golemd/src/http.rs`: the doc comment on `PlanQuery`. `apps/golemctl/src/conn.rs`: the doc comment on `Conn::post_plan`.
- **Missing knowledge** — Both comments describe `?against_host=true` as the only option of a plan request. The request now also takes `?diff=true`. The `post_plan` comment names a parameter `against_host`, which is now the field of `PlanAsk`. A reader does not learn that `?diff=true` also reads the host and can get `409`.
- **Why code cannot carry it** — The field `diff` and the type `PlanAsk` name the option. That a diff plan reads the host, and why, comes from ADR 0066.
- **Source** — `docs/adr/0066-plan-diff-shows-file-contents-against-what-golem-last-applied.md`, Decision.
