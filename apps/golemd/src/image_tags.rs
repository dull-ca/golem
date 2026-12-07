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
    use scroll_format::{Chunk, Contents, Entry, Glyph, HostValue, Perms, TagSource, Text};
    use std::sync::Mutex;

    fn req(range: &str) -> semver::VersionReq {
        semver::VersionReq::parse(range).unwrap()
    }

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn highest_in_range_picks_1_4_2_from_mixed_tags() {
        let listed = tags(&["latest", "1.3.9", "v1.4.2", "1.4.1", "2.0.0", "1.5.0-rc1"]);
        assert_eq!(
            highest_in_range(&req("^1.3"), &listed),
            Some("v1.4.2".to_string())
        );
    }

    #[test]
    fn prerelease_only_when_named() {
        let listed = tags(&["1.4.0", "1.5.0-rc1"]);
        assert_eq!(
            highest_in_range(&req("^1.4"), &listed),
            Some("1.4.0".to_string())
        );
        assert_eq!(
            highest_in_range(&req(">=1.5.0-rc0"), &listed),
            Some("1.5.0-rc1".to_string())
        );
    }

    #[test]
    fn none_when_nothing_matches() {
        let listed = tags(&["latest", "1.0.0", "3.1.0"]);
        assert_eq!(highest_in_range(&req("^2"), &listed), None);
    }

    #[test]
    fn equal_versions_pick_the_same_tag_in_any_order() {
        for listed in [tags(&["v1.4.2", "1.4.2"]), tags(&["1.4.2", "v1.4.2"])] {
            assert_eq!(
                highest_in_range(&req("^1.4"), &listed),
                Some("1.4.2".to_string())
            );
        }
    }

    #[test]
    fn null_tags_read_as_an_empty_listing() {
        for stdout in [r#"{"Repository":"r","Tags":null}"#, r#"{"Repository":"r"}"#] {
            let skopeo = SkopeoTags::new(StdoutRunner(stdout));
            assert_eq!(skopeo.list_tags("reg/app"), Ok(Vec::new()), "{stdout}");
        }
    }

    struct StdoutRunner(&'static str);

    impl CommandRunner for StdoutRunner {
        fn run(&self, _program: &str, _args: &[&str]) -> EnactResult<CommandOutput> {
            Ok(CommandOutput {
                status: 0,
                stdout: self.0.to_string(),
                stderr: String::new(),
            })
        }
    }

    struct ScriptedRunner {
        answer: fn() -> EnactResult<CommandOutput>,
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl ScriptedRunner {
        fn answering(answer: fn() -> EnactResult<CommandOutput>) -> Self {
            Self {
                answer,
                calls: Mutex::new(Vec::new()),
            }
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
        let skopeo = SkopeoTags::new(ScriptedRunner::answering(|| {
            Ok(CommandOutput {
                status: 0,
                stdout: r#"{"Repository":"r","Tags":["1.0.0"]}"#.to_string(),
                stderr: String::new(),
            })
        }));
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
    fn skopeo_missing_is_an_error_naming_skopeo() {
        let skopeo = SkopeoTags::new(ScriptedRunner::answering(|| {
            Err(EnactError::Retryable(
                "No such file or directory (os error 2)".to_string(),
            ))
        }));
        let error = skopeo.list_tags("reg/app").unwrap_err();
        assert!(error.to_string().contains("skopeo"), "{error}");
        assert!(error.to_string().contains("reg/app"), "{error}");
    }

    #[test]
    fn skopeo_nonzero_exit_is_an_error_carrying_stderr() {
        let skopeo = SkopeoTags::new(ScriptedRunner::answering(|| {
            Ok(CommandOutput {
                status: 1,
                stdout: String::new(),
                stderr: "unauthorized".to_string(),
            })
        }));
        let error = skopeo.list_tags("reg/app").unwrap_err();
        assert!(error.to_string().contains("unauthorized"), "{error}");
    }

    struct CountingLister {
        listings: BTreeMap<String, Vec<String>>,
        calls: Mutex<Vec<String>>,
    }

    impl CountingLister {
        fn with(listings: &[(&str, &[&str])]) -> Self {
            Self {
                listings: listings
                    .iter()
                    .map(|(image, listed)| (image.to_string(), tags(listed)))
                    .collect(),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl TagLister for CountingLister {
        fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
            self.calls.lock().unwrap().push(image.to_string());
            self.listings
                .get(image)
                .cloned()
                .ok_or_else(|| TagError::SkopeoFailed {
                    image: image.to_string(),
                    detail: "registry unreachable".to_string(),
                })
        }
    }

    fn image_line(image: &str, range: &str) -> Text {
        Text::composed(vec![
            Chunk::Lit(format!("Image={image}:")),
            Chunk::Resolve(HostValue::ImageTag {
                image: image.to_string(),
                range: range.to_string(),
                source: TagSource::Registry,
            }),
        ])
    }

    fn quadlet(path: &str, image: &str, range: &str) -> Glyph {
        Glyph::Filesystem {
            path: path.to_string(),
            entry: Entry::File {
                contents: image_line(image, range),
                perms: Perms {
                    mode: 0o644,
                    owner: None,
                    group: None,
                },
            },
        }
    }

    fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
        Scroll {
            name: name.to_string(),
            policy: None,
            notifies: Vec::new(),
            contents: Contents::Glyphs(glyphs),
        }
    }

    fn host(units: Vec<Scroll>) -> Scroll {
        Scroll {
            name: "host".to_string(),
            policy: None,
            notifies: Vec::new(),
            contents: Contents::Groups(units),
        }
    }

    fn unit_path(name: &str) -> Vec<String> {
        vec!["host".to_string(), name.to_string()]
    }

    #[test]
    fn one_listing_per_image_per_resolve() {
        let scroll = host(vec![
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
        ]);
        let lister = CountingLister::with(&[("reg/app", &["1.3.0", "v1.4.2", "2.0.0"])]);
        let resolved = resolve_scroll(&scroll, &lister, &NoPushes);
        assert_eq!(*lister.calls.lock().unwrap(), tags(&["reg/app"]));
        assert!(resolved.failures.is_empty(), "{:?}", resolved.failures);
        assert_eq!(resolved.picks.len(), 3);
    }

    #[test]
    fn resolved_text_becomes_plain_and_each_pick_is_reported() {
        let scroll = host(vec![leaf(
            "web",
            vec![quadlet("/etc/a.container", "reg/app", "^1.3")],
        )]);
        let lister = CountingLister::with(&[("reg/app", &["1.3.0", "v1.4.2", "2.0.0"])]);
        let resolved = resolve_scroll(&scroll, &lister, &NoPushes);
        assert_eq!(
            resolved.scroll,
            host(vec![leaf(
                "web",
                vec![Glyph::Filesystem {
                    path: "/etc/a.container".to_string(),
                    entry: Entry::File {
                        contents: Text::Plain("Image=reg/app:v1.4.2".to_string()),
                        perms: Perms {
                            mode: 0o644,
                            owner: None,
                            group: None,
                        },
                    },
                }]
            )])
        );
        assert_eq!(
            resolved.picks,
            vec![Pick {
                unit_path: unit_path("web"),
                image: "reg/app".to_string(),
                range: "^1.3".to_string(),
                tag: "v1.4.2".to_string(),
            }]
        );
    }

    #[test]
    fn a_failed_hole_fails_only_its_unit_and_names_image_and_range() {
        let unreachable = leaf("db", vec![quadlet("/etc/db.container", "reg/db", "^9")]);
        let unmatched = leaf("old", vec![quadlet("/etc/o.container", "reg/app", "^7")]);
        let unparseable = leaf(
            "bad",
            vec![quadlet("/etc/x.container", "reg/app", "not a range")],
        );
        let healthy = leaf("web", vec![quadlet("/etc/a.container", "reg/app", "^1.3")]);
        let scroll = host(vec![
            unreachable.clone(),
            unmatched.clone(),
            unparseable.clone(),
            healthy,
        ]);
        let lister = CountingLister::with(&[("reg/app", &["1.3.0"])]);
        let resolved = resolve_scroll(&scroll, &lister, &NoPushes);

        assert_eq!(
            resolved.failures.keys().cloned().collect::<Vec<_>>(),
            vec![unit_path("bad"), unit_path("db"), unit_path("old")]
        );
        for (path, image, range) in [
            (unit_path("db"), "reg/db", "^9"),
            (unit_path("old"), "reg/app", "^7"),
            (unit_path("bad"), "reg/app", "not a range"),
        ] {
            let message = &resolved.failures[&path];
            assert!(
                message.contains(image) && message.contains(range),
                "{message}"
            );
        }
        let Contents::Groups(units) = &resolved.scroll.contents else {
            panic!("root stays a branch");
        };
        assert_eq!(units[0], unreachable);
        assert_eq!(units[1], unmatched);
        assert_eq!(units[2], unparseable);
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
