//! r12-attn: what needs the user across every host, and the signals about
//! it. The attention inbox (list `U`, box `Ctrl-X J`), watched boxes, the
//! 応答なし marker, the 要対応順 sort and status filter (list `s` / `f`),
//! the previous-box toggle (list `x`, box `Ctrl-X X`), coalesced
//! notifications with the optional user hook, and the stuck-agent card
//! (box `Ctrl-X F`; it hides once used, when the turn ends or the next starts). Everything here is local: nothing is
//! sent, answered or cancelled from it; the card only fills an empty box.
use super::*;
use crate::notify::Notification;
use crossterm::event::KeyModifiers;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(120);
pub const DEFAULT_STUCK_FAILURES: usize = 3;
pub const DEFAULT_STUCK_REPEATS: usize = 4;
/// Notifications closer together than this go out as one.
pub const NOTIFY_COALESCE: Duration = Duration::from_secs(2);
pub const INBOX_TITLE: &str = "要対応";
pub const INBOX_HINT: &str =
    "↑↓ 選択 · Enter 開く · i 入力へ · d 確認済み · w 見守り · Esc 閉じる (何も送りません)";
pub const INBOX_EMPTY: &str = "対応待ちのボックスはありません";
pub const STUCK_FILL_TEXT: &str =
    "同じやり方がうまくいっていないようです。いったん止めて、別の方法を試してください。";
pub const STUCK_KEYS: &str = "Ctrl-C 中断 · Ctrl-X F 別の方法を頼む文を入れる";
const NOTIFY_TITLE: &str = "Hermes Sessions";

/// One inbox item's reason, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InboxKind {
    Approval,
    Clarify,
    Failed,
    Unread,
    Quiet,
    Watching,
}

impl InboxKind {
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Approval | Self::Clarify => "?",
            Self::Failed => "✗",
            Self::Unread => "✓",
            Self::Quiet => "◌",
            Self::Watching => "◎",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Approval => "承認待ち",
            Self::Clarify => "質問待ち",
            Self::Failed => "失敗",
            Self::Unread => "未読",
            Self::Quiet => "応答なし",
            Self::Watching => "見守り中",
        }
    }

    /// Glyph and word, never colour alone.
    pub fn badge(self) -> String {
        format!("{} {}", self.glyph(), self.label())
    }
}

/// One thing a box needs from the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxItem {
    pub thread: u64,
    pub kind: InboxKind,
    /// Since when it has needed the user (the order: oldest first).
    pub since: Instant,
    /// `connection/profile`.
    pub place: String,
    /// The session title, when known (sanitized).
    pub title: String,
    pub watched: bool,
}

#[derive(Debug, Clone, Default)]
pub struct InboxSheet {
    pub sel: usize,
}

/// The list's status filter (list `f` cycles it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    #[default]
    All,
    /// Waiting, failed or unread.
    Attention,
    /// A reply runs (quiet ones included).
    Running,
    /// A reply runs but nothing came for `stale_after_seconds`.
    Quiet,
}

impl StatusFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Attention,
            Self::Attention => Self::Running,
            Self::Running => Self::Quiet,
            Self::Quiet => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Attention => "要対応",
            Self::Running => "応答中",
            Self::Quiet => "応答なし",
        }
    }
}

/// Why the stuck card shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StuckKind {
    Failures(usize),
    Repeats(usize),
}

impl StuckKind {
    pub fn text(self) -> String {
        match self {
            Self::Failures(n) => format!("ツールが{n}回続けて失敗しています"),
            Self::Repeats(n) => format!("同じツール呼び出しが{n}回続いています"),
        }
    }
}

/// `calls` in order as (what was called, `None` running / ok / failed):
/// the trailing run of failures reaching `failures`, or the trailing run
/// of identical calls reaching `repeats`. Zero turns a check off.
pub fn stuck_reason(
    calls: &[(String, Option<bool>)],
    failures: usize,
    repeats: usize,
) -> Option<StuckKind> {
    let failed = calls
        .iter()
        .rev()
        .skip_while(|(_, ok)| ok.is_none())
        .take_while(|(_, ok)| *ok == Some(false))
        .count();
    if failures > 0 && failed >= failures {
        return Some(StuckKind::Failures(failed));
    }
    let last = calls.last()?;
    let same = calls.iter().rev().take_while(|(c, _)| *c == last.0).count();
    (repeats > 0 && same >= repeats).then_some(StuckKind::Repeats(same))
}

/// What config.json sets for this slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertConfig {
    pub stale_after: Duration,
    pub stuck_failures: usize,
    pub stuck_repeats: usize,
    /// Notify while the terminal never reported focus (old behaviour).
    pub notify_unknown_focus: bool,
    pub hook: Option<Vec<String>>,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            stale_after: DEFAULT_STALE_AFTER,
            stuck_failures: DEFAULT_STUCK_FAILURES,
            stuck_repeats: DEFAULT_STUCK_REPEATS,
            notify_unknown_focus: true,
            hook: None,
        }
    }
}

/// Reads this slice's keys from config.json: `stale_after_seconds`
/// (1–86400), `stuck_tool_failures` / `stuck_repeat_calls` (0 = off,
/// ≤ 100), `notify_when_focus_unknown` (bool) and `notify_hook` (see
/// [`crate::notify::parse_hook`]). A bad value keeps its default and is
/// named in the returned warning; an unreadable config keeps every default
/// (the bridge reports config errors).
pub fn alert_config(config: Option<&Value>) -> (AlertConfig, Option<String>) {
    let mut cfg = AlertConfig::default();
    let mut warnings: Vec<String> = Vec::new();
    let Some(config) = config else {
        return (cfg, None);
    };
    let int = |key: &str, lo: u64, hi: u64, warnings: &mut Vec<String>| -> Option<u64> {
        let v = config.get(key)?;
        match v.as_u64().filter(|n| (lo..=hi).contains(n)) {
            Some(n) => Some(n),
            None => {
                warnings.push(format!("{key} は {lo}〜{hi} の整数です"));
                None
            }
        }
    };
    if let Some(n) = int("stale_after_seconds", 1, 86_400, &mut warnings) {
        cfg.stale_after = Duration::from_secs(n);
    }
    if let Some(n) = int("stuck_tool_failures", 0, 100, &mut warnings) {
        cfg.stuck_failures = n as usize;
    }
    if let Some(n) = int("stuck_repeat_calls", 0, 100, &mut warnings) {
        cfg.stuck_repeats = n as usize;
    }
    match config.get("notify_when_focus_unknown") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_bool() {
            Some(b) => cfg.notify_unknown_focus = b,
            None => warnings.push("notify_when_focus_unknown は true / false です".into()),
        },
    }
    match crate::notify::parse_hook(config.get("notify_hook")) {
        Ok(hook) => cfg.hook = hook,
        Err(e) => warnings.push(e),
    }
    let warning = (!warnings.is_empty()).then(|| format!("config: {}", warnings.join(" · ")));
    (cfg, warning)
}

/// What happened on a thread, for notifications and the hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AlertEvent {
    Ask(AskKind),
    Finished { failed: bool, cancelled: bool },
    Quiet,
}

/// The local dismissal of one item: hidden while the item stays the same.
type Sig = (InboxKind, Option<Instant>, u64);

#[derive(Debug, Clone)]
pub struct AlertState {
    pub inbox: Option<InboxSheet>,
    /// Boxes the user asked to be told about when they end or go quiet
    /// (one-shot, cleared when the turn ends).
    pub watched: HashSet<u64>,
    dismissed: HashMap<u64, Sig>,
    /// When each thread last started needing the user.
    since: HashMap<u64, Instant>,
    pub stale_after: Duration,
    pub sort_attention: bool,
    pub status_filter: StatusFilter,
    last_box: Option<ComposeTarget>,
    prev_box: Option<ComposeTarget>,
    pub stuck_failures: usize,
    pub stuck_repeats: usize,
    stuck_dismissed: HashSet<(u64, Option<Instant>)>,
    pub notify_unknown_focus: bool,
    pub hook: Option<Vec<String>>,
    /// Notifications waiting for the coalescing window: (priority, what,
    /// place).
    buffered: Vec<(u8, String, String)>,
    last_sent: Option<Instant>,
    /// Questions already announced: (thread, request id).
    announced: HashSet<(u64, String)>,
    /// Watched turns already announced as quiet.
    quiet_noted: HashSet<(u64, Option<Instant>)>,
}

impl Default for AlertState {
    fn default() -> Self {
        let cfg = AlertConfig::default();
        Self {
            inbox: None,
            watched: HashSet::new(),
            dismissed: HashMap::new(),
            since: HashMap::new(),
            stale_after: cfg.stale_after,
            sort_attention: false,
            status_filter: StatusFilter::All,
            last_box: None,
            prev_box: None,
            stuck_failures: cfg.stuck_failures,
            stuck_repeats: cfg.stuck_repeats,
            stuck_dismissed: HashSet::new(),
            notify_unknown_focus: cfg.notify_unknown_focus,
            hook: None,
            buffered: Vec::new(),
            last_sent: None,
            announced: HashSet::new(),
            quiet_noted: HashSet::new(),
        }
    }
}

fn priority(what: &str) -> u8 {
    match what {
        "承認待ち" => 0,
        "質問待ち" => 1,
        "失敗" => 2,
        "応答なし" => 3,
        "中断" => 4,
        _ => 5,
    }
}

/// The calls of a turn in order, for [`stuck_reason`].
fn turn_calls(turn: &Turn) -> Vec<(String, Option<bool>)> {
    if turn.acp {
        turn.cells
            .iter()
            .filter_map(|c| match c {
                Cell::Tool(tc) => Some((format!("{}\u{0}{}", tc.kind, tc.title), tc.ok)),
                _ => None,
            })
            .collect()
    } else {
        turn.tools
            .iter()
            .map(|(n, w, ok)| (format!("{n}\u{0}{w}"), *ok))
            .collect()
    }
}

impl App {
    pub fn apply_alert_config(&mut self, cfg: AlertConfig) {
        self.alerts.stale_after = cfg.stale_after;
        self.alerts.stuck_failures = cfg.stuck_failures;
        self.alerts.stuck_repeats = cfg.stuck_repeats;
        self.alerts.notify_unknown_focus = cfg.notify_unknown_focus;
        self.alerts.hook = cfg.hook;
    }

    // ------------------------------------------------------------ quiet

    /// A reply runs with no question waiting and no agent event for
    /// `stale_after_seconds`.
    pub fn thread_quiet(&self, t: &TurnThread, now: Instant) -> bool {
        if t.ask.is_some() {
            return false;
        }
        let Some(turn) = t.turns.last().filter(|x| !x.done) else {
            return false;
        };
        turn.last_event
            .or(turn.started)
            .is_some_and(|at| now.saturating_duration_since(at) >= self.alerts.stale_after)
    }

    // ------------------------------------------------------------ signals

    /// Thread `id` needs notifying about `event`: coalesced desktop
    /// notification (focus rules apply; a watched box always) and the user
    /// hook (ids only).
    pub(super) fn alert_event(&mut self, id: u64, event: AlertEvent) {
        let Some(t) = self.compose.threads.iter().find(|t| t.id == id) else {
            return;
        };
        if let AlertEvent::Ask(_) = event {
            // The newest question of the thread: a replay is not news.
            let rid = std::iter::once(t.ask.as_ref())
                .flatten()
                .chain(t.more_asks.iter())
                .max_by_key(|a| a.seq)
                .map(|a| a.rid.to_string())
                .unwrap_or_default();
            if !self.alerts.announced.insert((id, rid)) {
                return;
            }
        }
        let place = format!("{}/{}", t.connection_id, t.profile);
        let session = t
            .owner
            .as_ref()
            .map(|o| o.id.clone())
            .or_else(|| t.resume_id.clone());
        let (connection_id, profile) = (t.connection_id.clone(), t.profile.clone());
        let now = Instant::now();
        let watched = self.alerts.watched.contains(&id);
        let (what, hook_event) = match event {
            AlertEvent::Ask(AskKind::Approval) => ("承認待ち", Some("needs_input")),
            AlertEvent::Ask(AskKind::Clarify) => ("質問待ち", Some("needs_input")),
            AlertEvent::Finished { failed: true, .. } => ("失敗", Some("failed")),
            AlertEvent::Finished {
                cancelled: true, ..
            } => ("中断", None),
            AlertEvent::Finished { .. } => ("応答完了", Some("turn_done")),
            AlertEvent::Quiet => ("応答なし", None),
        };
        if !matches!(event, AlertEvent::Quiet) {
            self.alerts.since.insert(id, now);
        }
        if matches!(event, AlertEvent::Finished { .. }) {
            self.alerts.watched.remove(&id);
        }
        // r12-nav mute: a muted session stays silent unless explicitly watched.
        if !watched && self.thread_muted(id) {
            return;
        }
        if let (Some(hook), Some(name)) = (self.alerts.hook.as_ref(), hook_event)
            && let Some(argv) =
                crate::notify::hook_argv(hook, name, &connection_id, &profile, session.as_deref())
        {
            self.compose.pending.push(Effect::Hook(argv));
        }
        let focus_ok = match self.compose.attn.focus {
            Some(focused) => !focused,
            None => self.alerts.notify_unknown_focus,
        };
        // A quiet turn is announced only for a watched box.
        let wanted = match event {
            AlertEvent::Quiet => watched,
            _ => watched || focus_ok,
        };
        if self.compose.attn.notify && wanted {
            self.alerts
                .buffered
                .push((priority(what), what.to_string(), place));
        }
    }

    /// Sends the buffered notifications as one, at most once per
    /// [`NOTIFY_COALESCE`]; announces watched boxes going quiet.
    pub(super) fn tick_alerts(&mut self, now: Instant) -> Vec<Effect> {
        let quiet: Vec<(u64, Option<Instant>)> = self
            .compose
            .threads
            .iter()
            .filter(|t| self.alerts.watched.contains(&t.id) && self.thread_quiet(t, Instant::now()))
            .map(|t| (t.id, t.turns.last().and_then(|x| x.started)))
            .collect();
        for key in quiet {
            if self.alerts.quiet_noted.insert(key) {
                self.alert_event(key.0, AlertEvent::Quiet);
            }
        }
        let mut effects = std::mem::take(&mut self.compose.pending);
        let due = self
            .alerts
            .last_sent
            .is_none_or(|at| now.saturating_duration_since(at) >= NOTIFY_COALESCE);
        if !self.alerts.buffered.is_empty() && due {
            let items = std::mem::take(&mut self.alerts.buffered);
            let body = crate::notify::coalesced_body(&items);
            effects.push(Effect::Notify(Notification::new(NOTIFY_TITLE, &body)));
            self.alerts.last_sent = Some(now);
        }
        effects
    }

    // ------------------------------------------------------------ inbox

    fn item_sig(t: &TurnThread, kind: InboxKind) -> Sig {
        (
            kind,
            t.turns.last().and_then(|x| x.started),
            t.ask.as_ref().map_or(0, |a| a.seq),
        )
    }

    fn thread_inbox_kind(&self, t: &TurnThread, now: Instant) -> Option<InboxKind> {
        if let Some(ask) = &t.ask {
            return Some(match ask.kind {
                AskKind::Approval => InboxKind::Approval,
                AskKind::Clarify => InboxKind::Clarify,
            });
        }
        if !t.running() && self.compose.attn.unseen.contains(&t.id) {
            return Some(if t.turns.last().is_some_and(attention_app::turn_failed) {
                InboxKind::Failed
            } else {
                InboxKind::Unread
            });
        }
        if self.thread_quiet(t, now) {
            return Some(InboxKind::Quiet);
        }
        (t.running() && self.alerts.watched.contains(&t.id)).then_some(InboxKind::Watching)
    }

    /// Every box needing the user, across all hosts, oldest first.
    pub fn inbox_items(&self, now: Instant) -> Vec<InboxItem> {
        let mut items: Vec<InboxItem> = self
            .compose
            .threads
            .iter()
            .filter(|t| self.alerts.watched.contains(&t.id) || !self.thread_muted(t.id))
            .filter_map(|t| {
                let kind = self.thread_inbox_kind(t, now)?;
                if self.alerts.dismissed.get(&t.id) == Some(&Self::item_sig(t, kind)) {
                    return None;
                }
                let started = t.turns.last().and_then(|x| x.started);
                let since = match kind {
                    InboxKind::Quiet => t
                        .turns
                        .last()
                        .and_then(|x| x.last_event.or(x.started))
                        .map(|at| at + self.alerts.stale_after),
                    InboxKind::Watching => started,
                    _ => self.alerts.since.get(&t.id).copied(),
                }
                .unwrap_or(now);
                let title = t
                    .title
                    .clone()
                    .or_else(|| {
                        let owner = t.owner.as_ref()?;
                        self.sessions
                            .iter()
                            .find(|r| r.owner_key() == *owner)
                            .map(|r| r.title.clone())
                    })
                    .map(|s| sanitize_for_display(&s))
                    .unwrap_or_default();
                Some(InboxItem {
                    thread: t.id,
                    kind,
                    since,
                    place: format!("{}/{}", t.connection_id, t.profile),
                    title,
                    watched: self.alerts.watched.contains(&t.id),
                })
            })
            .collect();
        items.sort_by(|a, b| a.since.cmp(&b.since).then(a.thread.cmp(&b.thread)));
        items
    }

    pub fn inbox_open(&self) -> bool {
        self.alerts.inbox.is_some()
    }

    /// The open inbox: (items, selected index).
    pub fn inbox_view(&self) -> Option<(Vec<InboxItem>, usize)> {
        let sheet = self.alerts.inbox.as_ref()?;
        let items = self.inbox_items(Instant::now());
        let sel = sheet.sel.min(items.len().saturating_sub(1));
        Some((items, sel))
    }

    /// List `U` / box `Ctrl-X J`. Opening sends nothing.
    pub(super) fn open_inbox(&mut self) -> Vec<Effect> {
        self.alerts.inbox = Some(InboxSheet::default());
        Vec::new()
    }

    /// `w` in the inbox (also for tests): watch / stop watching a box.
    pub fn toggle_watch(&mut self, id: u64) {
        if !self.alerts.watched.remove(&id) {
            self.alerts.watched.insert(id);
            self.status =
                StatusMessage::Info("見守り: 終わるか応答が止まったら知らせます (一度だけ)".into());
        } else {
            self.status = StatusMessage::Info("見守りをやめました".into());
        }
    }

    fn dismiss_item(&mut self, item: &InboxItem) {
        let Some(t) = self.compose.threads.iter().find(|t| t.id == item.thread) else {
            return;
        };
        match item.kind {
            InboxKind::Failed | InboxKind::Unread => {
                self.compose.attn.unseen.remove(&item.thread);
            }
            InboxKind::Watching => {
                self.alerts.watched.remove(&item.thread);
            }
            kind => {
                let sig = Self::item_sig(t, kind);
                self.alerts.dismissed.insert(item.thread, sig);
            }
        }
        self.status = StatusMessage::Info(format!(
            "{} を確認済みにしました (この画面だけ · 何も送っていません)",
            item.place
        ));
    }

    /// Keys while the inbox is in front; it takes every key. Ctrl-C only
    /// closes it. `None` when it is closed.
    pub fn inbox_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        let sel0 = self.alerts.inbox.as_ref()?.sel;
        let items = self.inbox_items(Instant::now());
        let n = items.len();
        let sel = sel0.min(n.saturating_sub(1));
        let last = n.saturating_sub(1);
        let set = |app: &mut App, v: usize| {
            if let Some(sheet) = app.alerts.inbox.as_mut() {
                sheet.sel = v;
            }
        };
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        if ctrl || mods.contains(KeyModifiers::ALT) {
            if ctrl && code == KeyCode::Char('c') {
                self.alerts.inbox = None;
            }
            return Some(Vec::new());
        }
        match code {
            KeyCode::Esc | KeyCode::Char('q' | 'U') => self.alerts.inbox = None,
            KeyCode::Up | KeyCode::Char('k') => set(self, sel.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => set(self, (sel + 1).min(last)),
            KeyCode::Home => set(self, 0),
            KeyCode::End => set(self, last),
            KeyCode::Enter | KeyCode::Char('i') if n > 0 => {
                let item = items[sel].clone();
                self.alerts.inbox = None;
                self.open_thread_box(item.thread);
                if code == KeyCode::Enter && item.kind == InboxKind::Unread {
                    self.jump_first_unread();
                } else {
                    self.compose.scroll = 0;
                }
            }
            KeyCode::Char('d') if n > 0 => {
                let item = items[sel].clone();
                self.dismiss_item(&item);
            }
            KeyCode::Char('w') if n > 0 => self.toggle_watch(items[sel].thread),
            _ => {}
        }
        Some(Vec::new())
    }

    // ------------------------------------------------------------ list order

    /// Rank for 要対応順: waiting, unread/failed, running, idle, quiet.
    fn row_rank(&self, row: &SessionRow) -> u8 {
        match self.owner_attention(&row.owner_key()) {
            Some(Attention::Waiting) => 0,
            Some(Attention::Failed | Attention::Unread) => 1,
            Some(Attention::Running) => 2,
            Some(Attention::Quiet) => 4,
            None => match row.runtime_status.as_deref() {
                Some("needs-input") => 0,
                Some("working" | "background") => 2,
                _ => 3,
            },
        }
    }

    /// The status filter (list `S`) for one row.
    pub(super) fn alerts_row_matches(&self, row: &SessionRow) -> bool {
        match self.alerts.status_filter {
            StatusFilter::All => true,
            StatusFilter::Attention => self.row_rank(row) <= 1,
            StatusFilter::Running => matches!(self.row_rank(row), 2 | 4),
            StatusFilter::Quiet => self.row_rank(row) == 4,
        }
    }

    /// 要対応順 (list `s`): a stable re-sort, so the chosen order stays
    /// within each rank.
    pub(super) fn alerts_sort(&self, rows: &mut [&SessionRow]) {
        if self.alerts.sort_attention {
            rows.sort_by_key(|r| self.row_rank(r));
        }
    }

    /// ` · 要対応順 · 絞り込み: 要対応` for the list title.
    pub fn alerts_title_suffix(&self) -> String {
        let mut s = String::new();
        if self.alerts.sort_attention {
            s.push_str(" · 要対応順");
        }
        if self.alerts.status_filter != StatusFilter::All {
            s.push_str(&format!(
                " · 絞り込み: {}",
                self.alerts.status_filter.label()
            ));
        }
        s
    }

    pub(super) fn toggle_attention_sort(&mut self) -> Vec<Effect> {
        self.alerts.sort_attention = !self.alerts.sort_attention;
        self.status = StatusMessage::Info(if self.alerts.sort_attention {
            "要対応順: 回答待ち → 未読・失敗 → 応答中 → その他 → 応答なし (s で戻す)".into()
        } else {
            "並びを元に戻しました".into()
        });
        self.clamp_selected();
        Vec::new()
    }

    pub(super) fn cycle_status_filter(&mut self) -> Vec<Effect> {
        self.alerts.status_filter = self.alerts.status_filter.next();
        self.status = StatusMessage::Info(format!(
            "絞り込み: {} (f で切り替え)",
            self.alerts.status_filter.label()
        ));
        self.clamp_selected();
        Vec::new()
    }

    // ------------------------------------------------------------ previous box

    /// Called whenever the box opens on `target`.
    pub(super) fn alerts_note_visit(&mut self, target: &ComposeTarget) {
        if self.alerts.last_box.as_ref() != Some(target) {
            self.alerts.prev_box = self.alerts.last_box.replace(target.clone());
        }
    }

    fn open_target(&mut self, target: ComposeTarget) {
        let thread = match &target {
            ComposeTarget::Thread(id) => Some(*id),
            ComposeTarget::Owner(o) => self
                .compose
                .threads
                .iter()
                .find(|t| t.owner.as_ref() == Some(o))
                .map(|t| t.id),
            ComposeTarget::Draft(_) => None,
        };
        match (thread, &target) {
            (Some(id), _) => self.open_thread_box(id),
            (None, ComposeTarget::Owner(o)) => {
                if let Some(index) = self.visible_rows().iter().position(|r| r.owner_key() == *o) {
                    self.select_list_index(index);
                }
                self.open_compose(target);
            }
            (None, _) => self.open_compose(target),
        }
    }

    /// Box `Ctrl-X X`: the box before this one. List `x`: the last box.
    /// Only focus moves; nothing is sent.
    /// r12-nav: the thread's exact owner is muted in the list.
    pub(super) fn thread_muted(&self, id: u64) -> bool {
        self.compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.owner.as_ref())
            .is_some_and(|o| self.is_muted(o))
    }

    /// Whether `x` / Ctrl-X X has somewhere to go (nav's which-key greys it).
    pub fn has_previous_box(&self) -> bool {
        if self.mode == Mode::Compose {
            self.alerts.prev_box.is_some()
        } else {
            self.alerts.last_box.is_some()
        }
    }

    pub(super) fn goto_previous_box(&mut self) -> Vec<Effect> {
        let target = if self.mode == Mode::Compose {
            self.alerts.prev_box.clone()
        } else {
            self.alerts.last_box.clone()
        };
        match target {
            Some(t) => {
                self.open_target(t);
                self.status = StatusMessage::Info(
                    "直前の入力欄へ (Ctrl-X X で戻る · 何も送っていません)".into(),
                );
            }
            None => self.status = StatusMessage::Info("直前の入力欄はありません".into()),
        }
        Vec::new()
    }

    // ------------------------------------------------------------ stuck card

    fn stuck_now(&self) -> Option<(u64, Option<Instant>, StuckKind)> {
        let t = self.compose_thread()?;
        let turn = t.turns.last().filter(|x| !x.done)?;
        let key = (t.id, turn.started);
        if self.alerts.stuck_dismissed.contains(&key) {
            return None;
        }
        let kind = stuck_reason(
            &turn_calls(turn),
            self.alerts.stuck_failures,
            self.alerts.stuck_repeats,
        )?;
        Some((t.id, turn.started, kind))
    }

    /// The card's text for the box on screen, when its running turn looks
    /// stuck and the card was not used or closed for this turn.
    pub fn stuck_card(&self) -> Option<String> {
        let (_, _, kind) = self.stuck_now()?;
        Some(format!("⚠ {} · {STUCK_KEYS}", kind.text()))
    }

    /// Box `Ctrl-X F`: put the suggested text into an empty box (never
    /// sent; a draft is never replaced).
    pub(super) fn stuck_fill(&mut self) {
        let Some((id, started, _)) = self.stuck_now() else {
            self.status = StatusMessage::Info("いまは提案がありません".into());
            return;
        };
        if !self.compose.input.is_empty() {
            self.status = StatusMessage::Info(
                "下書きがあるので入れませんでした (下書きはそのまま · 消すと入れられます)".into(),
            );
            return;
        }
        self.compose.input.set(STUCK_FILL_TEXT);
        self.input_changed();
        self.alerts.stuck_dismissed.insert((id, started));
        self.status = StatusMessage::Info(
            "別の方法を頼む文を入れました: Enter で送信 (割り込みは Ctrl-S)".into(),
        );
    }
}
