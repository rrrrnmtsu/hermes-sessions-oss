//! Full-screen library workflows. Effects carry captured logical owners.
use super::*;
use crate::desk::{FullReader, ReaderResponse};
use crate::panel_view::{PanelField, PanelRow, PanelView};
use serde_json::json;

impl App {
    pub(super) fn open_reader(&mut self) -> Vec<Effect> {
        let Some(owner) = self.selected_owner() else {
            return Vec::new();
        };
        self.open_reader_owner(owner)
    }

    fn open_reader_owner(&mut self, owner: OwnerKey) -> Vec<Effect> {
        let position = self.library_state.position(&owner).cloned();
        let around = position.as_ref().map(|p| crate::desk::MessageAnchor {
            segment_id: p.segment_id.clone(),
            message_id: p.message_id,
        });
        let effects = self.open_reader_around(owner, around);
        if let (Some(reader), Some(position)) = (&mut self.desk.reader, position) {
            reader.restore_scroll = position.scroll;
        }
        effects
    }

    pub(super) fn open_reader_around(
        &mut self,
        owner: OwnerKey,
        around: Option<crate::desk::MessageAnchor>,
    ) -> Vec<Effect> {
        self.save_reader_position();
        self.cancel_pending_restore();
        self.mode = Mode::Reader;
        self.desk.reader_generation += 1;
        self.desk.reader = Some(FullReader::new(owner.clone()));
        self.desk
            .reader
            .as_mut()
            .expect("reader initialized")
            .around = around.clone();
        self.reader_live_pending = false;
        let cached = !self.cache_bypass.contains(&owner.connection_id);
        self.reader_cached_inflight = cached.then_some(self.desk.reader_generation);
        let mut effects = vec![Effect::Submit(self.reader_initial_job(
            owner.clone(),
            around,
            cached,
        ))];
        // r10-c: the owner's bookmarks come from the private store.
        effects.extend(self.request_bookmarks(&owner));
        effects
    }

    /// The opening page: answered from the transcript cache when `cached`,
    /// otherwise live (which refreshes that cache). Both replace the rows.
    fn reader_initial_job(
        &self,
        owner: OwnerKey,
        around: Option<crate::desk::MessageAnchor>,
        cached: bool,
    ) -> BridgeJob {
        let mut request = bridge::preview_request(&owner, self.config_path.as_deref());
        request["op"] = json!("reader");
        request["limit"] = json!(40);
        request["max_chars"] = json!(16000);
        request["include_archived"] = json!(self.include_archived);
        if let Some(around) = around {
            request["around"] = json!(around);
        }
        if cached {
            request["cached"] = json!(true);
        }
        BridgeJob {
            generation: self.desk.reader_generation,
            kind: JobKind::Reader(owner),
            request,
        }
    }

    /// The live refresh that follows a cached Reader answer, once.
    pub(super) fn tick_reader_refresh(&mut self) -> Vec<Effect> {
        if !std::mem::take(&mut self.reader_live_pending)
            || !matches!(
                self.mode,
                Mode::Reader | Mode::ReaderFind | Mode::ReaderCopy
            )
        {
            return Vec::new();
        }
        let Some(reader) = &self.desk.reader else {
            return Vec::new();
        };
        let (owner, around) = (reader.owner.clone(), reader.around.clone());
        // Its own generation: a late answer to the cached request can never
        // be taken for the live one (or the other way round).
        self.desk.reader_generation += 1;
        self.reader_cached_inflight = None;
        vec![Effect::Submit(
            self.reader_initial_job(owner, around, false),
        )]
    }

    pub(super) fn handle_reader_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if let Some(effects) = self.reader_outline_key(key) {
            return effects;
        }
        let max = self.reader_max_scroll();
        let height = self.reader_area().height;
        match key {
            KeyCode::Esc => {
                let to_search = self
                    .desk
                    .reader
                    .as_ref()
                    .is_some_and(|r| r.return_to_search);
                self.save_reader_position();
                self.desk.reader_generation += 1;
                self.desk.reader = None;
                self.reader_live_pending = false;
                self.mode = if to_search {
                    Mode::BodySearch
                } else {
                    Mode::Normal
                };
            }
            KeyCode::Char('f') => {
                if let Some(reader) = &mut self.desk.reader {
                    reader.query.clear();
                    reader.hit_index = 0;
                }
                self.mode = Mode::ReaderFind;
            }
            KeyCode::Char('c') => {
                if let Some(reader) = &self.desk.reader {
                    let messages = reader
                        .messages
                        .iter()
                        .map(|m| model::PreviewMessage {
                            role: m.role.clone(),
                            content: m.content.clone(),
                            timestamp: m.timestamp,
                        })
                        .collect::<Vec<_>>();
                    self.copy_items = crate::reader::copy_items(&messages);
                    self.copy_selected = 0;
                    self.copy_owner = Some(reader.owner.clone());
                    if !self.copy_items.is_empty() {
                        self.mode = Mode::ReaderCopy;
                    }
                }
            }
            KeyCode::Char('n') => self.reader_next_hit(true),
            KeyCode::Char('N') => self.reader_next_hit(false),
            KeyCode::Char('m') => {
                self.markdown_preview = !self.markdown_preview;
            }
            // r10-c: outline and bookmarks (`m` stays the markdown toggle here).
            KeyCode::Char('o' | 'O') => {
                self.open_reader_outline(crate::outline::OutlineFilter::All)
            }
            KeyCode::Char('b') => return self.toggle_reader_bookmark(),
            KeyCode::Char('B') => self.open_reader_outline(crate::outline::OutlineFilter::Marks),
            _ => {
                if let Some(reader) = &mut self.desk.reader {
                    reader.scroll = match key {
                        KeyCode::Home => 0,
                        KeyCode::End => max,
                        KeyCode::PageDown => reader.scroll.saturating_add(height).min(max),
                        KeyCode::PageUp => reader.scroll.saturating_sub(height),
                        KeyCode::Down | KeyCode::Char('j') => {
                            reader.scroll.saturating_add(1).min(max)
                        }
                        KeyCode::Up | KeyCode::Char('k') => reader.scroll.saturating_sub(1),
                        _ => reader.scroll.min(max),
                    };
                }
            }
        }
        Vec::new()
    }

    fn reader_area(&self) -> ratatui::layout::Rect {
        crate::library_ui::text_area(ratatui::layout::Rect::new(
            0,
            0,
            self.viewport_width,
            self.viewport_height,
        ))
    }

    fn reader_text_base(&self) -> ratatui::text::Text<'static> {
        let mut lines = Vec::new();
        if let Some(reader) = &self.desk.reader {
            for m in &reader.messages {
                lines.extend(self.history_message_lines(m));
            }
        }
        ratatui::text::Text::from(lines)
    }

    fn history_message_lines(
        &self,
        m: &crate::desk::HistoryMessage,
    ) -> Vec<ratatui::text::Line<'static>> {
        let mark = self.reader_mark_suffix(m);
        let mut lines = vec![ratatui::text::Line::from(sanitize_for_display(&format!(
            "── {} · {}/{}{mark} ──",
            m.role, m.segment_id, m.id
        )))];
        if self.markdown_preview {
            lines.extend(crate::markdown::render(&m.content));
        } else {
            lines.extend(
                sanitize_for_display(&m.content)
                    .split('\n')
                    .map(|line| ratatui::text::Line::from(line.to_string())),
            );
        }
        lines.push(ratatui::text::Line::default());
        lines
    }

    pub(super) fn reader_message_offsets(&self) -> Vec<(crate::desk::MessageAnchor, u16)> {
        let Some(reader) = &self.desk.reader else {
            return Vec::new();
        };
        let width = self.reader_area().width;
        let mut offset = 0usize;
        reader
            .messages
            .iter()
            .map(|m| {
                let current = offset.min(u16::MAX as usize) as u16;
                offset = offset.saturating_add(
                    ratatui::widgets::Paragraph::new(ratatui::text::Text::from(
                        self.history_message_lines(m),
                    ))
                    .wrap(ratatui::widgets::Wrap { trim: false })
                    .line_count(width),
                );
                (
                    crate::desk::MessageAnchor {
                        segment_id: m.segment_id.clone(),
                        message_id: m.id,
                    },
                    current,
                )
            })
            .collect()
    }

    fn current_reader_position(&self) -> Option<crate::library::ReaderPosition> {
        let reader = self.desk.reader.as_ref()?;
        let scroll = reader.scroll.min(self.reader_max_scroll());
        let (anchor, row) = self
            .reader_message_offsets()
            .into_iter()
            .rev()
            .find(|(_, row)| *row <= scroll)?;
        Some(crate::library::ReaderPosition {
            owner: reader.owner.clone(),
            segment_id: anchor.segment_id,
            message_id: anchor.message_id,
            scroll: scroll.saturating_sub(row),
        })
    }

    /// The message at the top of the Reader view.
    pub(super) fn reader_top_anchor(&self) -> Option<crate::desk::MessageAnchor> {
        self.current_reader_position()
            .map(|p| crate::desk::MessageAnchor {
                segment_id: p.segment_id,
                message_id: p.message_id,
            })
    }

    pub fn save_reader_position(&mut self) {
        if let Some(position) = self.current_reader_position() {
            let _ = self.library_state.upsert_position(position);
        }
    }

    pub(super) fn reader_max_scroll(&self) -> u16 {
        let area = self.reader_area();
        ratatui::widgets::Paragraph::new(self.reader_text_base())
            .wrap(ratatui::widgets::Wrap { trim: false })
            .line_count(area.width)
            .saturating_sub(area.height as usize)
            .min(u16::MAX as usize) as u16
    }

    pub(super) fn clamp_reader_scroll(&mut self) {
        let max = self.reader_max_scroll();
        if let Some(reader) = &mut self.desk.reader {
            reader.scroll = reader.scroll.min(max);
        }
    }

    fn reader_next_hit(&mut self, forward: bool) {
        let Some(reader) = &self.desk.reader else {
            return;
        };
        let hits = crate::reader::search_hits(
            &self.reader_text_base(),
            &reader.query,
            self.reader_area().width,
        );
        if hits.is_empty() {
            return;
        }
        let max = self.reader_max_scroll();
        let reader = self.desk.reader.as_mut().expect("reader checked");
        reader.hit_index = if forward {
            (reader.hit_index + 1) % hits.len()
        } else {
            (reader.hit_index + hits.len() - 1) % hits.len()
        };
        reader.scroll = hits[reader.hit_index].row.min(max);
    }

    pub(super) fn handle_reader_find(&mut self, key: KeyCode) -> Vec<Effect> {
        if let Some(reader) = &mut self.desk.reader {
            match key {
                KeyCode::Esc => {
                    reader.query.clear();
                    self.mode = Mode::Reader;
                }
                KeyCode::Enter => {
                    self.mode = Mode::Reader;
                }
                KeyCode::Backspace => {
                    reader.query.pop();
                }
                KeyCode::Char(c) if !c.is_control() && reader.query.chars().count() < 200 => {
                    reader.query.push(c)
                }
                _ => {}
            }
            reader.hit_index = 0;
        }
        let query = self.desk.reader.as_ref().map_or("", |r| r.query.as_str());
        let hits =
            crate::reader::search_hits(&self.reader_text_base(), query, self.reader_area().width);
        let max = self.reader_max_scroll();
        if let (Some(reader), Some(hit)) = (&mut self.desk.reader, hits.first()) {
            reader.scroll = hit.row.min(max);
        }
        Vec::new()
    }

    pub(super) fn handle_reader_copy(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => self.mode = Mode::Reader,
            KeyCode::Down | KeyCode::Char('j') => {
                self.copy_selected =
                    (self.copy_selected + 1).min(self.copy_items.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.copy_selected = self.copy_selected.saturating_sub(1)
            }
            KeyCode::Enter => {
                self.mode = Mode::Reader;
                if self.desk.reader.as_ref().map(|r| &r.owner) == self.copy_owner.as_ref()
                    && let Some(item) = self.copy_items.get(self.copy_selected).cloned()
                {
                    return vec![Effect::CopyClipboard(item)];
                }
                self.status =
                    StatusMessage::Error("Reader owner changed; reopen copy picker".into());
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn reader_load_more(&mut self) -> Vec<Effect> {
        if self.mode != Mode::Reader {
            return Vec::new();
        }
        let Some(reader) = self.desk.reader.as_mut() else {
            return Vec::new();
        };
        if reader.loading || (!reader.has_more && !reader.failed) {
            return Vec::new();
        }
        reader.loading = true;
        self.desk.reader_generation += 1;
        if matches!(reader.cache, crate::model::CacheBadge::Failed(_)) {
            // Retry the refresh the stale rows are waiting for, not an older page.
            reader.replace_next = true;
            let (owner, around) = (reader.owner.clone(), reader.around.clone());
            self.reader_cached_inflight = None;
            return vec![Effect::Submit(
                self.reader_initial_job(owner, around, false),
            )];
        }
        let mut request = bridge::preview_request(&reader.owner, self.config_path.as_deref());
        request["op"] = json!("reader");
        request["limit"] = json!(40);
        request["max_chars"] = json!(16000);
        request["include_archived"] = json!(self.include_archived);
        if let Some(before) = &reader.next_before {
            request["before"] = json!(before);
        } else if reader.messages.is_empty()
            && let Some(around) = &reader.around
        {
            request["around"] = json!(around);
        }
        vec![Effect::Submit(BridgeJob {
            generation: self.desk.reader_generation,
            kind: JobKind::Reader(reader.owner.clone()),
            request,
        })]
    }

    pub(super) fn apply_reader(
        &mut self,
        owner: OwnerKey,
        generation: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if generation != self.desk.reader_generation
            || self
                .desk
                .reader
                .as_ref()
                .is_none_or(|reader| reader.owner != owner)
            || !matches!(
                self.mode,
                Mode::Reader | Mode::ReaderFind | Mode::ReaderCopy
            )
        {
            return;
        }
        let old_position = self.current_reader_position();
        let was_cached = self.reader_cached_inflight == Some(generation);
        self.reader_cached_inflight = None;
        let mut offline = false;
        let mut cache_note = None;
        let mut schedule_live = false;
        let mut bypass = None;
        let mut error = None;
        let reader = self.desk.reader.as_mut().expect("reader owner checked");
        let initial = reader.replace_next;
        reader.loading = false;
        reader.failed = true;
        match result.and_then(|value| {
            serde_json::from_value::<ReaderResponse>(value)
                .map_err(|_| "malformed reader response".into())
        }) {
            Ok(response) if response.ok => {
                let cache = response.cache.clone().unwrap_or_default();
                let live_from_cache = !was_cached && cache.is_hit();
                cache_note = Some(cache.clone());
                if cache.state == "bypass" {
                    bypass = Some(owner.connection_id.clone());
                }
                let cursor_valid = response.next_before.as_ref().is_some_and(|cursor| {
                    !cursor.is_empty()
                        && cursor.len() <= 4096
                        && !cursor.chars().any(char::is_control)
                });
                let malformed = response.messages.len() > 40
                    || response
                        .messages
                        .iter()
                        .map(|message| message.content.chars().count())
                        .sum::<usize>()
                        > 16000
                    || response.messages.iter().any(|message| {
                        message.id < 0
                            || !message.timestamp.is_finite()
                            || crate::worksets::validate_identifier(&message.segment_id).is_err()
                            || !matches!(message.role.as_str(), "user" | "assistant")
                    })
                    || (response.has_more
                        && (!cursor_valid
                            || (!initial && response.next_before == reader.next_before)));
                if was_cached && (malformed || (cache.wants_live() && !cache.is_hit())) {
                    // Nothing cached worth showing: the live read decides.
                    schedule_live = true;
                    reader.loading = true;
                    reader.failed = false;
                } else if malformed {
                    self.status = StatusMessage::Error(
                        "Malformed or oversized reader page; Ctrl-L retries the same cursor".into(),
                    );
                    return;
                } else {
                    if initial {
                        reader.messages = response.messages;
                        reader.truncated = response.truncated;
                    } else {
                        let mut messages = Vec::new();
                        let mut seen = std::collections::HashSet::new();
                        // Older pages are canonical prefixes. Wall clocks and physical
                        // segment names cannot reconstruct the backend's display order.
                        for message in response
                            .messages
                            .into_iter()
                            .chain(reader.messages.iter().cloned())
                        {
                            if seen.insert((message.segment_id.clone(), message.id)) {
                                messages.push(message);
                            }
                        }
                        reader.messages = messages;
                        reader.truncated |= response.truncated;
                    }
                    reader.next_before = response.next_before;
                    reader.has_more = response.has_more;
                    reader.failed = false;
                    if was_cached && cache.is_hit() {
                        reader.cache = crate::model::CacheBadge::Refreshing;
                        reader.loading = true;
                        schedule_live = true;
                    } else if live_from_cache {
                        // A live read must not come back from the cache; the
                        // rows stay badged instead of reading as verified.
                        reader.cache =
                            crate::model::CacheBadge::Failed("ライブで確認できませんでした".into());
                    } else if initial {
                        reader.cache = crate::model::CacheBadge::None;
                        reader.replace_next = false;
                    }
                }
            }
            Ok(response) => {
                offline = response.kind.as_deref() == Some("unreachable");
                error = Some(
                    response
                        .error
                        .unwrap_or_else(|| "reader request failed".into()),
                )
            }
            Err(e) => error = Some(e),
        }
        if let Some(cache) = cache_note {
            self.note_cache_answer(&owner, was_cached, &cache);
            if cache.state == "older" && cache.from_cache {
                self.hosts.older_cached.insert(owner.clone());
            } else if !was_cached && cache.state == "fresh" {
                self.hosts.older_cached.remove(&owner);
            }
        }
        if offline && !was_cached {
            self.hosts.offline_owners.insert(owner.clone());
        }
        if let Some(error) = error {
            let reader = self.desk.reader.as_mut().expect("reader owner checked");
            if was_cached {
                schedule_live = true;
                reader.loading = true;
                reader.failed = false;
            } else if initial && reader.cache != crate::model::CacheBadge::None {
                reader.cache =
                    crate::model::CacheBadge::Failed(crate::model::short_cache_reason(&error));
            } else {
                self.status = StatusMessage::Error(error);
            }
        }
        if let Some(connection_id) = bypass {
            self.cache_bypass.insert(connection_id);
        }
        self.reader_live_pending |= schedule_live;
        if self.desk.reader.as_ref().is_some_and(|r| !r.failed) {
            let reader = self.desk.reader.as_ref().expect("reader checked");
            let desired = old_position
                .map(|p| {
                    (
                        crate::desk::MessageAnchor {
                            segment_id: p.segment_id,
                            message_id: p.message_id,
                        },
                        p.scroll,
                    )
                })
                .or_else(|| {
                    reader
                        .around
                        .clone()
                        .map(|anchor| (anchor, reader.restore_scroll))
                });
            let offsets = self.reader_message_offsets();
            let max = self.reader_max_scroll();
            if let Some((anchor, scroll)) = desired
                && let Some((_, row)) = offsets.iter().find(|(candidate, _)| candidate == &anchor)
            {
                self.desk.reader.as_mut().expect("reader checked").scroll =
                    row.saturating_add(scroll).min(max);
            }
        }
    }

    pub fn library_panel(&self) -> Option<PanelView> {
        // r10-c: the input box's outline (Ctrl-X O) is drawn as a panel too.
        if let Some(panel) = self.box_outline_panel() {
            return Some(panel);
        }
        if matches!(self.mode, Mode::Artifacts | Mode::ArtifactAction) {
            return Some(self.artifacts_panel());
        }
        if matches!(
            self.mode,
            Mode::Palette
                | Mode::NewSession
                | Mode::ActionPending
                | Mode::ArchiveConfirm
                | Mode::Export
        ) {
            return Some(self.operation_panel());
        }
        if matches!(self.mode, Mode::Library | Mode::FilterEdit) {
            return Some(self.filter_panel());
        }
        if self.mode == Mode::BodySearch {
            return Some(self.body_search_panel());
        }
        if !matches!(
            self.mode,
            Mode::Reader | Mode::ReaderFind | Mode::ReaderCopy
        ) {
            return None;
        }
        let reader = self.desk.reader.as_ref()?;
        if self.mode == Mode::Reader
            && let Some(panel) = self.reader_outline_panel()
        {
            return Some(panel);
        }
        if self.mode == Mode::ReaderCopy {
            return Some(PanelView {
                title: "Copy loaded Reader text".into(),
                summary: format!(
                    "{}/{}/{}",
                    reader.owner.connection_id, reader.owner.profile, reader.owner.id
                ),
                rows: self
                    .copy_items
                    .iter()
                    .map(|item| PanelRow {
                        label: item.label.clone(),
                        detail: "Explicit Enter copies this item".into(),
                    })
                    .collect(),
                selected: Some(self.copy_selected),
                footer: "↑/↓ select · Enter copy · Esc back".into(),
                ..Default::default()
            });
        }
        let text =
            crate::reader::highlight(&self.reader_text_base(), &reader.query, reader.hit_index);
        let mut badge = self
            .cache_label(&reader.owner, &reader.cache)
            .map(|label| format!(" · {label}"))
            .unwrap_or_default();
        if self.hosts.older_cached.contains(&reader.owner) {
            // Older pages from the store were not re-read live.
            let age = self
                .hosts
                .cache_fetched
                .get(&reader.owner)
                .map(|at| {
                    format!(
                        " {}",
                        crate::model::cache_age_text(*at, crate::model::epoch_now())
                    )
                })
                .unwrap_or_default();
            badge.push_str(&format!(" · 古いページはキャッシュ{age}"));
        }
        Some(PanelView { title: "Full Reader".into(), summary: format!("{}/{}/{} · {} messages{}{}{}{}", reader.owner.connection_id, reader.owner.profile, reader.owner.id,reader.messages.len(), badge, if reader.loading { " · loading" } else { "" }, if reader.truncated { " · page truncated" } else { "" }, if reader.failed { " · failed: Ctrl-L retry" } else { "" }), text: Some(text), fields:if self.mode==Mode::ReaderFind {vec![PanelField{label:"Find loaded text".into(),value:reader.query.clone(),focused:true}]}else{Vec::new()}, footer: "o 目次 · b しおり · B しおり一覧 · f find · n/N next/previous · c copy · Pg/Home/End scroll · Ctrl-L older/retry · Esc back".into(), scroll: reader.scroll.min(self.reader_max_scroll()), ..Default::default() })
    }
}
