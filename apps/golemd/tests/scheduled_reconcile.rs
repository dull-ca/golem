use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use golemd::fake_reconciler::FakeReconciler;
use golemd::foreman::{Foreman, ForemanError};
use golemd::planroom::MemoryPlanRoom;
use golemd::testing::{foreman_over, FakeRegistry, MemoryHost};
use scroll_format::testing::{branch, file, image_tag, leaf, manifest_bytes, service};
use scroll_format::{Chunk, Glyph, Scroll, Text};

const APP_QUADLET: &str = "/etc/containers/systemd/app.container";
const WEB_QUADLET: &str = "/etc/containers/systemd/web.container";

fn quadlet(path: &str, image: &str, range: &str) -> Glyph {
    file(
        path,
        Text::composed(vec![
            Chunk::Lit(format!("Image={image}:")),
            image_tag(image, range),
        ]),
    )
}

fn app_unit() -> Scroll {
    leaf(
        "app",
        vec![
            quadlet(APP_QUADLET, "reg/app", "^1.4"),
            service("app.service"),
        ],
    )
}

fn web_unit() -> Scroll {
    leaf(
        "web",
        vec![
            quadlet(WEB_QUADLET, "reg/web", "^3"),
            service("web.service"),
        ],
    )
}

fn host(units: Vec<Scroll>) -> Vec<u8> {
    manifest_bytes(branch("h1", units))
}

fn foreman<R: golemd::reconciler::Reconciler + 'static>(rec: R, registry: FakeRegistry) -> Foreman {
    foreman_over(Arc::new(MemoryPlanRoom::new()), rec).with_tag_lister(Box::new(registry))
}

fn first_tick(f: &Foreman, at: Instant) {
    assert_eq!(f.poll_tick(&|| at).unwrap(), None);
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn a_new_tag_is_deployed_by_the_poll_only_for_due_units() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![
        app_unit().with_poll(60),
        web_unit().with_poll(3600),
    ]))
    .unwrap();
    let cached_before = f.applied_state().unwrap().unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);

    registry.publish("reg/app", &["v1.4.3"]);
    registry.publish("reg/web", &["v3.2.0"]);
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    assert_eq!(polled, f.latest_reconcile_id().unwrap());
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.1.0")
    );
    let cached_after = f.applied_state().unwrap().unwrap();
    assert_eq!(
        cached_after.scroll_content_id,
        cached_before.scroll_content_id
    );
    assert_eq!(cached_after.scroll, cached_before.scroll);
}

#[test]
fn a_stopped_service_is_started_by_the_poll() {
    let fake = Arc::new(FakeReconciler::new());
    let f = foreman(fake.clone(), FakeRegistry::new());
    f.apply_manifest(&host(vec![
        leaf("app", vec![service("app.service")]).with_poll(60)
    ]))
    .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);

    fake.stop_unit("app.service");
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    assert!(fake.is_running("app.service"));
}

#[test]
fn a_poll_during_a_reconcile_skips_the_tick_and_keeps_due_and_requested_units() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit().with_poll(60), web_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);

    let (in_flight, selected) = f.ingest(&bytes).unwrap();
    f.request_units(vec![unit_path("web")]);
    let skipped = f.poll_tick(&|| t0 + secs(61)).unwrap();
    assert_eq!(skipped, None);
    assert_eq!(f.latest_reconcile_id().unwrap(), Some(in_flight));
    f.run_reconcile(in_flight, selected).unwrap();
    registry.publish("reg/app", &["v1.4.4"]);
    registry.publish("reg/web", &["v3.3.0"]);

    let polled = f.poll_tick(&|| t0 + secs(62)).unwrap();

    assert!(polled.is_some_and(|id| id > in_flight));
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.4")
    );
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.3.0")
    );
}

#[test]
fn a_slow_failing_poll_leaves_an_idle_interval_before_the_next() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit().with_poll(60)]))
        .unwrap();
    let t0 = Instant::now();
    let clock = Arc::new(Mutex::new(t0));
    let now = || *clock.lock().unwrap();
    let set_clock = |at: Instant| *clock.lock().unwrap() = at;
    first_tick(&f, t0);
    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_restart_of("app.service", "v1.4.3");
    rec.let_failed_restarts_take(clock.clone(), secs(60));

    set_clock(t0 + secs(61));
    assert!(f.poll_tick(&now).unwrap().is_some());
    assert_eq!(now(), t0 + secs(181));

    set_clock(t0 + secs(182));
    assert_eq!(f.poll_tick(&now).unwrap(), None);
    set_clock(t0 + secs(240));
    assert_eq!(f.poll_tick(&now).unwrap(), None);

    set_clock(t0 + secs(241));
    assert!(f.poll_tick(&now).unwrap().is_some());
}

#[test]
fn a_poll_report_names_the_deployed_tag() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(MemoryHost::new(), registry.clone());
    f.apply_manifest(&host(vec![
        app_unit().with_poll(60),
        web_unit().with_poll(3600),
    ]))
    .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);

    registry.publish("reg/app", &["v1.4.3"]);
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap().unwrap();

    let report = f
        .progress_projection(polled, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    assert_eq!(
        serde_json::to_value(&report).unwrap()["picks"],
        serde_json::json!([{
            "unit_path": ["h1", "app"],
            "image": "reg/app",
            "range": "^1.4",
            "tag": "v1.4.3",
        }])
    );
}

#[test]
fn a_unit_without_poll_is_never_polled() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit()])).unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);

    registry.publish("reg/app", &["v1.4.3"]);
    let polled = f.poll_tick(&|| t0 + secs(10 * 365 * 24 * 3600)).unwrap();

    assert_eq!(polled, None);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn a_poll_interval_at_the_largest_authorable_value_never_overflows() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(MemoryHost::new(), registry.clone());
    f.apply_manifest(&host(vec![app_unit().with_poll(i64::MAX as u64)]))
        .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);

    registry.publish("reg/app", &["v1.4.3"]);
    let polled = f.poll_tick(&|| t0 + secs(10 * 365 * 24 * 3600)).unwrap();

    assert_eq!(polled, None);
}

#[test]
fn requested_units_are_polled_on_the_next_tick_regardless_of_their_interval() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit().with_poll(60), web_unit()]))
        .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);
    registry.publish("reg/app", &["v1.4.3"]);
    registry.publish("reg/web", &["v3.2.0"]);

    f.request_units(vec![unit_path("web")]);
    let polled = f.poll_tick(&|| t0 + secs(1)).unwrap();

    assert!(polled.is_some());
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.2.0")
    );
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn a_panicking_plan_keeps_requested_units_due() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![web_unit()])).unwrap();
    registry.publish("reg/web", &["v3.2.0"]);
    f.request_units(vec![unit_path("web")]);
    registry.panic_on_next_listing();

    let panicked = f.poll_tick(&Instant::now);
    assert!(matches!(panicked, Err(ForemanError::Internal(_))));
    let polled = f.poll_tick(&Instant::now).unwrap();

    assert!(polled.is_some());
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.2.0")
    );
}

#[test]
fn a_poll_lists_only_the_due_units_images() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(MemoryHost::new(), registry.clone());
    f.apply_manifest(&host(vec![
        app_unit().with_poll(60),
        web_unit().with_poll(3600),
    ]))
    .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);
    registry.publish("reg/app", &["v1.4.3"]);
    registry.forget_listings();

    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    assert_eq!(registry.listed(), ["reg/app"]);
}

#[test]
fn a_poll_that_finds_work_lists_each_image_once() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(MemoryHost::new(), registry.clone());
    f.apply_manifest(&host(vec![
        app_unit().with_poll(60),
        web_unit().with_poll(60),
    ]))
    .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);
    registry.publish("reg/app", &["v1.4.3"]);
    registry.forget_listings();

    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    let mut listed = registry.listed();
    listed.sort();
    assert_eq!(listed, ["reg/app", "reg/web"]);
}

#[test]
fn an_apply_after_a_poll_lists_its_images_afresh() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit().with_poll(60)]);
    f.apply_manifest(&bytes).unwrap();
    let t0 = Instant::now();
    registry.publish("reg/app", &["v1.4.3"]);
    assert!(f.poll_tick(&|| t0).unwrap().is_some());
    registry.publish("reg/app", &["v1.4.4"]);
    registry.forget_listings();

    f.apply_manifest(&bytes).unwrap();

    assert_eq!(registry.listed(), ["reg/app"]);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.4")
    );
}

#[test]
fn a_held_only_poll_opens_no_attempt() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(MemoryHost::new(), registry.clone());
    f.apply_manifest(&host(vec![app_unit().with_poll(60)]))
        .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);
    let reconcile_before = f.latest_reconcile_id().unwrap();

    registry.go_dark("reg/app");
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert_eq!(polled, None);
    assert_eq!(f.latest_reconcile_id().unwrap(), reconcile_before);
    registry.forget_listings();
    assert_eq!(f.poll_tick(&|| t0 + secs(90)).unwrap(), None);
    assert!(registry.listed().is_empty());
}

#[test]
fn a_held_unit_with_a_stopped_service_still_opens_a_poll_attempt() {
    let fake = Arc::new(FakeReconciler::new());
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(fake.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit().with_poll(60)]))
        .unwrap();
    let t0 = Instant::now();
    first_tick(&f, t0);

    registry.go_dark("reg/app");
    fake.stop_unit("app.service");
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    assert!(fake.is_running("app.service"));
}
