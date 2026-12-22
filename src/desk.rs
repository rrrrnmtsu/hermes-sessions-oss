//! Ephemeral full-history UI state. Bodies are never serialized to disk.
use crate::model::OwnerKey;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct HistoryMessage {
    pub id: i64,
    pub segment_id: String,
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub timestamp: f64,
}

#[derive(Debug, Deserialize)]
pub struct ReaderResponse {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub messages: Vec<HistoryMessage>,
    #[serde(default)]
    pub next_before: Option<String>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub cache: Option<crate::model::CacheInfo>,
    /// Error category on a failed read (`unreachable`, ...).
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FullReader {
    pub owner: OwnerKey,
    pub messages: Vec<HistoryMessage>,
    pub next_before: Option<String>,
    pub has_more: bool,
    pub truncated: bool,
    pub loading: bool,
    pub failed: bool,
    pub scroll: u16,
    pub query: String,
    pub hit_index: usize,
    pub around: Option<MessageAnchor>,
    pub return_to_search: bool,
    pub restore_scroll: u16,
    pub cache: crate::model::CacheBadge,
    /// The next page answers the initial open (cached or live refresh), so
    /// it replaces the rows instead of being merged as an older page.
    pub replace_next: bool,
    /// r10-c: the outline (`o` / `B`), while open.
    pub outline: Option<crate::outline::OutlineState>,
}

impl FullReader {
    pub fn new(owner: OwnerKey) -> Self {
        Self {
            owner,
            messages: Vec::new(),
            next_before: None,
            has_more: false,
            truncated: false,
            loading: true,
            failed: false,
            scroll: 0,
            query: String::new(),
            hit_index: 0,
            around: None,
            return_to_search: false,
            restore_scroll: 0,
            cache: crate::model::CacheBadge::None,
            replace_next: true,
            outline: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageAnchor {
    pub segment_id: String,
    pub message_id: i64,
}

/// Search offset/limit are PER (connection_id, profile), not global.
pub const BODY_SEARCH_PAGE_PER_PROFILE: usize = 40;
/// Matches the subprocess transport's independent outer stdout ceiling.
pub const BODY_SEARCH_TRANSPORT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Sources/profile discovery has no fixed count ceiling. Bound aggregate hits
/// by the minimum encoding of a valid hit under the outer transport ceiling,
/// rather than mistaking one profile's page size for the merged page size.
/// This cannot exclude any valid aggregate page fitting the transport cap.
pub const BODY_SEARCH_PROTOCOL_MAX_AGGREGATE_HITS: usize = BODY_SEARCH_TRANSPORT_MAX_BYTES
    / (br#"{"connection_id":"x","profile":"x","id":"x","segment_id":"x","message_id":0,"snippet":""}"#.len() + 1);

#[derive(Debug, Clone, Deserialize)]
pub struct BodyHit {
    pub connection_id: String,
    pub profile: String,
    pub id: String,
    pub segment_id: String,
    pub message_id: i64,
    pub snippet: String,
    #[serde(default)]
    pub timestamp: f64,
    /// Server-enriched metadata is ephemeral, never part of saved UI state.
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub git_repo_root: Option<String>,
    #[serde(default)]
    pub project_key: Option<String>,
    #[serde(default)]
    pub project_sub_key: Option<String>,
    #[serde(default)]
    pub project_label: Option<String>,
    #[serde(default)]
    pub tip_id: Option<String>,
    #[serde(default)]
    pub lineage_ids: Option<Vec<String>>,
    /// Only the independently fetched activity response can set this value.
    #[serde(skip)]
    pub runtime_status: Option<String>,
}

impl BodyHit {
    pub(crate) fn valid_metadata(&self) -> bool {
        if [&self.cwd, &self.model, &self.git_repo_root]
            .into_iter()
            .flatten()
            .any(|value| value.len() > crate::library::MAX_METADATA_BYTES)
            || self
                .tip_id
                .as_ref()
                .is_some_and(|tip| crate::worksets::validate_identifier(tip).is_err())
        {
            return false;
        }
        self.lineage_ids.as_ref().is_none_or(|ids| {
            // Same bound as the backend's verified compression walk.
            if ids.is_empty()
                || ids.len() > 1000
                || ids.first() != Some(&self.id)
                || !ids.contains(&self.segment_id)
                || self
                    .tip_id
                    .as_ref()
                    .is_some_and(|tip| ids.last() != Some(tip))
            {
                return false;
            }
            let mut seen = std::collections::HashSet::new();
            ids.iter()
                .all(|id| crate::worksets::validate_identifier(id).is_ok() && seen.insert(id))
        })
    }

    /// Physical aliases come only from explicit server tip/verified lineage,
    /// never a message segment's spelling or a root/tip naming convention.
    pub(crate) fn activity_ids(&self, pass: usize) -> Vec<&str> {
        match pass {
            0 => vec![&self.id],
            1 => self.tip_id.as_deref().into_iter().collect(),
            _ => self
                .lineage_ids
                .as_ref()
                .map(|ids| ids.iter().map(String::as_str).collect())
                .unwrap_or_default(),
        }
    }

    pub fn owner(&self) -> OwnerKey {
        OwnerKey {
            connection_id: self.connection_id.clone(),
            profile: self.profile.clone(),
            id: self.id.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct BodySearchResponse {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub hits: Vec<BodyHit>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub errors: Vec<serde_json::Value>,
    #[serde(default)]
    pub partial: bool,
}

#[derive(Debug, Default)]
pub struct BodySearch {
    pub query: String,
    pub submitted: Option<String>,
    pub editing: bool,
    pub selected: usize,
    pub hits: Vec<BodyHit>,
    pub loading: bool,
    pub has_more: bool,
    pub next_offset: u64,
    pub pending_offset: u64,
    pub failed: bool,
    pub errors: usize,
    pub coverage_incomplete: bool,
}

#[derive(Debug, Default)]
pub struct DeskState {
    pub reader: Option<FullReader>,
    pub reader_generation: u64,
    pub search: BodySearch,
    pub search_generation: u64,
    pub activity_generation: u64,
    pub activity_source_generation: u64,
    pub activity_search_generation: u64,
    pub activity_loading: bool,
    /// A turn from the input box finished; refresh the list once idle.
    pub compose_refresh_due: bool,
    pub last_activity_refresh: Option<std::time::Instant>,
    pub library_cursor: usize,
    pub filter_form: Option<NativeForm>,
    pub palette_query: String,
    pub palette_cursor: usize,
    pub operation_form: Option<NativeForm>,
    pub action_generation: u64,
    pub pending_action: Option<PendingAction>,
    pub operation_owner: Option<OwnerKey>,
    pub archive_target: bool,
    pub artifacts: Option<ArtifactBrowser>,
    pub artifacts_generation: u64,
    pub artifact_target: Option<ArtifactEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArtifactEntry {
    pub label: String,
    pub target: String,
    pub kind: String,
}

#[derive(Debug, Deserialize)]
pub struct ArtifactsResponse {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default, alias = "artifacts")]
    pub entries: Vec<ArtifactEntry>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug)]
pub struct ArtifactBrowser {
    pub owner: OwnerKey,
    pub entries: Vec<ArtifactEntry>,
    pub selected: usize,
    pub loading: bool,
    pub failed: bool,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct PendingAction {
    pub generation: u64,
    pub kind: crate::bridge::JobKind,
    pub return_mode: crate::app::Mode,
}

#[derive(Debug, Default)]
pub struct NativeForm {
    pub values: Vec<String>,
    pub focus: usize,
    pub original_name: Option<String>,
}

impl NativeForm {
    pub fn key(&mut self, key: crossterm::event::KeyCode) {
        use crossterm::event::KeyCode;
        if self.values.is_empty() {
            return;
        }
        match key {
            KeyCode::Tab | KeyCode::Down => self.focus = (self.focus + 1) % self.values.len(),
            KeyCode::BackTab | KeyCode::Up => {
                self.focus = (self.focus + self.values.len() - 1) % self.values.len()
            }
            KeyCode::Backspace => {
                self.values[self.focus].pop();
            }
            KeyCode::Char(c)
                if !c.is_control() && self.values[self.focus].len() + c.len_utf8() <= 2048 =>
            {
                self.values[self.focus].push(c)
            }
            _ => {}
        }
    }
    pub fn fields(&self, labels: &[&str]) -> Vec<crate::panel_view::PanelField> {
        labels
            .iter()
            .zip(&self.values)
            .enumerate()
            .map(|(index, (label, value))| crate::panel_view::PanelField {
                label: (*label).into(),
                value: value.clone(),
                focused: index == self.focus,
            })
            .collect()
    }
}
