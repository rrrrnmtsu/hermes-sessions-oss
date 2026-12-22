//! r13-diff: the read-only per-session diff review sheet (`-` in the list,
//! `Ctrl-X -` in the box). The bridge's `git_diff` op reads the session's
//! cwd on its own host (uncommitted changes, or the whole branch against its
//! merge-base); this sheet only displays it. `c` appends a `path:lines`
//! reference and the hunk to the box draft — never replaces it, never sends.
use super::compose_app::{gateway_owned, literal_abs_path};
use super::*;
use serde_json::Value;

pub const DIFF_SHEET_TITLE: &str = "変更";
/// Hunk lines copied into a draft at most; the rest is counted.
const MAX_COMMENT_LINES: usize = 60;
const H_STEP: u16 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffMode {
    #[default]
    Worktree,
    Branch,
}

impl DiffMode {
    fn wire(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::Branch => "branch",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Worktree => "未コミット",
            Self::Branch => "ブランチ全体",
        }
    }

    fn toggled(self) -> Self {
        match self {
            Self::Worktree => Self::Branch,
            Self::Branch => Self::Worktree,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: u64,
    pub old_lines: u64,
    pub new_start: u64,
    pub new_lines: u64,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiffFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub section: String,
    pub added: Option<u64>,
    pub deleted: Option<u64>,
    pub binary: bool,
    pub hunks: Vec<DiffHunk>,
}

impl DiffFile {
    /// `+2 −1`, `バイナリ`, or nothing for an untracked file.
    pub fn counts(&self) -> String {
        if self.binary {
            return "バイナリ".into();
        }
        match (self.added, self.deleted) {
            (Some(a), Some(d)) => format!("+{a} −{d}"),
            _ => String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiffData {
    pub repo_root: String,
    pub branch: Option<String>,
    pub head: Option<(String, String)>,
    pub base: Option<(String, String)>,
    pub files: Vec<DiffFile>,
    pub truncated: bool,
}

/// What a body row is, for colour and for the jumps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffRowKind {
    Section,
    File(usize),
    Hunk(usize),
    Add,
    Del,
    Context,
    Note,
}

#[derive(Debug, Clone)]
pub struct DiffSheet {
    pub connection_id: String,
    pub cwd: String,
    /// Where `c` appends; `None` (with the reason) when the row has no box.
    pub target: Result<ComposeTarget, String>,
    pub mode: DiffMode,
    pub generation: u64,
    pub loading: bool,
    pub error: Option<String>,
    pub data: Option<DiffData>,
    pub scroll: u16,
    pub hscroll: u16,
    /// Selected hunk (index over every file's hunks, in order).
    pub hunk: Option<usize>,
    /// Selected file.
    pub file: usize,
}

#[derive(Debug, Clone, Default)]
pub struct DiffState {
    pub sheet: Option<DiffSheet>,
    generation: u64,
}

fn parse_diff(v: &Value) -> Result<DiffData, String> {
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("diff failed")
            .to_string());
    }
    let s = |x: &Value, k: &str| {
        x.get(k)
            .and_then(Value::as_str)
            .map(|t| sanitize_for_display(t).replace(['\n', '\r'], " "))
    };
    let n = |x: &Value, k: &str| x.get(k).and_then(Value::as_u64);
    let pair = |x: &Value, a: &str, b: &str| {
        x.as_object()
            .map(|_| (s(x, a).unwrap_or_default(), s(x, b).unwrap_or_default()))
    };
    let files = v
        .get("files")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    let path = s(f, "path").filter(|p| !p.is_empty())?;
                    let hunks = f
                        .get("hunks")
                        .and_then(Value::as_array)
                        .map(|hs| {
                            hs.iter()
                                .filter_map(|h| {
                                    Some(DiffHunk {
                                        header: s(h, "header")?,
                                        old_start: n(h, "old_start")?,
                                        old_lines: n(h, "old_lines")?,
                                        new_start: n(h, "new_start")?,
                                        new_lines: n(h, "new_lines")?,
                                        lines: h
                                            .get("lines")
                                            .and_then(Value::as_array)?
                                            .iter()
                                            .filter_map(|l| {
                                                l.as_str().map(|t| {
                                                    sanitize_for_display(t)
                                                        .replace(['\n', '\r'], "")
                                                        .replace('\t', "    ")
                                                })
                                            })
                                            .collect(),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(DiffFile {
                        path,
                        old_path: s(f, "old_path"),
                        status: s(f, "status").unwrap_or_else(|| "?".into()),
                        section: s(f, "section").unwrap_or_default(),
                        added: n(f, "added"),
                        deleted: n(f, "deleted"),
                        binary: f.get("binary").and_then(Value::as_bool) == Some(true),
                        hunks,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(DiffData {
        repo_root: s(v, "repo_root").unwrap_or_default(),
        branch: s(v, "branch").filter(|b| !b.is_empty()),
        head: v.get("head").and_then(|h| pair(h, "sha", "subject")),
        base: v.get("base").and_then(|h| pair(h, "ref", "sha")),
        files,
        truncated: v.get("truncated").and_then(Value::as_bool) == Some(true),
    })
}

/// The bridge's English error as one plain Japanese line.
pub fn diff_error_text(error: &str) -> String {
    let e = error.to_ascii_lowercase();
    let known = [
        ("not a git repository", "Git リポジトリではありません"),
        (
            "no base branch",
            "比較の基準になるブランチ (origin/HEAD · main · master · upstream) が見つかりません",
        ),
        ("no commits yet", "まだコミットがありません"),
        (
            "no common ancestor",
            "基準ブランチとの共通の祖先がありません",
        ),
        ("timed out", "git が時間内に終わりませんでした"),
        ("git is not installed", "このホストに git がありません"),
        ("not a directory", "作業ディレクトリが見つかりません"),
        ("split index", "split index のリポジトリには未対応です"),
        ("could not parse", "git の出力を読み取れませんでした"),
    ];
    known
        .iter()
        .find(|(k, _)| e.contains(k))
        .map(|(_, ja)| ja.to_string())
        .unwrap_or_else(|| {
            format!(
                "取得できません: {}",
                crate::model::short_cache_reason(error)
            )
        })
}

fn section_label(section: &str) -> &'static str {
    match section {
        "staged" => "ステージ済み",
        "unstaged" => "未ステージ",
        "untracked" => "未追跡 (内容は表示しません)",
        "branch" => "ブランチの変更",
        _ => "その他",
    }
}

impl App {
    pub fn diff_open(&self) -> bool {
        self.diff.sheet.is_some()
    }

    pub fn diff_sheet(&self) -> Option<&DiffSheet> {
        self.diff.sheet.as_ref()
    }

    pub fn diff_selected_hunk(&self) -> Option<usize> {
        self.diff.sheet.as_ref().and_then(|s| s.hunk)
    }

    pub fn diff_selected_file(&self) -> Option<usize> {
        let s = self.diff.sheet.as_ref()?;
        s.data.as_ref().filter(|d| !d.files.is_empty())?;
        Some(s.file)
    }

    /// `d` in the list: the selected row's cwd on its own host.
    pub(super) fn open_diff_from_list(&mut self) -> Vec<Effect> {
        let Some(row) = self.visible_rows().get(self.selected).map(|r| (*r).clone()) else {
            self.status = StatusMessage::Info("セッションが選ばれていません".into());
            return Vec::new();
        };
        let target = if gateway_owned(&row.source) {
            Err(format!(
                "{} のセッションは gateway が返答するため、下書きには入れられません",
                row.source
            ))
        } else {
            Ok(ComposeTarget::Owner(row.owner_key()))
        };
        self.open_diff(row.connection_id.clone(), row.cwd.clone(), target)
    }

    /// `Ctrl-X -` in the box: the box's own session cwd.
    pub(super) fn open_diff_from_box(&mut self) -> Vec<Effect> {
        let Some(target) = self.compose.target.clone() else {
            self.status = StatusMessage::Info("ボックスがありません".into());
            return Vec::new();
        };
        let thread = self.compose_thread();
        let (conn, cwd) = match &target {
            ComposeTarget::Draft(scope) => (scope.connection_id.clone(), scope.cwd.clone()),
            ComposeTarget::Owner(owner) => {
                let row_cwd = self
                    .sessions
                    .iter()
                    .find(|r| r.owner_key() == *owner)
                    .map(|r| r.cwd.clone())
                    .filter(|c| !c.is_empty());
                let cwd = row_cwd
                    .or_else(|| thread.and_then(|t| t.cwd.clone()))
                    .unwrap_or_default();
                (owner.connection_id.clone(), cwd)
            }
            ComposeTarget::Thread(_) => match thread {
                Some(t) => (t.connection_id.clone(), t.cwd.clone().unwrap_or_default()),
                None => (String::new(), String::new()),
            },
        };
        self.open_diff(conn, cwd, Ok(target))
    }

    fn open_diff(
        &mut self,
        connection_id: String,
        cwd: String,
        target: Result<ComposeTarget, String>,
    ) -> Vec<Effect> {
        if connection_id.is_empty() || !literal_abs_path(&cwd) {
            self.status =
                StatusMessage::Info("このセッションの作業ディレクトリが分かりません".into());
            return Vec::new();
        }
        self.diff.sheet = Some(DiffSheet {
            connection_id,
            cwd,
            target,
            mode: DiffMode::Worktree,
            generation: 0,
            loading: true,
            error: None,
            data: None,
            scroll: 0,
            hscroll: 0,
            hunk: None,
            file: 0,
        });
        self.diff_request()
    }

    /// (Re)asks the bridge for the open sheet's mode; older answers are
    /// dropped by generation.
    fn diff_request(&mut self) -> Vec<Effect> {
        self.diff.generation += 1;
        let generation = self.diff.generation;
        let Some(sheet) = self.diff.sheet.as_mut() else {
            return Vec::new();
        };
        sheet.generation = generation;
        sheet.loading = true;
        sheet.error = None;
        let mut request = serde_json::json!({
            "op": "git_diff",
            "connection_id": sheet.connection_id,
            "cwd": sheet.cwd,
            "mode": sheet.mode.wire(),
        });
        if let Some(path) = &self.config_path {
            request["config_path"] = serde_json::json!(path);
        }
        vec![Effect::Submit(BridgeJob {
            generation,
            kind: JobKind::GitDiff,
            request,
        })]
    }

    pub(super) fn apply_git_diff(&mut self, generation: u64, result: Result<Value, String>) {
        let Some(sheet) = self.diff.sheet.as_mut() else {
            return;
        };
        if sheet.generation != generation {
            return;
        }
        sheet.loading = false;
        match result.and_then(|v| parse_diff(&v)) {
            Ok(data) => {
                sheet.error = None;
                sheet.hunk = data.files.iter().any(|f| !f.hunks.is_empty()).then_some(0);
                sheet.file = 0;
                sheet.scroll = 0;
                sheet.hscroll = 0;
                sheet.data = Some(data);
            }
            Err(e) => {
                sheet.error = Some(e);
                sheet.data = None;
                sheet.hunk = None;
            }
        }
    }

    /// The sheet takes every key while open (cli.rs routes Ctrl-C here
    /// too: it only closes the sheet). `None` when the sheet is closed.
    pub fn diff_sheet_key(
        &mut self,
        code: KeyCode,
        mods: crossterm::event::KeyModifiers,
    ) -> Option<Vec<Effect>> {
        self.diff.sheet.as_ref()?;
        let ctrl = mods.contains(crossterm::event::KeyModifiers::CONTROL);
        let page = self.diff_body_height().max(1);
        let max = self.diff_rows().len().saturating_sub(page as usize) as u16;
        let sheet = self.diff.sheet.as_mut()?;
        match code {
            KeyCode::Char('c' | 'x') if ctrl => self.diff.sheet = None,
            _ if ctrl => {}
            KeyCode::Esc | KeyCode::Char('q' | '-') => self.diff.sheet = None,
            KeyCode::Tab | KeyCode::BackTab => {
                sheet.mode = sheet.mode.toggled();
                sheet.data = None;
                sheet.hunk = None;
                return Some(self.diff_request());
            }
            KeyCode::Char('r') => return Some(self.diff_request()),
            KeyCode::Down | KeyCode::Char('j') => sheet.scroll = (sheet.scroll + 1).min(max),
            KeyCode::Up | KeyCode::Char('k') => sheet.scroll = sheet.scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                sheet.scroll = sheet.scroll.saturating_add(page).min(max)
            }
            KeyCode::PageUp => sheet.scroll = sheet.scroll.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => sheet.scroll = 0,
            KeyCode::End | KeyCode::Char('G') => sheet.scroll = max,
            KeyCode::Right | KeyCode::Char('l') => {
                sheet.hscroll = sheet.hscroll.saturating_add(H_STEP).min(400)
            }
            KeyCode::Left | KeyCode::Char('h') => {
                sheet.hscroll = sheet.hscroll.saturating_sub(H_STEP)
            }
            KeyCode::Char('n') => self.diff_move_hunk(1),
            KeyCode::Char('N') => self.diff_move_hunk(-1),
            KeyCode::Char(']') => self.diff_move_file(1),
            KeyCode::Char('[') => self.diff_move_file(-1),
            KeyCode::Char('c') => return Some(self.diff_comment()),
            _ => {}
        }
        Some(Vec::new())
    }

    /// Body rows the sheet shows at the current viewport.
    fn diff_body_height(&self) -> u16 {
        self.viewport_height.saturating_sub(4)
    }

    /// (file index, hunk) for every hunk, in order.
    fn diff_hunks(&self) -> Vec<(usize, &DiffHunk)> {
        let Some(data) = self.diff.sheet.as_ref().and_then(|s| s.data.as_ref()) else {
            return Vec::new();
        };
        data.files
            .iter()
            .enumerate()
            .flat_map(|(i, f)| f.hunks.iter().map(move |h| (i, h)))
            .collect()
    }

    fn diff_scroll_to(&mut self, kind: DiffRowKind) {
        let row = self.diff_rows().iter().position(|(k, _)| *k == kind);
        let max = self
            .diff_rows()
            .len()
            .saturating_sub(self.diff_body_height().max(1) as usize) as u16;
        if let (Some(row), Some(sheet)) = (row, self.diff.sheet.as_mut()) {
            sheet.scroll = (row as u16).min(max);
        }
    }

    fn diff_move_hunk(&mut self, delta: i64) {
        let hunks = self.diff_hunks();
        if hunks.is_empty() {
            return;
        }
        let cur = self.diff_selected_hunk().unwrap_or(0) as i64;
        let next = (cur + delta).clamp(0, hunks.len() as i64 - 1) as usize;
        let file = hunks[next].0;
        if let Some(sheet) = self.diff.sheet.as_mut() {
            sheet.hunk = Some(next);
            sheet.file = file;
        }
        self.diff_scroll_to(DiffRowKind::Hunk(next));
    }

    fn diff_move_file(&mut self, delta: i64) {
        let Some(files) = self
            .diff
            .sheet
            .as_ref()
            .and_then(|s| s.data.as_ref())
            .map(|d| d.files.len())
            .filter(|n| *n > 0)
        else {
            return;
        };
        let cur = self.diff.sheet.as_ref().map_or(0, |s| s.file) as i64;
        let next = (cur + delta).clamp(0, files as i64 - 1) as usize;
        let first_hunk = self.diff_hunks().iter().position(|(f, _)| *f == next);
        if let Some(sheet) = self.diff.sheet.as_mut() {
            sheet.file = next;
            if first_hunk.is_some() {
                sheet.hunk = first_hunk;
            }
        }
        self.diff_scroll_to(DiffRowKind::File(next));
    }

    /// The `path:lines` reference plus the hunk as a fenced block.
    fn diff_comment_text(&self) -> Option<String> {
        let idx = self.diff_selected_hunk()?;
        let hunks = self.diff_hunks();
        let (file, hunk) = *hunks.get(idx)?;
        let path = &self.diff.sheet.as_ref()?.data.as_ref()?.files[file].path;
        let (start, count, old) = if hunk.new_lines > 0 {
            (hunk.new_start, hunk.new_lines, "")
        } else {
            (hunk.old_start, hunk.old_lines.max(1), " (削除前の行)")
        };
        let range = if count <= 1 {
            format!("{start}")
        } else {
            format!("{start}-{}", start + count - 1)
        };
        let mut out = format!("{path}:{range}{old}\n```diff\n{}\n", hunk.header);
        for line in hunk.lines.iter().take(MAX_COMMENT_LINES) {
            out.push_str(line);
            out.push('\n');
        }
        if hunk.lines.len() > MAX_COMMENT_LINES {
            out.push_str(&format!(
                "… ({} 行省略)\n",
                hunk.lines.len() - MAX_COMMENT_LINES
            ));
        }
        out.push_str("```\n");
        Some(out)
    }

    /// `c`: appends the selected hunk's reference to the target box's
    /// draft (opening that box if it is not in front). Never sends.
    fn diff_comment(&mut self) -> Vec<Effect> {
        let Some(text) = self.diff_comment_text() else {
            self.status = StatusMessage::Info("下書きに入れる変更の塊がありません".into());
            return Vec::new();
        };
        let target = match self.diff.sheet.as_ref().map(|s| s.target.clone()) {
            Some(Ok(t)) => t,
            Some(Err(why)) => {
                self.status = StatusMessage::Info(why);
                return Vec::new();
            }
            None => return Vec::new(),
        };
        let before = self.compose.input.as_str().to_string();
        let joined_len = before.chars().count() + 2 + text.chars().count();
        if self.compose.target.as_ref() == Some(&target) && joined_len > MAX_PROMPT_CHARS {
            self.status = StatusMessage::Info(format!(
                "下書きが {MAX_PROMPT_CHARS} 文字を超えるため追加しませんでした"
            ));
            return Vec::new();
        }
        if self.compose.target.as_ref() != Some(&target) {
            self.open_compose(target);
        }
        let mut draft = self.compose.input.as_str().to_string();
        if draft.chars().count() + 2 + text.chars().count() > MAX_PROMPT_CHARS {
            self.status = StatusMessage::Info(format!(
                "下書きが {MAX_PROMPT_CHARS} 文字を超えるため追加しませんでした"
            ));
            return Vec::new();
        }
        if !draft.is_empty() {
            draft = draft.trim_end_matches('\n').to_string();
            draft.push_str("\n\n");
        }
        draft.push_str(&text);
        self.compose.input.set(&draft);
        self.input_changed();
        let first = text.lines().next().unwrap_or_default().to_string();
        self.status = StatusMessage::Info(format!(
            "下書きに追加しました: {first} (送るのは入力欄で Enter)"
        ));
        Vec::new()
    }

    /// Body rows: (kind, text), already sanitized.
    pub fn diff_rows(&self) -> Vec<(DiffRowKind, String)> {
        let Some(sheet) = self.diff.sheet.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if sheet.loading {
            out.push((DiffRowKind::Note, "読み込み中…".to_string()));
        }
        if let Some(e) = &sheet.error {
            out.push((DiffRowKind::Note, diff_error_text(e)));
            out.push((DiffRowKind::Note, format!("場所: {}", sheet.cwd)));
        }
        let Some(data) = &sheet.data else {
            return out;
        };
        if data.files.is_empty() {
            out.push((
                DiffRowKind::Note,
                match sheet.mode {
                    DiffMode::Worktree => "未コミットの変更はありません".to_string(),
                    DiffMode::Branch => "ブランチの変更はありません".to_string(),
                },
            ));
        }
        let mut section = None;
        let mut hunk_idx = 0;
        for (i, f) in data.files.iter().enumerate() {
            if section != Some(f.section.as_str()) {
                section = Some(f.section.as_str());
                let n = data.files.iter().filter(|g| g.section == f.section).count();
                out.push((
                    DiffRowKind::Section,
                    format!("── {} ({n})", section_label(&f.section)),
                ));
            }
            let renamed = f
                .old_path
                .as_ref()
                .map(|o| format!(" ← {o}"))
                .unwrap_or_default();
            out.push((
                DiffRowKind::File(i),
                format!("{} {}{}  {}", f.status, f.path, renamed, f.counts())
                    .trim_end()
                    .to_string(),
            ));
            for h in &f.hunks {
                out.push((DiffRowKind::Hunk(hunk_idx), h.header.clone()));
                hunk_idx += 1;
                for l in &h.lines {
                    let kind = match l.chars().next() {
                        Some('+') => DiffRowKind::Add,
                        Some('-') => DiffRowKind::Del,
                        _ => DiffRowKind::Context,
                    };
                    out.push((kind, l.clone()));
                }
            }
        }
        if data.truncated {
            out.push((
                DiffRowKind::Note,
                "… 大きすぎるため一部だけ表示しています (件数は git の集計)".into(),
            ));
        }
        out
    }

    /// The header line: mode tabs, repository, branch, HEAD, base.
    pub fn diff_header(&self) -> String {
        let Some(sheet) = self.diff.sheet.as_ref() else {
            return String::new();
        };
        let tabs = match sheet.mode {
            DiffMode::Worktree => "[未コミット] ブランチ全体",
            DiffMode::Branch => "未コミット [ブランチ全体]",
        };
        let mut parts = vec![format!("{tabs} (Tab)")];
        parts.push(sheet.connection_id.clone());
        if let Some(d) = &sheet.data {
            if let Some(b) = &d.branch {
                parts.push(b.clone());
            }
            if let Some((r, sha)) = &d.base {
                parts.push(format!("基準 {r} ({sha})"));
            }
            if let Some((sha, subject)) = &d.head {
                parts.push(format!("{sha} {subject}"));
            }
            parts.push(d.repo_root.clone());
        } else {
            parts.push(sheet.cwd.clone());
        }
        sanitize_for_display(&parts.join(" · ")).replace(['\n', '\t'], " ")
    }

    /// Plain text of the sheet (header + rows), for tests and copy-free
    /// inspection.
    pub fn diff_lines(&self) -> Vec<String> {
        let mut out = vec![self.diff_header()];
        out.extend(self.diff_rows().into_iter().map(|(_, t)| t));
        out
    }

    /// The file list of the wide layout: (selected, text).
    pub fn diff_file_list(&self) -> Vec<(bool, String)> {
        let Some(sheet) = self.diff.sheet.as_ref() else {
            return Vec::new();
        };
        let Some(d) = &sheet.data else {
            return Vec::new();
        };
        d.files
            .iter()
            .enumerate()
            .map(|(i, f)| {
                (
                    i == sheet.file,
                    format!("{} {} {}", f.status, f.path, f.counts())
                        .trim_end()
                        .to_string(),
                )
            })
            .collect()
    }
}
