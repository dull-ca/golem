# 0065 — Users and groups are declaration files that golem-usersd applies

## Status

Accepted 2026-12-07 (decided by Dr. Dub). Keeps the four glyph kinds of
[ADR 0002](0002-split-service-into-apt-package-and-systemd-service.md) and
[ADR 0019](0019-filesystem-glyph.md). Adds a second step to the batch pre-pass
of [ADR 0034](0034-within-host-execution-dedup-batching-parallelism.md) §2.
Adds two host-filled values beside the image tag of
[ADR 0060](0060-image-versions-are-resolved-by-golemd.md).

## Context

The older Django sites need a site user that `fab` logs in as
(`docs/design/older-django-sites-requirements.md`, R1 to R3). Golem cannot
create a user, so a shell script did it.

The requirements recommended a fifth glyph kind for users. That breaks the
rule that golemd owns exactly four kinds.

There is also a long-term reason. Dr. Dub plans shared hosting with
sub-golems. A sub-golem is a golem that one user runs. It manages a smaller
tree of units, in a cgroup, through a socket that only that user can open.
Sub-golems need real local users.

Dr. Dub set the scope: "this is not a unix level user management
replacement". A declaration holds a user name, a group name, and the groups a
user is a member of. Nothing else.

Leaves run in parallel with no order between them. A file that names an owner
must not run before that owner exists. An unknown owner is a fatal error at
`chown`.

## Decision

**A user or a group is a declaration file.** Each declaration is one TOML file
in `/etc/golem/users.d/`, named `user-<name>.toml` or `group-<name>.toml`.
golem writes it as an ordinary `file` glyph, mode 0644, owned by root. The
emet library `lib/Users.emet` builds it with `Users.user { name, groups }` and
`Users.group { name }`. golemd treats a file glyph directly in that directory
as a declaration. This is a rule about the path, not a new kind.

**A separate daemon applies the declarations.** `golem-usersd` runs as root
under its own systemd unit, ordered before `golemd.service`. It watches the
directory with inotify, and it answers `sync`, `check` and `id` requests on
`/run/golem-usersd.sock`. A sync creates groups, creates users, sets
memberships, deletes users, and then deletes groups. It uses `groupadd`,
`useradd`, `usermod`, `userdel`, `groupdel` and `groupmod`.

**usersd picks every id.** It assigns ids from 2000 to 59999. A user's uid
and the gid of its own group are the same number. usersd stores each
assignment in `/var/lib/golem-usersd/` and never gives the id to a different
name. A name that is deleted and declared again gets its old id back. A `uid`
or `gid` key in a declaration is an error.

**golemd waits for a sync.** In the batch pre-pass, after the apt batch,
golemd writes every declaration file that the attempt installs or replaces.
When the attempt holds at least one declaration, golemd then asks usersd to
sync and waits for the answer. It does this also when no declaration file
changed, so an apply puts back a managed account that drifted or that someone
deleted. When the attempt holds no declaration, golemd does not call usersd.
Only after the answer does the parallel unit phase start. So every user and
group exists before any leaf that names it runs. After the remove phase, and after a rollback that reversed
a declaration, golemd asks usersd to sync again.

**A failed declaration fails only its own unit.** usersd answers with one
result for each declaration. The unit that owns a failed declaration fails at
that step, and the step stores usersd's reason
([ADR 0064](0064-a-failed-wal-step-stores-its-failure.md)). When the attempt
wrote the file of a failed declaration, golemd always removes the file, also
under `on_exhaust = keep`. When the file did not change in the attempt, golemd
keeps it, and the unit still fails with usersd's reason. The next apply tries
the declaration again. Other units run as normal.

**A program reads an id with `Users.uidOf` and `Users.gidOf`.** Each returns a
host-filled value (`HostValue::UserId`, `HostValue::GroupId`). golemd asks
usersd for the number at apply time, under the write lock. When the name is an
account on the host that usersd did not create, usersd answers with the host's
id for it, for example 33 for `www-data`, and records nothing. For any other
name, usersd answers with its own id for the name, and assigns the id if it is
new. A plan and a poll only look the id up and never assign one. A poll counts an id that is not assigned yet as work, so a unit that was
held while usersd was down applies on the next poll.

**usersd never touches an account that it did not create.** A declaration
that names an existing account that usersd did not create fails. A managed
user may be a member of an existing group, such as `www-data`.

## Consequences

- golemd still owns four glyph kinds. A user is a file that golem writes and
  reverses like any other file.
- A user's home is `/home/<name>` and its shell is `/bin/bash`. usersd sets no
  password. usersd never creates or deletes the home directory. A program
  declares it as a `directory` glyph with an `owner`.
- usersd never runs `userdel -r`, so a removed user's files stay on the host.
  The id stays reserved, so the same name owns those files again when it comes
  back.
- `emetc` checks every name given to `Users.user`, `Users.group`,
  `Users.uidOf` and `Users.gidOf` at compile time, including each `groups`
  entry. A name must match `[a-z_][a-z0-9_-]*` and be at most 32 bytes.
- `file` and `directory` now take `owner` and `group`. `symlink` does not,
  because `Entry::Symlink` has no `Perms`.
- `golemctl plan --against-host` asks usersd to check the declarations. The
  verdict attaches to the declaration's own file glyph
  ([ADR 0058](0058-the-plan-reads-the-host-and-only-a-verdict-crosses-the-port.md)).
- A host that does not run usersd cannot apply a declaration. Every unit that
  owns a declaration fails with a reason that names usersd. In
  `--reconciler fake`, golemd does not call usersd.
- A crash after the pre-pass writes a declaration, but before its unit
  journals the claim, leaves a file with no journal entry. The apt batch has
  the same gap. `docs/TODO.md` tracks it.
- usersd is a second root daemon. Its socket is mode 0600 and owned by root.
- This is the base for sub-golems. This ADR does not build sub-golems,
  per-user sockets or cgroups.

## Alternatives considered

- **A fifth glyph kind in golemd.** The requirements recommended it. Rejected
  by Dr. Dub. It breaks the four-kind rule, and a separate daemon is the base
  for sub-golems.
- **`systemd-sysusers`.** Rejected. It can only add a user. It cannot change
  or delete one, so golem could not reverse its own change.
- **No wait.** usersd syncs on its own time, and golemd treats an unknown
  owner as a temporary failure that the next tick tries again. Rejected. An
  apply reports false failures, and a rollback is hard to reason about.
