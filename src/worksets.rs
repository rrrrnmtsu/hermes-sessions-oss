//! Metadata-only worksets: membership is an exact source/profile filter,
//! never a routing alias or a merged profile.
use crate::model::OwnerKey;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Keep the first occurrence of an exact name/member/owner token. Never
/// combine differently configured duplicate worksets, normalize identifiers,
/// reorder recents, or turn a profile member into an all-profile member.
pub fn dedupe(worksets: &mut Vec<Workset>, recent_owners: &mut Vec<RecentOwner>) {
    let mut names = HashSet::new();
    worksets.retain(|workset| names.insert(workset.name.clone()));
    for workset in worksets {
        let mut members = HashSet::new();
        workset
            .members
            .retain(|member| members.insert(member.clone()));
    }
    let mut owners = HashSet::new();
    recent_owners.retain(|recent| owners.insert(recent.owner.clone()));
}

pub const MAX_IDENTIFIER_BYTES: usize = 256;
pub const MAX_WORKSET_NAME_CHARS: usize = 64;
pub const MAX_WORKSET_MEMBERS: usize = 32;
pub const MAX_WORKSETS: usize = 16;
pub const MAX_RECENT_OWNERS: usize = 20;

/// Validate raw bounds before deduplication, so oversized inputs never become
/// accepted merely because some of their metadata happens to repeat.
pub fn validate(
    worksets: &[Workset],
    active_workset: Option<&str>,
    recent_owners: &[RecentOwner],
) -> Result<(), String> {
    if worksets.len() > MAX_WORKSETS || recent_owners.len() > MAX_RECENT_OWNERS {
        return Err("too many worksets or recent owners".into());
    }
    for workset in worksets {
        workset.validate()?;
    }
    if let Some(name) = active_workset {
        validate_name(name)?;
    }
    for recent in recent_owners {
        recent.validate()?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workset {
    pub name: String,
    pub members: Vec<WorksetMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorksetMember {
    pub connection_id: String,
    pub profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecentOwner {
    #[serde(deserialize_with = "deserialize_owner")]
    pub owner: OwnerKey,
    pub opened_at: f64,
}

// OwnerKey intentionally need not acquire Deserialize or new model variants.
fn deserialize_owner<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<OwnerKey, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StoredOwner {
        connection_id: String,
        profile: String,
        id: String,
    }
    let stored = StoredOwner::deserialize(deserializer)?;
    Ok(OwnerKey {
        connection_id: stored.connection_id,
        profile: stored.profile,
        id: stored.id,
    })
}

impl RecentOwner {
    pub fn validate(&self) -> Result<(), String> {
        validate_owner(&self.owner)?;
        if !self.opened_at.is_finite() || self.opened_at < 0.0 {
            return Err("invalid recent timestamp".into());
        }
        Ok(())
    }
}

pub fn validate_owner(owner: &OwnerKey) -> Result<(), String> {
    validate_identifier(&owner.connection_id)?;
    validate_identifier(&owner.profile)?;
    validate_identifier(&owner.id)
}

impl Workset {
    pub fn validate(&self) -> Result<(), String> {
        validate_name(&self.name)?;
        if self.members.len() > MAX_WORKSET_MEMBERS {
            return Err("too many workset members".into());
        }
        for member in &self.members {
            member.validate()?;
        }
        Ok(())
    }

    pub fn owner_matches(&self, owner: &OwnerKey) -> bool {
        owner_matches(self, owner)
    }
}

impl WorksetMember {
    pub fn owner_matches(&self, owner: &OwnerKey) -> bool {
        self.connection_id == owner.connection_id
            && self
                .profile
                .as_ref()
                .is_none_or(|profile| profile == &owner.profile)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_identifier(&self.connection_id)?;
        if let Some(profile) = &self.profile {
            validate_identifier(profile)?;
        }
        Ok(())
    }
}

pub fn validate_identifier(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_IDENTIFIER_BYTES || value.chars().any(char::is_control)
    {
        return Err("invalid identifier".into());
    }
    Ok(())
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.chars().count() > MAX_WORKSET_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err("invalid workset name".into());
    }
    Ok(())
}

pub fn owner_matches(workset: &Workset, owner: &OwnerKey) -> bool {
    workset
        .members
        .iter()
        .any(|member| member.owner_matches(owner))
}
