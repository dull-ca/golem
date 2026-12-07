# Converge Services and Moving Image Versions Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Four stacked branches for the next release: (A) apply starts a declared service that is down, (B) container images may name a semver range that golemd resolves at apply time, (C) a per-service poll interval in the manifest drives a scoped reconcile on a schedule, (D) a per-service webhook lets CI push a new version and have it deployed.

**Architecture:** A adds a converge step for `Noop` `systemdService` glyphs, journaled beside the restart bracket and kept out of the applied fold. B adds a host-resolved hole to the wire `Text` (`Chunk::Resolve(HostValue)`); golemd substitutes a concrete tag before diffing, so content ids cover the real tag and the existing `Replace` + restart bracket + inverse machinery does the rest. C and D both feed a new `ReconcileScope::Units` reconcile of the stored, unresolved scroll — C from a timer, D from an authenticated push that records a version durably.

**Tech Stack:** Rust (golemd, scroll-format, emetc), `semver` 1.0.28 (already in `Cargo.lock`), `skopeo list-tags` via `CommandRunner`, axum (hook listener), Emet (`lib/Quadlet.emet`).

**Spec:** this conversation's decisions (2026-12-06), recorded per branch in ADRs 0059–0062 (Task A1, B1, C1, D1).

## Global Constraints

- Branches stack: `fix/converge-declared-services` ← `feat/image-version-ranges` ← `feat/scheduled-reconcile` ← `feat/pushed-versions`, all off `main`. Git through `lw:historian`; code through `lw:implementer` (zero comments); ADRs through `lw:adr`; prose through `lw:documenter`.
- `FORMAT_VERSION` goes 5 → 6 exactly once, in Task B2. C2 and D2 change the v6 encoding again; v6 is unreleased until the release tag, so no further bump.
- New wire variants/fields are appended after existing ones (postcard order is the encoding).
- No fifth glyph kind. Resolution and pushes are golemd behavior over existing glyphs.
- Resolution happens in golemd only (it alone holds registry auth). Tag listing is `skopeo list-tags docker://<image>`; skopeo is a host prerequisite, documented like podman's registry config.
- golem never undoes a converge/start: those steps carry `Inverse::Nothing` and never enter `wal::applied_outcomes` or rollback.
- Hosts poll and accept pushes independently; brief cross-fleet tag skew is accepted.

## Review Focus

1. **A converge must not overwrite the original inverse.** Install recorded `prior_enabled=false`; a later converge that sees `prior_enabled=true` must not become the latest `Apply` for the key, or removal would leave the unit enabled. Test in A3.
2. **A tag that rolls back is retried every poll.** A new tag that fails to start rolls back to the old one; the next poll resolves the same new tag and retries. Expected: one failed attempt per interval, the old tag kept running, and the report names the tag. Test in C3.
3. **Registry unreachable / skopeo missing / no tag matches the range.** Only the affected leaf unit fails (Retryable, message names image and range); siblings proceed; nothing is removed. Test in B6.
4. **Push of a version outside the range, a tag not in the registry, a wrong token, or an unknown hook.** Rejected before any reconcile, with a distinct status (422 / 422 / 401 / 404); nothing is recorded. Test in D4.
5. **Poll or push during an in-flight reconcile.** A poll skips that tick; a push is recorded and its reconcile is queued for the next tick rather than lost. Test in C3/D4.

---

## Branch A — `fix/converge-declared-services`

### Task A1: ADR 0059 — apply converges a declared service that is down

**Files:** Create `docs/adr/0059-apply-converges-a-declared-service-that-is-down.md`; add back-pointers in 0036, 0057, 0058.

- [ ] Invoke `lw:adr`. Decision: on apply, a `Noop` `systemdService` is probed (`is-enabled`, `is-active`); if either fails, golem clears a latched failure, `daemon-reload`s, `enable --now`s (generated-unit `start` fallback), journaled as `WalAction::Converge` keyed `converge:<unit>`, `Inverse::Nothing`, outside the applied fold and rollback. A failed converge fails its leaf unit through the normal retry/on_exhaust path. Plan `--against-host` predicts a `start` line. Cost: two probes per declared service per apply (the plan already pays them).
- [ ] Commit.

### Task A2: `Reconciler::converge_service`

**Files:** Modify `apps/golemd/src/reconciler.rs`, `apps/golemd/src/reconcilers.rs`, `apps/golemd/src/fake_reconciler.rs`.

**Interfaces — Produces:**
- `fn converge_service(&self, unit: &str, sink: &mut CommandSink<'_>) -> EnactResult<bool>` on `Reconciler`; default `Ok(false)`. `true` = golem started/enabled something.
- `HostReconciler` implements it by sharing a factored `bring_up(unit, sink) -> EnactResult<bool /* started_only */>` with `apply_systemd`, which keeps its own inverse capture.
- `FakeReconciler` gains `stop_unit(&self, unit)` test knob and implements `converge_service` against its fake state.

- [ ] Failing tests in `reconcilers.rs` test module: `converge_is_probe_only_for_a_running_unit` (log == `is-enabled app`, `is-active app`); `converge_starts_an_enabled_inactive_unit` (`enable --now app` issued, returns `true`); `converge_clears_a_latched_failure_first` (`reset-failed` before `enable --now`); `converge_starts_a_generated_unit` (stderr "transient or generated" → `start app`); `converge_failure_is_retryable`.
- [ ] Run `cargo test -p golemd converge_` — FAIL.
- [ ] Implement.
- [ ] Run — PASS; `cargo test -p golemd` green.
- [ ] Commit.

### Task A3: foreman enacts converge for `Noop` services

**Files:** Modify `apps/golemd/src/journal.rs` (`WalAction::Converge`, appended), `apps/golemd/src/foreman.rs` (`enact_one` `Noop` arm; `next_reversible`/`redrive_intended` treat `Converge` like `Restart`), `apps/golemd/src/wal.rs` (`applied_cid` arm), `apps/golemd/src/projection.rs` (`"converge"` / `GlyphAction::Start`). Test: `apps/golemd/tests/converge_declared_service.rs`.

**Interfaces — Consumes:** A2 `converge_service`. **Produces:** `GlyphAction::Start` (report/plan line), `WalAction::Converge`.

- [ ] Failing tests:
  - `a_stopped_declared_service_is_started_by_the_next_apply` — apply M, `fake.stop_unit("app.service")`, apply M again → unit running, report line for `systemd:app.service` is `Start`, `changed`.
  - `a_running_declared_service_writes_no_step` — second apply writes no `converge:` WAL row.
  - `converge_keeps_the_install_inverse` — after converge, apply empty manifest → unit ends disabled+inactive (original prior), not enabled.
  - `a_failed_converge_fails_its_unit_and_spares_siblings` — fake start refuses → unit `Failed` after retries, sibling unit `Applied`.
- [ ] Run `cargo test -p golemd --test converge_declared_service` — FAIL.
- [ ] Implement: `Noop` with `Glyph::SystemdService` → `enact_converge` (Intended → reconciler → Done/Failed rows); other `Noop`s unchanged; `enact_or_credit` arm 1 still routes `Noop` first.
- [ ] Run — PASS; full `cargo test -p golemd` green.
- [ ] Commit.

### Task A4: plan predicts the start; docs

**Files:** Modify `apps/golemd/src/plan_report.rs`, `apps/golemctl` renderer if it matches on actions; test `apps/golemd/tests/plan_against_host.rs`; docs `sites/website/` (systemdService page), `docs/guide/reference.md`.

- [ ] Failing test `against_host_plan_predicts_start_for_a_divergent_noop_service` — `JournalAndHost` with unit stopped → op line `start systemd:app.service`; `JournalOnly` → still `noop`.
- [ ] Implement, run, PASS.
- [ ] `lw:documenter`: one paragraph — "a declared service that is down is started on every apply."
- [ ] Commit.

---

## Branch B — `feat/image-version-ranges`

### Task B1: ADR 0060 — image versions resolved by golemd

- [ ] `lw:adr`. Decision: wire `Chunk::Resolve(HostValue)`; `HostValue::ImageTag { image, range, source }` with `source: TagSource` (`Registry` here; `Pushed` added in D). golemd substitutes the tag before diffing; content ids cover the resolved glyph; applied-state cache keeps the unresolved scroll so later reconciles re-resolve. Highest semver tag in range wins; leading `v` accepted; non-semver tags ignored; prereleases only when the range names one (`semver::VersionReq::matches`). skopeo is a host prerequisite. Format 5 → 6. Supersedes nothing; extends 0047 (holes) and 0023 (Image).
- [ ] Commit.

### Task B2: wire — `Chunk::Resolve`

**Files:** Modify `libs/scroll-format/src/scroll.rs`, `libs/scroll-format/src/manifest.rs` (`FORMAT_VERSION = 6`), `libs/scroll-format/src/lib.rs` (re-exports). Tests `libs/scroll-format/tests/host_values.rs`.

**Interfaces — Produces:**
```rust
pub enum Chunk { Lit(String), Hole(Secret), Resolve(HostValue) }
pub enum HostValue { ImageTag { image: String, range: String, source: TagSource } }
pub enum TagSource { Registry }
impl Text { pub fn host_values(&self) -> impl Iterator<Item = &HostValue>;
            pub fn resolve(&self, f: impl FnMut(&HostValue) -> Result<String, E>) -> Result<Text, E>; }
```
`resolve` replaces each `Resolve` chunk with `Lit` and re-canonicalizes via `Text::composed` (so a fully-resolved text collapses to `Plain` and hashes like a literal).

- [ ] Failing tests: `a_resolve_chunk_survives_canonicalization`; `resolving_to_a_literal_hashes_like_the_literal` (cid of resolved glyph == cid of glyph written with the plain string); `round_trips_through_postcard`; `a_v5_manifest_is_refused_by_version`.
- [ ] Run `cargo test -p scroll-format` — FAIL; implement; PASS (fix fixtures pinned to v5 bytes).
- [ ] Commit.

### Task B3: emet — `Registry.latestTag`

**Files:** Modify `apps/emet/src/secrets.rs` (`TextPiece::HostValue`), `apps/emet/src/prelude.rs` (builtin), `apps/emet/src/ir.rs` (re-export). Tests `apps/emet/tests/host_values.rs`.

**Interfaces — Produces:** builtin `Registry.latestTag : String -> String -> String` (image, range). Value is a tainted `SecretStr` holding one `TextPiece::HostValue` — composable by `++`/`String.join`/interpolation, uninspectable like a sealed secret. `String.isSecret` answers `False` for text with host values but no secrets.

- [ ] Failing tests: `latest_tag_lowers_to_a_resolve_chunk`; `an_invalid_range_is_a_compile_error` (`"^1.x.y"` → error naming the range); `an_image_with_a_tag_is_a_compile_error` (`"reg/app:1"` → error); `a_host_value_cannot_be_compared` (`==` → existing inspection error); `is_secret_is_false_for_a_host_value`.
- [ ] Run `cargo test -p emet host_values` — FAIL; implement (`semver::VersionReq::parse` for the range); PASS.
- [ ] Commit.

### Task B4: Quadlet library — `Range`

**Files:** Modify `lib/Quadlet.emet`, `docs/guide/` + `sites/website/` quadlet pages (examples compiled per ADR 0043).

**Interfaces — Produces:** `Ref` gains `Range String`; `imageIn : String -> String -> String -> Image` (registry, name, range); `imageLine` renders `Range r` as `"${registry}/${name}:" ++ Registry.latestTag "${registry}/${name}" r`.

- [ ] Failing emet test `quadlet_image_in_emits_a_resolve_chunk_in_the_container_file`.
- [ ] Implement; run `cargo test -p emet` and the docs-examples gate — PASS.
- [ ] Commit.

### Task B5: golemd — tag source and picker

**Files:** Create `apps/golemd/src/image_tags.rs`; register in `lib.rs`.

**Interfaces — Produces:**
```rust
pub trait TagLister: Send + Sync { fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError>; }
pub struct SkopeoTags<R: CommandRunner> { runner: R }
pub fn highest_in_range(range: &semver::VersionReq, tags: &[String]) -> Option<String>;
pub struct ResolvedScroll { pub scroll: Scroll, pub failures: BTreeMap<Vec<String>, String>, pub picks: Vec<Pick> }
pub struct Pick { pub unit_path: Vec<String>, pub image: String, pub range: String, pub tag: String }
pub fn resolve_scroll(scroll: &Scroll, tags: &dyn TagLister, pushed: &dyn PushedVersions) -> ResolvedScroll;
```
`PushedVersions` is introduced here as a trait with one impl `NoPushes` so D only adds an impl. `resolve_scroll` lists each image once per call; a unit with any failed hole keeps its unresolved glyphs out of enact and gets a `failures` entry. Returned tag is the registry's spelling (`v1.4.2` stays `v1.4.2`).

- [ ] Failing tests: `highest_in_range_picks_1_4_2_from_mixed_tags` (`["latest","1.3.9","v1.4.2","1.4.1","2.0.0","1.5.0-rc1"]`, `^1.3` → `v1.4.2`); `prerelease_only_when_named`; `none_when_nothing_matches`; `skopeo_json_is_parsed` (fake runner stdout `{"Repository":"r","Tags":["1.0.0"]}`, args `["list-tags","docker://reg/app"]`); `skopeo_missing_is_an_error_naming_skopeo`; `one_listing_per_image_per_resolve`.
- [ ] Run, FAIL; implement; PASS.
- [ ] Commit.

### Task B6: foreman resolves before diffing; plan shows picks

**Files:** Modify `apps/golemd/src/foreman.rs` (`Foreman::with_tag_lister`; `run_reconcile` and `plan_manifest_scoped` resolve; `settle` stores the unresolved scroll), `apps/golemd/src/plan_report.rs` (`picks` on `PlanReport`), `apps/golemd/src/main.rs` (wire `SkopeoTags<SystemCommandRunner>` for `--reconciler host`; a lister that always errors for `fake`), `apps/golemctl` (render `reg/app ^1.3 → v1.4.2`). Test `apps/golemd/tests/image_ranges.rs` with an in-memory `TagLister`.

- [ ] Failing tests:
  - `first_apply_writes_the_highest_matching_tag`.
  - `a_new_tag_replaces_the_file_and_restarts_the_unit` — add `1.4.3`, re-apply same manifest → `Replace` on the `.container` file, a `restart:` step.
  - `rollback_restores_the_prior_tag` — fake start fails after the bump, `on_exhaust = rollback` → file holds `1.4.2`.
  - `an_unresolvable_unit_fails_alone_and_removes_nothing` — lister errors for one image → that unit `Failed` with message containing image and range, sibling `Applied`, no `Remove` ops.
  - `plan_lists_each_pick`.
- [ ] Run, FAIL; implement; PASS; `cargo test --workspace` green.
- [ ] `lw:documenter`: website + `QUICKSTART.md` (skopeo prerequisite, `imageIn`).
- [ ] Commit.

---

## Branch C — `feat/scheduled-reconcile`

### Task C1: ADR 0061 — per-service scheduled reconcile

- [ ] `lw:adr`. Decision: `Scroll.poll_secs: Option<u64>` (authored `poll = 3600`, minimum 60, nearest-wins down to leaves like `policy`). golemd ticks every 30s; a leaf unit is due when `poll_secs` has elapsed since its last poll (in memory; restart counts as "just polled"). On a due set, golemd plans those units against the host (resolve + observe); it opens a reconcile only when the plan has a non-`Noop` op or a `Divergent` declared service, so a quiet poll writes no revision. That reconcile is `ReconcileScope::Units(due)`: re-resolves, applies changes, converges down services (A), never removes. Skips the tick when an attempt is in flight.
- [ ] Commit.

### Task C2: wire + emet `poll`

**Files:** `libs/scroll-format/src/scroll.rs` (`poll_secs` after `notifies`; `LeafUnit.poll_secs: Option<u64>` resolved nearest-wins), `apps/emet/src/{parser,infer,eval}.rs`, `docs/guide/reference.md`.

- [ ] Failing tests: `leaf_inherits_the_nearest_poll`; emet `poll_below_60_is_a_compile_error`; `poll_absent_is_none`.
- [ ] Run, FAIL; implement; PASS.
- [ ] Commit.

### Task C3: foreman scoped reconcile + poll tick

**Files:** `apps/golemd/src/foreman.rs` (`ReconcileScope`, `run_reconcile_scoped`, `poll_tick`), `apps/golemd/src/main.rs` (tokio 30s interval → `spawn_blocking(poll_tick(Instant::now()))`). Test `apps/golemd/tests/scheduled_reconcile.rs`.

**Interfaces — Produces:**
```rust
pub enum ReconcileScope { All, Units(Vec<Vec<String>>) }
pub fn run_reconcile_scoped(&self, id: u64, desired: SelectedScroll, scope: ReconcileScope) -> Result<ReconcileReport, ForemanError>;
pub fn poll_tick(&self, now: Instant) -> Result<Option<u64>, ForemanError>; // reconcile id when one ran
pub fn request_units(&self, units: Vec<Vec<String>>); // marks units due now; D uses it
```
`Units` skips `plan_vanished_removes` and units outside the set; `settle` keeps the cached scroll and content id.

- [ ] Failing tests: `a_quiet_poll_opens_no_attempt`; `a_new_tag_is_deployed_by_the_poll_only_for_due_units` (two units, `poll` 60 vs 3600, advance 61s → only the first redeploys); `a_stopped_service_is_started_by_the_poll`; `a_poll_during_a_reconcile_skips_the_tick`; `a_rolled_back_tag_is_retried_next_interval` (Review Focus 2); `a_unit_without_poll_is_never_polled`.
- [ ] Run, FAIL; implement; PASS.
- [ ] `lw:documenter` + commit.

---

## Branch D — `feat/pushed-versions`

### Task D1: ADR 0062 — webhook-pushed versions

- [ ] `lw:adr`. Decision: `TagSource::Pushed { hook: String, token: Secret }` (token normally `Sealed`, from `Secretspec.get`). golemd serves one narrow route, `POST /pushes/<hook>`, on its **existing loopback listener**, exempt from the fleet bearer gate (ADR 0042) and authenticated by the hook's own token instead; it can only record a version and queue units. Public exposure is a **separate, credential-free forwarder**, `golem-hookd` (a native binary under systemd), which accepts only `POST /hooks/<hook>` and relays the request — `Authorization` header and body untouched — to `127.0.0.1:<golemd>/pushes/<hook>`, returning golemd's status. The forwarder holds no fleet key and no control token and makes no decisions. Request: `Authorization: Bearer <token>`, JSON `{"version":"1.4.3"}`. golemd checks, in order: hook known in the applied scroll (404), token constant-time equal (401), version satisfies the hole's range (422), tag exists via `TagLister` (422). It then records `(hook, version)` durably in the planroom and calls `request_units` for every unit with that hook; the next tick runs the scoped reconcile (202 returned with the units queued). Resolution of a `Pushed` hole: the recorded version; before any push, the highest tag in range (same as `Registry`). A push may move the version down (rollback by push). Hosts are pushed individually; no gossip of pushed versions.
- [ ] Commit.

### Task D2: wire + emet + Quadlet

**Files:** `libs/scroll-format/src/scroll.rs` (`TagSource::Pushed`), `apps/emet/src/prelude.rs` (`Registry.pushedTag : String -> String -> String -> String -> String` — hook, token, image, range; token must be a secret, a plain string is a compile error), `lib/Quadlet.emet` (`Ref` gains `Pushed { hook : String, token : String, range : String }`, ctor `imagePushed`).

- [ ] Failing tests: `pushed_tag_carries_a_sealed_token`; `a_plain_token_is_a_compile_error`; `hook_name_must_be_a_path_segment` (`"a/b"` → error); Quadlet `image_pushed_emits_a_pushed_resolve_chunk`.
- [ ] Run, FAIL; implement; PASS.
- [ ] Commit.

### Task D3: durable pushed versions

**Files:** `apps/golemd/src/planroom.rs` (table `pushed_versions(hook TEXT PRIMARY KEY, version TEXT, pushed_at)`), `apps/golemd/src/image_tags.rs` (`PlanroomPushes: PushedVersions`).

- [ ] Failing tests: `a_recorded_push_survives_reopen`; `resolve_prefers_the_pushed_version_over_the_highest`; `before_any_push_the_highest_in_range_is_used`.
- [ ] Run, FAIL; implement; PASS.
- [ ] Commit.

### Task D4: golemd push route

**Files:** Create `apps/golemd/src/pushes.rs` (`Foreman::accept_push(hook: &str, presented_token: &str, version: &str) -> Result<Vec<Vec<String>>, PushRejected>`; `PushRejected { UnknownHook, BadToken, OutOfRange, NotInRegistry }` → 404/401/422/422), modify `apps/golemd/src/http.rs` (route `POST /pushes/{hook}` mounted outside `require_bearer`). Test `apps/golemd/tests/pushed_versions.rs`.

- [ ] Failing tests: `a_valid_push_deploys_the_version_on_the_next_tick`; `unknown_hook_is_404`; `wrong_token_is_401`; `the_fleet_token_is_not_accepted_as_a_hook_token`; `version_outside_range_is_422`; `version_not_in_registry_is_422`; rejected pushes record nothing; `a_push_during_a_reconcile_is_deployed_after_it` (Review Focus 5); `the_push_route_needs_no_fleet_token_but_every_other_route_still_does`.
- [ ] Run, FAIL; implement; PASS.
- [ ] Commit.

### Task D5: `golem-hookd` forwarder

**Files:** Create `apps/golem-hookd/` (`Cargo.toml`, `src/main.rs`, `src/lib.rs`, `tests/forward.rs`), `packaging/golem-hookd.service`; add to workspace `Cargo.toml`, `flake.nix` packages/checks, release tooling's binary list.

**Interfaces — Produces:** CLI `golem-hookd --listen <addr> --golemd <url>` (default `--golemd http://127.0.0.1:<golemd default port>`); `pub fn router(upstream: Url) -> axum::Router`. Accepts only `POST /hooks/{hook}` with body ≤ 4 KiB; forwards `Authorization` and body to `<upstream>/pushes/{hook}`; returns upstream status and body; upstream unreachable → 502. Unit file: `DynamicUser=yes`, `ProtectSystem=strict`, `NoNewPrivileges=yes`, no state directory.

- [ ] Failing tests (against an in-process fake upstream): `forwards_authorization_and_body_verbatim`; `relays_upstream_status`; `other_paths_and_methods_are_404_405_and_never_forwarded`; `oversized_body_is_413_and_never_forwarded`; `upstream_down_is_502`; `golemd_control_routes_are_unreachable_through_it` (`POST /hooks/../apply` → not forwarded).
- [ ] Run, FAIL; implement; PASS; `cargo test --workspace` and `nix flake check` green.
- [ ] `lw:documenter`: website page "Deploying by push" (CI snippet `curl -H "Authorization: Bearer $TOKEN" -d '{"version":"1.4.3"}' https://host/hooks/<hook>`), `golem-hookd` install, runbook note on TLS in front of it.
- [ ] Commit.
