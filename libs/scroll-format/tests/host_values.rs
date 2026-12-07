use proptest::prelude::*;
use scroll_format::testing::{file, image_tag, leaf, pin_line, quadlet_path};
use scroll_format::{from_bytes, to_bytes, Chunk, HostValue, Manifest, Secret, TagSource, Text};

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

fn pushed_app_tag() -> HostValue {
    HostValue::ImageTag {
        image: "reg.example/app".to_string(),
        range: "^1.3".to_string(),
        source: TagSource::Pushed {
            hook: "app-release".to_string(),
            token: Secret::Sealed {
                key_id: "fleet-2026".to_string(),
                ciphertext: vec![0xde, 0xad, 0xbe, 0xef],
            },
        },
    }
}

#[test]
fn a_pushed_key_fragment_names_the_hook_and_never_the_token() {
    let line = Text::composed(vec![
        Chunk::Lit("Image=reg.example/app:".to_string()),
        Chunk::Resolve(pushed_app_tag()),
    ]);
    let fragment = line.key_fragment();
    assert_eq!(
        fragment,
        "Image=reg.example/app:<tag:reg.example/app:^1.3:pushed:app-release>"
    );
    assert!(!fragment.contains("deadbeef"), "{fragment}");
    assert!(!fragment.contains("fleet-2026"), "{fragment}");
}

#[test]
fn a_pushed_tag_displays_without_its_token() {
    let shown = pushed_app_tag().to_string();
    assert!(!shown.contains("deadbeef"), "{shown}");
    assert!(!shown.contains("fleet-2026"), "{shown}");
}

#[test]
fn a_pushed_tag_round_trips_through_postcard() {
    let quadlet = file(
        &quadlet_path("app"),
        Text::composed(vec![
            Chunk::Lit("Image=reg.example/app:".to_string()),
            Chunk::Resolve(pushed_app_tag()),
        ]),
    );
    let manifest = Manifest::from_scrolls(vec![leaf("app", vec![quadlet])], "0.1.0");
    assert_eq!(from_bytes(&to_bytes(&manifest)).unwrap(), manifest);
}
