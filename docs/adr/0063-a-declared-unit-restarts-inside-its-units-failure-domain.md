# 0063 — A declared unit restarts inside its unit's failure domain

## Status

Accepted 2026-12-06 (decision by controller ruling, for Dr. Dub's review).
Amends [ADR 0020](0020-write-ahead-reconcile-log.md) §5 for one case: a unit
that the same leaf unit declares. Amends the "restart wins" rule of
[ADR 0036](0036-plan-verb-and-unit-notifies-reload.md) for the same case.
Changes where the restart that
[ADR 0060](0060-image-versions-are-resolved-by-golemd.md) depends on runs.
Keeps the restart verbs of
[ADR 0057](0057-clearing-a-latched-failure-before-starting-a-unit.md).

## Context

ADR 0020 §5 restarts a unit after all leaf units settle, when a file that
configures the unit changed. The restart is outside rollback. Its failure
fails no leaf unit.

A Quadlet file names its container image on its `Image=` line. To deploy a new
version, an operator changes the tag. golem replaces the file, and the §5
restart starts the new image.

ADR 0060 deploys a new image tag as a `Replace` of a Quadlet file. It says
that a failed restart rolls the file back. Under §5, it does not.

The reported case: an operator mistyped the image tag. golem replaced the
Quadlet file and reported success. The restart then failed, because the image
did not exist. Under §5, the file keeps the bad tag, the unit is down, and the
leaf unit reports success. golem does not roll back.

## Decision

**When a leaf unit installs or replaces a file that configures unit U, and the
same leaf declares `systemdService { unit = U }`, golem restarts U as a step of
that leaf.**

- The restart runs after the service step and the files that configure the
  unit. Run before the service step, the restart of a new unit would fail with
  "Unit not found", because the unit does not exist yet.
- The step is journaled as `WalAction::Restart`, key `restart:<unit>`,
  `Inverse::Nothing`, under the leaf's `unit_path`.
- A failed restart is a step failure. It goes through retry and `on_exhaust`.
- When the service step fails, golem skips the restart.
- On rollback, golem restores the file, then restarts U on the restored
  contents. This step is journaled as `restart-restored:<unit>`. A failure is
  reported.
- This restart runs when the reversed file for U was replaced or newly
  installed (for example, a new drop-in). It does not run when the rollback
  also removed U's own definition: a newly installed file that defines U, or
  a fresh `systemdService` install of U.
- On crash recovery, golem does not run an interrupted in-unit restart again.
  It rolls the attempt back and restarts U on the restored file.
- The end-of-apply `<reloads>` pass does not restart U.
- The plan shows the restart under the leaf, as `↻ restart`.

A unit that the leaf does not declare keeps the §5 restart after all units.
`notifies` does not change.

## Consequences

- A mistyped image tag that does not start rolls the Quadlet file back to the
  old tag, and the old image runs again.
- A new tag that golemd resolves from an image range (ADR 0060) and that does
  not start rolls back to the old tag in the same way.
- A unit that the converge (ADR 0059) or `enable --now` just started can
  restart a second time. This is safe.
- A report rebuilt after a daemon restart shows a rolled-back unit as
  `RolledBack`, with the same failure phases as the live report. When golemd
  decides to roll a unit back, it writes a `WalAction::Rollback` marker row.
  The rebuilt report reads that row, so it shows the rollback also when the
  rollback had no step to reverse.
- Recovery still runs an interrupted `<reloads>` restart again before
  rollback. So an undeclared unit can run contents that are no longer on
  disk. This ADR does not change that.
- A short crash window stays. If the service step started U on new contents and
  golemd crashes before the restart row is written, recovery restores the file
  but does not restart U.
- If the service step fails, the in-unit restart is skipped. Rollback then does
  no restored restart, and systemd keeps the new definition loaded until the
  next daemon-reload.
- When two leaves declare U and share its file, the leaf that writes the file
  owns the restart. With several workers this depends on timing. The plan shows
  the restart under both leaves.
- A leaf that declares U keeps its config row out of `<reloads>`, also when its
  in-unit restart did not run. The report shows `Partial`.
- `notifies` in the same leaf still reloads U after the in-unit restart. This
  changes the "restart wins" rule of ADR 0036.
