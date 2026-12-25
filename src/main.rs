//! `hypr-session-track`: event-sourced Hyprland session tracker.
//!
//! Seeds from `hyprctl clients` (text, no jq), then follows
//! `$XDG_RUNTIME_DIR/hypr/<signature>/.socket2.sock` and rewrites
//! `$XDG_CONFIG_HOME/hypr/saved-session.json` on every accepted change (atomic,
//! no timer) with the full current set. The output is consumed by
//! `lua/session-restore.lua`.
//!
//! Usage: see `--help`. `--once` prints the JSON and exits without touching
//! the socket.
#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use hypr_session_track::{
    BootSettleGuard, Compositor, Config, Entry, Tracker, default_config_path, default_out_path_for,
    default_umbriel_restore_path, desktop_dirs, detect_compositor, launchable,
    parse_compositor_arg, read_saved_entry_count, render_json, resolve_restore_command, umbriel,
    write_atomic, write_session,
};

macro_rules! log {
    ($($arg:tt)*) => {{
        eprintln!("hypr-session-track: {}", format_args!($($arg)*));
    }};
}

#[derive(Default)]
struct Options {
    once: bool,
    write: bool,
    restore: bool,
    dry_run: bool,
    help: bool,
    compositor: Option<Compositor>,
    socket: Option<PathBuf>,
    out: Option<PathBuf>,
    config: Option<PathBuf>,
    settle_secs: Option<u64>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log!("fatal: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let options = parse_args(env::args().skip(1))?;
    if options.help {
        print_usage();
        return Ok(());
    }

    let mut config = load_config(options.config.as_deref())?;
    if let Some(secs) = options.settle_secs {
        config.boot_settle_secs = secs;
    }

    let compositor = options.compositor.unwrap_or_else(detect_compositor);
    let out = match &options.out {
        Some(path) => path.clone(),
        None => default_out_path_for(compositor)?,
    };

    if options.restore {
        return match compositor {
            Compositor::Umbriel => restore_umbriel(&out, options.dry_run),
            Compositor::Hyprland => Err(
                "--restore is only supported for --compositor umbriel (Hyprland uses lua/session-restore.lua)".to_string(),
            ),
        };
    }

    log!(
        "starting (compositor={}, out={}, dry_run={}, settle_secs={})",
        compositor.as_str(),
        out.display(),
        options.dry_run,
        config.boot_settle_secs
    );

    let settle_window = config.boot_settle_window();
    let mut tracker = Tracker::with_compositor(config, compositor);
    seed(&mut tracker);

    if options.once {
        io::stdout()
            .write_all(tracker.to_json().as_bytes())
            .map_err(|err| format!("cannot write to stdout: {err}"))?;
        return Ok(());
    }

    // `--write` repairs a stale file from the current session state, with the
    // same guards as the live path (never empty, keeps `.prev`), bypassing the
    // boot settle guard so manual writes always apply immediately, then exits.
    if options.write {
        let mut last = None;
        let mut guard = BootSettleGuard::disabled();
        commit(&mut tracker, &out, options.dry_run, &mut last, &mut guard);
        return Ok(());
    }

    match compositor {
        Compositor::Hyprland => {
            let socket = resolve_socket(options.socket.as_deref())?;
            if !socket.exists() {
                return Err(format!("event socket not found: {}", socket.display()));
            }
            log!("using event socket {}", socket.display());
            watch_hyprland(&socket, &mut tracker, &out, options.dry_run, settle_window)
        }
        Compositor::Umbriel => watch_umbriel(&mut tracker, &out, options.dry_run, settle_window),
    }
}

fn load_config(explicit: Option<&Path>) -> Result<Config, String> {
    if let Some(path) = explicit {
        let config = Config::load(path)?;
        log!("loaded config {}", path.display());
        return Ok(config);
    }
    let default_path = default_config_path()?;
    if default_path.exists() {
        let config = Config::load(&default_path)?;
        log!("loaded config {}", default_path.display());
        return Ok(config);
    }
    Ok(Config::default())
}

/// Loads the workspace map and the current windows from the active compositor.
/// A failure is not fatal: the event stream will refill the state.
fn seed(tracker: &mut Tracker) {
    match tracker.compositor() {
        Compositor::Hyprland => seed_hyprland(tracker),
        Compositor::Umbriel => seed_umbriel(tracker),
    }
}

fn seed_hyprland(tracker: &mut Tracker) {
    match run_cli("hyprctl", &["workspaces"]) {
        Some(text) => log!(
            "seeded {} workspace address(es) from `hyprctl workspaces`",
            tracker.seed_workspaces_from_hyprctl(&text)
        ),
        None => log!("no workspace map from `hyprctl workspaces`; resolving addresses as names"),
    }
    match run_cli("hyprctl", &["clients"]) {
        Some(text) => log!(
            "seeded {} window(s) from `hyprctl clients`",
            tracker.seed_from_hyprctl(&text)
        ),
        None => log!("starting empty; the event stream will refill the state"),
    }
}

fn seed_umbriel(tracker: &mut Tracker) {
    if let Some(json) = run_cli("umbriel", &["workspaces", "--json"]) {
        match tracker.seed_umbriel_workspaces(&json) {
            Ok(count) => log!("seeded {count} workspace(s) from `umbriel workspaces --json`"),
            Err(err) => log!("failed to parse `umbriel workspaces --json`: {err}"),
        }
    }
    if let Some(json) = run_cli("umbriel", &["windows", "--json"]) {
        match tracker.seed_umbriel_windows(&json) {
            Ok(count) => log!("seeded {count} window(s) from `umbriel windows --json`"),
            Err(err) => log!("failed to parse `umbriel windows --json`: {err}"),
        }
    }
}

/// Runs `<program> <args>` and returns stdout on success.
fn run_cli(program: &str, args: &[&str]) -> Option<String> {
    match Command::new(program).args(args).output() {
        Ok(output) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(output) => {
            log!(
                "`{program} {}` exited with {}; continuing",
                args.join(" "),
                output.status
            );
            None
        }
        Err(err) => {
            log!(
                "cannot run `{program} {}` ({err}); continuing",
                args.join(" ")
            );
            None
        }
    }
}

fn init_boot_guard(out: &Path, settle_window: Duration) -> BootSettleGuard {
    let pre_boot_len = read_saved_entry_count(out);
    if pre_boot_len > 0 && !settle_window.is_zero() {
        log!(
            "boot settle guard active: existing session has {pre_boot_len} entries (window {}s)",
            settle_window.as_secs()
        );
    }
    BootSettleGuard::new(pre_boot_len, settle_window)
}

struct WatchState<'a> {
    tracker: &'a mut Tracker,
    out: &'a Path,
    dry_run: bool,
    last_written: Option<Vec<Entry>>,
    guard: BootSettleGuard,
    pending_flush: bool,
}

impl<'a> WatchState<'a> {
    fn new(
        tracker: &'a mut Tracker,
        out: &'a Path,
        dry_run: bool,
        settle_window: Duration,
    ) -> Self {
        Self {
            tracker,
            out,
            dry_run,
            last_written: None,
            guard: init_boot_guard(out, settle_window),
            pending_flush: false,
        }
    }

    fn commit_now(&mut self) {
        self.pending_flush = !commit(
            self.tracker,
            self.out,
            self.dry_run,
            &mut self.last_written,
            &mut self.guard,
        );
    }

    fn flush_if_settled(&mut self) {
        if self.pending_flush {
            let entries_len = self.tracker.entries().len();
            if self.guard.allow_write(entries_len, Instant::now()) {
                commit(
                    self.tracker,
                    self.out,
                    self.dry_run,
                    &mut self.last_written,
                    &mut self.guard,
                );
                self.pending_flush = false;
            }
        }
    }
}

/// Follows the Hyprland event socket until it closes. Every accepted change is
/// written immediately: there is no timer, so the file can never be behind reality.
fn watch_hyprland(
    socket: &Path,
    tracker: &mut Tracker,
    out: &Path,
    dry_run: bool,
    settle_window: Duration,
) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|err| format!("cannot connect to {}: {err}", socket.display()))?;
    log!("connected; every accepted change is written immediately");

    let mut buffer = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    let mut state = WatchState::new(tracker, out, dry_run, settle_window);
    let mut timeout_active = !state.guard.is_settled();
    if timeout_active && let Err(err) = stream.set_read_timeout(Some(Duration::from_secs(2))) {
        log!("cannot set read timeout: {err}");
        timeout_active = false;
    }

    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return Err("compositor closed the event socket".to_string()),
            Ok(count) => {
                pending.extend_from_slice(&buffer[..count]);
                while let Some(position) = pending.iter().position(|byte| *byte == b'\n') {
                    let raw: Vec<u8> = pending.drain(..=position).collect();
                    let line = String::from_utf8_lossy(&raw[..raw.len().saturating_sub(1)]);
                    if state.tracker.apply_event(&line) {
                        state.commit_now();
                        if timeout_active && state.guard.is_settled() {
                            if let Err(err) = stream.set_read_timeout(None) {
                                log!("cannot clear read timeout: {err}");
                            }
                            timeout_active = false;
                        }
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                state.flush_if_settled();
                if timeout_active
                    && (state.guard.is_settled() || state.guard.allow_write(0, Instant::now()))
                {
                    if let Err(err) = stream.set_read_timeout(None) {
                        log!("cannot clear read timeout: {err}");
                    }
                    timeout_active = false;
                }
            }
            Err(err) => return Err(format!("read error on {}: {err}", socket.display())),
        }
    }
}

/// Follows `umbriel subscribe windows,workspaces` NDJSON stream until it closes.
fn watch_umbriel(
    tracker: &mut Tracker,
    out: &Path,
    dry_run: bool,
    settle_window: Duration,
) -> Result<(), String> {
    let mut child = Command::new("umbriel")
        .args(["subscribe", "windows,workspaces"])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| format!("cannot spawn `umbriel subscribe windows,workspaces`: {err}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "umbriel subscribe stdout was not piped".to_string())?;
    log!("connected to `umbriel subscribe windows,workspaces`");

    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    if tx.send(Ok(text)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(format!("read error from umbriel subscribe: {err}")));
                    break;
                }
            }
        }
    });

    let mut state = WatchState::new(tracker, out, dry_run, settle_window);

    loop {
        let msg = if state.guard.is_settled() {
            match rx.recv() {
                Ok(item) => Some(item),
                Err(_) => break,
            }
        } else {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(item) => Some(item),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };

        match msg {
            Some(Ok(line)) => match state.tracker.apply_umbriel_event(&line) {
                Ok(true) => state.commit_now(),
                Ok(false) => {}
                Err(err) => log!("ignoring malformed subscribe line: {err}"),
            },
            Some(Err(err)) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
            None => {
                state.flush_if_settled();
                let _ = state.guard.allow_write(0, Instant::now());
            }
        }
    }

    let status = child
        .wait()
        .map_err(|err| format!("wait failed on umbriel subscribe: {err}"))?;
    Err(format!("`umbriel subscribe` exited with {status}"))
}

/// Writes the current set when it differs from the last written one.
/// Refuses to replace a non-empty file with an empty list, and refuses to
/// shrink an existing pre-boot session during the boot settle window.
/// Returns `false` when deferred by [`BootSettleGuard`].
fn commit(
    tracker: &mut Tracker,
    out: &Path,
    dry_run: bool,
    last: &mut Option<Vec<Entry>>,
    guard: &mut BootSettleGuard,
) -> bool {
    // `openwindow` carries no PID: fill the gaps so the command chain can read
    // /proc. Membership still comes from the events, never from this read.
    if tracker.compositor() == Compositor::Hyprland
        && tracker.missing_pids()
        && let Some(text) = run_cli("hyprctl", &["clients"])
    {
        let filled = tracker.merge_pids(&text);
        if filled > 0 {
            log!("resolved {filled} window pid(s) for command lookup");
        }
    }

    let entries = tracker.entries();
    if entries.is_empty() {
        log!(
            "refusing to write an empty session ({} tracked window(s)); keeping {}",
            tracker.len(),
            out.display()
        );
        return true;
    }
    if !guard.allow_write(entries.len(), Instant::now()) {
        if guard.should_log_refusal(entries.len()) {
            log!(
                "boot settle guard: refusing to shrink {} -> {} entries during settle window; keeping {}",
                guard.pre_boot_len(),
                entries.len(),
                out.display()
            );
        }
        return false;
    }
    if last.as_deref() == Some(entries.as_slice()) {
        return true;
    }

    if dry_run {
        let summary: Vec<String> = entries
            .iter()
            .map(|entry| format!("{}={}", entry.workspace, entry.cmd))
            .collect();
        log!(
            "dry-run: would write {} entries: {}",
            entries.len(),
            summary.join(", ")
        );
        *last = Some(entries);
        return true;
    }

    match write_session(out, &render_json(&entries)) {
        Ok(()) => {
            log!("wrote {} entries to {}", entries.len(), out.display());
            *last = Some(entries);
        }
        // Not fatal: the next event retries with the then-current set.
        Err(err) => log!("write failed: {err}"),
    }
    true
}

fn clear_restore_rules(restore_path: &Path, dry_run: bool) -> Result<(), String> {
    if dry_run {
        log!("dry-run: would clear {}", restore_path.display());
        return Ok(());
    }
    write_atomic(restore_path, "", false)
        .map_err(|err| format!("cannot clear {}: {err}", restore_path.display()))
}

fn restore_umbriel(session_path: &Path, dry_run: bool) -> Result<(), String> {
    let restore_path = default_umbriel_restore_path()?;
    if !session_path.exists() {
        clear_restore_rules(&restore_path, dry_run)?;
        log!(
            "no saved session at {}; nothing to restore",
            session_path.display()
        );
        return Ok(());
    }
    let content = fs::read_to_string(session_path)
        .map_err(|err| format!("cannot read {}: {err}", session_path.display()))?;
    let entries = umbriel::parse_saved_session(&content)
        .map_err(|err| format!("invalid {}: {err}", session_path.display()))?;
    if entries.is_empty() {
        clear_restore_rules(&restore_path, dry_run)?;
        log!(
            "saved session {} is empty; nothing to restore",
            session_path.display()
        );
        return Ok(());
    }

    let toml = umbriel::generate_session_restore_toml(&entries);
    let dirs = desktop_dirs();

    if dry_run {
        log!(
            "dry-run: would write {} ({} bytes) and reload Umbriel config",
            restore_path.display(),
            toml.len()
        );
        for entry in &entries {
            match resolve_restore_command(entry, &dirs, &launchable) {
                Some(cmd) => log!("dry-run: would run `umbriel msg spawn {}`", cmd),
                None => log!(
                    "dry-run: would skip unlaunchable `{}` (class {})",
                    entry.cmd,
                    entry.class
                ),
            }
        }
        return Ok(());
    }

    write_atomic(&restore_path, &toml, false)
        .map_err(|err| format!("cannot write {}: {err}", restore_path.display()))?;
    log!(
        "wrote {} rule(s) to {}",
        entries.len(),
        restore_path.display()
    );

    let validate = Command::new("umbriel")
        .args(["config", "validate"])
        .output();
    let valid = match validate {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            log!(
                "`umbriel config validate` failed ({}): {}; clearing {}",
                out.status,
                stderr.trim(),
                restore_path.display()
            );
            false
        }
        Err(err) => {
            log!(
                "cannot run `umbriel config validate` ({err}); clearing {}",
                restore_path.display()
            );
            false
        }
    };
    if !valid {
        if let Err(err) = write_atomic(&restore_path, "", false) {
            log!("failed to clear {}: {err}", restore_path.display());
        }
        return Err(
            "umbriel config validation failed for generated session-restore.toml".to_string(),
        );
    }

    let reload = Command::new("umbriel")
        .args(["msg", "config-reload"])
        .output()
        .map_err(|err| format!("cannot run `umbriel msg config-reload`: {err}"))?;
    if !reload.status.success() {
        let stderr = String::from_utf8_lossy(&reload.stderr);
        return Err(format!(
            "`umbriel msg config-reload` failed ({}): {}",
            reload.status,
            stderr.trim()
        ));
    }

    for entry in &entries {
        let Some(cmd) = resolve_restore_command(entry, &dirs, &launchable) else {
            log!(
                "warning: skipping unlaunchable `{}` (class {}, workspace {})",
                entry.cmd,
                entry.class,
                entry.workspace
            );
            continue;
        };
        if cmd != entry.cmd {
            log!(
                "rescued `{}` -> `{}` via desktop entry (class {})",
                entry.cmd,
                cmd,
                entry.class
            );
        }
        match Command::new("umbriel")
            .args(["msg", "spawn", &cmd])
            .output()
        {
            Ok(out) if out.status.success() => {
                log!("spawned `{}` (workspace {})", cmd, entry.workspace);
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                log!(
                    "failed to spawn `{}` ({}): {}",
                    cmd,
                    out.status,
                    stderr.trim()
                );
            }
            Err(err) => {
                log!("cannot run `umbriel msg spawn {}`: {err}", cmd);
            }
        }
    }
    Ok(())
}

/// Resolves the event socket: explicit flag, then `$HYPRLAND_INSTANCE_SIGNATURE`
/// (only when its socket still exists), then the newest instance directory
/// under `$XDG_RUNTIME_DIR/hypr`.
fn resolve_socket(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_string())?;
    let base = runtime.join("hypr");
    match env::var("HYPRLAND_INSTANCE_SIGNATURE") {
        Ok(value) if !value.trim().is_empty() => {
            let candidate = base.join(value.trim()).join(".socket2.sock");
            if candidate.exists() {
                return Ok(candidate);
            }
            // A stale signature (runtime dir recreated, previous session) must
            // not win over the instance that actually owns a live socket.
            log!("$HYPRLAND_INSTANCE_SIGNATURE has no live socket; using the newest instance");
        }
        _ => {}
    }
    Ok(base.join(newest_instance(&base)?).join(".socket2.sock"))
}

/// Newest instance directory that actually exposes `.socket2.sock`.
fn newest_instance(base: &Path) -> Result<String, String> {
    let entries =
        fs::read_dir(base).map_err(|err| format!("cannot list {}: {err}", base.display()))?;
    let mut candidates: Vec<(SystemTime, String)> = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("cannot read entry under {}: {err}", base.display()))?;
        let path = entry.path();
        if !path.is_dir() || !path.join(".socket2.sock").exists() {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        candidates.push((modified, entry.file_name().to_string_lossy().into_owned()));
    }
    candidates.sort_by_key(|right| std::cmp::Reverse(right.0));
    match candidates.into_iter().next() {
        Some((_, name)) => Ok(name),
        None => Err(format!("no Hyprland instance under {}", base.display())),
    }
}

fn parse_args<I: Iterator<Item = String>>(mut args: I) -> Result<Options, String> {
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--once" => options.once = true,
            "--write" => options.write = true,
            "--restore" => options.restore = true,
            "--dry-run" => options.dry_run = true,
            "-h" | "--help" => options.help = true,
            "--compositor" => {
                let raw = args
                    .next()
                    .ok_or("--compositor requires auto|hyprland|umbriel")?;
                options.compositor = parse_compositor_arg(&raw)?;
            }
            "--socket" => {
                options.socket = Some(PathBuf::from(
                    args.next().ok_or("--socket requires a path")?,
                ));
            }
            "--out" => {
                options.out = Some(PathBuf::from(args.next().ok_or("--out requires a path")?));
            }
            "--config" => {
                options.config = Some(PathBuf::from(
                    args.next().ok_or("--config requires a path")?,
                ));
            }
            "--settle-secs" => {
                let raw = args.next().ok_or("--settle-secs requires a number")?;
                let secs = raw
                    .parse::<u64>()
                    .map_err(|err| format!("invalid --settle-secs {raw:?}: {err}"))?;
                options.settle_secs = Some(secs);
            }
            other => return Err(format!("unknown argument {other:?} (see --help)")),
        }
    }
    Ok(options)
}

fn print_usage() {
    println!(
        "hypr-session-track — event-sourced Hyprland & Umbriel session tracker\n\
         \n\
         Usage: hypr-session-track [OPTIONS]\n\
         \n\
         \x20 --compositor C    auto, hyprland, or umbriel (default: auto)\n\
         \x20 --once            print the JSON that would be written, then exit\n\
         \x20 --write           write the current session now (repairs a stale file), then exit\n\
         \x20 --restore         restore saved session (Umbriel: session-restore.toml + spawn)\n\
         \x20 --dry-run         log actions instead of performing them\n\
         \x20 --socket PATH     use this Hyprland event socket\n\
         \x20 --out PATH        session JSON path (default: $XDG_CONFIG_HOME/<comp>/saved-session.json)\n\
         \x20 --config PATH     load config file (default: $XDG_CONFIG_HOME/hypr-session-track/config.conf)\n\
         \x20 --settle-secs N   override boot_settle_secs (default: 30)\n\
         \x20 -h, --help        show this help\n"
    );
}
