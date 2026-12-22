//! Additional interactions; a child module can use the app's guarded state helpers.
use super::*;
use crate::worksets::{RecentOwner, Workset, WorksetMember};

impl App {
    pub fn owner_in_workset(&self, owner: &OwnerKey) -> bool {
        self.active_workset.as_ref().is_none_or(|name| {
            self.worksets
                .iter()
                .find(|set| &set.name == name)
                .is_some_and(|set| set.owner_matches(owner))
        })
    }

    fn owner_in_current_scope(&self, owner: &OwnerKey) -> bool {
        let scope_matches = match &self.scope {
            Scope::All => true,
            Scope::Source(id) => &owner.connection_id == id,
            Scope::Profile(id, profile) => &owner.connection_id == id && &owner.profile == profile,
            // Owner-only entries (e.g. Recent) carry no project; an owner
            // without loaded metadata fails closed rather than leaking in.
            Scope::Project(..) | Scope::ProjectSub(..) | Scope::Merged(_) => self
                .sessions
                .iter()
                .chain(self.quick_rows.iter())
                .find(|row| row.owner_key() == *owner)
                .is_some_and(|row| model::in_scope(row, &self.scope)),
        };
        scope_matches && self.owner_in_workset(owner)
    }

    pub fn quick_entries(&self) -> Vec<crate::quick::QuickEntry> {
        crate::quick::entries(
            &self.quick_rows,
            &self.recent_owners,
            self.quick_filter,
            &self.quick_query,
        )
        .into_iter()
        .filter(|entry| self.owner_in_current_scope(&entry.owner))
        .collect()
    }

    pub fn open_quick_switcher(&mut self) -> Vec<Effect> {
        self.cancel_pending_restore();
        self.layout.preview_overlay = false;
        self.focus = Focus::List;
        self.mode = Mode::QuickSwitch;
        self.quick_query.clear();
        self.quick_selected = 0;
        self.quick_filter = QuickFilter::All;
        self.quick_rows = self.sessions.clone();
        self.quick_offset = 0;
        self.quick_retry_offset = None;
        self.quick_has_more = false;
        self.quick_loading = true;
        self.quick_generation += 1;
        vec![Effect::Submit(self.quick_inventory_job())]
    }

    fn quick_inventory_job(&self) -> BridgeJob {
        BridgeJob {
            generation: self.quick_generation,
            kind: JobKind::QuickInventory,
            request: bridge::inventory_request(
                self.view.as_wire(),
                200,
                self.quick_offset,
                false,
                self.config_path.as_deref(),
            ),
        }
    }

    pub fn quick_load_more(&mut self) -> Vec<Effect> {
        if self.mode != Mode::QuickSwitch || self.quick_loading || !self.quick_has_more {
            return Vec::new();
        }
        self.quick_offset = self
            .quick_retry_offset
            .unwrap_or(self.quick_offset.saturating_add(200));
        self.quick_generation += 1;
        self.quick_loading = true;
        vec![Effect::Submit(self.quick_inventory_job())]
    }

    pub(super) fn handle_quick_key(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.quick_generation += 1;
                self.quick_loading = false;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.quick_filter = match (self.quick_filter, key == KeyCode::BackTab) {
                    (QuickFilter::All, false) | (QuickFilter::Pinned, true) => QuickFilter::Recent,
                    (QuickFilter::Recent, false) | (QuickFilter::All, true) => QuickFilter::Pinned,
                    _ => QuickFilter::All,
                };
                self.quick_selected = 0;
            }
            KeyCode::Down => {
                self.quick_selected =
                    (self.quick_selected + 1).min(self.quick_entries().len().saturating_sub(1))
            }
            KeyCode::Up => self.quick_selected = self.quick_selected.saturating_sub(1),
            KeyCode::PageDown => {
                self.quick_selected =
                    (self.quick_selected + 10).min(self.quick_entries().len().saturating_sub(1))
            }
            KeyCode::PageUp => self.quick_selected = self.quick_selected.saturating_sub(10),
            KeyCode::Home => self.quick_selected = 0,
            KeyCode::End => self.quick_selected = self.quick_entries().len().saturating_sub(1),
            KeyCode::Backspace => {
                self.quick_query.pop();
                self.quick_selected = 0;
            }
            KeyCode::Char(c) if !c.is_control() && self.quick_query.chars().count() < 200 => {
                self.quick_query.push(c);
                self.quick_selected = 0;
            }
            KeyCode::Enter => {
                if let Some(entry) = self.quick_entries().get(self.quick_selected) {
                    let owner = entry.owner.clone();
                    return vec![Effect::Submit(BridgeJob {
                        generation: self.generation,
                        kind: JobKind::Open(owner.clone()),
                        request: bridge::open_request(&owner, self.config_path.as_deref()),
                    })];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    pub(super) fn apply_quick_inventory(
        &mut self,
        generation: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if generation != self.quick_generation {
            return;
        }
        self.quick_loading = false;
        match result.and_then(|value| {
            serde_json::from_value::<InventoryResponse>(value)
                .map_err(|_| "malformed quick metadata response".into())
        }) {
            Ok(parsed) if parsed.ok => {
                let selected = self
                    .quick_entries()
                    .get(self.quick_selected)
                    .map(|entry| entry.owner.clone());
                if self.quick_offset == 0 {
                    self.quick_rows = parsed.sessions;
                } else {
                    model::merge_sessions(&mut self.quick_rows, parsed.sessions);
                }
                self.quick_has_more = parsed.has_more;
                if self.quick_retry_offset.is_some() {
                    self.status = StatusMessage::None;
                }
                self.quick_retry_offset = None;
                self.quick_selected = selected
                    .and_then(|owner| {
                        self.quick_entries()
                            .iter()
                            .position(|entry| entry.owner == owner)
                    })
                    .unwrap_or(0);
                if parsed
                    .sources
                    .iter()
                    .any(|s| s.stale || !s.reachable || s.error.is_some())
                {
                    self.mark_quick_page_incomplete();
                    self.status = StatusMessage::Info(
                        "Quick metadata incomplete: one or more sources unavailable".into(),
                    );
                }
            }
            Ok(_) => self.fail_quick_inventory("Quick metadata request failed".into()),
            Err(error) => self.fail_quick_inventory(error),
        }
    }

    fn fail_quick_inventory(&mut self, error: String) {
        self.mark_quick_page_incomplete();
        self.status = StatusMessage::Error(error);
    }

    fn mark_quick_page_incomplete(&mut self) {
        self.quick_retry_offset = Some(self.quick_offset);
        self.quick_has_more = true;
    }

    pub(super) fn record_recent(&mut self, owner: OwnerKey) {
        let opened_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        self.recent_owners.retain(|item| item.owner != owner);
        self.recent_owners
            .insert(0, RecentOwner { owner, opened_at });
        self.recent_owners.truncate(20);
    }

    pub fn scroll_list_by(&mut self, delta: i64) {
        self.focus = Focus::List;
        let max = self
            .visible_rows()
            .len()
            .saturating_sub(self.list_page_size());
        self.list_offset = (self.list_offset as i64 + delta).clamp(0, max as i64) as usize;
    }

    pub fn scroll_scope_by(&mut self, delta: i64) {
        self.focus = Focus::Scope;
        let max = self
            .scope_rows()
            .len()
            .saturating_sub(self.scope_page_size());
        self.scope_offset = (self.scope_offset as i64 + delta).clamp(0, max as i64) as usize;
    }

    fn list_page_size(&self) -> usize {
        (self.viewport_height.saturating_sub(5) / 2).max(1) as usize
    }
    fn scope_page_size(&self) -> usize {
        self.viewport_height.saturating_sub(5).max(1) as usize
    }

    pub(super) fn clamp_viewport_offsets(&mut self) {
        self.list_offset = self.list_offset.min(
            self.visible_rows()
                .len()
                .saturating_sub(self.list_page_size()),
        );
        self.scope_offset = self.scope_offset.min(
            self.scope_rows()
                .len()
                .saturating_sub(self.scope_page_size()),
        );
    }

    pub(super) fn ensure_cursor_visible(&mut self) {
        self.clamp_viewport_offsets();
        let (cursor, page, offset) = match self.focus {
            Focus::List => (self.selected, self.list_page_size(), &mut self.list_offset),
            Focus::Scope => (
                self.scope_selected,
                self.scope_page_size(),
                &mut self.scope_offset,
            ),
            Focus::Preview => return,
        };
        if cursor < *offset {
            *offset = cursor;
        } else if cursor >= offset.saturating_add(page) {
            *offset = cursor + 1 - page;
        }
    }

    pub fn begin_resize(&mut self, target: ResizeTarget, x: u16) {
        self.drag_resize = Some(DragResize {
            target,
            start_x: x,
            layout: self.layout,
        });
    }
    pub fn drag_to(&mut self, x: u16) {
        if let Some(drag) = self.drag_resize {
            let delta = i32::from(x) - i32::from(drag.start_x);
            match drag.target {
                ResizeTarget::Sources => {
                    self.layout.sources_width = (i32::from(drag.layout.sources_width) + delta)
                        .clamp(
                            i32::from(crate::layout::SOURCES_MIN),
                            i32::from(crate::layout::SOURCES_MAX),
                        ) as u16
                }
                ResizeTarget::Split => {
                    self.layout.balance = (i32::from(drag.layout.balance) + delta).clamp(
                        -i32::from(crate::layout::BALANCE_MAX),
                        i32::from(crate::layout::BALANCE_MAX),
                    ) as i16
                }
            }
            self.set_viewport(self.viewport_width, self.viewport_height);
        }
    }

    pub(super) fn update_preview_find(&mut self, jump: bool) {
        self.preview_hit_rows = crate::reader::search_hits(
            &self.preview_text_base(),
            &self.preview_query,
            self.preview_render_width(),
        )
        .into_iter()
        .map(|hit| hit.row)
        .collect();
        self.preview_hit_index = self
            .preview_hit_index
            .min(self.preview_hit_rows.len().saturating_sub(1));
        if jump {
            self.jump_preview_hit();
        }
    }
    fn jump_preview_hit(&mut self) {
        if let Some(row) = self.preview_hit_rows.get(self.preview_hit_index) {
            self.preview_scroll = (*row).min(self.preview_max_scroll());
        }
    }
    pub(super) fn next_preview_hit(&mut self, forward: bool) {
        let count = self.preview_hit_rows.len();
        if count == 0 {
            return;
        }
        self.preview_hit_index = if forward {
            (self.preview_hit_index + 1) % count
        } else {
            (self.preview_hit_index + count - 1) % count
        };
        self.jump_preview_hit();
    }
    pub(super) fn handle_find_key(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => {
                self.preview_query.clear();
                self.preview_hit_rows.clear();
                self.mode = Mode::Normal;
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                self.update_preview_find(true);
            }
            KeyCode::Backspace => {
                self.preview_query.pop();
                self.preview_hit_index = 0;
                self.update_preview_find(true);
            }
            KeyCode::Char(c) if !c.is_control() && self.preview_query.chars().count() < 200 => {
                self.preview_query.push(c);
                self.preview_hit_index = 0;
                self.update_preview_find(true);
            }
            _ => {}
        }
        Vec::new()
    }

    pub(super) fn open_copy_picker(&mut self) -> Vec<Effect> {
        if !self.preview_is_current() {
            self.status = StatusMessage::Info("No current preview to copy".into());
            return Vec::new();
        }
        self.copy_items =
            crate::reader::copy_items(&self.preview.as_ref().expect("current preview").messages);
        self.copy_owner = self.selected_owner();
        self.copy_selected = 0;
        if !self.copy_items.is_empty() {
            self.mode = Mode::CopyPicker;
        }
        Vec::new()
    }
    pub(super) fn handle_copy_key(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Down | KeyCode::Char('j') => {
                self.copy_selected =
                    (self.copy_selected + 1).min(self.copy_items.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.copy_selected = self.copy_selected.saturating_sub(1)
            }
            KeyCode::Enter if self.copy_owner != self.selected_owner() => {
                self.copy_items.clear();
                self.mode = Mode::Normal;
                self.status = StatusMessage::Error("Selection changed; reopen copy picker".into());
            }
            KeyCode::Enter => {
                if let Some(item) = self.copy_items.get(self.copy_selected).cloned() {
                    self.mode = Mode::Normal;
                    self.focus = Focus::Preview;
                    return vec![Effect::CopyClipboard(item)];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Built from the sources themselves, not the Sources rows, so the
    /// cross-host tree (which has no host/profile rows) still offers them.
    pub fn workset_editor_scopes(&self) -> Vec<Scope> {
        self.sources
            .iter()
            .flat_map(|source| {
                std::iter::once(Scope::Source(source.id.clone())).chain(
                    source
                        .profiles
                        .iter()
                        .map(|profile| Scope::Profile(source.id.clone(), profile.clone())),
                )
            })
            .collect()
    }
    fn member_for_scope(scope: &Scope) -> Option<WorksetMember> {
        match scope {
            Scope::All => None,
            Scope::Source(id) => Some(WorksetMember {
                connection_id: id.clone(),
                profile: None,
            }),
            // Worksets are connection/profile membership only.
            Scope::Profile(id, profile)
            | Scope::Project(id, profile, _)
            | Scope::ProjectSub(id, profile, _, _) => Some(WorksetMember {
                connection_id: id.clone(),
                profile: Some(profile.clone()),
            }),
            Scope::Merged(merged) => merged.connection_id.as_ref().map(|id| WorksetMember {
                connection_id: id.clone(),
                profile: merged.profile.clone(),
            }),
        }
    }
    pub(super) fn start_workset_edit(&mut self, index: Option<usize>) {
        self.cancel_pending_restore();
        self.layout.preview_overlay = false;
        self.focus = Focus::List;
        let existing = index.and_then(|i| self.worksets.get(i)).cloned();
        self.workset_edit_name = existing
            .as_ref()
            .map(|set| set.name.clone())
            .unwrap_or_default();
        self.workset_edit_original = existing.as_ref().map(|set| set.name.clone());
        self.workset_edit_members = existing
            .map(|set| set.members)
            .unwrap_or_else(|| Self::member_for_scope(&self.scope).into_iter().collect());
        self.workset_edit_cursor = 0;
        self.workset_edit_name_focus = true;
        self.mode = Mode::WorksetEdit;
    }
    pub(super) fn handle_worksets_key(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Down | KeyCode::Char('j') => {
                self.workset_cursor =
                    (self.workset_cursor + 1).min(self.worksets.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.workset_cursor = self.workset_cursor.saturating_sub(1)
            }
            KeyCode::Char('n') => self.start_workset_edit(None),
            KeyCode::Char('e') => {
                if self.workset_cursor < self.worksets.len() {
                    self.start_workset_edit(Some(self.workset_cursor));
                }
            }
            KeyCode::Enter => {
                if let Some(set) = self.worksets.get(self.workset_cursor) {
                    self.active_workset = Some(set.name.clone());
                    self.scope = Scope::All;
                    self.scope_selected = 0;
                    self.selected = 0;
                    self.list_offset = 0;
                    self.mode = Mode::Normal;
                    self.focus = Focus::List;
                    self.cancel_pending_restore();
                    self.mark_selection_changed();
                }
            }
            _ => {}
        }
        Vec::new()
    }
    pub(super) fn handle_workset_edit_key(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => self.mode = Mode::Worksets,
            KeyCode::Tab | KeyCode::BackTab => {
                self.workset_edit_name_focus = !self.workset_edit_name_focus
            }
            KeyCode::Enter => self.save_workset_editor(),
            KeyCode::Backspace if self.workset_edit_name_focus => {
                self.workset_edit_name.pop();
            }
            KeyCode::Char(c)
                if self.workset_edit_name_focus
                    && !c.is_control()
                    && self.workset_edit_name.chars().count() < 64 =>
            {
                self.workset_edit_name.push(c)
            }
            KeyCode::Down | KeyCode::Char('j') if !self.workset_edit_name_focus => {
                self.workset_edit_cursor = (self.workset_edit_cursor + 1)
                    .min(self.workset_editor_scopes().len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') if !self.workset_edit_name_focus => {
                self.workset_edit_cursor = self.workset_edit_cursor.saturating_sub(1)
            }
            KeyCode::Char(' ') if !self.workset_edit_name_focus => {
                if let Some(member) = self
                    .workset_editor_scopes()
                    .get(self.workset_edit_cursor)
                    .and_then(Self::member_for_scope)
                {
                    if let Some(index) = self
                        .workset_edit_members
                        .iter()
                        .position(|item| item == &member)
                    {
                        self.workset_edit_members.remove(index);
                    } else if self.workset_edit_members.len() < 32 {
                        self.workset_edit_members.push(member);
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }
    fn save_workset_editor(&mut self) {
        let set = Workset {
            name: self.workset_edit_name.clone(),
            members: self.workset_edit_members.clone(),
        };
        if let Err(error) = set.validate() {
            self.status = StatusMessage::Error(error);
            return;
        }
        if self.worksets.iter().any(|item| {
            item.name == set.name && Some(&item.name) != self.workset_edit_original.as_ref()
        }) {
            self.status = StatusMessage::Error("Workset name already exists".into());
            return;
        }
        if let Some(index) = self
            .workset_edit_original
            .as_ref()
            .and_then(|name| self.worksets.iter().position(|item| &item.name == name))
        {
            if self.active_workset.as_ref() == self.workset_edit_original.as_ref() {
                self.active_workset = Some(set.name.clone());
            }
            self.worksets[index] = set;
        } else if self.worksets.len() < 16 {
            self.worksets.push(set);
        } else {
            self.status = StatusMessage::Error("At most 16 worksets".into());
            return;
        }
        self.mode = Mode::Worksets;
        self.status = StatusMessage::Info("Workset saved; normal exit persists UI state".into());
    }
    pub(super) fn invalidate_read_snapshots(&mut self) {
        self.invalidate_library_reads();
        self.generation += 1;
        self.loading = false;
        self.loading_more = false;
        self.quick_generation += 1;
        if self.quick_loading {
            self.mark_quick_page_incomplete();
        }
        self.quick_loading = false;
        for row in &mut self.quick_rows {
            if let Some(fresh) = self
                .sessions
                .iter()
                .find(|item| item.owner_key() == row.owner_key())
            {
                *row = fresh.clone();
            }
        }
    }
}
