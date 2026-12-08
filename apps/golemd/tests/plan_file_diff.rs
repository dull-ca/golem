use std::sync::Arc;

use golemd::fake_reconciler::FakeReconciler;
use golemd::file_diff::{DiffSide, FileDiff, FileDiffs, OnHost};
use golemd::foreman::PlanScope;
use golemd::planroom::MemoryPlanRoom;
use golemd::testing::{fleet_keyring, foreman_over, sealed};
use scroll_format::testing::{file, leaf, manifest_bytes};
use scroll_format::{content_id_of_glyph, Chunk, Glyph, Text};

const APP_CONF: &str = "/etc/app.conf";

fn text(contents: &str) -> DiffSide {
    DiffSide::Text {
        text: contents.to_string(),
    }
}

fn keyed_fake() -> FakeReconciler {
    FakeReconciler::new().with_keyring(fleet_keyring())
}

fn diff_after_applying(applied: Option<Glyph>, desired: Glyph, host: FakeReconciler) -> FileDiff {
    let room = Arc::new(MemoryPlanRoom::new());
    if let Some(applied) = applied {
        foreman_over(room.clone(), keyed_fake())
            .apply_manifest(&manifest_bytes(leaf("h1", vec![applied])))
            .unwrap();
    }
    let report = foreman_over(room, host)
        .plan_manifest_showing(
            &manifest_bytes(leaf("h1", vec![desired])),
            PlanScope::JournalOnly,
            FileDiffs::Shown,
        )
        .unwrap();
    report.ops[0]
        .diff
        .clone()
        .expect("a changed file carries a diff")
}

#[test]
fn a_changed_file_diffs_its_last_applied_contents_and_says_what_the_host_holds() {
    let applied = file(APP_CONF, "port=80\n");
    let as_applied = content_id_of_glyph(&applied);
    let edited_by_hand = content_id_of_glyph(&file(APP_CONF, "port=81\n"));
    let cases = [
        (
            "unchanged since the apply",
            Some(applied.clone()),
            keyed_fake().preexisting(&applied.key(), as_applied),
            text("port=80\n"),
            Some(OnHost::Matches),
        ),
        (
            "edited by hand",
            Some(applied.clone()),
            keyed_fake().preexisting(&applied.key(), edited_by_hand),
            text("port=80\n"),
            Some(OnHost::Differs),
        ),
        (
            "removed by hand",
            Some(applied.clone()),
            keyed_fake(),
            text("port=80\n"),
            Some(OnHost::Missing),
        ),
        (
            "never applied",
            None,
            keyed_fake().preexisting(&applied.key(), as_applied),
            DiffSide::Absent,
            None,
        ),
    ];

    for (case, applied, host, last_applied, on_host) in cases {
        let diff = diff_after_applying(applied, file(APP_CONF, "port=8080\n"), host);
        assert_eq!(
            (diff.last_applied, diff.desired, diff.on_host),
            (last_applied, text("port=8080\n"), on_host),
            "{case}"
        );
    }
}

#[test]
fn a_sealed_file_shows_placeholders_and_never_its_plaintext() {
    let sealed_file = |password: &str| {
        file(
            APP_CONF,
            Text::composed(vec![
                Chunk::Lit("password=".into()),
                Chunk::Hole(sealed(password)),
            ]),
        )
    };
    let diff = diff_after_applying(
        Some(sealed_file("old-hunter2")),
        sealed_file("new-hunter2"),
        keyed_fake(),
    );

    let json = serde_json::to_string(&diff).unwrap();
    assert!(!json.contains("hunter2"), "{json}");
    assert!(json.contains("password=‹secret: sealed under"), "{json}");
    assert_ne!(diff.last_applied, diff.desired);
}
