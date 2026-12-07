# 0066 — The plan diff shows file contents against what golem last applied

## Status

Accepted 2026-12-07. Dr. Dub decided the basis of the diff and the hand-edit
note. The secret placeholders, the renderer, and the size limit are Claude's
choices. Keeps the rule of
[ADR 0058](0058-the-plan-reads-the-host-and-only-a-verdict-crosses-the-port.md):
the plan reads the host, and only a verdict crosses the port. Adds a third
opt-in to `POST /plan` beside the journal-only plan of
[ADR 0036](0036-plan-verb-and-unit-notifies-reload.md) and the
`--against-host` block of ADR 0058. Keeps the secret rules of
[ADR 0047](0047-typed-secrets-on-the-wire.md).

## Context

`golemctl plan` tells an operator that a file changes. It does not tell the
operator how the file changes. Dr. Dub asked for `golemctl plan --diff`. The
flag shows a diff for each changed file, indented so that each diff stays
under its file, and drawn in color by a tool such as `difft`.

A diff needs an old side. Two sources can supply it:

1. The contents that golem last applied. The journal stores each applied
   glyph in its `Outcome`, contents included, so `golemd` has these
   contents without a host read.
2. The contents of the file on the host now.

Source 2 breaks ADR 0058. That ADR keeps host state off the wire, so that
`POST /plan` never returns the plaintext of a file that holds a secret.

Source 1 has one gap. A person can edit a file by hand after an apply. Then
the old side of the diff is not what the host holds, and the apply overwrites
the edit.

Dr. Dub chose source 1, "but with some version of a note that it 'differs'
from the live version aka, it was hand bombed".

Secrets add a second problem. A file glyph can hold sealed secrets or
secret references. `golemctl` cannot open a sealed secret, and the plan must
not send plaintext.

## Decision

**The old side is the contents that golem last applied.** `golemd` takes them
from the last applied outcome of the glyph in the journal. It never reads the
file on the host to build a diff. An `install` diffs against no file. A
`remove` diffs the last applied contents against no file. A `replace` diffs
the last applied contents against the new contents. Only a filesystem glyph
with a `File` entry gets a diff. A `noop` gets no diff.

**The hand-edit check sends a verdict only.** With `?diff=true`, `golemd`
asks the `Reconciler` port one more question for each diffed file that golem
applied before: does the host still realize the last applied glyph? This is
the same `observe` call as ADR 0058, given a `Noop` op for the last applied
glyph. The answer goes on the wire as `on_host`: `matches`, `differs`,
`missing`, or `unknown`. The host contents never go on the wire. `golemctl`
prints a note under the file when the verdict is `differs` or `missing`, and
a weaker note when it is `unknown`. An `install` has no last applied glyph,
so it has no verdict.

**The hand-edit check runs inside the snapshot bracket of ADR 0058.** It
reads the host, so `golemd` takes the write-activity snapshot before it reads
the journal and again after the probe. A `--diff` plan during an apply gets
`409`, the same as an `--against-host` plan. One bracket covers both probes
when both flags are set.

**A secret shows as a placeholder.** `golemd` builds each side of the diff
from the glyph text without the keyring. A secret reference shows as
`‹secret: provider/key›`. A sealed secret shows as
`‹secret: sealed under <key id> #<hash>›`. The hash is the first eight hex
digits of the BLAKE3 hash of the ciphertext. A new secret value gives a new
ciphertext, so the line still shows as changed. The hash tells nothing about
the plaintext. The content id already hashes the same ciphertext. A host value
that `golemd` could not fill shows in its display form.

**Large and binary contents are not diffed.** A side that holds a NUL byte is
`binary`. A side larger than 64 KiB is `too_large`. Each carries only its
size. `golemctl` prints one line with both sizes instead of a diff.

**`difft` draws the diff when it is on `PATH`, and a built-in diff is the
fallback.** `golemctl` writes both sides to in-memory files (`memfd_create`)
and calls `difft` in inline mode with their `/proc/self/fd` paths. Nothing
goes to disk, so an interrupted plan leaves no files behind. It passes the glyph path as the display name, in the
seven-argument form that git uses for an external diff, so `difft` picks the
language from the real file name. It passes `--color always` or
`--color never` from the existing color rule of the plan. When `difft` is
missing or fails, `golemctl` draws a unified diff with the `similar` crate.
`golemctl` indents every line of either output under its glyph line.

**The wire change is additive.** Each file op carries an optional `diff`
object. `golemd` omits it unless the request has `?diff=true`. A plan without
the flag is byte-identical to the plan before this ADR. `--json` passes the
`diff` objects through with the rest of the body.

## Consequences

- ADR 0058 still holds. No new wire field carries host state.
- The old side can be wrong about the host. The `on_host` verdict is the only
  signal of that. The diff does not show what the hand edit changed. To see
  it, the operator must look on the host.
- A `--diff` plan now reads the host. It costs one probe for each diffed file
  that golem applied before, and it can get `409` during an apply.
- A host that cannot open a sealed secret reports `unknown` for that file.
  The diff itself still shows, with placeholders.
- Two placeholders with the same text can stand for different values if a
  provider changes a referenced value. The diff cannot show that change,
  because the manifest does not change.
- `difft` ships with the `golem-tools` package and the devenv shell. It is
  not embedded in `golemctl`, because a static `difft` is 118 MB. Without
  `difft`, `golemctl` uses its built-in diff.
- `golemctl` gains two run-time dependencies: `similar` and `nix`.
- File contents can hold control characters, for example the escape
  sequences in a colored `/etc/motd`. `golemctl` prints each control
  character, except a tab, a newline, and the carriage return of a CRLF line
  end, as a visible escape such as `\u{1b}`. It does this before it draws the
  built-in diff and before it writes the in-memory files for `difft`. File contents
  therefore cannot send commands to the terminal of the operator, and the
  color rule holds when color is off. `golemctl` passes `--` to `difft`
  before the glyph path, so a path that starts with `-` is not read as an
  option.

## Alternatives considered

- **Diff against the file on the host.** Rejected by Dr. Dub. It needs host
  contents on the wire, which ADR 0058 forbids, and it would send secret
  plaintext.
- **Render the diff in `golemd`.** Rejected. The colors and the terminal width
  belong to the client. The client also chooses between `difft` and the
  built-in diff.
- **Show a sealed secret as a fixed placeholder.** Rejected. A changed secret
  would then show no change in the diff, while the plan still lists the file
  as a `replace`.
