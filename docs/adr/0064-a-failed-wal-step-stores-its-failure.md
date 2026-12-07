# 0064 — A failed WAL step stores its failure

## Status

Accepted 2026-12-07 (decided by Dr. Dub). Amends
[ADR 0029](0029-best-effort-reconcile-retry-policy-and-structured-failure-reporting.md)
§1, where the WAL never stores the failure class. Amends
[ADR 0033](0033-async-apply-with-live-progress.md), where the failure reason
lives only in memory. Keeps the WAL bracket and the recovery fold of
[ADR 0020](0020-write-ahead-reconcile-log.md).

## Context

A `Failed` WAL row recorded that a step failed, not why. The live report kept
the reason, class, and attempts in memory. A report rebuilt after a daemon
restart lost them. It showed every failure as `retries-exhausted` with no
reason. A held unit
([ADR 0060](0060-image-versions-are-resolved-by-golemd.md)) lost the reason
that names its image and range.

Dr. Dub's principle: "If the reason is useful, store it … don't have two
different behaviors." The live report and the rebuilt report must agree.

## Decision

**Each `Failed` WAL row stores a failure record.** The record has three
fields:

- `class`: `fatal`, `transient`, or `held`.
- `round`: the retry round of the row.
- `reason`: the text that the live report shows.

The planroom stores the record as JSON in a nullable `failure` column of
`wal_step`. golemd adds the column to an existing database in place. A row
must carry a record if and only if its state is `Failed`.

**The rebuilt report reads the record.** It shows the same reason, class,
attempts, and phase as the live report. A `held` row decides the state and
action of its glyph, also when a converge row comes after it. The live progress
view uses the same rule.

**The retry decision does not change.** The live round loop still decides a
retry from its in-memory class. Recovery still folds the WAL by its brackets
and does not read the record.

## Consequences

- A report rebuilt after a daemon restart matches the live report for the
  reason, class, attempts, and phase.
- A row written before this ADR has no record. A rebuilt report shows it as
  before: `retries-exhausted`, the WAL round count, and no reason. A record that
  does not decode also reads as no record.
- The stored class is a persisted token. Renaming a variant breaks rows already
  written.
- The rebuilt report still has no `details`. golemd gathers that host
  diagnostic after the last `Failed` row, and the WAL does not store it.
- The rule that a `Failed` row needs a record is checked at runtime, not by the
  type system.

## Alternatives considered

- **Keep the reason in memory only.** Rejected. The live and rebuilt reports
  would behave differently.
- **Store the reason text only.** Rejected. The class and round are also needed
  to rebuild the class and attempts.
