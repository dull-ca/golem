# `flake.nix` says "four binaries"

- **Site** — `flake.nix`, the comment above `packages.default` / `golem-tools` ("leaves all four binaries under ./result/bin"), and the comment near line 72 ("rebuild the four binaries").
- **Missing knowledge** — `golem-tools` now holds five binaries. `golem-hookd` is the fifth.
- **Why code cannot carry it** — The count is in comment text. The `paths` list is correct; the comments state a wrong number.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Decision: "A separate forwarder, `golem-hookd`, is the public surface".
