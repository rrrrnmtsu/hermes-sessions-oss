//! Pure application state: navigation, search, scope, modals, and the
//! stale-generation/owner-key guards that keep late bridge responses from
//! clobbering whatever the user has since moved on to.

use crate::bridge::{self, BridgeJob, BridgeOutcome, JobKind};
use crate::layout::LayoutState;
use crate::model::{
    self, ActionResponse, InventoryResponse, OwnerKey, PreviewResponse, Scope, SessionRow,
    SourceInfo, View,
};
use crate::sanitize::sanitize_for_display;
use crossterm::event::KeyCode;
use std::time::{Duration, Instant};

#[path = "activity_app.rs"]
mod activity_app;
#[path = "artifact_app.rs"]
mod artifact_app;
#[path = "attention_app.rs"]
mod attention_app;
#[path = "bookmark_app.rs"]
mod bookmark_app; // r10-c
// r12-attn: attention inbox, signals, list order, stuck card.
#[path = "alerts_app.rs"]
mod alerts_app;
pub use alerts_app::{
    AlertConfig, AlertState, INBOX_EMPTY, INBOX_HINT, INBOX_TITLE, InboxItem, InboxKind,
    STUCK_FILL_TEXT, STUCK_KEYS, StatusFilter, StuckKind, alert_config, stuck_reason,
};
pub use attention_app::{
    ATTENTION_LEGEND, Attention, AttentionCounts, AttentionState, COMPOSE_KEY_SHEET,
    connection_badge, stop_reason_label,
};
#[path = "chrome_app.rs"]
mod chrome_app;
// r12-nav: chips, scope cycle, palette catalog, which-key, marks, views.
#[path = "nav_app.rs"]
mod nav_app;
pub use chrome_app::{
    PagerSearch, PlanEntry, PlanStatus, compact_elapsed, file_stats, turn_detail, turn_trailer,
};
pub use nav_app::{
    BULK_ACTIONS, NavSheet, NavSheetView, NavState, PALETTE, PaletteEntry, WhichKey, fuzzy_rank,
};
// r11-input: clarify card and parked clarify.
#[path = "clarify_app.rs"]
mod clarify_app;
pub use clarify_app::{CARD_CONFIRM_HINT, CARD_CONFIRM_LABEL, CARD_HINT, ClarifyCard};
#[path = "compose_app.rs"]
mod compose_app;
#[path = "compose_edit.rs"]
mod compose_edit;
#[path = "compose_input.rs"]
mod compose_input;
pub use compose_app::{
    AcpConn, AskChoice, AskKind, AskState, Cell, CommandSrc, ComposeState, ComposeTarget,
    POPUP_MAX_ROWS, POPUP_MIN_ROWS, REFUSED_COMMANDS, RowKey, SlashCommand, ToolCell, Turn,
    TurnThread, format_elapsed, popup_rows, popup_window, rank_commands, refused_command,
    slash_token,
};
pub use compose_edit::{
    BURST_ENTER_WINDOW, BURST_GAP, BURST_MIN_KEYS, ComposeEdit, DraftKey, MAX_PROMPT_CHARS,
    PastePill, SendKey, UndoHistory,
};
pub use compose_input::{
    FileList, FilePopup, HistorySearch, ImageAttachment, LIST_POPUP_ROWS, rank_files,
};
#[path = "compose_ux.rs"]
mod compose_ux;
pub use compose_ux::{
    EDIT_WATCHDOG, EDIT_WATCHDOG_TEXT, FileDiff, ModelInfo, ModelOption, ModelPicker, PagerEntry,
    PagerState, ThoughtCell, pager_entries,
};
#[path = "hosts_app.rs"]
mod hosts_app;
pub use hosts_app::{
    Coord, DIAG_SHEET_TITLE, HostStripEntry, HostsState, Receipt, UnreadMark, preview_coords,
};
#[path = "filter_app.rs"]
mod filter_app;
#[path = "guard_app.rs"]
mod guard_app;
pub use guard_app::{BusyCounts, GuardState, IMAGE_LOADING, ImageReaderFn, QuitKey};
#[path = "mouse_app.rs"]
mod mouse_app;
// Round 9 (hs-input): the queue panel (Ctrl-X Q).
#[path = "queue_app.rs"]
mod queue_app;
pub use mouse_app::{PopupKind, note_popup_rows};
pub use queue_app::{QUEUE_EDIT_HINT, QUEUE_PANEL_HINT, QueueEdit, QueuePanel};
// r10-b: recovery view (Ctrl-X R) and turn verification panel (Ctrl-X T).
#[path = "recovery_app.rs"]
mod recovery_app;
pub use recovery_app::{
    RECOVERY_HINT, RECOVERY_TITLE, ReconcileNote, RecoveryItem, RecoveryState, turn_interrupted,
};
#[path = "verify_app.rs"]
mod verify_app;
pub use verify_app::{VERIFY_HINT, VERIFY_TITLE, VerifyState, claimed_paths, verification_lines};
// r10-a: open-box drawer, outgoing preview, handoff copy.
#[path = "input_sheets_app.rs"]
mod input_sheets_app;
pub use input_sheets_app::{
    BoxDrawer, DRAWER_HINT, DrawerRow, HANDOFF_CHOICES, HANDOFF_HINT, HandoffPick, HandoffSheet,
    OUTGOING_HINT, OutgoingPreview, byte_size, owner_label,
};
#[path = "interactions.rs"]
mod interactions;
// r11-conn: ACP prewarm and the message actions (やり直し / 分岐 / 直して送る).
#[path = "conn_app.rs"]
mod conn_app;
pub use conn_app::{ActionKind, ActionSheet, ConnState, REWIND_EDIT_NOTE, RewindEdit, SheetStage};
// r12-look: host look, stash, quick dials, welcome-back card.
#[path = "look_app.rs"]
mod look_app;
pub use look_app::{
    LookState, MAX_STASH, RECAP_REQUEST, STASH_HINT, StashEntry, StashSheet, WELCOME_HINT,
    WelcomeCard, WelcomeText, read_only_refusal,
};
#[path = "library_app.rs"]
mod library_app;
#[path = "operation_app.rs"]
mod operation_app;
#[path = "scope_tree_app.rs"]
mod scope_tree_app;
#[path = "search_app.rs"]
mod search_app;
// r11: slash candidates before the first send (commands_list + cache).
#[path = "slash_app.rs"]
mod slash_app;
// r13-diff: the read-only per-session diff review sheet.
#[path = "diff_app.rs"]
mod diff_app;
pub use diff_app::{
    DIFF_SHEET_TITLE, DiffData, DiffFile, DiffHunk, DiffMode, DiffRowKind, DiffSheet, DiffState,
    diff_error_text,
};
// r13-btw: `/btw` side questions in an ACP fork.
#[path = "btw_app.rs"]
mod btw_app;
pub use btw_app::{
    BTW_TITLE, BTW_UNSUPPORTED, BtwAsk, BtwChoice, BtwRun, BtwSheet, BtwState, BtwStore,
    MAX_BTW_MARKS, btw_question,
};
// r12-cost: context gauge, cost sheet, host strip v2.
#[path = "cost_app.rs"]
mod cost_app;
pub use cost_app::{
    CONTEXT_ALERT_PCT, CONTEXT_WARN_PCT, COST_SHEET_TITLE, CostGroup, CostState, DRAFT_KEPT_NOTE,
    failure_word,
};
pub use scope_tree_app::{DIRECT_SUB_LABEL, ScopeNode};
pub use slash_app::{
    EXCLUDED_COMMANDS, FALLBACK_COMMANDS, KnownList, ListSource, SECTION_COMMANDS, SECTION_SKILLS,
    SLASH_FALLBACK_NOTE, SlashState, group_candidates, popup_display_rows, space_pick, use_count,
};

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(150);
const MAX_TITLE_CHARS: usize = 240;
const MAX_SEARCH_CHARS: usize = 200;
const PAGE_STEP: i64 = 10;
/// Matches `--startup-probe`/`--snapshot`'s own default so an `App` that
/// nobody has told the real terminal size yet (tests, or the brief instant
/// before the first real frame) still behaves deterministically.
const DEFAULT_VIEWPORT_WIDTH: u16 = 80;
const DEFAULT_VIEWPORT_HEIGHT: u16 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Search,
    Help,
    Rename,
    QuickSwitch,
    PreviewFind,
    CopyPicker,
    Worksets,
    WorksetEdit,
    Reader,
    ReaderFind,
    ReaderCopy,
    BodySearch,
    Library,
    FilterEdit,
    Palette,
    NewSession,
    ActionPending,
    ArchiveConfirm,
    Export,
    Artifacts,
    ArtifactAction,
    /// Typing in the input box under the conversation (`i`, Ctrl-N).
    Compose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuickFilter {
    #[default]
    All,
    Recent,
    Pinned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeTarget {
    Sources,
    Split,
}

#[derive(Debug, Clone, Copy)]
pub struct DragResize {
    pub target: ResizeTarget,
    pub start_x: u16,
    pub layout: LayoutState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    List,
    Scope,
    Preview,
}

/// Why the session list is currently empty, so the UI can tell "you have
/// no history at all" apart from "your filter/scope matched nothing" —
/// very different situations for the user, easily conflated by a single
/// generic "No sessions" message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyListReason {
    NotEmpty,
    NoHistory,
    FilteredToZero,
    ScopeNarrowedToZero,
}

#[derive(Debug, Clone)]
pub enum Effect {
    Quit,
    Submit(BridgeJob),
    CopyClipboard(crate::reader::CopyItem),
    /// Stream one input-box turn: (turn id, `--turn` request).
    StartTurn(u64, serde_json::Value),
    /// Start a thread's long-lived `--acp` bridge: (thread id, epoch, open op).
    AcpOpen(u64, u64, serde_json::Value),
    /// One op to a thread's `--acp` bridge: (thread id, epoch, op).
    AcpSend(u64, u64, serde_json::Value),
    /// Stop a thread's `--acp` bridge.
    AcpClose(u64),
    /// r11-conn: prewarm `hermes acp` (initialize only) for a scope;
    /// `evict` lets a box open replace the oldest warm process.
    AcpWarm {
        connection_id: String,
        profile: String,
        config_path: Option<String>,
        evict: bool,
    },
    /// A desktop notification (short label only).
    Notify(crate::notify::Notification),
    /// r12-attn: run the user's `notify_hook` argv (ids only, no shell).
    Hook(Vec<String>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StatusMessage {
    #[default]
    None,
    Info(String),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct PreviewState {
    pub owner: OwnerKey,
    pub messages: Vec<model::PreviewMessage>,
    pub truncated: bool,
    pub cache: model::CacheBadge,
}

/// Unicode-safe editable text buffer: indexes by character, never by byte,
/// so a Japanese title can't be split mid-codepoint by backspace/insert.
#[derive(Debug, Clone, Default)]
pub struct TextInput {
    chars: Vec<char>,
}

impl TextInput {
    pub fn from_text(s: &str) -> Self {
        Self {
            chars: s.chars().collect(),
        }
    }

    pub fn as_str(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn len_chars(&self) -> usize {
        self.chars.len()
    }

    pub fn push(&mut self, c: char) {
        if self.chars.len() < MAX_TITLE_CHARS {
            self.chars.push(c);
        }
    }

    pub fn backspace(&mut self) {
        let mut title = self.as_str();
        remove_last_grapheme(&mut title);
        self.chars.truncate(title.chars().count());
    }
}

fn remove_last_grapheme(text: &mut String) {
    use unicode_segmentation::UnicodeSegmentation;
    if let Some((start, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(start);
    }
}

/// Info messages disappear after this long; errors wait for the next key.
pub const INFO_STATUS_TTL: Duration = Duration::from_secs(6);

/// Maps a full-width ASCII key (an IME left on: `ｊ`, `？`, ideographic
/// space) to the half-width key the list understands.
pub fn half_width_key(c: char) -> Option<char> {
    match c {
        '\u{3000}' => Some(' '),
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0),
        _ => None,
    }
}

/// The list's `?` help: (keys, what they do). Box keys are on the box's
/// own `?` sheet.
pub const LIST_KEY_SHEET: &[(&str, &str)] = &[
    ("i", "選択中のセッションの入力欄を開く"),
    ("I", "次の要対応ボックス (回答待ち・未読・失敗) へ"),
    ("D", "接続の診断 (ホストごとの接続・キャッシュ・端末の状態)"),
    ("$", "費用とトークン (今日 / 7日 / 30日 · Tab で集計切替)"), // r12-cost
    (
        "-",
        "変更 (git の差分を読むだけ · Tab 未コミット/ブランチ全体 · c で下書きに)",
    ), // r13-diff
    ("z", "ついでの質問 (/btw) のセッションも表示 / 隠す"),       // r13-btw
    ("Enter", "タブで開く / スコープを適用 (Sources)"),
    (
        "Ctrl-N",
        "新しいセッション (Enter で入力欄 · Ctrl-T でタブ)",
    ),
    (
        "Ctrl-P",
        "クイック切替 (あいまい検索 · Tab で All/Recent/Pinned)",
    ),
    (
        "Ctrl-L",
        "クイック切替で続きを読み込む / Reader で古い方・再試行",
    ),
    (
        "Ctrl-K :",
        "操作パレット (全操作とキー · あいまい検索 · 送信はしません)",
    ),
    ("/", "ローカル絞り込み: タイトル/cwd/profile/id"),
    // r12-nav
    (
        "/ host: …",
        "チップ host: profile: dir: src: status: (h: p: d: s: st: · !で否定 · \\ で文字どおり)",
    ),
    (
        "t",
        "範囲を切り替え: すべて → ホスト → プロファイル → プロジェクト → ディレクトリ",
    ),
    ("Space V", "選択 / 範囲選択 (Shift+↑↓ でも) · Esc で解除"),
    (
        ".",
        "まとめて操作: 引き継ぎコピー・ワークセット追加・ミュート・ID コピー",
    ),
    ("'", "保存ビュー (1–9 で呼び出し · s 保存 · d d 削除)"),
    ("/ → Enter", "全履歴のタイトル検索 (表示とスコープは維持)"),
    (
        "Esc",
        "オーバーレイを閉じる / 絞り込み・検索・改名を取り消す",
    ),
    ("j k ↑ ↓", "移動 (Preview ではスクロール)"),
    ("PgUp PgDn", "ページ移動"),
    ("Home End G", "先頭 / 末尾"),
    (
        "Tab Shift-Tab",
        "フォーカス切替 (Sources / Sessions / Preview)",
    ),
    (
        "1-5",
        "会話 / メッセージング / cron / サブエージェント / すべて",
    ),
    ("O", "Reader で全文を読む"),
    ("Reader で o b B", "目次 / しおりの切替 / しおりだけの目次"), // r10-c
    ("F", "全セッションの本文検索"),
    ("g", "ライブラリ (グループ・並べ替え・フィルタ)"),
    ("a", "アーカイブ / 復元 (確認あり)"),
    ("p", "ピン留めの切替"),
    ("R", "名前を変える"),
    ("r", "再読込"),
    ("n", "次のページを読み込む (Sessions)"),
    ("w", "ワークセット一覧"),
    ("W", "現在のスコープからワークセットを作る"),
    ("B", "開いているボックスと下書きの一覧 (選ぶと移動するだけ)"), // r10-a
    // r12-attn
    ("B の中で 1–9", "その番目のボックスへ移動 (送信しない)"),
    (
        "U",
        "要対応の一覧 (全ホスト · 古い順 · Enter 開く · i 入力へ · d 確認済み · w 見守り)",
    ),
    (
        "s",
        "要対応順に並べる (回答待ち → 未読・失敗 → 応答中 → その他 → 応答なし)",
    ),
    (
        "f",
        "状態で絞り込む: 全部 → 要対応 → 応答中 → 応答なし (Preview では検索)",
    ),
    ("x", "最後に開いた入力欄へ (Sources では統合表示の切替)"),
    ("m", "Markdown 表示 / 生テキスト"),
    ("f", "Preview 内を検索 (n/N で次・前)"),
    ("c", "メッセージ・コードをコピー (Preview)"),
    ("b", "Sources の表示切替"),
    ("v", "Preview の表示切替 (狭い画面では重ねて表示)"),
    ("[ ]", "Sources の幅"),
    ("{ }", "Sessions / Preview の分割"),
    ("=", "幅を元に戻す"),
    ("→ l ← h", "Sources: プロジェクトを開く / 畳む"),
    ("Space x", "Sources: 開閉 / ホストをまとめて表示"),
    ("M", "マウス操作の切替 (端末で文字を選ぶとき)"),
    (
        "マウス",
        "クリックで選択 · ホイールでスクロール · 境界ドラッグで幅",
    ),
    ("Shift+ドラッグ", "端末の文字選択 (端末によって異なる)"),
    ("── 入力欄", "(i で開く · 入力欄の ? でも一覧)"),
    ("Enter", "送信"),
    ("改行", "Shift+Enter / Alt+Enter / Ctrl-J"),
    ("Ctrl-X I", "次の要対応ボックスへ"),
    (
        "Ctrl-X N / B",
        "次 / 前の開いている会話へ (下書きは会話ごとに保持)",
    ),
    ("Ctrl-X Y", "最後の回答をコピー"),
    ("Ctrl-X M", "マウス操作の切替 (文字を選んでコピーするとき)"),
    ("Ctrl-X Q", "予約の一覧 (編集・削除・並べ替え)"),
    (
        "Ctrl-X W / 一覧で B",
        "開いているボックスと下書きの一覧 (選ぶと移動するだけ)",
    ), // r10-a
    (
        "Ctrl-X V",
        "送信内容の確認 (貼り付けの全文・画像・宛先 · 送信しない)",
    ), // r10-a
    (
        "Ctrl-X C",
        "引き継ぎをコピー (宛先・抜粋・状態 · 全体ビューでは C)",
    ), // r10-a
    (
        "Ctrl-X Enter",
        "送信 (send_key = \"ctrl-enter\" では Enter が改行)",
    ),
    ("Ctrl-X H", "動きのある次のホストのボックスへ"),
    ("Ctrl-X U", "最初の未読へ (全体ビューでは u)"),
    ("Ctrl-X O", "目次 (m しおり · e 名前 · Tab 絞り込み)"), // r10-c
    ("Ctrl-X D", "接続の診断"),
    ("Ctrl-X %", "/compress を入力欄に入れる (送らない)"), // r12-cost
    (
        "Ctrl-X -",
        "変更 (このセッションの git 差分 · n/N 塊 · ]/[ ファイル · c で下書きに · 送らない)",
    ), // r13-diff
    // r12-attn
    (
        "Ctrl-X J",
        "要対応の一覧 (全ホスト · 開くだけで何も答えない)",
    ),
    ("Ctrl-X X", "直前の入力欄へ (もう一度で戻る)"),
    (
        "Ctrl-X F",
        "行き詰まり警告: 別の方法を頼む文を入れる (送らない · 警告中だけ)",
    ),
    // r12-nav
    (
        "Ctrl-X :",
        "入力欄の操作一覧 (あいまい検索 · 送信はしません)",
    ),
    // r10-b
    (
        "Ctrl-X R",
        "復旧: 途中で切れた送信 (戻す・履歴と照合・外す · 再送しない)",
    ),
    ("Ctrl-X T", "ターンの検証 (観測 / 申告 · 何も実行しない)"),
    // r11-conn
    (
        "Ctrl-X G",
        "発言の操作: r やり直し · f 分岐 · e 直して送る (以降の履歴を削除) · どれも確認あり · 全体ビューでは r / f / e",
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
    ("Ctrl-T → y", "全体ビューで選んだ部分をコピー"),
    ("Ctrl-B", "質問・承認を保留して一覧へ (何も送らない)"),
    ("PgUp PgDn", "ページ単位でスクロール"),
    ("Ctrl-↑ Ctrl-↓", "1 行ずつスクロール"),
    ("End", "最新の行へ戻る"),
    ("Alt+B/F", "単語単位で移動 (Alt/Ctrl+← → も)"),
    ("Ctrl-W", "前の単語を消す (Alt/Ctrl+Backspace も)"),
    ("Esc", "一覧へ (応答は続く)"),
    ("── 共通", "(一覧と入力欄)"),
    ("?", "このキー一覧 (↑↓ PgUp/PgDn でスクロール)"),
    ("q  Ctrl-C", "終了"),
];

/// Failed metadata writes may commit before readback fails. Only an explicit
/// live inventory containing the exact root verifies their metadata again.
struct UncertainMutation {
    owner: OwnerKey,
    error: String,
    verification_generation: Option<u64>,
}

pub struct App {
    pub desk: crate::desk::DeskState,
    pub include_archived: bool,
    pub library_state: crate::library::LibraryState,
    pub scope: Scope,
    pub view: View,
    pub focus: Focus,
    pub mode: Mode,
    pub sessions: Vec<SessionRow>,
    pub sources: Vec<SourceInfo>,
    /// The latest inventory's mm-sync status, shown beside Mattermost data.
    pub mm_sync: model::MmSyncStatus,
    pub selected: usize,
    pub scope_selected: usize,
    pub list_offset: usize,
    pub scope_offset: usize,
    /// Profiles whose project children are shown in the Sources tree.
    /// Transient view state, not persisted.
    pub expanded_profiles: std::collections::BTreeSet<(String, String)>,
    /// (connection, profile, project key) whose sub level is shown.
    pub expanded_projects: std::collections::BTreeSet<(String, String, String)>,
    /// Cross-host (merge_kind, label) nodes whose hosts are shown.
    pub expanded_merged: std::collections::BTreeSet<(String, String)>,
    /// Sources tree shows projects merged across hosts instead of hosts.
    pub merged_view: bool,
    pub drag_resize: Option<DragResize>,
    pub worksets: Vec<crate::worksets::Workset>,
    pub active_workset: Option<String>,
    pub recent_owners: Vec<crate::worksets::RecentOwner>,
    pub quick_query: String,
    pub quick_selected: usize,
    pub quick_filter: QuickFilter,
    pub quick_rows: Vec<SessionRow>,
    pub quick_has_more: bool,
    pub quick_offset: u64,
    quick_retry_offset: Option<u64>,
    pub quick_generation: u64,
    pub quick_loading: bool,
    pub preview_query: String,
    pub preview_hit_index: usize,
    pub preview_hit_rows: Vec<u16>,
    pub copy_items: Vec<crate::reader::CopyItem>,
    pub copy_selected: usize,
    pub copy_owner: Option<OwnerKey>,
    pub workset_cursor: usize,
    pub workset_edit_name: String,
    pub workset_edit_members: Vec<crate::worksets::WorksetMember>,
    pub workset_edit_cursor: usize,
    pub workset_edit_name_focus: bool,
    pub workset_edit_original: Option<String>,
    pub search_query: String,
    pub remote_search_active: bool,
    pub accepted_search_query: Option<String>,
    pub restore_owner: Option<OwnerKey>,
    pending_ui_state: Option<crate::preferences::UiState>,
    pub rename_input: TextInput,
    pub config_path: Option<String>,

    pub generation: u64,
    pub preview_generation: u64,
    pub limit: u32,
    pub offset: u64,
    pub total_matching: u64,
    pub has_more: bool,
    pub loading: bool,
    pub loading_more: bool,

    pub preview: Option<PreviewState>,
    pub last_previewed_owner: Option<OwnerKey>,
    /// The cached answer for this owner is in; its live read is still due.
    pub preview_live_pending: Option<OwnerKey>,
    preview_cached_inflight: bool,
    reader_live_pending: bool,
    /// The reader generation whose request asked the cache only.
    reader_cached_inflight: Option<u64>,
    /// Connections whose bridge said the transcript cache does not apply
    /// (disabled, or a local owner): their reads go straight to live.
    pub cache_bypass: std::collections::HashSet<String>,
    pub last_selection_change: Instant,
    pub preview_scroll: u16,
    pub markdown_preview: bool,
    pub mouse_enabled: bool,

    pub layout: LayoutState,

    /// Last known terminal dimensions, used purely to decide which panes
    /// are *actually* visible right now (auto-collapse at narrow widths,
    /// focus-cycle membership, preview wrap-width for scroll bounds) — the
    /// renderer is the only other thing that knows the real frame size, so
    /// [`App::set_viewport`] must be called whenever it changes, including
    /// once at startup before the first draw.
    pub viewport_width: u16,
    pub viewport_height: u16,

    pub status: StatusMessage,
    /// The status as last seen by `tick` and when it first appeared, so an
    /// info message can expire without every setter stamping a time.
    status_seen: Option<(StatusMessage, Instant)>,
    /// `?` help sheet scroll (rows from the top).
    pub help_scroll: u16,
    /// The full-width-key hint was already shown this run.
    ime_hinted: bool,

    uncertain_mutations: Vec<UncertainMutation>,
    pub should_quit: bool,
    pub compose: ComposeState,
    /// Double-press quit and the off-thread clipboard image read.
    pub guards: GuardState,
    /// Last key or mouse event (the background redraw cadence).
    pub last_input_at: Option<Instant>,
    /// Round 9: cache age/offline, host strip, diagnostics, last-read.
    pub hosts: HostsState,
    /// r10-c: bookmarks per exact owner and the box outline (Ctrl-X O).
    pub marks: crate::outline::MarkStore,
    /// r11-conn: prewarm switch, action sheet and pending actions.
    pub conn: ConnState,
    /// r12-attn: inbox, watch, list order, notifications, stuck card.
    pub alerts: AlertState,
    /// r12-nav: marks, sheets, dir scope, saved views and mutes.
    pub nav: NavState,
    /// r12-look: per-host look, stash, quick dials, welcome-back card.
    pub look: LookState,
    /// r12-cost: the `$` cost sheet.
    pub cost: CostState,
    /// r13-diff: the `-` / `Ctrl-X -` diff review sheet.
    pub diff: DiffState,
    /// r13-btw: the side sheet, the running side question, fork markers.
    pub btw: BtwState,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        Self {
            desk: crate::desk::DeskState {
                last_activity_refresh: Some(Instant::now()),
                ..Default::default()
            },
            include_archived: false,
            library_state: crate::library::LibraryState::default(),
            scope: Scope::All,
            view: View::default(),
            focus: Focus::List,
            mode: Mode::Normal,
            sessions: Vec::new(),
            sources: Vec::new(),
            mm_sync: model::MmSyncStatus::default(),
            selected: 0,
            scope_selected: 0,
            list_offset: 0,
            scope_offset: 0,
            expanded_profiles: std::collections::BTreeSet::new(),
            expanded_projects: std::collections::BTreeSet::new(),
            expanded_merged: std::collections::BTreeSet::new(),
            merged_view: false,
            drag_resize: None,
            worksets: Vec::new(),
            active_workset: None,
            recent_owners: Vec::new(),
            quick_query: String::new(),
            quick_selected: 0,
            quick_filter: QuickFilter::All,
            quick_rows: Vec::new(),
            quick_has_more: false,
            quick_offset: 0,
            quick_retry_offset: None,
            quick_generation: 0,
            quick_loading: false,
            preview_query: String::new(),
            preview_hit_index: 0,
            preview_hit_rows: Vec::new(),
            copy_items: Vec::new(),
            copy_selected: 0,
            copy_owner: None,
            workset_cursor: 0,
            workset_edit_name: String::new(),
            workset_edit_members: Vec::new(),
            workset_edit_cursor: 0,
            workset_edit_name_focus: true,
            workset_edit_original: None,
            search_query: String::new(),
            remote_search_active: false,
            accepted_search_query: None,
            restore_owner: None,
            pending_ui_state: None,
            rename_input: TextInput::default(),
            config_path: None,
            generation: 0,
            preview_generation: 0,
            limit: 40,
            offset: 0,
            total_matching: 0,
            has_more: false,
            loading: false,
            loading_more: false,
            preview: None,
            last_previewed_owner: None,
            preview_live_pending: None,
            preview_cached_inflight: false,
            reader_live_pending: false,
            reader_cached_inflight: None,
            cache_bypass: std::collections::HashSet::new(),
            last_selection_change: Instant::now(),
            preview_scroll: 0,
            markdown_preview: true,
            mouse_enabled: true,
            layout: LayoutState::default(),
            viewport_width: DEFAULT_VIEWPORT_WIDTH,
            viewport_height: DEFAULT_VIEWPORT_HEIGHT,
            status: StatusMessage::None,
            status_seen: None,
            help_scroll: 0,
            ime_hinted: false,
            uncertain_mutations: Vec::new(),
            should_quit: false,
            compose: ComposeState::default(),
            guards: GuardState::default(),
            last_input_at: None,
            hosts: HostsState::default(),
            marks: Default::default(),
            conn: ConnState::default(),    // r11-conn
            alerts: AlertState::default(), // r12-attn
            nav: NavState::default(),      // r12-nav
            look: LookState::default(),    // r12-look
            cost: CostState::default(),    // r12-cost
            diff: DiffState::default(),    // r13-diff
            btw: BtwState::default(),      // r13-btw
        }
    }

    /// Records the real terminal size so visibility/focus/scroll
    /// computations match what's actually on screen, then immediately
    /// re-validates focus: a resize can shrink the frame enough to
    /// auto-collapse whichever pane currently has focus, and that pane
    /// must never keep focus once it is no longer rendered anywhere.
    pub fn set_viewport(&mut self, width: u16, height: u16) {
        self.viewport_width = width;
        self.viewport_height = height;
        self.ensure_focus_visible();
        self.clamp_viewport_offsets();
        self.ensure_cursor_visible();
        self.update_preview_find(false);
        self.clamp_reader_scroll();
    }

    pub fn visible_rows(&self) -> Vec<&SessionRow> {
        let mut rows = self
            .sessions
            .iter()
            .filter(|s| !s.hidden && (!s.archived || self.include_archived))
            .filter(|s| self.library_state.matches(s))
            .filter(|s| model::in_scope(s, &self.scope))
            .filter(|s| self.owner_in_workset(&s.owner_key()))
            .filter(|s| self.alerts_row_matches(s)) // r12-attn
            .filter(|s| self.btw_row_visible(s)) // r13-btw
            // r12-nav: chips narrow locally; t's dir level.
            .filter(|s| self.nav_search_matches(s) && self.nav_dir_matches(s))
            .collect::<Vec<_>>();
        // Inventory/merge/pin already maintain the legacy Updated order. Keep
        // that projection untouched by default (including external fixtures),
        // and only re-project when the user opts into a library arrangement.
        if self.group_mode() != crate::library::GroupMode::None
            || self.sort_mode() != crate::library::SortMode::Updated
        {
            rows.sort_by(|a, b| {
                crate::library::group_key(a, self.group_mode())
                    .cmp(&crate::library::group_key(b, self.group_mode()))
                    .then_with(|| crate::library::compare_rows(a, b, self.sort_mode()))
            });
        }
        self.alerts_sort(&mut rows); // r12-attn
        rows
    }

    pub fn selected_owner(&self) -> Option<OwnerKey> {
        self.visible_rows()
            .get(self.selected)
            .map(|s| s.owner_key())
    }

    pub fn select_list_index(&mut self, index: usize) {
        if index < self.visible_rows().len() {
            self.cancel_pending_restore();
            self.selected = index;
            self.focus = Focus::List;
            self.mark_selection_changed();
        }
    }

    pub fn select_scope_index(&mut self, index: usize) {
        if let Some(scope) = self.scope_rows().get(index).cloned() {
            self.cancel_pending_restore();
            self.expand_on_select(&scope, true);
            self.scope_selected = index;
            self.scope = scope;
            self.active_workset = None;
            self.focus = Focus::List;
            self.clamp_selected();
        }
    }

    pub fn scroll_preview_by(&mut self, delta: i64) {
        self.focus = Focus::Preview;
        self.scroll_preview(delta);
    }

    pub fn preview_position(&self) -> (u16, u16) {
        (self.preview_scroll, self.preview_max_scroll())
    }

    pub fn restore_ui_state(&mut self, state: crate::preferences::UiState) {
        state.restore_display(self);
        self.scope = state.scope.clone();
        self.restore_owner = state.selected_owner.clone();
        self.pending_ui_state = Some(state);
    }

    pub fn ui_state(&self) -> crate::preferences::UiState {
        let mut state = crate::preferences::UiState::from_app(self);
        if let Some(pending) = &self.pending_ui_state {
            state.scope = pending.scope.clone();
            state.selected_owner = pending.selected_owner.clone();
        }
        state
    }

    fn cancel_pending_restore(&mut self) {
        self.pending_ui_state = None;
        self.restore_owner = None;
    }

    /// Distinguishes "no history at all" from "filter/scope matched
    /// nothing" for an empty visible list — see [`EmptyListReason`].
    pub fn empty_list_reason(&self) -> EmptyListReason {
        if !self.visible_rows().is_empty() {
            return EmptyListReason::NotEmpty;
        }
        if !self.search_query.is_empty() {
            return EmptyListReason::FilteredToZero;
        }
        if self.sessions.is_empty() {
            return EmptyListReason::NoHistory;
        }
        EmptyListReason::ScopeNarrowedToZero
    }

    /// True only when the cached [`PreviewState`] was fetched for exactly
    /// the currently selected owner — never a previous selection's leftover.
    fn preview_is_current(&self) -> bool {
        match (&self.preview, self.selected_owner()) {
            (Some(preview), Some(owner)) => preview.owner == owner,
            _ => false,
        }
    }

    /// Sanitized, line-split preview body for the current selection.
    /// Returns an empty `Vec` whenever the cached preview does not belong
    /// to the current selection (including "nothing fetched yet"), so the
    /// caller can tell that apart from a genuinely empty conversation
    /// (which still has a header/cwd line).
    pub fn preview_lines(&self) -> Vec<String> {
        if !self.preview_is_current() {
            return Vec::new();
        }
        let preview = self
            .preview
            .as_ref()
            .expect("checked by preview_is_current");
        let owner = &preview.owner;
        let cwd = self
            .sessions
            .iter()
            .find(|s| &s.owner_key() == owner)
            .map(|s| s.cwd.clone())
            .unwrap_or_default();
        let mut lines: Vec<String> = preview.cache.label().into_iter().collect();
        lines.extend([
            sanitize_for_display(&format!(
                "{}/{} — {}",
                owner.connection_id, owner.profile, owner.id
            )),
            sanitize_for_display(&format!("cwd: {cwd}")),
        ]);
        lines.extend(self.mm_lines_for(owner));
        lines.push(String::new());
        lines.extend(
            preview
                .messages
                .iter()
                .map(|m| sanitize_for_display(&format!("[{}] {}", m.role, m.content))),
        );
        if preview.truncated {
            lines.push("(truncated)".to_string());
        }
        lines
    }

    /// The details pane's Mattermost lines for the exact owner, if any.
    pub fn mm_lines_for(&self, owner: &OwnerKey) -> Vec<String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        self.sessions
            .iter()
            .find(|row| row.owner_key() == *owner)
            .map(|row| crate::mm_view::mm_detail_lines(row, &self.mm_sync, now))
            .unwrap_or_default()
    }

    pub fn preview_text(&self) -> ratatui::text::Text<'static> {
        crate::reader::highlight(
            &self.preview_text_base(),
            &self.preview_query,
            self.preview_hit_index,
        )
    }

    fn preview_text_base(&self) -> ratatui::text::Text<'static> {
        use ratatui::{
            style::{Color, Modifier, Style},
            text::{Line, Span, Text},
        };
        if !self.preview_is_current() {
            return Text::default();
        }
        let preview = self.preview.as_ref().expect("checked current owner");
        let owner = &preview.owner;
        let cwd = self
            .sessions
            .iter()
            .find(|row| row.owner_key() == *owner)
            .map(|row| row.cwd.as_str())
            .unwrap_or_default();
        let muted = Style::default().add_modifier(Modifier::DIM);
        let mut lines = Vec::new();
        if let Some(label) = self.cache_label(owner, &preview.cache) {
            let style = match preview.cache {
                model::CacheBadge::Failed(_) => Style::default().fg(Color::Yellow),
                _ => muted.fg(Color::DarkGray),
            };
            lines.push(Line::from(Span::styled(
                sanitize_for_display(&label),
                style,
            )));
        }
        lines.extend([
            Line::from(Span::styled(
                sanitize_for_display(&format!(
                    "{}/{} — {}",
                    owner.connection_id, owner.profile, owner.id
                )),
                muted,
            )),
            Line::from(Span::styled(
                sanitize_for_display(&format!("cwd: {cwd}")),
                muted,
            )),
        ]);
        // r12-cost: the session's own cost and tokens, when known.
        if let Some(line) = self
            .sessions
            .iter()
            .find(|row| row.owner_key() == *owner)
            .and_then(|row| self.session_cost_line(row))
        {
            lines.push(Line::from(Span::styled(line, muted)));
        }
        lines.extend(
            self.mm_lines_for(owner)
                .into_iter()
                .map(|line| Line::from(Span::styled(line, Style::default().fg(Color::Magenta)))),
        );
        lines.push(Line::default());
        for message in &preview.messages {
            let (label, color) = match message.role.as_str() {
                "user" => ("User", Color::Yellow),
                "assistant" => ("Assistant", Color::Cyan),
                other => (other, Color::Gray),
            };
            lines.push(Line::from(Span::styled(
                sanitize_for_display(&format!("── {label} ──")),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )));
            if self.markdown_preview {
                lines.extend(crate::markdown::render(&message.content));
            } else {
                lines.extend(
                    sanitize_for_display(&message.content)
                        .lines()
                        .map(|line| Line::from(line.to_owned())),
                );
            }
            lines.push(Line::default());
        }
        if lines.last().is_some_and(|line| line.spans.is_empty()) {
            lines.pop();
        }
        if preview.truncated {
            lines.push(Line::from(Span::styled(
                "(truncated)",
                Style::default().fg(Color::Yellow),
            )));
        }
        Text::from(lines)
    }

    /// Whether the compact-width Preview *overlay* (as opposed to the
    /// wide-width Preview *column*) is currently showing — the two are
    /// mutually exclusive by construction, gated on the same
    /// [`crate::layout::WIDE_THRESHOLD`] the column itself uses, so
    /// widening past the threshold while the overlay flag is still set
    /// hands rendering back to the column instead of showing both.
    pub fn preview_overlay_active(&self) -> bool {
        self.layout.preview_overlay && self.viewport_width < crate::layout::WIDE_THRESHOLD
    }

    /// The interior content width Preview actually renders at right now —
    /// the column's width at wide terminals, or the ad-hoc overlay's width
    /// otherwise — so scroll bounds are computed against the same wrap
    /// width the real frame uses instead of an unrelated guess.
    fn preview_render_width(&self) -> u16 {
        let geometry = crate::layout::compute_body_geometry(self.viewport_width, &self.layout);
        if geometry.preview_visible {
            geometry.preview_width.saturating_sub(2)
        } else {
            let (width, _) =
                crate::layout::preview_overlay_size(self.viewport_width, self.viewport_height);
            width.saturating_sub(2)
        }
    }

    /// The Preview pane's interior content height right now — the column's
    /// height at wide terminals, or the overlay's otherwise — mirroring
    /// [`App::preview_render_width`] so scroll bounds are computed against
    /// both real dimensions the frame actually uses, not just the width.
    fn preview_render_height(&self) -> u16 {
        let geometry = crate::layout::compute_body_geometry(self.viewport_width, &self.layout);
        if geometry.preview_visible {
            const HEADER_ROWS: u16 = 2;
            const FOOTER_ROWS: u16 = 1;
            const BORDER_ROWS: u16 = 2;
            self.viewport_height
                .saturating_sub(HEADER_ROWS + FOOTER_ROWS)
                .saturating_sub(BORDER_ROWS)
        } else {
            let (_, height) =
                crate::layout::preview_overlay_size(self.viewport_width, self.viewport_height);
            height.saturating_sub(2)
        }
    }

    /// Bounds keyboard scrolling at the point where the *last full page* of
    /// content is showing — `total_rows - 1` (as if one row were always
    /// enough) left `End` landing one row above the bottom of a tall pane,
    /// with everything else below it blank: the true last line sat alone at
    /// the top of an otherwise-empty page instead of anchoring a full page
    /// of real content. Clamped at 0 so content shorter than one page never
    /// "scrolls" at all.
    fn preview_max_scroll(&self) -> u16 {
        let width = self.preview_render_width();
        let height = self.preview_render_height();
        let total_rows = ratatui::widgets::Paragraph::new(self.preview_text())
            .wrap(ratatui::widgets::Wrap { trim: false })
            .line_count(width);
        total_rows.saturating_sub(height as usize) as u16
    }

    /// `[All, Source(a), Profile(a,p1), Project(a,p1,k)..., Profile(a,p2), Source(b), ...]`
    /// Project rows appear only under expanded profiles; see [`App::scope_tree`].
    pub fn scope_rows(&self) -> Vec<Scope> {
        self.scope_tree()
            .into_iter()
            .map(|node| node.scope)
            .collect()
    }

    fn mark_selection_changed(&mut self) {
        self.last_selection_change = Instant::now();
        self.preview_scroll = 0;
        self.preview_query.clear();
        self.preview_hit_rows.clear();
        self.ensure_cursor_visible();
    }

    fn inventory_job(&self, offset: u64, cached: bool) -> BridgeJob {
        // r12-nav: the bridge's title search gets the words, never the chips.
        let words = crate::nav_filter::text_part(&self.search_query);
        let mut request = bridge::inventory_search_request(
            self.view.as_wire(),
            self.limit,
            offset,
            cached,
            self.config_path.as_deref(),
            if self.remote_search_active {
                &words
            } else {
                ""
            },
        );
        if let Some(owner) = &self.restore_owner {
            request["restore_owner"] = serde_json::to_value(owner).expect("owner is serializable");
        }
        request["include_archived"] = serde_json::json!(self.include_archived);
        BridgeJob {
            generation: self.generation,
            kind: JobKind::Inventory,
            request,
        }
    }

    pub fn handle_key(&mut self, key: KeyCode) -> Vec<Effect> {
        self.note_key();
        let key = self.ime_key(key);
        if self.hosts.diag.is_some() {
            self.handle_diag_key(key);
            return Vec::new();
        }
        // r12-attn: the inbox takes every key while in front.
        if let Some(effects) = self.inbox_key(key, crossterm::event::KeyModifiers::NONE) {
            return effects;
        }
        if self.cost.open.is_some() {
            self.handle_cost_key(key); // r12-cost
            return Vec::new();
        }
        // r13-diff: the diff sheet takes every key while open.
        if let Some(effects) = self.diff_sheet_key(key, crossterm::event::KeyModifiers::NONE) {
            return effects;
        }
        if self.mode == Mode::Normal
            && matches!(
                key,
                KeyCode::Char('/' | 'j' | 'k' | 'G' | 'p' | 'R' | '1'..='5')
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Enter
            )
        {
            self.cancel_pending_restore();
        }
        match self.mode {
            Mode::Help => self.handle_key_help(key),
            Mode::Search => self.handle_key_search(key),
            Mode::Rename => self.handle_key_rename(key),
            Mode::Normal => self.handle_key_normal(key),
            Mode::QuickSwitch => self.handle_quick_key(key),
            Mode::PreviewFind => self.handle_find_key(key),
            Mode::CopyPicker => self.handle_copy_key(key),
            Mode::Worksets => self.handle_worksets_key(key),
            Mode::WorksetEdit => self.handle_workset_edit_key(key),
            Mode::Reader => self.handle_reader_key(key),
            Mode::ReaderFind => self.handle_reader_find(key),
            Mode::ReaderCopy => self.handle_reader_copy(key),
            Mode::BodySearch => self.handle_body_search_key(key),
            Mode::Library => self.handle_library_key(key),
            Mode::FilterEdit => self.handle_filter_edit(key),
            Mode::Palette => self.handle_palette_key(key),
            Mode::NewSession => self.handle_new_key(key),
            Mode::Compose => self.handle_compose_key(key),
            Mode::ActionPending => self.handle_pending_action_key(key),
            Mode::ArchiveConfirm => self.handle_archive_key(key),
            Mode::Export => self.handle_export_key(key),
            Mode::Artifacts => self.handle_artifacts_key(key),
            Mode::ArtifactAction => self.handle_artifact_action_key(key),
        }
    }

    /// A key press clears an error that was already showing: it has been
    /// seen, and the key is the user's next attempt. Errors this key raises
    /// are set afterwards and stay.
    pub fn note_key(&mut self) {
        self.last_input_at = Some(Instant::now());
        if matches!(self.status, StatusMessage::Error(_)) {
            self.status = StatusMessage::None;
        }
    }

    /// In the list and help, a full-width ASCII key acts as its half-width
    /// key; the first one says why once per run.
    pub(crate) fn ime_key(&mut self, key: KeyCode) -> KeyCode {
        let KeyCode::Char(c) = key else {
            return key;
        };
        if !matches!(self.mode, Mode::Normal | Mode::Help) {
            return key;
        }
        let Some(half) = half_width_key(c) else {
            return key;
        };
        if !self.ime_hinted {
            self.ime_hinted = true;
            self.status =
                StatusMessage::Info("IME がオンです — 全角キーを半角として扱いました".into());
        }
        KeyCode::Char(half)
    }

    /// Wheel or keys over the `?` help: moves by `delta` rows, clamped.
    pub fn scroll_help(&mut self, delta: i32) {
        let max = i32::from(self.help_max_scroll());
        self.help_scroll = (i32::from(self.help_scroll) + delta).clamp(0, max) as u16;
    }

    fn help_max_scroll(&self) -> u16 {
        let area = ratatui::layout::Rect::new(0, 0, self.viewport_width, self.viewport_height);
        crate::ui::help_max_scroll(area)
    }

    fn handle_key_help(&mut self, key: KeyCode) -> Vec<Effect> {
        let page = i32::from(self.viewport_height.saturating_sub(4).max(1));
        match key {
            KeyCode::Esc | KeyCode::Char('?' | 'q') => {
                self.mode = Mode::Normal;
                self.help_scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => self.scroll_help(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_help(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_help(page),
            KeyCode::PageUp => self.scroll_help(-page),
            KeyCode::Home | KeyCode::Char('g') => self.help_scroll = 0,
            KeyCode::End | KeyCode::Char('G') => self.help_scroll = self.help_max_scroll(),
            _ => {}
        }
        Vec::new()
    }

    fn handle_key_search(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => {
                self.search_query.clear();
                self.remote_search_active = false;
                self.mode = Mode::Normal;
                self.clamp_selected();
                return self.reset_inventory();
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                self.focus = Focus::List;
                self.clamp_selected();
                // r12-nav: chips alone never start a full-history search.
                self.remote_search_active =
                    !crate::nav_filter::text_part(&self.search_query).is_empty();
                return self.reset_inventory();
            }
            KeyCode::Backspace => {
                remove_last_grapheme(&mut self.search_query);
                self.clamp_selected();
            }
            KeyCode::Char(c) => {
                if self.search_query.chars().count() < MAX_SEARCH_CHARS && !c.is_control() {
                    self.search_query.push(c);
                }
                self.clamp_selected();
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_key_rename(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                self.rename_input.backspace();
            }
            KeyCode::Char(c) => {
                self.rename_input.push(c);
            }
            KeyCode::Enter => {
                let title = self.rename_input.as_str();
                if title.is_empty() {
                    self.status = StatusMessage::Error("title must not be empty".to_string());
                    return Vec::new();
                }
                if let Some(owner) = self.selected_owner() {
                    self.mode = Mode::Normal;
                    let job = BridgeJob {
                        generation: self.generation,
                        kind: JobKind::Rename(owner.clone()),
                        request: bridge::rename_request(
                            &owner,
                            &title,
                            self.config_path.as_deref(),
                        ),
                    };
                    return vec![Effect::Submit(job)];
                }
                self.mode = Mode::Normal;
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_key_normal(&mut self, key: KeyCode) -> Vec<Effect> {
        // r12-nav: marks, bulk/views sheets, scope cycle, `:` palette.
        if let Some(effects) = self.nav_normal_key(key) {
            self.ensure_focus_visible();
            self.ensure_cursor_visible();
            return effects;
        }
        let effects = match key {
            KeyCode::Char('z') => {
                self.toggle_btw_rows(); // r13-btw
                Vec::new()
            }
            KeyCode::Char('q') => {
                self.should_quit = true;
                vec![Effect::Quit]
            }
            KeyCode::Esc => {
                // Closing details must not silently discard an applied filter.
                if self.preview_overlay_active() {
                    self.layout.preview_overlay = false;
                } else if self.focus == Focus::Preview && !self.preview_query.is_empty() {
                    self.preview_query.clear();
                    self.preview_hit_rows.clear();
                } else if !self.search_query.is_empty() {
                    self.search_query.clear();
                    let was_remote =
                        self.remote_search_active || self.accepted_search_query.is_some();
                    self.remote_search_active = false;
                    self.clamp_selected();
                    if was_remote {
                        return self.reset_inventory();
                    }
                }
                Vec::new()
            }
            KeyCode::Char('?') => {
                self.mode = Mode::Help;
                self.help_scroll = 0;
                Vec::new()
            }
            KeyCode::Char('i') => self.open_compose_on_selected(),
            KeyCode::Char('I') => self.jump_to_attention(),
            KeyCode::Char('D') => self.open_diag_sheet(),
            KeyCode::Char('$') => self.open_cost_sheet(), // r12-cost
            KeyCode::Char('-') => self.open_diff_from_list(), // r13-diff
            KeyCode::Char('B') => self.open_box_drawer(), // r10-a
            // r12-attn: inbox, 要対応順, status filter, last box.
            // (`f` stays Preview find and `x` the Sources merge toggle while
            // those panes have focus.)
            KeyCode::Char('U') => self.open_inbox(),
            KeyCode::Char('s') => self.toggle_attention_sort(),
            KeyCode::Char('f') if self.focus != Focus::Preview => self.cycle_status_filter(),
            KeyCode::Char('x') if self.focus != Focus::Scope => self.goto_previous_box(),
            KeyCode::Char('/') => {
                self.mode = Mode::Search;
                self.focus = Focus::List;
                self.layout.preview_overlay = false;
                self.search_query.clear();
                self.remote_search_active = false;
                self.generation += 1;
                self.loading = false;
                self.loading_more = false;
                Vec::new()
            }
            KeyCode::Tab => {
                self.cycle_focus(true);
                Vec::new()
            }
            KeyCode::BackTab => {
                self.cycle_focus(false);
                Vec::new()
            }
            KeyCode::Char(c @ '1'..='5') => self.switch_view(view_for_digit(c)),
            KeyCode::Char('m') => {
                self.markdown_preview = !self.markdown_preview;
                self.preview_scroll = 0;
                self.update_preview_find(false);
                Vec::new()
            }
            KeyCode::Char('M') => {
                self.mouse_enabled = !self.mouse_enabled;
                self.drag_resize = None;
                self.status = StatusMessage::Info(if self.mouse_enabled {
                    "マウス操作オン — M で端末の文字選択に切り替え".into()
                } else {
                    "マウス操作オフ — 端末で文字を選択できます · M で戻す".into()
                });
                Vec::new()
            }
            KeyCode::Char('r') => self.manual_refresh(), // r12-cost
            KeyCode::Char('O') => self.open_reader(),
            KeyCode::Char('F') => self.open_body_search(),
            KeyCode::Char('g') => {
                self.mode = Mode::Library;
                self.desk.library_cursor = 0;
                Vec::new()
            }
            KeyCode::Char('a') => self.open_archive_confirmation(),
            KeyCode::Char('f') if self.focus == Focus::Preview => {
                self.mode = Mode::PreviewFind;
                self.preview_query.clear();
                self.preview_hit_index = 0;
                self.update_preview_find(false);
                Vec::new()
            }
            KeyCode::Char('n')
                if self.focus == Focus::Preview && !self.preview_query.is_empty() =>
            {
                self.next_preview_hit(true);
                Vec::new()
            }
            KeyCode::Char('N')
                if self.focus == Focus::Preview && !self.preview_query.is_empty() =>
            {
                self.next_preview_hit(false);
                Vec::new()
            }
            KeyCode::Char('c') if self.focus == Focus::Preview => self.open_copy_picker(),
            KeyCode::Char('w') => {
                self.layout.preview_overlay = false;
                self.focus = Focus::List;
                self.mode = Mode::Worksets;
                self.workset_cursor = 0;
                Vec::new()
            }
            KeyCode::Char('W') => {
                self.start_workset_edit(None);
                Vec::new()
            }
            KeyCode::Char('n') => self.load_more(),
            KeyCode::Char('p') => self.toggle_pin(),
            KeyCode::Char('R') => {
                self.open_rename_modal();
                Vec::new()
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_focus_cursor(1);
                Vec::new()
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_focus_cursor(-1);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.move_focus_cursor(PAGE_STEP);
                Vec::new()
            }
            KeyCode::PageUp => {
                self.move_focus_cursor(-PAGE_STEP);
                Vec::new()
            }
            KeyCode::Home => {
                self.jump_focus_cursor_to_start();
                Vec::new()
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.jump_focus_cursor_to_end();
                Vec::new()
            }
            KeyCode::Char('[') => {
                self.layout.shrink_sources();
                Vec::new()
            }
            KeyCode::Char(']') => {
                self.layout.grow_sources();
                Vec::new()
            }
            KeyCode::Char('{') => {
                self.layout.shift_balance_toward_preview();
                Vec::new()
            }
            KeyCode::Char('}') => {
                self.layout.shift_balance_toward_sessions();
                Vec::new()
            }
            KeyCode::Char('=') => {
                self.layout.reset_sizes();
                Vec::new()
            }
            KeyCode::Char('b') => {
                self.layout.toggle_sources();
                Vec::new()
            }
            KeyCode::Char('v') => {
                // Below WIDE_THRESHOLD, Preview never has a column to
                // toggle into (see `compute_body_geometry`), so `v` there
                // opens the ad-hoc overlay instead; at/above it, `v` toggles
                // the normal column exactly as before.
                if self.viewport_width >= crate::layout::WIDE_THRESHOLD {
                    self.layout.toggle_preview();
                } else {
                    self.layout.toggle_preview_overlay();
                }
                Vec::new()
            }
            KeyCode::Right | KeyCode::Char('l') if self.focus == Focus::Scope => {
                self.set_scope_expansion(Some(true));
                Vec::new()
            }
            KeyCode::Left | KeyCode::Char('h') if self.focus == Focus::Scope => {
                self.set_scope_expansion(Some(false));
                Vec::new()
            }
            KeyCode::Char(' ') if self.focus == Focus::Scope => {
                self.set_scope_expansion(None);
                Vec::new()
            }
            KeyCode::Char('x') if self.focus == Focus::Scope => {
                self.toggle_merged_view();
                Vec::new()
            }
            KeyCode::Enter => self.activate(),
            _ => Vec::new(),
        };
        self.ensure_focus_visible();
        self.ensure_cursor_visible();
        effects
    }

    /// Focus targets in cycle order, restricted to what's *actually*
    /// visible right now — both explicit `b`/`v` toggles and width-driven
    /// auto-collapse (narrow terminals, or Preview below
    /// [`crate::layout::WIDE_THRESHOLD`] unless its overlay is open).
    /// `List` (Sessions) is never excluded, so this is never empty.
    fn visible_focus_targets(&self) -> Vec<Focus> {
        if self.preview_overlay_active() {
            return vec![Focus::Preview];
        }
        let geometry = crate::layout::compute_body_geometry(self.viewport_width, &self.layout);
        let mut targets = vec![Focus::List];
        if geometry.sources_visible {
            targets.push(Focus::Scope);
        }
        if geometry.preview_visible || self.preview_overlay_active() {
            targets.push(Focus::Preview);
        }
        targets
    }

    /// Moves focus to `List` (Sessions, never hidden) if it currently sits
    /// on a pane that is not actually visible — called after every normal-
    /// mode keypress and after every viewport resize, so neither an
    /// explicit toggle nor a width change can ever trap focus on a pane
    /// nobody can see.
    fn ensure_focus_visible(&mut self) {
        let targets = self.visible_focus_targets();
        if !targets.contains(&self.focus) {
            self.focus = targets[0];
        }
        self.preview_scroll = self.preview_scroll.min(self.preview_max_scroll());
    }

    fn cycle_focus(&mut self, forward: bool) {
        let targets = self.visible_focus_targets();
        let len = targets.len();
        let current = targets.iter().position(|f| *f == self.focus).unwrap_or(0);
        let next = if forward {
            (current + 1) % len
        } else {
            (current + len - 1) % len
        };
        self.focus = targets[next];
    }

    /// Routes j/k/arrow/PageUp/PageDown to whichever pane currently has
    /// focus: Sessions/Scope move a selection index, Preview scrolls text.
    fn move_focus_cursor(&mut self, delta: i64) {
        match self.focus {
            Focus::List | Focus::Scope => self.move_selection(delta),
            Focus::Preview => self.scroll_preview(delta),
        }
    }

    fn jump_focus_cursor_to_start(&mut self) {
        match self.focus {
            Focus::List => {
                self.selected = 0;
                self.mark_selection_changed();
            }
            Focus::Scope => self.scope_selected = 0,
            Focus::Preview => self.preview_scroll = 0,
        }
    }

    fn jump_focus_cursor_to_end(&mut self) {
        match self.focus {
            Focus::List => {
                self.selected = self.visible_rows().len().saturating_sub(1);
                self.mark_selection_changed();
            }
            Focus::Scope => self.scope_selected = self.scope_rows().len().saturating_sub(1),
            Focus::Preview => self.preview_scroll = self.preview_max_scroll(),
        }
    }

    fn scroll_preview(&mut self, delta: i64) {
        let max = self.preview_max_scroll() as i64;
        let next = (self.preview_scroll as i64 + delta).clamp(0, max);
        self.preview_scroll = next as u16;
    }

    fn move_selection(&mut self, delta: i64) {
        match self.focus {
            Focus::List => {
                let len = self.visible_rows().len();
                if len == 0 {
                    self.selected = 0;
                    return;
                }
                let next = self.selected as i64 + delta;
                self.selected = next.clamp(0, len as i64 - 1) as usize;
                self.mark_selection_changed();
            }
            Focus::Scope => {
                let len = self.scope_rows().len();
                if len == 0 {
                    self.scope_selected = 0;
                    return;
                }
                let next = self.scope_selected as i64 + delta;
                self.scope_selected = next.clamp(0, len as i64 - 1) as usize;
            }
            Focus::Preview => self.scroll_preview(delta),
        }
    }

    fn clamp_selected(&mut self) {
        let len = self.visible_rows().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
        self.mark_selection_changed();
    }

    fn activate(&mut self) -> Vec<Effect> {
        match self.focus {
            Focus::Scope => {
                if let Some(scope) = self.scope_rows().get(self.scope_selected).cloned() {
                    self.expand_on_select(&scope, false);
                    self.scope = scope;
                    self.active_workset = None;
                }
                self.focus = Focus::List;
                self.clamp_selected();
                Vec::new()
            }
            Focus::List => {
                if let Some(owner) = self.selected_owner() {
                    let job = BridgeJob {
                        generation: self.generation,
                        kind: JobKind::Open(owner.clone()),
                        request: bridge::open_request(&owner, self.config_path.as_deref()),
                    };
                    vec![Effect::Submit(job)]
                } else {
                    Vec::new()
                }
            }
            Focus::Preview => Vec::new(),
        }
    }

    fn switch_view(&mut self, view: View) -> Vec<Effect> {
        self.view = view;
        self.offset = 0;
        self.selected = 0;
        self.loading_more = false;
        self.generation += 1;
        self.loading = true;
        vec![Effect::Submit(self.inventory_job(0, false))]
    }

    fn reset_inventory(&mut self) -> Vec<Effect> {
        self.offset = 0;
        self.selected = 0;
        self.loading_more = false;
        self.generation += 1;
        self.loading = true;
        vec![Effect::Submit(self.inventory_job(0, false))]
    }

    /// Called once at startup: shows the first frame immediately (the
    /// caller renders before this returns any results), then asks for a
    /// fast cached snapshot followed by a live fetch. Both share one
    /// generation, so the live result naturally supersedes the cached one
    /// once it lands.
    pub fn initial_load(&mut self) -> Vec<Effect> {
        self.loading_more = false;
        self.generation += 1;
        self.loading = true;
        vec![
            Effect::Submit(self.inventory_job(0, true)),
            Effect::Submit(self.inventory_job(0, false)),
        ]
    }

    fn refresh(&mut self) -> Vec<Effect> {
        self.loading_more = false;
        self.generation += 1;
        self.loading = true;
        for mutation in &mut self.uncertain_mutations {
            mutation.verification_generation = Some(self.generation);
        }
        let mut job = self.inventory_job(self.offset, false);
        if let Some(mutation) = self.uncertain_mutations.first() {
            job.request["restore_owner"] = serde_json::json!(mutation.owner);
        }
        vec![Effect::Submit(job)]
    }

    fn load_more(&mut self) -> Vec<Effect> {
        if !self.has_more || self.loading_more {
            return Vec::new();
        }
        self.loading_more = true;
        self.offset += self.limit as u64;
        self.generation += 1;
        self.loading = true;
        vec![Effect::Submit(self.inventory_job(self.offset, false))]
    }

    fn toggle_pin(&mut self) -> Vec<Effect> {
        let Some(owner) = self.selected_owner() else {
            return Vec::new();
        };
        let current_pinned = self
            .sessions
            .iter()
            .find(|s| s.owner_key() == owner)
            .map(|s| s.pinned)
            .unwrap_or(false);
        let job = BridgeJob {
            generation: self.generation,
            kind: JobKind::Pin(owner.clone()),
            request: bridge::pin_request(&owner, !current_pinned, self.config_path.as_deref()),
        };
        vec![Effect::Submit(job)]
    }

    fn open_rename_modal(&mut self) {
        if let Some(owner) = self.selected_owner()
            && let Some(row) = self.sessions.iter().find(|s| s.owner_key() == owner)
        {
            self.rename_input = TextInput::from_text(&row.title);
            self.mode = Mode::Rename;
        }
    }

    /// Call once per render tick. Fetches a preview for the current
    /// selection only after it has been stable for [`PREVIEW_DEBOUNCE`],
    /// so flicking through the list with j/k does not fire a request per row.
    pub fn tick(&mut self, now: Instant) -> Vec<Effect> {
        self.expire_status(now);
        let mut effects = self.tick_preview(now);
        effects.extend(self.tick_reader_refresh());
        effects.extend(self.tick_activity(now));
        effects.extend(self.tick_compose());
        effects.extend(self.tick_hosts(now));
        effects.extend(self.tick_conn(now)); // r11-conn
        effects.extend(self.tick_alerts(now)); // r12-attn
        self.look_filter_effects(effects) // r12-look
    }

    /// Info messages vanish [`INFO_STATUS_TTL`] after they first appear;
    /// a changed message restarts the clock. Errors never expire by time.
    fn expire_status(&mut self, now: Instant) {
        match &self.status_seen {
            Some((seen, at)) if *seen == self.status => {
                if matches!(self.status, StatusMessage::Info(_))
                    && now.saturating_duration_since(*at) >= INFO_STATUS_TTL
                {
                    self.status = StatusMessage::None;
                    self.status_seen = Some((StatusMessage::None, now));
                }
            }
            _ => self.status_seen = Some((self.status.clone(), now)),
        }
    }

    fn tick_preview(&mut self, now: Instant) -> Vec<Effect> {
        if self.pending_ui_state.is_some() {
            return Vec::new();
        }
        let current = self.selected_owner();
        if current == self.last_previewed_owner {
            return self.tick_preview_live(current);
        }
        if now.duration_since(self.last_selection_change) < PREVIEW_DEBOUNCE {
            return Vec::new();
        }
        self.last_previewed_owner = current.clone();
        let Some(owner) = current else {
            self.preview = None;
            return Vec::new();
        };
        self.preview_generation += 1;
        self.preview_live_pending = None;
        let cached = !self.cache_bypass.contains(&owner.connection_id);
        self.preview_cached_inflight = cached;
        vec![Effect::Submit(self.preview_job(owner, cached))]
    }

    fn preview_job(&self, owner: OwnerKey, cached: bool) -> BridgeJob {
        let mut request = bridge::preview_request(&owner, self.config_path.as_deref());
        request["include_archived"] = serde_json::json!(self.include_archived);
        if cached {
            request["cached"] = serde_json::json!(true);
        }
        BridgeJob {
            generation: self.preview_generation,
            kind: JobKind::Preview(owner),
            request,
        }
    }

    /// The live read that follows a cached answer, once, same generation.
    fn tick_preview_live(&mut self, current: Option<OwnerKey>) -> Vec<Effect> {
        match (self.preview_live_pending.take(), current) {
            (Some(pending), Some(owner)) if pending == owner => {
                self.preview_cached_inflight = false;
                vec![Effect::Submit(self.preview_job(owner, false))]
            }
            _ => Vec::new(),
        }
    }

    pub fn apply_outcome(&mut self, outcome: BridgeOutcome) {
        match outcome.kind {
            JobKind::Turn => self.apply_turn_event(outcome.generation, outcome.result),
            JobKind::Acp(epoch) => self.apply_acp_event(outcome.generation, epoch, outcome.result),
            JobKind::Inventory => self.apply_inventory(outcome.generation, outcome.result),
            JobKind::Preview(owner) => {
                self.apply_preview(owner, outcome.generation, outcome.result)
            }
            JobKind::Pin(owner) => self.apply_pin(owner, outcome.result),
            JobKind::Rename(owner) => self.apply_rename(owner, outcome.result),
            JobKind::Open(owner) => {
                if outcome
                    .result
                    .as_ref()
                    .is_ok_and(|v| v.get("ok").and_then(|b| b.as_bool()) == Some(true))
                {
                    self.record_recent(owner);
                }
                self.apply_action_status(outcome.result);
            }
            JobKind::QuickInventory => {
                self.apply_quick_inventory(outcome.generation, outcome.result)
            }
            JobKind::Manager => self.apply_action_status(outcome.result),
            JobKind::Files(connection_id, cwd) => {
                self.apply_files(connection_id, cwd, outcome.result)
            }
            JobKind::HsmOpen(owner) => {
                self.apply_operation_result(
                    JobKind::HsmOpen(owner),
                    outcome.generation,
                    outcome.result,
                );
            }
            JobKind::Reader(owner) => self.apply_reader(owner, outcome.generation, outcome.result),
            JobKind::Diagnostics => self.apply_diagnostics(outcome.result),
            JobKind::Usage => self.apply_usage(outcome.result), // r12-cost
            JobKind::GitDiff => self.apply_git_diff(outcome.generation, outcome.result), // r13-diff
            JobKind::Commands(connection_id, profile, quick) => self.apply_slash_commands(
                connection_id,
                profile,
                quick,
                outcome.generation,
                outcome.result,
            ),
            JobKind::CommandsCache => self.apply_slash_cache(outcome.result),
            // r10-b: the recovery view's read-only history reconciliation.
            JobKind::Reconcile(owner) => {
                self.apply_reconcile(owner, outcome.generation, outcome.result)
            }
            // r10-c: Reader bookmarks answer their own owner, quietly on read failure.
            JobKind::BoxStore(op) if op.starts_with("bookmarks_") => {
                self.apply_bookmarks(&op, outcome.result)
            }
            JobKind::BoxStore(op) => self.apply_box_store(&op, outcome.result),
            JobKind::BodySearch => self.apply_body_search(outcome.generation, outcome.result),
            JobKind::Activity(owners) => {
                self.apply_activity(owners, outcome.generation, outcome.result)
            }
            JobKind::New(scope) => {
                self.apply_operation_result(
                    JobKind::New(scope),
                    outcome.generation,
                    outcome.result,
                );
            }
            JobKind::Archive(owner, archived) => {
                self.apply_archive(owner, archived, outcome.generation, outcome.result)
            }
            JobKind::Export(owner) => {
                self.apply_operation_result(
                    JobKind::Export(owner),
                    outcome.generation,
                    outcome.result,
                );
            }
            JobKind::Artifacts(owner) => {
                self.apply_artifacts(owner, outcome.generation, outcome.result)
            }
            JobKind::OpenArtifact(owner) => {
                self.apply_operation_result(
                    JobKind::OpenArtifact(owner),
                    outcome.generation,
                    outcome.result,
                );
            }
        }
        self.mark_uncertain_metadata();
    }

    fn apply_inventory(&mut self, generation: u64, result: Result<serde_json::Value, String>) {
        if generation != self.generation {
            return; // superseded by a newer view switch / refresh / load-more
        }
        self.loading = false;
        let was_loading_more = self.loading_more;
        self.loading_more = false;
        match result {
            Ok(value) => match serde_json::from_value::<InventoryResponse>(value) {
                Ok(parsed) if parsed.ok => {
                    self.uncertain_mutations.retain(|mutation| {
                        !(mutation.verification_generation == Some(generation)
                            && !parsed.cached
                            && parsed
                                .sessions
                                .iter()
                                .any(|row| row.owner_key() == mutation.owner && !row.stale)
                            && !parsed.sources.iter().any(|source| {
                                source.id == mutation.owner.connection_id
                                    && (source.stale || !source.reachable || source.error.is_some())
                            }))
                    });
                    let selected_owner = self.selected_owner();
                    if was_loading_more {
                        model::merge_sessions(&mut self.sessions, parsed.sessions);
                    } else {
                        self.sessions.clear();
                        model::merge_sessions(&mut self.sessions, parsed.sessions);
                    }
                    self.remap_verified_owners();
                    self.sources = parsed.sources;
                    if !parsed.cached {
                        self.note_inventory_hosts(parsed.ssh_mux);
                    }
                    self.mm_sync = parsed.mm_sync;
                    self.accepted_search_query =
                        self.remote_search_active.then(|| self.search_query.clone());
                    if let Some(index) = selected_owner.and_then(|owner| {
                        let owner = self.verified_logical_owner(&owner);
                        self.visible_rows()
                            .iter()
                            .position(|row| row.owner_key() == owner)
                    }) {
                        self.selected = index;
                    }
                    if let Some(state) = self.pending_ui_state.clone()
                        && (!parsed.cached
                            || state.selected_owner.as_ref().is_some_and(|owner| {
                                self.visible_rows()
                                    .iter()
                                    .any(|row| row.owner_key() == *owner)
                            }))
                    {
                        state.restore_inventory(self);
                        self.cancel_pending_restore();
                    }
                    if let Some(index) = self
                        .scope_rows()
                        .iter()
                        .position(|scope| scope == &self.scope)
                    {
                        self.scope_selected = index;
                    }
                    self.total_matching = parsed.total_matching;
                    self.has_more = parsed.has_more;
                    self.clamp_selected();
                    self.status = StatusMessage::None;
                }
                Ok(parsed) => {
                    self.status = StatusMessage::Error(
                        parsed
                            .error
                            .unwrap_or_else(|| "inventory request failed".to_string()),
                    );
                }
                Err(e) => {
                    self.status =
                        StatusMessage::Error(format!("malformed inventory response: {e}"));
                }
            },
            Err(e) => self.status = StatusMessage::Error(e),
        }
    }

    fn apply_preview(
        &mut self,
        owner: OwnerKey,
        generation: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if generation != self.preview_generation {
            return; // a newer selection has already superseded this request
        }
        if self.selected_owner().as_ref() != Some(&owner) {
            return;
        }
        let was_cached = std::mem::take(&mut self.preview_cached_inflight);
        let mut offline = false;
        let coords = result.as_ref().ok().map(hosts_app::preview_coords);
        let error = match result {
            Ok(value) => match serde_json::from_value::<PreviewResponse>(value) {
                Ok(parsed) if parsed.ok => {
                    let cache = parsed.cache.clone().unwrap_or_default();
                    self.note_cache_answer(&owner, was_cached, &cache);
                    if cache.state == "bypass" {
                        self.cache_bypass.insert(owner.connection_id.clone());
                    }
                    if was_cached && cache.wants_live() {
                        self.preview_live_pending = Some(owner.clone());
                        if !cache.is_hit() {
                            return;
                        }
                    }
                    if let Some(coords) = coords {
                        self.hosts.preview_coords.insert(owner.clone(), coords);
                    }
                    if !(was_cached && cache.is_hit()) {
                        self.confirm_thread_snapshots(&owner, &parsed.messages);
                        self.note_saved_prompts(&owner, &parsed.messages);
                    }
                    self.preview = Some(PreviewState {
                        owner,
                        messages: parsed.messages,
                        truncated: parsed.truncated,
                        cache: if was_cached && cache.is_hit() {
                            model::CacheBadge::Refreshing
                        } else {
                            model::CacheBadge::None
                        },
                    });
                    self.update_preview_find(false);
                    return;
                }
                Ok(parsed) => {
                    offline = parsed.kind.as_deref() == Some("unreachable");
                    parsed
                        .error
                        .unwrap_or_else(|| "preview request failed".to_string())
                }
                Err(e) => format!("malformed preview response: {e}"),
            },
            Err(e) => e,
        };
        if offline && !was_cached {
            self.hosts.offline_owners.insert(owner.clone());
        }
        if was_cached {
            // A cache that cannot answer is never the result; read live.
            self.preview_live_pending = Some(owner);
            return;
        }
        match &mut self.preview {
            Some(preview) if preview.owner == owner && preview.cache != model::CacheBadge::None => {
                preview.cache = model::CacheBadge::Failed(model::short_cache_reason(&error));
            }
            _ => self.status = StatusMessage::Error(error),
        }
    }

    fn apply_pin(&mut self, owner: OwnerKey, result: Result<serde_json::Value, String>) {
        let selected_owner = self.selected_owner();
        match result {
            Ok(value) => match serde_json::from_value::<ActionResponse>(value) {
                Ok(parsed) if parsed.ok => {
                    if let Some(row) = self.sessions.iter_mut().find(|s| s.owner_key() == owner)
                        && let Some(pinned) = parsed.pinned
                    {
                        row.pinned = pinned;
                    }
                    self.invalidate_read_snapshots();
                    model::sort_sessions(&mut self.sessions);
                    if let Some(index) = selected_owner.and_then(|selected| {
                        self.visible_rows()
                            .iter()
                            .position(|row| row.owner_key() == selected)
                    }) {
                        self.selected = index;
                        self.ensure_cursor_visible();
                    }
                    self.status = StatusMessage::None;
                }
                Ok(parsed) => {
                    self.status = StatusMessage::Error(
                        parsed.error.unwrap_or_else(|| "pin failed".to_string()),
                    );
                }
                Err(e) => {
                    self.status = StatusMessage::Error(format!("malformed pin response: {e}"))
                }
            },
            Err(e) => self.status = StatusMessage::Error(e),
        }
        if let StatusMessage::Error(error) = &self.status {
            self.record_uncertain_mutation(owner, error.clone());
        }
    }

    fn apply_rename(&mut self, owner: OwnerKey, result: Result<serde_json::Value, String>) {
        match result {
            Ok(value) => match serde_json::from_value::<ActionResponse>(value) {
                Ok(parsed) if parsed.ok => {
                    if let Some(row) = self.sessions.iter_mut().find(|s| s.owner_key() == owner)
                        && let Some(title) = parsed.title
                    {
                        row.title = title;
                    }
                    self.invalidate_read_snapshots();
                    self.status = StatusMessage::None;
                }
                Ok(parsed) => {
                    self.status = StatusMessage::Error(
                        parsed.error.unwrap_or_else(|| "rename failed".to_string()),
                    );
                }
                Err(e) => {
                    self.status = StatusMessage::Error(format!("malformed rename response: {e}"))
                }
            },
            Err(e) => self.status = StatusMessage::Error(e),
        }
        if let StatusMessage::Error(error) = &self.status {
            self.record_uncertain_mutation(owner, error.clone());
        }
    }

    fn record_uncertain_mutation(&mut self, owner: OwnerKey, error: String) {
        self.invalidate_read_snapshots();
        self.uncertain_mutations
            .retain(|mutation| mutation.owner != owner);
        self.uncertain_mutations.push(UncertainMutation {
            owner,
            error,
            verification_generation: None,
        });
    }

    fn mark_uncertain_metadata(&mut self) {
        for mutation in &self.uncertain_mutations {
            for row in self.sessions.iter_mut().chain(&mut self.quick_rows) {
                if row.owner_key() == mutation.owner {
                    row.stale = true;
                }
            }
        }
        if let Some(mutation) = self.uncertain_mutations.first() {
            self.status = StatusMessage::Error(format!(
                "{}; selected metadata may have committed; refresh (r)",
                mutation.error
            ));
        }
    }

    fn apply_action_status(&mut self, result: Result<serde_json::Value, String>) {
        match result {
            Ok(_) => self.status = StatusMessage::Info("done".to_string()),
            Err(e) => self.status = StatusMessage::Error(e),
        }
    }
}

fn view_for_digit(c: char) -> View {
    match c {
        '1' => View::Conversations,
        '2' => View::Messaging,
        '3' => View::Cron,
        '4' => View::Subagents,
        _ => View::All,
    }
}

#[cfg(test)]
mod grapheme_deletion_tests {
    use super::{TextInput, remove_last_grapheme};

    #[test]
    fn backspace_removes_one_visible_character_in_titles_and_search() {
        for suffix in ["は\u{3099}", "a\u{301}", "👩\u{200d}💻"] {
            let mut query = format!("前{suffix}");
            let mut title = TextInput::from_text(&query);
            title.backspace();
            remove_last_grapheme(&mut query);
            assert_eq!(title.as_str(), "前");
            assert_eq!(query, "前");
        }
        let mut empty = String::new();
        remove_last_grapheme(&mut empty);
        assert!(empty.is_empty());
    }
}
