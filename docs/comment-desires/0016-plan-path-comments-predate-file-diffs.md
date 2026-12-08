# Plan path comments in the foreman predate `--diff`

- **Site** — `apps/golemd/src/foreman.rs`: the doc comment on `plan_manifest_scoped`, the two `NOTE` comments inside `plan_manifest_showing` about `JournalOnly`, and the doc comment on `observe_against_host`.
- **Missing knowledge** — The comments say that `JournalOnly` takes no snapshot, reads nothing on the host, and never calls `observe`. With `FileDiffs::Shown`, a `JournalOnly` plan takes both snapshots and calls `observe` once for the hand-edit probes. The `plan_manifest_scoped` comment describes the body that now lives in `plan_manifest_showing`. The `observe_against_host` comment calls it the half of the `JournalAndHost` arm. It now brackets any probe closure, and the diff arm uses it too.
- **Why code cannot carry it** — The names `FileDiffs`, `reads_the_host`, and `hand_edit_probes` show the new branch. The comments make closed claims about the old branches, and those claims are now wrong.
- **Source** — `docs/adr/0066-plan-diff-shows-file-contents-against-what-golem-last-applied.md`, Decision.
