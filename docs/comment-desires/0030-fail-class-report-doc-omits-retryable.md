# `FailClassReport` doc omits `Retryable`

- **Site** — `apps/golemd/src/report.rs:FailClassReport` (doc comment).
- **Missing knowledge** — The doc names only `Fatal` and `RetriesExhausted`. The enum also has `Retryable`, serialized `retryable`. It marks a held unit whose range did not resolve. The unit did not give up; it waits for the next apply.
- **Why code cannot carry it** — The variant name does not say when golemd reports it.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Decision.
