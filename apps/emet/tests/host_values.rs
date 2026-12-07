use emet::compile;
use emet::compile_file_all_with;
use emet::ir::{Chunk, Contents, Entry, Glyph, HostValue, Scroll, Secret, TagSource, Text};
use scroll_format::testing::FLEET_KEY;
use scroll_format::FleetKey;

mod common;
use common::err;
use common::project::Project;

const MIXED_TEXT: &str =
    r#""Image=" ++ Registry.latestTag "reg.example/app" "^1" ++ Secretspec.get "TOKEN""#;

fn file_program(contents: &str, mode: &str) -> String {
    format!(
        r#"main : List Scroll
main =
  [ scroll
      {{ name = "app"
      , glyphs =
          [ file {{ path = "/etc/containers/systemd/app.container", contents = {contents}, mode = "{mode}" }}
          ]
      }}
  ]
"#
    )
}

fn line_program(line: &str) -> String {
    format!(
        r#"main : List Scroll
main =
  [ scroll
      {{ name = "app"
      , glyphs =
          [ lineInFile {{ path = "/etc/app.env", line = {line} }}
          ]
      }}
  ]
"#
    )
}

fn only_file_contents(scrolls: &[Scroll]) -> &Text {
    match scrolls {
        [Scroll {
            contents: Contents::Glyphs(glyphs),
            ..
        }] => match &glyphs[0] {
            Glyph::Filesystem {
                entry: Entry::File { contents, .. },
                ..
            } => contents,
            other => panic!("expected a file glyph, got {other:?}"),
        },
        other => panic!("expected one leaf scroll, got {other:?}"),
    }
}

fn only_line(scrolls: &[Scroll]) -> &Text {
    match scrolls {
        [Scroll {
            contents: Contents::Glyphs(glyphs),
            ..
        }] => match &glyphs[0] {
            Glyph::LineInFile { line, .. } => line,
            other => panic!("expected a lineInFile glyph, got {other:?}"),
        },
        other => panic!("expected one leaf scroll, got {other:?}"),
    }
}

fn compile_in(project: &Project, src: &str) -> Vec<Scroll> {
    let entry = project.write("app.emet", src);
    match compile_file_all_with(&entry, project.options()) {
        Ok(compiled) => compiled.scrolls,
        Err(errors) => panic!("expected a compile, got {}", errors[0].msg),
    }
}

fn token_project() -> Project {
    Project::declaring(
        "TOKEN = { description = \"a registry token\" }\n",
        "TOKEN=\"s3cret\"\n",
    )
}

fn compile_error_in(project: &Project, src: &str) -> String {
    let entry = project.write("app.emet", src);
    match compile_file_all_with(&entry, project.options()) {
        Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
        Err(errors) => errors[0].msg.clone(),
    }
}

#[test]
fn latest_tag_lowers_to_a_resolve_chunk() {
    let compiled = compile(&file_program(
        r#""Image=reg.example/app:" ++ Registry.latestTag "reg.example/app" "^1.3" ++ "\n""#,
        "0644",
    ))
    .unwrap();

    assert_eq!(
        only_file_contents(&compiled.scrolls),
        &Text::composed(vec![
            Chunk::Lit("Image=reg.example/app:".to_string()),
            Chunk::Resolve(HostValue::ImageTag {
                image: "reg.example/app".to_string(),
                range: "^1.3".to_string(),
                source: TagSource::Registry,
            }),
            Chunk::Lit("\n".to_string()),
        ])
    );
}

#[test]
fn an_invalid_range_is_a_compile_error() {
    let msg = err(&line_program(
        r#"Registry.latestTag "reg.example/app" "^1.x.y""#,
    ))
    .msg;

    assert!(msg.contains("`^1.x.y`"), "{msg}");
    assert!(msg.contains("range"), "{msg}");
}

#[test]
fn an_image_naming_a_tag_or_digest_or_nothing_is_refused_but_a_registry_port_is_not() {
    for (image, refused_naming) in [
        ("reg/app:1", Some("`reg/app:1`")),
        ("reg/app@sha256:abc", Some("`reg/app@sha256:abc`")),
        ("", Some("image")),
        ("reg.example:5000/app", None),
    ] {
        let compiled = compile(&line_program(&format!(
            r#"Registry.latestTag "{image}" "^1""#
        )));
        match (refused_naming, compiled) {
            (Some(named), Err(e)) => assert!(e.msg.contains(named), "{image:?}: {}", e.msg),
            (None, Ok(compiled)) => assert_eq!(
                only_line(&compiled.scrolls),
                &Text::composed(vec![Chunk::Resolve(HostValue::ImageTag {
                    image: image.to_string(),
                    range: "^1".to_string(),
                    source: TagSource::Registry,
                })]),
            ),
            (expected, compiled) => panic!(
                "{image:?}: expected refusal naming {expected:?}, got {:?}",
                compiled.map(|c| c.scrolls).map_err(|e| e.msg)
            ),
        }
    }
}

#[test]
fn a_host_value_cannot_be_transformed() {
    let msg = err(&line_program(
        r#"String.toUpper (Registry.latestTag "reg.example/app" "^1")"#,
    ))
    .msg;

    assert!(msg.contains("`String.toUpper` cannot inspect"), "{msg}");
}

#[test]
fn is_secret_is_false_for_a_host_value() {
    let compiled = compile(&line_program(
        r#"if String.isSecret ("tag=" ++ Registry.latestTag "reg.example/app" "^1") then "secret" else "public""#,
    ))
    .unwrap();

    assert_eq!(
        only_line(&compiled.scrolls),
        &Text::Plain("public".to_string())
    );
}

#[test]
fn a_host_value_in_a_world_readable_file_compiles() {
    let compiled = compile(&file_program(
        r#""Image=reg.example/app:" ++ Registry.latestTag "reg.example/app" "^1""#,
        "0644",
    ));

    assert!(compiled.is_ok(), "{:?}", compiled.err().map(|e| e.msg));
}

#[test]
fn a_host_value_beside_a_secret_in_a_world_readable_file_or_a_line_in_file_is_refused() {
    let project = Project::declaring(
        "TOKEN = { description = \"a registry token\" }\n",
        "TOKEN=\"s3cret\"\n",
    );

    let in_a_file = compile_error_in(&project, &file_program(MIXED_TEXT, "0644"));
    let in_a_line = compile_error_in(&project, &line_program(MIXED_TEXT));

    assert!(in_a_file.contains("carry a secret"), "{in_a_file}");
    assert!(in_a_line.contains("carries a secret"), "{in_a_line}");
}

#[test]
fn a_host_value_as_the_range_is_refused_naming_the_argument() {
    let msg = err(&line_program(
        r#"Registry.latestTag "reg.example/app" (Registry.latestTag "reg.example/base" "^1")"#,
    ))
    .msg;

    assert!(
        msg.contains("`Registry.latestTag` needs a plain range"),
        "{msg}"
    );
}

const PUSHED_TEXT: &str = r#""Image=reg.example/app:" ++ Registry.pushedTag "app-release" (Secretspec.get "TOKEN") "reg.example/app" "^1.3""#;

#[test]
fn pushed_tag_carries_a_sealed_token() {
    let project = token_project();

    let scrolls = compile_in(&project, &file_program(PUSHED_TEXT, "0644"));

    let Text::Composed(chunks) = only_file_contents(&scrolls) else {
        panic!("expected composed contents");
    };
    let [Chunk::Lit(before), Chunk::Resolve(HostValue::ImageTag {
        image,
        range,
        source: TagSource::Pushed { hook, token },
    })] = &chunks[..]
    else {
        panic!("expected a literal and a pushed resolve chunk, got {chunks:?}");
    };
    assert_eq!(before, "Image=reg.example/app:");
    assert_eq!(image, "reg.example/app");
    assert_eq!(range, "^1.3");
    assert_eq!(hook, "app-release");
    let Secret::Sealed { key_id, ciphertext } = token else {
        panic!("expected a sealed token, got {token:?}");
    };
    assert!(!ciphertext.windows(6).any(|w| w == b"s3cret"));
    let fleet_key = FleetKey::from_hex(FLEET_KEY).unwrap();
    assert_eq!(fleet_key.unseal(key_id, ciphertext).unwrap(), "s3cret");
}

#[test]
fn a_pushed_tag_in_a_world_readable_file_compiles() {
    let project = token_project();

    let scrolls = compile_in(&project, &file_program(PUSHED_TEXT, "0644"));

    assert!(only_file_contents(&scrolls).holes().next().is_none());
}

#[test]
fn a_pushed_tag_in_a_line_in_file_compiles() {
    let project = token_project();

    let scrolls = compile_in(&project, &line_program(PUSHED_TEXT));

    assert_eq!(only_line(&scrolls).host_values().count(), 1);
}

#[test]
fn a_plain_token_is_a_compile_error() {
    let msg = err(&line_program(
        r#"Registry.pushedTag "app-release" "s3cret" "reg.example/app" "^1""#,
    ))
    .msg;

    assert!(
        msg.contains("`Registry.pushedTag` needs a sealed secret as its token"),
        "{msg}"
    );
}

#[test]
fn a_host_value_token_is_refused() {
    let msg = err(&line_program(
        r#"Registry.pushedTag "app-release" (Registry.latestTag "reg.example/base" "^1") "reg.example/app" "^1""#,
    ))
    .msg;

    assert!(
        msg.contains("`Registry.pushedTag` needs a sealed secret as its token"),
        "{msg}"
    );
}

#[test]
fn hook_name_must_be_a_path_segment() {
    let project = token_project();

    for hook in ["a/b", "", "a b", ".."] {
        let msg = compile_error_in(
            &project,
            &line_program(&format!(
                r#"Registry.pushedTag "{hook}" (Secretspec.get "TOKEN") "reg.example/app" "^1""#
            )),
        );

        assert!(
            msg.contains("`Registry.pushedTag` needs a hook that is one URL path segment"),
            "{hook}: {msg}"
        );
    }
}

#[test]
fn a_pushed_tag_validates_its_image_and_range() {
    let project = token_project();

    let msg = compile_error_in(
        &project,
        &line_program(
            r#"Registry.pushedTag "app-release" (Secretspec.get "TOKEN") "reg.example/app" "^1.x.y""#,
        ),
    );

    assert!(msg.contains("needs a semver range"), "{msg}");
}
