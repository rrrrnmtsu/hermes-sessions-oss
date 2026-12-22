//! Ctrl-X Ctrl-E: edit the input box's draft in `$VISUAL` / `$EDITOR`.
//!
//! The command is split into argv words on whitespace and run directly,
//! never through a shell; a value with shell syntax in it is refused rather
//! than half-interpreted. The draft goes to a 0600 file inside a fresh 0700
//! directory, both removed afterwards whatever the editor did. The terminal
//! suspend/restore lives in the caller (`cli.rs`), which owns the screen.

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The editor is interactive, so the bound is generous; past it the editor
/// is killed and the edit reported as failed (the box keeps its draft).
pub const EDITOR_TIMEOUT: Duration = Duration::from_secs(4 * 3600);
/// What is read back at most; the 32000-char prompt limit is checked later.
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
const SHELL_SYNTAX: &[char] = &[
    '|', '&', ';', '<', '>', '(', ')', '$', '`', '\\', '"', '\'', '*', '?', '[', ']', '{', '}',
    '!', '#', '~',
];

/// argv for `$VISUAL`, else `$EDITOR` (blank values are skipped).
pub fn editor_argv(visual: Option<&str>, editor: Option<&str>) -> Result<Vec<String>, String> {
    let value = [visual, editor]
        .into_iter()
        .flatten()
        .find(|v| !v.trim().is_empty())
        .ok_or_else(|| "$VISUAL も $EDITOR も設定されていない".to_string())?;
    if value
        .chars()
        .any(|c| SHELL_SYNTAX.contains(&c) || (c.is_control() && c != ' '))
    {
        return Err("$VISUAL/$EDITOR にシェル記号がある: コマンドと引数だけにして".into());
    }
    Ok(value.split_whitespace().map(str::to_string).collect())
}

/// argv from the process environment.
pub fn editor_argv_from_env() -> Result<Vec<String>, String> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    editor_argv(visual.as_deref(), editor.as_deref())
}

fn private_dir() -> Result<PathBuf, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "hermes-sessions-edit-{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("一時ディレクトリを作れなかった: {e}"))?;
    Ok(dir)
}

/// Runs `argv` on a temp file holding `text` and returns the edited text
/// (one trailing newline dropped, as editors add one). Blocks until the
/// editor exits; the caller has handed it the terminal.
pub fn run_editor(argv: &[String], text: &str) -> Result<String, String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("エディタが指定されていない".into());
    };
    let dir = private_dir()?;
    let file = dir.join("draft.md");
    let result = edit_file(program, args, &file, text);
    let _ = std::fs::remove_file(&file);
    let _ = std::fs::remove_dir(&dir);
    result
}

fn edit_file(program: &str, args: &[String], file: &Path, text: &str) -> Result<String, String> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("一時ファイルに書けなかった: {e}"))?;
    let mut child = Command::new(program)
        .args(args)
        .arg(file)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("エディタを起動できなかった: {e}"))?;
    let deadline = Instant::now() + EDITOR_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("エディタが時間内に終わらなかった".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("エディタの終了を待てなかった: {e}")),
        }
    };
    if !status.success() {
        return Err(match status.code() {
            Some(code) => format!("エディタが終了コード {code} で終わった (入力欄はそのまま)"),
            None => "エディタがシグナルで終わった (入力欄はそのまま)".into(),
        });
    }
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .and_then(|f| f.take(MAX_READ_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("編集結果を読めなかった: {e}"))?;
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Err("編集結果が大きすぎる (4 MB まで)".into());
    }
    let mut out = String::from_utf8(bytes).map_err(|_| "編集結果が UTF-8 ではない".to_string())?;
    if out.ends_with('\n') {
        out.pop();
        if out.ends_with('\r') {
            out.pop();
        }
    }
    Ok(out)
}
