//! Round 10 item 8: transcript outline and bookmarks, as plain data shared
//! by the Full Reader (`o`/`O`, `b`, `B`) and the input box (`Ctrl-X O`).
//!
//! A bookmark is an exact message coordinate plus an optional short label
//! the user typed; it never holds a body. The outline is derived from rows
//! already on screen and is never stored. Outline keys only move, filter,
//! jump and bookmark: they never send, answer or type into the box.
use crate::app::RowKey;
use crate::desk::{HistoryMessage, MessageAnchor};
use crate::model::OwnerKey;
use crossterm::event::KeyCode;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const MAX_BOOKMARKS_PER_OWNER: usize = 50;
pub const MAX_BOOKMARKS_TOTAL: usize = 2000;
pub const MAX_LABEL_CHARS: usize = 40;
const MAX_TITLE_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub segment_id: String,
    pub message_id: i64,
    #[serde(default)]
    pub label: String,
}

impl Bookmark {
    pub fn anchor(&self) -> MessageAnchor {
        MessageAnchor {
            segment_id: self.segment_id.clone(),
            message_id: self.message_id,
        }
    }

    pub fn is_at(&self, anchor: &MessageAnchor) -> bool {
        self.segment_id == anchor.segment_id && self.message_id == anchor.message_id
    }

    /// A row from the store is used only when every part is valid as is.
    pub fn valid(&self) -> bool {
        crate::worksets::validate_identifier(&self.segment_id).is_ok()
            && self.message_id >= 1
            && sanitize_label(&self.label) == self.label
    }

    /// `★ しおり「label」` (or just `★ しおり`).
    pub fn rule(&self) -> String {
        if self.label.is_empty() {
            "★ しおり".into()
        } else {
            format!("★ しおり「{}」", self.label)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineKind {
    Prompt,
    Answer,
    Tool,
    /// A stored bookmark whose message is not among the loaded rows.
    Mark,
}

impl OutlineKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Prompt => "依頼",
            Self::Answer => "回答",
            Self::Tool => "ツール",
            Self::Mark => "しおり",
        }
    }
}

/// Where Enter goes: a message coordinate (Reader) or a box row.
#[derive(Debug, Clone, PartialEq)]
pub enum Jump {
    Anchor(MessageAnchor),
    Row(RowKey),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutlineItem {
    pub kind: OutlineKind,
    pub title: String,
    /// The saved coordinate, when the row has one (only those can be
    /// bookmarked).
    pub anchor: Option<MessageAnchor>,
    pub jump: Jump,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutlineFilter {
    #[default]
    All,
    Talk,
    Marks,
}

impl OutlineFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Talk => "発言と回答",
            Self::Marks => "しおりだけ",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Talk,
            Self::Talk => Self::Marks,
            Self::Marks => Self::All,
        }
    }
}

/// What a key in the outline asks the caller to do.
#[derive(Debug, Clone, PartialEq)]
pub enum OutlineAction {
    Stay,
    Close,
    /// Index into the visible rows.
    Jump(usize),
    Toggle(usize),
    /// Start editing the label of a visible row.
    Label(usize),
    Save(MessageAnchor, String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutlineState {
    /// Index into the visible rows.
    pub selected: usize,
    pub filter: OutlineFilter,
    /// The label being edited: (coordinate, text so far).
    pub label: Option<(MessageAnchor, String)>,
}

impl OutlineState {
    pub fn with_filter(filter: OutlineFilter) -> Self {
        Self {
            filter,
            ..Default::default()
        }
    }

    /// Indices of `items` the current filter shows.
    pub fn visible(&self, items: &[OutlineItem], marks: &[Bookmark]) -> Vec<usize> {
        let marked = |i: &OutlineItem| {
            i.anchor
                .as_ref()
                .is_some_and(|a| marks.iter().any(|b| b.is_at(a)))
        };
        items
            .iter()
            .enumerate()
            .filter(|(_, i)| match self.filter {
                OutlineFilter::All => i.kind != OutlineKind::Mark,
                OutlineFilter::Talk => matches!(i.kind, OutlineKind::Prompt | OutlineKind::Answer),
                OutlineFilter::Marks => marked(i),
            })
            .map(|(n, _)| n)
            .collect()
    }

    /// One key; `count` is the number of visible rows.
    pub fn key(&mut self, key: KeyCode, count: usize, page: usize) -> OutlineAction {
        if let Some((anchor, text)) = self.label.as_mut() {
            match key {
                KeyCode::Esc => self.label = None,
                KeyCode::Enter => {
                    let (anchor, text) = (anchor.clone(), sanitize_label(text));
                    self.label = None;
                    return OutlineAction::Save(anchor, text);
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => *text = sanitize_label(&format!("{text}{c}")),
                _ => {}
            }
            return OutlineAction::Stay;
        }
        let last = count.saturating_sub(1);
        match key {
            KeyCode::Esc | KeyCode::Char('q') => return OutlineAction::Close,
            KeyCode::Enter if count == 0 => return OutlineAction::Close,
            KeyCode::Enter => return OutlineAction::Jump(self.selected.min(last)),
            KeyCode::Char('m') if count > 0 => {
                return OutlineAction::Toggle(self.selected.min(last));
            }
            KeyCode::Char('e') if count > 0 => {
                return OutlineAction::Label(self.selected.min(last));
            }
            KeyCode::Tab => {
                self.filter = self.filter.next();
                self.selected = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::PageDown => self.selected = (self.selected + page).min(last),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => self.selected = 0,
            KeyCode::End | KeyCode::Char('G') => self.selected = last,
            _ => {}
        }
        OutlineAction::Stay
    }
}

/// Reader rows: one item per loaded message, then (for しおりだけ) stored
/// bookmarks whose message is not loaded.
pub fn reader_items(messages: &[HistoryMessage], marks: &[Bookmark]) -> Vec<OutlineItem> {
    let mut items: Vec<OutlineItem> = messages
        .iter()
        .map(|m| {
            let anchor = MessageAnchor {
                segment_id: m.segment_id.clone(),
                message_id: m.id,
            };
            OutlineItem {
                kind: role_kind(&m.role),
                title: first_line(&m.content),
                anchor: Some(anchor.clone()),
                jump: Jump::Anchor(anchor),
            }
        })
        .collect();
    for b in marks {
        if !messages
            .iter()
            .any(|m| m.segment_id == b.segment_id && m.id == b.message_id)
        {
            items.push(OutlineItem {
                kind: OutlineKind::Mark,
                title: "(未読み込み · Enter で読み直して移動)".into(),
                anchor: Some(b.anchor()),
                jump: Jump::Anchor(b.anchor()),
            });
        }
    }
    items
}

pub fn role_kind(role: &str) -> OutlineKind {
    match role {
        "user" => OutlineKind::Prompt,
        "assistant" => OutlineKind::Answer,
        _ => OutlineKind::Tool,
    }
}

/// The first non-empty line, display-sanitized and bounded.
pub fn first_line(content: &str) -> String {
    let clean = crate::sanitize::sanitize_for_display(content);
    let line = clean
        .split('\n')
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    if line.chars().count() > MAX_TITLE_CHARS {
        let mut cut: String = line.chars().take(MAX_TITLE_CHARS - 1).collect();
        cut.push('…');
        cut
    } else {
        line
    }
}

/// Characters a one-line label may not hold: controls, line/paragraph
/// separators, bidi overrides/isolates and zero-width marks (the store
/// refuses the same set).
fn forbidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// What the label field keeps of typed text: allowed characters, at most
/// [`MAX_LABEL_CHARS`].
pub fn sanitize_label(input: &str) -> String {
    input
        .chars()
        .filter(|c| !forbidden(*c))
        .take(MAX_LABEL_CHARS)
        .collect()
}

/// Bookmarks known this run, per exact owner, plus the box's outline.
#[derive(Debug, Clone, Default)]
pub struct MarkStore {
    by_owner: HashMap<OwnerKey, Vec<Bookmark>>,
    /// Owners whose stored bookmarks were asked for already.
    pub requested: HashSet<OwnerKey>,
    /// `Ctrl-X O` in the input box, while open.
    pub box_outline: Option<OutlineState>,
}

impl MarkStore {
    pub fn get(&self, owner: &OwnerKey) -> &[Bookmark] {
        self.by_owner.get(owner).map_or(&[], Vec::as_slice)
    }

    pub fn at(&self, owner: &OwnerKey, anchor: &MessageAnchor) -> Option<&Bookmark> {
        self.get(owner).iter().find(|b| b.is_at(anchor))
    }

    /// Replaces one owner's list with a store answer (valid rows only).
    pub fn replace(&mut self, owner: OwnerKey, rows: Vec<Bookmark>) {
        let mut rows: Vec<Bookmark> = rows
            .into_iter()
            .filter(Bookmark::valid)
            .take(MAX_BOOKMARKS_PER_OWNER)
            .collect();
        sort(&mut rows);
        self.by_owner.insert(owner, rows);
    }

    /// Whether adding `anchor` would pass a bound (checked before sending).
    pub fn refuse_add(&self, owner: &OwnerKey, anchor: &MessageAnchor) -> Option<String> {
        if self.at(owner, anchor).is_some() {
            return None;
        }
        if self.get(owner).len() >= MAX_BOOKMARKS_PER_OWNER {
            return Some(limit_message());
        }
        if self.by_owner.values().map(Vec::len).sum::<usize>() >= MAX_BOOKMARKS_TOTAL {
            return Some(total_message());
        }
        None
    }

    /// Adds or relabels in memory (no private store).
    pub fn put(&mut self, owner: &OwnerKey, mark: Bookmark) -> Result<(), String> {
        if let Some(e) = self.refuse_add(owner, &mark.anchor()) {
            return Err(e);
        }
        let list = self.by_owner.entry(owner.clone()).or_default();
        list.retain(|b| !b.is_at(&mark.anchor()));
        list.push(mark);
        sort(list);
        Ok(())
    }

    pub fn remove(&mut self, owner: &OwnerKey, anchor: &MessageAnchor) {
        if let Some(list) = self.by_owner.get_mut(owner) {
            list.retain(|b| !b.is_at(anchor));
        }
    }
}

fn sort(list: &mut [Bookmark]) {
    list.sort_by(|a, b| (a.message_id, &a.segment_id).cmp(&(b.message_id, &b.segment_id)));
}

pub fn limit_message() -> String {
    format!("しおりは 1 つの会話につき {MAX_BOOKMARKS_PER_OWNER} 件までです")
}

pub fn total_message() -> String {
    format!("しおりは全体で {MAX_BOOKMARKS_TOTAL} 件までです")
}
