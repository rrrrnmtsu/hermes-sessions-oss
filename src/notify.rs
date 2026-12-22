//! Desktop notifications for the input box: a reply that needs an answer or
//! finished while the user looked elsewhere. macOS `osascript` gets the text
//! as `on run argv` items, so nothing typed or received is ever parsed as
//! AppleScript; without it (or when it fails) the terminal bell rings.
use crate::sanitize::sanitize_for_display;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const OSASCRIPT: &str = "/usr/bin/osascript";
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TITLE_CHARS: usize = 60;
const MAX_BODY_CHARS: usize = 120;

/// One notification: short labels only, never transcript text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
}

fn clip(text: &str, max: usize) -> String {
    let flat = sanitize_for_display(text).replace(['\n', '\r', '\t'], " ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut s: String = flat.chars().take(max - 1).collect();
        s.push('…');
        s
    }
}

impl Notification {
    pub fn new(title: &str, body: &str) -> Self {
        Self {
            title: clip(title, MAX_TITLE_CHARS),
            body: clip(body, MAX_BODY_CHARS),
        }
    }
}

/// `osascript` arguments: a fixed script, then title and body as data.
pub fn notify_argv(title: &str, body: &str) -> Vec<String> {
    [
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        title,
        body,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Runs `program args` with no stdio and waits at most `timeout`; a process
/// still running then is killed and reaped. True only for a clean exit.
pub fn run_bounded(program: &str, args: &[String], timeout: Duration) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn bell() {
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x07");
    let _ = out.flush();
}

/// Shows `n`: as OSC 9 on a terminal that turns it into a desktop
/// notification (see [`crate::term_signal::notify_route`]), else through
/// [`send`].
pub fn deliver(n: Notification) {
    use crate::term_signal::{NotifyRoute, notify_route, osc9_bytes, process_env};
    static ROUTE: std::sync::OnceLock<NotifyRoute> = std::sync::OnceLock::new();
    let route = *ROUTE.get_or_init(|| notify_route(process_env));
    match osc9_bytes(route, &n.title, &n.body) {
        Some(seq) => {
            let mut out = std::io::stdout();
            let _ = out.write_all(seq.as_bytes());
            let _ = out.flush();
        }
        None => send(n),
    }
}

/// Shows `n` without blocking the UI loop.
pub fn send(n: Notification) {
    if !Path::new(OSASCRIPT).exists() {
        bell();
        return;
    }
    std::thread::spawn(move || {
        if !run_bounded(OSASCRIPT, &notify_argv(&n.title, &n.body), NOTIFY_TIMEOUT) {
            bell();
        }
    });
}

// ------------------------------------------------------------ r12-attn

/// Longest hook argument, in characters.
const MAX_HOOK_ARG_CHARS: usize = 256;
/// Most configured hook argv items (program included).
const MAX_HOOK_ARGS: usize = 16;
/// A hook still running then is killed and reaped.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(5);
/// Hooks running at once at most; further events are dropped, never queued.
const MAX_HOOKS_RUNNING: usize = 4;

/// Config `notify_hook`: a JSON array of strings — an absolute program and
/// fixed arguments, run without a shell. Absent or null turns it off. Any
/// other shape, a relative program, a control character or an over-long
/// item is rejected (never repaired).
pub fn parse_hook(v: Option<&serde_json::Value>) -> Result<Option<Vec<String>>, String> {
    let bad = |why: &str| Err(format!("config の notify_hook を使いません: {why}"));
    let items = match v {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(serde_json::Value::Array(items)) => items,
        Some(_) => return bad("文字列の配列 [\"/絶対パス\", 引数…] で書いてください"),
    };
    if items.is_empty() || items.len() > MAX_HOOK_ARGS {
        return bad("1〜16 個の要素にしてください");
    }
    let mut argv = Vec::with_capacity(items.len());
    for item in items {
        let Some(s) = item.as_str() else {
            return bad("要素はすべて文字列にしてください");
        };
        if s.chars().any(char::is_control) || s.chars().count() > MAX_HOOK_ARG_CHARS {
            return bad("制御文字や 256 文字を超える要素は使えません");
        }
        argv.push(s.to_string());
    }
    if !argv[0].starts_with('/') {
        return bad("最初の要素はプログラムの絶対パスにしてください");
    }
    Ok(Some(argv))
}

/// The hook's argv for one event: the configured items, then the event
/// name and the exact owner's ids (`-` for a session not created yet).
/// Never message text. An id with a control character is not passed on.
pub fn hook_argv(
    hook: &[String],
    event: &str,
    connection_id: &str,
    profile: &str,
    session_id: Option<&str>,
) -> Option<Vec<String>> {
    let ids = [connection_id, profile, session_id.unwrap_or("-")];
    if ids
        .iter()
        .any(|s| s.is_empty() || s.chars().any(char::is_control) || s.len() > 256)
    {
        return None;
    }
    let mut argv = hook.to_vec();
    argv.push(event.to_string());
    argv.extend(ids.iter().map(|s| s.to_string()));
    Some(argv)
}

/// Runs a hook argv off the UI thread, bounded by [`HOOK_TIMEOUT`], no
/// stdio, no shell. At most [`MAX_HOOKS_RUNNING`] at once.
pub fn run_hook(argv: Vec<String>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RUNNING: AtomicUsize = AtomicUsize::new(0);
    let Some((program, args)) = argv.split_first() else {
        return;
    };
    if !program.starts_with('/') {
        return;
    }
    if RUNNING.fetch_add(1, Ordering::SeqCst) >= MAX_HOOKS_RUNNING {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
        return;
    }
    let (program, args) = (program.clone(), args.to_vec());
    std::thread::spawn(move || {
        let _ = run_bounded(&program, &args, HOOK_TIMEOUT);
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    });
}

/// One notification for a burst: a single item as `what · place`, several
/// as `要対応 N件: 承認待ち 1 · 応答完了 2` (most urgent first).
pub fn coalesced_body(items: &[(u8, String, String)]) -> String {
    match items {
        [] => String::new(),
        [(_, what, place)] => format!("{what} · {place}"),
        _ => {
            let mut counts: Vec<(u8, &str, usize)> = Vec::new();
            for (prio, what, _) in items {
                match counts.iter_mut().find(|(_, w, _)| w == what) {
                    Some(c) => c.2 += 1,
                    None => counts.push((*prio, what, 1)),
                }
            }
            counts.sort_by_key(|(p, _, _)| *p);
            let parts: Vec<String> = counts.iter().map(|(_, w, n)| format!("{w} {n}")).collect();
            format!("要対応 {}件: {}", items.len(), parts.join(" · "))
        }
    }
}
