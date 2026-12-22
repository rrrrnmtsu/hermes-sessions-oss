//! The mouse outside the list screen: the wheel per mode (input box,
//! Ctrl-T pager, model picker, key sheet, Reader, help) and clicks on popup
//! rows, which select a row and never insert, send or answer anything.

use super::{App, Mode};
use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use std::cell::Cell;

/// Lines per wheel event in scrolled text.
pub const WHEEL_LINES: u16 = 3;

/// Which popup a drawn row area belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupKind {
    Slash,
    File,
    Model,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PopupRows {
    kind: PopupKind,
    /// The rows only (inside the border, below any filter line).
    rows: Rect,
    /// Candidate index of the first drawn row.
    first: usize,
}

thread_local! {
    /// The popup drawn on the last frame. The renderer only sees `&App`, so
    /// the geometry it computed is noted here (same thread as the event
    /// loop); a click checks that the popup is still open before using it.
    static LAST_POPUP: Cell<Option<PopupRows>> = const { Cell::new(None) };
}

/// Called by the renderer when it draws a popup's candidate rows.
pub fn note_popup_rows(kind: PopupKind, rows: Rect, first: usize) {
    LAST_POPUP.with(|p| p.set(Some(PopupRows { kind, rows, first })));
}

fn last_popup() -> Option<PopupRows> {
    LAST_POPUP.with(Cell::get)
}

impl App {
    /// A wheel event outside the list screen. `true`: it was used.
    pub fn wheel_outside_list(&mut self, down: bool, column: u16, row: u16) -> bool {
        match self.mode {
            Mode::Compose => self.wheel_compose(down, column, row),
            Mode::Reader => {
                let key = if down { KeyCode::Down } else { KeyCode::Up };
                for _ in 0..WHEEL_LINES {
                    self.handle_reader_key(key);
                }
                true
            }
            // Help reads Up/Down as scrolling once it scrolls; until then
            // they are ignored there, so this is safe either way.
            Mode::Help => {
                let key = if down { KeyCode::Down } else { KeyCode::Up };
                for _ in 0..WHEEL_LINES {
                    self.handle_key(key);
                }
                true
            }
            _ => false,
        }
    }

    fn wheel_compose(&mut self, down: bool, column: u16, row: u16) -> bool {
        // Topmost first: whatever is drawn over the conversation takes the
        // wheel, so the hidden conversation never moves under it.
        if let Some(p) = self.compose.pager.as_mut() {
            p.sel = if down {
                p.sel.saturating_add(1)
            } else {
                p.sel.saturating_sub(1)
            };
            let n = self
                .compose_thread()
                .map_or(0, |t| super::compose_ux::pager_entries(t).len());
            if let Some(p) = self.compose.pager.as_mut() {
                p.sel = p.sel.min(n.saturating_sub(1));
            }
            return true;
        }
        if self.compose.attn.keys_open {
            let area = Rect::new(0, 0, self.viewport_width, self.viewport_height);
            let max = crate::ui::compose_key_sheet_max_scroll(area);
            let at = self.compose.attn.keys_scroll.min(max);
            self.compose.attn.keys_scroll = if down {
                at.saturating_add(WHEEL_LINES).min(max)
            } else {
                at.saturating_sub(WHEEL_LINES)
            };
            return true;
        }
        if self.compose.model_picker.is_some() {
            let key = if down { KeyCode::Down } else { KeyCode::Up };
            self.handle_model_picker_key(key);
            return true;
        }
        if let Some(p) = self.open_popup()
            && contains(p.rows, column, row)
        {
            let n = self.popup_len(p.kind);
            let sel = self.popup_sel(p.kind);
            if n > 0 {
                self.set_popup_sel(
                    p.kind,
                    if down {
                        (sel + 1).min(n - 1)
                    } else {
                        sel.saturating_sub(1)
                    },
                );
            }
            return true;
        }
        // The same clamped, anchored scroll as PgUp/PgDn and Ctrl-↑/↓.
        let lines = i64::from(WHEEL_LINES);
        self.compose_scroll_lines(if down { -lines } else { lines });
        true
    }

    /// A left click outside the list screen: on a popup row it selects
    /// that row. `true`: it was used.
    pub fn click_outside_list(&mut self, column: u16, row: u16) -> bool {
        if self.mode != Mode::Compose || self.compose.pager.is_some() {
            return false;
        }
        let Some(p) = self.open_popup() else {
            return false;
        };
        if !contains(p.rows, column, row) {
            return false;
        }
        let mut index = Some(p.first + usize::from(row - p.rows.y));
        // r11: slash rows include section headers; a header selects nothing.
        if p.kind == PopupKind::Slash
            && let Some(Some(items)) = self.compose_popup()
        {
            index = index.and_then(|i| super::popup_display_rows(&items).get(i).copied().flatten());
        }
        if let Some(index) = index.filter(|i| *i < self.popup_len(p.kind)) {
            self.set_popup_sel(p.kind, index);
        }
        true
    }

    /// The noted popup, if that popup is still the one on screen.
    fn open_popup(&self) -> Option<PopupRows> {
        let p = last_popup()?;
        if self.compose.search.is_some() {
            return None;
        }
        let open = match p.kind {
            PopupKind::Model => self.compose.model_picker.is_some(),
            PopupKind::File => self.compose_file_popup().is_some(),
            PopupKind::Slash => {
                self.compose.model_picker.is_none()
                    && self.compose_file_popup().is_none()
                    && matches!(self.compose_popup(), Some(Some(_)))
            }
        };
        open.then_some(p)
    }

    fn popup_len(&self, kind: PopupKind) -> usize {
        match kind {
            PopupKind::Slash => match self.compose_popup() {
                Some(Some(c)) => c.len(),
                _ => 0,
            },
            PopupKind::File => match self.compose_file_popup() {
                Some(super::FilePopup::Items(items)) => items.len(),
                _ => 0,
            },
            PopupKind::Model => self.model_picker_rows().map_or(0, |(rows, _)| rows.len()),
        }
    }

    fn popup_sel(&self, kind: PopupKind) -> usize {
        match kind {
            PopupKind::Slash | PopupKind::File => self.compose.popup_sel,
            PopupKind::Model => self.compose.model_picker.as_ref().map_or(0, |p| p.sel),
        }
    }

    fn set_popup_sel(&mut self, kind: PopupKind, index: usize) {
        match kind {
            PopupKind::Slash | PopupKind::File => {
                self.compose.popup_sel = index;
                self.compose.popup_moved = true;
            }
            PopupKind::Model => {
                if let Some(p) = self.compose.model_picker.as_mut() {
                    p.sel = index;
                }
            }
        }
    }
}

fn contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}
