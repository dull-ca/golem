# golem-usersd Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Golem declares local users, groups and group membership. A new root daemon, golem-usersd, applies them and picks every id.

**Architecture:** emet `Users.user` / `Users.group` compile to ordinary `file` glyphs in `/etc/golem/users.d/`. golemd writes those files in its batch pre-pass, asks usersd to sync over a root-only unix socket, and gives each unit its own declaration result. `Users.uidOf` / `Users.gidOf` are host-filled values (like image tags) that golemd fills from usersd. Also on this branch: emet `owner`/`group` on `file` and `directory`, and two golemd ownership fixes.

**Tech Stack:** Rust workspace (golemd, emet, scroll-format, new `golem-usersd`, new `libs/usersd-wire`), serde/serde_json, toml, inotify, cargo-hakari workspace-hack.

**Spec:** `docs/superpowers/specs/2026-12-07-golem-usersd-design.md`. Read it before any task. The spec wins over this plan.

## Global Constraints

- No agent writes or edits a code comment (`//`, `///`, `//!`). Where one seems needed, add a record under `docs/comment-desires/` (next free number) instead.
- Implementers do not run git write commands. A separate historian step commits.
- Never push. Never touch branches other than `feat/users`.
- Red-green TDD: write the failing test, see it fail, then fix.
- `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo test --workspace` green after every task.
- New or changed dependencies: regenerate workspace-hack with `nix shell nixpkgs#cargo-hakari -c cargo hakari generate`, and add the `workspace-hack` dependency to any new crate.
- Manifest stays `FORMAT_VERSION = 6` (unreleased). New `HostValue` variants are appended after `ImageTag`, never inserted before it.
- A declaration holds only: a user name, a group name, a user's supplementary groups. Any other key, and especially `uid` or `gid`, is an error.
- Ids come from 2000 to 59999 inclusive. A user's uid equals the gid of its own group. An assignment is never forgotten and never given to another name.
- New account: locked password, home `/home/<name>` not created (`useradd -M`), shell `/bin/bash`.
- usersd never changes or deletes an account it did not create, and never runs `userdel -r`.
- Declaration folder `/etc/golem/users.d/`; files `user-<name>.toml` and `group-<name>.toml`, mode 0644, root-owned. Socket `/run/golem-usersd.sock`, mode 0600. State `/var/lib/golem-usersd/`. All three are configurable by CLI flag for tests.
- Prose (docs, ADRs, commit messages) uses ASD-STE100 plain English: short sentences, active voice, one word per meaning. The style file `~/.claude/output-styles/plain-english.md` does not exist; these rules replace it.

## Review Focus

1. Two declarations in one apply where a user's `groups` names a group declared in another unit: the sync creates groups before users, so both succeed.
2. A name that already exists on the host and was not created by usersd (for example `www-data` declared as a user): that declaration fails loudly, other declarations in the same sync still apply.
3. A user removed and declared again gets the same uid; a different new name never gets that uid.
4. usersd is not running during an apply: only units that own a declaration fail, with a reason that names usersd; other units settle.
5. A rollback of a unit whose declaration was applied: the declaration file is reversed and a second sync deletes the account.

Each line has a test in the task that owns it: 1, 2, 3 in Task 4; 4, 5 in Task 8.

---

### Task 1: emet `owner` and `group` on `file` and `directory`

**Files:** `apps/emet/src/parser.rs` (`build_constructor`), `apps/emet/src/ast.rs` if the constructor node needs fields, `apps/emet/src/eval.rs` (`perms_from_mode` and its callers), emet tests.

**Interfaces:** Produces surface fields `owner : String` and `group : String`, both optional, on `file { path, contents, mode }` and `directory { path, mode }`. `symlink` stays `{ path, target }` and rejects `owner`/`group` with the existing unknown-field error.

- [ ] Failing tests, each compiling a real emet program (not building `Perms` by hand):
  - `a_file_with_owner_and_group_lowers_both_names`: `file { path = "/srv/a", contents = "x", mode = "0640", owner = "inwardtravel", group = "www-data" }` gives `Perms { mode: 0o640, owner: Some("inwardtravel"), group: Some("www-data") }`.
  - `a_directory_with_owner_lowers_it`: `directory { path = "/home/inwardtravel", mode = "0750", owner = "inwardtravel" }` gives `owner: Some("inwardtravel"), group: None`.
  - `a_file_without_owner_keeps_none`: existing programs lower exactly as before.
  - `a_secret_at_0640_compiles_when_a_group_is_named` and `a_secret_at_0640_is_refused_without_a_group`.
  - `a_symlink_rejects_owner`.
- [ ] Implement. Update the eval doc text in `docs/TODO.md` only through the docs task; do not edit comments.
- [ ] Verify: `cargo test -p emet`, clippy clean.

### Task 2: golemd keeps ownership on rewrite and on new parents

**Files:** `apps/golemd/src/reconcilers.rs` (`write_file_atomic` ~1290, `apply_perms` ~1224, `create_missing_components` / parent creation ~1022 and ~1392), its tests.

- [ ] Failing tests (use a temp dir; tests that need a non-root owner may compare against the test process's own uid/gid and a second group the process belongs to, or assert the `chown` arguments through the existing seam):
  - `a_rewrite_with_no_owner_keeps_the_existing_owner_and_group`.
  - `a_rewrite_inverse_restores_the_prior_owner`.
  - `a_missing_parent_takes_the_owner_of_its_nearest_existing_ancestor`.
- [ ] Implement: when `Perms.owner` or `Perms.group` is `None` and the target exists, the temporary file gets the target's current uid/gid before the rename. New parent components take the uid/gid of the nearest existing ancestor.
- [ ] Verify: `cargo test -p golemd`, clippy clean.

### Task 3: `libs/usersd-wire` — the socket protocol and its client

**Files:** Create `libs/usersd-wire/` (`Cargo.toml`, `src/lib.rs`), add to workspace members and `[workspace.dependencies]`.

**Interfaces (Produces):**
```rust
pub enum Request { Sync, Check, Id { name: String, kind: AccountKind, assign: bool } }
pub enum AccountKind { User, Group }
pub enum DeclarationResult { Applied, Unchanged, Failed { reason: String } }
pub enum CheckVerdict { Matches, Drifted { what: String }, Missing, Failed { reason: String } }
pub struct SyncAnswer { pub results: BTreeMap<String, DeclarationResult> }   // key: declaration file name, e.g. "user-inwardtravel.toml"
pub struct CheckAnswer { pub verdicts: BTreeMap<String, CheckVerdict> }
pub enum IdAnswer { Id(u32), NotAssigned, Failed { reason: String } }
pub enum Response { Sync(SyncAnswer), Check(CheckAnswer), Id(IdAnswer), Error { reason: String } }
pub trait UsersdClient: Send + Sync { fn call(&self, request: &Request) -> Result<Response, ClientError>; }
pub struct SocketClient { /* path */ }  impl SocketClient { pub fn new(path: impl Into<PathBuf>) -> Self }
pub struct ClientError(pub String);   // Display names the socket path and the cause
pub fn declaration_file_name(kind: AccountKind, name: &str) -> String;   // "user-<name>.toml" / "group-<name>.toml"
pub const DECLARATION_DIR: &str = "/etc/golem/users.d";
pub const SOCKET_PATH: &str = "/run/golem-usersd.sock";
```
Framing: one JSON `Request` per line on a `std::os::unix::net::UnixStream`, one JSON `Response` line back, then close. `SocketClient` uses a 60 s read timeout. All types derive `Serialize, Deserialize, Debug, Clone, PartialEq`.

- [ ] Failing tests: round-trip each `Request`/`Response` through JSON; `SocketClient` against a test `UnixListener` thread returns the served `Response`; a missing socket gives a `ClientError` whose text contains the path.
- [ ] Implement. Regenerate workspace-hack.

### Task 4: golem-usersd core — declarations, ids, sync and check

**Files:** Create `apps/golem-usersd/` (`Cargo.toml`, `src/lib.rs`, `src/declarations.rs`, `src/ids.rs`, `src/host_accounts.rs`, `src/sync.rs`), tests in `apps/golem-usersd/tests/sync.rs`.

**Interfaces:**
- Consumes: `usersd_wire` types (Task 3).
- Produces:
  - `pub fn read_declarations(dir: &Path) -> BTreeMap<String, Result<Declaration, String>>` keyed by file name. Rejects unknown keys, `uid`/`gid` keys (message says usersd picks ids), a name that does not match the file name, and files that are not root-owned or are group/other-writable (ownership check behind a seam so tests can run unprivileged).
  - `pub enum Declaration { User { name: String, groups: Vec<String> }, Group { name: String } }`
  - `pub struct IdBook` stored as JSON in `<state>/ids.json`: `pub fn open(state: &Path) -> Result<Self, String>`, `pub fn lookup(&self, kind, name) -> Option<u32>`, `pub fn assign(&mut self, kind, name, taken: &dyn Fn(u32) -> bool) -> Result<u32, String>`. Range 2000..=59999. A user's assignment also reserves that number as its own group's gid. Write is atomic (temp file + rename).
  - `pub struct Managed` in `<state>/managed.json`: the set of user and group names usersd created.
  - `pub trait AccountHost: Send + Sync` — reads passwd/group entries and runs `groupadd`, `useradd`, `usermod`, `userdel`, `groupdel`. `pub struct SystemHost` (real: parses `/etc/passwd` and `/etc/group`, runs the tools) and a `FakeHost` for tests (in-memory tables, records command lines).
  - `pub struct Usersd { /* dir, state, host */ }` with `pub fn sync(&self) -> SyncAnswer`, `pub fn check(&self) -> CheckAnswer`, `pub fn id(&self, kind, name, assign: bool) -> IdAnswer`. One internal `Mutex` serializes these.
- Sync order: create groups, create users (`useradd -M -u <id> -g <id> -d /home/<name> -s /bin/bash` with password locked), set memberships (`usermod -G <full list>`), delete users no longer declared (`userdel`, never `-r`), delete groups no longer declared (`groupdel`). Only managed names are changed or deleted. Drift on a managed account (uid, primary gid, home, shell, membership) is put back.

- [ ] Failing tests against `FakeHost` (names from the spec):
  - `a_declared_user_is_created_with_its_own_group_and_equal_ids` (uid 2000, gid 2000, home `/home/inwardtravel`, shell `/bin/bash`, `-M`, no `-r` anywhere).
  - `groups_are_created_before_users_that_name_them` (Review Focus 1).
  - `a_name_that_exists_and_is_not_managed_fails_and_others_apply` (Review Focus 2).
  - `a_removed_user_is_deleted_without_its_home_and_keeps_its_id`; `a_user_declared_again_gets_its_old_uid`; `a_new_name_never_gets_a_used_uid` (Review Focus 3).
  - `an_id_taken_by_an_unmanaged_account_is_skipped`.
  - `a_uid_key_is_an_error_naming_usersd`; `an_unknown_key_is_an_error`.
  - `membership_in_an_existing_group_is_allowed` (`www-data`).
  - `drift_on_a_managed_user_is_put_back`; `check_reports_drift_without_changing_anything`.
  - `id_with_assign_false_on_a_new_name_is_not_assigned`.
- [ ] Implement. Dependencies: `serde`, `serde_json`, `toml`, `usersd-wire`, `workspace-hack`. Regenerate workspace-hack.

### Task 5: golem-usersd daemon, packaging

**Files:** `apps/golem-usersd/src/main.rs`, `apps/golem-usersd/src/server.rs`, `apps/golem-usersd/src/watch.rs`, `packaging/golem-usersd.service`, `flake.nix`, `packaging/golemd.service` (add `After=`/`Wants=golem-usersd.service`).

- [ ] Failing tests: `server` answers `Sync`, `Check` and `Id` on a socket in a temp dir (using `FakeHost`); the socket file is created with mode 0600; a stale socket file is replaced at start; a change to a file in the watched dir triggers a sync (watch loop test with a short debounce).
- [ ] Implement: clap flags `--declarations <dir>` (default `DECLARATION_DIR`), `--socket <path>` (default `SOCKET_PATH`), `--state <dir>` (default `/var/lib/golem-usersd`). One sync at start. inotify watch on the declarations dir, debounced 500 ms. Each connection handled on its own thread; `Usersd`'s mutex serializes work.
- [ ] `packaging/golem-usersd.service`: `Type=simple`, runs as root, `Before=golemd.service`, `StateDirectory=golem-usersd`, `RuntimeDirectory` not used (socket is in `/run`). Follow `golem-hookd.service` style.
- [ ] `flake.nix`: build `golem-usersd` like `golem-hookd`, add to the combined output and its description, and to the two `inherit` lists. Verify `nix flake check` at the end of the task.

### Task 6: host-filled ids on the wire and in emet

**Files:** `libs/scroll-format/src/scroll.rs` (`HostValue`), `apps/emet/src/secrets.rs`, `apps/emet/src/prelude.rs`, `apps/emet/src/eval.rs` (where `Registry.latestTag` becomes a `Chunk::Resolve`), new `lib/Users.emet`, emet tests.

**Interfaces (Produces):**
- `HostValue::UserId { name: String }` and `HostValue::GroupId { name: String }`, appended after `ImageTag`.
- emet: `Users.uidOf : String -> String` and `Users.gidOf : String -> String` (host-filled, decimal text), built the same way as `Registry.latestTag`.
- `lib/Users.emet`: `user : { name : String, groups : List String } -> Glyph` and `group : { name : String } -> Glyph`. Each returns `file { path = "/etc/golem/users.d/user-<name>.toml" (or `group-`), contents = <TOML>, mode = "0644", owner = "root", group = "root" }`. TOML exactly: `kind = "user"\nname = "<name>"\ngroups = ["a", "b"]\n` and `kind = "group"\nname = "<name>"\n`. If the module name `Users` clashes with the builtin namespace, the implementer picks the smallest fix that keeps the author spelling `Users.user`, `Users.group`, `Users.uidOf`, `Users.gidOf`, and reports it.

- [ ] Failing tests: an `uidOf "inwardtravel"` inside file contents compiles to `Chunk::Resolve(HostValue::UserId { name: "inwardtravel" })`; `Users.user { name = "inwardtravel", groups = ["www-data"] }` compiles to the exact path, TOML, mode and owner above; postcard round-trip of the new variants; existing `ImageTag` manifests decode unchanged.
- [ ] Implement.

### Task 7: golemd fills uids and gids from usersd

**Files:** `apps/golemd/src/image_tags.rs` (`resolve_scroll*`, `resolve_unit`), `apps/golemd/src/foreman.rs` (construction and the resolve call ~487), `apps/golemd/src/main.rs` (wire a `SocketClient` in host mode; none in fake mode), tests in `apps/golemd/tests/user_ids.rs`.

**Interfaces:**
- Consumes: `usersd_wire::{UsersdClient, Request::Id, IdAnswer}` (Task 3); `HostValue::UserId/GroupId` (Task 6).
- Produces: the resolver takes `ids: &dyn AccountIds` where `pub trait AccountIds: Send + Sync { fn id(&self, kind: AccountKind, name: &str, assign: bool) -> Result<u32, String>; }`; `pub struct UsersdIds<C: UsersdClient>`; `pub struct NoUsersd` (fake mode: every lookup fails with "no golem-usersd in fake mode").
- An apply calls with `assign = true` under the write lock. A plan calls with `assign = false`; `NotAssigned` shows as unresolved with reason "uid of <name> not assigned yet". A lookup failure holds the unit with a reason naming usersd, exactly as an unreachable registry holds it.

- [ ] Failing tests with a fake `AccountIds`: a unit with `uidOf "inwardtravel"` deploys contents with `2000`; plan with an unassigned name reports it unresolved and does not assign; usersd unreachable holds only that unit and stores the reason (ADR 0064).
- [ ] Implement.

### Task 8: declarations in the pre-pass, per-unit results, resync

**Files:** `apps/golemd/src/reconciler.rs` (`PrepareOutcome`), `apps/golemd/src/reconcilers.rs` (`HostReconciler::prepare`), `apps/golemd/src/foreman.rs` (claim handling, after the cross-unit remove phase, after a rollback), tests in `apps/golemd/tests/user_declarations.rs`.

**Interfaces:**
- Consumes: `UsersdClient` (Task 3).
- Produces: `PrepareOutcome.declarations: BTreeMap<String, DeclarationResult>` (key: path), `PrepareOutcome.declarations_written: BTreeSet<String>` (paths the pre-pass changed, for claims like `batch_installed`). A glyph is a declaration when it is a filesystem `File` whose path's parent is `/etc/golem/users.d`.
- Behavior: the pre-pass writes every installed or replaced declaration, then calls `Sync` once. Each unit's declaration step records the real inverse (claim) and fails with the stored reason if its result is `Failed`. usersd unreachable: every declaration result is `Failed { reason }` naming usersd and the socket path. After the cross-unit remove phase, if any declaration was removed, call `Sync` again. After a rollback that reversed a declaration, call `Sync` again. A scoped reconcile still sends a full `Sync`. In fake-reconciler mode none of this calls usersd.

- [ ] Failing tests with a fake `UsersdClient` recording calls:
  - `declarations_are_written_and_synced_before_any_unit_runs`.
  - `a_failed_declaration_fails_only_its_unit_with_the_usersd_reason`.
  - `usersd_down_fails_only_units_that_own_declarations` (Review Focus 4).
  - `a_rolled_back_declaration_is_reversed_and_synced_again` (Review Focus 5).
  - `removing_a_declaration_syncs_after_the_remove_phase`.
  - `a_rewritten_declaration_journals_its_real_inverse`.
- [ ] Implement.

### Task 9: `plan --against-host` shows user drift

**Files:** `apps/golemd/src/observe.rs`, `apps/golemd/src/reconcilers.rs` (`observe`), `apps/golemctl/src/plan.rs`, tests in `apps/golemd/tests/plan_against_host.rs` and golemctl render tests.

- [ ] Behavior: for each declaration op, `observe` calls `Check` once per plan and maps the declaration's verdict onto its glyph: file matches and `Matches` → `Realized`; `Drifted { what }` → `Divergent` with `what` shown in the plan; `Missing` → `Absent`; failure or usersd down → `Unknown` with the reason. Extend `Unknowable` (or the verdict's detail) as needed; this changes the golemd↔golemctl plan response only.
- [ ] Also fix the small gap found earlier: with `--detail`, the `--against-host` unknown list (`plan.rs` ~564) shows every entry instead of "… and N more".
- [ ] Failing tests for each mapping, and for `--detail` showing all unknown entries.
- [ ] Implement.

### Task 10: docs

Documenter task (`lw:documenter`), after Tasks 1–9.

- [ ] New ADR (next number after 0064): users and groups are declaration files that golem-usersd applies; usersd picks every id; golemd waits for a sync; a failed declaration fails only its unit; the four glyph kinds stay; sub-golems are the long-term reason. Status: accepted, decided by Dr. Dub.
- [ ] Amend ADR 0019 status: owner/group now authorable on `file` and `directory`, not `symlink`.
- [ ] `docs/TODO.md`: mark the owner/group gap closed; note R4 as open.
- [ ] Website: a guide page for users and groups (declaring, `uidOf` in a Quadlet `User=`, membership, what usersd never does); the filesystem reference documents `owner` and `group`; the install/packaging page lists `golem-usersd.service`.
- [ ] Docs gate passes (`sites/website` build).

### Task 11: final verification

- [ ] `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, docs gate, `nix flake check`. Record counts in the ledger.
