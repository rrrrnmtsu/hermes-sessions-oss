//! Private, metadata-only UI preferences. No transcript, preview body, search
//! text, launch action, or credential has a representation in this schema.
//!
//! An explicit --config gets a sibling state file named after that config,
//! so fixture runs cannot overwrite the default user's preferences.
use crate::app::App;
use crate::layout::{BALANCE_MAX, LayoutState, SOURCES_MAX, SOURCES_MIN};
use crate::model::{OwnerKey, Scope, View};
use crate::worksets::{self, RecentOwner, Workset};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 64 * 1024;
const VERSION: u8 = 2;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub layout: LayoutState,
    pub view: View,
    pub scope: Scope,
    pub selected_owner: Option<OwnerKey>,
    pub markdown_preview: bool,
    pub worksets: Vec<Workset>,
    pub active_workset: Option<String>,
    pub recent_owners: Vec<RecentOwner>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredState {
    version: u8,
    sources_width: u16,
    balance: i16,
    show_sources: bool,
    show_preview: bool,
    view: String,
    scope: StoredScope,
    selected_owner: Option<StoredOwner>,
    markdown_preview: bool,
    #[serde(default)]
    worksets: Vec<Workset>,
    #[serde(default)]
    active_workset: Option<String>,
    #[serde(default)]
    recent_owners: Vec<RecentOwner>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredScope {
    All,
    Source {
        connection_id: String,
    },
    Profile {
        connection_id: String,
        profile: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredOwner {
    connection_id: String,
    profile: String,
    id: String,
}

/// Project, sub and cross-host scopes are restored as their nearest host
/// scope: their keys come from live bridge data and v2's stored scope has no
/// slot for them.
fn stored_scope(scope: &Scope) -> Scope {
    match scope {
        Scope::Project(connection_id, profile, _)
        | Scope::ProjectSub(connection_id, profile, _, _) => {
            Scope::Profile(connection_id.clone(), profile.clone())
        }
        Scope::Merged(merged) => match (&merged.connection_id, &merged.profile) {
            (Some(connection_id), Some(profile)) => {
                Scope::Profile(connection_id.clone(), profile.clone())
            }
            (Some(connection_id), None) => Scope::Source(connection_id.clone()),
            _ => Scope::All,
        },
        scope => scope.clone(),
    }
}

impl UiState {
    pub fn from_app(app: &App) -> Self {
        Self {
            layout: app.layout,
            view: app.view,
            scope: stored_scope(&app.scope),
            selected_owner: app.selected_owner(),
            markdown_preview: app.markdown_preview,
            worksets: app.worksets.clone(),
            active_workset: app.active_workset.clone(),
            recent_owners: app.recent_owners.clone(),
        }
    }

    /// Missing, publicly readable, malformed, or incompatible files are
    /// ignored. Never return unvalidated data to the UI.
    pub fn load(config_path: Option<&str>) -> Option<Self> {
        let path = state_path(config_path).ok()?;
        private_parent(path.parent()?, false).ok()?;
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() || meta.len() > MAX_BYTES || !private_file(&meta) {
            return None;
        }
        let mut file = fs::File::open(&path).ok()?;
        let mut data = Vec::new();
        Read::by_ref(&mut file)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 > MAX_BYTES {
            return None;
        }
        let stored: StoredState = serde_json::from_slice(&data).ok()?;
        Self::from_stored(stored).ok()
    }

    /// Create a new 0600 temporary file in the same private directory,
    /// fsync it, then atomically rename it over the previous regular file.
    pub fn save(&self, config_path: Option<&str>) -> io::Result<()> {
        let path = state_path(config_path)?;
        let parent = path.parent().ok_or_else(invalid_state)?;
        private_parent(parent, true)?;
        let bytes = serde_json::to_vec(&self.to_stored()?).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid_state());
        }
        reject_nonregular_target(&path)?;
        let mut temp = None;
        let result = (|| {
            for _ in 0..16 {
                let nonce = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(io::Error::other)?
                    .as_nanos();
                let candidate = parent.join(format!(
                    ".ui-state-{}-{nonce}-{}.tmp",
                    std::process::id(),
                    NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
                ));
                let mut opts = OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                match opts.open(&candidate) {
                    Ok(file) => {
                        temp = Some(candidate);
                        return Ok(file);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not create state temp file",
            ))
        })();
        let mut file = result?;
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            reject_nonregular_target(&path)?;
            fs::rename(temp.as_ref().expect("temp created"), &path)?;
            fs::File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if let Some(temp) = temp {
            let _ = fs::remove_file(temp);
        }
        result
    }

    /// Apply before initial inventory. Intentionally leaves overlay, focus,
    /// preview content, and all opening/resume behavior at their defaults.
    pub fn restore_display(&self, app: &mut App) {
        app.layout = self.layout;
        app.layout.preview_overlay = false;
        app.view = self.view;
        app.markdown_preview = self.markdown_preview;
        self.restore_worksets(app);
    }

    /// Apply only after a successful inventory (prefer the live response).
    /// Missing scope/owner is ignored rather than pointing at another profile
    /// or relying on a stale list index. Never submits an open/resume effect.
    pub fn restore_inventory(&self, app: &mut App) {
        self.restore_worksets(app);
        app.scope = match &self.scope {
            Scope::All => Scope::All,
            Scope::Source(id) if app.sources.iter().any(|s| &s.id == id) => self.scope.clone(),
            Scope::Profile(id, profile)
                if app
                    .sources
                    .iter()
                    .any(|s| &s.id == id && s.profiles.contains(profile)) =>
            {
                self.scope.clone()
            }
            _ => Scope::All,
        };
        app.scope_selected = app
            .scope_rows()
            .iter()
            .position(|s| s == &app.scope)
            .unwrap_or(0);
        app.selected = self
            .selected_owner
            .as_ref()
            .and_then(|owner| {
                app.visible_rows()
                    .iter()
                    .position(|row| row.owner_key() == *owner)
            })
            .unwrap_or(0);
        app.preview = None;
        app.last_previewed_owner = None;
        app.preview_scroll = 0;
        app.last_selection_change = std::time::Instant::now();
    }

    fn from_stored(mut s: StoredState) -> io::Result<Self> {
        if s.version != 1 && s.version != VERSION {
            return Err(invalid_state());
        }
        worksets::validate(&s.worksets, s.active_workset.as_deref(), &s.recent_owners)
            .map_err(|_| invalid_state())?;
        worksets::dedupe(&mut s.worksets, &mut s.recent_owners);
        let view = match s.view.as_str() {
            "conversations" => View::Conversations,
            "messaging" => View::Messaging,
            "cron" => View::Cron,
            "subagents" => View::Subagents,
            "all" => View::All,
            _ => return Err(invalid_state()),
        };
        let scope = match s.scope {
            StoredScope::All => Scope::All,
            StoredScope::Source { connection_id } => {
                valid_id(&connection_id)?;
                Scope::Source(connection_id)
            }
            StoredScope::Profile {
                connection_id,
                profile,
            } => {
                valid_id(&connection_id)?;
                valid_id(&profile)?;
                Scope::Profile(connection_id, profile)
            }
        };
        let selected_owner = s
            .selected_owner
            .map(|o| {
                valid_id(&o.connection_id)?;
                valid_id(&o.profile)?;
                valid_id(&o.id)?;
                Ok::<_, io::Error>(OwnerKey {
                    connection_id: o.connection_id,
                    profile: o.profile,
                    id: o.id,
                })
            })
            .transpose()?;
        Ok(Self {
            layout: LayoutState {
                sources_width: s.sources_width.clamp(SOURCES_MIN, SOURCES_MAX),
                balance: s.balance.clamp(-BALANCE_MAX, BALANCE_MAX),
                show_sources: s.show_sources,
                show_preview: s.show_preview,
                preview_overlay: false,
            },
            view,
            scope,
            selected_owner,
            markdown_preview: s.markdown_preview,
            worksets: s.worksets,
            active_workset: s.active_workset,
            recent_owners: s.recent_owners,
        })
    }

    fn to_stored(&self) -> io::Result<StoredState> {
        worksets::validate(
            &self.worksets,
            self.active_workset.as_deref(),
            &self.recent_owners,
        )
        .map_err(|_| invalid_state())?;
        let mut worksets = self.worksets.clone();
        let mut recent_owners = self.recent_owners.clone();
        worksets::dedupe(&mut worksets, &mut recent_owners);
        let scope = match &stored_scope(&self.scope) {
            Scope::All | Scope::Merged(_) => StoredScope::All,
            Scope::Source(connection_id) => {
                valid_id(connection_id)?;
                StoredScope::Source {
                    connection_id: connection_id.clone(),
                }
            }
            Scope::Profile(connection_id, profile)
            | Scope::Project(connection_id, profile, _)
            | Scope::ProjectSub(connection_id, profile, _, _) => {
                valid_id(connection_id)?;
                valid_id(profile)?;
                StoredScope::Profile {
                    connection_id: connection_id.clone(),
                    profile: profile.clone(),
                }
            }
        };
        let selected_owner = self
            .selected_owner
            .as_ref()
            .map(|o| {
                valid_id(&o.connection_id)?;
                valid_id(&o.profile)?;
                valid_id(&o.id)?;
                Ok::<_, io::Error>(StoredOwner {
                    connection_id: o.connection_id.clone(),
                    profile: o.profile.clone(),
                    id: o.id.clone(),
                })
            })
            .transpose()?;
        Ok(StoredState {
            version: VERSION,
            sources_width: self.layout.sources_width.clamp(SOURCES_MIN, SOURCES_MAX),
            balance: self.layout.balance.clamp(-BALANCE_MAX, BALANCE_MAX),
            show_sources: self.layout.show_sources,
            show_preview: self.layout.show_preview,
            view: self.view.as_wire().to_owned(),
            scope,
            selected_owner,
            markdown_preview: self.markdown_preview,
            worksets,
            active_workset: self.active_workset.clone(),
            recent_owners,
        })
    }

    fn restore_worksets(&self, app: &mut App) {
        // Keep offline/missing members configured. The active name is a
        // filter, not permission to substitute another source/profile.
        app.worksets = self.worksets.clone();
        app.active_workset = self.active_workset.clone();
        app.recent_owners = self.recent_owners.clone();
    }
}

fn invalid_state() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid UI state")
}
fn valid_id(id: &str) -> io::Result<()> {
    worksets::validate_identifier(id).map_err(|_| invalid_state())
}

fn state_path(config_path: Option<&str>) -> io::Result<PathBuf> {
    match config_path {
        Some(config) => {
            let path = Path::new(config);
            if !path.is_absolute() {
                return Err(invalid_state());
            }
            let name = path.file_name().ok_or_else(invalid_state)?;
            let mut filename = name.to_os_string();
            filename.push(".ui-state.json");
            Ok(path.with_file_name(filename))
        }
        None => {
            let home = std::env::var_os("HOME").ok_or_else(invalid_state)?;
            Ok(PathBuf::from(home).join(".config/hermes-sessions/ui-state.json"))
        }
    }
}

fn private_parent(parent: &Path, create: bool) -> io::Result<()> {
    if create {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }
    let meta = fs::symlink_metadata(parent)?;
    if !meta.file_type().is_dir() {
        return Err(invalid_state());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(invalid_state());
        }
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

fn reject_nonregular_target(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() && private_file(&meta) => Ok(()),
        Ok(_) => Err(invalid_state()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
