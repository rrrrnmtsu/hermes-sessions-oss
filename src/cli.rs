//! clap CLI definition and headless entry-point dispatch (--diagnose,
//! --cached, --startup-probe, --snapshot, --herdr) plus the interactive
//! terminal loop.

use crate::app::{App, Effect, Focus, Mode, QuitKey, ResizeTarget, StatusMessage};
use crate::bridge::{self, BridgeClient, BridgeCommand};
use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

const BRIDGE_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Parser, Debug)]
#[command(
    name = "hermes-sessions",
    about = "Native session manager for Hermes, running inside herdr",
    long_about = "Controls: q quit, ? help, Tab focus, j/k move, / search, 1-5 switch view, \
r refresh, n load more, p pin, R rename, Enter open/apply, Esc cancel."
)]
pub struct Args {
    /// Absolute path to config.json (default: ~/.config/hermes-sessions/config.json)
    #[arg(long)]
    pub config: Option<String>,

    /// Print a live inventory summary as JSON and exit (no transcripts).
    #[arg(long)]
    pub diagnose: bool,

    /// With --diagnose, serve the summary from the metadata cache only.
    #[arg(long)]
    pub cached: bool,

    /// Render one frame on a TestBackend and exit, without touching the bridge.
    #[arg(long = "startup-probe")]
    pub startup_probe: bool,

    /// Render one fixture-free empty-state frame at WIDTHxHEIGHT and exit.
    #[arg(long)]
    pub snapshot: Option<String>,

    /// Open (or focus) the dedicated manager workspace via herdr and exit.
    #[arg(long)]
    pub herdr: bool,

    /// Print, then remove, this tool's own local transcript cache file(s) and exit.
    #[arg(long = "clear-transcript-cache")]
    pub clear_transcript_cache: bool,

    /// Print, then remove, this tool's saved drafts and input history file(s) and exit.
    #[arg(long = "clear-drafts")]
    pub clear_drafts: bool,
}

pub fn run() -> anyhow::Result<()> {
    let args = Args::parse();
    let python_exe = resolve_python_exe(args.config.as_deref());
    let bridge_cmd = bridge::resolve_command(&python_exe);

    if args.startup_probe {
        let _ = render_snapshot(80, 24);
        return Ok(());
    }

    if let Some(dim) = &args.snapshot {
        let (width, height) = parse_snapshot_dim(dim).map_err(anyhow::Error::msg)?;
        println!("{}", render_snapshot(width, height));
        return Ok(());
    }

    if args.clear_transcript_cache {
        return run_clear_transcript_cache(
            &bridge_cmd,
            args.config.as_deref(),
            BRIDGE_TIMEOUT,
            &mut std::io::stdout(),
        );
    }

    if args.clear_drafts {
        return run_clear_drafts(
            &bridge_cmd,
            args.config.as_deref(),
            BRIDGE_TIMEOUT,
            &mut std::io::stdout(),
        );
    }

    if args.herdr {
        let value = run_herdr(&bridge_cmd, args.config.as_deref(), BRIDGE_TIMEOUT)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    if args.diagnose {
        let value = run_diagnose(
            &bridge_cmd,
            args.cached,
            args.config.as_deref(),
            BRIDGE_TIMEOUT,
        )?;
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    run_interactive(bridge_cmd, args.config)
}

/// Parses `WIDTHxHEIGHT`, e.g. `80x24`. Both dimensions must be positive integers.
pub fn parse_snapshot_dim(s: &str) -> Result<(u16, u16), String> {
    let (w, h) = s
        .split_once('x')
        .ok_or_else(|| format!("invalid snapshot dimension '{s}', expected WIDTHxHEIGHT"))?;
    let width: u16 = w.parse().map_err(|_| format!("invalid width in '{s}'"))?;
    let height: u16 = h.parse().map_err(|_| format!("invalid height in '{s}'"))?;
    if width == 0 || height == 0 {
        return Err(format!("dimensions must be non-zero in '{s}'"));
    }
    Ok((width, height))
}

/// Renders one fixture-free empty-state frame and returns it as text.
/// Touches neither the network nor the bridge; used by --startup-probe
/// (discarded) and --snapshot (printed).
pub fn render_snapshot(width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend never fails to construct");
    let app = App::new();
    terminal
        .draw(|frame| crate::ui::draw(frame, &app))
        .expect("rendering to a TestBackend never fails");
    buffer_to_text(terminal.backend())
}

fn buffer_to_text(backend: &TestBackend) -> String {
    let buffer = backend.buffer();
    let area = buffer.area;
    let mut out = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// `--clear-transcript-cache`: the bridge owns the cache location, so ask it
/// what it would remove, print that, then remove exactly those files.
pub fn run_clear_transcript_cache(
    cmd: &BridgeCommand,
    config_path: Option<&str>,
    timeout: Duration,
    out: &mut dyn std::io::Write,
) -> anyhow::Result<()> {
    run_clear_store(cmd, config_path, timeout, out, &TRANSCRIPT_CACHE_STORE)
}

/// `--clear-drafts`: the same dry-run-then-remove flow for the saved
/// drafts/input history (bridge op `drafts_clear`).
pub fn run_clear_drafts(
    cmd: &BridgeCommand,
    config_path: Option<&str>,
    timeout: Duration,
    out: &mut dyn std::io::Write,
) -> anyhow::Result<()> {
    run_clear_store(cmd, config_path, timeout, out, &DRAFTS_STORE)
}

/// A private local store the bridge can list and remove.
struct ClearableStore {
    op: &'static str,
    none: &'static str,
    heading: &'static str,
}

const TRANSCRIPT_CACHE_STORE: ClearableStore = ClearableStore {
    op: "transcript_cache_clear",
    none: "トランスクリプトキャッシュはありません",
    heading: "次のトランスクリプトキャッシュを削除します:",
};

const DRAFTS_STORE: ClearableStore = ClearableStore {
    op: "drafts_clear",
    none: "保存された下書き・入力履歴はありません",
    heading: "次の下書き・入力履歴ファイルを削除します:",
};

fn run_clear_store(
    cmd: &BridgeCommand,
    config_path: Option<&str>,
    timeout: Duration,
    out: &mut dyn std::io::Write,
    store: &ClearableStore,
) -> anyhow::Result<()> {
    let request = |dry_run: bool| {
        let mut request = json!({"op": store.op, "dry_run": dry_run});
        if let Some(path) = config_path {
            request["config_path"] = json!(path);
        }
        request
    };
    let paths = |value: &Value, key: &str| -> Vec<String> {
        value
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(crate::sanitize::sanitize_for_display)
                    .collect()
            })
            .unwrap_or_default()
    };
    let plan = bridge::send_request(cmd, &request(true), timeout)?;
    for refused in paths(&plan, "refused") {
        writeln!(
            out,
            "対象外 (自分のファイルではない/シンボリックリンク): {refused}"
        )?;
    }
    let planned = paths(&plan, "paths");
    if planned.is_empty() {
        writeln!(out, "{}", store.none)?;
        return Ok(());
    }
    writeln!(out, "{}", store.heading)?;
    for path in &planned {
        writeln!(out, "  {path}")?;
    }
    let done = bridge::send_request(cmd, &request(false), timeout)?;
    let removed = paths(&done, "removed");
    writeln!(out, "{} 件を削除しました", removed.len())?;
    Ok(())
}

/// Live inventory summary with per-session data stripped out: counts and
/// source health only, never a title/cwd/transcript.
pub fn run_diagnose(
    cmd: &BridgeCommand,
    cached: bool,
    config_path: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let request = bridge::inventory_request("all", 200, 0, cached, config_path);
    let response = bridge::send_request(cmd, &request, timeout)?;
    // round 9 hs-ui hook (B3): per-host connection facts (no network).
    let mut diag = json!({"op": "diagnostics"});
    if let Some(path) = config_path {
        diag["config_path"] = json!(path);
    }
    let connections = bridge::send_request(cmd, &diag, timeout)
        .unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}));
    Ok(json!({
        "connections": connections,
        "ok": response.get("ok").cloned().unwrap_or(Value::Bool(false)),
        "generated_at": response.get("generated_at").cloned().unwrap_or(Value::Null),
        "view": response.get("view").cloned().unwrap_or(Value::Null),
        "total_matching": response.get("total_matching").cloned().unwrap_or(Value::Null),
        "has_more": response.get("has_more").cloned().unwrap_or(Value::Null),
        "sources": response.get("sources").cloned().unwrap_or(Value::Array(Vec::new())),
    }))
}

/// Opens (or focuses) the dedicated manager workspace via the bridge's
/// `manager` op, pointing it at this running executable.
pub fn run_herdr(
    cmd: &BridgeCommand,
    config_path: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let exe = std::env::current_exe()?.to_string_lossy().to_string();
    let python_override = std::env::var(bridge::PYTHON_OVERRIDE_ENV).ok();
    let request = bridge::manager_request(&exe, config_path, python_override.as_deref());
    let response = bridge::send_request(cmd, &request, timeout)?;
    Ok(response)
}

/// Picks the interpreter to launch the bridge with, in priority order:
///
/// 1. `$HERMES_SESSIONS_PYTHON` explicit override (parent's managed-runtime
///    launcher sets this; see docs/integration-notes.md on why system
///    Python/SQLite cannot read a closed-WAL fixture that the managed
///    interpreter can).
/// 2. The `python` field in the non-secret app config, if present.
/// 3. The documented default, `python3`.
///
/// Any failure to read or parse the config just falls through to the
/// default; this is not where the bridge's own config validation happens.
fn resolve_python_exe(config_path: Option<&str>) -> String {
    if let Ok(explicit) = std::env::var(bridge::PYTHON_OVERRIDE_ENV)
        && !explicit.is_empty()
    {
        return explicit;
    }
    let path = config_path
        .map(|p| p.to_string())
        .unwrap_or_else(default_config_path);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| {
            value
                .get("python")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "python3".to_string())
}

/// Desktop notifications from the input box: on unless config.json says
/// `"notifications": false` or `HERMES_SESSIONS_NO_NOTIFY` is set. An
/// unreadable config keeps the default; the bridge reports config errors.
pub fn notifications_enabled(config_path: Option<&str>) -> bool {
    if std::env::var_os("HERMES_SESSIONS_NO_NOTIFY").is_some() {
        return false;
    }
    let path = config_path
        .map(|p| p.to_string())
        .unwrap_or_else(default_config_path);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("notifications").and_then(Value::as_bool))
        .unwrap_or(true)
}

/// The animated status line (glyph motion, shimmer, verb rotation and the
/// ~10 fps heartbeat): on unless config.json says `"animations": false`.
/// An unreadable config or a non-boolean value keeps the default; the
/// bridge reports config errors.
pub fn animations_enabled(config_path: Option<&str>) -> bool {
    let path = config_path
        .map(|p| p.to_string())
        .unwrap_or_else(default_config_path);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("animations").and_then(Value::as_bool))
        .unwrap_or(true)
}

/// r11-conn: prewarm `hermes acp` (initialize only) when a box opens or a
/// list row is dwelt on: on unless config.json says `"prewarm": false` or
/// `HERMES_SESSIONS_NO_PREWARM` is set.
pub fn prewarm_enabled(config_path: Option<&str>) -> bool {
    if std::env::var_os("HERMES_SESSIONS_NO_PREWARM").is_some() {
        return false;
    }
    let path = config_path
        .map(|p| p.to_string())
        .unwrap_or_else(default_config_path);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("prewarm").and_then(Value::as_bool))
        .unwrap_or(true)
}

/// The box's send key from config.json `send_key` (`"enter"`, the
/// default, or `"ctrl-enter"`). Any other value keeps Enter and returns a
/// warning to show; an unreadable config keeps the default (the bridge
/// reports config errors).
pub fn send_key_config(config_path: Option<&str>) -> (crate::app::SendKey, Option<String>) {
    use crate::app::SendKey;
    let path = config_path
        .map(|p| p.to_string())
        .unwrap_or_else(default_config_path);
    let value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("send_key").cloned());
    match value {
        None | Some(Value::Null) => (SendKey::Enter, None),
        Some(v) => match v.as_str().and_then(SendKey::parse) {
            Some(mode) => (mode, None),
            None => (
                SendKey::Enter,
                Some(
                    "config の send_key は \"enter\" か \"ctrl-enter\" です (Enter で送信します)"
                        .into(),
                ),
            ),
        },
    }
}

/// r12-attn: config.json as JSON, `None` when unreadable (the bridge
/// reports config errors).
pub fn read_config(config_path: Option<&str>) -> Option<Value> {
    let path = config_path
        .map(|p| p.to_string())
        .unwrap_or_else(default_config_path);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
}

fn default_config_path() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    Path::new(&home)
        .join(".config/hermes-sessions/config.json")
        .to_string_lossy()
        .to_string()
}

fn run_interactive(bridge_cmd: BridgeCommand, config_path: Option<String>) -> anyhow::Result<()> {
    let mut guard = crate::terminal::TerminalGuard::new()?;
    // round 9 hs-ui hook (B10): the exit-time draft save runs synchronously.
    let store_cmd = bridge_cmd.clone();
    let client = BridgeClient::spawn(bridge_cmd, BRIDGE_TIMEOUT);
    let clipboard = crate::clipboard::ClipboardClient::spawn();
    let mut app = App::new();
    app.config_path = config_path;
    // The input box talks over a long-lived `hermes acp`; it falls back to
    // the one-shot `--turn` per thread when that agent cannot start.
    app.compose.acp = std::env::var_os("HERMES_SESSIONS_NO_ACP").is_none();
    app.compose.attn.notify = notifications_enabled(app.config_path.as_deref());
    app.conn.prewarm = prewarm_enabled(app.config_path.as_deref()); // r11-conn
    // r12-look: accessibility, per-host look, quick dials, welcome card.
    let (look, look_warnings) = crate::theme::LookConfig::load(
        &app.config_path.clone().unwrap_or_else(default_config_path),
        crate::term_signal::process_env,
    );
    app.compose.anim = crate::activity::AnimStyle::detect(
        animations_enabled(app.config_path.as_deref()) && !look.reduced_motion,
        crate::term_signal::process_env,
    );
    app.compose.anim.ascii |= look.render.glyphs == crate::theme::GlyphMode::Ascii;
    app.compose.anim.truecolor &= look.render.color == crate::theme::ColorMode::Full;
    crate::activity::set_reduced_motion(look.reduced_motion);
    app.look.config = look;
    if let Some(warning) = look_warnings.into_iter().next() {
        app.status = StatusMessage::Error(warning);
    }
    let (send_key, send_key_warning) = send_key_config(app.config_path.as_deref());
    app.compose.edit.send_key = send_key;
    app.compose.edit.ctrl_enter_reported = crate::terminal::keyboard_enhanced();
    if let Some(warning) = send_key_warning {
        app.status = StatusMessage::Error(warning);
    }
    // r12-attn: stale marker, stuck card, focus switch and user hook.
    let (alert_cfg, alert_warning) =
        crate::app::alert_config(read_config(app.config_path.as_deref()).as_ref());
    app.apply_alert_config(alert_cfg);
    if let Some(warning) = alert_warning {
        app.status = StatusMessage::Error(warning);
    }
    app.compose.image_reader = Some(crate::image_paste::read_clipboard_png);
    // round 9 hs-ui hook (B9/B10): drafts and last-read markers use the
    // bridge's private box store in the interactive app only.
    app.hosts.box_store = true;
    // r11: slash candidates are fetched (and the private cache read) when
    // a box opens, in the interactive app only.
    app.compose.slash.fetch = true;
    // osascript can sit on a permission prompt: never on the UI thread.
    app.guards.image_async = true;
    let (image_tx, image_rx) = std::sync::mpsc::channel();
    if let Some(state) = crate::preferences::UiState::load(app.config_path.as_deref()) {
        app.restore_ui_state(state);
    }
    if let Some(state) = crate::library::LibraryState::load(app.config_path.as_deref()) {
        app.library_state = state;
    }
    // r12-nav: saved views and mutes (private 0600 file); saved on change.
    if let Some(store) = crate::nav_state::NavStore::load(app.config_path.as_deref()) {
        app.nav.store = store;
    }
    app.nav.persist = true;
    // r13-btw: fork-session markers (ids only, private 0600 file).
    if let Some(store) = crate::app::BtwStore::load(app.config_path.as_deref()) {
        app.btw.store = store;
    }
    app.btw.persist = true;
    let ascii_title = crate::term_signal::ascii_title(crate::term_signal::process_env);
    let mut last_title: Option<String> = None;
    let initial_size = guard.terminal.size()?;
    app.set_viewport(initial_size.width, initial_size.height);

    guard.terminal.draw(|frame| crate::ui::draw(frame, &app))?;
    for effect in app.initial_load() {
        if let Some(error) = dispatch(&client, &clipboard, effect) {
            app.status = StatusMessage::Error(error);
        }
    }

    let mut gate = crate::redraw::RedrawGate::new();
    loop {
        // Anything that may change the screen; otherwise only the heartbeat draws.
        let mut changed = false;
        // Wait no longer than the next heartbeat (100 ms at most), so the
        // animated status line keeps its ~10 fps without busy-looping.
        let wait = gate
            .until_due(Instant::now(), app.redraw_heartbeat())
            .clamp(Duration::from_millis(10), Duration::from_millis(100));
        if crossterm::event::poll(wait)? {
            // Everything already readable is handled before the next frame,
            // so a paste typed in as keys keeps its real (sub-8 ms) spacing
            // instead of one key per redraw.
            for _ in 0..MAX_EVENTS_PER_FRAME {
                changed = true;
                let event = crossterm::event::read()?;
                for effect in handle_terminal_event_at(&mut app, event, Instant::now()) {
                    if let Some(error) = dispatch(&client, &clipboard, effect) {
                        app.status = StatusMessage::Error(error);
                    }
                }
                if app.compose.edit.editor_request.is_some()
                    || !crossterm::event::poll(Duration::ZERO)?
                {
                    break;
                }
            }
        }

        if let Some(text) = app.take_editor_request() {
            let result = edit_externally(&mut guard, &text);
            app.apply_editor_result(result);
            changed = true;
            // The editor owned the window title while it ran.
            last_title = None;
        }

        if let Some((token, read)) = app.take_image_request(Instant::now()) {
            spawn_image_read(token, read, image_tx.clone());
        }
        while let Ok((token, result)) = image_rx.try_recv() {
            changed = true;
            app.finish_clipboard_image(token, result);
        }
        changed |= app.expire_guards(Instant::now());

        if app.hosts.diag.is_some() {
            let warm = client.warm_scopes(); // r11-conn
            changed |= warm != app.conn.warm;
            app.conn.warm = warm;
        }
        for effect in app.tick(Instant::now()) {
            changed = true;
            if let Some(error) = dispatch(&client, &clipboard, effect) {
                app.status = StatusMessage::Error(error);
            }
        }

        while let Some(outcome) = client.try_recv() {
            changed = true;
            app.apply_outcome(outcome);
        }
        while let Some(result) = clipboard.try_recv() {
            changed = true;
            app.status = match result {
                Ok(label) => StatusMessage::Info(label),
                Err(error) => StatusMessage::Error(error),
            };
        }

        guard.set_mouse_capture(app.mouse_enabled)?;
        if gate.should_draw_every(Instant::now(), changed, app.redraw_heartbeat()) {
            guard.terminal.draw(|frame| crate::ui::draw(frame, &app))?;
        }
        let title = app.terminal_title(ascii_title);
        if last_title.as_deref() != Some(title.as_str()) {
            crate::terminal::write_title(guard.terminal.backend_mut(), &title)?;
            last_title = Some(title);
        }

        if app.should_quit {
            break;
        }
    }

    // round 9 hs-ui hook (B10): save drafts/history once on exit; a failure
    // never blocks quitting.
    if let Some(request) = app.drafts_save_request() {
        let _ = bridge::send_request(&store_cmd, &request, Duration::from_secs(5));
    }
    app.ui_state()
        .save(app.config_path.as_deref())
        .map_err(|error| {
            anyhow::anyhow!(
                "could not save UI state (configuration directory must be private): {error}"
            )
        })?;
    app.save_reader_position();
    app.library_state
        .save(app.config_path.as_deref())
        .map_err(|error| anyhow::anyhow!("could not save library state: {error}"))?;
    Ok(())
}

/// Runs one clipboard image read on its own thread. The reader bounds its
/// own children; the app stops waiting after its timeout and drops a late
/// result by token.
pub fn spawn_image_read(
    token: u64,
    read: crate::app::ImageReaderFn,
    tx: std::sync::mpsc::Sender<(u64, Result<Vec<u8>, String>)>,
) {
    std::thread::spawn(move || {
        let _ = tx.send((token, read()));
    });
}

/// Events handled per frame at most (a long burst still redraws).
const MAX_EVENTS_PER_FRAME: usize = 1024;

/// Ctrl-X Ctrl-E: hands the terminal to `$VISUAL`/`$EDITOR` on the draft
/// and takes it back, whatever the editor did.
fn edit_externally(
    guard: &mut crate::terminal::TerminalGuard,
    text: &str,
) -> Result<String, String> {
    let argv = crate::external_editor::editor_argv_from_env()?;
    guard
        .suspend()
        .map_err(|e| format!("端末を切り替えられなかった: {e}"))?;
    let result = crate::external_editor::run_editor(&argv, text);
    guard
        .resume()
        .map_err(|e| format!("端末を戻せなかった: {e}"))?;
    result
}

fn dispatch(
    client: &BridgeClient,
    clipboard: &crate::clipboard::ClipboardClient,
    effect: Effect,
) -> Option<String> {
    match effect {
        Effect::Submit(job) => client.submit(job),
        Effect::CopyClipboard(item) => return clipboard.submit(item).err(),
        Effect::StartTurn(id, request) => client.start_turn(id, request),
        Effect::AcpOpen(id, epoch, open) => client.acp_open(id, epoch, open),
        Effect::AcpSend(id, epoch, op) => client.acp_send(id, epoch, op),
        Effect::AcpClose(id) => client.acp_close(id),
        // r11-conn: prewarm; the client enforces the pool bounds.
        Effect::AcpWarm {
            connection_id,
            profile,
            config_path,
            evict,
        } => {
            client.acp_warm(&connection_id, &profile, config_path.as_deref(), evict);
        }
        Effect::Notify(n) => crate::notify::deliver(n),
        Effect::Hook(argv) => crate::notify::run_hook(argv), // r12-attn
        Effect::Quit => {}
    }
    None
}

/// Routes one terminal key event to the app, handling Ctrl-C *before* any
/// mode-specific logic. Previously Ctrl-C was translated into a plain `q`
/// `KeyCode` and forwarded through `App::handle_key`, which only means
/// "quit" in `Normal` mode; in `Search` or `Rename` mode that same `q`
/// character is just typed into the text field the user is editing, so
/// Ctrl-C silently did nothing but insert a letter. This function sets
/// `should_quit` directly instead, which is unconditional regardless of
/// mode, and the main loop's existing `if app.should_quit { break; }`
/// still runs the `TerminalGuard`'s `Drop` (restoring the real terminal) on
/// the way out exactly as a normal quit does.
pub fn handle_terminal_key(app: &mut App, key_event: crossterm::event::KeyEvent) -> Vec<Effect> {
    handle_terminal_key_at(app, key_event, Instant::now())
}

/// [`handle_terminal_key`] for a key read at `now` (the double-press quit
/// window is timed from it).
pub fn handle_terminal_key_at(
    app: &mut App,
    key_event: crossterm::event::KeyEvent,
    now: Instant,
) -> Vec<Effect> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let mut key_event = key_event;
    let modifiers = key_event.modifiers;
    // Full-width ASCII from an IME acts as its half-width key in the list
    // and help *before* any routing, so `ｑ` meets the same quit guard as `q`.
    if (modifiers - KeyModifiers::SHIFT).is_empty() {
        key_event.code = app.ime_key(key_event.code);
    }
    // The queue panel takes every key while it is in front (Ctrl-C only
    // closes it: it never cancels the reply or drops the queue).
    if let Some(effects) = app.queue_panel_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    // r12-look: the stash list takes every key (Ctrl-C only closes it).
    if let Some(effects) = app.look_sheet_key(key_event.code, modifiers, now) {
        app.disarm_quit();
        return effects;
    }
    // r10-b: the recovery view and the turn panel take every key the same
    // way (Ctrl-C only closes them).
    if let Some(effects) = app.r10b_overlay_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    // r10-c: the box outline (Ctrl-X O) takes every key while in front.
    if let Some(effects) = app.box_outline_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    // r10-a: the drawer / outgoing preview / handoff chooser take every key
    // while in front (Ctrl-C only closes them).
    if let Some(effects) = app.input_sheet_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    // r11-conn: the action sheet (やり直し / 分岐 / 直して送る) takes every
    // key while in front (Ctrl-C only closes it, sending nothing).
    if let Some(effects) = app.conn_sheet_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    // r13-btw: the /btw side sheet takes every key while in front (Esc /
    // Ctrl-C close it, cancelling a running side question).
    if let Some(effects) = app.btw_sheet_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    // r12-attn: the attention inbox takes every key while in front (Ctrl-C
    // only closes it; it never answers or sends).
    if let Some(effects) = app.inbox_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    // r13-diff: the diff sheet takes every key while in front (Ctrl-C only
    // closes it; it never sends).
    if let Some(effects) = app.diff_sheet_key(key_event.code, modifiers) {
        app.disarm_quit();
        return effects;
    }
    let is_ctrl_c =
        key_event.code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL);
    let is_q = key_event.code == KeyCode::Char('q')
        && (modifiers - KeyModifiers::SHIFT).is_empty()
        && app.mode == Mode::Normal;
    let armed = app.quit_armed();
    if !(is_ctrl_c && armed == Some(QuitKey::CtrlC) || is_q && armed == Some(QuitKey::Q)) {
        app.disarm_quit();
    }
    if is_q {
        // Idle: quits at once as before. Busy: the first press only warns.
        if !app.request_quit(QuitKey::Q, now) {
            return Vec::new();
        }
        return app.handle_key(key_event.code);
    }
    // The input box's own Ctrl/Alt keys (readline kills, Ctrl-R/S/V,
    // Alt+↑); Ctrl-C keeps its cancel-then-quit path below.
    // r10-a: a plain `c` right after Ctrl-X is the handoff chord.
    let chord_c = app.compose.edit.chord && !modifiers.contains(KeyModifiers::CONTROL);
    if key_event.code == KeyCode::Char('c') && !chord_c {
        // `c` skips the box's own key handling, so it must also end a
        // pending Ctrl-X chord or the chord would eat the following key.
        app.compose.edit.chord = false;
    } else if let Some(effects) = app.compose_modified_key(key_event.code, modifiers) {
        return effects;
    }
    // Alt+Enter is the newline that works without keyboard enhancement, so
    // it is taken before the Alt gate below drops Alt chords.
    if app.mode == Mode::Compose
        && (key_event.code == KeyCode::Enter
            && modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
            || key_event.code == KeyCode::Char('j') && modifiers.contains(KeyModifiers::CONTROL))
    {
        app.compose_newline();
        return Vec::new();
    }
    // `send_key = "ctrl-enter"`: Enter is a newline and Ctrl-Enter (when the
    // terminal tells them apart) does what Enter does in Enter mode.
    if app.mode == Mode::Compose && key_event.code == KeyCode::Enter {
        if modifiers.is_empty() && app.enter_inserts_newline() {
            app.compose_newline();
            return Vec::new();
        }
        if modifiers == KeyModifiers::CONTROL
            && app.compose.edit.send_key == crate::app::SendKey::CtrlEnter
        {
            return app.handle_key(KeyCode::Enter);
        }
    }
    if modifiers.bits() & !(KeyModifiers::CONTROL | KeyModifiers::SHIFT).bits() != 0 {
        return Vec::new();
    }
    if is_ctrl_c {
        // In the input box Ctrl-C clears the draft first, then interrupts a
        // running reply (or drops a held queue), like a CLI agent. Leaving
        // always takes a second Ctrl-C.
        if app.compose_clear_draft() {
            return Vec::new();
        }
        if let Some(effects) = app.compose_cancel() {
            return effects;
        }
        if app.request_quit(QuitKey::CtrlC, now) {
            app.should_quit = true;
        }
        return Vec::new();
    }
    // r12-nav: Shift+↑/↓ extends the list marks.
    if app.mode == Mode::Normal
        && modifiers == KeyModifiers::SHIFT
        && matches!(key_event.code, KeyCode::Up | KeyCode::Down)
    {
        app.extend_marks(key_event.code == KeyCode::Down);
        return Vec::new();
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        return match (key_event.code, app.mode) {
            (KeyCode::Char('t' | 'T'), Mode::NewSession) => app.submit_new_in_tab(),
            (KeyCode::Char('o' | 'O'), Mode::Compose) => {
                app.toggle_tool_output();
                Vec::new()
            }
            (KeyCode::Char('t' | 'T'), Mode::Compose) => {
                app.toggle_transcript_pager();
                Vec::new()
            }
            (KeyCode::Char('p' | 'P'), Mode::Compose) => {
                app.open_model_picker();
                Vec::new()
            }
            (KeyCode::Char('l' | 'L'), Mode::Compose) => {
                app.toggle_plan_tray();
                Vec::new()
            }
            (KeyCode::Char('k' | 'K'), Mode::Normal) => app.open_palette(),
            (KeyCode::Char('k' | 'K'), Mode::Palette) => app.handle_key(KeyCode::Esc),
            (KeyCode::Char('n' | 'N'), Mode::Normal) => app.open_new_wizard(),
            (KeyCode::Char('p' | 'P'), Mode::Normal) => app.open_quick_switcher(),
            (KeyCode::Char('p' | 'P'), Mode::QuickSwitch) => app.handle_key(KeyCode::Esc),
            (KeyCode::Char('l' | 'L'), Mode::QuickSwitch) => app.quick_load_more(),
            (KeyCode::Char('l' | 'L'), Mode::Reader) => app.reader_load_more(),
            (KeyCode::Char('l' | 'L'), Mode::BodySearch) => app.body_search_load_more(),
            _ => Vec::new(),
        };
    }
    app.handle_key(key_event.code)
}

/// [`handle_terminal_event`] for an event read at `now`: key timing feeds
/// the input box's paste-burst detection first (terminals without
/// bracketed paste type a paste in as keys).
pub fn handle_terminal_event_at(
    app: &mut App,
    event: crossterm::event::Event,
    now: Instant,
) -> Vec<Effect> {
    // A question brought into view by this event (box opened onto it,
    // Ctrl-X hop, the next one after an answer) must not take the keys the
    // user already typed behind it.
    let before = app.visible_ask_id();
    let effects = route_event_at(app, event, now);
    let after = app.visible_ask_id();
    if after.is_some() && after != before {
        app.arm_ask_pause(now);
    }
    app.look_filter_effects(effects) // r12-look: read-only hosts
}

fn route_event_at(app: &mut App, event: crossterm::event::Event, now: Instant) -> Vec<Effect> {
    // r12-nav: Ctrl-X `:` palette in the box; Enter replays Ctrl-X + key.
    if let crossterm::event::Event::Key(key_event) = &event
        && key_event.kind == crossterm::event::KeyEventKind::Press
        && app.box_palette_open()
    {
        let Some(c) = app.box_palette_key(key_event.code) else {
            return Vec::new();
        };
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut effects = route_event_at(
            app,
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            now,
        );
        effects.extend(route_event_at(
            app,
            Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
            now,
        ));
        return effects;
    }
    // r12-look: any key closes the welcome-back card and still does its job.
    if let crossterm::event::Event::Key(key_event) = &event
        && key_event.kind == crossterm::event::KeyEventKind::Press
    {
        app.look_key_closes_welcome();
    }
    if let crossterm::event::Event::Key(key_event) = &event
        && key_event.kind == crossterm::event::KeyEventKind::Press
        && let Some(effects) = app.compose_timed_key(key_event.code, key_event.modifiers, now)
    {
        app.disarm_quit();
        return effects;
    }
    match event {
        crossterm::event::Event::Key(key_event)
            if key_event.kind == crossterm::event::KeyEventKind::Press =>
        {
            handle_terminal_key_at(app, key_event, now)
        }
        other => handle_terminal_event(app, other),
    }
}

/// Routes any terminal `Event` the main loop might see: key presses go
/// through [`handle_terminal_key`] as before, and a `Resize` updates
/// [`App::set_viewport`] so geometry/focus/scroll bounds track the real
/// frame size — a resize the loop silently dropped would leave `App`
/// computing against stale dimensions (and could strand focus on a pane
/// the new, narrower frame no longer renders).
pub fn handle_terminal_event(app: &mut App, event: crossterm::event::Event) -> Vec<Effect> {
    match event {
        crossterm::event::Event::Key(key_event)
            if key_event.kind == crossterm::event::KeyEventKind::Press =>
        {
            handle_terminal_key(app, key_event)
        }
        crossterm::event::Event::Resize(width, height) => {
            app.set_viewport(width, height);
            Vec::new()
        }
        crossterm::event::Event::Paste(text) => {
            app.paste_text(&text);
            Vec::new()
        }
        crossterm::event::Event::FocusGained => {
            app.set_terminal_focus(true);
            Vec::new()
        }
        crossterm::event::Event::FocusLost => {
            app.set_terminal_focus(false);
            Vec::new()
        }
        crossterm::event::Event::Mouse(mouse) => {
            use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
            // Most terminal emulators let Shift bypass mouse reporting for
            // native text selection. Also ignore Shift events if forwarded.
            if !app.mouse_enabled || mouse.modifiers.contains(KeyModifiers::SHIFT) {
                app.drag_resize = None;
                return Vec::new();
            }
            if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                app.drag_resize = None;
                return Vec::new();
            }
            if app.mode != Mode::Normal {
                // The list's hit test only knows the list screen; elsewhere
                // the wheel follows what is in front (box, pager, sheet,
                // Reader, help) and a click may pick a popup row.
                match mouse.kind {
                    MouseEventKind::ScrollDown => {
                        app.wheel_outside_list(true, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => {
                        app.wheel_outside_list(false, mouse.column, mouse.row);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        app.click_outside_list(mouse.column, mouse.row);
                    }
                    _ => {}
                }
                return Vec::new();
            }
            if mouse.kind == MouseEventKind::Drag(MouseButton::Left) {
                app.drag_to(mouse.column);
                return Vec::new();
            }
            match (
                mouse.kind,
                crate::ui::hit_test(app, mouse.column, mouse.row),
            ) {
                (
                    MouseEventKind::Down(MouseButton::Left),
                    Some(crate::ui::MouseTarget::List(index)),
                ) => {
                    app.select_list_index(index);
                }
                (
                    MouseEventKind::Down(MouseButton::Left),
                    Some(crate::ui::MouseTarget::ResizeSources),
                ) => app.begin_resize(ResizeTarget::Sources, mouse.column),
                (
                    MouseEventKind::Down(MouseButton::Left),
                    Some(crate::ui::MouseTarget::ResizeSplit),
                ) => app.begin_resize(ResizeTarget::Split, mouse.column),
                (
                    MouseEventKind::Down(MouseButton::Left),
                    Some(crate::ui::MouseTarget::Scope(index)),
                ) => {
                    app.select_scope_index(index);
                }
                (
                    MouseEventKind::Down(MouseButton::Left),
                    Some(crate::ui::MouseTarget::Preview),
                ) => {
                    app.focus = Focus::Preview;
                }
                (MouseEventKind::ScrollDown, Some(crate::ui::MouseTarget::Preview)) => {
                    app.scroll_preview_by(3);
                }
                (MouseEventKind::ScrollUp, Some(crate::ui::MouseTarget::Preview)) => {
                    app.scroll_preview_by(-3);
                }
                (MouseEventKind::ScrollDown, Some(crate::ui::MouseTarget::List(_))) => {
                    app.scroll_list_by(3)
                }
                (MouseEventKind::ScrollUp, Some(crate::ui::MouseTarget::List(_))) => {
                    app.scroll_list_by(-3)
                }
                (MouseEventKind::ScrollDown, Some(crate::ui::MouseTarget::Scope(_))) => {
                    app.scroll_scope_by(3)
                }
                (MouseEventKind::ScrollUp, Some(crate::ui::MouseTarget::Scope(_))) => {
                    app.scroll_scope_by(-3)
                }
                _ => {}
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

/// Sanitizes an error's displayed text before it reaches a real terminal.
/// `--diagnose`/`--herdr`'s *successful* JSON output is already safe
/// (`serde_json` escapes control characters in string values), but an
/// error — including a `BridgeError::Application` message that ultimately
/// originated from a compromised or buggy bridge process — is shown via
/// plain `Display`/`Debug` formatting, with no such escaping. This is the
/// boundary that must sanitize it.
pub fn render_error_for_display(err: &anyhow::Error) -> String {
    crate::sanitize::sanitize_for_display(&err.to_string())
}
