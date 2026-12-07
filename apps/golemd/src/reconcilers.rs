//! The real host reconcilers for the four glyph kinds (ADR 0015 §4). Each
//! `apply` first observes the host so re-applying a matching glyph is a no-op,
//! then captures the exact prior state as an [`Inverse`] so `reverse` restores
//! it — never removing a package, unit, filesystem entry, or line the host
//! already had. apt and systemd go through the [`CommandRunner`] port; the
//! `filesystem` and `lineInFile` glyphs do real filesystem I/O (atomic
//! temp-file-and-rename for file writes) and are tested against tempfiles.
//!
//! The `filesystem` glyph is one reconciler kind over three entry kinds (ADR
//! 0019): `apply` dispatches on the [`Entry`] sum to `apply_file`,
//! `apply_directory`, or `apply_symlink`. Directory and symlink creation are
//! governed by the same "reverse only what golem created" discipline as the rest
//! of the module — golem removes only empty directories it made (deepest-first,
//! stopping at any non-empty or pre-existing component) and refuses to clobber a
//! pre-existing entry rather than record an inverse it should not own.
//!
//! Two limits stand for now (ADR 0015):
//! - The `file` inverse holds the prior contents **inline** and reads them as a
//!   `String`, so a non-UTF-8 prior file is a `Fatal` error rather than a
//!   restorable inverse. Binary files and out-of-line blob storage are deferred.
//! - These adapters are exercised via the fake `CommandRunner` and tempfiles;
//!   the end-to-end run against a real Debian box (install → upgrade →
//!   decommission) is deferred to a later phase.
//!
//! The `systemdService` apply runs `daemon-reload` before `enable --now`: a
//! freshly written unit file — whether golem wrote it directly or a Podman
//! quadlet generated it — is invisible to systemd until a reload. Found running
//! golem on a real Debian box (ADR 0015 addendum).
//!
//! Every systemd path that starts a unit first probes `systemctl is-failed` and
//! runs `reset-failed` when the unit is latched: a unit that exhausts
//! `StartLimitBurst` refuses every later start job until that latch is cleared.
//! A latched unit also takes the forcing verb, because `try-restart` against one
//! exits 0 having started nothing — which reported three downed sites as green.
//! Found in production; ADR 0057.
//!
//! `observe` (ADR 0058) is the read-only sibling of `apply`: same host, same
//! keyring, same "does the host already realize this glyph" question every
//! `apply_*` above already asks itself, phrased for a caller that only wants
//! the answer. It never writes, and the four-valued [`Observation`] it
//! returns is the only thing that ever crosses back out.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nix::unistd::{chown, Gid, Group, Uid, User};
use scroll_format::{ContentId, Entry, Glyph, Perms, Text};
use tracing::warn;

use crate::host::{CommandRunner, CommandSink, SystemCommandRunner};
use crate::journal::{GlyphOp, Inverse, Outcome};
use crate::observe::{Observation, Observations, Unknowable};
use crate::reconciler::{EnactError, EnactResult, PrepareOutcome, Reconciler};
use crate::secrets::Keyring;
use crate::user_declarations::UserDeclarations;
use usersd_wire::{DeclarationResult, UsersdClient};

/// Enacts the four glyph kinds on a real host, driving apt and systemd through a
/// [`CommandRunner`] `R` (the `system()` constructor uses the real one; tests
/// inject the fake).
///
/// The three locks are the per-kind serialization the parallel unit executor
/// leans on (ADR 0034 §3). Each guards a host-command hazard, at the coarsest
/// granularity the hazard actually needs — never in-memory state:
/// - `apt` — global, because the host holds one dpkg lock; two concurrent
///   `apt-get` invocations collide. It serializes every apt command (install,
///   remove, the ADR 0030 refresh) and the batch pre-pass.
/// - `line_locks` — one mutex **per target path**, because `lineInFile` is a
///   read-modify-write (`apply_line_in_file`: `file_has_line` then
///   `append_line`) that two writers to the same file race. Distinct paths hold
///   distinct locks and proceed at once.
/// - `daemon_reload` — global, but held **only** around `systemctl daemon-reload`,
///   not the surrounding `enable`/`start`. A reload reprocesses every unit file
///   and runs generators, so two units reloading at once is a cross-unit TOCTOU
///   (ADR 0034 §3); enabling distinct units touches independent state and needs no
///   lock. Whether the window must extend through the following `enable` is an open
///   question (ADR 0034 Open Questions), left to the first real concurrent run.
///
/// Filesystem glyphs take no lock — distinct paths are independent and the write
/// is atomic temp-and-rename. Every lock is acquired poison-tolerantly
/// (`unwrap_or_else(|p| p.into_inner())`): a panic mid-command cannot corrupt an
/// empty `()` guard or the path map's shape, so a poisoned lock is safe to reclaim.
/// The locks serialize host commands, not in-memory invariants.
pub struct HostReconciler<R: CommandRunner> {
    runner: R,
    keyring: Keyring,
    apt: std::sync::Mutex<()>,
    daemon_reload: std::sync::Mutex<()>,
    line_locks:
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>,
    declarations: Option<UserDeclarations>,
}

impl HostReconciler<SystemCommandRunner> {
    pub fn system() -> Self {
        Self::with_runner(SystemCommandRunner)
    }
}

impl<R: CommandRunner> HostReconciler<R> {
    pub fn with_runner(runner: R) -> Self {
        Self {
            runner,
            keyring: Keyring::without_key(),
            apt: std::sync::Mutex::new(()),
            daemon_reload: std::sync::Mutex::new(()),
            line_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            declarations: None,
        }
    }

    pub fn with_keyring(mut self, keyring: Keyring) -> Self {
        self.keyring = keyring;
        self
    }

    pub fn with_usersd(
        mut self,
        client: std::sync::Arc<dyn UsersdClient>,
        declaration_dir: impl Into<PathBuf>,
    ) -> Self {
        self.declarations = Some(UserDeclarations::new(client, declaration_dir));
        self
    }

    fn prepare_apt_batch(&self, ops: &[GlyphOp]) -> std::collections::HashSet<String> {
        let names = apt_install_names(ops);
        if names.is_empty() {
            return std::collections::HashSet::new();
        }
        let absent_before: Vec<String> = names
            .iter()
            .filter(|n| !self.apt_installed(n).unwrap_or(false))
            .cloned()
            .collect();
        if let Err(e) = self.batch_install(&names) {
            warn!(
                error = %format!("{e:?}"),
                "batch install (and its per-glyph fallback) reported a failure; \
                 per-unit enact will classify the still-unresolved packages"
            );
        }
        let mut batch_installed = std::collections::HashSet::new();
        for name in absent_before {
            if self.apt_installed(&name).unwrap_or(false) {
                batch_installed.insert(name);
            }
        }
        batch_installed
    }

    fn prepare_declarations(
        &self,
        ops: &[GlyphOp],
    ) -> (
        std::collections::BTreeMap<String, Inverse>,
        std::collections::BTreeMap<String, DeclarationResult>,
    ) {
        let mut written = std::collections::BTreeMap::new();
        let Some(declarations) = &self.declarations else {
            return (written, std::collections::BTreeMap::new());
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut paths: Vec<String> = Vec::new();
        for op in ops {
            let Some(path) = declarations.declared_path(op.glyph()) else {
                continue;
            };
            if !seen.insert(path.to_string()) {
                continue;
            }
            match op {
                GlyphOp::Noop { .. } => paths.push(path.to_string()),
                GlyphOp::Install { cid, glyph }
                | GlyphOp::Replace {
                    new_cid: cid,
                    glyph,
                    ..
                } => match self.apply(glyph, *cid) {
                    Ok(outcome) => {
                        paths.push(path.to_string());
                        if outcome.changed {
                            written.insert(path.to_string(), outcome.inverse);
                        }
                    }
                    Err(e) => warn!(
                        %path,
                        error = %e.reason(),
                        "writing a user declaration failed; its unit will classify the failure"
                    ),
                },
                GlyphOp::Remove { .. } => {}
            }
        }
        if paths.is_empty() {
            return (written, std::collections::BTreeMap::new());
        }
        (written, declarations.sync(&paths))
    }

    /// Install `names` in one `apt-get install` invocation, falling back to a
    /// per-package install if the batch fails to resolve (ADR 0034 §2). Returns
    /// `Ok(())`: a fallback package that still will not install is `Retryable`,
    /// so the round loop retries that glyph individually.
    fn batch_install(&self, names: &[String]) -> EnactResult<()> {
        let _guard = self.apt.lock().unwrap_or_else(|p| p.into_inner());
        let mut args: Vec<&str> = vec!["install", "-y"];
        for n in names {
            args.push(n.as_str());
        }
        let installed = self.runner.run("apt-get", &args)?;
        if installed.succeeded() {
            return Ok(());
        }
        for n in names {
            let one = self.runner.run("apt-get", &["install", "-y", n])?;
            if !one.succeeded() {
                return Err(EnactError::Retryable(format!(
                    "apt-get install {n}: {}",
                    one.stderr
                )));
            }
        }
        Ok(())
    }

    /// Install `name` if absent, capturing an [`Inverse::RemoveAptPackage`] so
    /// reverse removes only a package golem installed. `apt-get update` runs
    /// before the install: a fresh Debian cloud image ships with an empty
    /// package list, so `install` would fail to resolve the package without a
    /// refresh first.
    ///
    /// The refresh is per-glyph and idempotent — every apt install pays for one.
    /// A single refresh per reconcile would be cheaper, but this stateless
    /// per-glyph adapter has no reconcile-scoped hook to hang one update on
    /// without threading shared state through the port.
    fn apply_apt(
        &self,
        name: &str,
        cid: ContentId,
        glyph: &Glyph,
        sink: &mut CommandSink<'_>,
    ) -> EnactResult<Outcome> {
        let _guard = self.apt.lock().unwrap_or_else(|p| p.into_inner());
        if self.apt_installed(name)? {
            return Ok(outcome(glyph, cid, Inverse::Nothing, false));
        }
        let updated = self.runner.run_streaming("apt-get", &["update"], sink)?;
        if !updated.succeeded() {
            return Err(EnactError::Retryable(format!(
                "apt-get update: {}",
                updated.stderr
            )));
        }
        let installed = self
            .runner
            .run_streaming("apt-get", &["install", "-y", name], sink)?;
        if !installed.succeeded() {
            return Err(EnactError::Retryable(format!(
                "apt-get install {name}: {}",
                installed.stderr
            )));
        }
        Ok(outcome(
            glyph,
            cid,
            Inverse::RemoveAptPackage {
                name: name.to_string(),
            },
            true,
        ))
    }

    fn apply_line_in_file_locked(
        &self,
        path: &str,
        line: &str,
        sealed: &Text,
        cid: ContentId,
        glyph: &Glyph,
    ) -> EnactResult<Outcome> {
        let lock = {
            let mut map = self.line_locks.lock().unwrap_or_else(|p| p.into_inner());
            map.entry(path.to_string())
                .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        apply_line_in_file(path, line, sealed, cid, glyph)
    }

    #[cfg(test)]
    fn line_lock_for(&self, path: &str) -> std::sync::Arc<std::sync::Mutex<()>> {
        let mut map = self.line_locks.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(path.to_string())
            .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(())))
            .clone()
    }

    fn apt_installed(&self, name: &str) -> EnactResult<bool> {
        let query = self
            .runner
            .run("dpkg-query", &["-W", "-f=${Status}", name])?;
        Ok(query.succeeded() && dpkg_status_is_installed(query.stdout.trim()))
    }

    /// Enable and start `unit`, reloading first so a just-written unit file is
    /// visible to systemd. `daemon-reload` runs before `enable --now`; a failed
    /// reload is `Retryable`, same as a failed enable. The reverse path
    /// ([`Self::reverse_systemd`]) does not reload — reverse never writes a unit
    /// file, so the unit is already loaded, and deleting a unit golem wrote is
    /// the `file` glyph's own inverse.
    ///
    /// A latched failure is cleared first, so `enable --now` — and the generated
    /// `start` fallback below — meets a unit that can accept a start job (ADR
    /// 0057). The probe sits *after* the enabled-and-active early return, so a
    /// no-op apply still costs exactly `is-enabled` and `is-active`.
    ///
    /// A generated unit refuses `enable`. A Podman quadlet is already enabled by
    /// its generator through an `[Install]` section, so `systemctl enable --now`
    /// rejects it as "transient or generated" rather than starting it. On that
    /// specific failure, fall back to `systemctl start` and record
    /// `started_only` so reverse *stops* the unit and never disables it — golem
    /// only started the unit, it never enabled it. Any other enable failure
    /// stays `Retryable`.
    ///
    /// The generated-unit test is a stderr substring today
    /// ([`is_generated_unit`]). A structural probe — `systemctl is-enabled`
    /// returning `generated` — is the more robust future signal, independent of
    /// systemd's error wording.
    fn apply_systemd(
        &self,
        unit: &str,
        cid: ContentId,
        glyph: &Glyph,
        sink: &mut CommandSink<'_>,
    ) -> EnactResult<Outcome> {
        let prior_enabled = self.systemd_enabled(unit)?;
        let prior_active = self.systemd_active(unit)?;
        if prior_enabled && prior_active {
            return Ok(outcome(glyph, cid, Inverse::Nothing, false));
        }
        let started_only = self.bring_up(unit, sink)?;
        Ok(outcome(
            glyph,
            cid,
            Inverse::DisableSystemdService {
                unit: unit.to_string(),
                prior_enabled,
                prior_active,
                started_only,
            },
            true,
        ))
    }

    fn bring_up(&self, unit: &str, sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        if self.systemd_failed(unit)? {
            self.clear_failed_latch(unit, sink);
        }
        let reloaded = {
            let _guard = self.daemon_reload.lock().unwrap_or_else(|p| p.into_inner());
            self.runner
                .run_streaming("systemctl", &["daemon-reload"], sink)?
        };
        if !reloaded.succeeded() {
            return Err(EnactError::Retryable(format!(
                "systemctl daemon-reload: {}",
                reloaded.stderr
            )));
        }
        let enabled = self
            .runner
            .run_streaming("systemctl", &["enable", "--now", unit], sink)?;
        let started_only = if enabled.succeeded() {
            false
        } else if is_generated_unit(&enabled.stderr) {
            let started = self
                .runner
                .run_streaming("systemctl", &["start", unit], sink)?;
            if !started.succeeded() {
                return Err(EnactError::Retryable(format!(
                    "systemctl start {unit}: {}",
                    started.stderr
                )));
            }
            true
        } else {
            return Err(EnactError::Retryable(format!(
                "systemctl enable --now {unit}: {}",
                enabled.stderr
            )));
        };
        Ok(started_only)
    }

    /// The raw `is-enabled` output, factored out so [`Self::systemd_enabled`]
    /// (apply's yes/no question) and [`Self::observe_systemd_verdict`]
    /// (observe's finer one, which also reads the stdout body) run the exact
    /// same command rather than two copies of it.
    fn systemd_enabled_output(&self, unit: &str) -> EnactResult<crate::host::CommandOutput> {
        self.runner.run("systemctl", &["is-enabled", unit])
    }

    fn systemd_enabled(&self, unit: &str) -> EnactResult<bool> {
        Ok(self.systemd_enabled_output(unit)?.succeeded())
    }

    fn systemd_active(&self, unit: &str) -> EnactResult<bool> {
        Ok(self
            .runner
            .run("systemctl", &["is-active", unit])?
            .succeeded())
    }

    /// Whether `unit` is latched in the failed state — `systemctl is-failed`
    /// exits 0 when it is. A merely inactive unit answers `false`, which is the
    /// boundary that keeps the `try-` verbs (ADR 0036) intact for stopped units
    /// and forces a start only for ones systemd is refusing.
    fn systemd_failed(&self, unit: &str) -> EnactResult<bool> {
        Ok(self
            .runner
            .run("systemctl", &["is-failed", unit])?
            .succeeded())
    }

    /// Run `systemctl reset-failed` on `unit` so the start job that follows is
    /// not refused. Returns `()`, not [`EnactResult`]: every caller runs a start
    /// on the next line whose failure is already `Retryable`, so a latch that
    /// truly blocked the start still fails the reconcile — and the operator wants
    /// that error, not this one. A refusal is logged at `warn` instead, and
    /// records no [`Inverse`]. ADR 0057 argues both.
    ///
    /// NOTE: the apply path streams this beside `daemon-reload` and `enable
    /// --now`; the restart bracket and notify path pass a discarding closure,
    /// having no sink to give it. Threading one through
    /// [`Reconciler::restart_unit`] is a trait change.
    fn clear_failed_latch(&self, unit: &str, sink: &mut CommandSink<'_>) {
        let refusal = match self
            .runner
            .run_streaming("systemctl", &["reset-failed", unit], sink)
        {
            Ok(reset) if reset.succeeded() => return,
            Ok(reset) => reset.stderr,
            Err(e) => format!("{e:?}"),
        };
        warn!(
            unit = %unit,
            refusal = %refusal.trim(),
            "systemctl reset-failed did not clear the unit; starting it anyway"
        );
    }

    fn reverse_apt(&self, name: &str) -> EnactResult<()> {
        let _guard = self.apt.lock().unwrap_or_else(|p| p.into_inner());
        let removed = self.runner.run("apt-get", &["remove", "-y", name])?;
        if !removed.succeeded() {
            return Err(EnactError::Retryable(format!(
                "apt-get remove {name}: {}",
                removed.stderr
            )));
        }
        Ok(())
    }

    /// Restore the unit's prior state. A `started_only` unit — one golem could
    /// only start because `enable` refused it (a generated/quadlet unit) — is
    /// stopped, never disabled: golem never enabled it, so its enabled state is
    /// the generator's to own. Otherwise restore the recorded prior state:
    /// disable if golem enabled it, stop if golem started an inactive unit, else
    /// leave it.
    fn reverse_systemd(
        &self,
        unit: &str,
        prior_enabled: bool,
        prior_active: bool,
        started_only: bool,
    ) -> EnactResult<()> {
        if started_only {
            let stopped = self.runner.run("systemctl", &["stop", unit])?;
            if !stopped.succeeded() {
                return Err(EnactError::Retryable(format!(
                    "systemctl stop {unit}: {}",
                    stopped.stderr
                )));
            }
            return Ok(());
        }
        if !prior_enabled {
            let disabled = self.runner.run("systemctl", &["disable", "--now", unit])?;
            if !disabled.succeeded() {
                return Err(EnactError::Retryable(format!(
                    "systemctl disable --now {unit}: {}",
                    disabled.stderr
                )));
            }
            return Ok(());
        }
        if !prior_active {
            let stopped = self.runner.run("systemctl", &["stop", unit])?;
            if !stopped.succeeded() {
                return Err(EnactError::Retryable(format!(
                    "systemctl stop {unit}: {}",
                    stopped.stderr
                )));
            }
        }
        Ok(())
    }
}

impl<R: CommandRunner> HostReconciler<R> {
    /// The restart bracket: reload the definitions, then poke `unit`. Ordinarily
    /// `try-restart`, which restarts a running unit and leaves a stopped one
    /// stopped — an inactive unit's desired state belongs to its `systemdService`
    /// glyph, not to whatever config file changed.
    ///
    /// A unit latched failed is the exception ([`restart_verb`]): the latch is
    /// cleared and the forcing `restart` issued (ADR 0057).
    ///
    /// NOTE: the `is-failed` probe sits *below* `daemon-reload` deliberately. It
    /// keeps the `daemon_reload` mutex wait — unbounded under `workers > 1` — out
    /// of the probe-to-verb window, and reads the post-reload view the verb acts
    /// on, so a unit the reload itself fails is seen. The window is narrowed, not
    /// closed; the residual is recorded in ADR 0057.
    fn try_restart(&self, unit: &str) -> EnactResult<()> {
        let reloaded = {
            let _guard = self.daemon_reload.lock().unwrap_or_else(|p| p.into_inner());
            self.runner.run("systemctl", &["daemon-reload"])?
        };
        if !reloaded.succeeded() {
            return Err(EnactError::Retryable(format!(
                "systemctl daemon-reload: {}",
                reloaded.stderr
            )));
        }
        let latched_failed = self.systemd_failed(unit)?;
        if latched_failed {
            let mut discard = |_level, _line: &str| {};
            self.clear_failed_latch(unit, &mut discard);
        }
        let verb = restart_verb(latched_failed);
        let restarted = self.runner.run("systemctl", &[verb, unit])?;
        if !restarted.succeeded() {
            return Err(EnactError::Retryable(format!(
                "systemctl {verb} {unit}: {}",
                restarted.stderr
            )));
        }
        Ok(())
    }

    fn diagnose_systemd(&self, unit: &str) -> Option<String> {
        let mut sections = Vec::new();
        if let Some(section) = self.probe(
            &format!("systemctl status {unit}"),
            "systemctl",
            &["status", unit, "--no-pager"],
        ) {
            sections.push(section);
        }
        if let Some(section) = self.probe(
            &format!("journalctl -u {unit}"),
            "journalctl",
            &["-u", unit, "--no-pager", "-n", "50"],
        ) {
            sections.push(section);
        }
        if sections.is_empty() {
            None
        } else {
            Some(sections.join("\n\n"))
        }
    }

    fn probe(&self, label: &str, program: &str, args: &[&str]) -> Option<String> {
        let output = self.runner.run(program, args).ok()?;
        let mut body = output.stdout;
        if !output.stderr.trim().is_empty() {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&output.stderr);
        }
        if body.trim().is_empty() {
            return None;
        }
        Some(format!("=== {label} ===\n{}", body.trim_end()))
    }

    /// One op's verdict, dispatched by glyph kind. `Remove` asks the weaker
    /// question — is the resource still there, not does it match — for every
    /// path-keyed kind, which is why removes need no key at all
    /// ([`observe_presence`]). `lineInFile` is the one exception: a line's
    /// identity *is* its content, so presence-of-the-path is not
    /// presence-of-the-line, and a `Remove` of one still unseals through the
    /// keyring below and can honestly report `Unknown(Sealed)` on a keyless
    /// host (ADR 0058).
    fn observe_op(
        &self,
        op: &GlyphOp,
        line_cache: &mut std::collections::BTreeMap<String, Result<Option<String>, ()>>,
        apt_probe: &Result<std::collections::BTreeSet<String>, ()>,
    ) -> Observation {
        match op.glyph() {
            Glyph::AptPackage { name } => match apt_probe {
                // Presence only, never `Divergent`: apt has no notion of
                // "installed but wrong" yet, and a `Latest` glyph must never
                // touch the apt index to find out (ADR 0030).
                Ok(installed) if installed.contains(name) => Observation::Realized,
                Ok(_) => Observation::Absent,
                Err(()) => Observation::Unknown(Unknowable::Unreadable),
            },
            Glyph::SystemdService { unit } => {
                self.observe_systemd(unit, matches!(op, GlyphOp::Remove { .. }))
            }
            Glyph::Filesystem { path, .. } if matches!(op, GlyphOp::Remove { .. }) => {
                observe_presence(path)
            }
            Glyph::Filesystem { path, entry } => match entry {
                Entry::File { contents, perms } => match self.keyring.open(contents, &op.key()) {
                    Ok(opened) => observe_file(path, &opened, perms),
                    Err(_) => Observation::Unknown(Unknowable::Sealed),
                },
                Entry::Directory { perms } => observe_directory(path, perms),
                Entry::Symlink { target } => observe_symlink(path, target),
            },
            Glyph::LineInFile { path, line } => match self.keyring.open(line, &op.key()) {
                Ok(opened) => observe_line(path, &opened, line_cache),
                Err(_) => Observation::Unknown(Unknowable::Sealed),
            },
        }
    }

    /// One `dpkg-query` for every apt glyph the ops declare, deduped. The
    /// format is `${Package}`, never `${binary:Package}`: the latter tags
    /// every `Multi-Arch: same` package with an architecture qualifier —
    /// `libc6:amd64` and several hundred more on a stock trixie box — so an
    /// `aptPackage { name = "libc6" }` glyph would never match the line the
    /// query actually printed. Reads `output.stdout` for exit 0 and exit 1:
    /// real `dpkg-query` exits 1 the moment any requested name is unknown to
    /// dpkg while still printing every name it does know, with the complaint
    /// on stderr — [`Self::apt_installed`]'s `succeeded()` gate is right for
    /// one name and wrong for a batch. Verified against a real Debian trixie
    /// host, not reasoned about (ADR 0058).
    ///
    /// Exit >= 2 is a different animal: `dpkg-query(1)` documents it as a
    /// fatal, unrecoverable error (a locked or corrupt dpkg database and
    /// similar), and stdout on that path is empty rather than partial. Those
    /// carry no signal at all, so this returns `Err(())` — every apt glyph in
    /// the scroll reads `Unknown(Unreadable)` — rather than the confidently
    /// wrong `Absent` an unconditional read of the (empty) stdout would
    /// produce.
    fn observe_apt_batch(&self, ops: &[GlyphOp]) -> Result<std::collections::BTreeSet<String>, ()> {
        let names = apt_glyph_names(ops);
        if names.is_empty() {
            return Ok(std::collections::BTreeSet::new());
        }
        let mut args: Vec<&str> = vec!["-W", "-f=${Package} ${Status}\n"];
        for name in &names {
            args.push(name.as_str());
        }
        match self.runner.run("dpkg-query", &args) {
            Ok(output) if output.status == 0 || output.status == 1 => {
                Ok(dpkg_installed_names(&output.stdout))
            }
            Ok(_) | Err(_) => Err(()),
        }
    }

    fn declaration_verdict(
        &self,
        op: &GlyphOp,
        file_verdict: Observation,
        checked: &mut Option<crate::user_declarations::CheckedDeclarations>,
    ) -> Option<(Observation, Option<String>)> {
        let declarations = self.declarations.as_ref()?;
        let path = declarations.declared_path(op.glyph())?;
        if matches!(op, GlyphOp::Remove { .. }) || file_verdict != Observation::Realized {
            return None;
        }
        Some(
            checked
                .get_or_insert_with(|| declarations.check())
                .observe(path),
        )
    }

    fn observe_systemd(&self, unit: &str, presence_only: bool) -> Observation {
        match self.observe_systemd_verdict(unit, presence_only) {
            Ok(observation) => observation,
            Err(_) => Observation::Unknown(Unknowable::Unreadable),
        }
    }

    /// systemd's own probes, unbatched on purpose: `~2N` cheap spawns buy
    /// exact agreement with [`Self::apply_systemd`]'s `is-enabled`/`is-active`
    /// pair, which `systemctl show --property=UnitFileState` cannot promise
    /// — its value set (`static`/`indirect`/`generated`/`linked`, all exit 0)
    /// is not exit-code-identical to `is-enabled`'s, and a wrong allowlist
    /// there would make the plan lie about a running service. Deferred, not
    /// dismissed: see `docs/TODO.md` (ADR 0058).
    ///
    /// `is-enabled` stdout `not-found` (exit 4, measured on a Debian trixie
    /// guest) is the "unit unknown to systemd" signal for both a desired
    /// `Install`/`Noop` and a `Remove`; `presence_only` only changes what a
    /// *known* unit reports — `Realized` outright for a `Remove` (the
    /// question is whether it is still there, not whether it matches),
    /// `Divergent` for anything else unless it is both enabled and active.
    fn observe_systemd_verdict(&self, unit: &str, presence_only: bool) -> EnactResult<Observation> {
        let enabled_output = self.systemd_enabled_output(unit)?;
        if enabled_output.stdout.trim() == "not-found" {
            return Ok(Observation::Absent);
        }
        if presence_only {
            return Ok(Observation::Realized);
        }
        let enabled = enabled_output.succeeded();
        let active = self.systemd_active(unit)?;
        Ok(if enabled && active {
            Observation::Realized
        } else {
            Observation::Divergent
        })
    }
}

impl<R: CommandRunner> Reconciler for HostReconciler<R> {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let mut discard = |_level, _line: &str| {};
        self.apply_streaming(glyph, cid, &mut discard)
    }

    /// Dispatch on the glyph kind, routing the command-driven kinds (apt,
    /// systemd) through the streaming runner so their output reaches `sink` (ADR
    /// 0033 §2). The filesystem and `lineInFile` kinds run no command, so they
    /// never touch `sink` — command streaming cannot leak file contents.
    ///
    /// The systemd stream is only what `systemctl` itself prints. A unit's own
    /// process logs to the journal, not to systemctl's stdout, so a started
    /// service's output is invisible here — `diagnose` reads the journal after a
    /// failure, but the live tail carries only the enable/start commands.
    fn apply_streaming(
        &self,
        glyph: &Glyph,
        cid: ContentId,
        sink: &mut CommandSink<'_>,
    ) -> EnactResult<Outcome> {
        match glyph {
            Glyph::AptPackage { name } => self.apply_apt(name, cid, glyph, sink),
            Glyph::SystemdService { unit } => self.apply_systemd(unit, cid, glyph, sink),
            Glyph::Filesystem { path, entry } => match entry {
                Entry::File { contents, perms } => {
                    let opened = self.keyring.open(contents, &glyph.key())?;
                    apply_file(path, &opened, perms, cid, glyph, &self.keyring)
                }
                Entry::Directory { perms } => apply_directory(path, perms, cid, glyph),
                Entry::Symlink { target } => apply_symlink(path, target, cid, glyph),
            },
            Glyph::LineInFile { path, line } => {
                let opened = self.keyring.open(line, &glyph.key())?;
                self.apply_line_in_file_locked(path, &opened, line, cid, glyph)
            }
        }
    }

    /// Batch-install every apt `Install` name in one pre-pass, then report which
    /// packages the batch actually put on the host (ADR 0034 §2). The `batch_install`
    /// error is logged, not control flow: `prepare` always returns `Ok`, and the
    /// `batch_installed` set is derived from a fresh dpkg probe, not from the
    /// install's exit status. A name goes in the set only if it was absent before
    /// the batch (`absent_before`) and `apt_installed` finds it present after — the
    /// same absent-before/present-after truth `apply_apt` uses. So a batch that
    /// partially failed still reports every package that did land, and its receipt
    /// (claimed by the first declaring unit, `Foreman::enact_claimed`) is dpkg
    /// truth rather than a guess: a still-unresolved package is simply absent from
    /// the set, and its later per-unit `apply_apt` classifies the failure and
    /// retries the ordinary way.
    fn prepare(&self, ops: &[GlyphOp]) -> EnactResult<PrepareOutcome> {
        let batch_installed = self.prepare_apt_batch(ops);
        let (declarations_written, declarations) = self.prepare_declarations(ops);
        Ok(PrepareOutcome {
            batch_installed,
            declarations,
            declarations_written,
        })
    }

    /// One pass over `ops`: the apt batch runs once up front
    /// ([`Self::observe_apt_batch`]), then every other kind is probed
    /// per-op through [`Self::observe_op`]. `seen` dedupes by key so a
    /// package or file two units both declare is probed once, not once per
    /// declaring unit — [`Observations`] would collapse the duplicate keys
    /// on write either way, but the host command or file read behind each
    /// probe is not free. Serial and uncached beyond that: a worker pool buys
    /// nothing measurable at this rate, and a cache would make the plan lie
    /// about "right now" — the one thing `--against-host` sells (ADR 0058).
    fn observe(&self, ops: &[GlyphOp]) -> Observations {
        let mut observations = Observations::default();
        let mut seen = std::collections::BTreeSet::new();
        let mut line_cache: std::collections::BTreeMap<String, Result<Option<String>, ()>> =
            std::collections::BTreeMap::new();
        let apt_probe = self.observe_apt_batch(ops);
        let mut checked = None;
        for op in ops {
            let key = op.key();
            if !seen.insert(key.clone()) {
                continue;
            }
            let observation = self.observe_op(op, &mut line_cache, &apt_probe);
            match self.declaration_verdict(op, observation, &mut checked) {
                Some((observation, Some(detail))) => {
                    observations.record_with_detail(key, observation, detail)
                }
                Some((observation, None)) => observations.record(key, observation),
                None => observations.record(key, observation),
            }
        }
        observations
    }

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        match &outcome.inverse {
            Inverse::Nothing => Ok(()),
            Inverse::RemoveAptPackage { name } => self.reverse_apt(name),
            Inverse::DisableSystemdService {
                unit,
                prior_enabled,
                prior_active,
                started_only,
            } => self.reverse_systemd(unit, *prior_enabled, *prior_active, *started_only),
            Inverse::RestoreFile {
                path,
                contents,
                perms,
            } => {
                let opened = self.keyring.open(contents, &outcome.op.key())?;
                restore_file(path, &opened, perms)
            }
            Inverse::DeleteFile { path } => delete_file(path),
            Inverse::RemoveDirectory { path, created } => remove_directory(path, created),
            Inverse::RestoreDirMeta { path, prior_perms } => apply_perms(path, prior_perms),
            Inverse::RemoveSymlink { path } => remove_symlink(path),
            Inverse::RemoveLineInFile { path, line } => {
                let opened = self.keyring.open(line, &outcome.op.key())?;
                remove_line_in_file(path, &opened)
            }
        }
    }

    fn restart_unit(&self, unit: &str) -> EnactResult<()> {
        self.try_restart(unit)
    }

    fn resync_user_declarations(&self, changed: &[Glyph]) {
        let Some(declarations) = &self.declarations else {
            return;
        };
        if changed
            .iter()
            .any(|glyph| declarations.declared_path(glyph).is_some())
        {
            declarations.resync();
        }
    }

    fn converge_service(&self, unit: &str, sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        if self.systemd_enabled(unit)? && self.systemd_active(unit)? {
            return Ok(false);
        }
        self.bring_up(unit, sink)?;
        Ok(true)
    }

    // NOTE: no `daemon-reload` here, unlike `try_restart` above, and the
    // `daemon_reload` mutex is not taken. A notification says the unit's *inputs*
    // changed, never its unit file, so systemd's view of the definitions is
    // already current; the lock exists only to serialize `daemon-reload`
    // invocations. The absence is deliberate (ADR 0036), and the latch path keeps
    // it — `is-failed`, `reset-failed`, `reload-or-restart`, still no reload.
    //
    // TODO(golem): the name is narrower than the contract now — a latched unit
    // gets the forcing verb ([`reload_or_restart_verb`]). Renaming ripples through
    // `reconciler.rs`, `fake_reconciler.rs`, `foreman.rs` and four integration
    // tests; mechanical, and separate.
    fn try_reload_or_restart(&self, unit: &str) -> EnactResult<()> {
        let latched_failed = self.systemd_failed(unit)?;
        if latched_failed {
            let mut discard = |_level, _line: &str| {};
            self.clear_failed_latch(unit, &mut discard);
        }
        let verb = reload_or_restart_verb(latched_failed);
        let reloaded = self.runner.run("systemctl", &[verb, unit])?;
        if !reloaded.succeeded() {
            return Err(EnactError::Retryable(format!(
                "systemctl {verb} {unit}: {}",
                reloaded.stderr
            )));
        }
        Ok(())
    }

    fn diagnose(&self, glyph: &Glyph) -> Option<String> {
        match glyph {
            Glyph::SystemdService { unit } => self.diagnose_systemd(unit),
            _ => None,
        }
    }
}

/// Whether a failed `enable` was refused because the unit is generated —
/// detected by systemd's "transient or generated" error text. A substring match
/// on stderr, not a structural check; see [`HostReconciler::apply_systemd`] for
/// why and the sturdier signal to move to.
fn is_generated_unit(stderr: &str) -> bool {
    stderr.contains("transient or generated")
}

/// Which verb the restart bracket issues. `try-restart` is the default: starting
/// an inactive unit is the `systemdService` glyph's job, not a config change's
/// (ADR 0036). A latched-failed unit gets the forcing `restart`, since
/// `try-restart` would exit 0 and change nothing.
///
/// NOTE: `latched_failed` is the `is-failed` answer from before `reset-failed`
/// ran — the state golem found, not the one it just cleared.
fn restart_verb(latched_failed: bool) -> &'static str {
    if latched_failed {
        "restart"
    } else {
        "try-restart"
    }
}

/// [`restart_verb`] one rung lighter for the `notifies` path: reload where the
/// unit supports it, restart otherwise. Same exception for a latched unit, and
/// the same reason.
fn reload_or_restart_verb(latched_failed: bool) -> &'static str {
    if latched_failed {
        "reload-or-restart"
    } else {
        "try-reload-or-restart"
    }
}

fn apt_install_names(ops: &[GlyphOp]) -> Vec<String> {
    let mut names = Vec::new();
    for op in ops {
        if let GlyphOp::Install {
            glyph: Glyph::AptPackage { name },
            ..
        } = op
        {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    names
}

fn apt_glyph_names(ops: &[GlyphOp]) -> Vec<String> {
    let mut names = Vec::new();
    for op in ops {
        if let Glyph::AptPackage { name } = op.glyph() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    names
}

/// The one predicate for "does this `${Status}` field mean installed",
/// shared by [`HostReconciler::apt_installed`] (apply, one name at a time)
/// and [`dpkg_installed_names`] (observe, one batch) so the two paths cannot
/// independently drift on what "installed" means — the same fix
/// [`contains_line`] is for `lineInFile`. An exact, trimmed comparison: a
/// **substring** match against `"install ok installed"` also matches
/// `"deinstall ok installed"` (the genuine dpkg state a package reaches when
/// marked for removal but not yet removed) starting at index 2, which is the
/// bug this predicate exists to close off for good.
fn dpkg_status_is_installed(status: &str) -> bool {
    status.trim() == "install ok installed"
}

/// Parse a `${Package} ${Status}\n`-formatted `dpkg-query` batch: one line
/// per name dpkg knows about, present or not, and no line at all for a name
/// it has never heard of. A removed-but-configured package reads `deinstall
/// ok config-files`, which [`dpkg_status_is_installed`] excludes on purpose.
/// Pure, and never looks at an exit status: the batch's exit-code trap is
/// [`HostReconciler::observe_apt_batch`]'s to avoid, not this parser's.
fn dpkg_installed_names(stdout: &str) -> std::collections::BTreeSet<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let (name, status) = line.split_once(' ')?;
            dpkg_status_is_installed(status).then(|| name.to_string())
        })
        .collect()
}

fn outcome(glyph: &Glyph, cid: ContentId, inverse: Inverse, changed: bool) -> Outcome {
    Outcome {
        op: GlyphOp::Install {
            cid,
            glyph: glyph.clone(),
        },
        cid,
        inverse,
        changed,
    }
}

fn apply_file(
    path: &str,
    contents: &str,
    perms: &Perms,
    cid: ContentId,
    glyph: &Glyph,
    keyring: &Keyring,
) -> EnactResult<Outcome> {
    let prior = read_file(path)?;
    if let Some((prior_contents, prior_perms)) = &prior {
        if prior_contents == contents && perms_match(prior_perms, perms)? {
            return Ok(outcome(glyph, cid, Inverse::Nothing, false));
        }
    }
    write_file_atomic(path, contents, perms)?;
    let inverse = match prior {
        Some((prior_contents, prior_perms)) => Inverse::RestoreFile {
            path: path.to_string(),
            contents: keyring.seal(&prior_contents, &glyph.key())?,
            perms: prior_perms,
        },
        None => Inverse::DeleteFile {
            path: path.to_string(),
        },
    };
    Ok(outcome(glyph, cid, inverse, true))
}

/// Ensure a directory at `path` with `perms`, dispatched from the `Directory`
/// entry arm. Three cases (ADR 0019 §3), each recording an inverse that reverses
/// exactly what this apply did and no more:
///
/// - **Already a directory** — restore `perms` if they differ
///   ([`Inverse::RestoreDirMeta`] holding the prior perms, so reverse chmod/chowns
///   back and never removes the directory); no-op if they already match.
/// - **Absent** — `create_dir_all` via [`create_missing_components`], then set
///   perms/ownership. The inverse ([`Inverse::RemoveDirectory`]) carries the
///   exact components golem created so reverse removes only those (see
///   [`remove_directory`]).
/// - **A non-directory already at `path`** — refuse with `Fatal` rather than
///   clobber a pre-existing file/symlink golem did not create (the ADR 0015
///   "never touch state it did not record creating" rule).
fn apply_directory(
    path: &str,
    perms: &Perms,
    cid: ContentId,
    glyph: &Glyph,
) -> EnactResult<Outcome> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let prior_perms = observe_perms(path)?;
            if perms_match(&prior_perms, perms)? {
                return Ok(outcome(glyph, cid, Inverse::Nothing, false));
            }
            apply_perms(path, perms)?;
            Ok(outcome(
                glyph,
                cid,
                Inverse::RestoreDirMeta {
                    path: path.to_string(),
                    prior_perms,
                },
                true,
            ))
        }
        Ok(_) => Err(EnactError::Fatal(format!(
            "refuse to replace pre-existing non-directory at {path} with a directory"
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let created = create_missing_components(path)?;
            apply_perms(path, perms)?;
            Ok(outcome(
                glyph,
                cid,
                Inverse::RemoveDirectory {
                    path: path.to_string(),
                    created,
                },
                true,
            ))
        }
        Err(e) => Err(EnactError::Retryable(format!("stat {path}: {e}"))),
    }
}

/// Ensure a symlink `path` -> `target`, dispatched from the `Symlink` entry arm.
/// The arm carries no `Perms`, so there is no mode to set — a symlink's own mode
/// is not honoured on Linux (ADR 0019 §3). Cases:
///
/// - **Already a symlink to `target`** — no-op. A symlink pointing *elsewhere* is
///   refused with `Fatal`: golem did not create it, so repointing it would clobber
///   pre-existing state.
/// - **Absent** — `mkdir -p` the parent, create the symlink, record
///   [`Inverse::RemoveSymlink`] so reverse `unlink`s only the link golem made.
/// - **A non-symlink already at `path`** — refuse with `Fatal` rather than replace
///   a pre-existing entry (the ADR 0015 discipline; this is the one genuinely new
///   hazard the symlink arm introduces).
fn apply_symlink(path: &str, target: &str, cid: ContentId, glyph: &Glyph) -> EnactResult<Outcome> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let current = fs::read_link(path)
                .map_err(|e| EnactError::Retryable(format!("readlink {path}: {e}")))?;
            if current == Path::new(target) {
                return Ok(outcome(glyph, cid, Inverse::Nothing, false));
            }
            Err(EnactError::Fatal(format!(
                "refuse to repoint pre-existing symlink at {path} (points to {})",
                current.display()
            )))
        }
        Ok(_) => Err(EnactError::Fatal(format!(
            "refuse to replace pre-existing entry at {path} with a symlink"
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
            create_missing_components(&parent.to_string_lossy())?;
            std::os::unix::fs::symlink(target, path)
                .map_err(|e| EnactError::Retryable(format!("symlink {path} -> {target}: {e}")))?;
            Ok(outcome(
                glyph,
                cid,
                Inverse::RemoveSymlink {
                    path: path.to_string(),
                },
                true,
            ))
        }
        Err(e) => Err(EnactError::Retryable(format!("stat {path}: {e}"))),
    }
}

/// The prior `(contents, perms)` of a file, or `None` if it is absent — the
/// state captured for the `file` inverse. Reads contents as a `String`, so a
/// non-UTF-8 prior file is a `Fatal` error (the inline-inverse limit noted in
/// the module doc).
fn read_file(path: &str) -> EnactResult<Option<(String, Perms)>> {
    match fs::read(path) {
        Ok(bytes) => {
            let contents = String::from_utf8(bytes)
                .map_err(|e| EnactError::Fatal(format!("read {path}: not utf-8: {e}")))?;
            Ok(Some((contents, observe_perms(path)?)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(EnactError::Retryable(format!("read {path}: {e}"))),
    }
}

/// The permission bits and ownership currently at `path`, captured for a
/// restoring inverse. Ownership is recorded as resolved names when the uid/gid
/// resolves, so reverse re-resolves them on the host the same way apply does.
fn observe_perms(path: &str) -> EnactResult<Perms> {
    use std::os::unix::fs::MetadataExt;
    let meta =
        fs::metadata(path).map_err(|e| EnactError::Retryable(format!("stat {path}: {e}")))?;
    Ok(Perms {
        mode: (meta.permissions().mode() & 0o7777) as u16,
        owner: Some(owner_label(meta.uid())),
        group: Some(group_label(meta.gid())),
    })
}

/// Whether the host's current `prior` perms already realize the `desired` ones:
/// same mode, and for each of owner/group the desired name (when set) resolves
/// to the same id the prior name resolves to. An unset desired owner/group is
/// "leave as-is", so it always matches. Feeds both `apply`'s no-op check and
/// every `observe_*` verdict above, so a glyph naming no owner also
/// *observes* as matching whatever owner the host happens to have — correct,
/// consistent with apply, and the fact most likely to be filed as a bug.
fn perms_match(prior: &Perms, desired: &Perms) -> EnactResult<bool> {
    if prior.mode != desired.mode {
        return Ok(false);
    }
    if let Some(name) = &desired.owner {
        if resolve_uid(name)?
            != prior
                .owner
                .as_deref()
                .map(resolve_uid)
                .transpose()?
                .flatten()
        {
            return Ok(false);
        }
    }
    if let Some(name) = &desired.group {
        if resolve_gid(name)?
            != prior
                .group
                .as_deref()
                .map(resolve_gid)
                .transpose()?
                .flatten()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn observe_presence(path: &str) -> Observation {
    match fs::symlink_metadata(path) {
        Ok(_) => Observation::Realized,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Observation::Absent,
        Err(_) => Observation::Unknown(Unknowable::Unreadable),
    }
}

fn observe_file(path: &str, contents: &str, perms: &Perms) -> Observation {
    match observe_file_verdict(path, contents, perms) {
        Ok(observation) => observation,
        Err(_) => Observation::Unknown(Unknowable::Unreadable),
    }
}

fn observe_file_verdict(path: &str, contents: &str, perms: &Perms) -> EnactResult<Observation> {
    if let Ok(meta) = fs::metadata(path) {
        // A length mismatch alone settles `Divergent` without reading the
        // file — the cheap case; same-length bodies fall through and get
        // compared below.
        if meta.len() != contents.len() as u64 {
            return Ok(Observation::Divergent);
        }
    }
    match read_file(path)? {
        None => Ok(Observation::Absent),
        Some((prior_contents, prior_perms)) => {
            if prior_contents == contents && perms_match(&prior_perms, perms)? {
                Ok(Observation::Realized)
            } else {
                Ok(Observation::Divergent)
            }
        }
    }
}

fn observe_directory(path: &str, perms: &Perms) -> Observation {
    match observe_directory_verdict(path, perms) {
        Ok(observation) => observation,
        Err(_) => Observation::Unknown(Unknowable::Unreadable),
    }
}

fn observe_directory_verdict(path: &str, perms: &Perms) -> EnactResult<Observation> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            if perms_match(&observe_perms(path)?, perms)? {
                Ok(Observation::Realized)
            } else {
                Ok(Observation::Divergent)
            }
        }
        Ok(_) => Ok(Observation::Divergent),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Observation::Absent),
        Err(e) => Err(EnactError::Retryable(format!("stat {path}: {e}"))),
    }
}

fn observe_symlink(path: &str, target: &str) -> Observation {
    match observe_symlink_verdict(path, target) {
        Ok(observation) => observation,
        Err(_) => Observation::Unknown(Unknowable::Unreadable),
    }
}

fn observe_symlink_verdict(path: &str, target: &str) -> EnactResult<Observation> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let current = fs::read_link(path)
                .map_err(|e| EnactError::Retryable(format!("readlink {path}: {e}")))?;
            if current == Path::new(target) {
                Ok(Observation::Realized)
            } else {
                Ok(Observation::Divergent)
            }
        }
        Ok(_) => Ok(Observation::Divergent),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Observation::Absent),
        Err(e) => Err(EnactError::Retryable(format!("stat {path}: {e}"))),
    }
}

fn observe_line(
    path: &str,
    line: &str,
    cache: &mut std::collections::BTreeMap<String, Result<Option<String>, ()>>,
) -> Observation {
    // `Ok(None)` (file never written) and `Err(())` (unreadable, e.g.
    // non-UTF-8) must stay distinguishable through the cache — collapsing
    // them would report an unreadable file as `Absent`.
    let source = cache
        .entry(path.to_string())
        .or_insert_with(|| match fs::read_to_string(path) {
            Ok(contents) => Ok(Some(contents)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(()),
        });
    match source {
        Ok(Some(contents)) if contains_line(contents, line) => Observation::Realized,
        Ok(_) => Observation::Absent,
        Err(()) => Observation::Unknown(Unknowable::Unreadable),
    }
}

/// Bring `path`'s ownership and mode to `perms`: resolve each set owner/group
/// name to a uid/gid and `chown` (an unset name is "leave as-is" — no `chown` for
/// that axis), then `chmod` to `mode`. An owner/group name that does not resolve
/// on the host is a `Fatal`. Invoked only from the arms that carry a `Perms`
/// (`File`, `Directory`) — the type forbids ever applying a mode to a symlink.
/// Also serves as the reverse of [`Inverse::RestoreDirMeta`], restoring a
/// directory's prior perms.
fn apply_perms(path: &str, perms: &Perms) -> EnactResult<()> {
    let uid = match &perms.owner {
        Some(name) => {
            Some(Uid::from_raw(resolve_uid(name)?.ok_or_else(|| {
                EnactError::Fatal(format!("unknown owner `{name}`"))
            })?))
        }
        None => None,
    };
    let gid = match &perms.group {
        Some(name) => {
            Some(Gid::from_raw(resolve_gid(name)?.ok_or_else(|| {
                EnactError::Fatal(format!("unknown group `{name}`"))
            })?))
        }
        None => None,
    };
    if uid.is_some() || gid.is_some() {
        chown(Path::new(path), uid, gid)
            .map_err(|e| EnactError::Retryable(format!("chown {path}: {e}")))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(perms.mode as u32))
        .map_err(|e| EnactError::Retryable(format!("chmod {path}: {e}")))
}

fn ownership_of(path: &Path) -> EnactResult<(Uid, Gid)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path)
        .map_err(|e| EnactError::Retryable(format!("stat {}: {e}", path.display())))?;
    Ok((Uid::from_raw(meta.uid()), Gid::from_raw(meta.gid())))
}

fn existing_ownership(path: &Path) -> EnactResult<Option<(Uid, Gid)>> {
    match fs::metadata(path) {
        Ok(_) => ownership_of(path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(EnactError::Retryable(format!(
            "stat {}: {e}",
            path.display()
        ))),
    }
}

fn chown_when_different(path: &Path, uid: Uid, gid: Gid) -> EnactResult<()> {
    if ownership_of(path)? == (uid, gid) {
        return Ok(());
    }
    chown(path, Some(uid), Some(gid))
        .map_err(|e| EnactError::Retryable(format!("chown {}: {e}", path.display())))
}

fn unset_ownership_axes_from(existing: (Uid, Gid), perms: &Perms) -> (Option<Uid>, Option<Gid>) {
    (
        perms.owner.is_none().then_some(existing.0),
        perms.group.is_none().then_some(existing.1),
    )
}

fn owner_label(raw: u32) -> String {
    User::from_uid(Uid::from_raw(raw))
        .ok()
        .flatten()
        .map_or_else(|| raw.to_string(), |u| u.name)
}

fn group_label(raw: u32) -> String {
    Group::from_gid(Gid::from_raw(raw))
        .ok()
        .flatten()
        .map_or_else(|| raw.to_string(), |g| g.name)
}

fn resolve_uid(name: &str) -> EnactResult<Option<u32>> {
    let named = User::from_name(name)
        .map_err(|e| EnactError::Retryable(format!("resolve owner `{name}`: {e}")))?
        .map(|u| u.uid.as_raw());
    Ok(named.or_else(|| name.parse().ok()))
}

fn resolve_gid(name: &str) -> EnactResult<Option<u32>> {
    let named = Group::from_name(name)
        .map_err(|e| EnactError::Retryable(format!("resolve group `{name}`: {e}")))?
        .map(|g| g.gid.as_raw());
    Ok(named.or_else(|| name.parse().ok()))
}

/// The path's missing ancestor components, created deepest-first: walk up to the
/// first existing ancestor, then `mkdir` each missing component top-down and
/// return them deepest-first — the exact list `reverse` `rmdir`s to undo only
/// what golem created.
fn create_missing_components(path: &str) -> EnactResult<Vec<String>> {
    let target = Path::new(path);
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cursor = Some(target);
    while let Some(component) = cursor {
        if component.as_os_str().is_empty() || component.exists() {
            break;
        }
        missing.push(component.to_path_buf());
        cursor = component.parent();
    }
    let mut created = Vec::with_capacity(missing.len());
    let inherited = match missing.last().and_then(|outermost| outermost.parent()) {
        Some(ancestor) if !ancestor.as_os_str().is_empty() => Some(ownership_of(ancestor)?),
        _ => None,
    };
    for component in missing.iter().rev() {
        fs::create_dir(component)
            .map_err(|e| EnactError::Retryable(format!("mkdir {}: {e}", component.display())))?;
        if let Some((uid, gid)) = inherited {
            chown_when_different(component, uid, gid)?;
        }
    }
    for component in missing {
        created.push(component.to_string_lossy().into_owned());
    }
    Ok(created)
}

/// Write `contents` to `path` at `perms` atomically: fill a temp file in the
/// target directory, set its permissions and ownership, then rename it over the
/// target, so a reader never sees a half-written file.
fn write_file_atomic(path: &str, contents: &str, perms: &Perms) -> EnactResult<()> {
    let target = Path::new(path);
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    create_missing_components(&dir.to_string_lossy())?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| EnactError::Retryable(format!("temp in {}: {e}", dir.display())))?;
    temp.write_all(contents.as_bytes())
        .map_err(|e| EnactError::Retryable(format!("write temp for {path}: {e}")))?;
    temp.flush()
        .map_err(|e| EnactError::Retryable(format!("flush temp for {path}: {e}")))?;
    let temp_path = temp
        .path()
        .to_str()
        .ok_or_else(|| EnactError::Fatal(format!("non-utf8 temp path for {path}")))?
        .to_string();
    if let Some(existing) = existing_ownership(target)? {
        let (uid, gid) = unset_ownership_axes_from(existing, perms);
        if uid.is_some() || gid.is_some() {
            chown(Path::new(&temp_path), uid, gid)
                .map_err(|e| EnactError::Retryable(format!("chown {temp_path}: {e}")))?;
        }
    }
    apply_perms(&temp_path, perms)?;
    temp.persist(target)
        .map_err(|e| EnactError::Retryable(format!("persist {path}: {e}")))?;
    Ok(())
}

fn restore_file(path: &str, contents: &str, perms: &Perms) -> EnactResult<()> {
    write_file_atomic(path, contents, perms)
}

fn delete_file(path: &str) -> EnactResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(EnactError::Retryable(format!("remove {path}: {e}"))),
    }
}

/// Remove only the empty directory components golem created, deepest-first,
/// stopping at the first that is non-empty (a later glyph or a container may
/// have populated it). Never `rm -rf`.
fn remove_directory(path: &str, created: &[String]) -> EnactResult<()> {
    let _ = path;
    for component in created {
        match fs::remove_dir(component) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if is_not_empty(&e) => break,
            Err(e) => return Err(EnactError::Retryable(format!("rmdir {component}: {e}"))),
        }
    }
    Ok(())
}

fn is_not_empty(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(nix::libc::ENOTEMPTY) || e.raw_os_error() == Some(nix::libc::EEXIST)
}

fn remove_symlink(path: &str) -> EnactResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(EnactError::Retryable(format!("unlink {path}: {e}"))),
    }
}

fn apply_line_in_file(
    path: &str,
    line: &str,
    sealed: &Text,
    cid: ContentId,
    glyph: &Glyph,
) -> EnactResult<Outcome> {
    if file_has_line(path, line)? {
        return Ok(outcome(glyph, cid, Inverse::Nothing, false));
    }
    append_line(path, line)?;
    Ok(outcome(
        glyph,
        cid,
        Inverse::RemoveLineInFile {
            path: path.to_string(),
            line: sealed.clone(),
        },
        true,
    ))
}

fn file_has_line(path: &str, line: &str) -> EnactResult<bool> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(contains_line(&contents, line)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(EnactError::Retryable(format!("read {path}: {e}"))),
    }
}

/// The one predicate for "is `line` among `contents`'s lines", shared by
/// [`file_has_line`] (apply) and [`observe_line`] (observe) so the two paths
/// cannot independently drift on what "contains" means.
fn contains_line(contents: &str, line: &str) -> bool {
    contents.lines().any(|l| l == line)
}

fn append_line(path: &str, line: &str) -> EnactResult<()> {
    let target = Path::new(path);
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    create_missing_components(&dir.to_string_lossy())?;
    let mut existing = fs::read_to_string(path).unwrap_or_default();
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    existing.push_str(line);
    existing.push('\n');
    fs::write(path, existing).map_err(|e| EnactError::Retryable(format!("append {path}: {e}")))?;
    Ok(())
}

/// Remove the **first** occurrence of `line` from the file — the one golem
/// appended — leaving any duplicate the host already had, and preserving the
/// file's trailing-newline shape.
fn remove_line_in_file(path: &str, line: &str) -> EnactResult<()> {
    let contents = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(EnactError::Retryable(format!("read {path}: {e}"))),
    };
    let trailing_newline = contents.ends_with('\n');
    let mut removed = false;
    let kept: Vec<&str> = contents
        .lines()
        .filter(|l| {
            if !removed && *l == line {
                removed = true;
                false
            } else {
                true
            }
        })
        .collect();
    let mut rebuilt = kept.join("\n");
    if trailing_newline && !rebuilt.is_empty() {
        rebuilt.push('\n');
    }
    fs::write(path, rebuilt).map_err(|e| EnactError::Retryable(format!("rewrite {path}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::{FakeCommandRunner, RefusedReset, ScriptedStreamingRunner};
    use crate::progress::EventLevel;
    use crate::reconcile::glyph_content_id;

    #[test]
    fn apt_apply_streams_scripted_command_lines_to_the_sink() {
        let runner = ScriptedStreamingRunner::for_install(
            "podman",
            &["Unpacking podman (4.3.1) ...", "Setting up podman ..."],
        );
        let rec = HostReconciler::with_runner(runner);
        let glyph = apt("podman");
        let cid = glyph_content_id(&glyph);

        let mut seen: Vec<(EventLevel, String)> = Vec::new();
        let mut sink = |level: EventLevel, line: &str| seen.push((level, line.to_string()));
        let outcome = rec.apply_streaming(&glyph, cid, &mut sink).unwrap();

        assert!(outcome.changed);
        let messages: Vec<&str> = seen.iter().map(|(_, m)| m.as_str()).collect();
        assert!(
            messages.contains(&"Unpacking podman (4.3.1) ..."),
            "expected the install output to stream, saw {messages:?}"
        );
        assert!(messages.contains(&"Setting up podman ..."));
        assert!(
            seen.iter().all(|(lvl, _)| matches!(lvl, EventLevel::Info)),
            "scripted stdout lines stream at Info"
        );
    }

    #[test]
    fn filesystem_apply_streaming_touches_no_sink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.conf");
        let path = path.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = file_glyph(path, "desired\n", 0o644);
        let cid = glyph_content_id(&glyph);

        let mut count = 0usize;
        let mut sink = |_lvl: EventLevel, _line: &str| count += 1;
        rec.apply_streaming(&glyph, cid, &mut sink).unwrap();
        assert_eq!(
            count, 0,
            "a file reconciler runs no command, so it streams nothing"
        );
    }

    fn apt(name: &str) -> Glyph {
        Glyph::AptPackage { name: name.into() }
    }

    fn systemd(unit: &str) -> Glyph {
        Glyph::SystemdService { unit: unit.into() }
    }

    fn perms(mode: u16) -> Perms {
        Perms {
            mode,
            owner: None,
            group: None,
        }
    }

    fn file_glyph(path: &str, contents: &str, mode: u16) -> Glyph {
        Glyph::Filesystem {
            path: path.into(),
            entry: Entry::File {
                contents: contents.into(),
                perms: perms(mode),
            },
        }
    }

    fn directory_glyph(path: &str, mode: u16) -> Glyph {
        Glyph::Filesystem {
            path: path.into(),
            entry: Entry::Directory { perms: perms(mode) },
        }
    }

    fn symlink_glyph(path: &str, target: &str) -> Glyph {
        Glyph::Filesystem {
            path: path.into(),
            entry: Entry::Symlink {
                target: target.into(),
            },
        }
    }

    fn line_glyph(path: &str, line: &str) -> Glyph {
        Glyph::LineInFile {
            path: path.into(),
            line: line.into(),
        }
    }

    #[test]
    fn diagnose_systemd_combines_status_and_journal_into_a_labeled_string() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let details = rec.diagnose(&systemd("fishnet.service")).unwrap();
        assert!(details.contains("=== systemctl status fishnet.service ==="));
        assert!(details.contains("Active: failed"));
        assert!(details.contains("=== journalctl -u fishnet.service ==="));
        assert!(details.contains("fishnet.service: Failed"));
    }

    #[test]
    fn diagnose_is_none_for_non_service_glyphs() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        assert!(rec.diagnose(&apt("podman")).is_none());
        assert!(rec.diagnose(&file_glyph("/etc/x", "y", 0o644)).is_none());
    }

    #[test]
    fn apt_isometry_when_absent_removes_on_reverse() {
        let runner = FakeCommandRunner::new();
        let rec = HostReconciler::with_runner(runner);
        let glyph = apt("nginx");
        let cid = glyph_content_id(&glyph);

        assert!(!runner_of(&rec).is_installed("nginx"));
        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert!(runner_of(&rec).is_installed("nginx"));

        rec.reverse(&outcome).unwrap();
        assert!(!runner_of(&rec).is_installed("nginx"));
    }

    #[test]
    fn apt_isometry_when_present_leaves_it() {
        let runner = FakeCommandRunner::with_installed(&["nginx"]);
        let rec = HostReconciler::with_runner(runner);
        let glyph = apt("nginx");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.inverse, Inverse::Nothing);

        rec.reverse(&outcome).unwrap();
        assert!(runner_of(&rec).is_installed("nginx"));
    }

    #[test]
    fn apt_updates_package_list_before_installing() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = apt("nginx");
        let cid = glyph_content_id(&glyph);

        rec.apply(&glyph, cid).unwrap();

        let log = runner_of(&rec).log();
        let update = log.iter().position(|c| c == "apt-get update");
        let install = log.iter().position(|c| c == "apt-get install -y nginx");
        assert!(
            update.is_some(),
            "expected an apt-get update, log was {log:?}"
        );
        assert!(
            install.is_some(),
            "expected an apt-get install, log was {log:?}"
        );
        assert!(
            update < install,
            "apt-get update must precede install, log was {log:?}"
        );
    }

    #[test]
    fn apt_reapply_same_cid_is_unchanged() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = apt("nginx");
        let cid = glyph_content_id(&glyph);
        assert!(rec.apply(&glyph, cid).unwrap().changed);
        assert!(!rec.apply(&glyph, cid).unwrap().changed);
    }

    fn install_op(glyph: &Glyph) -> GlyphOp {
        GlyphOp::Install {
            cid: glyph_content_id(glyph),
            glyph: glyph.clone(),
        }
    }

    #[test]
    fn prepare_batches_all_apt_installs_into_one_invocation() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&apt("podman")), install_op(&apt("htop"))];
        rec.prepare(&ops).unwrap();
        let log = runner_of(&rec).log();
        let batched = log.iter().any(|c| c == "apt-get install -y podman htop");
        assert!(batched, "expected one batched install, log was {log:?}");
        let per_glyph = log
            .iter()
            .filter(|c| c.as_str() == "apt-get install -y podman")
            .count();
        assert_eq!(per_glyph, 0, "no per-glyph install when the batch succeeds");
        assert!(runner_of(&rec).is_installed("podman") && runner_of(&rec).is_installed("htop"));
    }

    struct FlakyBatchRunner {
        inner: FakeCommandRunner,
    }
    impl FlakyBatchRunner {
        fn new() -> Self {
            Self {
                inner: FakeCommandRunner::new(),
            }
        }
        fn inner_installed(&self, p: &str) -> bool {
            self.inner.is_installed(p)
        }
    }
    impl CommandRunner for FlakyBatchRunner {
        fn run(&self, program: &str, args: &[&str]) -> EnactResult<crate::host::CommandOutput> {
            if program == "apt-get" && args.first() == Some(&"install") {
                let pkgs: Vec<&str> = args
                    .iter()
                    .skip(1)
                    .filter(|a| !a.starts_with('-'))
                    .copied()
                    .collect();
                if pkgs.len() > 1 {
                    return Ok(crate::host::CommandOutput {
                        status: 100,
                        stdout: String::new(),
                        stderr: "batch unresolved".into(),
                    });
                }
                if pkgs == ["nope"] {
                    return Ok(crate::host::CommandOutput {
                        status: 100,
                        stdout: String::new(),
                        stderr: "no such package nope".into(),
                    });
                }
            }
            self.inner.run(program, args)
        }
    }

    #[test]
    fn a_failed_batch_falls_back_to_per_glyph_installs() {
        let rec = HostReconciler::with_runner(FlakyBatchRunner::new());
        let ok = rec.prepare(&[install_op(&apt("podman")), install_op(&apt("htop"))]);
        assert!(
            ok.is_ok(),
            "two good packages install per-glyph after the batch fails"
        );

        let partial = rec.prepare(&[install_op(&apt("curl")), install_op(&apt("nope"))]);
        let outcome = partial.expect(
            "prepare stays Ok even when the fallback partially fails; the verify loop's dpkg \
             truth is the receipt, and per-unit enact classifies whatever is still unresolved",
        );
        assert!(
            outcome.batch_installed.contains("curl"),
            "the good sibling's dpkg-verified install is still reported, got {:?}",
            outcome.batch_installed
        );
        assert!(
            !outcome.batch_installed.contains("nope"),
            "the still-unresolved package is excluded, got {:?}",
            outcome.batch_installed
        );
        assert!(
            runner_of(&rec).inner_installed("curl"),
            "the good sibling still installed via fallback"
        );
        assert!(
            !runner_of(&rec).inner_installed("nope"),
            "the bad package never installed"
        );
    }

    #[test]
    fn systemd_daemon_reloads_before_enable() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", false, false));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        rec.apply(&glyph, cid).unwrap();

        let log = runner_of(&rec).log();
        let reload = log.iter().position(|c| c == "systemctl daemon-reload");
        let enable = log.iter().position(|c| c == "systemctl enable --now app");
        assert!(
            reload.is_some(),
            "expected a daemon-reload, log was {log:?}"
        );
        assert!(
            enable.is_some(),
            "expected an enable --now, log was {log:?}"
        );
        assert!(
            reload < enable,
            "daemon-reload must precede enable, log was {log:?}"
        );
    }

    struct ReloadCountingRunner {
        inner: FakeCommandRunner,
        in_flight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        max_seen: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl ReloadCountingRunner {
        fn new() -> Self {
            Self {
                inner: FakeCommandRunner::new(),
                in_flight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                max_seen: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }
    impl CommandRunner for ReloadCountingRunner {
        fn run(&self, program: &str, args: &[&str]) -> EnactResult<crate::host::CommandOutput> {
            if program == "systemctl" && args == ["daemon-reload"] {
                let now = self
                    .in_flight
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.max_seen
                    .fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                for _ in 0..2000 {
                    std::hint::spin_loop();
                }
                self.in_flight
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            self.inner.run(program, args)
        }
        fn run_streaming(
            &self,
            program: &str,
            args: &[&str],
            _sink: &mut CommandSink<'_>,
        ) -> EnactResult<crate::host::CommandOutput> {
            self.run(program, args)
        }
    }

    #[test]
    fn concurrent_daemon_reloads_are_serialized() {
        let runner = ReloadCountingRunner::new();
        let max = runner.max_seen.clone();
        let rec = std::sync::Arc::new(HostReconciler::with_runner(runner));
        std::thread::scope(|s| {
            for unit in ["a", "b", "c", "d"] {
                let rec = rec.clone();
                s.spawn(move || {
                    let g = systemd(unit);
                    let _ = rec.apply(&g, glyph_content_id(&g));
                });
            }
        });
        assert_eq!(
            max.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no two daemon-reloads were ever in flight at once"
        );
    }

    #[test]
    fn line_in_file_serializes_one_path_and_overlaps_distinct_paths() {
        let dir = tempfile::tempdir().unwrap();
        let same = dir.path().join("same");
        let same = same.to_str().unwrap().to_string();
        let other = dir.path().join("other");
        let other = other.to_str().unwrap().to_string();
        let rec = std::sync::Arc::new(HostReconciler::with_runner(FakeCommandRunner::new()));

        let held = rec.line_lock_for(&same);
        let guard = held.lock().unwrap();

        let overlap = {
            let rec = rec.clone();
            let other = other.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let g = line_glyph(&other, "distinct");
                let _ = rec.apply(&g, glyph_content_id(&g));
                let _ = tx.send(());
            });
            rx.recv_timeout(std::time::Duration::from_secs(5))
        };
        assert!(
            overlap.is_ok(),
            "a writer to a distinct path is not blocked by another path's held lock"
        );

        let blocked = {
            let rec = rec.clone();
            let same = same.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let g = line_glyph(&same, "contended");
                let _ = rec.apply(&g, glyph_content_id(&g));
                let _ = tx.send(());
            });
            let stalled = rx
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err();
            drop(guard);
            let finished = rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
            (stalled, finished)
        };
        assert!(
            blocked.0,
            "a second writer to the same path blocks while the path lock is held"
        );
        assert!(
            blocked.1,
            "the blocked same-path writer proceeds once the lock is released"
        );
        assert_eq!(fs::read_to_string(&same).unwrap(), "contended\n");
        assert_eq!(fs::read_to_string(&other).unwrap(), "distinct\n");
    }

    #[test]
    fn systemd_isometry_when_disabled_reverts_fully() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", false, false));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert!(runner_of(&rec).is_enabled("app") && runner_of(&rec).is_active("app"));

        rec.reverse(&outcome).unwrap();
        assert!(!runner_of(&rec).is_enabled("app") && !runner_of(&rec).is_active("app"));
    }

    #[test]
    fn systemd_isometry_when_enabled_active_leaves_it() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, true));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.inverse, Inverse::Nothing);

        let log = runner_of(&rec).log();
        assert!(
            !log.iter().any(|c| c.starts_with("systemctl is-failed")),
            "a settled unit returns before the latch probe, so it costs no extra command, \
             log was {log:?}"
        );

        rec.reverse(&outcome).unwrap();
        assert!(runner_of(&rec).is_enabled("app") && runner_of(&rec).is_active("app"));
    }

    #[test]
    fn systemd_isometry_when_enabled_but_inactive_restores_inactive() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, false));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert!(runner_of(&rec).is_enabled("app") && runner_of(&rec).is_active("app"));

        rec.reverse(&outcome).unwrap();
        assert!(runner_of(&rec).is_enabled("app"));
        assert!(!runner_of(&rec).is_active("app"));
    }

    #[test]
    fn systemd_generated_unit_falls_back_to_start() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_generated_service("app"));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert!(runner_of(&rec).is_active("app"));

        let log = runner_of(&rec).log();
        assert!(
            log.iter().any(|c| c == "systemctl enable --now app"),
            "expected an enable attempt, log was {log:?}"
        );
        assert!(
            log.iter().any(|c| c == "systemctl start app"),
            "expected a start fallback after enable was refused, log was {log:?}"
        );
        assert_eq!(
            outcome.inverse,
            Inverse::DisableSystemdService {
                unit: "app".into(),
                prior_enabled: true,
                prior_active: false,
                started_only: true,
            }
        );
    }

    #[test]
    fn systemd_generated_unit_reverse_stops_never_disables() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_generated_service("app"));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(runner_of(&rec).is_active("app"));

        rec.reverse(&outcome).unwrap();
        assert!(!runner_of(&rec).is_active("app"));
        assert!(runner_of(&rec).is_enabled("app"));

        let log = runner_of(&rec).log();
        assert!(
            log.iter().any(|c| c == "systemctl stop app"),
            "reverse must stop the started-only unit, log was {log:?}"
        );
        assert!(
            !log.iter().any(|c| c.starts_with("systemctl disable")),
            "reverse must never disable a unit golem only started, log was {log:?}"
        );
    }

    #[test]
    fn systemd_plain_unit_records_enabled_not_started_only() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", false, false));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert_eq!(
            outcome.inverse,
            Inverse::DisableSystemdService {
                unit: "app".into(),
                prior_enabled: false,
                prior_active: false,
                started_only: false,
            }
        );
    }

    #[test]
    fn systemd_apply_clears_a_latched_failure_before_starting_the_unit() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_service("app", true, false).latched_failed("app"),
        );
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();

        assert!(outcome.changed);
        assert!(runner_of(&rec).is_active("app"));
        assert!(!runner_of(&rec).is_failed("app"));

        let log = runner_of(&rec).log();
        let reset = log.iter().position(|c| c == "systemctl reset-failed app");
        let reload = log.iter().position(|c| c == "systemctl daemon-reload");
        let enable = log.iter().position(|c| c == "systemctl enable --now app");
        assert!(
            reset.is_some(),
            "expected a reset-failed for the latched unit, log was {log:?}"
        );
        assert!(
            reset < reload && reload < enable,
            "reset-failed must precede daemon-reload and enable --now, log was {log:?}"
        );
    }

    #[test]
    fn systemd_apply_proceeds_to_the_start_when_reset_failed_is_refused() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_service("app", true, false)
                .latched_failed("app")
                .refusing_reset("app", RefusedReset::AccessDenied),
        );
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let failure = rec.apply(&glyph, cid).unwrap_err();

        let log = runner_of(&rec).log();
        let reset = log.iter().position(|c| c == "systemctl reset-failed app");
        let enable = log.iter().position(|c| c == "systemctl enable --now app");
        assert!(
            reset.is_some() && reset < enable,
            "a refused reset is not control flow: the start still runs, log was {log:?}"
        );
        match failure {
            EnactError::Retryable(message) => {
                assert!(
                    message.starts_with("systemctl enable --now app:"),
                    "the operator gets the start's error, got {message:?}"
                );
                assert!(
                    !message.contains("reset-failed"),
                    "the housekeeping failure must not bury the diagnosis, got {message:?}"
                );
            }
            other => panic!("expected the start's Retryable, got {other:?}"),
        }
    }

    #[test]
    fn systemd_apply_settles_when_a_refused_reset_left_nothing_latched() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_service("app", true, false)
                .latched_failed("app")
                .refusing_reset("app", RefusedReset::UnitVanished),
        );
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec
            .apply(&glyph, cid)
            .expect("a refused reset never fails a reconcile the start itself can settle");

        assert!(outcome.changed);
        assert!(runner_of(&rec).is_active("app"));
        let log = runner_of(&rec).log();
        assert!(
            log.iter().any(|c| c == "systemctl reset-failed app"),
            "expected the reset attempt, log was {log:?}"
        );
        assert!(
            log.iter().any(|c| c == "systemctl enable --now app"),
            "expected the start after the refused reset, log was {log:?}"
        );
    }

    #[test]
    fn systemd_restart_bracket_proceeds_to_the_restart_when_reset_failed_is_refused() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_service("app", true, false)
                .latched_failed("app")
                .refusing_reset("app", RefusedReset::AccessDenied),
        );

        let failure = rec.restart_unit("app").unwrap_err();

        let log = runner_of(&rec).log();
        let reset = log.iter().position(|c| c == "systemctl reset-failed app");
        let restart = log.iter().position(|c| c == "systemctl restart app");
        assert!(
            reset.is_some() && reset < restart,
            "a refused reset is not control flow: the restart still runs, log was {log:?}"
        );
        match failure {
            EnactError::Retryable(message) => assert!(
                message.starts_with("systemctl restart app:"),
                "the operator gets the restart's error, got {message:?}"
            ),
            other => panic!("expected the restart's Retryable, got {other:?}"),
        }
    }

    #[test]
    fn systemd_apply_clears_a_latched_failure_before_the_generated_unit_start_fallback() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_generated_service("app").latched_failed("app"),
        );
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();

        assert!(outcome.changed);
        assert!(runner_of(&rec).is_active("app"));
        let log = runner_of(&rec).log();
        let reset = log.iter().position(|c| c == "systemctl reset-failed app");
        let start = log.iter().position(|c| c == "systemctl start app");
        assert!(
            start.is_some(),
            "expected the start fallback after enable was refused, log was {log:?}"
        );
        assert!(
            reset.is_some() && reset < start,
            "reset-failed must precede the start fallback, log was {log:?}"
        );
        assert_eq!(
            outcome.inverse,
            Inverse::DisableSystemdService {
                unit: "app".into(),
                prior_enabled: true,
                prior_active: false,
                started_only: true,
            }
        );
    }

    #[test]
    fn systemd_apply_leaves_a_merely_inactive_unit_unreset() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, false));
        let glyph = systemd("app");
        let cid = glyph_content_id(&glyph);

        rec.apply(&glyph, cid).unwrap();

        let log = runner_of(&rec).log();
        assert!(
            !log.iter().any(|c| c.starts_with("systemctl reset-failed")),
            "an inactive unit was never failed, so nothing is reset, log was {log:?}"
        );
    }

    #[test]
    fn systemd_restart_bracket_clears_a_latched_failure_and_really_restarts() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_service("app", true, false).latched_failed("app"),
        );

        rec.restart_unit("app").unwrap();

        assert!(runner_of(&rec).is_active("app"));
        assert!(!runner_of(&rec).is_failed("app"));
        let log = runner_of(&rec).log();
        let reset = log.iter().position(|c| c == "systemctl reset-failed app");
        let restart = log.iter().position(|c| c == "systemctl restart app");
        assert!(
            restart.is_some(),
            "a latched unit needs the forcing verb, log was {log:?}"
        );
        assert!(
            reset.is_some() && reset < restart,
            "reset-failed must precede the restart, log was {log:?}"
        );
        assert!(
            !log.iter().any(|c| c == "systemctl try-restart app"),
            "try-restart would silently no-op on a latched unit, log was {log:?}"
        );
    }

    #[test]
    fn systemd_restart_bracket_leaves_a_merely_inactive_unit_to_the_try_verb() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, false));

        rec.restart_unit("app").unwrap();

        assert!(!runner_of(&rec).is_active("app"));
        let log = runner_of(&rec).log();
        assert!(
            !log.iter().any(|c| c.starts_with("systemctl reset-failed")),
            "no reset for a unit that never failed, log was {log:?}"
        );
        assert!(
            !log.iter().any(|c| c == "systemctl restart app"),
            "an inactive unit's activation stays the systemdService glyph's call, log was {log:?}"
        );
        let reload = log.iter().position(|c| c == "systemctl daemon-reload");
        let try_restart = log.iter().position(|c| c == "systemctl try-restart app");
        assert!(
            try_restart.is_some(),
            "expected the try- verb, log was {log:?}"
        );
        assert!(
            reload < try_restart,
            "daemon-reload must still precede the try-restart, log was {log:?}"
        );
    }

    #[test]
    fn systemd_notify_clears_a_latched_failure_and_really_reloads_or_restarts() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_service("app", true, false).latched_failed("app"),
        );

        rec.try_reload_or_restart("app").unwrap();

        assert!(runner_of(&rec).is_active("app"));
        assert!(!runner_of(&rec).is_failed("app"));
        let log = runner_of(&rec).log();
        let reset = log.iter().position(|c| c == "systemctl reset-failed app");
        let reload_or_restart = log
            .iter()
            .position(|c| c == "systemctl reload-or-restart app");
        assert!(
            reload_or_restart.is_some(),
            "a latched unit needs the forcing verb, log was {log:?}"
        );
        assert!(
            reset.is_some() && reset < reload_or_restart,
            "reset-failed must precede the reload-or-restart, log was {log:?}"
        );
        assert!(
            !log.iter()
                .any(|c| c == "systemctl try-reload-or-restart app"),
            "try-reload-or-restart would silently no-op on a latched unit, log was {log:?}"
        );
        assert!(
            !log.iter().any(|c| c == "systemctl daemon-reload"),
            "the notify path still never reloads the definitions, log was {log:?}"
        );
    }

    #[test]
    fn systemd_notify_leaves_a_merely_inactive_unit_to_the_try_verb() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, false));

        rec.try_reload_or_restart("app").unwrap();

        assert!(!runner_of(&rec).is_active("app"));
        let log = runner_of(&rec).log();
        assert!(
            !log.iter().any(|c| c.starts_with("systemctl reset-failed")),
            "no reset for a unit that never failed, log was {log:?}"
        );
        assert!(
            !log.iter().any(|c| c == "systemctl reload-or-restart app"),
            "an inactive unit's activation stays the systemdService glyph's call, log was {log:?}"
        );
        assert!(
            log.iter()
                .any(|c| c == "systemctl try-reload-or-restart app"),
            "expected the try- verb, log was {log:?}"
        );
    }

    fn runner_of<R: CommandRunner>(rec: &HostReconciler<R>) -> &R {
        &rec.runner
    }

    fn converge(rec: &HostReconciler<FakeCommandRunner>, unit: &str) -> EnactResult<bool> {
        let mut sink = |_lvl: EventLevel, _line: &str| {};
        rec.converge_service(unit, &mut sink)
    }

    #[test]
    fn converge_is_probe_only_for_a_running_unit() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, true));

        assert!(!converge(&rec, "app").unwrap());

        assert_eq!(
            runner_of(&rec).log(),
            vec!["systemctl is-enabled app", "systemctl is-active app"]
        );
    }

    #[test]
    fn converge_clears_a_latched_failure_first() {
        let rec = HostReconciler::with_runner(
            FakeCommandRunner::with_service("app", true, false).latched_failed("app"),
        );

        assert!(converge(&rec, "app").unwrap());

        let log = runner_of(&rec).log();
        let reset = log.iter().position(|c| c == "systemctl reset-failed app");
        let enable = log.iter().position(|c| c == "systemctl enable --now app");
        assert!(
            reset.is_some() && reset < enable,
            "reset-failed must precede enable --now, log was {log:?}"
        );
    }

    #[test]
    fn file_isometry_when_absent_deletes_on_reverse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.conf");
        let path = path.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = file_glyph(path, "desired\n", 0o644);
        let cid = glyph_content_id(&glyph);

        assert!(!Path::new(path).exists());
        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert_eq!(fs::read_to_string(path).unwrap(), "desired\n");

        rec.reverse(&outcome).unwrap();
        assert!(!Path::new(path).exists());
    }

    #[test]
    fn file_isometry_when_present_restores_prior_bytes_and_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.conf");
        let path = path.to_str().unwrap();
        fs::write(path, "original\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = file_glyph(path, "desired\n", 0o644);
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert_eq!(fs::read_to_string(path).unwrap(), "desired\n");
        assert_eq!(mode_of(path), 0o644);

        rec.reverse(&outcome).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "original\n");
        assert_eq!(mode_of(path), 0o600);
    }

    #[test]
    fn file_reapply_same_contents_and_mode_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.conf");
        let path = path.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = file_glyph(path, "desired\n", 0o644);
        let cid = glyph_content_id(&glyph);

        assert!(rec.apply(&glyph, cid).unwrap().changed);
        assert!(!rec.apply(&glyph, cid).unwrap().changed);
    }

    fn mode_of(path: &str) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn gid_of(path: &str) -> u32 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().gid()
    }

    fn supplementary_gid_other_than_primary() -> Option<Gid> {
        let primary = nix::unistd::getegid();
        nix::unistd::getgroups()
            .ok()?
            .into_iter()
            .find(|gid| *gid != primary)
    }

    #[test]
    fn unset_owner_and_group_take_the_existing_ids() {
        let existing = (Uid::from_raw(7), Gid::from_raw(9));
        let (uid, gid) = unset_ownership_axes_from(existing, &perms(0o644));
        assert_eq!((uid, gid), (Some(Uid::from_raw(7)), Some(Gid::from_raw(9))));
    }

    #[test]
    fn a_declared_owner_or_group_is_left_to_apply_perms() {
        let existing = (Uid::from_raw(7), Gid::from_raw(9));
        let owned = Perms {
            mode: 0o644,
            owner: Some("root".into()),
            group: None,
        };
        let grouped = Perms {
            mode: 0o644,
            owner: None,
            group: Some("root".into()),
        };
        assert_eq!(
            unset_ownership_axes_from(existing, &owned),
            (None, Some(Gid::from_raw(9)))
        );
        assert_eq!(
            unset_ownership_axes_from(existing, &grouped),
            (Some(Uid::from_raw(7)), None)
        );
    }

    #[test]
    fn an_id_with_no_name_resolves_by_its_number() {
        assert_eq!(resolve_uid("4000000001").unwrap(), Some(4_000_000_001));
        assert_eq!(resolve_gid("4000000002").unwrap(), Some(4_000_000_002));
        assert_eq!(resolve_gid("no-such-group-here").unwrap(), None);
    }

    #[test]
    fn an_id_with_no_name_is_labelled_by_its_number() {
        assert_eq!(owner_label(4_000_000_001), "4000000001");
        assert_eq!(group_label(4_000_000_002), "4000000002");
    }

    #[test]
    fn a_restore_by_numeric_group_puts_the_exact_group_back() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("numeric.conf");
        fs::write(&target, "applied").unwrap();
        let path = target.to_str().unwrap();
        let own_gid = nix::unistd::getegid().as_raw();
        let prior = Perms {
            mode: 0o640,
            owner: None,
            group: Some(own_gid.to_string()),
        };

        restore_file(path, "old", &prior).unwrap();

        assert_eq!(fs::read_to_string(path).unwrap(), "old");
        assert_eq!(gid_of(path), own_gid);
    }

    fn environment_allows_mode(mode: u16) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let probe = dir.path().join("probe");
        fs::write(&probe, "").unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(mode as u32)).is_ok()
            && mode_of(probe.to_str().unwrap()) == mode as u32
    }

    #[test]
    fn a_rewrite_keeps_setuid_and_setgid_bits() {
        for mode in [0o4755u16, 0o2755] {
            if !environment_allows_mode(mode) {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("special");
            fs::write(&target, "old").unwrap();
            let path = target.to_str().unwrap();
            let rec = HostReconciler::with_runner(FakeCommandRunner::new());
            let glyph = file_glyph(path, "new", mode);
            let cid = glyph_content_id(&glyph);

            rec.apply(&glyph, cid).unwrap();

            assert_eq!(fs::read_to_string(path).unwrap(), "new");
            assert_eq!(mode_of(path), mode as u32);
        }
    }

    #[test]
    fn a_rewrite_with_no_owner_keeps_the_existing_owner_and_group() {
        let Some(other) = supplementary_gid_other_than_primary() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("kept.conf");
        fs::write(&target, "old").unwrap();
        chown(&target, None, Some(other)).unwrap();
        let path = target.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = file_glyph(path, "new", 0o644);
        let cid = glyph_content_id(&glyph);

        rec.apply(&glyph, cid).unwrap();

        assert_eq!(fs::read_to_string(path).unwrap(), "new");
        assert_eq!(gid_of(path), other.as_raw());
    }

    #[test]
    fn a_rewrite_inverse_restores_the_prior_owner() {
        let Some(other) = supplementary_gid_other_than_primary() else {
            return;
        };
        let primary = nix::unistd::getegid();
        let Some(primary_name) = Group::from_gid(primary).ok().flatten().map(|g| g.name) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("restored.conf");
        fs::write(&target, "old").unwrap();
        chown(&target, None, Some(other)).unwrap();
        let path = target.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = Glyph::Filesystem {
            path: path.into(),
            entry: Entry::File {
                contents: "new".into(),
                perms: Perms {
                    mode: 0o644,
                    owner: None,
                    group: Some(primary_name),
                },
            },
        };
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert_eq!(gid_of(path), primary.as_raw());
        rec.reverse(&outcome).unwrap();

        assert_eq!(fs::read_to_string(path).unwrap(), "old");
        assert_eq!(gid_of(path), other.as_raw());
    }

    #[test]
    fn a_missing_parent_takes_the_owner_of_its_nearest_existing_ancestor() {
        let Some(other) = supplementary_gid_other_than_primary() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        chown(dir.path(), None, Some(other)).unwrap();
        let target = dir.path().join("a/b");
        let path = target.to_str().unwrap();

        let created = create_missing_components(path).unwrap();

        assert_eq!(created.len(), 2);
        assert_eq!(gid_of(path), other.as_raw());
        assert_eq!(
            gid_of(dir.path().join("a").to_str().unwrap()),
            other.as_raw()
        );
    }

    #[test]
    fn line_isometry_when_absent_removes_on_reverse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        let path = path.to_str().unwrap();
        fs::write(path, "127.0.0.1 localhost\n").unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = line_glyph(path, "10.0.0.1 app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "127.0.0.1 localhost\n10.0.0.1 app\n"
        );

        rec.reverse(&outcome).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "127.0.0.1 localhost\n");
    }

    #[test]
    fn line_isometry_when_present_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        let path = path.to_str().unwrap();
        fs::write(path, "127.0.0.1 localhost\n10.0.0.1 app\n").unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = line_glyph(path, "10.0.0.1 app");
        let cid = glyph_content_id(&glyph);

        let before = fs::read_to_string(path).unwrap();
        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.inverse, Inverse::Nothing);

        rec.reverse(&outcome).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), before);
    }

    #[test]
    fn line_isometry_on_missing_file_creates_then_removes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/hosts");
        let path = path.to_str().unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = line_glyph(path, "10.0.0.1 app");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert_eq!(fs::read_to_string(path).unwrap(), "10.0.0.1 app\n");

        rec.reverse(&outcome).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "");
    }

    #[test]
    fn line_reverse_only_removes_the_line_golem_added() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        let path = path.to_str().unwrap();
        fs::write(path, "dup\ndup\n").unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = line_glyph(path, "dup");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(!outcome.changed);
        rec.reverse(&outcome).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "dup\ndup\n");
    }

    #[test]
    fn directory_isometry_when_absent_removes_only_created_components_on_reverse() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("srv");
        fs::create_dir(&base).unwrap();
        let target = base.join("registry/data");
        let path = target.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = directory_glyph(path, 0o755);
        let cid = glyph_content_id(&glyph);

        assert!(!target.exists());
        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert!(target.is_dir());
        assert_eq!(mode_of(path), 0o755);

        rec.reverse(&outcome).unwrap();
        assert!(!target.exists());
        assert!(!base.join("registry").exists());
        assert!(base.exists());
    }

    #[test]
    fn directory_reverse_stops_at_a_non_empty_component() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/c");
        let path = target.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = directory_glyph(path, 0o755);
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(target.is_dir());
        fs::write(dir.path().join("a/b/keeper"), "x").unwrap();

        rec.reverse(&outcome).unwrap();
        assert!(!target.exists());
        assert!(dir.path().join("a/b").is_dir());
        assert!(dir.path().join("a").is_dir());
    }

    #[test]
    fn directory_reapply_same_mode_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let path = path.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = directory_glyph(path, 0o755);
        let cid = glyph_content_id(&glyph);

        assert!(rec.apply(&glyph, cid).unwrap().changed);
        assert!(!rec.apply(&glyph, cid).unwrap().changed);
    }

    #[test]
    fn directory_that_pre_existed_restores_prior_mode_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("data");
        let path = target.to_str().unwrap();
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = directory_glyph(path, 0o755);
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert_eq!(mode_of(path), 0o755);

        rec.reverse(&outcome).unwrap();
        assert!(target.is_dir());
        assert_eq!(mode_of(path), 0o700);
    }

    #[test]
    fn directory_refuses_to_replace_a_pre_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("thing");
        let path = target.to_str().unwrap();
        fs::write(&target, "i am a file").unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = directory_glyph(path, 0o755);
        let cid = glyph_content_id(&glyph);

        match rec.apply(&glyph, cid) {
            Err(EnactError::Fatal(_)) => {}
            other => panic!("expected a Fatal refusal, got {other:?}"),
        }
        assert!(target.is_file());
    }

    #[test]
    fn symlink_isometry_when_absent_removes_on_reverse() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("enabled/site");
        let path = link.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = symlink_glyph(path, "/etc/available/site");
        let cid = glyph_content_id(&glyph);

        let outcome = rec.apply(&glyph, cid).unwrap();
        assert!(outcome.changed);
        assert_eq!(
            fs::read_link(path).unwrap(),
            Path::new("/etc/available/site")
        );

        rec.reverse(&outcome).unwrap();
        assert!(fs::symlink_metadata(path).is_err());
    }

    #[test]
    fn symlink_reapply_same_target_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("site");
        let path = link.to_str().unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = symlink_glyph(path, "/etc/available/site");
        let cid = glyph_content_id(&glyph);

        assert!(rec.apply(&glyph, cid).unwrap().changed);
        let second = rec.apply(&glyph, cid).unwrap();
        assert!(!second.changed);
        assert_eq!(second.inverse, Inverse::Nothing);
    }

    #[test]
    fn symlink_refuses_to_replace_a_pre_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("site");
        let path = target.to_str().unwrap();
        fs::write(&target, "real file").unwrap();

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let glyph = symlink_glyph(path, "/etc/available/site");
        let cid = glyph_content_id(&glyph);

        match rec.apply(&glyph, cid) {
            Err(EnactError::Fatal(_)) => {}
            other => panic!("expected a Fatal refusal, got {other:?}"),
        }
        assert!(target.is_file());
    }

    fn remove_op(glyph: &Glyph) -> GlyphOp {
        GlyphOp::Remove {
            cid: glyph_content_id(glyph),
            glyph: glyph.clone(),
        }
    }

    fn sealed_file_glyph(path: &str, mode: u16) -> Glyph {
        Glyph::Filesystem {
            path: path.into(),
            entry: Entry::File {
                contents: Text::composed(vec![scroll_format::Chunk::Hole(
                    scroll_format::Secret::Sealed {
                        key_id: "deadbeefdeadbeef".into(),
                        ciphertext: vec![0; 16],
                    },
                )]),
                perms: perms(mode),
            },
        }
    }

    fn sealed_line_glyph(path: &str) -> Glyph {
        Glyph::LineInFile {
            path: path.into(),
            line: Text::composed(vec![scroll_format::Chunk::Hole(
                scroll_format::Secret::Sealed {
                    key_id: "deadbeefdeadbeef".into(),
                    ciphertext: vec![0; 16],
                },
            )]),
        }
    }

    #[test]
    fn a_file_the_host_already_holds_byte_for_byte_observes_as_realized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        fs::write(&path, "ansible wrote this\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = file_glyph(path, "ansible wrote this\n", 0o644);
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_file_with_different_contents_observes_as_divergent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        fs::write(&path, "totally different!!\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = file_glyph(path, "ansible wrote this\n", 0o644);
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Divergent);
    }

    #[test]
    fn a_file_of_a_different_length_observes_as_divergent_without_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        fs::write(&path, "short\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = file_glyph(path, "a much longer desired body\n", 0o644);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Divergent);
    }

    #[test]
    fn a_file_with_matching_contents_and_a_different_mode_observes_as_divergent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        fs::write(&path, "ansible wrote this\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let path = path.to_str().unwrap();
        let glyph = file_glyph(path, "ansible wrote this\n", 0o644);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Divergent);
    }

    #[test]
    fn a_file_that_is_not_there_observes_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        let path = path.to_str().unwrap();
        let glyph = file_glyph(path, "ansible wrote this\n", 0o644);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    #[test]
    fn a_directory_that_exists_with_the_asked_mode_observes_as_realized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/app");
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
        let path = path.to_str().unwrap();
        let glyph = directory_glyph(path, 0o750);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_directory_path_holding_a_plain_file_observes_as_divergent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app");
        fs::write(&path, "not a directory").unwrap();
        let path = path.to_str().unwrap();
        let glyph = directory_glyph(path, 0o750);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Divergent);
    }

    #[test]
    fn a_symlink_pointing_where_asked_observes_as_realized() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("site");
        std::os::unix::fs::symlink("/etc/available/site", &link).unwrap();
        let path = link.to_str().unwrap();
        let glyph = symlink_glyph(path, "/etc/available/site");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_symlink_pointing_elsewhere_observes_as_divergent() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("site");
        std::os::unix::fs::symlink("/etc/other/site", &link).unwrap();
        let path = link.to_str().unwrap();
        let glyph = symlink_glyph(path, "/etc/available/site");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Divergent);
    }

    #[test]
    fn a_line_already_in_the_file_observes_as_realized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, "127.0.0.1 localhost\n10.0.0.1 app\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_line_missing_from_the_file_observes_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, "127.0.0.1 localhost\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    #[test]
    fn many_line_glyphs_on_one_path_read_that_path_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, "127.0.0.1 localhost\n10.0.0.1 app\n").unwrap();
        let path = path.to_str().unwrap();
        let present = line_glyph(path, "10.0.0.1 app");
        let also_present = line_glyph(path, "127.0.0.1 localhost");
        let missing = line_glyph(path, "10.0.0.2 other");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![
            install_op(&present),
            install_op(&also_present),
            install_op(&missing),
        ];

        let observed = rec.observe(&ops);
        assert_eq!(observed.get(&present.key()), Observation::Realized);
        assert_eq!(observed.get(&also_present.key()), Observation::Realized);
        assert_eq!(observed.get(&missing.key()), Observation::Absent);
    }

    #[test]
    fn observe_line_never_matches_a_line_that_merely_contains_the_target_as_a_substring() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, "10.0.0.1 app extra\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    #[test]
    fn observe_line_matches_regardless_of_the_files_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, "10.0.0.1 app").unwrap();
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_line_in_a_file_with_non_utf8_bytes_observes_as_unknown_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(
            rec.observe(&ops).get(&glyph.key()),
            Observation::Unknown(Unknowable::Unreadable)
        );
    }

    #[test]
    fn a_remove_of_a_line_still_in_the_file_observes_as_realized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, "127.0.0.1 localhost\n10.0.0.1 app\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_remove_of_a_line_already_deleted_from_an_existing_file_observes_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        fs::write(&path, "127.0.0.1 localhost\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    #[test]
    fn a_remove_of_a_line_whose_file_is_gone_observes_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        let path = path.to_str().unwrap();
        let glyph = line_glyph(path, "10.0.0.1 app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    #[test]
    fn a_remove_of_a_sealed_line_this_host_cannot_open_observes_as_unknown_sealed() {
        let glyph = sealed_line_glyph("/etc/hosts");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(
            rec.observe(&ops).get(&glyph.key()),
            Observation::Unknown(Unknowable::Sealed)
        );
    }

    #[test]
    fn a_remove_of_a_file_still_on_disk_observes_as_realized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        fs::write(&path, "leftover\n").unwrap();
        let path = path.to_str().unwrap();
        let glyph = file_glyph(path, "leftover\n", 0o644);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_remove_of_a_file_already_deleted_observes_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        let path = path.to_str().unwrap();
        let glyph = file_glyph(path, "leftover\n", 0o644);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    #[test]
    fn a_sealed_file_this_host_cannot_open_observes_as_unknown_sealed() {
        let glyph = sealed_file_glyph("/etc/app/creds.conf", 0o600);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(
            rec.observe(&ops).get(&glyph.key()),
            Observation::Unknown(Unknowable::Sealed)
        );
    }

    #[test]
    fn a_remove_of_a_sealed_file_still_observes_by_presence_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("creds.conf");
        fs::write(&path, "still here").unwrap();
        let path = path.to_str().unwrap();
        let glyph = sealed_file_glyph(path, 0o600);
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn dpkg_status_is_installed_rejects_a_pending_removal_despite_the_shared_substring() {
        assert!(dpkg_status_is_installed("install ok installed"));
        assert!(!dpkg_status_is_installed("deinstall ok installed"));
        assert!(!dpkg_status_is_installed("deinstall ok config-files"));
        assert!(!dpkg_status_is_installed("install ok half-configured"));
    }

    #[test]
    fn dpkg_batch_output_yields_only_the_fully_installed_names() {
        let names = dpkg_installed_names("nginx install ok installed\ncurl install ok installed\n");
        assert!(names.contains("nginx"));
        assert!(names.contains("curl"));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn a_removed_but_configured_package_is_not_counted_as_installed() {
        let names = dpkg_installed_names("jq deinstall ok config-files\n");
        assert!(!names.contains("jq"));
        assert!(names.is_empty());
    }

    #[test]
    fn a_half_configured_package_is_not_counted_as_installed() {
        let names = dpkg_installed_names("jq install ok half-configured\n");
        assert!(!names.contains("jq"));
        assert!(names.is_empty());
    }

    #[test]
    fn a_package_marked_for_removal_is_not_counted_as_installed() {
        // "deinstall ok installed" is a genuine dpkg state — marked for removal
        // via `apt-mark`/`dpkg --set-selections`, not yet actually removed — and
        // it must not satisfy a *substring* match on "install ok installed"
        // (which it does, starting at index 2). This is the state that forked
        // `apt_installed` and `dpkg_installed_names` apart; see
        // `both_apt_predicates_agree_on_a_pending_removal` below.
        let names = dpkg_installed_names("jq deinstall ok installed\n");
        assert!(!names.contains("jq"));
        assert!(names.is_empty());
    }

    /// The nonzero-exit robustness [`Self::observe_apt_batch`] promises: real
    /// `dpkg-query` exits 1 the moment any requested name is unknown, while
    /// still printing every name it does know on stdout. Exercised through
    /// `observe`, not the pure parser, so this test can only pass if the whole
    /// path — status 1, non-empty stdout — stays parseable rather than
    /// collapsing to `Unknown(Unreadable)` (that collapse belongs to status
    /// >= 2 only, see `a_fatal_dpkg_exit_marks_every_apt_glyph_unreadable`).
    #[test]
    fn a_nonzero_dpkg_exit_still_yields_the_names_that_were_found() {
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_installed(&["nginx"]));
        let ops = vec![install_op(&apt("nginx")), install_op(&apt("jq"))];

        let observed = rec.observe(&ops);

        assert_eq!(observed.get(&apt("nginx").key()), Observation::Realized);
        assert_eq!(observed.get(&apt("jq").key()), Observation::Absent);
    }

    /// A single-name `dpkg-query -W -f=${Status}` that always answers
    /// `deinstall ok installed` — the real dpkg state ([`FakeCommandRunner`]
    /// does not model it) that used to fork `apt_installed` from
    /// `dpkg_installed_names`: `.contains("install ok installed")` matches it
    /// starting at index 2.
    struct DeinstallOnlyDpkgQuery;

    impl CommandRunner for DeinstallOnlyDpkgQuery {
        fn run(&self, program: &str, _args: &[&str]) -> EnactResult<crate::host::CommandOutput> {
            assert_eq!(program, "dpkg-query");
            Ok(crate::host::CommandOutput {
                status: 0,
                stdout: "deinstall ok installed".to_string(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn both_apt_predicates_agree_on_a_pending_removal() {
        // The second fork of a shared predicate on this branch — `contains_line`
        // was extracted to kill the first one (apply vs. observe on
        // `lineInFile`); this pins `apt_installed` (apply) and
        // `dpkg_installed_names` (observe) to the same answer for the dpkg
        // state that used to split them.
        let rec = HostReconciler::with_runner(DeinstallOnlyDpkgQuery);

        assert!(!rec.apt_installed("jq").unwrap());
        assert!(!dpkg_installed_names("jq deinstall ok installed\n").contains("jq"));
    }

    #[test]
    fn every_apt_glyph_in_a_scroll_is_probed_in_one_dpkg_query() {
        let runner = FakeCommandRunner::with_installed(&["nginx", "curl"]);
        let rec = HostReconciler::with_runner(runner);
        let ops = vec![
            install_op(&apt("nginx")),
            install_op(&apt("curl")),
            install_op(&apt("jq")),
        ];

        let observed = rec.observe(&ops);

        assert_eq!(observed.get(&apt("nginx").key()), Observation::Realized);
        assert_eq!(observed.get(&apt("curl").key()), Observation::Realized);
        assert_eq!(observed.get(&apt("jq").key()), Observation::Absent);
        let log = runner_of(&rec).log();
        assert_eq!(
            log.iter().filter(|l| l.contains("dpkg-query")).count(),
            1,
            "expected exactly one dpkg-query invocation, log was {log:?}"
        );
    }

    #[test]
    fn an_installed_package_observes_as_realized() {
        let glyph = apt("nginx");
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_installed(&["nginx"]));
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_missing_package_observes_as_absent() {
        let glyph = apt("jq");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    #[test]
    fn an_apt_glyph_never_observes_as_divergent() {
        let installed = apt("nginx");
        let absent = apt("jq");
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_installed(&["nginx"]));
        let ops = vec![install_op(&installed), install_op(&absent)];

        let observed = rec.observe(&ops);

        assert_ne!(observed.get(&installed.key()), Observation::Divergent);
        assert_ne!(observed.get(&absent.key()), Observation::Divergent);
    }

    #[test]
    fn a_unit_that_is_enabled_and_active_observes_as_realized() {
        let glyph = systemd("app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, true));
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_unit_that_is_enabled_but_inactive_observes_as_divergent() {
        let glyph = systemd("app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", true, false));
        let ops = vec![install_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Divergent);
    }

    #[test]
    fn a_unit_systemd_does_not_know_observes_as_absent() {
        let glyph = systemd("app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![install_op(&glyph)];

        let observed = rec.observe(&ops).get(&glyph.key());
        assert_eq!(observed, Observation::Absent);
        assert_ne!(observed, Observation::Divergent);
    }

    #[test]
    fn a_remove_of_a_unit_still_installed_observes_as_realized() {
        let glyph = systemd("app");
        let rec = HostReconciler::with_runner(FakeCommandRunner::with_service("app", false, false));
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Realized);
    }

    #[test]
    fn a_remove_of_a_unit_systemd_does_not_know_observes_as_absent() {
        let glyph = systemd("ghost");
        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![remove_op(&glyph)];

        assert_eq!(rec.observe(&ops).get(&glyph.key()), Observation::Absent);
    }

    struct SpawnFailingDpkgQuery {
        inner: FakeCommandRunner,
    }

    impl CommandRunner for SpawnFailingDpkgQuery {
        fn run(&self, program: &str, args: &[&str]) -> EnactResult<crate::host::CommandOutput> {
            if program == "dpkg-query" {
                return Err(EnactError::Retryable("dpkg-query: spawn failed".into()));
            }
            self.inner.run(program, args)
        }
    }

    #[test]
    fn a_dpkg_query_spawn_failure_takes_out_every_apt_glyph_but_leaves_the_rest_of_the_scroll_alone(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("present");
        fs::write(&path, "old\n").unwrap();
        let path = path.to_str().unwrap();
        let file = file_glyph(path, "old\n", 0o644);
        let unit = systemd("app");

        let runner = SpawnFailingDpkgQuery {
            inner: FakeCommandRunner::with_service("app", true, true),
        };
        let rec = HostReconciler::with_runner(runner);
        let ops = vec![
            install_op(&apt("nginx")),
            install_op(&apt("curl")),
            install_op(&file),
            install_op(&unit),
        ];

        let observed = rec.observe(&ops);

        assert_eq!(
            observed.get(&apt("nginx").key()),
            Observation::Unknown(Unknowable::Unreadable)
        );
        assert_eq!(
            observed.get(&apt("curl").key()),
            Observation::Unknown(Unknowable::Unreadable)
        );
        assert_eq!(observed.get(&file.key()), Observation::Realized);
        assert_eq!(observed.get(&unit.key()), Observation::Realized);
    }

    /// A `dpkg-query` that *runs* (unlike [`SpawnFailingDpkgQuery`]) but exits
    /// 2 — `dpkg-query(1)`'s documented fatal/unrecoverable status, e.g. a
    /// locked or corrupt dpkg database — with empty stdout, the real shape of
    /// that failure.
    struct FatalDpkgQuery {
        inner: FakeCommandRunner,
    }

    impl CommandRunner for FatalDpkgQuery {
        fn run(&self, program: &str, args: &[&str]) -> EnactResult<crate::host::CommandOutput> {
            if program == "dpkg-query" {
                return Ok(crate::host::CommandOutput {
                    status: 2,
                    stdout: String::new(),
                    stderr: "dpkg-query: error: dpkg status database is locked".into(),
                });
            }
            self.inner.run(program, args)
        }
    }

    #[test]
    fn a_fatal_dpkg_exit_marks_every_apt_glyph_unreadable_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("present");
        fs::write(&path, "old\n").unwrap();
        let path = path.to_str().unwrap();
        let file = file_glyph(path, "old\n", 0o644);
        let unit = systemd("app");

        let runner = FatalDpkgQuery {
            inner: FakeCommandRunner::with_service("app", true, true),
        };
        let rec = HostReconciler::with_runner(runner);
        let ops = vec![
            install_op(&apt("nginx")),
            install_op(&apt("curl")),
            install_op(&file),
            install_op(&unit),
        ];

        let observed = rec.observe(&ops);

        assert_eq!(
            observed.get(&apt("nginx").key()),
            Observation::Unknown(Unknowable::Unreadable)
        );
        assert_eq!(
            observed.get(&apt("curl").key()),
            Observation::Unknown(Unknowable::Unreadable)
        );
        assert_ne!(
            observed.get(&apt("nginx").key()),
            Observation::Absent,
            "a fatal dpkg-query is 'could not look', never a confident 'not installed'"
        );
        assert_eq!(
            observed.get(&file.key()),
            Observation::Realized,
            "the fatal apt exit must not take out unrelated glyphs in the same scroll"
        );
        assert_eq!(observed.get(&unit.key()), Observation::Realized);
    }

    #[test]
    fn observe_never_writes_anything_to_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let present = dir.path().join("present");
        fs::write(&present, "old\n").unwrap();
        let absent = dir.path().join("absent");

        let rec = HostReconciler::with_runner(FakeCommandRunner::new());
        let ops = vec![
            install_op(&file_glyph(present.to_str().unwrap(), "new\n", 0o644)),
            install_op(&file_glyph(absent.to_str().unwrap(), "new\n", 0o644)),
            install_op(&directory_glyph(
                dir.path().join("nested").to_str().unwrap(),
                0o755,
            )),
            install_op(&symlink_glyph(
                dir.path().join("link").to_str().unwrap(),
                "/tmp",
            )),
            install_op(&line_glyph(absent.to_str().unwrap(), "a line")),
        ];

        rec.observe(&ops);

        assert_eq!(fs::read_to_string(&present).unwrap(), "old\n");
        assert!(!absent.exists());
        assert!(!dir.path().join("nested").exists());
        assert!(!dir.path().join("link").exists());
    }
}
