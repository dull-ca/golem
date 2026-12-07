# `enact_or_credit` arm 1 says a `Noop` writes no WAL step

- **Site** — `apps/golemd/src/foreman.rs:Foreman::enact_or_credit`, arm 1 of the doc.
- **Missing knowledge** — Arm 1 says that the `Noop` arm of `enact_one` writes no WAL step, and that this keeps the prior inverse the latest record. The first half is now wrong for a `systemdService` glyph. A `Noop` service whose unit is down gets a `converge:<unit>` step with `Inverse::Nothing`. The argument still holds, but for a different reason: the converge step uses a different key and action, so it never enters the applied fold and never shadows the prior inverse. A reader also does not learn that a service is converged once per apply, even when more than one leaf unit declares it.
- **Why code cannot carry it** — The ordering of the arms shows the routing. It cannot show why a converge step is safe for the inverse-loss argument. The stale sentence states the wrong mechanism for a correctness claim.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, Decision. See also [0012](0012-enact-one-noop-doc-is-wrong.md).
