//! Signals to the terminal itself rather than drawn cells: OSC 9 desktop
//! notifications (wrapped for tmux passthrough), the OSC 2 window title and
//! the choice between them and the system notifier. Every payload is
//! external text, so it is cleaned first: escape sequences and controls
//! (which could end the OSC early and smuggle another one in), bidi controls
//! and invisible characters (which could make a title read as something
//! else), and newlines, then bounded.
use crate::sanitize::sanitize_for_display;

/// Longest notification body or title, in characters.
pub const MAX_SIGNAL_CHARS: usize = 240;

/// Bidi embeddings/overrides/isolates, zero-width and other invisible
/// formatting characters.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{061C}' | '\u{180E}' | '\u{FEFF}' | '\u{00AD}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}')
}

/// One line of plain text, safe inside an OSC string, at most
/// [`MAX_SIGNAL_CHARS`] characters (`…` marks a cut).
pub fn clean_signal_text(text: &str) -> String {
    let flat: String = sanitize_for_display(text)
        .chars()
        .filter(|c| !invisible(*c))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let flat = flat
        .split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>();
    let flat = flat.join(" ");
    if flat.chars().count() <= MAX_SIGNAL_CHARS {
        return flat;
    }
    let mut out: String = flat.chars().take(MAX_SIGNAL_CHARS - 1).collect();
    out.push('…');
    out
}

/// `ESC ] 9 ; body BEL`: a desktop notification on terminals that show one.
pub fn osc9(body: &str) -> String {
    format!("\x1b]9;{}\x07", clean_signal_text(body))
}

/// `ESC ] 2 ; title BEL`: the window/tab title.
pub fn osc2(title: &str) -> String {
    format!("\x1b]2;{}\x07", clean_signal_text(title))
}

/// tmux DCS passthrough: every ESC inside is doubled. tmux forwards it only
/// with `allow-passthrough on`; otherwise it is dropped silently.
pub fn tmux_wrap(seq: &str) -> String {
    format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
}

/// How a notification reaches the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyRoute {
    /// OSC 9 to our own terminal (tmux-wrapped when inside tmux).
    Osc9 { tmux: bool },
    /// The system notifier (`osascript`), bell when that fails.
    System,
}

/// Terminals known to turn OSC 9 into a desktop notification. Elsewhere
/// (Apple Terminal, unknown hosts) the sequence would vanish, so the system
/// notifier is used. `HERMES_SESSIONS_NOTIFY=osc9|system` overrides.
pub fn notify_route(env: impl Fn(&str) -> Option<String>) -> NotifyRoute {
    let tmux = env("TMUX").is_some_and(|v| !v.is_empty());
    match env("HERMES_SESSIONS_NOTIFY").as_deref() {
        Some("osc9") => return NotifyRoute::Osc9 { tmux },
        Some("system") => return NotifyRoute::System,
        _ => {}
    }
    let program = env("TERM_PROGRAM").unwrap_or_default().to_lowercase();
    let term = env("TERM").unwrap_or_default();
    let osc9 = matches!(
        program.as_str(),
        "iterm.app" | "wezterm" | "ghostty" | "warpterminal"
    ) || term == "xterm-kitty"
        || term == "xterm-ghostty"
        || env("WT_SESSION").is_some();
    if osc9 {
        NotifyRoute::Osc9 { tmux }
    } else {
        NotifyRoute::System
    }
}

/// GNU screen mangles non-ASCII in titles: use the ASCII form there (tmux
/// also sets `TERM=screen*`, but handles UTF-8).
pub fn ascii_title(env: impl Fn(&str) -> Option<String>) -> bool {
    env("TERM").is_some_and(|t| t.starts_with("screen")) && env("TMUX").is_none()
}

/// The process environment, for [`notify_route`] / [`ascii_title`].
pub fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// The bytes that put `n` on screen through OSC 9 for `route`, or `None`
/// when the system notifier should be used.
pub fn osc9_bytes(route: NotifyRoute, title: &str, body: &str) -> Option<String> {
    match route {
        NotifyRoute::Osc9 { tmux } => {
            let seq = osc9(&format!("{title}: {body}"));
            Some(if tmux { tmux_wrap(&seq) } else { seq })
        }
        NotifyRoute::System => None,
    }
}
