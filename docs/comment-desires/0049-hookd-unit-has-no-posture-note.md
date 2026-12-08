# `golem-hookd.service` has no posture note

- **Site** — `packaging/golem-hookd.service`.
- **Missing knowledge** — `golemd.service` explains its posture in a comment block. `golem-hookd.service` has none. A reader cannot learn from it why it listens on loopback only, that a TLS proxy must sit in front of it, and that it holds no credentials.
- **Why code cannot carry it** — Unit directives show the address, not the reason. Only a comment in the unit file reaches the operator who copies it.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Decision: "TLS terminates in front of `golem-hookd`"; `sites/website/src/content/docs/guides/deploy-by-push.mdx`.
