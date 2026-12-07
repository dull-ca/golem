use scroll_format::{
    content_id_of_glyph, from_bytes, to_bytes, Chunk, Contents, Entry, FromBytesError, Glyph,
    HostValue, Manifest, Perms, Scroll, Secret, TagSource, Text, FORMAT_VERSION,
};

const QUADLET_PATH: &str = "/etc/containers/systemd/app.container";

fn perms() -> Perms {
    Perms {
        mode: 0o644,
        owner: None,
        group: None,
    }
}

fn file_at(path: &str, contents: Text) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents,
            perms: perms(),
        },
    }
}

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

fn manifest_of(glyph: Glyph) -> Manifest {
    Manifest::from_scrolls(
        vec![Scroll {
            name: "app".to_string(),
            policy: None,
            notifies: vec![],
            contents: Contents::Glyphs(vec![glyph]),
        }],
        "0.1.0",
    )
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
        content_id_of_glyph(&file_at(QUADLET_PATH, resolved)),
        content_id_of_glyph(&file_at(QUADLET_PATH, written_by_hand)),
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
fn a_failed_resolution_is_returned_as_is() {
    let failure = image_line_in_range().resolve(|value| match value {
        HostValue::ImageTag { image, range, .. } => Err(format!("{image} {range}")),
    });
    assert_eq!(failure, Err("reg.example/app ^1.3".to_string()));
}

#[test]
fn round_trips_through_postcard() {
    let manifest = manifest_of(file_at(QUADLET_PATH, image_line_in_range()));
    assert_eq!(from_bytes(&to_bytes(&manifest)).unwrap(), manifest);
}

#[test]
fn a_v5_manifest_is_refused_by_version() {
    let mut stale = manifest_of(file_at(
        QUADLET_PATH,
        Text::Plain("Image=reg.example/app:v1.4.2\n".to_string()),
    ));
    stale.format_version = 5;
    match from_bytes(&to_bytes(&stale)) {
        Err(FromBytesError::UnsupportedFormatVersion { found, supported }) => {
            assert_eq!(found, 5);
            assert_eq!(supported, 6);
        }
        other => panic!("expected a v5 manifest to be refused, got {other:?}"),
    }
    assert_eq!(FORMAT_VERSION, 6);
}

const PLAIN_FILE_CONTENT_ID_AT_V5: &str =
    "bad2e19318b0eeb9b58c8a5498ea5449543421c728105926e5e3da1cea3b1ecc";

const SEALED_FILE_CONTENT_ID_AT_V5: &str =
    "327d0c2efac29b120dde3bea1ba4925498914e84c2f66f75b9fed1cee21405b2";

#[test]
fn a_glyph_without_a_resolve_chunk_keeps_its_v5_content_id() {
    let plain = file_at(
        QUADLET_PATH,
        Text::Plain("Image=reg.example/app:v1.4.2\n".to_string()),
    );
    let sealed = file_at(
        "/etc/app/app.env",
        Text::composed(vec![
            Chunk::Lit("PW=".to_string()),
            Chunk::Hole(Secret::Sealed {
                key_id: "fleet-2026".to_string(),
                ciphertext: vec![1, 2, 3],
            }),
        ]),
    );
    assert_eq!(
        content_id_of_glyph(&plain).to_string(),
        PLAIN_FILE_CONTENT_ID_AT_V5
    );
    assert_eq!(
        content_id_of_glyph(&sealed).to_string(),
        SEALED_FILE_CONTENT_ID_AT_V5
    );
}

#[test]
fn an_image_tag_key_fragment_names_its_source() {
    assert_eq!(
        image_line_in_range().key_fragment(),
        "Image=reg.example/app:<tag:reg.example/app:^1.3:registry>\n"
    );
}
