use emet::compile;
use emet::compile_file;
use emet::ir::{Chunk, Entry, Glyph, HostValue, Perms, Text};

mod common;
use common::project::Project;

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/users")
}

fn library_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lib")
}

fn declaration(path: &str, body: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::Plain(body.to_string()),
            perms: Perms {
                mode: 0o644,
                owner: Some("root".to_string()),
                group: Some("root".to_string()),
            },
        },
    }
}

fn uid_of(name: &str) -> Chunk {
    Chunk::Resolve(HostValue::UserId {
        name: name.to_string(),
    })
}

fn host_value_program(expression: &str) -> String {
    format!(
        r#"main : List Scroll
main =
  [ scroll
      {{ name = "app"
      , glyphs =
          [ lineInFile {{ path = "/etc/app.env", line = {expression} }}
          ]
      }}
  ]
"#
    )
}

fn only_line(compiled: &emet::Compiled) -> Text {
    match &compiled.scrolls[0].glyphs()[0] {
        Glyph::LineInFile { line, .. } => line.clone(),
        other => panic!("expected a line, got {other:?}"),
    }
}

#[test]
fn uid_of_and_gid_of_lower_to_resolve_chunks() {
    let compiled = compile(&host_value_program(
        r#""uid=" ++ Users.uidOf "inwardtravel" ++ ":" ++ Users.gidOf "www-data""#,
    ))
    .unwrap();
    assert_eq!(
        only_line(&compiled),
        Text::composed(vec![
            Chunk::Lit("uid=".to_string()),
            uid_of("inwardtravel"),
            Chunk::Lit(":".to_string()),
            Chunk::Resolve(HostValue::GroupId {
                name: "www-data".to_string()
            }),
        ])
    );
}

#[test]
fn the_users_library_declares_user_and_group_files_beside_uid_of() {
    let compiled = compile_file(&fixtures_dir().join("UsersEntry.emet")).expect("compiles");
    assert_eq!(
        compiled.scrolls[0].glyphs(),
        &[
            declaration(
                "/etc/golem/users.d/user-inwardtravel.toml",
                "kind = \"user\"\nname = \"inwardtravel\"\ngroups = [\"www-data\", \"docker\"]\n",
            ),
            declaration(
                "/etc/golem/users.d/group-deploy.toml",
                "kind = \"group\"\nname = \"deploy\"\n",
            ),
            Glyph::LineInFile {
                path: "/etc/app.env".to_string(),
                line: Text::composed(vec![Chunk::Lit("uid=".to_string()), uid_of("inwardtravel")]),
            },
        ]
    );
}

fn compile_error_of(program: &str) -> String {
    match compile(program) {
        Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
        Err(error) => error.msg.clone(),
    }
}

fn library_error_of(glyph: &str) -> String {
    let project = Project::new();
    project.write(
        "emet.json",
        &format!(
            r#"{{ "source-directories": [{:?}] }}"#,
            library_dir().to_str().unwrap()
        ),
    );
    let entry = project.write(
        "Main.emet",
        &format!(
            "import Users\n\nmain : List Scroll\nmain =\n  [ scroll {{ name = \"host\", glyphs = [ {glyph} ] }} ]\n"
        ),
    );
    match compile_file(&entry) {
        Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
        Err(error) => error.msg.clone(),
    }
}

#[test]
fn a_bad_uid_of_argument_is_a_compile_error_naming_it() {
    let msg = compile_error_of(&host_value_program(r#"Users.uidOf "../../x""#));
    assert!(msg.contains("../../x"), "{msg}");
}

#[test]
fn a_bad_gid_of_argument_is_a_compile_error_naming_it() {
    let msg = compile_error_of(&host_value_program(r#"Users.gidOf "x\", \"root""#));
    assert!(msg.contains("root"), "{msg}");
}

#[test]
fn a_bad_user_name_is_a_compile_error_naming_it() {
    let msg = library_error_of(r#"Users.user { name = "a/b", groups = [] }"#);
    assert!(msg.contains("a/b"), "{msg}");
}

#[test]
fn a_bad_groups_entry_is_a_compile_error_naming_it() {
    let msg = library_error_of(r#"Users.user { name = "ok", groups = [ "x\", \"root" ] }"#);
    assert!(msg.contains("root"), "{msg}");
}
