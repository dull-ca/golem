use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::fake_reconciler::FakeReconciler;
use golemd::foreman::{Foreman, ForemanError, HostBusyReason, PlanScope, POLL_TICK};
use golemd::host::CommandSink;
use golemd::image_tags::{TagError, TagLister};
use golemd::journal::{GlyphOp, Outcome};
use golemd::observe::Observations;
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{EnactError, EnactResult, Reconciler};
use scroll_format::{
    Chunk, ContentId, Contents, Entry, Glyph, HostValue, Manifest, Perms, Scroll, Secret,
    TagSource, Text,
};

#[derive(Default)]
struct BlackholedRegistry {
    tags: BTreeMap<String, Vec<String>>,
    dark: AtomicBool,
    listed: Mutex<Vec<String>>,
    listed_under_the_write_lock: AtomicUsize,
    probe: OnceLock<(Weak<Foreman>, Vec<u8>)>,
    probing: AtomicBool,
}

impl BlackholedRegistry {
    fn publishing(images: &[(&str, &[&str])]) -> Arc<Self> {
        Arc::new(Self {
            tags: images
                .iter()
                .map(|(image, tags)| {
                    (
                        image.to_string(),
                        tags.iter().map(|tag| tag.to_string()).collect(),
                    )
                })
                .collect(),
            ..Self::default()
        })
    }

    fn take_listed(&self) -> Vec<String> {
        let mut listed = std::mem::take(&mut *self.listed.lock().unwrap());
        listed.sort();
        listed
    }

    fn write_lock_held(&self) -> bool {
        let Some(foreman) = self.probe.get().and_then(|(foreman, _)| foreman.upgrade()) else {
            return false;
        };
        let bytes = &self.probe.get().unwrap().1;
        self.probing.store(true, Ordering::SeqCst);
        let held = matches!(
            foreman.plan_manifest_scoped(bytes, PlanScope::JournalAndHost),
            Err(ForemanError::HostBusy(HostBusyReason::LockHeld))
        );
        self.probing.store(false, Ordering::SeqCst);
        held
    }
}

struct SharedRegistry(Arc<BlackholedRegistry>);

impl TagLister for SharedRegistry {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        let registry = &self.0;
        if registry.probing.load(Ordering::SeqCst) {
            return Err(TagError::NoRegistry {
                image: image.to_string(),
                reason: "probe".to_string(),
            });
        }
        registry.listed.lock().unwrap().push(image.to_string());
        if registry.write_lock_held() {
            registry
                .listed_under_the_write_lock
                .fetch_add(1, Ordering::SeqCst);
        }
        if registry.dark.load(Ordering::SeqCst) {
            return Err(TagError::SkopeoFailed {
                image: image.to_string(),
                detail: "connection timed out".to_string(),
            });
        }
        Ok(registry.tags.get(image).cloned().unwrap_or_default())
    }
}

fn pushed_unit(name: &str, image: &str, range: &str, hook: &str) -> Scroll {
    Scroll {
        name: name.to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Glyphs(vec![
            Glyph::Filesystem {
                path: format!("/etc/containers/systemd/{name}.container"),
                entry: Entry::File {
                    contents: Text::composed(vec![
                        Chunk::Lit(format!("Image={image}:")),
                        Chunk::Resolve(HostValue::ImageTag {
                            image: image.to_string(),
                            range: range.to_string(),
                            source: TagSource::Pushed {
                                hook: hook.to_string(),
                                token: Secret::Sealed {
                                    key_id: "fleet-2026".to_string(),
                                    ciphertext: vec![1, 2, 3],
                                },
                            },
                        }),
                    ]),
                    perms: Perms {
                        mode: 0o644,
                        owner: None,
                        group: None,
                    },
                },
            },
            Glyph::SystemdService {
                unit: format!("{name}.service"),
            },
        ]),
    }
}

fn fleet() -> Vec<u8> {
    let host = Scroll {
        name: "h1".to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Groups(vec![
            pushed_unit("app", "reg/app", "^1.4", "app-release"),
            pushed_unit("api", "reg/api", "^2", "api-release"),
            pushed_unit("db", "reg/db", "^1", "db-release"),
            pushed_unit("old", "reg/old", "^1", "old-release"),
        ]),
    };
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![host], "test"))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

fn daemon(
    room: &Arc<MemoryPlanRoom>,
    host: Box<dyn Reconciler>,
    registry: &Arc<BlackholedRegistry>,
) -> Foreman {
    Foreman::new("h1".into(), Box::new(room.clone()), host)
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            on_exhaust: OnExhaustConfig::Rollback,
            ..Default::default()
        })
        .with_tag_lister(Box::new(SharedRegistry(registry.clone())))
}

struct NeverStarts {
    host: Arc<FakeReconciler>,
    unit: &'static str,
    refused_starts: Arc<AtomicUsize>,
}

impl Reconciler for NeverStarts {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        self.host.apply(glyph, cid)
    }

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        self.host.reverse(outcome)
    }

    fn observe(&self, ops: &[GlyphOp]) -> Observations {
        self.host.observe(ops)
    }

    fn converge_service(&self, unit: &str, sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        if unit == self.unit {
            self.refused_starts.fetch_add(1, Ordering::SeqCst);
            return Err(EnactError::Retryable(format!("{unit} failed to start")));
        }
        self.host.converge_service(unit, sink)
    }
}

struct Outage {
    restarted: Arc<Foreman>,
    registry: Arc<BlackholedRegistry>,
    room: Arc<MemoryPlanRoom>,
    t0: Instant,
}

impl Outage {
    fn after_restart(host: &Arc<FakeReconciler>, restarted_host: Box<dyn Reconciler>) -> Outage {
        let registry = BlackholedRegistry::publishing(&[
            ("reg/app", &["v1.4.1", "v1.4.2"]),
            ("reg/api", &["2.0.0", "2.0.1"]),
            ("reg/db", &["1.0.0", "1.0.1"]),
            ("reg/old", &["1.0.0", "3.0.0"]),
        ]);
        let room = Arc::new(MemoryPlanRoom::new());
        let before_restart = daemon(&room, Box::new(host.clone()), &registry);
        before_restart.apply_manifest(&fleet()).unwrap();
        room.record_push("api-release", "2.0.0", chrono::Utc::now())
            .unwrap();
        before_restart.apply_manifest(&fleet()).unwrap();
        assert_eq!(
            room.recorded_push("api-release")
                .unwrap()
                .unwrap()
                .deployed_tag("reg/api"),
            Some("2.0.0")
        );
        room.record_push("app-release", "1.4.1", chrono::Utc::now())
            .unwrap();
        room.record_push("db-release", "1.0.0", chrono::Utc::now())
            .unwrap();
        room.record_push("old-release", "3.0.0", chrono::Utc::now())
            .unwrap();
        drop(before_restart);
        registry.dark.store(true, Ordering::SeqCst);
        host.stop_unit("db.service");
        registry.take_listed();
        let restarted = Arc::new(daemon(&room, restarted_host, &registry));
        registry
            .probe
            .set((Arc::downgrade(&restarted), fleet()))
            .unwrap();
        Outage {
            restarted,
            registry,
            room,
            t0: Instant::now(),
        }
    }

    fn tick(&self, tick: u32) -> Option<u64> {
        self.restarted
            .poll_tick(&|| self.t0 + POLL_TICK * tick)
            .unwrap()
    }

    fn tick_through(&self, ticks: u32) -> (Vec<Vec<String>>, Vec<bool>) {
        let mut listed_per_tick = Vec::new();
        let mut opened_per_tick = Vec::new();
        for tick in 0..ticks {
            opened_per_tick.push(self.tick(tick).is_some());
            listed_per_tick.push(self.registry.take_listed());
        }
        (listed_per_tick, opened_per_tick)
    }
}

const BACKED_OFF_DUE_TICKS: [u32; 5] = [0, 1, 3, 7, 15];

fn due_images() -> Vec<String> {
    vec!["reg/app".to_string(), "reg/db".to_string()]
}

fn listed_only_on_due_ticks(ticks: u32) -> Vec<Vec<String>> {
    (0..ticks)
        .map(|tick| {
            if BACKED_OFF_DUE_TICKS.contains(&tick) {
                due_images()
            } else {
                Vec::new()
            }
        })
        .collect()
}

#[test]
fn a_restart_into_a_blackholed_registry_lists_each_image_once_per_due_tick_and_backs_off() {
    let host = Arc::new(FakeReconciler::new());
    let outage = Outage::after_restart(&host, Box::new(host.clone()));

    let (listed_per_tick, opened_per_tick) = outage.tick_through(16);

    assert_eq!(listed_per_tick, listed_only_on_due_ticks(16));
    assert_eq!(
        opened_per_tick,
        (0..16).map(|tick| tick == 0).collect::<Vec<_>>()
    );
    assert_eq!(
        outage
            .registry
            .listed_under_the_write_lock
            .load(Ordering::SeqCst),
        0
    );
    let mut sink = |_: golemd::progress::EventLevel, _: &str| {};
    assert!(!host.converge_service("db.service", &mut sink).unwrap());

    outage.registry.dark.store(false, Ordering::SeqCst);
    outage
        .restarted
        .request_units(vec![unit_path("app"), unit_path("db")]);
    assert!(outage.tick(16).is_some());

    assert_eq!(outage.registry.take_listed(), due_images());
    assert_eq!(
        outage
            .registry
            .listed_under_the_write_lock
            .load(Ordering::SeqCst),
        0
    );
    for (hook, image, tag) in [
        ("app-release", "reg/app", "v1.4.1"),
        ("db-release", "reg/db", "1.0.0"),
    ] {
        assert_eq!(
            outage
                .room
                .recorded_push(hook)
                .unwrap()
                .unwrap()
                .deployed_tag(image),
            Some(tag)
        );
    }
}

#[test]
fn a_service_that_keeps_failing_to_start_during_an_outage_is_retried_only_on_backed_off_ticks() {
    let host = Arc::new(FakeReconciler::new());
    let refused_starts = Arc::new(AtomicUsize::new(0));
    let outage = Outage::after_restart(
        &host,
        Box::new(NeverStarts {
            host: host.clone(),
            unit: "db.service",
            refused_starts: refused_starts.clone(),
        }),
    );

    let (listed_per_tick, opened_per_tick) = outage.tick_through(16);

    assert_eq!(listed_per_tick, listed_only_on_due_ticks(16));
    assert_eq!(
        opened_per_tick,
        (0..16)
            .map(|tick| BACKED_OFF_DUE_TICKS.contains(&tick))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        refused_starts.load(Ordering::SeqCst),
        BACKED_OFF_DUE_TICKS.len()
    );
    assert_eq!(
        outage
            .registry
            .listed_under_the_write_lock
            .load(Ordering::SeqCst),
        0
    );
}
