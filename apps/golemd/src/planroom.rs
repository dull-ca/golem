//! golemd's local durable store, behind the [`PlanRoom`] port (ADR 0014 §4, ADR
//! 0020). Three tables:
//!
//! - `reconcile_attempt` and `wal_step` are the **write-ahead log** (ADR 0020).
//!   Both are append-only: one `reconcile_attempt` row per reconcile, opened
//!   before planning and phase-advanced as it runs; one `wal_step` row per state
//!   transition of a glyph op, never updated in place. This log is the
//!   authoritative record of what golem applied and how to reverse it.
//! - `applied_state` is a rebuildable **cache**, not the source of truth. The
//!   applied set is derived by folding `wal_step` (`wal::applied_outcomes`); this
//!   single row only exists to hold the scroll and its content id, which the WAL
//!   does not carry, and is rewritten from the fold.
//!
//! There is no `revisions` table. Revision history — the `GET /revisions` surface
//! (ADR 0014 §5) — is a **read-time projection** of the settled attempts (§6): an
//! `Init` for the opening, one `Reconcile` per `Committed` attempt, each
//! revision's outcomes folded from the WAL (`wal::projected_revisions`). Nothing
//! is appended; deriving history from the same log that records the side effects
//! closes the crash window where a settled attempt could exist without its
//! revision row.
//!
//! The port's WAL surface — `open_attempt`/`set_attempt_phase`/`latest_attempt`/
//! `attempts` over attempts, `append_wal_step`/`wal_steps`/`wal_steps_for` over
//! steps — is what the foreman drives to bracket each side effect and what
//! recovery reads to fold and resume. `SqlitePlanRoom` is production;
//! `MemoryPlanRoom` gives tests the same semantics with no file (a shared
//! roundtrip test pins the two to identical behaviour). Both project an `Init`
//! revision before any attempt commits. Bodies are JSON for a legible log even
//! though the wire format is binary — the local store format is golemd's private
//! choice (ADR 0014 §4).

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use scroll_format::ContentId;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use crate::journal::{
    AppliedState, AttemptPhase, GlyphOp, Inverse, ReconcileAttempt, Revision, StepFailure,
    WalAction, WalStep, WalStepState,
};

/// Append to the WAL, read it back, and hold the applied-state cache. Two
/// adapters implement it identically (a shared roundtrip test pins that); nothing
/// above this port knows whether the store is sqlite or memory. The methods split
/// by table: `applied_state`/`put_applied_state` for the cache row, `open_attempt`/
/// `set_attempt_phase`/`latest_attempt`/`attempts` for the attempt frames, and
/// `append_wal_step`/`wal_steps`/`wal_steps_for` for the per-op step log the
/// foreman brackets side effects with. Revisions are not stored: `revisions`/
/// `revision`/`latest_revision_id` derive history from the attempts and steps at
/// read time (`wal::projected_revisions`), so there is no `append_revision`.
pub trait PlanRoom: Send + Sync {
    fn applied_state(&self) -> Result<Option<AppliedState>>;
    fn put_applied_state(&self, state: &AppliedState) -> Result<()>;
    fn revisions(&self) -> Result<Vec<Revision>>;
    fn revision(&self, id: u64) -> Result<Option<Revision>>;
    fn latest_revision_id(&self) -> Result<Option<u64>>;

    fn open_attempt(&self, scroll_content_id: Option<ContentId>) -> Result<ReconcileAttempt>;
    fn set_attempt_phase(&self, reconcile_id: u64, phase: AttemptPhase) -> Result<()>;
    fn latest_attempt(&self) -> Result<Option<ReconcileAttempt>>;
    fn attempts(&self) -> Result<Vec<ReconcileAttempt>>;

    #[allow(clippy::too_many_arguments)]
    fn append_wal_step(
        &self,
        reconcile_id: u64,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        state: WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[String],
    ) -> Result<WalStep> {
        self.append_wal_step_with_failure(
            reconcile_id,
            step_ord,
            glyph_key,
            action,
            state,
            op,
            inverse,
            changed,
            unit_path,
            None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn append_wal_step_with_failure(
        &self,
        reconcile_id: u64,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        state: WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[String],
        failure: Option<&StepFailure>,
    ) -> Result<WalStep>;
    fn wal_steps(&self) -> Result<Vec<WalStep>>;
    fn wal_steps_for(&self, reconcile_id: u64) -> Result<Vec<WalStep>>;

    fn record_push(&self, hook: &str, version: &str, at: DateTime<Utc>) -> Result<()>;
    fn pushed_version(&self, hook: &str) -> Result<Option<String>>;
    fn recorded_push(&self, hook: &str) -> Result<Option<RecordedPush>>;
    fn mark_push_deployed(&self, hook: &str, image: &str, version: &str, tag: &str) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedPush {
    pub version: String,
    pub deployed_tags: BTreeMap<String, String>,
}

impl RecordedPush {
    pub fn deployed_tag(&self, image: &str) -> Option<&str> {
        self.deployed_tags.get(image).map(String::as_str)
    }
}

impl<P: PlanRoom + ?Sized> PlanRoom for std::sync::Arc<P> {
    fn applied_state(&self) -> Result<Option<AppliedState>> {
        (**self).applied_state()
    }
    fn put_applied_state(&self, state: &AppliedState) -> Result<()> {
        (**self).put_applied_state(state)
    }
    fn revisions(&self) -> Result<Vec<Revision>> {
        (**self).revisions()
    }
    fn revision(&self, id: u64) -> Result<Option<Revision>> {
        (**self).revision(id)
    }
    fn latest_revision_id(&self) -> Result<Option<u64>> {
        (**self).latest_revision_id()
    }
    fn open_attempt(&self, scroll_content_id: Option<ContentId>) -> Result<ReconcileAttempt> {
        (**self).open_attempt(scroll_content_id)
    }
    fn set_attempt_phase(&self, reconcile_id: u64, phase: AttemptPhase) -> Result<()> {
        (**self).set_attempt_phase(reconcile_id, phase)
    }
    fn latest_attempt(&self) -> Result<Option<ReconcileAttempt>> {
        (**self).latest_attempt()
    }
    fn attempts(&self) -> Result<Vec<ReconcileAttempt>> {
        (**self).attempts()
    }
    fn append_wal_step_with_failure(
        &self,
        reconcile_id: u64,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        state: WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[String],
        failure: Option<&StepFailure>,
    ) -> Result<WalStep> {
        (**self).append_wal_step_with_failure(
            reconcile_id,
            step_ord,
            glyph_key,
            action,
            state,
            op,
            inverse,
            changed,
            unit_path,
            failure,
        )
    }
    fn wal_steps(&self) -> Result<Vec<WalStep>> {
        (**self).wal_steps()
    }
    fn wal_steps_for(&self, reconcile_id: u64) -> Result<Vec<WalStep>> {
        (**self).wal_steps_for(reconcile_id)
    }
    fn record_push(&self, hook: &str, version: &str, at: DateTime<Utc>) -> Result<()> {
        (**self).record_push(hook, version, at)
    }
    fn pushed_version(&self, hook: &str) -> Result<Option<String>> {
        (**self).pushed_version(hook)
    }
    fn recorded_push(&self, hook: &str) -> Result<Option<RecordedPush>> {
        (**self).recorded_push(hook)
    }
    fn mark_push_deployed(&self, hook: &str, image: &str, version: &str, tag: &str) -> Result<()> {
        (**self).mark_push_deployed(hook, image, version, tag)
    }
}

/// The on-disk store: a WAL-mode sqlite file. `synchronous = FULL` fsyncs each
/// commit, which is what the intent-before/outcome-after bracketing relies on — a
/// step's `Intended` row is durable on disk before the reconciler runs (each
/// `append_wal_step` is its own committed transaction, never one transaction
/// spanning the attempt). FULL rather than NORMAL because the intended row must
/// survive power loss, not just a process crash: NORMAL leaves a window where the
/// commit is acknowledged but not yet on disk, which power loss would drop —
/// reopening exactly the "performed but unrecorded" gap the WAL exists to close
/// (ADR 0020 §2 addendum). The `applied_state` cache row plus the two ADR 0020
/// tables; `CREATE TABLE IF NOT EXISTS` makes reopening an older database a
/// no-op. No `revisions` table — history is projected from the attempts (§6).
pub struct SqlitePlanRoom {
    conn: Mutex<Connection>,
}

impl SqlitePlanRoom {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let mut conn = Connection::open(path).context("open sqlite")?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous  = FULL;
            CREATE TABLE IF NOT EXISTS applied_state (
                id   INTEGER PRIMARY KEY CHECK (id = 0),
                body TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS reconcile_attempt (
                reconcile_id      INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at        TEXT NOT NULL,
                scroll_content_id TEXT,
                phase             TEXT NOT NULL,
                settled_at        TEXT
            );
            CREATE TABLE IF NOT EXISTS wal_step (
                seq          INTEGER PRIMARY KEY AUTOINCREMENT,
                reconcile_id INTEGER NOT NULL REFERENCES reconcile_attempt(reconcile_id),
                step_ord     INTEGER NOT NULL,
                glyph_key    TEXT NOT NULL,
                action       TEXT NOT NULL,
                state        TEXT NOT NULL,
                op           TEXT NOT NULL,
                inverse      TEXT,
                changed      INTEGER,
                -- serde_json array, like `op`/`inverse` (ADR 0031 §6). DEFAULT
                -- '[]' lets a db written before this column read back without a
                -- panic; the read (`row_to_wal_step`) parses defensively for the
                -- same reason.
                unit_path    TEXT NOT NULL DEFAULT '[]',
                at           TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS wal_step_by_attempt
                ON wal_step(reconcile_id, step_ord, seq);
            CREATE TABLE IF NOT EXISTS pushed_versions (
                hook      TEXT PRIMARY KEY,
                version   TEXT NOT NULL,
                pushed_at TEXT NOT NULL
            );
            "#,
        )?;
        add_wal_step_failure_column(&mut conn)?;
        key_deployed_pushes_by_image(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

impl PlanRoom for SqlitePlanRoom {
    fn applied_state(&self) -> Result<Option<AppliedState>> {
        let conn = self.conn.lock().unwrap();
        let body: Option<String> = conn
            .query_row("SELECT body FROM applied_state WHERE id = 0", [], |r| {
                r.get(0)
            })
            .optional()?;
        match body {
            Some(body) => Ok(Some(
                serde_json::from_str(&body).context("decode applied state")?,
            )),
            None => Ok(None),
        }
    }

    fn put_applied_state(&self, state: &AppliedState) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO applied_state(id, body) VALUES(0, ?1)
             ON CONFLICT(id) DO UPDATE SET body = excluded.body",
            params![serde_json::to_string(state)?],
        )?;
        Ok(())
    }

    fn revisions(&self) -> Result<Vec<Revision>> {
        Ok(crate::wal::projected_revisions(
            &self.attempts()?,
            &self.wal_steps()?,
        ))
    }

    fn revision(&self, id: u64) -> Result<Option<Revision>> {
        Ok(crate::wal::projected_revision(
            &self.attempts()?,
            &self.wal_steps()?,
            id,
        ))
    }

    fn latest_revision_id(&self) -> Result<Option<u64>> {
        Ok(crate::wal::latest_revision_id(&self.attempts()?))
    }

    fn open_attempt(&self, scroll_content_id: Option<ContentId>) -> Result<ReconcileAttempt> {
        let now = Utc::now();
        let cid_token = scroll_content_id.map(|c| c.to_string());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO reconcile_attempt(started_at, scroll_content_id, phase, settled_at)
             VALUES(?1, ?2, ?3, NULL)",
            params![
                now.to_rfc3339(),
                cid_token,
                phase_token(AttemptPhase::Planning)
            ],
        )?;
        Ok(ReconcileAttempt {
            reconcile_id: conn.last_insert_rowid() as u64,
            started_at: now,
            scroll_content_id,
            phase: AttemptPhase::Planning,
            settled_at: None,
        })
    }

    fn set_attempt_phase(&self, reconcile_id: u64, phase: AttemptPhase) -> Result<()> {
        let settled_at = phase.is_settled().then(|| Utc::now().to_rfc3339());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE reconcile_attempt
             SET phase = ?1,
                 settled_at = COALESCE(?2, settled_at)
             WHERE reconcile_id = ?3",
            params![phase_token(phase), settled_at, reconcile_id as i64],
        )?;
        Ok(())
    }

    fn latest_attempt(&self) -> Result<Option<ReconcileAttempt>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT reconcile_id, started_at, scroll_content_id, phase, settled_at
             FROM reconcile_attempt ORDER BY reconcile_id DESC LIMIT 1",
            [],
            row_to_attempt,
        )
        .optional()
        .map_err(Into::into)
    }

    fn attempts(&self) -> Result<Vec<ReconcileAttempt>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT reconcile_id, started_at, scroll_content_id, phase, settled_at
             FROM reconcile_attempt ORDER BY reconcile_id ASC",
        )?;
        let rows = stmt.query_map([], row_to_attempt)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn append_wal_step_with_failure(
        &self,
        reconcile_id: u64,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        state: WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[String],
        failure: Option<&StepFailure>,
    ) -> Result<WalStep> {
        ensure_failure_matches_state(state, failure)?;
        let now = Utc::now();
        let failure_token = match failure {
            Some(f) => Some(serde_json::to_string(f)?),
            None => None,
        };
        let inverse_token = match inverse {
            Some(i) => Some(serde_json::to_string(i)?),
            None => None,
        };
        let unit_path_token = serde_json::to_string(unit_path)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO wal_step(reconcile_id, step_ord, glyph_key, action, state, op, inverse, changed, unit_path, failure, at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                reconcile_id as i64,
                step_ord as i64,
                glyph_key,
                action_token(action),
                step_state_token(state),
                serde_json::to_string(op)?,
                inverse_token,
                changed.map(|c| c as i64),
                unit_path_token,
                failure_token,
                now.to_rfc3339(),
            ],
        )?;
        Ok(WalStep {
            seq: conn.last_insert_rowid() as u64,
            reconcile_id,
            step_ord,
            glyph_key: glyph_key.to_string(),
            action,
            state,
            op: op.clone(),
            inverse: inverse.cloned(),
            changed,
            unit_path: unit_path.to_vec(),
            failure: failure.cloned(),
            at: now,
        })
    }

    fn wal_steps(&self) -> Result<Vec<WalStep>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT seq, reconcile_id, step_ord, glyph_key, action, state, op, inverse, changed, unit_path, failure, at
             FROM wal_step ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], row_to_wal_step)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn wal_steps_for(&self, reconcile_id: u64) -> Result<Vec<WalStep>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT seq, reconcile_id, step_ord, glyph_key, action, state, op, inverse, changed, unit_path, failure, at
             FROM wal_step WHERE reconcile_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![reconcile_id as i64], row_to_wal_step)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn record_push(&self, hook: &str, version: &str, at: DateTime<Utc>) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let recording = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        recording.execute(
            "INSERT INTO pushed_versions(hook, version, pushed_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(hook) DO UPDATE SET
                 version = excluded.version,
                 pushed_at = excluded.pushed_at",
            params![hook, version, at.to_rfc3339()],
        )?;
        recording.execute(
            "DELETE FROM deployed_pushes WHERE hook = ?1 AND version <> ?2",
            params![hook, version],
        )?;
        recording.commit()?;
        Ok(())
    }

    fn pushed_version(&self, hook: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT version FROM pushed_versions WHERE hook = ?1",
            params![hook],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    fn recorded_push(&self, hook: &str) -> Result<Option<RecordedPush>> {
        let conn = self.conn.lock().unwrap();
        let Some(version) = conn
            .query_row(
                "SELECT version FROM pushed_versions WHERE hook = ?1",
                params![hook],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut stmt = conn
            .prepare("SELECT image, tag FROM deployed_pushes WHERE hook = ?1 AND version = ?2")?;
        let deployed_tags = stmt
            .query_map(params![hook, version], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<String, String>>>()?;
        Ok(Some(RecordedPush {
            version,
            deployed_tags,
        }))
    }

    fn mark_push_deployed(&self, hook: &str, image: &str, version: &str, tag: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO deployed_pushes(hook, image, version, tag)
             SELECT hook, ?2, version, ?4 FROM pushed_versions WHERE hook = ?1 AND version = ?3
             ON CONFLICT(hook, image) DO UPDATE SET
                 version = excluded.version,
                 tag = excluded.tag",
            params![hook, image, version, tag],
        )?;
        Ok(())
    }
}

fn ensure_failure_matches_state(state: WalStepState, failure: Option<&StepFailure>) -> Result<()> {
    anyhow::ensure!(
        (state == WalStepState::Failed) == failure.is_some(),
        "a {state:?} WAL step must carry a failure exactly when it is Failed"
    );
    Ok(())
}

fn add_wal_step_failure_column(conn: &mut Connection) -> Result<()> {
    let migration = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_failure_column: bool = migration.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('wal_step') WHERE name = 'failure')",
        [],
        |r| r.get(0),
    )?;
    if !has_failure_column {
        migration.execute_batch("ALTER TABLE wal_step ADD COLUMN failure TEXT")?;
    }
    migration.commit()?;
    Ok(())
}

fn key_deployed_pushes_by_image(conn: &mut Connection) -> Result<()> {
    let migration = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_unkeyed_deployed_tag_column: bool = migration.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('pushed_versions') WHERE name = 'deployed_tag')",
        [],
        |r| r.get(0),
    )?;
    if has_unkeyed_deployed_tag_column {
        migration.execute_batch("ALTER TABLE pushed_versions DROP COLUMN deployed_tag")?;
    }
    migration.execute_batch(
        "CREATE TABLE IF NOT EXISTS deployed_pushes (
             hook    TEXT NOT NULL,
             image   TEXT NOT NULL,
             version TEXT NOT NULL,
             tag     TEXT NOT NULL,
             PRIMARY KEY (hook, image)
         )",
    )?;
    migration.commit()?;
    Ok(())
}

fn phase_token(phase: AttemptPhase) -> String {
    serde_json::to_value(phase)
        .expect("AttemptPhase serializes")
        .as_str()
        .expect("AttemptPhase serializes as a string")
        .to_string()
}

fn action_token(action: WalAction) -> String {
    serde_json::to_value(action)
        .expect("WalAction serializes")
        .as_str()
        .expect("WalAction serializes as a string")
        .to_string()
}

fn step_state_token(state: WalStepState) -> String {
    serde_json::to_value(state)
        .expect("WalStepState serializes")
        .as_str()
        .expect("WalStepState serializes as a string")
        .to_string()
}

fn row_to_attempt(r: &rusqlite::Row) -> rusqlite::Result<ReconcileAttempt> {
    let conv = |col, e: Box<dyn std::error::Error + Send + Sync>| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, e)
    };
    let started_at: String = r.get(1)?;
    let started_at = chrono::DateTime::parse_from_rfc3339(&started_at)
        .map_err(|e| conv(1, Box::new(e)))?
        .with_timezone(&Utc);
    let cid: Option<String> = r.get(2)?;
    let scroll_content_id = match cid {
        Some(s) => Some(s.parse::<ContentId>().map_err(|e| conv(2, Box::new(e)))?),
        None => None,
    };
    let phase: AttemptPhase = serde_json::from_value(serde_json::Value::String(r.get(3)?))
        .map_err(|e| conv(3, Box::new(e)))?;
    let settled: Option<String> = r.get(4)?;
    let settled_at = match settled {
        Some(s) => Some(
            chrono::DateTime::parse_from_rfc3339(&s)
                .map_err(|e| conv(4, Box::new(e)))?
                .with_timezone(&Utc),
        ),
        None => None,
    };
    Ok(ReconcileAttempt {
        reconcile_id: r.get::<_, i64>(0)? as u64,
        started_at,
        scroll_content_id,
        phase,
        settled_at,
    })
}

fn row_to_wal_step(r: &rusqlite::Row) -> rusqlite::Result<WalStep> {
    let conv = |col, e: Box<dyn std::error::Error + Send + Sync>| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, e)
    };
    let action: WalAction = serde_json::from_value(serde_json::Value::String(r.get(4)?))
        .map_err(|e| conv(4, Box::new(e)))?;
    let state: WalStepState = serde_json::from_value(serde_json::Value::String(r.get(5)?))
        .map_err(|e| conv(5, Box::new(e)))?;
    let op: GlyphOp =
        serde_json::from_str(&r.get::<_, String>(6)?).map_err(|e| conv(6, Box::new(e)))?;
    let inverse: Option<String> = r.get(7)?;
    let inverse = match inverse {
        Some(s) => Some(serde_json::from_str(&s).map_err(|e| conv(7, Box::new(e)))?),
        None => None,
    };
    let changed: Option<i64> = r.get(8)?;
    let unit_path: String = r.get(9)?;
    // A stale or unparseable value reads back as the empty path rather than
    // failing the whole row — `unit_path` is a reporting label, not recovery
    // state (ADR 0031 §6), so it must never make a WAL step unrecoverable.
    let unit_path: Vec<String> = serde_json::from_str(&unit_path).unwrap_or_default();
    let failure: Option<String> = r.get(10)?;
    let failure = failure.and_then(|s| serde_json::from_str(&s).ok());
    let at: String = r.get(11)?;
    let at = chrono::DateTime::parse_from_rfc3339(&at)
        .map_err(|e| conv(11, Box::new(e)))?
        .with_timezone(&Utc);
    Ok(WalStep {
        seq: r.get::<_, i64>(0)? as u64,
        reconcile_id: r.get::<_, i64>(1)? as u64,
        step_ord: r.get::<_, i64>(2)? as u64,
        glyph_key: r.get(3)?,
        action,
        state,
        op,
        inverse,
        changed: changed.map(|c| c != 0),
        unit_path,
        failure,
        at,
    })
}

#[derive(Default)]
struct Inner {
    applied: Option<AppliedState>,
    attempts: Vec<ReconcileAttempt>,
    wal: Vec<WalStep>,
    pushes: BTreeMap<String, RecordedPush>,
}

/// The in-memory plan room used by tests: the same behaviour as
/// [`SqlitePlanRoom`] with no file.
pub struct MemoryPlanRoom {
    inner: Mutex<Inner>,
}

impl MemoryPlanRoom {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }
}

impl Default for MemoryPlanRoom {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanRoom for MemoryPlanRoom {
    fn applied_state(&self) -> Result<Option<AppliedState>> {
        Ok(self.inner.lock().unwrap().applied.clone())
    }

    fn put_applied_state(&self, state: &AppliedState) -> Result<()> {
        self.inner.lock().unwrap().applied = Some(state.clone());
        Ok(())
    }

    fn revisions(&self) -> Result<Vec<Revision>> {
        let inner = self.inner.lock().unwrap();
        Ok(crate::wal::projected_revisions(&inner.attempts, &inner.wal))
    }

    fn revision(&self, id: u64) -> Result<Option<Revision>> {
        let inner = self.inner.lock().unwrap();
        Ok(crate::wal::projected_revision(
            &inner.attempts,
            &inner.wal,
            id,
        ))
    }

    fn latest_revision_id(&self) -> Result<Option<u64>> {
        let inner = self.inner.lock().unwrap();
        Ok(crate::wal::latest_revision_id(&inner.attempts))
    }

    fn open_attempt(&self, scroll_content_id: Option<ContentId>) -> Result<ReconcileAttempt> {
        let mut inner = self.inner.lock().unwrap();
        let attempt = ReconcileAttempt {
            reconcile_id: inner.attempts.len() as u64 + 1,
            started_at: Utc::now(),
            scroll_content_id,
            phase: AttemptPhase::Planning,
            settled_at: None,
        };
        inner.attempts.push(attempt.clone());
        Ok(attempt)
    }

    fn set_attempt_phase(&self, reconcile_id: u64, phase: AttemptPhase) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(a) = inner
            .attempts
            .iter_mut()
            .find(|a| a.reconcile_id == reconcile_id)
        {
            a.phase = phase;
            if phase.is_settled() && a.settled_at.is_none() {
                a.settled_at = Some(Utc::now());
            }
        }
        Ok(())
    }

    fn latest_attempt(&self) -> Result<Option<ReconcileAttempt>> {
        Ok(self.inner.lock().unwrap().attempts.last().cloned())
    }

    fn attempts(&self) -> Result<Vec<ReconcileAttempt>> {
        Ok(self.inner.lock().unwrap().attempts.clone())
    }

    fn append_wal_step_with_failure(
        &self,
        reconcile_id: u64,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        state: WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[String],
        failure: Option<&StepFailure>,
    ) -> Result<WalStep> {
        ensure_failure_matches_state(state, failure)?;
        let mut inner = self.inner.lock().unwrap();
        let step = WalStep {
            seq: inner.wal.len() as u64 + 1,
            reconcile_id,
            step_ord,
            glyph_key: glyph_key.to_string(),
            action,
            state,
            op: op.clone(),
            inverse: inverse.cloned(),
            changed,
            unit_path: unit_path.to_vec(),
            failure: failure.cloned(),
            at: Utc::now(),
        };
        inner.wal.push(step.clone());
        Ok(step)
    }

    fn wal_steps(&self) -> Result<Vec<WalStep>> {
        Ok(self.inner.lock().unwrap().wal.clone())
    }

    fn wal_steps_for(&self, reconcile_id: u64) -> Result<Vec<WalStep>> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .wal
            .iter()
            .filter(|s| s.reconcile_id == reconcile_id)
            .cloned()
            .collect())
    }

    fn record_push(&self, hook: &str, version: &str, _at: DateTime<Utc>) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let deployed_tags = inner
            .pushes
            .remove(hook)
            .filter(|recorded| recorded.version == version)
            .map(|recorded| recorded.deployed_tags)
            .unwrap_or_default();
        inner.pushes.insert(
            hook.to_string(),
            RecordedPush {
                version: version.to_string(),
                deployed_tags,
            },
        );
        Ok(())
    }

    fn pushed_version(&self, hook: &str) -> Result<Option<String>> {
        Ok(self.recorded_push(hook)?.map(|recorded| recorded.version))
    }

    fn recorded_push(&self, hook: &str) -> Result<Option<RecordedPush>> {
        Ok(self.inner.lock().unwrap().pushes.get(hook).cloned())
    }

    fn mark_push_deployed(&self, hook: &str, image: &str, version: &str, tag: &str) -> Result<()> {
        if let Some(recorded) = self
            .inner
            .lock()
            .unwrap()
            .pushes
            .get_mut(hook)
            .filter(|recorded| recorded.version == version)
        {
            recorded
                .deployed_tags
                .insert(image.to_string(), tag.to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::StepFailureClass;
    use scroll_format::testing::{apt, leaf};

    fn sample() -> AppliedState {
        let scroll = leaf("h1", vec![apt("nginx")]);
        AppliedState {
            scroll_content_id: scroll_format::content_id(&scroll),
            scroll,
            outcomes: vec![],
        }
    }

    fn roundtrip(room: &dyn PlanRoom) {
        use crate::journal::RevisionKind;
        assert_eq!(
            room.latest_revision_id().unwrap(),
            Some(1),
            "starts with Init"
        );
        assert!(room.applied_state().unwrap().is_none());

        room.put_applied_state(&sample()).unwrap();
        assert_eq!(room.applied_state().unwrap().unwrap(), sample());

        room.open_attempt(Some(sample().scroll_content_id)).unwrap();
        room.set_attempt_phase(1, AttemptPhase::Committed).unwrap();

        assert_eq!(room.latest_revision_id().unwrap(), Some(2));
        let rev = room.revision(2).unwrap().unwrap();
        assert_eq!(rev.kind, RevisionKind::Reconcile);
        assert_eq!(rev.scroll_content_id, Some(sample().scroll_content_id));
        assert_eq!(room.revisions().unwrap().len(), 2);
        assert!(room.revision(9_999).unwrap().is_none());
    }

    #[test]
    fn sqlite_and_memory_behave_the_same() {
        roundtrip(&MemoryPlanRoom::new());
        roundtrip(&SqlitePlanRoom::open(Path::new(":memory:")).unwrap());
    }

    fn apt_op(name: &str) -> GlyphOp {
        let glyph = apt(name);
        GlyphOp::Install {
            cid: scroll_format::content_id_of_glyph(&glyph),
            glyph,
        }
    }

    fn wal_roundtrip(room: &dyn PlanRoom) {
        assert!(room.latest_attempt().unwrap().is_none());

        let cid = sample().scroll_content_id;
        let attempt = room.open_attempt(Some(cid)).unwrap();
        assert_eq!(attempt.reconcile_id, 1);
        assert_eq!(attempt.phase, AttemptPhase::Planning);
        assert!(attempt.settled_at.is_none());
        assert_eq!(room.latest_attempt().unwrap().unwrap().reconcile_id, 1);

        room.set_attempt_phase(1, AttemptPhase::Enacting).unwrap();
        assert_eq!(
            room.latest_attempt().unwrap().unwrap().phase,
            AttemptPhase::Enacting
        );

        let op = apt_op("nginx");
        let intended = room
            .append_wal_step(
                1,
                0,
                "apt:nginx",
                WalAction::Apply,
                WalStepState::Intended,
                &op,
                None,
                None,
                &[],
            )
            .unwrap();
        assert_eq!(intended.seq, 1);
        assert_eq!(intended.state, WalStepState::Intended);

        let done = room
            .append_wal_step(
                1,
                0,
                "apt:nginx",
                WalAction::Apply,
                WalStepState::Done,
                &op,
                Some(&Inverse::RemoveAptPackage {
                    name: "nginx".into(),
                }),
                Some(true),
                &[],
            )
            .unwrap();
        assert_eq!(done.seq, 2);

        let steps = room.wal_steps_for(1).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].state, WalStepState::Intended);
        assert_eq!(steps[1].state, WalStepState::Done);
        assert_eq!(
            steps[1].inverse,
            Some(Inverse::RemoveAptPackage {
                name: "nginx".into()
            })
        );
        assert_eq!(steps[1].changed, Some(true));

        assert_eq!(room.wal_steps().unwrap().len(), 2);

        room.set_attempt_phase(1, AttemptPhase::Committed).unwrap();
        let settled = room.latest_attempt().unwrap().unwrap();
        assert_eq!(settled.phase, AttemptPhase::Committed);
        assert!(settled.settled_at.is_some());
        assert_eq!(room.attempts().unwrap().len(), 1);
    }

    #[test]
    fn sqlite_and_memory_wal_behave_the_same() {
        wal_roundtrip(&MemoryPlanRoom::new());
        wal_roundtrip(&SqlitePlanRoom::open(Path::new(":memory:")).unwrap());
    }

    #[test]
    fn wal_step_round_trips_unit_path() {
        let room = SqlitePlanRoom::open(Path::new(":memory:")).unwrap();
        room.open_attempt(None).unwrap();
        let op = apt_op("nginx");
        room.append_wal_step(
            1,
            0,
            "apt:nginx",
            WalAction::Apply,
            WalStepState::Intended,
            &op,
            None,
            None,
            &["worker".to_string(), "base".to_string()],
        )
        .unwrap();
        let steps = room.wal_steps_for(1).unwrap();
        assert_eq!(
            steps[0].unit_path,
            vec!["worker".to_string(), "base".to_string()]
        );
    }

    fn failure(class: StepFailureClass, round: u32, reason: &str) -> StepFailure {
        StepFailure {
            class,
            round,
            reason: reason.to_string(),
        }
    }

    fn append_with_failure(
        room: &dyn PlanRoom,
        state: WalStepState,
        failure: Option<&StepFailure>,
    ) -> Result<WalStep> {
        room.append_wal_step_with_failure(
            1,
            0,
            "apt:nginx",
            WalAction::Apply,
            state,
            &apt_op("nginx"),
            None,
            None,
            &["worker".to_string()],
            failure,
        )
    }

    fn failure_roundtrip(room: &dyn PlanRoom) {
        room.open_attempt(None).unwrap();
        let held = failure(StepFailureClass::Held, 1, "no tag matches ^1.4");
        append_with_failure(room, WalStepState::Failed, Some(&held)).unwrap();
        room.append_wal_step(
            1,
            1,
            "apt:curl",
            WalAction::Apply,
            WalStepState::Done,
            &apt_op("curl"),
            None,
            Some(true),
            &[],
        )
        .unwrap();

        let steps = room.wal_steps_for(1).unwrap();
        assert_eq!(steps[0].failure, Some(held));
        assert_eq!(steps[1].failure, None);
        assert_eq!(room.wal_steps().unwrap(), steps);
    }

    #[test]
    fn sqlite_and_memory_keep_a_failure_the_same() {
        failure_roundtrip(&MemoryPlanRoom::new());
        failure_roundtrip(&SqlitePlanRoom::open(Path::new(":memory:")).unwrap());
    }

    fn refuses_a_failure_that_disagrees_with_its_state(room: &dyn PlanRoom) {
        room.open_attempt(None).unwrap();
        let fatal = failure(StepFailureClass::Fatal, 1, "dpkg lock is corrupt");

        assert!(append_with_failure(room, WalStepState::Failed, None).is_err());
        assert!(append_with_failure(room, WalStepState::Done, Some(&fatal)).is_err());
        assert!(room
            .append_wal_step(
                1,
                0,
                "apt:nginx",
                WalAction::Apply,
                WalStepState::Failed,
                &apt_op("nginx"),
                None,
                None,
                &[],
            )
            .is_err());
        assert!(room.wal_steps().unwrap().is_empty());
    }

    #[test]
    fn a_failed_step_cannot_be_written_without_its_failure() {
        refuses_a_failure_that_disagrees_with_its_state(&MemoryPlanRoom::new());
        refuses_a_failure_that_disagrees_with_its_state(
            &SqlitePlanRoom::open(Path::new(":memory:")).unwrap(),
        );
    }

    fn pushes_roundtrip(room: &dyn PlanRoom) {
        assert_eq!(room.pushed_version("app-release").unwrap(), None);

        room.record_push("app-release", "1.4.3", Utc::now())
            .unwrap();
        room.record_push("web-release", "3.1.0", Utc::now())
            .unwrap();
        room.record_push("app-release", "1.4.1", Utc::now())
            .unwrap();

        assert_eq!(
            room.pushed_version("app-release").unwrap().as_deref(),
            Some("1.4.1")
        );
        assert_eq!(
            room.pushed_version("web-release").unwrap().as_deref(),
            Some("3.1.0")
        );
    }

    #[test]
    fn an_older_database_gains_the_failure_column_and_its_rows_read_without_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("planroom.db");
        create_database_without_the_failure_column(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO reconcile_attempt(started_at, phase) VALUES(?1, 'enacting')",
                params![Utc::now().to_rfc3339()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO wal_step(reconcile_id, step_ord, glyph_key, action, state, op, at)
                 VALUES(1, 0, 'apt:nginx', 'apply', 'failed', ?1, ?2)",
                params![
                    serde_json::to_string(&apt_op("nginx")).unwrap(),
                    Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
        }

        let timed_out = failure(StepFailureClass::Transient, 2, "mirror timed out");
        let room = SqlitePlanRoom::open(&path).unwrap();
        append_with_failure(&room, WalStepState::Failed, Some(&timed_out)).unwrap();
        let reopened = SqlitePlanRoom::open(&path).unwrap();

        let failures: Vec<Option<StepFailure>> = reopened
            .wal_steps()
            .unwrap()
            .into_iter()
            .map(|step| step.failure)
            .collect();
        assert_eq!(failures, vec![None, Some(timed_out)]);
    }

    #[test]
    fn a_failure_that_does_not_decode_reads_as_none_and_the_wal_still_folds() {
        let room = SqlitePlanRoom::open(Path::new(":memory:")).unwrap();
        room.open_attempt(None).unwrap();
        let op = apt_op("nginx");
        room.append_wal_step(
            1,
            0,
            "apt:nginx",
            WalAction::Apply,
            WalStepState::Intended,
            &op,
            None,
            None,
            &[],
        )
        .unwrap();
        let unreadable = failure(StepFailureClass::Fatal, 1, "dpkg lock is corrupt");
        append_with_failure(&room, WalStepState::Failed, Some(&unreadable)).unwrap();
        room.conn
            .lock()
            .unwrap()
            .execute("UPDATE wal_step SET failure = 'not json' WHERE seq = 2", [])
            .unwrap();

        let steps = room.wal_steps().unwrap();

        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].state, WalStepState::Failed);
        assert_eq!(steps[1].failure, None);
        assert!(crate::wal::applied_outcomes(&steps).is_empty());
        assert_eq!(room.wal_steps_for(1).unwrap(), steps);
    }

    #[test]
    fn stored_failure_classes_keep_their_on_disk_tokens() {
        let tokens: Vec<String> = [
            StepFailureClass::Fatal,
            StepFailureClass::Transient,
            StepFailureClass::Held,
        ]
        .into_iter()
        .map(|class| {
            serde_json::to_value(class)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();

        assert_eq!(tokens, vec!["fatal", "transient", "held"]);
    }

    fn create_database_without_the_failure_column(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            CREATE TABLE reconcile_attempt (
                reconcile_id      INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at        TEXT NOT NULL,
                scroll_content_id TEXT,
                phase             TEXT NOT NULL,
                settled_at        TEXT
            );
            CREATE TABLE wal_step (
                seq          INTEGER PRIMARY KEY AUTOINCREMENT,
                reconcile_id INTEGER NOT NULL REFERENCES reconcile_attempt(reconcile_id),
                step_ord     INTEGER NOT NULL,
                glyph_key    TEXT NOT NULL,
                action       TEXT NOT NULL,
                state        TEXT NOT NULL,
                op           TEXT NOT NULL,
                inverse      TEXT,
                changed      INTEGER,
                unit_path    TEXT NOT NULL DEFAULT '[]',
                at           TEXT NOT NULL
            );
            "#,
        )
        .unwrap();
    }

    #[test]
    fn an_older_database_migrated_by_two_connections_at_once_gains_the_failure_column_once() {
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("planroom.db");
            create_database_without_the_failure_column(&path);
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let migrations: Vec<_> = (0..2)
                .map(|_| {
                    let mut conn = Connection::open(&path).unwrap();
                    let start = start.clone();
                    std::thread::spawn(move || {
                        start.wait();
                        add_wal_step_failure_column(&mut conn)
                    })
                })
                .collect();
            for migration in migrations {
                migration.join().unwrap().unwrap();
            }
        }
    }

    #[test]
    fn sqlite_and_memory_pushes_behave_the_same() {
        pushes_roundtrip(&MemoryPlanRoom::new());
        pushes_roundtrip(&SqlitePlanRoom::open(Path::new(":memory:")).unwrap());
    }

    fn deployed(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(image, tag)| (image.to_string(), tag.to_string()))
            .collect()
    }

    fn deployed_pushes_roundtrip(room: &dyn PlanRoom) {
        room.record_push("app-release", "1.4.1", Utc::now())
            .unwrap();
        assert_eq!(
            room.recorded_push("app-release").unwrap(),
            Some(RecordedPush {
                version: "1.4.1".to_string(),
                deployed_tags: BTreeMap::new(),
            })
        );

        room.mark_push_deployed("app-release", "reg/app", "1.4.1", "v1.4.1")
            .unwrap();
        room.mark_push_deployed("app-release", "reg/api", "1.4.1", "1.4.1")
            .unwrap();
        room.record_push("app-release", "1.4.1", Utc::now())
            .unwrap();
        let recorded = room.recorded_push("app-release").unwrap().unwrap();
        assert_eq!(
            recorded.deployed_tags,
            deployed(&[("reg/api", "1.4.1"), ("reg/app", "v1.4.1")])
        );
        assert_eq!(recorded.deployed_tag("reg/app"), Some("v1.4.1"));
        assert_eq!(recorded.deployed_tag("reg/web"), None);

        room.record_push("app-release", "1.4.9", Utc::now())
            .unwrap();
        room.mark_push_deployed("app-release", "reg/app", "1.4.1", "v1.4.1")
            .unwrap();
        room.mark_push_deployed("web-release", "reg/web", "1.4.9", "1.4.9")
            .unwrap();
        assert_eq!(
            room.recorded_push("app-release").unwrap(),
            Some(RecordedPush {
                version: "1.4.9".to_string(),
                deployed_tags: BTreeMap::new(),
            })
        );
        assert_eq!(room.recorded_push("web-release").unwrap(), None);

        room.record_push("app-release", "1.4.1", Utc::now())
            .unwrap();
        assert_eq!(
            room.recorded_push("app-release").unwrap(),
            Some(RecordedPush {
                version: "1.4.1".to_string(),
                deployed_tags: BTreeMap::new(),
            })
        );
    }

    #[test]
    fn sqlite_and_memory_mark_a_deployed_push_the_same() {
        deployed_pushes_roundtrip(&MemoryPlanRoom::new());
        deployed_pushes_roundtrip(&SqlitePlanRoom::open(Path::new(":memory:")).unwrap());
    }

    #[test]
    fn a_deployed_push_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("planroom.db");
        {
            let room = SqlitePlanRoom::open(&path).unwrap();
            room.record_push("app-release", "1.4.3", Utc::now())
                .unwrap();
            room.mark_push_deployed("app-release", "reg/app", "1.4.3", "v1.4.3")
                .unwrap();
        }

        let reopened = SqlitePlanRoom::open(&path).unwrap();

        assert_eq!(
            reopened.recorded_push("app-release").unwrap(),
            Some(RecordedPush {
                version: "1.4.3".to_string(),
                deployed_tags: deployed(&[("reg/app", "v1.4.3")]),
            })
        );
    }

    fn database_with_pushed_versions(path: &Path, columns: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE pushed_versions (
                 hook      TEXT PRIMARY KEY,
                 version   TEXT NOT NULL,
                 pushed_at TEXT NOT NULL{columns}
             );"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO pushed_versions(hook, version, pushed_at) VALUES('app-release', '1.4.3', ?1)",
            params![Utc::now().to_rfc3339()],
        )
        .unwrap();
    }

    fn opens_with_its_push_undeployed_and_markable(path: &Path) {
        let room = SqlitePlanRoom::open(path).unwrap();
        assert_eq!(
            room.recorded_push("app-release").unwrap(),
            Some(RecordedPush {
                version: "1.4.3".to_string(),
                deployed_tags: BTreeMap::new(),
            })
        );
        room.mark_push_deployed("app-release", "reg/app", "1.4.3", "1.4.3")
            .unwrap();
        room.record_push("web-release", "3.0.0", Utc::now())
            .unwrap();
        assert_eq!(
            SqlitePlanRoom::open(path)
                .unwrap()
                .recorded_push("app-release")
                .unwrap()
                .unwrap()
                .deployed_tag("reg/app"),
            Some("1.4.3")
        );
    }

    #[test]
    fn a_database_from_before_deployed_pushes_opens_with_its_push_undeployed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("planroom.db");
        database_with_pushed_versions(&path, "");

        opens_with_its_push_undeployed_and_markable(&path);
    }

    #[test]
    fn a_database_with_an_unkeyed_deployed_tag_column_opens_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("planroom.db");
        database_with_pushed_versions(&path, ",\n                 deployed_tag TEXT");
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE pushed_versions SET deployed_tag = 'v1.4.3'", [])
            .unwrap();

        opens_with_its_push_undeployed_and_markable(&path);

        let has_deployed_tag_column: bool = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('pushed_versions') WHERE name = 'deployed_tag')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!has_deployed_tag_column);
    }

    #[test]
    fn a_recorded_push_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("planroom.db");
        SqlitePlanRoom::open(&path)
            .unwrap()
            .record_push("app-release", "1.4.3", Utc::now())
            .unwrap();

        let reopened = SqlitePlanRoom::open(&path).unwrap();

        assert_eq!(
            reopened.pushed_version("app-release").unwrap().as_deref(),
            Some("1.4.3")
        );
    }

    #[test]
    fn sqlite_commits_are_fsynced_for_power_loss_durability() {
        let room = SqlitePlanRoom::open(Path::new(":memory:")).unwrap();
        let synchronous: i64 = room
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(synchronous, 2, "synchronous = FULL fsyncs each WAL commit");
    }
}
