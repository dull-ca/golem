# 0061 — A per-service poll reconciles on a schedule

## Status

Accepted 2026-12-06 (decision by Dr. Dub). Answers the open questions of
[ADR 0059](0059-apply-converges-a-declared-service-that-is-down.md) ("nothing
starts a unit between applies") and
[ADR 0060](0060-image-versions-are-resolved-by-golemd.md) ("nothing
re-resolves between applies"). Inherits like the leaf policy of
[ADR 0031](0031-recursive-scroll-grouping-and-failure-isolation.md). Keeps the
one-attempt gate and its `409` `ReconcileInProgress`. Leaves room for ADR 0062,
which queues units through the same `request_units`. Implementation lands on
`feat/scheduled-reconcile`.

Extended by
[ADR 0062](0062-a-webhook-pushes-an-image-version.md)
(2026-12-06). An accepted push calls `request_units`. The queue stays in
memory; the pushed version is durable in the planroom.

## Context

golem reconciles only when an operator runs apply. Between applies:

- a new tag in a range (ADR 0060) does not deploy;
- a declared service that stops (ADR 0059) stays down.

Dr. Dub: "there needs to be a way for us to have golem poll on a schedule and
if there is a new semver range, to update the service and restart it." And: "it
can do more than just re-resolve, it should fix stopped services too (like
branch 1), so really it should be a reconciliation to move towards the correct
state."

The interval is a property of the service, not of the host: "this is a per
service deployment decision."

## Decision

**The manifest carries a poll interval per scroll.** `Scroll.poll_secs:
Option<u64>` goes after `notifies`. The author writes `poll = 3600`. The
minimum is 60; a lower value is a compile error. A leaf unit takes the nearest
`poll` on its path, the same rule as `policy` (ADR 0031). A unit with no `poll`
is never polled.

**golemd ticks every 30 seconds.** A leaf unit is due when `poll_secs` has
passed since its last poll attempt settled, so at least `poll_secs` of idle time
separates attempts. golemd keeps the last-poll time in memory only.

**A unit is due at start (decision by Dr. Dub).** A unit that this golemd
process has not polled is due on the next tick. After a start, every polled
unit polls on the first tick, about 30 seconds later. A unit that a later apply
adds also polls on the next tick. After a poll settles, the unit waits its full
interval. Two reasons:

- A start that counts as "just polled" can starve a unit. If golemd restarts
  more often than the interval, the unit never polls. An example is
  `poll = 86400` on a host that upgrades golemd every few hours.
- After a host reboot, services are most likely to be down. A poll at start
  repairs them in about 30 seconds, not one interval later.

**A quiet poll writes nothing.** On a tick with due units, golemd plans those
units against the host. It resolves the image ranges of the due units only, and
probes their declared services. golemd opens a reconcile only when the plan has
an op that is not `Noop`, or a declared service that is down (`Divergent` or
`Absent`). Otherwise the tick writes no attempt and no revision.

**A held unit alone opens no attempt.** A unit is held when its image range
does not resolve, for example when the registry is down. When held units are
the only finding, golemd logs a warning for each, marks the due units polled,
and writes nothing. The units try again at their next interval. A unit that
`request_units` queued tries again sooner, with backoff (ADR 0062). A held
unit with a declared service that is down still opens an attempt, and the
attempt starts the service.

**A tick lists each image at most once.** The plan of the due units lists the
tags of each image once, without the write lock. golemd keeps these listings,
failures included, for that tick only. The reconcile that the tick opens uses
them again. It lists an image under the write lock only if the plan did not
list that image, which is rare. The next tick lists again.
An apply never uses a poll's listings: it lists under the write lock
(ADR 0060).

**A poll reconcile is scoped to the due units.** It runs
`ReconcileScope::Units(due)` against the stored, unresolved scroll. It
re-resolves ranges, applies the changes, and converges declared services that
are down (ADR 0059). It never removes: it skips units outside the set and the
removes of vanished units. `settle` keeps the cached scroll and its content id.
An apply is `ReconcileScope::All`, as before.

**One attempt runs at a time per host.** An apply while an attempt is in flight
is refused with `409` `ReconcileInProgress`, as before. A tick that comes due
while an attempt is in flight skips that tick. The units stay due for the next
tick. The gate also checks that the cached content id did not change after the
plan. If an apply settled in that window, the tick skips, so a poll against the
old scroll cannot revert the apply.

**A plan that panics keeps the units due.** The panic opens no attempt and runs
no `recover`. The tick returns an error, and the due units and their requests
stay queued for the next tick.

**Other sources queue units.** `request_units(units)` marks units due now. The
next tick polls them. ADR 0062 uses this for pushed versions.

**Each host polls independently.** Hosts do not agree on a time or a tag. Two
hosts can briefly run different tags. Dr. Dub accepts this skew.

## Consequences

- A new tag in a range deploys within one interval, with no apply.
- A declared service that stops comes back within one interval.
- A quiet host writes no WAL rows and no revisions. Each tick with due units
  still costs one tag listing per image of the due units, and two probes per
  declared service of a due unit. A tick that opens a reconcile costs no more
  listings.
- A registry outage writes nothing. It logs one warning per held unit at each
  interval. A held unit that `request_units` queued logs at each backed-off
  retry (ADR 0062).
- A new tag that fails to start rolls back to the old tag. The next poll
  resolves the same new tag and tries again. The result is one failed attempt
  per interval, while the old tag keeps running. The report names the tag.
- A poll cannot remove a glyph. A removal still needs an apply.
- After a restart, each polled unit polls on the first tick, about 30 seconds
  later. No restart pattern can starve a unit.
- Each restart costs one poll per polled unit. The first tick lists each image
  of those units once. A quiet poll writes nothing.
- A unit can poll sooner than its interval after a restart.
- A long apply delays polls. It never runs beside one.
- `poll_secs` changes the v6 encoding before v6 is released. No
  `format_version` bump.

## Alternatives considered

- **One host-wide interval in golemd's config.** Rejected. Dr. Dub: the
  interval is "a per service deployment decision."
- **Re-resolve ranges only.** Rejected. Dr. Dub wants the poll to "fix stopped
  services too".
- **Run a full apply on each tick.** Rejected. It would write a revision on
  every tick and could remove glyphs without an operator.
- **Count a restart as "just polled".** Rejected. A unit starves when golemd
  restarts more often than its interval. Services that a reboot stopped wait one
  full interval.
- **Store the last-poll time durably.** Rejected. It keeps exact intervals
  across restarts, but it adds a table. It also delays recovery after a reboot
  by up to one interval.
