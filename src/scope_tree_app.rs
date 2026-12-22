//! Sources tree: All → host → profile → project → sub, or (cross-host view)
//! All → merged project → host → profile, with per-node counts and activity.
use super::*;
use crate::model::MergeScope;
use std::collections::HashMap;

/// One rendered Sources row. `label` is raw external text; the renderer
/// sanitizes it. `count` is the number of loaded sessions the node would
/// show (visibility, saved filter and local search applied; scope and
/// workset not, since choosing a node replaces both). `latest` is the newest
/// `last_active` among those sessions, 0.0 when unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeNode {
    pub scope: Scope,
    pub label: String,
    pub count: usize,
    pub depth: u8,
    pub expandable: bool,
    pub expanded: bool,
    pub latest: f64,
}

/// Label of the sub node holding a project's sessions without a sub key.
pub const DIRECT_SUB_LABEL: &str = "(直下)";

#[derive(Default, Clone, Copy)]
struct Tally {
    count: usize,
    latest: f64,
}

impl Tally {
    fn add(&mut self, s: &SessionRow) {
        self.count += 1;
        if s.last_active.is_finite() {
            self.latest = self.latest.max(s.last_active);
        }
    }
}

struct SubGroup {
    key: String,
    label: String,
    tally: Tally,
}

struct ProjectGroup {
    key: String,
    label: String,
    tally: Tally,
    subs: Vec<SubGroup>,
}

impl ProjectGroup {
    /// Only a project that actually splits gets a sub level.
    fn has_subs(&self) -> bool {
        self.subs.iter().any(|sub| !sub.key.is_empty())
    }
}

struct MergedGroup {
    kind: String,
    label: String,
    tally: Tally,
    by_source: HashMap<String, Tally>,
    by_profile: HashMap<(String, String), Tally>,
}

/// Recent activity first so the tree reads like the default Updated order;
/// unclassified (`none`) groups last.
fn activity_order(a_none: bool, a: &Tally, b_none: bool, b: &Tally) -> std::cmp::Ordering {
    a_none.cmp(&b_none).then_with(|| {
        b.latest
            .partial_cmp(&a.latest)
            .unwrap_or(std::cmp::Ordering::Equal)
    })
}

impl App {
    fn tree_eligible(&self, s: &SessionRow) -> bool {
        !s.hidden
            && (!s.archived || self.include_archived)
            && self.library_state.matches(s)
            && self.nav_search_matches(s) // r12-nav
    }

    fn project_groups(&self) -> HashMap<(&str, &str), Vec<ProjectGroup>> {
        let mut groups: HashMap<(&str, &str), Vec<ProjectGroup>> = HashMap::new();
        for s in self.sessions.iter().filter(|s| self.tree_eligible(s)) {
            let Some(key) = crate::library::project_key(s).map(|k| k.project) else {
                continue;
            };
            let list = groups
                .entry((s.connection_id.as_str(), s.profile.as_str()))
                .or_default();
            let index = match list.iter().position(|g| g.key == key) {
                Some(index) => index,
                None => {
                    list.push(ProjectGroup {
                        label: s.project_label.clone().unwrap_or_else(|| key.clone()),
                        key,
                        tally: Tally::default(),
                        subs: Vec::new(),
                    });
                    list.len() - 1
                }
            };
            let group = &mut list[index];
            group.tally.add(s);
            let sub_key = s.project_sub_key.clone().unwrap_or_default();
            match group.subs.iter_mut().find(|sub| sub.key == sub_key) {
                Some(sub) => sub.tally.add(s),
                None => {
                    let label = if sub_key.is_empty() {
                        DIRECT_SUB_LABEL.to_owned()
                    } else {
                        s.project_sub_label
                            .clone()
                            .filter(|l| !l.is_empty())
                            .unwrap_or_else(|| sub_key.clone())
                    };
                    let mut tally = Tally::default();
                    tally.add(s);
                    group.subs.push(SubGroup {
                        key: sub_key,
                        label,
                        tally,
                    });
                }
            }
        }
        for list in groups.values_mut() {
            for group in list.iter_mut() {
                // The project's own sessions come last, under the real subs.
                group.subs.sort_by(|a, b| {
                    activity_order(a.key.is_empty(), &a.tally, b.key.is_empty(), &b.tally)
                        .then_with(|| a.key.cmp(&b.key))
                });
            }
            list.sort_by(|a, b| {
                activity_order(
                    a.key.starts_with("none:"),
                    &a.tally,
                    b.key.starts_with("none:"),
                    &b.tally,
                )
                .then_with(|| a.key.cmp(&b.key))
            });
        }
        groups
    }

    fn merged_groups(&self) -> Vec<MergedGroup> {
        let mut groups: Vec<MergedGroup> = Vec::new();
        let mut index: HashMap<(String, String), usize> = HashMap::new();
        for s in self.sessions.iter().filter(|s| self.tree_eligible(s)) {
            let Some((kind, label)) = crate::library::merge_key(s) else {
                continue;
            };
            let at = *index
                .entry((kind.clone(), label.clone()))
                .or_insert_with(|| {
                    groups.push(MergedGroup {
                        kind,
                        label,
                        tally: Tally::default(),
                        by_source: HashMap::new(),
                        by_profile: HashMap::new(),
                    });
                    groups.len() - 1
                });
            let group = &mut groups[at];
            group.tally.add(s);
            group
                .by_source
                .entry(s.connection_id.clone())
                .or_default()
                .add(s);
            group
                .by_profile
                .entry((s.connection_id.clone(), s.profile.clone()))
                .or_default()
                .add(s);
        }
        groups.sort_by(|a, b| {
            activity_order(a.kind == "none", &a.tally, b.kind == "none", &b.tally)
                .then_with(|| (&a.kind, &a.label).cmp(&(&b.kind, &b.label)))
        });
        groups
    }

    pub fn scope_tree(&self) -> Vec<ScopeNode> {
        let mut total = Tally::default();
        for s in self.sessions.iter().filter(|s| self.tree_eligible(s)) {
            total.add(s);
        }
        let mut nodes = vec![node(Scope::All, "All".into(), total, 0)];
        if self.merged_view {
            self.push_merged_nodes(&mut nodes);
        } else {
            self.push_host_nodes(&mut nodes);
        }
        nodes
    }

    fn push_host_nodes(&self, nodes: &mut Vec<ScopeNode>) {
        let mut by_source: HashMap<&str, Tally> = HashMap::new();
        let mut by_profile: HashMap<(&str, &str), Tally> = HashMap::new();
        for s in self.sessions.iter().filter(|s| self.tree_eligible(s)) {
            by_source
                .entry(s.connection_id.as_str())
                .or_default()
                .add(s);
            by_profile
                .entry((s.connection_id.as_str(), s.profile.as_str()))
                .or_default()
                .add(s);
        }
        let projects = self.project_groups();
        for source in &self.sources {
            let tally = by_source
                .get(source.id.as_str())
                .copied()
                .unwrap_or_default();
            nodes.push(node(
                Scope::Source(source.id.clone()),
                source.label.clone(),
                tally,
                1,
            ));
            for profile in &source.profiles {
                let owner = (source.id.as_str(), profile.as_str());
                let children = projects.get(&owner);
                let expanded = self.profile_expanded(&source.id, profile);
                let tally = by_profile.get(&owner).copied().unwrap_or_default();
                let mut row = node(
                    Scope::Profile(source.id.clone(), profile.clone()),
                    profile.clone(),
                    tally,
                    2,
                );
                row.expandable = children.is_some();
                row.expanded = expanded && children.is_some();
                nodes.push(row);
                if !expanded {
                    continue;
                }
                for group in children.into_iter().flatten() {
                    let open =
                        group.has_subs() && self.project_expanded(&source.id, profile, &group.key);
                    let mut row = node(
                        Scope::Project(source.id.clone(), profile.clone(), group.key.clone()),
                        group.label.clone(),
                        group.tally,
                        3,
                    );
                    row.expandable = group.has_subs();
                    row.expanded = open;
                    nodes.push(row);
                    if !open {
                        continue;
                    }
                    for sub in &group.subs {
                        nodes.push(node(
                            Scope::ProjectSub(
                                source.id.clone(),
                                profile.clone(),
                                group.key.clone(),
                                sub.key.clone(),
                            ),
                            sub.label.clone(),
                            sub.tally,
                            4,
                        ));
                    }
                }
            }
        }
    }

    fn push_merged_nodes(&self, nodes: &mut Vec<ScopeNode>) {
        for group in self.merged_groups() {
            let scope = MergeScope {
                kind: group.kind.clone(),
                label: group.label.clone(),
                connection_id: None,
                profile: None,
            };
            let open = self.merged_expanded(&scope);
            let mut row = node(
                Scope::Merged(scope.clone()),
                group.label.clone(),
                group.tally,
                1,
            );
            row.expandable = true;
            row.expanded = open;
            nodes.push(row);
            if !open {
                continue;
            }
            for source in &self.sources {
                let Some(tally) = group.by_source.get(&source.id) else {
                    continue;
                };
                nodes.push(node(
                    Scope::Merged(MergeScope {
                        connection_id: Some(source.id.clone()),
                        ..scope.clone()
                    }),
                    source.label.clone(),
                    *tally,
                    2,
                ));
                for profile in &source.profiles {
                    let Some(tally) = group.by_profile.get(&(source.id.clone(), profile.clone()))
                    else {
                        continue;
                    };
                    nodes.push(node(
                        Scope::Merged(MergeScope {
                            connection_id: Some(source.id.clone()),
                            profile: Some(profile.clone()),
                            ..scope.clone()
                        }),
                        profile.clone(),
                        *tally,
                        3,
                    ));
                }
            }
        }
    }

    /// A Project/sub scope always keeps its parents open, so the applied
    /// node stays visible (and findable by index) across refreshes.
    fn profile_expanded(&self, connection_id: &str, profile: &str) -> bool {
        self.expanded_profiles
            .contains(&(connection_id.to_owned(), profile.to_owned()))
            || self
                .project_scope()
                .is_some_and(|(c, p, _)| c == connection_id && p == profile)
    }

    fn project_expanded(&self, connection_id: &str, profile: &str, key: &str) -> bool {
        self.expanded_projects.contains(&(
            connection_id.to_owned(),
            profile.to_owned(),
            key.to_owned(),
        )) || matches!(&self.scope, Scope::ProjectSub(c, p, k, _)
                if c == connection_id && p == profile && k == key)
    }

    fn merged_expanded(&self, group: &MergeScope) -> bool {
        self.expanded_merged
            .contains(&(group.kind.clone(), group.label.clone()))
            || matches!(&self.scope, Scope::Merged(m)
                if m.connection_id.is_some() && m.group() == *group)
    }

    fn project_scope(&self) -> Option<(&str, &str, &str)> {
        match &self.scope {
            Scope::Project(c, p, k) | Scope::ProjectSub(c, p, k, _) => {
                Some((c.as_str(), p.as_str(), k.as_str()))
            }
            _ => None,
        }
    }

    /// `expand`: Some(true) open, Some(false) close, None toggle. Applies to
    /// the focused expandable row; on a child row, closing folds its parent
    /// and moves the cursor there.
    pub(super) fn set_scope_expansion(&mut self, expand: Option<bool>) {
        let Some(selected) = self.scope_tree().get(self.scope_selected).cloned() else {
            return;
        };
        let cursor = match &selected.scope {
            Scope::Project(c, p, k)
                if selected.expandable && (expand != Some(false) || selected.expanded) =>
            {
                let open = expand.unwrap_or(!selected.expanded);
                self.fold_project(c, p, k, open);
                None
            }
            Scope::ProjectSub(c, p, k, _) if expand != Some(true) => {
                self.fold_project(c, p, k, false);
                Some(Scope::Project(c.clone(), p.clone(), k.clone()))
            }
            Scope::Profile(c, p) => {
                let open = expand.unwrap_or(!self.profile_expanded(c, p));
                self.fold_profile(c, p, open);
                (!open).then(|| selected.scope.clone())
            }
            Scope::Project(c, p, _) if expand != Some(true) => {
                self.fold_profile(c, p, false);
                Some(Scope::Profile(c.clone(), p.clone()))
            }
            Scope::Merged(m) if m.connection_id.is_none() => {
                let open = expand.unwrap_or(!selected.expanded);
                self.fold_merged(m, open);
                None
            }
            Scope::Merged(m) if expand != Some(true) => {
                self.fold_merged(&m.group(), false);
                Some(Scope::Merged(m.group()))
            }
            _ => return,
        };
        if let Some(parent) = cursor
            && let Some(index) = self.scope_rows().iter().position(|s| *s == parent)
        {
            self.scope_selected = index;
        }
        self.clamp_viewport_offsets();
        self.ensure_cursor_visible();
    }

    fn fold_profile(&mut self, cid: &str, profile: &str, open: bool) {
        let owner = (cid.to_owned(), profile.to_owned());
        if open {
            self.expanded_profiles.insert(owner);
            return;
        }
        self.expanded_profiles.remove(&owner);
        if self
            .project_scope()
            .is_some_and(|(c, p, _)| c == cid && p == profile)
        {
            // Hiding the applied project would leave an invisible scope.
            self.scope = Scope::Profile(owner.0, owner.1);
            self.clamp_selected();
        }
    }

    fn fold_project(&mut self, cid: &str, profile: &str, key: &str, open: bool) {
        let owner = (cid.to_owned(), profile.to_owned(), key.to_owned());
        if open {
            self.expanded_projects.insert(owner);
            return;
        }
        self.expanded_projects.remove(&owner);
        if matches!(&self.scope, Scope::ProjectSub(c, p, k, _) if c == cid && p == profile && k == key)
        {
            self.scope = Scope::Project(owner.0, owner.1, owner.2);
            self.clamp_selected();
        }
    }

    fn fold_merged(&mut self, group: &MergeScope, open: bool) {
        let owner = (group.kind.clone(), group.label.clone());
        if open {
            self.expanded_merged.insert(owner);
            return;
        }
        self.expanded_merged.remove(&owner);
        if matches!(&self.scope, Scope::Merged(m) if m.connection_id.is_some() && m.group() == *group)
        {
            self.scope = Scope::Merged(group.clone());
            self.clamp_selected();
        }
    }

    /// Mouse/Enter selection of an expandable row opens it; a repeated click
    /// on the already-applied row toggles it closed again.
    pub(super) fn expand_on_select(&mut self, scope: &Scope, toggle_if_current: bool) {
        let close = toggle_if_current && self.scope == *scope;
        match scope {
            Scope::Profile(cid, profile) => {
                let owner = (cid.clone(), profile.clone());
                if close && self.expanded_profiles.contains(&owner) {
                    self.expanded_profiles.remove(&owner);
                } else {
                    self.expanded_profiles.insert(owner);
                }
            }
            Scope::Project(cid, profile, key) => {
                let owner = (cid.clone(), profile.clone(), key.clone());
                if close && self.expanded_projects.contains(&owner) {
                    self.expanded_projects.remove(&owner);
                } else {
                    self.expanded_projects.insert(owner);
                }
            }
            Scope::Merged(m) if m.connection_id.is_none() => {
                let owner = (m.kind.clone(), m.label.clone());
                if close && self.expanded_merged.contains(&owner) {
                    self.expanded_merged.remove(&owner);
                } else {
                    self.expanded_merged.insert(owner);
                }
            }
            _ => {}
        }
    }

    /// Switch between the per-host tree and the cross-host project tree. The
    /// applied scope returns to All: a node of one tree has no row in the
    /// other, and an invisible applied scope would silently narrow the list.
    pub fn toggle_merged_view(&mut self) {
        self.merged_view = !self.merged_view;
        self.scope = Scope::All;
        self.scope_selected = 0;
        self.scope_offset = 0;
        self.clamp_selected();
        self.status = StatusMessage::Info(if self.merged_view {
            "Cross-host projects — x returns to hosts".into()
        } else {
            "Per-host sources — x merges projects across hosts".into()
        });
    }
}

fn node(scope: Scope, label: String, tally: Tally, depth: u8) -> ScopeNode {
    ScopeNode {
        scope,
        label,
        count: tally.count,
        depth,
        expandable: false,
        expanded: false,
        latest: tally.latest,
    }
}
