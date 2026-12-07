use scroll_format::{content_id_of_glyph, Chunk, Entry, Glyph, Secret, Text};
use serde::Serialize;

use crate::journal::{GlyphOp, Outcome};
use crate::observe::Observation;

pub const SHOWN_BYTES_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDiffs {
    Omitted,
    Shown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    pub last_applied: DiffSide,
    pub desired: DiffSide,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_host: Option<OnHost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiffSide {
    Absent,
    Text { text: String },
    Binary { bytes: usize },
    TooLarge { bytes: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnHost {
    Matches,
    Differs,
    Missing,
    Unknown,
}

impl From<Observation> for OnHost {
    fn from(observation: Observation) -> Self {
        match observation {
            Observation::Realized => OnHost::Matches,
            Observation::Divergent => OnHost::Differs,
            Observation::Absent => OnHost::Missing,
            Observation::Unknown(_) => OnHost::Unknown,
        }
    }
}

pub fn is_diffable(op: &GlyphOp) -> bool {
    !matches!(op, GlyphOp::Noop { .. }) && file_contents(op.glyph()).is_some()
}

pub fn last_applied_file<'a>(prior: &'a [Outcome], op: &GlyphOp) -> Option<&'a Glyph> {
    let key = op.key();
    prior
        .iter()
        .find(|outcome| outcome.op.key() == key)
        .map(|outcome| outcome.op.glyph())
        .filter(|glyph| file_contents(glyph).is_some())
}

pub fn hand_edit_probe(last_applied: &Glyph) -> GlyphOp {
    GlyphOp::Noop {
        cid: content_id_of_glyph(last_applied),
        glyph: last_applied.clone(),
    }
}

pub fn file_diff(last_applied: Option<&Glyph>, op: &GlyphOp, on_host: Option<OnHost>) -> FileDiff {
    let desired = match op {
        GlyphOp::Remove { .. } => None,
        _ => Some(op.glyph()),
    };
    FileDiff {
        last_applied: side_of(last_applied),
        desired: side_of(desired),
        on_host,
    }
}

fn side_of(glyph: Option<&Glyph>) -> DiffSide {
    let Some(contents) = glyph.and_then(file_contents) else {
        return DiffSide::Absent;
    };
    let text = shown_without_secrets(contents);
    let bytes = text.len();
    if text.contains('\0') {
        DiffSide::Binary { bytes }
    } else if bytes > SHOWN_BYTES_LIMIT {
        DiffSide::TooLarge { bytes }
    } else {
        DiffSide::Text { text }
    }
}

fn file_contents(glyph: &Glyph) -> Option<&Text> {
    match glyph {
        Glyph::Filesystem {
            entry: Entry::File { contents, .. },
            ..
        } => Some(contents),
        _ => None,
    }
}

pub fn shown_without_secrets(text: &Text) -> String {
    match text {
        Text::Plain(plain) => plain.clone(),
        Text::Composed(chunks) => chunks.iter().map(shown_chunk).collect(),
    }
}

fn shown_chunk(chunk: &Chunk) -> String {
    match chunk {
        Chunk::Lit(literal) => literal.clone(),
        Chunk::Hole(Secret::Reference { provider, key }) => format!("‹secret: {provider}/{key}›"),
        Chunk::Hole(Secret::Sealed { key_id, ciphertext }) => {
            let fingerprint = blake3::hash(ciphertext).to_hex();
            format!("‹secret: sealed under {key_id} #{}›", &fingerprint[..8])
        }
        Chunk::Resolve(value) => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Inverse;
    use scroll_format::testing::{apt, directory, file};

    fn applied(glyph: Glyph) -> Outcome {
        let cid = content_id_of_glyph(&glyph);
        Outcome {
            op: GlyphOp::Install { cid, glyph },
            cid,
            inverse: Inverse::Nothing,
            changed: true,
        }
    }

    fn replace(glyph: Glyph) -> GlyphOp {
        GlyphOp::Replace {
            old_cid: content_id_of_glyph(&apt("unused")),
            new_cid: content_id_of_glyph(&glyph),
            glyph,
        }
    }

    #[test]
    fn a_removed_file_diffs_its_last_applied_contents_against_nothing() {
        let glyph = file("/etc/app.conf", "port=80\n");
        let prior = vec![applied(glyph.clone())];
        let op = GlyphOp::Remove {
            cid: content_id_of_glyph(&glyph),
            glyph,
        };

        let diff = file_diff(last_applied_file(&prior, &op), &op, None);

        assert_eq!(
            diff.last_applied,
            DiffSide::Text {
                text: "port=80\n".into()
            }
        );
        assert_eq!(diff.desired, DiffSide::Absent);
    }

    #[test]
    fn a_file_that_replaced_a_directory_has_no_last_applied_contents() {
        let prior = vec![applied(directory("/etc/app.conf"))];
        let op = replace(file("/etc/app.conf", "port=80\n"));

        assert_eq!(last_applied_file(&prior, &op), None);
    }

    #[test]
    fn only_a_changed_file_is_diffable() {
        let motd = file("/etc/motd", "hi\n");
        let cid = content_id_of_glyph(&motd);

        assert!(is_diffable(&GlyphOp::Install {
            cid,
            glyph: motd.clone()
        }));
        assert!(!is_diffable(&GlyphOp::Noop { cid, glyph: motd }));
        assert!(!is_diffable(&GlyphOp::Install {
            cid,
            glyph: directory("/etc/app")
        }));
    }

    #[test]
    fn a_secret_reference_shows_its_provider_and_key_in_place_of_a_value() {
        let reference = Text::composed(vec![
            Chunk::Lit("token=".into()),
            Chunk::Hole(Secret::Reference {
                provider: "vault".into(),
                key: "db".into(),
            }),
        ]);

        assert_eq!(
            shown_without_secrets(&reference),
            "token=‹secret: vault/db›"
        );
    }

    #[test]
    fn binary_or_oversized_contents_report_only_their_size() {
        let binary = file("/srv/blob", "a\0b");
        let large = file("/srv/big", "x".repeat(SHOWN_BYTES_LIMIT + 1));

        assert_eq!(side_of(Some(&binary)), DiffSide::Binary { bytes: 3 });
        assert_eq!(
            side_of(Some(&large)),
            DiffSide::TooLarge {
                bytes: SHOWN_BYTES_LIMIT + 1
            }
        );
    }
}
