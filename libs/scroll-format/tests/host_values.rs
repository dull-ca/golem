use scroll_format::testing::{file, image_tag};
use scroll_format::{content_id_of_glyph, Chunk, Glyph, HostValue, Secret, TagSource, Text};

const QUADLET_PATH: &str = "/etc/containers/systemd/app.container";

fn app_tag() -> HostValue {
    HostValue::ImageTag {
        image: "reg.example/app".to_string(),
        range: "^1.3".to_string(),
        source: TagSource::Registry,
    }
}

fn image_line_in_range() -> Text {
    Text::composed(vec![
        Chunk::Lit("Image=reg.example/app:".to_string()),
        Chunk::Resolve(app_tag()),
        Chunk::Lit("\n".to_string()),
    ])
}

#[test]
fn a_resolve_chunk_survives_canonicalization() {
    let split = Text::composed(vec![
        Chunk::Lit("Image=".to_string()),
        Chunk::Lit("reg.example/app:".to_string()),
        Chunk::Resolve(app_tag()),
        Chunk::Lit(String::new()),
        Chunk::Lit("\n".to_string()),
    ]);
    assert_eq!(split, image_line_in_range());
    assert_eq!(
        split,
        Text::Composed(vec![
            Chunk::Lit("Image=reg.example/app:".to_string()),
            Chunk::Resolve(app_tag()),
            Chunk::Lit("\n".to_string()),
        ])
    );
    assert_eq!(split.host_values().collect::<Vec<_>>(), vec![&app_tag()]);
}

#[test]
fn resolving_to_a_literal_hashes_like_the_literal() {
    let resolved = image_line_in_range()
        .resolve(|_| Ok::<_, ()>("v1.4.2".to_string()))
        .unwrap();
    let written_by_hand = Text::Plain("Image=reg.example/app:v1.4.2\n".to_string());
    assert_eq!(resolved, written_by_hand);
    assert_eq!(
        content_id_of_glyph(&file(QUADLET_PATH, resolved)),
        content_id_of_glyph(&file(QUADLET_PATH, written_by_hand)),
    );
}

#[test]
fn resolving_keeps_secret_holes_composed() {
    let hole = Chunk::Hole(Secret::Sealed {
        key_id: "fleet-2026".to_string(),
        ciphertext: vec![1, 2, 3],
    });
    let text = Text::composed(vec![
        Chunk::Resolve(app_tag()),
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
    let pin = |image: &str, range: &str| {
        Glyph::LineInFile {
            path: "/etc/golem/pins".to_string(),
            line: Text::composed(vec![
                Chunk::Lit("app=".to_string()),
                image_tag(image, range),
            ]),
        }
        .key()
    };
    let base = pin("reg.example/app", "^1.3");
    assert_ne!(base, pin("reg.example/app", "^1.4"));
    assert_ne!(base, pin("reg.example/web", "^1.3"));
}
