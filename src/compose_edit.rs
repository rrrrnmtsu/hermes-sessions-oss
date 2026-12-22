//! Composer editing, round 6: undo/redo, per-session draft stash, paste
//! bursts from terminals without bracketed paste, paste pills, the Ctrl-X
//! chord (external editor, send-now, pill expansion) and the outgoing-text
//! guard every send path shares. Typing and the ACP plumbing stay in
//! `compose_app.rs` / `compose_input.rs`.
use super::compose_app::{
    ASK_PAUSE, AcpConn, ComposeTarget, busy_status, refusal_status, refused_command,
};
use super::compose_input::ImageAttachment;
use super::*;
use crate::bridge::DraftScope;
use crate::editor::{Editor, clean};
use crossterm::event::KeyModifiers;
use serde_json::json;

/// The bridge's prompt limit, checked here on the text that is really sent
/// (pills expanded) so a refusal keeps the draft instead of failing the turn.
pub const MAX_PROMPT_CHARS: usize = 32_000;
/// A paste longer than this (lines or chars) shows as a pill.
const PILL_MAX_LINES: usize = 10;
const PILL_MAX_CHARS: usize = 1000;
/// Keys closer together than this are not typed by hand.
pub const BURST_GAP: Duration = Duration::from_millis(8);
/// Fast keys in a row (Enter included) that make a paste.
pub const BURST_MIN_KEYS: usize = 3;
/// Enter this soon after a paste is part of it.
pub const BURST_ENTER_WINDOW: Duration = Duration::from_millis(120);
const MAX_UNDO: usize = 200;
const MAX_STASHED: usize = 64;
/// Sent prompts kept for ↑ / Ctrl-R across restarts (the store's bound).
const HISTORY_KEEP: usize = 200;
/// What the key after Ctrl-X does.
const CHORD_HELP: &str = "Ctrl-X: E エディタ · S 今すぐ送信 · Q 予約一覧 · P 展開 · V 送信内容の確認 · I 要対応へ · J 要対応の一覧 · X 直前の入力欄 · F 別の方法を頼む文 · N/B 次/前のボックス · W ボックス一覧 · Y 回答をコピー · C 引き継ぎ · M マウス · R 復旧 · T 検証 · O 目次 · G 発言の操作 · Z 書きかけを退避 · L 退避の一覧 · 0 要約を頼む文 · 1–9 定型文 · : 操作一覧 · % /compress を入力 · - 変更";
/// The longest a question's type-ahead pause can be stretched by keys
/// that keep arriving.
pub const ASK_PAUSE_MAX: Duration = Duration::from_secs(3);
/// Status when a key is dropped by that pause (the note above the input
/// carries the countdown).
pub const ASK_PAUSE_STATUS: &str = "質問を読んでから入力してください (入力を一時停止中)";
/// Send-now joins the queued messages with a blank line.
const QUEUE_JOIN: &str = "\n\n";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Snap {
    text: String,
    cursor: usize,
}

impl Snap {
    fn of(e: &Editor) -> Self {
        Self {
            text: e.to_string(),
            cursor: e.cursor(),
        }
    }

    fn restore(&self, e: &mut Editor) {
        e.set(&self.text);
        e.set_cursor(self.cursor);
    }
}

/// The one char typed at `before`'s cursor to get `after`, if that is all
/// that changed.
fn typed_char(before: &Snap, after: &Snap) -> Option<char> {
    let head = before.text.get(..before.cursor)?;
    let tail = before.text.get(before.cursor..)?;
    let rest = after.text.strip_prefix(head)?.strip_suffix(tail)?;
    let mut chars = rest.chars();
    let c = chars.next()?;
    (chars.next().is_none() && after.cursor == before.cursor + c.len_utf8()).then_some(c)
}

/// Undo steps for one draft. Typing coalesces into one step per word;
/// every other change (paste, kill, completion, editor) is its own step.
/// Cursor-only moves are not steps but are what an undo returns to.
#[derive(Debug, Clone, Default)]
pub struct UndoHistory {
    undo: Vec<Snap>,
    redo: Vec<Snap>,
    last: Snap,
    typing: Option<char>,
}

impl UndoHistory {
    pub fn record(&mut self, now: &Editor) {
        let snap = Snap::of(now);
        if snap.text == self.last.text {
            self.last.cursor = snap.cursor;
            return;
        }
        let typed = typed_char(&self.last, &snap);
        let coalesce = match (self.typing, typed) {
            (Some(prev), Some(c)) => c != '\n' && !(prev.is_whitespace() && !c.is_whitespace()),
            _ => false,
        };
        if !coalesce {
            self.undo.push(std::mem::take(&mut self.last));
            if self.undo.len() > MAX_UNDO {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.typing = typed;
        self.last = snap;
    }

    pub fn undo(&mut self, e: &mut Editor) -> bool {
        self.record(e);
        let Some(snap) = self.undo.pop() else {
            return false;
        };
        snap.restore(e);
        self.redo.push(std::mem::replace(&mut self.last, snap));
        self.typing = None;
        true
    }

    pub fn redo(&mut self, e: &mut Editor) -> bool {
        self.record(e);
        let Some(snap) = self.redo.pop() else {
            return false;
        };
        snap.restore(e);
        self.undo.push(std::mem::replace(&mut self.last, snap));
        self.typing = None;
        true
    }

    pub fn reset(&mut self, e: &Editor) {
        *self = Self {
            last: Snap::of(e),
            ..Self::default()
        };
    }
}

/// A long paste, shown in the text as its label until sent or expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastePill {
    /// `[貼り付け #N +L行]`.
    pub label: String,
    pub text: String,
}

/// Key timing for paste-burst detection (timestamps come from the caller,
/// so tests use synthetic ones).
#[derive(Debug, Clone, Default)]
pub struct PasteBurst {
    last: Option<Instant>,
    run: usize,
    /// The newest key that belonged to a burst.
    burst_at: Option<Instant>,
    /// A slow key that met an empty box (where `?` and `r` are hotkeys):
    /// replayed as text if the next key shows it began a paste.
    first: Option<char>,
}

/// Where an unsent draft is kept: the exact owner, a box-started thread by
/// id, or the exact draft scope (connection, profile, cwd). Never a title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftKey {
    Owner(crate::model::OwnerKey),
    Thread(u64),
    Scope(DraftScope),
}

impl DraftKey {
    fn of(target: &ComposeTarget) -> Self {
        match target {
            ComposeTarget::Owner(o) => Self::Owner(o.clone()),
            ComposeTarget::Thread(id) => Self::Thread(*id),
            ComposeTarget::Draft(scope) => Self::Scope(scope.clone()),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct StashedDraft {
    input: Editor,
    images: Vec<ImageAttachment>,
    image_seq: usize,
    pills: Vec<PastePill>,
    pill_seq: usize,
    undo: UndoHistory,
}

/// Which key sends from the box (config `send_key`). In `CtrlEnter` mode
/// Enter inserts a newline, so an Enter that confirms IME composition can
/// never send; Ctrl-Enter (needs keyboard enhancement) or `Ctrl-X Enter`
/// (always) sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SendKey {
    #[default]
    Enter,
    CtrlEnter,
}

impl SendKey {
    /// The config spelling; anything else is rejected, never guessed.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "enter" => Some(Self::Enter),
            "ctrl-enter" => Some(Self::CtrlEnter),
            _ => None,
        }
    }
}

/// Round-6 composer state (memory only).
#[derive(Debug, Clone, Default)]
pub struct ComposeEdit {
    pub undo: UndoHistory,
    pub pills: Vec<PastePill>,
    pub pill_seq: usize,
    pub burst: PasteBurst,
    /// Ctrl-X pressed; the next key picks the action.
    pub chord: bool,
    /// Draft text for the external editor, taken by the event loop.
    pub editor_request: Option<String>,
    /// Threads whose cancel was sent by send-now: when the turn ends their
    /// queue goes out as one prompt.
    pub send_now: Vec<u64>,
    /// The question whose type-ahead pause is running: (thread, request id,
    /// latest end the pause may be extended to).
    pub ask_pause_cap: Option<(u64, String, Instant)>,
    /// The send key mode (config `send_key`).
    pub send_key: SendKey,
    /// The terminal reports Ctrl-Enter apart from Enter (keyboard
    /// enhancement is on), so the hints may offer it.
    pub ctrl_enter_reported: bool,
    /// The queue panel (`Ctrl-X Q`), while open.
    pub queue_panel: Option<super::QueuePanel>,
    // r10-a: the open-box drawer, the outgoing preview (its scroll) and the
    // handoff chooser, while open.
    pub drawer: Option<super::BoxDrawer>,
    pub outgoing: Option<u16>,
    pub handoff: Option<super::HandoffSheet>,
    drafts: Vec<(DraftKey, StashedDraft)>,
}

impl App {
    /// Called after every edit of the box text (via `input_changed`).
    pub(super) fn record_edit(&mut self) {
        self.compose.edit.undo.record(&self.compose.input);
    }

    /// A draft went out (sent, queued or steered): its undo steps and pills
    /// end with it.
    pub(super) fn reset_edit(&mut self) {
        let edit = &mut self.compose.edit;
        edit.pills.clear();
        edit.pill_seq = 0;
        edit.undo.reset(&self.compose.input);
    }

    fn compose_undo(&mut self, redo: bool) {
        let input = &mut self.compose.input;
        let undo = &mut self.compose.edit.undo;
        let moved = if redo {
            undo.redo(input)
        } else {
            undo.undo(input)
        };
        if moved {
            self.input_changed();
        } else {
            self.status = StatusMessage::Info(if redo {
                "やり直す操作がない".into()
            } else {
                "元に戻す操作がない".into()
            });
        }
    }

    // ------------------------------------------------------------ drafts

    /// Leaving the box's target for `next`: the unsent draft is stashed under
    /// the old target and `next`'s own draft (if any) comes back.
    pub(super) fn switch_draft(&mut self, next: &ComposeTarget) {
        if let Some(old) = self.compose.target.as_ref().map(DraftKey::of) {
            self.compose.edit.drafts.retain(|(k, _)| *k != old);
            if !self.compose.input.is_empty() {
                let edit = &mut self.compose.edit;
                let draft = StashedDraft {
                    input: std::mem::take(&mut self.compose.input),
                    images: std::mem::take(&mut self.compose.images),
                    image_seq: self.compose.image_seq,
                    pills: std::mem::take(&mut edit.pills),
                    pill_seq: edit.pill_seq,
                    undo: std::mem::take(&mut edit.undo),
                };
                edit.drafts.push((old, draft));
                if edit.drafts.len() > MAX_STASHED {
                    edit.drafts.remove(0);
                }
            }
        }
        let key = DraftKey::of(next);
        let threads = &self.compose.threads;
        let found = self.compose.edit.drafts.iter().position(|(k, _)| {
            *k == key
                || matches!((k, &key), (DraftKey::Thread(id), DraftKey::Owner(o))
                    if threads.iter().any(|t| t.id == *id && t.owner.as_ref() == Some(o)))
        });
        let draft = found
            .map(|i| self.compose.edit.drafts.remove(i).1)
            .unwrap_or_default();
        self.compose.input = draft.input;
        self.compose.images = draft.images;
        self.compose.image_seq = draft.image_seq;
        let edit = &mut self.compose.edit;
        edit.pills = draft.pills;
        edit.pill_seq = draft.pill_seq;
        edit.undo = draft.undo;
        if found.is_none() {
            edit.undo.reset(&self.compose.input);
        }
        edit.chord = false;
        edit.editor_request = None;
        edit.burst = PasteBurst::default();
    }

    /// The stashed (not in front) drafts as (key, chars with pills
    /// expanded, images referenced): counts only, for the drawer.
    pub(super) fn stashed_draft_counts(&self) -> Vec<(DraftKey, usize, usize)> {
        self.compose
            .edit
            .drafts
            .iter()
            .filter(|(_, d)| !d.input.is_empty())
            .map(|(k, d)| {
                let mut text = d.input.to_string();
                for pill in &d.pills {
                    text = text.replace(&pill.label, &pill.text);
                }
                let images = d.images.iter().filter(|i| text.contains(&i.chip)).count();
                (k.clone(), text.chars().count(), images)
            })
            .collect()
    }

    // ------------------------------------------------------------ persistence

    /// The unsent drafts as the bridge's `drafts_save` takes them: text only
    /// (pills expanded, images dropped), keyed by exact owner or exact draft
    /// scope; a box-started thread counts once its owner is known. Empty
    /// drafts and ones over [`MAX_PROMPT_CHARS`] are left out (never cut).
    /// The box in front is included. Nothing here is ever sent anywhere.
    pub fn drafts_snapshot(&self, updated_at: f64) -> Vec<serde_json::Value> {
        let threads = &self.compose.threads;
        let key_json = |key: &DraftKey| -> Option<serde_json::Value> {
            let owner = match key {
                DraftKey::Owner(o) => o.clone(),
                DraftKey::Thread(id) => threads.iter().find(|t| t.id == *id)?.owner.clone()?,
                DraftKey::Scope(s) => {
                    return Some(json!({"kind": "scope", "connection_id": s.connection_id,
                                       "profile": s.profile, "cwd": s.cwd}));
                }
            };
            Some(
                json!({"kind": "owner", "connection_id": owner.connection_id,
                        "profile": owner.profile, "id": owner.id}),
            )
        };
        let expand = |text: &str, pills: &[PastePill]| {
            let mut out = text.to_string();
            for pill in pills {
                out = out.replace(&pill.label, &pill.text);
            }
            out
        };
        let mut items: Vec<(DraftKey, String)> = self
            .compose
            .edit
            .drafts
            .iter()
            .map(|(k, d)| (k.clone(), expand(d.input.as_str(), &d.pills)))
            .collect();
        if let Some(target) = &self.compose.target {
            items.push((
                DraftKey::of(target),
                expand(self.compose.input.as_str(), &self.compose.edit.pills),
            ));
        }
        let mut out: Vec<serde_json::Value> = Vec::new();
        for (key, text) in items {
            if text.trim().is_empty() || text.chars().count() > MAX_PROMPT_CHARS {
                continue;
            }
            let Some(key) = key_json(&key) else {
                continue;
            };
            out.retain(|d| d["key"] != key);
            out.push(json!({"key": key, "text": text, "updated_at": updated_at}));
        }
        out
    }

    /// The sent-prompt history (newest last), bounded like the store.
    pub fn history_snapshot(&self) -> Vec<String> {
        let h = &self.compose.history;
        h[h.len().saturating_sub(HISTORY_KEEP)..].to_vec()
    }

    /// Puts saved drafts back as stashed drafts (they appear when that box
    /// opens; nothing is sent) and saved history before this run's. Keys
    /// that do not parse exactly are skipped, never repaired.
    pub fn restore_drafts(&mut self, drafts: &[serde_json::Value], history: Vec<String>) {
        let s =
            |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        for d in drafts {
            let (Some(key), Some(text)) = (d.get("key"), s(d, "text")) else {
                continue;
            };
            let parsed = match key.get("kind").and_then(|k| k.as_str()) {
                Some("owner") => match (s(key, "connection_id"), s(key, "profile"), s(key, "id")) {
                    (Some(connection_id), Some(profile), Some(id)) => {
                        DraftKey::Owner(crate::model::OwnerKey {
                            connection_id,
                            profile,
                            id,
                        })
                    }
                    _ => continue,
                },
                Some("scope") => {
                    match (s(key, "connection_id"), s(key, "profile"), s(key, "cwd")) {
                        (Some(connection_id), Some(profile), Some(cwd)) => {
                            DraftKey::Scope(DraftScope {
                                connection_id,
                                profile,
                                cwd,
                            })
                        }
                        _ => continue,
                    }
                }
                _ => continue,
            };
            if text.chars().count() > MAX_PROMPT_CHARS
                || self.compose.edit.drafts.iter().any(|(k, _)| *k == parsed)
            {
                continue;
            }
            let mut input = Editor::default();
            input.set(&text);
            let mut undo = UndoHistory::default();
            undo.reset(&input);
            self.compose.edit.drafts.push((
                parsed,
                StashedDraft {
                    input,
                    undo,
                    ..StashedDraft::default()
                },
            ));
        }
        let edit = &mut self.compose.edit;
        if edit.drafts.len() > MAX_STASHED {
            let extra = edit.drafts.len() - MAX_STASHED;
            edit.drafts.drain(..extra);
        }
        let mut merged = history;
        merged.append(&mut self.compose.history);
        let start = merged.len().saturating_sub(HISTORY_KEEP);
        self.compose.history = merged.split_off(start);
    }

    // ------------------------------------------------------------ pills

    /// Bracketed paste into the box: long text becomes a pill.
    pub(super) fn insert_paste(&mut self, text: &str) {
        let text = clean(text);
        let lines = text.split('\n').count();
        if lines <= PILL_MAX_LINES && text.chars().count() <= PILL_MAX_CHARS {
            self.compose.input.insert_str(&text);
        } else {
            let edit = &mut self.compose.edit;
            edit.pill_seq += 1;
            let label = format!("[貼り付け #{} +{lines}行]", edit.pill_seq);
            self.compose.input.insert_str(&label);
            edit.pills.push(PastePill { label, text });
            self.status = StatusMessage::Info(
                "長い貼り付けをまとめた: 送信時は全文 · Ctrl-X P で展開".into(),
            );
        }
        self.input_changed();
    }

    /// `text` with every pill label replaced by its paste.
    pub(super) fn expand_pills(&self, text: &str) -> String {
        let mut out = text.to_string();
        for pill in &self.compose.edit.pills {
            if out.contains(&pill.label) {
                out = out.replace(&pill.label, &pill.text);
            }
        }
        out
    }

    /// Backspace/Delete remove a pill whole; ←/→ step over it.
    pub(super) fn pill_key(&mut self, key: KeyCode) -> bool {
        let text = self.compose.input.as_str();
        let at = self.compose.input.cursor();
        let (before, after) = text.split_at(at);
        let behind = self
            .compose
            .edit
            .pills
            .iter()
            .find(|p| before.ends_with(&p.label))
            .map(|p| p.label.len());
        let ahead = self
            .compose
            .edit
            .pills
            .iter()
            .find(|p| after.starts_with(&p.label))
            .map(|p| p.label.len());
        let input = &mut self.compose.input;
        match (key, behind, ahead) {
            (KeyCode::Backspace, Some(n), _) => input.replace_before_cursor(at - n, ""),
            (KeyCode::Left, Some(n), _) => input.set_cursor(at - n),
            (KeyCode::Delete, _, Some(n)) => {
                input.set_cursor(at + n);
                input.replace_before_cursor(at, "");
            }
            (KeyCode::Right, _, Some(n)) => input.set_cursor(at + n),
            _ => return false,
        }
        self.input_changed();
        true
    }

    /// Ctrl-X P: the pill next to the cursor (else the last one in the
    /// text) becomes ordinary text.
    fn expand_pill_at_cursor(&mut self) {
        let text = self.compose.input.to_string();
        let at = self.compose.input.cursor();
        let spans: Vec<(usize, &PastePill)> = self
            .compose
            .edit
            .pills
            .iter()
            .filter_map(|p| text.find(&p.label).map(|i| (i, p)))
            .collect();
        let pick = spans
            .iter()
            .find(|(i, p)| *i == at || i + p.label.len() == at)
            .or_else(|| spans.iter().max_by_key(|(i, _)| *i));
        let Some((i, pill)) = pick else {
            self.status = StatusMessage::Info("展開する貼り付けがない".into());
            return;
        };
        let (i, label_len, body) = (*i, pill.label.len(), pill.text.clone());
        let expanded = format!("{}{body}{}", &text[..i], &text[i + label_len..]);
        self.compose.input.set(&expanded);
        self.compose.input.set_cursor(i + body.len());
        self.input_changed();
        self.status = StatusMessage::Info("貼り付けを展開した".into());
    }

    // ------------------------------------------------------------ guard

    /// The text a send path really sends: pills expanded, refused commands
    /// and the prompt limit checked (`extra`: chars the path adds, e.g.
    /// `/steer `). `None` with an error status; the caller keeps the draft.
    pub(super) fn checked_outgoing(&mut self, text: &str, extra: usize) -> Option<String> {
        let full = self.expand_pills(text);
        self.guard_outgoing(&full, extra).then_some(full)
    }

    pub(super) fn guard_outgoing(&mut self, full: &str, extra: usize) -> bool {
        if let Some(name) = refused_command(full) {
            self.status = refusal_status(name);
            return false;
        }
        let n = full.chars().count() + extra;
        if n > MAX_PROMPT_CHARS {
            self.status = StatusMessage::Error(format!(
                "長すぎて送れない ({n} 文字 · {MAX_PROMPT_CHARS} 文字まで)"
            ));
            return false;
        }
        true
    }

    // ------------------------------------------------------------ paste burst

    fn burst_eligible(&self) -> bool {
        self.mode == Mode::Compose
            && self.compose.pager.is_none()
            && self.compose.model_picker.is_none()
            && self.compose.search.is_none()
            && !self.compose.edit.chord
            && self.compose.edit.queue_panel.is_none()
            && !self.r10b_overlay_open() // r10-b
            && !self.input_sheet_open()
            && !self.inbox_open() // r12-attn
            && !self.diff_open() // r13-diff
            && self.compose_ask().is_none()
    }

    /// Replays the slow first key of a burst as text (it may have opened the
    /// key sheet or recalled a failed prompt on the empty box).
    fn replay_first(&mut self) {
        if let Some(first) = self.compose.edit.burst.first.take() {
            self.compose.input.clear();
            self.compose.attn.keys_open = false;
            self.compose.history_pos = None;
            self.compose.input.insert_char(first);
        }
    }

    /// One key press read at `now` (routed by cli.rs before the ordinary key
    /// handling). Keys arriving faster than a person types are a paste:
    /// their characters go in as text whatever they are, and Enter inside or
    /// just after the burst is a newline, never a send. `None`: handle the
    /// key as usual.
    pub fn compose_timed_key(
        &mut self,
        code: KeyCode,
        mods: KeyModifiers,
        now: Instant,
    ) -> Option<Vec<Effect>> {
        if self.mode == Mode::Compose {
            let ctrl_c = code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL);
            if !ctrl_c && self.ask_paused_at(now) {
                self.extend_ask_pause(now);
                self.status = StatusMessage::Info(ASK_PAUSE_STATUS.into());
                return Some(Vec::new());
            }
            self.compose.last_key_at = Some(now);
        }
        let plain = (mods - KeyModifiers::SHIFT).is_empty();
        if !self.burst_eligible() || !plain || !matches!(code, KeyCode::Char(_) | KeyCode::Enter) {
            self.compose.edit.burst = PasteBurst::default();
            return None;
        }
        let empty = self.compose.input.is_empty();
        let b = &mut self.compose.edit.burst;
        let fast = b
            .last
            .is_some_and(|l| now.saturating_duration_since(l) < BURST_GAP);
        b.run = if fast { b.run + 1 } else { 1 };
        b.last = Some(now);
        let in_burst = fast && b.run >= BURST_MIN_KEYS;
        match code {
            KeyCode::Char(c) => {
                if !fast {
                    b.first = empty.then_some(c);
                    return None;
                }
                if in_burst {
                    b.burst_at = Some(now);
                }
                self.replay_first();
                self.compose.input.insert_char(c);
            }
            _ => {
                let after_burst = b
                    .burst_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= BURST_ENTER_WINDOW);
                if !in_burst && !after_burst {
                    b.first = None;
                    return None;
                }
                b.burst_at = Some(now);
                self.replay_first();
                self.compose.input.insert_char('\n');
            }
        }
        self.input_changed();
        Some(Vec::new())
    }

    // ------------------------------------------------------------ question pause

    fn ask_paused_at(&self, now: Instant) -> bool {
        self.compose_ask()
            .and_then(|a| a.paused_until)
            .is_some_and(|until| now < until)
    }

    /// `入力を一時停止中… (0.4s)` while the question on screen drops keys.
    pub fn compose_ask_pause_note_at(&self, now: Instant) -> Option<String> {
        if self.mode != Mode::Compose {
            return None;
        }
        let left = self
            .compose_ask()?
            .paused_until?
            .checked_duration_since(now)
            .filter(|d| !d.is_zero())?;
        let tenths = left.as_millis().div_ceil(100);
        Some(format!(
            "入力を一時停止中… ({}.{}s)",
            tenths / 10,
            tenths % 10
        ))
    }

    /// [`Self::compose_ask_pause_note_at`] now (for the renderer).
    pub fn compose_ask_pause_note(&self) -> Option<String> {
        self.compose_ask_pause_note_at(Instant::now())
    }

    /// The question in front, as (thread, request id): a change means a
    /// question just came into view.
    pub fn visible_ask_id(&self) -> Option<(u64, String)> {
        if self.mode != Mode::Compose {
            return None;
        }
        let t = self.compose_thread()?;
        // r11-input: a parked clarify is out of view; inside a card the
        // card (not the focused question) is what is in view.
        Some((t.id, self.visible_question_rid()?))
    }

    /// A question came into view by a key (box opened, Ctrl-X hop, the
    /// next question after an answer): the keys right behind that key are
    /// type-ahead, so they are dropped for [`ASK_PAUSE`] (extended while
    /// keys keep arriving, at most [`ASK_PAUSE_MAX`] in all).
    pub fn arm_ask_pause(&mut self, now: Instant) {
        let Some((id, rid)) = self.visible_ask_id() else {
            return;
        };
        if let Some(ask) = self.thread_mut(id).and_then(|t| t.ask.as_mut()) {
            ask.paused_until = Some(now + ASK_PAUSE);
            self.compose.edit.ask_pause_cap = Some((id, rid, now + ASK_PAUSE_MAX));
        }
    }

    /// A key dropped by the pause pushes its end to `now + ASK_PAUSE`, never
    /// past the cap counted from when the pause began.
    fn extend_ask_pause(&mut self, now: Instant) {
        let Some((id, rid)) = self.visible_ask_id() else {
            return;
        };
        let Some(until) = self.compose_ask().and_then(|a| a.paused_until) else {
            return;
        };
        let cap = match &self.compose.edit.ask_pause_cap {
            Some((cid, crid, cap)) if *cid == id && *crid == rid => *cap,
            _ => {
                // Armed when the question arrived: it began ASK_PAUSE ago.
                let cap = until.checked_sub(ASK_PAUSE).unwrap_or(until) + ASK_PAUSE_MAX;
                self.compose.edit.ask_pause_cap = Some((id, rid, cap));
                cap
            }
        };
        if let Some(ask) = self.thread_mut(id).and_then(|t| t.ask.as_mut()) {
            ask.paused_until = Some((now + ASK_PAUSE).min(cap).max(until));
        }
    }

    /// The question on screen still drops keys (it interrupted typing).
    pub fn compose_ask_paused(&self) -> bool {
        self.mode == Mode::Compose && self.ask_paused_at(Instant::now())
    }

    /// Ctrl-B on a question or approval: back to the list, nothing sent; it
    /// stays pending (badged in the list, `I` / `Ctrl-X I` return to it).
    fn ask_later(&mut self) {
        self.mode = Mode::Normal;
        self.status = StatusMessage::Info(
            "質問は保留中です: 一覧で I を押すと戻れます (何も送っていません)".into(),
        );
    }

    // ------------------------------------------------------------ round 8 keys

    /// Box keys with modifiers added in round 8, checked by the box's
    /// modified-key router: Ctrl-B on a question, Alt/Ctrl word motion,
    /// Alt+Backspace and Ctrl-↑/↓ line scroll. `None`: not one of these.
    pub(super) fn compose_round8_key(
        &mut self,
        code: KeyCode,
        mods: KeyModifiers,
    ) -> Option<Vec<Effect>> {
        if self.mode != Mode::Compose {
            return None;
        }
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        if self.compose_ask().is_some() {
            // r10-a: Ctrl-X works over a question too, but only for the
            // read-only sheets; any other key after it just cancels the
            // chord (an Esc there must not decline the question).
            if self.compose.edit.chord {
                self.compose.edit.chord = false;
                // r11-input: Ctrl-X Enter confirms a clarify card.
                if code == KeyCode::Enter
                    && let Some(effects) = self.card_ctrl_enter()
                {
                    return Some(effects);
                }
                let c = match code {
                    KeyCode::Char(c) if !ctrl => c.to_ascii_lowercase(),
                    _ => '\0',
                };
                return Some(match c {
                    // r11-input: Ctrl-X A parks a clarify (and returns, below).
                    'a' => {
                        self.park_clarify();
                        Vec::new()
                    }
                    'w' => self.open_box_drawer(),
                    'j' => self.open_inbox(), // r12-attn
                    'c' => {
                        self.open_handoff_sheet();
                        Vec::new()
                    }
                    'v' => {
                        self.status = StatusMessage::Info(
                            "質問に答えるか Ctrl-B で保留してから確認できます".into(),
                        );
                        Vec::new()
                    }
                    _ => {
                        self.status = StatusMessage::Info(
                            "Ctrl-X を取り消しました (質問中は W ボックス一覧 · C 引き継ぎ)".into(),
                        );
                        Vec::new()
                    }
                });
            }
            if ctrl && matches!(code, KeyCode::Char('x' | 'X')) {
                self.compose.edit.chord = true;
                self.status = StatusMessage::Info(
                    "Ctrl-X: W ボックス一覧 · C 引き継ぎ · A 入力欄で答える (他のキーで取り消し · 質問はそのまま)"
                        .into(),
                );
                return Some(Vec::new());
            }
            if ctrl && matches!(code, KeyCode::Char('b' | 'B')) {
                self.ask_later();
                return Some(Vec::new());
            }
            // r11-input: Ctrl-Enter confirms a clarify card.
            if ctrl
                && code == KeyCode::Enter
                && let Some(effects) = self.card_ctrl_enter()
            {
                return Some(effects);
            }
            return None;
        }
        if self.compose.search.is_some() || self.compose.edit.chord {
            return None;
        }
        let input = &mut self.compose.input;
        match code {
            KeyCode::Up | KeyCode::Down if ctrl && !alt => {
                self.compose
                    .scroll_by(if code == KeyCode::Up { 1 } else { -1 });
                return Some(Vec::new());
            }
            KeyCode::Left if alt || ctrl => input.word_left(),
            KeyCode::Right if alt || ctrl => input.word_right(),
            KeyCode::Char('b' | 'B') if alt && !ctrl => input.word_left(),
            KeyCode::Char('f' | 'F') if alt && !ctrl => input.word_right(),
            KeyCode::Backspace if alt || ctrl => input.delete_word_back(),
            _ => return None,
        }
        self.input_changed();
        Some(Vec::new())
    }

    // ------------------------------------------------------------ Ctrl-Z / Ctrl-X

    /// Ctrl-Z, Ctrl-Shift-Z, Alt-Shift-Z and Ctrl-X (and the key after it).
    /// `None`: not one of these.
    pub(super) fn compose_edit_key(
        &mut self,
        code: KeyCode,
        mods: KeyModifiers,
    ) -> Option<Vec<Effect>> {
        if self.compose.edit.chord {
            self.compose.edit.chord = false;
            return Some(self.compose_chord_key(code));
        }
        let KeyCode::Char(c) = code else {
            return None;
        };
        let shifted = c.is_ascii_uppercase() || mods.contains(KeyModifiers::SHIFT);
        let lower = c.to_ascii_lowercase();
        if mods.contains(KeyModifiers::ALT) {
            if lower == 'z' && shifted {
                self.compose_undo(true);
                return Some(Vec::new());
            }
            return None;
        }
        if !mods.contains(KeyModifiers::CONTROL) {
            return None;
        }
        match lower {
            // Legacy terminals send Ctrl-Shift-Z as Ctrl-Z (no Shift bit),
            // so redo also has Alt-Shift-Z.
            'z' => self.compose_undo(shifted),
            'x' => {
                self.compose.edit.chord = true;
                self.status = StatusMessage::Info(CHORD_HELP.into());
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    fn compose_chord_key(&mut self, code: KeyCode) -> Vec<Effect> {
        if code == KeyCode::Enter {
            // The send chord that works on every terminal and in both
            // `send_key` modes: exactly what Enter does in Enter mode.
            return self.handle_key(KeyCode::Enter);
        }
        // r12-look: Z 書きかけを退避 · L 退避の一覧 · 0 要約を頼む文 · 1-9 定型文.
        if let KeyCode::Char(ch) = code
            && let Some(effects) = self.look_chord_key(ch.to_ascii_lowercase())
        {
            return effects;
        }
        let c = match code {
            KeyCode::Char(c) => c.to_ascii_lowercase(),
            _ => '\0',
        };
        match c {
            'e' => self.request_external_editor(),
            's' => return self.compose_send_now(),
            'p' => self.expand_pill_at_cursor(),
            'i' => return self.jump_to_attention(),
            'n' => self.cycle_box(true),
            'b' => self.cycle_box(false),
            'y' => return self.copy_last_answer(),
            'm' => self.toggle_mouse_capture(),
            'q' => self.open_queue_panel(),
            // round 9 hs-ui hook: diagnostics sheet, next host, first unread.
            'd' => return self.open_diag_sheet(),
            'h' => return self.jump_next_host(),
            'u' => self.jump_first_unread(),
            // r10-b: recovery view, turn verification panel.
            'r' => self.open_recovery_view(),
            't' => self.open_verify_view(),
            // r10-c: the transcript outline (also Ctrl-X Ctrl-O).
            'o' => return self.open_box_outline(),
            // r10-a: drawer, outgoing preview, handoff.
            'w' => return self.open_box_drawer(),
            'v' => self.open_outgoing_preview(),
            'c' => self.open_handoff_sheet(),
            // r11-input: back to a parked clarify.
            'a' => self.unpark_clarify(),
            // r11-conn: the message-action menu (やり直し / 分岐 / 直して送る).
            'g' => return self.open_actions_menu(),
            // r12-attn: inbox, previous box, stuck card fill.
            'j' => return self.open_inbox(),
            'x' => return self.goto_previous_box(),
            'f' => self.stuck_fill(),
            // r12-nav: the box's action palette.
            ':' => self.open_box_palette(),
            // r12-cost: Ctrl-X % fills the box with /compress (sends nothing).
            '%' => self.fill_compress(),
            // r13-diff: the read-only diff review sheet of this box's cwd.
            '-' => return self.open_diff_from_box(),
            _ => {
                self.status =
                    StatusMessage::Info(format!("Ctrl-X を取り消しました ({CHORD_HELP})"));
            }
        }
        Vec::new()
    }

    // ------------------------------------------------------------ send key

    /// Ctrl-Enter / Ctrl-X Enter in the hints, by mode and terminal.
    pub fn send_hint(&self) -> &'static str {
        match (
            self.compose.edit.send_key,
            self.compose.edit.ctrl_enter_reported,
        ) {
            (SendKey::Enter, _) => "Enter 送信",
            (SendKey::CtrlEnter, true) => "Ctrl-Enter / Ctrl-X Enter 送信",
            (SendKey::CtrlEnter, false) => "Ctrl-X Enter 送信",
        }
    }

    pub fn newline_hint(&self) -> &'static str {
        match self.compose.edit.send_key {
            SendKey::Enter => "Shift+Enter / Alt+Enter / Ctrl-J 改行",
            SendKey::CtrlEnter => "Enter / Shift+Enter / Alt+Enter / Ctrl-J 改行",
        }
    }

    /// The box's opening line, by mode.
    pub fn compose_open_hint(&self) -> String {
        match self.compose.edit.send_key {
            SendKey::Enter => "Enter で送信 · Shift+Enter / Alt+Enter / Ctrl-J で改行 · Esc で一覧へ (応答は続きます)".into(),
            SendKey::CtrlEnter => format!(
                "{} · Enter で改行 · Esc で一覧へ (応答は続きます)",
                self.send_hint()
            ),
        }
    }

    /// `send_key = "ctrl-enter"`: whether a plain Enter here is a newline.
    /// Not when Enter picks something (a question's choice, a slash or
    /// `@file` completion, the Ctrl-R search, the pager, the model picker,
    /// the key sheet) and not on an empty box (Enter there only resumes a
    /// held queue or does nothing).
    pub fn enter_inserts_newline(&self) -> bool {
        if self.compose.edit.send_key != SendKey::CtrlEnter
            || self.mode != Mode::Compose
            || self.compose_ask().is_some()
            || self.compose.search.is_some()
            || self.compose.pager.is_some()
            || self.compose.model_picker.is_some()
            || self.compose.attn.keys_open
            || self.compose.edit.chord
            || self.compose.input.is_empty()
        {
            return false;
        }
        if matches!(self.compose_file_popup(), Some(super::FilePopup::Items(items)) if !items.is_empty())
        {
            return false;
        }
        if let Some(Some(cmds)) = self.compose_popup()
            && !cmds.is_empty()
        {
            let chosen = &cmds[self.compose.popup_sel.min(cmds.len() - 1)].name;
            // Enter completes until the text is exactly `/name`; then it
            // would send, which this mode turns into a newline.
            return self.compose.input.as_str() == format!("/{chosen}");
        }
        true
    }

    // ------------------------------------------------------------ external editor

    fn request_external_editor(&mut self) {
        let text = self.expand_pills(self.compose.input.as_str());
        self.compose.edit.editor_request = Some(text);
        self.status = StatusMessage::Info("エディタで編集中… (保存して終了すると戻る)".into());
    }

    /// The draft the event loop should open in `$VISUAL`/`$EDITOR`, once.
    pub fn take_editor_request(&mut self) -> Option<String> {
        self.compose.edit.editor_request.take()
    }

    /// The editor's result goes into the box; it is never sent from here.
    pub fn apply_editor_result(&mut self, result: Result<String, String>) {
        let text = match result {
            Ok(text) => text,
            Err(e) => {
                self.status = StatusMessage::Error(sanitize_for_display(&e));
                return;
            }
        };
        self.record_edit();
        self.compose.input.set(&text);
        self.input_changed();
        let n = self
            .expand_pills(self.compose.input.as_str())
            .chars()
            .count();
        self.status = if n > MAX_PROMPT_CHARS {
            StatusMessage::Error(format!(
                "編集結果が長すぎる ({n} 文字 · {MAX_PROMPT_CHARS} 文字まで): 短くしてから送って"
            ))
        } else {
            StatusMessage::Info("エディタの内容を入力欄に入れた (送信は Enter)".into())
        };
    }

    // ------------------------------------------------------------ send now

    /// Ctrl-X Ctrl-S: cancel the running reply, then send everything queued
    /// (plus the box text) as one prompt once the turn has stopped. With
    /// nothing running the queue goes out at once; this is also the explicit
    /// resume of a queue held after a failed or cancelled turn.
    fn compose_send_now(&mut self) -> Vec<Effect> {
        let has_input = !self.compose.input.trim().is_empty();
        let Some(t) = self.compose_thread() else {
            return if has_input {
                self.send_compose()
            } else {
                Vec::new()
            };
        };
        let running = t.running();
        if running && t.running_acp().is_none() {
            self.status =
                StatusMessage::Error("この応答は中断できない (今すぐ送信は ACP の応答だけ)".into());
            return Vec::new();
        }
        if running && !matches!(t.acp, AcpConn::Connecting | AcpConn::Ready) {
            self.status = StatusMessage::Error("接続が済むまで中断できない".into());
            return Vec::new();
        }
        let id = t.id;
        let queued_before = t.queued.len();
        if has_input {
            self.queue_compose();
            if self
                .compose_thread()
                .is_none_or(|t| t.queued.len() == queued_before)
            {
                return Vec::new();
            }
        }
        let Some(t) = self.compose_thread() else {
            return Vec::new();
        };
        let (epoch, n) = (t.epoch, t.queued.len());
        if n == 0 {
            self.status = StatusMessage::Info(
                "送るものがありません: 入力するか Tab で予約してください".into(),
            );
            return Vec::new();
        }
        if !running {
            return self.send_queued_joined(id);
        }
        if !self.compose.edit.send_now.contains(&id) {
            self.compose.edit.send_now.push(id);
        }
        self.status = StatusMessage::Info(format!("中断して待機中の {n} 件をまとめて送ります…"));
        vec![Effect::AcpSend(id, epoch, json!({"op": "cancel"}))]
    }

    /// After a turn ends: `true` when send-now was waiting for it (its joined
    /// queue is then dispatched on the next tick).
    pub(super) fn finish_send_now(&mut self, id: u64) -> bool {
        let Some(pos) = self.compose.edit.send_now.iter().position(|x| *x == id) else {
            return false;
        };
        self.compose.edit.send_now.remove(pos);
        let effects = self.send_queued_joined(id);
        self.compose.pending.extend(effects);
        true
    }

    /// The thread's whole queue as one prompt through the normal guarded
    /// send path (busy elsewhere, refused, too long: the queue stays as it
    /// was, still held if it was).
    fn send_queued_joined(&mut self, id: u64) -> Vec<Effect> {
        let busy = self
            .compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| {
                t.owner.as_ref().is_some_and(|o| {
                    self.sessions
                        .iter()
                        .any(|r| r.owner_key() == *o && busy_status(r.runtime_status.as_deref()))
                })
            });
        let Some(t) = self.thread_mut(id) else {
            return Vec::new();
        };
        if t.queued.is_empty() || t.running() {
            return Vec::new();
        }
        if busy {
            self.status = StatusMessage::Error(
                "このセッションは別の場所で実行中です。終わってから送ってください".into(),
            );
            return Vec::new();
        }
        let queued = t.queued.clone();
        let joined = queued.join(QUEUE_JOIN);
        if let Some(name) = queued.iter().find_map(|q| refused_command(q)) {
            self.status = refusal_status(name);
            return Vec::new();
        }
        if !self.guard_outgoing(&joined, 0) {
            return Vec::new();
        }
        let n = queued.len();
        let effects = self.start_turn_on(id, joined);
        if let Some(t) = self.thread_mut(id)
            && !effects.is_empty()
        {
            t.queued.clear();
            t.queue_held = false;
            self.status = StatusMessage::Info(format!("待機中の {n} 件をまとめて送った"));
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::OwnerKey;

    fn owner(id: &str) -> OwnerKey {
        OwnerKey {
            connection_id: "c".into(),
            profile: "p".into(),
            id: id.into(),
        }
    }

    #[test]
    fn a_draft_left_on_a_new_thread_comes_back_under_its_owner_once_known() {
        let mut app = App::new();
        app.compose.acp = true;
        app.open_compose(ComposeTarget::Draft(DraftScope {
            connection_id: "c".into(),
            profile: "p".into(),
            cwd: "/w".into(),
        }));
        app.compose.input.set("first");
        assert!(!app.send_compose().is_empty());
        let Some(ComposeTarget::Thread(id)) = app.compose.target.clone() else {
            panic!("expected a thread target");
        };
        app.compose.input.set("unsent follow-up");
        app.open_compose(ComposeTarget::Owner(owner("other")));
        assert_eq!(app.compose.input, "");
        // The session id arrives while the user is elsewhere.
        app.thread_mut(id).unwrap().owner = Some(owner("s1"));
        app.open_compose(ComposeTarget::Owner(owner("s1")));
        assert_eq!(app.compose.input, "unsent follow-up");
    }

    #[test]
    fn typing_coalesces_per_word_and_a_newline_is_its_own_step() {
        let mut e = Editor::default();
        let mut h = UndoHistory::default();
        for c in "ab cd\nx".chars() {
            e.insert_char(c);
            h.record(&e);
        }
        let mut seen = Vec::new();
        while h.undo(&mut e) {
            seen.push(e.to_string());
        }
        assert_eq!(seen, vec!["ab cd\n", "ab cd", "ab ", ""]);
    }
}
