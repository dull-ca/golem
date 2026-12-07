use std::fs;
use std::path::PathBuf;

use emet::compile;
use emet::compile_file_all_with;
use emet::ir::{Chunk, Contents, Entry, Glyph, HostValue, Scroll, TagSource, Text};
use emet::secrets::SecretOptions;

const FLEET_KEY: &str = "00112233445566778899aabbccddeeff\
                         00112233445566778899aabbccddeeff\
                         ffeeddccbbaa99887766554433221100\
                         ffeeddccbbaa99887766554433221100";

struct SecretProject {
    root: PathBuf,
}

impl SecretProject {
    fn declaring_token(tag: &str) -> SecretProject {
        let root =
            std::env::temp_dir().join(format!("emet_host_values_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let project = SecretProject { root };
        project.write(
            "secretspec.toml",
            "[project]\nname = \"emet-test\"\nrevision = \"1.0\"\nrequire_reason = false\n\n\
             [profiles.default]\nTOKEN = { description = \"a registry token\" }\n",
        );
        project.write(".env", "TOKEN=\"s3cret\"\n");
        project.write("fleet.key", FLEET_KEY);
        project
    }

    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.root.join(rel);
        fs::write(&path, contents).unwrap();
        path
    }

    fn compile_error(&self, src: &str) -> String {
        let entry = self.write("app.emet", src);
        let options = SecretOptions {
            key_file: Some(self.root.join("fleet.key")),
            provider: Some("dotenv".to_string()),
            profile: Some("default".to_string()),
        };
        match compile_file_all_with(&entry, options) {
            Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
            Err(errors) => errors[0].msg.clone(),
        }
    }
}

impl Drop for SecretProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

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

fn compile_error(src: &str) -> String {
    match compile(src) {
        Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
        Err(e) => e.msg,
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
fn a_host_value_composes_through_join_and_interpolation() {
    let compiled = compile(&line_program(
        r#"String.join ":" [ "IMAGE=reg.example/app", "${Registry.latestTag "reg.example/app" ">=2, <3"}" ]"#,
    ))
    .unwrap();

    assert_eq!(
        only_line(&compiled.scrolls),
        &Text::composed(vec![
            Chunk::Lit("IMAGE=reg.example/app:".to_string()),
            Chunk::Resolve(HostValue::ImageTag {
                image: "reg.example/app".to_string(),
                range: ">=2, <3".to_string(),
                source: TagSource::Registry,
            }),
        ])
    );
}

#[test]
fn an_invalid_range_is_a_compile_error() {
    let msg = compile_error(&line_program(
        r#"Registry.latestTag "reg.example/app" "^1.x.y""#,
    ));

    assert!(msg.contains("`^1.x.y`"), "{msg}");
    assert!(msg.contains("range"), "{msg}");
}

#[test]
fn an_image_with_a_tag_is_a_compile_error() {
    let msg = compile_error(&line_program(r#"Registry.latestTag "reg/app:1" "^1""#));

    assert!(msg.contains("`reg/app:1`"), "{msg}");
}

#[test]
fn an_image_with_a_digest_is_a_compile_error() {
    let msg = compile_error(&line_program(
        r#"Registry.latestTag "reg/app@sha256:abc" "^1""#,
    ));

    assert!(msg.contains("`reg/app@sha256:abc`"), "{msg}");
}

#[test]
fn an_empty_image_is_a_compile_error() {
    let msg = compile_error(&line_program(r#"Registry.latestTag "" "^1""#));

    assert!(msg.contains("image"), "{msg}");
}

#[test]
fn a_registry_port_is_not_mistaken_for_a_tag() {
    let compiled = compile(&line_program(
        r#"Registry.latestTag "reg.example:5000/app" "^1""#,
    ))
    .unwrap();

    assert_eq!(
        only_line(&compiled.scrolls),
        &Text::composed(vec![Chunk::Resolve(HostValue::ImageTag {
            image: "reg.example:5000/app".to_string(),
            range: "^1".to_string(),
            source: TagSource::Registry,
        })])
    );
}

#[test]
fn a_host_value_cannot_be_compared() {
    let msg = compile_error(&line_program(
        r#"if Registry.latestTag "reg.example/app" "^1" == "1.0.0" then "yes" else "no""#,
    ));

    assert!(msg.contains("`==` cannot inspect"), "{msg}");
}

#[test]
fn a_host_value_cannot_be_transformed() {
    let msg = compile_error(&line_program(
        r#"String.toUpper (Registry.latestTag "reg.example/app" "^1")"#,
    ));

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
fn a_host_value_beside_a_secret_in_a_world_readable_file_is_refused() {
    let project = SecretProject::declaring_token("mixed_file");

    let msg = project.compile_error(&file_program(MIXED_TEXT, "0644"));

    assert!(msg.contains("carry a secret"), "{msg}");
}

#[test]
fn a_host_value_beside_a_secret_in_a_line_in_file_is_refused() {
    let project = SecretProject::declaring_token("mixed_line");

    let msg = project.compile_error(&line_program(MIXED_TEXT));

    assert!(msg.contains("carries a secret"), "{msg}");
}

#[test]
fn a_host_value_as_the_range_is_refused_naming_the_argument() {
    let msg = compile_error(&line_program(
        r#"Registry.latestTag "reg.example/app" (Registry.latestTag "reg.example/base" "^1")"#,
    ));

    assert!(
        msg.contains("`Registry.latestTag` needs a plain range"),
        "{msg}"
    );
}
