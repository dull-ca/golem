use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use golemd::account_ids::UsersdIds;
use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::foreman::{Foreman, PlanScope};
use golemd::journal::{GlyphOp, Inverse, Outcome, StepFailureClass, WalStepState};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{inverse_of, EnactError, EnactResult, Reconciler};
use golemd::report::{ReconcileReport, UnitOutcome};
use scroll_format::{
    Chunk, ContentId, Contents, Entry, Glyph, HostValue, Manifest, Perms, Scroll, Text,
};
use usersd_wire::{AccountKind, ClientError, IdAnswer, Request, Response, UsersdClient};

const FIRST_ID: u32 = 2000;

#[derive(Default)]
struct Usersd {
    assigned: Mutex<BTreeMap<String, u32>>,
    unreachable: AtomicBool,
    requests: Mutex<Vec<Request>>,
}

impl Usersd {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn assigned(&self) -> BTreeMap<String, u32> {
        self.assigned.lock().unwrap().clone()
    }

    fn id_requests(&self) -> Vec<(String, AccountKind, bool)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|request| match request {
                Request::Id { name, kind, assign } => Some((name.clone(), *kind, *assign)),
                _ => None,
            })
            .collect()
    }
}

struct SharedUsersd(Arc<Usersd>);

impl UsersdClient for SharedUsersd {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        let usersd = &self.0;
        usersd.requests.lock().unwrap().push(request.clone());
        if usersd.unreachable.load(Ordering::SeqCst) {
            return Err(ClientError(
                "usersd socket /run/golem-usersd.sock: Connection refused".to_string(),
            ));
        }
        let Request::Id { name, assign, .. } = request else {
            return Ok(Response::Error {
                reason: "only ids are served here".to_string(),
            });
        };
        let mut assigned = usersd.assigned.lock().unwrap();
        let answer = match (assigned.get(name), assign) {
            (Some(id), _) => IdAnswer::Id(*id),
            (None, false) => IdAnswer::NotAssigned,
            (None, true) => {
                let id = FIRST_ID + assigned.len() as u32;
                assigned.insert(name.clone(), id);
                IdAnswer::Id(id)
            }
        };
        Ok(Response::Id(answer))
    }
}

#[derive(Default)]
struct FileHost {
    files: Mutex<BTreeMap<String, String>>,
}

impl FileHost {
    fn file(&self, path: &str) -> Option<String> {
        self.files.lock().unwrap().get(path).cloned()
    }
}

impl Reconciler for FileHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let inverse = match glyph {
            Glyph::Filesystem {
                path,
                entry: Entry::File { contents, .. },
            } => {
                let written = contents
                    .plain()
                    .ok_or_else(|| EnactError::Fatal(format!("unresolved contents for {path}")))?
                    .to_string();
                self.files.lock().unwrap().insert(path.clone(), written);
                Inverse::DeleteFile { path: path.clone() }
            }
            other => inverse_of(other),
        };
        Ok(Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse,
            changed: true,
        })
    }

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        if let Inverse::DeleteFile { path } = &outcome.inverse {
            self.files.lock().unwrap().remove(path);
        }
        Ok(())
    }
}

fn owned_by(path: &str, value: HostValue) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::composed(vec![Chunk::Lit("User=".to_string()), Chunk::Resolve(value)]),
            perms: Perms {
                mode: 0o644,
                owner: None,
                group: None,
            },
        },
    }
}

fn uid_of(name: &str) -> HostValue {
    HostValue::UserId {
        name: name.to_string(),
    }
}

fn plain_file(path: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::Plain("plain".to_string()),
            perms: Perms {
                mode: 0o644,
                owner: None,
                group: None,
            },
        },
    }
}

fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Glyphs(glyphs),
    }
}

fn host(units: Vec<Scroll>) -> Vec<u8> {
    let scroll = Scroll {
        name: "h1".to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Groups(units),
    };
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![scroll], "test"))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

const SITE_FILE: &str = "/etc/site/inwardtravel.conf";
const OTHER_FILE: &str = "/etc/other.conf";

fn site_unit() -> Scroll {
    leaf("site", vec![owned_by(SITE_FILE, uid_of("inwardtravel"))])
}

fn other_unit() -> Scroll {
    leaf("other", vec![plain_file(OTHER_FILE)])
}

fn daemon(room: Arc<MemoryPlanRoom>, files: Arc<FileHost>, usersd: Arc<Usersd>) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(files))
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            on_exhaust: OnExhaustConfig::Rollback,
            ..Default::default()
        })
        .with_account_ids(Box::new(UsersdIds::new(SharedUsersd(usersd))))
}

#[test]
fn an_apply_assigns_the_uid_and_writes_it_into_the_contents() {
    let files = Arc::new(FileHost::default());
    let usersd = Usersd::new();
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        files.clone(),
        usersd.clone(),
    );

    let report = f.apply_manifest(&host(vec![site_unit()])).unwrap();

    assert_eq!(report.units[0].outcome, UnitOutcome::Settled);
    assert_eq!(files.file(SITE_FILE).as_deref(), Some("User=2000"));
    assert_eq!(
        usersd.id_requests(),
        vec![("inwardtravel".to_string(), AccountKind::User, true)]
    );
}

#[test]
fn a_gid_is_asked_for_as_a_group() {
    let files = Arc::new(FileHost::default());
    let usersd = Usersd::new();
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        files.clone(),
        usersd.clone(),
    );
    let unit = leaf(
        "site",
        vec![owned_by(
            SITE_FILE,
            HostValue::GroupId {
                name: "ops".to_string(),
            },
        )],
    );

    f.apply_manifest(&host(vec![unit])).unwrap();

    assert_eq!(files.file(SITE_FILE).as_deref(), Some("User=2000"));
    assert_eq!(
        usersd.id_requests(),
        vec![("ops".to_string(), AccountKind::Group, true)]
    );
}

#[test]
fn a_plan_never_assigns_and_shows_an_unassigned_uid_as_unresolved() {
    let usersd = Usersd::new();
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        Arc::new(FileHost::default()),
        usersd.clone(),
    );
    let bytes = host(vec![site_unit(), other_unit()]);

    for scope in [PlanScope::JournalOnly, PlanScope::JournalAndHost] {
        let plan = f.plan_manifest_scoped(&bytes, scope).unwrap();

        assert_eq!(plan.unresolved.len(), 1, "{scope:?}");
        assert_eq!(plan.unresolved[0].unit_path, unit_path("site"));
        assert_eq!(
            plan.unresolved[0].reason,
            "uid of inwardtravel not assigned yet"
        );
        assert!(plan.ops.iter().all(|op| op.unit_path != unit_path("site")));
        assert!(plan.ops.iter().any(|op| op.unit_path == unit_path("other")));
    }
    assert!(usersd.assigned().is_empty());
    assert!(!usersd.id_requests().is_empty());
    assert!(usersd.id_requests().iter().all(|(_, _, assign)| !assign));
}

#[test]
fn a_plan_after_the_apply_shows_the_assigned_uid() {
    let usersd = Usersd::new();
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        Arc::new(FileHost::default()),
        usersd.clone(),
    );
    let bytes = host(vec![site_unit()]);
    f.apply_manifest(&bytes).unwrap();

    let plan = f
        .plan_manifest_scoped(&bytes, PlanScope::JournalOnly)
        .unwrap();

    assert!(plan.unresolved.is_empty(), "{:?}", plan.unresolved);
}

#[test]
fn an_unreachable_usersd_holds_only_the_unit_that_needs_an_id_and_stores_the_reason() {
    let room = Arc::new(MemoryPlanRoom::new());
    let files = Arc::new(FileHost::default());
    let usersd = Usersd::new();
    usersd.unreachable.store(true, Ordering::SeqCst);
    let f = daemon(room.clone(), files.clone(), usersd);

    let report = f
        .apply_manifest(&host(vec![site_unit(), other_unit()]))
        .unwrap();

    let site = report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("site"))
        .unwrap();
    assert_ne!(site.outcome, UnitOutcome::Settled);
    assert!(!site.failures.is_empty());
    for failure in &site.failures {
        assert!(
            failure.message.contains("golem-usersd"),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("inwardtravel"),
            "{}",
            failure.message
        );
    }
    let other = report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("other"))
        .unwrap();
    assert_eq!(other.outcome, UnitOutcome::Settled);
    assert_eq!(files.file(SITE_FILE), None);
    assert_eq!(files.file(OTHER_FILE).as_deref(), Some("plain"));

    let stored: Vec<_> = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .filter(|step| step.glyph_key == format!("file:{SITE_FILE}"))
        .collect();
    let failed = stored
        .iter()
        .find(|step| step.state == WalStepState::Failed)
        .unwrap();
    let failure = failed.failure.as_ref().unwrap();
    assert_eq!(failure.class, StepFailureClass::Held);
    assert!(
        failure.reason.contains("golem-usersd"),
        "{}",
        failure.reason
    );
    assert!(
        failure.reason.contains("Connection refused"),
        "{}",
        failure.reason
    );
}

fn polled(mut unit: Scroll) -> Scroll {
    unit.poll_secs = Some(60);
    unit
}

fn unit_report<'a>(report: &'a ReconcileReport, name: &str) -> &'a golemd::report::UnitReport {
    report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path(name))
        .unwrap()
}

#[test]
fn a_unit_held_while_usersd_was_down_gets_its_id_on_the_next_poll() {
    let room = Arc::new(MemoryPlanRoom::new());
    let files = Arc::new(FileHost::default());
    let usersd = Usersd::new();
    usersd.unreachable.store(true, Ordering::SeqCst);
    let f = daemon(room.clone(), files.clone(), usersd.clone());
    let held = f.apply_manifest(&host(vec![polled(site_unit())])).unwrap();
    assert_ne!(unit_report(&held, "site").outcome, UnitOutcome::Settled);
    assert!(room
        .wal_steps()
        .unwrap()
        .iter()
        .filter_map(|step| step.failure.as_ref())
        .any(|failure| failure.reason.contains("golem-usersd")));

    usersd.unreachable.store(false, Ordering::SeqCst);
    let polled_reconcile = f.poll_tick(&Instant::now).unwrap();

    assert!(polled_reconcile.is_some());
    assert_eq!(files.file(SITE_FILE).as_deref(), Some("User=2000"));
    assert_eq!(usersd.assigned().get("inwardtravel"), Some(&FIRST_ID));
    let settled = f
        .progress_projection(polled_reconcile.unwrap(), 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    assert_eq!(unit_report(&settled, "site").outcome, UnitOutcome::Settled);
}

#[test]
fn a_poll_opens_no_run_while_usersd_stays_down() {
    let files = Arc::new(FileHost::default());
    let usersd = Usersd::new();
    usersd.unreachable.store(true, Ordering::SeqCst);
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        files.clone(),
        usersd.clone(),
    );
    f.apply_manifest(&host(vec![polled(site_unit())])).unwrap();

    assert_eq!(f.poll_tick(&Instant::now).unwrap(), None);
    assert_eq!(files.file(SITE_FILE), None);
    assert!(usersd
        .id_requests()
        .iter()
        .skip(1)
        .all(|(_, _, assign)| !assign));
}

#[test]
fn a_rebuilt_report_gives_the_same_usersd_reason_as_the_live_one() {
    let room = Arc::new(MemoryPlanRoom::new());
    let files = Arc::new(FileHost::default());
    let usersd = Usersd::new();
    usersd.unreachable.store(true, Ordering::SeqCst);
    let live = daemon(room.clone(), files.clone(), usersd.clone())
        .apply_manifest(&host(vec![site_unit(), other_unit()]))
        .unwrap();

    let restarted = daemon(room, files, usersd);
    let reconcile_id = restarted.latest_reconcile_id().unwrap().unwrap();
    let rebuilt = restarted
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();

    let reasons = |report: &ReconcileReport| {
        unit_report(report, "site")
            .failures
            .iter()
            .map(|failure| serde_json::to_value(failure).unwrap())
            .collect::<Vec<_>>()
    };
    let live_reasons = reasons(&live);
    assert!(!live_reasons.is_empty());
    for reason in &live_reasons {
        let message = reason["message"].as_str().unwrap();
        assert!(message.contains("golem-usersd"), "{message}");
    }
    assert_eq!(reasons(&rebuilt), live_reasons);
    assert_eq!(
        unit_report(&rebuilt, "site").outcome,
        unit_report(&live, "site").outcome
    );
}

#[test]
fn a_foreman_without_account_ids_does_not_claim_fake_mode() {
    let f = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(FileHost::default()),
    );

    let plan = f
        .plan_manifest_scoped(&host(vec![site_unit()]), PlanScope::JournalOnly)
        .unwrap();

    assert_eq!(plan.unresolved.len(), 1);
    assert!(plan.unresolved[0].reason.contains("golem-usersd"));
    assert!(!plan.unresolved[0].reason.contains("fake mode"));
}
