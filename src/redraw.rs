//! When the interactive loop repaints. Building a frame re-lays-out the
//! whole conversation, so the loop draws only after something changed
//! (a key, a bridge/ACP event, an effect, a resize) and otherwise on a
//! heartbeat: about once a second while a reply runs (spinner and elapsed
//! time) and every few seconds when idle (relative times, stale badges).
//! While the animated status line is on screen in a focused terminal the
//! heartbeat is about ten frames a second instead. A terminal that never
//! reports focus falls back to the slow beat after 30 s without input.

use std::time::{Duration, Instant};

/// Heartbeat while a turn runs.
pub const RUNNING_HEARTBEAT: Duration = Duration::from_millis(1000);
/// Heartbeat when nothing runs.
pub const IDLE_HEARTBEAT: Duration = Duration::from_secs(5);
/// Heartbeat while the animated status line is visible and focused.
pub const ANIMATION_HEARTBEAT: Duration = Duration::from_millis(100);

/// The heartbeat for this moment: fast only while the running status line
/// is on screen, animations are on and the terminal has focus (a terminal
/// that never reported focus counts as focused).
pub fn heartbeat(
    status_visible: bool,
    running: bool,
    focused: Option<bool>,
    animations: bool,
) -> Duration {
    if status_visible && running && animations && focused != Some(false) {
        ANIMATION_HEARTBEAT
    } else if running {
        RUNNING_HEARTBEAT
    } else {
        IDLE_HEARTBEAT
    }
}

#[derive(Debug, Default)]
pub struct RedrawGate {
    last: Option<Instant>,
}

impl RedrawGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether to draw now; records the draw when it says yes.
    pub fn should_draw(&mut self, now: Instant, changed: bool, running: bool) -> bool {
        let beat = if running {
            RUNNING_HEARTBEAT
        } else {
            IDLE_HEARTBEAT
        };
        self.should_draw_every(now, changed, beat)
    }

    /// Time left before the heartbeat `beat` is due (zero when overdue or
    /// nothing was drawn yet), so the loop can wait exactly that long.
    pub fn until_due(&self, now: Instant, beat: Duration) -> Duration {
        self.last.map_or(Duration::ZERO, |last| {
            beat.saturating_sub(now.saturating_duration_since(last))
        })
    }

    /// [`Self::should_draw`] with an explicit heartbeat.
    pub fn should_draw_every(&mut self, now: Instant, changed: bool, beat: Duration) -> bool {
        let due = match self.last {
            None => true,
            Some(last) => changed || now.saturating_duration_since(last) >= beat,
        };
        if due {
            self.last = Some(now);
        }
        due
    }
}

/// With no input for this long, a terminal that never reported focus is
/// treated as hidden (tmux without `set -g focus-events on`, some
/// multiplexers): the status line drops to [`RUNNING_HEARTBEAT`].
pub const UNKNOWN_FOCUS_IDLE: Duration = Duration::from_secs(30);

/// [`heartbeat`] knowing how long ago the last key/mouse event was.
pub fn heartbeat_after(
    status_visible: bool,
    running: bool,
    focused: Option<bool>,
    animations: bool,
    since_input: Option<Duration>,
) -> Duration {
    let presumed_hidden = focused.is_none() && since_input.is_none_or(|d| d >= UNKNOWN_FOCUS_IDLE);
    let focused = if presumed_hidden {
        Some(false)
    } else {
        focused
    };
    heartbeat(status_visible, running, focused, animations)
}
