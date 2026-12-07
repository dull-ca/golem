use std::collections::BTreeMap;
use std::fmt;

use scroll_format::{Contents, Entry, Glyph, HostValue, Scroll, TagSource};
use serde::Deserialize;

use crate::host::CommandRunner;
use crate::reconciler::EnactError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagError {
    SkopeoFailed { image: String, detail: String },
    MalformedListing { image: String, detail: String },
    NoRegistry { image: String, reason: String },
}

impl fmt::Display for TagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TagError::SkopeoFailed { image, detail } => {
                write!(f, "skopeo list-tags docker://{image} failed: {detail}")
            }
            TagError::MalformedListing { image, detail } => write!(
                f,
                "skopeo list-tags docker://{image} printed an unreadable listing: {detail}"
            ),
            TagError::NoRegistry { image, reason } => {
                write!(f, "cannot list tags of {image}: {reason}")
            }
        }
    }
}

impl std::error::Error for TagError {}

pub trait TagLister: Send + Sync {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError>;
}

impl<T: TagLister + ?Sized> TagLister for std::sync::Arc<T> {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        (**self).list_tags(image)
    }
}

pub trait PushedVersions: Send + Sync {
    fn pushed_tag(&self, image: &str) -> Option<String>;
}

pub struct NoPushes;

impl PushedVersions for NoPushes {
    fn pushed_tag(&self, _image: &str) -> Option<String> {
        None
    }
}

pub struct NoRegistry {
    reason: String,
}

impl NoRegistry {
    pub fn because(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl TagLister for NoRegistry {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        Err(TagError::NoRegistry {
            image: image.to_string(),
            reason: self.reason.clone(),
        })
    }
}

pub struct SkopeoTags<R: CommandRunner> {
    runner: R,
}

impl<R: CommandRunner> SkopeoTags<R> {
    pub fn new(runner: R) -> Self {
        Self { runner }
    }
}

#[derive(Deserialize)]
struct SkopeoListing {
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<String>>,
}

impl<R: CommandRunner> TagLister for SkopeoTags<R> {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        let skopeo_failed = |detail: String| TagError::SkopeoFailed {
            image: image.to_string(),
            detail,
        };
        let reference = format!("docker://{image}");
        let output = self
            .runner
            .run(
                "skopeo",
                &["--command-timeout", "30s", "list-tags", &reference],
            )
            .map_err(|error| match error {
                EnactError::Retryable(detail) | EnactError::Fatal(detail) => skopeo_failed(detail),
            })?;
        if !output.succeeded() {
            return Err(skopeo_failed(format!(
                "exit {}: {}",
                output.status,
                output.stderr.trim()
            )));
        }
        serde_json::from_str::<SkopeoListing>(&output.stdout)
            .map(|listing| listing.tags.unwrap_or_default())
            .map_err(|error| TagError::MalformedListing {
                image: image.to_string(),
                detail: error.to_string(),
            })
    }
}

pub fn highest_in_range(range: &semver::VersionReq, tags: &[String]) -> Option<String> {
    tags.iter()
        .filter_map(|tag| {
            let version = semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
            range.matches(&version).then_some((version, tag))
        })
        .max_by(|(left, left_tag), (right, right_tag)| {
            left.cmp(right).then_with(|| right_tag.cmp(left_tag))
        })
        .map(|(_, tag)| tag.clone())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub unit_path: Vec<String>,
    pub image: String,
    pub range: String,
    pub tag: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedScroll {
    pub scroll: Scroll,
    pub failures: BTreeMap<Vec<String>, String>,
    pub picks: Vec<Pick>,
}

pub fn resolve_scroll(
    scroll: &Scroll,
    tags: &dyn TagLister,
    pushed: &dyn PushedVersions,
) -> ResolvedScroll {
    let mut resolver = TagResolver {
        tags,
        pushed,
        listings: BTreeMap::new(),
    };
    let mut resolved = ResolvedScroll {
        scroll: scroll.clone(),
        failures: BTreeMap::new(),
        picks: Vec::new(),
    };
    resolve_level(
        &mut resolved.scroll,
        &mut Vec::new(),
        &mut resolver,
        &mut resolved.failures,
        &mut resolved.picks,
    );
    resolved
}

fn resolve_level(
    scroll: &mut Scroll,
    path: &mut Vec<String>,
    resolver: &mut TagResolver<'_>,
    failures: &mut BTreeMap<Vec<String>, String>,
    picks: &mut Vec<Pick>,
) {
    path.push(scroll.name.clone());
    match &mut scroll.contents {
        Contents::Glyphs(glyphs) => match resolve_unit(glyphs, path, resolver) {
            Ok((resolved_glyphs, unit_picks)) => {
                *glyphs = resolved_glyphs;
                picks.extend(unit_picks);
            }
            Err(failure) => {
                failures.insert(path.clone(), failure);
            }
        },
        Contents::Groups(children) => {
            for child in children {
                resolve_level(child, path, resolver, failures, picks);
            }
        }
    }
    path.pop();
}

fn resolve_unit(
    glyphs: &[Glyph],
    unit_path: &[String],
    resolver: &mut TagResolver<'_>,
) -> Result<(Vec<Glyph>, Vec<Pick>), String> {
    let mut unit_picks: Vec<Pick> = Vec::new();
    let mut resolve_value = |value: &HostValue| {
        let HostValue::ImageTag {
            image,
            range,
            source,
        } = value;
        let tag = resolver
            .tag_for(image, range, source)
            .map_err(|reason| format!("cannot resolve {image} {range}: {reason}"))?;
        let pick = Pick {
            unit_path: unit_path.to_vec(),
            image: image.clone(),
            range: range.clone(),
            tag: tag.clone(),
        };
        if !unit_picks.contains(&pick) {
            unit_picks.push(pick);
        }
        Ok::<String, String>(tag)
    };
    let resolved = glyphs
        .iter()
        .map(|glyph| resolve_glyph(glyph, &mut resolve_value))
        .collect::<Result<Vec<_>, String>>()?;
    Ok((resolved, unit_picks))
}

fn resolve_glyph(
    glyph: &Glyph,
    resolve_value: &mut impl FnMut(&HostValue) -> Result<String, String>,
) -> Result<Glyph, String> {
    Ok(match glyph {
        Glyph::Filesystem {
            path,
            entry: Entry::File { contents, perms },
        } => Glyph::Filesystem {
            path: path.clone(),
            entry: Entry::File {
                contents: contents.resolve(&mut *resolve_value)?,
                perms: perms.clone(),
            },
        },
        Glyph::LineInFile { path, line } => Glyph::LineInFile {
            path: path.clone(),
            line: line.resolve(&mut *resolve_value)?,
        },
        other => other.clone(),
    })
}

struct TagResolver<'a> {
    tags: &'a dyn TagLister,
    pushed: &'a dyn PushedVersions,
    listings: BTreeMap<String, Result<Vec<String>, TagError>>,
}

impl TagResolver<'_> {
    fn tag_for(&mut self, image: &str, range: &str, source: &TagSource) -> Result<String, String> {
        let requirement =
            semver::VersionReq::parse(range).map_err(|error| format!("invalid range: {error}"))?;
        let tags = self.tags;
        let listed = self
            .listings
            .entry(image.to_string())
            .or_insert_with(|| tags.list_tags(image))
            .as_ref()
            .map_err(TagError::to_string)?;
        pick_tag(source, &requirement, listed, image, self.pushed)
            .ok_or_else(|| "no tag matches the range".to_string())
    }
}

fn pick_tag(
    source: &TagSource,
    requirement: &semver::VersionReq,
    listed: &[String],
    _image: &str,
    _pushed: &dyn PushedVersions,
) -> Option<String> {
    match source {
        TagSource::Registry => highest_in_range(requirement, listed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::CommandOutput;
    use crate::reconciler::{EnactError, EnactResult};
    use crate::testing::FakeRegistry;
    use scroll_format::testing::{branch, file, image_tag, leaf};
    use scroll_format::{Chunk, Text};
    use std::sync::Mutex;

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn highest_in_range_picks_the_highest_matching_version_whatever_the_listing() {
        for (range, listed, picked) in [
            (
                "^1.3",
                &["latest", "1.3.9", "v1.4.2", "1.4.1", "2.0.0", "1.5.0-rc1"][..],
                Some("v1.4.2"),
            ),
            ("^1.4", &["1.4.0", "1.5.0-rc1"][..], Some("1.4.0")),
            (
                ">=1.5.0-rc0",
                &["1.4.0", "1.5.0-rc1"][..],
                Some("1.5.0-rc1"),
            ),
            ("^2", &["latest", "1.0.0", "3.1.0"][..], None),
            ("^1.4", &["v1.4.2", "1.4.2"][..], Some("1.4.2")),
            ("^1.4", &["1.4.2", "v1.4.2"][..], Some("1.4.2")),
        ] {
            let req = semver::VersionReq::parse(range).unwrap();
            assert_eq!(
                highest_in_range(&req, &tags(listed)).as_deref(),
                picked,
                "{range} over {listed:?}"
            );
        }
    }

    type Answer = Box<dyn Fn() -> EnactResult<CommandOutput> + Send + Sync>;

    struct ScriptedRunner {
        answer: Answer,
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl ScriptedRunner {
        fn answering(
            answer: impl Fn() -> EnactResult<CommandOutput> + Send + Sync + 'static,
        ) -> Self {
            Self {
                answer: Box::new(answer),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn exiting(status: i32, stdout: &'static str, stderr: &'static str) -> Self {
            Self::answering(move || {
                Ok(CommandOutput {
                    status,
                    stdout: stdout.to_string(),
                    stderr: stderr.to_string(),
                })
            })
        }
    }

    impl CommandRunner for ScriptedRunner {
        fn run(&self, program: &str, args: &[&str]) -> EnactResult<CommandOutput> {
            self.calls.lock().unwrap().push((
                program.to_string(),
                args.iter().map(|a| a.to_string()).collect(),
            ));
            (self.answer)()
        }
    }

    #[test]
    fn skopeo_json_is_parsed() {
        let skopeo = SkopeoTags::new(ScriptedRunner::exiting(
            0,
            r#"{"Repository":"r","Tags":["1.0.0"]}"#,
            "",
        ));
        assert_eq!(skopeo.list_tags("reg/app"), Ok(tags(&["1.0.0"])));
        assert_eq!(
            *skopeo.runner.calls.lock().unwrap(),
            vec![(
                "skopeo".to_string(),
                tags(&["--command-timeout", "30s", "list-tags", "docker://reg/app"])
            )]
        );
    }

    #[test]
    fn null_tags_read_as_an_empty_listing() {
        for stdout in [r#"{"Repository":"r","Tags":null}"#, r#"{"Repository":"r"}"#] {
            let skopeo = SkopeoTags::new(ScriptedRunner::exiting(0, stdout, ""));
            assert_eq!(skopeo.list_tags("reg/app"), Ok(Vec::new()), "{stdout}");
        }
    }

    #[test]
    fn a_skopeo_that_cannot_run_or_exits_nonzero_is_an_error_naming_why() {
        for (runner, named) in [
            (
                ScriptedRunner::answering(|| {
                    Err(EnactError::Retryable(
                        "No such file or directory (os error 2)".to_string(),
                    ))
                }),
                ["skopeo", "reg/app"],
            ),
            (
                ScriptedRunner::exiting(1, "", "unauthorized"),
                ["unauthorized", "reg/app"],
            ),
        ] {
            let error = SkopeoTags::new(runner).list_tags("reg/app").unwrap_err();
            for word in named {
                assert!(error.to_string().contains(word), "{error}");
            }
        }
    }

    fn quadlet(path: &str, image: &str, range: &str) -> Glyph {
        file(path, image_line(image, range))
    }

    fn image_line(image: &str, range: &str) -> Text {
        Text::composed(vec![
            Chunk::Lit(format!("Image={image}:")),
            image_tag(image, range),
        ])
    }

    fn unit_path(name: &str) -> Vec<String> {
        vec!["host".to_string(), name.to_string()]
    }

    #[test]
    fn one_listing_per_image_per_resolve() {
        let scroll = branch(
            "host",
            vec![
                leaf(
                    "web",
                    vec![
                        quadlet("/etc/a.container", "reg/app", "^1.3"),
                        Glyph::LineInFile {
                            path: "/etc/b".to_string(),
                            line: image_line("reg/app", "^1"),
                        },
                    ],
                ),
                leaf("api", vec![quadlet("/etc/c.container", "reg/app", "^1.3")]),
            ],
        );
        let registry = FakeRegistry::new();
        registry.publish("reg/app", &["1.3.0", "v1.4.2", "2.0.0"]);
        let resolved = resolve_scroll(&scroll, &registry, &NoPushes);
        assert_eq!(registry.listed(), tags(&["reg/app"]));
        assert!(resolved.failures.is_empty(), "{:?}", resolved.failures);
        assert_eq!(resolved.picks.len(), 3);
    }

    #[test]
    fn a_failed_hole_fails_only_its_unit_and_names_image_and_range() {
        let unmatched = leaf("old", vec![quadlet("/etc/o.container", "reg/app", "^7")]);
        let unparseable = leaf(
            "bad",
            vec![quadlet("/etc/x.container", "reg/app", "not a range")],
        );
        let healthy = leaf("web", vec![quadlet("/etc/a.container", "reg/app", "^1.3")]);
        let scroll = branch(
            "host",
            vec![unmatched.clone(), unparseable.clone(), healthy],
        );
        let registry = FakeRegistry::new();
        registry.publish("reg/app", &["1.3.0"]);
        let resolved = resolve_scroll(&scroll, &registry, &NoPushes);

        assert_eq!(
            resolved.failures.keys().cloned().collect::<Vec<_>>(),
            vec![unit_path("bad"), unit_path("old")]
        );
        for (path, range) in [(unit_path("old"), "^7"), (unit_path("bad"), "not a range")] {
            let message = &resolved.failures[&path];
            assert!(
                message.contains("reg/app") && message.contains(range),
                "{message}"
            );
        }
        let Contents::Groups(units) = &resolved.scroll.contents else {
            panic!("root stays a branch");
        };
        assert_eq!(units[0], unmatched);
        assert_eq!(units[1], unparseable);
        assert_eq!(
            resolved
                .picks
                .iter()
                .map(|p| &p.unit_path)
                .collect::<Vec<_>>(),
            vec![&unit_path("web")]
        );
    }
}
