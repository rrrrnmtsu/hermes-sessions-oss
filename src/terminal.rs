//! RAII terminal setup/teardown. The panic hook guarantees the real
//! terminal (raw mode, alternate screen) is restored even if a render or
//! bridge-handling panic unwinds through the main loop.

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{self, Stdout, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

/// The newline keys, as every hint shows them. Shift+Enter needs a terminal
/// that reports it (see [`KEYBOARD_ENHANCED`]); the other two always work.
pub const NEWLINE_KEYS: &str = "Shift+Enter / Alt+Enter / Ctrl-J";

/// Set while this process has pushed keyboard-enhancement flags, so every
/// way out (restore, suspend, panic) pops exactly what was pushed.
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

/// Opt-out for terminals that misreport support.
pub const NO_KEYBOARD_ENHANCEMENT_ENV: &str = "HERMES_SESSIONS_NO_KEYBOARD_ENHANCEMENT";

/// Whether keyboard enhancement is on now (Shift+Enter is distinguishable).
pub fn keyboard_enhanced() -> bool {
    KEYBOARD_ENHANCED.load(Ordering::SeqCst)
}

/// Only escape-code disambiguation: Shift+Enter, Alt+Enter and Ctrl-J become
/// distinct, while key releases and text-as-codes stay off (they would turn
/// every key into two events or break IME commits).
fn keyboard_flags() -> KeyboardEnhancementFlags {
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
}

pub fn write_keyboard_enhancement_to(out: &mut impl Write, on: bool) -> io::Result<()> {
    if on {
        execute!(out, PushKeyboardEnhancementFlags(keyboard_flags()))
    } else {
        execute!(out, PopKeyboardEnhancementFlags)
    }
}

/// Pushes the flags when the terminal answers the support query (raw mode
/// must already be on). Unsupported or opted out: nothing is written.
fn enable_keyboard_enhancement() {
    if std::env::var_os(NO_KEYBOARD_ENHANCEMENT_ENV).is_some() {
        return;
    }
    if matches!(
        crossterm::terminal::supports_keyboard_enhancement(),
        Ok(true)
    ) && write_keyboard_enhancement_to(&mut io::stdout(), true).is_ok()
    {
        KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
    }
}

fn disable_keyboard_enhancement() {
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = write_keyboard_enhancement_to(&mut io::stdout(), false);
    }
}

pub struct TerminalGuard {
    pub terminal: Terminal<CrosstermBackend<Stdout>>,
    mouse_enabled: bool,
    /// Keyboard enhancement was on before a suspend, so resume restores it.
    keyboard_enhanced: bool,
}

impl TerminalGuard {
    pub fn new() -> anyhow::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        // Focus reports let notifications stay quiet while the user is here.
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableFocusChange
        )
        .and_then(|_| write_mouse_capture(true))
        {
            let _ = restore_terminal();
            return Err(err.into());
        }
        install_panic_hook();
        enable_keyboard_enhancement();
        let terminal = match Terminal::new(CrosstermBackend::new(stdout)) {
            Ok(terminal) => terminal,
            Err(err) => {
                let _ = restore_terminal();
                return Err(err.into());
            }
        };
        Ok(Self {
            terminal,
            mouse_enabled: true,
            keyboard_enhanced: keyboard_enhanced(),
        })
    }

    /// Gives the real terminal to a child (the external editor): normal
    /// screen, cooked mode, no mouse, paste or focus reporting, empty title.
    pub fn suspend(&mut self) -> anyhow::Result<()> {
        self.keyboard_enhanced = keyboard_enhanced();
        restore_terminal()
    }

    /// Takes the terminal back after [`Self::suspend`] and forces a full
    /// redraw. The caller rewrites the title on its next frame.
    pub fn resume(&mut self) -> anyhow::Result<()> {
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        write_mouse_capture(self.mouse_enabled)?;
        if self.keyboard_enhanced {
            enable_keyboard_enhancement();
        }
        self.terminal.clear()?;
        Ok(())
    }

    pub fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        if self.mouse_enabled != enabled {
            write_mouse_capture(enabled)?;
            self.mouse_enabled = enabled;
        }
        Ok(())
    }
}

fn write_mouse_capture(enabled: bool) -> io::Result<()> {
    let mut stdout = io::stdout();
    write_mouse_capture_to(&mut stdout, enabled)
}

fn write_mouse_capture_to(stdout: &mut impl Write, enabled: bool) -> io::Result<()> {
    execute!(stdout, DisableMouseCapture)?;
    if enabled {
        // Pressed-button motion is required for divider dragging. Never
        // enable all-motion tracking: ordinary hover must stay silent.
        stdout.write_all(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h")?;
        stdout.flush()?;
    }
    Ok(())
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal();
    }
}

fn restore_terminal() -> anyhow::Result<()> {
    // Popped first, while still in the alternate screen: kitty-style
    // terminals keep a separate flag stack per screen.
    disable_keyboard_enhancement();
    // Restore terminal-side mouse handling even on panic; don't leave the
    // user's terminal stuck sending mouse events instead of selecting text.
    let screen_result = execute!(
        io::stdout(),
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange,
        LeaveAlternateScreen
    );
    // The old title is never read back, so ours is cleared rather than left
    // showing counts of a manager that has exited.
    let _ = write_title(&mut io::stdout(), "");
    let raw_result = disable_raw_mode();
    screen_result?;
    raw_result?;
    Ok(())
}

/// Sets the terminal title (OSC 2, sanitized and bounded).
pub fn write_title(out: &mut impl Write, title: &str) -> io::Result<()> {
    out.write_all(crate::term_signal::osc2(title).as_bytes())?;
    out.flush()
}

static PANIC_HOOK: Once = Once::new();

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore_terminal();
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_enhancement_pushes_only_disambiguation_and_pops_it() {
        let mut bytes = Vec::new();
        write_keyboard_enhancement_to(&mut bytes, true).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "\x1b[>1u");
        let mut bytes = Vec::new();
        write_keyboard_enhancement_to(&mut bytes, false).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "\x1b[<1u");
    }

    #[test]
    fn newline_hint_names_all_three_keys() {
        for key in ["Shift+Enter", "Alt+Enter", "Ctrl-J"] {
            assert!(NEWLINE_KEYS.contains(key), "{NEWLINE_KEYS}");
        }
    }

    #[test]
    fn capture_reports_pressed_button_drag_and_sgr_without_hover() {
        let mut bytes = Vec::new();
        write_mouse_capture_to(&mut bytes, true).unwrap();
        let controls = String::from_utf8(bytes).unwrap();
        assert!(controls.contains("\x1b[?1002h"), "{controls:?}");
        assert!(controls.contains("\x1b[?1006h"), "{controls:?}");
        assert!(!controls.contains("\x1b[?1003h"), "{controls:?}");
    }

    #[test]
    fn disabling_capture_cleans_up_drag_sgr_and_hover_protocols() {
        let mut bytes = Vec::new();
        write_mouse_capture_to(&mut bytes, false).unwrap();
        let controls = String::from_utf8(bytes).unwrap();
        for mode in [1000, 1002, 1003, 1006, 1015] {
            assert!(controls.contains(&format!("\x1b[?{mode}l")), "{controls:?}");
            assert!(
                !controls.contains(&format!("\x1b[?{mode}h")),
                "{controls:?}"
            );
        }
    }

    #[test]
    fn reenabling_capture_resets_inherited_hover_tracking_before_drag_tracking() {
        let mut bytes = Vec::new();
        write_mouse_capture_to(&mut bytes, true).unwrap();
        let controls = String::from_utf8(bytes).unwrap();
        let hover_reset = controls.find("\x1b[?1003l").unwrap();
        let drag_enabled = controls.find("\x1b[?1002h").unwrap();
        assert!(hover_reset < drag_enabled);
    }
}
