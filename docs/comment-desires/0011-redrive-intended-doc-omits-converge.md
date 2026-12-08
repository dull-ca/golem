# `redrive_intended` doc omits `Converge`

- **Site** — `apps/golemd/src/foreman.rs:Foreman::redrive_intended`.
- **Missing knowledge** — The doc lists how recovery re-runs `apply`, `reverse`, and `Restart` steps. It does not say that recovery re-runs an orphan `Intended` converge step through `converge_service`. It also does not say why this is safe: the converge probes first and is idempotent, so the re-run is correct whether or not the first start took effect.
- **Why code cannot carry it** — The `WalAction::Converge` arm shows that the call happens. It cannot show the crash window it covers: golem writes the converge `Intended` row after the probe, not before the reconciler call as ADR 0020 does for other steps.
- **Source** — `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`, "golem probes first and writes rows only for a start"; `docs/adr/0020-write-ahead-reconcile-log.md` §3.
