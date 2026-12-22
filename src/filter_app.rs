//! Named project filters and borrowed-row presentation, separate from UI v2.
use super::*;
use crate::desk::NativeForm;
use crate::library::{GroupMode, SavedFilter, SortMode};
use crate::panel_view::{PanelRow, PanelView};

const FILTER_LABELS: [&str; 7] = [
    "Name (required)",
    "Connection ID (blank = any)",
    "Profile (blank = any)",
    "Project exact path (blank = any)",
    "Model (blank = any)",
    "Status (blank = any)",
    "Note: Enter saves; blank optionals are unset",
];

impl App {
    pub fn group_mode(&self) -> GroupMode {
        self.library_state.group_mode
    }
    pub fn sort_mode(&self) -> SortMode {
        self.library_state.sort_mode
    }

    pub(super) fn verified_logical_owner(&self, owner: &OwnerKey) -> OwnerKey {
        if self.sessions.iter().any(|row| row.owner_key() == *owner) {
            return owner.clone();
        }
        let mut candidates = self.sessions.iter().filter(|row| {
            row.connection_id == owner.connection_id
                && row.profile == owner.profile
                && row.lineage_ids.contains(&owner.id)
        });
        match (candidates.next(), candidates.next()) {
            (Some(row), None) => row.owner_key(),
            _ => owner.clone(),
        }
    }

    pub(super) fn remap_verified_owners(&mut self) {
        let remap_recents = |items: &[crate::worksets::RecentOwner]| {
            let mut seen = std::collections::HashSet::new();
            items
                .iter()
                .map(|item| crate::worksets::RecentOwner {
                    owner: self.verified_logical_owner(&item.owner),
                    opened_at: item.opened_at,
                })
                .filter(|item| seen.insert(item.owner.clone()))
                .collect::<Vec<_>>()
        };
        let recents = remap_recents(&self.recent_owners);
        let pending = self.pending_ui_state.clone().map(|mut state| {
            state.selected_owner = state
                .selected_owner
                .map(|owner| self.verified_logical_owner(&owner));
            state.recent_owners = remap_recents(&state.recent_owners);
            state
        });
        self.recent_owners = recents;
        self.pending_ui_state = pending;
        self.restore_owner = self
            .restore_owner
            .as_ref()
            .map(|owner| self.verified_logical_owner(owner));
        let mut seen = std::collections::HashSet::new();
        let positions = self
            .library_state
            .reader_positions
            .iter()
            .cloned()
            .map(|mut position| {
                position.owner = self.verified_logical_owner(&position.owner);
                position
            })
            .filter(|position| seen.insert(position.owner.clone()))
            .collect();
        self.library_state.reader_positions = positions;
    }

    fn projects(&self) -> Vec<crate::library::ProjectKey> {
        let mut projects = self
            .sessions
            .iter()
            .filter_map(crate::library::project_key)
            .collect::<Vec<_>>();
        projects.sort();
        projects.dedup();
        projects
    }

    pub(super) fn handle_library_key(&mut self, key: KeyCode) -> Vec<Effect> {
        let selected = self.selected_owner();
        let len = 4 + self.library_state.filters.len() + self.projects().len();
        match key {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Down | KeyCode::Char('j') => {
                self.desk.library_cursor = (self.desk.library_cursor + 1).min(len.saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.desk.library_cursor = self.desk.library_cursor.saturating_sub(1)
            }
            KeyCode::Home => self.desk.library_cursor = 0,
            KeyCode::End => self.desk.library_cursor = len.saturating_sub(1),
            KeyCode::PageDown => {
                self.desk.library_cursor =
                    (self.desk.library_cursor + 10).min(len.saturating_sub(1))
            }
            KeyCode::PageUp => {
                self.desk.library_cursor = self.desk.library_cursor.saturating_sub(10)
            }
            KeyCode::Char('n') => self.start_filter_edit(None, None),
            KeyCode::Char('e') => {
                if let Some(filter) = self
                    .desk
                    .library_cursor
                    .checked_sub(4)
                    .and_then(|i| self.library_state.filters.get(i))
                    .cloned()
                {
                    self.start_filter_edit(Some(filter), None);
                }
            }
            KeyCode::Char('d') => {
                if let Some(index) = self
                    .desk
                    .library_cursor
                    .checked_sub(4)
                    .filter(|i| *i < self.library_state.filters.len())
                {
                    let filter = self.library_state.filters.remove(index);
                    if self.library_state.active_filter.as_ref() == Some(&filter.name) {
                        self.library_state.active_filter = None;
                    }
                    self.desk.library_cursor = self
                        .desk
                        .library_cursor
                        .min(3 + self.library_state.filters.len() + self.projects().len());
                }
            }
            KeyCode::Enter => match self.desk.library_cursor {
                0 => {
                    self.library_state.group_mode = match self.group_mode() {
                        GroupMode::None => GroupMode::Project,
                        GroupMode::Project => GroupMode::Profile,
                        GroupMode::Profile => GroupMode::None,
                    }
                }
                1 => {
                    self.library_state.sort_mode = match self.sort_mode() {
                        SortMode::Updated => SortMode::Created,
                        SortMode::Created => SortMode::Status,
                        SortMode::Status => SortMode::Tokens,
                        SortMode::Tokens => SortMode::Cost,
                        SortMode::Cost => SortMode::Updated,
                    }
                }
                2 => {
                    self.library_state.active_filter = None;
                    self.mode = Mode::Normal;
                }
                3 => self.start_filter_edit(None, None),
                index => {
                    if let Some(filter) = self.library_state.filters.get(index - 4) {
                        self.library_state.active_filter = Some(filter.name.clone());
                        self.mode = Mode::Normal;
                    } else if let Some(project) = self
                        .projects()
                        .get(index - 4 - self.library_state.filters.len())
                        .cloned()
                    {
                        self.start_filter_edit(None, Some(project));
                    }
                }
            },
            _ => {}
        }
        self.restore_library_selection(selected);
        Vec::new()
    }

    fn restore_library_selection(&mut self, owner: Option<OwnerKey>) {
        self.selected = owner
            .and_then(|owner| {
                self.visible_rows()
                    .iter()
                    .position(|r| r.owner_key() == owner)
            })
            .unwrap_or_else(|| {
                self.selected
                    .min(self.visible_rows().len().saturating_sub(1))
            });
        self.mark_selection_changed();
    }

    fn start_filter_edit(
        &mut self,
        filter: Option<SavedFilter>,
        project: Option<crate::library::ProjectKey>,
    ) {
        let original_name = filter.as_ref().map(|f| f.name.clone());
        let values = if let Some(filter) = filter {
            vec![
                filter.name,
                filter.connection_id.unwrap_or_default(),
                filter.profile.unwrap_or_default(),
                filter.project.unwrap_or_default(),
                filter.model.unwrap_or_default(),
                filter.status.unwrap_or_default(),
            ]
        } else if let Some(project) = project {
            vec![
                String::new(),
                project.connection_id,
                project.profile,
                project.project,
                String::new(),
                String::new(),
            ]
        } else {
            vec![String::new(); 6]
        };
        self.desk.filter_form = Some(NativeForm {
            values,
            original_name,
            ..Default::default()
        });
        self.mode = Mode::FilterEdit;
    }

    pub(super) fn handle_filter_edit(&mut self, key: KeyCode) -> Vec<Effect> {
        if key == KeyCode::Esc {
            self.mode = Mode::Library;
            self.desk.filter_form = None;
            return Vec::new();
        }
        let Some(form) = &mut self.desk.filter_form else {
            self.mode = Mode::Library;
            return Vec::new();
        };
        if key != KeyCode::Enter {
            form.key(key);
            return Vec::new();
        }
        let v = &form.values;
        let optional = |i: usize| (!v[i].is_empty()).then(|| v[i].clone());
        let filter = SavedFilter {
            name: v[0].clone(),
            connection_id: optional(1),
            profile: optional(2),
            project: optional(3),
            model: optional(4),
            status: optional(5),
        };
        if let Err(error) = filter.validate() {
            self.status = StatusMessage::Error(error);
            return Vec::new();
        }
        if self
            .library_state
            .filters
            .iter()
            .any(|f| f.name == filter.name && Some(&f.name) != form.original_name.as_ref())
        {
            self.status = StatusMessage::Error("Filter name already exists".into());
            return Vec::new();
        }
        let index = if let Some(index) = form.original_name.as_ref().and_then(|name| {
            self.library_state
                .filters
                .iter()
                .position(|f| &f.name == name)
        }) {
            if self.library_state.active_filter.as_ref() == form.original_name.as_ref() {
                self.library_state.active_filter = Some(filter.name.clone());
            }
            self.library_state.filters[index] = filter;
            index
        } else if self.library_state.filters.len() < crate::library::MAX_FILTERS {
            self.library_state.filters.push(filter);
            self.library_state.filters.len() - 1
        } else {
            self.status = StatusMessage::Error("At most 16 saved filters".into());
            return Vec::new();
        };
        self.desk.library_cursor = index + 4;
        self.desk.filter_form = None;
        self.mode = Mode::Library;
        self.status = StatusMessage::Info(
            "Filter saved; Enter applies. Normal exit persists library metadata.".into(),
        );
        Vec::new()
    }

    pub(super) fn filter_panel(&self) -> PanelView {
        if self.mode == Mode::FilterEdit {
            return PanelView {
                title: "Edit saved filter".into(),
                summary: self.library_status(),
                fields: self
                    .desk
                    .filter_form
                    .as_ref()
                    .map_or_else(Vec::new, |form| form.fields(&FILTER_LABELS[..6])),
                footer:
                    "Tab/Shift-Tab fields · Enter validate/save · Esc cancel · blank optional = any"
                        .into(),
                ..Default::default()
            };
        }
        let mut rows = vec![
            PanelRow {
                label: format!("Group: {:?}", self.group_mode()),
                detail: "Enter cycles None → Project → Profile".into(),
            },
            PanelRow {
                label: format!("Sort: {:?}", self.sort_mode()),
                detail:
                    "Enter cycles Updated/Created/Status/Tokens/Cost; unknown metrics stay unknown"
                        .into(),
            },
            PanelRow {
                label: "All library metadata".into(),
                detail: "Clear the saved filter (scope/workset remain)".into(),
            },
            PanelRow {
                label: "New named saved filter".into(),
                detail: "Edit name and optional connection/profile/project/model/status".into(),
            },
        ];
        rows.extend(self.library_state.filters.iter().map(|f| PanelRow {
            label: format!(
                "{}{}",
                if self.library_state.active_filter.as_ref() == Some(&f.name) {
                    "● "
                } else {
                    ""
                },
                f.name
            ),
            detail: format!(
                "CID={} · profile={} · project={} · model={} · status={}",
                f.connection_id.as_deref().unwrap_or("any"),
                f.profile.as_deref().unwrap_or("any"),
                f.project.as_deref().unwrap_or("any"),
                f.model.as_deref().unwrap_or("any"),
                f.status.as_deref().unwrap_or("any")
            ),
        }));
        rows.extend(self.projects().into_iter().map(|p| {
            let label = self
                .sessions
                .iter()
                .find(|row| crate::library::project_key(row).as_ref() == Some(&p))
                .and_then(|row| row.project_label.clone())
                .unwrap_or_else(|| p.project.clone());
            PanelRow {
                label: format!("Project · {}/{} · {label}", p.connection_id, p.profile),
                detail: format!("key {} · Enter prepares a named project filter", p.project),
            }
        }));
        PanelView {
            title: "Projects / filters / sort".into(),
            summary: self.library_status(),
            rows,
            selected: Some(self.desk.library_cursor),
            footer: "↑/↓ select · Enter apply/cycle · n new · e edit · d remove filter · Esc back"
                .into(),
            ..Default::default()
        }
    }

    pub(super) fn library_status(&self) -> String {
        match &self.status {
            StatusMessage::Error(error) => sanitize_for_display(error),
            StatusMessage::Info(info) => sanitize_for_display(info),
            StatusMessage::None => {
                "Metadata-only private state; owner identity never changes".into()
            }
        }
    }
}
