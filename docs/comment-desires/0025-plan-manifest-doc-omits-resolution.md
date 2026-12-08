# `plan_manifest` docs omit tag resolution

- **Site** — `apps/golemd/src/foreman.rs:Foreman::plan_manifest` and `Foreman::plan_manifest_scoped`.
- **Missing knowledge** — Both plan scopes now resolve `Resolve` chunks right after `select`. The `JournalOnly` plan does not read the host, but it does call the registry through skopeo. Held units are left out of the placed set, so they are never observed and never show as sealed. The report fills `picks` and `unresolved`. With `JournalAndHost`, a held unit forces `host_already_matches = false`.
- **Why code cannot carry it** — The docs describe the plan as pure reads of the journal and the host. They do not name the registry call, which is a network read and the only part of a journal-only plan that can be slow or fail.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Decision and Consequences.
