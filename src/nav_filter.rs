//! r12-nav: `key:value` chips in the list search (atuin style).
//!
//! The query stays the plain text the user typed; parsing happens on every
//! match. Chips narrow locally only: the full-history search the bridge runs
//! on Enter gets the bare words, never the chips.
use crate::model::SessionRow;

/// The chip keys, long name first (shown) then the accepted short alias.
pub const CHIP_KEYS: &[(&str, &str, ChipKey)] = &[
    ("host", "h", ChipKey::Host),
    ("profile", "p", ChipKey::Profile),
    ("dir", "d", ChipKey::Dir),
    ("src", "s", ChipKey::Src),
    ("status", "st", ChipKey::Status),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipKey {
    Host,
    Profile,
    Dir,
    Src,
    Status,
}

impl ChipKey {
    pub fn name(self) -> &'static str {
        CHIP_KEYS
            .iter()
            .find(|(_, _, k)| *k == self)
            .map_or("", |(name, _, _)| name)
    }
}

/// The row states a `status:` chip can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipStatus {
    Running,
    Waiting,
    Unread,
    Failed,
    Idle,
    Muted,
}

/// Accepted spellings per status: English, the list badge word, the glyph.
const STATUS_WORDS: &[(&[&str], ChipStatus)] = &[
    (&["running", "応答中", "●"], ChipStatus::Running),
    (&["waiting", "回答待ち", "?"], ChipStatus::Waiting),
    (&["unread", "未読", "✓"], ChipStatus::Unread),
    (&["failed", "失敗", "✗"], ChipStatus::Failed),
    (&["idle", "待機"], ChipStatus::Idle),
    (&["muted", "ミュート"], ChipStatus::Muted),
];

pub fn parse_status(value: &str) -> Option<ChipStatus> {
    let v = value.to_lowercase();
    STATUS_WORDS
        .iter()
        .find(|(words, _)| words.contains(&v.as_str()))
        .map(|(_, s)| *s)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    pub key: ChipKey,
    /// Lowercased value without the leading `!`.
    pub value: String,
    pub negated: bool,
}

impl Chip {
    /// A `status:` chip whose value names no state matches nothing.
    pub fn valid(&self) -> bool {
        self.key != ChipKey::Status || parse_status(&self.value).is_some()
    }

    /// `[host:vps]`, `[!status:未読]`; external text is sanitized.
    pub fn display(&self) -> String {
        format!(
            "[{}{}:{}]",
            if self.negated { "!" } else { "" },
            self.key.name(),
            crate::sanitize::sanitize_for_display(&self.value)
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub chips: Vec<Chip>,
    /// The bare words, joined by one space.
    pub text: String,
}

fn chip_key(name: &str) -> Option<ChipKey> {
    let name = name.to_lowercase();
    CHIP_KEYS
        .iter()
        .find(|(long, short, _)| name == *long || name == *short)
        .map(|(_, _, k)| *k)
}

/// Splits on whitespace. `key:value` with a known key and a non-empty value
/// is a chip (`key:!value` negates it); `\key:value` is the literal word
/// `key:value`; anything else is a word.
pub fn parse(query: &str) -> ParsedQuery {
    let mut parsed = ParsedQuery::default();
    let mut words: Vec<String> = Vec::new();
    for token in query.split_whitespace() {
        if let Some(rest) = token.strip_prefix('\\')
            && rest
                .split_once(':')
                .is_some_and(|(k, _)| chip_key(k).is_some())
        {
            words.push(rest.to_string());
            continue;
        }
        if let Some((k, v)) = token.split_once(':')
            && let Some(key) = chip_key(k)
        {
            let (negated, v) = match v.strip_prefix('!') {
                Some(v) => (true, v),
                None => (false, v),
            };
            if !v.is_empty() {
                parsed.chips.push(Chip {
                    key,
                    value: v.to_lowercase(),
                    negated,
                });
                continue;
            }
        }
        words.push(token.to_string());
    }
    parsed.text = words.join(" ");
    parsed
}

/// The part of the query the bridge's full-history title search gets.
pub fn text_part(query: &str) -> String {
    parse(query).text
}

/// Whether one chip holds for the row. `status` is the row's live state
/// (None: idle) and `muted` the local mute mark, both owned by the app.
pub fn chip_matches(
    chip: &Chip,
    row: &SessionRow,
    status: Option<ChipStatus>,
    muted: bool,
) -> bool {
    if !chip.valid() {
        return false;
    }
    let contains = |field: &str| field.to_lowercase().contains(&chip.value);
    let hit = match chip.key {
        ChipKey::Host => contains(&row.connection_id) || contains(&row.connection_label),
        ChipKey::Profile => contains(&row.profile),
        ChipKey::Dir => contains(&row.cwd),
        ChipKey::Src => contains(&row.source),
        ChipKey::Status => match parse_status(&chip.value) {
            Some(ChipStatus::Muted) => muted,
            Some(ChipStatus::Idle) => status.is_none(),
            Some(want) => status == Some(want),
            None => false,
        },
    };
    hit != chip.negated
}

/// The display line for a query: chips as `[key:value]`, then the words.
pub fn display(query: &str) -> String {
    let parsed = parse(query);
    let mut parts: Vec<String> = parsed.chips.iter().map(Chip::display).collect();
    if !parsed.text.is_empty() {
        parts.push(crate::sanitize::sanitize_for_display(&parsed.text));
    }
    parts.join(" ")
}
