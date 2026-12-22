//! Metadata-only library filters and reader state. Session identities are exact.
use crate::model::{OwnerKey, SessionRow};
use crate::worksets::{validate_identifier, validate_name, validate_owner};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

pub const MAX_FILTERS: usize = 16;
pub const MAX_POSITIONS: usize = 32;
pub const MAX_METADATA_BYTES: usize = 2048;

const MAX_BYTES: u64 = 64 * 1024;
const VERSION: u64 = 1;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn invalid_state() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid library state")
}

fn state_path(config_path: Option<&str>) -> io::Result<PathBuf> {
    match config_path {
        Some(config) => {
            let path = Path::new(config);
            if !path.is_absolute() {
                return Err(invalid_state());
            }
            let mut name = path.file_name().ok_or_else(invalid_state)?.to_os_string();
            name.push(".library-state.json");
            Ok(path.with_file_name(name))
        }
        None => {
            let home = std::env::var_os("HOME").ok_or_else(invalid_state)?;
            let home = PathBuf::from(home);
            if !home.is_absolute() {
                return Err(invalid_state());
            }
            Ok(home.join(".config/hermes-sessions/library-state.json"))
        }
    }
}

fn private_parent(parent: &Path, create: bool) -> io::Result<()> {
    // Walk without canonicalization: a symlink in ANY ancestor must not turn a
    // fixture/config-scoped write into a write somewhere else. Inspect before
    // creating missing children, so rejection itself has no redirected writes.
    let mut prefix = PathBuf::new();
    for component in parent.components() {
        use std::path::Component;
        match component {
            Component::RootDir | Component::Normal(_) => prefix.push(component.as_os_str()),
            _ => return Err(invalid_state()),
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(invalid_state()),
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&prefix) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                if !fs::symlink_metadata(&prefix)?.file_type().is_dir() {
                    return Err(invalid_state());
                }
            }
            Err(error) => return Err(error),
        }
    }
    let meta = fs::symlink_metadata(parent)?;
    if !meta.file_type().is_dir() || !private_file(&meta) {
        return Err(invalid_state());
    }
    Ok(())
}

fn private_file(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return false;
        }
    }
    true
}

fn reject_target(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() && private_file(&meta) => Ok(()),
        Ok(_) => Err(invalid_state()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn create_temp(parent: &Path) -> io::Result<(PathBuf, fs::File)> {
    for _ in 0..16 {
        let candidate = parent.join(format!(
            ".library-state-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create library state temp file",
    ))
}

/// Latest location in one logical conversation, anchored to a physical segment.
/// The segment never replaces owner.id as the routing/ownership identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReaderPosition {
    #[serde(deserialize_with = "deserialize_owner")]
    pub owner: OwnerKey,
    pub segment_id: String,
    pub message_id: i64,
    pub scroll: u16,
}

// OwnerKey is a general wire model; this persistence boundary rejects unknown
// nested fields without changing that shared type's deserialization contract.
fn deserialize_owner<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<OwnerKey, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StoredOwner {
        connection_id: String,
        profile: String,
        id: String,
    }
    let owner = StoredOwner::deserialize(deserializer)?;
    Ok(OwnerKey {
        connection_id: owner.connection_id,
        profile: owner.profile,
        id: owner.id,
    })
}

impl ReaderPosition {
    pub fn validate(&self) -> Result<(), String> {
        validate_owner(&self.owner)?;
        validate_identifier(&self.segment_id)?;
        if self.message_id < 0 {
            return Err("negative reader message id".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LibraryState {
    pub filters: Vec<SavedFilter>,
    pub active_filter: Option<String>,
    pub group_mode: GroupMode,
    pub sort_mode: SortMode,
    /// Most recently updated first, at most one entry per exact logical owner.
    pub reader_positions: Vec<ReaderPosition>,
}

impl LibraryState {
    /// Missing, untrusted, incompatible or invalid files are ignored; no
    /// partial state is restored and no transcript/query data is represented.
    pub fn load(config_path: Option<&str>) -> Option<Self> {
        let path = state_path(config_path).ok()?;
        private_parent(path.parent()?, false).ok()?;
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() || !private_file(&meta) || meta.len() > MAX_BYTES {
            return None;
        }
        let mut data = Vec::new();
        fs::File::open(&path)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 > MAX_BYTES {
            return None;
        }
        let mut value: serde_json::Value = serde_json::from_slice(&data).ok()?;
        if value.as_object_mut()?.remove("version")?.as_u64()? != VERSION {
            return None;
        }
        let state: Self = serde_json::from_value(value).ok()?;
        state.validate().ok()?;
        Some(state)
    }

    /// Serialize validated metadata into a private same-directory temporary
    /// file, fsync, then atomically rename. Never truncates an existing file.
    pub fn save(&self, config_path: Option<&str>) -> io::Result<()> {
        self.validate().map_err(|_| invalid_state())?;
        let mut value = serde_json::to_value(self).map_err(io::Error::other)?;
        value
            .as_object_mut()
            .ok_or_else(invalid_state)?
            .insert("version".into(), VERSION.into());
        let bytes = serde_json::to_vec(&value).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid_state());
        }
        let path = state_path(config_path)?;
        let parent = path.parent().ok_or_else(invalid_state)?;
        private_parent(parent, true)?;
        reject_target(&path)?;
        let (temp, mut file) = create_temp(parent)?;
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            reject_target(&path)?;
            fs::rename(&temp, &path)?;
            fs::File::open(parent)?.sync_all()
        })();
        let _ = fs::remove_file(&temp);
        result
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.filters.len() > MAX_FILTERS || self.reader_positions.len() > MAX_POSITIONS {
            return Err("too many saved filters or reader positions".into());
        }
        let mut names = HashSet::new();
        for filter in &self.filters {
            filter.validate()?;
            if !names.insert(&filter.name) {
                return Err("duplicate saved filter name".into());
            }
        }
        if let Some(name) = &self.active_filter {
            validate_name(name)?;
        }
        let mut owners = HashSet::new();
        for position in &self.reader_positions {
            position.validate()?;
            if !owners.insert(&position.owner) {
                return Err("duplicate reader owner".into());
            }
        }
        Ok(())
    }

    /// A retained but missing active name matches nothing, not everything.
    pub fn matches(&self, row: &SessionRow) -> bool {
        self.active_filter.as_ref().is_none_or(|name| {
            self.filters
                .iter()
                .find(|filter| &filter.name == name)
                .is_some_and(|filter| matches(row, filter))
        })
    }

    pub fn position(&self, owner: &OwnerKey) -> Option<&ReaderPosition> {
        self.reader_positions
            .iter()
            .find(|position| &position.owner == owner)
    }

    /// Validate before mutation, replace only the exact logical owner, promote
    /// to newest, then evict oldest. No state is changed on invalid input.
    pub fn upsert_position(&mut self, position: ReaderPosition) -> Result<(), String> {
        position.validate()?;
        self.reader_positions
            .retain(|old| old.owner != position.owner);
        self.reader_positions.insert(0, position);
        self.reader_positions.truncate(MAX_POSITIONS);
        Ok(())
    }
}

/// A project is scoped to its exact connection and profile, never a display
/// host label: Desktop project ids live in each profile's own projects.db.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectKey {
    pub connection_id: String,
    pub profile: String,
    pub project: String,
}

/// The bridge-computed shared project key. The rule itself runs on the owning
/// host (it needs that profile's projects.db), so rows without a key are
/// "unknown" rather than re-derived here.
pub fn project_key(row: &SessionRow) -> Option<ProjectKey> {
    validate_identifier(&row.connection_id).ok()?;
    validate_identifier(&row.profile).ok()?;
    let project = row.project_key.as_deref()?;
    validate_metadata(project).ok()?;
    Some(ProjectKey {
        connection_id: row.connection_id.clone(),
        profile: row.profile.clone(),
        project: project.into(),
    })
}

/// Cross-host grouping token from the shared rule (v2): host-specific keys
/// (Desktop ids, absolute repo paths) merge by kind and display label, and
/// channels keep Mattermost and Discord apart.
pub fn merge_key(row: &SessionRow) -> Option<(String, String)> {
    let key = row.project_key.as_deref()?;
    validate_metadata(key).ok()?;
    let kind = if key.starts_with("desktop:") || key.starts_with("repo:") {
        "proj".to_owned()
    } else if let Some(rest) = key.strip_prefix("chan:") {
        format!("chan:{}", rest.split(':').next().unwrap_or(""))
    } else {
        key.split(':').next().unwrap_or("").to_owned()
    };
    let label = row.project_label.clone().unwrap_or_else(|| key.to_owned());
    Some((kind, label))
}

const PROJECT_KEY_PREFIXES: [&str; 5] = ["desktop:", "repo:", "chan:", "cron:", "none:"];

/// Saved filters written before shared keys stored a bare "repo root else
/// cwd" path. Absolute paths never start with a key prefix, so the two forms
/// cannot be confused.
pub fn is_shared_project_key(value: &str) -> bool {
    PROJECT_KEY_PREFIXES.iter().any(|p| value.starts_with(p))
}

fn legacy_project_path(row: &SessionRow) -> &str {
    row.git_repo_root
        .as_deref()
        .filter(|p| !p.is_empty())
        .unwrap_or(&row.cwd)
}

fn project_filter_matches(row: &SessionRow, wanted: &str) -> bool {
    if is_shared_project_key(wanted) {
        project_key(row).is_some_and(|key| key.project == wanted)
    } else {
        // Rewriting stored filters would need the remote projects.db; keep
        // the old predicate for old values instead of silently matching none.
        validate_identifier(&row.connection_id).is_ok() && legacy_project_path(row) == wanted
    }
}

/// AND all selected metadata predicates. Invalid filters fail closed. Search
/// queries and transcript bodies deliberately have no filter representation.
pub fn matches(row: &SessionRow, filter: &SavedFilter) -> bool {
    filter.validate().is_ok()
        && filter
            .connection_id
            .as_ref()
            .is_none_or(|v| v == &row.connection_id)
        && filter.profile.as_ref().is_none_or(|v| v == &row.profile)
        && filter
            .project
            .as_ref()
            .is_none_or(|v| project_filter_matches(row, v))
        && filter
            .model
            .as_ref()
            .is_none_or(|v| row.model.as_ref() == Some(v))
        && filter
            .status
            .as_ref()
            .is_none_or(|v| row.runtime_status.as_ref() == Some(v))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupMode {
    #[default]
    None,
    Project,
    Profile,
}

/// Opaque, collision-free grouping token, NOT a display label. JSON tuple
/// encoding keeps exact host/profile/key boundaries even with delimiters in
/// metadata. Unknown projects remain a separate per-host-profile group.
pub fn group_key(row: &SessionRow, mode: GroupMode) -> String {
    match mode {
        GroupMode::None => String::new(),
        GroupMode::Project => serde_json::to_string(&(
            &row.connection_id,
            &row.profile,
            project_key(row).map(|key| key.project),
        ))
        .expect("string tuple serialization cannot fail"),
        GroupMode::Profile => serde_json::to_string(&(&row.connection_id, &row.profile))
            .expect("string tuple serialization cannot fail"),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortMode {
    #[default]
    Updated,
    Created,
    Status,
    Tokens,
    Cost,
}

/// Retain the existing pinned-first contract. Within each pin bucket, newest
/// dates/largest totals/costs come first; statuses are exact lexical ascending.
/// Ties retain input order. Missing, negative or nonfinite metrics sort last,
/// not as zero. A token total is known only when both components are present.
#[allow(clippy::ptr_arg)] // Public API explicitly accepts the app's owned row list.
pub fn sort_rows(rows: &mut Vec<SessionRow>, mode: SortMode) {
    rows.sort_by(|a, b| compare_rows(a, b, mode));
}

/// Comparator shared with borrowed-row UI projections; no cloning required.
pub fn compare_rows(a: &SessionRow, b: &SessionRow, mode: SortMode) -> Ordering {
    b.pinned.cmp(&a.pinned).then_with(|| match mode {
        SortMode::Updated => compare_metric(a.last_active, b.last_active),
        SortMode::Created => compare_metric(a.started_at, b.started_at),
        SortMode::Cost => compare_optional_desc(
            a.cost_usd.filter(|v| valid_metric(*v)),
            b.cost_usd.filter(|v| valid_metric(*v)),
        ),
        SortMode::Tokens => compare_optional_desc(token_total(a), token_total(b)),
        SortMode::Status => {
            let a = a
                .runtime_status
                .as_deref()
                .filter(|v| validate_identifier(v).is_ok());
            let b = b
                .runtime_status
                .as_deref()
                .filter(|v| validate_identifier(v).is_ok());
            match (a, b) {
                (Some(a), Some(b)) => a.cmp(b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        }
    })
}

fn valid_metric(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

fn compare_metric(a: f64, b: f64) -> Ordering {
    compare_optional_desc(
        Some(a).filter(|v| valid_metric(*v)),
        Some(b).filter(|v| valid_metric(*v)),
    )
}

fn token_total(row: &SessionRow) -> Option<u128> {
    Some(u128::from(row.input_tokens?) + u128::from(row.output_tokens?))
}

fn compare_optional_desc<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => b.partial_cmp(&a).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedFilter {
    pub name: String,
    pub connection_id: Option<String>,
    pub profile: Option<String>,
    pub project: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
}

impl SavedFilter {
    pub fn validate(&self) -> Result<(), String> {
        validate_name(&self.name)?;
        for value in [&self.connection_id, &self.profile, &self.status]
            .into_iter()
            .flatten()
        {
            validate_identifier(value)?;
        }
        for value in [&self.project, &self.model].into_iter().flatten() {
            validate_metadata(value)?;
        }
        Ok(())
    }
}

fn validate_metadata(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_METADATA_BYTES || value.chars().any(char::is_control) {
        return Err("invalid project or model metadata".into());
    }
    Ok(())
}

// r12-nav: the same private-file rules for other small tool-owned state
// files (saved views, mutes): sibling of the config, 0600 under 0700,
// symlink/foreign/wider refused, atomic rename, bounded size.
pub(crate) fn private_sibling_path(config_path: Option<&str>, name: &str) -> io::Result<PathBuf> {
    let library = state_path(config_path)?;
    let file = library
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid_state)?;
    let renamed = match file.strip_suffix("library-state.json") {
        Some(prefix) => format!("{prefix}{name}"),
        None => return Err(invalid_state()),
    };
    Ok(library.with_file_name(renamed))
}

pub(crate) fn load_private_bytes(path: &Path) -> Option<Vec<u8>> {
    private_parent(path.parent()?, false).ok()?;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || !private_file(&meta) || meta.len() > MAX_BYTES {
        return None;
    }
    let mut data = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() as u64 <= MAX_BYTES).then_some(data)
}

pub(crate) fn save_private_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid_state());
    }
    let parent = path.parent().ok_or_else(invalid_state)?;
    private_parent(parent, true)?;
    reject_target(path)?;
    let (temp, mut file) = create_temp(parent)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        reject_target(path)?;
        fs::rename(&temp, path)?;
        fs::File::open(parent)?.sync_all()
    })();
    let _ = fs::remove_file(&temp);
    result
}
