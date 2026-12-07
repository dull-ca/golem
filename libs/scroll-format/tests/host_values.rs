use proptest::prelude::*;
use scroll_format::testing::{file, image_tag, leaf, pin_line, pushed_image_tag, quadlet_path};
use scroll_format::{from_bytes, to_bytes, Chunk, HostValue, Manifest, Secret, Text};

fn app_tag() -> Chunk {
    image_tag("reg.example/app", "^1.3")
}

fn lit_or_image_tag() -> impl Strategy<Value = Chunk> {
    prop_oneof![
        "[a-z=:/\n]{0,3}".prop_map(Chunk::Lit),
        (
            proptest::sample::select(vec!["reg.example/app", "reg.example/web"]),
            proptest::sample::select(vec!["^1", "^1.3"]),
        )
            .prop_map(|(image, range)| image_tag(image, range)),
    ]
}

fn stand_in_tag(value: &HostValue) -> String {
    format!("<{value:?}>")
}

fn written_out(chunks: &[Chunk]) -> String {
    chunks
        .iter()
        .map(|chunk| match chunk {
            Chunk::Lit(text) => text.clone(),
            Chunk::Resolve(value) => stand_in_tag(value),
            Chunk::Hole(_) => unreachable!("the strategy makes no holes"),
        })
        .collect()
}

proptest! {
    #[test]
    fn composing_merges_literals_and_keeps_every_host_value_in_order(
        chunks in proptest::collection::vec(lit_or_image_tag(), 0..8),
    ) {
        let text = Text::composed(chunks.clone());

        let host_values: Vec<&HostValue> = text.host_values().collect();
        let authored: Vec<&HostValue> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                Chunk::Resolve(value) => Some(value),
                _ => None,
            })
            .collect();
        prop_assert_eq!(host_values, authored);
        let composed: Vec<&Chunk> = text.chunks().collect();
        prop_assert!(!composed.iter().any(|chunk| matches!(chunk, Chunk::Lit(lit) if lit.is_empty())));
        prop_assert!(!composed
            .windows(2)
            .any(|pair| matches!(pair, [Chunk::Lit(_), Chunk::Lit(_)])));
    }

    #[test]
    fn resolving_every_host_value_gives_the_plain_text_written_by_hand(
        chunks in proptest::collection::vec(lit_or_image_tag(), 0..8),
    ) {
        let resolved = Text::composed(chunks.clone())
            .resolve(|value| Ok::<_, ()>(stand_in_tag(value)))
            .unwrap();

        prop_assert_eq!(resolved, Text::Plain(written_out(&chunks)));
    }
}

#[test]
fn resolving_keeps_secret_holes_composed() {
    let hole = Chunk::Hole(Secret::Sealed {
        key_id: "fleet-2026".to_string(),
        ciphertext: vec![1, 2, 3],
    });
    let text = Text::composed(vec![
        app_tag(),
        Chunk::Lit(" PW=".to_string()),
        hole.clone(),
    ]);
    assert_eq!(
        text.resolve(|_| Ok::<_, ()>("v1.4.2".to_string())).unwrap(),
        Text::Composed(vec![Chunk::Lit("v1.4.2 PW=".to_string()), hole])
    );
}

#[test]
fn pins_that_differ_only_in_image_or_range_have_different_keys() {
    let pin = |image: &str, range: &str| pin_line("app", image_tag(image, range)).key();
    let base = pin("reg.example/app", "^1.3");
    assert_ne!(base, pin("reg.example/app", "^1.4"));
    assert_ne!(base, pin("reg.example/web", "^1.3"));
}

#[test]
fn a_pushed_key_fragment_names_the_hook_and_never_the_token() {
    let line = Text::composed(vec![
        Chunk::Lit("Image=reg.example/app:".to_string()),
        pushed_image_tag("reg.example/app", "^1.3", "app-release"),
    ]);
    assert_eq!(
        line.key_fragment(),
        "Image=reg.example/app:<tag:reg.example/app:^1.3:pushed:app-release>"
    );
}

#[test]
fn a_pushed_tag_displays_without_its_token() {
    let Chunk::Resolve(pushed) = pushed_image_tag("reg.example/app", "^1.3", "app-release") else {
        unreachable!("an image tag is a resolve chunk")
    };
    let shown = pushed.to_string();
    assert!(!shown.contains("fleet-2026"), "{shown}");
    assert!(!shown.contains("[1, 2, 3]"), "{shown}");
}

#[test]
fn user_and_group_ids_round_trip_through_postcard() {
    let line = Text::composed(vec![
        Chunk::Resolve(HostValue::UserId {
            name: "inwardtravel".to_string(),
        }),
        Chunk::Lit(":".to_string()),
        Chunk::Resolve(HostValue::GroupId {
            name: "www-data".to_string(),
        }),
    ]);
    let manifest = Manifest::from_scrolls(
        vec![leaf("app", vec![file(&quadlet_path("app"), line)])],
        "0.1.0",
    );
    assert_eq!(from_bytes(&to_bytes(&manifest)).unwrap(), manifest);
}

#[test]
fn user_and_group_ids_have_distinct_key_fragments() {
    let line = Text::composed(vec![
        Chunk::Resolve(HostValue::UserId {
            name: "a".to_string(),
        }),
        Chunk::Resolve(HostValue::GroupId {
            name: "a".to_string(),
        }),
    ]);
    assert_eq!(line.key_fragment(), "<uid:a><gid:a>");
}
