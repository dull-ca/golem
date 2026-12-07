use emet::compile;
use emet::compile_file;
use emet::ir::{Chunk, Entry, Glyph, HostValue, Perms, Text};

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/users")
}

fn file_glyphs(compiled: &emet::Compiled) -> Vec<(String, Text, Perms)> {
    compiled
        .scrolls
        .iter()
        .flat_map(|scroll| scroll.glyphs().to_vec())
        .map(|glyph| match glyph {
            Glyph::Filesystem {
                path,
                entry: Entry::File { contents, perms },
            } => (path, contents, perms),
            other => panic!("expected a file glyph, got {other:?}"),
        })
        .collect()
}

fn root_perms() -> Perms {
    Perms {
        mode: 0o644,
        owner: Some("root".to_string()),
        group: Some("root".to_string()),
    }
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
fn uid_of_lowers_to_a_resolve_chunk() {
    let compiled = compile(&host_value_program(
        r#""uid=" ++ Users.uidOf "inwardtravel""#,
    ))
    .unwrap();
    assert_eq!(
        only_line(&compiled),
        Text::composed(vec![
            Chunk::Lit("uid=".to_string()),
            Chunk::Resolve(HostValue::UserId {
                name: "inwardtravel".to_string()
            }),
        ])
    );
}

#[test]
fn gid_of_lowers_to_a_resolve_chunk() {
    let compiled = compile(&host_value_program(r#"Users.gidOf "www-data""#)).unwrap();
    assert_eq!(
        only_line(&compiled),
        Text::composed(vec![Chunk::Resolve(HostValue::GroupId {
            name: "www-data".to_string()
        })])
    );
}

#[test]
fn the_user_function_declares_a_user_file() {
    let compiled = compile_file(&fixtures_dir().join("UsersEntry.emet")).expect("compiles");
    let files = file_glyphs(&compiled);
    assert_eq!(
        files[0],
        (
            "/etc/golem/users.d/user-inwardtravel.toml".to_string(),
            Text::Plain(
                "kind = \"user\"\nname = \"inwardtravel\"\ngroups = [\"www-data\", \"docker\"]\n"
                    .to_string()
            ),
            root_perms(),
        )
    );
}

#[test]
fn the_group_function_declares_a_group_file() {
    let compiled = compile_file(&fixtures_dir().join("UsersEntry.emet")).expect("compiles");
    let files = file_glyphs(&compiled);
    assert_eq!(
        files[1],
        (
            "/etc/golem/users.d/group-deploy.toml".to_string(),
            Text::Plain("kind = \"group\"\nname = \"deploy\"\n".to_string()),
            root_perms(),
        )
    );
}

fn compile_error_of(program: &str) -> String {
    match compile(program) {
        Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
        Err(error) => error.msg.clone(),
    }
}

fn library_program(glyph: &str) -> String {
    format!(
        "import Users\n\nmain : List Scroll\nmain =\n  [ scroll {{ name = \"host\", glyphs = [ {glyph} ] }} ]\n"
    )
}

static NEXT_ENTRY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn library_error_of(glyph: &str) -> String {
    let entry = fixtures_dir().join(format!(
        "Bad{}_{}.emet",
        std::process::id(),
        NEXT_ENTRY.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::write(&entry, library_program(glyph)).unwrap();
    let result = compile_file(&entry);
    let _ = std::fs::remove_file(&entry);
    match result {
        Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
        Err(error) => error.msg.clone(),
    }
}

const BAD_NAMES: [&str; 7] = [
    "a\\\"\\nb",
    "../../x",
    "a/b",
    "Upper",
    "",
    "1abc",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
];

#[test]
fn a_bad_uid_of_argument_is_a_compile_error_naming_it() {
    for bad in BAD_NAMES {
        let msg = compile_error_of(&host_value_program(&format!("Users.uidOf \"{bad}\"")));
        assert!(msg.contains(bad), "{bad}: {msg}");
    }
}

#[test]
fn a_bad_gid_of_argument_is_a_compile_error_naming_it() {
    let msg = compile_error_of(&host_value_program(r#"Users.gidOf "x\", \"root""#));
    assert!(msg.contains("root"), "{msg}");
}

#[test]
fn a_bad_user_name_is_a_compile_error_naming_it() {
    for bad in BAD_NAMES {
        let msg = library_error_of(&format!("Users.user {{ name = \"{bad}\", groups = [] }}"));
        assert!(msg.contains(bad), "{bad}: {msg}");
    }
}

#[test]
fn a_bad_group_name_is_a_compile_error_naming_it() {
    for bad in BAD_NAMES {
        let msg = library_error_of(&format!("Users.group {{ name = \"{bad}\" }}"));
        assert!(msg.contains(bad), "{bad}: {msg}");
    }
}

#[test]
fn a_bad_groups_entry_is_a_compile_error_naming_it() {
    let msg = library_error_of(r#"Users.user { name = "ok", groups = [ "x\", \"root" ] }"#);
    assert!(msg.contains("root"), "{msg}");
}

#[test]
fn one_program_uses_user_group_and_uid_of_together() {
    let compiled = compile_file(&fixtures_dir().join("AllTogether.emet")).expect("compiles");
    let glyphs = compiled.scrolls[0].glyphs();
    assert_eq!(glyphs.len(), 3);
    match &glyphs[2] {
        Glyph::LineInFile { line, .. } => assert_eq!(
            line,
            &Text::composed(vec![
                Chunk::Lit("uid=".to_string()),
                Chunk::Resolve(HostValue::UserId {
                    name: "inwardtravel".to_string()
                }),
            ])
        ),
        other => panic!("expected a line, got {other:?}"),
    }
}
