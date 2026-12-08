use std::sync::Arc;
use std::time::Instant;

use golem_usersd::testing::{InProcess, Recorded};
use golem_usersd::FIRST_ID;
use golemd::account_ids::UsersdIds;
use golemd::foreman::{Foreman, PlanScope};
use golemd::journal::{StepFailureClass, WalStepState};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::report::{ReconcileReport, UnitOutcome, UnitReport};
use golemd::testing::{foreman_over, MemoryHost};
use scroll_format::testing::{branch, file, leaf, manifest_bytes};
use scroll_format::{Chunk, Glyph, HostValue, Scroll, Text};
use usersd_wire::{AccountKind, IdAnswer};

type Usersd = Arc<Recorded<InProcess>>;

const SITE_FILE: &str = "/etc/site/inwardtravel.conf";
const OTHER_FILE: &str = "/etc/other.conf";

fn usersd() -> Usersd {
    Arc::new(Recorded::new(InProcess::new()))
}

fn unreachable_usersd() -> Usersd {
    let usersd = usersd();
    usersd.set_unreachable(true);
    usersd
}

fn run_as(path: &str, ids: Vec<Chunk>) -> Glyph {
    let mut chunks = vec![Chunk::Lit("User=".to_string())];
    chunks.extend(ids);
    file(path, Text::composed(chunks))
}

fn uid_of(name: &str) -> Chunk {
    Chunk::Resolve(HostValue::UserId {
        name: name.to_string(),
    })
}

fn gid_of(name: &str) -> Chunk {
    Chunk::Resolve(HostValue::GroupId {
        name: name.to_string(),
    })
}

fn host(units: Vec<Scroll>) -> Vec<u8> {
    manifest_bytes(branch("h1", units))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

fn unit_report<'a>(report: &'a ReconcileReport, name: &str) -> &'a UnitReport {
    report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path(name))
        .unwrap()
}

fn site_unit() -> Scroll {
    leaf(
        "site",
        vec![run_as(SITE_FILE, vec![uid_of("inwardtravel")])],
    )
}

fn other_unit() -> Scroll {
    leaf("other", vec![file(OTHER_FILE, "plain")])
}

fn daemon(room: Arc<MemoryPlanRoom>, files: Arc<MemoryHost>, usersd: Usersd) -> Foreman {
    foreman_over(room, files).with_account_ids(Box::new(UsersdIds::new(usersd)))
}

fn assigned_uid(usersd: &Usersd, name: &str) -> IdAnswer {
    usersd.usersd.id(AccountKind::User, name, false)
}

#[test]
fn an_apply_assigns_the_uid_and_gid_and_writes_them_into_the_contents() {
    let files = MemoryHost::new();
    let usersd = usersd();
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        files.clone(),
        usersd.clone(),
    );
    let unit = leaf(
        "site",
        vec![run_as(
            SITE_FILE,
            vec![
                uid_of("inwardtravel"),
                Chunk::Lit(":".to_string()),
                gid_of("ops"),
            ],
        )],
    );

    let report = f.apply_manifest(&host(vec![unit])).unwrap();

    assert_eq!(report.units[0].outcome, UnitOutcome::Settled);
    assert_eq!(files.file(SITE_FILE).as_deref(), Some("User=2000:2001"));
    assert_eq!(
        usersd.id_requests(),
        vec![
            ("inwardtravel".to_string(), AccountKind::User, true),
            ("ops".to_string(), AccountKind::Group, true),
        ]
    );
}

#[test]
fn a_plan_never_assigns_and_shows_an_unassigned_uid_as_unresolved() {
    let usersd = usersd();
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        MemoryHost::new(),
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
    assert_eq!(assigned_uid(&usersd, "inwardtravel"), IdAnswer::NotAssigned);
    assert!(!usersd.id_requests().is_empty());
    assert!(usersd.id_requests().iter().all(|(_, _, assign)| !assign));
}

#[test]
fn an_unreachable_usersd_holds_only_the_unit_that_needs_an_id_and_stores_the_reason() {
    let room = Arc::new(MemoryPlanRoom::new());
    let files = MemoryHost::new();
    let f = daemon(room.clone(), files.clone(), unreachable_usersd());

    let report = f
        .apply_manifest(&host(vec![site_unit(), other_unit()]))
        .unwrap();

    let site = unit_report(&report, "site");
    assert_ne!(site.outcome, UnitOutcome::Settled);
    let message = &site.failures[0].message;
    assert!(message.contains("golem-usersd"), "{message}");
    assert!(message.contains("inwardtravel"), "{message}");
    assert_eq!(unit_report(&report, "other").outcome, UnitOutcome::Settled);
    assert_eq!(files.file(SITE_FILE), None);
    assert_eq!(files.file(OTHER_FILE).as_deref(), Some("plain"));
    let failure = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .find(|step| {
            step.glyph_key == format!("file:{SITE_FILE}") && step.state == WalStepState::Failed
        })
        .unwrap()
        .failure
        .unwrap();
    assert_eq!(failure.class, StepFailureClass::Held);
    assert!(
        failure.reason.contains("golem-usersd") && failure.reason.contains("Connection refused"),
        "{}",
        failure.reason
    );
}

#[test]
fn a_unit_held_while_usersd_was_down_gets_its_id_on_the_next_poll() {
    let room = Arc::new(MemoryPlanRoom::new());
    let files = MemoryHost::new();
    let usersd = unreachable_usersd();
    let f = daemon(room.clone(), files.clone(), usersd.clone());
    let held = f
        .apply_manifest(&host(vec![site_unit().with_poll(60)]))
        .unwrap();
    assert_ne!(unit_report(&held, "site").outcome, UnitOutcome::Settled);

    usersd.set_unreachable(false);
    let polled_reconcile = f.poll_tick(&Instant::now).unwrap();

    assert!(polled_reconcile.is_some());
    assert_eq!(files.file(SITE_FILE).as_deref(), Some("User=2000"));
    assert_eq!(
        assigned_uid(&usersd, "inwardtravel"),
        IdAnswer::Id(FIRST_ID)
    );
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
    let files = MemoryHost::new();
    let usersd = unreachable_usersd();
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        files.clone(),
        usersd.clone(),
    );
    f.apply_manifest(&host(vec![site_unit().with_poll(60)]))
        .unwrap();

    assert_eq!(f.poll_tick(&Instant::now).unwrap(), None);
    assert_eq!(files.file(SITE_FILE), None);
    assert!(usersd
        .id_requests()
        .iter()
        .skip(1)
        .all(|(_, _, assign)| !assign));
}

#[test]
fn a_foreman_without_account_ids_does_not_claim_fake_mode() {
    let f = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(MemoryHost::new()),
    );

    let plan = f
        .plan_manifest_scoped(&host(vec![site_unit()]), PlanScope::JournalOnly)
        .unwrap();

    assert_eq!(plan.unresolved.len(), 1);
    assert!(plan.unresolved[0].reason.contains("golem-usersd"));
    assert!(!plan.unresolved[0].reason.contains("fake mode"));
}
