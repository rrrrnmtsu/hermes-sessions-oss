//! Global FTS search is an ephemeral, independently fenced read workflow.
use super::*;
use crate::desk::{
    BODY_SEARCH_PAGE_PER_PROFILE, BODY_SEARCH_PROTOCOL_MAX_AGGREGATE_HITS,
    BODY_SEARCH_TRANSPORT_MAX_BYTES, BodySearch, BodySearchResponse, MessageAnchor,
};
use crate::panel_view::{PanelField, PanelRow, PanelView};
use serde_json::json;

impl App {
    pub(super) fn open_body_search(&mut self) -> Vec<Effect> {
        self.cancel_pending_restore();
        self.mode = Mode::BodySearch;
        self.desk.search_generation += 1;
        self.desk.search = BodySearch {
            editing: true,
            ..Default::default()
        };
        Vec::new()
    }

    fn submit_body_search(&mut self, offset: u64) -> Vec<Effect> {
        let search = &mut self.desk.search;
        if search.loading || search.query.trim().is_empty() {
            return Vec::new();
        }
        search.pending_offset = offset;
        search.loading = true;
        search.editing = false;
        search.submitted = Some(search.query.clone());
        self.desk.search_generation += 1;
        let mut request = json!({"op":"search","query":search.query,"view":self.view.as_wire(),"limit":BODY_SEARCH_PAGE_PER_PROFILE,"offset":offset,"include_archived":self.include_archived});
        if let Some(path) = &self.config_path {
            request["config_path"] = json!(path);
        }
        vec![Effect::Submit(BridgeJob {
            generation: self.desk.search_generation,
            kind: JobKind::BodySearch,
            request,
        })]
    }

    pub fn body_search_load_more(&mut self) -> Vec<Effect> {
        if self.mode != Mode::BodySearch
            || self.desk.search.loading
            || self.desk.search.submitted.as_deref() != Some(self.desk.search.query.as_str())
        {
            return Vec::new();
        }
        let s = &self.desk.search;
        if !s.has_more && !s.failed {
            return Vec::new();
        }
        let offset = if s.failed {
            s.pending_offset
        } else {
            s.next_offset
        };
        self.submit_body_search(offset)
    }

    pub(super) fn handle_body_search_key(&mut self, key: KeyCode) -> Vec<Effect> {
        match key {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.desk.search_generation += 1;
                self.desk.search = BodySearch::default();
            }
            KeyCode::Tab | KeyCode::BackTab => self.desk.search.editing = !self.desk.search.editing,
            KeyCode::Down => {
                self.desk.search.editing = false;
                self.desk.search.selected = (self.desk.search.selected + 1)
                    .min(self.filtered_body_hits().len().saturating_sub(1));
            }
            KeyCode::Up => {
                self.desk.search.editing = false;
                self.desk.search.selected = self.desk.search.selected.saturating_sub(1);
            }
            KeyCode::PageDown => {
                self.desk.search.editing = false;
                self.desk.search.selected = (self.desk.search.selected + 10)
                    .min(self.filtered_body_hits().len().saturating_sub(1));
            }
            KeyCode::PageUp => {
                self.desk.search.editing = false;
                self.desk.search.selected = self.desk.search.selected.saturating_sub(10);
            }
            KeyCode::Enter if self.desk.search.editing || self.desk.search.submitted.is_none() => {
                self.desk.search.hits.clear();
                self.desk.search.selected = 0;
                self.desk.search.next_offset = 0;
                self.desk.search.coverage_incomplete = false;
                self.desk.search.errors = 0;
                self.desk.search.loading = false;
                return self.submit_body_search(0);
            }
            KeyCode::Enter => {
                if let Some(hit) = self
                    .filtered_body_hits()
                    .get(self.desk.search.selected)
                    .map(|h| (*h).clone())
                {
                    let owner = hit.owner();
                    let around = MessageAnchor {
                        segment_id: hit.segment_id,
                        message_id: hit.message_id,
                    };
                    if self.desk.search.loading {
                        self.desk.search_generation += 1;
                        self.desk.search.loading = false;
                        self.desk.search.failed = true;
                    }
                    let effects = self.open_reader_around(owner, Some(around));
                    if let Some(reader) = &mut self.desk.reader {
                        reader.return_to_search = true;
                    }
                    return effects;
                }
            }
            KeyCode::Backspace if self.desk.search.editing => {
                self.desk.search.query.pop();
                self.invalidate_body_query();
            }
            KeyCode::Char(c)
                if self.desk.search.editing
                    && !c.is_control()
                    && self.desk.search.query.chars().count() < 200 =>
            {
                self.desk.search.query.push(c);
                self.invalidate_body_query();
            }
            _ => {}
        }
        Vec::new()
    }

    fn invalidate_body_query(&mut self) {
        self.desk.search_generation += 1;
        self.desk.search.loading = false;
        self.desk.search.submitted = None;
        self.desk.search.hits.clear();
        self.desk.search.has_more = false;
        self.desk.search.failed = false;
        self.desk.search.coverage_incomplete = false;
        self.desk.search.errors = 0;
        self.desk.search.selected = 0;
    }

    pub(super) fn filtered_body_hits(&self) -> Vec<&crate::desk::BodyHit> {
        self.desk
            .search
            .hits
            .iter()
            .filter(|hit| {
                let owner = hit.owner();
                let in_scope = match &self.scope {
                    Scope::All => true,
                    Scope::Source(cid) => &owner.connection_id == cid,
                    Scope::Profile(cid, profile) => {
                        &owner.connection_id == cid && &owner.profile == profile
                    }
                    Scope::Project(..) | Scope::ProjectSub(..) | Scope::Merged(_) => {
                        model::in_scope(&self.body_hit_project_row(hit), &self.scope)
                    }
                };
                in_scope && self.owner_in_workset(&owner) && self.body_hit_matches_filter(hit)
            })
            .collect()
    }

    /// Project fields of a body hit, falling back per field to the loaded
    /// row when an older bridge did not send them.
    fn body_hit_project_row(&self, hit: &crate::desk::BodyHit) -> SessionRow {
        let owner = hit.owner();
        let loaded = self.sessions.iter().find(|row| row.owner_key() == owner);
        SessionRow {
            connection_id: owner.connection_id,
            profile: owner.profile,
            id: owner.id,
            project_key: hit
                .project_key
                .clone()
                .or_else(|| loaded.and_then(|r| r.project_key.clone())),
            project_sub_key: hit
                .project_sub_key
                .clone()
                .or_else(|| loaded.and_then(|r| r.project_sub_key.clone())),
            project_label: hit
                .project_label
                .clone()
                .or_else(|| loaded.and_then(|r| r.project_label.clone())),
            ..Default::default()
        }
    }

    fn body_hit_matches_filter(&self, hit: &crate::desk::BodyHit) -> bool {
        if self.library_state.active_filter.is_none() {
            return true;
        }
        let owner = hit.owner();
        let loaded = self.sessions.iter().find(|row| row.owner_key() == owner);
        // Reuse the saved-filter contract, including invalid/missing-name
        // fail-closed behavior. Only metadata predicates require metadata;
        // identity-only predicates work even outside the inventory window.
        let row = SessionRow {
            connection_id: owner.connection_id,
            profile: owner.profile,
            id: owner.id,
            cwd: hit
                .cwd
                .as_ref()
                .or(loaded.map(|r| &r.cwd))
                .cloned()
                .unwrap_or_default(),
            model: hit
                .model
                .clone()
                .or_else(|| loaded.and_then(|r| r.model.clone())),
            git_repo_root: hit
                .git_repo_root
                .clone()
                .or_else(|| loaded.and_then(|r| r.git_repo_root.clone())),
            project_key: hit
                .project_key
                .clone()
                .or_else(|| loaded.and_then(|r| r.project_key.clone())),
            runtime_status: hit
                .runtime_status
                .clone()
                .or_else(|| loaded.and_then(|r| r.runtime_status.clone())),
            ..Default::default()
        };
        self.library_state.matches(&row)
    }

    pub(super) fn apply_body_search(
        &mut self,
        generation: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if generation != self.desk.search_generation || self.mode != Mode::BodySearch {
            return;
        }
        let s = &mut self.desk.search;
        s.loading = false;
        s.failed = true;
        match result.and_then(|v| {
            if v.get("hits")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|hits| hits.len() > BODY_SEARCH_PROTOCOL_MAX_AGGREGATE_HITS)
                || serde_json::to_vec(&v)
                    .map_or(true, |bytes| bytes.len() > BODY_SEARCH_TRANSPORT_MAX_BYTES)
            {
                return Err("body search response exceeds aggregate/transport bound".into());
            }
            let response = serde_json::from_value::<BodySearchResponse>(v)
                .map_err(|_| "malformed body search response".to_string())?;
            let mut per_profile = std::collections::HashMap::new();
            for hit in &response.hits {
                if [&hit.connection_id, &hit.profile, &hit.id, &hit.segment_id]
                    .iter()
                    .any(|v| crate::worksets::validate_identifier(v).is_err())
                    || hit.message_id < 0
                    || !hit.timestamp.is_finite()
                    || !hit.valid_metadata()
                {
                    return Err("invalid or oversized body search hit/metadata".into());
                }
                let count = per_profile
                    .entry((&hit.connection_id, &hit.profile))
                    .or_insert(0);
                *count += 1;
                if *count > BODY_SEARCH_PAGE_PER_PROFILE {
                    return Err("body search response exceeds per-profile page bound".into());
                }
            }
            Ok(response)
        }) {
            Ok(response) if response.ok => {
                let mut seen = s
                    .hits
                    .iter()
                    .map(|hit| (hit.owner(), hit.segment_id.clone(), hit.message_id))
                    .collect::<std::collections::HashSet<_>>();
                for mut hit in response.hits {
                    for value in [&mut hit.cwd, &mut hit.model, &mut hit.git_repo_root] {
                        if let Some(raw) = value {
                            *raw = sanitize_for_display(raw);
                            if raw.is_empty() || raw.chars().any(char::is_control) {
                                *value = None;
                            }
                        }
                    }
                    hit.snippet = sanitize_for_display(&hit.snippet)
                        .chars()
                        .take(300)
                        .collect();
                    if seen.insert((hit.owner(), hit.segment_id.clone(), hit.message_id)) {
                        s.hits.push(hit);
                    }
                }
                s.has_more = response.has_more;
                // Only this exact, owner-validated warning describes a complete
                // page of the known subset, rather than a failed source read.
                let coverage_warnings = response
                    .errors
                    .iter()
                    .filter(|error| {
                        error.get("kind").and_then(serde_json::Value::as_str)
                            == Some("display-projection-coverage")
                            && error.get("retryable").and_then(serde_json::Value::as_bool)
                                == Some(false)
                            && ["connection_id", "profile"].iter().all(|field| {
                                error
                                    .get(field)
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|id| {
                                        crate::worksets::validate_identifier(id).is_ok()
                                    })
                            })
                            && error
                                .get("error")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|reason| !reason.is_empty())
                    })
                    .count();
                s.coverage_incomplete |= coverage_warnings > 0;
                s.errors = response.errors.len();
                // Data-read failures retain the pending offset. Coverage-only
                // pages may advance, but never claim complete search coverage.
                s.failed = s.errors > coverage_warnings || (response.partial && s.errors == 0);
                if !s.failed {
                    s.next_offset = s
                        .pending_offset
                        .saturating_add(BODY_SEARCH_PAGE_PER_PROFILE as u64);
                }
                self.status = if s.failed {
                    StatusMessage::Error(format!(
                        "{} search sources unavailable; Ctrl-L retries this page",
                        s.errors
                    ))
                } else {
                    StatusMessage::None
                };
            }
            Ok(response) => {
                self.status = StatusMessage::Error(
                    response
                        .error
                        .unwrap_or_else(|| "body search failed".into()),
                )
            }
            Err(error) => self.status = StatusMessage::Error(error),
        }
    }

    pub(super) fn body_search_panel(&self) -> PanelView {
        let s = &self.desk.search;
        let hits = self.filtered_body_hits();
        let coverage = if s.coverage_incomplete {
            "partial · known results only · total unknown · "
        } else {
            ""
        };
        PanelView {title:"Global body search".into(), summary:format!("{coverage}{} scoped hits · {}{}{}",hits.len(),self.view.label(),if s.loading {" · loading"}else{""},if s.failed {" · failed/partial: Ctrl-L retry"}else{""}), fields:vec![PanelField{label:"Body query (not persisted)".into(),value:s.query.clone(),focused:s.editing}], rows:hits.into_iter().map(|h|PanelRow{label:format!("{}/{}/{} · {}/{}",h.connection_id,h.profile,h.id,h.segment_id,h.message_id),detail:h.snippet.clone()}).collect(),selected:(!s.editing).then_some(s.selected),footer:"Tab query/results · Enter search/read hit · ↑/↓ select · Ctrl-L more/retry · Esc cancel".into(),..Default::default()}
    }
}
