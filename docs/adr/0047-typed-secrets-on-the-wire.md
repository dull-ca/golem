# 0047 — Typed secrets on the wire: sealed now, referenced later

## Status

Accepted 2026-08-05. Extends the manifest model (ADR 0012/0013) and bumps
`format_version` 4 → 5. Depends on ADR 0042's key-distribution channel.
Constrained by ADR 0004 (the IR is inert, fully-evaluated data) and by
content addressing (ADR 0012/0015), which this must not weaken.

Extended by
[ADR 0060](0060-image-versions-are-resolved-by-golemd.md)
(2026-12-06). A `Text` gains a second kind of hole, `Resolve HostValue`, which
golemd fills on the host with an image tag. golemd fills it before the diff, so
the content id covers the resolved tag. That avoids the cost named below for a
`Reference`: a new tag is a new content id. `Secret` and its `Reference` arm
are unchanged. `format_version` goes 5 → 6.

## Context

Every deployment golem describes needs values that must not sit in source
control: a database password, an admin credential, an API token. Today the
LimeSurvey example carries literals in its `.emet`, which is honest about
what it is and unusable for anything real.

secretspec (already in the toolchain) declares required secrets in a
`secretspec.toml` and resolves them from a provider — keyring, env, dotenv,
1Password — with a Rust library `emetc` can link. That answers *where a
value comes from*. It leaves two questions that are golem's own.

**What reaches the wire.** A manifest is compiled once and applied to many
hosts; it is an artifact that may be stored, cached, or handed to CI. If
`emetc` resolves a secret to a plain `String`, the manifest becomes
secret-bearing and cannot be treated as an ordinary build output.

**What content addressing must keep meaning.** golemd diffs by content id.
Whatever a secret becomes on the wire, two properties have to hold: the same
secret must produce the same bytes (or every build re-enacts every dependent
unit), and a rotated secret must produce different bytes (or a rotation
silently never reaches the fleet).

A third pressure is visible but not yet urgent: some providers are better
placed on the host — an instance role, a TPM, a socket to a local agent — in
which case the value should never ship in any form. That is a different
mechanism, not a different encoding, and designing as though it does not
exist would force a second format break to add it.

## Decision

The wire gains a **typed secret**, and the field types that can hold one
become a sum rather than a bare `String`.

```text
Secret = Sealed    { key_id : String, ciphertext : Bytes }
       | Reference { provider : String, key : String }   // reserved; not enacted yet

Text   = Plain    String
       | Composed [ Lit String | Hole Secret ]
```

A value-bearing field is a `Text`. `Composed` is what makes a secret usable:
interpolating one into a string yields a sequence of literal chunks and
sealed holes, which golemd unseals and joins at enact. The alternative —
sealing the whole surrounding string — would turn a config file with one
password in it into an opaque blob, unreviewable in the manifest and in
`golemctl plan`. With holes, the file stays readable and only the secret is
opaque. A hole may later carry a `Reference`, so one file can mix sealed and
host-resolved values without another format change.

**`Sealed` is what ships in this ADR.** `emetc` resolves the value through
secretspec at compile time and encrypts it to the fleet's key. Encryption is
**deterministic** (a misuse-resistant AEAD, or a nonce derived from the key
and plaintext) — not a performance choice but the property that keeps
content addressing honest: identical secret, identical bytes, identical
content id, no diff; rotated secret, new bytes, new content id, and golem
re-enacts exactly the units that depend on it.

**`Reference` is defined now and rejected at enact time.** It names a
provider and a key for a host-side resolver to answer. Reserving the variant
costs one unused arm today and saves a `format_version` break when host-side
providers arrive.

**The authoring surface is `Secretspec.get "key"`** — named for the provider
system, not the concept, so a later `Vault.get` sits beside it rather than
fighting for the name. A key must be declared in `secretspec.toml`;
`emetc` rejects an undeclared key by name, listing the declared ones, before
any provider is consulted.

**Key distribution reuses ADR 0042's channel.** The fleet key is deployed
exactly as the bearer token is — root-owned, mode 0600, provisioned by the
harness — because that mechanism exists, is understood, and already defines
the trust boundary this inherits.

## Consequences

- A manifest stops being secret-bearing: it can be stored, cached, diffed
  and shipped to CI. That is the point of the change.
- **The host still holds plaintext.** golemd decrypts to write
  `Environment=…` or a config file, and its journal records prior contents
  inline so removal stays exact (ADR 0015). This protects the artifact, not
  the box. Anyone reading "my secrets are encrypted" as "safe on the host"
  is wrong, and the docs must say so plainly.
- `emetc` becomes non-hermetic: the same source yields a different manifest
  when a secret changes, and compiling requires provider access plus the
  fleet key. The ADR 0043 docs-examples harness must therefore never use
  `Secretspec.get`, and CI needs the key to build any manifest that does.
- A `Reference` in a manifest is a hard error at enact, naming the provider
  and saying host-side resolution is unbuilt — an honest refusal rather than
  a silent skip.
- When `Reference` is enacted one day it will forfeit rotation-triggers-
  reconcile: its content id covers the reference, not the value, so a
  rotated secret produces no diff. That is inherent to resolving on the
  host, and the reason `Sealed` is the default rather than a stepping stone.
- Content ids move for every `file` and `lineInFile` glyph, because postcard
  prefixes a variant tag: `Plain(s)` is the v4 encoding with one byte in
  front. Valueless glyphs (`aptPackage`, `systemdService`) are untouched, so
  the first v5 apply is a `Replace` on the file-shaped half of a host and a
  `Noop` on the rest — content unchanged, ids new. A hand-written encoding
  could have preserved them by making `Plain` the bare string with a
  sentinel for the sum, and was rejected: the one type content addressing
  rests on should use the derive that every other wire type uses.
- **`emetc`'s dependency footprint grows roughly fourfold** — ~85 crates to
  ~283 — because `secretspec` links a full async provider stack and
  `aes-siv` the AEAD. Weighed against shelling out to the `secretspec` CLI
  (which would keep the compiler lean at the cost of a runtime binary
  dependency and untyped output) and against feature-gating the link, and
  accepted by Dr. Dub on 2026-08-02: resolving secrets properly is worth it.
  `apps/emet/CLAUDE.md`'s footprint invariant is rewritten to say so rather
  than quietly outgrown.
- `format_version` 4 → 5. The encoding is non-self-describing postcard, so
  this is a real break: a v5 manifest is undecodable by a v4 golemd, which
  is what the version guard exists for.
