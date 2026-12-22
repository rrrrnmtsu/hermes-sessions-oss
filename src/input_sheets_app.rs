//! Round 10 slice A (input side), three sheets over the box or the list:
//!
//! - the open-box drawer (`Ctrl-X W` in the box, `B` in the list): every
//!   open box and unsent draft by exact owner (or 新規 scope) with counts
//!   only; Enter moves focus, nothing else;
//! - the outgoing preview (`Ctrl-X V`): what a send would carry (pills
//!   expanded, attachments, destination, 送信 / 予約 / 割り込み); Enter in it
//!   is not a send;
//! - the handoff copy (`Ctrl-X C`, pager `C`): a markdown block with the
//!   exact owner, excerpts, receipt, observed tool outcomes and pending
//!   questions, to the local clipboard only. Nothing is persisted.
use super::compose_app::{AcpConn, busy_status, refused_command};
use super::compose_edit::MAX_PROMPT_CHARS;
use super::compose_ux::entry_text;
use super::*;
use crossterm::event::KeyModifiers;

/// The drawer, while open.
#[derive(Debug, Clone, Default)]
pub struct BoxDrawer {
    pub sel: usize,
}

/// One row of the drawer: an open box or an unsent draft. Counts only —
/// the draft's text never leaves the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerRow {
    /// What Enter focuses.
    pub target: ComposeTarget,
    /// `connection / profile / id`, or `新規 · connection / profile · cwd`.
    pub owner_label: String,
    pub title: Option<String>,
    pub draft_chars: usize,
    pub images: usize,
    pub queued: usize,
    pub held: bool,
    /// `承認待ち` / `質問待ち` while the agent waits for an answer.
    pub ask: Option<String>,
    pub running: bool,
    pub attention: Option<Attention>,
    /// The box on screen now.
    pub current: bool,
    /// Not started yet, or started but its session id is not known.
    pub new_thread: bool,
}

/// What a send from the box would carry, as the preview shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingPreview {
    pub destination: String,
    pub title: Option<String>,
    pub new_thread: bool,
    /// The text that would go out (pills expanded).
    pub text: String,
    pub chars: usize,
    pub lines: usize,
    /// Paste pills expanded into `text`.
    pub pills: usize,
    /// Byte size of each attachment whose chip is in the text.
    pub images: Vec<usize>,
    /// ACP or the one-shot fallback.
    pub transport: String,
    /// What Enter / Tab / Ctrl-S would do now.
    pub mode: String,
    /// Why a send would be refused, if it would.
    pub problem: Option<String>,
}

/// What a handoff copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffPick {
    LastAnswer,
    LastTurn,
    /// The transcript pager's entry at this index.
    PagerEntry(usize),
    /// Slice B's turn verification panel: the turn it shows, else the
    /// box's last turn.
    Verification,
}

/// The handoff chooser, while open.
#[derive(Debug, Clone, Default)]
pub struct HandoffSheet {
    pub sel: usize,
}

/// The chooser's rows: (label, pick).
pub const HANDOFF_CHOICES: [(&str, HandoffPick); 3] = [
    ("最後の回答", HandoffPick::LastAnswer),
    ("最後のターン (指示・ツール・回答)", HandoffPick::LastTurn),
    ("ターン検証 (観測 / 申告)", HandoffPick::Verification),
];
pub const HANDOFF_HINT: &str = "↑↓/数字 選択 · Enter でコピー (この端末のクリップボードだけ · 何も送りません) · Esc 閉じる · 全体ビュー (Ctrl-T) では項目を選んで C";
pub const DRAWER_HINT: &str =
    "↑↓ 選択 · Enter でそのボックスへ (送信・回答はしません) · Esc 閉じる";
pub const OUTGOING_HINT: &str =
    "↑↓ PgUp/PgDn スクロール · Esc 閉じる · ここでは送信しません (送信は入力欄で)";

/// One excerpt in a handoff is cut here.
const EXCERPT_CHARS: usize = 4000;
const QUESTION_CHARS: usize = 600;
const SECTION_LINE_CHARS: usize = 400;
const SECTION_LINES: usize = 200;

/// `connection / profile / id`.
pub fn owner_label(o: &OwnerKey) -> String {
    sanitize_for_display(&format!("{} / {} / {}", o.connection_id, o.profile, o.id))
}

fn scope_label(s: &crate::bridge::DraftScope) -> String {
    sanitize_for_display(&format!(
        "新規 · {} / {} · {}",
        s.connection_id, s.profile, s.cwd
    ))
}

/// `2.0 KB`.
pub fn byte_size(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

/// Sanitized, cut to `max` chars with the cut marked.
fn excerpt(text: &str, max: usize) -> String {
    let clean = sanitize_for_display(text.trim());
    let n = clean.chars().count();
    if n <= max {
        return clean;
    }
    let mut out: String = clean.chars().take(max).collect();
    out.push_str(&format!("\n… (以下 {} 文字省略)", n - max));
    out
}

fn quoted(text: &str) -> String {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                ">".to_string()
            } else {
                format!("> {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl App {
    // ------------------------------------------------------------ shared

    /// One of the three sheets is in front (cli.rs routes keys to it, paste
    /// and paste-burst detection leave the box alone).
    pub fn input_sheet_open(&self) -> bool {
        let e = &self.compose.edit;
        e.drawer.is_some() || e.outgoing.is_some() || e.handoff.is_some()
    }

    /// Every key while a sheet is in front. `None`: no sheet is open.
    pub fn input_sheet_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        let sheet_mode_ok = matches!(self.mode, Mode::Normal | Mode::Compose);
        if self.compose.edit.drawer.is_some() {
            if !sheet_mode_ok {
                self.compose.edit.drawer = None;
                return None;
            }
            return Some(self.drawer_key(code, mods));
        }
        let box_sheet_ok = self.mode == Mode::Compose && self.compose_ask().is_none();
        if self.compose.edit.outgoing.is_some() {
            if !box_sheet_ok {
                self.compose.edit.outgoing = None;
                return None;
            }
            self.outgoing_key(code, mods);
            return Some(Vec::new());
        }
        if self.compose.edit.handoff.is_some() {
            // The handoff names the pending question, so it may open over it.
            if self.mode != Mode::Compose {
                self.compose.edit.handoff = None;
                return None;
            }
            return Some(self.handoff_key(code, mods));
        }
        None
    }

    fn target_title(
        &self,
        owner: Option<&OwnerKey>,
        thread: Option<&TurnThread>,
    ) -> Option<String> {
        owner
            .and_then(|o| self.sessions.iter().find(|r| r.owner_key() == *o))
            .map(|r| r.title.clone())
            .or_else(|| thread.and_then(|t| t.title.clone()))
            .map(|t| sanitize_for_display(&t))
            .filter(|t| !t.trim().is_empty())
    }

    fn target_label(&self, target: &ComposeTarget) -> (String, Option<String>, bool) {
        match target {
            ComposeTarget::Owner(o) => {
                let thread = self
                    .compose
                    .threads
                    .iter()
                    .find(|t| t.owner.as_ref() == Some(o));
                (owner_label(o), self.target_title(Some(o), thread), false)
            }
            ComposeTarget::Draft(s) => (scope_label(s), None, true),
            ComposeTarget::Thread(id) => {
                let thread = self.compose.threads.iter().find(|t| t.id == *id);
                match thread {
                    Some(t) => match &t.owner {
                        Some(o) => (owner_label(o), self.target_title(Some(o), Some(t)), false),
                        None => (
                            sanitize_for_display(&format!(
                                "新規 · {} / {} (開始中)",
                                t.connection_id, t.profile
                            )),
                            None,
                            true,
                        ),
                    },
                    None => ("新規".into(), None, true),
                }
            }
        }
    }

    // ------------------------------------------------------------ drawer

    /// Every open box and unsent draft, in the order Ctrl-X N/B walks the
    /// boxes, then drafts not yet started, then the box in front if it is
    /// neither.
    pub fn box_drawer_rows(&self) -> Vec<DrawerRow> {
        let current_target = self.compose.target.clone();
        let current_thread = self.compose_thread_id();
        let in_box = self.mode == Mode::Compose;
        let current_draft = (
            self.expand_pills(self.compose.input.as_str())
                .chars()
                .count(),
            self.images_in_text(self.compose.input.as_str()).len(),
        );
        let mut stash = self.stashed_draft_counts();
        let mut rows = Vec::new();
        for t in &self.compose.threads {
            let target = match &t.owner {
                Some(o) => ComposeTarget::Owner(o.clone()),
                None => ComposeTarget::Thread(t.id),
            };
            let is_current = current_thread == Some(t.id);
            let (draft_chars, images) = if is_current {
                current_draft
            } else {
                let pos = stash.iter().position(|(k, _, _)| match k {
                    DraftKey::Thread(id) => *id == t.id,
                    DraftKey::Owner(o) => t.owner.as_ref() == Some(o),
                    DraftKey::Scope(_) => false,
                });
                pos.map(|i| {
                    let (_, c, n) = stash.remove(i);
                    (c, n)
                })
                .unwrap_or((0, 0))
            };
            let (owner_label, title, new_thread) = self.target_label(&target);
            rows.push(DrawerRow {
                target,
                owner_label,
                title,
                draft_chars,
                images,
                queued: t.queued.len(),
                held: t.queue_paused(),
                ask: t.ask.as_ref().map(|a| {
                    match a.kind {
                        AskKind::Approval => "承認待ち",
                        AskKind::Clarify => "質問待ち",
                    }
                    .to_string()
                }),
                running: t.running(),
                attention: self.thread_attention(t),
                current: in_box && is_current,
                new_thread,
            });
        }
        for (key, chars, images) in stash {
            let target = match key {
                DraftKey::Owner(o) => ComposeTarget::Owner(o),
                DraftKey::Scope(s) => ComposeTarget::Draft(s),
                // A thread that no longer exists has no box to focus.
                DraftKey::Thread(_) => continue,
            };
            if Some(&target) == current_target.as_ref() {
                continue;
            }
            rows.push(self.plain_row(target, chars, images, false));
        }
        if current_thread.is_none()
            && let Some(target) = current_target
            && !rows.iter().any(|r| r.target == target)
        {
            rows.push(self.plain_row(target, current_draft.0, current_draft.1, in_box));
        }
        rows
    }

    fn plain_row(
        &self,
        target: ComposeTarget,
        draft_chars: usize,
        images: usize,
        current: bool,
    ) -> DrawerRow {
        let (owner_label, title, new_thread) = self.target_label(&target);
        DrawerRow {
            target,
            owner_label,
            title,
            draft_chars,
            images,
            queued: 0,
            held: false,
            ask: None,
            running: false,
            attention: None,
            current,
            new_thread,
        }
    }

    /// `B` in the list / `Ctrl-X W` in the box.
    pub(super) fn open_box_drawer(&mut self) -> Vec<Effect> {
        let rows = self.box_drawer_rows();
        if rows.is_empty() {
            self.status = StatusMessage::Info(
                "開いているボックスはありません (一覧で i を押すと開けます)".into(),
            );
            return Vec::new();
        }
        let selected = self.selected_owner().map(ComposeTarget::Owner);
        let sel = rows
            .iter()
            .position(|r| r.current)
            .or_else(|| {
                rows.iter()
                    .position(|r| selected.as_ref() == Some(&r.target))
            })
            .unwrap_or(0);
        self.compose.edit.outgoing = None;
        self.compose.edit.handoff = None;
        self.compose.edit.drawer = Some(BoxDrawer { sel });
        Vec::new()
    }

    /// The drawer's rows and selection, while it is open (for the renderer).
    pub fn box_drawer_rows_open(&self) -> Option<(Vec<DrawerRow>, usize)> {
        let d = self.compose.edit.drawer.as_ref()?;
        if !matches!(self.mode, Mode::Normal | Mode::Compose) {
            return None;
        }
        let rows = self.box_drawer_rows();
        let sel = d.sel.min(rows.len().saturating_sub(1));
        Some((rows, sel))
    }

    /// Moves the drawer's selection (tests, mouse).
    pub fn box_drawer_select(&mut self, index: usize) {
        if let Some(d) = self.compose.edit.drawer.as_mut() {
            d.sel = index;
        }
    }

    fn drawer_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Vec<Effect> {
        let rows = self.box_drawer_rows();
        let n = rows.len();
        let Some(d) = self.compose.edit.drawer.as_mut() else {
            return Vec::new();
        };
        if n == 0 {
            self.compose.edit.drawer = None;
            return Vec::new();
        }
        let sel = d.sel.min(n - 1);
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        match code {
            KeyCode::Char('c') if ctrl => self.compose.edit.drawer = None,
            _ if ctrl || mods.contains(KeyModifiers::ALT) => {}
            KeyCode::Esc | KeyCode::Char('q' | 'B') => self.compose.edit.drawer = None,
            KeyCode::Up | KeyCode::Char('k') => d.sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => d.sel = (sel + 1).min(n - 1),
            KeyCode::Home => d.sel = 0,
            KeyCode::End => d.sel = n - 1,
            // r12-attn: 1–9 jump straight to that row (focus only).
            KeyCode::Char(c @ '1'..='9') => {
                let i = (c as usize) - ('1' as usize);
                if i < n {
                    self.compose.edit.drawer = None;
                    let row = rows[i].clone();
                    self.focus_drawer_row(&row, i + 1, n);
                } else {
                    self.status = StatusMessage::Info(format!("{c} 番目のボックスはありません"));
                }
            }
            KeyCode::Enter => {
                self.compose.edit.drawer = None;
                let row = rows[sel].clone();
                self.focus_drawer_row(&row, sel + 1, n);
            }
            _ => {}
        }
        Vec::new()
    }

    /// Enter on a drawer row: only focus changes. Nothing is sent,
    /// answered, cancelled or closed.
    fn focus_drawer_row(&mut self, row: &DrawerRow, pos: usize, n: usize) {
        if row.current && self.mode == Mode::Compose {
            return;
        }
        let thread = match &row.target {
            ComposeTarget::Thread(id) => Some(*id),
            ComposeTarget::Owner(o) => self
                .compose
                .threads
                .iter()
                .find(|t| t.owner.as_ref() == Some(o))
                .map(|t| t.id),
            ComposeTarget::Draft(_) => None,
        };
        match (thread, &row.target) {
            (Some(id), _) => self.open_thread_box(id),
            (None, ComposeTarget::Owner(o)) => {
                if let Some(index) = self.visible_rows().iter().position(|r| r.owner_key() == *o) {
                    self.select_list_index(index);
                }
                self.open_compose(row.target.clone());
            }
            (None, target) => self.open_compose(target.clone()),
        }
        self.status = StatusMessage::Info(format!(
            "ボックス {pos}/{n}: {} (何も送っていません)",
            row.owner_label
        ));
    }

    // ------------------------------------------------------------ outgoing preview

    /// `Ctrl-X V`.
    pub(super) fn open_outgoing_preview(&mut self) {
        if self.mode != Mode::Compose || self.compose_ask().is_some() {
            return;
        }
        self.compose.edit.handoff = None;
        self.compose.edit.outgoing = Some(0);
    }

    pub fn outgoing_preview_open(&self) -> bool {
        self.compose.edit.outgoing.is_some()
            && self.mode == Mode::Compose
            && self.compose_ask().is_none()
    }

    /// The preview sheet's scroll, while it is open.
    pub fn outgoing_preview_scroll(&self) -> Option<u16> {
        self.outgoing_preview_open()
            .then_some(self.compose.edit.outgoing.unwrap_or(0))
    }

    /// What a send from the box would carry right now. Pure: computing it
    /// changes nothing (no status, no thread is created).
    pub fn outgoing_preview(&self) -> Option<OutgoingPreview> {
        let target = self.compose.target.as_ref()?;
        let raw = self.compose.input.to_string();
        let text = self.expand_pills(&raw);
        let pills = self
            .compose
            .edit
            .pills
            .iter()
            .filter(|p| raw.contains(&p.label))
            .count();
        let images: Vec<usize> = self
            .images_in_text(&raw)
            .iter()
            .map(|i| i.data.len())
            .collect();
        let (destination, title, new_thread) = self.target_label(target);
        let thread = self.compose_thread();
        let transport = match (self.compose.acp, thread.map(|t| t.acp)) {
            (false, _) | (_, Some(AcpConn::OneShot)) => {
                "従来方式 (画像・質問・割り込みは使えません)".to_string()
            }
            (true, Some(AcpConn::Dead)) => "ACP (切断中 · 次の送信で再接続)".to_string(),
            (true, _) => "ACP".to_string(),
        };
        let empty = text.trim().is_empty();
        let running = thread.is_some_and(TurnThread::running);
        let queued = thread.map_or(0, |t| t.queued.len());
        let mode = if empty {
            if thread.is_some_and(TurnThread::queue_paused) {
                "空欄: Enter で保留中の予約を 1 件再開します".to_string()
            } else {
                "空欄: Enter では何も送りません".to_string()
            }
        } else if running {
            let steer =
                if thread.is_some_and(|t| t.running_acp().is_some() && t.acp == AcpConn::Ready) {
                    "Ctrl-S で割り込み (/steer として今の応答へ)"
                } else {
                    "割り込みは使えません (接続待ち・従来方式)"
                };
            format!(
                "応答中: Enter では送れません · Tab で予約 ({} 件目 · 応答の後に送信) · {steer}",
                queued + 1
            )
        } else if new_thread {
            "Enter で送信 (新しい会話を始めます)".to_string()
        } else {
            "Enter で送信 (新しいターン)".to_string()
        };
        let busy_elsewhere = match target {
            ComposeTarget::Owner(o) => self
                .sessions
                .iter()
                .any(|r| r.owner_key() == *o && busy_status(r.runtime_status.as_deref())),
            _ => false,
        };
        let chars = text.chars().count();
        let problem = if empty {
            None
        } else if let Some(name) = refused_command(&text) {
            Some(format!(
                "✗ /{name} は入力欄からは送れません (Hermes の TUI タブで)"
            ))
        } else if chars > MAX_PROMPT_CHARS {
            Some(format!(
                "✗ 長すぎて送れません ({chars} 文字 · {MAX_PROMPT_CHARS} 文字まで)"
            ))
        } else if busy_elsewhere {
            Some("✗ このセッションは別の場所で実行中です (終わってから送れます)".into())
        } else if running && !images.is_empty() {
            Some("✗ 画像付きは予約・割り込みできません (応答が終わってから送れます)".into())
        } else if !images.is_empty() && transport.starts_with("従来方式") {
            Some("⚠ 従来方式では画像は送られません".into())
        } else {
            None
        };
        Some(OutgoingPreview {
            destination,
            title,
            new_thread,
            lines: if empty {
                0
            } else {
                text.lines().count().max(1)
            },
            text,
            chars,
            pills,
            images,
            transport,
            mode,
            problem,
        })
    }

    fn outgoing_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        let max = self
            .outgoing_preview()
            .map_or(0, |p| p.text.lines().count() as u16);
        let Some(scroll) = self.compose.edit.outgoing.as_mut() else {
            return;
        };
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let page = self.viewport_height.saturating_sub(12).max(1);
        match code {
            KeyCode::Char('c') if ctrl => self.compose.edit.outgoing = None,
            _ if ctrl || mods.contains(KeyModifiers::ALT) => {}
            KeyCode::Esc | KeyCode::Char('q' | 'v') => self.compose.edit.outgoing = None,
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(max),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(page),
            KeyCode::PageDown => *scroll = (*scroll + page).min(max),
            KeyCode::Home => *scroll = 0,
            // Enter closes (as in hsm) and is never a send.
            KeyCode::Enter => {
                self.compose.edit.outgoing = None;
                self.status = StatusMessage::Info(
                    "確認を閉じました (送信していません · 送信は入力欄で)".into(),
                );
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ handoff

    /// `Ctrl-X C`.
    pub(super) fn open_handoff_sheet(&mut self) {
        if self.mode != Mode::Compose {
            return;
        }
        self.compose.edit.outgoing = None;
        // No answer yet (a reply still running): start on the last turn.
        let sel = usize::from(
            self.handoff_markdown(HandoffPick::LastAnswer).is_none()
                && self.handoff_markdown(HandoffPick::LastTurn).is_some(),
        );
        self.compose.edit.handoff = Some(HandoffSheet { sel });
    }

    pub fn handoff_sheet_open(&self) -> bool {
        self.compose.edit.handoff.is_some() && self.mode == Mode::Compose
    }

    /// The chooser's selected row, while it is open.
    pub fn handoff_sheet_sel(&self) -> Option<usize> {
        self.handoff_sheet_open()
            .then(|| self.compose.edit.handoff.as_ref().map_or(0, |h| h.sel))
    }

    fn handoff_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Vec<Effect> {
        let Some(h) = self.compose.edit.handoff.as_mut() else {
            return Vec::new();
        };
        let n = HANDOFF_CHOICES.len();
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let pick = match code {
            KeyCode::Char('c') if ctrl => {
                self.compose.edit.handoff = None;
                return Vec::new();
            }
            _ if ctrl || mods.contains(KeyModifiers::ALT) => return Vec::new(),
            KeyCode::Esc | KeyCode::Char('q') => {
                self.compose.edit.handoff = None;
                return Vec::new();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                h.sel = h.sel.saturating_sub(1);
                return Vec::new();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                h.sel = (h.sel + 1).min(n - 1);
                return Vec::new();
            }
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i >= n {
                    return Vec::new();
                }
                h.sel = i;
                return Vec::new();
            }
            KeyCode::Enter => HANDOFF_CHOICES[h.sel.min(n - 1)].1,
            _ => return Vec::new(),
        };
        self.compose.edit.handoff = None;
        self.copy_handoff(pick)
    }

    /// Copies the handoff for `pick` to the local clipboard.
    pub(super) fn copy_handoff(&mut self, pick: HandoffPick) -> Vec<Effect> {
        match self.handoff_markdown(pick) {
            Some(md) => self.copy_text("引き継ぎ", md),
            None => {
                self.status = StatusMessage::Info("引き継ぐ内容がありません".into());
                Vec::new()
            }
        }
    }

    /// A panel of another slice (the turn verification panel) hands off its
    /// own section with the same header: exact owner, receipt, pending
    /// questions. Local clipboard only.
    pub fn copy_handoff_section(&mut self, title: &str, lines: &[String]) -> Vec<Effect> {
        let Some(mut md) = self.handoff_header() else {
            self.status = StatusMessage::Info("引き継ぐ内容がありません".into());
            return Vec::new();
        };
        md.push_str(&format!("\n### {}\n", sanitize_for_display(title)));
        for l in lines.iter().take(SECTION_LINES) {
            md.push_str(&excerpt(l, SECTION_LINE_CHARS));
            md.push('\n');
        }
        if lines.len() > SECTION_LINES {
            md.push_str(&format!(
                "… (以下 {} 行省略)\n",
                lines.len() - SECTION_LINES
            ));
        }
        self.copy_text("引き継ぎ", md)
    }

    /// The header every handoff starts with. `None` without a box.
    fn handoff_header(&self) -> Option<String> {
        let target = self.compose.target.as_ref()?;
        let (label, title, _) = self.target_label(target);
        let thread = self.compose_thread();
        let mut md = String::from("## Hermes 引き継ぎ\n\n");
        md.push_str(&format!("- 宛先: {label}"));
        if let Some(t) = title {
            md.push_str(&format!(" ({t})"));
        }
        md.push('\n');
        let state = thread
            .and_then(|t| self.thread_attention(t))
            .map_or("待機中", |a| a.label());
        md.push_str(&format!("- 状態: {state}\n"));
        if let Some(turn) = thread.and_then(|t| t.turns.last()) {
            md.push_str(&format!("- 受領: {}\n", turn.receipt.trail()));
        }
        if let Some(t) = thread
            && !t.queued.is_empty()
        {
            md.push_str(&format!(
                "- 予約: {} 件{}\n",
                t.queued.len(),
                if t.queue_paused() { " (保留中)" } else { "" }
            ));
        }
        match thread.and_then(|t| t.ask.as_ref()) {
            Some(ask) => {
                let kind = match ask.kind {
                    AskKind::Approval => "承認",
                    AskKind::Clarify => "質問",
                };
                md.push_str(&format!(
                    "- 未回答の{kind}: {}\n",
                    excerpt(&ask.question, QUESTION_CHARS).replace('\n', " ")
                ));
            }
            None => md.push_str("- 未回答の質問: なし\n"),
        }
        Some(md)
    }

    /// Tool outcomes and file changes the client saw for `turn`.
    fn observed_section(turn: &Turn) -> String {
        let mut md = String::from("\n### 観測 (この画面が受け取ったツールの結果・差分)\n");
        let mut any = false;
        if let Some(trailer) = turn_trailer(turn) {
            md.push_str(&format!("- {trailer}\n"));
            any = true;
        }
        for c in &turn.cells {
            if let Cell::Tool(tc) = c {
                let mark = match tc.ok {
                    None => "…",
                    Some(true) => "✓",
                    Some(false) => "✗",
                };
                let took = tc
                    .took
                    .map(|d| format!(" ({})", compact_elapsed(d)))
                    .unwrap_or_default();
                md.push_str(&format!(
                    "- {mark} {}{took}\n",
                    excerpt(&tc.title, 200).replace('\n', " ")
                ));
                any = true;
            }
        }
        for (path, add, del) in file_stats(turn) {
            md.push_str(&format!(
                "- ファイル {} +{add} −{del}\n",
                sanitize_for_display(&path)
            ));
            any = true;
        }
        if let Some(e) = &turn.error {
            md.push_str(&format!("- エラー: {}\n", excerpt(e, 300)));
            any = true;
        }
        if !any {
            md.push_str("- (ツール呼び出しなし)\n");
        }
        md
    }

    /// The handoff block for `pick`. `None` when there is nothing to hand
    /// off. Pure: nothing is sent or stored.
    pub fn handoff_markdown(&self, pick: HandoffPick) -> Option<String> {
        let mut md = self.handoff_header()?;
        let thread = self.compose_thread();
        let last_turn = thread.and_then(|t| t.turns.last());
        let answer_section = |text: &str| {
            format!(
                "\n### 回答 (申告: エージェントが書いた文)\n{}\n",
                quoted(&excerpt(text, EXCERPT_CHARS))
            )
        };
        match pick {
            HandoffPick::LastAnswer => {
                let from_turns = thread.and_then(|t| {
                    t.turns
                        .iter()
                        .rev()
                        .find(|turn| !turn.reply.trim().is_empty())
                });
                match from_turns {
                    Some(turn) => {
                        md.push_str(&Self::observed_section(turn));
                        md.push_str(&answer_section(&turn.reply));
                    }
                    None => {
                        let m = self
                            .compose_messages()
                            .into_iter()
                            .rev()
                            .find(|m| m.role == "assistant" && !m.content.trim().is_empty())?;
                        md.push_str(&answer_section(&m.content));
                    }
                }
            }
            HandoffPick::LastTurn => {
                let turn = last_turn?;
                md.push_str(&format!(
                    "\n### 指示\n{}\n",
                    quoted(&excerpt(&turn.prompt, EXCERPT_CHARS))
                ));
                md.push_str(&Self::observed_section(turn));
                if !turn.reply.trim().is_empty() {
                    md.push_str(&answer_section(&turn.reply));
                }
            }
            HandoffPick::Verification => {
                let (tid, idx) = self.verify_view_target().or_else(|| {
                    let t = thread?;
                    Some((t.id, t.turns.len().checked_sub(1)?))
                })?;
                let body = self.verification_markdown(tid, idx)?;
                md.push_str(&format!(
                    "\n### ターン検証\n{}\n",
                    excerpt(&body, EXCERPT_CHARS * 4)
                ));
            }
            HandoffPick::PagerEntry(i) => {
                let t = thread?;
                let entries = pager_entries(t);
                let entry = entries.get(i)?;
                let kind = match entry {
                    PagerEntry::Prompt(_) => "指示",
                    PagerEntry::Reply(_) | PagerEntry::Cell(Cell::Text(_)) => {
                        "申告: エージェントが書いた文"
                    }
                    PagerEntry::Cell(Cell::Tool(_)) => "観測: ツールの結果",
                    PagerEntry::Cell(Cell::Thought(_)) => "申告: エージェントの思考",
                    PagerEntry::Cell(Cell::Steer(_)) => "割り込みの受付",
                };
                md.push_str(&format!(
                    "\n### 選んだ項目 {}/{} ({kind})\n{}\n",
                    i + 1,
                    entries.len(),
                    quoted(&excerpt(&entry_text(entry), EXCERPT_CHARS))
                ));
            }
        }
        Some(md)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::DraftScope;

    fn scope() -> DraftScope {
        DraftScope {
            connection_id: "demo-host".into(),
            profile: "p".into(),
            cwd: "/w".into(),
        }
    }

    #[test]
    fn a_new_thread_draft_shows_as_new_in_the_drawer_and_in_the_preview() {
        let mut app = App::new();
        app.compose.acp = true;
        app.open_compose(ComposeTarget::Draft(scope()));
        app.compose.input.set("start here");
        let p = app.outgoing_preview().unwrap();
        assert!(p.new_thread);
        assert_eq!(p.destination, "新規 · demo-host / p · /w");
        assert!(p.mode.contains("新しい会話"), "{}", p.mode);
        // Leave it for another box: it stays in the drawer as 新規.
        app.open_compose(ComposeTarget::Owner(OwnerKey {
            connection_id: "c".into(),
            profile: "p".into(),
            id: "s".into(),
        }));
        let rows = app.box_drawer_rows();
        let new = rows
            .iter()
            .find(|r| r.target == ComposeTarget::Draft(scope()))
            .expect("the new-thread draft");
        assert!(new.new_thread);
        assert_eq!(new.draft_chars, "start here".chars().count());
        // Focusing it brings the draft back; nothing is sent.
        app.open_box_drawer();
        let at = app
            .box_drawer_rows()
            .iter()
            .position(|r| r.target == ComposeTarget::Draft(scope()))
            .unwrap();
        app.box_drawer_select(at);
        let fx = app.drawer_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(fx.is_empty());
        assert_eq!(app.compose.input, "start here");
        assert!(app.compose.threads.is_empty(), "no thread was started");
    }

    #[test]
    fn excerpts_mark_their_cut() {
        let e = excerpt(&"あ".repeat(10), 4);
        assert!(e.starts_with("ああああ"));
        assert!(e.contains("6 文字省略"));
    }
}
