//! Round 10 item 8: transcript outline and bookmarks.
//!
//! Full Reader: `o`/`O` outline, `b` toggles a bookmark on the message at
//! the top, `B` the outline filtered to bookmarks. Input box: `Ctrl-X O`
//! (and `Ctrl-X Ctrl-O`), the transcript pager's `O`. Inside the outline:
//! j k g G Home End PgUp PgDn move, Tab cycles 全部 → 発言と回答 → しおりだけ,
//! Enter jumps, m toggles a bookmark, e edits its label, Esc/q close.
//! Jumping only scrolls (or reopens the Reader around a coordinate that is
//! not loaded). The private box store keeps coordinates plus labels
//! (`bookmarks_get` / `bookmarks_set`); nothing here sends or answers.
use super::*;
use crate::desk::MessageAnchor;
use crate::model::PreviewMessage;
use crate::outline::{
    Bookmark, Jump, OutlineAction, OutlineFilter, OutlineItem, OutlineKind, OutlineState,
    first_line, reader_items, role_kind,
};
use crate::panel_view::{PanelField, PanelRow, PanelView};
use crossterm::event::KeyModifiers;
use serde_json::{Value, json};

impl App {
    /// Asks the store for `owner`'s bookmarks, once per run.
    pub(super) fn request_bookmarks(&mut self, owner: &OwnerKey) -> Option<Effect> {
        if !self.hosts.box_store || !self.marks.requested.insert(owner.clone()) {
            return None;
        }
        Some(self.box_store_job(json!({
            "op": "bookmarks_get",
            "connection_id": owner.connection_id,
            "profile": owner.profile,
            "id": owner.id,
        })))
    }

    // ------------------------------------------------------------ Reader

    /// `o` / `O` / `B`: the outline, starting at the top message.
    pub(super) fn open_reader_outline(&mut self, filter: OutlineFilter) {
        let top = self.reader_top_anchor();
        let Some(reader) = &self.desk.reader else {
            return;
        };
        let mut state = OutlineState::with_filter(filter);
        let marks = self.marks.get(&reader.owner);
        let items = reader_items(&reader.messages, marks);
        state.selected = top
            .and_then(|a| {
                state
                    .visible(&items, marks)
                    .iter()
                    .position(|&i| items[i].anchor.as_ref() == Some(&a))
            })
            .unwrap_or(0);
        if let Some(reader) = &mut self.desk.reader {
            reader.outline = Some(state);
        }
    }

    /// `b`: bookmark (or un-bookmark) the message at the top of the view.
    pub(super) fn toggle_reader_bookmark(&mut self) -> Vec<Effect> {
        let (Some(anchor), Some(owner)) = (
            self.reader_top_anchor(),
            self.desk.reader.as_ref().map(|r| r.owner.clone()),
        ) else {
            self.status = StatusMessage::Info("しおりを付けるメッセージがありません".into());
            return Vec::new();
        };
        self.toggle_bookmark(&owner, anchor)
    }

    /// Keys while the Reader's outline is open; `None` when it is not.
    pub(super) fn reader_outline_key(&mut self, key: KeyCode) -> Option<Vec<Effect>> {
        let reader = self.desk.reader.as_ref()?;
        let mut state = reader.outline.clone()?;
        let owner = reader.owner.clone();
        let items = reader_items(&reader.messages, self.marks.get(&owner));
        let visible = state.visible(&items, self.marks.get(&owner));
        let action = state.key(key, visible.len(), self.outline_page());
        let mut effects = Vec::new();
        let mut keep = true;
        match action {
            OutlineAction::Stay => {}
            OutlineAction::Close => keep = false,
            OutlineAction::Jump(n) => {
                keep = false;
                if let Some(Jump::Anchor(a)) = visible.get(n).map(|&i| items[i].jump.clone()) {
                    effects = self.reader_jump(a);
                }
            }
            OutlineAction::Toggle(n) => {
                if let Some(a) = visible.get(n).and_then(|&i| items[i].anchor.clone()) {
                    effects = self.toggle_bookmark(&owner, a);
                }
            }
            OutlineAction::Label(n) => {
                if let Some(a) = visible.get(n).and_then(|&i| items[i].anchor.clone()) {
                    let text = self.marks.at(&owner, &a).map(|b| b.label.clone());
                    state.label = Some((a, text.unwrap_or_default()));
                }
            }
            OutlineAction::Save(a, label) => effects = self.save_bookmark(&owner, a, label),
        }
        if let Some(reader) = &mut self.desk.reader
            && reader.owner == owner
            && reader.outline.is_some()
        {
            reader.outline = keep.then_some(state);
        }
        Some(effects)
    }

    /// Scrolls to `anchor` when loaded; otherwise reopens around it.
    fn reader_jump(&mut self, anchor: MessageAnchor) -> Vec<Effect> {
        let offsets = self.reader_message_offsets();
        let max = self.reader_max_scroll();
        if let Some((_, row)) = offsets.iter().find(|(a, _)| *a == anchor) {
            if let Some(reader) = &mut self.desk.reader {
                reader.scroll = (*row).min(max);
            }
            return Vec::new();
        }
        let Some(reader) = &self.desk.reader else {
            return Vec::new();
        };
        let (owner, return_to_search) = (reader.owner.clone(), reader.return_to_search);
        let effects = self.open_reader_around(owner, Some(anchor));
        if let Some(reader) = &mut self.desk.reader {
            reader.return_to_search = return_to_search;
        }
        effects
    }

    /// The Reader header suffix for a bookmarked message.
    pub(super) fn reader_mark_suffix(&self, m: &crate::desk::HistoryMessage) -> String {
        let Some(reader) = &self.desk.reader else {
            return String::new();
        };
        let anchor = MessageAnchor {
            segment_id: m.segment_id.clone(),
            message_id: m.id,
        };
        self.marks
            .at(&reader.owner, &anchor)
            .map(|b| format!(" {}", b.rule()))
            .unwrap_or_default()
    }

    pub(super) fn reader_outline_panel(&self) -> Option<PanelView> {
        let reader = self.desk.reader.as_ref()?;
        let state = reader.outline.as_ref()?;
        let marks = self.marks.get(&reader.owner);
        let items = reader_items(&reader.messages, marks);
        let more = if reader.has_more {
            " · Ctrl-L で古い方も"
        } else {
            ""
        };
        Some(self.outline_panel(
            &reader.owner,
            state,
            &items,
            &format!("読み込み済み {} 件{more}", reader.messages.len()),
        ))
    }

    // ------------------------------------------------------------ input box

    /// `Ctrl-X O` / `Ctrl-X Ctrl-O` / pager `O`: the box transcript outline.
    pub(super) fn open_box_outline(&mut self) -> Vec<Effect> {
        if self.mode != Mode::Compose {
            return Vec::new();
        }
        self.compose.pager = None;
        let mut state = OutlineState::default();
        let items = self.box_items();
        // Start at the newest row, where the reader of a box usually is.
        state.selected = items
            .iter()
            .filter(|i| i.kind != OutlineKind::Mark)
            .count()
            .saturating_sub(1);
        self.marks.box_outline = Some(state);
        self.compose_owner_key()
            .and_then(|o| self.request_bookmarks(&o))
            .into_iter()
            .collect()
    }

    /// Every key while the box outline is in front (Ctrl-C only closes it).
    pub fn box_outline_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        let mut state = self.marks.box_outline.clone()?;
        if self.mode != Mode::Compose || self.compose_ask().is_some() {
            self.marks.box_outline = None;
            return None;
        }
        if mods.contains(KeyModifiers::CONTROL) {
            if code == KeyCode::Char('c') {
                self.marks.box_outline = None;
            }
            return Some(Vec::new());
        }
        if mods.intersects(KeyModifiers::ALT) {
            return Some(Vec::new());
        }
        let owner = self.compose_owner_key();
        let empty = Vec::new();
        let marks = owner
            .as_ref()
            .map_or(empty.as_slice(), |o| self.marks.get(o));
        let items = self.box_items();
        let visible = state.visible(&items, marks);
        let action = state.key(code, visible.len(), self.outline_page());
        let mut effects = Vec::new();
        let mut keep = true;
        let anchor_of = |n: usize| visible.get(n).and_then(|&i| items[i].anchor.clone());
        match action {
            OutlineAction::Stay => {}
            OutlineAction::Close => keep = false,
            OutlineAction::Jump(n) => {
                keep = false;
                if let Some(Jump::Row(key)) = visible.get(n).map(|&i| items[i].jump.clone())
                    && !self.compose.jump_to_row_key(&key)
                {
                    self.status = StatusMessage::Info("その行はいま表示されていません".into());
                }
            }
            OutlineAction::Toggle(n) | OutlineAction::Label(n) => {
                match (anchor_of(n), owner.clone()) {
                    (Some(a), Some(o)) => {
                        if matches!(action, OutlineAction::Toggle(_)) {
                            effects = self.toggle_bookmark(&o, a);
                        } else {
                            let text = self.marks.at(&o, &a).map(|b| b.label.clone());
                            state.label = Some((a, text.unwrap_or_default()));
                        }
                    }
                    _ => {
                        self.status = StatusMessage::Info(
                            "保存前の行にはしおりを付けられません (保存後に一覧から開き直すと付けられます)"
                                .into(),
                        )
                    }
                }
            }
            OutlineAction::Save(a, label) => {
                if let Some(o) = owner {
                    effects = self.save_bookmark(&o, a, label);
                }
            }
        }
        if self.marks.box_outline.is_some() {
            self.marks.box_outline = keep.then_some(state);
        }
        Some(effects)
    }

    fn compose_owner_key(&self) -> Option<OwnerKey> {
        self.compose_owner()
    }

    /// The box transcript as outline rows: shown history (with saved
    /// coordinates when known), then this run's turns.
    fn box_items(&self) -> Vec<OutlineItem> {
        let owner = self.compose_owner_key();
        let mut items: Vec<OutlineItem> = self
            .compose_messages()
            .iter()
            .enumerate()
            .map(|(i, m)| OutlineItem {
                kind: role_kind(&m.role),
                title: first_line(&m.content),
                anchor: owner.as_ref().and_then(|o| {
                    self.coord_of(o, m).map(|c| MessageAnchor {
                        segment_id: c.segment_id.clone(),
                        message_id: c.message_id,
                    })
                }),
                jump: Jump::Row(RowKey::Base(i)),
            })
            .collect();
        let Some(thread) = self.compose_thread() else {
            return items;
        };
        for (t, turn) in thread.turns.iter().enumerate() {
            items.push(OutlineItem {
                kind: OutlineKind::Prompt,
                title: first_line(&turn.prompt),
                anchor: None,
                jump: Jump::Row(RowKey::Prompt(t)),
            });
            if turn.acp {
                for (c, cell) in turn.cells.iter().enumerate() {
                    let (kind, title) = match cell {
                        Cell::Tool(tc) => (OutlineKind::Tool, first_line(&tc.title)),
                        Cell::Text(text) if !text.trim().is_empty() => {
                            (OutlineKind::Answer, first_line(text))
                        }
                        _ => continue,
                    };
                    items.push(OutlineItem {
                        kind,
                        title,
                        anchor: None,
                        jump: Jump::Row(RowKey::Cell(t, c)),
                    });
                }
            } else {
                for (name, what, _) in &turn.tools {
                    items.push(OutlineItem {
                        kind: OutlineKind::Tool,
                        title: first_line(&format!("{name}: {what}")),
                        anchor: None,
                        jump: Jump::Row(RowKey::Prompt(t)),
                    });
                }
                if !turn.reply.trim().is_empty() {
                    items.push(OutlineItem {
                        kind: OutlineKind::Answer,
                        title: first_line(&turn.reply),
                        anchor: None,
                        jump: Jump::Row(RowKey::Prompt(t)),
                    });
                }
            }
        }
        items
    }

    /// `★ しおり「label」` above a bookmarked history row of the box.
    pub fn box_bookmark_rule(&self, m: &PreviewMessage) -> Option<String> {
        let owner = self.compose_owner_key()?;
        let c = self.coord_of(&owner, m)?;
        let anchor = MessageAnchor {
            segment_id: c.segment_id.clone(),
            message_id: c.message_id,
        };
        self.marks.at(&owner, &anchor).map(Bookmark::rule)
    }

    pub(super) fn box_outline_panel(&self) -> Option<PanelView> {
        if self.mode != Mode::Compose {
            return None;
        }
        let state = self.marks.box_outline.as_ref()?;
        let owner = self.compose_owner_key();
        let items = self.box_items();
        let label = owner.clone().unwrap_or_else(|| OwnerKey {
            connection_id: "新規".into(),
            profile: String::new(),
            id: String::new(),
        });
        Some(self.outline_panel(&label, state, &items, "入力欄の会話"))
    }

    // ------------------------------------------------------------ shared

    fn toggle_bookmark(&mut self, owner: &OwnerKey, anchor: MessageAnchor) -> Vec<Effect> {
        if self.marks.at(owner, &anchor).is_some() {
            if !self.hosts.box_store {
                self.marks.remove(owner, &anchor);
                return Vec::new();
            }
            return vec![self.bookmark_set_job(
                owner,
                "remove",
                json!({"segment_id": anchor.segment_id, "message_id": anchor.message_id}),
            )];
        }
        self.save_bookmark(owner, anchor, String::new())
    }

    fn save_bookmark(
        &mut self,
        owner: &OwnerKey,
        anchor: MessageAnchor,
        label: String,
    ) -> Vec<Effect> {
        let mark = Bookmark {
            segment_id: anchor.segment_id,
            message_id: anchor.message_id,
            label: crate::outline::sanitize_label(&label),
        };
        if !self.hosts.box_store {
            if let Err(e) = self.marks.put(owner, mark) {
                self.status = StatusMessage::Error(e);
            }
            return Vec::new();
        }
        if let Some(e) = self.marks.refuse_add(owner, &mark.anchor()) {
            self.status = StatusMessage::Error(e);
            return Vec::new();
        }
        let value = serde_json::to_value(&mark).unwrap_or_default();
        vec![self.bookmark_set_job(owner, "add", value)]
    }

    fn bookmark_set_job(&self, owner: &OwnerKey, field: &str, value: Value) -> Effect {
        let mut request = json!({
            "op": "bookmarks_set",
            "connection_id": owner.connection_id,
            "profile": owner.profile,
            "id": owner.id,
        });
        request[field] = value;
        self.box_store_job(request)
    }

    /// Answers of `bookmarks_get` / `bookmarks_set`: each replaces only the
    /// list of the exact owner it names. A failed write keeps the list and
    /// is told; a failed read stays quiet (everything works without).
    pub(super) fn apply_bookmarks(&mut self, op: &str, result: Result<Value, String>) {
        let value = match result {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => v,
            Ok(v) => {
                if op == "bookmarks_set" {
                    let e = v.get("error").and_then(Value::as_str).unwrap_or("");
                    self.status = StatusMessage::Error(bookmark_error(e));
                }
                return;
            }
            Err(e) => {
                if op == "bookmarks_set" {
                    self.status = StatusMessage::Error(bookmark_error(&e));
                }
                return;
            }
        };
        let owner: Option<OwnerKey> = value
            .get("owner")
            .cloned()
            .and_then(|o| serde_json::from_value(o).ok());
        let rows: Option<Vec<Bookmark>> = value
            .get("bookmarks")
            .cloned()
            .and_then(|b| serde_json::from_value(b).ok());
        if let (Some(owner), Some(rows)) = (owner, rows) {
            let valid = |v: &str| crate::worksets::validate_identifier(v).is_ok();
            if valid(&owner.connection_id) && valid(&owner.profile) && valid(&owner.id) {
                self.marks.replace(owner, rows);
            }
        }
    }

    fn outline_page(&self) -> usize {
        usize::from(self.viewport_height.saturating_sub(8).max(1))
    }

    fn outline_panel(
        &self,
        owner: &OwnerKey,
        state: &OutlineState,
        items: &[OutlineItem],
        what: &str,
    ) -> PanelView {
        let marks = self.marks.get(owner);
        let visible = state.visible(items, marks);
        let who = if owner.profile.is_empty() {
            owner.connection_id.clone()
        } else {
            format!("{}/{}/{}", owner.connection_id, owner.profile, owner.id)
        };
        let store = if self.hosts.box_store {
            String::new()
        } else {
            " · しおりはこの実行中だけ (保存されません)".into()
        };
        let rows: Vec<PanelRow> = visible
            .iter()
            .map(|&i| {
                let item = &items[i];
                let mark = item
                    .anchor
                    .as_ref()
                    .and_then(|a| marks.iter().find(|b| b.is_at(a)));
                let star = match mark {
                    Some(b) if !b.label.is_empty() => format!("★「{}」 ", b.label),
                    Some(_) => "★ ".into(),
                    None => String::new(),
                };
                PanelRow {
                    label: format!("{} {star}{}", item.kind.label(), item.title),
                    detail: item
                        .anchor
                        .as_ref()
                        .map(|a| format!("{}/{}", a.segment_id, a.message_id))
                        .unwrap_or_else(|| "保存前".into()),
                }
            })
            .collect();
        let empty = if rows.is_empty() {
            match state.filter {
                OutlineFilter::Marks => " · しおりはありません (m で付ける)",
                _ => " · まだ何もありません",
            }
        } else {
            ""
        };
        let (fields, footer) = match &state.label {
            Some((a, text)) => (
                vec![PanelField {
                    label: format!(
                        "しおりの名前 ({}/{} · {} 文字まで)",
                        a.segment_id,
                        a.message_id,
                        crate::outline::MAX_LABEL_CHARS
                    ),
                    value: text.clone(),
                    focused: true,
                }],
                "Enter 保存 · Esc やめる".to_string(),
            ),
            None => (
                Vec::new(),
                "Enter 移動 · m しおり · e 名前 · Tab 絞り込み · j/k g/G 移動 · Esc 閉じる"
                    .to_string(),
            ),
        };
        PanelView {
            title: "目次".into(),
            summary: format!(
                "{who} · {what} · {} · しおり {}/{}{empty}{store}",
                state.filter.label(),
                marks.len(),
                crate::outline::MAX_BOOKMARKS_PER_OWNER
            ),
            selected: (!rows.is_empty()).then_some(state.selected.min(rows.len() - 1)),
            rows,
            fields,
            footer,
            ..Default::default()
        }
    }
}

fn bookmark_error(e: &str) -> String {
    if e.contains("bookmarks per conversation") {
        crate::outline::limit_message()
    } else if e.contains("bookmarks in total") {
        crate::outline::total_message()
    } else {
        format!(
            "しおりを保存できませんでした: {}",
            crate::model::short_cache_reason(if e.is_empty() { "box store failed" } else { e })
        )
    }
}
