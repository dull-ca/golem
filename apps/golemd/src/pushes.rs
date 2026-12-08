use std::collections::BTreeSet;
use std::sync::Mutex;

use scroll_format::{Chunk, ContentId, Entry, Glyph, HostValue, Scroll, Secret, TagSource, Text};
use tracing::{debug, warn};

use crate::constant_time::token_matches;
use crate::image_tags::{tag_version, PushedVersions, TagLister};
use crate::reconciler::EnactError;
use crate::secrets::Keyring;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushRejected {
    UnknownHook,
    BadToken,
    OutOfRange,
    NotInRegistry,
    Unrecorded,
}

#[derive(Default)]
pub(crate) struct UnusableHookWarnings {
    warned: Mutex<(Option<ContentId>, BTreeSet<String>)>,
}

impl UnusableHookWarnings {
    fn first_for(&self, manifest: ContentId, hook: &str) -> bool {
        let mut warned = self.warned.lock().unwrap_or_else(|p| p.into_inner());
        let (warned_manifest, warned_hooks) = &mut *warned;
        if *warned_manifest != Some(manifest) {
            *warned_manifest = Some(manifest);
            warned_hooks.clear();
        }
        warned_hooks.insert(hook.to_string())
    }
}

pub(crate) struct AppliedScroll<'a> {
    pub scroll: &'a Scroll,
    pub content_id: ContentId,
}

struct PushedHole<'s> {
    unit_path: Vec<String>,
    image: &'s str,
    range: &'s str,
    token: &'s Secret,
}

pub(crate) fn vet_push(
    applied: Option<AppliedScroll<'_>>,
    keyring: &Keyring,
    tags: &dyn TagLister,
    warnings: &UnusableHookWarnings,
    hook: &str,
    presented_token: &str,
    version: &str,
) -> Result<Vec<Vec<String>>, PushRejected> {
    let Some(applied) = applied else {
        return Err(PushRejected::UnknownHook);
    };
    let holes = holes_pushed_by(applied.scroll, hook);
    if holes.is_empty() {
        return Err(PushRejected::UnknownHook);
    }
    match hook_token(keyring, hook, &holes) {
        Ok(expected) if token_matches(presented_token, &expected) => {}
        Ok(_) => return Err(PushRejected::BadToken),
        Err(unusable) => {
            if warnings.first_for(applied.content_id, hook) {
                warn!(hook, reason = %unusable, "push hook is unusable; every push to it is refused until the manifest changes");
            } else {
                debug!(hook, reason = %unusable, "push refused; the hook is unusable");
            }
            return Err(PushRejected::BadToken);
        }
    }
    let pushed = tag_version(version).ok_or(PushRejected::OutOfRange)?;
    if !holes.iter().all(|hole| range_admits(hole.range, &pushed)) {
        return Err(PushRejected::OutOfRange);
    }
    let images: BTreeSet<&str> = holes.iter().map(|hole| hole.image).collect();
    if images
        .into_iter()
        .any(|image| registry_lacks(tags, hook, image, &pushed))
    {
        return Err(PushRejected::NotInRegistry);
    }
    let mut units: Vec<Vec<String>> = Vec::new();
    for hole in holes {
        if !units.contains(&hole.unit_path) {
            units.push(hole.unit_path);
        }
    }
    Ok(units)
}

pub(crate) fn units_with_recorded_pushes(
    scroll: &Scroll,
    pushed: &dyn PushedVersions,
) -> Vec<Vec<String>> {
    let mut units: Vec<Vec<String>> = Vec::new();
    for (hook, hole) in pushed_holes(scroll) {
        if awaits_deployment(pushed, hook, &hole) && !units.contains(&hole.unit_path) {
            units.push(hole.unit_path);
        }
    }
    units
}

fn awaits_deployment(pushed: &dyn PushedVersions, hook: &str, hole: &PushedHole<'_>) -> bool {
    match pushed.recorded_push(hook) {
        Ok(None) => false,
        Ok(Some(recorded)) => {
            tag_version(&recorded.version).is_some_and(|version| range_admits(hole.range, &version))
                && recorded.deployed_tag(hole.image).is_none()
        }
        Err(_) => true,
    }
}

fn holes_pushed_by<'s>(scroll: &'s Scroll, hook: &str) -> Vec<PushedHole<'s>> {
    pushed_holes(scroll)
        .into_iter()
        .filter(|(hole_hook, _)| *hole_hook == hook)
        .map(|(_, hole)| hole)
        .collect()
}

fn pushed_holes(scroll: &Scroll) -> Vec<(&str, PushedHole<'_>)> {
    let mut holes = Vec::new();
    for unit in scroll.leaf_units() {
        for text in unit.glyphs.iter().filter_map(resolvable_text) {
            for chunk in text.chunks() {
                if let Chunk::Resolve(HostValue::ImageTag {
                    image,
                    range,
                    source: TagSource::Pushed { hook, token },
                }) = chunk
                {
                    holes.push((
                        hook.as_str(),
                        PushedHole {
                            unit_path: unit.path.clone(),
                            image,
                            range,
                            token,
                        },
                    ));
                }
            }
        }
    }
    holes
}

fn resolvable_text(glyph: &Glyph) -> Option<&Text> {
    match glyph {
        Glyph::Filesystem {
            entry: Entry::File { contents, .. },
            ..
        } => Some(contents),
        Glyph::LineInFile { line, .. } => Some(line),
        _ => None,
    }
}

fn hook_token(keyring: &Keyring, hook: &str, holes: &[PushedHole<'_>]) -> Result<String, String> {
    let mut opened = holes
        .iter()
        .map(|hole| open_hook_token(keyring, hook, hole.token))
        .collect::<Result<Vec<String>, String>>()?;
    if opened.iter().any(String::is_empty) {
        return Err("the hook token is empty".to_string());
    }
    if opened.windows(2).any(|pair| pair[0] != pair[1]) {
        return Err("the holes that use this hook are sealed with different tokens".to_string());
    }
    Ok(opened.swap_remove(0))
}

fn open_hook_token(keyring: &Keyring, hook: &str, sealed: &Secret) -> Result<String, String> {
    let hole = Text::composed(vec![Chunk::Hole(sealed.clone())]);
    keyring
        .open(&hole, &format!("push hook {hook}"))
        .map(|token| token.into_owned())
        .map_err(|error| match error {
            EnactError::Fatal(reason) | EnactError::Retryable(reason) => reason,
        })
}

fn range_admits(range: &str, pushed: &semver::Version) -> bool {
    semver::VersionReq::parse(range).is_ok_and(|requirement| requirement.matches(pushed))
}

fn registry_lacks(tags: &dyn TagLister, hook: &str, image: &str, pushed: &semver::Version) -> bool {
    match tags.list_tags(image) {
        Ok(listed) => !listed
            .iter()
            .any(|tag| tag_version(tag).as_ref() == Some(pushed)),
        Err(reason) => {
            warn!(hook, image, reason = %reason, "push accepted unchecked; the registry could not be listed");
            false
        }
    }
}
