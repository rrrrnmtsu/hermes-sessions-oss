//! The input box's text as a small multi-line editor: a cursor that moves by
//! character and line, the usual readline kills, and wrapping by display
//! width (CJK = 2 cells). Ported from hsm's `editor.rs`; recall of sent
//! messages stays on `ComposeState::history`. Kept apart from the app so it
//! is testable without a UI.
//!
//! Control characters never enter the text (pasted ones are dropped, tabs
//! become spaces), so what is stored is exactly what is drawn and the cursor
//! column always matches the screen.

use std::ops::Deref;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Default, Clone)]
pub struct Editor {
    text: String,
    /// Byte offset into `text`, always on a char boundary.
    cursor: usize,
}

impl Deref for Editor {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl From<&str> for Editor {
    fn from(s: &str) -> Self {
        let mut e = Self::default();
        e.set(s);
        e
    }
}

impl From<String> for Editor {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

impl PartialEq<&str> for Editor {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl PartialEq<str> for Editor {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}

impl std::fmt::Display for Editor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

fn width_of(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Text as it may be stored: newlines kept, tabs as four spaces, `\r\n` and
/// lone `\r` as newlines, every other control character dropped.
pub fn clean(s: &str) -> String {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    Han,
    Hiragana,
    Katakana,
    Other,
}

fn script_of(seg: &str) -> Script {
    let class = |c: char| match c as u32 {
        0x3005
        | 0x3007
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0x20000..=0x3FFFF => Script::Han,
        0x3041..=0x309F => Script::Hiragana,
        0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => Script::Katakana,
        _ => Script::Other,
    };
    let mut chars = seg.chars().map(class);
    let first = chars.next().unwrap_or(Script::Other);
    if chars.all(|c| c == first) {
        first
    } else {
        Script::Other
    }
}

impl Editor {
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Replaces the text; the cursor goes to the end.
    pub fn set(&mut self, s: &str) {
        self.text = clean(s);
        self.cursor = self.text.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    /// Moves the cursor to byte `at`, clamped to the text and backed off to
    /// a char boundary (undo restores and paste pills move by bytes).
    pub fn set_cursor(&mut self, at: usize) {
        let mut at = at.min(self.text.len());
        while !self.text.is_char_boundary(at) {
            at -= 1;
        }
        self.cursor = at;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn insert_char(&mut self, c: char) {
        if c == '\n' || !c.is_control() {
            self.text.insert(self.cursor, c);
            self.cursor += c.len_utf8();
        } else if c == '\t' {
            self.insert_str("    ");
        }
    }

    /// Inserts (cleaned) text at the cursor, e.g. a paste.
    pub fn insert_str(&mut self, s: &str) {
        let s = clean(s);
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    /// Replaces bytes `start..cursor` with `s` (completion of the token
    /// before the cursor).
    pub fn replace_before_cursor(&mut self, start: usize, s: &str) {
        let start = start.min(self.cursor);
        let s = clean(s);
        self.text.replace_range(start..self.cursor, &s);
        self.cursor = start + s.len();
    }

    fn prev_boundary(&self) -> Option<usize> {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
    }

    fn next_boundary(&self) -> Option<usize> {
        self.text[self.cursor..]
            .chars()
            .next()
            .map(|c| self.cursor + c.len_utf8())
    }

    pub fn backspace(&mut self) {
        if let Some(p) = self.prev_boundary() {
            self.text.replace_range(p..self.cursor, "");
            self.cursor = p;
        }
    }

    pub fn delete(&mut self) {
        if let Some(n) = self.next_boundary() {
            self.text.replace_range(self.cursor..n, "");
        }
    }

    pub fn left(&mut self) {
        if let Some(p) = self.prev_boundary() {
            self.cursor = p;
        }
    }

    pub fn right(&mut self) {
        if let Some(n) = self.next_boundary() {
            self.cursor = n;
        }
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    pub fn kill_to_start(&mut self) {
        let s = self.line_start();
        self.text.replace_range(s..self.cursor, "");
        self.cursor = s;
    }

    pub fn kill_to_end(&mut self) {
        let e = self.line_end();
        self.text.replace_range(self.cursor..e, "");
    }

    /// Byte ranges of the words in the text: Unicode (UAX #29) word
    /// segments that hold a letter or digit, with adjacent runs of the same
    /// Japanese script joined (UAX #29 splits kanji and hiragana per char, so
    /// `日本語のテキスト` is `日本語` `の` `テキスト`).
    fn words(&self) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize, Script)> = Vec::new();
        for (i, seg) in self.text.split_word_bound_indices() {
            if !seg.chars().any(char::is_alphanumeric) {
                continue;
            }
            let script = script_of(seg);
            match out.last_mut() {
                Some(last) if last.1 == i && script != Script::Other && last.2 == script => {
                    last.1 = i + seg.len();
                }
                _ => out.push((i, i + seg.len(), script)),
            }
        }
        out.into_iter().map(|(a, b, _)| (a, b)).collect()
    }

    /// Start of the word the cursor is in or after (Alt+← / Alt+B).
    fn word_start_before(&self) -> usize {
        self.words()
            .into_iter()
            .rev()
            .find(|(a, _)| *a < self.cursor)
            .map_or(0, |(a, _)| a)
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start_before();
    }

    /// End of the word the cursor is in or before (Alt+→ / Alt+F).
    pub fn word_right(&mut self) {
        self.cursor = self
            .words()
            .into_iter()
            .find(|(_, b)| *b > self.cursor)
            .map_or(self.text.len(), |(_, b)| b);
    }

    /// Spaces and punctuation before the cursor, then the word before them
    /// (Ctrl-W / Alt+Backspace).
    pub fn delete_word_back(&mut self) {
        let start = self.word_start_before();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Display column of the cursor within its logical line.
    fn column(&self) -> usize {
        self.text[self.line_start()..self.cursor].width()
    }

    /// Byte offset in the line starting at `start` closest to display column `col`.
    fn offset_at_column(&self, start: usize, col: usize) -> usize {
        let mut w = 0;
        for (i, c) in self.text[start..].char_indices() {
            if c == '\n' || w + width_of(c) > col {
                return start + i;
            }
            w += width_of(c);
        }
        self.text.len()
    }

    /// Moves to the previous logical line at the same column; `false` on the first line.
    pub fn up(&mut self) -> bool {
        let start = self.line_start();
        if start == 0 {
            return false;
        }
        let col = self.column();
        let prev = self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1);
        self.cursor = self.offset_at_column(prev, col);
        true
    }

    /// Moves to the next logical line at the same column; `false` on the last line.
    pub fn down(&mut self) -> bool {
        let end = self.line_end();
        if end == self.text.len() {
            return false;
        }
        let col = self.column();
        self.cursor = self.offset_at_column(end + 1, col);
        true
    }

    /// The `@token` the cursor sits at the end of: (byte offset of `@`, the
    /// text after it). The `@` starts the text or follows whitespace, and
    /// the token has no whitespace.
    pub fn at_token(&self) -> Option<(usize, &str)> {
        let before = &self.text[..self.cursor];
        let start = before
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        let token = &before[start..];
        token.strip_prefix('@').map(|rest| (start, rest))
    }

    /// The text wrapped to `width` cells (CJK = 2), and the cursor's (row, col)
    /// in those rows. A cursor that would fall past a full row goes to the next.
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(2);
        let mut rows = vec![];
        let mut pos = (0, 0);
        let mut offset = 0;
        for line in self.text.split('\n') {
            let mut row = String::new();
            let mut w = 0;
            // By grapheme cluster, as ratatui paints: "⚠️" is 2 cells, not 1.
            for (i, g) in line.grapheme_indices(true) {
                let cw = crate::wrap::grapheme_width(g);
                if w + cw > width && w > 0 {
                    rows.push(std::mem::take(&mut row));
                    w = 0;
                }
                if (offset + i..offset + i + g.len()).contains(&self.cursor) {
                    pos = (rows.len(), w);
                }
                row.push_str(g);
                w += cw;
            }
            if offset + line.len() == self.cursor {
                pos = if w >= width {
                    rows.push(std::mem::take(&mut row));
                    (rows.len(), 0)
                } else {
                    (rows.len(), w)
                };
            }
            rows.push(row);
            offset += line.len() + 1;
        }
        (rows, pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(s: &str) -> Editor {
        Editor::from(s)
    }

    #[test]
    fn typing_in_the_middle_inserts_at_the_cursor() {
        let mut e = ed("ac");
        e.left();
        e.insert_char('b');
        assert_eq!(e, "abc");
        assert_eq!(e.cursor(), 2);
    }

    #[test]
    fn backspace_and_delete_remove_one_char_around_the_cursor_even_for_cjk() {
        let mut e = ed("日本語");
        e.left();
        e.backspace();
        assert_eq!(e, "日語");
        e.delete();
        assert_eq!(e, "日");
        e.delete();
        assert_eq!(e, "日", "delete at the end is a no-op");
        e.home();
        e.backspace();
        assert_eq!(e, "日", "backspace at the start is a no-op");
    }

    #[test]
    fn left_right_stop_at_the_ends() {
        let mut e = ed("ab");
        e.right();
        assert_eq!(e.cursor(), 2);
        e.left();
        e.left();
        e.left();
        assert_eq!(e.cursor(), 0);
    }

    #[test]
    fn home_end_and_kills_work_on_the_current_line_only() {
        let mut e = ed("first\nsecond line");
        e.home();
        assert_eq!(e.cursor(), 6, "Home goes to the start of the second line");
        e.right();
        e.kill_to_end();
        assert_eq!(e, "first\ns");
        e.kill_to_start();
        assert_eq!(e, "first\n");
        e.end();
        assert_eq!(e.cursor(), 6);
    }

    #[test]
    fn ctrl_w_deletes_the_previous_word_and_trailing_spaces() {
        let mut e = ed("hello big  world  ");
        e.delete_word_back();
        assert_eq!(e, "hello big  ");
        e.delete_word_back();
        assert_eq!(e, "hello ");
    }

    #[test]
    fn word_keys_follow_unicode_words_and_japanese_script_runs() {
        let mut e = ed("日本語のテキストを書く");
        e.delete_word_back();
        assert_eq!(e, "日本語のテキストを書", "a lone hiragana is its own word");
        e.delete_word_back();
        assert_eq!(e, "日本語のテキストを");
        e.delete_word_back();
        assert_eq!(e, "日本語のテキスト");
        e.delete_word_back();
        assert_eq!(e, "日本語の");
        e.word_left();
        assert_eq!(e.cursor(), "日本語".len());
        e.word_left();
        assert_eq!(e.cursor(), 0);
        e.word_right();
        assert_eq!(e.cursor(), "日本語".len());
        let mut e = ed("foo.bar(baz)、  ");
        e.delete_word_back();
        assert_eq!(e, "foo.bar(", "punctuation and spaces go with the word");
        e.word_left();
        assert_eq!(e.cursor(), 0, "UAX #29 keeps foo.bar as one word");
        e.word_right();
        e.word_right();
        assert_eq!(e.cursor(), e.len(), "past the last word: the end");
    }

    #[test]
    fn up_down_keep_the_display_column_across_cjk_lines() {
        let mut e = ed("日本語テキスト\nabcdef");
        e.left();
        e.left();
        assert_eq!(e.column(), 4);
        assert!(e.up());
        assert_eq!(&e[..e.cursor()], "日本", "column 4 = two wide chars");
        assert!(!e.up(), "already on the first line");
        assert!(e.down());
        assert_eq!(e.cursor(), "日本語テキスト\nabcd".len());
        assert!(!e.down(), "already on the last line");
    }

    #[test]
    fn pasted_text_is_inserted_at_the_cursor_with_control_characters_dropped() {
        let mut e = ed("ab");
        e.left();
        e.insert_str("1\r\n2\t\x1b[31m3\r4");
        assert_eq!(e, "a1\n2    [31m3\n4b");
        assert_eq!(&e[e.cursor()..], "b");
        e.insert_char('\x07');
        assert_eq!(
            e, "a1\n2    [31m3\n4b",
            "a typed control character is ignored"
        );
    }

    #[test]
    fn the_at_token_before_the_cursor_is_found_only_at_a_word_start() {
        assert_eq!(ed("see @src/ma").at_token(), Some((4, "src/ma")));
        assert_eq!(ed("@").at_token(), Some((0, "")));
        assert_eq!(ed("mail@x").at_token(), None);
        assert_eq!(ed("@a b").at_token(), None);
        let mut e = ed("x @sr y");
        e.left();
        e.left();
        assert_eq!(e.at_token(), Some((2, "sr")));
        e.replace_before_cursor(2, "@src/main.rs ");
        assert_eq!(e, "x @src/main.rs  y");
        assert_eq!(&e[e.cursor()..], " y");
    }

    #[test]
    fn layout_wraps_by_display_width_and_places_the_cursor() {
        let e = ed("ab日本\nx");
        let (rows, pos) = e.layout(4);
        assert_eq!(rows, vec!["ab日", "本", "x"]);
        assert_eq!(pos, (2, 1), "cursor after the x");
        let mut e = ed("abcd");
        assert_eq!(e.layout(4), (vec!["abcd".into(), String::new()], (1, 0)));
        e.left();
        assert_eq!(e.layout(4), (vec!["abcd".into()], (0, 3)));
    }

    #[test]
    fn layout_of_empty_text_is_one_empty_row() {
        assert_eq!(Editor::default().layout(10), (vec![String::new()], (0, 0)));
    }
}
