//! Periodic authoritative status metadata. No recency-based status inference.
use super::*;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;

const ACTIVITY_INTERVAL: Duration = Duration::from_secs(5);
const ACTIVITY_OWNERS: usize = 2000;

#[derive(Deserialize)]
struct ActivityResponse {
    ok: bool,
    #[serde(default)]
    states: Vec<ActivityState>,
}
#[derive(Deserialize)]
struct ActivityState {
    connection_id: String,
    profile: String,
    id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    available: bool,
    #[serde(default)]
    open_pane_id: Option<String>,
}
fn status_rank(status: &str) -> u8 {
    match status {
        "needs-input" => 5,
        "working" => 4,
        "background" => 3,
        "unread" => 2,
        "idle" => 1,
        _ => 0,
    }
}
impl App {
    pub(super) fn tick_activity(&mut self, now: Instant) -> Vec<Effect> {
        if self.desk.activity_loading && self.desk.activity_source_generation != self.generation {
            self.desk.activity_generation += 1;
            self.desk.activity_loading = false;
        }
        if self.pending_ui_state.is_some()
            || (self.sessions.is_empty() && self.desk.search.hits.is_empty())
            || self.desk.activity_loading
            || self
                .desk
                .last_activity_refresh
                .is_some_and(|last| now.saturating_duration_since(last) < ACTIVITY_INTERVAL)
        {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let rows = self
            .sessions
            .iter()
            .filter(|r| !r.hidden && (!r.archived || self.include_archived))
            .collect::<Vec<_>>();
        let mut owners = Vec::new();
        // Search metadata may refer to owners outside the inventory window.
        // Include even status-filtered hits so an authoritative update can
        // make them visible again; current search owners take roster priority.
        for pass in 0..3 {
            for hit in &self.desk.search.hits {
                for id in hit.activity_ids(pass) {
                    let owner = OwnerKey {
                        connection_id: hit.connection_id.clone(),
                        profile: hit.profile.clone(),
                        id: id.into(),
                    };
                    if owners.len() < ACTIVITY_OWNERS && seen.insert(owner.clone()) {
                        owners.push(owner);
                    }
                }
            }
        }
        // Stable roots first, then verified physical tips, then older verified
        // aliases. Never invent a continuation from a parent/session-id shape.
        for pass in 0..3 {
            for row in &rows {
                let ids = match pass {
                    0 => vec![row.id.as_str()],
                    1 => row
                        .lineage_ids
                        .iter()
                        .filter(|id| !row.tip_id.is_empty() && **id == row.tip_id)
                        .map(String::as_str)
                        .collect(),
                    _ => row.lineage_ids.iter().map(String::as_str).collect(),
                };
                for id in ids {
                    let owner = OwnerKey {
                        connection_id: row.connection_id.clone(),
                        profile: row.profile.clone(),
                        id: id.into(),
                    };
                    if owners.len() < ACTIVITY_OWNERS && seen.insert(owner.clone()) {
                        owners.push(owner);
                    }
                }
            }
        }
        if owners.is_empty() {
            return Vec::new();
        }
        self.desk.activity_generation += 1;
        self.desk.activity_source_generation = self.generation;
        self.desk.activity_search_generation = self.desk.search_generation;
        self.desk.activity_loading = true;
        self.desk.last_activity_refresh = Some(now);
        let mut request = json!({"op":"activity","owners":owners});
        if let Some(path) = &self.config_path {
            request["config_path"] = json!(path);
        }
        vec![Effect::Submit(BridgeJob {
            generation: self.desk.activity_generation,
            kind: JobKind::Activity(owners),
            request,
        })]
    }

    pub(super) fn apply_activity(
        &mut self,
        owners: Vec<OwnerKey>,
        generation: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if generation != self.desk.activity_generation
            || self.desk.activity_source_generation != self.generation
        {
            return;
        }
        self.desk.activity_loading = false;
        let requested: HashSet<_> = owners.into_iter().collect();
        let response = result.and_then(|value| {
            serde_json::from_value::<ActivityResponse>(value)
                .map_err(|_| "malformed activity response".to_string())
        });
        let mut states = match response {
            Ok(response) if response.ok => response.states,
            _ => Vec::new(),
        };
        // Ignore unsolicited aliases, including otherwise valid aliases that
        // did not fit the bounded roster for this exact request.
        states.retain(|state| {
            requested.contains(&OwnerKey {
                connection_id: state.connection_id.clone(),
                profile: state.profile.clone(),
                id: state.id.clone(),
            })
        });
        for hit in self
            .desk
            .search
            .hits
            .iter_mut()
            .filter(|_| self.desk.activity_search_generation == self.desk.search_generation)
        {
            // Coverage is bounded: absence cannot preserve an old badge.
            // A never-observed hit keeps its existing unavailable (None) state.
            if !requested.contains(&hit.owner()) {
                if hit.runtime_status.is_some() {
                    hit.runtime_status = Some("unknown".into());
                }
                continue;
            }
            hit.runtime_status = Some("unknown".into());
            let mut best = 0;
            for state in &states {
                if state.connection_id != hit.connection_id
                    || state.profile != hit.profile
                    || !(state.id == hit.id
                        || hit.tip_id.as_ref() == Some(&state.id)
                        || hit
                            .lineage_ids
                            .as_ref()
                            .is_some_and(|ids| ids.contains(&state.id)))
                {
                    continue;
                }
                let rank = if state.available {
                    status_rank(&state.status)
                } else {
                    0
                };
                if rank > best {
                    best = rank;
                    hit.runtime_status = Some(state.status.clone());
                }
            }
        }
        let selected = self.selected_owner();
        for row in &mut self.sessions {
            row.runtime_status = Some("unknown".into());
            row.open_pane_id = None;
            if !requested.contains(&row.owner_key()) {
                continue;
            }
            if row.stale || row.hidden || (row.archived && !self.include_archived) {
                continue;
            }
            let matching = states.iter().filter(|state| {
                state.connection_id == row.connection_id
                    && state.profile == row.profile
                    && (state.id == row.id || row.lineage_ids.contains(&state.id))
            });
            let mut best = 0;
            for state in matching {
                let rank = if state.available {
                    status_rank(&state.status)
                } else {
                    0
                };
                if rank > best {
                    best = rank;
                    row.runtime_status = Some(state.status.clone());
                }
                // Only the stable root mapping can name an owned open pane.
                if state.id == row.id
                    && let Some(pane) = state
                        .open_pane_id
                        .as_ref()
                        .filter(|p| crate::worksets::validate_identifier(p).is_ok())
                {
                    row.open_pane_id = Some(pane.clone());
                }
            }
        }
        // Status sorting/filtering may move rows. Keep exact logical selection.
        if let Some(index) = selected.and_then(|owner| {
            self.visible_rows()
                .iter()
                .position(|row| row.owner_key() == owner)
        }) {
            self.selected = index;
        }
        self.ensure_cursor_visible();
    }
}
