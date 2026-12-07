# 0060 — Image versions are resolved by golemd at apply time

## Status

Accepted 2026-12-06 (decision by Dr. Dub). Extends
[ADR 0047](0047-typed-secrets-on-the-wire.md): a `Text` gains a second kind of
hole, which golemd fills on the host. Extends
[ADR 0023](0023-container-service-abstraction.md): an `Image` can name a semver
range instead of a fixed tag. Keeps content addressing as
[ADR 0012](0012-binary-content-addressed-compiler-output.md) and
[ADR 0013](0013-implement-binary-manifest-and-scroll-format-crate.md) define it,
and bumps `format_version` 5 → 6. Reuses the reversible reconcilers of
[ADR 0015](0015-reversible-reconcilers-and-content-addressed-versioning.md) and
the restart bracket of [ADR 0020](0020-write-ahead-reconcile-log.md) §5 without
change. Supersedes nothing. Leaves room for two later decisions: a pushed tag
source (ADR 0062) and a scheduled reconcile (ADR 0061). Implementation lands on
`feat/image-version-ranges`.

Amended by
[ADR 0063](0063-a-declared-unit-restarts-inside-its-units-failure-domain.md)
(2026-12-06): the restart now runs inside the leaf unit, so a failed restart
rolls the tag back as the Decision says.

## Context

A Quadlet `Image` names one fixed tag or one digest (ADR 0023). To deploy a new
version of a container, the operator edits the tag in Emet, compiles, and
applies.

Dr. Dub's use case: deploy containers by semver range. When a new apply
happens, golem finds the latest tag in the range and uses it. The operator
does not edit the scroll for each release.

Four forces bound the answer.

- **Only golemd can ask the registry.** In Dr. Dub's words: "golemd is also
  the only thing that has the auth to check." Registry credentials live on the
  host, in podman's registry configuration. `emetc` does not hold them.
- **The manifest is compiled once and applied many times.** If `emetc` picked
  the tag, a new tag would reach a host only after a new compile.
- **golemd diffs by content id.** A new tag must produce a new content id for
  the quadlet file. Otherwise golem does not see the change, and the unit
  keeps the old image.
- **ADR 0047 names the cost of host-side resolution.** It says a host-resolved
  `Reference` "will forfeit rotation-triggers-reconcile: its content id covers
  the reference, not the value". A tag that golemd resolves has the same risk,
  unless the content id covers the value.

## Decision

**The wire gains a host-resolved hole.** A `Chunk` in a composed `Text` can be
a literal, a secret hole (ADR 0047), or a host value:

```text
Chunk     = Lit String | Hole Secret | Resolve HostValue
HostValue = ImageTag { image : String, range : String, source : TagSource }
TagSource = Registry
```

`image` is the repository without a tag, for example `reg.example/app`.
`range` is a semver requirement, for example `^1.3`. `source` says where the
tag comes from. `Registry` is the only source in this ADR. ADR 0062 adds a
pushed source as a new variant after it. Each new variant goes after the
existing ones, because postcard variant order is the encoding.

**`emetc` checks the range and the image at compile time.** An invalid range is
a compile error that names the range. An image that already has a tag is a
compile error. The authoring surface is `Registry.latestTag image range`. The
Quadlet library adds a `Range` arm to `Ref` and an `imageIn` constructor. Its
`Image=` line holds a literal prefix and one `Resolve` chunk.

**golemd resolves before it diffs.** For each reconcile, golemd takes the
write lock and then reads the desired scroll and replaces each `Resolve` chunk with a literal tag. Then it
re-canonicalizes the `Text`. A fully resolved `Text` becomes `Plain`, so it
hashes the same as a literal tag written by hand. Then golemd computes content
ids and diffs, as before.

**An apply resolves under the write lock.** So all work of an apply happens
under the lock. An apply always lists tags again. A plan resolves without the
lock, because it writes nothing. A poll reconcile uses the listings of its own
tick's plan. It lists under the lock only an image that the plan did not
list (ADR 0061).

**Content ids cover the resolved glyph.** This is the key property. A new tag
changes the bytes of the quadlet file. The file gets a new content id. The diff
emits a `Replace` on that file. From there, the existing machinery does the
work without change:

- The filesystem reconciler writes the new file and captures the prior file as
  the `Inverse` (ADR 0015).
- The restart bracket restarts the unit that the file configures (ADR 0020
  §5).
- If the restart fails and the unit's policy says `on_exhaust = rollback`,
  golem reverses the `Replace`. The file holds the old tag again, and the old
  image runs.

This is why resolving before the diff avoids the cost that ADR 0047 names for a
`Reference`. The content id covers the value, not the reference. A new tag is a
new content id, and a new content id is a reconcile.

**The applied-state cache keeps the unresolved scroll.** `settle` stores the
scroll as the manifest carried it, with its `Resolve` chunks. The WAL outcomes
record the resolved content ids. So each later reconcile of the stored scroll
resolves again and can find a newer tag. A scheduled reconcile (ADR 0061) and a
pushed version (ADR 0062) both depend on this.

**golemd picks the highest matching semver tag.** The rules:

- golemd lists the tags of the image with `skopeo list-tags docker://<image>`.
- It parses each tag as semver. It accepts a leading `v`. It ignores a tag that
  does not parse, such as `latest`.
- It keeps the tags that the range matches, by the rules of
  `semver::VersionReq::matches`. A prerelease matches only when the range names
  a prerelease of the same version.
- It picks the highest version. It writes the tag as the registry spells it, so
  `v1.4.2` stays `v1.4.2`.
- It lists each image once per reconcile, even when many holes name it.

**Tag listing uses skopeo through `CommandRunner`.** This is Option A. golemd
runs skopeo through its existing `CommandRunner` port, the same port that runs
`systemctl`. skopeo reads podman's registry configuration and credentials, so
golemd needs no second copy of them.

**skopeo is a host prerequisite.** It cannot come from the same apply. golemd
resolves tags before it enacts anything, so an `aptPackage { name = "skopeo" }`
in the same scroll is not installed yet when golemd needs skopeo. The operator
installs skopeo before the first apply that uses a range. The docs say this in
the same place as podman's registry configuration.

**A failure to resolve fails one leaf unit.** These are failures to resolve:
skopeo is missing, the registry cannot be reached, or no tag matches the range.
The leaf unit that holds the hole fails with a retryable error. The message
names the image and the range. golemd does not enact that unit's glyphs, and it
does not remove them. It still starts a declared service that is down. Sibling units continue, as ADR 0031 requires.

**The plan shows each pick.** `golemctl plan` reports each resolved hole as
the image, the range, and the tag, for example `reg/app ^1.3 → v1.4.2`.

**Each host resolves independently.** Hosts do not agree on a tag before they
apply. Two hosts can briefly run different tags of the same range. Dr. Dub
accepts this skew.

## Consequences

- An operator deploys a new release by pushing a tag to the registry and
  running apply. The scroll and the manifest do not change.
- A new tag is a normal `Replace`. Restart, retry, rollback, and `reverse` work
  as they do for a hand-edited tag. No new reconciler, no new WAL action, and
  no fifth glyph kind.
- The same manifest can produce different host state on different days. The
  manifest is still deterministic. The host state now also depends on the
  registry at apply time. The plan shows the picks, so the operator can see
  the result before applying.
- Each apply that holds a range makes one registry call per image. A poll
  makes one per image per tick (ADR 0061). A registry that is down fails those units on every apply until it returns.
  The units keep running the old tag, because golem does not touch them.
- skopeo becomes a host dependency of golemd for any scroll that uses a range.
  A host without skopeo fails only the units that use a range.
- `--reconciler fake` has no registry. Its tag lister always fails, so a test
  that needs a tag must supply an in-memory lister.
- `format_version` 5 → 6. A v6 manifest cannot be decoded by a v5 golemd, and
  the version guard refuses it. Content ids of existing glyphs do not move:
  the new variant is appended, and a `Text` without a `Resolve` chunk encodes
  as before.
- A unit that does not resolve is held. golemd does not touch it, except that
  it still starts a declared service that is down. It reports the unit failed
  with a retryable error. For each glyph, golemd writes an `Intended` and a
  `Failed` WAL row with a `held` failure record
  ([ADR 0064](0064-a-failed-wal-step-stores-its-failure.md)), so a rebuilt
  report keeps the held unit and its reason.
- A held unit still starts its declared services that are down. It makes no
  file changes.
- An apply lists tags one image at a time, under the write lock. skopeo runs
  with `--command-timeout 30s`. N unreachable images can delay an apply by up
  to N × 30 s before any progress shows. During that time a new
  `POST /manifest` waits for the lock, and `plan --against-host` reports the
  host busy.
- A glyph removed from a held unit stays on the host until the unit resolves
  again.
- A plan without `--against-host` also queries the registry.
- golem does not see a tag that is pushed again to a different image. The tag
  text does not change, so the content id does not change. Pin a digest with
  `Digest` when that matters.

## Open questions

- Nothing re-resolves between applies. A scheduled reconcile of the stored
  scroll is a separate decision. Answered by
  [ADR 0061](0061-a-per-service-poll-reconciles-on-a-schedule.md).
- A CI system cannot tell golem that a release is ready. A pushed tag source,
  `TagSource::Pushed`, is a separate decision. Answered by
  [ADR 0062](0062-a-webhook-pushes-an-image-version.md).

## Alternatives considered

- **Resolve in `emetc` at compile time.** Rejected. `emetc` does not hold the
  registry credentials, and a new tag would need a new compile.
- **A native registry client in golemd (Option B).** golemd would call the
  registry HTTP API with `reqwest`. Rejected in favor of skopeo. A native
  client must reimplement registry authentication and read podman's
  credentials itself. skopeo already does both, and `CommandRunner` makes it
  testable with a fake.
- **Resolve on the host after the diff, like ADR 0047's `Reference`.**
  Rejected. The content id would cover the range, not the tag. A new tag would
  produce no diff, and golem would never deploy it.
- **Store the resolved scroll in the applied-state cache.** Rejected. A later
  reconcile of the stored scroll would reuse the old tag and never see a new
  one.
- **Resolve once for the whole fleet.** Rejected. golem has no fleet-wide
  coordinator, and each host holds its own registry access. Brief skew is the
  accepted cost.
