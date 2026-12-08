use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use golemd::config::RetryConfig;
use golemd::foreman::Foreman;
use golemd::host::CommandSink;
use golemd::http;
use golemd::journal::{GlyphOp, Outcome};
use golemd::planroom::MemoryPlanRoom;
use golemd::progress::{EventKind, EventLevel};
use golemd::reconciler::{inverse_of, EnactError, EnactResult, Reconciler};
use golemd::testing::{
    failed_units_json, foreman_over, keep_on_exhaust, rebuilt_latest_report, ContainerHost,
};
use scroll_format::testing::{apt, file, leaf, manifest_bytes as manifest_bytes_of, service};
use scroll_format::{ContentId, Contents, Glyph, Manifest, Scroll};

fn quiet_retry() -> RetryConfig {
    RetryConfig {
        max_attempts: 1,
        base_delay_ms: 0,
        ..Default::default()
    }
}

struct Ok1;
impl Reconciler for Ok1 {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        Ok(Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse: inverse_of(glyph),
            changed: true,
        })
    }
    fn reverse(&self, _o: &Outcome) -> EnactResult<()> {
        Ok(())
    }
}

/// Applies every glyph like `Ok1`, except one key whose `apply` panics — the
/// spawned reconcile's failure mode the panic guard must contain (ADR 0033 §1).
struct PanicOn {
    key: String,
}
impl Reconciler for PanicOn {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        if glyph.key() == self.key {
            panic!("simulated panic applying {}", self.key);
        }
        Ok(Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse: inverse_of(glyph),
            changed: true,
        })
    }
    fn reverse(&self, _o: &Outcome) -> EnactResult<()> {
        Ok(())
    }
}

/// Opts into streaming (ADR 0033 §2): `apply_streaming` forwards two scripted
/// stdout lines to the sink before settling like `Ok1`, so the whole path —
/// reconciler sink → foreman ring `record_kind(Cmd)` → projection `events` —
/// can be asserted end to end. Its plain `apply` (the default the port would
/// otherwise reach) emits nothing, matching the production contract.
struct StreamingOk {
    lines: Vec<String>,
}
impl Reconciler for StreamingOk {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        Ok(Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse: inverse_of(glyph),
            changed: true,
        })
    }
    fn apply_streaming(
        &self,
        glyph: &Glyph,
        cid: ContentId,
        sink: &mut CommandSink<'_>,
    ) -> EnactResult<Outcome> {
        for line in &self.lines {
            sink(EventLevel::Info, line);
        }
        self.apply(glyph, cid)
    }
    fn reverse(&self, _o: &Outcome) -> EnactResult<()> {
        Ok(())
    }
}

struct Refuses {
    refusal: fn(usize) -> EnactError,
    calls: AtomicUsize,
}
impl Reconciler for Refuses {
    fn apply(&self, _glyph: &Glyph, _cid: ContentId) -> EnactResult<Outcome> {
        Err((self.refusal)(self.calls.fetch_add(1, Ordering::SeqCst)))
    }
    fn reverse(&self, _o: &Outcome) -> EnactResult<()> {
        Ok(())
    }
}

struct GatedOk {
    entered_apply: std::sync::mpsc::Sender<()>,
    release_apply: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}
impl Reconciler for GatedOk {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let _ = self.entered_apply.send(());
        let _ = self.release_apply.lock().unwrap().recv();
        Ok(Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse: inverse_of(glyph),
            changed: true,
        })
    }
    fn reverse(&self, _o: &Outcome) -> EnactResult<()> {
        Ok(())
    }
}

fn manifest_bytes() -> Vec<u8> {
    let host = Scroll {
        name: "h1".into(),
        policy: None,
        notifies: vec![],
        contents: Contents::Glyphs(vec![Glyph::AptPackage {
            name: "nginx".into(),
        }]),
    };
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![host], "test"))
}

async fn serve(foreman: Foreman) -> String {
    let app = http::router(http::AppState {
        foreman: Arc::new(foreman),
        required_token: None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn apply_returns_202_then_polls_to_settled_with_report() {
    let foreman = Foreman::new("h1".into(), Box::new(MemoryPlanRoom::new()), Box::new(Ok1))
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });
    let base = serve(foreman).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/manifest"))
        .header("content-type", "application/octet-stream")
        .body(manifest_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 202);
    let id = resp.json::<serde_json::Value>().await.unwrap()["reconcile_id"]
        .as_u64()
        .unwrap();

    let mut cursor = 0u64;
    let mut settled = None;
    for _ in 0..50 {
        let p: serde_json::Value = reqwest::get(format!("{base}/reconciles/{id}?after={cursor}"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        cursor = p["cursor"].as_u64().unwrap();
        if p["phase"] == "settled" {
            settled = Some(p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let p = settled.expect("reconcile settled");
    assert_eq!(p["report"]["outcome"], "settled");
    assert_eq!(p["units"][0]["glyphs"][0]["glyph_key"], "apt:nginx");
    assert_eq!(p["units"][0]["glyphs"][0]["state"], "applied");
}

#[tokio::test]
async fn a_concurrent_post_while_run_reconcile_holds_the_write_lock_blocks_rather_than_409s() {
    let (entered_apply_tx, entered_apply_rx) = std::sync::mpsc::channel();
    let (release_apply_tx, release_apply_rx) = std::sync::mpsc::channel();
    let foreman = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(GatedOk {
            entered_apply: entered_apply_tx,
            release_apply: std::sync::Mutex::new(release_apply_rx),
        }),
    )
    .with_retry_config(RetryConfig {
        max_attempts: 1,
        base_delay_ms: 0,
        ..Default::default()
    });
    let base = serve(foreman).await;

    let first = reqwest::Client::new()
        .post(format!("{base}/manifest"))
        .header("content-type", "application/octet-stream")
        .body(manifest_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(first.status().as_u16(), 202);

    entered_apply_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the first reconcile's apply() to start");

    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        release_apply_tx.send(()).unwrap();
    });

    let second = reqwest::Client::new()
        .post(format!("{base}/manifest"))
        .header("content-type", "application/octet-stream")
        .body(manifest_bytes())
        .send()
        .await
        .unwrap();

    assert_eq!(second.status().as_u16(), 202);
}

#[tokio::test]
async fn a_manifest_posted_against_an_unsettled_attempt_gets_a_real_http_409() {
    let foreman = Arc::new(
        Foreman::new("h1".into(), Box::new(MemoryPlanRoom::new()), Box::new(Ok1))
            .with_retry_config(RetryConfig {
                max_attempts: 1,
                base_delay_ms: 0,
                ..Default::default()
            }),
    );

    let ingest_foreman = foreman.clone();
    let (first_id, _selected) = tokio::task::spawn_blocking(move || {
        ingest_foreman
            .ingest(&manifest_bytes())
            .expect("ingest opens the unsettled attempt")
    })
    .await
    .unwrap();

    let app = http::router(http::AppState {
        foreman: foreman.clone(),
        required_token: None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");

    let second = reqwest::Client::new()
        .post(format!("{base}/manifest"))
        .header("content-type", "application/octet-stream")
        .body(manifest_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(second.status().as_u16(), 409);
    let body: serde_json::Value = second.json().await.unwrap();
    assert_eq!(body["kind"], "reconcile-in-progress");
    assert_eq!(body["reconcile_id"], first_id);
}

#[test]
fn cmd_output_flows_from_the_reconciler_sink_to_the_projection_tagged_cmd() {
    let reconciler = StreamingOk {
        lines: vec![
            "Unpacking nginx (1.24.0) ...".to_string(),
            "Setting up nginx ...".to_string(),
        ],
    };
    let f = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(reconciler),
    )
    .with_retry_config(quiet_retry());
    let (id, selected) = f.ingest(&manifest_bytes()).unwrap();
    f.run_reconcile(id, selected).unwrap();

    let p = f.progress_projection(id, 0).unwrap().unwrap();
    let cmd: Vec<&golemd::progress::ProgressEvent> = p
        .events
        .iter()
        .filter(|e| e.kind == EventKind::Cmd)
        .collect();
    assert_eq!(
        cmd.len(),
        2,
        "both scripted command lines reach the projection, saw {:?}",
        p.events
    );
    assert_eq!(cmd[0].message, "Unpacking nginx (1.24.0) ...");
    assert_eq!(cmd[0].glyph_key, "apt:nginx");
    assert!(p.events.iter().any(|e| e.kind == EventKind::Lifecycle));
    let cmd_seqs: Vec<u64> = cmd.iter().map(|e| e.seq).collect();
    assert!(
        cmd_seqs.windows(2).all(|w| w[0] < w[1]),
        "cmd events keep the shared monotone seq"
    );
}

#[tokio::test]
async fn latest_returns_the_most_recent_attempt() {
    let foreman = Foreman::new("h1".into(), Box::new(MemoryPlanRoom::new()), Box::new(Ok1))
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });
    let base = serve(foreman).await;
    reqwest::Client::new()
        .post(format!("{base}/manifest"))
        .header("content-type", "application/octet-stream")
        .body(manifest_bytes())
        .send()
        .await
        .unwrap();
    for _ in 0..50 {
        let p: serde_json::Value = reqwest::get(format!("{base}/reconciles/latest"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if p["phase"] == "settled" {
            assert_eq!(p["reconcile_id"], 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("latest never settled");
}

#[test]
fn a_settled_attempt_reports_after_the_in_memory_cache_is_lost() {
    let room = Arc::new(MemoryPlanRoom::new());

    let f1 = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(Ok1))
        .with_retry_config(quiet_retry());
    let (id, selected) = f1.ingest(&manifest_bytes()).unwrap();
    let live = f1.progress_projection(id, 0).unwrap().unwrap();
    assert_eq!(live.phase, golemd::projection::PhaseView::Enacting);
    f1.run_reconcile(id, selected).unwrap();
    drop(f1);

    let f2 = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(Ok1))
        .with_retry_config(quiet_retry());
    let p = f2
        .progress_projection(id, 0)
        .unwrap()
        .expect("the settled attempt is still projectable after restart");

    assert_eq!(p.phase, golemd::projection::PhaseView::Settled);
    let report = p
        .report
        .expect("a settled attempt always yields a report, rebuilt from the WAL on cache miss");
    assert_eq!(report.outcome, golemd::report::TopOutcome::Settled);
    assert_eq!(report.units.len(), 1);
    assert_eq!(report.units[0].unit_path, vec!["h1".to_string()]);
    assert_eq!(report.units[0].glyphs[0].glyph_key, "apt:nginx");
}

#[test]
fn a_panic_in_the_reconcile_is_contained_and_the_daemon_keeps_serving() {
    use golemd::planroom::PlanRoom;

    let room = Arc::new(MemoryPlanRoom::new());
    let reconciler = golemd::reconciler::PanicCatching::new(PanicOn {
        key: "apt:nginx".into(),
    });
    let f = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(reconciler))
        .with_retry_config(quiet_retry());

    let (id, selected) = f.ingest(&manifest_bytes()).unwrap();
    f.run_reconcile_guarded(id, selected);

    let attempt = room.latest_attempt().unwrap().unwrap();
    assert!(
        attempt.phase.is_settled(),
        "a panicking reconcile ends the attempt terminally, not wedged unsettled: {:?}",
        attempt.phase
    );

    let p = f
        .progress_projection(id, 0)
        .unwrap()
        .expect("the panicked attempt is still projectable");
    assert!(
        matches!(
            p.phase,
            golemd::projection::PhaseView::Settled | golemd::projection::PhaseView::RolledBack
        ),
        "the poll shows a terminal phase: {:?}",
        p.phase
    );
    let report = p.report.expect("a settled attempt always yields a report");
    assert!(
        matches!(
            report.outcome,
            golemd::report::TopOutcome::RolledBack | golemd::report::TopOutcome::Partial
        ),
        "the panicked glyph is reported as a fatal failure, its unit undone: {:?}",
        report.outcome
    );

    let (next_id, _selected) = f
        .ingest(&manifest_bytes())
        .expect("a subsequent apply is accepted, not permanently 409'd by a poisoned lock");
    assert_ne!(next_id, id, "the next apply opens a fresh attempt");
}

struct RefusalCase {
    case: &'static str,
    refusal: fn(usize) -> EnactError,
    class: &'static str,
    attempts: u32,
    message: &'static str,
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_each_way_an_apply_is_refused() {
    let cases = [
        RefusalCase {
            case: "a fatal failure",
            refusal: |_| EnactError::Fatal("dpkg lock is corrupt".into()),
            class: "fatal",
            attempts: 1,
            message: "dpkg lock is corrupt",
        },
        RefusalCase {
            case: "retries run out",
            refusal: |_| EnactError::Retryable("mirror timed out".into()),
            class: "retries-exhausted",
            attempts: 3,
            message: "mirror timed out",
        },
        RefusalCase {
            case: "a fatal failure after a retry",
            refusal: |call| match call {
                0 => EnactError::Retryable("mirror timed out".into()),
                _ => EnactError::Fatal("package is corrupt".into()),
            },
            class: "fatal",
            attempts: 1,
            message: "package is corrupt",
        },
    ];
    for RefusalCase {
        case,
        refusal,
        class,
        attempts,
        message,
    } in cases
    {
        let room = Arc::new(MemoryPlanRoom::new());
        let refuses = Refuses {
            refusal,
            calls: AtomicUsize::new(0),
        };

        let live = foreman_over(room.clone(), refuses)
            .with_retry_config(keep_on_exhaust(3))
            .apply_manifest(&manifest_bytes())
            .unwrap();

        let live = failed_units_json(&live);
        let failure = &live[0]["failures"][0];
        assert_eq!(failure["class"], class, "{case}");
        assert_eq!(failure["attempts"], attempts, "{case}");
        assert_eq!(failure["message"], message, "{case}");
        assert_eq!(
            failed_units_json(&rebuilt_latest_report(room)),
            live,
            "{case}"
        );
    }
}

struct RefusesToRemove;
impl Reconciler for RefusesToRemove {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        Ok1.apply(glyph, cid)
    }
    fn reverse(&self, _o: &Outcome) -> EnactResult<()> {
        Err(EnactError::Fatal("apt-get remove refused".into()))
    }
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_failed_removal() {
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), RefusesToRemove).with_retry_config(keep_on_exhaust(1));
    f.apply_manifest(&manifest_bytes()).unwrap();

    let live = f
        .apply_manifest(&manifest_bytes_of(leaf("h1", vec![])))
        .unwrap();

    let live = failed_units_json(&live);
    assert_eq!(live[0]["failures"][0]["phase"], "reverse");
    assert_eq!(failed_units_json(&rebuilt_latest_report(room)), live);
}

const APP_QUADLET: &str = "/etc/containers/systemd/app.container";
const WEB_QUADLET: &str = "/etc/containers/systemd/web.container";

fn app_running(image: &str) -> Vec<u8> {
    manifest_bytes_of(leaf(
        "h1",
        vec![file(APP_QUADLET, image), service("app.service")],
    ))
}

fn web_without_its_service(image: &str) -> Vec<u8> {
    manifest_bytes_of(leaf("h1", vec![file(WEB_QUADLET, image), apt("curl")]))
}

struct FailedServiceCase {
    case: &'static str,
    before: Vec<u8>,
    after: Vec<u8>,
    failing: fn(&ContainerHost),
    glyph_key: &'static str,
    class: &'static str,
    attempts: u32,
    message: &'static str,
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_each_failed_restart_or_start() {
    let cases = [
        FailedServiceCase {
            case: "an in-unit restart",
            before: app_running("Image=reg/app:1.4.2"),
            after: app_running("Image=reg/app:1.4.3"),
            failing: |rec| rec.fail_restart_of("app.service", "1.4.3"),
            glyph_key: "restart:app.service",
            class: "retries-exhausted",
            attempts: 2,
            message: "app.service failed to restart",
        },
        FailedServiceCase {
            case: "an end-of-apply restart",
            before: web_without_its_service("Image=reg/web:3.1.0"),
            after: web_without_its_service("Image=reg/web:3.2.0"),
            failing: |rec| rec.fail_restart_of("web.service", "3.2.0"),
            glyph_key: "restart:web.service",
            class: "fatal",
            attempts: 1,
            message: "web.service failed to restart",
        },
        FailedServiceCase {
            case: "a start",
            before: app_running("Image=reg/app:1.4.2"),
            after: app_running("Image=reg/app:1.4.2"),
            failing: |rec| rec.fail_start_of("app.service", "1.4.2"),
            glyph_key: "systemd:app.service",
            class: "retries-exhausted",
            attempts: 2,
            message: "app.service failed to start",
        },
    ];
    for FailedServiceCase {
        case,
        before,
        after,
        failing,
        glyph_key,
        class,
        attempts,
        message,
    } in cases
    {
        let room = Arc::new(MemoryPlanRoom::new());
        let rec = ContainerHost::new();
        let f = foreman_over(room.clone(), rec.clone()).with_retry_config(keep_on_exhaust(2));
        f.apply_manifest(&before).unwrap();
        failing(&rec);

        let live = failed_units_json(&f.apply_manifest(&after).unwrap());

        let failure = live
            .iter()
            .flat_map(|unit| unit["failures"].as_array().unwrap())
            .find(|failure| failure["glyph_key"] == glyph_key)
            .unwrap_or_else(|| panic!("{case}: no failure for {glyph_key} in {live:?}"));
        assert_eq!(failure["class"], class, "{case}");
        assert_eq!(failure["attempts"], attempts, "{case}");
        assert!(
            failure["message"].as_str().unwrap().contains(message),
            "{case}: {}",
            failure["message"]
        );
        assert_eq!(
            failed_units_json(&rebuilt_latest_report(room)),
            live,
            "{case}"
        );
    }
}

#[test]
fn a_rebuilt_report_keeps_the_class_reason_and_attempts_of_a_failed_restart_onto_the_restored_config(
) {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let f = foreman_over(room.clone(), rec.clone());
    f.apply_manifest(&app_running("Image=reg/app:1.4.2"))
        .unwrap();
    rec.fail_restart_of("app.service", "Image=reg/app");

    let live = f
        .apply_manifest(&app_running("Image=reg/app:1.4.3"))
        .unwrap();

    let restored = |report: &golemd::report::ReconcileReport| {
        failed_units_json(report)
            .iter()
            .flat_map(|unit| unit["failures"].as_array().unwrap().clone())
            .filter(|failure| failure["glyph_key"] == "restart-restored:app.service")
            .map(|failure| {
                (
                    failure["class"].clone(),
                    failure["attempts"].clone(),
                    failure["message"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let live_restored = restored(&live);
    assert_eq!(live_restored.len(), 1);
    assert!(live_restored[0]
        .2
        .as_str()
        .unwrap()
        .contains("could not restart app.service onto the restored config"));
    assert_eq!(
        failed_units_json(&rebuilt_latest_report(room)),
        failed_units_json(&live)
    );
}
