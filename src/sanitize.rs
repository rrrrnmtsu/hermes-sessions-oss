//! Terminal-control defense for text that originates outside our own
//! process (session titles, cwd, connection/profile labels, bridge error
//! messages, preview content) before it is ever handed to a ratatui
//! widget. Strips CSI/OSC escape sequences plus raw C0/C1 control bytes.
//!
//! This is purely a *display* transform. The raw, unsanitized strings
//! (`OwnerKey`'s `connection_id`/`profile`/`id`, and anything built into a
//! bridge request) must never be run through this — doing so would make
//! identity comparisons and request payloads silently diverge from what the
//! backend actually has on record.

/// Strips CSI/OSC escape sequences and C0/C1 control characters, keeping
/// `\n` and `\t` since they carry no cursor/clipboard/mode-change risk on
/// their own. Operates on `char`s, so it never splits a multi-byte UTF-8
/// sequence (safe for Japanese and other non-ASCII text).
pub fn sanitize_for_display(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => consume_escape_sequence(&mut chars),
            '\n' | '\t' => out.push(c),
            c if (c as u32) < 0x20 => { /* other C0 controls: dropped */ }
            c if (0x7f..=0x9f).contains(&(c as u32)) => { /* DEL + C1 controls: dropped */ }
            c => out.push(c),
        }
    }
    out
}

/// Consumes one escape sequence after an already-consumed ESC (`\x1b`):
/// CSI (`ESC [ ... final-byte`), OSC (`ESC ] ... BEL` or `ESC ] ... ESC \`),
/// or — as a safe fallback for any other escape form — exactly one more
/// character, so an unrecognized sequence still can't leave a bare ESC in
/// the output.
fn consume_escape_sequence(chars: &mut std::iter::Peekable<impl Iterator<Item = char>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            chars.next();
            let mut prev_was_esc = false;
            for c in chars.by_ref() {
                if c == '\u{07}' {
                    break;
                }
                if prev_was_esc && c == '\\' {
                    break;
                }
                prev_was_esc = c == '\u{1b}';
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_trailing_escape_does_not_panic_or_loop_forever() {
        assert_eq!(sanitize_for_display("tail\u{1b}"), "tail");
    }
}
