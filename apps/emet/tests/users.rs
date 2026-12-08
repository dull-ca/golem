use emet::compile;
use emet::compile_file;
use emet::ir::{Chunk, Entry, Glyph, Perms, Text};
use scroll_format::testing::{group_id, user_id};

mod common;
use common::project::Project;
use common::{err, fixtures_dir, line_program, only_line};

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

#[test]
fn uid_of_and_gid_of_lower_to_resolve_chunks() {
    let compiled = compile(&line_program(
        r#""uid=" ++ Users.uidOf "inwardtravel" ++ ":" ++ Users.gidOf "www-data""#,
    ))
    .unwrap();
    assert_eq!(
        only_line(&compiled.scrolls),
        &Text::composed(vec![
            Chunk::Lit("uid=".to_string()),
            user_id("inwardtravel"),
            Chunk::Lit(":".to_string()),
            group_id("www-data"),
        ])
    );
}

#[test]
fn the_users_library_declares_user_and_group_files_beside_uid_of() {
    let compiled = compile_file(&fixtures_dir("users").join("UsersEntry.emet")).expect("compiles");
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
                line: Text::composed(vec![
                    Chunk::Lit("uid=".to_string()),
                    user_id("inwardtravel")
                ]),
            },
        ]
    );
}

fn library_error_of(glyph: &str) -> String {
    let project = Project::new().with_library();
    let entry = project.write(
        "Main.emet",
        &format!(
            "import Users\n\nmain : List Scroll\nmain =\n  [ scroll {{ name = \"host\", glyphs = [ {glyph} ] }} ]\n"
        ),
    );
    match compile_file(&entry) {
        Ok(compiled) => panic!("expected a compile error, got {:?}", compiled.scrolls),
        Err(error) => error.msg,
    }
}

#[test]
fn a_bad_uid_of_argument_is_a_compile_error_naming_it() {
    let msg = err(&line_program(r#"Users.uidOf "../../x""#)).msg;
    assert!(msg.contains("../../x"), "{msg}");
}

#[test]
fn a_bad_gid_of_argument_is_a_compile_error_naming_it() {
    let msg = err(&line_program(r#"Users.gidOf "x\", \"root""#)).msg;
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
