use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use scroll_format::{FleetKey, MalformedFleetKey};

use crate::ir::{Chunk, HostValue, Secret, TagSource, Text};

pub const GET: &str = "Secretspec.get";
pub const IS_SECRET: &str = "String.isSecret";
pub const LATEST_TAG: &str = "Registry.latestTag";
pub const PUSHED_TAG: &str = "Registry.pushedTag";
pub const UID_OF: &str = "Users.uidOf";
pub const GID_OF: &str = "Users.gidOf";
pub const CHECKED_NAME: &str = "Users.checkedName";

const LONGEST_ACCOUNT_NAME: usize = 32;

pub fn account_name(builtin: &str, name: &str) -> Result<(), String> {
    let mut characters = name.chars();
    let starts_well = characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_');
    let continues_well =
        characters.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if starts_well && continues_well && name.len() <= LONGEST_ACCOUNT_NAME {
        Ok(())
    } else {
        Err(format!(
            "`{builtin}` needs a valid account name, but {name:?} is not one: use a lowercase \
             letter or _ first, then lowercase letters, digits, _ or -, at most \
             {LONGEST_ACCOUNT_NAME} characters"
        ))
    }
}

const MANIFEST_FILE: &str = "secretspec.toml";

#[derive(Clone, Debug, Default)]
pub struct SecretOptions {
    pub key_file: Option<PathBuf>,
    pub provider: Option<String>,
    pub profile: Option<String>,
}

#[derive(Clone)]
pub enum TextPiece {
    Literal(String),
    Resolved(ResolvedSecret),
    Sealed(Secret),
    HostValue(HostValue),
}

#[derive(Clone)]
pub struct ResolvedSecret {
    key: String,
    plaintext: String,
}

impl ResolvedSecret {
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl fmt::Debug for ResolvedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<secret {}>", self.key)
    }
}

impl fmt::Debug for TextPiece {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TextPiece::Literal(s) => f.debug_tuple("Literal").field(s).finish(),
            TextPiece::Resolved(secret) => write!(f, "{secret:?}"),
            TextPiece::Sealed(_) => f.write_str("<sealed secret>"),
            TextPiece::HostValue(value) => write!(f, "{value}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SecretText(Vec<TextPiece>);

impl SecretText {
    pub fn of_secret(secret: ResolvedSecret) -> SecretText {
        SecretText(vec![TextPiece::Resolved(secret)])
    }

    pub fn of_host_value(value: HostValue) -> SecretText {
        SecretText(vec![TextPiece::HostValue(value)])
    }

    pub fn holds_secret(&self) -> bool {
        self.0
            .iter()
            .any(|piece| matches!(piece, TextPiece::Resolved(_) | TextPiece::Sealed(_)))
    }

    pub fn host_values(&self) -> impl Iterator<Item = &HostValue> {
        self.0.iter().filter_map(|piece| match piece {
            TextPiece::HostValue(value) => Some(value),
            TextPiece::Literal(_) | TextPiece::Resolved(_) | TextPiece::Sealed(_) => None,
        })
    }

    pub fn derived_from(plaintext: String, sources: &[&SecretText]) -> SecretText {
        let key = sources
            .iter()
            .flat_map(|text| text.secret_keys())
            .collect::<Vec<_>>()
            .join("+");
        SecretText::of_secret(ResolvedSecret { key, plaintext })
    }

    pub fn secret_keys(&self) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|piece| match piece {
                TextPiece::Resolved(secret) => Some(secret.key.clone()),
                TextPiece::Literal(_) | TextPiece::Sealed(_) | TextPiece::HostValue(_) => None,
            })
            .collect()
    }

    pub fn pieces(&self) -> &[TextPiece] {
        &self.0
    }

    pub fn plaintext(&self) -> Option<String> {
        let mut out = String::new();
        for piece in &self.0 {
            match piece {
                TextPiece::Literal(s) => out.push_str(s),
                TextPiece::Resolved(secret) => out.push_str(&secret.plaintext),
                TextPiece::Sealed(_) | TextPiece::HostValue(_) => return None,
            }
        }
        Some(out)
    }

    pub fn seal_whole(&self) -> Result<Secret, String> {
        if let [TextPiece::Sealed(secret)] = &self.0[..] {
            return Ok(secret.clone());
        }
        match self.plaintext() {
            Some(plaintext) => seal(&plaintext),
            None => Err(
                "an already-sealed secret read back out of a glyph cannot be joined into a \
                 larger secret"
                    .to_string(),
            ),
        }
    }

    pub fn seal(&self) -> Result<Text, String> {
        let mut chunks = Vec::with_capacity(self.0.len());
        for piece in &self.0 {
            chunks.push(match piece {
                TextPiece::Literal(s) => Chunk::Lit(s.clone()),
                TextPiece::Resolved(secret) => Chunk::Hole(seal(&secret.plaintext)?),
                TextPiece::Sealed(secret) => Chunk::Hole(secret.clone()),
                TextPiece::HostValue(value) => Chunk::Resolve(value.clone()),
            });
        }
        Ok(Text::composed(chunks))
    }
}

pub enum Composed {
    Plain(String),
    Tainted(SecretText),
}

pub fn compose(pieces: Vec<TextPiece>) -> Composed {
    if pieces.iter().any(is_opaque) {
        Composed::Tainted(SecretText(merge_literals(pieces)))
    } else {
        Composed::Plain(
            pieces
                .into_iter()
                .map(|piece| match piece {
                    TextPiece::Literal(s) => s,
                    _ => String::new(),
                })
                .collect(),
        )
    }
}

fn is_opaque(piece: &TextPiece) -> bool {
    !matches!(piece, TextPiece::Literal(_))
}

fn merge_literals(pieces: Vec<TextPiece>) -> Vec<TextPiece> {
    let mut merged: Vec<TextPiece> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        match (piece, merged.last_mut()) {
            (TextPiece::Literal(s), _) if s.is_empty() => {}
            (TextPiece::Literal(s), Some(TextPiece::Literal(prior))) => prior.push_str(&s),
            (piece, _) => merged.push(piece),
        }
    }
    merged
}

pub fn reify(text: &Text) -> Option<SecretText> {
    let pieces: Vec<TextPiece> = text
        .chunks()
        .map(|chunk| match chunk {
            Chunk::Lit(s) => TextPiece::Literal(s.clone()),
            Chunk::Hole(secret) => TextPiece::Sealed(secret.clone()),
            Chunk::Resolve(value) => TextPiece::HostValue(value.clone()),
        })
        .collect();
    match compose(pieces) {
        Composed::Tainted(text) => Some(text),
        Composed::Plain(_) => None,
    }
}

pub fn image_tag(
    builtin: &str,
    image: &str,
    range: &str,
    source: TagSource,
) -> Result<HostValue, String> {
    if image.is_empty() {
        return Err(format!(
            "`{builtin}` needs an image to list the tags of, but the image is empty"
        ));
    }
    if names_a_tag_or_digest(image) {
        return Err(format!(
            "`{builtin}` needs an image without a tag or digest, but `{image}` names one — \
             pass the repository alone and let the range pick the tag"
        ));
    }
    semver::VersionReq::parse(range).map_err(|why| {
        format!("`{builtin}` needs a semver range, but `{range}` is not one: {why}")
    })?;
    Ok(HostValue::ImageTag {
        image: image.to_string(),
        range: range.to_string(),
        source,
    })
}

pub fn hook_segment(builtin: &str, hook: &str) -> Result<(), String> {
    let is_one_segment = !hook.is_empty()
        && hook != "."
        && hook != ".."
        && hook
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if is_one_segment {
        Ok(())
    } else {
        Err(format!(
            "`{builtin}` needs a hook that is one URL path segment — non-empty, and only \
             letters, digits, `.`, `_`, and `-` — but `{hook}` is not one"
        ))
    }
}

fn names_a_tag_or_digest(image: &str) -> bool {
    let repository = image.rsplit_once('/').map_or(image, |(_, last)| last);
    image.contains('@') || repository.contains(':')
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    static FAILURE: RefCell<Option<(String, Range<usize>)>> = const { RefCell::new(None) };
}

pub fn note_failure(msg: String, span: Range<usize>) {
    FAILURE.with(|cell| {
        let mut noted = cell.borrow_mut();
        if noted.is_none() {
            *noted = Some((msg, span));
        }
    });
}

pub fn note_inspection(what: &str) {
    note_failure(
        format!(
            "a secret cannot be {what} — only transforming it into other text, or joining it \
             into a larger string, is defined on a sealed value"
        ),
        0..0,
    );
}

pub fn take_failure() -> Option<(String, Range<usize>)> {
    FAILURE.with(|cell| cell.borrow_mut().take())
}

struct Session {
    entry: PathBuf,
    options: SecretOptions,
    key: Option<FleetKey>,
    provider: Option<Provider>,
}

pub fn with_session<T>(entry: &Path, options: SecretOptions, work: impl FnOnce() -> T) -> T {
    let prior = SESSION.with(|cell| {
        cell.replace(Some(Session {
            entry: entry.to_path_buf(),
            options,
            key: None,
            provider: None,
        }))
    });
    let result = work();
    SESSION.with(|cell| cell.replace(prior));
    result
}

pub fn resolve(key: &str) -> Result<ResolvedSecret, String> {
    SESSION.with(|cell| {
        let mut borrowed = cell.borrow_mut();
        let session = borrowed.as_mut().ok_or_else(|| compiled_from_string(key))?;
        if session.key.is_none() {
            session.key = Some(read_key_file(session.options.key_file.as_deref())?);
        }
        if session.provider.is_none() {
            session.provider = Some(Provider::open(&session.entry, &session.options)?);
        }
        let provider = session.provider.as_ref().expect("provider just opened");
        provider.value(key).map(|plaintext| ResolvedSecret {
            key: key.to_string(),
            plaintext,
        })
    })
}

pub fn seal(plaintext: &str) -> Result<Secret, String> {
    SESSION.with(
        |cell| match cell.borrow().as_ref().and_then(|s| s.key.as_ref()) {
            Some(key) => key
                .seal(plaintext.as_bytes())
                .map_err(|_| "the fleet secret key could not seal a value".to_string()),
            None => {
                Err("no fleet secret key is loaded, so this value cannot be sealed".to_string())
            }
        },
    )
}

fn compiled_from_string(key: &str) -> String {
    format!(
        "`{GET} \"{key}\"` needs a source file to search for `{MANIFEST_FILE}` from, \
         but this program was compiled from a string rather than a file"
    )
}

fn read_key_file(path: Option<&Path>) -> Result<FleetKey, String> {
    let path = path.ok_or_else(|| {
        "no fleet secret key is configured — pass `--secret-key <FILE>` or set \
         `GOLEM_SECRET_KEY_FILE`"
            .to_string()
    })?;
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the fleet secret key {}: {e}", path.display()))?;
    FleetKey::from_hex(&text).map_err(|why| malformed_key(path, why))
}

fn malformed_key(path: &Path, why: MalformedFleetKey) -> String {
    format!("the fleet secret key {} {why}", path.display())
}

struct Provider {
    manifest: PathBuf,
    name: String,
    values: BTreeMap<String, String>,
    declared: Vec<String>,
}

impl Provider {
    fn open(entry: &Path, options: &SecretOptions) -> Result<Provider, String> {
        let manifest = manifest_above(entry).ok_or_else(|| no_manifest(entry))?;
        let mut secrets = secretspec::Secrets::load_from(&manifest)
            .map_err(|e| format!("cannot load {}: {e}", manifest.display()))?;
        if std::env::var_os("SECRETSPEC_REASON").is_none() {
            secrets = secrets.with_reason(format!(
                "emetc is sealing this secret into the golem manifest compiled from {}",
                entry.display()
            ));
        }
        if let Some(provider) = &options.provider {
            secrets.set_provider(provider.clone());
        }
        if let Some(profile) = &options.profile {
            secrets.set_profile(profile.clone());
        }
        let report = secrets.report().map_err(|e| {
            format!(
                "cannot read the secrets declared in {}: {e}",
                manifest.display()
            )
        })?;
        let declared = report.secrets.iter().map(|s| s.name.clone()).collect();
        let values = match secrets.resolve() {
            Ok(resolved) => resolved
                .secrets
                .into_iter()
                .filter_map(|(name, secret)| secret.value.map(|value| (name, value)))
                .collect(),
            Err(_) => BTreeMap::new(),
        };
        Ok(Provider {
            manifest,
            name: report.provider,
            values,
            declared,
        })
    }

    fn value(&self, key: &str) -> Result<String, String> {
        if let Some(value) = self.values.get(key) {
            return Ok(value.clone());
        }
        if self.declared.iter().any(|name| name == key) {
            return Err(format!(
                "secret `{key}` is declared in {} but provider `{}` has no value for it",
                self.manifest.display(),
                self.name
            ));
        }
        Err(format!(
            "secret `{key}` is not declared in {} — declared secrets are: {}",
            self.manifest.display(),
            if self.declared.is_empty() {
                "(none)".to_string()
            } else {
                self.declared.join(", ")
            }
        ))
    }
}

fn no_manifest(entry: &Path) -> String {
    format!(
        "no `{MANIFEST_FILE}` found in {} or any parent directory",
        entry.parent().unwrap_or(Path::new(".")).display()
    )
}

fn manifest_above(entry: &Path) -> Option<PathBuf> {
    let mut dir = entry.parent()?;
    loop {
        let candidate = dir.join(MANIFEST_FILE);
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = dir.parent()?;
    }
}
