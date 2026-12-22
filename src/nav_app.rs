//! r12-nav: finding and acting on sessions in the list.
//!
//! - chips in the `/` search (`host:` `profile:` `dir:` `src:` `status:`)
//!   and `t` cycling the scope all → host → profile → project → dir;
//! - the action palette catalog (Ctrl-K / `:`) and the Ctrl-X which-key;
//! - marks (Space, `V`, Shift+↑/↓) and `.` bulk actions — copies, worksets
//!   and local mutes only: nothing is sent, archived or deleted;
//! - saved views (`'`): names plus filter strings in a private file.
use super::*;
use crate::nav_filter::{self, ChipStatus};
use crate::nav_state::{NavStore, SavedView, ViewScope};

/// The `.` sheet's rows, in order.
pub const BULK_ACTIONS: &[&str] = &[
    "引き継ぎ用にコピー",
    "ワークセットに追加",
    "ミュート / ミュート解除",
    "ID をコピー",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavSheet {
    Bulk {
        sel: usize,
    },
    /// Pick a workset to add the marked rows' host/profile pairs to; the
    /// last row starts a new one.
    BulkWorkset {
        sel: usize,
    },
    Views {
        sel: usize,
        /// Typing the name of a view being saved.
        naming: Option<String>,
        /// `d` pressed once on this row; a second `d` deletes it.
        delete_armed: Option<usize>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct NavState {
    /// Marked exact owners, in marking order.
    pub marks: Vec<OwnerKey>,
    /// The last row Space toggled: `V` marks from here to the cursor.
    pub anchor: Option<OwnerKey>,
    pub sheet: Option<NavSheet>,
    /// `t`'s dir level: (connection, profile, cwd). Only in force while the
    /// scope is still exactly that profile, so any other scope change ends it.
    pub dir_scope: Option<(String, String, String)>,
    pub store: NavStore,
    /// Save the store on change (the interactive app only; tests opt in).
    pub persist: bool,
    /// A palette line under the query (why an entry cannot run).
    pub palette_note: Option<String>,
    /// Ctrl-X `:` in the box: (query, cursor) over the box's chord keys.
    pub box_palette: Option<(String, usize)>,
}

/// What a palette entry does when Enter picks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteRun {
    /// Exactly what this list key does.
    Key(char),
    New,
    Quick,
    Export,
    Artifacts,
    Archived,
    HsmChat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteNeed {
    Nothing,
    Selection,
    Marks,
}

#[derive(Debug, Clone, Copy)]
pub struct PaletteEntry {
    pub label: &'static str,
    /// English words that also match (and the old palette labels).
    pub alias: &'static str,
    pub key: &'static str,
    pub run: PaletteRun,
    pub need: PaletteNeed,
}

const fn entry(
    label: &'static str,
    alias: &'static str,
    key: &'static str,
    run: PaletteRun,
    need: PaletteNeed,
) -> PaletteEntry {
    PaletteEntry {
        label,
        alias,
        key,
        run,
        need,
    }
}

use PaletteNeed::{Marks, Nothing, Selection};
use PaletteRun::Key;

/// Every list action, with its key. The palette only runs actions: none of
/// them sends a prompt.
pub const PALETTE: &[PaletteEntry] = &[
    entry(
        "新しいセッション",
        "New session",
        "Ctrl-N",
        PaletteRun::New,
        Nothing,
    ),
    entry(
        "素早く開く",
        "Quick switch",
        "Ctrl-P",
        PaletteRun::Quick,
        Nothing,
    ),
    entry(
        "入力ボックスを開く",
        "Open input box",
        "i",
        Key('i'),
        Selection,
    ),
    entry(
        "次の要対応ボックスへ",
        "Next attention",
        "I",
        Key('I'),
        Nothing,
    ),
    entry("ボックス一覧", "Box drawer", "B", Key('B'), Nothing),
    // r12-attn / r12-cost list keys (merged at integration).
    entry("要対応の一覧", "Attention inbox", "U", Key('U'), Nothing),
    entry("要対応順に並べる", "Attention sort", "s", Key('s'), Nothing),
    entry("状態で絞り込む", "Status filter", "f", Key('f'), Nothing),
    entry("直前の入力欄", "Previous box", "x", Key('x'), Nothing),
    entry("費用シート", "Cost sheet", "$", Key('$'), Nothing),
    entry(
        "変更 (差分)",
        "Diff review git changes",
        "-",
        Key('-'),
        Selection,
    ), // r13-diff
    entry("全文リーダー", "Full Reader", "O", Key('O'), Selection),
    entry("本文を検索", "Global body search", "F", Key('F'), Nothing),
    entry(
        "一覧を絞り込む (チップ可)",
        "Filter list search chips",
        "/",
        Key('/'),
        Nothing,
    ),
    entry("範囲を切り替え", "Cycle scope", "t", Key('t'), Nothing),
    entry("保存ビュー", "Saved views", "'", Key('\''), Nothing),
    entry("選択 / 選択解除", "Mark", "Space", Key(' '), Selection),
    entry("範囲を選択", "Range select", "V", Key('V'), Selection),
    entry("まとめて操作", "Bulk actions", ".", Key('.'), Marks),
    entry(
        "プロジェクト・フィルタ・並び替え",
        "Projects / filters / sort",
        "g",
        Key('g'),
        Nothing,
    ),
    entry("ワークセット", "Worksets", "w", Key('w'), Nothing),
    entry("ワークセットを作成", "New workset", "W", Key('W'), Nothing),
    entry("表示: 会話", "View conversations", "1", Key('1'), Nothing),
    entry("表示: メッセージ", "View messaging", "2", Key('2'), Nothing),
    entry("表示: cron", "View cron", "3", Key('3'), Nothing),
    entry(
        "表示: サブエージェント",
        "View subagents",
        "4",
        Key('4'),
        Nothing,
    ),
    entry("表示: すべて", "View all", "5", Key('5'), Nothing),
    entry("再読み込み", "Refresh metadata", "r", Key('r'), Nothing),
    entry("次のページを読む", "Load more", "n", Key('n'), Nothing),
    entry("ピン留めを切り替え", "Pin", "p", Key('p'), Selection),
    entry("名前を変更", "Rename", "R", Key('R'), Selection),
    entry(
        "アーカイブ / 復元",
        "Archive / restore selected owner",
        "a",
        Key('a'),
        Selection,
    ),
    entry(
        "書き出し (伏せ字)",
        "Export selected owner (redacted)",
        "",
        PaletteRun::Export,
        Selection,
    ),
    entry(
        "成果物の一覧",
        "Artifacts: list selected owner",
        "",
        PaletteRun::Artifacts,
        Selection,
    ),
    entry(
        "アーカイブ済みも表示",
        "Toggle include archived view",
        "",
        PaletteRun::Archived,
        Nothing,
    ),
    entry(
        "ついでの質問のセッションも表示",
        "Toggle btw sessions",
        "z",
        Key('z'), // r13-btw
        Nothing,
    ),
    entry(
        "Open in hsm chat pane",
        "hsm チャットペインで開く",
        "",
        PaletteRun::HsmChat,
        // SPEC: with no selection it runs and reports its own exact error.
        Nothing,
    ),
    entry("接続の診断", "Diagnostics", "D", Key('D'), Nothing),
    entry(
        "Markdown 表示を切り替え",
        "Markdown raw pretty",
        "m",
        Key('m'),
        Nothing,
    ),
    entry("マウス操作を切り替え", "Mouse", "M", Key('M'), Nothing),
    entry(
        "ソース欄を表示 / 隠す",
        "Sources pane",
        "b",
        Key('b'),
        Nothing,
    ),
    entry(
        "プレビュー欄を表示 / 隠す",
        "Preview pane",
        "v",
        Key('v'),
        Nothing,
    ),
    entry("キー一覧 (ヘルプ)", "Help keys", "?", Key('?'), Nothing),
];

/// Subsequence match, case-insensitive. `Some(0)` for a substring hit (it
/// ranks first), `Some(1)` for a scattered one.
pub fn fuzzy_rank(haystack: &str, query: &str) -> Option<u8> {
    let hay = haystack.to_lowercase();
    let q = query.to_lowercase();
    if q.trim().is_empty() || hay.contains(q.trim()) {
        return Some(0);
    }
    let mut chars = hay.chars();
    q.chars()
        .filter(|c| !c.is_whitespace())
        .all(|c| chars.any(|h| h == c))
        .then_some(1)
}

/// One which-key cell: key, label, usable now.
pub type WhichKey = (&'static str, &'static str, bool);

impl App {
    // ------------------------------------------------------------ chips

    fn chip_status(&self, owner: &OwnerKey) -> Option<ChipStatus> {
        self.owner_attention(owner).map(|a| match a {
            Attention::Waiting => ChipStatus::Waiting,
            Attention::Failed => ChipStatus::Failed,
            Attention::Unread => ChipStatus::Unread,
            // r12-attn's stale marker is still a running turn for `status:`.
            Attention::Running | Attention::Quiet => ChipStatus::Running,
        })
    }

    /// The list search with chips: chips always narrow locally; the words
    /// match locally, or are already satisfied by the accepted full-history
    /// search the bridge ran for exactly this query.
    pub fn nav_search_matches(&self, s: &SessionRow) -> bool {
        let parsed = nav_filter::parse(&self.search_query);
        if !parsed.chips.is_empty() {
            let owner = s.owner_key();
            let status = self.chip_status(&owner);
            let muted = self.is_muted(&owner);
            if !parsed
                .chips
                .iter()
                .all(|c| nav_filter::chip_matches(c, s, status, muted))
            {
                return false;
            }
        }
        (self.remote_search_active
            && self.accepted_search_query.as_deref() == Some(self.search_query.as_str()))
            || model::matches_search(s, &parsed.text)
    }

    /// `t`'s dir level, while the scope is still that exact profile.
    pub fn nav_dir_scope(&self) -> Option<&str> {
        let (c, p, cwd) = self.nav.dir_scope.as_ref()?;
        (self.scope == Scope::Profile(c.clone(), p.clone())).then_some(cwd.as_str())
    }

    pub fn nav_dir_matches(&self, s: &SessionRow) -> bool {
        self.nav_dir_scope().is_none_or(|cwd| s.cwd == cwd)
    }

    // ------------------------------------------------------------ scope cycle

    fn scope_level(&self) -> u8 {
        if self.nav_dir_scope().is_some() {
            return 4;
        }
        match self.scope {
            Scope::All => 0,
            Scope::Source(_) => 1,
            Scope::Profile(..) => 2,
            Scope::Project(..) | Scope::ProjectSub(..) => 3,
            Scope::Merged(_) => 0,
        }
    }

    /// `t`: all → host → profile → project → dir → all, around the selected
    /// row; a level the row has no value for is skipped.
    pub fn cycle_scope(&mut self) -> Vec<Effect> {
        let row = self.visible_rows().get(self.selected).map(|r| (*r).clone());
        let owner = row.as_ref().map(SessionRow::owner_key);
        let current = self.scope_level();
        let mut next = 0;
        if let Some(row) = &row {
            for step in 1..=5u8 {
                let level = (current + step) % 5;
                let ok = match level {
                    0..=2 => true,
                    3 => row.project_key.is_some(),
                    _ => row.cwd.starts_with('/'),
                };
                if ok {
                    next = level;
                    break;
                }
            }
        }
        let (scope, dir, label) = match (&row, next) {
            (Some(r), 1) => (
                Scope::Source(r.connection_id.clone()),
                None,
                format!("ホスト {}", host_label(r)),
            ),
            (Some(r), 2) => (
                Scope::Profile(r.connection_id.clone(), r.profile.clone()),
                None,
                format!("プロファイル {}/{}", host_label(r), r.profile),
            ),
            (Some(r), 3) => (
                Scope::Project(
                    r.connection_id.clone(),
                    r.profile.clone(),
                    r.project_key.clone().unwrap_or_default(),
                ),
                None,
                format!(
                    "プロジェクト {}",
                    r.project_label
                        .clone()
                        .or_else(|| r.project_key.clone())
                        .unwrap_or_default()
                ),
            ),
            (Some(r), 4) => (
                Scope::Profile(r.connection_id.clone(), r.profile.clone()),
                Some((r.connection_id.clone(), r.profile.clone(), r.cwd.clone())),
                format!("ディレクトリ {}", r.cwd),
            ),
            _ => (Scope::All, None, "すべて".to_string()),
        };
        self.apply_nav_scope(scope, dir);
        if let Some(owner) = owner {
            self.select_owner_if_visible(&owner);
        }
        self.status =
            StatusMessage::Info(format!("範囲: {} (t で次へ)", sanitize_for_display(&label)));
        Vec::new()
    }

    fn apply_nav_scope(&mut self, scope: Scope, dir: Option<(String, String, String)>) {
        self.cancel_pending_restore();
        self.scope = scope;
        self.nav.dir_scope = dir;
        self.active_workset = None;
        if let Some(i) = self.scope_rows().iter().position(|s| s == &self.scope) {
            self.scope_selected = i;
        }
        self.clamp_selected();
        self.mark_selection_changed();
    }

    fn select_owner_if_visible(&mut self, owner: &OwnerKey) {
        if let Some(i) = self
            .visible_rows()
            .iter()
            .position(|r| &r.owner_key() == owner)
        {
            self.selected = i;
        }
    }

    // ------------------------------------------------------------ list keys

    /// List keys of this slice, before the normal list keys. `None`: not one.
    pub(super) fn nav_normal_key(&mut self, key: KeyCode) -> Option<Vec<Effect>> {
        if self.nav.sheet.is_some() {
            return Some(self.nav_sheet_key(key));
        }
        match key {
            KeyCode::Esc if !self.nav.marks.is_empty() => {
                let n = self.nav.marks.len();
                self.nav.marks.clear();
                self.nav.anchor = None;
                self.status = StatusMessage::Info(format!("選択を解除しました ({n}件)"));
            }
            KeyCode::Char(' ') if self.focus == Focus::List => self.toggle_mark(),
            KeyCode::Char('V') => self.mark_range(),
            KeyCode::Char('.') => self.open_bulk_sheet(),
            KeyCode::Char('\'') => self.open_views_sheet(),
            KeyCode::Char('t') => return Some(self.cycle_scope()),
            KeyCode::Char(':') => return Some(self.open_palette()),
            _ => return None,
        }
        Some(Vec::new())
    }

    pub fn is_marked(&self, owner: &OwnerKey) -> bool {
        self.nav.marks.contains(owner)
    }

    fn toggle_mark(&mut self) {
        let Some(owner) = self.selected_owner() else {
            return;
        };
        if let Some(i) = self.nav.marks.iter().position(|o| o == &owner) {
            self.nav.marks.remove(i);
        } else {
            self.nav.marks.push(owner.clone());
        }
        self.nav.anchor = Some(owner);
        self.move_focus_cursor(1);
        self.mark_status();
    }

    fn mark_owner(&mut self, owner: OwnerKey) {
        if !self.nav.marks.contains(&owner) {
            self.nav.marks.push(owner);
        }
    }

    /// `V`: marks every shown row from the last Space row to the cursor.
    fn mark_range(&mut self) {
        let rows: Vec<OwnerKey> = self.visible_rows().iter().map(|r| r.owner_key()).collect();
        let Some(cur) = rows.get(self.selected).cloned() else {
            return;
        };
        let from = self
            .nav
            .anchor
            .as_ref()
            .and_then(|a| rows.iter().position(|o| o == a))
            .unwrap_or(self.selected);
        let (lo, hi) = (from.min(self.selected), from.max(self.selected));
        for o in rows[lo..=hi].iter().cloned() {
            self.mark_owner(o);
        }
        self.nav.anchor = Some(cur);
        self.mark_status();
    }

    /// Shift+↑/↓: marks the row under the cursor and the one moved to.
    pub fn extend_marks(&mut self, down: bool) {
        if self.mode != Mode::Normal || self.focus != Focus::List || self.nav.sheet.is_some() {
            return;
        }
        if let Some(o) = self.selected_owner() {
            self.mark_owner(o);
        }
        self.move_focus_cursor(if down { 1 } else { -1 });
        if let Some(o) = self.selected_owner() {
            self.nav.anchor = Some(o.clone());
            self.mark_owner(o);
        }
        self.ensure_cursor_visible();
        self.mark_status();
    }

    fn mark_status(&mut self) {
        self.status = StatusMessage::Info(if self.nav.marks.is_empty() {
            "選択なし".into()
        } else {
            format!(
                "{}件を選択中 · . でまとめて操作 · Esc で解除",
                self.nav.marks.len()
            )
        });
    }

    // ------------------------------------------------------------ sheets

    fn open_bulk_sheet(&mut self) {
        if self.nav.marks.is_empty() {
            self.status = StatusMessage::Info("Space で選んでから . で操作します".into());
            return;
        }
        self.nav.sheet = Some(NavSheet::Bulk { sel: 0 });
    }

    fn open_views_sheet(&mut self) {
        self.nav.sheet = Some(NavSheet::Views {
            sel: 0,
            naming: None,
            delete_armed: None,
        });
    }

    pub fn nav_sheet_open(&self) -> bool {
        self.nav.sheet.is_some()
    }

    fn nav_sheet_key(&mut self, key: KeyCode) -> Vec<Effect> {
        let Some(sheet) = self.nav.sheet.clone() else {
            return Vec::new();
        };
        match sheet {
            NavSheet::Bulk { sel } => self.bulk_key(sel, key),
            NavSheet::BulkWorkset { sel } => {
                self.bulk_workset_key(sel, key);
                Vec::new()
            }
            NavSheet::Views {
                sel,
                naming,
                delete_armed,
            } => {
                self.views_key(sel, naming, delete_armed, key);
                Vec::new()
            }
        }
    }

    fn bulk_key(&mut self, sel: usize, key: KeyCode) -> Vec<Effect> {
        let n = BULK_ACTIONS.len();
        let pick = match key {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.nav.sheet = None;
                return Vec::new();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.nav.sheet = Some(NavSheet::Bulk {
                    sel: sel.saturating_sub(1),
                });
                return Vec::new();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.nav.sheet = Some(NavSheet::Bulk {
                    sel: (sel + 1).min(n - 1),
                });
                return Vec::new();
            }
            KeyCode::Char(c @ '1'..='9') if (c as usize - '1' as usize) < n => {
                c as usize - '1' as usize
            }
            KeyCode::Enter => sel,
            _ => return Vec::new(),
        };
        self.nav.sheet = None;
        match pick {
            0 => {
                let text = self.bulk_handoff_text();
                self.copy_text("引き継ぎ", text)
            }
            1 => {
                self.nav.sheet = Some(NavSheet::BulkWorkset { sel: 0 });
                Vec::new()
            }
            2 => {
                self.toggle_mute_marked();
                Vec::new()
            }
            _ => {
                let text = self
                    .nav
                    .marks
                    .iter()
                    .map(|o| format!("{}\t{}\t{}", o.connection_id, o.profile, o.id))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.copy_text("ID", text)
            }
        }
    }

    /// Exact owners plus the title and cwd the list already shows; never
    /// a transcript body.
    pub fn bulk_handoff_text(&self) -> String {
        let mut md = format!("## Hermes 引き継ぎ ({}件)\n\n", self.nav.marks.len());
        for o in &self.nav.marks {
            md.push_str(&format!("- {}/{}/{}", o.connection_id, o.profile, o.id));
            if let Some(r) = self.sessions.iter().find(|r| &r.owner_key() == o) {
                let title = sanitize_for_display(&r.title);
                if !title.trim().is_empty() {
                    md.push_str(&format!(" — {}", title.trim()));
                }
                if !r.cwd.is_empty() {
                    md.push_str(&format!(" ({})", sanitize_for_display(&r.cwd)));
                }
            }
            md.push('\n');
        }
        md
    }

    /// Distinct host/profile pairs of the marked rows, marking order.
    fn marked_pairs(&self) -> Vec<crate::worksets::WorksetMember> {
        let mut out: Vec<crate::worksets::WorksetMember> = Vec::new();
        for o in &self.nav.marks {
            let m = crate::worksets::WorksetMember {
                connection_id: o.connection_id.clone(),
                profile: Some(o.profile.clone()),
            };
            if !out.contains(&m) {
                out.push(m);
            }
        }
        out
    }

    fn bulk_workset_key(&mut self, sel: usize, key: KeyCode) {
        let n = self.worksets.len() + 1;
        match key {
            KeyCode::Esc | KeyCode::Char('q') => self.nav.sheet = None,
            KeyCode::Up | KeyCode::Char('k') => {
                self.nav.sheet = Some(NavSheet::BulkWorkset {
                    sel: sel.saturating_sub(1),
                })
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.nav.sheet = Some(NavSheet::BulkWorkset {
                    sel: (sel + 1).min(n - 1),
                })
            }
            KeyCode::Enter => {
                self.nav.sheet = None;
                let pairs = self.marked_pairs();
                if sel >= self.worksets.len() {
                    // A new set: the normal editor, pre-filled; the user
                    // names it and saves with Enter there.
                    self.start_workset_edit(None);
                    self.workset_edit_members = pairs;
                    self.status = StatusMessage::Info(
                        "名前を入力して Enter で保存します (選択したホスト/プロファイル入り)"
                            .into(),
                    );
                    return;
                }
                let set = &mut self.worksets[sel];
                let mut added = 0;
                for m in pairs {
                    if set.members.contains(&m) {
                        continue;
                    }
                    if set.members.len() >= crate::worksets::MAX_WORKSET_MEMBERS {
                        self.status = StatusMessage::Error(format!(
                            "ワークセットは {} 件までです ({added} 件だけ追加しました)",
                            crate::worksets::MAX_WORKSET_MEMBERS
                        ));
                        return;
                    }
                    set.members.push(m);
                    added += 1;
                }
                self.status = StatusMessage::Info(format!(
                    "ワークセット「{}」に {added} 件追加しました",
                    sanitize_for_display(&set.name)
                ));
            }
            _ => {}
        }
    }

    pub fn is_muted(&self, owner: &OwnerKey) -> bool {
        self.nav.store.muted.contains(owner)
    }

    /// Mutes the marked rows, or unmutes them when all are muted already.
    /// Local only: the mark lives in the tool's private file.
    fn toggle_mute_marked(&mut self) {
        let all_muted = self.nav.marks.iter().all(|o| self.is_muted(o));
        let before = self.nav.store.muted.clone();
        if all_muted {
            let marks = self.nav.marks.clone();
            self.nav.store.muted.retain(|o| !marks.contains(o));
        } else {
            for o in self.nav.marks.clone() {
                if self.nav.store.muted.contains(&o) {
                    continue;
                }
                if self.nav.store.muted.len() >= crate::nav_state::MAX_MUTED {
                    self.nav.store.muted = before;
                    self.status = StatusMessage::Error(format!(
                        "ミュートは {} 件までです",
                        crate::nav_state::MAX_MUTED
                    ));
                    return;
                }
                self.nav.store.muted.push(o);
            }
        }
        if let Err(e) = self.save_nav_store() {
            self.nav.store.muted = before;
            self.status = StatusMessage::Error(e);
            return;
        }
        self.status = StatusMessage::Info(format!(
            "{}件を{}しました",
            self.nav.marks.len(),
            if all_muted {
                "ミュート解除"
            } else {
                "ミュート"
            }
        ));
    }

    fn save_nav_store(&self) -> Result<(), String> {
        if !self.nav.persist {
            return Ok(());
        }
        self.nav
            .store
            .save(self.config_path.as_deref())
            .map_err(|e| {
                format!("保存できませんでした (設定ディレクトリは非公開である必要があります): {e}")
            })
    }

    // ------------------------------------------------------------ views

    fn current_view_scope(&self) -> ViewScope {
        if let Some(cwd) = self.nav_dir_scope()
            && let Scope::Profile(c, p) = &self.scope
        {
            return ViewScope::Dir {
                connection_id: c.clone(),
                profile: p.clone(),
                cwd: cwd.to_string(),
            };
        }
        match &self.scope {
            Scope::All => ViewScope::All,
            Scope::Source(c) => ViewScope::Host {
                connection_id: c.clone(),
            },
            Scope::Profile(c, p) => ViewScope::Profile {
                connection_id: c.clone(),
                profile: p.clone(),
            },
            Scope::Project(c, p, k) | Scope::ProjectSub(c, p, k, _) => ViewScope::Project {
                connection_id: c.clone(),
                profile: p.clone(),
                project: k.clone(),
            },
            Scope::Merged(m) => match (&m.connection_id, &m.profile) {
                (Some(c), Some(p)) => ViewScope::Profile {
                    connection_id: c.clone(),
                    profile: p.clone(),
                },
                (Some(c), None) => ViewScope::Host {
                    connection_id: c.clone(),
                },
                _ => ViewScope::All,
            },
        }
    }

    /// Saves the current search (with chips), scope and sort/group as `name`,
    /// replacing a view of the same name.
    pub fn save_view(&mut self, name: &str) -> Result<(), String> {
        crate::nav_state::validate_view_name(name)?;
        let view = SavedView {
            name: name.to_string(),
            query: self.search_query.clone(),
            scope: self.current_view_scope(),
            sort: self.library_state.sort_mode,
            group: self.library_state.group_mode,
        };
        view.validate()?;
        let before = self.nav.store.views.clone();
        if let Some(i) = self.nav.store.views.iter().position(|v| v.name == name) {
            self.nav.store.views[i] = view;
        } else if self.nav.store.views.len() >= crate::nav_state::MAX_VIEWS {
            return Err(format!(
                "ビューは {} 件までです — d を2回押して消してから保存してください",
                crate::nav_state::MAX_VIEWS
            ));
        } else {
            self.nav.store.views.push(view);
        }
        if let Err(e) = self.save_nav_store() {
            self.nav.store.views = before;
            return Err(e);
        }
        Ok(())
    }

    /// Restores view `index`: search text and chips, scope, sort/group.
    pub fn recall_view(&mut self, index: usize) -> bool {
        let Some(view) = self.nav.store.views.get(index).cloned() else {
            self.status = StatusMessage::Info(format!("ビュー {} はありません", index + 1));
            return false;
        };
        let (scope, dir) = match &view.scope {
            ViewScope::All => (Scope::All, None),
            ViewScope::Host { connection_id } => (Scope::Source(connection_id.clone()), None),
            ViewScope::Profile {
                connection_id,
                profile,
            } => (Scope::Profile(connection_id.clone(), profile.clone()), None),
            ViewScope::Project {
                connection_id,
                profile,
                project,
            } => (
                Scope::Project(connection_id.clone(), profile.clone(), project.clone()),
                None,
            ),
            ViewScope::Dir {
                connection_id,
                profile,
                cwd,
            } => (
                Scope::Profile(connection_id.clone(), profile.clone()),
                Some((connection_id.clone(), profile.clone(), cwd.clone())),
            ),
        };
        self.search_query = view.query.clone();
        self.remote_search_active = false;
        self.library_state.sort_mode = view.sort;
        self.library_state.group_mode = view.group;
        self.apply_nav_scope(scope, dir);
        self.selected = 0;
        self.status = StatusMessage::Info(format!(
            "ビュー「{}」を表示しています",
            sanitize_for_display(&view.name)
        ));
        true
    }

    fn views_key(
        &mut self,
        sel: usize,
        naming: Option<String>,
        armed: Option<usize>,
        key: KeyCode,
    ) {
        let n = self.nav.store.views.len();
        if let Some(mut name) = naming {
            match key {
                KeyCode::Esc => {
                    self.nav.sheet = Some(NavSheet::Views {
                        sel,
                        naming: None,
                        delete_armed: None,
                    })
                }
                KeyCode::Enter => match self.save_view(name.trim()) {
                    Ok(()) => {
                        self.status = StatusMessage::Info(format!(
                            "ビュー「{}」を保存しました",
                            sanitize_for_display(name.trim())
                        ));
                        let at = self
                            .nav
                            .store
                            .views
                            .iter()
                            .position(|v| v.name == name.trim())
                            .unwrap_or(0);
                        self.nav.sheet = Some(NavSheet::Views {
                            sel: at,
                            naming: None,
                            delete_armed: None,
                        });
                    }
                    Err(e) => {
                        self.status = StatusMessage::Error(e);
                        self.nav.sheet = Some(NavSheet::Views {
                            sel,
                            naming: Some(name),
                            delete_armed: None,
                        });
                    }
                },
                KeyCode::Backspace => {
                    name.pop();
                    self.nav.sheet = Some(NavSheet::Views {
                        sel,
                        naming: Some(name),
                        delete_armed: None,
                    });
                }
                KeyCode::Char(c) if !c.is_control() => {
                    if name.chars().count() < crate::nav_state::MAX_VIEW_NAME_CHARS {
                        name.push(c);
                    }
                    self.nav.sheet = Some(NavSheet::Views {
                        sel,
                        naming: Some(name),
                        delete_armed: None,
                    });
                }
                _ => {}
            }
            return;
        }
        let set = |sel: usize, armed: Option<usize>| NavSheet::Views {
            sel,
            naming: None,
            delete_armed: armed,
        };
        match key {
            KeyCode::Esc | KeyCode::Char('q' | '\'') => self.nav.sheet = None,
            KeyCode::Up | KeyCode::Char('k') => {
                self.nav.sheet = Some(set(sel.saturating_sub(1), None))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.nav.sheet = Some(set((sel + 1).min(n.saturating_sub(1)), None))
            }
            KeyCode::Char('s') => {
                self.nav.sheet = Some(NavSheet::Views {
                    sel,
                    naming: Some(String::new()),
                    delete_armed: None,
                })
            }
            KeyCode::Char('d') if sel < n => {
                if armed == Some(sel) {
                    let before = self.nav.store.views.clone();
                    let gone = self.nav.store.views.remove(sel);
                    if let Err(e) = self.save_nav_store() {
                        self.nav.store.views = before;
                        self.status = StatusMessage::Error(e);
                    } else {
                        self.status = StatusMessage::Info(format!(
                            "ビュー「{}」を削除しました",
                            sanitize_for_display(&gone.name)
                        ));
                    }
                    let n = self.nav.store.views.len();
                    self.nav.sheet = Some(set(sel.min(n.saturating_sub(1)), None));
                } else {
                    self.status =
                        StatusMessage::Info("もう一度 d を押すとこのビューを削除します".into());
                    self.nav.sheet = Some(set(sel, Some(sel)));
                }
            }
            KeyCode::Char(c @ '1'..='9') => {
                if self.recall_view(c as usize - '1' as usize) {
                    self.nav.sheet = None;
                }
            }
            KeyCode::Enter if sel < n => {
                if self.recall_view(sel) {
                    self.nav.sheet = None;
                }
            }
            _ => self.nav.sheet = Some(set(sel, None)),
        }
    }

    /// The open sheet as (title, rows (text, usable), selected, footer, input).
    pub fn nav_sheet_view(&self) -> Option<NavSheetView> {
        let sheet = self.nav.sheet.as_ref()?;
        Some(match sheet {
            NavSheet::Bulk { sel } => NavSheetView {
                title: format!("まとめて操作 ({}件)", self.nav.marks.len()),
                rows: BULK_ACTIONS
                    .iter()
                    .enumerate()
                    .map(|(i, a)| (format!("{} {a}", i + 1), true))
                    .collect(),
                selected: *sel,
                footer: "Enter / 1–4 実行 · Esc 閉じる · 送信・削除はしません".into(),
                input: None,
            },
            NavSheet::BulkWorkset { sel } => NavSheetView {
                title: "ワークセットに追加".into(),
                rows: self
                    .worksets
                    .iter()
                    .map(|w| {
                        (
                            format!("{} ({}件)", sanitize_for_display(&w.name), w.members.len()),
                            true,
                        )
                    })
                    .chain(std::iter::once((
                        "＋ 新しいワークセット…".to_string(),
                        true,
                    )))
                    .collect(),
                selected: *sel,
                footer: format!(
                    "Enter 追加 · Esc 閉じる · ホスト/プロファイル {}組",
                    self.marked_pairs().len()
                ),
                input: None,
            },
            NavSheet::Views { sel, naming, .. } => NavSheetView {
                title: "保存ビュー".into(),
                rows: if self.nav.store.views.is_empty() {
                    vec![("まだありません — s で今の絞り込みを保存".into(), false)]
                } else {
                    self.nav
                        .store
                        .views
                        .iter()
                        .enumerate()
                        .map(|(i, v)| (format!("{} {}", i + 1, view_summary(v)), true))
                        .collect()
                },
                selected: *sel,
                footer: if naming.is_some() {
                    "名前を入力 · Enter 保存 · Esc やめる".into()
                } else {
                    "1–9 / Enter 呼び出し · s 今の絞り込みを保存 · d d 削除 · Esc 閉じる".into()
                },
                input: naming.clone(),
            },
        })
    }

    // ------------------------------------------------------------ palette

    /// Palette entries matching the query, substring hits first.
    pub(super) fn palette_entries(&self) -> Vec<&'static PaletteEntry> {
        let q = &self.desk.palette_query;
        let mut ranked: Vec<(u8, usize, &'static PaletteEntry)> = PALETTE
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let hay = format!("{} {} {}", e.label, e.alias, e.key);
                fuzzy_rank(&hay, q).map(|r| (r, i, e))
            })
            .collect();
        ranked.sort_by_key(|(r, i, _)| (*r, *i));
        ranked.into_iter().map(|(_, _, e)| e).collect()
    }

    /// `Err(reason)` when the entry cannot run right now.
    pub fn palette_available(&self, e: &PaletteEntry) -> Result<(), &'static str> {
        match e.need {
            PaletteNeed::Nothing => Ok(()),
            PaletteNeed::Selection if self.selected_owner().is_none() => {
                Err("セッションが選ばれていません")
            }
            PaletteNeed::Marks if self.nav.marks.is_empty() => Err("Space で選んでから使えます"),
            _ => Ok(()),
        }
    }

    /// Rows for drawing: (label with its English alias, key, reason it is
    /// unavailable). The alias stays visible because SPEC pins the English
    /// action names that earlier rounds showed and scripts look for.
    pub fn palette_rows(&self) -> Vec<(String, &'static str, Option<&'static str>)> {
        self.palette_entries()
            .into_iter()
            .map(|e| {
                (
                    // An entry whose label is already the pinned English name
                    // shows it alone (SPEC checks it verbatim).
                    if e.label == e.alias || e.label.is_ascii() {
                        e.label.to_string()
                    } else {
                        format!("{} · {}", e.label, e.alias)
                    },
                    e.key,
                    self.palette_available(e).err(),
                )
            })
            .collect()
    }

    /// Runs a list-key entry exactly as its key would.
    pub(super) fn run_palette_key(&mut self, c: char) -> Vec<Effect> {
        self.mode = Mode::Normal;
        self.handle_key_normal(KeyCode::Char(c))
    }

    // ------------------------------------------------------------ which-key

    /// The keys valid after a pending Ctrl-X, greyed (false) when they would
    /// do nothing now. `None` when no chord is pending.
    pub fn whichkey_entries(&self) -> Option<Vec<WhichKey>> {
        if self.mode != Mode::Compose || !self.compose.edit.chord {
            return None;
        }
        if self.compose_ask().is_some() {
            return Some(vec![
                ("W", "ボックス一覧", true),
                ("C", "引き継ぎ", true),
                ("A", "入力欄で答える", true),
                ("Enter", "カードを確定", self.clarify_card_open()),
            ]);
        }
        Some(self.chord_entries())
    }

    /// The Ctrl-X keys outside a question, greyed when they would do
    /// nothing now.
    fn chord_entries(&self) -> Vec<WhichKey> {
        let typed = !self.compose.input.is_empty();
        let thread = self.compose_thread();
        let queued = thread.is_some_and(|t| !t.queued.is_empty());
        let answer = thread.is_some_and(|t| t.turns.iter().any(|x| !x.reply.trim().is_empty()));
        let counts = self.attention_counts();
        let boxes = self.compose.threads.len() > 1;
        vec![
            ("Enter", "送信", typed),
            ("S", "今すぐ送信", typed || queued),
            ("E", "エディタ", true),
            ("Q", "予約一覧", queued),
            ("P", "貼り付けを展開", !self.compose.edit.pills.is_empty()),
            ("V", "送信内容の確認", typed),
            ("I", "要対応へ", counts.jumpable() > 0),
            ("U", "最初の未読", counts.unread > 0),
            ("N", "次のボックス", boxes),
            ("B", "前のボックス", boxes),
            ("W", "ボックス一覧", true),
            ("H", "次のホスト", self.sources.len() > 1),
            ("Y", "回答をコピー", answer),
            ("C", "引き継ぎ", true),
            ("A", "質問に戻る", self.clarify_parked()),
            ("G", "発言の操作", true),
            ("O", "目次", true),
            ("R", "復旧", true),
            ("T", "検証", true),
            ("D", "診断", true),
            ("M", "マウス", true),
            // r12-attn / r12-look / r12-cost keys (merged at integration).
            ("J", "要対応の一覧", true),
            ("X", "直前の入力欄", self.has_previous_box()),
            ("F", "別の方法を頼む文", self.stuck_card().is_some()),
            ("Z", "書きかけを退避", typed),
            ("L", "退避の一覧", !self.look.stash.is_empty()),
            ("0", "要約を頼む文", !typed),
            (
                "1-9",
                "定型文",
                self.look.config.quick_dials.iter().any(|d| d.is_some()),
            ),
            ("%", "/compress を入力", !typed),
            ("-", "変更 (差分)", true), // r13-diff
            (":", "操作一覧 (この一覧)", true),
        ]
    }

    // ------------------------------------------------------------ box palette

    /// Ctrl-X `:`: the box's Ctrl-X actions with their keys. The two
    /// sending keys (Enter, S) are left out: the palette never sends.
    pub(super) fn open_box_palette(&mut self) {
        if self.mode == Mode::Compose {
            self.nav.box_palette = Some((String::new(), 0));
        }
    }

    pub fn box_palette_open(&self) -> bool {
        self.mode == Mode::Compose && self.nav.box_palette.is_some()
    }

    /// Matching rows: (key, label, usable now).
    pub fn box_palette_rows(&self) -> Vec<WhichKey> {
        let Some((query, _)) = &self.nav.box_palette else {
            return Vec::new();
        };
        let entries = self.chord_entries();
        let mut ranked: Vec<(u8, usize, WhichKey)> = entries
            .into_iter()
            .enumerate()
            // 1-9 is a range, not one replayable key.
            .filter(|(_, (k, _, _))| !matches!(*k, "Enter" | "S" | "1-9"))
            .filter_map(|(i, e)| fuzzy_rank(&format!("{} {}", e.1, e.0), query).map(|r| (r, i, e)))
            .collect();
        ranked.sort_by_key(|(r, i, _)| (*r, *i));
        ranked.into_iter().map(|(_, _, e)| e).collect()
    }

    /// A key while the box palette is open. `Some(c)`: run Ctrl-X `c`
    /// (the caller replays the chord, so it does exactly what the keys do).
    pub fn box_palette_key(&mut self, code: KeyCode) -> Option<char> {
        let rows = self.box_palette_rows();
        let (query, cursor) = self.nav.box_palette.as_mut()?;
        match code {
            KeyCode::Esc => self.nav.box_palette = None,
            KeyCode::Up => *cursor = cursor.saturating_sub(1),
            KeyCode::Down => *cursor = (*cursor + 1).min(rows.len().saturating_sub(1)),
            KeyCode::Backspace => {
                query.pop();
                *cursor = 0;
            }
            KeyCode::Char(c) if !c.is_control() && query.chars().count() < 40 => {
                query.push(c);
                *cursor = 0;
            }
            KeyCode::Enter => {
                let (key, label, ok) = *rows.get(*cursor)?;
                if !ok {
                    self.status = StatusMessage::Info(format!("{label}: 今は使えません"));
                    return None;
                }
                self.nav.box_palette = None;
                return key.chars().next().map(|c| c.to_ascii_lowercase());
            }
            _ => {}
        }
        None
    }

    fn clarify_card_open(&self) -> bool {
        self.compose_ask()
            .is_some_and(|a| a.kind == AskKind::Clarify)
    }
}

fn host_label(r: &SessionRow) -> &str {
    if r.connection_label.is_empty() {
        &r.connection_id
    } else {
        &r.connection_label
    }
}

/// A sheet ready to draw.
#[derive(Debug, Clone, Default)]
pub struct NavSheetView {
    pub title: String,
    pub rows: Vec<(String, bool)>,
    pub selected: usize,
    pub footer: String,
    pub input: Option<String>,
}

fn view_summary(v: &SavedView) -> String {
    let mut parts = vec![sanitize_for_display(&v.name)];
    let q = nav_filter::display(&v.query);
    if !q.is_empty() {
        parts.push(q);
    }
    let scope = match &v.scope {
        ViewScope::All => None,
        ViewScope::Host { connection_id } => Some(format!("ホスト {connection_id}")),
        ViewScope::Profile {
            connection_id,
            profile,
        } => Some(format!("{connection_id}/{profile}")),
        ViewScope::Project { project, .. } => Some(format!("プロジェクト {project}")),
        ViewScope::Dir { cwd, .. } => Some(format!("ディレクトリ {cwd}")),
    };
    if let Some(s) = scope {
        parts.push(sanitize_for_display(&s));
    }
    if v.sort != crate::library::SortMode::Updated {
        parts.push(format!("並び {:?}", v.sort));
    }
    parts.join(" · ")
}
