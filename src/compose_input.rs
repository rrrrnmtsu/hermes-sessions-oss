//! Input-box editing extras: modified keys (readline kills, Ctrl-R history
//! search, Ctrl-S steer, Ctrl-V image, Alt+↑ queue pull-back), bracketed
//! paste, `@file` completion and image attachments. The conversation and
//! the ACP plumbing stay in `compose_app.rs`.
use super::compose_app::literal_abs_path;
use super::*;
use crate::bridge::BridgeJob;
use crate::image_paste::{self, MAX_IMAGE_BYTES, MAX_IMAGES};
use crossterm::event::KeyModifiers;
use serde_json::{Value, json};

/// One pasted image, referenced from the text by its chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAttachment {
    /// `[画像 N]`.
    pub chip: String,
    pub mime: &'static str,
    pub data: Vec<u8>,
}

/// Ctrl-R: newest-first matches of `query` in the sent history; `sel`
/// steps to older ones.
#[derive(Debug, Clone, Default)]
pub struct HistorySearch {
    pub query: String,
    pub sel: usize,
}

/// One cwd's `@file` listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileList {
    Loading,
    Ready(Vec<String>),
    Failed(String),
}

/// What the `@file` popup shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePopup {
    Loading,
    /// The session's cwd is unknown (or not a literal absolute path).
    NoCwd,
    Failed(String),
    Items(Vec<String>),
}

/// Rows the `@file` and history popups show at most.
pub const LIST_POPUP_ROWS: usize = 8;
const MAX_FILE_ITEMS: usize = 3000;

/// `@file` candidates for `query`: basename prefix, then path substring,
/// then subsequence, each in listing order.
pub fn rank_files<'a>(items: &'a [String], query: &str) -> Vec<&'a String> {
    let q = query.to_lowercase();
    let mut ranked: Vec<(u8, &String)> = items
        .iter()
        .filter_map(|p| {
            let lower = p.to_lowercase();
            let base = lower.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            if base.starts_with(&q) {
                Some((0, p))
            } else if lower.contains(&q) {
                Some((1, p))
            } else {
                let mut chars = lower.chars();
                q.chars().all(|c| chars.any(|n| n == c)).then_some((2, p))
            }
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, p)| p).collect()
}

/// PageUp/PageDown in a candidate popup: one page of
/// [`super::POPUP_MAX_ROWS`] candidates, stopping at either end (no wrap).
pub(super) fn page_step(sel: usize, n: usize, key: KeyCode) -> usize {
    let sel = sel.min(n - 1);
    if key == KeyCode::PageUp {
        sel.saturating_sub(super::POPUP_MAX_ROWS)
    } else {
        (sel + super::POPUP_MAX_ROWS).min(n - 1)
    }
}

impl App {
    /// Keys with Ctrl/Alt while the box is in front (routed by cli.rs before
    /// its own modifier handling). `None`: not ours, handle as before.
    pub fn compose_modified_key(
        &mut self,
        code: KeyCode,
        mods: KeyModifiers,
    ) -> Option<Vec<Effect>> {
        if let Some(effects) = self.compose_round8_key(code, mods) {
            return Some(effects);
        }
        if self.mode != Mode::Compose || self.compose_ask().is_some() {
            return None;
        }
        if self.compose.search.is_none()
            && let Some(effects) = self.compose_edit_key(code, mods)
        {
            return Some(effects);
        }
        if mods.contains(KeyModifiers::ALT) {
            return (code == KeyCode::Up).then(|| {
                self.pull_back_queued();
                Vec::new()
            });
        }
        if !mods.contains(KeyModifiers::CONTROL) {
            return None;
        }
        let KeyCode::Char(c) = code else {
            return None;
        };
        let c = c.to_ascii_lowercase();
        if self.compose.search.is_some() {
            return match c {
                'r' => {
                    self.handle_search_key(KeyCode::Up);
                    Some(Vec::new())
                }
                _ => None,
            };
        }
        let input = &mut self.compose.input;
        match c {
            'a' => input.home(),
            'e' => input.end(),
            'w' => input.delete_word_back(),
            'u' => input.kill_to_start(),
            'k' => input.kill_to_end(),
            'r' => {
                self.compose.search = Some(HistorySearch::default());
                return Some(Vec::new());
            }
            's' => return Some(self.compose_steer()),
            'g' => {
                self.compose_reconnect();
                return Some(Vec::new());
            }
            'v' => {
                self.paste_clipboard_image();
                return Some(Vec::new());
            }
            'f' => {
                self.compose.focus_view = !self.compose.focus_view;
                self.compose.scroll = 0;
                return Some(Vec::new());
            }
            _ => return None,
        }
        self.input_changed();
        Some(Vec::new())
    }

    /// Bracketed paste: inserted as text, never sent, whatever it contains.
    pub fn paste_text(&mut self, text: &str) {
        // r10-a: a sheet in front takes no text (a paste must not act as keys
        // or reach the draft behind it).
        if self.input_sheet_open() {
            return;
        }
        if self.mode == Mode::Compose {
            if self.queue_edit_paste(text) {
                return;
            }
            // r10-b: the recovery view / turn panel take no text.
            if self.r10b_overlay_open() {
                return;
            }
            if let Some(search) = self.compose.search.as_mut() {
                search
                    .query
                    .push_str(&crate::editor::clean(text).replace('\n', " "));
                search.sel = 0;
                return;
            }
            if let Some(id) = self.compose_thread_id()
                && let Some(edit) = self
                    .thread_mut(id)
                    .and_then(|t| t.ask.as_mut())
                    .and_then(|a| a.editing.as_mut())
            {
                edit.push_str(&crate::editor::clean(text));
                return;
            }
            if self.compose_ask().is_some() {
                return;
            }
            self.insert_paste(text);
            return;
        }
        // In the list every letter is a command (q quits), so a paste there
        // is dropped rather than replayed as keys.
        if self.mode == Mode::Normal {
            return;
        }
        // Other fields are single-line: type the printable characters, so a
        // pasted newline cannot act as Enter.
        for c in text.chars().filter(|c| !c.is_control()) {
            self.handle_key(KeyCode::Char(c));
        }
    }

    // ------------------------------------------------------------ queue / steer

    /// Ctrl-C with messages waiting: drop them first (the next Ctrl-C
    /// interrupts the reply).
    pub(super) fn clear_queue(&mut self) -> Option<Vec<Effect>> {
        let id = self.compose_thread_id()?;
        let t = self.thread_mut(id)?;
        if t.queued.is_empty() {
            return None;
        }
        let n = t.queued.len();
        t.queued.clear();
        t.queue_held = false;
        let running = t.running();
        self.compose.edit.send_now.retain(|x| *x != id);
        self.status = StatusMessage::Info(if running {
            format!("予約を取り消しました ({n} 件) · もう一度 Ctrl-C で中断")
        } else {
            format!("予約を破棄した ({n} 件)")
        });
        Some(Vec::new())
    }

    /// Alt+↑: the newest queued message back into an empty box.
    fn pull_back_queued(&mut self) {
        if !self.compose.input.is_empty() {
            self.status = StatusMessage::Info("入力欄を空にしてから Alt+↑ で戻せる".into());
            return;
        }
        let Some(id) = self.compose_thread_id() else {
            return;
        };
        let Some(text) = self.thread_mut(id).and_then(|t| t.queued.pop()) else {
            return;
        };
        self.compose.input.set(&text);
        self.input_changed();
        self.status = StatusMessage::Info("予約を入力欄に戻しました".into());
    }

    /// Ctrl-S: while a reply runs, `/steer <text>` folds the text into it
    /// (Hermes answers the steer at once and the running turn follows it);
    /// with nothing running it is an ordinary send.
    fn compose_steer(&mut self) -> Vec<Effect> {
        let text = self.compose.input.to_string();
        if text.trim().is_empty() || self.look_refuses_send() {
            return Vec::new(); // r12-look: read-only host
        }
        let Some(t) = self.compose_thread().filter(|t| t.running()) else {
            return self.send_compose();
        };
        if t.running_acp().is_none() || t.acp != AcpConn::Ready {
            self.status =
                StatusMessage::Error("接続が済むまで割り込めません (Tab で予約はできます)".into());
            return Vec::new();
        }
        if !self.images_in_text(&text).is_empty() {
            self.status = StatusMessage::Error("画像付きは割り込めない".into());
            return Vec::new();
        }
        let (id, epoch) = (t.id, t.epoch);
        let Some(text) = self.checked_outgoing(&text, "/steer ".len()) else {
            return Vec::new();
        };
        if self.compose.history.last() != Some(&text) {
            self.compose.history.push(text.clone());
        }
        self.compose.history_pos = None;
        self.compose.input.clear();
        self.reset_edit();
        self.status = StatusMessage::Info("割り込み指示を送った".into());
        vec![Effect::AcpSend(
            id,
            epoch,
            json!({"op": "prompt", "text": format!("/steer {text}")}),
        )]
    }

    // ------------------------------------------------------------ Ctrl-R

    /// Newest-first history entries containing the query (case-insensitive).
    pub fn history_matches(&self) -> Vec<&str> {
        let Some(search) = &self.compose.search else {
            return Vec::new();
        };
        let q = search.query.to_lowercase();
        let mut seen = Vec::new();
        for h in self.compose.history.iter().rev() {
            if h.to_lowercase().contains(&q) && !seen.contains(&h.as_str()) {
                seen.push(h.as_str());
            }
        }
        seen
    }

    pub(super) fn handle_search_key(&mut self, key: KeyCode) -> Vec<Effect> {
        let n = self.history_matches().len();
        let picked = self
            .history_matches()
            .get(self.compose.search.as_ref().map_or(0, |s| s.sel))
            .map(|s| s.to_string());
        let Some(search) = self.compose.search.as_mut() else {
            return Vec::new();
        };
        match key {
            KeyCode::Char(c) => {
                search.query.push(c);
                search.sel = 0;
            }
            KeyCode::Backspace => {
                search.query.pop();
                search.sel = 0;
            }
            KeyCode::Up if n > 0 => search.sel = (search.sel + 1).min(n - 1),
            KeyCode::Down => search.sel = search.sel.saturating_sub(1),
            KeyCode::Enter | KeyCode::Tab => {
                self.compose.search = None;
                if let Some(text) = picked {
                    self.compose.input.set(&text);
                    self.input_changed();
                }
            }
            KeyCode::Esc => self.compose.search = None,
            _ => {}
        }
        Vec::new()
    }

    // ------------------------------------------------------------ @file

    /// (connection, cwd) whose files the box's `@token` lists.
    fn files_scope(&self) -> Option<(String, Option<String>)> {
        if let Some(t) = self.compose_thread() {
            return Some((t.connection_id.clone(), t.cwd.clone()));
        }
        match self.compose.target.as_ref()? {
            ComposeTarget::Draft(d) => Some((d.connection_id.clone(), Some(d.cwd.clone()))),
            ComposeTarget::Owner(o) => {
                let cwd = self
                    .sessions
                    .iter()
                    .find(|r| r.owner_key() == *o)
                    .map(|r| r.cwd.clone())
                    .filter(|c| literal_abs_path(c));
                Some((o.connection_id.clone(), cwd))
            }
            ComposeTarget::Thread(_) => None,
        }
    }

    /// Queues the listing request the first time an `@token` appears for a
    /// cwd (dispatched on the next tick).
    pub(super) fn request_files_if_needed(&mut self) {
        if self.compose.input.at_token().is_none() {
            return;
        }
        let Some((connection_id, Some(cwd))) = self.files_scope() else {
            return;
        };
        let key = (connection_id.clone(), cwd.clone());
        if self.compose.files.contains_key(&key) {
            return;
        }
        self.compose.files.insert(key, FileList::Loading);
        let mut request = json!({"op": "files", "connection_id": connection_id, "cwd": cwd});
        if let Some(path) = &self.config_path {
            request["config_path"] = json!(path);
        }
        self.compose.pending.push(Effect::Submit(BridgeJob {
            generation: 0,
            kind: JobKind::Files(connection_id, cwd),
            request,
        }));
    }

    pub(super) fn apply_files(
        &mut self,
        connection_id: String,
        cwd: String,
        result: Result<Value, String>,
    ) {
        let list = match result {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => FileList::Ready(
                v.get("items")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .filter(|p| sanitize_for_display(p) == *p && !p.is_empty())
                            .take(MAX_FILE_ITEMS)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            Ok(v) => FileList::Failed(
                v.get("error")
                    .and_then(Value::as_str)
                    .map(sanitize_for_display)
                    .unwrap_or_else(|| "unknown error".into()),
            ),
            Err(e) => FileList::Failed(sanitize_for_display(&e)),
        };
        self.compose.files.insert((connection_id, cwd), list);
    }

    /// The `@file` popup, when the cursor ends an `@token`.
    pub fn compose_file_popup(&self) -> Option<FilePopup> {
        if self.mode != Mode::Compose
            || self.compose_ask().is_some()
            || self.compose.search.is_some()
        {
            return None;
        }
        let (start, query) = self.compose.input.at_token()?;
        if self.compose.files_hidden.as_ref() == Some(&(start, query.to_string())) {
            return None;
        }
        let (connection_id, cwd) = self.files_scope()?;
        let Some(cwd) = cwd else {
            return Some(FilePopup::NoCwd);
        };
        Some(match self.compose.files.get(&(connection_id, cwd)) {
            None | Some(FileList::Loading) => FilePopup::Loading,
            Some(FileList::Failed(e)) => FilePopup::Failed(e.clone()),
            Some(FileList::Ready(items)) => {
                FilePopup::Items(rank_files(items, query).into_iter().cloned().collect())
            }
        })
    }

    pub(super) fn handle_file_popup_key(&mut self, key: KeyCode) -> Option<Vec<Effect>> {
        let popup = self.compose_file_popup()?;
        let items = match &popup {
            FilePopup::Items(items) => items.clone(),
            _ => Vec::new(),
        };
        let n = items.len();
        match key {
            KeyCode::Up if n > 0 => self.compose.popup_sel = (self.compose.popup_sel + n - 1) % n,
            KeyCode::Down if n > 0 => self.compose.popup_sel = (self.compose.popup_sel + 1) % n,
            KeyCode::PageUp | KeyCode::PageDown if n > 0 => {
                self.compose.popup_sel = page_step(self.compose.popup_sel, n, key);
            }
            KeyCode::Tab | KeyCode::Enter if n > 0 => {
                let chosen = &items[self.compose.popup_sel.min(n - 1)];
                let (start, _) = self.compose.input.at_token()?;
                let insert = if chosen.ends_with('/') {
                    format!("@{chosen}")
                } else {
                    format!("@{chosen} ")
                };
                self.compose.input.replace_before_cursor(start, &insert);
                self.input_changed();
            }
            KeyCode::Esc => {
                let (start, q) = self.compose.input.at_token()?;
                self.compose.files_hidden = Some((start, q.to_string()));
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    // ------------------------------------------------------------ images

    /// Ctrl-V: attach the clipboard image and insert its chip at the cursor.
    fn paste_clipboard_image(&mut self) {
        let Some(read) = self.compose.image_reader else {
            self.status =
                StatusMessage::Error("画像の貼り付けはこの環境では使えない (macOS のみ)".into());
            return;
        };
        let text = self.compose.input.to_string();
        self.compose.images.retain(|i| text.contains(&i.chip));
        if self.compose.images.len() >= MAX_IMAGES {
            self.status = StatusMessage::Error(format!("画像は {MAX_IMAGES} 枚まで"));
            return;
        }
        if self.guards.image_async {
            self.queue_image_read();
            return;
        }
        self.attach_clipboard_image(read());
    }

    /// A clipboard read's result: checked and inserted as a chip at the cursor.
    pub(super) fn attach_clipboard_image(&mut self, result: Result<Vec<u8>, String>) {
        let text = self.compose.input.to_string();
        self.compose.images.retain(|i| text.contains(&i.chip));
        if self.compose.images.len() >= MAX_IMAGES {
            self.status = StatusMessage::Error(format!("画像は {MAX_IMAGES} 枚まで"));
            return;
        }
        let data = match result {
            Ok(d) => d,
            Err(e) => {
                self.status = StatusMessage::Error(sanitize_for_display(&e));
                return;
            }
        };
        if data.len() > MAX_IMAGE_BYTES {
            self.status = StatusMessage::Error("画像が大きすぎる (5 MB まで)".into());
            return;
        }
        if !image_paste::is_png(&data) {
            self.status = StatusMessage::Error("クリップボードの画像を読めなかった".into());
            return;
        }
        if self.compose.images.is_empty() {
            self.compose.image_seq = 0;
        }
        self.compose.image_seq += 1;
        let chip = format!("[画像 {}]", self.compose.image_seq);
        self.compose.input.insert_str(&chip);
        self.compose.images.push(ImageAttachment {
            chip: chip.clone(),
            mime: "image/png",
            data,
        });
        self.input_changed();
        self.status = StatusMessage::Info(format!("{chip} を添付した"));
    }

    /// Attachments whose chip is still in `text`.
    pub(super) fn images_in_text(&self, text: &str) -> Vec<ImageAttachment> {
        self.compose
            .images
            .iter()
            .filter(|i| text.contains(&i.chip))
            .take(MAX_IMAGES)
            .cloned()
            .collect()
    }

    /// Adds the images to the turn's ACP prompt op; the attachments are
    /// spent once a prompt carries them.
    pub(super) fn attach_images(&mut self, effects: &mut [Effect], images: Vec<ImageAttachment>) {
        let one_shot = effects.iter().any(|e| matches!(e, Effect::StartTurn(..)));
        let op = effects.iter_mut().find_map(|e| match e {
            Effect::AcpSend(_, _, op) if op.get("op").and_then(Value::as_str) == Some("prompt") => {
                Some(op)
            }
            _ => None,
        });
        match op {
            Some(op) => {
                op["images"] = Value::Array(
                    images
                        .iter()
                        .map(|i| json!({"mime": i.mime, "data": image_paste::base64(&i.data)}))
                        .collect(),
                );
                self.compose.images.clear();
            }
            None if one_shot => {
                // The one-shot path cannot carry images.
                self.compose.images.clear();
            }
            None => {}
        }
    }
}
