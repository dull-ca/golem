# Design: declarative users and groups with golem-usersd

Date: 2026-12-07. Approved by Dr. Dub on 2026-12-07, with his rulings of the same day.
Branch: `feat/users`, on top of `feat/pushed-versions`.
Requirements: `docs/design/older-django-sites-requirements.md`, items R1, R2, R3 and R5.

## Terms

- **Declaration file.** One TOML file in `/etc/golem/users.d/` that names one user or one group.
- **usersd.** The new daemon `golem-usersd`. It runs as root and makes the local users and groups match the declaration files.
- **Sync.** One pass of usersd. A sync reads every declaration file and changes users and groups until they match.
- **Managed account.** A user or group that usersd created. usersd changes and deletes only managed accounts.

## Why

The older Django sites need a site user that `fab` logs in as. Golem cannot create users today, so a shell script does it (requirements R1 to R3).

There is also a long-term reason. Dr. Dub plans shared hosting with sub-golems. A sub-golem is a golem that one user runs. It manages a smaller tree of golem units, in a cgroup, through a socket that only that user can open. Sub-golems need real local users. This branch builds only the users. It does not build sub-golems or cgroups.

Dr. Dub wants users to be declarative, and he wants a separate daemon that watches files. Golem itself only writes those files, the same way it writes any file.

## Scope: names and membership only

Dr. Dub: "this is not a unix level user management replacement", and "aside from usernames, group names and user group membership what else are we defining? Nothing, I hope."

A declaration says only three things:

- a user name;
- a group name;
- which groups a user is a member of.

usersd decides everything else, and no declaration can change it:

- **Ids.** usersd picks every uid and gid. No one else controls ids.
- **Primary group.** Each user gets a group with the same name and the same number.
- **Home.** `/home/<name>`. usersd does not create or delete the directory. A program declares it as a `directory` glyph with `owner =` when it needs one.
- **Shell.** `/bin/bash`, so `fab` can log in over SSH.
- **Password.** Locked. Login is by SSH key only, through an `authorized_keys` file glyph owned by the user.

## Goals

- Golem creates and deletes local users and groups, and sets a user's group membership, from an emet program.
- A user that is deleted and then declared again gets the same uid back, so it owns its old files again.
- A unit can use a user's uid or gid as a number, for example in a container's `User=` line.
- Users and groups exist before any leaf that names them runs.
- emet `file` and `directory` accept `owner` and `group` (R3).
- A secret file can use mode 0640 when it names a group (R5).
- `plan --against-host` reports drift on users and groups.

## Non-goals

- Sub-golems, per-user sockets and cgroups.
- Any account field other than name and membership.
- Changing or deleting an account that usersd did not create.
- R4 (`daemon-reload` after a changed timer). It gets its own branch.

## Anti-goals

- **A unix user management replacement.** See the scope above.
- **Anyone else choosing ids.** An id in a declaration is an error.
- **A fifth reconciler kind.** A user is a file that golem writes. The four glyph kinds do not change.
- **Lost site data.** usersd never runs `userdel -r`, and it never deletes a home directory.
- **Silent wrong owners.** An apply must not finish with a file that is owned by root because its user did not exist yet.

## Approaches

1. **golemd waits for usersd (chosen).** golemd writes the declaration files before the leaves run. Then golemd asks usersd to sync and waits for the answer. usersd also watches the folder, so a hand edit takes effect.
2. **No one waits.** usersd syncs on its own time. golemd treats an unknown owner as a temporary failure and tries again on the next tick. An apply reports false failures, and rollback is hard to reason about. Rejected.
3. **A fifth glyph kind in golemd.** This was the recommendation in the requirements. Dr. Dub chose a separate daemon instead. It keeps the four kinds, and it is the base for sub-golems later. Rejected.

`systemd-sysusers` was also rejected. It can only add a user. It cannot change or delete one, so golem could not reverse its own change.

## Design

### Declaration files

Each user or group is one TOML file in `/etc/golem/users.d/`, mode 0644, owned by root.

```toml
# /etc/golem/users.d/user-inwardtravel.toml
kind = "user"
name = "inwardtravel"
groups = ["www-data"]
```

```toml
# /etc/golem/users.d/group-deploy.toml
kind = "group"
name = "deploy"
```

- A user declaration also creates the user's own group. A separate group declaration is only for a shared group.
- `groups` is the full list of supplementary groups. It is not a list of additions. A group in the list may be a managed group or one that already exists, such as `www-data`.
- Any other key is an error. A `uid` or `gid` key is an error with a message that says usersd picks ids.
- usersd ignores files that are not owned by root, or that other users can write. It reports them as errors.

The exact key names, the file name rule and the error text are the builder's call.

### Ids

- usersd assigns ids from a fixed range, 2000 to 59999. A user's uid and the gid of its own group are the same number. (Claude's call: the range and the equal numbers.)
- usersd stores each name-to-id assignment in `/var/lib/golem-usersd/`, and never forgets it. If a name is deleted and declared again, it gets the same id back. An id is never given to a different name.
- An id is assigned the first time a name is asked for, before the account exists. See "Ids in a program" below.
- If an id that usersd wants to use already belongs to an account it did not create, usersd skips that id.

### Accounts that usersd did not create

usersd never changes or deletes an account that it did not create. If a declaration names a user or group that already exists and is not managed, the declaration fails loudly. The one exception is membership: a managed user may be a member of an existing group, such as `www-data`. That changes the managed user's membership, not the existing group's other fields.

### emet

A new library `lib/Users.emet` adds:

- `user { name, groups }` and `group { name }`. Each returns an ordinary `file` glyph at the declaration path, with the TOML as its contents. An author puts it in a leaf like any other glyph.
- `uidOf "name"` and `gidOf "name"`. Each returns a host-filled value: golemd fills in the number on the host at apply time, the same way it fills in an image tag (ADR 0060). This adds `HostValue::UserId { name }` and `HostValue::GroupId { name }` to `scroll-format`. Manifest format 6 is not released yet, so the new variants go into format 6 without another bump.

R3 adds `owner` and `group` fields to the `file` and `directory` constructors. Each field is an optional `String`. `eval::perms_from_mode` reads them into `Perms`. The wire slots already exist.

`symlink` does not get the fields. `Entry::Symlink` has no `Perms`, so adding them would change the wire format. The sites do not need an owned symlink. (Claude's call.)

With R3, the rule for secrets changes (R5). A secret file can use mode 0640 if it names a group. The existing check `readable_beyond_owner` already allows this. Tests must reach the rule through a program, not by building `Perms` by hand.

### golemd: declaration files first, then a sync

golemd treats a filesystem glyph whose path is in `/etc/golem/users.d/` as a declaration. This is a rule about the path. It is not a new kind.

When golemd fills in host values, it asks usersd for each `uidOf` and `gidOf` name. usersd assigns the id if it is new. This happens under the write lock, where image tags are resolved today. A plan uses a read-only lookup and shows an id that is not assigned yet as unknown.

The foreman's batch pre-pass (`Reconciler::prepare`, ADR 0034 §3) gets a second step after the apt batch:

1. Write every declaration glyph that the attempt installs or replaces.
2. Ask usersd to sync, through its socket, and wait for the answer.
3. Only then start the parallel unit phase.

Each declaration glyph still belongs to its unit, and the unit journals its own inverse. The apt batch already solves this with a claim set (`PrepareOutcome::batch_installed`). Declarations use the same pattern.

A sync answers with one result for each declaration. A failure stays inside its unit, so golem's leaf isolation holds (Claude's call, after review):

- The unit that owns a failed declaration fails at that declaration's step. The step stores usersd's reason (ADR 0064). The unit rolls back, which reverses the declaration file, and golemd asks usersd to sync again.
- Other units run as normal. A unit that names an owner that does not exist still fails at its own `chown`, as it does today. So no file is ever left owned by root by mistake.
- If usersd is not running, every unit that owns a declaration fails with a reason that names usersd. Units without declarations run as normal.

Today the foreman ignores a `prepare` error and lets each unit classify the failure (foreman.rs). Declarations follow that path: the sync result goes into the prepare outcome, and each unit's own declaration step reads its result. The usersd client belongs to `HostReconciler`. In fake-reconciler mode, golemd does not call usersd.

Removals and rollbacks also change declaration files. After the cross-unit remove phase, and after any rollback that reversed a declaration, golemd asks usersd to sync again. Removing a user after the leaves are removed means the user's files are gone or released first.

A scoped reconcile (a poll, ADR 0061) still asks for a full sync. Declarations outside the scope already match, so the sync does not change them.

The builder decides the exact hook points and whether a declaration that only a rollback changed needs its own claim.

### golem-usersd

`apps/golem-usersd` is a new binary in the workspace. It runs as root under its own systemd unit, `packaging/golem-usersd.service`, and is ordered before `golemd.service`.

- **Socket.** `/run/golem-usersd.sock`, mode 0600, owned by root. It accepts `sync`, `check` and `id` requests. Each answer is one JSON object. The builder chooses the framing. It may use HTTP over the socket, the same way golemd does.
- **Watch.** usersd watches `/etc/golem/users.d/` (inotify) and runs a sync after a change. It also runs one sync at start.
- **Sync.** A sync works in this order: create groups, create users, set memberships, delete users, then delete groups. It uses `groupadd`, `useradd`, `usermod`, `userdel` and `groupdel`. It never uses `userdel -r`. One sync runs at a time, under a lock inside usersd. usersd does not hold `/etc/.pwd.lock` itself, because each tool takes that lock.
- **New accounts** are created with the assigned id, a locked password, home `/home/<name>` without creating it (`useradd -M`), and shell `/bin/bash`.
- **Removal.** When a declaration file is gone, usersd deletes the managed user or group. The id assignment stays.
- **Drift.** If a managed account's id, primary group, home, shell or membership no longer matches, a sync puts it back.
- **Check.** A `check` request compares the files with the host and returns a verdict for each declaration, without any changes. golemd's `plan --against-host` uses it to report drift (ADR 0058: only a verdict crosses the port). The verdict attaches to the declaration's own file glyph. This changes the plan response between golemd and golemctl, not the manifest.

### R3 fixes in golemd

- `write_file_atomic` already sets a declared owner and group on the temporary file before the rename. The bug is an unset owner or group: the temporary file is created by root, so a rewrite makes a user's file owned by root. The fix: when the owner or group is unset, a rewrite keeps the owner and group of the file it replaces. The inverse capture must record that ownership.
- When golemd creates a missing parent directory, the parent takes the owner and group of its nearest existing ancestor.

### Packaging and docs

- `flake.nix` builds `golem-usersd` like `golem-hookd`, and adds it to the combined output.
- A NixOS or golem-do unit runs it. The builder follows what `golem-hookd` does.
- A new ADR records this design: users are declaration files that a separate daemon applies, usersd picks every id, golemd waits for a sync, and the four glyph kinds stay. It names the sub-golem plan as the long-term reason.
- `docs/TODO.md` marks the owner/group gap as closed.
- The website gets a guide for users and groups, and the filesystem page documents `owner` and `group`.

## Decisions

Dr. Dub:

- A separate daemon watches declaration files, and golemd waits for its sync.
- usersd picks every id. A declaration never names an id.
- A declaration holds only names and group membership.

Claude:

- TOML, with one file for each user or group.
- The id range 2000 to 59999, and a uid equal to its own group's gid.
- Home `/home/<name>`, not created by usersd; shell `/bin/bash`; password locked.
- usersd never touches an account it did not create.
- `symlink` gets no owner fields.
- A failed declaration fails only its own unit.
- User drift shows on the declaration's file glyph in the plan.
- R3 and R5 are on this branch. R4 is not.

## Left to the builder

- The TOML keys and the error text.
- The socket protocol framing.
- The exact foreman hook points and the claim mechanism for declarations.
- How usersd reads `/etc/passwd` and `/etc/group` (a library or a parser).
- The test seams: usersd's host commands need a fake, the same way golemd's reconcilers have one.
