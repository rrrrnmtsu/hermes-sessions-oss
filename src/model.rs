//! Wire types shared with the Python bridge, plus pure filtering/sorting logic.
//!
//! Field defaults matter: additive bridge fields must not break an older
//! frontend, so every struct here deserializes missing fields to their
//! type default rather than erroring.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Exact session identity. Never substitute profile or id alone — two
/// connections or two profiles can legitimately share the same session id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OwnerKey {
    pub connection_id: String,
    pub profile: String,
    pub id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct SessionRow {
    pub connection_id: String,
    pub connection_label: String,
    pub profile: String,
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub started_at: f64,
    #[serde(default)]
    pub last_active: f64,
    #[serde(default)]
    pub message_count: u64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub tip_id: String,
    #[serde(default)]
    pub lineage_ids: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub git_repo_root: Option<String>,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_kind: Option<String>,
    #[serde(default)]
    pub runtime_status: Option<String>,
    #[serde(default)]
    pub open_pane_id: Option<String>,
    /// Shared hsm/hermes-sessions project rule, computed by the owning
    /// host's bridge. A comparison token: always compared together with the
    /// exact connection and profile, never on its own.
    #[serde(default)]
    pub project_key: Option<String>,
    /// Display text for `project_key`; external, sanitize before rendering.
    #[serde(default)]
    pub project_label: Option<String>,
    /// One level below `project_key` from the same shared rule; `""` (or
    /// absent, from an older bridge) means directly under the project.
    #[serde(default)]
    pub project_sub_key: Option<String>,
    /// Display text for `project_sub_key`; external, sanitize before rendering.
    #[serde(default)]
    pub project_sub_label: Option<String>,
    /// Mattermost names and thread state from a local mm-sync database;
    /// present only for a matched source=mattermost session.
    #[serde(default)]
    pub mm: Option<MmInfo>,
    #[serde(default)]
    pub stale: bool,
}

/// One session's Mattermost metadata. Every text field is external and is
/// sanitized before rendering; unknown values stay `None`, never guessed.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct MmInfo {
    #[serde(default)]
    pub team: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub channel_type: Option<String>,
    #[serde(default)]
    pub thread_root_id: Option<String>,
    /// Mattermost content: absent from cached inventories.
    #[serde(default)]
    pub root_title: Option<String>,
    #[serde(default)]
    pub last_mm_activity_at: Option<f64>,
    #[serde(default)]
    pub following: Option<bool>,
    /// Known only for followed threads.
    #[serde(default)]
    pub unread_replies: Option<u64>,
    #[serde(default)]
    pub unread_mentions: Option<u64>,
    #[serde(default)]
    pub deleted: bool,
}

/// The inventory's mm-sync status; the default (from an older bridge or
/// with no database configured) shows nothing.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct MmSyncStatus {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub synced_at: Option<f64>,
    #[serde(default)]
    pub error: Option<String>,
}

impl SessionRow {
    pub fn owner_key(&self) -> OwnerKey {
        OwnerKey {
            connection_id: self.connection_id.clone(),
            profile: self.profile.clone(),
            id: self.id.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct SourceInfo {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub reachable: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub session_count: u64,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// Non-fatal per-profile problems (e.g. an unreadable projects.db):
    /// sessions are still listed, but project grouping may be incomplete.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// r12-cost: why the host failed (auth / timeout / unreachable /
    /// version / other), until when automatic refreshes leave it alone
    /// after an auth failure (epoch s), and its Hermes version.
    #[serde(default)]
    pub error_kind: Option<String>,
    #[serde(default)]
    pub backoff_until: Option<f64>,
    #[serde(default)]
    pub hermes_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct InventoryResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub generated_at: f64,
    #[serde(default)]
    pub view: String,
    #[serde(default)]
    pub sources: Vec<SourceInfo>,
    #[serde(default)]
    pub sessions: Vec<SessionRow>,
    #[serde(default)]
    pub total_matching: u64,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub mm_sync: MmSyncStatus,
    /// ssh connection reuse and, when it is off, why (round 9).
    #[serde(default)]
    pub ssh_mux: Option<SshMux>,
}

/// Whether the tool's ssh calls reuse a connection, and a one-line note
/// when they cannot (a foreign or unsafe socket directory).
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct SshMux {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// `disabled` / `invalid_dir` / `unsafe_dir`, or null.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub control_dir: Option<String>,
}

/// Bridge op `diagnostics` (local facts only, no network).
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct DiagnosticsResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub generated_at: Option<f64>,
    #[serde(default)]
    pub ssh_mux: Option<SshMux>,
    #[serde(default)]
    pub transcript_cache: Option<TranscriptCacheDiag>,
    #[serde(default)]
    pub hosts: Vec<HostDiagnostics>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct TranscriptCacheDiag {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub owners: Option<u64>,
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub mb: Option<f64>,
    #[serde(default)]
    pub max_mb: Option<u64>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// One host's connection facts for the diagnostics sheet. Counts, states
/// and times only. Every field is optional so a partial bridge parses.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct HostDiagnostics {
    pub connection_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    /// `local` / `ssh` / `unsupported`.
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub mux: Option<bool>,
    #[serde(default)]
    pub mux_reason: Option<String>,
    /// This host's own ControlMaster: `up` / `down` / `unknown`.
    #[serde(default)]
    pub master: Option<String>,
    #[serde(default)]
    pub last_latency_ms: Option<u64>,
    #[serde(default)]
    pub last_success_at: Option<f64>,
    #[serde(default)]
    pub last_failure_at: Option<f64>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub master_resets: Option<u64>,
    #[serde(default)]
    pub identity: Option<HostIdentity>,
    #[serde(default)]
    pub cache: Option<HostCacheCounts>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct HostIdentity {
    #[serde(default)]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub verified_at: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct HostCacheCounts {
    #[serde(default)]
    pub owners: Option<u64>,
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub bytes: Option<u64>,
}

/// Where the user last finished reading one exact owner: the Reader
/// coordinate of the newest message they saw at the bottom of the box.
/// Never a body. Bridge ops `read_marker_set` / `read_markers_get`.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct ReadMarker {
    pub segment_id: String,
    pub message_id: i64,
}

/// One `read_markers_get` row.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct MarkerEntry {
    pub connection_id: String,
    pub profile: String,
    pub id: String,
    pub segment_id: String,
    pub message_id: i64,
    #[serde(default)]
    pub updated_at: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct PreviewMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub timestamp: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct PreviewResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub messages: Vec<PreviewMessage>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub cache: Option<CacheInfo>,
    /// Error category on a failed read: `unreachable` (the host could not
    /// be reached; cached rows read as offline), `unsupported_route`, or
    /// absent.
    #[serde(default)]
    pub kind: Option<String>,
}

/// How the bridge answered a transcript read: `hit` (local cache, no SSH),
/// `miss`, `bypass` (cache off or a local owner), `unavailable`, `fresh`
/// (live, cache refreshed) or `older` (an older page). Absent = a bridge
/// without the transcript cache; treated exactly like a live answer.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct CacheInfo {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub fetched_at: Option<f64>,
    #[serde(default)]
    pub reason: Option<String>,
    /// An older page answered from the store (`state: "older"`): those
    /// rows were not re-read live.
    #[serde(default)]
    pub from_cache: bool,
}

impl CacheInfo {
    pub fn is_hit(&self) -> bool {
        self.state == "hit"
    }

    /// The cached request found nothing to show; the live read must follow.
    pub fn wants_live(&self) -> bool {
        matches!(
            self.state.as_str(),
            "hit" | "miss" | "bypass" | "unavailable"
        )
    }
}

/// What a transcript view must say about where its rows came from. Cached
/// rows are never presented as fresh, and a failed refresh stays visible.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CacheBadge {
    #[default]
    None,
    Refreshing,
    Failed(String),
}

impl CacheBadge {
    pub fn label(&self) -> Option<String> {
        match self {
            CacheBadge::None => None,
            CacheBadge::Refreshing => Some("キャッシュ表示 · 更新中…".to_string()),
            CacheBadge::Failed(reason) => Some(format!("キャッシュ (更新失敗: {reason})")),
        }
    }
}

/// `たった今` / `3分前` / `2時間前` / `5日前`: how long ago the cached rows
/// were last verified live. A clock that went backwards reads `たった今`.
pub fn cache_age_text(fetched_at: f64, now: f64) -> String {
    let secs = (now - fetched_at).max(0.0) as u64;
    match secs {
        0..60 => "たった今".to_string(),
        60..3600 => format!("{}分前", secs / 60),
        3600..86400 => format!("{}時間前", secs / 3600),
        _ => format!("{}日前", secs / 86400),
    }
}

/// The badge text with the cache's age and the host's reachability:
/// `キャッシュ 3分前 · 更新中…`, `キャッシュ 3分前 (更新失敗: …)` or, when the
/// host cannot be reached, `キャッシュ (オフライン · 3分前)`. Without an age
/// (an older bridge) the round-7 wording stays.
pub fn cache_badge_label(
    badge: &CacheBadge,
    fetched_at: Option<f64>,
    offline: bool,
    now: f64,
) -> Option<String> {
    let age = fetched_at
        .filter(|at| at.is_finite() && *at > 0.0)
        .map(|at| cache_age_text(at, now));
    let offline_text = || match &age {
        Some(age) => format!("キャッシュ (オフライン · {age})"),
        None => "キャッシュ (オフライン)".to_string(),
    };
    match badge {
        CacheBadge::None => None,
        CacheBadge::Refreshing if offline => Some(format!("{} · 更新中…", offline_text())),
        CacheBadge::Refreshing => Some(match &age {
            Some(age) => format!("キャッシュ {age} · 更新中…"),
            None => "キャッシュ表示 · 更新中…".to_string(),
        }),
        CacheBadge::Failed(_) if offline => Some(offline_text()),
        CacheBadge::Failed(reason) => Some(match &age {
            Some(age) => format!("キャッシュ {age} (更新失敗: {reason})"),
            None => format!("キャッシュ (更新失敗: {reason})"),
        }),
    }
}

pub fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// First line of an error, sanitized and bounded for a one-line badge.
pub fn short_cache_reason(error: &str) -> String {
    let clean = crate::sanitize::sanitize_for_display(error);
    let line = clean.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(48).collect();
    if line.chars().count() > 48 {
        out.pop();
        out.push('…');
    }
    if out.is_empty() {
        out.push_str("不明なエラー");
    }
    out
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ActionResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(default)]
    pub pane_id: Option<String>,
}

/// The five inventory views from SPEC.md. `1`..`5` select these in the UI.
/// SPEC's request example defaults to `"view":"conversations"`, so that is
/// the default here too (with an all-source/profile scope), not `All`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Conversations,
    Messaging,
    Cron,
    Subagents,
    All,
}

impl View {
    pub fn as_wire(&self) -> &'static str {
        match self {
            View::Conversations => "conversations",
            View::Messaging => "messaging",
            View::Cron => "cron",
            View::Subagents => "subagents",
            View::All => "all",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            View::Conversations => "Conversations",
            View::Messaging => "Messaging",
            View::Cron => "Cron",
            View::Subagents => "Subagents",
            View::All => "All",
        }
    }
}

/// Source/profile scope tree selection. Narrows the visible list without
/// changing session ownership or re-requesting a different view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Scope {
    #[default]
    All,
    Source(String),
    Profile(String, String),
    /// (connection_id, profile, project_key) from the bridge's shared rule.
    Project(String, String, String),
    /// (connection_id, profile, project_key, project_sub_key); an empty sub
    /// key selects the sessions directly under the project.
    ProjectSub(String, String, String, String),
    /// Cross-host view: one merged project, optionally narrowed to a host and
    /// then a profile.
    Merged(MergeScope),
}

/// A cross-host project node. `kind`/`label` come from
/// [`crate::library::merge_key`]; the label is external display text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergeScope {
    pub kind: String,
    pub label: String,
    pub connection_id: Option<String>,
    pub profile: Option<String>,
}

impl MergeScope {
    pub fn matches(&self, session: &SessionRow) -> bool {
        crate::library::merge_key(session)
            .is_some_and(|(kind, label)| kind == self.kind && label == self.label)
            && self
                .connection_id
                .as_ref()
                .is_none_or(|c| c == &session.connection_id)
            && self.profile.as_ref().is_none_or(|p| p == &session.profile)
    }

    pub fn group(&self) -> MergeScope {
        MergeScope {
            kind: self.kind.clone(),
            label: self.label.clone(),
            connection_id: None,
            profile: None,
        }
    }
}

impl Scope {
    /// The exact (connection, profile) a scope is confined to, if any.
    pub fn profile_owner(&self) -> Option<(&str, &str)> {
        match self {
            Scope::Profile(cid, profile)
            | Scope::Project(cid, profile, _)
            | Scope::ProjectSub(cid, profile, _, _) => Some((cid.as_str(), profile.as_str())),
            Scope::Merged(MergeScope {
                connection_id: Some(cid),
                profile: Some(profile),
                ..
            }) => Some((cid.as_str(), profile.as_str())),
            Scope::All | Scope::Source(_) | Scope::Merged(_) => None,
        }
    }
}

pub fn in_scope(session: &SessionRow, scope: &Scope) -> bool {
    match scope {
        Scope::All => true,
        Scope::Source(connection_id) => &session.connection_id == connection_id,
        Scope::Profile(connection_id, profile) => {
            &session.connection_id == connection_id && &session.profile == profile
        }
        Scope::Project(connection_id, profile, key) => {
            &session.connection_id == connection_id
                && &session.profile == profile
                && session.project_key.as_ref() == Some(key)
        }
        Scope::ProjectSub(connection_id, profile, key, sub) => {
            &session.connection_id == connection_id
                && &session.profile == profile
                && session.project_key.as_ref() == Some(key)
                && session.project_sub_key.as_deref().unwrap_or("") == sub
        }
        Scope::Merged(merged) => merged.matches(session),
    }
}

/// Local-only substring search over title/cwd/profile/id, case-insensitive.
/// An empty query matches everything (search is "off").
pub fn matches_search(session: &SessionRow, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let query = query.to_lowercase();
    session.title.to_lowercase().contains(&query)
        || session.cwd.to_lowercase().contains(&query)
        || session.profile.to_lowercase().contains(&query)
        || session.id.to_lowercase().contains(&query)
}

/// Pinned first, then by last_active descending.
pub fn sort_sessions(sessions: &mut [SessionRow]) {
    sessions.sort_by(|a, b| {
        b.pinned.cmp(&a.pinned).then_with(|| {
            b.last_active
                .partial_cmp(&a.last_active)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
}

/// Merge freshly fetched rows into the existing list, replacing any row that
/// shares an owner key (exact connection_id/profile/id triple) and appending
/// new ones, then resort. Used for refresh and for paged "load more".
pub fn merge_sessions(existing: &mut Vec<SessionRow>, incoming: Vec<SessionRow>) {
    let mut by_key: HashMap<OwnerKey, usize> = HashMap::new();
    for (idx, row) in existing.iter().enumerate() {
        by_key.insert(row.owner_key(), idx);
    }
    for row in incoming {
        let key = row.owner_key();
        if let Some(&idx) = by_key.get(&key) {
            existing[idx] = row;
        } else {
            by_key.insert(key, existing.len());
            existing.push(row);
        }
    }
    sort_sessions(existing);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_response_defaults_missing_fields_on_error() {
        let parsed: InventoryResponse =
            serde_json::from_str(r#"{"ok":false,"error":"boom"}"#).unwrap();
        assert!(!parsed.ok);
        assert_eq!(parsed.error.as_deref(), Some("boom"));
        assert!(parsed.sessions.is_empty());
        assert!(parsed.sources.is_empty());
    }
}
