//! Round 12 "cost" slice: the context gauge helpers (`文脈 N%`, the
//! compression command this host advertises, `Ctrl-X %` which only fills
//! the box, the `圧縮中…` timer of a compression turn).
use super::hosts_app::short_duration;
use super::*;
use serde_json::Value;

/// The gauge turns yellow here and the hint line appears.
pub const CONTEXT_WARN_PCT: u64 = 80;
/// ...and red/bold here.
pub const CONTEXT_ALERT_PCT: u64 = 90;
pub const DRAFT_KEPT_NOTE: &str = "下書きがあるため入力しませんでした";

pub const NO_COMPRESS_NOTE: &str = "このホストの Hermes には圧縮コマンドがありません";

/// `/compress`, or `/compact` when the advertised commands carry only that
/// older name; `None` when a known list has neither. An unknown list keeps
/// `/compress`.
pub fn compress_command_in(list: Option<&[SlashCommand]>) -> Option<&'static str> {
    let Some(list) = list else {
        return Some("/compress");
    };
    let has = |n: &str| list.iter().any(|x| x.name == n);
    if has("compress") {
        Some("/compress")
    } else if has("compact") {
        Some("/compact")
    } else {
        None
    }
}

impl TurnThread {
    pub fn compress_command(&self) -> Option<&'static str> {
        compress_command_in(self.commands.as_deref())
    }
}

impl Turn {
    /// A turn whose prompt is the compression command: its wait is the
    /// compaction itself, not a stall.
    pub fn compacting(&self) -> bool {
        let p = self.prompt.trim_start();
        ["/compress", "/compact"].iter().any(|c| {
            p.strip_prefix(c)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        })
    }
}

impl App {
    /// `Ctrl-X %`: puts the host's compression command into an empty box.
    /// Never sends, never replaces a draft.
    pub(super) fn fill_compress(&mut self) {
        if self.compose.target.is_none() {
            self.status = StatusMessage::Info("ボックスがありません".into());
            return;
        }
        let Some(cmd) = compress_command_in(self.compose_commands()) else {
            self.status = StatusMessage::Info(NO_COMPRESS_NOTE.into());
            return;
        };
        if !self.compose.input.is_empty() {
            self.status = StatusMessage::Info(DRAFT_KEPT_NOTE.into());
            return;
        }
        self.compose.input.set(cmd);
        self.input_changed();
        self.status = StatusMessage::Info(format!("{cmd} を入れました (送るのは Enter)"));
    }
}

// ------------------------------------------------------------ host strip v2

/// The host strip / diagnostics word for a bridge `error_kind`.
pub fn failure_word(kind: &str) -> &'static str {
    match kind {
        "auth" => "認証失敗",
        "timeout" => "タイムアウト",
        "unreachable" => "接続不可",
        "version" => "版不一致",
        _ => "切断",
    }
}

impl App {
    /// `r` in the list: the user's explicit refresh, which also retries a
    /// host paused after an auth failure (automatic refreshes never do).
    pub(super) fn manual_refresh(&mut self) -> Vec<Effect> {
        let mut effects = self.refresh();
        for e in &mut effects {
            if let Effect::Submit(job) = e
                && matches!(job.kind, JobKind::Inventory)
            {
                job.request["retry_auth"] = serde_json::json!(true);
            }
        }
        effects
    }

    pub(super) fn host_failure_word(&self, host: &str) -> Option<&'static str> {
        let s = self.sources.iter().find(|s| s.id == host)?;
        (!s.reachable)
            .then(|| s.error_kind.as_deref().map(failure_word))
            .flatten()
    }

    /// Extra diagnostics rows for one host: reason, auth pause, version.
    pub(super) fn host_diag_extra(&self, host: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Some(s) = self.sources.iter().find(|s| s.id == host) else {
            return out;
        };
        if let Some(word) = self.host_failure_word(host) {
            out.push(format!("  理由: {word}"));
        }
        let now = crate::model::epoch_now();
        if let Some(until) = s.backoff_until.filter(|u| *u > now) {
            out.push(format!(
                "  自動再試行は停止中 (あと {} · r で今すぐ再試行)",
                short_duration(Duration::from_secs_f64(until - now))
            ));
        }
        if let Some(v) = &s.hermes_version {
            let local = self
                .sources
                .iter()
                .find(|x| x.kind == "local" || x.id == "local")
                .filter(|x| x.id != s.id)
                .and_then(|x| x.hermes_version.as_ref().map(|lv| (x.id.clone(), lv)));
            match local {
                Some((lid, lv)) if lv != v => {
                    out.push(format!("  Hermes {v} ({lid} の {lv} と異なる)"))
                }
                _ => out.push(format!("  Hermes {v}")),
            }
        }
        out
    }
}

// ------------------------------------------------------------ cost sheet

pub const COST_SHEET_TITLE: &str = "費用とトークン";
const WINDOWS: [(&str, &str); 3] = [("today", "今日"), ("7d", "7日"), ("30d", "30日")];
const TOKEN_FIELDS: [(&str, &str); 5] = [
    ("input_tokens", "入力"),
    ("output_tokens", "出力"),
    ("cache_read_tokens", "キャッシュ読"),
    ("cache_write_tokens", "キャッシュ書"),
    ("reasoning_tokens", "推論"),
];

/// How the sheet groups its rows (Tab cycles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CostGroup {
    #[default]
    Host,
    Profile,
    Model,
}

impl CostGroup {
    fn next(self) -> Self {
        match self {
            Self::Host => Self::Profile,
            Self::Profile => Self::Model,
            Self::Model => Self::Host,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Host => "ホスト別",
            Self::Profile => "プロファイル別",
            Self::Model => "モデル別",
        }
    }
}

/// One bridge `usage` row (per host/profile/model/window).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRow {
    pub connection_id: String,
    pub profile: String,
    pub model: Option<String>,
    pub window: String,
    pub sessions: u64,
    pub tokens: [Option<u64>; 5],
    pub cost_usd: Option<f64>,
    pub estimated: u64,
    pub cost_unknown: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageSource {
    pub connection_id: String,
    pub ok: bool,
    pub error: Option<String>,
    pub error_kind: Option<String>,
}

/// The sheet's state; display only, in memory only.
#[derive(Debug, Clone, Default)]
pub struct CostState {
    /// Open, scrolled this many rows.
    pub open: Option<u16>,
    pub loading: bool,
    pub error: Option<String>,
    pub rows: Vec<UsageRow>,
    pub sources: Vec<UsageSource>,
    pub group: CostGroup,
}

/// Sums of usage rows for one window.
#[derive(Debug, Clone, Copy, Default)]
struct Cell {
    cost: Option<f64>,
    estimated: bool,
    unknown: u64,
    tokens: [Option<u64>; 5],
}

impl Cell {
    fn add(&mut self, r: &UsageRow) {
        if let Some(c) = r.cost_usd.filter(|c| c.is_finite() && *c >= 0.0) {
            self.cost = Some(self.cost.unwrap_or(0.0) + c);
        }
        self.estimated |= r.estimated > 0;
        self.unknown += r.cost_unknown;
        for (sum, v) in self.tokens.iter_mut().zip(r.tokens) {
            if let Some(v) = v {
                *sum = Some(sum.unwrap_or(0) + v);
            }
        }
    }
}

/// `$0.40`, `≈$0.65` when any estimate is in it, `—` when nothing is known.
pub fn cost_text(cost: Option<f64>, estimated: bool) -> String {
    match cost {
        Some(c) => format!("{}${c:.2}", if estimated { "≈" } else { "" }),
        None => "—".into(),
    }
}

fn parse_usage(v: &Value) -> Result<(Vec<UsageRow>, Vec<UsageSource>), String> {
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("usage failed")
            .to_string());
    }
    let s = |x: &Value, k: &str| x.get(k).and_then(Value::as_str).map(sanitize_for_display);
    let n = |x: &Value, k: &str| x.get(k).and_then(Value::as_u64);
    let rows = v
        .get("rows")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    let window = s(r, "window")?;
                    WINDOWS.iter().any(|(w, _)| *w == window).then_some(())?;
                    Some(UsageRow {
                        connection_id: s(r, "connection_id")?,
                        profile: s(r, "profile")?,
                        model: s(r, "model").filter(|m| !m.is_empty()),
                        window,
                        sessions: n(r, "sessions").unwrap_or(0),
                        tokens: TOKEN_FIELDS.map(|(k, _)| n(r, k)),
                        cost_usd: r.get("cost_usd").and_then(Value::as_f64),
                        estimated: n(r, "estimated").unwrap_or(0),
                        cost_unknown: n(r, "cost_unknown").unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let sources = v
        .get("sources")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    Some(UsageSource {
                        connection_id: s(x, "connection_id")?,
                        ok: x.get("ok").and_then(Value::as_bool) == Some(true),
                        error: s(x, "error"),
                        error_kind: s(x, "error_kind"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((rows, sources))
}

/// Local midnight `days_back` days ago, as epoch seconds.
fn local_midnight(days_back: i64) -> f64 {
    use chrono::{Duration as CDuration, Local, TimeZone};
    let day = Local::now().date_naive() - CDuration::days(days_back);
    let midnight = day.and_hms_opt(0, 0, 0).expect("valid midnight");
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map(|t| t.timestamp() as f64)
        .unwrap_or_else(|| crate::model::epoch_now() - days_back as f64 * 86400.0)
}

impl App {
    /// `$` in the list: opens the sheet and asks the bridge's read-only
    /// `usage` op (metadata lane). Display only; nothing is ever blocked.
    pub(super) fn open_cost_sheet(&mut self) -> Vec<Effect> {
        self.cost.open = Some(0);
        self.cost.loading = true;
        self.cost.error = None;
        let mut request = serde_json::json!({"op": "usage", "windows": {
            "today": local_midnight(0), "7d": local_midnight(6), "30d": local_midnight(29)}});
        if let Some(path) = &self.config_path {
            request["config_path"] = serde_json::json!(path);
        }
        vec![Effect::Submit(BridgeJob {
            generation: 0,
            kind: JobKind::Usage,
            request,
        })]
    }

    pub(super) fn apply_usage(&mut self, result: Result<Value, String>) {
        self.cost.loading = false;
        match result.and_then(|v| parse_usage(&v)) {
            Ok((rows, sources)) => {
                self.cost.error = None;
                self.cost.rows = rows;
                self.cost.sources = sources;
            }
            Err(e) => self.cost.error = Some(e),
        }
    }

    /// Every key is taken while the sheet is open.
    pub(super) fn handle_cost_key(&mut self, key: KeyCode) {
        let Some(scroll) = self.cost.open else {
            return;
        };
        let max = self.cost_sheet_lines().len().saturating_sub(1) as u16;
        self.cost.open = match key {
            KeyCode::Esc | KeyCode::Char('q' | '$') => None,
            KeyCode::Tab => {
                self.cost.group = self.cost.group.next();
                Some(0)
            }
            KeyCode::Char('r') if !self.cost.loading => {
                let fx = self.open_cost_sheet();
                self.compose.pending.extend(fx);
                Some(0)
            }
            KeyCode::Down | KeyCode::Char('j') => Some((scroll + 1).min(max)),
            KeyCode::Up | KeyCode::Char('k') => Some(scroll.saturating_sub(1)),
            KeyCode::PageDown => Some((scroll + 10).min(max)),
            KeyCode::PageUp => Some(scroll.saturating_sub(10)),
            KeyCode::Home | KeyCode::Char('g') => Some(0),
            _ => Some(scroll),
        };
    }

    fn cost_cells<'a>(rows: impl Iterator<Item = &'a UsageRow>) -> [Cell; 3] {
        let mut cells = [Cell::default(); 3];
        for r in rows {
            if let Some(i) = WINDOWS.iter().position(|(w, _)| *w == r.window) {
                cells[i].add(r);
            }
        }
        cells
    }

    fn cost_summary(name: &str, cells: &[Cell; 3]) -> String {
        let parts: Vec<String> = WINDOWS
            .iter()
            .zip(cells)
            .map(|((_, label), c)| format!("{label} {}", cost_text(c.cost, c.estimated)))
            .collect();
        let unknown = cells[2].unknown;
        let tail = if unknown > 0 {
            format!(" (+不明 {unknown})")
        } else {
            String::new()
        };
        format!("{name} — {}{tail}", parts.join(" · "))
    }

    fn token_summary(cell: &Cell) -> Option<String> {
        let parts: Vec<String> = TOKEN_FIELDS
            .iter()
            .zip(cell.tokens)
            .filter_map(|((_, label), v)| {
                v.map(|v| format!("{label} {}", crate::activity::format_tokens(v)))
            })
            .collect();
        (!parts.is_empty()).then(|| format!("  トークン 30日: {}", parts.join(" · ")))
    }

    /// The sheet's text, one entry per row (already sanitized).
    pub fn cost_sheet_lines(&self) -> Vec<String> {
        let mut out = vec![
            "セッションの開始日で集計 · ≈ は推定を含む · — は不明 (0 ではありません)".to_string(),
            String::new(),
        ];
        if self.cost.loading {
            out.push("読み込み中…".into());
        }
        if let Some(e) = &self.cost.error {
            out.push(format!(
                "取得できません: {}",
                crate::model::short_cache_reason(e)
            ));
        }
        if !self.cost.rows.is_empty() || !self.cost.sources.is_empty() {
            let total = Self::cost_cells(self.cost.rows.iter());
            out.push(Self::cost_summary("合計", &total));
            out.extend(Self::token_summary(&total[2]));
            out.push(String::new());
            out.push(format!("{} (Tab で切替)", self.cost.group.label()));
            let key = |r: &UsageRow| match self.cost.group {
                CostGroup::Host => r.connection_id.clone(),
                CostGroup::Profile => format!("{}/{}", r.connection_id, r.profile),
                CostGroup::Model => r.model.clone().unwrap_or_else(|| "(モデル不明)".into()),
            };
            let mut groups: std::collections::BTreeMap<String, Vec<&UsageRow>> = Default::default();
            for r in &self.cost.rows {
                groups.entry(key(r)).or_default().push(r);
            }
            for (name, rows) in &groups {
                let cells = Self::cost_cells(rows.iter().copied());
                out.push(Self::cost_summary(name, &cells));
                out.extend(Self::token_summary(&cells[2]));
            }
            if groups.is_empty() {
                out.push("この 30 日の記録はありません".into());
            }
            for s in self.cost.sources.iter().filter(|s| !s.ok) {
                let why = s
                    .error_kind
                    .as_deref()
                    .map(failure_word)
                    .map(str::to_string)
                    .or_else(|| s.error.as_deref().map(crate::model::short_cache_reason))
                    .unwrap_or_else(|| "不明".into());
                out.push(format!("{} — 取得できません: {why}", s.connection_id));
            }
        }
        out.iter()
            .map(|l| sanitize_for_display(l).chars().take(240).collect())
            .collect()
    }

    /// `費用: ≈$1.50 · 入力 12k / 出力 678` for a list row, when anything
    /// about its usage is known.
    pub fn session_cost_line(&self, row: &crate::model::SessionRow) -> Option<String> {
        if row.cost_usd.is_none() && row.input_tokens.is_none() && row.output_tokens.is_none() {
            return None;
        }
        let cost = match row.cost_usd {
            Some(c) => cost_text(Some(c), row.cost_kind.as_deref() != Some("actual")),
            None => "不明".into(),
        };
        let tok = |v: Option<u64>| v.map_or("?".into(), crate::activity::format_tokens);
        Some(format!(
            "費用: {cost} · 入力 {} / 出力 {}",
            tok(row.input_tokens),
            tok(row.output_tokens)
        ))
    }
}
