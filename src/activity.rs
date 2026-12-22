//! The animated "working" status line above the input box: a ping-pong
//! glyph, a bright band sweeping across the header, a rotating verb while
//! the agent says nothing more specific, real token counts and a stall
//! warning. Every function takes the time explicitly and reads no clock, so
//! each frame is reproducible in tests; the caller measures once per frame.
//!
//! The look follows Claude Code's public behaviour (glyph cycle, verb
//! rotation) and the shimmer idea of openai/codex's TUI (Apache-2.0),
//! reimplemented here.
use crate::wrap::{clip_end, display_width, grapheme_width};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;

/// The glyph cycle, out and back.
pub const GLYPHS: [&str; 10] = ["·", "✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳", "✢"];
/// Where only ASCII is safe.
pub const ASCII_GLYPHS: [&str; 4] = ["-", "\\", "|", "/"];
/// One glyph frame.
pub const GLYPH_FRAME: Duration = Duration::from_millis(120);
const STATIC_GLYPH: &str = "•";
const STATIC_ASCII_GLYPH: &str = "*";

/// One band sweep across the header, then a pause before the next.
pub const SWEEP: Duration = Duration::from_millis(2000);
pub const SWEEP_PAUSE: Duration = Duration::from_millis(600);
/// Half the band's width, in cells.
const BAND_HALF: f32 = 3.0;

/// Neutral words for "working", rotated while nothing more specific is known.
pub const VERBS: [&str; 12] = [
    "考え中",
    "思案中",
    "練り中",
    "整理中",
    "吟味中",
    "組み立て中",
    "読み解き中",
    "構想中",
    "推敲中",
    "下ごしらえ中",
    "まとめ中",
    "調べ中",
];
/// How long each verb stays.
pub const VERB_PERIOD: Duration = Duration::from_secs(4);
/// While reply text streams.
pub const STREAMING_WORD: &str = "返答を作成中";
/// Reply text within this long counts as streaming.
pub const STREAMING_WINDOW: Duration = Duration::from_secs(2);

/// No agent event for this long starts the stall warning...
pub const STALL_AFTER: Duration = Duration::from_secs(15);
/// ...which reaches full red this much later.
pub const STALL_RAMP: Duration = Duration::from_secs(30);

/// Key hints at the end of the status line; dropped first when narrow.
const HINTS: [&str; 2] = ["Ctrl-C で中断", "Esc で一覧へ"];
/// Header cells kept before facts are dropped from the suffix.
const HEADER_MIN: usize = 10;

/// How the line is drawn in this terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnimStyle {
    /// Glyph motion, shimmer and verb rotation (config `animations`). Off
    /// by default so tests and non-interactive uses see the plain line; the
    /// interactive app turns it on.
    pub animate: bool,
    /// 24-bit colour: the band blends smoothly instead of using modifiers.
    pub truecolor: bool,
    /// ASCII-only glyphs (non-UTF-8 locale, GNU screen).
    pub ascii: bool,
}

impl AnimStyle {
    /// From the `animations` config flag and the environment. `NO_COLOR`
    /// removes colour depth only; the glyph keeps moving.
    pub fn detect(animations: bool, env: impl Fn(&str) -> Option<String>) -> Self {
        let set = |k: &str| env(k).filter(|v| !v.is_empty());
        let locale = set("LC_ALL")
            .or_else(|| set("LC_CTYPE"))
            .or_else(|| set("LANG"));
        let utf8 = locale.is_none_or(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("utf-8") || l.contains("utf8")
        });
        let screen = set("TERM").is_some_and(|t| t.starts_with("screen")) && env("TMUX").is_none();
        let colorterm = set("COLORTERM").unwrap_or_default().to_ascii_lowercase();
        Self {
            animate: animations,
            truecolor: set("NO_COLOR").is_none()
                && (colorterm == "truecolor" || colorterm == "24bit"),
            ascii: !utf8 || screen,
        }
    }
}

/// The glyph `elapsed` into the turn.
pub fn glyph(elapsed: Duration, style: AnimStyle) -> &'static str {
    let frame = (elapsed.as_millis() / GLYPH_FRAME.as_millis()) as usize;
    match (style.animate, style.ascii) {
        (false, false) => STATIC_GLYPH,
        (false, true) => STATIC_ASCII_GLYPH,
        (true, false) => GLYPHS[frame % GLYPHS.len()],
        (true, true) => ASCII_GLYPHS[frame % ASCII_GLYPHS.len()],
    }
}

// r12-look: reduced motion (`NO_MOTION` / config `reduced_motion`) holds the
// pulse still. Per thread: the UI draws on one thread, and parallel tests
// each set their own.
thread_local! {
    static REDUCED_MOTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn set_reduced_motion(on: bool) {
    REDUCED_MOTION.with(|r| r.set(on));
}

/// The calm glyph colour cycle.
pub fn pulse(elapsed: Duration) -> Color {
    if REDUCED_MOTION.with(|r| r.get()) {
        return Color::Cyan; // r12-look: reduced motion
    }
    const CYCLE: [Color; 4] = [Color::Cyan, Color::Blue, Color::Magenta, Color::Blue];
    CYCLE[(elapsed.as_millis() / 300) as usize % CYCLE.len()]
}

type Rgb = (u8, u8, u8);
const DIM: Rgb = (150, 150, 150);
const BRIGHT: Rgb = (245, 245, 245);
const ORANGE: Rgb = (255, 150, 40);
const RED: Rgb = (235, 64, 52);

fn lerp(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

fn stall_rgb(stall: f32) -> Rgb {
    lerp(ORANGE, RED, stall)
}

/// The glyph colour: the calm pulse, then orange → red as the agent stays
/// quiet (ANSI: yellow, then red).
pub fn glyph_color(elapsed: Duration, stall: f32, style: AnimStyle) -> Color {
    if stall <= 0.0 {
        return if style.animate {
            pulse(elapsed)
        } else {
            Color::Cyan
        };
    }
    if style.truecolor {
        rgb(stall_rgb(stall))
    } else if stall < 0.5 {
        Color::Yellow
    } else {
        Color::Red
    }
}

/// Where the band's centre is, in cells from the header's left edge, or
/// `None` between sweeps. It enters from off the left edge and leaves off
/// the right one.
pub fn band_center(elapsed: Duration, width: usize) -> Option<f32> {
    let period = (SWEEP + SWEEP_PAUSE).as_millis();
    let t = elapsed.as_millis() % period;
    if t >= SWEEP.as_millis() {
        return None;
    }
    let progress = t as f32 / SWEEP.as_millis() as f32;
    Some(-BAND_HALF + (width as f32 + 2.0 * BAND_HALF) * progress)
}

/// Each grapheme of `text` with its band brightness (0..=1). Positions are
/// cells, so a wide character counts twice and is lit as one piece.
pub fn intensities(text: &str, elapsed: Duration) -> Vec<(&str, f32)> {
    let center = band_center(elapsed, display_width(text));
    let mut x = 0usize;
    text.graphemes(true)
        .map(|g| {
            let w = grapheme_width(g);
            let mid = x as f32 + w as f32 / 2.0;
            x += w;
            let level = center.map_or(0.0, |c| {
                let d = (mid - c).abs();
                if d < BAND_HALF {
                    0.5 * (1.0 + (std::f32::consts::PI * d / BAND_HALF).cos())
                } else {
                    0.0
                }
            });
            (g, level)
        })
        .collect()
}

/// The header as spans with the band painted in. Off: one bold span.
pub fn shimmer_spans(
    text: &str,
    elapsed: Duration,
    style: AnimStyle,
    stall: f32,
) -> Vec<Span<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    if !style.animate {
        return vec![Span::styled(text.to_owned(), bold)];
    }
    let peak = if stall > 0.0 {
        lerp(BRIGHT, stall_rgb(stall), 0.4 + 0.6 * stall)
    } else {
        BRIGHT
    };
    let ansi_band = if stall <= 0.0 {
        Color::White
    } else if stall < 0.5 {
        Color::Yellow
    } else {
        Color::Red
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (g, level) in intensities(text, elapsed) {
        let s = if style.truecolor {
            bold.fg(rgb(lerp(DIM, peak, level)))
        } else if level > 0.3 {
            bold.fg(ansi_band)
        } else {
            Style::default()
        };
        match spans.last_mut() {
            Some(last) if last.style == s => last.content.to_mut().push_str(g),
            _ => spans.push(Span::styled(g.to_owned(), s)),
        }
    }
    spans
}

/// The verb `elapsed` into a turn whose rotation starts at `seed`.
pub fn rotating_verb(elapsed: Duration, seed: u64) -> &'static str {
    let step = elapsed.as_secs() / VERB_PERIOD.as_secs();
    VERBS[((seed.wrapping_add(step)) % VERBS.len() as u64) as usize]
}

/// The rotation's starting point for the `turn_index`th turn of a thread;
/// consecutive turns start five words apart (coprime with the list).
pub fn turn_seed(thread_id: u64, turn_index: usize) -> u64 {
    thread_id
        .wrapping_mul(7)
        .wrapping_add((turn_index as u64).wrapping_mul(5))
}

/// What the header can say, most specific first.
#[derive(Debug, Clone)]
pub struct HeaderInput<'a> {
    pub connecting: bool,
    pub tool: Option<&'a str>,
    pub thought: Option<String>,
    /// Reply text or a tool came after the thought.
    pub stale_thought: bool,
    pub asking: bool,
    pub streaming: bool,
    pub animate: bool,
    pub elapsed: Duration,
    pub seed: u64,
}

/// Connecting, a running tool, the latest thought (unless reply text has
/// replaced it), a question waiting, streaming reply text, then the
/// rotating verb (or the fixed `考え中…` with animations off).
pub fn header_text(input: &HeaderInput) -> String {
    if input.connecting {
        return "接続中…".into();
    }
    if let Some(tool) = input.tool {
        return format!("実行中: {tool}");
    }
    if let Some(thought) = &input.thought
        && !(input.stale_thought && input.streaming)
    {
        return thought.clone();
    }
    if input.asking {
        return "回答待ち…".into();
    }
    if input.streaming {
        return format!("{STREAMING_WORD}…");
    }
    if input.animate {
        format!("{}…", rotating_verb(input.elapsed, input.seed))
    } else {
        "考え中…".into()
    }
}

/// `999`, `1.2k`, `12k`, `1.2M`; never rounded up.
pub fn format_tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 => format!("{}.{}k", n / 1000, n % 1000 / 100),
        10_000..1_000_000 => format!("{}k", n / 1000),
        _ => format!("{}.{}M", n / 1_000_000, n % 1_000_000 / 100_000),
    }
}

/// `↓ 1.2k tokens` for the tokens the turn added, when known and non-zero.
pub fn token_text(tokens: Option<u64>) -> Option<String> {
    tokens
        .filter(|n| *n > 0)
        .map(|n| format!("↓ {} tokens", format_tokens(n)))
}

/// 0 until [`STALL_AFTER`] of silence, then up to 1 over [`STALL_RAMP`].
pub fn stall_level(quiet: Duration) -> f32 {
    let Some(over) = quiet.checked_sub(STALL_AFTER) else {
        return 0.0;
    };
    (over.as_secs_f32() / STALL_RAMP.as_secs_f32()).min(1.0)
}

/// `応答なし 23s` once the agent has been quiet for [`STALL_AFTER`].
pub fn stall_text(quiet: Duration) -> Option<String> {
    (quiet >= STALL_AFTER).then(|| format!("応答なし {}", crate::app::format_elapsed(quiet)))
}

/// The facts in the dim suffix.
#[derive(Debug, Clone, Default)]
pub struct StatusFacts {
    pub elapsed: String,
    pub tokens: Option<String>,
    pub stall: Option<String>,
}

fn suffix_of(facts: &StatusFacts, elapsed: bool, tokens: bool, hints: usize) -> String {
    let mut items: Vec<&str> = Vec::new();
    if elapsed {
        items.push(&facts.elapsed);
    }
    if tokens && let Some(t) = &facts.tokens {
        items.push(t);
    }
    if let Some(s) = &facts.stall {
        items.push(s);
    }
    items.extend(&HINTS[..hints]);
    if items.is_empty() {
        String::new()
    } else {
        format!(" ({})", items.join(" · "))
    }
}

/// The header (clipped with `…`) and the suffix for a row of `width` cells
/// after a glyph of `glyph_w` cells. When narrow, key hints go first, then
/// tokens, then elapsed time; the stall warning always stays.
pub fn fit_status(
    width: usize,
    glyph_w: usize,
    header: &str,
    facts: &StatusFacts,
) -> (String, String) {
    let variants = [
        (true, true, 2),
        (true, true, 1),
        (true, true, 0),
        (true, false, 0),
        (false, false, 0),
    ];
    let header_need = display_width(header).min(HEADER_MIN);
    let mut suffix = String::new();
    for (elapsed, tokens, hints) in variants {
        suffix = suffix_of(facts, elapsed, tokens, hints);
        if glyph_w + header_need + display_width(&suffix) <= width {
            break;
        }
    }
    let room = width.saturating_sub(glyph_w);
    if display_width(&suffix) > room {
        suffix = clip_end(&suffix, room);
    }
    let header = clip_end(header, room - display_width(&suffix));
    (header, suffix)
}

/// `ツール実行中 1m 20s`: shown instead of the stall warning while a tool
/// runs (a long test run emits no ACP event and is not a stall). Never red.
pub fn tool_running_text(running_for: Duration) -> String {
    format!("ツール実行中 {}", crate::app::format_elapsed(running_for))
}
