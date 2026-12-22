//! What the input box's threads need from the user, shown outside the box:
//! list-row badges (exact owner only), the header counter, `I` to jump to
//! the next box that needs a look, desktop notifications, the box's
//! state-aware key footer and `?` key sheet, and the connection badge.
use super::*;
use std::collections::HashSet;

/// Per-app attention bookkeeping, kept inside [`ComposeState`].
#[derive(Debug, Clone, Default)]
pub struct AttentionState {
    /// Threads whose last turn ended while their box was not on screen.
    pub unseen: HashSet<u64>,
    /// Desktop notifications (the interactive app turns this on from the
    /// config; tests leave it off).
    pub notify: bool,
    /// The `?` key sheet over the box.
    pub keys_open: bool,
    /// First row of the `?` sheet shown when it is taller than the frame.
    pub keys_scroll: u16,
    /// Terminal focus from focus reports; `None` until the terminal sends
    /// one (then every notification goes out as before).
    pub focus: Option<bool>,
}

/// One thread's attention state, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attention {
    /// A question or approval is waiting for an answer.
    Waiting,
    /// The last turn failed or stopped early, unseen.
    Failed,
    /// The last reply finished, unseen.
    Unread,
    /// A reply is streaming.
    Running,
    /// r12-attn: a reply runs but nothing came for `stale_after_seconds`.
    Quiet,
}

impl Attention {
    pub fn glyph(self) -> &'static str {
        match self {
            Attention::Waiting => "?",
            Attention::Failed => "✗",
            Attention::Unread => "✓",
            Attention::Running => "●",
            Attention::Quiet => "◌",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Attention::Waiting => "回答待ち",
            Attention::Failed => "失敗",
            Attention::Unread => "未読",
            Attention::Running => "応答中",
            Attention::Quiet => "応答なし",
        }
    }

    /// Glyph and word, so the state never rests on colour alone.
    pub fn badge(self) -> String {
        format!("{} {}", self.glyph(), self.label())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AttentionCounts {
    pub running: usize,
    pub waiting: usize,
    pub failed: usize,
    pub unread: usize,
    /// r12-attn: replies running with no output for a while.
    pub quiet: usize,
}

impl AttentionCounts {
    /// Boxes `I` can jump to.
    pub fn jumpable(&self) -> usize {
        self.waiting + self.failed + self.unread
    }
}

/// A human label for an ACP stop reason that is not a normal end; `None`
/// for `end_turn` and `cancelled` (the latter has its own line).
pub fn stop_reason_label(stop: &str) -> Option<&'static str> {
    match stop {
        "end_turn" | "cancelled" => None,
        "max_tokens" => Some("出力の長さ上限で止まりました"),
        "max_turn_requests" => Some("ツール呼び出しの上限で止まりました"),
        "refusal" => Some("応答を拒否されました"),
        _ => Some("想定外の理由で止まりました"),
    }
}

/// A finished turn that failed or stopped early.
pub(super) fn turn_failed(turn: &Turn) -> bool {
    turn.done
        && (turn.error.is_some()
            || turn
                .stop
                .as_deref()
                .is_some_and(|s| stop_reason_label(s).is_some()))
}

/// The thread's connection, when it is not the normal live one: (is an
/// error, text). Shown above the input.
pub fn connection_badge(t: &TurnThread) -> Option<(bool, String)> {
    match t.acp {
        AcpConn::Dead => Some(match t.last_error.as_deref().filter(|e| !e.is_empty()) {
            Some(e) => (true, format!("✗ 切断: {e} · 次の送信で再接続")),
            None => (false, "○ 切断 · 次の送信で再接続".to_string()),
        }),
        AcpConn::OneShot => {
            let left = t
                .acp_retry_at
                .map(|at| at.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            let when = if left.is_zero() {
                "次の送信で再接続を試す".to_string()
            } else {
                // Round up so the countdown never reads 0 while still waiting.
                let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
                format!("{secs}秒後に再接続を試す · Ctrl-G で今すぐ")
            };
            Some((
                false,
                match t.last_error.as_deref().filter(|e| !e.is_empty()) {
                    Some(e) => format!("⚠ 従来方式 (質問・中断不可) · {when} ({e})"),
                    None => format!("⚠ 従来方式 (質問・中断不可) · {when}"),
                },
            ))
        }
        _ => None,
    }
}

impl App {
    pub fn thread_attention(&self, t: &TurnThread) -> Option<Attention> {
        if t.ask.is_some() {
            return Some(Attention::Waiting);
        }
        if t.running() {
            return Some(if self.thread_quiet(t, Instant::now()) {
                Attention::Quiet
            } else {
                Attention::Running
            });
        }
        if !self.compose.attn.unseen.contains(&t.id) {
            return None;
        }
        Some(if t.turns.last().is_some_and(turn_failed) {
            Attention::Failed
        } else {
            Attention::Unread
        })
    }

    /// The most urgent state of the box(es) on exactly this owner.
    pub fn owner_attention(&self, owner: &OwnerKey) -> Option<Attention> {
        self.compose
            .threads
            .iter()
            .filter(|t| t.owner.as_ref() == Some(owner))
            .filter_map(|t| self.thread_attention(t))
            .min()
    }

    pub fn attention_counts(&self) -> AttentionCounts {
        let mut c = AttentionCounts::default();
        for t in &self.compose.threads {
            match self.thread_attention(t) {
                Some(Attention::Running) => c.running += 1,
                Some(Attention::Waiting) => c.waiting += 1,
                Some(Attention::Failed) => c.failed += 1,
                Some(Attention::Unread) => c.unread += 1,
                Some(Attention::Quiet) => c.quiet += 1,
                None => {}
            }
        }
        c
    }

    pub(super) fn mark_compose_seen(&mut self) {
        if let Some(id) = self.compose_thread_id() {
            self.compose.attn.unseen.remove(&id);
        }
    }

    fn thread_label(&self, id: u64) -> String {
        self.compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .map(|t| format!("{}/{}", t.connection_id, t.profile))
            .unwrap_or_default()
    }

    /// A question or approval arrived on thread `id`.
    pub(super) fn note_ask(&mut self, id: u64, kind: AskKind) {
        if self.mode == Mode::Compose && self.compose_thread_id() == Some(id) {
            // The question replaces the input; the sheet must not hide it.
            self.compose.attn.keys_open = false;
        }
        // r12-attn: coalesced, focus-aware, deduplicated, plus the hook.
        self.alert_event(id, alerts_app::AlertEvent::Ask(kind));
    }

    /// Thread `id`'s turn ended: unread unless its box is on screen.
    pub(super) fn note_turn_finished(&mut self, id: u64) {
        let viewing = self.mode == Mode::Compose && self.compose_thread_id() == Some(id);
        let Some(t) = self.compose.threads.iter().find(|t| t.id == id) else {
            return;
        };
        let failed = t.turns.last().is_some_and(turn_failed);
        let cancelled = t
            .turns
            .last()
            .is_some_and(|turn| turn.stop.as_deref() == Some("cancelled"));
        let watched = self.alerts.watched.contains(&id);
        if viewing && !watched {
            // r12-attn: the hook still hears about it; nothing else does.
            if self.alerts.hook.is_some() {
                let notify = std::mem::replace(&mut self.compose.attn.notify, false);
                self.alert_event(id, alerts_app::AlertEvent::Finished { failed, cancelled });
                self.compose.attn.notify = notify;
            } else {
                self.alerts.watched.remove(&id);
            }
            return;
        }
        if !viewing {
            self.compose.attn.unseen.insert(id);
        }
        self.alert_event(id, alerts_app::AlertEvent::Finished { failed, cancelled });
    }

    /// `I`: open the next box that needs a look (questions first, then
    /// failures, then unread replies), selecting its row when listed.
    pub(super) fn jump_to_attention(&mut self) -> Vec<Effect> {
        let mut candidates: Vec<(Attention, u64)> = self
            .compose
            .threads
            .iter()
            .filter(|t| !self.thread_muted(t.id)) // r12-nav mute
            .filter_map(|t| match self.thread_attention(t) {
                Some(Attention::Running | Attention::Quiet) | None => None,
                Some(a) => Some((a, t.id)),
            })
            .collect();
        if candidates.is_empty() {
            self.status = StatusMessage::Info("対応待ちのボックスはありません".into());
            return Vec::new();
        }
        candidates.sort();
        // From inside a box (Ctrl-X I) the box on screen is "current".
        let current = if self.mode == Mode::Compose {
            self.compose_thread_id()
        } else {
            self.selected_owner().and_then(|o| {
                self.compose
                    .threads
                    .iter()
                    .find(|t| t.owner.as_ref() == Some(&o))
                    .map(|t| t.id)
            })
        };
        let next = match candidates.iter().position(|(_, id)| Some(*id) == current) {
            Some(p) => candidates[(p + 1) % candidates.len()].1,
            None => candidates[0].1,
        };
        self.open_thread_box(next);
        Vec::new()
    }

    /// Opens the box of thread `id`, selecting its row when listed.
    pub(super) fn open_thread_box(&mut self, id: u64) {
        let owner = self
            .compose
            .threads
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.owner.clone());
        match owner {
            Some(owner) => {
                if let Some(index) = self
                    .visible_rows()
                    .iter()
                    .position(|r| r.owner_key() == owner)
                {
                    self.select_list_index(index);
                }
                self.open_compose(ComposeTarget::Owner(owner));
            }
            None => self.open_compose(ComposeTarget::Thread(id)),
        }
    }

    /// Ctrl-X N / Ctrl-X B: the next / previous open box (every thread the
    /// box has started this run, in the order opened). Drafts stay stashed
    /// per exact owner by `open_compose`.
    pub(super) fn cycle_box(&mut self, forward: bool) {
        let ids: Vec<u64> = self.compose.threads.iter().map(|t| t.id).collect();
        let current = self.compose_thread_id();
        let others = ids.iter().filter(|id| Some(**id) != current).count();
        if others == 0 {
            self.status = StatusMessage::Info("他に開いているボックスはありません".into());
            return;
        }
        let n = ids.len();
        let next = match current.and_then(|c| ids.iter().position(|id| *id == c)) {
            Some(p) if forward => ids[(p + 1) % n],
            Some(p) => ids[(p + n - 1) % n],
            None if forward => ids[0],
            None => ids[n - 1],
        };
        self.open_thread_box(next);
        let pos = ids.iter().position(|id| *id == next).unwrap_or(0) + 1;
        self.status = StatusMessage::Info(format!(
            "ボックス {pos}/{n}: {} (Ctrl-X N/B で移動)",
            self.thread_label(next)
        ));
    }

    /// The attention counter shown inside the box: the other boxes that
    /// need a look. `None` when there are none.
    pub fn compose_attention_note(&self) -> Option<String> {
        let current = self.compose_thread_id();
        let mut c = AttentionCounts::default();
        for t in self
            .compose
            .threads
            .iter()
            .filter(|t| Some(t.id) != current)
        {
            match self.thread_attention(t) {
                Some(Attention::Waiting) => c.waiting += 1,
                Some(Attention::Failed) => c.failed += 1,
                Some(Attention::Unread) => c.unread += 1,
                _ => {}
            }
        }
        let parts: Vec<String> = [
            (Attention::Waiting, c.waiting),
            (Attention::Failed, c.failed),
            (Attention::Unread, c.unread),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(a, n)| format!("{} {n}", a.glyph()))
        .collect();
        (!parts.is_empty()).then(|| format!("他に {} · Ctrl-X I で移動", parts.join(" · ")))
    }

    /// Work a quit would end: (boxes replying, boxes asking, queued
    /// messages across all boxes). A box with a question counts as asking
    /// only.
    pub fn compose_active_work(&self) -> (usize, usize, usize) {
        let asking = self
            .compose
            .threads
            .iter()
            .filter(|t| t.ask.is_some())
            .count();
        let running = self
            .compose
            .threads
            .iter()
            .filter(|t| t.ask.is_none() && t.running())
            .count();
        let queued = self.compose.threads.iter().map(|t| t.queued.len()).sum();
        (running, asking, queued)
    }

    /// The prompt of the box's last turn, when it failed and nothing runs.
    pub fn compose_failed_prompt(&self) -> Option<String> {
        let t = self.compose_thread()?;
        if t.running() {
            return None;
        }
        t.turns
            .last()
            .filter(|turn| turn_failed(turn))
            .map(|turn| turn.prompt.clone())
    }

    /// Keys that work in the box right now, most important first; the
    /// footer shows as many whole items as fit.
    pub fn compose_key_hints(&self) -> Vec<&'static str> {
        if self.compose.attn.keys_open {
            return vec!["↑↓ PgUp/PgDn 移動", "他のキーで閉じる"];
        }
        if let Some(ask) = self.compose_ask() {
            return match (ask.kind, ask.editing.is_some(), ask.multi) {
                (_, true, _) => vec!["Enter 送信", "Esc 戻る", "Ctrl-B あとで"],
                (AskKind::Clarify, false, true) => {
                    vec!["Space 切替", "Enter 送信", "Esc スキップ", "Ctrl-B あとで"]
                }
                (AskKind::Clarify, false, false) => {
                    vec![
                        "数字/↑↓ 選択",
                        "Enter 決定",
                        "Esc スキップ",
                        "Ctrl-B あとで",
                    ]
                }
                (AskKind::Approval, false, _) => {
                    vec!["↑↓/数字 移動", "Enter 決定", "Esc 拒否", "Ctrl-B あとで"]
                }
            };
        }
        if self.compose_popup().is_some() {
            return vec!["↑↓ 選択", "Tab 補完", "Enter 決定", "Esc 閉じる"];
        }
        let thread = self.compose_thread();
        if thread.and_then(TurnThread::running_acp).is_some() {
            return vec![
                "Tab 予約",
                "Ctrl-S 割り込み",
                "Ctrl-C 中断",
                "Esc 一覧へ (応答は続く)",
                "Ctrl-O 出力",
                "Ctrl-T 全体",
                "PgUp/PgDn スクロール",
            ];
        }
        if thread.is_some_and(TurnThread::running) {
            return vec![
                "応答中 (従来方式: 中断不可)",
                "Esc 一覧へ (応答は続く)",
                "PgUp/PgDn スクロール",
            ];
        }
        let empty = self.compose.input.is_empty();
        if empty && thread.is_some_and(TurnThread::queue_paused) {
            return vec![
                "Enter 予約を再開",
                "Ctrl-C 予約を破棄",
                "Alt+↑ 予約を戻す",
                "? キー一覧",
                "Esc 一覧へ",
            ];
        }
        let mut hints = vec![self.send_hint()];
        if empty && self.compose_failed_prompt().is_some() {
            hints.push("r 入力欄に戻す");
        }
        if empty {
            hints.push("? キー一覧");
        }
        hints.push(self.newline_hint());
        if empty {
            hints.push("↑ 履歴");
        }
        if self.compose.acp {
            hints.extend(["/ コマンド", "@ パス", "Ctrl-V 画像", "Ctrl-P モデル"]);
        }
        hints.extend(["Esc 一覧へ", "PgUp/PgDn スクロール"]);
        hints
    }

    /// Opens or closes the `?` key sheet; while it is open ↑↓/PgUp/PgDn
    /// scroll it and any other key only closes it. Returns true when the
    /// key was consumed.
    pub(super) fn compose_sheet_key(&mut self, key: KeyCode) -> bool {
        if self.compose.attn.keys_open {
            let area = ratatui::layout::Rect::new(0, 0, self.viewport_width, self.viewport_height);
            let max = crate::ui::compose_key_sheet_max_scroll(area);
            let page = self.viewport_height.saturating_sub(4).max(1);
            let at = self.compose.attn.keys_scroll.min(max);
            self.compose.attn.keys_scroll = match key {
                KeyCode::Up => at.saturating_sub(1),
                KeyCode::Down => (at + 1).min(max),
                KeyCode::PageUp => at.saturating_sub(page),
                KeyCode::PageDown => (at + page).min(max),
                _ => {
                    self.compose.attn.keys_open = false;
                    0
                }
            };
            return true;
        }
        if !self.compose.input.is_empty() {
            return false;
        }
        match key {
            KeyCode::Char('?') => {
                self.compose.attn.keys_open = true;
                self.compose.attn.keys_scroll = 0;
                true
            }
            KeyCode::Char('r') => match self.compose_failed_prompt() {
                Some(prompt) => {
                    // Only put back: sending stays an explicit Enter.
                    self.compose.input.set(&prompt);
                    self.compose.history_pos = None;
                    self.status = StatusMessage::Info(
                        "失敗した送信を戻しました: Enter で再送 (編集もできます)".into(),
                    );
                    true
                }
                None => false,
            },
            _ => false,
        }
    }
}

/// The `?` sheet: (key, what it does).
pub const COMPOSE_KEY_SHEET: &[(&str, &str)] = &[
    (
        "Enter  Ctrl-X Enter",
        "送信 (空欄で: 予約を再開) · send_key=ctrl-enter では Enter が改行",
    ),
    ("Tab", "応答中: 予約 · 候補表示中: 補完"),
    ("Shift+Enter / Alt+Enter / Ctrl-J", "改行"),
    ("/  @", "コマンド・スキル / ファイル候補"),
    ("↑ ↓  Ctrl-R", "送信履歴 / 履歴を検索"),
    ("Ctrl-V", "画像を添付 (4枚・5MBまで)"),
    ("Ctrl-S", "応答中に割り込み指示"),
    (
        "Ctrl-X S / Q",
        "予約をまとめて今すぐ送信 / 予約の一覧 (編集・削除・並べ替え)",
    ),
    ("Ctrl-X E / P", "外部エディタで編集 / 長い貼り付けを展開"),
    ("Ctrl-Z  Alt+Shift+Z", "元に戻す / やり直す"),
    ("Alt+↑", "予約を入力欄に戻す"),
    (
        "Ctrl-C",
        "入力を消す · 予約を消す → 応答を中断 (空欄で2回: 終了)",
    ),
    ("Ctrl-O  Ctrl-T", "ツール出力の展開 / 全体ビュー"),
    ("Ctrl-F", "集中表示 (指示・ツール1行・最終回答だけ)"),
    ("Ctrl-P", "モデルを切り替える"),
    ("Ctrl-L", "やること (todo) を展開 / 畳む"),
    (
        "Ctrl-T で / n N { }",
        "全体ビューで検索 / 次・前 / 前・次の質問",
    ),
    ("Ctrl-G", "従来方式から今すぐつなぎ直す (次の送信で)"),
    ("r", "失敗した送信を入力欄に戻す (空欄で)"),
    ("PgUp PgDn  Ctrl-↑↓", "会話を1画面 / 1行スクロール"),
    ("End", "会話の最新へ戻る"),
    ("Alt+← → / B F", "単語単位で移動"),
    ("Alt+BS  Ctrl-W", "前の単語を消す"),
    ("Ctrl-X I", "次の要対応ボックスへ"),
    ("Ctrl-X N / B", "次 / 前のボックスへ (下書きは残る)"),
    ("Ctrl-X Y", "最後の回答をコピー"),
    ("Ctrl-X M", "マウス操作の切替 (オフで文字を選択できる)"),
    ("全体ビューで y", "選んだ項目をコピー"),
    ("質問中 Ctrl-B", "あとで答える (一覧へ · 何も送らない)"),
    ("質問中 数字", "承認は選ぶだけ · Enter で決定"),
    ("Esc", "一覧へ (応答は続く) · 質問中は 拒否/スキップ"),
    ("一覧で I", "次の要対応ボックスへ"),
    // r12-attn
    (
        "Ctrl-X J",
        "要対応の一覧 (全ホスト · 開くだけで何も答えない)",
    ),
    ("Ctrl-X X", "直前の入力欄へ (もう一度で戻る)"),
    // r12-nav
    (
        "Ctrl-X :",
        "入力欄の操作一覧 (あいまい検索 · 送信はしません)",
    ),
    (
        "Ctrl-X F",
        "行き詰まり警告: 別の方法を頼む文を入れる (送らない · 警告中だけ)",
    ),
    // r11-input
    (
        "複数質問 Tab ←→",
        "質問を移動 · Enter/数字で控える · Esc スキップ",
    ),
    (
        "複数質問 Ctrl-Enter",
        "確定して続ける (Ctrl-X Enter も · 未回答はスキップ)",
    ),
    (
        "質問中 Ctrl-X A",
        "入力欄で答える (文章で Enter · Ctrl-X A で戻る)",
    ),
    ("空欄で ↑", "予約があれば最新の予約を編集 (送らない)"),
    ("Ctrl-X H", "動きのある次のホストのボックスへ"),
    ("Ctrl-X U", "最初の未読へ"),
    ("Ctrl-X O", "目次 (m しおり · e 名前 · Tab 絞り込み)"), // r10-c
    ("Ctrl-X D", "接続の診断"),
    ("Ctrl-X %", "/compress を入力欄に入れる (送らない)"), // r12-cost
    // r10-b
    ("Ctrl-X R", "復旧: 途中で切れた送信 (戻す・照合・外す)"),
    ("Ctrl-X T", "ターンの検証 (観測 / 申告)"),
    // r11-conn
    (
        "Ctrl-X G",
        "発言の操作: r やり直し · f 分岐 · e 直して送る (確認あり · 全体ビューでは r/f/e)",
    ),
    // r12-look
    (
        "Ctrl-X Z / L",
        "書きかけを退避 / 退避の一覧 (Enter 戻す · d d 削除 · 送信しない)",
    ),
    (
        "Ctrl-X 1-9",
        "定型文 (設定の quick_dials を入れるだけ · 送信しない)",
    ),
    (
        "Ctrl-X 0",
        "要約を頼む文を入れる (送信しない · おかえりカードは何かキーで閉じる)",
    ),
    ("全体ビューで u", "最初の未読の項目へ"),
    (
        "Ctrl-X V",
        "送信内容の確認 (全文・画像・宛先・予約/割り込み · 送信しない)",
    ),
    (
        "Ctrl-X W",
        "開いているボックスと下書きの一覧 (選ぶと移動するだけ)",
    ),
    (
        "Ctrl-X C",
        "引き継ぎをコピー (宛先・抜粋・状態 · 全体ビューでは C)",
    ),
    (
        "Ctrl-X -",
        "変更 (git の差分を読むだけ · n/N 塊 · ]/[ ファイル · c で下書きに)",
    ), // r13-diff
    (
        "/btw 質問",
        "ついでの質問 (別の分岐で聞く · 会話に送らない · Esc 隠す · /btw で再表示)",
    ), // r13-btw
];

/// Legend under the sheet.
pub const ATTENTION_LEGEND: &str = "● 応答中  ? 回答待ち  ✓ 未読  ✗ 失敗  ◌ 応答なし";
