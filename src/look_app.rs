//! r12-look: box comfort.
//!
//! - Per-host read-only (`hosts.<id>.read_only`): a box on that host reads
//!   as usual but refuses every send, 予約, 割り込み, model change, message
//!   action and prewarm, with a clear message; [`App::look_filter_effects`]
//!   is the backstop that drops any outgoing effect for such a host.
//! - Prompt stash (`Ctrl-X Z` stash, `Ctrl-X L` list): the tool's own
//!   in-memory drafts, text only, restored into the box (never sent), each
//!   deletable with a double `d`.
//! - 定型文 / quick dials (`Ctrl-X 1`..`9`): preset texts from config that only fill
//!   the box.
//! - Welcome-back card: opening a session idle at least
//!   `welcome_back_hours` shows the last request, the last answer, what is
//!   still open and the last record, computed locally with no LLM call.
//!   Any key closes it and still does its job; `Ctrl-X 0` only puts a
//!   recap request in the box.
use super::*;
use crate::theme::{HostLook, LookConfig, MAX_DIAL_CHARS};
use crossterm::event::KeyModifiers;
use serde_json::Value;
use std::collections::HashSet;

/// Most stash entries; past it a stash is refused (never evicted).
pub const MAX_STASH: usize = 20;
/// The second `d` must follow the first within this.
pub const STASH_DELETE_WINDOW: Duration = Duration::from_secs(2);
/// What `Ctrl-X 0` puts in the box (never sent by itself).
pub const RECAP_REQUEST: &str = "ここまでの要点と、次にやることを短くまとめてください。";
/// The refusal on a read-only host, naming it by its connection label.
pub fn read_only_refusal(label: &str) -> String {
    format!("このホスト ({label}) は読み取り専用です。送信できません (設定 read_only)")
}
pub const STASH_HINT: &str = "↑↓ 選ぶ · Enter 入力欄に戻す · d d 削除 · Esc 閉じる";
pub const WELCOME_HINT: &str = "何かキーを押すと閉じます (そのキーはいつも通り効きます) · Ctrl-X 0 要約を頼む文を入れる (送信しません)";

/// One stashed draft: plain text (paste pills expanded), where it came
/// from and when.
#[derive(Debug, Clone, PartialEq)]
pub struct StashEntry {
    pub text: String,
    /// `connection/profile` of the box it was stashed from.
    pub from: String,
    /// Unix seconds.
    pub at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StashSheet {
    pub sel: usize,
    /// The row whose first `d` was pressed, and when.
    pub delete_armed: Option<(usize, Instant)>,
}

/// The welcome-back card for one exact owner.
#[derive(Debug, Clone, PartialEq)]
pub struct WelcomeCard {
    pub owner: OwnerKey,
    /// The row's last activity (unix seconds).
    pub last_active: f64,
}

#[derive(Debug, Clone, Default)]
pub struct LookState {
    pub config: LookConfig,
    pub stash: Vec<StashEntry>,
    pub stash_sheet: Option<StashSheet>,
    pub welcome: Option<WelcomeCard>,
    /// Owners whose card was closed in this run.
    welcome_closed: HashSet<OwnerKey>,
    /// Test clock (unix seconds); `None` reads the system clock.
    pub now: Option<f64>,
}

impl LookState {
    pub fn now(&self) -> f64 {
        self.now.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)
        })
    }
}

/// The welcome card's text rows (no styling), for the view and tests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WelcomeText {
    pub heading: String,
    pub rows: Vec<(String, String)>,
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

impl App {
    // ------------------------------------------------------------ host look

    /// The connection the box is on.
    pub fn compose_connection(&self) -> Option<String> {
        Some(match self.compose.target.as_ref()? {
            ComposeTarget::Owner(o) => o.connection_id.clone(),
            ComposeTarget::Draft(d) => d.connection_id.clone(),
            ComposeTarget::Thread(id) => self
                .compose
                .threads
                .iter()
                .find(|t| t.id == *id)?
                .connection_id
                .clone(),
        })
    }

    pub fn host_look(&self, connection_id: &str) -> HostLook {
        self.look.config.host(connection_id)
    }

    /// The box is on a read-only host.
    pub fn compose_read_only(&self) -> bool {
        self.compose_connection()
            .is_some_and(|c| self.host_look(&c).read_only)
    }

    /// A send-like action on a read-only host: refused with a message
    /// (the draft stays). `true`: refused.
    pub(super) fn look_refuses_send(&mut self) -> bool {
        if self.mode == Mode::Compose
            && let Some(conn) = self.compose_connection()
            && self.host_look(&conn).read_only
        {
            self.status = StatusMessage::Error(self.read_only_text(&conn));
            return true;
        }
        false
    }

    /// The refusal text for `connection_id`, by its label when known.
    pub fn read_only_text(&self, connection_id: &str) -> String {
        let label = self
            .sources
            .iter()
            .find(|s| s.id == connection_id)
            .map(|s| s.label.clone())
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| connection_id.to_string());
        read_only_refusal(&sanitize_for_display(&label))
    }

    fn thread_conn(&self, id: u64) -> Option<String> {
        self.compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.connection_id.clone())
    }

    pub(super) fn thread_read_only(&self, id: u64) -> bool {
        self.compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| self.host_look(&t.connection_id).read_only)
    }

    /// Backstop: drops any effect that would talk to Hermes on a read-only
    /// host (turns, ACP opens/ops other than cancel, prewarm). Cancel stays
    /// so a reply can always be stopped.
    pub fn look_filter_effects(&mut self, effects: Vec<Effect>) -> Vec<Effect> {
        if !self.look.config.hosts.values().any(|h| h.read_only) {
            return effects;
        }
        let mut refused: Option<String> = None;
        let kept: Vec<Effect> = effects
            .into_iter()
            .filter(|e| {
                let conn = match e {
                    Effect::StartTurn(id, _) | Effect::AcpOpen(id, _, _) => self.thread_conn(*id),
                    Effect::AcpSend(id, _, op)
                        if op.get("op").and_then(Value::as_str) != Some("cancel") =>
                    {
                        self.thread_conn(*id)
                    }
                    Effect::AcpWarm { connection_id, .. } => Some(connection_id.clone()),
                    _ => None,
                };
                match conn {
                    Some(c) if self.host_look(&c).read_only => {
                        refused = Some(c);
                        false
                    }
                    _ => true,
                }
            })
            .collect();
        if let Some(c) = refused {
            self.status = StatusMessage::Error(self.read_only_text(&c));
        }
        kept
    }

    // ------------------------------------------------------------ chord keys

    /// `Ctrl-X` + one of this slice's keys. `None`: not ours.
    pub(super) fn look_chord_key(&mut self, c: char) -> Option<Vec<Effect>> {
        match c {
            'z' => self.stash_draft(),
            'l' => self.open_stash_sheet(),
            '0' => self.fill_recap_request(),
            '1'..='9' => self.quick_dial(c as usize - '0' as usize),
            _ => return None,
        }
        Some(Vec::new())
    }

    // ------------------------------------------------------------ stash

    fn stash_draft(&mut self) {
        let text = self.expand_pills(self.compose.input.as_str());
        if text.trim().is_empty() {
            self.status = StatusMessage::Info("Ctrl-X Z: 退避する書きかけがありません".into());
            return;
        }
        if !self.images_in_text(&text).is_empty() {
            self.status = StatusMessage::Error(
                "画像付きの下書きは退避できません (画像を外してから Ctrl-X Z)".into(),
            );
            return;
        }
        if self.look.stash.len() >= MAX_STASH {
            self.status = StatusMessage::Error(format!(
                "退避は {MAX_STASH} 件までです: Ctrl-X L で要らないものを消してください"
            ));
            return;
        }
        let from = self.compose_place_label();
        let at = self.look.now();
        self.look.stash.push(StashEntry { text, from, at });
        self.record_edit();
        self.compose.input.clear();
        self.input_changed();
        self.status = StatusMessage::Info(format!(
            "下書きを退避しました ({} 件 · Ctrl-X L で一覧 · 何も送っていません)",
            self.look.stash.len()
        ));
    }

    fn compose_place_label(&self) -> String {
        let place = match self.compose.target.as_ref() {
            Some(ComposeTarget::Owner(o)) => format!("{}/{}", o.connection_id, o.profile),
            Some(ComposeTarget::Draft(d)) => format!("{}/{}", d.connection_id, d.profile),
            Some(ComposeTarget::Thread(_)) => self
                .compose_thread()
                .map(|t| format!("{}/{}", t.connection_id, t.profile))
                .unwrap_or_default(),
            None => String::new(),
        };
        sanitize_for_display(&place)
    }

    fn open_stash_sheet(&mut self) {
        if self.look.stash.is_empty() {
            self.status =
                StatusMessage::Info("退避した下書きはありません (Ctrl-X Z で退避)".into());
            return;
        }
        self.look.stash_sheet = Some(StashSheet {
            sel: self.look.stash.len() - 1,
            delete_armed: None,
        });
        self.status = StatusMessage::Info(STASH_HINT.into());
    }

    /// Keys while the stash list is in front: it takes every key (Ctrl-C
    /// only closes it). `None`: the list is not open.
    pub fn look_sheet_key(
        &mut self,
        code: KeyCode,
        mods: KeyModifiers,
        now: Instant,
    ) -> Option<Vec<Effect>> {
        let sheet = self.look.stash_sheet.as_mut()?;
        let n = self.look.stash.len();
        let armed = sheet.delete_armed.take();
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        match code {
            KeyCode::Esc => self.look.stash_sheet = None,
            KeyCode::Char('c' | 'C') if ctrl => self.look.stash_sheet = None,
            KeyCode::Up | KeyCode::Char('k') if !ctrl => sheet.sel = sheet.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') if !ctrl => {
                sheet.sel = (sheet.sel + 1).min(n.saturating_sub(1))
            }
            KeyCode::Enter => {
                let sel = sheet.sel;
                self.restore_stash(sel);
            }
            KeyCode::Char('d' | 'D') if !ctrl => {
                let sel = sheet.sel;
                match armed {
                    Some((row, at))
                        if row == sel
                            && now.saturating_duration_since(at) < STASH_DELETE_WINDOW =>
                    {
                        self.look.stash.remove(sel);
                        let left = self.look.stash.len();
                        if left == 0 {
                            self.look.stash_sheet = None;
                        } else if let Some(s) = self.look.stash_sheet.as_mut() {
                            s.sel = sel.min(left - 1);
                        }
                        self.status = StatusMessage::Info(format!(
                            "退避した下書きを 1 件削除しました (残り {left} 件)"
                        ));
                    }
                    _ => {
                        sheet.delete_armed = Some((sel, now));
                        self.status = StatusMessage::Info(
                            "もう一度 d で削除します (他のキーで取り消し)".into(),
                        );
                    }
                }
            }
            _ => {}
        }
        Some(Vec::new())
    }

    /// Puts stash entry `i` in the box (moved out of the stash). A draft
    /// already in the box is stashed in its place, so nothing is lost.
    fn restore_stash(&mut self, i: usize) {
        if i >= self.look.stash.len() {
            return;
        }
        let entry = self.look.stash.remove(i);
        let current = self.expand_pills(self.compose.input.as_str());
        let swapped = !current.trim().is_empty() && self.images_in_text(&current).is_empty();
        if !current.trim().is_empty() && !swapped {
            // An image draft cannot be stashed: keep it and put the entry back.
            self.look.stash.insert(i, entry);
            self.status = StatusMessage::Error(
                "入力欄に画像付きの下書きがあります: 送るか消してから戻してください".into(),
            );
            return;
        }
        if swapped {
            let from = self.compose_place_label();
            let at = self.look.now();
            self.look.stash.push(StashEntry {
                text: current,
                from,
                at,
            });
        }
        self.record_edit();
        self.compose.input.set(&entry.text);
        self.input_changed();
        self.look.stash_sheet = None;
        self.status = StatusMessage::Info(if swapped {
            "下書きを戻しました (入力欄にあった分は退避しました · 送信は Enter)".into()
        } else {
            "下書きを戻しました (送信は Enter)".into()
        });
    }

    // ------------------------------------------------------------ quick dials

    fn quick_dial(&mut self, slot: usize) {
        let text = self
            .look
            .config
            .quick_dials
            .get(slot - 1)
            .cloned()
            .flatten();
        let Some(text) = text else {
            self.status =
                StatusMessage::Info(format!("定型文 {slot} は未設定です (設定の quick_dials)"));
            return;
        };
        let now = self
            .expand_pills(self.compose.input.as_str())
            .chars()
            .count();
        if now + text.chars().count() > MAX_DIAL_CHARS {
            self.status = StatusMessage::Error(format!(
                "入れると {MAX_DIAL_CHARS} 文字を超えます: 短くしてから使ってください"
            ));
            return;
        }
        self.record_edit();
        self.compose.input.insert_str(&text);
        self.input_changed();
        self.status = StatusMessage::Info(format!(
            "定型文 {slot} を入れました (送信は Enter · 何も送っていません)"
        ));
    }

    // ------------------------------------------------------------ welcome back

    /// Called when a box opens: arms the card for an exact owner idle at
    /// least `welcome_back_hours`, unless closed already in this run.
    pub(super) fn look_on_box_open(&mut self) {
        self.look.welcome = None;
        let hours = self.look.config.welcome_hours;
        let Some(ComposeTarget::Owner(owner)) = self.compose.target.clone() else {
            return;
        };
        if hours <= 0.0 || self.look.welcome_closed.contains(&owner) {
            return;
        }
        let Some(row) = self.sessions.iter().find(|r| r.owner_key() == owner) else {
            return;
        };
        let last = row.last_active;
        if !last.is_finite() || last <= 0.0 || self.look.now() - last < hours * 3600.0 {
            return;
        }
        self.look.welcome = Some(WelcomeCard {
            owner,
            last_active: last,
        });
    }

    /// The card to draw now: only in its own box, and only until a turn is
    /// sent from it.
    pub fn welcome_card(&self) -> Option<&WelcomeCard> {
        let card = self.look.welcome.as_ref()?;
        if self.mode != Mode::Compose
            || self.compose.target.as_ref() != Some(&ComposeTarget::Owner(card.owner.clone()))
            || self.compose_thread().is_some_and(|t| !t.turns.is_empty())
        {
            return None;
        }
        Some(card)
    }

    /// Any key closes the card (for this run) and still does its usual
    /// job: the card never eats a key.
    pub fn look_key_closes_welcome(&mut self) {
        if self.welcome_card().is_some()
            && let Some(card) = self.look.welcome.take()
        {
            self.look.welcome_closed.insert(card.owner);
        }
    }

    fn fill_recap_request(&mut self) {
        if !self.compose.input.as_str().trim().is_empty() {
            self.status = StatusMessage::Info(
                "入力欄が空のときだけ入れます (Ctrl-X Z で今の下書きを退避できます)".into(),
            );
            return;
        }
        self.record_edit();
        self.compose.input.set(RECAP_REQUEST);
        self.input_changed();
        self.status = StatusMessage::Info(
            "要約を頼む文を入れました (送るかどうかは Enter で決めてください)".into(),
        );
    }

    /// The card's text, computed locally from the transcript already shown
    /// and the box state (no LLM call, nothing fetched).
    pub fn welcome_text(&self) -> Option<WelcomeText> {
        let card = self.welcome_card()?;
        let now = self.look.now();
        let messages = self.compose_messages();
        let heading = format!(
            "おかえりなさい · 最後の動きは {}",
            crate::ui::relative_time(card.last_active, now)
        );
        let mut rows = Vec::new();
        let last_user = messages.iter().rev().find(|m| m.role == "user");
        let last_answer = messages.iter().rev().find(|m| m.role == "assistant");
        match last_user {
            Some(m) => rows.push(("最後の依頼".to_string(), first_line(&m.content))),
            None if messages.is_empty() => {
                rows.push(("最後の依頼".to_string(), "(履歴を読み込み中)".to_string()))
            }
            None => {}
        }
        if let Some(m) = last_answer {
            rows.push(("前回の結果".to_string(), first_line(&m.content)));
        }
        let mut open = Vec::new();
        if let Some(m) = last_answer {
            let tail = m.content.trim_end();
            if tail.ends_with('?') || tail.ends_with('？') {
                open.push("前回は質問で終わっています".to_string());
            }
        }
        let draft = self.compose.input.as_str().chars().count();
        if draft > 0 {
            open.push(format!("下書き {draft} 文字"));
        }
        let stashed = self.look.stash.len();
        if stashed > 0 {
            open.push(format!("退避 {stashed} 件 (Ctrl-X L)"));
        }
        if let Some(t) = self.compose_thread()
            && !t.queued.is_empty()
        {
            open.push(format!("予約 {} 件", t.queued.len()));
        }
        if self.compose_ask().is_some() {
            open.push("質問・承認の待ち 1 件".to_string());
        }
        if !open.is_empty() {
            rows.push(("未対応".to_string(), open.join(" · ")));
        }
        let last_record = match messages.last() {
            Some(m) if m.timestamp > 0.0 => format!(
                "履歴 {} 件 · 最終 {}",
                messages.len(),
                crate::ui::relative_time(m.timestamp, now)
            ),
            Some(_) => format!("履歴 {} 件", messages.len()),
            None => "まだ読み込んでいません".to_string(),
        };
        rows.push(("最後の記録".to_string(), last_record));
        Some(WelcomeText {
            heading,
            rows: rows
                .into_iter()
                .map(|(k, v)| (k, sanitize_for_display(&v)))
                .collect(),
        })
    }
}
