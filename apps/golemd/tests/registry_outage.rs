use std::sync::Arc;
use std::time::Instant;

use golemd::fake_reconciler::FakeReconciler;
use golemd::foreman::{Foreman, POLL_TICK};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::testing::{foreman_over, FakeRegistry};
use scroll_format::testing::{branch, file, leaf, manifest_bytes, pushed_image_tag, service};
use scroll_format::{Chunk, Scroll, Text};

const IMAGES: [&str; 4] = ["reg/app", "reg/api", "reg/db", "reg/old"];

fn pushed_unit(name: &str, image: &str, range: &str, hook: &str) -> Scroll {
    leaf(
        name,
        vec![
            file(
                &format!("/etc/containers/systemd/{name}.container"),
                Text::composed(vec![
                    Chunk::Lit(format!("Image={image}:")),
                    pushed_image_tag(image, range, hook),
                ]),
            ),
            service(&format!("{name}.service")),
        ],
    )
}

fn fleet() -> Vec<u8> {
    manifest_bytes(branch(
        "h1",
        vec![
            pushed_unit("app", "reg/app", "^1.4", "app-release"),
            pushed_unit("api", "reg/api", "^2", "api-release"),
            pushed_unit("db", "reg/db", "^1", "db-release"),
            pushed_unit("old", "reg/old", "^1", "old-release"),
        ],
    ))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

fn daemon(
    room: &Arc<MemoryPlanRoom>,
    host: &Arc<FakeReconciler>,
    registry: &FakeRegistry,
) -> Foreman {
    foreman_over(room.clone(), host.clone()).with_tag_lister(Box::new(registry.clone()))
}

fn take_listed_sorted(registry: &FakeRegistry) -> Vec<String> {
    let mut listed = registry.listed();
    listed.sort();
    registry.forget_listings();
    listed
}

const BACKED_OFF_DUE_TICKS: [u32; 5] = [0, 1, 3, 7, 15];

fn due_images() -> Vec<String> {
    vec!["reg/app".to_string(), "reg/db".to_string()]
}

#[test]
fn a_restart_into_a_blackholed_registry_lists_each_image_once_per_due_tick_and_backs_off() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.1", "v1.4.2"]);
    registry.publish("reg/api", &["2.0.0", "2.0.1"]);
    registry.publish("reg/db", &["1.0.0", "1.0.1"]);
    registry.publish("reg/old", &["1.0.0", "3.0.0"]);
    let room = Arc::new(MemoryPlanRoom::new());
    let host = Arc::new(FakeReconciler::new());
    let before_restart = daemon(&room, &host, &registry);
    before_restart.apply_manifest(&fleet()).unwrap();
    room.record_push("api-release", "2.0.0", chrono::Utc::now())
        .unwrap();
    before_restart.apply_manifest(&fleet()).unwrap();
    for (hook, version) in [
        ("app-release", "1.4.1"),
        ("db-release", "1.0.0"),
        ("old-release", "3.0.0"),
    ] {
        room.record_push(hook, version, chrono::Utc::now()).unwrap();
    }
    drop(before_restart);
    IMAGES.iter().for_each(|image| registry.go_dark(image));
    host.stop_unit("db.service");
    registry.forget_listings();
    let restarted = Arc::new(daemon(&room, &host, &registry));
    registry.probe_the_write_lock_of(&restarted, fleet());
    let t0 = Instant::now();
    let tick = |n: u32| restarted.poll_tick(&|| t0 + POLL_TICK * n).unwrap();

    let (listed_per_tick, opened_per_tick): (Vec<_>, Vec<_>) = (0..16)
        .map(|n| {
            let opened = tick(n).is_some();
            (take_listed_sorted(&registry), opened)
        })
        .unzip();

    assert_eq!(
        listed_per_tick,
        (0..16)
            .map(|n| match BACKED_OFF_DUE_TICKS.contains(&n) {
                true => due_images(),
                false => vec![],
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(opened_per_tick, (0..16).map(|n| n == 0).collect::<Vec<_>>());
    assert!(host.is_running("db.service"));

    IMAGES.iter().for_each(|image| registry.come_back(image));
    restarted.request_units(vec![unit_path("app"), unit_path("db")]);
    assert!(tick(16).is_some());

    assert_eq!(take_listed_sorted(&registry), due_images());
    assert_eq!(registry.listings_under_the_write_lock(), 0);
    for (hook, image, tag) in [
        ("app-release", "reg/app", "v1.4.1"),
        ("db-release", "reg/db", "1.0.0"),
    ] {
        assert_eq!(
            room.recorded_push(hook)
                .unwrap()
                .unwrap()
                .deployed_tag(image),
            Some(tag)
        );
    }
}
