//! Bounded local clipboard subprocesses; content is always stdin, never argv.
//! Four outstanding copies (queued/running/unread) share one hard limit.
//! Payloads are at most 1 MiB, labels at most 4 KiB, and each child has a
//! two-second deadline including nonblocking stdin writes. Drop cancels and
//! joins the worker; failures kill its still-unreaped process group. Successful
//! Linux clipboard owners may intentionally keep serving the copied selection.
use crate::{reader::CopyItem, sanitize::sanitize_for_display};
use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
};

pub struct ClipboardClient {
    jobs: Option<SyncSender<CopyItem>>,
    outcomes: Receiver<Result<String, String>>,
    outstanding: AtomicUsize,
    cancel: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ClipboardClient {
    pub fn spawn() -> Self {
        let (jobs, input) = mpsc::sync_channel::<CopyItem>(4);
        let (output, outcomes) = mpsc::sync_channel(4);
        let program = resolve_command();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            while let Ok(item) = input.recv() {
                if worker_cancel.load(Ordering::Acquire) {
                    break;
                }
                let outcome = match &program {
                    Ok(program) => copy(program, item, &worker_cancel),
                    Err(error) => Err(error.clone()),
                };
                if worker_cancel.load(Ordering::Acquire) || output.try_send(outcome).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs: Some(jobs),
            outcomes,
            outstanding: AtomicUsize::new(0),
            cancel,
            worker: Some(worker),
        }
    }
    pub fn submit(&self, item: CopyItem) -> Result<(), String> {
        if item.text.len() > 1024 * 1024 || item.label.len() > 4096 {
            return Err("Clipboard item exceeds the size limit".into());
        }
        self.outstanding
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < 4).then_some(count + 1)
            })
            .map_err(|_| "Clipboard queue is full".to_owned())?;
        if self
            .jobs
            .as_ref()
            .is_none_or(|jobs| jobs.try_send(item).is_err())
        {
            self.outstanding.fetch_sub(1, Ordering::AcqRel);
            return Err("Clipboard queue is full or unavailable".into());
        }
        Ok(())
    }
    pub fn try_recv(&self) -> Option<Result<String, String>> {
        let result = self.outcomes.try_recv().ok()?;
        self.outstanding.fetch_sub(1, Ordering::AcqRel);
        Some(result)
    }
}

impl Default for ClipboardClient {
    fn default() -> Self {
        Self::spawn()
    }
}

impl Drop for ClipboardClient {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.jobs.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(unix)]
fn copy(program: &ClipboardCommand, item: CopyItem, cancel: &AtomicBool) -> Result<String, String> {
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
    use std::{
        io::ErrorKind,
        os::unix::process::CommandExt,
        time::{Duration, Instant},
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let payload = sanitize_for_display(&item.text);
    let mut child = Command::new(&program.path)
        .args(&program.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|_| "Clipboard command could not start".to_owned())?;
    let pid = Pid::from_raw(child.id() as i32).expect("spawn returned valid pid");
    let mut input = child.stdin.take();
    let mut group_safe = true;
    let outcome: Result<(), String> = (|| {
        rustix::io::ioctl_fionbio(input.as_ref().expect("piped stdin"), true)
            .map_err(|_| "Clipboard stdin could not be made nonblocking".to_owned())?;
        let mut written = 0;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err("Clipboard copy cancelled".into());
            }
            if Instant::now() >= deadline {
                return Err("Clipboard command timed out".into());
            }
            if written == payload.len() {
                input.take();
            }
            // NOWAIT fences the process-group id until our single wait below.
            // Never signal a cached pid after try_wait has reaped/recycled it.
            match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                Ok(Some(status)) => {
                    return if status.exit_status() == Some(0) && written == payload.len() {
                        Ok(())
                    } else {
                        Err("Clipboard command failed or input was incomplete".into())
                    };
                }
                Ok(None) => {}
                Err(_) => {
                    group_safe = false;
                    return Err("Clipboard command could not be observed".into());
                }
            }
            if let Some(input) = input.as_mut() {
                let end = payload.len().min(written + 16 * 1024);
                match input.write(&payload.as_bytes()[written..end]) {
                    Ok(0) => return Err("Clipboard input could not be written".into()),
                    Ok(count) => {
                        written += count;
                        continue;
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => return Err("Clipboard input could not be written".into()),
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    drop(input);
    if outcome.is_err() {
        if group_safe {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        let _ = child.kill();
    }
    let reaped = child.wait();
    outcome?;
    if !reaped
        .map_err(|_| "Clipboard command could not be reaped".to_owned())?
        .success()
    {
        return Err("Clipboard command failed".into());
    }
    use unicode_segmentation::UnicodeSegmentation;
    let clean_label = sanitize_for_display(&item.label)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let label = clean_label.graphemes(true).take(80).collect::<String>();
    Ok(format!("コピーしました: {label}"))
}

#[cfg(not(unix))]
fn copy(
    _program: &ClipboardCommand,
    _item: CopyItem,
    _cancel: &AtomicBool,
) -> Result<String, String> {
    Err("Local clipboard commands are unsupported on this platform".into())
}

#[derive(Debug)]
struct ClipboardCommand {
    path: PathBuf,
    args: Vec<&'static str>,
}

/// The override is only for a private test executable, never a command line.
/// A malformed override is an error, not permission to use the real clipboard.
fn resolve_command() -> Result<ClipboardCommand, String> {
    if let Some(path) = std::env::var_os("HERMES_SESSIONS_CLIPBOARD") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("Clipboard fixture override must be an absolute executable path".into());
        }
        if !is_executable(&path) {
            return Err("Clipboard fixture override is not an executable file".into());
        }
        return Ok(ClipboardCommand {
            path,
            args: Vec::new(),
        });
    }
    native_command()
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &std::path::Path) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn native_command() -> Result<ClipboardCommand, String> {
    let path = PathBuf::from("/usr/bin/pbcopy");
    if !is_executable(&path) {
        return Err("Local pbcopy executable is unavailable".into());
    }
    Ok(ClipboardCommand {
        path,
        args: Vec::new(),
    })
}

#[cfg(target_os = "linux")]
fn native_command() -> Result<ClipboardCommand, String> {
    resolve_linux(
        &std::env::var_os("PATH").unwrap_or_default(),
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()),
        std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()),
    )
}

#[cfg(any(target_os = "linux", test))]
fn resolve_linux(
    path: &std::ffi::OsStr,
    wayland: bool,
    x11: bool,
) -> Result<ClipboardCommand, String> {
    let candidates: [(&str, &[&str], bool); 3] = [
        ("wl-copy", &["--type", "text/plain;charset=utf-8"], wayland),
        ("xclip", &["-selection", "clipboard", "-in"], x11),
        ("xsel", &["--clipboard", "--input"], x11),
    ];
    for (name, args, supported) in candidates {
        if !supported {
            continue;
        }
        for directory in std::env::split_paths(path).filter(|directory| directory.is_absolute()) {
            let executable = directory.join(name);
            if is_executable(&executable) {
                return Ok(ClipboardCommand {
                    path: executable,
                    args: args.to_vec(),
                });
            }
        }
    }
    Err("No supported local clipboard executable is available (wl-copy, xclip, xsel)".into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn native_command() -> Result<ClipboardCommand, String> {
    Err("Local clipboard commands are unsupported on this platform".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, io::Write, os::unix::fs::OpenOptionsExt};

    #[test]
    fn linux_resolution_prefers_wayland_then_xclip_then_xsel_with_fixed_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for name in ["wl-copy", "xclip", "xsel"] {
            let path = dir.path().join(name);
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o700)
                .open(&path)
                .unwrap()
                .write_all(b"fixture only; never executed")
                .unwrap();
            paths.push(path);
        }
        let path = dir.path().as_os_str();
        let wayland = resolve_linux(path, true, true).unwrap();
        assert_eq!(wayland.path, paths[0]);
        assert_eq!(wayland.args, ["--type", "text/plain;charset=utf-8"]);
        let xclip = resolve_linux(path, false, true).unwrap();
        assert_eq!(xclip.path, paths[1]);
        assert_eq!(xclip.args, ["-selection", "clipboard", "-in"]);
        fs::remove_file(&paths[0]).unwrap();
        fs::remove_file(&paths[1]).unwrap();
        let xsel = resolve_linux(path, true, true).unwrap();
        assert_eq!(xsel.path, paths[2]);
        assert_eq!(xsel.args, ["--clipboard", "--input"]);
        assert!(resolve_linux(path, false, false).is_err());
        assert!(resolve_linux(std::ffi::OsStr::new("."), true, true).is_err());
    }
}
