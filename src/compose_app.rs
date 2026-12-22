//! The input box: talk to a session without opening a herdr tab.
//!
//! A thread keeps one long-lived `bridge/main.py --acp` (a `hermes acp`
//! session) across turns, so follow-ups start at once and Hermes can ask
//! questions mid-turn. When that agent cannot start the bridge says
//! `fallback` and the thread switches to the one-shot `--turn` path, which
//! streams Hermes' events and ends with the session's re-read preview; the
//! first send after a backoff (60 s, 5 min, then 15 min) or after Ctrl-G
//! tries ACP again.
//! Turns run in the background either way, so leaving the box with Esc never
//! stops one and several sessions can be answering at once.
use super::compose_input::{FileList, HistorySearch, ImageAttachment};
use super::*;
use crate::bridge::DraftScope;
use crate::editor::Editor;
use crate::model::{OwnerKey, PreviewMessage};
use serde_json::{Value, json};
use std::collections::HashMap;

use super::compose_ux::{
    FileDiff, ModelInfo, ModelPicker, PagerState, ThoughtCell, approval_default, close_thought,
    mark_asked, parse_diffs, parse_model, parse_paths, push_thought,
};

/// What the box talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeTarget {
    /// An existing session; turns resume its compression tip.
    Owner(OwnerKey),
    /// Not sent yet: the session does not exist until the first turn.
    Draft(DraftScope),
    /// A session started from the box, by turn-thread id.
    Thread(u64),
}

/// One tool call shown as a cell in the conversation.
#[derive(Debug, Clone)]
pub struct ToolCell {
    pub id: String,
    pub title: String,
    /// `None` while running.
    pub ok: Option<bool>,
    pub output: String,
    pub started: Instant,
    pub took: Option<Duration>,
    /// ACP tool kind (`execute`, `read`, `search`, `edit`, ...).
    pub kind: String,
    /// Files the tool touches (ACP `locations`).
    pub paths: Vec<String>,
    /// ACP diff content, from the call or its completion.
    pub diffs: Vec<FileDiff>,
    /// A permission request arrived while it was pending (the edit
    /// watchdog stays quiet then).
    pub asked: bool,
}

/// What an ACP turn produced, in arrival order.
#[derive(Debug, Clone)]
pub enum Cell {
    Text(String),
    Tool(ToolCell),
    /// Hermes' acknowledgement of a `/steer` sent mid-turn (a system line,
    /// not reply text).
    Steer(String),
    Thought(ThoughtCell),
}

#[derive(Debug, Clone, Default)]
pub struct Turn {
    pub prompt: String,
    pub reply: String,
    /// (tool, what it was asked, `None` while running / ok / failed)
    pub tools: Vec<(String, String, Option<bool>)>,
    pub error: Option<String>,
    pub done: bool,
    /// Sent over the thread's ACP session (rendered as cells).
    pub acp: bool,
    pub cells: Vec<Cell>,
    /// The latest thought, for the status line header.
    pub thought: String,
    /// The next thought chunk starts a new thought.
    pub thought_fresh: bool,
    pub started: Option<Instant>,
    /// ACP stop reason once done (`end_turn`, `cancelled`, ...).
    pub stop: Option<String>,
    /// The `--turn` request, kept so a fallback can re-run the turn.
    pub request: Option<Value>,
    /// How long it ran, once done (ACP turns).
    pub took: Option<Duration>,
    /// Last ACP event of any kind while it ran (the stall warning).
    pub last_event: Option<Instant>,
    /// Last reply text chunk (the "streaming" wording).
    pub last_text: Option<Instant>,
    /// Context tokens in use when it was sent (or at its first usage
    /// update); the status line shows the growth since. `None`: no usage
    /// data yet, so no number is shown.
    pub usage_base: Option<u64>,
    /// How far the prompt is known to have got (送信 → 受付 → 完了 → 保存).
    pub receipt: super::Receipt,
    /// The bridge's receipt sequence number for this prompt (`sent`).
    pub receipt_seq: Option<u64>,
    /// Context growth over the turn from real ACP usage data, once done.
    pub tokens: Option<u64>,
}

impl Turn {
    /// The running tool's title, if one is running.
    pub fn running_tool(&self) -> Option<&str> {
        self.cells.iter().rev().find_map(|c| match c {
            Cell::Tool(t) if t.ok.is_none() => Some(t.title.as_str()),
            _ => None,
        })
    }

    /// When the running tool started, if one is running.
    pub fn running_tool_since(&self) -> Option<Instant> {
        self.cells.iter().rev().find_map(|c| match c {
            Cell::Tool(t) if t.ok.is_none() => Some(t.started),
            _ => None,
        })
    }

    /// First non-empty line of the latest thought, without `**`.
    pub fn thought_header(&self) -> Option<String> {
        self.thought
            .lines()
            .map(|l| l.replace("**", "").trim().to_string())
            .find(|l| !l.is_empty())
    }
}

/// State of a thread's long-lived ACP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AcpConn {
    /// Nothing started yet.
    #[default]
    None,
    Connecting,
    Ready,
    /// The bridge ended; the next send respawns it and resumes the session.
    Dead,
    /// The agent could not start: this thread uses the one-shot path.
    OneShot,
}

/// Where a slash command comes from (the bridge's `src`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommandSrc {
    /// A Hermes built-in (ACP's own list or the gateway registry).
    #[default]
    Builtin,
    Plugin,
    /// A `quick_commands` entry of the profile's config.
    Quick,
    /// A profile skill, ranked after the others on an equal match.
    Skill,
}

impl CommandSrc {
    pub fn from_wire(src: &str) -> Self {
        match src {
            "plugin" => Self::Plugin,
            "quick" => Self::Quick,
            "skill" => Self::Skill,
            _ => Self::Builtin,
        }
    }

    /// The dim tag shown on a popup row; built-ins carry none.
    pub fn tag(self) -> Option<&'static str> {
        match self {
            Self::Builtin => None,
            Self::Plugin => Some("plugin"),
            Self::Quick => Some("quick"),
            Self::Skill => Some("skill"),
        }
    }
}

/// A slash command offered by the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub desc: String,
    pub hint: String,
    pub src: CommandSrc,
}

/// Commands the box never sends, even typed by hand or queued: standing
/// approval (`yolo`, `approvals`), approval answers (the box has its own
/// one-time modal) and a gateway restart. The bridge refuses them too.
pub const REFUSED_COMMANDS: [&str; 5] = ["yolo", "approvals", "approve", "deny", "restart"];

/// The refused command `text` starts with, if any (`/YOLO on` → `yolo`).
pub fn refused_command(text: &str) -> Option<&'static str> {
    let first = text.split_whitespace().next()?.strip_prefix('/')?;
    let name = first.split('@').next().unwrap_or_default().to_lowercase();
    REFUSED_COMMANDS.iter().copied().find(|r| *r == name)
}

pub(super) fn refusal_status(name: &str) -> StatusMessage {
    StatusMessage::Error(format!(
        "✗ /{name} は入力欄からは送れません (Hermes の TUI タブで)"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskKind {
    Clarify,
    Approval,
}

#[derive(Debug, Clone)]
pub struct AskChoice {
    /// Approval option id; clarify choices answer with their label.
    pub id: Option<String>,
    pub label: String,
    /// Approval option kind (`allow_once` / `reject_once`), when known.
    pub kind: Option<String>,
}

/// A question from the agent, shown in place of the input box.
#[derive(Debug, Clone)]
pub struct AskState {
    pub rid: Value,
    pub kind: AskKind,
    pub question: String,
    pub choices: Vec<AskChoice>,
    pub multi: bool,
    pub sel: usize,
    pub checked: Vec<bool>,
    /// The free-text field, while open.
    pub editing: Option<String>,
    /// Approval: the tool's ACP kind, its full command text and any diffs.
    pub tool_kind: String,
    pub detail: String,
    pub diffs: Vec<FileDiff>,
    /// It appeared while the user was typing: keys until then are dropped
    /// so type-ahead never answers it.
    pub paused_until: Option<Instant>,
    /// r11-input: arrival order within the thread, and a card answer
    /// staged locally (the `answer` op body without op/rid).
    pub seq: u64,
    pub staged: Option<Value>,
}

impl AskState {
    /// Clarify single-choice questions end with a free-text row.
    pub fn has_other(&self) -> bool {
        self.kind == AskKind::Clarify && !self.multi
    }

    pub fn rows(&self) -> usize {
        self.choices.len() + usize::from(self.has_other())
    }
}

/// Turns sent from the box for one session, until the bridge's re-read
/// preview shows them back (one-shot path) or for the thread's life (ACP).
#[derive(Debug, Clone)]
pub struct TurnThread {
    pub id: u64,
    pub connection_id: String,
    pub profile: String,
    /// The root owner (selection identity); set when the session id is known.
    pub owner: Option<OwnerKey>,
    /// The id the next turn resumes (the compression tip).
    pub resume_id: Option<String>,
    pub cwd: Option<String>,
    /// What was on screen when the pending turns were sent.
    pub base: Vec<PreviewMessage>,
    pub turns: Vec<Turn>,
    pub acp: AcpConn,
    /// Bumped per spawned connection; older connections' events are ignored.
    pub epoch: u64,
    pub commands: Option<Vec<SlashCommand>>,
    pub title: Option<String>,
    /// Typed with Tab while a reply ran; sent one by one after it.
    pub queued: Vec<String>,
    pub ask: Option<AskState>,
    /// r11-input: further pending questions (the bridge keeps every one
    /// waiting), the card's confirm-row focus, a parked clarify, and the
    /// arrival counter.
    pub more_asks: Vec<AskState>,
    pub card_confirm: bool,
    pub clarify_parked: bool,
    pub ask_seq: u64,
    pub last_error: Option<String>,
    /// Last ACP usage update: (used, size) tokens.
    pub usage: Option<(u64, u64)>,
    /// The session's model option (current + offered values).
    pub model: Option<ModelInfo>,
    /// The queue stopped after a turn that did not end cleanly; only Enter
    /// on an empty box (resume) or Ctrl-C (discard) moves it again.
    pub queue_held: bool,
    /// While on the one-shot path: the first send at or after this instant
    /// tries ACP again (Ctrl-G sets it to now).
    pub acp_retry_at: Option<Instant>,
    /// Consecutive fallbacks since the last ready connection.
    pub acp_failures: u32,
    /// The agent's todo list; each ACP plan update replaces it.
    pub plan: Vec<super::PlanEntry>,
    /// The cache badge of `base` when it was taken (cleared once a live
    /// read shows the same history).
    pub base_cache: crate::model::CacheBadge,
    /// Finished turns the user has seen at the bottom of the box.
    pub read_turns: usize,
}

impl TurnThread {
    pub fn running(&self) -> bool {
        self.turns.last().is_some_and(|t| !t.done)
    }

    /// The running turn, when it runs over ACP.
    pub fn running_acp(&self) -> Option<&Turn> {
        self.turns.last().filter(|t| !t.done && t.acp)
    }

    /// Queued messages wait for Enter (resume) or Ctrl-C (discard).
    pub fn queue_paused(&self) -> bool {
        self.queue_held && !self.queued.is_empty()
    }
}

/// How long a thread stays on the one-shot path after its `n`th fallback in
/// a row before the next send tries ACP again.
pub fn acp_retry_delay(n: u32) -> Duration {
    Duration::from_secs(match n {
        0 | 1 => 60,
        2 => 300,
        _ => 900,
    })
}

#[derive(Debug, Clone, Default)]
pub struct ComposeState {
    pub target: Option<ComposeTarget>,
    pub input: Editor,
    pub threads: Vec<TurnThread>,
    next_id: u64,
    /// Lines scrolled up from the newest.
    pub scroll: u16,
    /// Talk over a long-lived `hermes acp` (the interactive app turns this
    /// on; off, every turn is the one-shot `--turn`).
    pub acp: bool,
    /// Sent prompts, oldest first; ↑ on an empty input walks back.
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    /// Ctrl-O: show tool output in full.
    pub expand_tools: bool,
    /// Ctrl-F: each turn as its prompt, one line per tool and the answer.
    pub focus_view: bool,
    pub popup_sel: usize,
    /// r11: the popup cursor was moved since the last edit (Space takes it).
    pub popup_moved: bool,
    /// Esc on the slash popup hides it until the command token changes.
    pub popup_hidden: Option<String>,
    /// Last command list seen per (connection, profile), for boxes whose
    /// session has not connected yet.
    pub commands_cache: HashMap<(String, String), Vec<SlashCommand>>,
    /// r11: lists fetched without a session, and their requests.
    pub slash: super::SlashState,
    /// Ctrl-T transcript pager, while open.
    pub pager: Option<PagerState>,
    /// Ctrl-P model picker, while open.
    pub model_picker: Option<ModelPicker>,
    /// Ctrl-L: the plan tray shows every entry, not one line.
    pub plan_open: bool,
    /// Effects produced while applying events, dispatched on the next tick.
    pub(super) pending: Vec<Effect>,
    /// Badges, unread tracking, notifications and the key sheet.
    pub attn: super::AttentionState,
    /// Pasted images, each shown in the text as its `[画像 N]` chip.
    pub images: Vec<ImageAttachment>,
    /// Number for the next chip; restarts when the attachments are sent.
    pub image_seq: usize,
    /// Reads the clipboard image (Ctrl-V). `None`: unavailable (tests).
    pub image_reader: Option<ImageReader>,
    /// Ctrl-R incremental history search, while open.
    pub search: Option<HistorySearch>,
    /// How the running status line animates (the interactive app sets it
    /// from config and the terminal).
    pub anim: crate::activity::AnimStyle,
    /// `@file` listings per (connection, cwd), fetched once per box session.
    pub files: HashMap<(String, String), FileList>,
    /// Esc on the file popup hides it until the `@token` changes.
    pub files_hidden: Option<(usize, String)>,
    /// Undo/redo, paste pills and bursts, stashed drafts, Ctrl-X chord.
    pub edit: super::compose_edit::ComposeEdit,
    /// The last key read from the terminal while in the box (the event
    /// loop's timestamp; tests' plain `handle_key` leaves it unset).
    pub last_key_at: Option<Instant>,
    /// The conversation area as last drawn: (rows in all, rows shown).
    rendered: std::cell::Cell<(usize, usize)>,
    /// Total rows when the current `scroll` was written (the view keeps
    /// that position while rows arrive below).
    scroll_anchor: std::cell::Cell<Option<usize>>,
    /// Total rows when the user left the bottom (the "new rows" counter).
    scroll_since: std::cell::Cell<Option<usize>>,
    /// Where each block of the conversation started, as last drawn.
    marks: std::cell::RefCell<Vec<(RowKey, usize)>>,
    /// Layout signature of the last draw (width, expansion, markdown):
    /// anything that changes row counts without new content.
    rendered_width: std::cell::Cell<usize>,
    /// Scrolled up: the block (and row within it) at the top of the view,
    /// so a rewrap or Ctrl-O keeps the same content on screen.
    content_anchor: std::cell::RefCell<Option<(RowKey, usize)>>,
    /// Scrolled up: every block's rows when the user left the bottom and
    /// the layout then, for counting only rows that really arrived.
    since_mark: std::cell::RefCell<Option<SinceSnapshot>>,
    /// Correction from the row-count model to the content anchor.
    back_adjust: std::cell::Cell<i64>,
    /// Round 10: the recovery view (`Ctrl-X R`) and its reconciliations.
    pub recovery: super::RecoveryState,
    /// Round 10: the turn verification panel (`Ctrl-X T`).
    pub verify: super::VerifyState,
}

/// Every block's rows and the layout signature when the user left the bottom.
type SinceSnapshot = (Vec<(RowKey, usize)>, usize);

/// Identity of one block of the box's conversation, stable across rewraps
/// and Ctrl-O (row counts are not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKey {
    Head,
    Badge,
    Base(usize),
    Unread,
    Prompt(usize),
    Cell(usize, usize),
    Tail(usize),
    Empty,
}

fn mark_start(marks: &[(RowKey, usize)], key: &RowKey) -> Option<usize> {
    marks.iter().find(|(k, _)| k == key).map(|(_, s)| *s)
}

/// Each block with its row count.
fn block_rows(marks: &[(RowKey, usize)], total: usize) -> Vec<(RowKey, usize)> {
    marks
        .iter()
        .enumerate()
        .map(|(i, (k, start))| {
            let end = marks.get(i + 1).map_or(total, |(_, s)| *s);
            (k.clone(), end.saturating_sub(*start))
        })
        .collect()
}

/// Keys typed this soon before a question appears count as type-ahead.
pub const ASK_TYPEAHEAD: Duration = Duration::from_secs(1);
/// How long keys are dropped after a question interrupts typing.
pub const ASK_PAUSE: Duration = Duration::from_millis(500);
/// PgUp/PgDn before the conversation was ever drawn.
const FALLBACK_PAGE: u16 = 10;

impl ComposeState {
    /// The renderer reports the conversation area each frame: `total` rows
    /// in all, `height` rows visible. Returns the first row to show. At the
    /// bottom the view follows new rows; scrolled up, it stays on the rows
    /// the user was reading.
    pub fn note_rendered(&self, total: usize, height: usize) -> usize {
        self.rendered.set((total, height));
        let max = total.saturating_sub(height);
        if self.scroll == 0 {
            self.scroll_anchor.set(None);
            self.scroll_since.set(None);
            return max;
        }
        let anchor = self.scroll_anchor.get().unwrap_or(total).min(total);
        self.scroll_anchor.set(Some(anchor));
        let since = self.scroll_since.get().unwrap_or(anchor).min(total);
        self.scroll_since.set(Some(since));
        let offset = (i64::from(self.scroll) + (total - anchor) as i64 + self.back_adjust.get())
            .max(0) as usize;
        max - offset.min(max)
    }

    /// [`Self::note_rendered`] with each block's first row: scrolled up,
    /// the view stays on the same block (by identity) whatever its rows
    /// became, and only blocks that arrived count as new.
    pub fn note_rendered_marks(
        &self,
        total: usize,
        height: usize,
        width: usize,
        marks: Vec<(RowKey, usize)>,
    ) -> usize {
        self.marks.replace(marks);
        self.rendered_width.set(width);
        let row_top = self.note_rendered(total, height);
        if self.scroll == 0 {
            self.content_anchor.replace(None);
            self.since_mark.replace(None);
            self.back_adjust.set(0);
            return row_top;
        }
        let marks = self.marks.borrow();
        if self.since_mark.borrow().is_none() {
            self.since_mark
                .replace(Self::last_block(&marks, total, width));
        }
        let max = total.saturating_sub(height);
        let anchored = self.content_anchor.borrow().clone();
        if let Some((key, off)) = anchored
            && let Some(start) = mark_start(&marks, &key)
        {
            let top = (start + off).min(max);
            let delta = (max - top) as i64 - (max - row_top) as i64;
            self.back_adjust.set(self.back_adjust.get() + delta);
            return top;
        }
        let at = marks.iter().rev().find(|(_, s)| *s <= row_top);
        self.content_anchor
            .replace(at.map(|(k, s)| (k.clone(), row_top - s)));
        row_top
    }

    /// The block marks of the last frame (tests and jumps). // r11-render
    pub fn rendered_marks(&self) -> Vec<(RowKey, usize)> {
        self.marks.borrow().clone()
    }

    fn last_block(marks: &[(RowKey, usize)], total: usize, layout: usize) -> Option<SinceSnapshot> {
        (!marks.is_empty()).then(|| (block_rows(marks, total), layout))
    }

    /// Scrolls so the block `key` is the top row; false when it was not
    /// drawn (or already fits on the last page).
    pub fn jump_to_row_key(&mut self, key: &RowKey) -> bool {
        let (total, height) = self.rendered.get();
        let marks = self.marks.borrow().clone();
        let Some(start) = mark_start(&marks, key) else {
            return false;
        };
        let max = total.saturating_sub(height);
        if start >= max {
            return true;
        }
        if self.scroll == 0 {
            self.scroll_since.set(Some(total));
            self.since_mark
                .replace(Self::last_block(&marks, total, self.rendered_width.get()));
        }
        self.scroll = u16::try_from(max - start).unwrap_or(u16::MAX).max(1);
        self.scroll_anchor.set(Some(total));
        self.back_adjust.set(0);
        self.content_anchor.replace(Some((key.clone(), 0)));
        true
    }

    /// Rows that arrived below since the user scrolled up (0 at the bottom).
    pub fn new_rows(&self) -> usize {
        if self.scroll == 0 {
            return 0;
        }
        let (total, _) = self.rendered.get();
        if let Some((then, layout_then)) = self.since_mark.borrow().as_ref()
            && !self.marks.borrow().is_empty()
        {
            // Blocks that did not exist count whole; growth of known ones
            // (a streaming reply) only while nothing was rewrapped.
            let same = *layout_then == self.rendered_width.get();
            return block_rows(&self.marks.borrow(), total)
                .iter()
                .map(|(key, rows)| match then.iter().find(|(k, _)| k == key) {
                    None => *rows,
                    Some((_, before)) if same => rows.saturating_sub(*before),
                    Some(_) => 0,
                })
                .sum();
        }
        self.scroll_since
            .get()
            .map_or(0, |since| total.saturating_sub(since))
    }

    /// One page: the visible rows minus two of overlap.
    pub fn scroll_page(&self) -> u16 {
        match self.rendered.get() {
            (_, 0) => FALLBACK_PAGE,
            (_, h) => u16::try_from(h.saturating_sub(2).max(1)).unwrap_or(u16::MAX),
        }
    }

    /// Scrolls `up` rows (negative: down), clamped to what was last drawn;
    /// rows that arrived while scrolled are folded in first so the move
    /// starts from what is on screen.
    pub fn scroll_by(&mut self, up: i64) {
        let (total, height) = self.rendered.get();
        let anchor = self.scroll_anchor.get().unwrap_or(total).min(total);
        let mut now = i64::from(self.scroll);
        if self.scroll > 0 {
            now = (now + (total - anchor) as i64 + self.back_adjust.get()).max(0);
        }
        let mut next = (now + up).max(0);
        if height > 0 {
            next = next.min(total.saturating_sub(height) as i64);
        }
        if self.scroll == 0 && next > 0 {
            self.scroll_since.set(Some(total));
            self.since_mark.replace(Self::last_block(
                &self.marks.borrow(),
                total,
                self.rendered_width.get(),
            ));
        }
        self.scroll = u16::try_from(next).unwrap_or(u16::MAX);
        self.scroll_anchor.set((self.scroll > 0).then_some(total));
        self.back_adjust.set(0);
        self.content_anchor.replace(None);
        if self.scroll == 0 {
            self.scroll_since.set(None);
            self.since_mark.replace(None);
        }
    }
}

/// Reads the clipboard image as PNG bytes, or a short message.
pub type ImageReader = fn() -> Result<Vec<u8>, String>;

/// Messaging platforms answer through their gateway; a CLI turn on the same
/// session would make it answer twice.
pub fn gateway_owned(source: &str) -> bool {
    matches!(
        source,
        "mattermost" | "discord" | "slack" | "telegram" | "line" | "whatsapp" | "signal" | "matrix"
    )
}

/// A status that means some other process is writing to the session now.
pub(super) fn busy_status(status: Option<&str>) -> bool {
    matches!(status, Some("working" | "needs-input" | "background"))
}

/// `12s`, `1m 05s`, `1h 02m 03s`.
pub fn format_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m {:02}s", s / 3600, s % 3600 / 60, s % 60),
    }
}

/// The command token under the caret: the whole input while it is one
/// `/word` with no whitespace yet (the caret is always at the end).
pub fn slash_token(input: &str) -> Option<&str> {
    (input.starts_with('/') && !input.contains(char::is_whitespace)).then_some(input)
}

/// Candidates for `query` (without the slash): exact, then prefix, then
/// fuzzy subsequence matches, each in the session's own order, with skills
/// after built-ins of the same rank.
pub fn rank_commands<'a>(commands: &'a [SlashCommand], query: &str) -> Vec<&'a SlashCommand> {
    let q = query.to_lowercase();
    let subsequence = |name: &str| {
        let mut chars = name.chars();
        q.chars().all(|c| chars.any(|n| n == c))
    };
    let mut ranked: Vec<(u8, &SlashCommand)> = commands
        .iter()
        .filter_map(|c| {
            let name = c.name.to_lowercase();
            if name == q {
                Some((0, c))
            } else if name.starts_with(&q) {
                Some((1, c))
            } else if subsequence(&name) {
                Some((2, c))
            } else {
                None
            }
        })
        .collect();
    ranked.sort_by_key(|(rank, c)| (*rank, c.src == CommandSrc::Skill));
    ranked.into_iter().map(|(_, c)| c).collect()
}

/// Rows the slash popup shows at most, when the screen has room.
pub const POPUP_MAX_ROWS: usize = 12;
/// Rows it keeps on a short screen (80x24), room permitting.
pub const POPUP_MIN_ROWS: usize = 8;

/// Popup rows for a conversation area with `avail` inner rows: up to
/// [`POPUP_MAX_ROWS`] while a few lines of the conversation stay visible,
/// never fewer than [`POPUP_MIN_ROWS`] unless the area itself is smaller.
pub fn popup_rows(avail: usize) -> usize {
    // The popup's border (2) plus 4 conversation lines left above it.
    avail
        .saturating_sub(6)
        .clamp(POPUP_MIN_ROWS, POPUP_MAX_ROWS)
        .min(avail.saturating_sub(2))
}

/// First row of a `rows`-tall window over `total` items that keeps `sel`
/// visible (it scrolls only once the cursor leaves the first page).
pub fn popup_window(sel: usize, total: usize, rows: usize) -> usize {
    if rows == 0 || total <= rows {
        0
    } else {
        sel.saturating_sub(rows - 1).min(total - rows)
    }
}

/// An absolute literal path the bridge would accept as a cwd; anything else
/// is left out rather than risk refusing the whole session.
pub(super) fn literal_abs_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 4096
        && !path
            .chars()
            .any(|c| c.is_control() || matches!(c, '$' | '`' | '~'))
        && !path.split('/').any(|p| p == "." || p == "..")
}

impl App {
    pub(super) fn open_compose_on_selected(&mut self) -> Vec<Effect> {
        let Some(row) = self.visible_rows().get(self.selected).map(|r| (*r).clone()) else {
            return Vec::new();
        };
        if gateway_owned(&row.source) {
            self.status = StatusMessage::Error(format!(
                "{} のセッションは gateway が返答します。そちら (または hsm) で返信してください",
                row.source
            ));
            return Vec::new();
        }
        self.open_compose(ComposeTarget::Owner(row.owner_key()));
        Vec::new()
    }

    pub(super) fn open_compose(&mut self, target: ComposeTarget) {
        if self.compose.target.as_ref() != Some(&target) {
            self.note_box_left();
            self.switch_draft(&target);
        }
        self.compose.search = None;
        self.alerts_note_visit(&target); // r12-attn
        self.compose.target = Some(target);
        self.request_slash_commands();
        self.compose.scroll = 0;
        self.compose.history_pos = None;
        self.mode = Mode::Compose;
        self.compose.attn.keys_open = false;
        self.mark_compose_seen();
        self.freeze_unread_mark();
        self.status = StatusMessage::Info(self.compose_open_hint());
        self.conn_prewarm_on_open(); // r11-conn
        self.look_on_box_open(); // r12-look
    }

    pub fn compose_thread(&self) -> Option<&TurnThread> {
        let id = self.compose_thread_id()?;
        self.compose.threads.iter().find(|t| t.id == id)
    }

    pub(super) fn compose_thread_id(&self) -> Option<u64> {
        match self.compose.target.as_ref()? {
            ComposeTarget::Thread(id) => Some(*id),
            ComposeTarget::Owner(owner) => self
                .compose
                .threads
                .iter()
                .find(|t| t.owner.as_ref() == Some(owner))
                .map(|t| t.id),
            ComposeTarget::Draft(_) => None,
        }
    }

    pub(super) fn thread_mut(&mut self, id: u64) -> Option<&mut TurnThread> {
        self.compose.threads.iter_mut().find(|t| t.id == id)
    }

    /// Messages to draw under pending turns: the snapshot taken at send time,
    /// else the current preview when it belongs to the target.
    pub fn compose_messages(&self) -> Vec<PreviewMessage> {
        if let Some(t) = self.compose_thread()
            && (!t.turns.is_empty() || !t.base.is_empty())
        {
            return t.base.clone();
        }
        let owner = match self.compose.target.as_ref() {
            Some(ComposeTarget::Owner(o)) => Some(o),
            _ => None,
        };
        match (&self.preview, owner) {
            (Some(p), Some(o)) if &p.owner == o => p.messages.clone(),
            _ => Vec::new(),
        }
    }

    /// The slash commands for the box's session: its own list, else the last
    /// list seen for the same profile. `None` until any has arrived.
    pub fn compose_commands(&self) -> Option<&[SlashCommand]> {
        if let Some(c) = self.compose_thread().and_then(|t| t.commands.as_deref()) {
            return Some(c);
        }
        let key = match self.compose.target.as_ref()? {
            ComposeTarget::Owner(o) => (o.connection_id.clone(), o.profile.clone()),
            ComposeTarget::Draft(d) => (d.connection_id.clone(), d.profile.clone()),
            ComposeTarget::Thread(_) => {
                let t = self.compose_thread()?;
                (t.connection_id.clone(), t.profile.clone())
            }
        };
        if let Some(c) = self.compose.commands_cache.get(&key) {
            return Some(c);
        }
        self.slash_known().map(|k| k.items.as_slice())
    }

    /// The slash popup, when it shows: (`None` while the list is loading, or
    /// every ranked candidate; the view shows a window around the cursor).
    pub fn compose_popup(&self) -> Option<Option<Vec<&SlashCommand>>> {
        if !self.compose.acp || self.mode != Mode::Compose || self.compose_ask().is_some() {
            return None;
        }
        let token = slash_token(self.compose.input.as_str())?;
        if self.compose.popup_hidden.as_deref() == Some(token) {
            return None;
        }
        Some(self.compose_commands().map(|cmds| {
            super::slash_app::group_candidates(
                rank_commands(cmds, &token[1..]),
                token.len() == 1,
                &self.compose.history,
            )
        }))
    }

    pub fn compose_ask(&self) -> Option<&AskState> {
        // r11-input: a parked clarify leaves the input box usable.
        self.compose_thread().and_then(|t| {
            t.ask
                .as_ref()
                .filter(|a| !(t.clarify_parked && a.kind == AskKind::Clarify))
        })
    }

    pub(super) fn handle_compose_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if self.compose.pager.is_some() {
            return self.handle_pager_key(key);
        }
        if self.compose.model_picker.is_some() {
            return self.handle_model_picker_key(key);
        }
        if (self.compose.attn.keys_open || self.compose_ask().is_none())
            && self.compose_sheet_key(key)
        {
            return Vec::new();
        }
        if self.compose_ask().is_some() {
            // r11-input: the card's own keys first.
            if let Some(effects) = self.card_key(key) {
                return effects;
            }
            return self.handle_ask_key(key);
        }
        if self.compose.search.is_some() {
            return self.handle_search_key(key);
        }
        if let Some(effects) = self.handle_file_popup_key(key) {
            return effects;
        }
        if let Some(popup) = self.compose_popup() {
            let names: Vec<String> = popup
                .unwrap_or_default()
                .into_iter()
                .map(|c| c.name.clone())
                .collect();
            let n = names.len();
            match key {
                KeyCode::Up if n > 0 => {
                    self.compose.popup_sel = (self.compose.popup_sel + n - 1) % n;
                    self.compose.popup_moved = true;
                    return Vec::new();
                }
                KeyCode::Down if n > 0 => {
                    self.compose.popup_sel = (self.compose.popup_sel + 1) % n;
                    self.compose.popup_moved = true;
                    return Vec::new();
                }
                KeyCode::PageUp | KeyCode::PageDown if n > 0 => {
                    self.compose.popup_sel =
                        super::compose_input::page_step(self.compose.popup_sel, n, key);
                    self.compose.popup_moved = true;
                    return Vec::new();
                }
                // r11 item 4: Space accepts only a clear choice (Desktop rule).
                KeyCode::Char(' ') => {
                    let query = self.compose.input.as_str()[1..].to_string();
                    if let Some(i) = super::slash_app::space_pick(
                        &names,
                        &query,
                        self.compose.popup_sel,
                        self.compose.popup_moved,
                    ) {
                        self.compose.popup_sel = i;
                        self.complete_command(&names);
                        return Vec::new();
                    }
                }
                KeyCode::Tab if n > 0 => {
                    self.complete_command(&names);
                    return Vec::new();
                }
                KeyCode::Enter if n > 0 => {
                    let chosen = &names[self.compose.popup_sel.min(n - 1)];
                    if self.compose.input.as_str() != format!("/{chosen}") {
                        self.complete_command(&names);
                        return Vec::new();
                    }
                }
                KeyCode::Esc => {
                    self.compose.popup_hidden = Some(self.compose.input.to_string());
                    return Vec::new();
                }
                _ => {}
            }
        }
        if self.pill_key(key) {
            return Vec::new();
        }
        match key {
            KeyCode::Esc => {
                self.note_box_left();
                self.mode = Mode::Normal;
                self.status = if self.compose_thread().is_some_and(TurnThread::running) {
                    StatusMessage::Info(
                        "バックグラウンドで応答中: 一覧で i を押すと戻れます".into(),
                    )
                } else {
                    StatusMessage::None
                };
                Vec::new()
            }
            KeyCode::Enter => self.send_compose(),
            KeyCode::Tab if self.compose.acp => {
                if self.compose_thread().is_some_and(TurnThread::running) {
                    self.queue_compose();
                } else if !self.compose.input.is_empty() {
                    self.status =
                        StatusMessage::Info("Tab は応答中の予約用です。送信は Enter".into());
                }
                Vec::new()
            }
            KeyCode::Backspace => {
                self.compose.input.backspace();
                self.input_changed();
                Vec::new()
            }
            KeyCode::Delete => {
                self.compose.input.delete();
                self.input_changed();
                Vec::new()
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => {
                let input = &mut self.compose.input;
                match key {
                    KeyCode::Left => input.left(),
                    KeyCode::Right => input.right(),
                    KeyCode::Home => input.home(),
                    _ => input.end(),
                }
                if key == KeyCode::End {
                    // `↓ 新着 N 行 · End で最新`.
                    self.compose.scroll_by(i64::MIN / 2);
                }
                self.input_changed();
                Vec::new()
            }
            // Recall only from an empty box (or while already recalling);
            // otherwise the arrows move between the box's lines.
            KeyCode::Up => {
                // r11-input: Up on an empty box edits the newest 予約.
                if self.compose.history_pos.is_none()
                    && self.compose.input.is_empty()
                    && self.open_newest_queue_edit()
                {
                    return Vec::new();
                }
                if self.compose.history_pos.is_some() || self.compose.input.is_empty() {
                    self.history_step(true);
                } else {
                    self.compose.input.up();
                }
                Vec::new()
            }
            KeyCode::Down => {
                if self.compose.history_pos.is_some() {
                    self.history_step(false);
                } else {
                    self.compose.input.down();
                }
                Vec::new()
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                let page = i64::from(self.compose.scroll_page());
                self.compose
                    .scroll_by(if key == KeyCode::PageUp { page } else { -page });
                Vec::new()
            }
            KeyCode::Char(c) => {
                self.compose.input.insert_char(c);
                self.input_changed();
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn input_changed(&mut self) {
        self.compose.popup_sel = 0;
        self.compose.popup_moved = false;
        self.compose.history_pos = None;
        if self.compose.popup_hidden.as_deref() != slash_token(self.compose.input.as_str()) {
            self.compose.popup_hidden = None;
        }
        self.request_files_if_needed();
        if slash_token(self.compose.input.as_str()).is_some() {
            self.request_slash_commands();
        }
        self.record_edit();
    }

    fn complete_command(&mut self, names: &[String]) {
        let chosen = &names[self.compose.popup_sel.min(names.len() - 1)];
        self.compose.input.set(&format!("/{chosen} "));
        self.compose.popup_sel = 0;
    }

    /// ↑ recalls older prompts while the input is empty (or already showing
    /// a recalled one); ↓ walks forward and back to an empty input.
    fn history_step(&mut self, back: bool) {
        let len = self.compose.history.len();
        let pos = match (self.compose.history_pos, back) {
            (None, true) if self.compose.input.is_empty() && len > 0 => Some(len - 1),
            (Some(p), true) => Some(p.saturating_sub(1)),
            (Some(p), false) if p + 1 < len => Some(p + 1),
            (Some(_), false) => {
                self.compose.history_pos = None;
                self.compose.input.clear();
                return;
            }
            _ => return,
        };
        self.compose.history_pos = pos;
        if let Some(p) = pos {
            let recalled = self.compose.history[p].clone();
            self.compose.input.set(&recalled);
        }
    }

    /// Shift+Enter / Alt+Enter / Ctrl-J (routed by cli.rs, which owns modifiers).
    pub fn compose_newline(&mut self) {
        if self.mode != Mode::Compose {
            return;
        }
        if let Some(id) = self.compose_thread_id()
            && let Some(edit) = self
                .thread_mut(id)
                .and_then(|t| t.ask.as_mut())
                .and_then(|a| a.editing.as_mut())
        {
            edit.push('\n');
            return;
        }
        if self.compose_ask().is_none() && self.compose.search.is_none() {
            self.compose.input.insert_char('\n');
            self.input_changed();
        }
    }

    /// Wheel or Ctrl-↑/↓ over the conversation: `up` rows (negative:
    /// down), clamped like PgUp/PgDn.
    pub fn compose_scroll_lines(&mut self, up: i64) {
        self.compose.scroll_by(up);
    }

    /// For Ctrl-C in the box: an unsent draft is cleared as one undo step
    /// (Ctrl-Z brings it back). `false` when not in the box or the box is
    /// already empty (nothing was done).
    pub fn compose_clear_draft(&mut self) -> bool {
        if self.mode != Mode::Compose
            || self.compose_ask().is_some()
            || self.compose.input.is_empty()
            || self.compose.search.is_some()
            || self.compose.pager.is_some()
            || self.compose.model_picker.is_some()
        {
            return false;
        }
        self.compose.edit.chord = false;
        self.record_edit();
        self.compose.input.clear();
        self.input_changed();
        self.status = StatusMessage::Info("入力を消しました (Ctrl-Z で戻せます)".into());
        true
    }

    /// Ctrl-O: expand or collapse every tool output.
    pub fn toggle_tool_output(&mut self) {
        self.compose.expand_tools = !self.compose.expand_tools;
    }

    /// Ctrl-C in the box: interrupt the reply on screen. `None` when there
    /// is nothing to interrupt (Ctrl-C then quits as everywhere else).
    pub fn compose_cancel(&mut self) -> Option<Vec<Effect>> {
        if self.mode != Mode::Compose {
            return None;
        }
        self.compose.edit.chord = false;
        if let Some(effects) = self.clear_queue() {
            return Some(effects);
        }
        let t = self.compose_thread()?;
        t.running_acp()?;
        if !matches!(t.acp, AcpConn::Connecting | AcpConn::Ready) {
            return None;
        }
        let (id, epoch) = (t.id, t.epoch);
        self.status = StatusMessage::Info("中断しています…".into());
        Some(vec![Effect::AcpSend(id, epoch, json!({"op": "cancel"}))])
    }

    /// Ctrl-G: forget the fallback backoff so the next send connects over
    /// ACP again. Sends nothing by itself.
    pub fn compose_reconnect(&mut self) {
        let Some(id) = self.compose_thread_id() else {
            self.status = StatusMessage::Info("まだ接続していません (送信すると接続します)".into());
            return;
        };
        let Some(t) = self.thread_mut(id) else {
            return;
        };
        let status = match t.acp {
            AcpConn::OneShot => {
                t.acp_failures = 0;
                t.acp_retry_at = Some(Instant::now());
                "次の送信で接続し直します"
            }
            AcpConn::Dead | AcpConn::None => "次の送信で接続し直します",
            AcpConn::Connecting => "接続中です",
            AcpConn::Ready => "接続しています (つなぎ直す必要はありません)",
        };
        self.status = StatusMessage::Info(status.into());
    }

    pub(super) fn new_thread(&mut self, connection_id: &str, profile: &str) -> u64 {
        // r11-conn: pub(super)
        self.compose.next_id += 1;
        let id = self.compose.next_id;
        self.compose.threads.push(TurnThread {
            id,
            connection_id: connection_id.into(),
            profile: profile.into(),
            owner: None,
            resume_id: None,
            cwd: None,
            base: Vec::new(),
            turns: Vec::new(),
            acp: AcpConn::None,
            epoch: 0,
            commands: None,
            title: None,
            queued: Vec::new(),
            ask: None,
            more_asks: Vec::new(), // r11-input
            card_confirm: false,
            clarify_parked: false,
            ask_seq: 0,
            last_error: None,
            usage: None,
            model: None,
            queue_held: false,
            acp_retry_at: None,
            acp_failures: 0,
            plan: Vec::new(),
            base_cache: crate::model::CacheBadge::None,
            read_turns: 0,
        });
        id
    }

    /// The thread the box's target sends to, created on first use; `None`
    /// (with a status) when the send is refused.
    pub(super) fn target_thread(&mut self) -> Option<u64> {
        // r11-conn: pub(super)
        let target = self.compose.target.clone()?;
        Some(match &target {
            ComposeTarget::Thread(id) => *id,
            ComposeTarget::Draft(scope) => {
                let id = self.new_thread(&scope.connection_id, &scope.profile);
                if let Some(t) = self.compose.threads.last_mut() {
                    t.cwd = Some(scope.cwd.clone());
                }
                self.compose.target = Some(ComposeTarget::Thread(id));
                id
            }
            ComposeTarget::Owner(owner) => {
                let row = self
                    .sessions
                    .iter()
                    .find(|r| r.owner_key() == *owner)
                    .cloned();
                if row
                    .as_ref()
                    .is_some_and(|r| busy_status(r.runtime_status.as_deref()))
                {
                    self.status = StatusMessage::Error(
                        "このセッションは別の場所で実行中です。終わってから送ってください".into(),
                    );
                    return None;
                }
                match self
                    .compose
                    .threads
                    .iter()
                    .find(|t| t.owner.as_ref() == Some(owner))
                {
                    Some(t) => t.id,
                    None => {
                        let id = self.new_thread(&owner.connection_id, &owner.profile);
                        let (tip, cwd) = match row {
                            Some(r) => (r.tip_id, r.cwd),
                            None => (String::new(), String::new()),
                        };
                        let tip = if tip.is_empty() {
                            owner.id.clone()
                        } else {
                            tip
                        };
                        let t = self.compose.threads.last_mut().expect("just pushed");
                        t.owner = Some(owner.clone());
                        t.resume_id = Some(tip);
                        // Only the ACP open uses it next to resume_id.
                        t.cwd = literal_abs_path(&cwd).then_some(cwd);
                        id
                    }
                }
            }
        })
    }

    pub(super) fn send_compose(&mut self) -> Vec<Effect> {
        if self.look_refuses_send() {
            return Vec::new(); // r12-look: read-only host
        }
        // r11-input: plain text answers a parked clarify.
        if let Some(effects) = self.answer_parked_with_input() {
            return effects;
        }
        // r11-conn: while 直して送る waits for the edit, Enter confirms first.
        if let Some(effects) = self.conn_rewind_enter() {
            return effects;
        }
        let text = self.compose.input.to_string();
        // r13-btw: `/btw` asks in a fork; other sends wait while one runs.
        if let Some(effects) = self.btw_send(&text) {
            return effects;
        }
        if text.trim().is_empty() {
            return self.resume_held_queue();
        }
        // Refused commands are checked here too, on the expanded text.
        let Some(text) = self.checked_outgoing(&text, 0) else {
            return Vec::new();
        };
        let Some(id) = self.target_thread() else {
            return Vec::new();
        };
        if self
            .compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .is_some_and(TurnThread::running)
        {
            self.status = StatusMessage::Error(if self.compose.acp {
                "応答中です。終わってから送ってください (Tab で予約 · Ctrl-S で割り込み)".into()
            } else {
                "応答中です。終わってから送ってください".into()
            });
            return Vec::new();
        }
        let images = self.images_in_text(&text);
        let mut effects = self.start_turn_on(id, text.clone());
        if !images.is_empty() {
            self.attach_images(&mut effects, images);
        }
        if !effects.is_empty() {
            if self.compose.history.last() != Some(&text) {
                self.compose.history.push(text);
            }
            self.compose.history_pos = None;
            self.compose.input.clear();
            self.reset_edit();
            self.compose.scroll = 0;
            self.status =
                StatusMessage::Info("送信しました: Esc で一覧へ戻っても応答は続きます".into());
        }
        effects
    }

    /// Enter on an empty box while the queue is held: the next queued entry
    /// goes out through the same checks as a typed send (busy elsewhere,
    /// running, refused). It stays queued when one of them stops it.
    fn resume_held_queue(&mut self) -> Vec<Effect> {
        let Some(id) = self.compose_thread_id() else {
            return Vec::new();
        };
        let Some(t) = self.thread_mut(id) else {
            return Vec::new();
        };
        if !t.queue_paused() {
            return Vec::new();
        }
        if t.running() {
            self.status = StatusMessage::Error("応答中です。終わってから再開してください".into());
            return Vec::new();
        }
        if self.target_thread() != Some(id) {
            return Vec::new();
        }
        let Some(t) = self.thread_mut(id) else {
            return Vec::new();
        };
        let mut refused = None;
        let mut next = None;
        while !t.queued.is_empty() {
            let text = t.queued.remove(0);
            match refused_command(&text) {
                Some(name) => refused = Some(name),
                None => {
                    next = Some(text);
                    break;
                }
            }
        }
        if let Some(name) = refused {
            self.status = refusal_status(name);
        }
        let Some(text) = next else {
            return Vec::new();
        };
        let effects = self.start_turn_on(id, text.clone());
        let Some(t) = self.thread_mut(id) else {
            return effects;
        };
        if effects.is_empty() {
            t.queued.insert(0, text);
            return effects;
        }
        t.queue_held = false;
        if refused.is_none() {
            self.status = StatusMessage::Info("保留していた予約を再開しました".into());
        }
        effects
    }

    /// Tab while a reply runs: keep the text to send right after it.
    pub(super) fn queue_compose(&mut self) {
        let text = self.compose.input.to_string();
        if text.trim().is_empty() || self.look_refuses_send() || self.btw_refuses_queue() {
            return; // r12-look: read-only host; r13-btw: never queued
        }
        let Some(text) = self.checked_outgoing(&text, 0) else {
            return;
        };
        if !self.images_in_text(&text).is_empty() {
            self.status = StatusMessage::Error(
                "画像付きは予約できません: 応答が終わってから送ってください".into(),
            );
            return;
        }
        let Some(id) = self.compose_thread_id() else {
            return;
        };
        let Some(t) = self.thread_mut(id) else {
            return;
        };
        if t.queued.is_empty() {
            t.queue_held = false;
        }
        t.queued.push(text.clone());
        let n = t.queued.len();
        if self.compose.history.last() != Some(&text) {
            self.compose.history.push(text);
        }
        self.compose.input.clear();
        self.reset_edit();
        self.compose.history_pos = None;
        self.status = StatusMessage::Info(format!("予約 {n} 件"));
    }

    /// Starts one turn on thread `id`: over its ACP session (spawning or
    /// respawning it as needed) or, after a fallback, the one-shot path.
    pub(super) fn start_turn_on(&mut self, id: u64, text: String) -> Vec<Effect> {
        if self.thread_read_only(id) {
            let conn = self
                .compose
                .threads
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.connection_id.clone())
                .unwrap_or_default();
            self.status = StatusMessage::Error(self.read_only_text(&conn)); // r12-look
            return Vec::new();
        }
        let messages = self.compose_messages();
        let base_cache = self.compose_preview_badge();
        let config_path = self.config_path.clone();
        let acp_enabled = self.compose.acp;
        let Some(t) = self.compose.threads.iter_mut().find(|t| t.id == id) else {
            return Vec::new();
        };
        if t.turns.is_empty() {
            t.base = messages;
            t.base_cache = base_cache;
        }
        let mut request = json!({
            "op": "turn",
            "connection_id": t.connection_id,
            "profile": t.profile,
            "prompt": text,
        });
        match (&t.resume_id, &t.cwd) {
            (Some(resume), _) => request["resume_id"] = json!(resume),
            (None, Some(cwd)) => request["cwd"] = json!(cwd),
            (None, None) => return Vec::new(),
        }
        if let Some(path) = &config_path {
            request["config_path"] = json!(path);
        }
        let retry_due =
            t.acp == AcpConn::OneShot && t.acp_retry_at.is_some_and(|at| Instant::now() >= at);
        if !acp_enabled || (t.acp == AcpConn::OneShot && !retry_due) {
            t.turns.push(Turn {
                prompt: text,
                ..Default::default()
            });
            return vec![Effect::StartTurn(id, request)];
        }
        let mut effects = Vec::new();
        if matches!(t.acp, AcpConn::None | AcpConn::Dead | AcpConn::OneShot) {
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
            json!({"op": "prompt", "text": text}),
        ));
        t.turns.push(Turn {
            prompt: text,
            acp: true,
            started: Some(Instant::now()),
            request: Some(request),
            usage_base: t.usage.map(|(used, _)| used),
            ..Default::default()
        });
        effects
    }

    // ------------------------------------------------------------ question modal

    fn handle_ask_key(&mut self, key: KeyCode) -> Vec<Effect> {
        let Some(id) = self.compose_thread_id() else {
            return Vec::new();
        };
        let Some(t) = self.thread_mut(id) else {
            return Vec::new();
        };
        let epoch = t.epoch;
        let Some(ask) = t.ask.as_mut() else {
            return Vec::new();
        };
        let mut answer: Option<Value> = None;
        if let Some(edit) = ask.editing.as_mut() {
            match key {
                KeyCode::Char(c) => edit.push(c),
                KeyCode::Backspace => {
                    edit.pop();
                }
                KeyCode::Enter if !edit.trim().is_empty() => {
                    answer = Some(json!({"value": edit.clone()}));
                }
                KeyCode::Esc if ask.choices.is_empty() => answer = Some(json!({"decline": true})),
                KeyCode::Esc => ask.editing = None,
                _ => {}
            }
        } else {
            let rows = ask.rows();
            let activate = |ask: &mut AskState, idx: usize| -> Option<Value> {
                if idx >= ask.choices.len() {
                    ask.editing = Some(String::new());
                    return None;
                }
                let c = &ask.choices[idx];
                Some(match (&ask.kind, &c.id) {
                    (AskKind::Approval, Some(oid)) => json!({"option_id": oid}),
                    _ => json!({"value": c.label}),
                })
            };
            match key {
                KeyCode::Up if rows > 0 => ask.sel = (ask.sel + rows - 1) % rows,
                KeyCode::Down if rows > 0 => ask.sel = (ask.sel + 1) % rows,
                // r11-input: a letter on a clarify with a free-text row
                // starts typing there (Enter still decides; approvals and
                // multi-select ignore letters).
                KeyCode::Char(c)
                    if ask.has_other() && !c.is_ascii_digit() && !c.is_whitespace() =>
                {
                    ask.sel = rows - 1;
                    ask.editing = Some(c.to_string());
                }
                KeyCode::Char(' ') if ask.multi => {
                    if let Some(c) = ask.checked.get_mut(ask.sel) {
                        *c = !*c;
                    }
                }
                KeyCode::Char(d @ '1'..='9') => {
                    let idx = (d as u8 - b'1') as usize;
                    if idx < rows {
                        ask.sel = idx;
                        // An approval is never answered by one stray digit:
                        // it only moves the cursor; Enter confirms.
                        match (ask.kind, ask.multi) {
                            (AskKind::Approval, _) => {}
                            (_, true) => ask.checked[idx] = !ask.checked[idx],
                            (_, false) => answer = activate(ask, idx),
                        }
                    }
                }
                KeyCode::Enter if ask.multi => {
                    if !ask.checked.iter().any(|c| *c) && ask.sel < ask.checked.len() {
                        ask.checked[ask.sel] = true;
                    }
                    let picked: Vec<&str> = ask
                        .choices
                        .iter()
                        .zip(&ask.checked)
                        .filter(|(_, on)| **on)
                        .map(|(c, _)| c.label.as_str())
                        .collect();
                    answer = Some(json!({"value": picked}));
                }
                KeyCode::Enter => answer = activate(ask, ask.sel),
                KeyCode::Esc => answer = Some(json!({"decline": true})),
                _ => {}
            }
        }
        let Some(mut answer) = answer else {
            return Vec::new();
        };
        // r11-input: inside a card the answer is only staged.
        if self.stage_card_answer(id, &answer) {
            return Vec::new();
        }
        let Some(t) = self.thread_mut(id) else {
            return Vec::new();
        };
        let Some(ask) = t.ask.take() else {
            return Vec::new();
        };
        answer["op"] = json!("answer");
        answer["rid"] = ask.rid;
        t.next_front();
        vec![Effect::AcpSend(id, epoch, answer)]
    }

    // ------------------------------------------------------------ events

    pub(super) fn apply_acp_event(&mut self, id: u64, epoch: u64, result: Result<Value, String>) {
        let ev = match result {
            Ok(v) => v,
            Err(e) => json!({"ev": "closed", "error": e}),
        };
        // r13-btw: side-question events never reach the box.
        if self.btw_event(id, epoch, &ev) {
            return;
        }
        let viewing = self.mode == Mode::Compose && self.compose_thread_id() == Some(id);
        // r11: the session's list, reconciled with what the box already knew.
        let session_items = match self.compose.threads.iter().find(|t| t.id == id) {
            Some(t)
                if ev.get("ev").and_then(Value::as_str) == Some("commands")
                    && t.epoch == epoch
                    && t.acp != AcpConn::OneShot =>
            {
                let key = (t.connection_id.clone(), t.profile.clone());
                let items = super::slash_app::parse_items(ev.get("items"), &[]);
                Some(self.session_commands(key, items))
            }
            _ => None,
        };
        let Some(t) = self.compose.threads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        if t.epoch != epoch || t.acp == AcpConn::OneShot {
            return;
        }
        let s = |k: &str| {
            ev.get(k)
                .and_then(Value::as_str)
                .map(sanitize_for_display)
                .unwrap_or_default()
        };
        let kind = ev.get("ev").and_then(Value::as_str).unwrap_or_default();
        if let Some(turn) = t.turns.last_mut().filter(|x| x.acp && !x.done) {
            let now = Instant::now();
            turn.last_event = Some(now);
            if kind == "text" {
                turn.last_text = Some(now);
            }
        }
        // Delivery receipts come only from the bridge's own events (never
        // inferred here); a steer's receipts are not the turn's.
        if matches!(kind, "sent" | "accepted")
            && ev.get("steer").and_then(Value::as_bool) != Some(true)
        {
            let seq = ev.get("seq").and_then(Value::as_u64);
            let running = t.turns.iter_mut().rev().find(|x| x.acp && !x.done);
            match (kind, running) {
                ("sent", Some(turn)) if turn.receipt_seq.is_none() => turn.receipt_seq = seq,
                ("accepted", _) => {
                    let turn = t.turns.iter_mut().rev().find(|x| {
                        x.acp && (seq.is_some() && x.receipt_seq == seq || seq.is_none() && !x.done)
                    });
                    if let Some(turn) = turn.filter(|x| x.receipt == super::Receipt::Sent) {
                        turn.receipt = super::Receipt::Accepted;
                    }
                }
                _ => {}
            }
        }
        match kind {
            "session" => {
                let sid = ev.get("id").and_then(Value::as_str).unwrap_or_default();
                if !sid.is_empty() {
                    if t.owner.is_none() {
                        t.owner = Some(OwnerKey {
                            connection_id: t.connection_id.clone(),
                            profile: t.profile.clone(),
                            id: sid.to_string(),
                        });
                    }
                    t.resume_id = Some(sid.to_string());
                }
            }
            "ready" => {
                t.acp = AcpConn::Ready;
                t.acp_failures = 0;
                t.acp_retry_at = None;
                // r11-conn: whether this agent offers session/fork.
                if let Some(fork) = ev.get("fork").and_then(Value::as_bool) {
                    self.conn.fork_offered.insert(id, fork);
                }
            }
            // r11-conn: a fork reply, handled on the next tick.
            "forked" => self.conn.forked.push((id, ev.clone())),
            "commands" => {
                let items = session_items.unwrap_or_default();
                let key = (t.connection_id.clone(), t.profile.clone());
                t.commands = Some(items.clone());
                self.compose.commands_cache.insert(key, items);
            }
            "title" => t.title = Some(s("title")),
            "plan" => {
                if let Some(plan) = super::chrome_app::parse_plan(&ev) {
                    t.plan = plan;
                }
            }
            "steer" => {
                if let Some(turn) = t.turns.last_mut().filter(|x| x.acp) {
                    turn.cells.push(Cell::Steer(s("text")));
                }
            }
            "usage" => {
                let n = |k: &str| ev.get(k).and_then(Value::as_u64);
                if let (Some(used), Some(size)) = (n("used"), n("size"))
                    && size > 0
                {
                    if let Some(turn) = t.turns.last_mut().filter(|x| x.acp && !x.done) {
                        turn.usage_base.get_or_insert(used);
                    }
                    t.usage = Some((used, size));
                }
            }
            "model" => {
                if let Some(model) = parse_model(&ev) {
                    t.model = Some(model);
                }
            }
            "text" => {
                if let Some(turn) = t.turns.last_mut().filter(|x| !x.done) {
                    let text = s("text");
                    turn.reply.push_str(&text);
                    turn.thought_fresh = true;
                    close_thought(turn);
                    match turn.cells.last_mut() {
                        Some(Cell::Text(buf)) => buf.push_str(&text),
                        _ => turn.cells.push(Cell::Text(text)),
                    }
                }
            }
            "thought" => {
                if let Some(turn) = t.turns.last_mut().filter(|x| !x.done) {
                    if turn.thought_fresh {
                        turn.thought.clear();
                        turn.thought_fresh = false;
                    }
                    let text = s("text");
                    turn.thought.push_str(&text);
                    push_thought(turn, &text);
                }
            }
            "tool" => {
                if let Some(turn) = t.turns.last_mut().filter(|x| !x.done) {
                    turn.thought_fresh = true;
                    close_thought(turn);
                    turn.cells.push(Cell::Tool(ToolCell {
                        id: ev
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        title: s("title"),
                        ok: None,
                        output: String::new(),
                        started: Instant::now(),
                        took: None,
                        kind: s("kind"),
                        paths: parse_paths(ev.get("paths")),
                        diffs: parse_diffs(ev.get("diffs")),
                        asked: false,
                    }));
                }
            }
            "tool_done" => {
                let tid = ev.get("id").and_then(Value::as_str).unwrap_or_default();
                let ok = ev.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let output = s("output");
                if let Some(cell) = t.turns.last_mut().and_then(|turn| {
                    turn.cells.iter_mut().rev().find_map(|c| match c {
                        Cell::Tool(tc) if tc.id == tid && tc.ok.is_none() => Some(tc),
                        _ => None,
                    })
                }) {
                    cell.ok = Some(ok);
                    cell.output = output;
                    cell.took = Some(cell.started.elapsed());
                    let diffs = parse_diffs(ev.get("diffs"));
                    if !diffs.is_empty() {
                        cell.diffs = diffs;
                    }
                }
            }
            "ask" => {
                let kind = if ev.get("kind").and_then(Value::as_str) == Some("approval") {
                    AskKind::Approval
                } else {
                    AskKind::Clarify
                };
                let choices: Vec<AskChoice> = ev
                    .get("choices")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| match c {
                                Value::String(label) => Some(AskChoice {
                                    id: None,
                                    label: label.clone(),
                                    kind: None,
                                }),
                                Value::Object(_) => Some(AskChoice {
                                    id: c.get("id").and_then(Value::as_str).map(str::to_string),
                                    label: c
                                        .get("label")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    kind: c.get("kind").and_then(Value::as_str).map(str::to_string),
                                }),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let multi = ev.get("multi").and_then(Value::as_bool).unwrap_or(false);
                let editing =
                    (kind == AskKind::Clarify && choices.is_empty() && !multi).then(String::new);
                let now = Instant::now();
                let typing = self
                    .compose
                    .last_key_at
                    .is_some_and(|k| now.saturating_duration_since(k) < ASK_TYPEAHEAD);
                let paused_until = (viewing && typing).then(|| now + ASK_PAUSE);
                let sel = if kind == AskKind::Approval {
                    mark_asked(t.turns.last_mut());
                    approval_default(&choices, ev.get("default").and_then(Value::as_str))
                } else {
                    0
                };
                // r11-input: queued behind any pending question, never over it.
                t.push_ask(AskState {
                    seq: 0,
                    staged: None,
                    rid: ev.get("rid").cloned().unwrap_or(Value::Null),
                    kind,
                    question: s("question"),
                    checked: vec![false; choices.len()],
                    choices,
                    multi,
                    sel,
                    editing,
                    tool_kind: s("tool_kind"),
                    detail: s("detail"),
                    diffs: parse_diffs(ev.get("diffs")),
                    paused_until,
                });
                if viewing {
                    // The question must not hide under the pager or picker.
                    self.compose.pager = None;
                    self.compose.model_picker = None;
                }
                if !viewing {
                    self.status = StatusMessage::Info(
                        "質問が来ています: I で移動して回答してください".into(),
                    );
                }
                self.note_ask(id, kind);
            }
            "done" => {
                let error = ev
                    .get("error")
                    .and_then(Value::as_str)
                    .map(sanitize_for_display);
                let stop = ev.get("stop").and_then(Value::as_str).map(str::to_string);
                self.finish_acp_turn(id, error, stop);
            }
            "error" => {
                let e = s("error");
                t.last_error = Some(e.clone());
                self.status = StatusMessage::Error(e);
            }
            "fallback" => {
                t.acp = AcpConn::OneShot;
                t.acp_failures = t.acp_failures.saturating_add(1);
                t.acp_retry_at = Some(Instant::now() + acp_retry_delay(t.acp_failures));
                t.last_error = Some(s("error")).filter(|e| !e.is_empty());
                t.clear_asks(); // r11-input
                if let Some(turn) = t.turns.last_mut().filter(|x| !x.done)
                    && let Some(request) = turn.request.take()
                {
                    // Re-run on the one-shot path, rendered like one.
                    *turn = Turn {
                        prompt: turn.prompt.clone(),
                        ..Default::default()
                    };
                    self.compose.pending.push(Effect::StartTurn(id, request));
                } else if t.turns.last().is_some_and(|x| !x.done && x.acp) {
                    // r11-conn: an action turn (no request) never goes
                    // one-shot; it simply fails.
                    let error = "ACP に接続できなかったため実行していません".to_string();
                    self.finish_acp_turn(id, Some(error), None);
                }
            }
            "closed" => {
                t.acp = AcpConn::Dead;
                t.clear_asks(); // r11-input
                if t.running() {
                    let error = t
                        .last_error
                        .clone()
                        .or_else(|| ev.get("error").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_else(|| "the session process ended".into());
                    self.finish_acp_turn(id, Some(sanitize_for_display(&error)), None);
                }
            }
            _ => {}
        }
    }

    fn finish_acp_turn(&mut self, id: u64, error: Option<String>, stop: Option<String>) {
        let Some(t) = self.compose.threads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let Some(turn) = t.turns.last_mut().filter(|x| !x.done) else {
            return;
        };
        turn.done = true;
        turn.error = error.clone();
        turn.stop = stop.clone();
        turn.took = turn.started.map(|s| s.elapsed());
        turn.receipt = match (&error, &stop, turn.receipt) {
            (None, Some(_), _) => super::Receipt::Done,
            (_, _, super::Receipt::Sent) => super::Receipt::Unknown,
            (_, _, r) => r,
        };
        turn.tokens = match (turn.usage_base, t.usage) {
            (Some(base), Some((used, _))) => Some(used.saturating_sub(base)),
            _ => None,
        };
        close_thought(turn);
        t.clear_asks(); // r11-input
        // Later errors (an idle death) are the connection's, not this turn's.
        t.last_error = None;
        let owner = t.owner.clone();
        if matches!(self.compose.target, Some(ComposeTarget::Thread(x)) if x == id)
            && let Some(o) = owner.clone()
        {
            self.compose.target = Some(ComposeTarget::Owner(o));
        }
        let label = owner
            .map(|o| format!("{}/{}", o.connection_id, o.profile))
            .unwrap_or_default();
        self.status = match (&error, stop.as_deref()) {
            (Some(e), _) => StatusMessage::Error(format!("失敗しました ({label}): {e}")),
            (None, Some("cancelled")) => StatusMessage::Info(format!("中断しました ({label})")),
            (None, Some(s)) if super::stop_reason_label(s).is_some() => {
                StatusMessage::Error(format!(
                    "途中で止まりました ({label}): {} ({})",
                    super::stop_reason_label(s).unwrap_or_default(),
                    sanitize_for_display(s)
                ))
            }
            (None, _) => StatusMessage::Info(format!("応答完了 ({label})")),
        };
        self.hint_recovery(id);
        self.note_turn_finished(id);
        self.desk.compose_refresh_due = true;
        let clean = error.is_none() && stop.as_deref() == Some("end_turn");
        self.advance_or_hold_queue(id, clean);
    }

    /// An interrupted prompt's failure line points at the recovery view.
    fn hint_recovery(&mut self, id: u64) {
        let interrupted = self
            .compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.turns.last())
            .is_some_and(super::turn_interrupted);
        if interrupted && let StatusMessage::Error(e) = &mut self.status {
            e.push_str(" · Ctrl-X R で復旧 (自動では再送しません)");
        }
    }

    /// After a clean end the next queued message goes out; after anything
    /// else (error, cancel, an early stop, a dead process) the queue is held:
    /// whether the last prompt landed is uncertain, so nothing follows it
    /// until the user says so.
    fn advance_or_hold_queue(&mut self, id: u64, clean: bool) {
        // Send-now cancelled this turn on purpose: its joined queue is the
        // explicit resume, whatever the stop reason.
        if self.finish_send_now(id) {
            return;
        }
        let Some(t) = self.thread_mut(id) else {
            return;
        };
        if !clean && !t.queued.is_empty() {
            t.queue_held = true;
            let n = t.queued.len();
            if let StatusMessage::Error(e) | StatusMessage::Info(e) = &mut self.status {
                e.push_str(&format!(" · 予約 {n} 件は保留中 (Enter で再開)"));
            }
            return;
        }
        self.send_next_queued(id);
    }

    /// After a reply, the next message typed with Tab goes out.
    fn send_next_queued(&mut self, id: u64) {
        let Some(t) = self.thread_mut(id) else {
            return;
        };
        if t.running() || t.queue_held {
            return;
        }
        // A refused entry that reached the queue by any path is dropped, not sent.
        let mut refused = None;
        let mut next = None;
        while !t.queued.is_empty() {
            let text = t.queued.remove(0);
            match refused_command(&text) {
                Some(name) => refused = Some(name),
                None => {
                    next = Some(text);
                    break;
                }
            }
        }
        if let Some(name) = refused {
            self.status = refusal_status(name);
        }
        let Some(text) = next else {
            return;
        };
        let effects = self.start_turn_on(id, text);
        self.compose.pending.extend(effects);
    }

    pub(super) fn apply_turn_event(&mut self, id: u64, result: Result<Value, String>) {
        let ev = match result {
            Ok(v) => v,
            Err(e) => json!({"event": "end", "ok": false, "error": e}),
        };
        let Some(t) = self.compose.threads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let s = |k: &str| {
            ev.get(k)
                .and_then(Value::as_str)
                .map(sanitize_for_display)
                .unwrap_or_default()
        };
        match ev.get("event").and_then(Value::as_str).unwrap_or_default() {
            "session" => {
                let sid = ev.get("id").and_then(Value::as_str).unwrap_or_default();
                if t.owner.is_none() && !sid.is_empty() {
                    t.owner = Some(OwnerKey {
                        connection_id: t.connection_id.clone(),
                        profile: t.profile.clone(),
                        id: sid.to_string(),
                    });
                }
                if !sid.is_empty() {
                    t.resume_id = Some(sid.to_string());
                }
            }
            "text" => {
                if let Some(turn) = t.turns.last_mut() {
                    turn.reply.push_str(&s("text"));
                }
            }
            "tool" => {
                if let Some(turn) = t.turns.last_mut() {
                    turn.tools.push((s("name"), s("what"), None));
                }
            }
            "tool_done" => {
                let (name, ok) = (
                    s("name"),
                    ev.get("ok").and_then(Value::as_bool).unwrap_or(true),
                );
                if let Some(slot) = t.turns.last_mut().and_then(|turn| {
                    turn.tools
                        .iter_mut()
                        .rev()
                        .find(|(n, _, r)| *n == name && r.is_none())
                }) {
                    slot.2 = Some(ok);
                }
            }
            "end" => self.finish_turn(id, ev),
            _ => {}
        }
    }

    fn finish_turn(&mut self, id: u64, ev: Value) {
        let error = ev
            .get("error")
            .and_then(Value::as_str)
            .map(sanitize_for_display);
        let Some(t) = self.compose.threads.iter_mut().find(|t| t.id == id) else {
            return;
        };
        if let Some(turn) = t.turns.last_mut() {
            turn.done = true;
            turn.error = error.clone();
            turn.receipt = match (&error, turn.receipt) {
                (None, _) => super::Receipt::Done,
                (Some(_), super::Receipt::Sent) => super::Receipt::Unknown,
                (Some(_), r) => r,
            };
        }
        if t.owner.is_none()
            && let Some(sid) = ev.get("session_id").and_then(Value::as_str)
        {
            t.owner = Some(OwnerKey {
                connection_id: t.connection_id.clone(),
                profile: t.profile.clone(),
                id: sid.to_string(),
            });
        }
        let preview = ev
            .get("preview")
            .filter(|p| p.get("ok").and_then(Value::as_bool) == Some(true))
            .and_then(|p| p.get("messages").cloned())
            .and_then(|m| serde_json::from_value::<Vec<PreviewMessage>>(m).ok());
        let owner = t.owner.clone();
        if error.is_none()
            && let Some(messages) = preview
        {
            t.turns.clear();
            t.base = messages.clone();
            if let (Some(p), Some(o)) = (self.preview.as_mut(), owner.as_ref())
                && &p.owner == o
            {
                p.messages = messages;
            }
        }
        if matches!(self.compose.target, Some(ComposeTarget::Thread(x)) if x == id)
            && let Some(o) = owner.clone()
            && self
                .compose
                .threads
                .iter()
                .any(|t| t.id == id && t.turns.is_empty())
        {
            self.compose.target = Some(ComposeTarget::Owner(o));
        }
        let label = owner
            .map(|o| format!("{}/{}", o.connection_id, o.profile))
            .unwrap_or_default();
        let clean = error.is_none();
        self.status = match error {
            Some(e) => StatusMessage::Error(format!("失敗しました ({label}): {e}")),
            None => StatusMessage::Info(format!("応答完了 ({label})")),
        };
        self.hint_recovery(id);
        self.note_turn_finished(id);
        // A new session should show up in the list, and the row's counts move.
        self.desk.compose_refresh_due = true;
        self.advance_or_hold_queue(id, clean);
    }

    /// The Ctrl-N form, Enter: start the session in the box, not a tab.
    pub(super) fn start_draft_in_compose(&mut self, scope: DraftScope) -> Vec<Effect> {
        self.desk.operation_form = None;
        self.open_compose(ComposeTarget::Draft(scope));
        Vec::new()
    }

    pub(super) fn tick_compose(&mut self) -> Vec<Effect> {
        let mut effects = std::mem::take(&mut self.compose.pending);
        if !self.desk.compose_refresh_due || self.loading {
            return effects;
        }
        self.desk.compose_refresh_due = false;
        effects.extend(self.refresh());
        effects
    }
}
