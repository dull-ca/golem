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
fn a_replaced_file_diffs_what_golem_last_applied_against_the_desired_contents() {
    let applied = file(APP_CONF, "port=80\n");
    let host = keyed_fake().preexisting(&applied.key(), content_id_of_glyph(&applied));

    let diff = diff_after_applying(Some(applied), file(APP_CONF, "port=8080\n"), host);

    assert_eq!(diff.last_applied, text("port=80\n"));
    assert_eq!(diff.desired, text("port=8080\n"));
    assert_eq!(diff.on_host, Some(OnHost::Matches));
}

#[test]
fn a_file_changed_on_the_host_since_the_last_apply_reports_the_hand_edit() {
    let applied = file(APP_CONF, "port=80\n");
    let edited_by_hand = content_id_of_glyph(&file(APP_CONF, "port=81\n"));
    let cases = [
        (
            keyed_fake().preexisting(&applied.key(), edited_by_hand),
            OnHost::Differs,
        ),
        (keyed_fake(), OnHost::Missing),
    ];

    for (host, expected) in cases {
        let diff = diff_after_applying(Some(applied.clone()), file(APP_CONF, "port=8080\n"), host);
        assert_eq!(diff.on_host, Some(expected));
    }
}

#[test]
fn an_installed_file_diffs_against_nothing_and_asks_the_host_nothing() {
    let diff = diff_after_applying(None, file(APP_CONF, "port=80\n"), keyed_fake());

    assert_eq!(diff.last_applied, DiffSide::Absent);
    assert_eq!(diff.desired, text("port=80\n"));
    assert_eq!(diff.on_host, None);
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
    let applied = sealed_file("old-hunter2");
    let host = keyed_fake().preexisting(&applied.key(), content_id_of_glyph(&applied));

    let diff = diff_after_applying(Some(applied), sealed_file("new-hunter2"), host);

    let json = serde_json::to_string(&diff).unwrap();
    assert!(!json.contains("hunter2"), "{json}");
    assert!(json.contains("password=‹secret: sealed under"), "{json}");
    assert_ne!(diff.last_applied, diff.desired);
    assert_eq!(diff.on_host, Some(OnHost::Matches));
}
