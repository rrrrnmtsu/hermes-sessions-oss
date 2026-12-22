//! Round 11 (slice conn), two things the box does over its ACP connection:
//!
//! - **Prewarm**: when a box opens (and after a 300 ms dwell on a list row)
//!   the bridge client starts `hermes acp` for that (connection, profile)
//!   and runs only `initialize` — no session, no lease, no prompt — so the
//!   first send skips the agent's start-up. Bounds live in
//!   [`crate::bridge::BridgeClient::acp_warm`]; here are the rules for when
//!   it may start (ACP on, host reachable, not gateway-owned, not busy
//!   elsewhere, the thread not already connected or waiting out a fallback).
//! - **Message actions** on the box's own session, through Hermes' official
//!   ACP verbs only: やり直し (`/retry`), 分岐 (ACP `session/fork`, opened in
//!   a new box) and 直して送る (`/undo N`, then the edited prompt only after
//!   the undo reply names the picked prompt as removed). Each starts with a
//!   confirm sheet whose cursor rests on キャンセル; none runs while a turn
//!   runs, and none ever falls back to the one-shot path.
use super::compose_app::{AcpConn, busy_status, gateway_owned, literal_abs_path};
use super::*;
use crossterm::event::KeyModifiers;
use serde_json::{Value, json};
use std::collections::HashMap;

/// A list row must stay selected this long before it is prewarmed.
pub const WARM_DWELL: Duration = Duration::from_millis(300);

/// Prefix of Hermes' `/undo` success reply (`acp_adapter/gateway_commands.py`,
/// an untranslated f-string): `Undid N turn(s) (M message(s)).`
const UNDO_OK_PREFIX: &str = "Undid ";
const UNDO_REMOVED_PREFIX: &str = "Removed message: ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    /// やり直し: `/retry` (rewind + resubmit the last user turn).
    Retry,
    /// 分岐: ACP `session/fork`, opened in a new box.
    Fork,
    /// 直して送る: `/undo N`, then the edited prompt.
    Rewind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SheetStage {
    /// 直して送る: choose one of your earlier prompts.
    Pick { sel: usize },
    /// The last step before anything is sent: 0 = キャンセル (default),
    /// 1 = 実行.
    Confirm { sel: usize },
}

/// The action sheet over the box, while open.
#[derive(Debug, Clone)]
pub struct ActionSheet {
    pub kind: ActionKind,
    pub target: ComposeTarget,
    pub stage: SheetStage,
    /// Your earlier prompts in this session, oldest first (直して送る) or the
    /// prompt `/retry` will resend (やり直し).
    pub prompts: Vec<String>,
    /// 直して送る: the edited text that will be sent after the undo.
    pub text: String,
    /// 直して送る: user turns `/undo` removes (the picked one and every later one).
    pub n: usize,
}

/// 直して送る between picking and confirming: the box's own input holds the
/// picked prompt for editing; Enter opens the confirm sheet instead of sending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindEdit {
    pub target: ComposeTarget,
    pub n: usize,
    pub picked: String,
}

#[derive(Debug, Clone)]
struct PendingRewind {
    thread: u64,
    /// Index of the `/undo` turn in the thread.
    turn: usize,
    picked: String,
    edited: String,
    /// User turns `/undo` was asked to remove.
    n: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ConnState {
    /// Prewarm on box open / list dwell (config `prewarm`, on in the
    /// interactive app; off by default so tests opt in).
    pub prewarm: bool,
    /// The list row a dwell already prewarmed (once per selection).
    dwell_done: Option<OwnerKey>,
    pub sheet: Option<ActionSheet>,
    /// The Ctrl-X G menu (r やり直し · f 分岐 · e 直して送る), while open.
    pub menu: bool,
    pub rewind_edit: Option<RewindEdit>,
    pending_rewind: Option<PendingRewind>,
    /// Thread whose fork request is on its way.
    pending_fork: Option<u64>,
    /// `forked` events waiting for the next tick: (thread, event).
    pub(super) forked: Vec<(u64, Value)>,
    /// The bridge client's unclaimed warm processes (connection, profile,
    /// initialized), refreshed by the event loop for the diagnostics sheet.
    pub warm: Vec<(String, String, bool)>,
    /// What each thread's `ready` said about `session/fork`.
    pub(super) fork_offered: HashMap<u64, bool>,
}

/// The sheet as the view draws it: (title, lines with emphasis, key hint).
pub type SheetLines = (String, Vec<(String, bool)>, &'static str);

/// Bottom title of the conversation while 直して送る waits for the edit.
pub const REWIND_EDIT_NOTE: &str = " 直して送る: 直して Enter で確認 · Ctrl-X G で取りやめ ";

impl App {
    // ------------------------------------------------------------ prewarm

    fn conn_unreachable(&self, connection_id: &str) -> bool {
        self.sources
            .iter()
            .any(|s| s.id == connection_id && !s.reachable)
            || self.hosts.down_since.contains_key(connection_id)
    }

    /// The warm effect for (connection, profile) when every rule allows it.
    fn warm_effect(&self, connection_id: &str, profile: &str, evict: bool) -> Option<Effect> {
        if !self.conn.prewarm
            || !self.compose.acp
            || self.conn_unreachable(connection_id)
            || self.host_look(connection_id).read_only
        // r12-look
        {
            return None;
        }
        // A thread for this scope that is connected, connecting or waiting
        // out a fallback needs no warm process (and must not get one).
        let blocked = self.compose.threads.iter().any(|t| {
            t.connection_id == connection_id
                && t.profile == profile
                && match t.acp {
                    AcpConn::Ready | AcpConn::Connecting => true,
                    AcpConn::OneShot => t.acp_retry_at.is_none_or(|at| Instant::now() < at),
                    AcpConn::None | AcpConn::Dead => false,
                }
        });
        (!blocked).then(|| Effect::AcpWarm {
            connection_id: connection_id.to_string(),
            profile: profile.to_string(),
            config_path: self.config_path.clone(),
            evict,
        })
    }

    /// The box just opened on `target`: prewarm its scope (evicting the
    /// oldest warm process when the pool is full).
    pub(super) fn conn_prewarm_on_open(&mut self) {
        let scope = match self.compose.target.as_ref() {
            Some(ComposeTarget::Owner(o)) => {
                let row = self.sessions.iter().find(|r| r.owner_key() == *o);
                if row.is_some_and(|r| {
                    gateway_owned(&r.source) || busy_status(r.runtime_status.as_deref())
                }) {
                    return;
                }
                (o.connection_id.clone(), o.profile.clone())
            }
            Some(ComposeTarget::Draft(d)) => (d.connection_id.clone(), d.profile.clone()),
            Some(ComposeTarget::Thread(_)) => match self.compose_thread() {
                Some(t) => (t.connection_id.clone(), t.profile.clone()),
                None => return,
            },
            None => return,
        };
        if let Some(effect) = self.warm_effect(&scope.0, &scope.1, true) {
            self.compose.pending.push(effect);
        }
    }

    /// Every tick: the list dwell prewarm, `forked` replies and the undo
    /// that 直して送る waits for.
    pub(super) fn tick_conn(&mut self, now: Instant) -> Vec<Effect> {
        let mut effects = self.tick_dwell(now);
        effects.extend(self.apply_forked());
        effects.extend(self.advance_rewind());
        if self.conn.rewind_edit.as_ref().is_some_and(|r| {
            self.mode != Mode::Compose || self.compose.target.as_ref() != Some(&r.target)
        }) {
            self.conn.rewind_edit = None;
            self.status = StatusMessage::Info(
                "直して送るを取りやめました (入力欄の文はそのまま残っています)".into(),
            );
        }
        effects
    }

    fn tick_dwell(&mut self, now: Instant) -> Vec<Effect> {
        if self.mode != Mode::Normal
            || now.saturating_duration_since(self.last_selection_change) < WARM_DWELL
        {
            return Vec::new();
        }
        let Some(row) = self.visible_rows().get(self.selected).map(|r| (*r).clone()) else {
            return Vec::new();
        };
        let owner = row.owner_key();
        if self.conn.dwell_done.as_ref() == Some(&owner) {
            return Vec::new();
        }
        self.conn.dwell_done = Some(owner.clone());
        if gateway_owned(&row.source) || busy_status(row.runtime_status.as_deref()) {
            return Vec::new();
        }
        self.warm_effect(&owner.connection_id, &owner.profile, false)
            .into_iter()
            .collect()
    }

    // ------------------------------------------------------------ message actions

    /// Your earlier prompts visible in the box, oldest first. `Err` with
    /// the reason when they cannot be counted safely (a cached transcript,
    /// a slash command or an uncertain turn in this box).
    fn conn_user_prompts(&self, strict: bool) -> Result<Vec<String>, String> {
        let thread = self.compose_thread();
        let badge = match thread {
            Some(t) if !t.turns.is_empty() => t.base_cache.clone(),
            _ => self.compose_preview_badge(),
        };
        if strict && badge != crate::model::CacheBadge::None {
            return Err(
                "キャッシュ表示中は発言数を確定できません。最新の読み込みが終わってから使ってください"
                    .into(),
            );
        }
        let mut prompts: Vec<String> = self
            .compose_messages()
            .into_iter()
            .filter(|m| m.role == "user" && !m.content.trim().is_empty())
            .map(|m| m.content)
            .collect();
        for turn in thread.map(|t| t.turns.as_slice()).unwrap_or_default() {
            if strict && turn.prompt.starts_with('/') {
                return Err("このボックスでコマンドを送った後は発言数を正しく数えられません。Hermes の TUI タブで /undo を使ってください".into());
            }
            let certain = turn.done
                && turn.error.is_none()
                && turn.stop.as_deref() == Some("end_turn")
                && matches!(
                    turn.receipt,
                    super::Receipt::Accepted | super::Receipt::Done | super::Receipt::Saved
                );
            if strict && !certain {
                return Err("届いたか分からない発言があるため発言数を確定できません。最新の読み込みの後に使ってください".into());
            }
            if !turn.prompt.starts_with('/') {
                prompts.push(turn.prompt.clone());
            }
        }
        Ok(prompts)
    }

    /// The checks every action shares before its sheet opens. `None` (with
    /// a status) when refused.
    fn conn_action_target(&mut self) -> Option<ComposeTarget> {
        if self.mode != Mode::Compose {
            return None;
        }
        let target = self.compose.target.clone()?;
        if !self.compose.acp {
            self.status = StatusMessage::Error("ACP 接続が無効のため、この操作は使えません".into());
            return None;
        }
        if matches!(target, ComposeTarget::Draft(_)) {
            self.status = StatusMessage::Error("まだ会話がありません".into());
            return None;
        }
        if let ComposeTarget::Owner(o) = &target
            && let Some(row) = self.sessions.iter().find(|r| r.owner_key() == *o)
        {
            if gateway_owned(&row.source) {
                self.status = StatusMessage::Error(format!(
                    "{} のセッションは gateway が返答します。ここからは操作できません",
                    row.source
                ));
                return None;
            }
            if busy_status(row.runtime_status.as_deref()) {
                self.status = StatusMessage::Error(
                    "このセッションは別の場所で実行中のため操作できません".into(),
                );
                return None;
            }
        }
        if let Some(t) = self.compose_thread() {
            if t.running() || self.conn.pending_rewind.is_some_and_thread(t.id) {
                self.status =
                    StatusMessage::Error("応答中は使えません。終わってから操作してください".into());
                return None;
            }
            if t.ask.is_some() {
                self.status = StatusMessage::Error("質問に答えてから操作してください".into());
                return None;
            }
            if t.acp == AcpConn::OneShot {
                self.status = StatusMessage::Error(
                    "ACP に接続できていないため使えません (Ctrl-G で次の送信から再接続)".into(),
                );
                return None;
            }
            if self.conn.pending_fork == Some(t.id) {
                self.status = StatusMessage::Info("分岐しています…".into());
                return None;
            }
        }
        Some(target)
    }

    /// Ctrl-X G: the message-action menu. Refused (nothing opens) under
    /// the same rules as the actions themselves.
    pub(super) fn open_actions_menu(&mut self) -> Vec<Effect> {
        if self.look_refuses_send() {
            return Vec::new(); // r12-look: read-only host
        }
        if self.conn.rewind_edit.is_some() {
            return self.open_rewind_sheet(None);
        }
        if self.conn_action_target().is_none() {
            return Vec::new();
        }
        self.conn.menu = true;
        Vec::new()
    }

    fn conn_menu_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Vec<Effect> {
        if self.mode != Mode::Compose {
            self.conn.menu = false;
            return Vec::new();
        }
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        if ctrl {
            if matches!(code, KeyCode::Char('c' | 'C')) {
                self.conn.menu = false;
            }
            return Vec::new();
        }
        match code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.conn.menu = false;
                Vec::new()
            }
            KeyCode::Char('r' | 'R') => {
                self.conn.menu = false;
                self.open_retry_sheet()
            }
            KeyCode::Char('f' | 'F') => {
                self.conn.menu = false;
                self.open_fork_sheet()
            }
            KeyCode::Char('e' | 'E') => {
                self.conn.menu = false;
                self.open_rewind_sheet(None)
            }
            _ => Vec::new(),
        }
    }

    /// Whether any message-action sheet (menu, pick, edit, confirm) is up.
    pub fn conn_actions_open(&self) -> bool {
        self.conn.menu || self.conn.sheet.is_some() || self.conn_rewind_note().is_some()
    }

    /// Whether the confirm step is in front.
    pub fn conn_confirm_open(&self) -> bool {
        self.conn
            .sheet
            .as_ref()
            .is_some_and(|s| matches!(s.stage, SheetStage::Confirm { .. }))
    }

    /// Menu `r` / pager `r`: やり直し.
    pub(super) fn open_retry_sheet(&mut self) -> Vec<Effect> {
        let Some(target) = self.conn_action_target() else {
            return Vec::new();
        };
        let prompts = self.conn_user_prompts(false).unwrap_or_default();
        let Some(last) = prompts.last().cloned() else {
            self.status = StatusMessage::Error("やり直す発言がありません".into());
            return Vec::new();
        };
        self.compose.pager = None;
        self.conn.sheet = Some(ActionSheet {
            kind: ActionKind::Retry,
            target,
            stage: SheetStage::Confirm { sel: 0 },
            prompts: vec![last],
            text: String::new(),
            n: 1,
        });
        Vec::new()
    }

    /// Menu `f` / pager `f`: 分岐.
    pub(super) fn open_fork_sheet(&mut self) -> Vec<Effect> {
        let Some(target) = self.conn_action_target() else {
            return Vec::new();
        };
        if let Some(t) = self.compose_thread()
            && self.conn.fork_offered.get(&t.id) == Some(&false)
        {
            self.status = StatusMessage::Error(
                "このセッションの Hermes は分岐 (session/fork) に未対応です".into(),
            );
            return Vec::new();
        }
        self.compose.pager = None;
        self.conn.sheet = Some(ActionSheet {
            kind: ActionKind::Fork,
            target,
            stage: SheetStage::Confirm { sel: 0 },
            prompts: Vec::new(),
            text: String::new(),
            n: 0,
        });
        Vec::new()
    }

    /// Menu `e` / pager `e`: 直して送る. `preselect`: a prompt to start on
    /// (the pager's selected entry). Pressed again while editing: cancel.
    pub(super) fn open_rewind_sheet(&mut self, preselect: Option<&str>) -> Vec<Effect> {
        if self.conn.rewind_edit.take().is_some() {
            self.status = StatusMessage::Info(
                "直して送るを取りやめました (入力欄の文はそのまま残っています)".into(),
            );
            return Vec::new();
        }
        let Some(target) = self.conn_action_target() else {
            return Vec::new();
        };
        if !self.compose.input.as_str().trim().is_empty() {
            self.status = StatusMessage::Error(
                "下書きがあるため開けません。送るか Ctrl-C で消してから使ってください".into(),
            );
            return Vec::new();
        }
        let prompts = match self.conn_user_prompts(true) {
            Ok(p) => p,
            Err(e) => {
                self.status = StatusMessage::Error(e);
                return Vec::new();
            }
        };
        if prompts.is_empty() {
            self.status = StatusMessage::Error("直せる発言がありません".into());
            return Vec::new();
        }
        let sel = preselect
            .and_then(|p| prompts.iter().rposition(|x| x.trim() == p.trim()))
            .unwrap_or(prompts.len() - 1);
        self.compose.pager = None;
        self.conn.sheet = Some(ActionSheet {
            kind: ActionKind::Rewind,
            target,
            stage: SheetStage::Pick { sel },
            prompts,
            text: String::new(),
            n: 0,
        });
        Vec::new()
    }

    /// Enter in the box while 直して送る waits for the edit: the confirm
    /// sheet, never a send. `None`: not editing a rewind.
    pub(super) fn conn_rewind_enter(&mut self) -> Option<Vec<Effect>> {
        let edit = self.conn.rewind_edit.clone()?;
        if self.compose.target.as_ref() != Some(&edit.target) {
            return None;
        }
        let text = self.compose.input.to_string();
        if text.trim().is_empty() {
            self.status = StatusMessage::Error("送る文が空です (Ctrl-X G で取りやめ)".into());
            return Some(Vec::new());
        }
        let text = self.checked_outgoing(&text, 0)?;
        self.conn.sheet = Some(ActionSheet {
            kind: ActionKind::Rewind,
            target: edit.target,
            stage: SheetStage::Confirm { sel: 0 },
            prompts: vec![edit.picked],
            text,
            n: edit.n,
        });
        Some(Vec::new())
    }

    /// Every key while the sheet is in front. `None`: not open.
    pub fn conn_sheet_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        if self.conn.menu {
            return Some(self.conn_menu_key(code, mods));
        }
        let sheet = self.conn.sheet.as_mut()?;
        if self.mode != Mode::Compose {
            self.conn.sheet = None;
            return None;
        }
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let close = matches!(code, KeyCode::Char('c' | 'C') if ctrl)
            || !ctrl && matches!(code, KeyCode::Esc | KeyCode::Char('q'));
        if close {
            self.conn.sheet = None;
            self.status = StatusMessage::Info("取りやめました (何も送っていません)".into());
            return Some(Vec::new());
        }
        if ctrl {
            return Some(Vec::new());
        }
        match &mut sheet.stage {
            SheetStage::Pick { sel } => {
                let n = sheet.prompts.len();
                match code {
                    KeyCode::Up | KeyCode::Char('k') => *sel = sel.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => *sel = (*sel + 1).min(n - 1),
                    KeyCode::Home | KeyCode::Char('g') => *sel = 0,
                    KeyCode::End | KeyCode::Char('G') => *sel = n - 1,
                    KeyCode::Enter => {
                        let picked = sheet.prompts[*sel].clone();
                        let edit = RewindEdit {
                            target: sheet.target.clone(),
                            n: n - *sel,
                            picked: picked.clone(),
                        };
                        self.conn.sheet = None;
                        self.compose.input.set(&picked);
                        self.input_changed();
                        self.conn.rewind_edit = Some(edit);
                        self.status = StatusMessage::Info(
                            "直して Enter で確認へ (まだ何も送っていません)".into(),
                        );
                    }
                    _ => {}
                }
            }
            SheetStage::Confirm { sel } => match code {
                KeyCode::Left | KeyCode::Up | KeyCode::Char('h' | 'k') => *sel = 0,
                KeyCode::Right | KeyCode::Down | KeyCode::Tab | KeyCode::Char('l' | 'j') => {
                    *sel = 1
                }
                KeyCode::Enter if *sel == 0 => {
                    self.conn.sheet = None;
                    self.status = StatusMessage::Info("取りやめました (何も送っていません)".into());
                }
                KeyCode::Enter => {
                    let sheet = self.conn.sheet.take().expect("open");
                    return Some(self.conn_run(sheet));
                }
                _ => {}
            },
        }
        Some(Vec::new())
    }

    /// The confirmed action, re-checked against the box as it is now.
    fn conn_run(&mut self, sheet: ActionSheet) -> Vec<Effect> {
        if self.compose.target.as_ref() != Some(&sheet.target) {
            return Vec::new();
        }
        if self.conn_action_target().is_none() {
            return Vec::new();
        }
        let Some(id) = self.target_thread() else {
            return Vec::new();
        };
        match sheet.kind {
            ActionKind::Retry => {
                let effects = self.start_action_turn(id, "/retry".into());
                if !effects.is_empty() {
                    self.status = StatusMessage::Info("やり直しています…".into());
                }
                effects
            }
            ActionKind::Fork => self.start_fork(id),
            ActionKind::Rewind => {
                let Some(edited) = self.checked_outgoing(&sheet.text, 0) else {
                    return Vec::new();
                };
                let picked = sheet.prompts.first().cloned().unwrap_or_default();
                let effects = self.start_action_turn(id, format!("/undo {}", sheet.n));
                let Some(t) = self.compose.threads.iter().find(|t| t.id == id) else {
                    return effects;
                };
                if effects.is_empty() {
                    return effects;
                }
                self.conn.pending_rewind = Some(PendingRewind {
                    thread: id,
                    turn: t.turns.len() - 1,
                    picked,
                    edited,
                    n: sheet.n,
                });
                self.conn.rewind_edit = None;
                self.compose.input.clear();
                self.reset_edit();
                self.status = StatusMessage::Info(format!(
                    "Hermes の履歴から {} 件のやり取りを削除しています…",
                    sheet.n
                ));
                effects
            }
        }
    }

    /// One turn for an action command over ACP only: a fallback never
    /// re-runs it on the one-shot path (its `request` is dropped).
    fn start_action_turn(&mut self, id: u64, text: String) -> Vec<Effect> {
        let mut effects = self.start_turn_on(id, text);
        if effects.iter().any(|e| matches!(e, Effect::StartTurn(..))) {
            // Would have gone one-shot: refuse instead.
            effects.clear();
            if let Some(t) = self.thread_mut(id) {
                t.turns.pop();
            }
            self.status = StatusMessage::Error(
                "ACP に接続できていないため使えません (Ctrl-G で次の送信から再接続)".into(),
            );
            return effects;
        }
        if let Some(turn) = self.thread_mut(id).and_then(|t| t.turns.last_mut()) {
            turn.request = None;
        }
        effects
    }

    fn start_fork(&mut self, id: u64) -> Vec<Effect> {
        let config_path = self.config_path.clone();
        let Some(t) = self.thread_mut(id) else {
            return Vec::new();
        };
        if t.resume_id.is_none() {
            self.status = StatusMessage::Error("まだ会話がありません".into());
            return Vec::new();
        }
        let mut effects = Vec::new();
        if matches!(t.acp, AcpConn::None | AcpConn::Dead) {
            t.epoch += 1;
            t.acp = AcpConn::Connecting;
            t.last_error = None;
            let mut open = json!({
                "op": "open",
                "connection_id": t.connection_id,
                "profile": t.profile,
            });
            if let Some(resume) = &t.resume_id {
                open["resume_id"] = json!(resume);
            }
            if let Some(cwd) = &t.cwd {
                open["cwd"] = json!(cwd);
            }
            if let Some(path) = &config_path {
                open["config_path"] = json!(path);
            }
            effects.push(Effect::AcpOpen(id, t.epoch, open));
        }
        effects.push(Effect::AcpSend(id, t.epoch, json!({"op": "fork"})));
        self.conn.pending_fork = Some(id);
        self.status = StatusMessage::Info("分岐しています…".into());
        effects
    }

    /// `forked` replies: the copy opens in its own box.
    fn apply_forked(&mut self) -> Vec<Effect> {
        for (id, ev) in std::mem::take(&mut self.conn.forked) {
            if self.conn.pending_fork != Some(id) {
                continue;
            }
            self.conn.pending_fork = None;
            let ok = ev.get("ok").and_then(Value::as_bool) == Some(true);
            let new_id = ev.get("id").and_then(Value::as_str).unwrap_or_default();
            if !ok || new_id.is_empty() {
                let error = ev.get("error").and_then(Value::as_str).unwrap_or_default();
                if error == "unsupported" {
                    self.conn.fork_offered.insert(id, false);
                }
                self.status = StatusMessage::Error(conn_error_text("分岐できませんでした", error));
                continue;
            }
            let Some(parent) = self.compose.threads.iter().find(|t| t.id == id).cloned() else {
                continue;
            };
            let owner = OwnerKey {
                connection_id: parent.connection_id.clone(),
                profile: parent.profile.clone(),
                id: new_id.to_string(),
            };
            if !self
                .compose
                .threads
                .iter()
                .any(|t| t.owner.as_ref() == Some(&owner))
            {
                let nid = self.new_thread(&owner.connection_id, &owner.profile);
                if let Some(t) = self.thread_mut(nid) {
                    t.owner = Some(owner.clone());
                    t.resume_id = Some(owner.id.clone());
                    t.cwd = parent.cwd.clone().filter(|c| literal_abs_path(c));
                }
            }
            self.open_compose(ComposeTarget::Owner(owner));
            self.desk.compose_refresh_due = true;
            self.status = StatusMessage::Info(
                "分岐しました: 新しいセッションをこの入力欄で開いています (元の会話は一覧から)"
                    .into(),
            );
        }
        Vec::new()
    }

    /// 直して送る: once the `/undo` turn ends, send the edited prompt only
    /// if the reply says it removed exactly the picked prompt.
    fn advance_rewind(&mut self) -> Vec<Effect> {
        let Some(p) = self.conn.pending_rewind.clone() else {
            return Vec::new();
        };
        let Some(t) = self.compose.threads.iter().find(|t| t.id == p.thread) else {
            self.conn.pending_rewind = None;
            return Vec::new();
        };
        let Some(turn) = t.turns.get(p.turn) else {
            self.conn.pending_rewind = None;
            return Vec::new();
        };
        if !turn.done {
            return Vec::new();
        }
        self.conn.pending_rewind = None;
        let verdict = undo_verdict(turn, &p.picked, p.n);
        if let Err(reason) = verdict {
            // Nothing is sent; the edited text goes back into an empty box.
            if self.compose_thread_id() == Some(p.thread) && self.compose.input.is_empty() {
                self.compose.input.set(&p.edited);
                self.input_changed();
            }
            self.status = StatusMessage::Error(reason);
            return Vec::new();
        }
        let Some(edited) = self.checked_outgoing(&p.edited, 0) else {
            return Vec::new();
        };
        let effects = self.start_turn_on(p.thread, edited);
        if !effects.is_empty() {
            self.status = StatusMessage::Info("削除しました。直した文を送信しました".into());
        }
        effects
    }

    /// The sheet's lines, for the view: (text, emphasised).
    pub fn conn_sheet_lines(&self) -> Option<SheetLines> {
        if self.conn.menu {
            let lines = vec![
                ("r  やり直し — 直前の発言を送り直す".to_string(), false),
                (
                    "f  分岐 — 会話をコピーして新しい入力欄で開く".to_string(),
                    false,
                ),
                (
                    "e  直して送る — 前の発言を直して送り直す (以降の履歴を削除)".to_string(),
                    false,
                ),
                (String::new(), false),
                ("どれも実行前に確認します".to_string(), true),
            ];
            return Some(("発言の操作".into(), lines, "r / f / e 選択 · Esc 閉じる"));
        }
        let sheet = self.conn.sheet.as_ref()?;
        let mut lines: Vec<(String, bool)> = Vec::new();
        let buttons = |sel: usize, go: &str| {
            let mark = |on: bool, s: &str| {
                if on {
                    format!("▶ [{s}]")
                } else {
                    format!("  [{s}]")
                }
            };
            format!("{}   {}", mark(sel == 0, "キャンセル"), mark(sel == 1, go))
        };
        let quote = |lines: &mut Vec<(String, bool)>, text: &str| {
            for l in text.lines().take(12) {
                lines.push((format!("  │ {}", sanitize_for_display(l)), false));
            }
            if text.lines().count() > 12 {
                lines.push(("  │ …".into(), false));
            }
        };
        let (title, hint) = match (&sheet.kind, &sheet.stage) {
            (ActionKind::Retry, SheetStage::Confirm { sel }) => {
                lines.push((
                    "Hermes が直前の応答を取り消して、次の発言をもう一度送ります:".into(),
                    false,
                ));
                quote(
                    &mut lines,
                    sheet.prompts.first().map(String::as_str).unwrap_or(""),
                );
                lines.push((String::new(), false));
                lines.push((buttons(*sel, "やり直す"), true));
                ("やり直し", "←/→ 選択 · Enter 決定 · Esc 閉じる")
            }
            (ActionKind::Fork, SheetStage::Confirm { sel }) => {
                lines.push((
                    "このセッションを Hermes で分岐 (コピー) して、新しいセッションを入力欄で開きます。元の会話はそのまま残ります。"
                        .into(),
                    false,
                ));
                lines.push((String::new(), false));
                lines.push((buttons(*sel, "分岐する"), true));
                ("分岐", "←/→ 選択 · Enter 決定 · Esc 閉じる")
            }
            (ActionKind::Rewind, SheetStage::Pick { sel }) => {
                lines.push((
                    "直して送り直す発言を選んでください (新しいものほど下):".into(),
                    false,
                ));
                let n = sheet.prompts.len();
                for (i, p) in sheet.prompts.iter().enumerate() {
                    let first = sanitize_for_display(p.lines().next().unwrap_or(""));
                    let mark = if i == *sel { "▶" } else { " " };
                    lines.push((format!("{mark} {:>2}. {first}", n - i), i == *sel));
                }
                ("直して送る", "↑/↓ 選択 · Enter 編集へ · Esc 閉じる")
            }
            (ActionKind::Rewind, SheetStage::Confirm { sel }) => {
                lines.push((
                    format!(
                        "Hermes の履歴からこの発言以降 {} 件のやり取りを削除して、直した文を送ります (元に戻せません)",
                        sheet.n
                    ),
                    true,
                ));
                lines.push(("削除する発言:".into(), false));
                quote(
                    &mut lines,
                    sheet.prompts.first().map(String::as_str).unwrap_or(""),
                );
                lines.push(("直した文:".into(), false));
                quote(&mut lines, &sheet.text);
                lines.push((String::new(), false));
                lines.push((buttons(*sel, "削除して送る"), true));
                ("直して送る — 確認", "←/→ 選択 · Enter 決定 · Esc 閉じる")
            }
            _ => return None,
        };
        Some((title.to_string(), lines, hint))
    }

    /// Diagnostics sheet rows: the prewarmed `hermes acp` processes.
    pub(super) fn conn_warm_lines(&self) -> Vec<String> {
        if !self.conn.prewarm {
            return vec!["  事前起動 (prewarm): オフ".to_string()];
        }
        if self.conn.warm.is_empty() {
            return vec!["  事前起動 (prewarm): なし".to_string()];
        }
        let mut out = vec![format!(
            "  事前起動 (prewarm): {} 件 (最大 {}・5 分で停止)",
            self.conn.warm.len(),
            crate::bridge::MAX_WARM
        )];
        for (connection, profile, ready) in &self.conn.warm {
            out.push(format!(
                "    {} / {} — {}",
                sanitize_for_display(connection),
                sanitize_for_display(profile),
                if *ready { "準備完了" } else { "起動中" }
            ));
        }
        out
    }

    /// The conversation's bottom note while 直して送る waits for the edit.
    pub fn conn_rewind_note(&self) -> Option<&'static str> {
        let edit = self.conn.rewind_edit.as_ref()?;
        (self.mode == Mode::Compose && self.compose.target.as_ref() == Some(&edit.target))
            .then_some(REWIND_EDIT_NOTE)
    }
}

trait PendingThread {
    fn is_some_and_thread(&self, id: u64) -> bool;
}

impl PendingThread for Option<PendingRewind> {
    fn is_some_and_thread(&self, id: u64) -> bool {
        self.as_ref().is_some_and(|p| p.thread == id)
    }
}

/// Whether the finished `/undo` turn removed exactly `picked`.
fn undo_verdict(turn: &Turn, picked: &str, n: usize) -> Result<(), String> {
    if let Some(error) = turn.error.as_deref().filter(|e| !e.is_empty()) {
        return Err(conn_error_text(
            "削除できなかったため送信していません",
            error,
        ));
    }
    if turn.stop.as_deref() != Some("end_turn") {
        return Err("削除が完了しなかったため送信していません".into());
    }
    let reply = turn.reply.trim();
    let counted = format!("{UNDO_OK_PREFIX}{n} turn");
    if reply.starts_with(UNDO_OK_PREFIX) && !reply.starts_with(&counted) {
        return Err("Hermes が削除した件数が選んだ件数と違うため送信を止めました (履歴は削除済みです · 一覧で確認してください)".into());
    }
    if !reply.starts_with(UNDO_OK_PREFIX) {
        let first = reply.lines().next().unwrap_or("");
        return Err(format!(
            "Hermes が削除しませんでした ({}) · 送信していません",
            sanitize_for_display(first)
        ));
    }
    let removed = reply
        .find(UNDO_REMOVED_PREFIX)
        .map(|i| reply[i + UNDO_REMOVED_PREFIX.len()..].trim());
    match removed {
        Some(r) if r == sanitize_for_display(picked).trim() => Ok(()),
        _ => Err("削除された発言が選んだものと一致しないため送信を止めました (履歴は削除済みです · 一覧で確認してください)".into()),
    }
}

/// An action's failure, with ownership refusals said plainly.
fn conn_error_text(what: &str, error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("session_not_owned") || lower.contains("not_owned") || lower.contains("lease")
    {
        return format!(
            "{what}: このセッションは別の場所が使用中です (所有していないため操作しません)"
        );
    }
    if error == "unsupported" {
        return format!("{what}: Hermes が分岐 (session/fork) に未対応です");
    }
    let short: String = sanitize_for_display(error).chars().take(160).collect();
    if short.is_empty() {
        what.to_string()
    } else {
        format!("{what}: {short}")
    }
}
