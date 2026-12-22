//! Round 11: slash candidates before (and without) the box's ACP session.
//!
//! The session learns its command list only after the first send opens it
//! and its probe answers. Opening a box therefore reads the bridge's
//! private slash cache once per run (`commands_cache_load`) and asks
//! `commands_list` for the box's exact (connection, profile): the quick
//! stage (static ACP built-ins plus the SKILL.md scan) and then the full
//! probe. Each answer replaces only a list it is at least as good as;
//! the session's own `commands` event still wins.

use super::compose_app::{CommandSrc, ComposeTarget, SlashCommand};
use super::{App, Effect};
use crate::bridge::{BridgeJob, JobKind};
use crate::sanitize::sanitize_for_display;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Hermes ACP's advertised built-ins (bridge/commands_cache.py
/// `ACP_BUILTINS`, kept equal by a Python test): shown when nothing else
/// could be fetched.
pub const FALLBACK_COMMANDS: [(&str, &str, &str); 14] = [
    ("help", "List available commands", ""),
    (
        "model",
        "Show current model and provider, or switch models",
        "model name to switch to",
    ),
    ("tools", "List available tools", ""),
    ("context", "Show conversation context usage", ""),
    ("reset", "Clear conversation history", ""),
    ("compress", "Compress conversation context", ""),
    (
        "steer",
        "Inject guidance into the currently running agent turn",
        "guidance for the active turn",
    ),
    (
        "queue",
        "Queue a prompt to run after the current turn finishes",
        "prompt to run next",
    ),
    ("usage", "Show token usage and rate limits", ""),
    ("status", "Show session, model, token, and context info", ""),
    ("version", "Show Hermes version", ""),
    ("title", "Show or set the session title", "new title"),
    (
        "undo",
        "Remove the last N user turns and their replies",
        "number of turns",
    ),
    ("retry", "Resend the last user message", ""),
];

/// Never offered in the popup, whatever list it came from (the bridge's
/// commands_probe.EXCLUDED).
pub const EXCLUDED_COMMANDS: [&str; 8] = [
    "yolo",
    "approvals",
    "approve",
    "deny",
    "restart",
    "update",
    "login",
    "topup",
];

/// A full list younger than this is not fetched again on box open.
pub const SLASH_FRESH: Duration = Duration::from_secs(300);
/// After a failed or partial full stage, the next box open retries after this.
pub const SLASH_RETRY: Duration = Duration::from_secs(30);
/// The one-line note under the built-in fallback.
pub const SLASH_FALLBACK_NOTE: &str = "候補を取得できなかったため内蔵コマンドのみ表示中";

/// r11 item 4: popup section headers (never selectable).
pub const SECTION_COMMANDS: &str = "コマンド";
pub const SECTION_SKILLS: &str = "スキル";

/// How many sent prompts (the persisted input history) start with `/name`.
pub fn use_count(history: &[String], name: &str) -> usize {
    history
        .iter()
        .filter(|h| {
            h.split_whitespace()
                .next()
                .and_then(|w| w.strip_prefix('/'))
                .is_some_and(|w| w.eq_ignore_ascii_case(name))
        })
        .count()
}

/// Ranked candidates grouped. A bare `/` shows commands (in their order)
/// then skills by use count (most used first), then name. A typed query
/// keeps the fuzzy order inside each group and puts first the group holding
/// the best match (`ranked[0]`: exact > prefix > subsequence, commands first
/// on a tie), since Tab/Enter take the first row: `/ask` must not complete
/// a command that only matches fuzzily.
pub fn group_candidates<'a>(
    ranked: Vec<&'a SlashCommand>,
    bare: bool,
    history: &[String],
) -> Vec<&'a SlashCommand> {
    let skills_first = !bare && ranked.first().is_some_and(|c| c.src == CommandSrc::Skill);
    let (mut out, mut skills): (Vec<_>, Vec<_>) =
        ranked.into_iter().partition(|c| c.src != CommandSrc::Skill);
    if bare {
        skills.sort_by_cached_key(|c| {
            (
                std::cmp::Reverse(use_count(history, &c.name)),
                c.name.clone(),
            )
        });
    }
    if skills_first {
        skills.extend(out);
        return skills;
    }
    out.extend(skills);
    out
}

/// The popup's drawn rows: `None` is a section header, `Some(i)` the
/// `i`th candidate. A header heads each non-empty section.
pub fn popup_display_rows(items: &[&SlashCommand]) -> Vec<Option<usize>> {
    let mut rows = Vec::with_capacity(items.len() + 2);
    let mut last: Option<bool> = None;
    for (i, c) in items.iter().enumerate() {
        let skill = c.src == CommandSrc::Skill;
        if last != Some(skill) {
            rows.push(None);
            last = Some(skill);
        }
        rows.push(Some(i));
    }
    rows
}

/// Which candidate Space accepts for a non-empty `query`: the explicitly
/// moved highlight, else an exact name, else the highlight when it starts
/// with the query, else the only prefix match; `None`: a plain space.
pub fn space_pick(names: &[String], query: &str, sel: usize, moved: bool) -> Option<usize> {
    if query.is_empty() || names.is_empty() {
        return None;
    }
    let sel = sel.min(names.len() - 1);
    let q = query.to_lowercase();
    if moved {
        return Some(sel);
    }
    if let Some(i) = names.iter().position(|n| n.to_lowercase() == q) {
        return Some(i);
    }
    if names[sel].to_lowercase().starts_with(&q) {
        return Some(sel);
    }
    let mut prefix = names
        .iter()
        .enumerate()
        .filter(|(_, n)| n.to_lowercase().starts_with(&q));
    match (prefix.next(), prefix.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// Where a known list came from, worst first: an answer replaces only a
/// list of the same or a worse source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ListSource {
    Fallback,
    /// Built-ins plus skills (the quick stage, or a full stage whose probe failed).
    Quick,
    /// The last full list persisted by an earlier run.
    Disk,
    /// A full list fetched (or advertised by a session) in this run.
    Full,
}

#[derive(Debug, Clone)]
pub struct KnownList {
    pub items: Vec<SlashCommand>,
    pub source: ListSource,
}

type Key = (String, String);

#[derive(Debug, Clone, Default)]
pub struct SlashState {
    /// The interactive app turns fetching on; tests opt in.
    pub fetch: bool,
    pub lists: HashMap<Key, KnownList>,
    /// The generation and start of the request in flight per key.
    inflight: HashMap<Key, (u64, Instant)>,
    /// No full fetch for a key before this instant.
    next_check: HashMap<Key, Instant>,
    next_gen: u64,
    cache_requested: bool,
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Popup rows from a bridge list: invalid names, excluded names and the
/// `refused` aliases dropped, first name wins, display text sanitized.
pub fn parse_items(items: Option<&Value>, refused: &[String]) -> Vec<SlashCommand> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for c in items.and_then(Value::as_array).into_iter().flatten() {
        let f = |k: &str| {
            c.get(k)
                .and_then(Value::as_str)
                .map(sanitize_for_display)
                .unwrap_or_default()
        };
        let name = c.get("name").and_then(Value::as_str).unwrap_or_default();
        if !valid_name(name)
            || EXCLUDED_COMMANDS.contains(&name)
            || refused.iter().any(|r| r == name)
            || seen.iter().any(|s| s == name)
        {
            continue;
        }
        seen.push(name.to_string());
        out.push(SlashCommand {
            name: name.to_string(),
            desc: f("desc"),
            hint: f("hint"),
            src: CommandSrc::from_wire(&f("src")),
        });
    }
    out
}

fn refused_of(v: &Value) -> Vec<String> {
    v.get("refused_aliases")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| valid_name(s))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn fallback_commands() -> Vec<SlashCommand> {
    FALLBACK_COMMANDS
        .iter()
        .map(|(name, desc, hint)| SlashCommand {
            name: (*name).to_string(),
            desc: (*desc).to_string(),
            hint: (*hint).to_string(),
            src: CommandSrc::Builtin,
        })
        .collect()
}

/// The session's first advertisement is ACP's fixed built-ins only.
pub fn is_bare_builtins(items: &[SlashCommand]) -> bool {
    items
        .iter()
        .all(|c| FALLBACK_COMMANDS.iter().any(|(n, _, _)| *n == c.name))
}

impl App {
    /// The (connection, profile) whose commands the box offers.
    pub(super) fn compose_command_key(&self) -> Option<Key> {
        Some(match self.compose.target.as_ref()? {
            ComposeTarget::Owner(o) => (o.connection_id.clone(), o.profile.clone()),
            ComposeTarget::Draft(d) => (d.connection_id.clone(), d.profile.clone()),
            ComposeTarget::Thread(_) => {
                let t = self.compose_thread()?;
                (t.connection_id.clone(), t.profile.clone())
            }
        })
    }

    fn slash_job(&self, kind: JobKind, generation: u64, mut request: Value) -> Effect {
        if let Some(path) = &self.config_path {
            request["config_path"] = json!(path);
        }
        Effect::Submit(BridgeJob {
            generation,
            kind,
            request,
        })
    }

    /// On box open (or a new target): read the cache once per run, then
    /// ask quick + full for the box's key unless it is in flight, fresh,
    /// or recently failed. Dispatched on the next tick; never blocks.
    pub(super) fn request_slash_commands(&mut self) {
        if !self.compose.slash.fetch || !self.compose.acp {
            return;
        }
        let Some(key) = self.compose_command_key() else {
            return;
        };
        let now = Instant::now();
        if !self.compose.slash.cache_requested {
            self.compose.slash.cache_requested = true;
            let job = self.slash_job(
                JobKind::CommandsCache,
                0,
                json!({"op": "commands_cache_load"}),
            );
            self.compose.pending.push(job);
        }
        let slash = &self.compose.slash;
        if slash.inflight.contains_key(&key)
            || slash.next_check.get(&key).is_some_and(|at| now < *at)
        {
            return;
        }
        self.compose.slash.next_gen += 1;
        let generation = self.compose.slash.next_gen;
        self.compose
            .slash
            .inflight
            .insert(key.clone(), (generation, now));
        for quick in [true, false] {
            let job = self.slash_job(
                JobKind::Commands(key.0.clone(), key.1.clone(), quick),
                generation,
                json!({"op": "commands_list", "connection_id": key.0, "profile": key.1,
                       "quick": quick}),
            );
            self.compose.pending.push(job);
        }
    }

    fn offer_list(&mut self, key: Key, items: Vec<SlashCommand>, source: ListSource) {
        let lists = &mut self.compose.slash.lists;
        if lists.get(&key).is_none_or(|known| known.source <= source) {
            lists.insert(key, KnownList { items, source });
        }
    }

    /// A `commands_list` answer; a superseded generation is ignored.
    pub(super) fn apply_slash_commands(
        &mut self,
        connection_id: String,
        profile: String,
        quick: bool,
        generation: u64,
        result: Result<Value, String>,
    ) {
        let key = (connection_id, profile);
        if self.compose.slash.inflight.get(&key).map(|(g, _)| *g) != Some(generation) {
            return;
        }
        let ok = result
            .ok()
            .filter(|v| v.get("ok").and_then(Value::as_bool) == Some(true));
        let partial = ok
            .as_ref()
            .is_none_or(|v| v.get("partial").and_then(Value::as_bool) != Some(false));
        if let Some(v) = &ok {
            let items = parse_items(v.get("items"), &refused_of(v));
            let source = if quick || partial {
                ListSource::Quick
            } else {
                ListSource::Full
            };
            self.offer_list(key.clone(), items, source);
        }
        if quick {
            return;
        }
        let now = Instant::now();
        self.compose.slash.inflight.remove(&key);
        let wait = if partial { SLASH_RETRY } else { SLASH_FRESH };
        self.compose
            .slash
            .next_check
            .insert(key.clone(), now + wait);
        if !self.compose.slash.lists.contains_key(&key) {
            self.offer_list(key, fallback_commands(), ListSource::Fallback);
        }
    }

    /// The `commands_cache_load` answer: lists for keys not known better.
    pub(super) fn apply_slash_cache(&mut self, result: Result<Value, String>) {
        let Some(v) = result
            .ok()
            .filter(|v| v.get("ok").and_then(Value::as_bool) == Some(true))
        else {
            return;
        };
        for e in v
            .get("entries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(c), Some(p)) = (
                e.get("connection_id").and_then(Value::as_str),
                e.get("profile").and_then(Value::as_str),
            ) else {
                continue;
            };
            let items = parse_items(e.get("items"), &refused_of(e));
            self.offer_list((c.to_string(), p.to_string()), items, ListSource::Disk);
        }
    }

    /// A session's `commands` event for `key`: its bare built-in
    /// advertisement keeps a known fuller list's other entries; a full
    /// advertisement counts as a fresh full list.
    pub(super) fn session_commands(
        &mut self,
        key: Key,
        items: Vec<SlashCommand>,
    ) -> Vec<SlashCommand> {
        if is_bare_builtins(&items) {
            let Some(known) = self
                .compose
                .slash
                .lists
                .get(&key)
                .filter(|k| k.source >= ListSource::Quick)
            else {
                return items;
            };
            let mut merged = items;
            for c in &known.items {
                if !merged.iter().any(|m| m.name == c.name) {
                    merged.push(c.clone());
                }
            }
            return merged;
        }
        let kept: Vec<SlashCommand> = items
            .into_iter()
            .filter(|c| !EXCLUDED_COMMANDS.contains(&c.name.as_str()))
            .collect();
        self.offer_list(key.clone(), kept.clone(), ListSource::Full);
        self.compose
            .slash
            .next_check
            .insert(key, Instant::now() + SLASH_FRESH);
        kept
    }

    /// The known list for the box's key (fetched, cached or fallback).
    pub(super) fn slash_known(&self) -> Option<&KnownList> {
        self.compose.slash.lists.get(&self.compose_command_key()?)
    }

    /// `取得中… (Ns)` while the box's key is being fetched and nothing is
    /// known yet; a bare `取得中…` otherwise.
    pub fn slash_loading_label(&self, now: Instant) -> String {
        let started = self
            .compose_command_key()
            .and_then(|k| self.compose.slash.inflight.get(&k).map(|(_, at)| *at));
        match started {
            Some(at) => format!("取得中… ({}s)", now.saturating_duration_since(at).as_secs()),
            None => "取得中…".to_string(),
        }
    }

    /// The dim note under the popup when only the built-in fallback shows.
    pub fn slash_note(&self) -> Option<&'static str> {
        let own = self.compose_thread().is_some_and(|t| t.commands.is_some())
            || self
                .compose_command_key()
                .is_some_and(|k| self.compose.commands_cache.contains_key(&k));
        (!own && self.slash_known()?.source == ListSource::Fallback).then_some(SLASH_FALLBACK_NOTE)
    }
}
