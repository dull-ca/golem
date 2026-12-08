use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use golemd::foreman::Foreman;
use golemd::planroom::{MemoryPlanRoom, PlanRoom, SqlitePlanRoom};
use golemd::testing::{fleet_keyring, foreman_over, sealed, FakeRegistry, MemoryHost};
use golemd::{http, pushes::PushRejected};
use scroll_format::testing::{apt, branch, file, image_tag_from, leaf, manifest_bytes, pushed_by};
use scroll_format::{Chunk, Glyph, Scroll, Secret, TagSource, Text};

const HOOK: &str = "app-release";
const HOOK_TOKEN: &str = "hook-secret-7f3a";
const FLEET_TOKEN: &str = "fleet-secret-91bc";
const APP_QUADLET: &str = "/etc/containers/systemd/app.container";
const API_QUADLET: &str = "/etc/containers/systemd/api.container";
const WEB_QUADLET: &str = "/etc/containers/systemd/web.container";

fn quadlet(path: &str, image: &str, range: &str, source: TagSource) -> Glyph {
    file(
        path,
        Text::composed(vec![
            Chunk::Lit(format!("Image={image}:")),
            image_tag_from(image, range, source),
        ]),
    )
}

fn app_unit(token: Secret) -> Scroll {
    leaf(
        "app",
        vec![quadlet(
            APP_QUADLET,
            "reg/app",
            "^1.4",
            pushed_by(HOOK, token),
        )],
    )
}

fn api_unit(range: &str, token: Secret) -> Scroll {
    leaf(
        "api",
        vec![quadlet(
            API_QUADLET,
            "reg/api",
            range,
            pushed_by(HOOK, token),
        )],
    )
}

fn web_unit() -> Scroll {
    leaf(
        "web",
        vec![quadlet(WEB_QUADLET, "reg/web", "^3", TagSource::Registry)],
    )
}

fn fleet(units: Vec<Scroll>) -> Vec<u8> {
    manifest_bytes(branch("h1", units))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

struct Golemd {
    foreman: Arc<Foreman>,
    room: Arc<MemoryPlanRoom>,
    host: Arc<MemoryHost>,
    registry: FakeRegistry,
}

impl Golemd {
    fn running(units: Vec<Scroll>) -> Golemd {
        let registry = FakeRegistry::new();
        registry.publish("reg/app", &["v1.4.1", "v1.4.2", "2.0.0", "latest"]);
        registry.publish("reg/api", &["v1.4.1", "v1.4.2"]);
        registry.publish("reg/web", &["3.0.0"]);
        let room = Arc::new(MemoryPlanRoom::new());
        let host = MemoryHost::new();
        let foreman = Arc::new(
            foreman_over(room.clone(), host.clone())
                .with_tag_lister(Box::new(registry.clone()))
                .with_keyring(fleet_keyring()),
        );
        foreman.apply_manifest(&fleet(units)).unwrap();
        Golemd {
            foreman,
            room,
            host,
            registry,
        }
    }

    fn tick(&self) -> Option<u64> {
        self.foreman.poll_tick(&Instant::now).unwrap()
    }

    fn restarted(&self) -> Foreman {
        foreman_over(self.room.clone(), self.host.clone())
            .with_tag_lister(Box::new(self.registry.clone()))
    }

    fn app_file(&self) -> Option<String> {
        self.host.file(APP_QUADLET)
    }
}

struct Daemon {
    base: String,
    golemd: Golemd,
}

impl Deref for Daemon {
    type Target = Golemd;

    fn deref(&self) -> &Golemd {
        &self.golemd
    }
}

impl Daemon {
    async fn serving(units: Vec<Scroll>, fleet_token: Option<&str>) -> Daemon {
        let golemd = Golemd::running(units);
        let app = http::router(http::AppState {
            foreman: golemd.foreman.clone(),
            required_token: fleet_token.map(|t| Arc::new(t.to_string())),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Daemon {
            base: format!("http://{addr}"),
            golemd,
        }
    }

    async fn standard() -> Daemon {
        Daemon::serving(vec![app_unit(sealed(HOOK_TOKEN)), web_unit()], None).await
    }

    async fn push(&self, hook: &str, token: Option<&str>, body: &str) -> reqwest::Response {
        let request = reqwest::Client::new()
            .post(format!("{}/pushes/{hook}", self.base))
            .header("content-type", "application/json")
            .body(body.to_string());
        let request = match token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        };
        request.send().await.unwrap()
    }

    async fn push_version(&self, version: &str) -> reqwest::Response {
        self.push(HOOK, Some(HOOK_TOKEN), &version_body(version))
            .await
    }

    fn assert_push_had_no_effect(&self) {
        assert_eq!(self.room.recorded_push(HOOK).unwrap(), None);
        assert_eq!(self.tick(), None);
        assert_eq!(self.app_file().as_deref(), Some("Image=reg/app:v1.4.2"));
    }
}

fn version_body(version: &str) -> String {
    format!(r#"{{"version":"{version}"}}"#)
}

#[tokio::test]
async fn a_valid_push_deploys_the_version_on_the_next_tick() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.app_file().as_deref(), Some("Image=reg/app:v1.4.2"));

    let response = daemon.push_version("v1.4.1").await;

    assert_eq!(response.status().as_u16(), 202);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["units"], serde_json::json!([unit_path("app")]));
    assert_eq!(
        daemon.room.recorded_push(HOOK).unwrap().unwrap().version,
        "v1.4.1"
    );
    assert!(daemon.tick().is_some());
    assert_eq!(daemon.app_file().as_deref(), Some("Image=reg/app:v1.4.1"));
}

#[tokio::test]
async fn a_refused_push_answers_why_and_has_no_effect() {
    let daemon = Daemon::standard().await;

    for (hook, token, version, refused_with) in [
        ("web-release", Some(HOOK_TOKEN), "1.4.1", 404),
        (HOOK, Some("hook-secret-7f3b"), "1.4.1", 401),
        (HOOK, Some(""), "1.4.1", 401),
        (HOOK, None, "1.4.1", 401),
        (HOOK, Some(HOOK_TOKEN), "2.0.0", 422),
        (HOOK, Some(HOOK_TOKEN), "latest", 422),
        (HOOK, Some(HOOK_TOKEN), "1.4", 422),
        (HOOK, Some(HOOK_TOKEN), "", 422),
        (HOOK, Some(HOOK_TOKEN), "1.4.7", 422),
    ] {
        let response = daemon.push(hook, token, &version_body(version)).await;

        let status = response.status().as_u16();
        let body = response.text().await.unwrap();
        assert_eq!(status, refused_with, "{hook} {token:?} {version}");
        for never_echoed in [HOOK_TOKEN, "hook-secret-7f3b", "web-release"] {
            assert!(!body.contains(never_echoed), "{body}");
        }
    }
    daemon.assert_push_had_no_effect();
}

#[tokio::test]
async fn a_push_during_a_registry_outage_is_recorded_and_deployed_when_the_registry_returns() {
    let daemon = Daemon::standard().await;
    daemon.registry.go_dark("reg/app");

    let response = daemon.push_version("1.4.1").await;

    assert_eq!(response.status().as_u16(), 202);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["units"], serde_json::json!([unit_path("app")]));
    assert_eq!(
        daemon.room.recorded_push(HOOK).unwrap().unwrap().version,
        "1.4.1"
    );
    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.app_file().as_deref(), Some("Image=reg/app:v1.4.2"));
    daemon.registry.come_back("reg/app");
    daemon.registry.forget_listings();
    assert_eq!(daemon.tick(), None);
    assert!(daemon.registry.listed().is_empty());

    assert!(daemon.tick().is_some());
    assert_eq!(daemon.app_file().as_deref(), Some("Image=reg/app:v1.4.1"));
    assert_eq!(daemon.tick(), None);
}

#[tokio::test]
async fn a_pushed_tag_an_answering_registry_does_not_list_is_not_retried_every_tick() {
    let daemon = Daemon::standard().await;
    daemon.registry.go_dark("reg/app");
    assert_eq!(daemon.push_version("1.4.9").await.status().as_u16(), 202);
    daemon.registry.come_back("reg/app");
    assert_eq!(daemon.tick(), None);
    daemon.registry.forget_listings();

    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.tick(), None);

    assert!(daemon.registry.listed().is_empty());
}

#[tokio::test]
async fn a_push_accepted_before_a_restart_is_deployed_on_the_first_tick_after_it() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);

    let restarted = daemon.restarted();

    assert!(restarted.poll_tick(&Instant::now).unwrap().is_some());
    assert_eq!(daemon.app_file().as_deref(), Some("Image=reg/app:v1.4.1"));
    assert_eq!(restarted.poll_tick(&Instant::now).unwrap(), None);
}

#[test]
fn a_restart_does_not_request_a_unit_whose_recorded_push_is_out_of_range() {
    let golemd = Golemd::running(vec![app_unit(sealed(HOOK_TOKEN)), web_unit()]);
    golemd
        .room
        .record_push(HOOK, "2.0.0", chrono::Utc::now())
        .unwrap();
    golemd.registry.forget_listings();

    let restarted = golemd.restarted();

    assert_eq!(restarted.poll_tick(&Instant::now).unwrap(), None);
    assert!(golemd.registry.listed().is_empty());
}

#[test]
fn a_restart_requests_only_the_units_whose_image_has_not_deployed_the_push() {
    let golemd = Golemd::running(vec![
        app_unit(sealed(HOOK_TOKEN)),
        api_unit("^1.4", sealed(HOOK_TOKEN)),
    ]);
    golemd
        .room
        .record_push(HOOK, "1.4.1", chrono::Utc::now())
        .unwrap();
    golemd
        .room
        .mark_push_deployed(HOOK, "reg/app", "1.4.1", "v1.4.1")
        .unwrap();
    golemd.registry.forget_listings();

    let restarted = golemd.restarted();

    assert!(restarted.poll_tick(&Instant::now).unwrap().is_some());
    assert_eq!(golemd.registry.listed(), ["reg/api"]);
    assert_eq!(
        golemd.host.file(API_QUADLET).as_deref(),
        Some("Image=reg/api:v1.4.1")
    );
    assert_eq!(golemd.app_file().as_deref(), Some("Image=reg/app:v1.4.2"));
}

fn app_unit_with_environment(environment: &str) -> Scroll {
    leaf(
        "app",
        vec![file(
            APP_QUADLET,
            Text::composed(vec![
                Chunk::Lit(format!("Environment={environment}\nImage=reg/app:")),
                image_tag_from("reg/app", "^1.4", pushed_by(HOOK, sealed(HOOK_TOKEN))),
            ]),
        )],
    )
}

#[tokio::test]
async fn each_image_keeps_its_own_spelling_of_a_deployed_push() {
    let daemon = Daemon::serving(
        vec![
            app_unit(sealed(HOOK_TOKEN)),
            api_unit("^1.4", sealed(HOOK_TOKEN)),
        ],
        None,
    )
    .await;
    daemon.registry.publish("reg/app", &["v1.4.3"]);
    daemon.registry.publish("reg/api", &["1.4.3"]);
    assert_eq!(daemon.push_version("1.4.3").await.status().as_u16(), 202);
    assert!(daemon.tick().is_some());
    daemon.registry.retire("reg/app", "v1.4.3");
    daemon.registry.retire("reg/api", "1.4.3");

    let report = daemon
        .foreman
        .apply_manifest(&fleet(vec![
            app_unit_with_environment("MODE=quiet"),
            api_unit("^1.4", sealed(HOOK_TOKEN)),
        ]))
        .unwrap();

    assert!(
        report.units.iter().all(|unit| unit.failures.is_empty()),
        "{report:?}"
    );
    assert_eq!(
        daemon.app_file().as_deref(),
        Some("Environment=MODE=quiet\nImage=reg/app:v1.4.3")
    );
    assert_eq!(
        daemon.host.file(API_QUADLET).as_deref(),
        Some("Image=reg/api:1.4.3")
    );
}

#[test]
fn a_push_lists_each_image_once_however_many_holes_use_it() {
    let canary = leaf(
        "app-canary",
        vec![quadlet(
            "/etc/containers/systemd/app-canary.container",
            "reg/app",
            "^1.4",
            pushed_by(HOOK, sealed(HOOK_TOKEN)),
        )],
    );
    let golemd = Golemd::running(vec![app_unit(sealed(HOOK_TOKEN)), canary]);
    golemd.registry.forget_listings();

    golemd
        .foreman
        .accept_push(HOOK, HOOK_TOKEN, "1.4.1")
        .unwrap();

    assert_eq!(golemd.registry.listed(), ["reg/app"]);
}

#[tokio::test]
async fn an_apply_resets_the_held_retry_backoff() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    daemon.registry.go_dark("reg/app");
    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.tick(), None);
    daemon
        .foreman
        .apply_manifest(&fleet(vec![app_unit(sealed(HOOK_TOKEN)), web_unit()]))
        .unwrap();
    daemon.registry.forget_listings();

    assert_eq!(daemon.tick(), None);

    assert_eq!(daemon.registry.listed(), ["reg/app"]);
}

#[tokio::test]
async fn a_poll_report_says_the_tag_came_from_a_push() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);

    let polled = daemon.tick().unwrap();

    let report = daemon
        .foreman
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
            "tag": "v1.4.1",
            "pushed": { "hook": HOOK, "recorded": "1.4.1", "used_recorded": true },
        }])
    );
}

#[tokio::test]
async fn a_malformed_body_is_400_and_an_oversized_one_is_413() {
    let daemon = Daemon::standard().await;

    for body in [
        "",
        "1.4.1",
        r#"{"version":1}"#,
        r#"{"tag":"1.4.1"}"#,
        r#"{"version":"1.4.1","extra":true}"#,
    ] {
        let response = daemon.push(HOOK, Some(HOOK_TOKEN), body).await;
        assert_eq!(response.status().as_u16(), 400, "{body}");
    }
    let oversized = format!(r#"{{"version":"1.4.1","pad":"{}"}}"#, "x".repeat(5000));
    let response = daemon.push(HOOK, Some(HOOK_TOKEN), &oversized).await;
    assert_eq!(response.status().as_u16(), 413);
    daemon.assert_push_had_no_effect();
}

#[tokio::test]
async fn a_hook_in_several_holes_must_satisfy_every_range() {
    let daemon = Daemon::serving(
        vec![
            app_unit(sealed(HOOK_TOKEN)),
            api_unit("~1.4.2", sealed(HOOK_TOKEN)),
            web_unit(),
        ],
        None,
    )
    .await;

    let narrower = daemon.push_version("1.4.1").await;
    assert_eq!(narrower.status().as_u16(), 422);
    assert_eq!(daemon.room.recorded_push(HOOK).unwrap(), None);

    let both = daemon.push_version("1.4.2").await;
    assert_eq!(both.status().as_u16(), 202);
    let body: serde_json::Value = both.json().await.unwrap();
    assert_eq!(
        body["units"],
        serde_json::json!([unit_path("app"), unit_path("api")])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_during_a_reconcile_is_deployed_after_it() {
    let daemon = Daemon::standard().await;
    let (entered, release) = daemon.host.hold_the_next_package();
    let reconciling = {
        let foreman = daemon.foreman.clone();
        let next = fleet(vec![
            app_unit(sealed(HOOK_TOKEN)),
            web_unit(),
            leaf("tools", vec![apt("jq")]),
        ]);
        std::thread::spawn(move || foreman.apply_manifest(&next).unwrap())
    };
    entered.recv_timeout(Duration::from_secs(10)).unwrap();

    let response = tokio::time::timeout(Duration::from_secs(10), daemon.push_version("1.4.1"))
        .await
        .expect("a push must not wait for the reconcile");
    assert_eq!(response.status().as_u16(), 202);
    let foreman = daemon.foreman.clone();
    let during = tokio::task::spawn_blocking(move || foreman.poll_tick(&Instant::now))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(during, None);

    release.send(()).unwrap();
    reconciling.join().unwrap();
    assert_eq!(daemon.app_file().as_deref(), Some("Image=reg/app:v1.4.2"));
    assert!(daemon.tick().is_some());
    assert_eq!(daemon.app_file().as_deref(), Some("Image=reg/app:v1.4.1"));
}

#[tokio::test]
async fn the_push_route_takes_the_hook_token_not_the_fleet_token_and_every_other_route_still_does()
{
    let daemon = Daemon::serving(
        vec![app_unit(sealed(HOOK_TOKEN)), web_unit()],
        Some(FLEET_TOKEN),
    )
    .await;
    let client = reqwest::Client::new();

    let with_the_fleet_token = daemon
        .push(HOOK, Some(FLEET_TOKEN), &version_body("1.4.1"))
        .await;
    assert_eq!(with_the_fleet_token.status().as_u16(), 401);
    assert_eq!(daemon.room.recorded_push(HOOK).unwrap(), None);
    let pushed = daemon.push_version("1.4.1").await;
    assert_eq!(pushed.status().as_u16(), 202);

    for (method, path) in [
        (reqwest::Method::GET, "/status"),
        (reqwest::Method::GET, "/state"),
        (reqwest::Method::GET, "/revisions"),
        (reqwest::Method::GET, "/reconciles/latest"),
        (reqwest::Method::POST, "/manifest"),
        (reqwest::Method::POST, "/plan"),
    ] {
        for token in [None, Some(HOOK_TOKEN)] {
            let request = client.request(method.clone(), format!("{}{path}", daemon.base));
            let request = match token {
                Some(token) => request.header("Authorization", format!("Bearer {token}")),
                None => request,
            };
            let response = request.send().await.unwrap();
            assert_eq!(response.status().as_u16(), 401, "{method} {path} {token:?}");
        }
    }
    let with_fleet_token = client
        .get(format!("{}/status", daemon.base))
        .header("Authorization", format!("Bearer {FLEET_TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(with_fleet_token.status().as_u16(), 200);
}

fn keep_every_debug_callsite_enabled() {
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        let _ = tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(std::io::sink)
                .finish(),
        );
    });
}

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLog {
    fn warnings(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("WARN"))
            .map(str::to_string)
            .collect()
    }

    fn during<T>(&self, f: impl FnOnce() -> T) -> T {
        keep_every_debug_callsite_enabled();
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, f)
    }
}

#[test]
fn a_hook_whose_token_is_a_host_side_reference_refuses_every_push_and_warns_once_per_manifest() {
    let reference = Secret::Reference {
        provider: "dotenv".to_string(),
        key: "APP_HOOK".to_string(),
    };
    let golemd = Golemd::running(vec![app_unit(reference.clone())]);
    let log = CapturedLog::default();

    log.during(|| {
        for token in ["APP_HOOK", "", HOOK_TOKEN] {
            assert_eq!(
                golemd.foreman.accept_push(HOOK, token, "1.4.1"),
                Err(PushRejected::BadToken),
                "{token}"
            );
        }
    });
    assert_eq!(log.warnings().len(), 1, "{:?}", log.warnings());
    assert!(!log.warnings()[0].contains(HOOK_TOKEN));

    golemd
        .foreman
        .apply_manifest(&fleet(vec![app_unit(reference), web_unit()]))
        .unwrap();
    log.during(|| {
        assert_eq!(
            golemd.foreman.accept_push(HOOK, HOOK_TOKEN, "1.4.1"),
            Err(PushRejected::BadToken)
        );
    });
    assert_eq!(log.warnings().len(), 2, "{:?}", log.warnings());
}

#[test]
fn a_hook_sealed_with_different_tokens_is_refused() {
    let golemd = Golemd::running(vec![
        app_unit(sealed(HOOK_TOKEN)),
        api_unit("^1.4", sealed("another-hook-secret")),
    ]);

    for token in [HOOK_TOKEN, "another-hook-secret"] {
        assert_eq!(
            golemd.foreman.accept_push(HOOK, token, "1.4.1"),
            Err(PushRejected::BadToken),
            "{token}"
        );
    }
}

#[test]
fn a_deployed_push_that_cannot_be_marked_still_settles_and_warns() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.1", "v1.4.2"]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("planroom.db");
    let room = Arc::new(SqlitePlanRoom::open(&path).unwrap());
    room.record_push(HOOK, "1.4.1", chrono::Utc::now()).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER disk_is_full BEFORE INSERT ON deployed_pushes
             BEGIN SELECT RAISE(FAIL, 'planroom disk is full'); END;",
        )
        .unwrap();
    let host = MemoryHost::new();
    let foreman = Foreman::new("h1".into(), Box::new(room), Box::new(host.clone()))
        .with_tag_lister(Box::new(registry))
        .with_keyring(fleet_keyring());
    let log = CapturedLog::default();

    let applied = log.during(|| foreman.apply_manifest(&fleet(vec![app_unit(sealed(HOOK_TOKEN))])));

    let report = applied.unwrap();
    assert!(
        report.units.iter().all(|unit| unit.failures.is_empty()),
        "{report:?}"
    );
    assert_eq!(
        host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for needle in [HOOK, "1.4.1", "planroom disk is full"] {
        assert!(warnings[0].contains(needle), "{}", warnings[0]);
    }
}
