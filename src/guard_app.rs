//! Guards around leaving and around slow reads: the double-press quit
//! (Ctrl-C / `q`), Ctrl-C clearing the draft, and the clipboard image read
//! that runs off the UI thread. All in memory only.

use super::compose_app::ImageReader;

/// The clipboard reader type, for the loop that runs it on a worker.
pub type ImageReaderFn = ImageReader;
use super::{App, ComposeTarget, StatusMessage, TurnThread};
use std::time::{Duration, Instant};

/// How long the "press again" prompt waits on an idle manager.
pub const QUIT_WINDOW: Duration = Duration::from_secs(2);
/// Same while something runs: the prompt also lists counts to read.
pub const BUSY_QUIT_WINDOW: Duration = Duration::from_secs(4);
/// Longest wait for a clipboard image before the box gives up on it.
pub const IMAGE_READ_TIMEOUT: Duration = Duration::from_secs(5);
pub const IMAGE_LOADING: &str = "画像を読み込み中…";

/// The key that armed the quit prompt; the second press must be the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitKey {
    CtrlC,
    Q,
}

impl QuitKey {
    fn label(self) -> &'static str {
        match self {
            QuitKey::CtrlC => "Ctrl-C",
            QuitKey::Q => "q",
        }
    }
}

#[derive(Debug, Clone)]
struct QuitArm {
    key: QuitKey,
    until: Instant,
    prompt: String,
}

#[derive(Debug, Clone)]
struct PendingImage {
    token: u64,
    target: Option<ComposeTarget>,
    /// `None` until the interactive loop has started the read.
    started: Option<Instant>,
}

#[derive(Debug, Clone, Default)]
pub struct GuardState {
    quit: Option<QuitArm>,
    image: Option<PendingImage>,
    image_seq: u64,
    /// Read the clipboard image on a worker (the interactive app turns this
    /// on; off, Ctrl-V reads inline, which tests rely on).
    pub image_async: bool,
    /// The question pause countdown was on screen last loop.
    ask_pause_shown: bool,
}

/// What would stop if the manager quit now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BusyCounts {
    pub running: usize,
    pub asking: usize,
    pub queued: usize,
}

impl BusyCounts {
    pub fn any(&self) -> bool {
        self.running + self.asking + self.queued > 0
    }

    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.running > 0 {
            parts.push(format!("応答中 {}", self.running));
        }
        if self.asking > 0 {
            parts.push(format!("回答待ち {}", self.asking));
        }
        if self.queued > 0 {
            parts.push(format!("予約 {} 件", self.queued));
        }
        parts.join(" · ")
    }
}

impl App {
    pub fn busy_counts(&self) -> BusyCounts {
        let threads = &self.compose.threads;
        BusyCounts {
            running: threads.iter().filter(|t| t.running()).count(),
            asking: threads.iter().filter(|t| t.ask.is_some()).count(),
            queued: threads.iter().map(|t: &TurnThread| t.queued.len()).sum(),
        }
    }

    /// One quit press at `now`. `true`: confirmed, the caller quits.
    /// Ctrl-C always needs a second press; `q` only while something runs,
    /// asks or holds a queue.
    pub fn request_quit(&mut self, key: QuitKey, now: Instant) -> bool {
        if let Some(arm) = &self.guards.quit
            && arm.key == key
            && now <= arm.until
        {
            self.guards.quit = None;
            return true;
        }
        let busy = self.busy_counts();
        if key == QuitKey::Q && !busy.any() {
            return true;
        }
        let (prompt, window) = if busy.any() {
            (
                format!(
                    "{} — もう一度 {} で終了 (応答は止まります)",
                    busy.label(),
                    key.label()
                ),
                BUSY_QUIT_WINDOW,
            )
        } else {
            (format!("もう一度 {} で終了", key.label()), QUIT_WINDOW)
        };
        self.status = StatusMessage::Info(prompt.clone());
        self.guards.quit = Some(QuitArm {
            key,
            until: now + window,
            prompt,
        });
        false
    }

    /// Any other key ends the prompt (and takes its message down).
    pub fn disarm_quit(&mut self) {
        if let Some(arm) = self.guards.quit.take() {
            self.clear_status_if(&arm.prompt);
        }
    }

    pub fn quit_armed(&self) -> Option<QuitKey> {
        self.guards.quit.as_ref().map(|a| a.key)
    }

    /// Time-based endings, checked once per loop: the quit prompt after its
    /// window, a clipboard read after [`IMAGE_READ_TIMEOUT`]. `true`: the
    /// screen changed.
    pub fn expire_guards(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(arm) = &self.guards.quit
            && now > arm.until
        {
            self.disarm_quit();
            changed = true;
        }
        // The question's type-ahead pause: redraw for its countdown, and
        // take its status down once it is over.
        if self.compose_ask_pause_note_at(now).is_some() {
            self.guards.ask_pause_shown = true;
            changed = true;
        } else if std::mem::take(&mut self.guards.ask_pause_shown) {
            self.clear_status_if(super::compose_edit::ASK_PAUSE_STATUS);
            changed = true;
        }
        if let Some(p) = &self.guards.image
            && p.started
                .is_some_and(|s| now.saturating_duration_since(s) > IMAGE_READ_TIMEOUT)
        {
            self.guards.image = None;
            self.status = StatusMessage::Error(format!(
                "クリップボードの画像を {} 秒で読めませんでした",
                IMAGE_READ_TIMEOUT.as_secs()
            ));
            changed = true;
        }
        changed
    }

    fn clear_status_if(&mut self, text: &str) {
        if matches!(&self.status, StatusMessage::Info(s) if s == text) {
            self.status = StatusMessage::None;
        }
    }

    // ------------------------------------------------------------ clipboard image

    /// Ctrl-V with [`GuardState::image_async`]: remember the box asking and
    /// let the loop start the read. `false`: one is already loading.
    pub(super) fn queue_image_read(&mut self) -> bool {
        self.status = StatusMessage::Info(IMAGE_LOADING.into());
        if self.guards.image.is_some() {
            return false;
        }
        self.guards.image_seq += 1;
        self.guards.image = Some(PendingImage {
            token: self.guards.image_seq,
            target: self.compose.target.clone(),
            started: None,
        });
        true
    }

    pub fn image_read_pending(&self) -> bool {
        self.guards.image.is_some()
    }

    /// The read the loop should start now (once per Ctrl-V), with its token.
    pub fn take_image_request(&mut self, now: Instant) -> Option<(u64, ImageReader)> {
        let reader = self.compose.image_reader?;
        let p = self.guards.image.as_mut()?;
        if p.started.is_some() {
            return None;
        }
        p.started = Some(now);
        Some((p.token, reader))
    }

    /// A finished read. Late (timed out), superseded or for a box the user
    /// has since left: dropped, never attached elsewhere.
    pub fn finish_clipboard_image(&mut self, token: u64, result: Result<Vec<u8>, String>) {
        let Some(p) = self.guards.image.as_ref().filter(|p| p.token == token) else {
            return;
        };
        let same_box = p.target == self.compose.target;
        self.guards.image = None;
        if !same_box {
            self.status =
                StatusMessage::Info("入力欄を移ったので読み込んだ画像は使いませんでした".into());
            return;
        }
        self.attach_clipboard_image(result);
    }
}
