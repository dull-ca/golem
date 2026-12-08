# Requirements: running the older Django sites on golem

The older strabs Django sites, such as inwardtravel.com and sledisland.com, are moving to new DigitalOcean droplets that boot the golem-do image. Golem configures each host. The sites' own `fab` deploy keeps working unchanged: it logs in over SSH as the site user, rsyncs a release, builds the venv and restarts gunicorn.

A test on 2026-12-07 ran both sites side by side on one golem-do v1.0.1 VM (golemd 0.5.0). Golem applied a 90-glyph manifest. A shell script did the steps golem cannot do yet. These requirements close that gap.

## The host shape

| Part | Runs as | Golem resources |
|---|---|---|
| `uv` | static binary, installed by hand or baked into the image | none |
| Python 3.9, pipenv, poetry | a oneshot unit running `uv python install 3.9` and `uv tool install` | `file`, `systemdService` |
| Build packages (`gcc dpkg-dev zlib1g-dev libjpeg-dev virtualenv tzdata tzdata-legacy locales-all`) | apt | `aptPackage` |
| Site user, e.g. `inwardtravel` | a login user that `fab` connects as | **missing** |
| gunicorn | a host systemd unit from the fab-deployed venv, on a unix socket | `file`, `systemdService` |
| nginx | a Podman container for each site, running as the site's uid:gid, with read-only mounts | Quadlet |
| PostgreSQL | a Podman container for each site, published on `127.0.0.1` only | Quadlet |
| Traefik | the ingress container, routing each hostname to its site's nginx | Quadlet |
| sudoers subset | `/etc/sudoers.d/<site>`, letting the user restart its own units | `file` |

## Required

### R1. Users and groups

Golem must create, change and delete local users and groups.

- A user has a name, a uid, a primary group, supplementary groups, a home directory and its mode, and a shell. A group has a name and a gid.
- Pin uids and gids. The nginx container runs as the site's uid, and that number is written in the manifest. A recreated user must own the old files again.
- A user or group that existed before golem, such as `www-data` or `postgres`, is never deleted. If golem changes one, reversing the change restores the values that were there before.
- Changing any attribute that golem manages makes golem replace or change the user.
- Removing a user that golem created runs `userdel`. Decide whether the home directory goes too, and what happens to files the uid still owns.
- Edits to `passwd` and `group` take a lock, the way the apt batch does.
- `plan --against-host` reports drift on users and groups.

Recommendation: a new glyph kind, not an emet library over `systemd-sysusers`. sysusers can only add a user. It cannot change or delete one, so golem could not reverse its own changes. This overrides golem's "no fifth resource kind" rule, so it needs an ADR, and it bumps `FORMAT_VERSION` from 5 to 6.

### R2. Users and groups exist before anything that names them

The user and group steps run before every leaf, in the same way as the apt batch. Today an unknown owner is a fatal error, and leaves run in parallel with no ordering between them.

### R3. File and directory owners in emet

`file`, `directory` and `symlink` accept `owner` and `group` in emet. golemd already resolves names, runs `chown` and restores owners on rollback. Only the emet parser lacks the fields (golem's `docs/TODO.md:384-413`).

In the test, these had to be root-owned or created by a script:

- the site's home, mode 0750, and the site tree under it;
- the site's SSH key file. The test worked around it with root-owned `/etc/ssh/authorized_keys/<site>` and an `AuthorizedKeysFile` drop-in.

Two related fixes:

- When golem rewrites an existing file, the temp file is never `chown`ed before the rename, so the file turns root-owned. The ownership check misses this, because an unset owner matches anything.
- A missing parent directory is created root-owned. With R3, a parent needs either an explicit owner or the owner of its nearest existing ancestor.

### R4. `daemon-reload` after a changed `.timer`, `.socket`, `.path` or `.mount`

Golem reports success, but systemd keeps running the old unit (golem's uncommitted `docs/TODO.md:578-607`). Each site's cron jobs become timers, such as `clearsessions`, the database dumps and the mail queue, so a timer change must take effect.

## Wanted, not blocking

- **R5. A secret file readable by a group.** A secret is allowed only at mode 0600 today, because no group can be named. With R3, mode 0640 with a named group should be allowed.
- **R6. `ReloadSignal=` in the Quadlet library.** Podman 5.4's Quadlet on Debian 13 rejects it. The test used `ExecReload=podman kill --signal HUP` instead. Check whether `lib/Quadlet.emet` emits it.
- **R7. Validate sudoers.** Nothing runs `visudo -c` on a sudoers drop-in, so a bad file breaks sudo for every user.

## Not needed

These sites need none of the following: debconf preseeding, apt version pins, binary files, postfix, fail2ban, ufw or certbot. Traefik handles TLS, and the image's nftables replaces ufw.

## Evidence

The test report, manifest, user script and logs are in
`/tmp/claude-1000/-home-lakin-work-repos-strabs-strabs-iac/96883401-2395-4d98-acb7-33287f26ddd0/scratchpad/debian13-podman/`.
Start with `RESULTS.md`; `missing/site-user.sh` is everything R1–R3 replace.
Golem's capability survey is beside it, in `golem-capabilities.md`.
Both live under `/tmp`, so copy them before a reboot.
