//! r12-nav: saved views and local mutes, the tool's own private state.
//!
//! One small JSON file beside the library state (`nav-views.json`, 0600
//! under 0700, atomic, symlink/foreign/wider refused). It holds only view
//! names, filter strings (the list search with its chips), sort/group, a
//! scope made of exact identifiers, and muted exact owners — never titles,
//! bodies, snippets or credentials. An invalid file is ignored whole.
use crate::library::{GroupMode, SortMode};
use crate::model::OwnerKey;
use crate::worksets::{validate_identifier, validate_owner};
use serde::{Deserialize, Serialize};

pub const MAX_VIEWS: usize = 9;
pub const MAX_VIEW_NAME_CHARS: usize = 32;
pub const MAX_QUERY_CHARS: usize = 200;
pub const MAX_MUTED: usize = 500;
pub const MAX_DIR_BYTES: usize = 4096;
const VERSION: u64 = 1;
const FILE_NAME: &str = "nav-views.json";

/// The list scope a view restores, by exact identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewScope {
    #[default]
    All,
    Host {
        connection_id: String,
    },
    Profile {
        connection_id: String,
        profile: String,
    },
    Project {
        connection_id: String,
        profile: String,
        project: String,
    },
    Dir {
        connection_id: String,
        profile: String,
        cwd: String,
    },
}

impl ViewScope {
    fn validate(&self) -> Result<(), String> {
        let ids: Vec<&String> = match self {
            ViewScope::All => vec![],
            ViewScope::Host { connection_id } => vec![connection_id],
            ViewScope::Profile {
                connection_id,
                profile,
            } => vec![connection_id, profile],
            ViewScope::Project {
                connection_id,
                profile,
                project,
            } => {
                if project.is_empty()
                    || project.len() > 2048
                    || project.chars().any(char::is_control)
                {
                    return Err("invalid project".into());
                }
                vec![connection_id, profile]
            }
            ViewScope::Dir {
                connection_id,
                profile,
                cwd,
            } => {
                if !cwd.starts_with('/')
                    || cwd.len() > MAX_DIR_BYTES
                    || cwd.chars().any(char::is_control)
                {
                    return Err("invalid directory".into());
                }
                vec![connection_id, profile]
            }
        };
        ids.into_iter().try_for_each(|v| validate_identifier(v))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedView {
    pub name: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub scope: ViewScope,
    #[serde(default)]
    pub sort: SortMode,
    #[serde(default)]
    pub group: GroupMode,
}

pub fn validate_view_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("ビューの名前を入力してください".into());
    }
    if name.chars().count() > MAX_VIEW_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(format!(
            "ビューの名前は {MAX_VIEW_NAME_CHARS} 文字以内で、制御文字は使えません"
        ));
    }
    Ok(())
}

impl SavedView {
    pub fn validate(&self) -> Result<(), String> {
        validate_view_name(&self.name)?;
        if self.query.chars().count() > MAX_QUERY_CHARS || self.query.chars().any(char::is_control)
        {
            return Err("invalid view query".into());
        }
        self.scope.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NavStore {
    pub views: Vec<SavedView>,
    pub muted: Vec<OwnerKey>,
}

impl NavStore {
    pub fn validate(&self) -> Result<(), String> {
        if self.views.len() > MAX_VIEWS || self.muted.len() > MAX_MUTED {
            return Err("too many views or muted sessions".into());
        }
        let mut names = std::collections::HashSet::new();
        for v in &self.views {
            v.validate()?;
            if !names.insert(v.name.as_str()) {
                return Err("duplicate view name".into());
            }
        }
        let mut owners = std::collections::HashSet::new();
        for o in &self.muted {
            validate_owner(o)?;
            if !owners.insert(o) {
                return Err("duplicate muted owner".into());
            }
        }
        Ok(())
    }

    pub fn load(config_path: Option<&str>) -> Option<Self> {
        let path = crate::library::private_sibling_path(config_path, FILE_NAME).ok()?;
        let bytes = crate::library::load_private_bytes(&path)?;
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        if value.as_object_mut()?.remove("version")?.as_u64()? != VERSION {
            return None;
        }
        let store: Self = serde_json::from_value(value).ok()?;
        store.validate().ok()?;
        Some(store)
    }

    pub fn save(&self, config_path: Option<&str>) -> std::io::Result<()> {
        let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid nav state");
        self.validate().map_err(|_| bad())?;
        let mut value = serde_json::to_value(self).map_err(std::io::Error::other)?;
        value
            .as_object_mut()
            .ok_or_else(bad)?
            .insert("version".into(), VERSION.into());
        let bytes = serde_json::to_vec(&value).map_err(std::io::Error::other)?;
        let path = crate::library::private_sibling_path(config_path, FILE_NAME)?;
        crate::library::save_private_bytes(&path, &bytes)
    }
}
