//! Round 9 state that spans hosts and boxes: cache age and offline
//! provenance, the per-host activity strip and `Ctrl-X H`, the connection
//! diagnostics sheet, per-prompt delivery receipts, the last-read marker
//! and the draft/history persistence snapshot. Stores themselves live
//! elsewhere (the bridge / the private draft store); this module only keeps
//! what the UI needs and hands over bounded, body-free snapshots.
use super::*;
use crate::model::{
    CacheBadge, CacheInfo, DiagnosticsResponse, MarkerEntry, OwnerKey, PreviewMessage, ReadMarker,
    SshMux,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub const DIAG_SHEET_TITLE: &str = "接続の診断";
/// Owners per `read_markers_get` (the store's bound).
const MARKER_QUERY_MAX: usize = 2000;
/// How often changed drafts are saved while running (never per key).
pub const DRAFTS_SAVE_EVERY: Duration = Duration::from_secs(60);

/// A preview message's Reader coordinate, matched to the message by role
/// and timestamp (preview rows carry `segment_id`/`id` when the bridge
/// sends them).
#[derive(Debug, Clone, PartialEq)]
pub struct Coord {
    pub timestamp: f64,
    pub role: String,
    pub marker: ReadMarker,
}

/// Coordinates of a preview answer's messages; rows without a valid one
/// are skipped (never repaired).
pub fn preview_coords(value: &Value) -> Vec<Coord> {
    value
        .get("messages")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    let segment = m.get("segment_id")?.as_str()?;
                    let id = m.get("id")?.as_i64().filter(|n| *n >= 1)?;
                    crate::worksets::validate_identifier(segment).ok()?;
                    Some(Coord {
                        timestamp: m.get("timestamp")?.as_f64()?,
                        role: m.get("role")?.as_str()?.to_string(),
                        marker: ReadMarker {
                            segment_id: segment.to_string(),
                            message_id: id,
                        },
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct HostsState {
    /// When each owner's cached rows were last verified live (epoch s),
    /// from the bridge's `cache.fetched_at` on a cached answer.
    pub cache_fetched: HashMap<OwnerKey, f64>,
    /// Owners whose last live read failed with `kind: "unreachable"`.
    pub offline_owners: HashSet<OwnerKey>,
    /// Owners whose Reader holds older pages answered from the store.
    pub older_cached: HashSet<OwnerKey>,
    /// First live inventory that saw each connection unreachable.
    pub down_since: HashMap<String, Instant>,
    /// ssh reuse state from the last live inventory (A16 note).
    pub ssh_mux: Option<SshMux>,
    /// Last `diagnostics` answer, and whether one is on its way.
    pub diagnostics: Option<DiagnosticsResponse>,
    pub diag_loading: bool,
    pub diag_error: Option<String>,
    /// Overrides the process-wide keyboard-enhancement state (tests).
    pub keyboard_enhancement: Option<bool>,
    /// The diagnostics sheet is open, scrolled this many rows.
    pub diag: Option<u16>,
    /// Reader coordinates of each owner's last preview rows.
    pub preview_coords: HashMap<OwnerKey, Vec<Coord>>,
    /// Last-read markers per exact owner (from the private store).
    pub markers: HashMap<OwnerKey, ReadMarker>,
    /// Where the box on screen was read up to when it was opened.
    pub unread_mark: Option<UnreadMark>,
    /// The private box store (drafts, markers) is wired: the interactive
    /// app turns it on; tests and one-shot commands leave it off.
    pub box_store: bool,
    /// Config `persist_drafts` as the store reported it (default true).
    pub persist_drafts: bool,
    /// The store's drafts were asked for / have arrived.
    pub drafts_requested: bool,
    /// What was last saved, and when the snapshot was last compared.
    pub drafts_saved: Option<(Vec<Value>, Vec<String>)>,
    pub drafts_checked_at: Option<Instant>,
}

impl Default for HostsState {
    fn default() -> Self {
        Self {
            cache_fetched: HashMap::new(),
            offline_owners: HashSet::new(),
            older_cached: HashSet::new(),
            down_since: HashMap::new(),
            ssh_mux: None,
            diagnostics: None,
            diag_loading: false,
            diag_error: None,
            keyboard_enhancement: None,
            diag: None,
            preview_coords: HashMap::new(),
            markers: HashMap::new(),
            unread_mark: None,
            box_store: false,
            persist_drafts: true,
            drafts_requested: false,
            drafts_saved: None,
            drafts_checked_at: None,
        }
    }
}

/// The unread boundary of the open box, frozen when it opened so the
/// marker stays while the user reads.
#[derive(Debug, Clone, PartialEq)]
pub struct UnreadMark {
    pub owner: Option<OwnerKey>,
    /// History after the message at this coordinate is unread.
    pub after: Option<ReadMarker>,
    /// This run's turns from this index on were never seen.
    pub turns_read: usize,
    pub turns_at_open: usize,
}

impl UnreadMark {
    /// Whether the divider goes before the turn at `index`.
    pub fn before_turn(&self, index: usize) -> bool {
        self.turns_read < self.turns_at_open && index == self.turns_read
    }
}

/// How far a prompt sent from the box is known to have got. Each stage
/// needs its own evidence; persistence is never inferred from a finished
/// stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Receipt {
    /// Handed to the bridge.
    #[default]
    Sent,
    /// The agent acknowledged it (ack event or its first update).
    Accepted,
    /// The turn ended with a stop reason.
    Done,
    /// Seen back in the session history on a later live read.
    Saved,
    /// The connection ended before any acknowledgement.
    Unknown,
}

impl Receipt {
    /// `送信 › 受付 › 完了`: the stages reached, in order.
    pub fn trail(self) -> &'static str {
        match self {
            Receipt::Sent => "送信",
            Receipt::Accepted => "送信 › 受付",
            Receipt::Done => "送信 › 受付 › 完了",
            Receipt::Saved => "送信 › 受付 › 完了 › 保存",
            Receipt::Unknown => "送信 › 不明",
        }
    }
}

/// One host in the strip: `vps ⠋2 ?1` or `k7 切断 3m`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostStripEntry {
    pub host: String,
    pub running: usize,
    pub waiting: usize,
    pub failed: usize,
    pub unread: usize,
    pub down_for: Option<Duration>,
    /// r12-cost: the failure reason word (`認証失敗` …), else `切断`.
    pub reason: Option<&'static str>,
}

impl HostStripEntry {
    pub fn text(&self) -> String {
        let mut out = self.host.clone();
        for (glyph, n) in [
            ("⠋", self.running),
            ("?", self.waiting),
            ("✗", self.failed),
            ("✓", self.unread),
        ] {
            if n > 0 {
                out.push_str(&format!(" {glyph}{n}"));
            }
        }
        if let Some(d) = self.down_for {
            out.push_str(&format!(
                " {} {}",
                self.reason.unwrap_or("切断"),
                short_duration(d)
            ));
        }
        out
    }
}

/// `45s` / `3m` / `2h`.
pub fn short_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        _ => format!("{}h", s / 3600),
    }
}

impl App {
    // ------------------------------------------------------------ cache provenance

    /// A preview/Reader answer arrived: a cached hit records when its rows
    /// were last verified; a live answer clears the age and offline marks.
    pub(super) fn note_cache_answer(
        &mut self,
        owner: &OwnerKey,
        was_cached: bool,
        cache: &CacheInfo,
    ) {
        if was_cached && cache.is_hit() {
            match cache.fetched_at.filter(|t| t.is_finite()) {
                Some(at) => {
                    self.hosts.cache_fetched.insert(owner.clone(), at);
                }
                None => {
                    self.hosts.cache_fetched.remove(owner);
                }
            }
        } else if !was_cached && !cache.is_hit() {
            self.hosts.cache_fetched.remove(owner);
            self.hosts.offline_owners.remove(owner);
        }
    }

    fn host_unreachable(&self, connection_id: &str) -> bool {
        self.sources
            .iter()
            .any(|s| s.id == connection_id && !s.reachable)
    }

    /// The badge for `owner`'s rows: age and offline added to `badge`.
    pub fn cache_label(&self, owner: &OwnerKey, badge: &CacheBadge) -> Option<String> {
        let offline = self.hosts.offline_owners.contains(owner)
            || (*badge != CacheBadge::None && self.host_unreachable(&owner.connection_id));
        crate::model::cache_badge_label(
            badge,
            self.hosts.cache_fetched.get(owner).copied(),
            offline,
            crate::model::epoch_now(),
        )
    }

    /// The preview's badge when it is `owner`'s.
    fn preview_badge_for(&self, owner: &OwnerKey) -> Option<&CacheBadge> {
        self.preview
            .as_ref()
            .filter(|p| &p.owner == owner)
            .map(|p| &p.cache)
    }

    /// The badge of the rows the box shows under its turns (`None` when
    /// they are live): the preview's own, or the send-time snapshot's until
    /// a live read confirms it. `bool`: a failed refresh (drawn in yellow).
    pub fn compose_cache_label(&self) -> Option<(String, bool)> {
        let (owner, badge) = match self.compose_thread() {
            Some(t) if !t.turns.is_empty() || !t.base.is_empty() => {
                if t.base.is_empty() || t.base_cache == CacheBadge::None {
                    return None;
                }
                let owner = t.owner.as_ref()?;
                let badge = self
                    .preview_badge_for(owner)
                    .filter(|b| **b != CacheBadge::None)
                    .unwrap_or(&t.base_cache);
                (owner, badge)
            }
            _ => {
                let Some(ComposeTarget::Owner(owner)) = self.compose.target.as_ref() else {
                    return None;
                };
                let preview = self.preview.as_ref().filter(|p| &p.owner == owner)?;
                if preview.messages.is_empty() {
                    return None;
                }
                (owner, &preview.cache)
            }
        };
        let failed = matches!(badge, CacheBadge::Failed(_));
        self.cache_label(owner, badge).map(|l| (l, failed))
    }

    /// The badge the box's current rows carry, for a send-time snapshot.
    pub(super) fn compose_preview_badge(&self) -> CacheBadge {
        match self.compose.target.as_ref() {
            Some(ComposeTarget::Owner(o)) => self.preview_badge_for(o).cloned().unwrap_or_default(),
            _ => CacheBadge::None,
        }
    }

    /// A live read of `owner` returned `messages`: snapshots it begins with
    /// are confirmed and lose their badge.
    pub(super) fn confirm_thread_snapshots(
        &mut self,
        owner: &OwnerKey,
        messages: &[PreviewMessage],
    ) {
        for t in &mut self.compose.threads {
            if t.owner.as_ref() != Some(owner) || t.base_cache == CacheBadge::None {
                continue;
            }
            let prefix = t.base.len() <= messages.len()
                && t.base
                    .iter()
                    .zip(messages)
                    .all(|(a, b)| a.role == b.role && a.content == b.content);
            if prefix {
                t.base_cache = CacheBadge::None;
            }
        }
    }

    // ------------------------------------------------------------ receipts

    /// A live history read of `owner` shows a finished prompt back: saved.
    pub(super) fn note_saved_prompts(&mut self, owner: &OwnerKey, messages: &[PreviewMessage]) {
        for t in &mut self.compose.threads {
            if t.owner.as_ref() != Some(owner) {
                continue;
            }
            for turn in t.turns.iter_mut().filter(|x| x.receipt == Receipt::Done) {
                let prompt = turn.prompt.trim();
                if messages
                    .iter()
                    .any(|m| m.role == "user" && m.content.trim() == prompt)
                {
                    turn.receipt = Receipt::Saved;
                }
            }
        }
    }

    // ------------------------------------------------------------ hosts

    /// After a live inventory: hosts that went down start their clock,
    /// hosts that came back drop it; the ssh reuse note is kept; the
    /// listed owners' last-read markers are asked for (box store only).
    pub(super) fn note_inventory_hosts(&mut self, ssh_mux: Option<SshMux>) {
        let now = Instant::now();
        for s in &self.sources {
            if s.reachable {
                self.hosts.down_since.remove(&s.id);
            } else {
                self.hosts.down_since.entry(s.id.clone()).or_insert(now);
            }
        }
        self.hosts.ssh_mux = ssh_mux;
        if self.hosts.box_store {
            let owners: Vec<Value> = self
                .sessions
                .iter()
                .take(MARKER_QUERY_MAX)
                .map(
                    |r| json!({"connection_id": r.connection_id, "profile": r.profile, "id": r.id}),
                )
                .collect();
            if !owners.is_empty() {
                let job = self.box_store_job(json!({"op": "read_markers_get", "owners": owners}));
                self.compose.pending.push(job);
            }
        }
    }

    /// The A16 note: ssh reuse is off for a reason the user should see.
    pub fn ssh_mux_note(&self) -> Option<String> {
        self.hosts
            .ssh_mux
            .as_ref()
            .and_then(|m| m.note.as_deref())
            .filter(|n| !n.trim().is_empty())
            .map(crate::model::short_cache_reason)
    }

    pub(super) fn box_store_job(&self, mut request: Value) -> Effect {
        // r10-c: pub(super)
        if let Some(path) = &self.config_path {
            request["config_path"] = json!(path);
        }
        let op = request["op"].as_str().unwrap_or_default().to_string();
        Effect::Submit(crate::bridge::BridgeJob {
            generation: 0,
            kind: crate::bridge::JobKind::BoxStore(op),
            request,
        })
    }

    /// Answers of the box-store ops.
    pub(super) fn apply_box_store(&mut self, op: &str, result: Result<Value, String>) {
        let value = match result {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => v,
            Ok(v) => {
                let e = v
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("box store failed");
                self.status = StatusMessage::Error(crate::model::short_cache_reason(e));
                return;
            }
            Err(e) => {
                self.status = StatusMessage::Error(crate::model::short_cache_reason(&e));
                return;
            }
        };
        match op {
            "read_markers_get" => {
                let entries: Vec<MarkerEntry> = value
                    .get("markers")
                    .cloned()
                    .and_then(|m| serde_json::from_value(m).ok())
                    .unwrap_or_default();
                self.restore_markers(entries);
            }
            "drafts_load" => self.apply_drafts_load(&value),
            "drafts_save" if value.get("enabled").and_then(Value::as_bool) == Some(false) => {
                self.hosts.persist_drafts = false;
            }
            _ => {}
        }
    }

    /// Hosts with a box doing something or a lost connection, by name.
    pub fn host_strip(&self) -> Vec<HostStripEntry> {
        let mut by: std::collections::BTreeMap<String, HostStripEntry> = Default::default();
        for t in &self.compose.threads {
            let Some(a) = self.thread_attention(t) else {
                continue;
            };
            let e = by
                .entry(t.connection_id.clone())
                .or_insert_with(|| HostStripEntry {
                    host: t.connection_id.clone(),
                    ..Default::default()
                });
            match a {
                Attention::Running | Attention::Quiet => e.running += 1, // r12-attn
                Attention::Waiting => e.waiting += 1,
                Attention::Failed => e.failed += 1,
                Attention::Unread => e.unread += 1,
            }
        }
        let now = Instant::now();
        for (host, since) in &self.hosts.down_since {
            let e = by.entry(host.clone()).or_insert_with(|| HostStripEntry {
                host: host.clone(),
                ..Default::default()
            });
            e.down_for = Some(now.saturating_duration_since(*since));
            e.reason = self.host_failure_word(host);
        }
        by.into_values().collect()
    }

    /// `vps ⠋2 ?1 · k7 切断 3m`; empty when nothing is going on.
    pub fn host_strip_text(&self) -> String {
        self.host_strip()
            .iter()
            .map(HostStripEntry::text)
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// `Ctrl-X H`: the most urgent box on the next host (by name) that has
    /// one doing something. Opens it; sends nothing.
    pub(super) fn jump_next_host(&mut self) -> Vec<Effect> {
        let mut best: std::collections::BTreeMap<String, (Attention, u64)> = Default::default();
        for t in &self.compose.threads {
            if let Some(a) = self.thread_attention(t) {
                let cand = (a, t.id);
                best.entry(t.connection_id.clone())
                    .and_modify(|b| *b = (*b).min(cand))
                    .or_insert(cand);
            }
        }
        if best.is_empty() {
            self.status = StatusMessage::Info("動きのあるホストはありません".into());
            return Vec::new();
        }
        let current = if self.mode == Mode::Compose {
            self.compose_thread().map(|t| t.connection_id.clone())
        } else {
            self.selected_owner().map(|o| o.connection_id)
        };
        let next = current
            .as_ref()
            .and_then(|c| {
                best.range::<String, _>((std::ops::Bound::Excluded(c), std::ops::Bound::Unbounded))
                    .next()
            })
            .or_else(|| best.iter().next())
            .map(|(h, (_, id))| (h.clone(), *id));
        if let Some((host, id)) = next {
            self.open_thread_box(id);
            self.status = StatusMessage::Info(format!(
                "ホスト {} のボックス (Ctrl-X H で次のホスト)",
                sanitize_for_display(&host)
            ));
        }
        Vec::new()
    }

    // ------------------------------------------------------------ diagnostics sheet

    /// `D` in the list / `Ctrl-X D` in the box: opens the sheet and asks
    /// the bridge's `diagnostics` op (local facts, no network).
    pub fn open_diag_sheet(&mut self) -> Vec<Effect> {
        self.hosts.diag = Some(0);
        self.hosts.diag_loading = true;
        self.hosts.diag_error = None;
        let mut request = json!({"op": "diagnostics"});
        if let Some(path) = &self.config_path {
            request["config_path"] = json!(path);
        }
        vec![Effect::Submit(crate::bridge::BridgeJob {
            generation: 0,
            kind: crate::bridge::JobKind::Diagnostics,
            request,
        })]
    }

    pub(super) fn apply_diagnostics(&mut self, result: Result<Value, String>) {
        self.hosts.diag_loading = false;
        match result.and_then(|v| {
            serde_json::from_value::<DiagnosticsResponse>(v)
                .map_err(|e| format!("malformed diagnostics response: {e}"))
        }) {
            Ok(d) if d.ok => {
                self.hosts.diag_error = None;
                self.hosts.diagnostics = Some(d);
            }
            Ok(d) => {
                self.hosts.diag_error = Some(d.error.unwrap_or_else(|| "diagnostics failed".into()))
            }
            Err(e) => self.hosts.diag_error = Some(e),
        }
    }

    /// Keys while the sheet is open. Every key is taken; nothing reaches
    /// the list or the box underneath.
    pub(super) fn handle_diag_key(&mut self, key: KeyCode) {
        let Some(scroll) = self.hosts.diag else {
            return;
        };
        let max = self.diag_sheet_lines().len().saturating_sub(1) as u16;
        self.hosts.diag = match key {
            KeyCode::Esc | KeyCode::Char('q' | 'D') => None,
            KeyCode::Down | KeyCode::Char('j') => Some((scroll + 1).min(max)),
            KeyCode::Up | KeyCode::Char('k') => Some(scroll.saturating_sub(1)),
            KeyCode::PageDown => Some((scroll + 10).min(max)),
            KeyCode::PageUp => Some(scroll.saturating_sub(10)),
            KeyCode::Home | KeyCode::Char('g') => Some(0),
            _ => Some(scroll),
        };
    }

    /// The sheet's text, one entry per row (already sanitized).
    pub fn diag_sheet_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        let now = crate::model::epoch_now();
        let ago = |at: Option<f64>| {
            at.map_or("不明".to_string(), |at| {
                crate::model::cache_age_text(at, now)
            })
        };
        let keyboard = self
            .hosts
            .keyboard_enhancement
            .unwrap_or_else(crate::terminal::keyboard_enhanced);
        out.push("端末".to_string());
        out.push(format!(
            "  キーボード拡張: {}",
            if keyboard { "オン" } else { "オフ" }
        ));
        out.push(format!(
            "  フォーカス通知: {}",
            match self.compose.attn.focus {
                Some(_) => "あり".to_string(),
                None => "未報告 (tmux なら set -g focus-events on)".to_string(),
            }
        ));
        let d = self.hosts.diagnostics.as_ref();
        if let Some(m) = d
            .and_then(|d| d.ssh_mux.as_ref())
            .or(self.hosts.ssh_mux.as_ref())
        {
            let state = match (m.enabled, m.reason.as_deref()) {
                (Some(true), _) => "オン".to_string(),
                (_, Some(r)) => format!("オフ ({r})"),
                (Some(false), None) => "オフ".to_string(),
                (None, None) => "不明".to_string(),
            };
            out.push(format!("  ssh 接続の再利用: {state}"));
            if let Some(note) = &m.note {
                out.push(format!("  注意: {note}"));
            }
        }
        if let Some(c) = d.and_then(|d| d.transcript_cache.as_ref()) {
            let mut line = format!(
                "  本文キャッシュ: {}",
                match (c.enabled, c.state.as_deref()) {
                    (Some(false), _) => "オフ".to_string(),
                    (_, Some("ok")) => format!(
                        "{} 件 · {} 行 · {:.1}/{} MB",
                        c.owners.unwrap_or(0),
                        c.rows.unwrap_or(0),
                        c.mb.unwrap_or(0.0),
                        c.max_mb.map_or("?".into(), |m| m.to_string())
                    ),
                    (_, Some(state)) => state.to_string(),
                    _ => "不明".to_string(),
                }
            );
            if let Some(reason) = &c.reason {
                line.push_str(&format!(" ({reason})"));
            }
            out.push(line);
        }
        out.extend(self.conn_warm_lines()); // r11-conn
        out.push(String::new());
        if self.hosts.diag_loading {
            out.push("接続情報を読み込み中…".to_string());
        }
        if let Some(e) = &self.hosts.diag_error {
            out.push(format!(
                "診断を取得できません: {}",
                crate::model::short_cache_reason(e)
            ));
        }
        let mut hosts: Vec<String> = self.sources.iter().map(|s| s.id.clone()).collect();
        for h in d.map(|d| d.hosts.as_slice()).unwrap_or_default() {
            if !hosts.contains(&h.connection_id) {
                hosts.push(h.connection_id.clone());
            }
        }
        if hosts.is_empty() && !self.hosts.diag_loading {
            out.push("ホスト情報はまだありません (r で更新)".to_string());
        }
        for id in &hosts {
            let source = self.sources.iter().find(|s| &s.id == id);
            let state = match (source, self.hosts.down_since.get(id)) {
                (Some(s), Some(since)) if !s.reachable => {
                    format!("切断 {}", short_duration(since.elapsed()))
                }
                (Some(s), None) if !s.reachable => "切断".to_string(),
                (Some(s), _) if s.stale => "到達可 (古い表示)".to_string(),
                (Some(_), _) => "到達可".to_string(),
                (None, _) => "一覧に無し".to_string(),
            };
            out.push(format!("ホスト {id} — {state}"));
            out.extend(self.host_diag_extra(id)); // r12-cost
            if let Some(err) = source.and_then(|s| s.error.as_deref()) {
                out.push(format!(
                    "  エラー: {}",
                    crate::model::short_cache_reason(err)
                ));
            }
            let Some(h) = d.and_then(|d| d.hosts.iter().find(|h| &h.connection_id == id)) else {
                if !self.hosts.diag_loading {
                    out.push("  詳細: 不明 (このブリッジは診断情報を返していません)".to_string());
                }
                continue;
            };
            if let Some(route) = &h.route {
                out.push(format!("  経路: {route}"));
            }
            if let Some(e) = &h.error {
                out.push(format!(
                    "  経路エラー: {}",
                    crate::model::short_cache_reason(e)
                ));
            }
            if h.route.as_deref() != Some("local") {
                let mux = match (h.mux, h.mux_reason.as_deref()) {
                    (Some(true), _) => match h.master.as_deref() {
                        Some(m) => format!("オン (master {m})"),
                        None => "オン".to_string(),
                    },
                    (Some(false), Some(r)) => format!("オフ ({r})"),
                    (Some(false), None) => "オフ".to_string(),
                    (None, _) => "不明".to_string(),
                };
                out.push(format!("  ssh 多重化: {mux}"));
                let latency = h
                    .last_latency_ms
                    .map_or("不明".to_string(), |ms| format!("{ms}ms"));
                out.push(format!(
                    "  直近の応答: {latency} · 最終成功: {}",
                    ago(h.last_success_at)
                ));
                if h.last_failure_at.is_some() || h.last_error.is_some() {
                    let why = h
                        .last_error
                        .as_deref()
                        .map(|e| format!(" ({})", crate::model::short_cache_reason(e)))
                        .unwrap_or_default();
                    out.push(format!("  最終失敗: {}{why}", ago(h.last_failure_at)));
                }
                if let Some(n) = h.master_resets.filter(|n| *n > 0) {
                    out.push(format!("  接続のやり直し: {n} 回"));
                }
            }
            if let Some(c) = &h.cache {
                let mb = c.bytes.unwrap_or(0) as f64 / 1_048_576.0;
                out.push(format!(
                    "  キャッシュ: {} 件 · {} 行 · {mb:.1} MB",
                    c.owners.unwrap_or(0),
                    c.rows.unwrap_or(0)
                ));
            }
            if let Some(identity) = &h.identity {
                out.push(format!(
                    "  識別子: {} (確認: {})",
                    identity.fingerprint.as_deref().unwrap_or("?"),
                    ago(identity.verified_at)
                ));
            }
        }
        out.iter()
            .map(|l| sanitize_for_display(l).chars().take(240).collect())
            .collect()
    }

    // ------------------------------------------------------------ last read

    /// Loads stored markers (`read_markers_get` rows).
    pub fn restore_markers(&mut self, entries: Vec<MarkerEntry>) {
        let valid = |v: &str| crate::worksets::validate_identifier(v).is_ok();
        for e in entries {
            if valid(&e.connection_id)
                && valid(&e.profile)
                && valid(&e.id)
                && valid(&e.segment_id)
                && e.message_id >= 1
            {
                self.hosts.markers.insert(
                    OwnerKey {
                        connection_id: e.connection_id,
                        profile: e.profile,
                        id: e.id,
                    },
                    ReadMarker {
                        segment_id: e.segment_id,
                        message_id: e.message_id,
                    },
                );
            }
        }
    }

    /// The coordinate of `m`, one of `owner`'s preview rows, when known.
    pub(super) fn coord_of(&self, owner: &OwnerKey, m: &PreviewMessage) -> Option<&ReadMarker> {
        self.hosts
            .preview_coords
            .get(owner)?
            .iter()
            .find(|c| c.role == m.role && c.timestamp == m.timestamp)
            .map(|c| &c.marker)
    }

    pub(super) fn compose_owner(&self) -> Option<OwnerKey> {
        // r10-c: pub(super) (the box outline needs the exact owner).
        match self.compose.target.as_ref() {
            Some(ComposeTarget::Owner(o)) => Some(o.clone()),
            _ => self.compose_thread().and_then(|t| t.owner.clone()),
        }
    }

    /// The box was opened on its current target: freeze the unread mark.
    pub(super) fn freeze_unread_mark(&mut self) {
        let owner = self.compose_owner();
        let (turns_read, turns_at_open) = self
            .compose_thread()
            .map_or((0, 0), |t| (t.read_turns, t.turns.len()));
        self.hosts.unread_mark = Some(UnreadMark {
            after: owner
                .as_ref()
                .and_then(|o| self.hosts.markers.get(o))
                .cloned(),
            owner,
            turns_read,
            turns_at_open,
        });
    }

    /// Leaving the box: when it was at the bottom, everything shown counts
    /// as read (in memory for this run's turns; the newest history row's
    /// coordinate goes to the private store).
    pub(super) fn note_box_left(&mut self) {
        if self.mode != Mode::Compose || self.compose.scroll != 0 {
            return;
        }
        if let Some(id) = self.compose_thread_id()
            && let Some(t) = self.thread_mut(id)
        {
            t.read_turns = t.turns.iter().filter(|x| x.done).count();
        }
        let Some(owner) = self.compose_owner() else {
            return;
        };
        let base = self.compose_messages();
        let Some(newest) = base.last().and_then(|m| self.coord_of(&owner, m)).cloned() else {
            return;
        };
        if self.hosts.markers.get(&owner) == Some(&newest) {
            return;
        }
        self.hosts.markers.insert(owner.clone(), newest.clone());
        if self.hosts.box_store {
            let job = self.box_store_job(json!({
                "op": "read_marker_set",
                "connection_id": owner.connection_id,
                "profile": owner.profile,
                "id": owner.id,
                "segment_id": newest.segment_id,
                "message_id": newest.message_id,
            }));
            self.compose.pending.push(job);
        }
    }

    /// Index of the first unread history row of the box, if the stored
    /// marker is among the rows shown and something follows it.
    pub fn compose_unread_index(&self, base: &[PreviewMessage]) -> Option<usize> {
        let mark = self.hosts.unread_mark.as_ref()?;
        let (owner, after) = (mark.owner.as_ref()?, mark.after.as_ref()?);
        let at = base
            .iter()
            .position(|m| self.coord_of(owner, m) == Some(after))?;
        (at + 1 < base.len()).then_some(at + 1)
    }

    /// The box's unread mark, when it applies to what is on screen.
    pub fn compose_unread_mark(&self) -> Option<&UnreadMark> {
        self.hosts.unread_mark.as_ref()
    }

    /// `Ctrl-X U`: scroll so the unread divider is the top row.
    pub(super) fn jump_first_unread(&mut self) {
        if !self.compose.jump_to_row_key(&RowKey::Unread) {
            self.status = StatusMessage::Info("未読はありません".into());
        }
    }

    /// Pager `u`: select the first entry of the first unseen turn.
    pub fn pager_first_unread(&mut self) {
        let Some(mark) = self.hosts.unread_mark.clone() else {
            return;
        };
        let Some(t) = self.compose_thread() else {
            return;
        };
        if mark.turns_read >= mark.turns_at_open {
            self.status = StatusMessage::Info("未読はありません".into());
            return;
        }
        let index: usize = t
            .turns
            .iter()
            .take(mark.turns_read)
            .map(|turn| {
                1 + if turn.acp {
                    turn.cells.len()
                } else {
                    usize::from(!turn.reply.trim().is_empty())
                }
            })
            .sum();
        if let Some(pager) = self.compose.pager.as_mut() {
            pager.sel = index;
        }
    }

    // ------------------------------------------------------------ drafts (wiring)
    // The wiring below calls only `drafts_snapshot` / `history_snapshot` /
    // `restore_drafts`, the names and signatures hs-input defines in
    // compose_edit.rs. The SHIM block at the end of this file provides them
    // in this tree; at merge, delete the SHIM and keep hs-input's.

    /// The `drafts_save` request for the snapshot (`None`: persistence off,
    /// or the stored drafts have not arrived yet — saving then would
    /// overwrite them).
    pub fn drafts_save_request(&self) -> Option<Value> {
        if !self.hosts.persist_drafts || (self.hosts.box_store && self.hosts.drafts_saved.is_none())
        {
            return None;
        }
        let mut request = json!({
            "op": "drafts_save",
            "drafts": self.drafts_snapshot(crate::model::epoch_now()),
            "history": self.history_snapshot(),
        });
        if let Some(path) = &self.config_path {
            request["config_path"] = json!(path);
        }
        Some(request)
    }

    /// `drafts_load` answer: `{ok, enabled, drafts, history}`. Restores
    /// text only; nothing is sent.
    pub fn apply_drafts_load(&mut self, value: &Value) {
        if value.get("enabled").and_then(Value::as_bool) == Some(false) {
            self.hosts.persist_drafts = false;
            return;
        }
        let drafts: Vec<Value> = value
            .get("drafts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let history: Vec<String> = value
            .get("history")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|h| h.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        self.restore_drafts(&drafts, history);
        self.hosts.drafts_saved = Some(self.drafts_fingerprint());
    }

    /// The snapshot without times, for "did anything change".
    fn drafts_fingerprint(&self) -> (Vec<Value>, Vec<String>) {
        (self.drafts_snapshot(0.0), self.history_snapshot())
    }

    /// Box-store housekeeping on the tick: ask for the stored drafts once,
    /// then save changed drafts at most every [`DRAFTS_SAVE_EVERY`].
    pub(super) fn tick_hosts(&mut self, now: Instant) -> Vec<Effect> {
        if !self.hosts.box_store {
            return Vec::new();
        }
        if !self.hosts.drafts_requested {
            self.hosts.drafts_requested = true;
            self.hosts.drafts_checked_at = Some(now);
            return vec![self.box_store_job(json!({"op": "drafts_load"}))];
        }
        if !self.hosts.persist_drafts
            || self.hosts.drafts_saved.is_none()
            || self
                .hosts
                .drafts_checked_at
                .is_some_and(|at| now.saturating_duration_since(at) < DRAFTS_SAVE_EVERY)
        {
            return Vec::new();
        }
        self.hosts.drafts_checked_at = Some(now);
        let snap = self.drafts_fingerprint();
        if self.hosts.drafts_saved.as_ref() == Some(&snap) {
            return Vec::new();
        }
        self.hosts.drafts_saved = Some(snap);
        self.drafts_save_request()
            .map(|r| vec![self.box_store_job(r)])
            .unwrap_or_default()
    }
}
