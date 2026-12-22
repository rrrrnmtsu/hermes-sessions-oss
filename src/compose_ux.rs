//! Input-box additions (UX round 3): thought cells, edit diffs, the context
//! meter, the edit-approval watchdog, the Ctrl-T transcript pager and the
//! Ctrl-P model picker. All of it lives in memory for the thread's life;
//! nothing here is cached to disk.
use super::*;
use serde_json::{Value, json};
use std::collections::HashSet;

/// One file change from ACP diff content (`oldText` is `None` for a new file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub old: Option<String>,
    pub new: String,
    /// The bridge cut a side at its size bound.
    pub truncated: bool,
}

/// A run of the agent's thinking, kept dim and collapsed (Ctrl-O expands).
#[derive(Debug, Clone)]
pub struct ThoughtCell {
    pub text: String,
    pub started: Instant,
    /// Set once the next text/tool (or the turn's end) closes it.
    pub took: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOption {
    pub value: String,
    pub name: String,
}

/// The session's model config option: what is in use and what may be picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub current: String,
    pub options: Vec<ModelOption>,
}

impl ModelInfo {
    /// The display name of the current model (its value when not offered).
    pub fn current_name(&self) -> &str {
        self.options
            .iter()
            .find(|o| o.value == self.current)
            .map(|o| o.name.as_str())
            .unwrap_or(&self.current)
    }

    /// Options whose name or value contains every whitespace-separated word
    /// of `query`, case-insensitively, in the session's order.
    pub fn filtered(&self, query: &str) -> Vec<&ModelOption> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        self.options
            .iter()
            .filter(|o| {
                let hay = format!("{} {}", o.name, o.value).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .collect()
    }
}

/// Ctrl-P: pick the session's model.
#[derive(Debug, Clone, Default)]
pub struct ModelPicker {
    pub query: String,
    pub sel: usize,
}

/// Ctrl-T: the whole box transcript, one entry per prompt/cell.
#[derive(Debug, Clone, Default)]
pub struct PagerState {
    pub sel: usize,
    pub expanded: HashSet<usize>,
    /// `/` find, while active.
    pub search: Option<super::PagerSearch>,
}

/// One entry of the transcript pager.
#[derive(Debug, Clone, Copy)]
pub enum PagerEntry<'a> {
    Prompt(&'a str),
    Cell(&'a Cell),
    /// A one-shot turn's reply (it has no cells).
    Reply(&'a str),
}

/// The pager's entries for `thread`, in order.
pub fn pager_entries(thread: &TurnThread) -> Vec<PagerEntry<'_>> {
    let mut out = Vec::new();
    for t in &thread.turns {
        out.push(PagerEntry::Prompt(&t.prompt));
        if t.acp {
            out.extend(t.cells.iter().map(PagerEntry::Cell));
        } else if !t.reply.trim().is_empty() {
            out.push(PagerEntry::Reply(&t.reply));
        }
    }
    out
}

/// The plain text of one pager entry, for `y`.
pub(super) fn entry_text(entry: &PagerEntry<'_>) -> String {
    match entry {
        PagerEntry::Prompt(p) => p.to_string(),
        PagerEntry::Reply(r) => r.trim().to_string(),
        PagerEntry::Cell(Cell::Text(t)) => t.trim().to_string(),
        PagerEntry::Cell(Cell::Steer(t)) => t.clone(),
        PagerEntry::Cell(Cell::Thought(th)) => th.text.trim().to_string(),
        PagerEntry::Cell(Cell::Tool(tc)) if tc.output.trim().is_empty() => tc.title.clone(),
        PagerEntry::Cell(Cell::Tool(tc)) => format!("{}\n{}", tc.title, tc.output.trim_end()),
    }
}

/// How long a pending edit may wait for its permission request before the
/// status line says the approval is not coming to this screen.
pub const EDIT_WATCHDOG: Duration = Duration::from_secs(20);

pub const EDIT_WATCHDOG_TEXT: &str =
    "ファイル編集の承認待ち: この画面には届かん (Hermes の TUI タブで承認するか Ctrl-C で中断)";

impl TurnThread {
    /// The watchdog warning, when an edit tool has been pending for
    /// [`EDIT_WATCHDOG`] with no permission request since it started. It only
    /// informs; nothing is ever answered on the user's behalf.
    pub fn edit_watchdog(&self) -> Option<&'static str> {
        if self.ask.is_some() {
            return None;
        }
        let turn = self.running_acp()?;
        turn.cells
            .iter()
            .any(|c| {
                matches!(c, Cell::Tool(t) if t.kind == "edit" && t.ok.is_none() && !t.asked
                    && t.started.elapsed() >= EDIT_WATCHDOG)
            })
            .then_some(EDIT_WATCHDOG_TEXT)
    }

    /// Context use in percent, from the last usage update.
    pub fn context_percent(&self) -> Option<u64> {
        let (used, size) = self.usage?;
        (size > 0).then(|| used.saturating_mul(100) / size)
    }
}

pub(super) fn parse_diffs(v: Option<&Value>) -> Vec<FileDiff> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|d| {
                    let path = d.get("path")?.as_str()?;
                    let new = d.get("new")?.as_str()?;
                    Some(FileDiff {
                        path: sanitize_for_display(path),
                        old: d.get("old").and_then(Value::as_str).map(str::to_string),
                        new: new.to_string(),
                        truncated: d.get("truncated").and_then(Value::as_bool) == Some(true),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn parse_paths(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(sanitize_for_display)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn parse_model(ev: &Value) -> Option<ModelInfo> {
    let current = ev.get("current")?.as_str()?.to_string();
    let options = ev
        .get("options")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|o| {
                    let value = o.get("value")?.as_str()?.to_string();
                    let name = o
                        .get("name")
                        .and_then(Value::as_str)
                        .map(sanitize_for_display)
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| sanitize_for_display(&value));
                    Some(ModelOption { value, name })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ModelInfo { current, options })
}

/// The approval row the cursor starts on: the bridge's `default` (its
/// reject_once option), else a reject-looking choice, else the last row —
/// never "allow", so a stray Enter denies.
pub(super) fn approval_default(choices: &[AskChoice], default: Option<&str>) -> usize {
    let by_id = default.and_then(|d| choices.iter().position(|c| c.id.as_deref() == Some(d)));
    let by_kind = || {
        choices
            .iter()
            .position(|c| c.kind.as_deref() == Some("reject_once"))
    };
    let by_label = || {
        choices.iter().position(|c| {
            let l = c.label.to_lowercase();
            l.contains("deny") || l.contains("reject") || l.contains("拒否")
        })
    };
    by_id
        .or_else(by_kind)
        .or_else(by_label)
        .unwrap_or(choices.len().saturating_sub(1))
}

/// A permission request arrived: pending tools are no longer "unasked".
pub(super) fn mark_asked(turn: Option<&mut Turn>) {
    for c in turn.map(|t| t.cells.iter_mut()).into_iter().flatten() {
        if let Cell::Tool(tc) = c
            && tc.ok.is_none()
        {
            tc.asked = true;
        }
    }
}

/// Closes the turn's open thought cell, if the last cell is one.
pub(super) fn close_thought(turn: &mut Turn) {
    if let Some(Cell::Thought(th)) = turn.cells.last_mut()
        && th.took.is_none()
    {
        th.took = Some(th.started.elapsed());
    }
}

/// Appends a thought chunk: to the open thought cell, else a new one.
pub(super) fn push_thought(turn: &mut Turn, text: &str) {
    match turn.cells.last_mut() {
        Some(Cell::Thought(th)) if th.took.is_none() => th.text.push_str(text),
        _ => turn.cells.push(Cell::Thought(ThoughtCell {
            text: text.to_string(),
            started: Instant::now(),
            took: None,
        })),
    }
}

impl App {
    // ------------------------------------------------------------ pager

    /// Ctrl-T: open or close the transcript pager.
    pub fn toggle_transcript_pager(&mut self) {
        if self.mode != Mode::Compose {
            return;
        }
        if self.compose.pager.take().is_some() {
            return;
        }
        self.compose.model_picker = None;
        self.compose.pager = Some(PagerState::default());
    }

    pub(super) fn handle_pager_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if let Some(effects) = self.pager_find_key(key) {
            return effects;
        }
        let n = self
            .compose_thread()
            .map(|t| pager_entries(t).len())
            .unwrap_or(0);
        let Some(pager) = self.compose.pager.as_mut() else {
            return Vec::new();
        };
        match key {
            KeyCode::Esc | KeyCode::Char('q') => self.compose.pager = None,
            KeyCode::Up | KeyCode::Char('k') => pager.sel = pager.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') if n > 0 => pager.sel = (pager.sel + 1).min(n - 1),
            KeyCode::PageUp => pager.sel = pager.sel.saturating_sub(10),
            KeyCode::PageDown if n > 0 => pager.sel = (pager.sel + 10).min(n - 1),
            KeyCode::Home | KeyCode::Char('g') => pager.sel = 0,
            // round 9 hs-ui hook (B9): the first unseen turn.
            KeyCode::Char('u') => {
                self.pager_first_unread();
                return Vec::new();
            }
            KeyCode::End | KeyCode::Char('G') => pager.sel = n.saturating_sub(1),
            KeyCode::Enter | KeyCode::Char(' ') => {
                let sel = pager.sel;
                if !pager.expanded.remove(&sel) {
                    pager.expanded.insert(sel);
                }
            }
            // r10-c: the outline (hsm parity: pager `O`).
            KeyCode::Char('O') => return self.open_box_outline(),
            // r10-a: a handoff of the selected entry (local clipboard only).
            KeyCode::Char('C' | 'c') => {
                let sel = pager.sel;
                return self.copy_handoff(super::HandoffPick::PagerEntry(sel));
            }
            KeyCode::Char('y') => {
                let sel = pager.sel;
                let text = self
                    .compose_thread()
                    .and_then(|t| pager_entries(t).get(sel).map(entry_text));
                return self.copy_text("選んだ項目", text.unwrap_or_default());
            }
            // r11-conn: r やり直し / f 分岐 / e 直して送る (e starts on the
            // selected prompt).
            KeyCode::Char('r') => return self.open_retry_sheet(),
            KeyCode::Char('f') => return self.open_fork_sheet(),
            KeyCode::Char('e') => {
                let sel = pager.sel;
                let prompt = self
                    .compose_thread()
                    .and_then(|t| match pager_entries(t).get(sel) {
                        Some(PagerEntry::Prompt(p)) => Some(p.to_string()),
                        _ => None,
                    });
                return self.open_rewind_sheet(prompt.as_deref());
            }
            _ => {}
        }
        Vec::new()
    }

    // ------------------------------------------------------------ copy

    /// A copy to the local clipboard (the event loop's bounded clipboard
    /// helper); nothing else leaves the process.
    pub(super) fn copy_text(&mut self, what: &str, text: String) -> Vec<Effect> {
        if text.trim().is_empty() {
            self.status = StatusMessage::Info(format!("{what}にコピーできる文字がありません"));
            return Vec::new();
        }
        let n = text.chars().count();
        self.status = StatusMessage::Info(format!("コピーしています… ({n} 文字)"));
        vec![Effect::CopyClipboard(crate::reader::CopyItem {
            label: format!("{what} ({n} 文字)"),
            text,
        })]
    }

    /// Ctrl-X Y: the box's last answer — the newest turn's reply, else the
    /// last assistant message of the session shown under it.
    pub(super) fn copy_last_answer(&mut self) -> Vec<Effect> {
        let from_turns = self.compose_thread().and_then(|t| {
            t.turns
                .iter()
                .rev()
                .map(|turn| turn.reply.trim().to_string())
                .find(|r| !r.is_empty())
        });
        let answer = from_turns.or_else(|| {
            self.compose_messages()
                .iter()
                .rev()
                .find(|m| m.role == "assistant" && !m.content.trim().is_empty())
                .map(|m| m.content.trim().to_string())
        });
        match answer {
            Some(text) => self.copy_text("最後の回答", sanitize_for_display(&text)),
            None => {
                self.status = StatusMessage::Info("コピーする回答がありません".into());
                Vec::new()
            }
        }
    }

    /// Ctrl-X M: mouse capture on/off without leaving the box (off lets the
    /// terminal select text).
    pub(super) fn toggle_mouse_capture(&mut self) {
        self.mouse_enabled = !self.mouse_enabled;
        self.status = StatusMessage::Info(if self.mouse_enabled {
            "マウス操作オン (Ctrl-X M でオフにすると文字を選択できます)".into()
        } else {
            "マウス操作オフ: 端末で文字を選択できます (Ctrl-X M で戻す)".into()
        });
    }

    // ------------------------------------------------------------ model picker

    /// The model info of the box's session, once its ACP session reported it.
    pub fn compose_model(&self) -> Option<&ModelInfo> {
        self.compose_thread().and_then(|t| t.model.as_ref())
    }

    /// The picker's candidates and the selected row, while it is open.
    pub fn model_picker_rows(&self) -> Option<(Vec<&ModelOption>, usize)> {
        let picker = self.compose.model_picker.as_ref()?;
        let rows = self.compose_model()?.filtered(&picker.query);
        let sel = picker.sel.min(rows.len().saturating_sub(1));
        Some((rows, sel))
    }

    /// Ctrl-P: open the model picker (idle sessions with a model list only).
    pub fn open_model_picker(&mut self) {
        if self.mode != Mode::Compose || self.compose_ask().is_some() {
            return;
        }
        if self.compose.model_picker.take().is_some() {
            return;
        }
        let Some(t) = self.compose_thread() else {
            self.status = StatusMessage::Info(
                "モデル一覧はまだ届いていません (最初の送信で接続した後に Ctrl-P)".into(),
            );
            return;
        };
        if t.running() {
            self.status =
                StatusMessage::Error("返信中はモデルを変えられません (終わってから Ctrl-P)".into());
            return;
        }
        if !matches!(t.acp, AcpConn::Ready) {
            self.status = StatusMessage::Info(
                "モデル一覧はまだ届いていません (最初の送信で接続した後に Ctrl-P)".into(),
            );
            return;
        }
        let Some(model) = t.model.as_ref() else {
            self.status = StatusMessage::Info(
                "モデル一覧はまだ届いていません (最初の送信で接続した後に Ctrl-P)".into(),
            );
            return;
        };
        let sel = model
            .options
            .iter()
            .position(|o| o.value == model.current)
            .unwrap_or(0);
        self.compose.pager = None;
        self.compose.model_picker = Some(ModelPicker {
            query: String::new(),
            sel,
        });
    }

    pub(super) fn handle_model_picker_key(&mut self, key: KeyCode) -> Vec<Effect> {
        let Some(picker) = self.compose.model_picker.as_mut() else {
            return Vec::new();
        };
        match key {
            KeyCode::Esc => self.compose.model_picker = None,
            KeyCode::Up => picker.sel = picker.sel.saturating_sub(1),
            KeyCode::Down => picker.sel = picker.sel.saturating_add(1),
            KeyCode::Backspace => {
                picker.query.pop();
                picker.sel = 0;
            }
            KeyCode::Char(c) => {
                picker.query.push(c);
                picker.sel = 0;
            }
            KeyCode::Enter => return self.pick_model(),
            _ => {}
        }
        if let Some((rows, sel)) = self.model_picker_rows() {
            let len = rows.len();
            if let Some(p) = self.compose.model_picker.as_mut() {
                p.sel = sel.min(len.saturating_sub(1));
            }
        }
        Vec::new()
    }

    /// Enter in the picker: `{"op":"set_model"}` with the chosen offered
    /// value. The bridge sends it as `session/set_config_option` with
    /// configId `model` only.
    fn pick_model(&mut self) -> Vec<Effect> {
        let chosen = self
            .model_picker_rows()
            .and_then(|(rows, sel)| rows.get(sel).map(|o| (o.value.clone(), o.name.clone())));
        self.compose.model_picker = None;
        let Some((value, name)) = chosen else {
            return Vec::new();
        };
        let Some(t) = self.compose_thread() else {
            return Vec::new();
        };
        if t.running() || t.acp != AcpConn::Ready {
            return Vec::new();
        }
        if t.model.as_ref().is_some_and(|m| m.current == value) {
            return Vec::new();
        }
        let (id, epoch) = (t.id, t.epoch);
        self.status = StatusMessage::Info(format!("モデルを変更しています: {name}"));
        vec![Effect::AcpSend(
            id,
            epoch,
            json!({"op": "set_model", "value": value}),
        )]
    }
}
