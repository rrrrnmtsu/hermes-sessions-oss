//! Round 13 (slice btw): `/btw <question>` asks Hermes a side question about
//! the box's session without adding it to that conversation.
//!
//! Enter on a box input whose first word is `/btw` sends the bridge op
//! `{"op":"btw","text"}` on the box's own ACP connection: the bridge forks
//! the session (ACP `session/fork`) and prompts the fork. The answer streams
//! into a side sheet over the box (`btw_*` events), never into the box
//! transcript. The fork is a real Hermes session: its id is shown and kept
//! in a private marker file so the list hides those rows by default (palette
//! toggle); nothing is ever deleted.
//!
//! Rules: only from the box by the user; the refusal list and the 32000-char
//! check apply to the question; refused while the box's own turn runs, and
//! the box does not send while a side question runs (one prompt at a time
//! per connection — the same rule as 分岐); never on the one-shot path;
//! read-only hosts refuse. An approval inside the fork is answered in the
//! sheet with allow_once / reject_once only (default 拒否).
use super::compose_app::AcpConn;
use super::*;
use crate::model::OwnerKey;
use crossterm::event::KeyModifiers;
use serde_json::{Value, json};
use std::cell::Cell;

pub const BTW_TITLE: &str = "ついでの質問 (会話には追加されません)";
pub const BTW_UNSUPPORTED: &str = "このセッションの Hermes は /btw (session/fork) に未対応です";
/// Fork ids remembered for hiding; past this the oldest marker is dropped
/// (that session then simply shows in the list again).
pub const MAX_BTW_MARKS: usize = 300;
/// The streamed answer is bounded in memory.
pub const MAX_BTW_ANSWER_CHARS: usize = 200_000;
const MARKS_FILE: &str = "btw-sessions-v1.json";
const MARKS_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtwRun {
    /// Fork requested, no id yet.
    Forking,
    Answering,
    Done,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct BtwChoice {
    pub id: String,
    pub label: String,
    pub kind: String,
}

/// An approval from the fork, answered in the sheet.
#[derive(Debug, Clone)]
pub struct BtwAsk {
    pub rid: Value,
    pub question: String,
    pub detail: String,
    pub choices: Vec<BtwChoice>,
    pub sel: usize,
}

#[derive(Debug, Clone)]
pub struct BtwSheet {
    pub thread: u64,
    pub question: String,
    /// The fork's Hermes session id, once the bridge names it.
    pub session_id: Option<String>,
    pub answer: String,
    pub run: BtwRun,
    pub ask: Option<BtwAsk>,
    pub started: Instant,
    /// Rows scrolled from the top; `follow` keeps the newest rows in view.
    pub scroll: u16,
    pub follow: bool,
    /// The largest scroll the last frame allowed (set while drawing).
    pub max_scroll: Cell<u16>,
    pub page: Cell<u16>,
}

/// The local "btw" markers: exact owners of fork sessions, ids only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtwStore {
    owners: Vec<OwnerKey>,
}

impl BtwStore {
    pub fn contains(&self, owner: &OwnerKey) -> bool {
        self.owners.contains(owner)
    }

    pub fn len(&self) -> usize {
        self.owners.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }

    /// Adds a marker; an invalid identifier is refused, never repaired.
    pub fn insert(&mut self, owner: OwnerKey) -> bool {
        if crate::worksets::validate_owner(&owner).is_err()
            || !plain_session_id(&owner.id)
            || self.contains(&owner)
        {
            return false;
        }
        if self.owners.len() >= MAX_BTW_MARKS {
            self.owners.remove(0);
        }
        self.owners.push(owner);
        true
    }

    pub fn load(config_path: Option<&str>) -> Option<Self> {
        let path = crate::library::private_sibling_path(config_path, MARKS_FILE).ok()?;
        let bytes = crate::library::load_private_bytes(&path)?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        let obj = value.as_object()?;
        if obj.len() != 2 || obj.get("version")?.as_u64()? != MARKS_VERSION {
            return None;
        }
        let owners: Vec<OwnerKey> = serde_json::from_value(obj.get("owners")?.clone()).ok()?;
        if owners.len() > MAX_BTW_MARKS {
            return None;
        }
        let mut store = Self::default();
        for owner in owners {
            if !store.insert(owner) {
                return None; // an invalid file is ignored whole
            }
        }
        Some(store)
    }

    pub fn save(&self, config_path: Option<&str>) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&json!({"version": MARKS_VERSION, "owners": self.owners}))
            .map_err(std::io::Error::other)?;
        let path = crate::library::private_sibling_path(config_path, MARKS_FILE)?;
        crate::library::save_private_bytes(&path, &bytes)
    }
}

#[derive(Debug, Clone, Default)]
pub struct BtwState {
    pub sheet: Option<BtwSheet>,
    /// The thread whose side question the bridge is still running (it
    /// outlives a closed sheet until `btw_done`).
    pub running: Option<u64>,
    pub store: BtwStore,
    /// Show marked fork sessions in the list (palette toggle).
    pub show: bool,
    /// The sheet is in front (Esc hides it; the answer keeps arriving and a
    /// bare `/btw` brings it back).
    pub visible: bool,
    /// Save markers to disk (the interactive app; off in tests).
    pub persist: bool,
}

/// The bridge's plain Hermes session id (`turn.validate_session_id`):
/// `[A-Za-z0-9_][A-Za-z0-9_.:-]{0,199}`.
pub fn plain_session_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && id.len() <= 200
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

/// The question when `text` is a `/btw` command (first word, any case).
pub fn btw_question(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let word = trimmed.split_whitespace().next()?;
    word.eq_ignore_ascii_case("/btw")
        .then(|| trimmed[word.len()..].trim())
}

impl App {
    pub fn btw_open(&self) -> bool {
        self.btw.visible && self.btw.sheet.is_some()
    }

    /// The palette toggle: show or hide the marked fork sessions.
    pub fn toggle_btw_rows(&mut self) {
        self.btw.show = !self.btw.show;
        self.clamp_selected();
        self.status = StatusMessage::Info(if self.btw.show {
            format!(
                "ついでの質問のセッションも表示します ({} 件)",
                self.btw.store.len()
            )
        } else {
            "ついでの質問のセッションを隠しました".into()
        });
    }

    pub(super) fn btw_row_visible(&self, row: &crate::model::SessionRow) -> bool {
        self.btw.show || self.btw.store.is_empty() || !self.btw.store.contains(&row.owner_key())
    }

    fn btw_refuse(&mut self, text: impl Into<String>) -> Option<Vec<Effect>> {
        self.status = StatusMessage::Error(text.into());
        Some(Vec::new())
    }

    /// Enter in the box: a `/btw` line starts a side question (also while
    /// the box's own turn runs: the fork is a separate session); a bare
    /// `/btw` brings the last sheet back. `None` lets the normal send go.
    pub(super) fn btw_send(&mut self, text: &str) -> Option<Vec<Effect>> {
        let question = btw_question(text)?.to_string();
        if question.is_empty() {
            if self.btw.sheet.is_some() {
                self.btw.visible = true;
                self.compose.input.clear();
                self.reset_edit();
                return Some(Vec::new());
            }
            return self.btw_refuse("質問を書いてください: /btw <質問> (前の回答はありません)");
        }
        if !self.compose.acp {
            return self.btw_refuse("ACP が無効のため /btw は使えません");
        }
        // Refused here means refused: the line never falls through to a send.
        let Some(full) = self.checked_outgoing(&question, 0) else {
            return Some(Vec::new());
        };
        if self.btw.running.is_some() {
            return self.btw_refuse("前の /btw がまだ終わっていません");
        }
        if matches!(self.compose.target, Some(ComposeTarget::Draft(_))) {
            return self.btw_refuse("まだ会話がありません");
        }
        let Some(id) = self.target_thread() else {
            return Some(Vec::new());
        };
        if self.thread_read_only(id) {
            let conn = self.thread_mut(id).map(|t| t.connection_id.clone());
            let text = self.read_only_text(&conn.unwrap_or_default());
            return self.btw_refuse(text);
        }
        if self.conn.fork_offered.get(&id) == Some(&false) {
            return self.btw_refuse(BTW_UNSUPPORTED);
        }
        let config_path = self.config_path.clone();
        let Some(t) = self.thread_mut(id) else {
            return Some(Vec::new());
        };
        if t.resume_id.is_none() {
            return self.btw_refuse("まだ会話がありません");
        }
        if t.acp == AcpConn::OneShot {
            return self.btw_refuse(
                "ACP に接続できていないため /btw は使えません (Ctrl-G で次の送信から再接続)",
            );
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
        effects.push(Effect::AcpSend(
            id,
            t.epoch,
            json!({"op": "btw", "text": full}),
        ));
        self.btw.running = Some(id);
        self.btw.visible = true;
        self.btw.sheet = Some(BtwSheet {
            thread: id,
            question: full,
            session_id: None,
            answer: String::new(),
            run: BtwRun::Forking,
            ask: None,
            started: Instant::now(),
            scroll: 0,
            follow: true,
            max_scroll: Cell::new(0),
            page: Cell::new(1),
        });
        let line = text.trim().to_string();
        if self.compose.history.last() != Some(&line) {
            self.compose.history.push(line);
        }
        self.compose.history_pos = None;
        self.compose.input.clear();
        self.reset_edit();
        self.status =
            StatusMessage::Info("ついでの質問を送りました (会話には追加されません)".into());
        Some(effects)
    }

    /// Tab: a `/btw` line is never queued as a prompt.
    pub(super) fn btw_refuses_queue(&mut self) -> bool {
        if btw_question(self.compose.input.as_str()).is_some() {
            self.status = StatusMessage::Error(
                "/btw は予約できません。応答が終わってから送ってください".into(),
            );
            return true;
        }
        false
    }

    /// Bridge events for side questions. `true` when the event was one (it
    /// must not reach the box). Connection loss also ends a running one.
    pub(super) fn btw_event(&mut self, id: u64, epoch: u64, ev: &Value) -> bool {
        let kind = ev.get("ev").and_then(Value::as_str).unwrap_or_default();
        let is_btw = matches!(kind, "btw_session" | "btw_text" | "btw_done")
            || kind == "ask" && ev.get("btw").and_then(Value::as_bool) == Some(true);
        let Some(t) = self.compose.threads.iter().find(|t| t.id == id) else {
            return is_btw;
        };
        if t.epoch != epoch {
            return is_btw;
        }
        let owner = (t.connection_id.clone(), t.profile.clone());
        if matches!(kind, "closed" | "fallback") {
            if self.btw.running == Some(id) {
                self.btw_finish(id, Some("接続が切れたため止まりました".into()));
            }
            return false;
        }
        if !is_btw {
            return false;
        }
        let s = |k: &str| {
            ev.get(k)
                .and_then(Value::as_str)
                .map(sanitize_for_display)
                .unwrap_or_default()
        };
        let sheet = self.btw.sheet.as_mut().filter(|s| s.thread == id);
        match kind {
            "btw_session" => {
                let sid = s("id");
                let marker = OwnerKey {
                    connection_id: owner.0,
                    profile: owner.1,
                    id: sid.clone(),
                };
                if crate::worksets::validate_owner(&marker).is_err() || !plain_session_id(&sid) {
                    return true;
                }
                if let Some(sheet) = sheet {
                    sheet.session_id = Some(sid);
                    sheet.run = BtwRun::Answering;
                }
                if self.btw.store.insert(marker) {
                    self.clamp_selected();
                    if self.btw.persist
                        && let Err(e) = self.btw.store.save(self.config_path.as_deref())
                    {
                        self.status = StatusMessage::Error(format!(
                            "ついでの質問の印を保存できませんでした: {e}"
                        ));
                    }
                }
            }
            "btw_text" => {
                if let Some(sheet) = sheet {
                    let room = MAX_BTW_ANSWER_CHARS.saturating_sub(sheet.answer.chars().count());
                    sheet.answer.extend(s("text").chars().take(room));
                }
            }
            "btw_done" => {
                let error =
                    (ev.get("ok").and_then(Value::as_bool) != Some(true)).then(|| {
                        match s("error").as_str() {
                            "unsupported" => BTW_UNSUPPORTED.to_string(),
                            "" => "失敗しました".to_string(),
                            e => e.to_string(),
                        }
                    });
                if s("error") == "unsupported" {
                    self.conn.fork_offered.insert(id, false);
                }
                self.btw_finish(id, error);
            }
            "ask" => {
                let choices: Vec<BtwChoice> = ev
                    .get("choices")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|c| {
                        let kind = c.get("kind").and_then(Value::as_str)?;
                        matches!(kind, "allow_once" | "reject_once").then(|| BtwChoice {
                            id: c
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .into(),
                            label: sanitize_for_display(
                                c.get("label").and_then(Value::as_str).unwrap_or_default(),
                            ),
                            kind: kind.into(),
                        })
                    })
                    .filter(|c| !c.id.is_empty())
                    .collect();
                let rid = ev.get("rid").cloned().unwrap_or(Value::Null);
                let open = sheet.is_some() && self.btw.running == Some(id);
                let reject = choices.iter().position(|c| c.kind == "reject_once");
                match (sheet, open, reject) {
                    (Some(sheet), true, Some(sel)) => {
                        sheet.ask = Some(BtwAsk {
                            rid,
                            question: s("question"),
                            detail: s("detail"),
                            choices,
                            sel,
                        });
                        // Never pops up over typing: the user opens it.
                        if !self.btw.visible {
                            self.status = StatusMessage::Info(
                                "ついでの質問に承認が必要です: /btw で開いて回答してください"
                                    .into(),
                            );
                        }
                    }
                    _ => {
                        // Nobody is looking (or nothing safe to show): decline.
                        self.compose.pending.push(Effect::AcpSend(
                            id,
                            epoch,
                            json!({"op": "answer", "rid": rid, "decline": true}),
                        ));
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn btw_finish(&mut self, id: u64, error: Option<String>) {
        if self.btw.running == Some(id) {
            self.btw.running = None;
        }
        let visible = self.btw.visible;
        match self.btw.sheet.as_mut().filter(|s| s.thread == id) {
            Some(sheet) if visible => {
                sheet.ask = None;
                sheet.run = match error {
                    Some(e) => BtwRun::Failed(e),
                    None => BtwRun::Done,
                };
            }
            sheet => {
                if let Some(sheet) = sheet {
                    sheet.ask = None;
                    sheet.run = match &error {
                        Some(e) => BtwRun::Failed(e.clone()),
                        None => BtwRun::Done,
                    };
                }
                self.status = StatusMessage::Info(match error {
                    Some(e) => format!("ついでの質問: {e}"),
                    None => "ついでの質問が終わりました (/btw で回答を開く)".into(),
                });
            }
        }
    }

    /// The sheet takes every key while in front. Esc / q hide it (the
    /// answer keeps arriving; a bare `/btw` reopens it); Ctrl-C also cancels
    /// a running question, declining a waiting approval.
    pub fn btw_sheet_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        let sheet = self.btw.sheet.as_ref()?;
        if self.mode != Mode::Compose || !self.btw.visible {
            return None;
        }
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let cancel = matches!(code, KeyCode::Char('c' | 'C') if ctrl);
        let close = cancel || !ctrl && matches!(code, KeyCode::Esc | KeyCode::Char('q'));
        let thread = sheet.thread;
        let running = self.btw.running == Some(thread);
        let epoch = self
            .compose
            .threads
            .iter()
            .find(|t| t.id == thread)
            .map(|t| t.epoch)
            .unwrap_or_default();
        if close || !running && code == KeyCode::Enter && sheet.ask.is_none() {
            let mut effects = Vec::new();
            if running && cancel {
                if let Some(ask) = &sheet.ask {
                    effects.push(Effect::AcpSend(
                        thread,
                        epoch,
                        json!({"op": "answer", "rid": ask.rid, "decline": true}),
                    ));
                }
                effects.push(Effect::AcpSend(thread, epoch, json!({"op": "btw_cancel"})));
                self.status = StatusMessage::Info("ついでの質問を取り消しました".into());
            } else if running {
                self.status = StatusMessage::Info(
                    "回答は届き続けます: /btw で開く · 開いて Ctrl-C で取り消し".into(),
                );
            } else {
                self.status = StatusMessage::None;
            }
            self.btw.visible = false;
            return Some(effects);
        }
        if ctrl {
            return Some(Vec::new());
        }
        let sheet = self.btw.sheet.as_mut()?;
        if let Some(ask) = &mut sheet.ask {
            let n = ask.choices.len();
            match code {
                KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => {
                    ask.sel = ask.sel.saturating_sub(1)
                }
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                    ask.sel = (ask.sel + 1).min(n.saturating_sub(1))
                }
                KeyCode::Enter => {
                    let Some(choice) = ask.choices.get(ask.sel) else {
                        return Some(Vec::new());
                    };
                    let op = json!({"op": "answer", "rid": ask.rid, "option_id": choice.id});
                    sheet.ask = None;
                    return Some(vec![Effect::AcpSend(thread, epoch, op)]);
                }
                _ => {}
            }
            return Some(Vec::new());
        }
        let max = sheet.max_scroll.get();
        let page = sheet.page.get().max(1);
        let at = if sheet.follow {
            max
        } else {
            sheet.scroll.min(max)
        };
        let to = |sheet: &mut BtwSheet, v: u16| {
            sheet.scroll = v.min(max);
            sheet.follow = sheet.scroll >= max;
        };
        match code {
            KeyCode::Up | KeyCode::Char('k') => to(sheet, at.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => to(sheet, at.saturating_add(1)),
            KeyCode::PageUp => to(sheet, at.saturating_sub(page)),
            KeyCode::PageDown | KeyCode::Char(' ') => to(sheet, at.saturating_add(page)),
            KeyCode::Home | KeyCode::Char('g') => to(sheet, 0),
            KeyCode::End | KeyCode::Char('G') => {
                sheet.follow = true;
                sheet.scroll = max;
            }
            KeyCode::Char('c') => {
                let text = sheet.answer.trim().to_string();
                return Some(self.copy_text("ついでの質問の回答", text));
            }
            _ => {}
        }
        Some(Vec::new())
    }

    /// The sheet as the view draws it: (lines with a style tag, footer).
    /// Tags: 0 plain, 1 dim, 2 strong, 3 error, 4 selected choice.
    pub fn btw_sheet_lines(&self) -> Option<(Vec<(String, u8)>, String)> {
        let sheet = self.btw.sheet.as_ref()?;
        let mut lines = vec![(format!("質問: {}", sheet.question), 2)];
        lines.push((
            format!(
                "分岐セッション: {}",
                sheet.session_id.as_deref().unwrap_or("作成中…")
            ),
            1,
        ));
        lines.push((String::new(), 0));
        if sheet.answer.is_empty() {
            if matches!(sheet.run, BtwRun::Forking | BtwRun::Answering) {
                lines.push(("回答を待っています…".into(), 1));
            }
        } else {
            lines.extend(sheet.answer.split('\n').map(|l| (l.to_string(), 0)));
        }
        if let Some(ask) = &sheet.ask {
            lines.push((String::new(), 0));
            lines.push((format!("承認が必要です: {}", ask.question), 2));
            if !ask.detail.is_empty() {
                lines.extend(ask.detail.lines().take(8).map(|l| (format!("  {l}"), 1)));
            }
            let row: Vec<String> = ask
                .choices
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let name = match c.kind.as_str() {
                        "allow_once" => "1回だけ許可",
                        _ => "拒否",
                    };
                    if i == ask.sel {
                        format!("[▸ {name}]")
                    } else {
                        format!("[  {name}]")
                    }
                })
                .collect();
            lines.push((row.join(" "), 4));
        }
        let elapsed = format_elapsed(sheet.started.elapsed());
        let footer = match (&sheet.run, &sheet.ask) {
            (_, Some(_)) => {
                "←→ で選ぶ · Enter で回答 · Esc で隠す · Ctrl-C で拒否して取り消す".to_string()
            }
            (BtwRun::Forking, _) => {
                format!("分岐しています… ({elapsed}) · Esc で隠す · Ctrl-C で取り消す")
            }
            (BtwRun::Answering, _) => {
                format!("回答中… ({elapsed}) · ↑↓ PgUp PgDn · Esc で隠す · Ctrl-C で取り消す")
            }
            (BtwRun::Done, _) => "✓ 完了 · c でコピー · ↑↓ PgUp PgDn · Esc で閉じる".to_string(),
            (BtwRun::Failed(_), _) => "Esc で閉じる".to_string(),
        };
        if let BtwRun::Failed(e) = &sheet.run {
            lines.push((String::new(), 0));
            lines.push((format!("✗ {e}"), 3));
        }
        Some((lines, footer))
    }
}
