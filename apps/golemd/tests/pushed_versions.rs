use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::foreman::Foreman;
use golemd::image_tags::{TagError, TagLister};
use golemd::journal::{GlyphOp, Inverse, Outcome};
use golemd::observe::{Observation, Observations};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{inverse_of, EnactError, EnactResult, Reconciler};
use golemd::secrets::Keyring;
use golemd::{http, pushes::PushRejected};
use scroll_format::{
    Chunk, ContentId, Contents, Entry, FleetKey, Glyph, HostValue, Manifest, Perms, Scroll, Secret,
    TagSource, Text,
};

const FLEET_KEY: &str = "00112233445566778899aabbccddeeff\
                         00112233445566778899aabbccddeeff\
                         ffeeddccbbaa99887766554433221100\
                         ffeeddccbbaa99887766554433221100";

const HOOK: &str = "app-release";
const HOOK_TOKEN: &str = "hook-secret-7f3a";
const FLEET_TOKEN: &str = "fleet-secret-91bc";
const APP_QUADLET: &str = "/etc/containers/systemd/app.container";
const API_QUADLET: &str = "/etc/containers/systemd/api.container";
const WEB_QUADLET: &str = "/etc/containers/systemd/web.container";

#[derive(Default)]
struct Registry {
    tags: Mutex<BTreeMap<String, Vec<String>>>,
    unreachable: AtomicBool,
    listings: AtomicUsize,
}

impl Registry {
    fn publish(&self, image: &str, tags: &[&str]) {
        self.tags
            .lock()
            .unwrap()
            .entry(image.to_string())
            .or_default()
            .extend(tags.iter().map(|tag| tag.to_string()));
    }

    fn retire(&self, image: &str, tag: &str) {
        if let Some(tags) = self.tags.lock().unwrap().get_mut(image) {
            tags.retain(|listed| listed != tag);
        }
    }

    fn listings(&self) -> usize {
        self.listings.load(Ordering::SeqCst)
    }

    fn go_dark(&self) {
        self.unreachable.store(true, Ordering::SeqCst);
    }

    fn come_back(&self) {
        self.unreachable.store(false, Ordering::SeqCst);
    }
}

struct SharedRegistry(Arc<Registry>);

impl TagLister for SharedRegistry {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        self.0.listings.fetch_add(1, Ordering::SeqCst);
        if self.0.unreachable.load(Ordering::SeqCst) {
            return Err(TagError::SkopeoFailed {
                image: image.to_string(),
                detail: "registry unreachable".to_string(),
            });
        }
        Ok(self
            .0
            .tags
            .lock()
            .unwrap()
            .get(image)
            .cloned()
            .unwrap_or_default())
    }
}

struct HeldPackage {
    entered: Sender<()>,
    release: Receiver<()>,
}

#[derive(Default)]
struct ContainerHost {
    files: Mutex<BTreeMap<String, String>>,
    held_package: Mutex<Option<HeldPackage>>,
}

impl ContainerHost {
    fn file(&self, path: &str) -> Option<String> {
        self.files.lock().unwrap().get(path).cloned()
    }

    fn hold_the_next_package(&self) -> (Receiver<()>, Sender<()>) {
        let (entered, entered_rx) = channel();
        let (release_tx, release) = channel();
        *self.held_package.lock().unwrap() = Some(HeldPackage { entered, release });
        (entered_rx, release_tx)
    }
}

impl Reconciler for ContainerHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let (inverse, changed) = match glyph {
            Glyph::Filesystem {
                path,
                entry: Entry::File { contents, perms },
            } => {
                let written = contents
                    .plain()
                    .ok_or_else(|| EnactError::Fatal(format!("unresolved contents for {path}")))?
                    .to_string();
                let prior = self
                    .files
                    .lock()
                    .unwrap()
                    .insert(path.clone(), written.clone());
                let changed = prior.as_deref() != Some(written.as_str());
                let inverse = match prior {
                    Some(p) => Inverse::RestoreFile {
                        path: path.clone(),
                        contents: p.into(),
                        perms: perms.clone(),
                    },
                    None => Inverse::DeleteFile { path: path.clone() },
                };
                (inverse, changed)
            }
            Glyph::AptPackage { .. } => {
                let held = self.held_package.lock().unwrap().take();
                if let Some(held) = held {
                    held.entered.send(()).unwrap();
                    held.release.recv().unwrap();
                }
                (inverse_of(glyph), true)
            }
            _ => (inverse_of(glyph), true),
        };
        Ok(Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse,
            changed,
        })
    }

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        match &outcome.inverse {
            Inverse::RestoreFile { path, contents, .. } => {
                self.files
                    .lock()
                    .unwrap()
                    .insert(path.clone(), contents.to_string());
            }
            Inverse::DeleteFile { path } => {
                self.files.lock().unwrap().remove(path);
            }
            _ => {}
        }
        Ok(())
    }

    fn observe(&self, ops: &[GlyphOp]) -> Observations {
        let mut observations = Observations::default();
        for op in ops {
            let observation = match op.glyph() {
                Glyph::Filesystem {
                    path,
                    entry: Entry::File { contents, .. },
                } if self.file(path).as_deref() != contents.plain() => Observation::Divergent,
                _ => Observation::Realized,
            };
            observations.record(op.key(), observation);
        }
        observations
    }
}

fn fleet_key() -> FleetKey {
    FleetKey::from_hex(FLEET_KEY).unwrap()
}

fn sealed(token: &str) -> Secret {
    fleet_key().seal(token.as_bytes()).unwrap()
}

fn quadlet(path: &str, image: &str, range: &str, source: TagSource) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::composed(vec![
                Chunk::Lit(format!("Image={image}:")),
                Chunk::Resolve(HostValue::ImageTag {
                    image: image.to_string(),
                    range: range.to_string(),
                    source,
                }),
            ]),
            perms: Perms {
                mode: 0o644,
                owner: None,
                group: None,
            },
        },
    }
}

fn pushed_by(hook: &str, token: Secret) -> TagSource {
    TagSource::Pushed {
        hook: hook.to_string(),
        token,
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

fn manifest(units: Vec<Scroll>) -> Vec<u8> {
    let host = Scroll {
        name: "h1".to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Groups(units),
    };
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![host], "test"))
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

fn web_unit() -> Scroll {
    leaf(
        "web",
        vec![quadlet(WEB_QUADLET, "reg/web", "^3", TagSource::Registry)],
    )
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

struct Daemon {
    base: String,
    foreman: Arc<Foreman>,
    room: Arc<MemoryPlanRoom>,
    host: Arc<ContainerHost>,
    registry: Arc<Registry>,
    _key_dir: tempfile::TempDir,
}

impl Daemon {
    async fn serving(units: Vec<Scroll>, fleet_token: Option<&str>) -> Daemon {
        let registry = Arc::new(Registry::default());
        registry.publish("reg/app", &["v1.4.1", "v1.4.2", "2.0.0", "latest"]);
        registry.publish("reg/api", &["v1.4.1", "v1.4.2"]);
        registry.publish("reg/web", &["3.0.0"]);
        let key_dir = tempfile::tempdir().unwrap();
        let key_file = key_dir.path().join("fleet.key");
        std::fs::write(&key_file, FLEET_KEY).unwrap();
        let room = Arc::new(MemoryPlanRoom::new());
        let host = Arc::new(ContainerHost::default());
        let foreman = Arc::new(
            Foreman::new("h1".into(), Box::new(room.clone()), Box::new(host.clone()))
                .with_retry_config(RetryConfig {
                    max_attempts: 1,
                    base_delay_ms: 0,
                    on_exhaust: OnExhaustConfig::Rollback,
                    ..Default::default()
                })
                .with_tag_lister(Box::new(SharedRegistry(registry.clone())))
                .with_keyring(Keyring::from_key_file(&key_file).unwrap()),
        );
        foreman.apply_manifest(&manifest(units)).unwrap();
        let app = http::router(http::AppState {
            foreman: foreman.clone(),
            required_token: fleet_token.map(|t| Arc::new(t.to_string())),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Daemon {
            base: format!("http://{addr}"),
            foreman,
            room,
            host,
            registry,
            _key_dir: key_dir,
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
        self.push(
            HOOK,
            Some(HOOK_TOKEN),
            &format!(r#"{{"version":"{version}"}}"#),
        )
        .await
    }

    fn tick(&self) -> Option<u64> {
        self.foreman.poll_tick(&Instant::now).unwrap()
    }

    fn assert_nothing_recorded_or_queued(&self) {
        assert_eq!(self.room.pushed_version(HOOK).unwrap(), None);
        assert_eq!(self.tick(), None);
        assert_eq!(
            self.host.file(APP_QUADLET).as_deref(),
            Some("Image=reg/app:v1.4.2")
        );
    }
}

async fn status_and_text(response: reqwest::Response) -> (u16, String) {
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

#[tokio::test]
async fn a_valid_push_deploys_the_version_on_the_next_tick() {
    let daemon = Daemon::standard().await;
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );

    let response = daemon.push_version("1.4.1").await;

    assert_eq!(response.status().as_u16(), 202);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["units"], serde_json::json!([unit_path("app")]));
    assert_eq!(
        daemon.room.pushed_version(HOOK).unwrap().as_deref(),
        Some("1.4.1")
    );
    assert!(daemon.tick().is_some());
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
}

#[tokio::test]
async fn unknown_hook_is_404() {
    let daemon = Daemon::standard().await;

    let (status, body) = status_and_text(
        daemon
            .push("web-release", Some(HOOK_TOKEN), r#"{"version":"1.4.1"}"#)
            .await,
    )
    .await;

    assert_eq!(status, 404);
    let typed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(typed["kind"], "not-found");
    assert!(!body.contains(HOOK_TOKEN), "{body}");
    assert!(!body.contains("web-release"), "{body}");
    daemon.assert_nothing_recorded_or_queued();
}

#[tokio::test]
async fn wrong_token_is_401() {
    let daemon = Daemon::standard().await;

    for token in [Some("hook-secret-7f3b"), Some(""), None] {
        let (status, body) =
            status_and_text(daemon.push(HOOK, token, r#"{"version":"1.4.1"}"#).await).await;
        assert_eq!(status, 401, "{token:?}");
        assert!(!body.contains(HOOK_TOKEN), "{body}");
        assert!(!body.contains("hook-secret-7f3b"), "{body}");
    }
    daemon.assert_nothing_recorded_or_queued();
}

#[tokio::test]
async fn the_fleet_token_is_not_accepted_as_a_hook_token() {
    let daemon = Daemon::serving(
        vec![app_unit(sealed(HOOK_TOKEN)), web_unit()],
        Some(FLEET_TOKEN),
    )
    .await;

    let response = daemon
        .push(HOOK, Some(FLEET_TOKEN), r#"{"version":"1.4.1"}"#)
        .await;

    assert_eq!(response.status().as_u16(), 401);
    daemon.assert_nothing_recorded_or_queued();
}

#[tokio::test]
async fn version_outside_range_is_422() {
    let daemon = Daemon::standard().await;

    for version in ["2.0.0", "latest", "1.4", ""] {
        let response = daemon.push_version(version).await;
        assert_eq!(response.status().as_u16(), 422, "{version}");
    }
    daemon.assert_nothing_recorded_or_queued();
}

#[tokio::test]
async fn version_not_in_registry_is_422() {
    let daemon = Daemon::standard().await;

    let response = daemon.push_version("1.4.7").await;

    assert_eq!(response.status().as_u16(), 422);
    daemon.assert_nothing_recorded_or_queued();
}

#[tokio::test]
async fn a_push_during_a_registry_outage_is_recorded_and_deployed_when_the_registry_returns() {
    let daemon = Daemon::standard().await;
    daemon.registry.go_dark();

    let response = daemon.push_version("1.4.1").await;

    assert_eq!(response.status().as_u16(), 202);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["units"], serde_json::json!([unit_path("app")]));
    assert_eq!(
        daemon.room.pushed_version(HOOK).unwrap().as_deref(),
        Some("1.4.1")
    );
    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.tick(), None);
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
    daemon.registry.come_back();
    let listings = daemon.registry.listings();
    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.registry.listings(), listings);

    assert!(daemon.tick().is_some());
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
    assert_eq!(daemon.tick(), None);
}

#[tokio::test]
async fn a_push_recorded_during_an_outage_for_a_tag_the_registry_never_lists_holds_the_unit() {
    let daemon = Daemon::standard().await;
    daemon.registry.go_dark();
    assert_eq!(daemon.push_version("1.4.9").await.status().as_u16(), 202);
    daemon.registry.come_back();

    assert_eq!(daemon.tick(), None);
    let live = daemon
        .foreman
        .apply_manifest(&manifest(vec![app_unit(sealed(HOOK_TOKEN)), web_unit()]))
        .unwrap();

    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
    let held_reasons = |report: &golemd::report::ReconcileReport| {
        report
            .units
            .iter()
            .filter(|unit| unit.unit_path == unit_path("app"))
            .flat_map(|unit| unit.failures.iter())
            .map(|failure| serde_json::to_value(failure).unwrap()["message"].clone())
            .collect::<Vec<_>>()
    };
    let live_reasons = held_reasons(&live);
    assert!(!live_reasons.is_empty());
    for reason in &live_reasons {
        let reason = reason.as_str().unwrap();
        assert!(
            reason.contains(HOOK) && reason.contains("1.4.9"),
            "{reason}"
        );
    }
    let stored: Vec<String> = daemon
        .room
        .wal_steps()
        .unwrap()
        .into_iter()
        .filter_map(|step| step.failure.map(|failure| failure.reason))
        .collect();
    assert!(!stored.is_empty());
    assert!(
        stored
            .iter()
            .all(|reason| reason.contains(HOOK) && reason.contains("1.4.9")),
        "{stored:?}"
    );
    let restarted = Foreman::new(
        "h1".into(),
        Box::new(daemon.room.clone()),
        Box::new(daemon.host.clone()),
    )
    .with_tag_lister(Box::new(SharedRegistry(daemon.registry.clone())));
    let reconcile_id = restarted.latest_reconcile_id().unwrap().unwrap();
    let rebuilt = restarted
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    assert_eq!(held_reasons(&rebuilt), live_reasons);
}

#[tokio::test]
async fn a_deployed_push_whose_tag_the_registry_later_drops_stays_quiet() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    assert!(daemon.tick().is_some());
    daemon.registry.retire("reg/app", "v1.4.1");
    let log = CapturedLog::default();

    daemon.foreman.request_units(vec![unit_path("app")]);
    assert_eq!(log.during(|| daemon.tick()), None);
    let steps_before_apply = daemon.room.wal_steps().unwrap().len();
    let report = log.during(|| {
        daemon
            .foreman
            .apply_manifest(&manifest(vec![app_unit(sealed(HOOK_TOKEN)), web_unit()]))
            .unwrap()
    });

    assert!(log.warnings().is_empty(), "{:?}", log.warnings());
    assert!(
        report.units.iter().all(|unit| unit.failures.is_empty()),
        "{report:?}"
    );
    assert!(daemon.room.wal_steps().unwrap()[steps_before_apply..]
        .iter()
        .all(|step| step.failure.is_none()));
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
}

fn app_unit_with_environment(token: Secret, environment: &str) -> Scroll {
    let Glyph::Filesystem {
        path,
        entry: Entry::File { contents, perms },
    } = quadlet(APP_QUADLET, "reg/app", "^1.4", pushed_by(HOOK, token))
    else {
        unreachable!("quadlet builds a file glyph")
    };
    let mut chunks = vec![Chunk::Lit(format!("Environment={environment}\n"))];
    chunks.extend(contents.chunks().cloned());
    leaf(
        "app",
        vec![Glyph::Filesystem {
            path,
            entry: Entry::File {
                contents: Text::composed(chunks),
                perms,
            },
        }],
    )
}

#[tokio::test]
async fn a_deployed_push_whose_tag_was_dropped_still_resolves_when_the_same_file_changes() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    assert!(daemon.tick().is_some());
    daemon.registry.retire("reg/app", "v1.4.1");

    let report = daemon
        .foreman
        .apply_manifest(&manifest(vec![
            app_unit_with_environment(sealed(HOOK_TOKEN), "MODE=quiet"),
            web_unit(),
        ]))
        .unwrap();

    assert!(
        report.units.iter().all(|unit| unit.failures.is_empty()),
        "{report:?}"
    );
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Environment=MODE=quiet\nImage=reg/app:v1.4.1")
    );
}

#[tokio::test]
async fn a_newer_push_the_registry_does_not_list_holds_even_when_an_older_push_was_deployed() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    assert!(daemon.tick().is_some());
    daemon.registry.go_dark();
    assert_eq!(daemon.push_version("1.4.9").await.status().as_u16(), 202);
    daemon.registry.come_back();

    let report = daemon
        .foreman
        .apply_manifest(&manifest(vec![app_unit(sealed(HOOK_TOKEN)), web_unit()]))
        .unwrap();

    let app = report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("app"))
        .unwrap();
    assert!(!app.failures.is_empty());
    for failure in &app.failures {
        let message = serde_json::to_value(failure).unwrap()["message"].clone();
        assert!(message.as_str().unwrap().contains("1.4.9"), "{message}");
    }
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
}

#[tokio::test]
async fn a_pushed_tag_an_answering_registry_does_not_list_is_not_retried_every_tick() {
    let daemon = Daemon::standard().await;
    daemon.registry.go_dark();
    assert_eq!(daemon.push_version("1.4.9").await.status().as_u16(), 202);
    daemon.registry.come_back();
    assert_eq!(daemon.tick(), None);
    let listings = daemon.registry.listings();

    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.tick(), None);

    assert_eq!(daemon.registry.listings(), listings);
}

#[tokio::test]
async fn a_unit_held_by_an_unreachable_registry_is_retried_every_tick() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    daemon.registry.go_dark();
    assert_eq!(daemon.tick(), None);
    let listings = daemon.registry.listings();

    assert_eq!(daemon.tick(), None);

    assert!(daemon.registry.listings() > listings);
}

#[tokio::test]
async fn a_push_accepted_before_a_restart_is_deployed_on_the_first_tick_after_it() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);

    let restarted = Foreman::new(
        "h1".into(),
        Box::new(daemon.room.clone()),
        Box::new(daemon.host.clone()),
    )
    .with_tag_lister(Box::new(SharedRegistry(daemon.registry.clone())));

    assert!(restarted.poll_tick(&Instant::now).unwrap().is_some());
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
    assert_eq!(restarted.poll_tick(&Instant::now).unwrap(), None);
}

fn restarted(daemon: &Daemon) -> Foreman {
    Foreman::new(
        "h1".into(),
        Box::new(daemon.room.clone()),
        Box::new(daemon.host.clone()),
    )
    .with_tag_lister(Box::new(SharedRegistry(daemon.registry.clone())))
}

#[tokio::test]
async fn a_restart_does_not_request_a_unit_whose_push_is_already_deployed() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    assert!(daemon.tick().is_some());
    let listings = daemon.registry.listings();

    let restarted = restarted(&daemon);

    assert_eq!(restarted.poll_tick(&Instant::now).unwrap(), None);
    assert_eq!(daemon.registry.listings(), listings);
}

#[tokio::test]
async fn a_restart_does_not_request_a_unit_whose_recorded_push_is_out_of_range() {
    let daemon = Daemon::standard().await;
    daemon
        .room
        .record_push(HOOK, "2.0.0", chrono::Utc::now())
        .unwrap();
    let listings = daemon.registry.listings();

    let restarted = restarted(&daemon);

    assert_eq!(restarted.poll_tick(&Instant::now).unwrap(), None);
    assert_eq!(daemon.registry.listings(), listings);
}

fn api_unit(token: Secret) -> Scroll {
    leaf(
        "api",
        vec![quadlet(
            API_QUADLET,
            "reg/api",
            "^1.4",
            pushed_by(HOOK, token),
        )],
    )
}

#[tokio::test]
async fn a_restart_requests_only_the_units_whose_image_has_not_deployed_the_push() {
    let daemon = Daemon::serving(
        vec![app_unit(sealed(HOOK_TOKEN)), api_unit(sealed(HOOK_TOKEN))],
        None,
    )
    .await;
    daemon
        .room
        .record_push(HOOK, "1.4.1", chrono::Utc::now())
        .unwrap();
    daemon
        .room
        .mark_push_deployed(HOOK, "reg/app", "1.4.1", "v1.4.1")
        .unwrap();
    let listings = daemon.registry.listings();

    let restarted = restarted(&daemon);

    assert!(restarted.poll_tick(&Instant::now).unwrap().is_some());
    assert_eq!(daemon.registry.listings(), listings + 1);
    assert_eq!(
        daemon.host.file(API_QUADLET).as_deref(),
        Some("Image=reg/api:v1.4.1")
    );
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[tokio::test]
async fn each_image_keeps_its_own_spelling_of_a_deployed_push() {
    let daemon = Daemon::serving(
        vec![app_unit(sealed(HOOK_TOKEN)), api_unit(sealed(HOOK_TOKEN))],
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
        .apply_manifest(&manifest(vec![
            app_unit_with_environment(sealed(HOOK_TOKEN), "MODE=quiet"),
            api_unit(sealed(HOOK_TOKEN)),
        ]))
        .unwrap();

    assert!(
        report.units.iter().all(|unit| unit.failures.is_empty()),
        "{report:?}"
    );
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Environment=MODE=quiet\nImage=reg/app:v1.4.3")
    );
    assert_eq!(
        daemon.host.file(API_QUADLET).as_deref(),
        Some("Image=reg/api:1.4.3")
    );
}

#[test]
fn a_push_lists_each_image_once_however_many_holes_use_it() {
    let second_app = leaf(
        "app-canary",
        vec![quadlet(
            "/etc/containers/systemd/app-canary.container",
            "reg/app",
            "^1.4",
            pushed_by(HOOK, sealed(HOOK_TOKEN)),
        )],
    );
    let keyed = keyed_foreman(vec![app_unit(sealed(HOOK_TOKEN)), second_app]);
    let listings = keyed.registry.listings();

    keyed
        .foreman
        .accept_push(HOOK, HOOK_TOKEN, "1.4.1")
        .unwrap();

    assert_eq!(keyed.registry.listings(), listings + 1);
}

#[tokio::test]
async fn an_apply_resets_the_held_retry_backoff() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    daemon.registry.go_dark();
    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.tick(), None);
    daemon
        .foreman
        .apply_manifest(&manifest(vec![app_unit(sealed(HOOK_TOKEN)), web_unit()]))
        .unwrap();
    let listings = daemon.registry.listings();

    assert_eq!(daemon.tick(), None);

    assert!(daemon.registry.listings() > listings);
}

#[tokio::test]
async fn a_push_held_by_a_registry_outage_stays_queued() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    daemon.registry.go_dark();

    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.tick(), None);
    daemon.registry.come_back();
    let listings = daemon.registry.listings();
    assert_eq!(daemon.tick(), None);
    assert_eq!(daemon.registry.listings(), listings);

    assert!(daemon.tick().is_some());
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
    assert_eq!(daemon.tick(), None);
}

#[tokio::test]
async fn a_poll_report_and_log_say_the_tag_came_from_a_push_and_never_carry_the_token() {
    let daemon = Daemon::standard().await;
    assert_eq!(daemon.push_version("1.4.1").await.status().as_u16(), 202);
    let log = CapturedLog::default();

    let polled = log.during(|| daemon.tick()).unwrap();

    let report = daemon
        .foreman
        .progress_projection(polled, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    let wire = serde_json::to_value(&report).unwrap();
    assert_eq!(
        wire["picks"],
        serde_json::json!([{
            "unit_path": ["h1", "app"],
            "image": "reg/app",
            "range": "^1.4",
            "tag": "v1.4.1",
            "pushed": { "hook": HOOK, "recorded": "1.4.1", "used_recorded": true },
        }])
    );
    let serialized = wire.to_string();
    assert!(!serialized.contains(HOOK_TOKEN), "{serialized}");
    assert!(!serialized.contains("token"), "{serialized}");
    let picked = log.lines_containing("poll picked image tag");
    assert_eq!(picked.len(), 1, "{picked:?}");
    assert!(
        picked[0].contains(&format!("hook=\"{HOOK}\"")),
        "{}",
        picked[0]
    );
    assert!(
        picked[0].contains("used_recorded_push=true"),
        "{}",
        picked[0]
    );
    assert!(!picked[0].contains(HOOK_TOKEN), "{}", picked[0]);
}

#[tokio::test]
async fn a_leading_v_is_accepted_either_side() {
    let daemon = Daemon::standard().await;

    let response = daemon.push_version("v1.4.1").await;

    assert_eq!(response.status().as_u16(), 202);
    assert!(daemon.tick().is_some());
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
}

#[tokio::test]
async fn rejected_pushes_record_nothing_and_queue_nothing() {
    let daemon = Daemon::standard().await;

    let rejected = [
        daemon
            .push("web-release", Some(HOOK_TOKEN), r#"{"version":"1.4.1"}"#)
            .await,
        daemon
            .push(HOOK, Some("nope"), r#"{"version":"1.4.1"}"#)
            .await,
        daemon.push_version("2.0.0").await,
        daemon.push_version("1.4.7").await,
        daemon.push(HOOK, Some(HOOK_TOKEN), "1.4.1").await,
    ];

    for response in rejected {
        assert!(response.status().is_client_error(), "{}", response.status());
    }
    daemon.assert_nothing_recorded_or_queued();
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
    daemon.assert_nothing_recorded_or_queued();
}

#[tokio::test]
async fn a_hook_in_several_holes_must_satisfy_every_range() {
    let api_unit = leaf(
        "api",
        vec![quadlet(
            API_QUADLET,
            "reg/api",
            "~1.4.2",
            pushed_by(HOOK, sealed(HOOK_TOKEN)),
        )],
    );
    let daemon = Daemon::serving(
        vec![app_unit(sealed(HOOK_TOKEN)), api_unit, web_unit()],
        None,
    )
    .await;

    let narrower = daemon.push_version("1.4.1").await;
    assert_eq!(narrower.status().as_u16(), 422);
    assert_eq!(daemon.room.pushed_version(HOOK).unwrap(), None);

    let both = daemon.push_version("1.4.2").await;
    assert_eq!(both.status().as_u16(), 202);
    let body: serde_json::Value = both.json().await.unwrap();
    assert_eq!(
        body["units"],
        serde_json::json!([unit_path("app"), unit_path("api")])
    );
}

#[tokio::test]
async fn a_hook_whose_token_is_a_host_side_reference_refuses_every_push() {
    let reference = Secret::Reference {
        provider: "dotenv".to_string(),
        key: "APP_HOOK".to_string(),
    };
    let daemon = Daemon::serving(vec![app_unit(reference), web_unit()], None).await;

    for token in ["APP_HOOK", "", HOOK_TOKEN] {
        let response = daemon
            .push(HOOK, Some(token), r#"{"version":"1.4.1"}"#)
            .await;
        assert_eq!(response.status().as_u16(), 401, "{token}");
    }
    assert_eq!(daemon.room.pushed_version(HOOK).unwrap(), None);
}

#[tokio::test]
async fn a_hook_sealed_under_another_fleet_key_refuses_every_push() {
    let other_key = FleetKey::from_hex(&"ab".repeat(64)).unwrap();
    let foreign = other_key.seal(HOOK_TOKEN.as_bytes()).unwrap();
    let daemon = Daemon::serving(vec![app_unit(foreign), web_unit()], None).await;

    let response = daemon.push_version("1.4.1").await;

    assert_eq!(response.status().as_u16(), 401);
    assert_eq!(daemon.room.pushed_version(HOOK).unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_during_a_reconcile_is_deployed_after_it() {
    let daemon = Daemon::standard().await;
    let (entered, release) = daemon.host.hold_the_next_package();
    let reconciling = {
        let foreman = daemon.foreman.clone();
        let next = manifest(vec![
            app_unit(sealed(HOOK_TOKEN)),
            web_unit(),
            leaf(
                "tools",
                vec![Glyph::AptPackage {
                    name: "jq".to_string(),
                }],
            ),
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
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
    assert!(daemon.tick().is_some());
    assert_eq!(
        daemon.host.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.1")
    );
}

#[tokio::test]
async fn the_push_route_needs_no_fleet_token_but_every_other_route_still_does() {
    let daemon = Daemon::serving(
        vec![app_unit(sealed(HOOK_TOKEN)), web_unit()],
        Some(FLEET_TOKEN),
    )
    .await;
    let client = reqwest::Client::new();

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

struct KeyedForeman {
    foreman: Foreman,
    registry: Arc<Registry>,
    _key_dir: tempfile::TempDir,
}

fn keyed_foreman(units: Vec<Scroll>) -> KeyedForeman {
    let registry = Arc::new(Registry::default());
    registry.publish("reg/app", &["v1.4.1", "v1.4.2", "2.0.0"]);
    registry.publish("reg/api", &["v1.4.1", "v1.4.2"]);
    let key_dir = tempfile::tempdir().unwrap();
    let key_file = key_dir.path().join("fleet.key");
    std::fs::write(&key_file, FLEET_KEY).unwrap();
    let foreman = Foreman::new(
        "h1".into(),
        Box::new(Arc::new(MemoryPlanRoom::new())),
        Box::new(Arc::new(ContainerHost::default())),
    )
    .with_tag_lister(Box::new(SharedRegistry(registry.clone())))
    .with_keyring(Keyring::from_key_file(&key_file).unwrap());
    foreman.apply_manifest(&manifest(units)).unwrap();
    KeyedForeman {
        foreman,
        registry,
        _key_dir: key_dir,
    }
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

    fn lines_containing(&self, needle: &str) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains(needle))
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
fn an_unusable_hook_token_is_warned_once_per_manifest() {
    let reference = Secret::Reference {
        provider: "dotenv".to_string(),
        key: "APP_HOOK".to_string(),
    };
    let keyed = keyed_foreman(vec![app_unit(reference.clone())]);
    let log = CapturedLog::default();

    log.during(|| {
        for _ in 0..3 {
            assert_eq!(
                keyed.foreman.accept_push(HOOK, HOOK_TOKEN, "1.4.1"),
                Err(PushRejected::BadToken)
            );
        }
    });
    assert_eq!(log.warnings().len(), 1, "{:?}", log.warnings());
    assert!(!log.warnings()[0].contains(HOOK_TOKEN));

    keyed
        .foreman
        .apply_manifest(&manifest(vec![app_unit(reference), web_unit()]))
        .unwrap();
    log.during(|| {
        assert_eq!(
            keyed.foreman.accept_push(HOOK, HOOK_TOKEN, "1.4.1"),
            Err(PushRejected::BadToken)
        );
    });
    assert_eq!(log.warnings().len(), 2, "{:?}", log.warnings());
}

#[test]
fn a_hook_sealed_with_different_tokens_is_refused_and_warned_once() {
    let api_unit = leaf(
        "api",
        vec![quadlet(
            API_QUADLET,
            "reg/api",
            "^1.4",
            pushed_by(HOOK, sealed("another-hook-secret")),
        )],
    );
    let keyed = keyed_foreman(vec![app_unit(sealed(HOOK_TOKEN)), api_unit]);
    let log = CapturedLog::default();

    log.during(|| {
        for token in [HOOK_TOKEN, "another-hook-secret", HOOK_TOKEN] {
            assert_eq!(
                keyed.foreman.accept_push(HOOK, token, "1.4.1"),
                Err(PushRejected::BadToken)
            );
        }
    });

    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(HOOK), "{}", warnings[0]);
    assert!(!warnings[0].contains(HOOK_TOKEN));
    assert!(!warnings[0].contains("another-hook-secret"));
}

#[test]
fn accept_push_names_each_rejection() {
    let keyed = keyed_foreman(vec![app_unit(sealed(HOOK_TOKEN))]);
    let foreman = &keyed.foreman;

    assert!(matches!(
        foreman.accept_push("nope", HOOK_TOKEN, "1.4.1"),
        Err(PushRejected::UnknownHook)
    ));
    assert!(matches!(
        foreman.accept_push(HOOK, "nope", "1.4.1"),
        Err(PushRejected::BadToken)
    ));
    assert!(matches!(
        foreman.accept_push(HOOK, HOOK_TOKEN, "2.0.0"),
        Err(PushRejected::OutOfRange)
    ));
    assert!(matches!(
        foreman.accept_push(HOOK, HOOK_TOKEN, "1.4.9"),
        Err(PushRejected::NotInRegistry)
    ));
    keyed.registry.go_dark();
    assert_eq!(
        foreman.accept_push(HOOK, HOOK_TOKEN, "1.4.1").unwrap(),
        vec![unit_path("app")]
    );
    keyed.registry.come_back();
    assert_eq!(
        foreman.accept_push(HOOK, HOOK_TOKEN, "1.4.1").unwrap(),
        vec![unit_path("app")]
    );
}

struct RefusesToMarkDeployed(Arc<MemoryPlanRoom>);

impl PlanRoom for RefusesToMarkDeployed {
    fn applied_state(&self) -> anyhow::Result<Option<golemd::journal::AppliedState>> {
        self.0.applied_state()
    }
    fn put_applied_state(&self, state: &golemd::journal::AppliedState) -> anyhow::Result<()> {
        self.0.put_applied_state(state)
    }
    fn revisions(&self) -> anyhow::Result<Vec<golemd::journal::Revision>> {
        self.0.revisions()
    }
    fn revision(&self, id: u64) -> anyhow::Result<Option<golemd::journal::Revision>> {
        self.0.revision(id)
    }
    fn latest_revision_id(&self) -> anyhow::Result<Option<u64>> {
        self.0.latest_revision_id()
    }
    fn open_attempt(
        &self,
        scroll_content_id: Option<ContentId>,
    ) -> anyhow::Result<golemd::journal::ReconcileAttempt> {
        self.0.open_attempt(scroll_content_id)
    }
    fn set_attempt_phase(
        &self,
        reconcile_id: u64,
        phase: golemd::journal::AttemptPhase,
    ) -> anyhow::Result<()> {
        self.0.set_attempt_phase(reconcile_id, phase)
    }
    fn latest_attempt(&self) -> anyhow::Result<Option<golemd::journal::ReconcileAttempt>> {
        self.0.latest_attempt()
    }
    fn attempts(&self) -> anyhow::Result<Vec<golemd::journal::ReconcileAttempt>> {
        self.0.attempts()
    }
    #[allow(clippy::too_many_arguments)]
    fn append_wal_step_with_failure(
        &self,
        reconcile_id: u64,
        step_ord: u64,
        glyph_key: &str,
        action: golemd::journal::WalAction,
        state: golemd::journal::WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[String],
        failure: Option<&golemd::journal::StepFailure>,
    ) -> anyhow::Result<golemd::journal::WalStep> {
        self.0.append_wal_step_with_failure(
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
    fn wal_steps(&self) -> anyhow::Result<Vec<golemd::journal::WalStep>> {
        self.0.wal_steps()
    }
    fn wal_steps_for(&self, reconcile_id: u64) -> anyhow::Result<Vec<golemd::journal::WalStep>> {
        self.0.wal_steps_for(reconcile_id)
    }
    fn record_push(
        &self,
        hook: &str,
        version: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        self.0.record_push(hook, version, at)
    }
    fn pushed_version(&self, hook: &str) -> anyhow::Result<Option<String>> {
        self.0.pushed_version(hook)
    }
    fn recorded_push(&self, hook: &str) -> anyhow::Result<Option<golemd::planroom::RecordedPush>> {
        self.0.recorded_push(hook)
    }
    fn mark_push_deployed(
        &self,
        _hook: &str,
        _image: &str,
        _version: &str,
        _tag: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("planroom disk is full")
    }
}

#[test]
fn a_deployed_push_that_cannot_be_marked_still_settles_and_warns() {
    let registry = Arc::new(Registry::default());
    registry.publish("reg/app", &["v1.4.1", "v1.4.2"]);
    let key_dir = tempfile::tempdir().unwrap();
    let key_file = key_dir.path().join("fleet.key");
    std::fs::write(&key_file, FLEET_KEY).unwrap();
    let room = Arc::new(MemoryPlanRoom::new());
    room.record_push(HOOK, "1.4.1", chrono::Utc::now()).unwrap();
    let host = Arc::new(ContainerHost::default());
    let foreman = Foreman::new(
        "h1".into(),
        Box::new(RefusesToMarkDeployed(room.clone())),
        Box::new(host.clone()),
    )
    .with_tag_lister(Box::new(SharedRegistry(registry)))
    .with_keyring(Keyring::from_key_file(&key_file).unwrap());
    let log = CapturedLog::default();

    let applied =
        log.during(|| foreman.apply_manifest(&manifest(vec![app_unit(sealed(HOOK_TOKEN))])));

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
    assert!(!warnings[0].contains("outage"), "{}", warnings[0]);
}
