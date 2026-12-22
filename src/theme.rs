//! r12-look: accessibility and per-host look.
//!
//! - Semantic tokens ([`Token`]) with reference RGB values (xterm defaults
//!   for the ANSI colours they map to) so the default palette's contrast is
//!   tested, not assumed.
//! - A whole-frame pass ([`apply`]) after every draw: the no-style theme
//!   (`NO_COLOR` / `theme: "none"`) strips colour and reverses cells that
//!   carried a background; 16-colour mode maps RGB / 256-colour cells to the
//!   ANSI sixteen; ASCII glyph mode replaces status and box-drawing glyphs
//!   with one-column ASCII. Doing it on the buffer covers every older view
//!   without touching each one.
//! - [`LookConfig`]: the look-related config.json fields (also per-host
//!   accent / read-only and the box's quick dials and welcome-back card).
//!   Invalid values are rejected with a warning, never guessed.
use ratatui::{
    buffer::Buffer,
    style::{Color, Modifier, Style},
};
use serde_json::Value;
use std::collections::BTreeMap;

pub type Rgb = (u8, u8, u8);

/// How colour is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMode {
    #[default]
    Full,
    /// Only the ANSI sixteen (basic terminals, the Linux console).
    Ansi16,
    /// No colour at all (`NO_COLOR`, `theme: "none"`).
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlyphMode {
    #[default]
    Unicode,
    Ascii,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderStyle {
    pub color: ColorMode,
    pub glyphs: GlyphMode,
}

impl RenderStyle {
    pub fn is_plain(self) -> bool {
        self == Self::default()
    }
}

/// What a colour means, so a theme can change it in one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    Text,
    Muted,
    Accent,
    Ok,
    Warn,
    Error,
    Unread,
}

impl Token {
    pub const ALL: [Token; 7] = [
        Token::Text,
        Token::Muted,
        Token::Accent,
        Token::Ok,
        Token::Warn,
        Token::Error,
        Token::Unread,
    ];

    pub fn color(self) -> Color {
        match self {
            Token::Text => Color::Reset,
            Token::Muted => Color::DarkGray,
            Token::Accent => Color::Cyan,
            Token::Ok => Color::Green,
            Token::Warn => Color::Yellow,
            // xterm-256 203 (#ff5f5f): ANSI red fails AA on dark greys
            // (4.17 on #1e1e1e, caught by the contrast test).
            Token::Error => Color::Indexed(203),
            Token::Unread => Color::Magenta,
        }
    }

    /// The xterm default RGB of [`Token::color`] (the terminal's default
    /// foreground is taken as light grey).
    pub fn reference_rgb(self) -> Rgb {
        match self {
            Token::Text => (0xe5, 0xe5, 0xe5),
            Token::Muted => (0x7f, 0x7f, 0x7f),
            Token::Accent => (0x00, 0xcd, 0xcd),
            Token::Ok => (0x00, 0xcd, 0x00),
            Token::Warn => (0xcd, 0xcd, 0x00),
            Token::Error => (0xff, 0x5f, 0x5f),
            Token::Unread => (0xff, 0x00, 0xff),
        }
    }

    /// WCAG AA: 4.5 for body text; 3.0 (large / secondary text) for muted.
    pub fn min_contrast(self) -> f64 {
        match self {
            Token::Muted => 3.0,
            _ => 4.5,
        }
    }

    pub fn style(self, mode: ColorMode) -> Style {
        let base = match self {
            Token::Error | Token::Unread => Style::default().add_modifier(Modifier::BOLD),
            _ => Style::default(),
        };
        match mode {
            ColorMode::None => base,
            ColorMode::Full | ColorMode::Ansi16 => match self.color() {
                Color::Reset => base,
                c => base.fg(c),
            },
        }
    }
}

fn luminance((r, g, b): Rgb) -> f64 {
    let lin = |c: u8| {
        let c = c as f64 / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

/// WCAG contrast ratio (1.0 ..= 21.0).
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

const ANSI16: [(Color, Rgb); 16] = [
    (Color::Black, (0, 0, 0)),
    (Color::Red, (205, 0, 0)),
    (Color::Green, (0, 205, 0)),
    (Color::Yellow, (205, 205, 0)),
    (Color::Blue, (0, 0, 238)),
    (Color::Magenta, (205, 0, 205)),
    (Color::Cyan, (0, 205, 205)),
    (Color::Gray, (229, 229, 229)),
    (Color::DarkGray, (127, 127, 127)),
    (Color::LightRed, (255, 0, 0)),
    (Color::LightGreen, (0, 255, 0)),
    (Color::LightYellow, (255, 255, 0)),
    (Color::LightBlue, (92, 92, 255)),
    (Color::LightMagenta, (255, 0, 255)),
    (Color::LightCyan, (0, 255, 255)),
    (Color::White, (255, 255, 255)),
];

fn indexed_rgb(n: u8) -> Rgb {
    match n {
        0..=15 => ANSI16[n as usize].1,
        16..=231 => {
            let i = n - 16;
            let step = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (step(i / 36), step((i / 6) % 6), step(i % 6))
        }
        _ => {
            let v = 8 + (n - 232) * 10;
            (v, v, v)
        }
    }
}

fn nearest16(rgb: Rgb) -> Color {
    let d = |a: Rgb| {
        let f = |x: u8, y: u8| (x as i32 - y as i32).pow(2);
        f(a.0, rgb.0) + f(a.1, rgb.1) + f(a.2, rgb.2)
    };
    ANSI16
        .iter()
        .min_by_key(|(_, c)| d(*c))
        .map(|(c, _)| *c)
        .unwrap_or(Color::Reset)
}

/// A colour as one of the ANSI sixteen (named colours pass through).
pub fn to_ansi16(c: Color) -> Color {
    match c {
        Color::Rgb(r, g, b) => nearest16((r, g, b)),
        Color::Indexed(n) if n < 16 => ANSI16[n as usize].0,
        Color::Indexed(n) => nearest16(indexed_rgb(n)),
        other => other,
    }
}

/// One-column ASCII for a status or box-drawing glyph; `None` leaves the
/// symbol alone (text, Japanese included, is never rewritten).
pub fn ascii_glyph(s: &str) -> Option<&'static str> {
    Some(match s {
        "●" | "•" | "⠋" | "✢" | "✳" | "✶" | "✻" | "✽" | "★" => "*",
        "○" | "◌" => "o",
        "✓" | "✔" => "v",
        "✗" | "✘" => "x",
        "…" | "·" => ".",
        "─" | "━" | "┄" | "╌" => "-",
        "│" | "┃" | "┆" | "▏" | "▕" => "|",
        "┌" | "┐" | "└" | "┘" | "├" | "┤" | "┬" | "┴" | "┼" | "╭" | "╮" | "╯" | "╰" => {
            "+"
        }
        "»" | "→" | "▸" | "▶" | "›" => ">",
        "«" | "←" | "◂" | "◀" | "‹" => "<",
        "↓" | "▼" => "v",
        "↑" | "▲" => "^",
        "█" | "▓" | "▒" | "░" => "#",
        _ => return None,
    })
}

/// The whole-frame pass; a no-op for the default style.
pub fn apply(buf: &mut Buffer, style: RenderStyle) {
    if style.is_plain() {
        return;
    }
    let area = buf.area;
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            match style.color {
                ColorMode::Full => {}
                ColorMode::Ansi16 => {
                    cell.fg = to_ansi16(cell.fg);
                    cell.bg = to_ansi16(cell.bg);
                }
                ColorMode::None => {
                    if cell.bg != Color::Reset {
                        cell.modifier.insert(Modifier::REVERSED);
                    }
                    cell.fg = Color::Reset;
                    cell.bg = Color::Reset;
                }
            }
            if style.glyphs == GlyphMode::Ascii
                && let Some(a) = ascii_glyph(cell.symbol())
            {
                cell.set_symbol(a);
            }
        }
    }
}

/// A host accent from config: a basic colour name or `#rrggbb`.
pub fn parse_accent(s: &str) -> Option<Color> {
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let v = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        return Some(Color::Rgb(v(0)?, v(2)?, v(4)?));
    }
    Some(match s {
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" => Color::Gray,
        "white" => Color::White,
        "light-red" => Color::LightRed,
        "light-green" => Color::LightGreen,
        "light-yellow" => Color::LightYellow,
        "light-blue" => Color::LightBlue,
        "light-magenta" => Color::LightMagenta,
        "light-cyan" => Color::LightCyan,
        _ => return None,
    })
}

/// Per-host look (config `hosts.<connection_id>`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostLook {
    pub accent: Option<Color>,
    /// Boxes on this host refuse to send; reading still works.
    pub read_only: bool,
}

pub const MAX_QUICK_DIALS: usize = 9;
/// Same bound as a prompt (bridge `MAX_PROMPT_CHARS`).
pub const MAX_DIAL_CHARS: usize = 32000;
pub const DEFAULT_WELCOME_HOURS: f64 = 8.0;

/// The look-related config.json fields.
#[derive(Debug, Clone, PartialEq)]
pub struct LookConfig {
    pub render: RenderStyle,
    pub reduced_motion: bool,
    pub hosts: BTreeMap<String, HostLook>,
    /// Slots 1..=9 (index 0 = slot 1); `None` is an empty slot.
    pub quick_dials: Vec<Option<String>>,
    /// Opening a session idle at least this long shows the welcome-back
    /// card; 0 turns it off.
    pub welcome_hours: f64,
}

impl Default for LookConfig {
    fn default() -> Self {
        Self {
            render: RenderStyle::default(),
            reduced_motion: false,
            hosts: BTreeMap::new(),
            quick_dials: Vec::new(),
            welcome_hours: DEFAULT_WELCOME_HOURS,
        }
    }
}

fn valid_connection_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl LookConfig {
    /// From parsed config.json and the environment (`NO_COLOR`,
    /// `NO_MOTION`; empty values do not count). Each rejected field keeps
    /// its default and adds one warning.
    pub fn from_value(v: &Value, env: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut cfg = Self::default();
        let mut warnings = Vec::new();
        let set = |k: &str| env(k).is_some_and(|v| !v.is_empty());
        match v.get("theme") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s == "default" => {}
            Some(Value::String(s)) if s == "none" => cfg.render.color = ColorMode::None,
            Some(_) => warnings.push("config の theme は \"default\" か \"none\" です".into()),
        }
        if cfg.render.color == ColorMode::Full {
            match v.get("colors") {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) if s == "auto" => {}
                Some(Value::String(s)) if s == "16" => cfg.render.color = ColorMode::Ansi16,
                Some(_) => warnings.push("config の colors は \"auto\" か \"16\" です".into()),
            }
        }
        match v.get("glyphs") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s == "auto" || s == "unicode" => {}
            Some(Value::String(s)) if s == "ascii" => cfg.render.glyphs = GlyphMode::Ascii,
            Some(_) => warnings
                .push("config の glyphs は \"auto\" / \"unicode\" / \"ascii\" のどれかです".into()),
        }
        match v.get("reduced_motion") {
            None | Some(Value::Null) => {}
            Some(Value::Bool(b)) => cfg.reduced_motion = *b,
            Some(_) => warnings.push("config の reduced_motion は true か false です".into()),
        }
        if set("NO_COLOR") {
            cfg.render.color = ColorMode::None;
        }
        if set("NO_MOTION") {
            cfg.reduced_motion = true;
        }
        match v.get("hosts") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (id, entry) in map {
                    match parse_host(id, entry) {
                        Some(look) => {
                            cfg.hosts.insert(id.clone(), look);
                        }
                        None => warnings.push(format!(
                            "config の hosts.{} は {{\"accent\": 色名か #rrggbb, \"read_only\": true/false}} です (無視しました)",
                            crate::sanitize::sanitize_for_display(id)
                        )),
                    }
                }
            }
            Some(_) => warnings.push("config の hosts はホスト名ごとのオブジェクトです".into()),
        }
        match v.get("quick_dials") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) if items.len() <= MAX_QUICK_DIALS => {
                let mut dials = Vec::new();
                let mut ok = true;
                for item in items {
                    match item {
                        Value::Null => dials.push(None),
                        Value::String(s)
                            if !s.trim().is_empty() && s.chars().count() <= MAX_DIAL_CHARS =>
                        {
                            dials.push(Some(s.clone()))
                        }
                        _ => ok = false,
                    }
                }
                if ok {
                    cfg.quick_dials = dials;
                } else {
                    warnings.push(format!(
                        "config の quick_dials は空でない文字列 ({MAX_DIAL_CHARS} 文字まで) か null の並びです"
                    ));
                }
            }
            Some(_) => warnings.push(format!(
                "config の quick_dials は {MAX_QUICK_DIALS} 件までの並びです"
            )),
        }
        match v.get("welcome_back_hours") {
            None | Some(Value::Null) => {}
            Some(Value::Number(n)) if n.as_f64().is_some_and(|h| h.is_finite() && h >= 0.0) => {
                cfg.welcome_hours = n.as_f64().unwrap_or(DEFAULT_WELCOME_HOURS)
            }
            Some(_) => warnings
                .push("config の welcome_back_hours は 0 以上の数です (0 で表示しません)".into()),
        }
        (cfg, warnings)
    }

    /// From the config file (default path when `None`); an unreadable or
    /// non-JSON file keeps the defaults (the bridge reports config errors).
    pub fn load(path: &str, env: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let value = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(Value::Null);
        Self::from_value(&value, env)
    }

    pub fn host(&self, connection_id: &str) -> HostLook {
        self.hosts.get(connection_id).copied().unwrap_or_default()
    }
}

fn parse_host(id: &str, entry: &Value) -> Option<HostLook> {
    if !valid_connection_id(id) {
        return None;
    }
    let map = entry.as_object()?;
    if map.keys().any(|k| k != "accent" && k != "read_only") {
        return None;
    }
    let accent = match map.get("accent") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(parse_accent(s)?),
        Some(_) => return None,
    };
    let read_only = match map.get("read_only") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    Some(HostLook { accent, read_only })
}
