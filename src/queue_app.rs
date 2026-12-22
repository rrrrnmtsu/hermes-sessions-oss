//! The queue panel (`Ctrl-X Q`): the box's reserved (予約) messages, one per
//! row, to edit, delete or move. It only rearranges text the user already
//! typed: nothing is sent by opening, editing or closing it, an edit passes
//! the same refusal and length checks as a send, and the held-queue rules
//! (`queue_held`, Enter to resume) are untouched.
use super::*;
use crate::editor::Editor;
use crossterm::event::KeyModifiers;

/// One item being edited: where it was and what it said, so a save can
/// find it again if the queue moved meanwhile.
#[derive(Debug, Clone, Default)]
pub struct QueueEdit {
    pub index: usize,
    pub original: String,
    pub input: Editor,
}

/// The open panel, for one thread.
#[derive(Debug, Clone, Default)]
pub struct QueuePanel {
    pub thread: u64,
    pub sel: usize,
    pub editing: Option<QueueEdit>,
    /// r11-input: opened by Up on the empty box; a save or Esc closes it.
    pub from_up: bool,
}

/// The panel's key line.
pub const QUEUE_PANEL_HINT: &str =
    "↑↓ 選択 · Enter/e 編集 · Alt+↑↓ / K J 並べ替え · d 削除 · Esc 閉じる (何も送りません)";
pub const QUEUE_EDIT_HINT: &str =
    "Enter 保存 · Shift+Enter / Alt+Enter / Ctrl-J 改行 · Esc 編集をやめる";

impl App {
    /// Ctrl-X Q.
    pub(super) fn open_queue_panel(&mut self) {
        let Some(t) = self.compose_thread().filter(|t| !t.queued.is_empty()) else {
            self.status =
                StatusMessage::Info("予約はありません (応答中に Tab で予約できます)".into());
            return;
        };
        self.compose.edit.queue_panel = Some(QueuePanel {
            thread: t.id,
            ..QueuePanel::default()
        });
    }

    /// r11-input: Up on an empty box while 予約 exist edits the newest one
    /// (Desktop's queue panel rule). `false`: no queue, nothing opened.
    pub(super) fn open_newest_queue_edit(&mut self) -> bool {
        let Some(t) = self.compose_thread().filter(|t| !t.queued.is_empty()) else {
            return false;
        };
        let index = t.queued.len() - 1;
        let original = t.queued[index].clone();
        let mut input = Editor::default();
        input.set(&original);
        self.compose.edit.queue_panel = Some(QueuePanel {
            thread: t.id,
            sel: index,
            editing: Some(QueueEdit {
                index,
                original,
                input,
            }),
            from_up: true,
        });
        self.status = StatusMessage::Info(
            "最新の予約を編集中: Enter で保存 · Esc でやめる (何も送りません)".into(),
        );
        true
    }

    /// The panel and its queue, when the panel is really in front: the box
    /// is shown, its thread is still the one the panel was opened on, no
    /// question waits and the queue is not empty. Otherwise it is closed.
    fn live_queue_panel(&mut self) -> bool {
        let Some(p) = &self.compose.edit.queue_panel else {
            return false;
        };
        let ok = self.mode == Mode::Compose
            && self.compose_ask().is_none()
            && self
                .compose_thread()
                .is_some_and(|t| t.id == p.thread && !t.queued.is_empty());
        if !ok {
            self.compose.edit.queue_panel = None;
        }
        ok
    }

    /// What the renderer shows: the panel and its thread's queue, only
    /// while the panel is really in front (same rule as the keys).
    pub fn queue_panel_view(&self) -> Option<(&QueuePanel, &[String])> {
        let p = self.compose.edit.queue_panel.as_ref()?;
        if self.mode != Mode::Compose || self.compose_ask().is_some() {
            return None;
        }
        let t = self
            .compose_thread()
            .filter(|t| t.id == p.thread && !t.queued.is_empty())?;
        Some((p, &t.queued))
    }

    /// Every key while the panel is in front (routed by cli.rs before the
    /// box sees it). `None`: the panel is not open.
    pub fn queue_panel_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        if !self.live_queue_panel() {
            return None;
        }
        let editing = self
            .compose
            .edit
            .queue_panel
            .as_ref()
            .is_some_and(|p| p.editing.is_some());
        if editing {
            self.queue_edit_key(code, mods);
        } else {
            self.queue_list_key(code, mods);
        }
        Some(Vec::new())
    }

    fn queue_list_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        let Some(p) = self.compose.edit.queue_panel.as_ref() else {
            return;
        };
        let (id, sel) = (p.thread, p.sel);
        let Some(n) = self.thread_mut(id).map(|t| t.queued.len()) else {
            return;
        };
        let sel = sel.min(n - 1);
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let shift = mods.contains(KeyModifiers::SHIFT);
        let mut new_sel = sel;
        match code {
            KeyCode::Char('c') if ctrl => self.compose.edit.queue_panel = None,
            // Alt+↑/↓ as in hsm's panel (Shift+↑/↓ and K/J also move).
            KeyCode::Up if mods.contains(KeyModifiers::ALT) => {
                new_sel = self.move_queued(id, sel, false)
            }
            KeyCode::Down if mods.contains(KeyModifiers::ALT) => {
                new_sel = self.move_queued(id, sel, true)
            }
            _ if ctrl || mods.contains(KeyModifiers::ALT) => {}
            KeyCode::Esc | KeyCode::Char('q') => self.compose.edit.queue_panel = None,
            KeyCode::Up if shift => new_sel = self.move_queued(id, sel, false),
            KeyCode::Down if shift => new_sel = self.move_queued(id, sel, true),
            KeyCode::Char('K') => new_sel = self.move_queued(id, sel, false),
            KeyCode::Char('J') => new_sel = self.move_queued(id, sel, true),
            KeyCode::Up | KeyCode::Char('k') => new_sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => new_sel = (sel + 1).min(n - 1),
            KeyCode::Home => new_sel = 0,
            KeyCode::End => new_sel = n - 1,
            KeyCode::Enter | KeyCode::Char('e') => {
                let original = self.thread_mut(id).map(|t| t.queued[sel].clone());
                if let (Some(original), Some(p)) =
                    (original, self.compose.edit.queue_panel.as_mut())
                {
                    let mut input = Editor::default();
                    input.set(&original);
                    p.editing = Some(QueueEdit {
                        index: sel,
                        original,
                        input,
                    });
                }
            }
            KeyCode::Char('d') | KeyCode::Delete | KeyCode::Backspace => {
                if let Some(t) = self.thread_mut(id) {
                    t.queued.remove(sel);
                    let left = t.queued.len();
                    if left == 0 {
                        // As when Ctrl-C drops the queue: nothing left to hold.
                        t.queue_held = false;
                    }
                    self.status =
                        StatusMessage::Info(format!("予約を 1 件削除しました (残り {left} 件)"));
                    new_sel = sel.min(left.saturating_sub(1));
                }
            }
            _ => {}
        }
        if let Some(p) = self.compose.edit.queue_panel.as_mut() {
            p.sel = new_sel;
        }
        self.live_queue_panel();
    }

    /// Swaps item `sel` with its neighbour; returns where it went.
    fn move_queued(&mut self, id: u64, sel: usize, down: bool) -> usize {
        let Some(t) = self.thread_mut(id) else {
            return sel;
        };
        let to = if down {
            (sel + 1).min(t.queued.len() - 1)
        } else {
            sel.saturating_sub(1)
        };
        t.queued.swap(sel, to);
        to
    }

    fn queue_edit_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let newline = code == KeyCode::Enter
            && mods.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
            || code == KeyCode::Char('j') && ctrl;
        let Some(edit) = self
            .compose
            .edit
            .queue_panel
            .as_mut()
            .and_then(|p| p.editing.as_mut())
        else {
            return;
        };
        let input = &mut edit.input;
        match code {
            _ if newline => input.insert_char('\n'),
            KeyCode::Esc => self.end_queue_edit(),
            KeyCode::Char('c') if ctrl => self.end_queue_edit(),
            KeyCode::Char('a') if ctrl => input.home(),
            KeyCode::Char('e') if ctrl => input.end(),
            KeyCode::Char('u') if ctrl => input.kill_to_start(),
            KeyCode::Char('k') if ctrl => input.kill_to_end(),
            KeyCode::Char('w') if ctrl => input.delete_word_back(),
            _ if ctrl || mods.contains(KeyModifiers::ALT) => {}
            KeyCode::Enter => self.save_queue_edit(),
            KeyCode::Char(c) => input.insert_char(c),
            KeyCode::Backspace => input.backspace(),
            KeyCode::Delete => input.delete(),
            KeyCode::Left => input.left(),
            KeyCode::Right => input.right(),
            KeyCode::Up => {
                input.up();
            }
            KeyCode::Down => {
                input.down();
            }
            KeyCode::Home => input.home(),
            KeyCode::End => input.end(),
            _ => {}
        }
    }

    /// Bracketed paste while an item is edited: text only, never a save.
    pub(super) fn queue_edit_paste(&mut self, text: &str) -> bool {
        if !self.live_queue_panel() {
            return false;
        }
        match self
            .compose
            .edit
            .queue_panel
            .as_mut()
            .and_then(|p| p.editing.as_mut())
        {
            Some(edit) => {
                edit.input.insert_str(&crate::editor::clean(text));
                true
            }
            // The item list takes no text; a paste must not act as keys.
            None => true,
        }
    }

    fn end_queue_edit(&mut self) {
        if let Some(p) = self.compose.edit.queue_panel.as_mut() {
            p.editing = None;
            if p.from_up {
                self.compose.edit.queue_panel = None;
            }
        }
    }

    /// Enter while editing: the same checks as a send (refused commands,
    /// [`super::compose_edit::MAX_PROMPT_CHARS`]); a refusal keeps the edit
    /// open. The item is found by its old text if the queue moved.
    fn save_queue_edit(&mut self) {
        let Some(p) = self.compose.edit.queue_panel.as_ref() else {
            return;
        };
        let Some(edit) = p.editing.as_ref() else {
            return;
        };
        let (id, index, original) = (p.thread, edit.index, edit.original.clone());
        let text = edit.input.to_string();
        if text.trim().is_empty() {
            self.status = StatusMessage::Error("空の予約は保存できません (消すときは d)".into());
            return;
        }
        if !self.guard_outgoing(&text, 0) {
            return;
        }
        let Some(t) = self.thread_mut(id) else {
            return;
        };
        let at = if t.queued.get(index) == Some(&original) {
            Some(index)
        } else {
            t.queued.iter().position(|q| *q == original)
        };
        match at {
            Some(at) => {
                t.queued[at] = text;
                if let Some(p) = self.compose.edit.queue_panel.as_mut() {
                    p.sel = at;
                    p.editing = None;
                    if p.from_up {
                        self.compose.edit.queue_panel = None;
                    }
                }
                self.status =
                    StatusMessage::Info("予約を書き換えました (まだ送っていません)".into());
            }
            None => {
                self.end_queue_edit();
                self.status = StatusMessage::Error(
                    "この予約はもう送られたか消えています (編集は保存しませんでした)".into(),
                );
            }
        }
        self.live_queue_panel();
    }
}
