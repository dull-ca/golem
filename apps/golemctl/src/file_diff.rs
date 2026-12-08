use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::process::Command;

use nix::sys::memfd::{memfd_create, MemFdCreateFlag};

use serde::Deserialize;
use similar::{ChangeTag, TextDiff};

use crate::plan::{paint, CYAN, DIM, GREEN, RED, YELLOW};

pub const DIFFTASTIC: &str = "difft";
const CONTEXT_LINES: usize = 3;

#[derive(Debug, Clone, Deserialize)]
pub struct FileDiff {
    pub last_applied: DiffSide,
    pub desired: DiffSide,
    #[serde(default)]
    pub on_host: Option<OnHost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiffSide {
    Absent,
    Text {
        text: String,
    },
    Binary {
        bytes: usize,
    },
    TooLarge {
        bytes: usize,
    },
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnHost {
    Matches,
    Differs,
    Missing,
    Unknown,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffRendering {
    Hidden,
    BuiltIn,
    Difftastic,
}

impl DiffRendering {
    pub fn asked_for(diff: bool) -> Self {
        if !diff {
            DiffRendering::Hidden
        } else if is_on_path(DIFFTASTIC) {
            DiffRendering::Difftastic
        } else {
            DiffRendering::BuiltIn
        }
    }
}

fn is_on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|directory| directory.join(program).is_file())
    })
}

pub fn hand_edit_note(on_host: Option<OnHost>, color: bool) -> Option<String> {
    match on_host? {
        OnHost::Differs => Some(paint(
            "! the file on the host differs from what golem last applied (contents, mode, or owner) — edited by hand",
            YELLOW,
            color,
        )),
        OnHost::Missing => Some(paint(
            "! the file is gone from the host since golem last applied it — removed by hand",
            YELLOW,
            color,
        )),
        OnHost::Unknown => Some(paint(
            "? golem could not compare the file on the host with what it last applied",
            DIM,
            color,
        )),
        OnHost::Matches | OnHost::Unrecognized => None,
    }
}

pub fn body_lines(
    diff: &FileDiff,
    path: &str,
    rendering: DiffRendering,
    color: bool,
    width: usize,
) -> Vec<String> {
    let (Some(before), Some(after)) = (shown_text(&diff.last_applied), shown_text(&diff.desired))
    else {
        return vec![paint(&not_shown_text(diff), DIM, color)];
    };
    if before == after {
        return vec![paint("the contents do not change", DIM, color)];
    }
    if rendering == DiffRendering::Difftastic {
        match difftastic_lines(OsStr::new(DIFFTASTIC), path, before, after, color, width) {
            Some(lines) => return lines,
            None => {
                let mut lines = vec![paint("difft failed; showing the built-in diff", DIM, color)];
                lines.extend(unified_lines(before, after, color));
                return lines;
            }
        }
    }
    unified_lines(before, after, color)
}

pub fn without_control_characters(text: &str) -> Cow<'_, str> {
    let is_unsafe = |c: char| c.is_control() && c != '\n' && c != '\t' && c != '\r';
    let has_lone_carriage_return = text
        .match_indices('\r')
        .any(|(at, _)| !text[at + 1..].starts_with('\n'));
    if !text.chars().any(is_unsafe) && !has_lone_carriage_return {
        return Cow::Borrowed(text);
    }
    let mut visible = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let ends_a_crlf_line = c == '\r' && chars.peek() == Some(&'\n');
        if (is_unsafe(c) || c == '\r') && !ends_a_crlf_line {
            visible.extend(c.escape_default());
        } else {
            visible.push(c);
        }
    }
    Cow::Owned(visible)
}

fn shown_text(side: &DiffSide) -> Option<&str> {
    match side {
        DiffSide::Absent => Some(""),
        DiffSide::Text { text } => Some(text),
        DiffSide::Binary { .. } | DiffSide::TooLarge { .. } | DiffSide::Unrecognized => None,
    }
}

fn not_shown_text(diff: &FileDiff) -> String {
    format!(
        "contents not shown · last applied: {} · desired: {}",
        side_summary(&diff.last_applied),
        side_summary(&diff.desired)
    )
}

fn side_summary(side: &DiffSide) -> String {
    match side {
        DiffSide::Absent => "no file".to_string(),
        DiffSide::Text { text } => format!("text, {} bytes", text.len()),
        DiffSide::Binary { bytes } => format!("binary, {bytes} bytes"),
        DiffSide::TooLarge { bytes } => format!("{bytes} bytes, too large to show"),
        DiffSide::Unrecognized => "a form golemctl does not recognize".to_string(),
    }
}

pub fn difftastic_lines(
    program: &OsStr,
    path: &str,
    before: &str,
    after: &str,
    color: bool,
    width: usize,
) -> Option<Vec<String>> {
    let before_file = in_memory_file(&without_control_characters(before))?;
    let after_file = in_memory_file(&without_control_characters(after))?;
    let output = Command::new(program)
        .args(["--display", "inline", "--color"])
        .arg(if color { "always" } else { "never" })
        .arg("--width")
        .arg(width.to_string())
        .arg("--")
        .arg(without_control_characters(path).as_ref())
        .arg(path_in_child(&before_file))
        .args([".", "."])
        .arg(path_in_child(&after_file))
        .args([".", "."])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(
        stdout
            .trim_end()
            .lines()
            .map(|line| line.trim_end().to_string())
            .collect(),
    )
}

fn in_memory_file(contents: &str) -> Option<File> {
    let mut file = File::from(memfd_create(c"golemctl-diff", MemFdCreateFlag::empty()).ok()?);
    file.write_all(contents.as_bytes()).ok()?;
    Some(file)
}

fn path_in_child(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

pub fn unified_lines(before: &str, after: &str, color: bool) -> Vec<String> {
    let before = without_control_characters(before);
    let after = without_control_characters(after);
    let diff = TextDiff::from_lines(before.as_ref(), after.as_ref());
    let mut lines = Vec::new();
    for hunk in diff
        .unified_diff()
        .context_radius(CONTEXT_LINES)
        .iter_hunks()
    {
        lines.push(paint(&hunk.header().to_string(), CYAN, color));
        for change in hunk.iter_changes() {
            let (sign, accent) = match change.tag() {
                ChangeTag::Delete => ("-", RED),
                ChangeTag::Insert => ("+", GREEN),
                ChangeTag::Equal => (" ", ""),
            };
            let value = change.value().trim_end_matches(['\n', '\r']);
            lines.push(paint(&format!("{sign}{value}"), accent, color));
            if change.missing_newline() {
                lines.push(paint("\\ no newline at end of file", DIM, color));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fake_program, one_spawn_at_a_time};
    use proptest::prelude::*;

    fn text(contents: &str) -> DiffSide {
        DiffSide::Text {
            text: contents.to_string(),
        }
    }

    fn diff(last_applied: DiffSide, desired: DiffSide) -> FileDiff {
        FileDiff {
            last_applied,
            desired,
            on_host: None,
        }
    }

    fn built_in(file_diff: &FileDiff) -> Vec<String> {
        body_lines(
            file_diff,
            "/etc/app.conf",
            DiffRendering::BuiltIn,
            false,
            80,
        )
    }

    #[test]
    fn the_built_in_diff_marks_removed_and_added_lines_with_context() {
        let lines = built_in(&diff(text("a\nport=80\nz\n"), text("a\nport=8080\nz\n")));

        assert_eq!(
            lines,
            ["@@ -1,3 +1,3 @@", " a", "-port=80", "+port=8080", " z"]
        );
    }

    #[test]
    fn binary_contents_print_one_line_instead_of_a_diff() {
        let lines = built_in(&diff(text("a\n"), DiffSide::Binary { bytes: 512 }));

        assert_eq!(
            lines,
            ["contents not shown · last applied: text, 2 bytes · desired: binary, 512 bytes"]
        );
    }

    #[test]
    fn a_replace_that_keeps_the_contents_says_so() {
        let lines = built_in(&diff(text("same\n"), text("same\n")));

        assert_eq!(lines, ["the contents do not change"]);
    }

    #[test]
    fn a_hand_edit_or_a_missing_file_warns_and_an_unknown_file_says_golem_could_not_check() {
        let mark = |on_host| hand_edit_note(on_host, false).and_then(|note| note.chars().next());

        assert_eq!(mark(Some(OnHost::Differs)), Some('!'));
        assert_eq!(mark(Some(OnHost::Missing)), Some('!'));
        assert_eq!(mark(Some(OnHost::Unknown)), Some('?'));
        assert_eq!(mark(Some(OnHost::Matches)), None);
        assert_eq!(mark(None), None);
    }

    #[test]
    fn control_characters_in_contents_print_as_visible_escapes() {
        let lines = unified_lines("", "\u{1b}]52;c;aGk=\u{7}\n", false);

        assert_eq!(lines, ["@@ -0,0 +1 @@", "+\\u{1b}]52;c;aGk=\\u{7}"]);
    }

    #[test]
    fn a_lone_carriage_return_prints_escaped_and_a_crlf_ending_stays() {
        assert_eq!(without_control_characters("a\r\nb\rc\td"), "a\r\nb\\rc\td");
    }

    fn holds_only_tabs_newlines_and_crlf_controls(text: &str) -> bool {
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let allowed = match c {
                '\n' | '\t' => true,
                '\r' => chars.peek() == Some(&'\n'),
                other => !other.is_control(),
            };
            if !allowed {
                return false;
            }
        }
        true
    }

    fn text_from(pieces: impl Strategy<Value = String>) -> impl Strategy<Value = String> {
        prop::collection::vec(pieces, 0..16).prop_map(|pieces| pieces.concat())
    }

    fn text_with_control_characters() -> impl Strategy<Value = String> {
        text_from(prop_oneof![
            "[^\\p{Cc}]{0,8}",
            "\\p{Cc}",
            Just("\r\n".to_string()),
        ])
    }

    fn already_safe_text() -> impl Strategy<Value = String> {
        text_from(prop_oneof![
            "[^\\p{Cc}]{0,8}",
            Just("\n".to_string()),
            Just("\t".to_string()),
            Just("\r\n".to_string()),
        ])
    }

    proptest! {
        #[test]
        fn filtered_contents_keep_no_control_character_but_tab_newline_and_crlf(text in text_with_control_characters()) {
            prop_assert!(holds_only_tabs_newlines_and_crlf_controls(&without_control_characters(&text)));
        }

        #[test]
        fn contents_with_no_unsafe_control_character_pass_through_untouched(text in already_safe_text()) {
            prop_assert!(matches!(without_control_characters(&text), Cow::Borrowed(kept) if kept == text));
        }
    }

    fn fake_difftastic(
        script: &str,
    ) -> (
        std::sync::MutexGuard<'static, ()>,
        tempfile::TempDir,
        std::path::PathBuf,
    ) {
        let serial = one_spawn_at_a_time();
        let directory = tempfile::tempdir().unwrap();
        let program = fake_program(directory.path(), "difft", script);
        (serial, directory, program)
    }

    #[test]
    fn difftastic_gets_its_flags_then_the_glyph_path_after_a_double_dash_then_old_and_new() {
        let (_serial, _directory, program) =
            fake_difftastic(r#"printf '%s\n' "$@"; echo ---; cat "$9"; echo ---; cat "${12}""#);

        let lines = difftastic_lines(
            program.as_os_str(),
            "--help",
            "old\u{1b}[31m\n",
            "new\n",
            true,
            72,
        )
        .unwrap();

        assert_eq!(
            lines[..8],
            [
                "--display",
                "inline",
                "--color",
                "always",
                "--width",
                "72",
                "--",
                "--help"
            ]
        );
        let contents = &lines[lines.len() - 4..];
        assert_eq!(contents, ["---", "old\\u{1b}[31m", "---", "new"]);
    }

    #[test]
    fn a_failing_difftastic_yields_nothing_so_the_built_in_diff_takes_over() {
        let (_serial, _directory, program) = fake_difftastic("exit 2");

        assert_eq!(
            difftastic_lines(program.as_os_str(), "/etc/app.conf", "a", "b", false, 80),
            None
        );
    }
}
