use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use scroll_format::{Contents, Entry, Glyph, HostValue, Scroll, TagSource};
use serde::{Deserialize, Serialize};

use usersd_wire::AccountKind;

use crate::account_ids::{id_word, AccountIds, IdAssignment};
use crate::host::CommandRunner;
use crate::planroom::{PlanRoom, RecordedPush};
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
    fn recorded_push(&self, hook: &str) -> Result<Option<RecordedPush>, String>;
}

pub struct NoPushes;

impl PushedVersions for NoPushes {
    fn recorded_push(&self, _hook: &str) -> Result<Option<RecordedPush>, String> {
        Ok(None)
    }
}

pub struct PlanroomPushes<'a> {
    room: &'a dyn PlanRoom,
}

impl<'a> PlanroomPushes<'a> {
    pub fn over(room: &'a dyn PlanRoom) -> Self {
        Self { room }
    }
}

impl PushedVersions for PlanroomPushes<'_> {
    fn recorded_push(&self, hook: &str) -> Result<Option<RecordedPush>, String> {
        self.room
            .recorded_push(hook)
            .map_err(|error| format!("{error:#}"))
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

pub(crate) fn tag_version(tag: &str) -> Option<semver::Version> {
    semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

pub fn highest_in_range(range: &semver::VersionReq, tags: &[String]) -> Option<String> {
    tags.iter()
        .filter_map(|tag| {
            let version = tag_version(tag)?;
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
    pub pushed: Option<PushedPick>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PushedPick {
    pub hook: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded: Option<String>,
    pub used_recorded: bool,
}

struct TagChoice {
    tag: String,
    pushed: Option<PushedPick>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedScroll {
    pub scroll: Scroll,
    pub failures: BTreeMap<Vec<String>, String>,
    pub awaiting_a_new_push: BTreeSet<Vec<String>>,
    pub awaiting_an_id: BTreeSet<Vec<String>>,
    pub picks: Vec<Pick>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagListings {
    listed: BTreeMap<String, Result<Vec<String>, TagError>>,
}

impl TagListings {
    fn of(&mut self, tags: &dyn TagLister, image: &str) -> &Result<Vec<String>, TagError> {
        self.listed
            .entry(image.to_string())
            .or_insert_with(|| tags.list_tags(image))
    }
}

pub fn resolve_scroll(
    scroll: &Scroll,
    tags: &dyn TagLister,
    pushed: &dyn PushedVersions,
    ids: &dyn AccountIds,
    assignment: IdAssignment,
) -> ResolvedScroll {
    resolve_scroll_reusing(
        scroll,
        tags,
        pushed,
        ids,
        assignment,
        &mut TagListings::default(),
    )
}

pub fn resolve_scroll_reusing(
    scroll: &Scroll,
    tags: &dyn TagLister,
    pushed: &dyn PushedVersions,
    ids: &dyn AccountIds,
    assignment: IdAssignment,
    listings: &mut TagListings,
) -> ResolvedScroll {
    let mut resolver = TagResolver {
        tags,
        pushed,
        ids,
        assignment,
        listings,
    };
    let mut resolved = ResolvedScroll {
        scroll: scroll.clone(),
        failures: BTreeMap::new(),
        awaiting_a_new_push: BTreeSet::new(),
        awaiting_an_id: BTreeSet::new(),
        picks: Vec::new(),
    };
    resolve_level(
        &mut resolved.scroll,
        &mut Vec::new(),
        &mut resolver,
        &mut resolved.failures,
        &mut resolved.awaiting_a_new_push,
        &mut resolved.awaiting_an_id,
        &mut resolved.picks,
    );
    resolved
}

fn resolve_level(
    scroll: &mut Scroll,
    path: &mut Vec<String>,
    resolver: &mut TagResolver<'_>,
    failures: &mut BTreeMap<Vec<String>, String>,
    awaiting_a_new_push: &mut BTreeSet<Vec<String>>,
    awaiting_an_id: &mut BTreeSet<Vec<String>>,
    picks: &mut Vec<Pick>,
) {
    path.push(scroll.name.clone());
    match &mut scroll.contents {
        Contents::Glyphs(glyphs) => match resolve_unit(glyphs, path, resolver) {
            Ok((resolved_glyphs, unit_picks)) => {
                *glyphs = resolved_glyphs;
                picks.extend(unit_picks);
            }
            Err(unresolved) => {
                match unresolved.awaits {
                    Some(Awaited::NewPush) => {
                        awaiting_a_new_push.insert(path.clone());
                    }
                    Some(Awaited::AnId) => {
                        awaiting_an_id.insert(path.clone());
                    }
                    None => {}
                }
                failures.insert(path.clone(), unresolved.reason);
            }
        },
        Contents::Groups(children) => {
            for child in children {
                resolve_level(
                    child,
                    path,
                    resolver,
                    failures,
                    awaiting_a_new_push,
                    awaiting_an_id,
                    picks,
                );
            }
        }
    }
    path.pop();
}

struct UnresolvedUnit {
    reason: String,
    awaits: Option<Awaited>,
}

enum Awaited {
    NewPush,
    AnId,
}

#[derive(Debug, PartialEq)]
enum Unresolvable {
    Held(String),
    PushedTagUnlisted { version: String },
}

impl Unresolvable {
    fn reason_for(&self, source: &TagSource) -> String {
        match (self, source) {
            (Unresolvable::Held(reason), _) => reason.clone(),
            (Unresolvable::PushedTagUnlisted { version, .. }, TagSource::Pushed { hook, .. }) => {
                format!("the registry does not list {version}, the version pushed to hook {hook}")
            }
            (Unresolvable::PushedTagUnlisted { version, .. }, TagSource::Registry) => {
                format!("the registry does not list {version}")
            }
        }
    }
}

type ResolvedUnit = (Vec<Glyph>, Vec<Pick>);

fn resolve_unit(
    glyphs: &[Glyph],
    unit_path: &[String],
    resolver: &mut TagResolver<'_>,
) -> Result<ResolvedUnit, UnresolvedUnit> {
    let mut unit_picks: Vec<Pick> = Vec::new();
    let mut resolve_value = |value: &HostValue| {
        let (image, range, source) = match value {
            HostValue::ImageTag {
                image,
                range,
                source,
            } => (image, range, source),
            HostValue::UserId { name } => return resolver.id_of(AccountKind::User, name),
            HostValue::GroupId { name } => return resolver.id_of(AccountKind::Group, name),
        };
        let TagChoice { tag, pushed } =
            resolver
                .tag_for(range, image, source)
                .map_err(|cause| UnresolvedUnit {
                    reason: format!(
                        "cannot resolve {image} {range}: {}",
                        cause.reason_for(source)
                    ),
                    awaits: matches!(cause, Unresolvable::PushedTagUnlisted { .. })
                        .then_some(Awaited::NewPush),
                })?;
        let pick = Pick {
            unit_path: unit_path.to_vec(),
            image: image.clone(),
            range: range.clone(),
            tag: tag.clone(),
            pushed,
        };
        if !unit_picks.contains(&pick) {
            unit_picks.push(pick);
        }
        Ok::<String, UnresolvedUnit>(tag)
    };
    let resolved = glyphs
        .iter()
        .map(|glyph| resolve_glyph(glyph, &mut resolve_value))
        .collect::<Result<Vec<_>, UnresolvedUnit>>()?;
    Ok((resolved, unit_picks))
}

fn resolve_glyph<E>(
    glyph: &Glyph,
    resolve_value: &mut impl FnMut(&HostValue) -> Result<String, E>,
) -> Result<Glyph, E> {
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
    ids: &'a dyn AccountIds,
    assignment: IdAssignment,
    listings: &'a mut TagListings,
}

impl TagResolver<'_> {
    fn id_of(&self, kind: AccountKind, name: &str) -> Result<String, UnresolvedUnit> {
        match self
            .ids
            .id(kind, name, self.assignment == IdAssignment::AssignNew)
        {
            Ok(Some(id)) => Ok(id.to_string()),
            Ok(None) => Err(UnresolvedUnit {
                reason: format!("{} of {name} not assigned yet", id_word(kind)),
                awaits: Some(Awaited::AnId),
            }),
            Err(reason) => Err(UnresolvedUnit {
                reason,
                awaits: None,
            }),
        }
    }

    fn tag_for(
        &mut self,
        range: &str,
        image: &str,
        source: &TagSource,
    ) -> Result<TagChoice, Unresolvable> {
        let requirement = semver::VersionReq::parse(range)
            .map_err(|error| Unresolvable::Held(format!("invalid range: {error}")))?;
        let listed = self
            .listings
            .of(self.tags, image)
            .as_ref()
            .map_err(|error| Unresolvable::Held(error.to_string()))?;
        pick_tag(source, image, &requirement, listed, self.pushed)?
            .ok_or_else(|| Unresolvable::Held("no tag matches the range".to_string()))
    }
}

fn pick_tag(
    source: &TagSource,
    image: &str,
    requirement: &semver::VersionReq,
    listed: &[String],
    pushed: &dyn PushedVersions,
) -> Result<Option<TagChoice>, Unresolvable> {
    let (hook, recorded) = match source {
        TagSource::Registry => (None, None),
        TagSource::Pushed { hook, .. } => (
            Some(hook),
            pushed.recorded_push(hook).map_err(|reason| {
                Unresolvable::Held(format!(
                    "cannot read the pushed version of hook {hook}: {reason}"
                ))
            })?,
        ),
    };
    let recorded_tag = recorded
        .as_ref()
        .filter(|recorded| {
            tag_version(&recorded.version).is_some_and(|version| requirement.matches(&version))
        })
        .map(|recorded| tag_of_recorded_push(recorded, image, requirement, listed))
        .transpose()?;
    let provenance = hook.map(|hook| PushedPick {
        hook: hook.clone(),
        used_recorded: recorded_tag.is_some(),
        recorded: recorded.map(|recorded| recorded.version),
    });
    Ok(recorded_tag
        .or_else(|| highest_in_range(requirement, listed))
        .map(|tag| TagChoice {
            tag,
            pushed: provenance,
        }))
}

fn tag_of_recorded_push(
    recorded: &RecordedPush,
    image: &str,
    requirement: &semver::VersionReq,
    listed: &[String],
) -> Result<String, Unresolvable> {
    let version = tag_version(&recorded.version);
    let listed_spellings: Vec<String> = listed
        .iter()
        .filter(|tag| tag_version(tag) == version)
        .cloned()
        .collect();
    highest_in_range(requirement, &listed_spellings)
        .or_else(|| recorded.deployed_tag(image).map(str::to_string))
        .ok_or_else(|| Unresolvable::PushedTagUnlisted {
            version: recorded.version.clone(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::CommandOutput;
    use crate::planroom::{MemoryPlanRoom, PlanRoom};
    use crate::reconciler::{EnactError, EnactResult};
    use crate::testing::{unit_path, FakeRegistry};
    use proptest::prelude::*;
    use scroll_format::testing::{branch, image_line, leaf, pushed_image_tag, quadlet};
    use scroll_format::{Chunk, Text};
    use std::sync::Mutex;

    fn resolve_tags(
        scroll: &Scroll,
        tags: &dyn TagLister,
        pushed: &dyn PushedVersions,
    ) -> ResolvedScroll {
        resolve_scroll(
            scroll,
            tags,
            pushed,
            &crate::account_ids::NoUsersd::because("no golem-usersd in these tests"),
            IdAssignment::LookUpOnly,
        )
    }

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn highest_in_range_reads_pre_releases_and_prefers_the_bare_spelling() {
        for (range, listed, picked) in [
            ("^1.4", &["1.4.0", "1.5.0-rc1"][..], Some("1.4.0")),
            (
                ">=1.5.0-rc0",
                &["1.4.0", "1.5.0-rc1"][..],
                Some("1.5.0-rc1"),
            ),
            ("^1.4", &["v1.4.2", "1.4.2"][..], Some("1.4.2")),
        ] {
            let req = semver::VersionReq::parse(range).unwrap();
            assert_eq!(
                highest_in_range(&req, &tags(listed)).as_deref(),
                picked,
                "{range} over {listed:?}"
            );
        }
    }

    fn listed_tag() -> impl Strategy<Value = String> {
        prop_oneof![
            9 => (0u64..4, 0u64..6, 0u64..4, any::<bool>(), proptest::option::of(0u8..3)).prop_map(
                |(major, minor, patch, v_prefix, rc)| {
                    let prefix = if v_prefix { "v" } else { "" };
                    let pre = rc.map(|n| format!("-rc{n}")).unwrap_or_default();
                    format!("{prefix}{major}.{minor}.{patch}{pre}")
                }
            ),
            1 => Just("latest".to_string()),
        ]
    }

    fn version_in_range(range: &semver::VersionReq, tag: &str) -> Option<semver::Version> {
        semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag))
            .ok()
            .filter(|version| range.matches(version))
    }

    proptest! {
        #[test]
        fn highest_in_range_picks_the_highest_matching_version_whatever_the_listing(
            range in proptest::sample::select(vec!["^1", "^1.3", "~1.4", ">=2.0.0, <3", "^0.2", ">=1.2.0-rc0"]),
            (listed, reordered) in proptest::collection::vec(listed_tag(), 0..12)
                .prop_flat_map(|listed| (Just(listed.clone()), Just(listed).prop_shuffle())),
        ) {
            let range = semver::VersionReq::parse(range).unwrap();
            let picked = highest_in_range(&range, &listed);

            prop_assert_eq!(&highest_in_range(&range, &reordered), &picked);
            let in_range: Vec<_> = listed
                .iter()
                .filter_map(|tag| version_in_range(&range, tag))
                .collect();
            match &picked {
                None => prop_assert!(in_range.is_empty()),
                Some(tag) => {
                    prop_assert!(listed.contains(tag));
                    let version = version_in_range(&range, tag);
                    prop_assert!(version.is_some(), "{} is out of range", tag);
                    prop_assert!(in_range.iter().all(|other| Some(other) <= version.as_ref()));
                }
            }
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

    #[test]
    fn one_listing_per_image_per_resolve() {
        let scroll = branch(
            "h1",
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
        let resolved = resolve_tags(&scroll, &registry, &NoPushes);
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
        let scroll = branch("h1", vec![unmatched.clone(), unparseable.clone(), healthy]);
        let registry = FakeRegistry::new();
        registry.publish("reg/app", &["1.3.0"]);
        let resolved = resolve_tags(&scroll, &registry, &NoPushes);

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

    fn pushed_unit(range: &str, hook: &str) -> Scroll {
        branch(
            "h1",
            vec![leaf(
                "web",
                vec![Glyph::LineInFile {
                    path: "/etc/golem/pins".to_string(),
                    line: Text::composed(vec![pushed_image_tag("reg/app", range, hook)]),
                }],
            )],
        )
    }

    fn pushed_pick(pushed: &dyn PushedVersions, range: &str, listed: &[&str]) -> String {
        let registry = FakeRegistry::new();
        registry.publish("reg/app", listed);
        let resolved = resolve_tags(&pushed_unit(range, "app-release"), &registry, pushed);
        assert!(resolved.failures.is_empty(), "{:?}", resolved.failures);
        resolved.picks[0].tag.clone()
    }

    fn room_with_push(version: &str) -> MemoryPlanRoom {
        let room = MemoryPlanRoom::new();
        room.record_push("app-release", version, chrono::Utc::now())
            .unwrap();
        room
    }

    #[test]
    fn a_recorded_push_outside_a_narrowed_range_is_ignored() {
        let room = room_with_push("1.3.0");
        let pushes = PlanroomPushes::over(&room);
        let listed = ["1.3.0", "v1.4.2"];

        assert_eq!(pushed_pick(&pushes, "^1.4", &listed), "v1.4.2");
        assert_eq!(pushed_pick(&pushes, "^1.3", &listed), "1.3.0");
    }

    #[test]
    fn a_recorded_push_the_registry_does_not_list_holds_the_unit_naming_hook_and_tag() {
        let room = room_with_push("1.3.5");
        let registry = FakeRegistry::new();
        registry.publish("reg/app", &["1.3.0", "v1.4.2"]);

        let resolved = resolve_tags(
            &pushed_unit("^1.3", "app-release"),
            &registry,
            &PlanroomPushes::over(&room),
        );

        assert!(resolved.picks.is_empty());
        let reason = &resolved.failures[&unit_path("web")];
        assert!(
            reason.contains("app-release") && reason.contains("1.3.5"),
            "{reason}"
        );
    }

    #[test]
    fn a_recorded_push_names_the_tag_as_the_registry_lists_it() {
        for (recorded, listed, picked) in [
            ("1.4.3", &["v1.4.3", "1.4.4"][..], "v1.4.3"),
            ("1.4.3", &["v1.4.3", "1.4.3", "1.4.4"][..], "1.4.3"),
            ("1.4.3", &["1.4.3", "v1.4.3", "1.4.4"][..], "1.4.3"),
            ("v1.4.3", &["1.4.3", "1.4.4"][..], "1.4.3"),
        ] {
            let room = room_with_push(recorded);
            assert_eq!(
                pushed_pick(&PlanroomPushes::over(&room), "^1.4", listed),
                picked,
                "{recorded} {listed:?}"
            );
        }
    }

    fn pushed_provenance(pushed: &dyn PushedVersions, range: &str) -> Option<PushedPick> {
        let registry = FakeRegistry::new();
        registry.publish("reg/app", &["1.3.0", "v1.4.2"]);
        let resolved = resolve_tags(&pushed_unit(range, "app-release"), &registry, pushed);
        assert!(resolved.failures.is_empty(), "{:?}", resolved.failures);
        resolved.picks[0].pushed.clone()
    }

    #[test]
    fn a_pick_names_its_hook_and_whether_the_recorded_push_was_used() {
        let room = room_with_push("1.3.0");
        let pushes = PlanroomPushes::over(&room);
        assert_eq!(
            pushed_provenance(&pushes, "^1.3"),
            Some(PushedPick {
                hook: "app-release".to_string(),
                recorded: Some("1.3.0".to_string()),
                used_recorded: true,
            })
        );
        assert_eq!(
            pushed_provenance(&pushes, "^1.4"),
            Some(PushedPick {
                hook: "app-release".to_string(),
                recorded: Some("1.3.0".to_string()),
                used_recorded: false,
            })
        );
        assert_eq!(
            pushed_provenance(&NoPushes, "^1.3"),
            Some(PushedPick {
                hook: "app-release".to_string(),
                recorded: None,
                used_recorded: false,
            })
        );
    }

    struct UnreadablePushes;

    impl PushedVersions for UnreadablePushes {
        fn recorded_push(&self, _hook: &str) -> Result<Option<RecordedPush>, String> {
            Err("planroom is locked".to_string())
        }
    }

    #[test]
    fn an_unreadable_push_record_fails_only_its_unit() {
        let mut scroll = pushed_unit("^1.3", "app-release");
        let Contents::Groups(units) = &mut scroll.contents else {
            panic!("root is a branch");
        };
        units.push(leaf(
            "api",
            vec![quadlet("/etc/c.container", "reg/app", "^1.3")],
        ));
        let registry = FakeRegistry::new();
        registry.publish("reg/app", &["1.3.0", "v1.4.2"]);

        let resolved = resolve_tags(&scroll, &registry, &UnreadablePushes);

        assert_eq!(
            resolved.failures.keys().cloned().collect::<Vec<_>>(),
            vec![unit_path("web")]
        );
        let message = &resolved.failures[&unit_path("web")];
        assert!(
            message.contains("app-release") && message.contains("planroom is locked"),
            "{message}"
        );
        assert!(!message.contains("fleet-2026"), "{message}");
        assert_eq!(resolved.picks.len(), 1);
    }

    struct NothingAssigned;

    impl AccountIds for NothingAssigned {
        fn id(
            &self,
            _kind: AccountKind,
            _name: &str,
            _assign: bool,
        ) -> Result<Option<u32>, String> {
            Ok(None)
        }
    }

    #[test]
    fn an_unassigned_gid_awaits_an_id_and_names_the_group() {
        let scroll = branch(
            "h1",
            vec![leaf(
                "web",
                vec![Glyph::LineInFile {
                    path: "/etc/owners".to_string(),
                    line: Text::composed(vec![Chunk::Resolve(HostValue::GroupId {
                        name: "ops".to_string(),
                    })]),
                }],
            )],
        );

        let resolved = resolve_scroll(
            &scroll,
            &FakeRegistry::new(),
            &NoPushes,
            &NothingAssigned,
            IdAssignment::LookUpOnly,
        );

        assert_eq!(
            resolved.failures[&unit_path("web")],
            "gid of ops not assigned yet"
        );
        assert!(resolved.awaiting_an_id.contains(&unit_path("web")));
        assert!(resolved.awaiting_a_new_push.is_empty());
    }
}
