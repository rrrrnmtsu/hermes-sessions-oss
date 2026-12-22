//! Round 6 box chrome: the plan/todo tray, the turn-end trailer, the
//! terminal title, focus-aware notifications and find-in-transcript for the
//! Ctrl-T pager. All of it is in memory only.
use super::*;
use serde_json::Value;

/// A todo item's state, from ACP plan entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

impl PlanStatus {
    fn from_wire(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    /// ☐ ◐ ☑: the state is in the glyph, never in colour alone.
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Pending => "☐",
            Self::InProgress => "◐",
            Self::Completed => "☑",
        }
    }
}

/// One entry of the agent's todo list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    pub content: String,
    pub status: PlanStatus,
    /// r12-cost: the agent marked it `priority: high`.
    pub high: bool,
}

const MAX_PLAN_ENTRIES: usize = 50;
const MAX_PLAN_CHARS: usize = 200;

/// The entries of a bridge `plan` event (it bounds them already; this
/// side re-checks rather than trusting it).
pub(super) fn parse_plan(ev: &Value) -> Option<Vec<PlanEntry>> {
    let entries = ev.get("entries")?.as_array()?;
    Some(
        entries
            .iter()
            .filter_map(|e| {
                let status = PlanStatus::from_wire(e.get("status")?.as_str()?)?;
                let content: String = sanitize_for_display(e.get("content")?.as_str()?)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(MAX_PLAN_CHARS)
                    .collect();
                let high = e.get("priority").and_then(Value::as_str) == Some("high");
                (!content.is_empty()).then_some(PlanEntry {
                    content,
                    status,
                    high,
                })
            })
            .take(MAX_PLAN_ENTRIES)
            .collect(),
    )
}

impl TurnThread {
    /// The tray shows while there is a plan that is unfinished or whose
    /// turn still runs.
    pub fn plan_visible(&self) -> bool {
        !self.plan.is_empty()
            && (self.running() || self.plan.iter().any(|e| e.status != PlanStatus::Completed))
    }

    /// (completed, total) entries.
    pub fn plan_progress(&self) -> (usize, usize) {
        let done = self
            .plan
            .iter()
            .filter(|e| e.status == PlanStatus::Completed)
            .count();
        (done, self.plan.len())
    }
}

/// `1m42s`, `7s`, `1h02m`.
pub fn compact_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// Lines added and removed by the turn's edits.
fn diffstat(turn: &Turn) -> (usize, usize) {
    file_stats(turn)
        .iter()
        .fold((0, 0), |(a, d), (_, fa, fd)| (a + fa, d + fd))
}

/// Each file the turn changed, in first-touch order, with its lines added
/// and removed: files from reported diffs plus paths of edit-kind tools.
pub fn file_stats(turn: &Turn) -> Vec<(String, usize, usize)> {
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    let mut slot = |path: &str| -> usize {
        match out.iter().position(|(p, _, _)| p == path) {
            Some(i) => i,
            None => {
                out.push((path.to_string(), 0, 0));
                out.len() - 1
            }
        }
    };
    let mut stats: Vec<(usize, usize, usize)> = Vec::new();
    for c in &turn.cells {
        let Cell::Tool(tc) = c else { continue };
        for d in &tc.diffs {
            let i = slot(&d.path);
            for (mark, _) in crate::compose_view::diff_rows(d) {
                match mark {
                    '+' => stats.push((i, 1, 0)),
                    '-' => stats.push((i, 0, 1)),
                    _ => {}
                }
            }
        }
        if matches!(tc.kind.as_str(), "edit" | "delete" | "move") {
            for p in &tc.paths {
                slot(p);
            }
        }
    }
    for (i, a, d) in stats {
        out[i].1 += a;
        out[i].2 += d;
    }
    out
}

/// `✓ 1m42s · ツール 6 · ファイル 3 (+12 −3) · ↓ 1.2k tokens` under a turn
/// that ended normally; empty parts are left out (tokens only from real
/// ACP usage data). Failed, cancelled and stopped turns have their own
/// line instead.
pub fn turn_trailer(turn: &Turn) -> Option<String> {
    if !turn.acp || !turn.done || turn.error.is_some() || turn.stop.as_deref() != Some("end_turn") {
        return None;
    }
    let mut parts = vec![format!(
        "✓ {}",
        compact_elapsed(turn.took.unwrap_or_default())
    )];
    let tools = turn
        .cells
        .iter()
        .filter(|c| matches!(c, Cell::Tool(_)))
        .count();
    if tools > 0 {
        parts.push(format!("ツール {tools}"));
    }
    let files = file_stats(turn).len();
    let (add, del) = diffstat(turn);
    match (files, add + del) {
        (0, 0) => {}
        (0, _) => parts.push(format!("+{add} −{del}")),
        (n, 0) => parts.push(format!("ファイル {n}")),
        (n, _) => parts.push(format!("ファイル {n} (+{add} −{del})")),
    }
    if let Some(tokens) = crate::activity::token_text(turn.tokens) {
        parts.push(tokens);
    }
    Some(parts.join(" · "))
}

/// Ctrl-O detail under the summary: one row per changed file.
pub fn turn_detail(turn: &Turn) -> Vec<String> {
    if turn_trailer(turn).is_none() {
        return Vec::new();
    }
    file_stats(turn)
        .into_iter()
        .map(|(path, add, del)| format!("  {path} +{add} −{del}"))
        .collect()
}

/// The pager's find state.
#[derive(Debug, Clone, Default)]
pub struct PagerSearch {
    pub query: String,
    /// Still typing (keys go to the query, not the pager).
    pub editing: bool,
    /// The selection before `/`, restored by Esc while typing.
    pub origin: usize,
}

impl App {
    // ------------------------------------------------------------ plan tray

    /// Ctrl-L in the box: expand or collapse the plan tray.
    pub fn toggle_plan_tray(&mut self) {
        if self.mode == Mode::Compose {
            self.compose.plan_open = !self.compose.plan_open;
        }
    }

    // ------------------------------------------------------------ focus

    /// FocusGained / FocusLost from the terminal (focus reporting on).
    pub fn set_terminal_focus(&mut self, focused: bool) {
        self.compose.attn.focus = Some(focused);
    }

    /// The running status line is on screen: the box is open on a thread
    /// whose ACP turn runs and no full-screen overlay (pager, diagnostics
    /// sheet, library panel) covers it.
    pub fn status_line_animating(&self) -> bool {
        self.mode == Mode::Compose
            && self.compose.pager.is_none()
            && self.hosts.diag.is_none()
            && !self.r10b_overlay_open() // r10-b
            && self.library_panel().is_none()
            && self
                .compose_thread()
                .is_some_and(|t| t.running_acp().is_some())
    }

    /// How often the loop repaints with nothing new (see
    /// [`crate::redraw::heartbeat`]).
    pub fn redraw_heartbeat(&self) -> std::time::Duration {
        let last = match (self.last_input_at, self.compose.last_key_at) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        crate::redraw::heartbeat_after(
            self.status_line_animating(),
            self.compose.threads.iter().any(|t| t.running()),
            self.compose.attn.focus,
            self.compose.anim.animate,
            last.map(|at| at.elapsed()),
        )
    }

    // ------------------------------------------------------------ terminal title

    /// `hermes-sessions · ● 承認待ち 1 · ? 質問 1 · ⠋ 応答中 2`; non-zero
    /// counts only. `ascii` is the GNU screen form.
    pub fn terminal_title(&self, ascii: bool) -> String {
        let (mut approval, mut question, mut running) = (0, 0, 0);
        for t in &self.compose.threads {
            match t.ask.as_ref().map(|a| a.kind) {
                Some(AskKind::Approval) => approval += 1,
                Some(AskKind::Clarify) => question += 1,
                None if t.running() => running += 1,
                None => {}
            }
        }
        let parts: [(&str, &str, usize); 3] = if ascii {
            [
                ("", "approval", approval),
                ("", "question", question),
                ("", "running", running),
            ]
        } else {
            [
                ("● ", "承認待ち", approval),
                ("? ", "質問", question),
                ("⠋ ", "応答中", running),
            ]
        };
        let sep = if ascii { " - " } else { " · " };
        let mut title = String::from("hermes-sessions");
        for (glyph, word, n) in parts {
            if n > 0 {
                title.push_str(&format!("{sep}{glyph}{word} {n}"));
            }
        }
        title
    }

    // ------------------------------------------------------------ pager search

    /// Pager keys for find (`/`, n/N) and prompt jumps (`{` `}`). `None`
    /// when the key is not one of them.
    pub(super) fn pager_find_key(&mut self, key: KeyCode) -> Option<Vec<Effect>> {
        let pager = self.compose.pager.as_ref()?;
        if pager.search.as_ref().is_some_and(|s| s.editing) {
            self.pager_search_typing(key);
            return Some(Vec::new());
        }
        match key {
            KeyCode::Char('/') => {
                let origin = pager.sel;
                if let Some(p) = self.compose.pager.as_mut() {
                    p.search = Some(PagerSearch {
                        query: String::new(),
                        editing: true,
                        origin,
                    });
                }
            }
            KeyCode::Char('n') if pager.search.is_some() => self.pager_step_match(true, false),
            KeyCode::Char('N') if pager.search.is_some() => self.pager_step_match(false, false),
            KeyCode::Esc if pager.search.is_some() => {
                if let Some(p) = self.compose.pager.as_mut() {
                    p.search = None;
                }
            }
            KeyCode::Char('}') => self.pager_jump_prompt(true),
            KeyCode::Char('{') => self.pager_jump_prompt(false),
            _ => return None,
        }
        Some(Vec::new())
    }

    fn pager_search_typing(&mut self, key: KeyCode) {
        let Some(p) = self.compose.pager.as_mut() else {
            return;
        };
        let Some(s) = p.search.as_mut() else {
            return;
        };
        match key {
            KeyCode::Esc => {
                p.sel = s.origin;
                p.search = None;
                return;
            }
            KeyCode::Enter => {
                s.editing = false;
                if s.query.is_empty() {
                    p.search = None;
                }
                return;
            }
            KeyCode::Backspace => {
                s.query.pop();
            }
            KeyCode::Char(c) if !c.is_control() => s.query.push(c),
            _ => return,
        }
        // Incremental: the first hit at or after where the search started.
        let origin = s.origin;
        if let Some(p) = self.compose.pager.as_mut() {
            p.sel = origin;
        }
        self.pager_step_match(true, true);
    }

    /// Entry indexes whose rendered text contains the query.
    pub fn pager_hits(&self) -> Vec<usize> {
        let Some(query) = self
            .compose
            .pager
            .as_ref()
            .and_then(|p| p.search.as_ref())
            .map(|s| s.query.clone())
            .filter(|q| !q.is_empty())
        else {
            return Vec::new();
        };
        let Some(thread) = self.compose_thread() else {
            return Vec::new();
        };
        // Same width as draw_transcript_pager (full frame minus marker and
        // border), so hit counts agree with the highlighted render.
        let width = self.viewport_width.saturating_sub(4) as usize;
        pager_entries(thread)
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                let lines = crate::compose_view::pager_entry_body(self, e, *i, width);
                crate::pager_search::count_matches(&lines, &query) > 0
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Moves to the next (or previous) hit, wrapping; `inclusive` accepts
    /// the current entry.
    fn pager_step_match(&mut self, forward: bool, inclusive: bool) {
        let hits = self.pager_hits();
        let Some(p) = self.compose.pager.as_mut() else {
            return;
        };
        if hits.is_empty() {
            return;
        }
        let sel = p.sel;
        let next = if forward {
            hits.iter()
                .find(|&&h| if inclusive { h >= sel } else { h > sel })
                .or(hits.first())
        } else {
            hits.iter().rev().find(|&&h| h < sel).or(hits.last())
        };
        if let Some(&h) = next {
            p.sel = h;
        }
    }

    /// `}`: the next prompt; `{`: the prompt of the turn under the cursor,
    /// or the one before when already on a prompt.
    fn pager_jump_prompt(&mut self, forward: bool) {
        let prompts: Vec<usize> = self
            .compose_thread()
            .map(|t| {
                pager_entries(t)
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| matches!(e, PagerEntry::Prompt(_)))
                    .map(|(i, _)| i)
                    .collect()
            })
            .unwrap_or_default();
        let Some(p) = self.compose.pager.as_mut() else {
            return;
        };
        let sel = p.sel;
        let target = if forward {
            prompts.iter().find(|&&i| i > sel)
        } else {
            prompts.iter().rev().find(|&&i| i < sel)
        };
        if let Some(&i) = target {
            p.sel = i;
        }
    }
}
