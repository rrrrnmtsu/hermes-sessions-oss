//! Artifact metadata never opens anything: a second explicit form is required.
use super::*;
use crate::desk::{ArtifactBrowser, ArtifactEntry, ArtifactsResponse, NativeForm};
use crate::panel_view::{PanelRow, PanelView};
use serde_json::json;

fn safe_target(entry: &ArtifactEntry) -> bool {
    if entry.target.is_empty()
        || entry.target.len() > 8192
        || entry.target.chars().any(char::is_control)
    {
        return false;
    }
    match entry.kind.as_str() {
        "file" => super::operation_app::literal_absolute_path(&entry.target).is_ok(),
        "url" => {
            let rest = entry
                .target
                .strip_prefix("https://")
                .or_else(|| entry.target.strip_prefix("http://"));
            rest.is_some_and(|rest| {
                !rest.is_empty()
                    && !rest.split('/').next().unwrap_or("").contains('@')
                    && !rest.chars().any(char::is_whitespace)
            })
        }
        _ => false,
    }
}

fn artifact_row(entry: &ArtifactEntry) -> PanelRow {
    // URL targets stay byte-for-byte in memory/wire requests only. Even a raw
    // server label can repeat a path/query token, so use a fixed projection.
    if entry.kind == "url" {
        PanelRow {
            label: "Web URL (address hidden)".into(),
            detail: "HTTP(S) · explicit action required".into(),
        }
    } else {
        PanelRow {
            label: entry.label.clone(),
            detail: format!("{} · {}", entry.kind, entry.target),
        }
    }
}

impl App {
    pub(super) fn open_artifacts(&mut self) -> Vec<Effect> {
        let Some(owner) = self.selected_owner() else {
            return Vec::new();
        };
        self.compose.verify.artifacts_from_box = false;
        self.open_artifacts_for(owner)
    }

    /// The listing for an exact owner (also from the box's turn panel).
    pub(super) fn open_artifacts_for(&mut self, owner: OwnerKey) -> Vec<Effect> {
        self.desk.artifacts = Some(ArtifactBrowser {
            owner,
            entries: Vec::new(),
            selected: 0,
            loading: false,
            failed: false,
            truncated: false,
        });
        self.mode = Mode::Artifacts;
        self.fetch_artifacts()
    }
    fn fetch_artifacts(&mut self) -> Vec<Effect> {
        let Some(browser) = &mut self.desk.artifacts else {
            return Vec::new();
        };
        if browser.loading {
            return Vec::new();
        }
        browser.loading = true;
        self.desk.artifacts_generation += 1;
        let mut request = bridge::open_request(&browser.owner, self.config_path.as_deref());
        request["op"] = json!("artifacts");
        request["include_archived"] = json!(self.include_archived);
        vec![Effect::Submit(BridgeJob {
            generation: self.desk.artifacts_generation,
            kind: JobKind::Artifacts(browser.owner.clone()),
            request,
        })]
    }
    pub(super) fn handle_artifacts_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if key == KeyCode::Esc {
            self.desk.artifacts_generation += 1;
            self.desk.artifacts = None;
            // Opened from the box's turn panel: back to that box.
            self.mode = if std::mem::take(&mut self.compose.verify.artifacts_from_box) {
                Mode::Compose
            } else {
                Mode::Normal
            };
            return Vec::new();
        }
        if key == KeyCode::Char('r') {
            return self.fetch_artifacts();
        }
        let Some(browser) = &mut self.desk.artifacts else {
            return Vec::new();
        };
        match key {
            KeyCode::Down | KeyCode::Char('j') => {
                browser.selected =
                    (browser.selected + 1).min(browser.entries.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                browser.selected = browser.selected.saturating_sub(1)
            }
            KeyCode::Home => browser.selected = 0,
            KeyCode::End => browser.selected = browser.entries.len().saturating_sub(1),
            KeyCode::Enter if !browser.loading => {
                if let Some(entry) = browser.entries.get(browser.selected).cloned() {
                    self.desk.operation_owner = Some(browser.owner.clone());
                    self.desk.artifact_target = Some(entry);
                    self.desk.operation_form = Some(NativeForm {
                        values: vec![String::new(); 2],
                        ..Default::default()
                    });
                    self.mode = Mode::ArtifactAction;
                    self.status = StatusMessage::None;
                }
            }
            _ => {}
        }
        Vec::new()
    }
    pub(super) fn apply_artifacts(
        &mut self,
        owner: OwnerKey,
        generation: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if generation != self.desk.artifacts_generation
            || self.mode != Mode::Artifacts
            || self
                .desk
                .artifacts
                .as_ref()
                .is_none_or(|browser| browser.owner != owner)
        {
            return;
        }
        let browser = self.desk.artifacts.as_mut().expect("browser owner checked");
        browser.loading = false;
        browser.failed = true;
        match result.and_then(|v| {
            serde_json::from_value::<ArtifactsResponse>(v)
                .map_err(|_| "malformed artifacts response".into())
        }) {
            Ok(response) if response.ok => {
                if response.entries.len() > 200 {
                    self.status =
                        StatusMessage::Error("Artifacts response exceeds metadata bound".into());
                    return;
                }
                browser.entries = response.entries.into_iter().filter(safe_target).collect();
                browser.selected = browser
                    .selected
                    .min(browser.entries.len().saturating_sub(1));
                browser.truncated = response.truncated;
                browser.failed = false;
                self.status = StatusMessage::None;
            }
            Ok(response) => {
                self.status = StatusMessage::Error(
                    response
                        .error
                        .unwrap_or_else(|| "artifacts read failed".into()),
                )
            }
            Err(error) => self.status = StatusMessage::Error(error),
        }
    }
    pub(super) fn handle_artifact_action_key(&mut self, key: KeyCode) -> Vec<Effect> {
        if key == KeyCode::Esc {
            self.mode = Mode::Artifacts;
            self.desk.operation_form = None;
            self.desk.artifact_target = None;
            return Vec::new();
        }
        let Some(form) = &mut self.desk.operation_form else {
            return Vec::new();
        };
        if key != KeyCode::Enter {
            form.key(key);
            return Vec::new();
        }
        let (Some(owner), Some(target)) = (
            self.desk.operation_owner.clone(),
            self.desk.artifact_target.as_ref(),
        ) else {
            return Vec::new();
        };
        if !safe_target(target) {
            self.status = StatusMessage::Error("Unsafe artifact target".into());
            return Vec::new();
        }
        let action = form.values[0].as_str();
        if !matches!(action, "open" | "download") {
            self.status = StatusMessage::Error("Choose exactly open or download".into());
            return Vec::new();
        }
        let remote_file = target.kind == "file"
            && !self
                .sources
                .iter()
                .any(|source| source.id == owner.connection_id && source.kind == "local");
        if action == "download" || remote_file {
            if let Err(error) = super::operation_app::literal_absolute_path(&form.values[1]) {
                self.status = StatusMessage::Error(error);
                return Vec::new();
            }
        } else if !form.values[1].is_empty() {
            self.status = StatusMessage::Error(
                "Open requires blank destination; choose download to write a directory".into(),
            );
            return Vec::new();
        }
        let mut request = bridge::open_request(&owner, self.config_path.as_deref());
        request["op"] = json!("open_artifact");
        request["target"] = json!(target.target);
        request["action"] = json!(action);
        if action == "download" || remote_file {
            request["destination"] = json!(form.values[1]);
        }
        self.submit_operation(JobKind::OpenArtifact(owner), request, Mode::ArtifactAction)
    }
    pub(super) fn artifacts_panel(&self) -> PanelView {
        if self.mode == Mode::ArtifactAction {
            let mut rows = Vec::new();
            if let Some(owner) = &self.desk.operation_owner {
                rows.push(PanelRow {
                    label: format!("{}/{}/{}", owner.connection_id, owner.profile, owner.id),
                    detail: "Owner and target are captured, never retargeted by list movement"
                        .into(),
                });
            }
            if let Some(target) = &self.desk.artifact_target {
                rows.push(artifact_row(target));
            }
            return PanelView{title:"Explicit artifact action".into(),summary:self.library_status(),rows,fields:self.desk.operation_form.as_ref().map_or_else(Vec::new,|form|form.fields(&["Action: open or download (required)","Absolute LOCAL directory (download / remote-file open required)"])),footer:"Tab fields · Enter executes explicit action · Esc cancels · remote files stage privately before open".into(),..Default::default()};
        }
        let Some(browser) = &self.desk.artifacts else {
            return PanelView::default();
        };
        PanelView {
            title: "Artifacts (metadata only)".into(),
            summary: format!(
                "{}/{}/{}{}{} · {}",
                browser.owner.connection_id,
                browser.owner.profile,
                browser.owner.id,
                if browser.loading { " · loading" } else { "" },
                if browser.truncated {
                    " · bounded history; list may be incomplete"
                } else {
                    ""
                },
                self.library_status()
            ),
            rows: browser.entries.iter().map(artifact_row).collect(),
            selected: Some(browser.selected),
            footer:
                "↑/↓ select · Enter prepares action, never auto-opens · r refresh/retry · Esc back"
                    .into(),
            ..Default::default()
        }
    }
}
