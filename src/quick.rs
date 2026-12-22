//! Native fuzzy ranking over metadata; no subprocesses or transcript indexing.
use crate::app::QuickFilter;
use crate::model::{OwnerKey, SessionRow};
use crate::worksets::RecentOwner;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct QuickEntry {
    pub owner: OwnerKey,
    pub title: String,
    pub pinned: bool,
    pub recent: bool,
    score: i64,
    opened_at: f64,
    last_active: f64,
}

pub fn fuzzy_score(text: &str, query: &str) -> Option<i64> {
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let query: Vec<char> = query
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if query.is_empty() {
        return Some(0);
    }
    let mut cursor = 0;
    let mut previous = None;
    let mut score = 0;
    for wanted in query {
        let relative = text.get(cursor..)?.iter().position(|c| *c == wanted)?;
        let index = cursor + relative;
        score += 100 - relative.min(60) as i64;
        if previous.is_some_and(|p| p + 1 == index) {
            score += 40;
        }
        if index == 0 || !text[index - 1].is_alphanumeric() {
            score += 20;
        }
        previous = Some(index);
        cursor = index + 1;
    }
    Some(score)
}

pub fn entries(
    rows: &[SessionRow],
    recent: &[RecentOwner],
    filter: QuickFilter,
    query: &str,
) -> Vec<QuickEntry> {
    let recent_times: HashMap<OwnerKey, f64> = recent
        .iter()
        .map(|r| (r.owner.clone(), r.opened_at))
        .collect();
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for row in rows {
        let owner = row.owner_key();
        let first = seen.insert(owner.clone());
        if row.hidden || row.archived || !first {
            continue;
        }
        let opened = recent_times.get(&owner).copied();
        if filter == QuickFilter::Recent && opened.is_none()
            || filter == QuickFilter::Pinned && !row.pinned
        {
            continue;
        }
        let searchable = format!(
            "{} {} {} {} {}",
            row.title, owner.connection_id, owner.profile, row.cwd, owner.id
        );
        let Some(score) = fuzzy_score(&searchable, query) else {
            continue;
        };
        entries.push(QuickEntry {
            owner,
            title: row.title.clone(),
            pinned: row.pinned,
            recent: opened.is_some(),
            score,
            opened_at: opened.unwrap_or(0.0),
            last_active: row.last_active,
        });
    }
    if filter == QuickFilter::Recent {
        for item in recent {
            if seen.contains(&item.owner) {
                continue;
            }
            let title = format!("Recent owner — {}", item.owner.id);
            let searchable = format!(
                "{} {} {}",
                title, item.owner.connection_id, item.owner.profile
            );
            if let Some(score) = fuzzy_score(&searchable, query) {
                entries.push(QuickEntry {
                    owner: item.owner.clone(),
                    title,
                    pinned: false,
                    recent: true,
                    score,
                    opened_at: item.opened_at,
                    last_active: 0.0,
                });
            }
        }
    }
    entries.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| {
                if filter == QuickFilter::Recent {
                    b.opened_at.total_cmp(&a.opened_at)
                } else {
                    b.pinned
                        .cmp(&a.pinned)
                        .then_with(|| b.opened_at.total_cmp(&a.opened_at))
                }
            })
            .then_with(|| b.last_active.total_cmp(&a.last_active))
            .then_with(|| a.owner.connection_id.cmp(&b.owner.connection_id))
            .then_with(|| a.owner.profile.cmp(&b.owner.profile))
            .then_with(|| a.owner.id.cmp(&b.owner.id))
    });
    entries
}
