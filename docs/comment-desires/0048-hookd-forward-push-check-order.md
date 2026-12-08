# `forward_push` check order is undocumented

- **Site** — `apps/golem-hookd/src/lib.rs:forward_push`.
- **Missing knowledge** — The order is: hook name, then the client's block and token bucket, then an in-flight slot, then the forward. A push that the client checks refuse never takes an in-flight slot or an upstream connection. The rate and the block are per client; the in-flight cap is for all clients.
- **Why code cannot carry it** — The order is visible. The reason for it is not.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Consequences: "`golem-hookd` limits each client".
