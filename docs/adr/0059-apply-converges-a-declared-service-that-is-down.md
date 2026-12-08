# 0059 — Apply converges a declared service that is down

## Status

Accepted 2026-12-06 (decision by Dr. Dub). Closes the apply half of the open
question in
[ADR 0057](0057-clearing-a-latched-failure-before-starting-a-unit.md)'s
Consequences: "whether golem should look for latched units outside a
diff-driven op". [ADR 0058](0058-the-plan-reads-the-host-and-only-a-verdict-crosses-the-port.md)
answered it for reporting only. This ADR answers it for apply, and only for a
unit that a `systemdService` glyph declares. Extends
[ADR 0036](0036-plan-verb-and-unit-notifies-reload.md)'s rule that "an inactive
unit's desired state belongs to the `systemdService` glyph": the glyph now
enforces that state on a `Noop` too. Uses the step shape of
[ADR 0020](0020-write-ahead-reconcile-log.md) §5's restart bracket: a WAL step
with `Inverse::Nothing`, outside the applied fold and outside rollback. Leaves
the notify path and the restart bracket unchanged. Implementation lands on
`fix/converge-declared-services`: `Reconciler::converge_service` in
`apps/golemd/src/reconcilers.rs`, the `Noop` arm of `enact_one` in
`apps/golemd/src/foreman.rs`, and `WalAction::Converge` in
`apps/golemd/src/journal.rs`.

## Context

A `systemdService` glyph declares that a unit is enabled and started. golem
enforces that declaration only when the glyph's content id changes.

The diff produces a `Noop` when the content id did not move. The `Noop` arm of
`Foreman::enact_one` does nothing. No reconciler runs, and no probe asks
whether the unit is running. So a declared unit that stopped, crashed, or
latched `failed` stays down. Each later apply reports green.

Dr. Dub's case: an operator deploys v0.0.2 too soon, before its image is
built. The unit fails to come up. The apply should fail and roll back. If it
does not roll back for some reason, the unit stays down. The next apply sees
an unchanged scroll, produces a `Noop`, and does not try to start the unit.

Three facts are already in place.

- `apply_systemd` holds the full start sequence. It probes `is-enabled` and
  `is-active`. It returns early when both pass. Otherwise it clears a latched
  failure (ADR 0057), runs `daemon-reload`, and runs `enable --now`. For a
  generated unit, such as a quadlet, it falls back to `start`.
- `propagate_config` already journals steps that are not applies. A restart
  step has `WalAction::Restart` and `Inverse::Nothing`. `wal::applied_outcomes`
  folds only `Apply` steps, so a restart never marks a unit as applied and
  never enters rollback.
- `golemctl plan --against-host` already probes every declared unit,
  `Noop`s included (ADR 0058). It reports a unit that is not enabled and active
  as `Divergent`. The plan shows the problem. The apply does not fix it.

## Decision

**On apply, golem converges each `Noop` `systemdService` glyph.** It probes
the unit with `is-enabled` and `is-active`. When both pass, golem does nothing
more and writes no WAL step. When either fails, golem starts the unit with the
same sequence that `apply_systemd` uses:

1. Clear a latched failure with `reset-failed`, if `is-failed` reports one.
2. Run `daemon-reload`.
3. Run `enable --now`. For a generated unit, fall back to `start`.

The port method is `Reconciler::converge_service(unit, sink) ->
EnactResult<bool>`. It returns `true` when golem enabled or started something.
The trait default returns `Ok(false)`.

**A converge is a separate WAL step, not an apply.** The step has the action
`WalAction::Converge`, the key `converge:<unit>`, and the inverse
`Inverse::Nothing`.

**golem probes first and writes rows only for a start.** The reconciler call
probes the unit and, when needed, starts it. golem writes the WAL rows after
the call returns, and only when the call started something or failed:

- A healthy unit writes no row.
- A unit that golem started writes an `Intended` row and then a `Done` row.
- A failed start writes an `Intended` row and then a `Failed` row.

This differs from the ADR 0020 bracket, which writes `Intended` before the
reconciler call. The difference is safe. The step carries `Inverse::Nothing`,
and rollback never reverses a converge step, so no later decision depends on
the `Intended` row being written first. If golem crashes after it writes
`Intended` and before the terminal row, recovery finds an orphan `Intended`
row and re-runs the converge. The converge is idempotent, so the re-run is
correct whether or not the first start took effect. A crash before the
`Intended` row leaves no record. The next apply probes the unit again.

**A converge never enters the applied fold or rollback.** Two reasons:

- The install inverse must stay the latest record for the unit. The install
  recorded `prior_enabled` and `prior_active` from before golem touched the
  unit. A converge sees golem's own earlier state, not the host's original
  state. If a converge wrote an `Apply` row, a later removal would restore the
  wrong state. For example, it would leave enabled a unit that was disabled
  before golem.
- golem does not undo a start. A start restores the declared state. It is not
  a new edit to the host. `reverse` for the unit is still the install inverse.

**golem converges a service once per apply.** More than one leaf unit can
declare the same service. The first unit to reach the service converges it.
The other units write no step and report the service unchanged. Two reasons:

- The report stays stable. One start shows as one `start` line, not one line
  for each unit that declares the service.
- Leaf units run on a worker pool. Without the dedupe, two workers could start
  the same unit at the same time.

**A failed converge fails its leaf unit.** A failed start is
`EnactError::Retryable`. It goes through the normal retry budget and
`on_exhaust` path of the unit's policy (ADR 0029, ADR 0031). Sibling leaf
units are not affected. If `on_exhaust = rollback`, the rollback reverses the
other applied steps of that unit in this attempt. The converge step itself has
nothing to reverse.

**The scope is declared units only.** A converge reaches a unit only when a
`systemdService` glyph in the desired scroll names it. This is narrower than
ADR 0057, which reaches undeclared units on the restart and notify paths. The
notify path and the restart bracket keep their `try-` verbs for an inactive
unit.

**The plan predicts the start.** Under `golemctl plan --against-host`, a
`Noop` service shows a `start` line (`GlyphAction::Start`) when the host
reports the unit as not enabled, not active, or not loaded (`systemctl`
reports `not-found`). The apply tries to start the unit in all three cases, so
the plan predicts a start in all three cases. The journal-only plan cannot see
the host, so it still shows `Noop`.

**The plan footer counts a start as a change.** A start changes the host, so
a plan with only starts must not say "no changes". The footer adds the starts
to the change count and names them in the per-action list, for example
`1 change · 1 start`. The `summary` object in the plan response does not
gain a `start` field. `golemctl` counts the distinct `start` rows itself.

## Consequences

- A declared service that is down comes back on the next apply. The operator
  does not need to change the scroll or run `systemctl start` by hand.
- An operator who stops a declared service by hand loses that stop on the next
  apply. To keep a unit stopped, remove its `systemdService` glyph from the
  scroll. The declaration is the contract.
- An operator who leaves a declared unit latched `failed` on purpose loses
  that brake too. ADR 0057 accepted the same cost for the paths it governs.
- Each apply costs two read-only probes per declared service: `is-enabled` and
  `is-active`. The plan with `--against-host` already pays the same two probes.
- A healthy host writes no extra WAL rows. A converge row appears only when
  golem started something or a start failed.
- A unit that cannot start fails its leaf unit on every apply until the cause
  is fixed. This is correct: the apply now reports what the host shows.
- `reverse` stays exact. golem still undoes only the edits it recorded, and the
  install inverse stays the record for each unit.

## Open questions

- A converge runs for a `Noop` only during an apply. Nothing starts a unit
  between applies. A scheduled reconcile can call the same converge path, but
  that is a separate decision. Answered by
  [ADR 0061](0061-a-per-service-poll-reconciles-on-a-schedule.md).
- A unit that fails at once after `enable --now` can still pass the start.
  `systemctl` returns success when the start job completes, not when the
  service stays up. This ADR does not add a health check after the start.

## Alternatives considered

- **Leave a `Noop` alone and rely on the plan.** Rejected. The plan shows the
  problem, but the operator must still fix it by hand. golem exists to do that
  step.
- **Write the converge as an `Apply` step.** Rejected. It would replace the
  install inverse with one that records golem's own state. A later removal
  would then not restore the host's original state.
- **Turn a `Divergent` service into a `Replace` in the diff.** Rejected. The
  diff is a pure fold over content ids (ADR 0014 §3). A host observation does
  not belong in it. A `Replace` also runs `reverse` first, which stops a unit
  that only needs a start.
- **Converge every unit that golem touches, declared or not.** Rejected. Only
  a `systemdService` glyph states that a unit must run. ADR 0036 keeps that
  policy on the glyph.
