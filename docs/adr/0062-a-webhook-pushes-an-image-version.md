# 0062 — A webhook pushes an image version

## Status

Accepted 2026-12-06 (decision by Dr. Dub). Extends
[ADR 0060](0060-image-versions-are-resolved-by-golemd.md): `TagSource` gains a
`Pushed` variant after `Registry`. Uses `request_units` from
[ADR 0061](0061-a-per-service-poll-reconciles-on-a-schedule.md). Refines
[ADR 0042](0042-ssh-transport-loopback-bind-shared-secret-auth.md): one golemd
route is exempt from the fleet bearer gate and uses its own token. The hook
token is a `Secret` of [ADR 0047](0047-typed-secrets-on-the-wire.md).
Implementation lands on `feat/pushed-versions`.

## Context

With ADR 0060 and ADR 0061, a new tag deploys at the next apply or the next
poll. CI cannot tell a host that a release is ready now.

Dr. Dub: "A push based deploy new version. AKA a webhook based version should
also be possible, so [the new] version of the format should also support a
version hole where a given secret on a given URL and the right version will
also result in the new version being deployed."

Three forces bound the answer.

- **golemd binds loopback only (ADR 0042).** CI is not on the host and has no
  SSH access. A webhook must come in from outside.
- **golemd's port is root-equivalent.** A public endpoint must not expose the
  fleet token or any control route.
- **Dr. Dub on the shape:** "I'm starting to lean towards the webhooks being a
  separate service, deployed beside golem and all they do is forward the
  request to golem".

## Decision

**The wire gains a pushed tag source.**

```text
TagSource = Registry | Pushed { hook : String, token : Secret }
```

`hook` is one path segment. `token` is normally `Sealed`, from
`Secretspec.get`. A plain string token is a compile error. The authoring
surface is `Registry.pushedTag hook token image range`. The Quadlet `Ref`
gains a `Pushed` arm, with the constructor `imagePushed`.

**golemd serves one narrow route on its existing loopback listener.** The
route is `POST /pushes/<hook>`. The fleet bearer gate (ADR 0042) does not
apply to it. The hook's own token authenticates it. The route can only record
a version and queue units. Every other route still needs the fleet token.

The request is `Authorization: Bearer <token>` and the JSON body
`{"version":"1.4.3"}`. golemd checks, in this order:

1. The hook is known in the applied scroll. Else `404`.
2. The token is equal, by a constant-time comparison. Else `401`.
3. The version satisfies the range of the hole. Else `422`.
4. The tag exists in the registry, through `TagLister`. Else `422`. golemd
   lists each image of the hook's holes once. If the registry cannot be
   listed, golemd skips this check and logs a warning.

An unauthenticated caller never reaches the registry. A rejected push records
nothing. An accepted push records `(hook, version)`
in the planroom, then calls `request_units` for each unit that holds the
hook. golemd returns `202` with the queued units. The next tick runs the
scoped reconcile of ADR 0061. A push during a reconcile is recorded and
queued. The tick after the reconcile deploys it.

**A separate forwarder, `golem-hookd`, is the public surface.** This is
Option 1. It is a small native binary under systemd. It accepts only
`POST /hooks/<hook>`, with a body of 4 KiB or less. It relays the
`Authorization` header and the body, unchanged, to
`127.0.0.1:<golemd>/pushes/<hook>`, and returns golemd's status and body.
It returns `502` when golemd does not answer. It returns `504` when golemd is
slower than its timeout. It holds no fleet key and no
fleet token. It makes no decisions. golemd keeps all validation and all
state. TLS terminates in front of `golem-hookd`, as infrastructure (ADR 0040).

**A `Pushed` hole resolves to the recorded version.** Before any push, it
resolves to the highest tag in the range, the same as `Registry`. A push can
move the version down. That is rollback by push.

golemd spells the recorded version as the registry lists it. If the registry
does not list it, golemd uses the tag it already deployed for that push. When a
unit that uses the push settles, the planroom stores the tag as the deployed
mark of that hook and image.
If there is no deployed tag, golemd holds the unit: the old version keeps
running, and the reason names the hook and the version. golemd never falls
back to another tag for an in-range push. A push deploys only what CI pushed.

**A held queued unit retries with backoff.** These rules apply to a unit that
`request_units` queued: after a push, or at start. golemd queues the unit
again when it is held for one of these reasons:

- the registry cannot be listed;
- no tag matches the range;
- the range is not valid;
- the recorded push cannot be read.

The first retry is on the next tick. The gaps then double: 2, 4, 8 … ticks of
30 s. The gap is never longer than the unit's poll interval or 15 minutes,
whichever is shorter. A new push, an apply, or a poll in which the unit
resolves resets the backoff. On a tick where all queued units wait for their
backoff, golemd opens no attempt and does not take the write lock. A queued
unit that waits for its backoff still polls at its normal interval.

golemd does not queue again a unit that is held because an answering registry
does not list the pushed tag. That unit retries only at its poll, at an apply,
or after a new push.

If a new manifest's range does not admit the recorded version, golemd
ignores the record and resolves to the highest tag in the new range. The
manifest's range is the authority. golemd keeps the record, so it applies
again if the range widens; the next valid push replaces it.

**The recorded version is durable. The queue is rebuilt at start.** The
planroom table `pushed_versions` keeps the version across a daemon restart.
The `request_units` queue stays in memory (ADR 0061). At start, golemd
requests a unit only when it has a push that is not yet deployed: the
recorded version is in the unit's range, and the hook has no deployed mark for
the unit's image. golemd also requests the unit when it cannot read the
record. A push accepted before a restart deploys at the first tick, also for a
unit without `poll`. A unit with a deployed or out-of-range push waits for its
normal poll.

**Hosts are pushed one at a time.** CI pushes each host. golemd does not
share a pushed version with other hosts. Two hosts can run different
versions. Dr. Dub accepts this skew.

## Consequences

- CI deploys a release with one `curl` per host. The scroll and the manifest
  do not change.
- A pushed version is a normal `Replace` of the quadlet file (ADR 0060).
  Restart, retry, rollback, and `reverse` work without change.
- A push can roll back to an older tag in the range. A poll does not undo it,
  because the recorded version takes priority over the highest tag.
- `202` means "recorded and queued", not "deployed".
- golem gains a second ingress beside SSH. Through it, a caller with the hook
  token can only pick a version in the author's range. When the registry
  answers, the tag must also be in the registry. A caller without it learns only which hooks exist (`404` against
  `401`).
- The fleet token is never valid on the push route, and the hook token is
  never valid on any other route.
- golemd accepts pushes during a registry outage. A tag that an answering
  registry does not list gets `422`.
- During a registry outage, a held queued unit lists its image only on its
  retry ticks, once per tick. A tick with only
  backed-off units costs no listing and does not take the write lock.
- The deployed mark is keyed by hook and image. Two units that pull the same
  image under one hook share one mark. If one settles and the other rolls
  back, a restart does not request the second unit. It still resolves the
  recorded push at its poll and at an apply.
- Accepted risk: during a registry outage, a token holder can push an
  in-range version that does not exist. The unit holds until the next valid
  push.
- `504` does not mean the push failed. golemd can still have recorded and
  queued it. Check `golemctl` or the report before you push again.
- If the pushed version fails to start, golem rolls the unit back to the old
  tag and keeps the record. It tries the pushed version again at each poll and
  apply. The previous version, pushed, stops this. A newer registry tag never
  replaces a push.
- A record is keyed by the hook name only. A hook name that is used for
  another image applies the old record to it when the version is in range and
  listed. Use one hook for each image.
- The apply and poll report marks a pushed pick with its hook. It says when
  the recorded push could not be used.
- The operator runs one more service per host that accepts pushes, and puts
  TLS in front of it.
- golemd's `/state` and debug output show the hook token's ciphertext, the
  same as other sealed secrets. They never show the plaintext.
- `golem-hookd` limits each client. The client is the TCP peer. When the
  peer is loopback, it is the rightmost entry of the last `X-Forwarded-For`
  header. IPv6 clients are grouped by /64. Each client has a token bucket. A
  golemd `401`, `404` or `422` counts as a failure. After 5 failures in
  600 s, the client gets `429` for 600 s. A `2xx` clears the failures. The
  client table has a size cap; the client seen longest ago is evicted. The
  global in-flight cap and the timeout stay.
- Caddy must be the edge proxy. Behind a CDN or another trusted proxy, all
  callers share one identity, and junk traffic can block CI. Local callers
  without the header also share one identity.
- If the holes of one hook seal different tokens, every push to the hook gets
  `401` until the manifest changes. golemd warns once per manifest.
- `Pushed` is appended to `TagSource`. It changes the v6 encoding before v6
  is released. No `format_version` bump.

## Alternatives considered

- **Serve the webhook from golemd on a public port.** Rejected. It breaks the
  loopback bind of ADR 0042, and a bug in any route would be public.
- **A forwarder that validates the token or the version.** Rejected. It would
  hold secrets and duplicate golemd's checks. A forwarder with no state and no
  credentials has nothing to steal.
- **Gossip a pushed version to the other hosts.** Rejected. golem has no
  fleet coordinator. CI already knows the hosts.
- **Store the `request_units` queue durably.** Rejected. The durable version
  already makes the next reconcile correct. A durable queue adds a table only
  to save the wait until that reconcile.
