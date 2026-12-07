# `ReconcileReport` doc comment omits `picks`

- **Site** — `apps/golemd/src/report.rs:ReconcileReport`.
- **Missing knowledge** — The doc comment lists the revision, the outcome and the unit reports. It does not say that `picks` lists each image tag the attempt resolved, or that `picks` is left out of the output when empty.
- **Why code cannot carry it** — The field name `picks` does not say what is picked or from which range. `ImagePick` names the fields but not the report-level rule.
- **Source** — `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Consequences: "The report names the tag."
