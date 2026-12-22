//! Explicit operations use native forms and the bridge's ordered action lane.
use super::*;
use crate::bridge::DraftScope;
use crate::desk::{NativeForm, PendingAction};
use crate::panel_view::{PanelField, PanelRow, PanelView};
use serde_json::{Value, json};

pub(super) fn literal_absolute_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/')
        || path.len() > 4096
        || path
            .chars()
            .any(|c| c.is_control() || matches!(c, '$' | '`' | '~'))
        || path.split('/').any(|p| matches!(p, "." | ".."))
    {
        return Err("Use an absolute literal path without traversal or expansion".into());
    }
    Ok(())
}

impl App {
    pub fn open_palette(&mut self) -> Vec<Effect> {
        self.cancel_pending_restore();
        self.mode = Mode::Palette;
        self.desk.palette_query.clear();
        self.desk.palette_cursor = 0;
        Vec::new()
    }
    // r12-nav: the catalog (every list action with its key) lives in
    // nav_app; entries that are not a list key are dispatched here.
    pub(super) fn handle_palette_key(&mut self, key: KeyCode) -> Vec<Effect> {
        let count = self.palette_entries().len();
        match key {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.nav.palette_note = None;
            }
            KeyCode::Down => {
                self.desk.palette_cursor =
                    (self.desk.palette_cursor + 1).min(count.saturating_sub(1))
            }
            KeyCode::Up => self.desk.palette_cursor = self.desk.palette_cursor.saturating_sub(1),
            KeyCode::Backspace => {
                self.desk.palette_query.pop();
                self.desk.palette_cursor = 0;
                self.nav.palette_note = None;
            }
            KeyCode::Char(c) if !c.is_control() && self.desk.palette_query.chars().count() < 80 => {
                self.desk.palette_query.push(c);
                self.desk.palette_cursor = 0;
                self.nav.palette_note = None;
            }
            KeyCode::Enter => {
                let Some(entry) = self
                    .palette_entries()
                    .get(self.desk.palette_cursor)
                    .copied()
                else {
                    return Vec::new();
                };
                if let Err(reason) = self.palette_available(entry) {
                    self.nav.palette_note = Some(format!("{}: {reason}", entry.label));
                    return Vec::new();
                }
                self.mode = Mode::Normal;
                self.nav.palette_note = None;
                return match entry.run {
                    crate::app::nav_app::PaletteRun::Key(c) => self.run_palette_key(c),
                    crate::app::nav_app::PaletteRun::New => self.open_new_wizard(),
                    crate::app::nav_app::PaletteRun::Quick => self.open_quick_switcher(),
                    crate::app::nav_app::PaletteRun::Export => self.open_export_form(),
                    crate::app::nav_app::PaletteRun::Artifacts => self.open_artifacts(),
                    crate::app::nav_app::PaletteRun::HsmChat => self.open_in_hsm(),
                    crate::app::nav_app::PaletteRun::Archived => {
                        self.include_archived = !self.include_archived;
                        self.invalidate_read_snapshots();
                        self.reset_inventory()
                    }
                };
            }
            _ => {}
        }
        Vec::new()
    }
    pub fn open_new_wizard(&mut self) -> Vec<Effect> {
        self.cancel_pending_restore();
        self.mode = Mode::NewSession;
        self.desk.operation_form = Some(NativeForm {
            values: vec![String::new(); 3],
            ..Default::default()
        });
        self.status = StatusMessage::None;
        Vec::new()
    }
    pub(super) fn handle_new_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if key == KeyCode::Esc {
            self.mode = Mode::Normal;
            self.desk.operation_form = None;
            return Vec::new();
        }
        let Some(form) = &mut self.desk.operation_form else {
            return Vec::new();
        };
        if key != KeyCode::Enter {
            form.key(key);
            return Vec::new();
        }
        match self.validated_draft() {
            Ok(scope) => self.start_draft_in_compose(scope),
            Err(error) => {
                self.status = StatusMessage::Error(error);
                Vec::new()
            }
        }
    }

    fn validated_draft(&self) -> Result<DraftScope, String> {
        let form = self
            .desk
            .operation_form
            .as_ref()
            .ok_or_else(|| "No new-session form is open".to_string())?;
        let scope = DraftScope {
            connection_id: form.values[0].clone(),
            profile: form.values[1].clone(),
            cwd: form.values[2].clone(),
        };
        crate::worksets::validate_identifier(&scope.connection_id)?;
        crate::worksets::validate_identifier(&scope.profile)?;
        if scope.profile.starts_with(['-', '.']) || scope.profile.contains(['/', '\\']) {
            return Err("Invalid profile".to_string());
        }
        literal_absolute_path(&scope.cwd)?;
        if !self.sources.iter().any(|source| {
            source.id == scope.connection_id && source.profiles.contains(&scope.profile)
        }) && !self
            .sessions
            .iter()
            .any(|r| r.connection_id == scope.connection_id && r.profile == scope.profile)
        {
            return Err("Choose an exact known connection ID/profile from the inventory".into());
        }
        Ok(scope)
    }

    /// Ctrl-T in the new-session form: the previous route, a Hermes TUI in a
    /// new herdr tab (for work that needs interactive approvals).
    pub fn submit_new_in_tab(&mut self) -> Vec<Effect> {
        if self.mode != Mode::NewSession {
            return Vec::new();
        }
        let scope = match self.validated_draft() {
            Ok(scope) => scope,
            Err(error) => {
                self.status = StatusMessage::Error(error);
                return Vec::new();
            }
        };
        let mut request = json!({"op":"new","connection_id":scope.connection_id,"profile":scope.profile,"cwd":scope.cwd});
        if let Some(config) = &self.config_path {
            request["config_path"] = json!(config);
        }
        self.submit_operation(JobKind::New(scope), request, Mode::NewSession)
    }
    pub(super) fn submit_operation(
        &mut self,
        kind: JobKind,
        request: Value,
        return_mode: Mode,
    ) -> Vec<Effect> {
        self.desk.action_generation += 1;
        let generation = self.desk.action_generation;
        self.desk.pending_action = Some(PendingAction {
            generation,
            kind: kind.clone(),
            return_mode,
        });
        self.mode = Mode::ActionPending;
        vec![Effect::Submit(BridgeJob {
            generation,
            kind,
            request,
        })]
    }

    pub(super) fn open_archive_confirmation(&mut self) -> Vec<Effect> {
        let Some(owner) = self.selected_owner() else {
            return Vec::new();
        };
        let Some(row) = self.sessions.iter().find(|row| row.owner_key() == owner) else {
            return Vec::new();
        };
        self.desk.archive_target = !row.archived;
        self.desk.operation_owner = Some(owner);
        self.mode = Mode::ArchiveConfirm;
        self.status = StatusMessage::None;
        Vec::new()
    }

    pub(super) fn handle_archive_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if key == KeyCode::Esc {
            self.mode = Mode::Normal;
            self.desk.operation_owner = None;
            return Vec::new();
        }
        if key != KeyCode::Enter {
            return Vec::new();
        }
        let Some(owner) = self.desk.operation_owner.clone() else {
            return Vec::new();
        };
        let mut request = bridge::open_request(&owner, self.config_path.as_deref());
        request["op"] = json!("archive");
        request["archived"] = json!(self.desk.archive_target);
        self.submit_operation(
            JobKind::Archive(owner, self.desk.archive_target),
            request,
            Mode::ArchiveConfirm,
        )
    }

    fn open_in_hsm(&mut self) -> Vec<Effect> {
        let Some(owner) = self.selected_owner() else {
            self.status = StatusMessage::Error(
                "No exact owner selected; hsm chat pane was not opened".into(),
            );
            return Vec::new();
        };
        let validation = (|| {
            crate::worksets::validate_identifier(&owner.connection_id)?;
            crate::worksets::validate_identifier(&owner.profile)?;
            crate::worksets::validate_identifier(&owner.id)?;
            // hsm parses positional argv; a leading '-' would become a flag.
            if [&owner.connection_id, &owner.profile, &owner.id]
                .iter()
                .any(|v| v.starts_with('-'))
                || owner.profile.starts_with('.')
                || owner.profile.contains(['/', '\\'])
            {
                return Err("Selected owner is not a valid hsm target".to_string());
            }
            Ok(())
        })();
        if let Err(error) = validation {
            self.status = StatusMessage::Error(error);
            return Vec::new();
        }
        let mut request = bridge::open_request(&owner, self.config_path.as_deref());
        request["op"] = json!("hsm_open");
        self.submit_operation(JobKind::HsmOpen(owner), request, Mode::Normal)
    }

    fn open_export_form(&mut self) -> Vec<Effect> {
        let Some(owner) = self.selected_owner() else {
            return Vec::new();
        };
        self.desk.operation_owner = Some(owner);
        self.desk.operation_form = Some(NativeForm {
            values: vec![String::new(); 2],
            ..Default::default()
        });
        self.mode = Mode::Export;
        self.status = StatusMessage::None;
        Vec::new()
    }

    pub(super) fn handle_export_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if key == KeyCode::Esc {
            self.mode = Mode::Normal;
            self.desk.operation_owner = None;
            self.desk.operation_form = None;
            return Vec::new();
        }
        let Some(form) = &mut self.desk.operation_form else {
            return Vec::new();
        };
        if key != KeyCode::Enter {
            form.key(key);
            return Vec::new();
        }
        if !matches!(form.values[0].as_str(), "md" | "jsonl") {
            self.status = StatusMessage::Error("Export format must be exactly md or jsonl".into());
            return Vec::new();
        }
        if let Err(error) = literal_absolute_path(&form.values[1]) {
            self.status = StatusMessage::Error(error);
            return Vec::new();
        }
        let Some(owner) = self.desk.operation_owner.clone() else {
            return Vec::new();
        };
        let mut request = bridge::open_request(&owner, self.config_path.as_deref());
        request["op"] = json!("export");
        request["format"] = json!(form.values[0]);
        request["destination"] = json!(form.values[1]);
        self.submit_operation(JobKind::Export(owner), request, Mode::Export)
    }

    pub(super) fn apply_archive(
        &mut self,
        owner: OwnerKey,
        archived: bool,
        generation: u64,
        result: Result<Value, String>,
    ) {
        let result = result.and_then(|value| {
            if value.get("ok").and_then(Value::as_bool) != Some(true) {
                return Ok(value);
            }
            if value.get("archived").and_then(Value::as_bool) != Some(archived)
                || value
                    .get("id")
                    .is_some_and(|id| id.as_str() != Some(owner.id.as_str()))
            {
                return Err("Archive owner/readback mismatch".into());
            }
            Ok(value)
        });
        if !self.apply_operation_result(
            JobKind::Archive(owner.clone(), archived),
            generation,
            result,
        ) {
            return;
        }
        let selected = self.selected_owner();
        if let Some(row) = self
            .sessions
            .iter_mut()
            .find(|row| row.owner_key() == owner)
        {
            row.archived = archived;
            row.runtime_status = Some("unknown".into());
            row.open_pane_id = None;
        }
        if archived {
            self.recent_owners.retain(|recent| recent.owner != owner);
            self.desk.search.hits.retain(|hit| hit.owner() != owner);
            if self
                .desk
                .reader
                .as_ref()
                .is_some_and(|reader| reader.owner == owner)
            {
                self.save_reader_position();
                self.desk.reader = None;
                if matches!(
                    self.mode,
                    Mode::Reader | Mode::ReaderFind | Mode::ReaderCopy
                ) {
                    self.mode = Mode::Normal;
                }
            }
        }
        self.invalidate_read_snapshots();
        self.selected = selected
            .and_then(|selected| {
                self.visible_rows()
                    .iter()
                    .position(|row| row.owner_key() == selected)
            })
            .unwrap_or_else(|| {
                self.selected
                    .min(self.visible_rows().len().saturating_sub(1))
            });
        self.mark_selection_changed();
    }

    pub(super) fn invalidate_library_reads(&mut self) {
        self.preview_generation += 1;
        self.last_previewed_owner = None;
        self.desk.reader_generation += 1;
        if let Some(reader) = &mut self.desk.reader
            && reader.loading
        {
            reader.loading = false;
            reader.failed = true;
        }
        self.desk.search_generation += 1;
        if self.desk.search.loading {
            self.desk.search.loading = false;
            self.desk.search.failed = true;
        }
        self.desk.activity_generation += 1;
        self.desk.activity_loading = false;
        self.desk.artifacts_generation += 1;
        if let Some(browser) = &mut self.desk.artifacts
            && browser.loading
        {
            browser.loading = false;
            browser.failed = true;
        }
    }
    pub(super) fn handle_pending_action_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if key == KeyCode::Esc {
            self.mode = Mode::Normal;
            self.desk.pending_action = None;
            self.desk.operation_form = None;
            self.status = StatusMessage::Info(
                "Action remains queued; Escape only closed its progress panel".into(),
            );
        }
        Vec::new()
    }
    pub(super) fn apply_operation_result(
        &mut self,
        kind: JobKind,
        generation: u64,
        result: Result<Value, String>,
    ) -> bool {
        let result = result.and_then(|value| {
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(value)
            } else {
                Err(value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Operation failed")
                    .to_string())
            }
        });
        let result = result.and_then(|value| {
            let owner = match &kind {
                JobKind::Export(owner)
                | JobKind::Archive(owner, _)
                | JobKind::OpenArtifact(owner)
                | JobKind::HsmOpen(owner) => Some(owner),
                _ => None,
            };
            if let Some(owner) = owner
                && [
                    ("connection_id", &owner.connection_id),
                    ("profile", &owner.profile),
                    ("id", &owner.id),
                ]
                .iter()
                .any(|(field, expected)| {
                    value
                        .get(*field)
                        .is_some_and(|v| v.as_str() != Some(expected.as_str()))
                })
            {
                return Err("Operation owner verification failed".into());
            }
            Ok(value)
        });
        let success = result.is_ok();
        let pending = self
            .desk
            .pending_action
            .as_ref()
            .is_some_and(|pending| pending.generation == generation && pending.kind == kind);
        if pending {
            let prior = self
                .desk
                .pending_action
                .take()
                .expect("pending action checked");
            if self.mode == Mode::ActionPending {
                self.mode = if success {
                    Mode::Normal
                } else {
                    prior.return_mode
                };
            }
            if success {
                self.desk.operation_form = None;
            }
        }
        self.status = match result {
            Ok(value) => StatusMessage::Info(
                match (
                    value.get("path").and_then(Value::as_str),
                    value.get("message").and_then(Value::as_str),
                ) {
                    (Some(path), _) => format!("Completed: {}", sanitize_for_display(path)),
                    (None, Some(message)) => sanitize_for_display(message),
                    (None, None) => "Explicit action completed".into(),
                },
            ),
            Err(error) => StatusMessage::Error(error),
        };
        success
    }
    pub(super) fn operation_panel(&self) -> PanelView {
        match self.mode {
            Mode::Palette => PanelView {
                title: "操作パレット · Action palette".into(),
                summary: self.selected_owner().map_or_else(
                    || "No selected logical owner".into(),
                    |o| format!("Selected: {}/{}/{}", o.connection_id, o.profile, o.id),
                ),
                fields: vec![PanelField {
                    label: "操作を絞り込む".into(),
                    value: self.desk.palette_query.clone(),
                    focused: true,
                }],
                rows: self
                    .palette_rows()
                    .into_iter()
                    .map(|(label, key, unavailable)| PanelRow {
                        label,
                        detail: match unavailable {
                            Some(reason) => format!("使えません: {reason}"),
                            None if key.is_empty() => "パレットから".into(),
                            None => format!("キー {key}"),
                        },
                    })
                    .collect(),
                selected: Some(self.desk.palette_cursor),
                footer: "文字で絞り込み · ↑/↓ 選択 · Enter 実行 (送信はしません) · Esc 閉じる"
                    .into(),
                ..Default::default()
            },
            Mode::NewSession => PanelView {
                title: "New Hermes draft (Enter: input box · Ctrl-T: tab, no prompt)".into(),
                summary: self.library_status(),
                fields: self
                    .desk
                    .operation_form
                    .as_ref()
                    .map_or_else(Vec::new, |f| {
                        f.fields(&[
                            "Connection ID (required)",
                            "Profile (required)",
                            "Absolute cwd (required)",
                        ])
                    }),
                rows: self
                    .sources
                    .iter()
                    .map(|source| PanelRow {
                        label: source.id.clone(),
                        detail: source.profiles.join(", "),
                    })
                    .collect(),
                footer: "Tab/Shift-Tab fields · Enter start in the input box · Ctrl-T tab draft · Esc cancel".into(),
                ..Default::default()
            },
            Mode::ArchiveConfirm => PanelView {
                title: if self.desk.archive_target {
                    "Confirm archive"
                } else {
                    "Confirm restore"
                }
                .into(),
                summary: self.library_status(),
                rows: self
                    .desk
                    .operation_owner
                    .as_ref()
                    .map(|owner| {
                        vec![PanelRow {
                            label: format!(
                                "{}/{}/{}",
                                owner.connection_id, owner.profile, owner.id
                            ),
                            detail: format!(
                                "Exact logical owner only · archived={}",
                                self.desk.archive_target
                            ),
                        }]
                    })
                    .unwrap_or_default(),
                footer: "Enter confirms exact owner · Esc cancels · other action keys blocked"
                    .into(),
                ..Default::default()
            },
            Mode::Export => PanelView {
                title: "Export exact logical owner (redacted)".into(),
                summary: self.library_status(),
                rows: self
                    .desk
                    .operation_owner
                    .as_ref()
                    .map(|owner| {
                        vec![PanelRow {
                            label: format!(
                                "{}/{}/{}",
                                owner.connection_id, owner.profile, owner.id
                            ),
                            detail: "Private output; existing output is never overwritten".into(),
                        }]
                    })
                    .unwrap_or_default(),
                fields: self
                    .desk
                    .operation_form
                    .as_ref()
                    .map_or_else(Vec::new, |form| {
                        form.fields(&[
                            "Format: md or jsonl (required)",
                            "Absolute local destination directory (required)",
                        ])
                    }),
                footer: "Tab/Shift-Tab fields · Enter validate/export · Esc cancel".into(),
                ..Default::default()
            },
            _ => PanelView {
                title: "Explicit action pending".into(),
                summary: self.library_status(),
                rows: self
                    .desk
                    .pending_action
                    .as_ref()
                    .map(|pending| {
                        vec![PanelRow {
                            label: format!("{:?}", pending.kind),
                            detail: "Accepted actions run FIFO and are not cancelled by Escape"
                                .into(),
                        }]
                    })
                    .unwrap_or_default(),
                footer: "Esc closes progress only · other action keys blocked".into(),
                ..Default::default()
            },
        }
    }
}
