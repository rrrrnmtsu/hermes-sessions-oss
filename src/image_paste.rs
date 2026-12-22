//! Ctrl-V in the input box: the macOS clipboard image as PNG bytes.
//!
//! Local Mac only, argv only, bounded: `pngpaste -` when it is installed at a
//! fixed path, else `osascript` asking for the clipboard as `«class PNGf»`
//! (printed as `«data PNGf<hex>»` on stdout). No temp file is written. Each
//! child has a deadline and is killed past it; output beyond the size cap is
//! refused rather than buffered.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Largest image the box attaches.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Images per message.
pub const MAX_IMAGES: usize = 4;
const DEADLINE: Duration = Duration::from_secs(5);
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const PNGPASTE_PATHS: [&str; 2] = ["/opt/homebrew/bin/pngpaste", "/usr/local/bin/pngpaste"];

pub fn is_png(data: &[u8]) -> bool {
    data.starts_with(PNG_MAGIC)
}

/// Reads the clipboard image. Errors are short Japanese messages for the
/// status line.
pub fn read_clipboard_png() -> Result<Vec<u8>, String> {
    if !cfg!(target_os = "macos") {
        return Err("画像の貼り付けは macOS でだけ使える".into());
    }
    if let Some(path) = PNGPASTE_PATHS
        .iter()
        .find(|p| std::path::Path::new(p).is_file())
        && let Ok(data) = run_bounded(&[path, "-"], MAX_IMAGE_BYTES + 1)
        && is_png(&data)
    {
        return Ok(data);
    }
    let out = run_bounded(
        &["/usr/bin/osascript", "-e", "the clipboard as «class PNGf»"],
        MAX_IMAGE_BYTES * 2 + 64,
    )
    .map_err(|_| "クリップボードに画像がない".to_string())?;
    parse_osascript_png(&String::from_utf8_lossy(&out))
        .ok_or_else(|| "クリップボードに画像がない".to_string())
}

/// `«data PNGf89504E47...»` → bytes.
pub fn parse_osascript_png(out: &str) -> Option<Vec<u8>> {
    let hex = out.trim().strip_prefix("«data PNGf")?.strip_suffix('»')?;
    if hex.len() % 2 != 0 {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    bytes.filter(|b| is_png(b))
}

/// Runs `argv` with no stdin and a deadline; stdout is read up to `cap`
/// bytes (more is an error). Exit status must be success.
fn run_bounded(argv: &[&str], cap: usize) -> Result<Vec<u8>, String> {
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stdout).take(cap as u64 + 1).read_to_end(&mut buf);
        buf
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() > DEADLINE => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let buf = reader.join().map_err(|_| "reader failed")?;
    if !status.success() {
        return Err(format!("exit {status}"));
    }
    if buf.len() > cap {
        return Err("too large".into());
    }
    Ok(buf)
}

/// Standard base64 with padding.
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn osascript_png_output_is_decoded_and_anything_else_refused() {
        assert_eq!(
            parse_osascript_png("«data PNGf89504E470D0A1A0A00»\n"),
            Some(b"\x89PNG\r\n\x1a\n\x00".to_vec())
        );
        assert_eq!(parse_osascript_png("«data PNGf89504E470D0A1A0A0»"), None);
        assert_eq!(parse_osascript_png("«data TIFF4D4D»"), None);
        assert_eq!(parse_osascript_png("«data PNGf4142»"), None, "not a PNG");
        assert_eq!(parse_osascript_png(""), None);
    }
}
