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
use std::io::{self, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant, SystemTime};

use hypr_session_track::{
    BootSettleGuard, Config, Entry, Tracker, default_config_path, default_out_path,
    read_saved_entry_count, render_json, write_session,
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
    dry_run: bool,
    help: bool,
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

    let out = match &options.out {
        Some(path) => path.clone(),
        None => default_out()?,
    };
    log!(
        "starting (out={}, dry_run={}, settle_secs={})",
        out.display(),
        options.dry_run,
        config.boot_settle_secs
    );

    let settle_window = config.boot_settle_window();
    let mut tracker = Tracker::with_config(config);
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

    let socket = resolve_socket(options.socket.as_deref())?;
    if !socket.exists() {
        return Err(format!("event socket not found: {}", socket.display()));
    }
    log!("using event socket {}", socket.display());
    watch(&socket, &mut tracker, &out, options.dry_run, settle_window)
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

/// Loads the workspace map and the current windows from `hyprctl` TEXT output.
/// A failure is not fatal: the event stream will refill the state.
fn seed(tracker: &mut Tracker) {
    match hyprctl(&["workspaces"]) {
        Some(text) => log!(
            "seeded {} workspace address(es) from `hyprctl workspaces`",
            tracker.seed_workspaces_from_hyprctl(&text)
        ),
        None => log!("no workspace map from `hyprctl workspaces`; resolving addresses as names"),
    }
    match hyprctl(&["clients"]) {
        Some(text) => log!(
            "seeded {} window(s) from `hyprctl clients`",
            tracker.seed_from_hyprctl(&text)
        ),
        None => log!("starting empty; the event stream will refill the state"),
    }
}

/// Runs `hyprctl <args>` and returns stdout on success.
fn hyprctl(args: &[&str]) -> Option<String> {
    match Command::new("hyprctl").args(args).output() {
        Ok(output) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(output) => {
            log!(
                "`hyprctl {}` exited with {}; continuing",
                args.join(" "),
                output.status
            );
            None
        }
        Err(err) => {
            log!(
                "cannot run `hyprctl {}` ({err}); continuing",
                args.join(" ")
            );
            None
        }
    }
}

/// Follows the event socket until it closes. Every accepted change is written
/// immediately: there is no timer, so the file can never be behind reality.
fn watch(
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
    // The set currently on disk, so a no-op event does not rewrite the file.
    // Startup seeds without writing: the seed may be the pre-restore moment.
    let mut last_written: Option<Vec<Entry>> = None;
    let pre_boot_len = read_saved_entry_count(out);
    if pre_boot_len > 0 && !settle_window.is_zero() {
        log!(
            "boot settle guard active: existing session has {pre_boot_len} entries (window {}s)",
            settle_window.as_secs()
        );
    }
    let mut guard = BootSettleGuard::new(pre_boot_len, settle_window);
    let mut pending_flush = false;
    let mut timeout_active = !guard.is_settled();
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
                    if tracker.apply_event(&line) {
                        pending_flush =
                            !commit(tracker, out, dry_run, &mut last_written, &mut guard);
                        if timeout_active && guard.is_settled() {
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
                if pending_flush {
                    let entries_len = tracker.entries().len();
                    if guard.allow_write(entries_len, Instant::now()) {
                        commit(tracker, out, dry_run, &mut last_written, &mut guard);
                        pending_flush = false;
                    }
                }
                if timeout_active && (guard.is_settled() || guard.allow_write(0, Instant::now())) {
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
    if tracker.missing_pids()
        && let Some(text) = hyprctl(&["clients"])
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
        log!(
            "boot settle guard: refusing to shrink {} -> {} entries during settle window; keeping {}",
            guard.pre_boot_len(),
            entries.len(),
            out.display()
        );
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

fn default_out() -> Result<PathBuf, String> {
    default_out_path()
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
            "--dry-run" => options.dry_run = true,
            "-h" | "--help" => options.help = true,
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
        "hypr-session-track — event-sourced Hyprland session tracker\n\
         \n\
         Usage: hypr-session-track [OPTIONS]\n\
         \n\
         \x20 --once            print the JSON that would be written, then exit\n\
         \x20 --write           write the current session now (repairs a stale file), then exit\n\
         \x20 --dry-run         log the write instead of performing it\n\
         \x20 --socket PATH     use this event socket (default: $XDG_RUNTIME_DIR/hypr/<sig>/.socket2.sock)\n\
         \x20 --out PATH        write here (default: $XDG_CONFIG_HOME/hypr/saved-session.json)\n\
         \x20 --config PATH     load config file (default: $XDG_CONFIG_HOME/hypr-session-track/config.conf)\n\
         \x20 --settle-secs N   override boot_settle_secs (default: 30)\n\
         \x20 -h, --help        show this help\n"
    );
}
