//! Round 10 (slice B) item 9: the per-turn verification panel (`Ctrl-X T`).
//! For one turn it puts side by side what this client observed (tool events
//! with outcome and duration, ACP diffs and locations) and what the agent
//! claimed in its own text (the answer excerpt, file paths it names),
//! labelled 観測 and 申告. Viewing runs nothing; `a` only opens the existing
//! artifact listing of the turn's exact owner, where opening stays a
//! separate explicit action.
use super::*;
use crossterm::event::KeyModifiers;

/// The open panel.
#[derive(Debug, Clone, Default)]
pub struct VerifyState {
    /// (thread, turn) on screen.
    pub open: Option<(u64, usize)>,
    pub scroll: u16,
    /// The artifact listing was opened from the panel: Esc there returns
    /// to the box instead of the list.
    pub artifacts_from_box: bool,
    /// Open on the empty state (the box has no turn yet).
    pub empty: bool,
}

pub const VERIFY_TITLE: &str = "ターンの検証 (観測 / 申告)";
pub const VERIFY_EMPTY: &str =
    "検証できるターンがまだありません (この入力欄から送ったターンが対象です · Esc で閉じる)";
pub const VERIFY_HINT: &str = "← → ターン · ↑↓ PgUp/PgDn スクロール · a 成果物一覧 (読むだけ) · Esc 閉じる (何も実行しません)";
/// Paths taken from one answer.
const CLAIMED_MAX: usize = 20;
/// Answer lines quoted under 申告.
const CLAIM_LINES: usize = 8;

fn path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~' | '+')
}

/// File paths an answer names: tokens of path characters that either hold
/// a `/` with a non-empty last segment, or look like `name.ext` (a stem of
/// two or more characters and a 1–6 letter extension). URLs are skipped.
pub fn claimed_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let separators = |c: char| {
        // Any non-ASCII character ends a token: Japanese text runs straight
        // into paths without spaces.
        c.is_whitespace() || !c.is_ascii() || ",;()`'\"<>[]{}|*!?".contains(c)
    };
    for raw in text.split(separators) {
        if raw.contains("://") {
            continue;
        }
        let token = raw.trim_end_matches(['.', ':']).trim_start_matches(':');
        if token.is_empty() || !token.chars().all(path_char) {
            continue;
        }
        let last = token.rsplit('/').next().unwrap_or_default();
        let slashed = token.contains('/') && !last.is_empty() && last.chars().any(|c| c != '.');
        let named = match last.rsplit_once('.') {
            Some((stem, ext)) => {
                stem.chars().count() >= 2
                    && (1..=6).contains(&ext.len())
                    && ext.chars().all(|c| c.is_ascii_alphabetic())
            }
            None => false,
        };
        let path_like = if token.contains('/') {
            slashed && (named || last.chars().any(|c| c.is_ascii_alphabetic()))
        } else {
            named
        };
        if path_like && !out.iter().any(|p| p == token) {
            out.push(token.to_string());
            if out.len() == CLAIMED_MAX {
                break;
            }
        }
    }
    out
}

fn same_path(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_start_matches("./"), b.trim_start_matches("./"));
    a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

fn tool_line(mark: &str, kind: &str, title: &str, tail: Option<String>) -> String {
    let kind = if kind.is_empty() { "tool" } else { kind };
    let mut s = format!("    {mark} {kind} {}", sanitize_for_display(title));
    if let Some(tail) = tail {
        s.push_str(" · ");
        s.push_str(&tail);
    }
    s
}

/// The panel's text for one turn of `t`.
pub fn verification_lines(t: &TurnThread, index: usize) -> Option<Vec<String>> {
    let turn = t.turns.get(index)?;
    let owner = match &t.owner {
        Some(o) => format!("{}/{}/{}", o.connection_id, o.profile, o.id),
        None => format!("{}/{}/新規", t.connection_id, t.profile),
    };
    let state = match (&turn.error, turn.stop.as_deref(), turn.done) {
        (_, _, false) => "実行中".to_string(),
        (Some(e), _, _) => format!("✗ {}", sanitize_for_display(e)),
        (None, Some("cancelled"), _) => "■ 中断".to_string(),
        (None, Some(s), _) if stop_reason_label(s).is_some() => {
            format!("⚠ {}", stop_reason_label(s).unwrap_or_default())
        }
        (None, _, true) => format!("✓ {}", compact_elapsed(turn.took.unwrap_or_default())),
    };
    let mut out = vec![
        format!(
            "ターン {}/{} · {} · {} · {}",
            index + 1,
            t.turns.len(),
            sanitize_for_display(&owner),
            turn.receipt.trail(),
            state
        ),
        format!(
            "  送信内容: {}",
            sanitize_for_display(turn.prompt.lines().next().unwrap_or_default())
        ),
        String::new(),
        "観測 (この画面が受け取ったツールイベントと差分)".to_string(),
    ];
    // Files: diffs carry counts; a location without a diff says so.
    let stats = file_stats(turn);
    let with_diff: Vec<&str> = turn
        .cells
        .iter()
        .filter_map(|c| match c {
            Cell::Tool(tc) => Some(tc.diffs.iter().map(|d| d.path.as_str())),
            _ => None,
        })
        .flatten()
        .collect();
    let (add, del) = stats
        .iter()
        .fold((0, 0), |(a, d), (_, fa, fd)| (a + fa, d + fd));
    if stats.is_empty() {
        out.push("  ファイル変更: なし (差分・編集ツールの報告なし)".into());
    } else {
        out.push(format!("  ファイル {} (+{add} −{del})", stats.len()));
        for (path, a, d) in &stats {
            let path = sanitize_for_display(path);
            if with_diff.iter().any(|p| sanitize_for_display(p) == path) {
                out.push(format!("    {path} +{a} −{d}"));
            } else {
                out.push(format!("    {path} (編集ツールの対象 · 差分なし)"));
            }
        }
    }
    // Tools with outcome and duration.
    let mut tools: Vec<String> = Vec::new();
    let (mut ok, mut failed, mut running) = (0, 0, 0);
    if turn.acp {
        for c in &turn.cells {
            let Cell::Tool(tc) = c else { continue };
            let (mark, tail) = match tc.ok {
                None => {
                    running += 1;
                    (
                        "…",
                        format!("実行中 {}", compact_elapsed(tc.started.elapsed())),
                    )
                }
                Some(true) => {
                    ok += 1;
                    ("✓", compact_elapsed(tc.took.unwrap_or_default()))
                }
                Some(false) => {
                    failed += 1;
                    ("✗", compact_elapsed(tc.took.unwrap_or_default()))
                }
            };
            tools.push(tool_line(mark, &tc.kind, &tc.title, Some(tail)));
        }
    } else {
        for (name, what, r) in &turn.tools {
            let mark = match r {
                None => {
                    running += 1;
                    "…"
                }
                Some(true) => {
                    ok += 1;
                    "✓"
                }
                Some(false) => {
                    failed += 1;
                    "✗"
                }
            };
            tools.push(tool_line(mark, name, what, None));
        }
    }
    let n = ok + failed + running;
    if n == 0 {
        out.push("  ツール: なし".into());
    } else {
        let mut counts = format!("  ツール {n} (成功 {ok} · 失敗 {failed}");
        if running > 0 {
            counts.push_str(&format!(" · 実行中 {running}"));
        }
        counts.push(')');
        out.push(counts);
        out.extend(tools);
    }
    if let Some(tokens) = crate::activity::token_text(turn.tokens) {
        out.push(format!("  使用量: {tokens} (ACP の実測)"));
    }
    out.push(String::new());
    // Claims: the agent's own words, never treated as evidence.
    out.push("申告 (エージェントが書いた文章 · このアプリは確かめていません)".into());
    let answer = if turn.acp {
        crate::compose_view::focus_answer_index(&turn.cells)
            .and_then(|i| match &turn.cells[i] {
                Cell::Text(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_default()
    } else {
        turn.reply.clone()
    };
    let answer = sanitize_for_display(&answer);
    let quoted: Vec<&str> = answer
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if quoted.is_empty() {
        out.push("  回答の文章: なし".into());
    } else {
        out.push("  回答の抜粋:".into());
        for l in quoted.iter().take(CLAIM_LINES) {
            out.push(format!("    │ {l}"));
        }
        if quoted.len() > CLAIM_LINES {
            out.push(format!("    │ … ほか {} 行", quoted.len() - CLAIM_LINES));
        }
    }
    let observed: Vec<String> = turn
        .cells
        .iter()
        .filter_map(|c| match c {
            Cell::Tool(tc) => Some(
                tc.paths
                    .iter()
                    .cloned()
                    .chain(tc.diffs.iter().map(|d| d.path.clone())),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    let claimed = claimed_paths(&answer);
    if !claimed.is_empty() {
        out.push("  文章に出てくるパス:".into());
        for p in claimed {
            let tag = if observed.iter().any(|o| same_path(o, &p)) {
                "観測と一致"
            } else {
                "申告のみ · 観測なし"
            };
            out.push(format!("    {p} ({tag})"));
        }
    }
    out.push(String::new());
    out.push(
        "成果物: a でこのセッションの成果物一覧を開く (読むだけ · 開くのは一覧で別の操作)".into(),
    );
    Some(out)
}

impl App {
    pub fn verify_view_open(&self) -> bool {
        (self.compose.verify.open.is_some() || self.compose.verify.empty)
            && self.mode == Mode::Compose
    }

    /// The panel's (thread, turn), while open.
    pub fn verify_view_target(&self) -> Option<(u64, usize)> {
        self.compose
            .verify
            .open
            .filter(|_| self.mode == Mode::Compose)
    }

    /// The open panel's lines (empty when closed).
    pub fn verify_lines(&self) -> Vec<String> {
        if self.verify_view_open() && self.compose.verify.open.is_none() {
            return vec![VERIFY_EMPTY.to_string()];
        }
        self.verify_view_target()
            .and_then(|(id, i)| {
                let t = self.compose.threads.iter().find(|t| t.id == id)?;
                verification_lines(t, i)
            })
            .unwrap_or_default()
    }

    /// One turn's panel as a markdown block (for a local handoff copy).
    pub fn verification_markdown(&self, thread: u64, turn: usize) -> Option<String> {
        let t = self.compose.threads.iter().find(|t| t.id == thread)?;
        let lines = verification_lines(t, turn)?;
        let mut md = String::from("### ターンの検証\n\n```text\n");
        for l in lines {
            md.push_str(&l);
            md.push('\n');
        }
        md.push_str("```\n");
        Some(md)
    }

    /// Ctrl-X T: the box's latest turn. Always opens (an empty state when
    /// there is no turn) so a following Enter never sends the draft.
    pub(super) fn open_verify_view(&mut self) {
        let target = self
            .compose_thread()
            .filter(|t| !t.turns.is_empty())
            .map(|t| (t.id, t.turns.len() - 1));
        self.compose.verify.open = target;
        self.compose.verify.empty = target.is_none();
        self.compose.verify.scroll = 0;
        self.status = StatusMessage::Info(VERIFY_HINT.into());
    }

    /// Every key while the panel is in front. `None`: not open.
    pub fn verify_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        if self.compose.verify.open.is_none() && !self.compose.verify.empty {
            return None;
        }
        if self.mode != Mode::Compose {
            self.compose.verify.open = None;
            self.compose.verify.empty = false;
            return None;
        }
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let close = matches!(code, KeyCode::Char('c') if ctrl)
            || !ctrl
                && !mods.contains(KeyModifiers::ALT)
                && matches!(code, KeyCode::Esc | KeyCode::Char('q'));
        if close {
            self.compose.verify.open = None;
            self.compose.verify.empty = false;
            return Some(Vec::new());
        }
        let target = self.compose.verify.open.and_then(|(id, index)| {
            self.compose
                .threads
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.turns.len())
                .filter(|n| *n > 0)
                .map(|n| (id, index, n))
        });
        let Some((id, index, n)) = target else {
            // The empty state takes every other key and does nothing.
            self.compose.verify.open = None;
            self.compose.verify.empty = true;
            return Some(Vec::new());
        };
        let index = index.min(n - 1);
        let v = &mut self.compose.verify;
        match code {
            _ if ctrl || mods.contains(KeyModifiers::ALT) => {}
            KeyCode::Left | KeyCode::Char('h') => {
                v.open = Some((id, index.saturating_sub(1)));
                v.scroll = 0;
            }
            KeyCode::Right | KeyCode::Char('l') => {
                v.open = Some((id, (index + 1).min(n - 1)));
                v.scroll = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => v.scroll = v.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => v.scroll = v.scroll.saturating_add(1),
            KeyCode::PageUp => v.scroll = v.scroll.saturating_sub(10),
            KeyCode::PageDown => v.scroll = v.scroll.saturating_add(10),
            KeyCode::Home => v.scroll = 0,
            KeyCode::Char('a') => return Some(self.verify_open_artifacts(id)),
            _ => {}
        }
        Some(Vec::new())
    }

    /// `a`: the existing artifact listing for the turn's exact owner
    /// (metadata only; opening is the listing's own explicit action).
    fn verify_open_artifacts(&mut self, thread: u64) -> Vec<Effect> {
        let Some(owner) = self
            .compose
            .threads
            .iter()
            .find(|t| t.id == thread)
            .and_then(|t| t.owner.clone())
        else {
            self.status = StatusMessage::Error(
                "セッション ID がまだ分からないため成果物を一覧できません".into(),
            );
            return Vec::new();
        };
        self.compose.verify.open = None;
        self.compose.verify.empty = false;
        self.compose.verify.artifacts_from_box = true;
        self.open_artifacts_for(owner)
    }
}

impl App {
    /// r10-b: the recovery view or the turn panel is in front.
    pub fn r10b_overlay_open(&self) -> bool {
        self.recovery_view_open() || self.verify_view_open()
    }

    /// r10-b: routes a key to whichever of the two is open (cli.rs calls
    /// this right after the queue panel).
    pub fn r10b_overlay_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        self.recovery_key(code, mods)
            .or_else(|| self.verify_key(code, mods))
    }
}
