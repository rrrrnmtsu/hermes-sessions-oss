//! One-shot JSON-over-stdio protocol to the Python bridge.
//!
//! Per SPEC.md: one JSON request on stdin, stdin closed, one JSON response
//! read from stdout. stderr is diagnostic-only and never parsed as data.
//! [`send_request`] is the bounded synchronous core; [`BridgeClient`] runs
//! independent inventory, latest-preview, and FIFO-action workers so the
//! render loop never blocks, preserving caller generations and owner keys.

use crate::model::OwnerKey;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct BridgeCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Env var honored for a bridge path override, per SPEC.md "Build independent
/// of bridge file existence".
pub const BRIDGE_PATH_ENV: &str = "HERMES_SESSIONS_BRIDGE";

/// Env var honored *before* config.json's `python` field or the `python3`
/// default. Parent's managed-runtime launcher (`scripts/launch.py`) sets
/// this explicitly so the bridge always runs under the same interpreter
/// that was used to create/verify fixtures (e.g. managed Python 3.14 /
/// SQLite 3.53, not system Python 3.9 / SQLite 3.51, which cannot reopen a
/// closed-WAL fixture in mode=ro). See docs/integration-notes.md.
pub const PYTHON_OVERRIDE_ENV: &str = "HERMES_SESSIONS_PYTHON";

/// Resolves the bridge command: `$HERMES_SESSIONS_BRIDGE` if set, otherwise
/// `bridge/main.py` next to the compiled binary's source tree.
pub fn resolve_command(python_exe: &str) -> BridgeCommand {
    let bridge_path = std::env::var(BRIDGE_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|_| default_bridge_path());
    BridgeCommand {
        program: python_exe.to_string(),
        args: vec![bridge_path.to_string_lossy().to_string()],
    }
}

fn default_bridge_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("bridge/main.py")
}

#[derive(Debug)]
pub enum BridgeError {
    /// The subprocess could not even be spawned (bad path, permissions, ...).
    Spawn(String),
    /// No response within the bounded timeout; the child was killed.
    Timeout,
    /// stdout was not valid JSON, or lacked a boolean `ok` field.
    Protocol(String),
    /// The bridge responded with `{"ok":false,"error":"..."}`.
    Application(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::Spawn(msg) => write!(f, "could not start bridge: {msg}"),
            BridgeError::Timeout => write!(f, "bridge request timed out"),
            BridgeError::Protocol(msg) => write!(f, "bridge protocol error: {msg}"),
            BridgeError::Application(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for BridgeError {}

/// Hard caps on what we will ever buffer, so a runaway or malicious bridge
/// process cannot force unbounded memory growth. `MAX_REQUEST_BYTES` is
/// checked *before* anything is spawned. stdout is the data channel (a real
/// response is at most a few hundred KB; 4 MiB is generous headroom) so
/// exceeding it is a hard protocol error. stderr is diagnostic-only, so it
/// gets a smaller capture cap but is *always* fully drained regardless of
/// the cap — see [`spawn_bounded_reader`].
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const REAP_GRACE: Duration = Duration::from_millis(500);

/// Why the wait loop in [`send_request`] stopped.
enum StopReason {
    /// The non-reaping observer confirmed the child exited on its own,
    /// within the deadline, before stdout was ever found to be oversized.
    ExitedCleanly,
    /// Stdout exceeded [`MAX_STDOUT_BYTES`].
    Truncated,
    /// Nothing observed within `timeout`.
    TimedOut,
    /// An async read was superseded or its lane shut down. Cleanup still
    /// happens while this request exclusively owns its unreaped child.
    Cancelled,
    /// The non-reaping exit observer itself failed (unsupported platform
    /// or an unexpected syscall error) — we have no positive confirmation
    /// of the child's wait-state, so group cleanup is not attempted; see
    /// [`has_exited_without_reaping`].
    ObserveUnavailable(BridgeError),
}

/// Sends one request and waits for one response, bounded by `timeout`.
/// Never panics on malformed output or a hung child; both are errors.
///
/// # Fencing invariant (why this is safe without a racy external PID kill)
///
/// `std::process::Child::try_wait` reaps the child on Unix as soon as it
/// returns `Some` — it is *not* a safe non-consuming peek, despite reading
/// that way at a glance. Reaping is exactly what makes a pid eligible for
/// OS reuse, so calling `try_wait` and *then* signalling a separately-saved
/// numeric pid (as an earlier version of this function did) is a genuine
/// race: between the reap and the signal, the pid could already have been
/// recycled onto an unrelated process.
///
/// This function never calls `try_wait`. Instead [`has_exited_without_reaping`]
/// uses `waitid(..., WEXITED | WNOHANG | WNOWAIT)` to *peek* at whether the
/// child has exited without consuming it — `WNOWAIT` leaves it as a
/// reapable zombie. Only `Child::wait()`, called exactly once at the very
/// end of this function, actually reaps. Because nothing else observes or
/// reaps this pid concurrently, it is guaranteed to still refer to our
/// child (or its not-yet-collected zombie) at every point where we signal
/// it — there is no window for OS reuse.
///
/// The child is also placed in its own process group (`process_group(0)`)
/// at spawn time. A descendant it forks (e.g. a backgrounded job in a
/// shell script) normally inherits that group and, critically, may also
/// inherit the write end of our stdout/stderr pipes without ever closing
/// its copy — in that case reading alone would never see a real EOF, no
/// matter how long we wait. Signalling the *group* (not just the single
/// child pid) while the leader is still confirmed-unreaped terminates any
/// such descendant too, releasing its copy of the pipe. If the observer
/// cannot confirm that unreaped state (platform without `waitid` support,
/// or an unexpected error), we do not attempt the group signal — only the
/// single owned `Child` is killed via `Child::kill()`, which is always
/// safe because it operates on our live handle, never a saved raw pid.
pub fn send_request(
    cmd: &BridgeCommand,
    request: &Value,
    timeout: Duration,
) -> Result<Value, BridgeError> {
    send_request_controlled(cmd, request, timeout, &AtomicBool::new(false))
}

/// Cancellation is internal to read lanes: its error is never published as
/// a UI outcome. Only this request thread may signal/reap its owned child;
/// submitters communicate through a flag, never a saved PID.
fn send_request_controlled(
    cmd: &BridgeCommand,
    request: &Value,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<Value, BridgeError> {
    let deadline = Instant::now() + timeout;

    if cancelled.load(Ordering::Acquire) {
        return Err(BridgeError::Protocol("bridge read cancelled".into()));
    }

    // Bounded *before* spawning anything: an oversized payload must never
    // cause us to launch a process at all.
    let payload = serde_json::to_vec(request).map_err(|e| BridgeError::Protocol(e.to_string()))?;
    if payload.len() > MAX_REQUEST_BYTES {
        return Err(BridgeError::Protocol(format!(
            "request payload of {} bytes exceeds the {MAX_REQUEST_BYTES}-byte bound",
            payload.len()
        )));
    }

    let mut command = Command::new(&cmd.program);
    command
        .args(&cmd.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut command);

    let mut child = command
        .spawn()
        .map_err(|e| BridgeError::Spawn(e.to_string()))?;
    let pid = child.id();

    let stdin = child.stdin.take().expect("piped stdin");
    // Writing happens on its own thread: a child that never reads stdin
    // (see the "hung input" regression test) would otherwise block
    // `write_all` on the controlling thread for as long as the pipe buffer
    // takes to fill, which is not bounded by `timeout` at all. The handle
    // is joined in the cleanup phase below on every path.
    let writer_handle = thread::spawn(move || {
        let mut stdin = stdin;
        let _ = stdin.write_all(&payload);
    });

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stdout_reader = spawn_bounded_reader(stdout, MAX_STDOUT_BYTES, true);
    let stderr_reader = spawn_bounded_reader(stderr, MAX_STDERR_BYTES, false);

    let mut stdout_outcome: Option<ReaderOutcome> = None;
    let stop_reason = loop {
        if stdout_outcome.is_none()
            && let Ok(outcome) = stdout_reader.rx.try_recv()
        {
            let was_truncated = outcome.truncated;
            stdout_outcome = Some(outcome);
            if was_truncated {
                break StopReason::Truncated;
            }
        }

        match has_exited_without_reaping(pid) {
            Ok(exited) => {
                if cancelled.load(Ordering::Acquire) {
                    break StopReason::Cancelled;
                }
                if exited {
                    break StopReason::ExitedCleanly;
                }
                if Instant::now() >= deadline {
                    break StopReason::TimedOut;
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(e) => break StopReason::ObserveUnavailable(e),
        }
    };

    // From here on, every path signals, reaps, and drains/joins every
    // spawned thread — no path is allowed to abandon a resource.
    let group_kill_safe = !matches!(stop_reason, StopReason::ObserveUnavailable(_));

    if group_kill_safe {
        kill_process_group(pid);
    }
    // Always-safe fallback/no-op: operates on our live, not-yet-reaped
    // `Child` handle directly, so it carries none of the saved-pid race
    // described above. A no-op if the group signal above already did it,
    // or if the child had already exited on its own.
    let _ = child.kill();
    if group_kill_safe {
        // A group signal can race a member's fork: the new descendant may
        // join the group just after that signal's membership snapshot. Keep
        // the leader unreaped while observing its exit and re-signalling the
        // group until the inherited pipes close. In particular, signal once
        // *after* confirming the leader exited, when it cannot fork again.
        // Never extend this cleanup to a saved PID after Child::wait().
        let cleanup_deadline = Instant::now() + REAP_GRACE;
        // If observation becomes unavailable, fall back to the owned Child
        // handle only; no further raw process-group signals are attempted.
        while let Ok(exited) = has_exited_without_reaping(pid) {
            kill_process_group(pid);
            if exited
                && writer_handle.is_finished()
                && stdout_reader.handle.is_finished()
                && stderr_reader.handle.is_finished()
            {
                break;
            }
            if Instant::now() >= cleanup_deadline {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
    let exit_status = child.wait();

    let stdout_outcome = match stdout_outcome {
        Some(outcome) => {
            let _ = stdout_reader.handle.join();
            outcome
        }
        None => stdout_reader.finish(REAP_GRACE),
    };
    // stderr is diagnostic-only; we never fail the request on its account.
    let _ = stderr_reader.finish(REAP_GRACE);
    let _ = writer_handle.join();

    match stop_reason {
        StopReason::Truncated => Err(BridgeError::Protocol(format!(
            "bridge stdout exceeded {MAX_STDOUT_BYTES} bytes"
        ))),
        StopReason::TimedOut => Err(BridgeError::Timeout),
        StopReason::Cancelled => Err(BridgeError::Protocol("bridge read cancelled".into())),
        StopReason::ObserveUnavailable(e) => Err(e),
        StopReason::ExitedCleanly => {
            if stdout_outcome.truncated {
                return Err(BridgeError::Protocol(format!(
                    "bridge stdout exceeded {MAX_STDOUT_BYTES} bytes"
                )));
            }
            let status = exit_status.map_err(|e| {
                BridgeError::Protocol(format!("could not reap bridge process: {e}"))
            })?;
            parse_response(stdout_outcome.bytes, status)
        }
    }
}

/// Peeks whether the child has exited, *without reaping it*: the pid stays
/// valid/fenced until the caller explicitly reaps it via `Child::wait()`.
/// `Ok(true)` = exited but still unreaped (safe to signal the whole group);
/// `Ok(false)` = still running; `Err` = could not determine (unsupported
/// platform or unexpected syscall failure) — callers must not assume group
/// cleanup is safe in that case. See the fencing note on [`send_request`].
#[cfg(unix)]
fn has_exited_without_reaping(pid: u32) -> Result<bool, BridgeError> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let rpid = Pid::from_raw(pid as i32).ok_or_else(|| {
        BridgeError::Protocol("could not observe child exit: invalid pid".to_string())
    })?;
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match waitid(WaitId::Pid(rpid), options) {
        Ok(Some(_status)) => Ok(true),
        Ok(None) => Ok(false),
        Err(e) => Err(BridgeError::Protocol(format!(
            "could not observe child exit status without reaping it: {e}"
        ))),
    }
}

#[cfg(not(unix))]
fn has_exited_without_reaping(_pid: u32) -> Result<bool, BridgeError> {
    Err(BridgeError::Protocol(
        "non-reaping exit observation is not supported on this platform".to_string(),
    ))
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

/// Signals the child's entire process group (not just the single pid), so
/// descendants that inherited our pipes die too. Only called while the
/// group leader is confirmed still-unreaped (see the fencing note on
/// [`send_request`]), which is what makes using the raw pid here safe.
#[cfg(unix)]
fn kill_process_group(pid: u32) {
    use rustix::process::{Pid, Signal, kill_process_group as rustix_kill_process_group};
    if let Some(rpid) = Pid::from_raw(pid as i32) {
        let _ = rustix_kill_process_group(rpid, Signal::KILL);
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

struct ReaderOutcome {
    bytes: Vec<u8>,
    truncated: bool,
}

/// A reader thread's receiving end plus its join handle, so the thread can
/// always be explicitly finished rather than abandoned.
struct Reader {
    rx: mpsc::Receiver<ReaderOutcome>,
    handle: thread::JoinHandle<()>,
}

impl Reader {
    /// Waits up to `grace` for the outcome (cheap/immediate if the thread
    /// already finished and disconnected the channel), then joins the
    /// thread so it is never left running past this call. Only meaningful
    /// to call after the child — and any descendant holding the pipe open —
    /// has already been signalled, so a genuinely blocked `read()` is
    /// guaranteed to unblock promptly rather than exhaust the grace period.
    fn finish(self, grace: Duration) -> ReaderOutcome {
        let outcome = self.rx.recv_timeout(grace).unwrap_or(ReaderOutcome {
            bytes: Vec::new(),
            truncated: false,
        });
        let _ = self.handle.join();
        outcome
    }
}

/// Reads `source` on a dedicated thread into a buffer capped at `cap`
/// bytes. If `stop_at_cap` is true (stdout: a protocol violation worth
/// failing fast on), the thread stops as soon as the cap is exceeded and
/// reports `truncated`. If false (stderr: diagnostic-only), it keeps
/// reading and discarding past the cap until real EOF/error, so a chatty
/// child is never backpressured into blocking on its stderr writes — which
/// is what let stderr flooding stall stdout in the original sequential
/// implementation.
fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut source: R,
    cap: usize,
    stop_at_cap: bool,
) -> Reader {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut truncated = false;
        loop {
            match source.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() < cap {
                        let take = (cap - buf.len()).min(n);
                        buf.extend_from_slice(&chunk[..take]);
                        if take < n {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                    if truncated && stop_at_cap {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(ReaderOutcome {
            bytes: buf,
            truncated,
        });
    });
    Reader { rx, handle }
}

fn parse_response(out: Vec<u8>, status: ExitStatus) -> Result<Value, BridgeError> {
    let text = String::from_utf8_lossy(&out);
    let value: Value = serde_json::from_str(text.trim())
        .map_err(|e| BridgeError::Protocol(format!("invalid JSON from bridge: {e}")))?;
    let ok = value
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| BridgeError::Protocol("response missing boolean 'ok' field".to_string()))?;
    if !ok {
        // Nonzero exit alongside ok:false is expected per SPEC.md ("Nonzero
        // exit on failure is fine, UI must read error JSON"); surface the
        // bridge's own safe message rather than a generic status error.
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("bridge reported failure")
            .to_string();
        return Err(BridgeError::Application(message));
    }
    if !status.success() {
        // ok:true from a process that exited non-zero is an inconsistent,
        // untrustworthy response — do not treat it as success just because
        // the JSON looked fine.
        return Err(BridgeError::Protocol(format!(
            "bridge exited with status {status} despite a successful ok:true response; not trusted"
        )));
    }
    Ok(value)
}

// --- Request builders -----------------------------------------------------

fn with_config(mut value: serde_json::Map<String, Value>, config_path: Option<&str>) -> Value {
    if let Some(path) = config_path {
        value.insert("config_path".to_string(), Value::String(path.to_string()));
    }
    Value::Object(value)
}

fn owner_fields(owner: &OwnerKey) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "connection_id".to_string(),
        Value::String(owner.connection_id.clone()),
    );
    map.insert("profile".to_string(), Value::String(owner.profile.clone()));
    map.insert("id".to_string(), Value::String(owner.id.clone()));
    map
}

pub fn inventory_request(
    view: &str,
    limit: u32,
    offset: u64,
    cached: bool,
    config_path: Option<&str>,
) -> Value {
    inventory_search_request(view, limit, offset, cached, config_path, "")
}

pub fn inventory_search_request(
    view: &str,
    limit: u32,
    offset: u64,
    cached: bool,
    config_path: Option<&str>,
    query: &str,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("op".to_string(), Value::String("inventory".to_string()));
    map.insert("view".to_string(), Value::String(view.to_string()));
    map.insert("limit".to_string(), Value::from(limit));
    map.insert("offset".to_string(), Value::from(offset));
    map.insert("cached".to_string(), Value::Bool(cached));
    if !query.is_empty() {
        map.insert("query".to_string(), Value::String(query.to_string()));
    }
    with_config(map, config_path)
}

pub fn preview_request(owner: &OwnerKey, config_path: Option<&str>) -> Value {
    let mut map = owner_fields(owner);
    map.insert("op".to_string(), Value::String("preview".to_string()));
    with_config(map, config_path)
}

pub fn pin_request(owner: &OwnerKey, pinned: bool, config_path: Option<&str>) -> Value {
    let mut map = owner_fields(owner);
    map.insert("op".to_string(), Value::String("pin".to_string()));
    map.insert("pinned".to_string(), Value::Bool(pinned));
    with_config(map, config_path)
}

pub fn rename_request(owner: &OwnerKey, title: &str, config_path: Option<&str>) -> Value {
    let mut map = owner_fields(owner);
    map.insert("op".to_string(), Value::String("rename".to_string()));
    map.insert("title".to_string(), Value::String(title.to_string()));
    with_config(map, config_path)
}

pub fn open_request(owner: &OwnerKey, config_path: Option<&str>) -> Value {
    let mut map = owner_fields(owner);
    map.insert("op".to_string(), Value::String("open".to_string()));
    with_config(map, config_path)
}

/// `python_override` carries forward an explicit `$HERMES_SESSIONS_PYTHON`
/// (see [`PYTHON_OVERRIDE_ENV`]) so that when the bridge opens a new herdr
/// tab for the reopened native binary, it has what it needs to set the same
/// override in that tab's environment (e.g. `herdr tab create --env
/// HERMES_SESSIONS_PYTHON=...`) instead of the new process falling back to
/// config/default and potentially resolving a different, incompatible
/// interpreter. This is an additive field beyond SPEC.md's documented
/// `{"op":"manager","executable":...}` shape; flagged as an interface note
/// for the bridge owner rather than silently relied upon.
pub fn manager_request(
    executable: &str,
    config_path: Option<&str>,
    python_override: Option<&str>,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("op".to_string(), Value::String("manager".to_string()));
    map.insert(
        "executable".to_string(),
        Value::String(executable.to_string()),
    );
    if let Some(python) = python_override {
        map.insert("python".to_string(), Value::String(python.to_string()));
    }
    with_config(map, config_path)
}

// --- Async client -----------------------------------------------------

/// Identifies what a queued job was for, so the result can be routed back to
/// exactly the right piece of UI state (and nothing else) when it arrives.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DraftScope {
    pub connection_id: String,
    pub profile: String,
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobKind {
    Inventory,
    /// Quick-switch search has an independent caller generation. It shares
    /// inventory execution order, but never supersedes normal inventory.
    QuickInventory,
    Preview(OwnerKey),
    Reader(OwnerKey),
    BodySearch,
    Activity(Vec<OwnerKey>),
    New(DraftScope),
    Archive(OwnerKey, bool),
    Export(OwnerKey),
    Artifacts(OwnerKey),
    OpenArtifact(OwnerKey),
    Pin(OwnerKey),
    Rename(OwnerKey),
    Open(OwnerKey),
    /// Hand the exact owner to the external `hsm` companion's chat pane.
    HsmOpen(OwnerKey),
    /// `@file` candidates under a session cwd: (connection id, cwd).
    Files(String, String),
    Manager,
    /// One streamed input-box event; `generation` is the turn id. Never
    /// submitted to a lane: see [`BridgeClient::start_turn`].
    Turn,
    /// One event from a thread's long-lived `--acp` bridge; `generation` is
    /// the thread id and this is the connection epoch, so events from a
    /// replaced connection can be told apart. See [`BridgeClient::acp_open`].
    Acp(u64),
    /// Round 9: the `diagnostics` op (local facts, metadata lane).
    Diagnostics,
    /// Round 9: a private box-store op (`drafts_load`, `drafts_save`,
    /// `read_markers_get`, `read_marker_set`) by name; writes go in order on
    /// the actions lane so exit drains them.
    BoxStore(String),
    /// r10-b: the recovery view's live `preview` read of an exact owner,
    /// matched back to interrupted prompts (read-only, preview lane).
    Reconcile(OwnerKey),
    /// r11: `commands_list` for (connection id, profile, quick). Read-only;
    /// quick rides the metadata lane, the slow full probe its own lane.
    Commands(String, String, bool),
    /// r11: `commands_cache_load`, every persisted full slash list.
    CommandsCache,
    /// r12-cost: the read-only `usage` op (token/cost totals, metadata lane).
    Usage,
    /// r13-diff: the read-only `git_diff` op (diff review, metadata lane).
    GitDiff,
}

/// Which worker runs a job (see [`BridgeClient::submit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneName {
    Inventory,
    Preview,
    Reader,
    Search,
    Metadata,
    /// r11: the full slash-command probe (seconds), so it never queues
    /// `@file` listings or another box's quick stage behind it.
    Commands,
    Actions,
    /// Streams outside the lanes (`--turn`, `--acp`).
    Stream,
}

/// The lane `kind` is submitted to.
pub fn lane_of(kind: &JobKind) -> LaneName {
    match kind {
        JobKind::Inventory | JobKind::QuickInventory => LaneName::Inventory,
        JobKind::Preview(_) | JobKind::Reconcile(_) => LaneName::Preview,
        JobKind::Reader(_) => LaneName::Reader,
        JobKind::BodySearch => LaneName::Search,
        JobKind::Activity(_)
        | JobKind::Artifacts(_)
        | JobKind::Files(..)
        | JobKind::Diagnostics
        | JobKind::Usage
        | JobKind::GitDiff // r13-diff
        | JobKind::CommandsCache
        | JobKind::Commands(_, _, true) => LaneName::Metadata,
        JobKind::Commands(_, _, false) => LaneName::Commands,
        JobKind::BoxStore(op) if op.ends_with("_get") || op.ends_with("_load") => {
            LaneName::Metadata
        }
        JobKind::BoxStore(_)
        | JobKind::New(_)
        | JobKind::Archive(_, _)
        | JobKind::Export(_)
        | JobKind::OpenArtifact(_)
        | JobKind::Pin(_)
        | JobKind::Rename(_)
        | JobKind::Open(_)
        | JobKind::HsmOpen(_)
        | JobKind::Manager => LaneName::Actions,
        JobKind::Turn | JobKind::Acp(_) => LaneName::Stream,
    }
}

#[derive(Debug, Clone)]
pub struct BridgeJob {
    pub generation: u64,
    pub kind: JobKind,
    pub request: Value,
}

#[derive(Debug, Clone)]
pub struct BridgeOutcome {
    pub generation: u64,
    pub kind: JobKind,
    pub result: Result<Value, String>,
}

/// Independent inventory, preview, and ordered-action lanes keep slow reads
/// from blocking selection previews or user actions. Generations and exact
/// owner keys are passed through unchanged; relevance remains caller-owned.
///
/// Inventory remains FIFO (including cached/live pairs with equal generations
/// and QuickInventory's separate generation domain). Preview keeps only one
/// pending selection and cancels an obsolete in-flight read. Actions are never
/// coalesced or cancelled by the scheduler. Drop cancels/discards reads, then
/// joins every worker, draining all accepted actions in order; exiting may
/// therefore wait for those actions' individual request timeouts.
pub struct BridgeClient {
    inventory: Lane,
    preview: Lane,
    reader: Lane,
    search: Lane,
    metadata: Lane,
    commands: Lane,
    actions: Lane,
    outcomes_rx: mpsc::Receiver<BridgeOutcome>,
    turn_cmd: BridgeCommand,
    outcomes_tx: mpsc::Sender<BridgeOutcome>,
    /// Open `--acp` bridges by thread id: (epoch, its stdin).
    acp: Mutex<HashMap<u64, (u64, std::process::ChildStdin)>>,
    /// r11-conn: prewarmed `--acp` bridges (initialize only, no session),
    /// oldest first; the first `open` for the same scope claims one.
    warm: Mutex<Vec<WarmEntry>>,
}

/// r11-conn: at most this many prewarmed `hermes acp` processes at once.
pub const MAX_WARM: usize = 3;
/// r11-conn: an unclaimed warm process is closed after this long (the bridge
/// also kills it itself after `acp_warm_idle_seconds`).
pub const WARM_IDLE: Duration = Duration::from_secs(300);

/// (connection_id, profile, config_path): a warm process serves only an
/// `open` for exactly this scope.
type WarmScope = (String, String, Option<String>);

/// Where a warm bridge's events go: nowhere until an `open` claims it.
#[derive(Default)]
struct WarmRoute {
    target: Option<(u64, u64)>,
    ready: bool,
    gone: bool,
}

struct WarmEntry {
    scope: WarmScope,
    stdin: std::process::ChildStdin,
    route: Arc<Mutex<WarmRoute>>,
    started: Instant,
}

impl WarmEntry {
    fn close(mut self) {
        let _ = writeln!(self.stdin, "{}", serde_json::json!({"op": "close"}));
        let _ = self.stdin.flush();
    }

    fn gone(&self) -> bool {
        self.route.lock().unwrap_or_else(|e| e.into_inner()).gone
    }
}

impl BridgeClient {
    pub fn spawn(cmd: BridgeCommand, timeout: Duration) -> Self {
        let (outcomes_tx, outcomes_rx) = mpsc::channel::<BridgeOutcome>();
        let inventory = Lane::spawn(
            LanePolicy::Inventory,
            cmd.clone(),
            timeout,
            outcomes_tx.clone(),
        );
        let preview = Lane::spawn(
            LanePolicy::LatestPreview,
            cmd.clone(),
            timeout,
            outcomes_tx.clone(),
        );
        let reader = Lane::spawn(
            LanePolicy::LatestPreview,
            cmd.clone(),
            timeout,
            outcomes_tx.clone(),
        );
        let search = Lane::spawn(
            LanePolicy::LatestPreview,
            cmd.clone(),
            timeout,
            outcomes_tx.clone(),
        );
        let metadata = Lane::spawn(
            LanePolicy::Inventory,
            cmd.clone(),
            timeout,
            outcomes_tx.clone(),
        );
        let commands = Lane::spawn(
            LanePolicy::Inventory,
            cmd.clone(),
            timeout,
            outcomes_tx.clone(),
        );
        let actions = Lane::spawn(
            LanePolicy::Actions,
            cmd.clone(),
            timeout,
            outcomes_tx.clone(),
        );
        Self {
            inventory,
            preview,
            reader,
            search,
            metadata,
            commands,
            actions,
            outcomes_rx,
            turn_cmd: cmd,
            outcomes_tx,
            acp: Mutex::new(HashMap::new()),
            warm: Mutex::new(Vec::new()),
        }
    }

    pub fn submit(&self, job: BridgeJob) {
        let lane = match lane_of(&job.kind) {
            LaneName::Inventory => &self.inventory,
            LaneName::Preview => &self.preview,
            LaneName::Reader => &self.reader,
            LaneName::Search => &self.search,
            LaneName::Metadata => &self.metadata,
            LaneName::Commands => &self.commands,
            LaneName::Actions => &self.actions,
            LaneName::Stream => {
                return match job.kind {
                    JobKind::Acp(epoch) => self.acp_open(job.generation, epoch, job.request),
                    _ => self.start_turn(job.generation, job.request),
                };
            }
        };
        lane.submit(job);
    }

    /// Runs one input-box turn (`bridge/main.py --turn`) on its own thread and
    /// relays each JSON line it prints as a [`JobKind::Turn`] outcome.
    ///
    /// Turns stay off the lanes: a lane runs one job at a time, so a reply
    /// that takes minutes would hold up every pin/rename/open queued behind
    /// it, and several sessions could not answer at once. The bridge bounds
    /// the turn itself (`turn_timeout_seconds`); the stream always ends with
    /// an `end` event, synthesized here if the bridge dies without one.
    pub fn start_turn(&self, id: u64, request: Value) {
        let cmd = self.turn_cmd.clone();
        let tx = self.outcomes_tx.clone();
        thread::spawn(move || {
            let send = |v: Value| {
                let _ = tx.send(BridgeOutcome {
                    generation: id,
                    kind: JobKind::Turn,
                    result: Ok(v),
                });
            };
            let child = Command::new(&cmd.program)
                .args(&cmd.args)
                .arg("--turn")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    return send(serde_json::json!({"event": "end", "ok": false,
                        "error": format!("could not start the bridge: {e}")}));
                }
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(request.to_string().as_bytes());
            }
            let mut ended = false;
            if let Some(out) = child.stdout.take() {
                use std::io::BufRead;
                for line in std::io::BufReader::new(out).lines() {
                    let Ok(line) = line else { break };
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if !v.is_object() || ended {
                        continue;
                    }
                    ended = v["event"] == "end";
                    send(v);
                }
            }
            let status = child.wait();
            if !ended {
                send(serde_json::json!({"event": "end", "ok": false,
                    "error": format!("the bridge ended without finishing the turn ({})",
                        status.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string()))}));
            }
        });
    }

    /// Starts thread `id`'s long-lived session bridge (`bridge/main.py --acp`)
    /// and writes its `open` op; later ops go through [`Self::acp_send`].
    ///
    /// Like turns, it stays off the lanes. Every line it prints is relayed as
    /// a [`JobKind::Acp`] outcome tagged with `epoch`; when its stdout ends a
    /// synthesized `{"ev":"closed"}` follows, so the UI always learns the
    /// connection is gone. A previous bridge for the same thread is closed
    /// first. The bridge owns the `hermes acp` process group and kills it on
    /// `close`, on stdin EOF (dropping this client) and on its own timeouts.
    pub fn acp_open(&self, id: u64, epoch: u64, open: Value) {
        self.acp_close(id);
        if self.claim_warm(id, epoch, &open) {
            return;
        }
        let tx = self.outcomes_tx.clone();
        let send = move |v: Value| {
            let _ = tx.send(BridgeOutcome {
                generation: id,
                kind: JobKind::Acp(epoch),
                result: Ok(v),
            });
        };
        let child = Command::new(&self.turn_cmd.program)
            .args(&self.turn_cmd.args)
            .arg("--acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                return send(serde_json::json!({"ev": "closed",
                    "error": format!("could not start the bridge: {e}")}));
            }
        };
        let (Some(mut stdin), Some(out)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return send(serde_json::json!({"ev": "closed", "error": "the bridge has no pipes"}));
        };
        let _ = writeln!(stdin, "{open}");
        let _ = stdin.flush();
        self.acp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (epoch, stdin));
        thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Value>(&line) {
                    Ok(v) if v.is_object() => send(v),
                    _ => continue,
                }
            }
            let status = child.wait();
            send(serde_json::json!({"ev": "closed",
                "error": format!("the session bridge ended ({})",
                    status.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string()))}));
        });
    }

    /// r11-conn: starts a `--acp` bridge for (connection, profile) that runs
    /// only `initialize` (no session, no lease, no prompt), so the box's
    /// first send skips the agent's start-up. At most one per scope and
    /// [`MAX_WARM`] in all: when full, `evict` (a box opening) closes the
    /// oldest unclaimed one, otherwise (a list dwell) nothing starts.
    /// Returns whether a process was started.
    pub fn acp_warm(
        &self,
        connection_id: &str,
        profile: &str,
        config_path: Option<&str>,
        evict: bool,
    ) -> bool {
        let scope: WarmScope = (
            connection_id.to_string(),
            profile.to_string(),
            config_path.map(str::to_string),
        );
        let mut pool = self.warm.lock().unwrap_or_else(|e| e.into_inner());
        let (stale, live): (Vec<_>, Vec<_>) = std::mem::take(&mut *pool)
            .into_iter()
            .partition(|w| w.gone() || w.started.elapsed() >= WARM_IDLE);
        *pool = live;
        stale.into_iter().for_each(WarmEntry::close);
        if pool.iter().any(|w| w.scope == scope) {
            return false;
        }
        if pool.len() >= MAX_WARM {
            if !evict {
                return false;
            }
            pool.remove(0).close();
        }
        let child = Command::new(&self.turn_cmd.program)
            .args(&self.turn_cmd.args)
            .arg("--acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            return false;
        };
        let (Some(mut stdin), Some(out)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        let mut warm = serde_json::json!({
            "op": "warm", "connection_id": connection_id, "profile": profile,
        });
        if let Some(path) = config_path {
            warm["config_path"] = serde_json::json!(path);
        }
        if writeln!(stdin, "{warm}")
            .and_then(|_| stdin.flush())
            .is_err()
        {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        let route = Arc::new(Mutex::new(WarmRoute::default()));
        let reader_route = Arc::clone(&route);
        let tx = self.outcomes_tx.clone();
        thread::spawn(move || {
            use std::io::BufRead;
            let send = |(id, epoch): (u64, u64), v: Value| {
                let _ = tx.send(BridgeOutcome {
                    generation: id,
                    kind: JobKind::Acp(epoch),
                    result: Ok(v),
                });
            };
            for line in std::io::BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                let Ok(mut v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if !v.is_object() {
                    continue;
                }
                let mut r = reader_route.lock().unwrap_or_else(|e| e.into_inner());
                let ev = v["ev"].as_str().unwrap_or_default().to_string();
                match r.target {
                    // Claimed: a start that failed before the bridge read
                    // `open` is the claimed box's fallback, as for a cold one.
                    Some(t) if ev == "warm_failed" => {
                        v["ev"] = Value::from("fallback");
                        send(t, v);
                    }
                    Some(_) if ev == "warm" => {}
                    Some(t) => send(t, v),
                    None if ev == "warm" => r.ready = true,
                    None => r.gone = true,
                }
            }
            let status = child.wait();
            let mut r = reader_route.lock().unwrap_or_else(|e| e.into_inner());
            r.gone = true;
            if let Some(t) = r.target {
                send(
                    t,
                    serde_json::json!({"ev": "closed",
                        "error": format!("the session bridge ended ({})",
                            status.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string()))}),
                );
            }
        });
        pool.push(WarmEntry {
            scope,
            stdin,
            route,
            started: Instant::now(),
        });
        true
    }

    /// Hands a live warm process for `open`'s exact scope to thread `id`.
    fn claim_warm(&self, id: u64, epoch: u64, open: &Value) -> bool {
        let field = |k: &str| open.get(k).and_then(Value::as_str).map(str::to_string);
        let (Some(connection), Some(profile)) = (field("connection_id"), field("profile")) else {
            return false;
        };
        let scope: WarmScope = (connection, profile, field("config_path"));
        let entry = {
            let mut pool = self.warm.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pos) = pool.iter().position(|w| w.scope == scope) else {
                return false;
            };
            pool.remove(pos)
        };
        let WarmEntry {
            mut stdin, route, ..
        } = entry;
        {
            let mut r = route.lock().unwrap_or_else(|e| e.into_inner());
            if r.gone {
                return false;
            }
            if writeln!(stdin, "{open}")
                .and_then(|_| stdin.flush())
                .is_err()
            {
                return false;
            }
            r.target = Some((id, epoch));
        }
        self.acp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (epoch, stdin));
        true
    }

    /// r11-conn: unclaimed warm processes (for diagnostics and tests).
    pub fn warm_count(&self) -> usize {
        self.warm_scopes().len()
    }

    /// r11-conn: the scopes of the live unclaimed warm processes, oldest first.
    pub fn warm_scopes(&self) -> Vec<(String, String, bool)> {
        self.warm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|w| !w.gone())
            .map(|w| {
                let ready = w.route.lock().unwrap_or_else(|e| e.into_inner()).ready;
                (w.scope.0.clone(), w.scope.1.clone(), ready)
            })
            .collect()
    }

    /// r11-conn: whether a warm process for (connection, profile) finished
    /// its `initialize`.
    pub fn warm_ready(&self, connection_id: &str, profile: &str) -> bool {
        self.warm_scopes()
            .iter()
            .any(|(c, p, ready)| c == connection_id && p == profile && *ready)
    }

    /// Writes one op to thread `id`'s bridge. Without a live bridge for that
    /// epoch the op is dropped and a `closed` event says so.
    pub fn acp_send(&self, id: u64, epoch: u64, op: Value) {
        let mut map = self.acp.lock().unwrap_or_else(|e| e.into_inner());
        let written = match map.get_mut(&id) {
            Some((e, stdin)) if *e == epoch => {
                writeln!(stdin, "{op}").and_then(|_| stdin.flush()).is_ok()
            }
            _ => false,
        };
        if !written {
            if map.get(&id).is_some_and(|(e, _)| *e == epoch) {
                map.remove(&id);
            }
            let _ = self.outcomes_tx.send(BridgeOutcome {
                generation: id,
                kind: JobKind::Acp(epoch),
                result: Ok(serde_json::json!({"ev": "closed",
                    "error": "the session bridge is not running"})),
            });
        }
    }

    /// Asks thread `id`'s bridge to stop (it kills `hermes acp`) and closes
    /// its stdin, which stops it even if the op is never read.
    pub fn acp_close(&self, id: u64) {
        let handle = self
            .acp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some((_, mut stdin)) = handle {
            let _ = writeln!(stdin, "{}", serde_json::json!({"op": "close"}));
            let _ = stdin.flush();
        }
    }

    /// Non-blocking poll; call once per render tick.
    pub fn try_recv(&self) -> Option<BridgeOutcome> {
        self.outcomes_rx.try_recv().ok()
    }
}

impl Drop for BridgeClient {
    fn drop(&mut self) {
        // Signal every lane before any field destructor joins a worker.
        // A slow action must not delay cleanup of either read process group.
        self.inventory.close();
        self.preview.close();
        self.reader.close();
        self.search.close();
        self.metadata.close();
        self.commands.close();
        self.actions.close();
        let ids: Vec<u64> = self
            .acp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect();
        for id in ids {
            self.acp_close(id);
        }
        let warm = std::mem::take(&mut *self.warm.lock().unwrap_or_else(|e| e.into_inner()));
        warm.into_iter().for_each(WarmEntry::close);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LanePolicy {
    Inventory,
    LatestPreview,
    Actions,
}

#[derive(Default)]
struct LaneState {
    pending: VecDeque<BridgeJob>,
    running: Option<Arc<AtomicBool>>,
    closed: bool,
}

#[derive(Default)]
struct Mailbox {
    state: Mutex<LaneState>,
    ready: Condvar,
}

/// Preview has at most one pending slot. Submitting and publishing share a
/// lock, so an obsolete result cannot be published after a new selection has
/// been accepted. The other policies preserve every queued job in FIFO order.
struct Lane {
    policy: LanePolicy,
    mailbox: Arc<Mailbox>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Lane {
    fn spawn(
        policy: LanePolicy,
        cmd: BridgeCommand,
        timeout: Duration,
        outcomes: mpsc::Sender<BridgeOutcome>,
    ) -> Self {
        let mailbox = Arc::new(Mailbox::default());
        let worker_mailbox = Arc::clone(&mailbox);
        let worker = thread::spawn(move || {
            loop {
                let (job, cancelled) = {
                    let mut state = worker_mailbox
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    while state.pending.is_empty() && !state.closed {
                        state = worker_mailbox
                            .ready
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    let Some(job) = state.pending.pop_front() else {
                        break;
                    };
                    let cancelled = Arc::new(AtomicBool::new(false));
                    state.running = Some(Arc::clone(&cancelled));
                    (job, cancelled)
                };
                let result = send_request_controlled(&cmd, &job.request, timeout, &cancelled)
                    .map_err(|e| e.to_string());
                let mut state = worker_mailbox
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                state.running = None;
                if !cancelled.load(Ordering::Acquire) {
                    // Losing the receiver must not drop accepted actions.
                    let _ = outcomes.send(BridgeOutcome {
                        generation: job.generation,
                        kind: job.kind,
                        result,
                    });
                }
            }
        });
        Self {
            policy,
            mailbox,
            worker: Some(worker),
        }
    }

    fn submit(&self, job: BridgeJob) {
        let mut state = self.mailbox.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return;
        }
        if self.policy == LanePolicy::LatestPreview {
            state.pending.clear();
            if let Some(running) = &state.running {
                running.store(true, Ordering::Release);
            }
        }
        state.pending.push_back(job);
        self.mailbox.ready.notify_one();
    }

    fn close(&self) {
        let mut state = self.mailbox.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        if self.policy != LanePolicy::Actions {
            state.pending.clear();
            if let Some(running) = &state.running {
                running.store(true, Ordering::Release);
            }
        }
        self.mailbox.ready.notify_one();
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    /// Proves `has_exited_without_reaping` really is a non-consuming peek:
    /// after it reports the child has exited, an *independent* second
    /// observer — `std::process::Child::try_wait`, which performs a real
    /// reap — must still be able to collect it. If our `WNOWAIT` peek had
    /// already reaped the child, this second, different wait call would
    /// find nothing left to collect.
    #[test]
    fn non_reaping_observer_leaves_the_child_waitable_for_a_second_observer() {
        let mut child = StdCommand::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn sh");
        let pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match has_exited_without_reaping(pid) {
                Ok(true) => break,
                Ok(false) => {
                    assert!(Instant::now() < deadline, "child never reported as exited");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("observer failed: {e}"),
            }
        }

        let status = child
            .try_wait()
            .expect("second, independent observer must still be able to wait on the child")
            .expect(
                "child must still be reapable after the non-reaping peek, not already consumed",
            );
        assert!(status.success());
    }
}
