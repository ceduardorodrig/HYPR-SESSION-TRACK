//! Event-sourced model of the live Hyprland session.
//!
//! The tracker keeps `address -> (class, workspace address)` up to date from
//! the Hyprland event socket and resolves workspace addresses to display names
//! through a map seeded from `hyprctl workspaces` and refreshed by the
//! workspace events. It renders the JSON contract consumed by
//! `lua/session-restore.lua`:
//!
//! ```json
//! [
//!   {
//!     "workspace": "1",
//!     "cmd": "kitty",
//!     "class": "kitty"
//!   }
//! ]
//! ```
//!
//! Keys must appear as `workspace` then `cmd` (with optional `class` after),
//! all strings: the Lua restorer parses `workspace`, `cmd`, and `class`.
//!
//! Payload shapes follow Hyprland (tested on v0.57.1), where the s2 events
//! carry `addressableName()` (a workspace address) and, on the `*v2` variants,
//! `displayName()`. For a regular numbered workspace the addressable name is
//! the number itself, so both shapes coincide; for a renamed or special
//! workspace they do not, hence the address -> name map.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub mod json;
pub mod umbriel;

/// Supported Wayland compositors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compositor {
    #[default]
    Hyprland,
    Umbriel,
}

impl Compositor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hyprland => "hyprland",
            Self::Umbriel => "umbriel",
        }
    }
}

/// Parses `--compositor <auto|hyprland|umbriel>`. Returns `None` for `"auto"`.
pub fn parse_compositor_arg(raw: &str) -> Result<Option<Compositor>, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(None),
        "hyprland" => Ok(Some(Compositor::Hyprland)),
        "umbriel" => Ok(Some(Compositor::Umbriel)),
        other => Err(format!(
            "invalid --compositor {other:?}: expected auto, hyprland, or umbriel"
        )),
    }
}

/// Auto-detects the compositor from explicit env values (test seam).
/// Priority: `UMBRIEL_SOCKET` -> Umbriel, `HYPRLAND_INSTANCE_SIGNATURE` -> Hyprland.
pub fn detect_compositor_from(
    umbriel_socket: Option<&str>,
    hyprland_sig: Option<&str>,
) -> Compositor {
    if umbriel_socket.is_some_and(|v| !v.trim().is_empty()) {
        return Compositor::Umbriel;
    }
    if hyprland_sig.is_some_and(|v| !v.trim().is_empty()) {
        return Compositor::Hyprland;
    }
    Compositor::Hyprland
}

/// Auto-detects the running compositor from environment variables.
pub fn detect_compositor() -> Compositor {
    let umbriel = env::var("UMBRIEL_SOCKET").ok();
    let hyprland = env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    detect_compositor_from(umbriel.as_deref(), hyprland.as_deref())
}

/// Default boot-time settle window in seconds.
pub const DEFAULT_BOOT_SETTLE_SECS: u64 = 30;
/// How long a disappearance must last before it is saved (see [`ShrinkGate`]).
pub const DEFAULT_SHRINK_DELAY_SECS: u64 = 10;
const MAX_SHRINK_DELAY_SECS: u64 = 3600;

/// Default boot-time settle window before a smaller session may replace an
/// existing non-empty `saved-session.json`.
pub const DEFAULT_BOOT_SETTLE_WINDOW: Duration = Duration::from_secs(DEFAULT_BOOT_SETTLE_SECS);

/// Built-in compositor / portal classes filtered out of every snapshot.
/// User-specific shells (e.g. `noctalia`, `waybar`) belong in `extra_ignore_classes`.
pub const SYSTEM_CLASSES: &[&str] = &[
    "",
    "xdg-desktop-portal-hyprland",
    "xdg-desktop-portal-gtk",
    "xdg-desktop-portal-kde",
    "hyprlock",
    "hyprpolkitagent",
    "polkit-gnome-authentication-agent-1",
];

/// How windows on `special` / `special:<name>` workspaces are handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecialWorkspaceTarget {
    /// Remap special workspaces to a concrete target workspace (default `"1"`).
    MapTo(String),
    /// Preserve the special workspace name (e.g. `"special:magic"`).
    Keep,
    /// Omit windows on special workspaces from the saved session.
    Skip,
}

impl Default for SpecialWorkspaceTarget {
    fn default() -> Self {
        Self::MapTo("1".to_string())
    }
}

impl SpecialWorkspaceTarget {
    /// Parses `"1"`, `"keep"`, `"skip"`, or any non-empty workspace name.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("special_workspace_target cannot be empty".to_string());
        }
        if trimmed.eq_ignore_ascii_case("keep") {
            Ok(Self::Keep)
        } else if trimmed.eq_ignore_ascii_case("skip") {
            Ok(Self::Skip)
        } else {
            Ok(Self::MapTo(trimmed.to_string()))
        }
    }
}

/// Runtime configuration loaded from `$XDG_CONFIG_HOME/hypr-session-track/config.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub extra_ignore_classes: Vec<String>,
    pub class_commands: BTreeMap<String, String>,
    pub boot_settle_secs: u64,
    pub shrink_delay_secs: u64,
    pub special_workspace_target: SpecialWorkspaceTarget,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            extra_ignore_classes: Vec::new(),
            class_commands: BTreeMap::new(),
            boot_settle_secs: DEFAULT_BOOT_SETTLE_SECS,
            shrink_delay_secs: DEFAULT_SHRINK_DELAY_SECS,
            special_workspace_target: SpecialWorkspaceTarget::default(),
        }
    }
}

impl Config {
    /// Parses a lightweight INI/KV configuration string.
    ///
    /// Supports `#` / `;` comments, top-level or `[general]` keys
    /// (`extra_ignore_classes`, `boot_settle_secs`, `special_workspace_target`),
    /// and a `[class_commands]` section (`class = cmd`).
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut config = Self::default();
        let mut section = String::new();

        for (index, raw_line) in input.lines().enumerate() {
            let line_no = index + 1;
            let trimmed = strip_inline_comment(raw_line).trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                section = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
                if section != "general" && section != "class_commands" {
                    return Err(format!("line {line_no}: unknown section [{section}]"));
                }
                continue;
            }

            let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
                return Err(format!("line {line_no}: expected 'key = value'"));
            };
            let key = raw_key.trim();
            let val = unquote(raw_val.trim());
            if key.is_empty() {
                return Err(format!("line {line_no}: empty key"));
            }

            if section == "class_commands" {
                if val.is_empty() {
                    return Err(format!("line {line_no}: empty command for class {key:?}"));
                }
                config
                    .class_commands
                    .insert(key.to_string(), val.to_string());
                continue;
            }

            match key {
                "extra_ignore_classes" => {
                    for item in val.split(',') {
                        let class = unquote(item.trim());
                        if !class.is_empty()
                            && !config.extra_ignore_classes.iter().any(|c| c == class)
                        {
                            config.extra_ignore_classes.push(class.to_string());
                        }
                    }
                }
                "boot_settle_secs" => {
                    config.boot_settle_secs = val.parse::<u64>().map_err(|err| {
                        format!("line {line_no}: invalid boot_settle_secs {val:?}: {err}")
                    })?;
                }
                "shrink_delay_secs" => {
                    config.shrink_delay_secs = match val.parse::<u64>() {
                        Ok(secs) if secs <= MAX_SHRINK_DELAY_SECS => secs,
                        _ => {
                            return Err(format!(
                                "line {line_no}: shrink_delay_secs must be 0..={MAX_SHRINK_DELAY_SECS}, got {val:?}"
                            ));
                        }
                    };
                }
                "special_workspace_target" => {
                    config.special_workspace_target = SpecialWorkspaceTarget::parse(val)
                        .map_err(|err| format!("line {line_no}: {err}"))?;
                }
                other => {
                    return Err(format!("line {line_no}: unknown key {other:?}"));
                }
            }
        }

        Ok(config)
    }

    /// Reads and parses a configuration file from disk.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path)
            .map_err(|err| format!("cannot read config {}: {err}", path.display()))?;
        Self::parse(&content).map_err(|err| format!("invalid config {}: {err}", path.display()))
    }

    /// True when `class` belongs to built-in system classes or `extra_ignore_classes`.
    pub fn is_ignored_class(&self, class: &str) -> bool {
        is_system_class(class) || self.extra_ignore_classes.iter().any(|c| c == class)
    }

    /// Returns the boot settle window as a [`Duration`].
    pub fn boot_settle_window(&self) -> Duration {
        Duration::from_secs(self.boot_settle_secs)
    }
}

fn strip_inline_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' | ';' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote(val: &str) -> &str {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        &val[1..val.len() - 1]
    } else {
        val
    }
}

fn non_empty_env_str(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|dir| !dir.is_empty())
}

/// Resolves `$XDG_CONFIG_HOME` with fallback to `$HOME/.config`.
pub fn xdg_config_home(xdg: Option<&str>, home: Option<&str>) -> Result<PathBuf, String> {
    if let Some(dir) = non_empty_env_str(xdg) {
        return Ok(PathBuf::from(dir));
    }
    let home_dir = non_empty_env_str(home)
        .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set".to_string())?;
    Ok(PathBuf::from(home_dir).join(".config"))
}

/// Computes the default config path from explicit env values (test seam).
pub fn default_config_path_from(xdg: Option<&str>, home: Option<&str>) -> Result<PathBuf, String> {
    Ok(xdg_config_home(xdg, home)?
        .join("hypr-session-track")
        .join("config.conf"))
}

/// Computes the default output path from explicit env values (test seam).
pub fn default_out_path_from(xdg: Option<&str>, home: Option<&str>) -> Result<PathBuf, String> {
    Ok(xdg_config_home(xdg, home)?
        .join("hypr")
        .join("saved-session.json"))
}

/// Default config path: `$XDG_CONFIG_HOME/hypr-session-track/config.conf`.
pub fn default_config_path() -> Result<PathBuf, String> {
    let xdg = env::var("XDG_CONFIG_HOME").ok();
    let home = env::var("HOME").ok();
    default_config_path_from(xdg.as_deref(), home.as_deref())
}

/// Default session output path: `$XDG_CONFIG_HOME/hypr/saved-session.json`.
pub fn default_out_path() -> Result<PathBuf, String> {
    let xdg = env::var("XDG_CONFIG_HOME").ok();
    let home = env::var("HOME").ok();
    default_out_path_from(xdg.as_deref(), home.as_deref())
}

/// Default session output path for the given compositor.
pub fn default_out_path_for(compositor: Compositor) -> Result<PathBuf, String> {
    let xdg = env::var("XDG_CONFIG_HOME").ok();
    let home = env::var("HOME").ok();
    match compositor {
        Compositor::Hyprland => default_out_path_from(xdg.as_deref(), home.as_deref()),
        Compositor::Umbriel => {
            umbriel::default_umbriel_out_path_from(xdg.as_deref(), home.as_deref())
        }
    }
}

/// Default Umbriel restore rules path: `$XDG_CONFIG_HOME/umbriel/session-restore.toml`.
pub fn default_umbriel_restore_path() -> Result<PathBuf, String> {
    let xdg = env::var("XDG_CONFIG_HOME").ok();
    let home = env::var("HOME").ok();
    umbriel::default_umbriel_restore_path_from(xdg.as_deref(), home.as_deref())
}

/// One live window: its class, the workspace holding it and the PID used as a
/// last-resort source for the launch command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowState {
    pub class: String,
    pub workspace_address: String,
    pub pid: u32,
}

/// One line of the session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub workspace: String,
    pub cmd: String,
    pub class: String,
}

/// Classes with a known launcher command (built-in defaults).
const CLASS_COMMANDS: &[(&str, &str)] = &[
    ("md.obsidian.Obsidian", "obsidian"),
    ("zen", "zen-browser"),
    ("steam", "steam"),
    ("chromium", "chromium"),
    ("kitty", "kitty"),
];

/// Map class -> launcher command; `None` when unmapped.
pub fn cmd_for(class: &str) -> Option<&'static str> {
    if let Some((_, command)) = CLASS_COMMANDS.iter().find(|(known, _)| *known == class) {
        return Some(command);
    }
    // Every Steam game window shares one launcher; replaying the Proton
    // preloader from /proc would restore nothing.
    if class.starts_with("steam_app_") {
        return Some("steam");
    }
    None
}

/// True for the built-in classes filtered out of every snapshot.
pub fn is_system_class(class: &str) -> bool {
    SYSTEM_CLASSES.contains(&class)
}

/// True for `special` / `special:<name>` workspaces.
pub fn is_special_workspace(workspace: &str) -> bool {
    workspace == "special" || workspace.starts_with("special:")
}

/// Numeric ordering key: named workspaces sort last, like `tonumber? // 99`.
fn workspace_rank(workspace: &str) -> i64 {
    workspace.parse::<i64>().unwrap_or(99)
}

/// Normalizes a window address so `hyprctl` (`0xabc`) and socket events (`abc`)
/// address the same window.
pub fn normalize_addr(addr: &str) -> String {
    addr.trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .to_ascii_lowercase()
}

/// Splits `"3 (web)"` / `"special:magic (special:magic)"` into address and name.
fn split_workspace(raw: &str) -> (&str, &str) {
    let raw = raw.trim();
    match raw.find(" (") {
        Some(open) => {
            let address = raw[..open].trim();
            let name = raw[open + 2..].trim_end().trim_end_matches(')').trim();
            (address, name)
        }
        None => (raw.split_whitespace().next().unwrap_or(""), ""),
    }
}

/// Longest joined argv accepted; a pathological cmdline must stay launchable.
const MAX_COMMAND_BYTES: usize = 512;

static TRUNCATION_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Resolves the launch command for a window on the live process table.
pub fn resolve_command(class: &str, pid: u32) -> String {
    resolve_command_in(Path::new("/proc"), class, pid)
}

/// [`resolve_command`] against an arbitrary proc root (test seam).
pub fn resolve_command_in(proc_root: &Path, class: &str, pid: u32) -> String {
    resolve_command_with_config(proc_root, class, pid, &BTreeMap::new())
}

/// Resolves the launch command for a window using user `[class_commands]`
/// overrides merged over built-in defaults, then `/proc/<pid>/cmdline`,
/// `/proc/<pid>/exe`, and finally the class verbatim.
///
/// Order, first success wins:
/// 1. `[class_commands]` override from `config.conf`;
/// 2. user-dir `.desktop` override (`$XDG_DATA_HOME/applications`) before built-in
///    `cmd_for`, so user launcher flags (e.g. Steam) are preserved;
/// 3. desktop entry (`Exec=`) when the binary (or its canonical symlink target)
///    is under `/usr/lib*`, `/usr/share/`, or `/opt/`, where a packaged wrapper
///    carries env the ELF cannot start without;
/// 4. `/proc/<pid>/cmdline` argv, shell-quoted, when argv[0] is launchable
///    (or, when argv[0] / exe is inside an AppImage `/.mount_` FUSE mount,
///    replacing argv[0] with `APPIMAGE` from `/proc/<pid>/environ`);
/// 5. `/proc/<pid>/exe` (or `APPIMAGE` when exe is inside `/.mount_`);
/// 6. desktop entry fallback (`resolve_desktop_command_in`);
/// 7. the class verbatim.
///
/// Any I/O error (a process that vanished mid-read) just falls through.
pub fn resolve_command_with_config(
    proc_root: &Path,
    class: &str,
    pid: u32,
    class_commands: &BTreeMap<String, String>,
) -> String {
    resolve_command_full(proc_root, class, pid, class_commands, None, None)
}

/// [`resolve_command_with_config`] with an injectable desktop-entry search path
/// (`None` reads the real XDG application directories) and an injectable
/// "this program exists and is executable" probe (`None` stats the filesystem).
fn resolve_command_full(
    proc_root: &Path,
    class: &str,
    pid: u32,
    class_commands: &BTreeMap<String, String>,
    desktop_dirs_override: Option<&[PathBuf]>,
    launch_probe: Option<&dyn Fn(&str) -> bool>,
) -> String {
    let is_launchable =
        |program: &str| launch_probe.map_or_else(|| launchable(program), |probe| probe(program));
    if let Some(command) = class_commands.get(class) {
        return command.clone();
    }
    if let Some(command) = cmd_for(class) {
        if let Some(override_cmd) =
            user_desktop_override(desktop_dirs_override, class, command, &is_launchable)
        {
            return override_cmd;
        }
        return command.to_string();
    }
    if pid > 0 {
        let exe = read_exe(proc_root, pid);
        let exe_str = exe.as_ref().map(|p| p.to_string_lossy().into_owned());
        let exe_is_mount = exe_str.as_deref().is_some_and(is_appimage_mount);

        if let Some(mut argv) = read_cmdline(proc_root, pid) {
            if !exe_is_mount && is_launchable(&argv[0]) && !is_sandbox(&argv[0]) {
                if let Some(command) =
                    desktop_launcher(desktop_dirs_override, class, &argv[0], &is_launchable)
                {
                    return command;
                }
                if let Some(command) = join_argv(&argv) {
                    return command;
                }
            } else if (is_appimage_mount(&argv[0]) || exe_is_mount)
                && let Some(appimage) = read_appimage_env(proc_root, pid)
                && is_launchable(&appimage)
            {
                if argv[1..].iter().any(|arg| is_appimage_mount(arg)) {
                    return shell_quote(&appimage);
                }
                argv[0] = appimage;
                if let Some(command) = join_argv(&argv) {
                    return command;
                }
            }
        }
        if let Some(exe) = exe_str {
            if !is_sandbox(&exe) {
                if let Some(command) =
                    desktop_launcher(desktop_dirs_override, class, &exe, &is_launchable)
                {
                    return command;
                }
                return shell_quote(&exe);
            }
            if is_appimage_mount(&exe)
                && let Some(appimage) = read_appimage_env(proc_root, pid)
                && is_launchable(&appimage)
            {
                return shell_quote(&appimage);
            }
        }
    }
    if let Some(command) = desktop_lookup(desktop_dirs_override, class, &is_launchable) {
        return command;
    }
    class.to_string()
}

fn read_cmdline(proc_root: &Path, pid: u32) -> Option<Vec<String>> {
    let raw = fs::read(proc_root.join(pid.to_string()).join("cmdline")).ok()?;
    let argv: Vec<String> = raw
        .split(|byte| *byte == 0)
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect();
    if argv.is_empty() { None } else { Some(argv) }
}

fn read_exe(proc_root: &Path, pid: u32) -> Option<PathBuf> {
    let target = fs::read_link(proc_root.join(pid.to_string()).join("exe")).ok()?;
    if is_executable(&target) {
        Some(target)
    } else {
        None
    }
}

/// Reads `APPIMAGE=<path>` from `/proc/<pid>/environ` (NUL-delimited).
fn read_appimage_env(proc_root: &Path, pid: u32) -> Option<String> {
    let raw = fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    raw.split(|byte| *byte == 0).find_map(|chunk| {
        let entry = String::from_utf8_lossy(chunk);
        entry
            .strip_prefix("APPIMAGE=")
            .filter(|val| !val.is_empty())
            .map(str::to_string)
    })
}

/// argv[0] is usable when it is an absolute executable or a bare name on PATH.
pub fn launchable(program: &str) -> bool {
    if program.is_empty() {
        return false;
    }
    if program.contains('/') {
        return is_executable(Path::new(program));
    }
    match env::var_os("PATH") {
        Some(path) => env::split_paths(&path).any(|dir| is_executable(&dir.join(program))),
        None => false,
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

fn is_appimage_mount(program: &str) -> bool {
    program.starts_with("/tmp/.mount_") || program.contains("/.mount_")
}

/// bwrap/flatpak/AppImage FUSE shims would replay a sandbox or vanished mount, not the application.
fn is_sandbox(program: &str) -> bool {
    let base = program.rsplit('/').next().unwrap_or(program);
    base == "bwrap"
        || program.contains("/flatpak/")
        || program.contains("/bwrap")
        || is_appimage_mount(program)
}

/// Quotes one argument for the shell used by `exec_cmd`.
fn shell_quote(argument: &str) -> String {
    const SAFE: &str = "@%+=:,./-_";
    if !argument.is_empty()
        && argument
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || SAFE.contains(ch))
    {
        return argument.to_string();
    }
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('\'');
    for ch in argument.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// Joins argv with spaces, dropping arguments past [`MAX_COMMAND_BYTES`].
fn join_argv(argv: &[String]) -> Option<String> {
    let mut command = String::new();
    let mut dropped = 0;
    for argument in argv {
        let quoted = shell_quote(argument);
        let extra = if command.is_empty() {
            quoted.len()
        } else {
            quoted.len() + 1
        };
        if command.len() + extra > MAX_COMMAND_BYTES {
            dropped += 1;
            continue;
        }
        if !command.is_empty() {
            command.push(' ');
        }
        command.push_str(&quoted);
    }
    if dropped > 0 && !TRUNCATION_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "hypr-session-track: cmdline capped at {MAX_COMMAND_BYTES} bytes; dropped {dropped} argument(s)"
        );
    }
    if command.is_empty() {
        None
    } else {
        Some(command)
    }
}

/// Extracts the first POSIX-shell token from `cmd`, handling single quotes,
/// double quotes, and backslash escapes. Returns `None` on empty input or
/// unclosed quotes.
pub fn first_shell_token(cmd: &str) -> Option<String> {
    let mut chars = cmd.trim_start().chars().peekable();
    let mut token = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut started = false;

    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                started = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                started = true;
            }
            '\\' if !in_single => {
                let escaped = chars.next()?;
                if !(in_double && escaped == '\n') {
                    token.push(escaped);
                }
                started = true;
            }
            ch if ch.is_whitespace() && !in_single && !in_double => break,
            ch => {
                token.push(ch);
                started = true;
            }
        }
    }

    if in_single || in_double || !started || token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Validates a saved restore entry's command with `probe`, falling back to a
/// `.desktop` lookup for `entry.class` when the saved executable is missing.
pub fn resolve_restore_command(
    entry: &Entry,
    dirs: &[PathBuf],
    probe: &dyn Fn(&str) -> bool,
) -> Option<String> {
    if first_shell_token(&entry.cmd).is_some_and(|tok| probe(&tok)) {
        return Some(entry.cmd.clone());
    }
    resolve_desktop_command_with_probe(&entry.class, dirs, probe)
}

/// `true` for binaries under a system install prefix. Those are shipped next to
/// a wrapper or a desktop entry that carries the environment they need, so the
/// raw ELF is not a safe replay target (`/usr/lib/stremio/stremio` starts and
/// dies without `SERVER_PATH`); `/usr/bin` and user paths are left untouched.
fn is_system_install_path(program: &str) -> bool {
    program.starts_with("/usr/lib/")
        || program.starts_with("/usr/lib64/")
        || program.starts_with("/usr/share/")
        || program.starts_with("/opt/")
}

fn matches_system_install_path(program: &str) -> bool {
    if is_system_install_path(program) {
        return true;
    }
    if program.contains('/')
        && let Ok(resolved) = fs::canonicalize(program)
    {
        return is_system_install_path(&resolved.to_string_lossy());
    }
    false
}

fn desktop_lookup(
    dirs: Option<&[PathBuf]>,
    class: &str,
    probe: &dyn Fn(&str) -> bool,
) -> Option<String> {
    match dirs {
        Some(dirs) => resolve_desktop_command_with_probe(class, dirs, probe),
        None => {
            let dirs = desktop_dirs();
            resolve_desktop_command_with_probe(class, &dirs, probe)
        }
    }
}

fn user_desktop_override(
    dirs: Option<&[PathBuf]>,
    class: &str,
    builtin_cmd: &str,
    probe: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let owned;
    let user_dirs: &[PathBuf] = match dirs {
        Some(dirs) => {
            let first = dirs.first()?;
            std::slice::from_ref(first)
        }
        None => {
            let xdg_data_home = env::var("XDG_DATA_HOME").ok();
            let home = env::var("HOME").ok();
            owned = user_desktop_dir_from(xdg_data_home.as_deref(), home.as_deref())?;
            std::slice::from_ref(&owned)
        }
    };
    if let Some(cmd) = resolve_desktop_command_with_probe(class, user_dirs, probe) {
        return Some(cmd);
    }
    if class.starts_with("steam_app_") {
        return resolve_desktop_command_with_probe(builtin_cmd, user_dirs, probe);
    }
    None
}

/// Desktop-entry fallback for a window whose binary lives in a system install
/// prefix (directly or after `fs::canonicalize`): prefer the packaged launcher
/// over the ELF the wrapper execs.
fn desktop_launcher(
    dirs: Option<&[PathBuf]>,
    class: &str,
    program: &str,
    probe: &dyn Fn(&str) -> bool,
) -> Option<String> {
    if !matches_system_install_path(program) {
        return None;
    }
    desktop_lookup(dirs, class, probe)
}

fn user_desktop_dir_from(xdg_data_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = non_empty_env_str(xdg_data_home) {
        return Some(PathBuf::from(dir).join("applications"));
    }
    non_empty_env_str(home).map(|h| PathBuf::from(h).join(".local/share/applications"))
}

fn desktop_dirs_from(
    xdg_data_home: Option<&str>,
    xdg_data_dirs: Option<&str>,
    home: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(user_dir) = user_desktop_dir_from(xdg_data_home, home) {
        dirs.push(user_dir);
    }
    let configured: Vec<&str> = non_empty_env_str(xdg_data_dirs)
        .map(|val| {
            val.split(':')
                .map(str::trim)
                .filter(|dir| !dir.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !configured.is_empty() {
        for dir in configured {
            dirs.push(PathBuf::from(dir).join("applications"));
        }
    } else {
        if let Some(h) = non_empty_env_str(home) {
            dirs.push(PathBuf::from(h).join(".local/share/flatpak/exports/share/applications"));
        }
        dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
    }
    dirs
}

/// XDG application directories, in precedence order (user first).
pub fn desktop_dirs() -> Vec<PathBuf> {
    let xdg_data_home = env::var("XDG_DATA_HOME").ok();
    let xdg_data_dirs = env::var("XDG_DATA_DIRS").ok();
    let home = env::var("HOME").ok();
    desktop_dirs_from(
        xdg_data_home.as_deref(),
        xdg_data_dirs.as_deref(),
        home.as_deref(),
    )
}

/// Resolves `class` to a launch command through its desktop entry.
pub fn resolve_desktop_command_in(class: &str, dirs: &[PathBuf]) -> Option<String> {
    resolve_desktop_command_with_probe(class, dirs, &launchable)
}

/// Resolves `class` to a launch command with priority:
/// exact stem -> case-insensitive stem -> exact `StartupWMClass` ->
/// case-insensitive `StartupWMClass`, preferring `NoDisplay != true` within
/// each tier and sorting `read_dir` paths deterministically.
fn resolve_desktop_command_with_probe(
    class: &str,
    dirs: &[PathBuf],
    probe: &dyn Fn(&str) -> bool,
) -> Option<String> {
    if class.is_empty() {
        return None;
    }
    let exact = format!("{class}.desktop");
    // (tier, no_display, dir_idx) -> command
    let mut best: Option<((u8, bool, usize), String)> = None;

    for (dir_idx, dir) in dirs.iter().enumerate() {
        let Ok(content) = fs::read_to_string(dir.join(&exact)) else {
            continue;
        };
        let pairs = desktop_entry_key_values(&content);
        if let Some((cmd, no_display)) = desktop_entry_command_from_pairs(&pairs, probe) {
            if !no_display {
                return Some(cmd);
            }
            let key = (0, true, dir_idx);
            if best.as_ref().is_none_or(|(best_key, _)| key < *best_key) {
                best = Some((key, cmd));
            }
        }
    }

    for (dir_idx, dir) in dirs.iter().enumerate() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("desktop"))
            .collect();
        paths.sort();

        for path in paths {
            if path.file_name().and_then(|name| name.to_str()) == Some(exact.as_str()) {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let pairs = desktop_entry_key_values(&content);
            let wm_class = desktop_entry_value(&pairs, "StartupWMClass");
            let tier = if stem.eq_ignore_ascii_case(class) {
                1
            } else if wm_class == Some(class) {
                2
            } else if wm_class.is_some_and(|wm| wm.eq_ignore_ascii_case(class)) {
                3
            } else {
                continue;
            };
            let no_display = desktop_entry_flag(&pairs, "NoDisplay");
            let key = (tier, no_display, dir_idx);
            if best.as_ref().is_some_and(|(best_key, _)| *best_key <= key) {
                continue;
            }
            if let Some((cmd, _)) = desktop_entry_command_from_pairs(&pairs, probe) {
                best = Some((key, cmd));
            }
        }
    }

    best.map(|(_, cmd)| cmd)
}

/// One `[Desktop Entry]` group's keys we care about, or `None` for a line that
/// is not a `key = value` pair inside that group.
fn desktop_entry_key_values(content: &str) -> Vec<(&str, &str)> {
    let mut pairs = Vec::new();
    let mut in_entry = false;
    for raw in content.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            pairs.push((key.trim(), value.trim()));
        }
    }
    pairs
}

fn desktop_entry_value<'a>(pairs: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| *value)
}

fn desktop_entry_flag(pairs: &[(&str, &str)], name: &str) -> bool {
    pairs
        .iter()
        .any(|(key, value)| *key == name && value.eq_ignore_ascii_case("true"))
}

fn desktop_entry_command_from_pairs(
    pairs: &[(&str, &str)],
    probe: &dyn Fn(&str) -> bool,
) -> Option<(String, bool)> {
    if desktop_entry_flag(pairs, "Terminal") || desktop_entry_flag(pairs, "Hidden") {
        return None;
    }
    if desktop_entry_value(pairs, "Type").is_some_and(|value| value != "Application") {
        return None;
    }
    if let Some(try_exec) = desktop_entry_value(pairs, "TryExec").filter(|v| !v.is_empty())
        && !probe(try_exec)
    {
        return None;
    }
    let exec = desktop_entry_value(pairs, "Exec")?;
    let argv = parse_desktop_exec(exec)?;
    if !probe(&argv[0]) {
        return None;
    }
    let cmd = join_argv(&argv)?;
    Some((cmd, desktop_entry_flag(pairs, "NoDisplay")))
}

/// Launch command of a desktop entry, or `None` when replaying it would not
/// reproduce the window: `Terminal=true` needs a terminal wrapper,
/// `Hidden=true` disables the entry, `TryExec=` must be launchable, and a
/// non-`Application` type has no window.
#[cfg(test)]
fn desktop_entry_command(content: &str) -> Option<String> {
    let pairs = desktop_entry_key_values(content);
    desktop_entry_command_from_pairs(&pairs, &launchable).map(|(cmd, _)| cmd)
}

struct ExecToken {
    buf: String,
    pending: bool,
    dropped_field: bool,
    dropped_ci: bool,
}

impl ExecToken {
    fn new() -> Self {
        Self {
            buf: String::new(),
            pending: false,
            dropped_field: false,
            dropped_ci: false,
        }
    }

    fn push(&mut self, ch: char) {
        self.buf.push(ch);
        self.pending = true;
    }

    fn flush(&mut self, argv: &mut Vec<String>) {
        if !self.pending {
            return;
        }
        if self.dropped_field
            && (self.buf.is_empty() || self.buf.ends_with('=') || self.buf.ends_with("://"))
        {
            if self.buf.is_empty()
                && self.dropped_ci
                && argv.last().is_some_and(|prev| {
                    prev.starts_with('-') && prev.len() > 1 && !prev.contains('=')
                })
            {
                argv.pop();
            }
        } else if !self.buf.is_empty() {
            argv.push(std::mem::take(&mut self.buf));
        }
        self.buf.clear();
        self.pending = false;
        self.dropped_field = false;
        self.dropped_ci = false;
    }
}

/// Splits a desktop entry `Exec=` value into argv: double quotes group an
/// argument, `\\` escapes inside them, field codes (`%u`, `%f`, `%i`, `%c`, …)
/// are stripped cleanly (including preceding flags for `%c`/`%i`, tokens left
/// dangling at `=` or `://`, and Flatpak file-forwarding markers), and
/// unclosed quotes are rejected.
fn parse_desktop_exec(value: &str) -> Option<Vec<String>> {
    let mut argv = Vec::new();
    let mut tok = ExecToken::new();
    let mut quoted = false;
    let mut any_dropped_field = false;
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                quoted = !quoted;
                tok.pending = true;
            }
            '\\' if quoted => {
                if let Some(escaped) = chars.next() {
                    tok.push(escaped);
                }
            }
            ch if ch.is_whitespace() && !quoted => tok.flush(&mut argv),
            '%' => match chars.next() {
                Some('%') => tok.push('%'),
                Some(field_code) => {
                    tok.pending = true;
                    tok.dropped_field = true;
                    any_dropped_field = true;
                    if matches!(field_code, 'c' | 'i') {
                        tok.dropped_ci = true;
                    }
                }
                None => tok.push('%'),
            },
            ch => tok.push(ch),
        }
    }
    if quoted {
        return None;
    }
    tok.flush(&mut argv);
    if any_dropped_field {
        argv.retain(|part| !matches!(part.as_str(), "@@u" | "@@" | "--file-forwarding"));
    }
    if argv.is_empty() { None } else { Some(argv) }
}

/// Continuously maintained window set plus the workspace address -> name map.
#[derive(Debug, Default)]
pub struct Tracker {
    windows: BTreeMap<String, WindowState>,
    workspaces: BTreeMap<String, String>,
    config: Config,
    compositor: Compositor,
}

impl Tracker {
    pub fn new() -> Self {
        Self::with_config(Config::default())
    }

    pub fn with_config(config: Config) -> Self {
        Self::with_compositor(config, Compositor::Hyprland)
    }

    pub fn with_compositor(config: Config, compositor: Compositor) -> Self {
        Self {
            windows: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            config,
            compositor,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn compositor(&self) -> Compositor {
        self.compositor
    }

    /// True when `class` belongs to the active compositor's built-in system
    /// classes or `config.extra_ignore_classes`.
    pub fn is_ignored_class(&self, class: &str) -> bool {
        let builtin = match self.compositor {
            Compositor::Hyprland => SYSTEM_CLASSES,
            Compositor::Umbriel => umbriel::UMBRIEL_SYSTEM_CLASSES,
        };
        builtin.contains(&class) || self.config.extra_ignore_classes.iter().any(|c| c == class)
    }

    /// Number of tracked windows (system classes included).
    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    /// Inserts or refreshes a window.
    pub fn upsert(&mut self, addr: &str, class: &str, workspace_address: &str, pid: u32) {
        let key = normalize_addr(addr);
        if key.is_empty() || class.is_empty() || workspace_address.is_empty() {
            return;
        }
        self.windows.insert(
            key,
            WindowState {
                class: class.to_string(),
                workspace_address: workspace_address.to_string(),
                pid,
            },
        );
    }

    /// Fills the PID of an already tracked window (`openwindow` carries none).
    pub fn set_pid(&mut self, addr: &str, pid: u32) -> bool {
        match self.windows.get_mut(&normalize_addr(addr)) {
            Some(window) if pid > 0 && window.pid != pid => {
                window.pid = pid;
                true
            }
            _ => false,
        }
    }

    /// True while some window still lacks the PID needed by the command chain.
    pub fn missing_pids(&self) -> bool {
        self.windows.values().any(|window| window.pid == 0)
    }

    /// Applies `address -> pid` from `hyprctl clients` TEXT to tracked windows
    /// only: membership still comes from the event stream, so a stale read can
    /// never resurrect a closed window.
    pub fn merge_pids(&mut self, clients_text: &str) -> usize {
        let mut updated = 0;
        let mut addr: Option<&str> = None;
        for line in clients_text.lines() {
            if line.trim_start().starts_with("Window ") {
                addr = line.split_whitespace().nth(1);
                continue;
            }
            let Some(addr) = addr else { continue };
            if let Some(value) = line.trim().strip_prefix("pid:") {
                let pid = value.trim().parse::<u32>().unwrap_or(0);
                if self.set_pid(addr, pid) {
                    updated += 1;
                }
            }
        }
        updated
    }

    /// Removes a window; returns whether anything was removed.
    pub fn remove(&mut self, addr: &str) -> bool {
        self.windows.remove(&normalize_addr(addr)).is_some()
    }

    /// Points a tracked window at another workspace address.
    pub fn move_to(&mut self, addr: &str, workspace_address: &str) -> bool {
        let key = normalize_addr(addr);
        match self.windows.get_mut(&key) {
            Some(window) if !workspace_address.is_empty() => {
                let changed = window.workspace_address != workspace_address;
                window.workspace_address = workspace_address.to_string();
                changed
            }
            _ => false,
        }
    }

    /// Records (or refreshes) the display name of a workspace address.
    pub fn remember_workspace(&mut self, address: &str, name: &str) {
        if address.is_empty() {
            return;
        }
        let name = if name.is_empty() { address } else { name };
        self.workspaces
            .insert(address.to_string(), name.to_string());
    }

    /// Display name for a workspace address; the address itself when unknown.
    pub fn workspace_name(&self, address: &str) -> String {
        match self.workspaces.get(address) {
            Some(name) if !name.is_empty() => name.clone(),
            _ => address.to_string(),
        }
    }

    /// Seeds windows from the TEXT output of `hyprctl clients`:
    /// ```text
    /// Window 5623ff04bc40 -> Steam:
    ///         workspace: 3 (3)
    ///         class: steam
    /// ```
    /// The parenthesized part (display name) also fills the workspace map.
    pub fn seed_from_hyprctl(&mut self, text: &str) -> usize {
        let mut blocks: Vec<Vec<&str>> = Vec::new();
        for line in text.lines() {
            if line.trim_start().starts_with("Window ") {
                blocks.push(Vec::new());
            }
            if let Some(current) = blocks.last_mut() {
                current.push(line);
            }
        }

        let mut parsed = 0;
        for block in blocks {
            let Some(header) = block.first() else {
                continue;
            };
            let Some(addr) = header.split_whitespace().nth(1) else {
                continue;
            };
            let mut class = String::new();
            let mut workspace = String::new();
            let mut pid = 0u32;
            for line in block.iter().skip(1) {
                let trimmed = line.trim();
                if let Some(value) = trimmed.strip_prefix("class:") {
                    class = value.trim().to_string();
                } else if let Some(value) = trimmed.strip_prefix("workspace:") {
                    let (address, name) = split_workspace(value);
                    workspace = address.to_string();
                    if !name.is_empty() {
                        self.remember_workspace(address, name);
                    }
                } else if let Some(value) = trimmed.strip_prefix("pid:") {
                    pid = value.trim().parse::<u32>().unwrap_or(0);
                }
            }
            if !class.is_empty() && !workspace.is_empty() {
                self.upsert(addr, &class, &workspace, pid);
                parsed += 1;
            }
        }
        parsed
    }

    /// Seeds the workspace map from the TEXT output of `hyprctl workspaces`:
    /// `workspace 3 (web) on monitor HDMI-A-4:` (address, display name).
    pub fn seed_workspaces_from_hyprctl(&mut self, text: &str) -> usize {
        let mut parsed = 0;
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("workspace ") else {
                continue;
            };
            let Some(open) = rest.find(" (") else {
                continue;
            };
            let address = rest[..open].trim();
            let after = &rest[open + 2..];
            let name = match after.find(") on monitor") {
                Some(end) => &after[..end],
                None => after.trim_end_matches(':').trim_end_matches(')'),
            };
            self.remember_workspace(address, name.trim());
            parsed += 1;
        }
        parsed
    }

    /// Applies one socket event line. Returns true when the rendered session
    /// changed. Unknown, truncated or malformed lines are ignored: the socket is
    /// a live stream and a partial line must never take the daemon down.
    pub fn apply_event(&mut self, line: &str) -> bool {
        let line = line.trim_end_matches(['\r', '\n']);
        let Some((name, data)) = line.split_once(">>") else {
            return false;
        };
        match name {
            // openwindow>>ADDRESS,WORKSPACE_ADDRESS,CLASS,TITLE (title keeps commas)
            "openwindow" => {
                let mut fields = data.splitn(4, ',');
                let addr = fields.next().unwrap_or("");
                let workspace = fields.next().unwrap_or("");
                let class = fields.next().unwrap_or("");
                if addr.is_empty() || workspace.is_empty() || class.is_empty() {
                    return false;
                }
                self.upsert(addr, class, workspace, 0);
                true
            }
            "closewindow" | "kill" => self.remove(data.split(',').next().unwrap_or("")),
            // movewindow>>ADDRESS,WORKSPACE_ADDRESS
            "movewindow" => {
                let mut fields = data.splitn(2, ',');
                self.move_to(fields.next().unwrap_or(""), fields.next().unwrap_or(""))
            }
            // movewindowv2>>ADDRESS,WORKSPACE_ADDRESS,WORKSPACE_NAME (v0.57.1)
            "movewindowv2" => {
                let mut fields = data.splitn(3, ',');
                let addr = fields.next().unwrap_or("");
                let address = fields.next().unwrap_or("");
                let display = fields.next().unwrap_or("");
                if !display.is_empty() {
                    self.remember_workspace(address, display);
                }
                self.move_to(addr, address)
            }
            // renameworkspace>>WORKSPACE_ADDRESS,NEW_NAME
            "renameworkspace" => {
                let mut fields = data.splitn(2, ',');
                let address = fields.next().unwrap_or("");
                let new_name = match fields.next() {
                    Some(name) if !name.is_empty() => name,
                    _ => address,
                };
                let previous = self
                    .workspaces
                    .insert(address.to_string(), new_name.to_string());
                previous.as_deref() != Some(new_name)
                    && self
                        .windows
                        .values()
                        .any(|window| window.workspace_address == address)
            }
            // createworkspace>>WORKSPACE_ADDRESS
            "createworkspace" => {
                self.remember_workspace(data, data);
                false
            }
            // createworkspacev2>>WORKSPACE_ADDRESS,WORKSPACE_NAME
            "createworkspacev2" => {
                let mut fields = data.splitn(2, ',');
                self.remember_workspace(fields.next().unwrap_or(""), fields.next().unwrap_or(""));
                false
            }
            "destroyworkspace" => {
                self.workspaces.remove(data);
                false
            }
            "destroyworkspacev2" => {
                self.workspaces.remove(data.split(',').next().unwrap_or(""));
                false
            }
            // Focus bookkeeping: only the address, no window state.
            "workspace" => false,
            // workspacev2>>WORKSPACE_ADDRESS,WORKSPACE_NAME
            "workspacev2" => {
                let mut fields = data.splitn(2, ',');
                self.remember_workspace(fields.next().unwrap_or(""), fields.next().unwrap_or(""));
                false
            }
            // activespecial>>WORKSPACE_ADDRESS,MONITOR (address may be empty)
            "activespecial" => {
                let address = data.split(',').next().unwrap_or("");
                self.remember_workspace(address, address);
                false
            }
            // activespecialv2>>WORKSPACE_ADDRESS,WORKSPACE_NAME,MONITOR
            "activespecialv2" => {
                let mut fields = data.splitn(3, ',');
                self.remember_workspace(fields.next().unwrap_or(""), fields.next().unwrap_or(""));
                false
            }
            // moveworkspacev2>>WORKSPACE_ADDRESS,WORKSPACE_NAME,MONITOR
            "moveworkspacev2" => {
                let mut fields = data.splitn(3, ',');
                self.remember_workspace(fields.next().unwrap_or(""), fields.next().unwrap_or(""));
                false
            }
            // moveworkspace, focusedmon, activewindow, windowtitle, fullscreen, ...
            _ => false,
        }
    }

    /// Replaces the workspace map from a full snapshot of `(id, display_name)` pairs.
    pub fn replace_workspaces(
        &mut self,
        pairs: impl IntoIterator<Item = (String, String)>,
    ) -> usize {
        self.workspaces.clear();
        for (address, name) in pairs {
            self.remember_workspace(&address, &name);
        }
        self.workspaces.len()
    }

    /// Replaces the tracked window set from a full snapshot of `(id, class, workspace, pid)`.
    pub fn replace_windows(
        &mut self,
        windows: impl IntoIterator<Item = umbriel::UmbrielWindow>,
    ) -> usize {
        self.windows.clear();
        for window in windows {
            self.upsert(&window.id, &window.app_id, &window.workspace, window.pid);
        }
        self.windows.len()
    }

    /// Seeds the workspace map from `umbriel workspaces --json`.
    pub fn seed_umbriel_workspaces(&mut self, json: &str) -> Result<usize, String> {
        let pairs = umbriel::parse_workspaces_json(json)?;
        Ok(self.replace_workspaces(pairs))
    }

    /// Seeds tracked windows from `umbriel windows --json`.
    pub fn seed_umbriel_windows(&mut self, json: &str) -> Result<usize, String> {
        let windows = umbriel::parse_windows_json(json)?;
        Ok(self.replace_windows(windows))
    }

    /// Applies one NDJSON line from `umbriel subscribe windows,workspaces`.
    /// Returns true when the rendered session may have changed.
    pub fn apply_umbriel_event(&mut self, line: &str) -> Result<bool, String> {
        match umbriel::parse_subscribe_line(line)? {
            umbriel::UmbrielEvent::Workspaces(pairs) => {
                let prev = std::mem::take(&mut self.workspaces);
                self.replace_workspaces(pairs);
                Ok(prev != self.workspaces && !self.windows.is_empty())
            }
            umbriel::UmbrielEvent::Windows(windows) => {
                let prev = std::mem::take(&mut self.windows);
                self.replace_windows(windows);
                Ok(prev != self.windows)
            }
            umbriel::UmbrielEvent::Ignore => Ok(false),
        }
    }

    /// Builds the session entries: ignored classes dropped, one entry per
    /// resolved command, preferring the lowest normal workspace (special
    /// workspaces handled per `config.special_workspace_target`).
    pub fn entries(&self) -> Vec<Entry> {
        self.entries_with(Path::new("/proc"), None)
    }

    fn entries_with(
        &self,
        proc_root: &Path,
        desktop_dirs_override: Option<&[PathBuf]>,
    ) -> Vec<Entry> {
        // cmd -> (is_special, rank, workspace display name, class)
        let mut best: BTreeMap<String, (bool, i64, String, String)> = BTreeMap::new();
        for window in self.windows.values() {
            if self.is_ignored_class(&window.class) {
                continue;
            }
            let name = self.workspace_name(&window.workspace_address);
            if name.is_empty() {
                continue;
            }
            let special =
                is_special_workspace(&window.workspace_address) || is_special_workspace(&name);
            if special && self.config.special_workspace_target == SpecialWorkspaceTarget::Skip {
                continue;
            }
            let rank = workspace_rank(&name);
            let cmd = resolve_command_full(
                proc_root,
                &window.class,
                window.pid,
                &self.config.class_commands,
                desktop_dirs_override,
                None,
            );
            match best.get_mut(&cmd) {
                Some(existing) => {
                    let lower_workspace = (special, rank) < (existing.0, existing.1);
                    let prefer_launcher_class = existing.3 != cmd && window.class == cmd;
                    let keep_existing_launcher = existing.3 == cmd && window.class != cmd;
                    if lower_workspace {
                        existing.0 = special;
                        existing.1 = rank;
                        existing.2 = name;
                        if !keep_existing_launcher {
                            existing.3 = window.class.clone();
                        }
                    } else if prefer_launcher_class {
                        existing.3 = window.class.clone();
                    }
                }
                None => {
                    best.insert(cmd, (special, rank, name, window.class.clone()));
                }
            }
        }

        let mut entries: Vec<(bool, i64, Entry)> = best
            .into_iter()
            .map(|(cmd, (special, rank, name, class))| {
                let workspace = if special {
                    match &self.config.special_workspace_target {
                        SpecialWorkspaceTarget::MapTo(target) => target.clone(),
                        SpecialWorkspaceTarget::Keep => name,
                        SpecialWorkspaceTarget::Skip => unreachable!("skipped above"),
                    }
                } else {
                    name
                };
                (
                    special,
                    rank,
                    Entry {
                        workspace,
                        cmd,
                        class,
                    },
                )
            })
            .collect();
        entries.sort_by(|left, right| {
            (left.0, left.1, &left.2.cmd).cmp(&(right.0, right.1, &right.2.cmd))
        });
        entries.into_iter().map(|(_, _, entry)| entry).collect()
    }

    /// Renders the session file content for the current state.
    pub fn to_json(&self) -> String {
        render_json(&self.entries())
    }
}

/// Renders entries in the exact shape the Lua restorer expects (`class` follows `cmd`).
pub fn render_json(entries: &[Entry]) -> String {
    if entries.is_empty() {
        return "[]\n".to_string();
    }
    let mut out = String::from("[\n");
    for (index, entry) in entries.iter().enumerate() {
        out.push_str("  {\n    \"workspace\": \"");
        out.push_str(&escape(&entry.workspace));
        out.push_str("\",\n    \"cmd\": \"");
        out.push_str(&escape(&entry.cmd));
        out.push_str("\",\n    \"class\": \"");
        out.push_str(&escape(&entry.class));
        out.push_str("\"\n  }");
        if index + 1 < entries.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("]\n");
    out
}

/// Counts top-level JSON objects in a saved session array (returns 0 on empty/invalid).
pub fn count_saved_entries(json: &str) -> usize {
    let mut count = 0usize;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for ch in json.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    count += 1;
                }
                depth += 1;
            }
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    count
}

/// Reads the number of entries currently persisted in `path` (0 if missing/unreadable).
pub fn read_saved_entry_count(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|content| count_saved_entries(&content))
        .unwrap_or(0)
}

/// Prevents boot-time session clobbering: if `saved-session.json` already
/// held `pre_boot_len > 0` entries on startup, refuses writes with fewer
/// entries until either `entries.len() >= pre_boot_len` or `settle_window`
/// has elapsed.
#[derive(Debug, Clone)]
pub struct BootSettleGuard {
    pre_boot_len: usize,
    started_at: Instant,
    settle_window: Duration,
    settled: bool,
    last_refused_shrink: Option<(usize, usize)>,
}

impl BootSettleGuard {
    pub fn new(pre_boot_len: usize, settle_window: Duration) -> Self {
        Self::with_start(pre_boot_len, settle_window, Instant::now())
    }

    pub fn with_start(pre_boot_len: usize, settle_window: Duration, started_at: Instant) -> Self {
        Self {
            pre_boot_len,
            started_at,
            settle_window,
            settled: pre_boot_len == 0,
            last_refused_shrink: None,
        }
    }

    /// Bypasses the settle guard (used by `--write`).
    pub fn disabled() -> Self {
        Self::new(0, Duration::ZERO)
    }

    pub fn pre_boot_len(&self) -> usize {
        self.pre_boot_len
    }

    pub fn is_settled(&self) -> bool {
        self.settled
    }

    /// Returns `true` when `(pre_boot_len, candidate_len)` differs from the
    /// last logged refusal, deduplicating repeated shrink warnings.
    pub fn should_log_refusal(&mut self, candidate_len: usize) -> bool {
        let pair = (self.pre_boot_len, candidate_len);
        if self.last_refused_shrink == Some(pair) {
            return false;
        }
        self.last_refused_shrink = Some(pair);
        true
    }

    pub fn allow_write(&mut self, candidate_len: usize, now: Instant) -> bool {
        if self.settled {
            return true;
        }
        if candidate_len >= self.pre_boot_len {
            self.settled = true;
            self.last_refused_shrink = None;
            return true;
        }
        if now.saturating_duration_since(self.started_at) >= self.settle_window {
            self.settled = true;
            self.last_refused_shrink = None;
            return true;
        }
        false
    }
}

/// Holds back disappearances, so that apps closing while the machine shuts
/// down are never saved as closed.
///
/// An entry that was saved and is now missing stays in the set to write until
/// `delay` passes without a further disappearance. Additions and workspace
/// moves go through at once. Nothing held here is persisted: if the tracker is
/// terminated (SIGTERM and SIGINT keep their default action) or loses the
/// compositor first, the pending shrink simply dies with the process.
#[derive(Debug, Clone)]
pub struct ShrinkGate {
    delay: Duration,
    saved: Vec<Entry>,
    held: Vec<String>,
    deadline: Option<Instant>,
}

impl ShrinkGate {
    /// `saved` is what the session file holds right now.
    pub fn new(saved: Vec<Entry>, delay: Duration) -> Self {
        Self {
            delay,
            saved,
            held: Vec::new(),
            deadline: None,
        }
    }

    /// The set last persisted.
    pub fn saved(&self) -> &[Entry] {
        &self.saved
    }

    /// When the pending shrink becomes due, if one is pending.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Records a successful write.
    pub fn mark_saved(&mut self, entries: Vec<Entry>) {
        self.saved = entries;
    }

    /// Forgets the pending shrink; it gets a full delay when seen again.
    pub fn reset(&mut self) {
        self.held.clear();
        self.deadline = None;
    }

    /// The set the file should hold at `now`, given the live `current` set.
    pub fn plan(&mut self, current: Vec<Entry>, now: Instant) -> Vec<Entry> {
        let missing: Vec<Entry> = self
            .saved
            .iter()
            .filter(|old| !current.iter().any(|new| new.cmd == old.cmd))
            .cloned()
            .collect();
        if missing.is_empty() || self.delay.is_zero() {
            self.reset();
            return current;
        }
        if missing.iter().any(|entry| !self.held.contains(&entry.cmd)) {
            self.deadline = now.checked_add(self.delay);
        }
        if self.deadline.is_some_and(|due| now >= due) {
            self.reset();
            return current;
        }
        self.held = missing.iter().map(|entry| entry.cmd.clone()).collect();
        // Nothing new to record: keep the file (and its order) exactly as is.
        if current.iter().all(|entry| self.saved.contains(entry)) {
            return self.saved.clone();
        }
        let mut union = current;
        union.extend(missing);
        union.sort_by(|left, right| {
            let key = |e: &Entry| {
                (
                    is_special_workspace(&e.workspace),
                    workspace_rank(&e.workspace),
                )
            };
            (key(left), &left.cmd).cmp(&(key(right), &right.cmd))
        });
        union
    }
}

/// Reads the entries currently persisted in `path` (empty if missing or invalid).
pub fn read_saved_entries(path: &Path) -> Vec<Entry> {
    fs::read_to_string(path)
        .ok()
        .and_then(|content| umbriel::parse_saved_session(&content).ok())
        .unwrap_or_default()
}

/// JSON string escaping for the fields we emit (`\` and `"` plus controls).
pub fn escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// `<out>.prev`, the rollback copy kept before every replacement.
pub fn prev_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".prev");
    PathBuf::from(name)
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    PathBuf::from(name)
}

fn create_private_temp(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn rotate_prev(path: &Path, prev: &Path) -> io::Result<()> {
    let prev_tmp = temp_path(prev);
    let mut guard = TempFileGuard::new(prev_tmp.clone());
    if let Err(link_err) = fs::hard_link(path, &prev_tmp) {
        if link_err.kind() == io::ErrorKind::NotFound {
            return Ok(());
        }
        let mut src = match fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut dst = create_private_temp(&prev_tmp)?;
        io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
    }
    fs::rename(&prev_tmp, prev)?;
    guard.disarm();
    Ok(())
}

/// Writes `content` atomically to `path`, optionally keeping the previous
/// file as `.prev`. Syncs both the temp file and the parent directory so
/// forced power-offs cannot lose the rename.
pub fn write_atomic(path: &Path, content: &str, keep_prev: bool) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let sync_dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    if !dir.as_os_str().is_empty() {
        fs::create_dir_all(dir)?;
    }
    let tmp = temp_path(path);
    let mut guard = TempFileGuard::new(tmp.clone());
    {
        let mut file = create_private_temp(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
    }
    if keep_prev {
        rotate_prev(path, &prev_path(path))?;
    }
    fs::rename(&tmp, path)?;
    guard.disarm();
    fs::File::open(sync_dir)?.sync_all()
}

/// Writes `json` atomically to `path`, keeping the previous file as `.prev`.
///
/// The temp file lives in the same directory (same filesystem) so `rename` is
/// atomic; a crash mid-write can never leave a truncated session file.
pub fn write_session(path: &Path, json: &str) -> io::Result<()> {
    write_atomic(path, json, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured text form of `hyprctl clients` (build 0.57.1-1.1): the workspace
    /// line is `workspace: <addressable> (<display name>)`.
    const CLIENTS: &str = "Window 0xAAA111 -> kitty:\n\tmapped: 1\n\tworkspace: 3 (3)\n\tclass: kitty\n\tpid: 0\n\ttitle: a, b: c\n\n\
Window 0xBBB222 -> portal:\n\tmapped: 1\n\tworkspace: 1 (1)\n\tclass: xdg-desktop-portal-gtk\n\tpid: 0\n\ttitle: bar\n\n\
Window 0xCCC333 -> Zen:\n\tmapped: 1\n\tworkspace: special:magic (special:magic)\n\tclass: zen\n\tpid: 0\n\ttitle: x\n";

    /// Captured text form of `hyprctl workspaces`: address then display name.
    const WORKSPACES: &str = "workspace 1 (1) on monitor HDMI-A-4:\n\tmonitorID: 0\n\twindows: 1\n\n\
workspace 3 (3) on monitor HDMI-A-4:\n\tmonitorID: 0\n\twindows: 1\n\n\
workspace 4 (web) on monitor HDMI-A-4:\n\tmonitorID: 0\n\twindows: 0\n";

    /// Workspace rendered for a command, independent of entry order.
    fn workspace_of(tracker: &Tracker, cmd: &str) -> String {
        tracker
            .entries_with(Path::new("/proc"), Some(&[]))
            .into_iter()
            .find(|entry| entry.cmd == cmd)
            .map(|entry| entry.workspace)
            .unwrap_or_default()
    }

    fn hermetic_entries(tracker: &Tracker) -> Vec<Entry> {
        tracker.entries_with(Path::new("/proc"), Some(&[]))
    }

    fn hermetic_json(tracker: &Tracker) -> String {
        render_json(&hermetic_entries(tracker))
    }

    #[test]
    fn seed_parses_hyprctl_text_and_skips_system_classes() {
        let mut tracker = Tracker::new();
        assert_eq!(tracker.seed_workspaces_from_hyprctl(WORKSPACES), 3);
        assert_eq!(tracker.seed_from_hyprctl(CLIENTS), 3);
        let entries = hermetic_entries(&tracker);
        assert_eq!(entries.len(), 2, "portal must be filtered: {entries:?}");
        assert!(entries.contains(&Entry {
            workspace: "3".to_string(),
            cmd: "kitty".to_string(),
            class: "kitty".to_string(),
        }));
        assert_eq!(tracker.workspace_name("4"), "web");
    }

    #[test]
    fn event_sequence_renders_expected_json() {
        let mut tracker = Tracker::new();
        assert!(tracker.apply_event("openwindow>>5623ff04bc40,2,kitty,term one"));
        assert!(tracker.apply_event("openwindow>>6623ff04bc41,3,zen,Zen — a, b: c"));
        assert!(tracker.apply_event("openwindow>>7623ff04bc42,4,zen,second zen"));
        assert!(!tracker.apply_event("workspacev2>>3,3"));
        assert_eq!(
            hermetic_json(&tracker),
            "[\n  {\n    \"workspace\": \"2\",\n    \"cmd\": \"kitty\",\n    \"class\": \"kitty\"\n  },\n  \
             {\n    \"workspace\": \"3\",\n    \"cmd\": \"zen-browser\",\n    \"class\": \"zen\"\n  }\n]\n"
        );
    }

    #[test]
    fn state_is_preserved_without_close_events() {
        let mut tracker = Tracker::new();
        tracker.seed_workspaces_from_hyprctl(WORKSPACES);
        tracker.seed_from_hyprctl(CLIENTS);
        assert!(tracker.apply_event("movewindow>>0xAAA111,5"));
        assert!(tracker.apply_event("openwindow>>d4,6,steam,Steam"));
        let entries = hermetic_entries(&tracker);
        assert_eq!(entries.len(), 3, "nothing was closed: {entries:?}");
        assert!(
            entries
                .iter()
                .any(|e| e.cmd == "kitty" && e.workspace == "5")
        );
        assert!(
            entries
                .iter()
                .any(|e| e.cmd == "zen-browser" && e.workspace == "1")
        );
    }

    #[test]
    fn legitimate_shrink_keeps_only_the_surviving_window() {
        let mut tracker = Tracker::new();
        for index in 0..10 {
            let line = format!("openwindow>>addr{index},1,app{index},title");
            assert!(tracker.apply_event(&line));
        }
        assert_eq!(hermetic_entries(&tracker).len(), 10);
        for index in 0..9 {
            let line = format!("closewindow>>addr{index}");
            assert!(tracker.apply_event(&line));
        }
        let entries = hermetic_entries(&tracker);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].cmd, "app9");
    }

    #[test]
    fn system_classes_are_filtered() {
        let mut tracker = Tracker::new();
        for (index, class) in SYSTEM_CLASSES.iter().enumerate() {
            let line = format!("openwindow>>sys{index},2,{class},title");
            tracker.apply_event(&line);
        }
        tracker.apply_event("openwindow>>ok,2,md.obsidian.Obsidian,Obsidian");
        let entries = hermetic_entries(&tracker);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].cmd, "obsidian");
    }

    #[test]
    fn dedupe_by_cmd_prefers_lowest_workspace() {
        let mut tracker = Tracker::new();
        tracker.apply_event("openwindow>>k5,5,kitty,five");
        tracker.apply_event("openwindow>>k2,2,kitty,two");
        tracker.apply_event("openwindow>>k9,10,kitty,ten");
        tracker.apply_event("openwindow>>o7,7,md.obsidian.Obsidian,notes");
        assert_eq!(
            hermetic_json(&tracker),
            "[\n  {\n    \"workspace\": \"2\",\n    \"cmd\": \"kitty\",\n    \"class\": \"kitty\"\n  },\n  \
             {\n    \"workspace\": \"7\",\n    \"cmd\": \"obsidian\",\n    \"class\": \"md.obsidian.Obsidian\"\n  }\n]\n"
        );
    }

    #[test]
    fn special_workspaces_map_to_one_and_lose_to_normal_ones() {
        let mut tracker = Tracker::new();
        tracker.apply_event("openwindow>>s1,special:magic,steam,Steam");
        tracker.apply_event("openwindow>>s2,special:special,kitty,term");
        tracker.apply_event("openwindow>>n3,4,kitty,term");
        assert_eq!(
            hermetic_json(&tracker),
            "[\n  {\n    \"workspace\": \"4\",\n    \"cmd\": \"kitty\",\n    \"class\": \"kitty\"\n  },\n  \
             {\n    \"workspace\": \"1\",\n    \"cmd\": \"steam\",\n    \"class\": \"steam\"\n  }\n]\n"
        );
    }

    #[test]
    fn steam_dedupe_preserves_launcher_class() {
        let mut tracker = Tracker::new();
        tracker.apply_event("openwindow>>g1,2,steam_app_123,Game");
        tracker.apply_event("openwindow>>s1,5,steam,Steam");
        let entries = hermetic_entries(&tracker);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].workspace, "2");
        assert_eq!(entries[0].cmd, "steam");
        assert_eq!(entries[0].class, "steam");

        let mut reverse = Tracker::new();
        reverse.apply_event("openwindow>>s1,5,steam,Steam");
        reverse.apply_event("openwindow>>g1,2,steam_app_123,Game");
        let rev_entries = hermetic_entries(&reverse);
        assert_eq!(rev_entries.len(), 1);
        assert_eq!(rev_entries[0].workspace, "2");
        assert_eq!(rev_entries[0].cmd, "steam");
        assert_eq!(rev_entries[0].class, "steam");
    }

    #[test]
    fn movewindowv2_uses_address_then_resolves_the_display_name() {
        let mut tracker = Tracker::new();
        tracker.apply_event("openwindow>>w1,1,kitty,term");
        assert!(tracker.apply_event("movewindowv2>>w1,4,web"));
        assert_eq!(workspace_of(&tracker, "kitty"), "web");
        assert!(tracker.apply_event("movewindowv2>>w1,special:magic,special:magic"));
        assert_eq!(workspace_of(&tracker, "kitty"), "1");
        assert!(tracker.apply_event("movewindowv2>>w1,10,10"));
        assert_eq!(workspace_of(&tracker, "kitty"), "10");
    }

    #[test]
    fn renameworkspace_updates_the_rendered_workspace() {
        let mut tracker = Tracker::new();
        tracker.seed_workspaces_from_hyprctl(WORKSPACES);
        tracker.apply_event("openwindow>>w1,4,kitty,term");
        assert_eq!(workspace_of(&tracker, "kitty"), "web");
        assert!(tracker.apply_event("renameworkspace>>4,notes"));
        assert_eq!(workspace_of(&tracker, "kitty"), "notes");
        tracker.apply_event("openwindow>>w2,9,steam,Steam");
        assert_eq!(workspace_of(&tracker, "steam"), "9");
    }

    #[test]
    fn workspace_events_refresh_the_map_without_dirtying_windows() {
        let mut tracker = Tracker::new();
        tracker.apply_event("openwindow>>w1,7,kitty,term");
        assert_eq!(workspace_of(&tracker, "kitty"), "7");
        assert!(!tracker.apply_event("createworkspacev2>>7,scratch"));
        assert!(!tracker.apply_event("workspacev2>>7,scratch"));
        assert!(!tracker.apply_event("activespecialv2>>special:magic,special:magic,HDMI-A-4"));
        assert!(!tracker.apply_event("moveworkspacev2>>7,scratch,DP-1"));
        assert_eq!(workspace_of(&tracker, "kitty"), "scratch");
        assert!(!tracker.apply_event("destroyworkspacev2>>7,scratch"));
        assert_eq!(workspace_of(&tracker, "kitty"), "7");
    }

    #[test]
    fn malformed_and_unknown_events_are_ignored() {
        let mut tracker = Tracker::new();
        tracker.apply_event("openwindow>>keep,2,kitty,term");
        let baseline = tracker.entries();
        for line in [
            "",
            "garbage",
            "openwindow>>",
            "openwindow>>addr",
            "openwindow>>addr,3",
            "closewindow>>",
            "closewindow>>,,",
            "movewindow>>addr",
            "movewindowv2>>addr",
            "activespecialv2>>,,HDMI-A-4",
            "unknown>>addr,1,kitty,x",
            "openwindow>>x,,",
        ] {
            assert!(
                !tracker.apply_event(line),
                "line must not change state: {line:?}"
            );
        }
        assert_eq!(tracker.entries(), baseline);
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn json_escapes_quotes_and_backslashes() {
        let entries = vec![Entry {
            workspace: "1".to_string(),
            cmd: "we\"ird\\cmd".to_string(),
            class: "we\"ird\\class".to_string(),
        }];
        assert_eq!(
            render_json(&entries),
            "[\n  {\n    \"workspace\": \"1\",\n    \"cmd\": \"we\\\"ird\\\\cmd\",\n    \"class\": \"we\\\"ird\\\\class\"\n  }\n]\n"
        );
    }

    #[test]
    fn command_chain_prefers_cmdline_then_exe_then_table() {
        use std::os::unix::fs::symlink;

        let root = scratch_dir("proc");

        // 42: launchable argv, argument needs quoting.
        assert!(fs::create_dir_all(root.join("42")).is_ok());
        assert!(fs::write(root.join("42/cmdline"), b"/bin/sh\0-c\0sleep 5\0").is_ok());
        assert_eq!(
            resolve_command_in(&root, "gale", 42),
            "/bin/sh -c 'sleep 5'"
        );

        // 43: bwrap shim is rejected, /proc/<pid>/exe wins.
        assert!(fs::create_dir_all(root.join("43")).is_ok());
        assert!(
            fs::write(
                root.join("43/cmdline"),
                b"/usr/bin/bwrap\0--ro-bind\0/\0/\0"
            )
            .is_ok()
        );
        assert!(symlink("/bin/sh", root.join("43/exe")).is_ok());
        assert_eq!(
            resolve_command_in(&root, "com.stremio.Stremio", 43),
            "/bin/sh"
        );

        // 44: no cmdline at all, exe only.
        assert!(fs::create_dir_all(root.join("44")).is_ok());
        assert!(symlink("/bin/sh", root.join("44/exe")).is_ok());
        assert_eq!(resolve_command_in(&root, "gale", 44), "/bin/sh");

        // 45: argv[0] is not launchable and there is no exe -> class verbatim.
        assert!(fs::create_dir_all(root.join("45")).is_ok());
        assert!(fs::write(root.join("45/cmdline"), b"/nonexistent/app\0--x\0").is_ok());
        assert_eq!(
            resolve_command_full(&root, "gale", 45, &BTreeMap::new(), Some(&[]), None),
            "gale"
        );

        // Nothing in /proc: mapped class -> table, unmapped -> class.
        assert_eq!(
            resolve_command_full(&root, "zen", 0, &BTreeMap::new(), Some(&[]), None),
            "zen-browser"
        );
        assert_eq!(
            resolve_command_full(&root, "kitty", 999_999, &BTreeMap::new(), Some(&[]), None),
            "kitty"
        );
        assert_eq!(
            resolve_command_full(
                &root,
                "org.keepassxc.KeePassXC",
                999_999,
                &BTreeMap::new(),
                Some(&[]),
                None
            ),
            "org.keepassxc.KeePassXC"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cmdline_is_capped_at_the_command_budget() {
        let root = scratch_dir("cap");
        assert!(fs::create_dir_all(root.join("51")).is_ok());
        let mut argv = String::from("/bin/sh");
        for _ in 0..200 {
            argv.push('\0');
            argv.push_str("0123456789");
        }
        argv.push('\0');
        assert!(fs::write(root.join("51/cmdline"), argv.as_bytes()).is_ok());
        let command = resolve_command_in(&root, "gale", 51);
        assert!(command.len() <= MAX_COMMAND_BYTES, "len={}", command.len());
        assert!(command.starts_with("/bin/sh 0123456789"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shell_quoting_survives_spaces_and_quotes() {
        assert_eq!(shell_quote("kitty"), "kitty");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn empty_state_renders_empty_array() {
        assert_eq!(Tracker::new().to_json(), "[]\n");
    }

    #[test]
    fn appimage_resolution_handles_mount_and_child_processes() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = scratch_dir("appimage");
        let mount_bin = root.join("mnt/.mount_CursorXYZ/usr/bin/cursor");
        let appimage = root.join("apps/Cursor App.AppImage");
        let Some(mount_parent) = mount_bin.parent() else {
            panic!("mount_bin must have parent");
        };
        let Some(appimage_parent) = appimage.parent() else {
            panic!("appimage must have parent");
        };
        assert!(fs::create_dir_all(mount_parent).is_ok());
        assert!(fs::create_dir_all(appimage_parent).is_ok());
        assert!(fs::write(&mount_bin, b"#!/bin/sh\n").is_ok());
        assert!(fs::write(&appimage, b"#!/bin/sh\n").is_ok());
        assert!(fs::set_permissions(&mount_bin, fs::Permissions::from_mode(0o755)).is_ok());
        assert!(fs::set_permissions(&appimage, fs::Permissions::from_mode(0o755)).is_ok());

        let appimage_str = appimage.to_string_lossy().into_owned();
        let mount_bin_str = mount_bin.to_string_lossy().into_owned();
        let environ = format!("PATH=/usr/bin\0APPIMAGE={appimage_str}\0HOME=/tmp\0");

        // 60: cmdline inside /.mount_ with extra args + spaces in APPIMAGE path.
        assert!(fs::create_dir_all(root.join("60")).is_ok());
        assert!(
            fs::write(
                root.join("60/cmdline"),
                format!("{mount_bin_str}\0--flag\0two words\0").as_bytes()
            )
            .is_ok()
        );
        assert!(symlink(&mount_bin, root.join("60/exe")).is_ok());
        assert!(fs::write(root.join("60/environ"), environ.as_bytes()).is_ok());
        assert_eq!(
            resolve_command_in(&root, "cursor", 60),
            format!("{} --flag 'two words'", shell_quote(&appimage_str))
        );

        // 61: no cmdline, exe points into /.mount_ -> APPIMAGE quoted.
        assert!(fs::create_dir_all(root.join("61")).is_ok());
        assert!(symlink(&mount_bin, root.join("61/exe")).is_ok());
        assert!(fs::write(root.join("61/environ"), environ.as_bytes()).is_ok());
        assert_eq!(
            resolve_command_in(&root, "cursor", 61),
            shell_quote(&appimage_str)
        );

        // 62: child process inheriting APPIMAGE whose own exe/cmdline is /bin/sh -> must NOT use APPIMAGE.
        assert!(fs::create_dir_all(root.join("62")).is_ok());
        assert!(fs::write(root.join("62/cmdline"), b"/bin/sh\0-c\0echo ok\0").is_ok());
        assert!(symlink("/bin/sh", root.join("62/exe")).is_ok());
        assert!(fs::write(root.join("62/environ"), environ.as_bytes()).is_ok());
        assert_eq!(resolve_command_in(&root, "sh", 62), "/bin/sh -c 'echo ok'");

        // 63: child process inheriting APPIMAGE with no cmdline and exe=/bin/sh -> /bin/sh.
        assert!(fs::create_dir_all(root.join("63")).is_ok());
        assert!(symlink("/bin/sh", root.join("63/exe")).is_ok());
        assert!(fs::write(root.join("63/environ"), environ.as_bytes()).is_ok());
        assert_eq!(resolve_command_in(&root, "sh", 63), "/bin/sh");

        // 64: bare argv[0] on $PATH (e.g. "sh") when exe is inside /.mount_ -> must resolve to APPIMAGE.
        assert!(fs::create_dir_all(root.join("64")).is_ok());
        assert!(fs::write(root.join("64/cmdline"), b"sh\0--app-flag\0").is_ok());
        assert!(symlink(&mount_bin, root.join("64/exe")).is_ok());
        assert!(fs::write(root.join("64/environ"), environ.as_bytes()).is_ok());
        assert_eq!(
            resolve_command_in(&root, "cursor", 64),
            format!("{} --app-flag", shell_quote(&appimage_str))
        );

        // 65: argv[1..] contains a /.mount_ path -> drop argv[1..] and return shell_quote(APPIMAGE).
        let mount_asar = root
            .join("mnt/.mount_CursorXYZ/resources/app.asar")
            .to_string_lossy()
            .into_owned();
        assert!(fs::create_dir_all(root.join("65")).is_ok());
        assert!(
            fs::write(
                root.join("65/cmdline"),
                format!("{mount_bin_str}\0{mount_asar}\0--flag\0").as_bytes()
            )
            .is_ok()
        );
        assert!(symlink(&mount_bin, root.join("65/exe")).is_ok());
        assert!(fs::write(root.join("65/environ"), environ.as_bytes()).is_ok());
        assert_eq!(
            resolve_command_in(&root, "cursor", 65),
            shell_quote(&appimage_str)
        );

        // 66: read_exe fallback with spaces in path -> shell-quoted.
        let spaced_bin = root.join("apps/my bin");
        assert!(fs::write(&spaced_bin, b"#!/bin/sh\n").is_ok());
        assert!(fs::set_permissions(&spaced_bin, fs::Permissions::from_mode(0o755)).is_ok());
        assert!(fs::create_dir_all(root.join("66")).is_ok());
        assert!(symlink(&spaced_bin, root.join("66/exe")).is_ok());
        assert_eq!(
            resolve_command_in(&root, "myapp", 66),
            shell_quote(&spaced_bin.to_string_lossy())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn boot_settle_guard_protects_pre_boot_session() {
        let start = Instant::now();
        let mut guard = BootSettleGuard::with_start(5, Duration::from_secs(30), start);

        assert!(!guard.allow_write(1, start + Duration::from_secs(1)));
        assert!(guard.should_log_refusal(1));
        assert!(!guard.should_log_refusal(1));
        assert!(guard.should_log_refusal(2));
        assert!(!guard.should_log_refusal(2));
        assert!(!guard.allow_write(4, start + Duration::from_secs(29)));

        assert!(guard.allow_write(5, start + Duration::from_secs(10)));
        assert!(guard.allow_write(2, start + Duration::from_secs(12)));

        let mut timed = BootSettleGuard::with_start(5, Duration::from_secs(30), start);
        assert!(!timed.allow_write(1, start + Duration::from_secs(29)));
        assert!(timed.allow_write(1, start + Duration::from_secs(30)));

        let mut empty = BootSettleGuard::with_start(0, Duration::from_secs(30), start);
        assert!(empty.allow_write(1, start));
    }

    #[test]
    fn count_saved_entries_counts_top_level_objects() {
        assert_eq!(count_saved_entries("[]\n"), 0);
        assert_eq!(count_saved_entries(""), 0);
        let sample = render_json(&[
            Entry {
                workspace: "1".to_string(),
                cmd: "kitty".to_string(),
                class: "kitty".to_string(),
            },
            Entry {
                workspace: "2".to_string(),
                cmd: "echo \"{}\"".to_string(),
                class: "app".to_string(),
            },
        ]);
        assert_eq!(count_saved_entries(&sample), 2);
    }

    #[test]
    fn config_parse_supports_sections_comments_and_defaults() {
        let raw = r#"
# Example config
extra_ignore_classes = noctalia, polkit-gnome-authentication-agent-1, "waybar"
boot_settle_secs = 45
special_workspace_target = keep

[class_commands]
zen = zen-browser --new-window ; inline comment
org.example.App = "/usr/local/bin/example --flag"
"#;
        let Ok(cfg) = Config::parse(raw) else {
            panic!("valid config must parse");
        };
        assert_eq!(
            cfg.extra_ignore_classes,
            vec!["noctalia", "polkit-gnome-authentication-agent-1", "waybar"]
        );
        assert_eq!(cfg.boot_settle_secs, 45);
        assert_eq!(cfg.special_workspace_target, SpecialWorkspaceTarget::Keep);
        assert_eq!(
            cfg.class_commands.get("zen").map(String::as_str),
            Some("zen-browser --new-window")
        );
        assert_eq!(
            cfg.class_commands
                .get("org.example.App")
                .map(String::as_str),
            Some("/usr/local/bin/example --flag")
        );
    }

    #[test]
    fn config_parse_rejects_invalid_inputs() {
        assert!(Config::parse("unknown_key = 1").is_err());
        assert!(Config::parse("boot_settle_secs = abc").is_err());
        assert!(Config::parse("[unknown_section]\na = b").is_err());
        assert!(Config::parse("not_a_kv_line").is_err());
        assert!(Config::parse("special_workspace_target = ").is_err());
    }

    #[test]
    fn config_affects_tracker_filtering_commands_and_special_workspaces() {
        let Ok(cfg) = Config::parse(
            "extra_ignore_classes = noctalia\n\
             special_workspace_target = skip\n\
             [class_commands]\n\
             custom.App = my-launcher --restore\n",
        ) else {
            panic!("valid config");
        };

        let mut tracker = Tracker::with_config(cfg);
        tracker.apply_event("openwindow>>n1,1,noctalia,Noctalia");
        tracker.apply_event("openwindow>>s1,special:magic,kitty,term");
        tracker.apply_event("openwindow>>c1,2,custom.App,Custom");
        tracker.apply_event("openwindow>>z1,3,zen,Zen");

        let entries = tracker.entries();
        assert_eq!(entries.len(), 2, "entries={entries:?}");
        assert_eq!(entries[0].cmd, "my-launcher --restore");
        assert_eq!(entries[0].workspace, "2");
        assert_eq!(entries[1].cmd, "zen-browser");
        assert_eq!(entries[1].workspace, "3");

        let Ok(keep_cfg) = Config::parse("special_workspace_target = keep\n") else {
            panic!("valid");
        };
        let mut keep_tracker = Tracker::with_config(keep_cfg);
        keep_tracker.apply_event("openwindow>>s1,special:magic,kitty,term");
        let keep_entries = keep_tracker.entries();
        assert_eq!(keep_entries.len(), 1);
        assert_eq!(keep_entries[0].workspace, "special:magic");
    }

    #[test]
    fn xdg_path_resolution_prefers_xdg_config_home_over_home() {
        assert_eq!(
            default_config_path_from(Some("/custom/cfg"), Some("/home/alice")),
            Ok(PathBuf::from("/custom/cfg/hypr-session-track/config.conf"))
        );
        assert_eq!(
            default_out_path_from(Some("/custom/cfg"), Some("/home/alice")),
            Ok(PathBuf::from("/custom/cfg/hypr/saved-session.json"))
        );
        assert_eq!(
            default_config_path_from(Some(""), Some("/home/alice")),
            Ok(PathBuf::from(
                "/home/alice/.config/hypr-session-track/config.conf"
            ))
        );
        assert_eq!(
            default_out_path_from(None, Some("/home/alice")),
            Ok(PathBuf::from("/home/alice/.config/hypr/saved-session.json"))
        );
        assert!(xdg_config_home(None, None).is_err());
    }

    #[test]
    fn desktop_exec_drops_field_codes_and_honours_quotes() {
        assert_eq!(
            parse_desktop_exec("stremio %u"),
            Some(vec!["stremio".to_string()])
        );
        assert_eq!(
            parse_desktop_exec("\"/opt/App With Space/run\" --flag %F %U"),
            Some(vec![
                "/opt/App With Space/run".to_string(),
                "--flag".to_string()
            ])
        );
        assert_eq!(
            parse_desktop_exec("sh -c \"echo 100%%\""),
            Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo 100%".to_string()
            ])
        );
        assert_eq!(parse_desktop_exec("%u"), None);
    }

    #[test]
    fn desktop_entry_command_rejects_entries_that_would_not_replay() {
        let terminal = "[Desktop Entry]\nType=Application\nTerminal=true\nExec=/bin/echo hi\n";
        assert_eq!(desktop_entry_command(terminal), None);
        let dbus = "[Desktop Entry]\nType=Application\nDBusActivatable=true\nExec=/bin/echo hi\n";
        assert_eq!(
            desktop_entry_command(dbus),
            Some("/bin/echo hi".to_string())
        );
        let dbus_no_exec = "[Desktop Entry]\nType=Application\nDBusActivatable=true\n";
        assert_eq!(desktop_entry_command(dbus_no_exec), None);
        let hidden = "[Desktop Entry]\nType=Application\nHidden=true\nExec=/bin/echo hi\n";
        assert_eq!(desktop_entry_command(hidden), None);
        let link = "[Desktop Entry]\nType=Link\nURL=https://example.invalid\n";
        assert_eq!(desktop_entry_command(link), None);
        // Keys outside [Desktop Entry] (e.g. [Desktop Action new]) are ignored.
        let action_only = "[Desktop Action new]\nExec=/bin/false\n";
        assert_eq!(desktop_entry_command(action_only), None);

        let application = "[Desktop Entry]\nType=Application\nExec=/bin/echo hi %u\n";
        assert_eq!(
            desktop_entry_command(application),
            Some("/bin/echo hi".to_string())
        );
    }

    #[test]
    fn desktop_entry_replaces_a_usr_lib_binary_but_not_a_usr_bin_one() {
        let dir = scratch_dir("desktop");
        let apps = dir.join("apps");
        assert!(fs::create_dir_all(&apps).is_ok());
        assert!(
            fs::write(
                apps.join("com.stremio.Stremio.desktop"),
                "[Desktop Entry]\nType=Application\nExec=/bin/echo stremio %u\n"
            )
            .is_ok()
        );

        // argv[0] under /usr/lib: the packaged launcher wins over the ELF.
        // The probe stands in for the install: a CI runner has no Stremio, and
        // the decision under test is the /usr/lib prefix, not the host's packages.
        let proc_lib = dir.join("proc_lib");
        assert!(fs::create_dir_all(proc_lib.join("70")).is_ok());
        assert!(fs::write(proc_lib.join("70/cmdline"), b"/usr/lib/stremio/stremio\0").is_ok());
        let dirs = [apps];
        // The /usr/bin binary is made up too: a real one may be a symlink into /usr/lib
        // (`echo` is on Ubuntu 26.04), which is the other branch of this test.
        let installed = |program: &str| {
            program == "/usr/lib/stremio/stremio"
                || program == "/usr/bin/session-track-fixture"
                || launchable(program)
        };
        assert_eq!(
            resolve_command_full(
                &proc_lib,
                "com.stremio.Stremio",
                70,
                &BTreeMap::new(),
                Some(&dirs),
                Some(&installed)
            ),
            "/bin/echo stremio"
        );

        // argv[0] under /usr/bin: untouched, no desktop lookup.
        let proc_bin = dir.join("proc_bin");
        assert!(fs::create_dir_all(proc_bin.join("71")).is_ok());
        assert!(
            fs::write(
                proc_bin.join("71/cmdline"),
                b"/usr/bin/session-track-fixture\0hi\0"
            )
            .is_ok()
        );
        assert_eq!(
            resolve_command_full(
                &proc_bin,
                "com.stremio.Stremio",
                71,
                &BTreeMap::new(),
                Some(&dirs),
                Some(&installed)
            ),
            "/usr/bin/session-track-fixture hi"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_entry_falls_back_to_startup_wm_class() {
        let dir = scratch_dir("wmclass");
        assert!(
            fs::write(
                dir.join("weird-stem.desktop"),
                "[Desktop Entry]\nType=Application\nExec=/bin/echo wm %u\n\
                 StartupWMClass=com.stremio.Stremio\n"
            )
            .is_ok()
        );
        let dirs = [dir.clone()];
        assert_eq!(
            resolve_desktop_command_in("com.stremio.Stremio", &dirs),
            Some("/bin/echo wm".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn umbriel_seed_and_subscribe_filter_scratchpads_and_system_classes() {
        let workspaces_json = r#"[
            {"id": "ws-1", "index": 1, "name": "1"},
            {"id": "ws-22", "index": 2, "name": "2"}
        ]"#;
        let windows_json = r#"[
            {"id": "w1", "app_id": "kitty", "pid": 0, "scratchpad": "scratch", "workspace": ""},
            {"id": "w2", "app_id": "dev.noctalia.Noctalia", "pid": 0, "scratchpad": "", "workspace": "ws-1"},
            {"id": "w3", "app_id": "zen", "pid": 0, "scratchpad": "", "workspace": "ws-1"},
            {"id": "w4", "app_id": "steam", "pid": 0, "scratchpad": "", "workspace": "ws-22"}
        ]"#;

        let mut tracker = Tracker::with_compositor(Config::default(), Compositor::Umbriel);
        assert_eq!(tracker.seed_umbriel_workspaces(workspaces_json), Ok(2));
        assert_eq!(tracker.seed_umbriel_windows(windows_json), Ok(3));

        let entries = hermetic_entries(&tracker);
        assert_eq!(
            entries,
            vec![
                Entry {
                    workspace: "1".to_string(),
                    cmd: "zen-browser".to_string(),
                    class: "zen".to_string(),
                },
                Entry {
                    workspace: "2".to_string(),
                    cmd: "steam".to_string(),
                    class: "steam".to_string(),
                },
            ]
        );

        let ws_event =
            r#"{"event":"workspaces","data":[{"id":"ws-1","index":1},{"id":"ws-22","index":4}]}"#;
        assert_eq!(tracker.apply_umbriel_event(ws_event), Ok(true));
        assert_eq!(workspace_of(&tracker, "steam"), "4");

        let win_event = r#"{"event":"windows","data":[{"id":"w5","app_id":"kitty","pid":0,"scratchpad":"","workspace":"ws-22"}]}"#;
        assert_eq!(tracker.apply_umbriel_event(win_event), Ok(true));
        assert_eq!(
            hermetic_entries(&tracker),
            vec![Entry {
                workspace: "4".to_string(),
                cmd: "kitty".to_string(),
                class: "kitty".to_string(),
            }]
        );
    }

    fn assert_restore_toml(entries: &[Entry], body: &str) {
        let expected = format!("# Generated by hypr-session-track --restore\n\n{body}");
        assert_eq!(umbriel::generate_session_restore_toml(entries), expected);
    }

    #[test]
    fn umbriel_session_restore_toml_escapes_regex_and_validates_workspace_bounds() {
        let entries = vec![
            Entry {
                workspace: "2".to_string(),
                cmd: "obsidian".to_string(),
                class: "md.obsidian.Obsidian".to_string(),
            },
            Entry {
                workspace: "99".to_string(),
                cmd: "kitty".to_string(),
                class: "kitty".to_string(),
            },
            Entry {
                workspace: "3".to_string(),
                cmd: "ignored-empty".to_string(),
                class: "".to_string(),
            },
        ];

        assert_restore_toml(
            &entries,
            "[[window_rule]]\n\
             match.at_startup = true\n\
             match.app_id = \"^md\\\\.obsidian\\\\.Obsidian$\"\n\
             default_workspace = 2\n\n\
             [[window_rule]]\n\
             match.at_startup = true\n\
             match.app_id = \"^kitty$\"\n\
             default_workspace = 1\n",
        );
    }

    #[test]
    fn umbriel_parse_saved_session_handles_empty_and_entries() {
        assert_eq!(umbriel::parse_saved_session(""), Ok(Vec::new()));
        assert_eq!(umbriel::parse_saved_session("[]\n"), Ok(Vec::new()));
        let sample = render_json(&[Entry {
            workspace: "2".to_string(),
            cmd: "zen-browser".to_string(),
            class: "zen".to_string(),
        }]);
        assert_eq!(
            umbriel::parse_saved_session(&sample),
            Ok(vec![Entry {
                workspace: "2".to_string(),
                cmd: "zen-browser".to_string(),
                class: "zen".to_string(),
            }])
        );
    }

    #[test]
    fn write_session_syncs_parent_dir_and_rotates_prev() {
        let dir = scratch_dir("fsync");
        let path = dir.join("saved-session.json");
        assert!(write_session(&path, "[{\"a\":1}]\n").is_ok());
        assert_eq!(
            fs::read_to_string(&path).ok().as_deref(),
            Some("[{\"a\":1}]\n")
        );
        assert!(!prev_path(&path).exists());

        assert!(write_session(&path, "[{\"a\":2}]\n").is_ok());
        assert_eq!(
            fs::read_to_string(&path).ok().as_deref(),
            Some("[{\"a\":2}]\n")
        );
        assert_eq!(
            fs::read_to_string(prev_path(&path)).ok().as_deref(),
            Some("[{\"a\":1}]\n")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compositor_detection_and_arg_parsing() {
        assert_eq!(
            detect_compositor_from(Some("/run/user/1000/umbriel.sock"), Some("abc")),
            Compositor::Umbriel
        );
        assert_eq!(
            detect_compositor_from(None, Some("abc")),
            Compositor::Hyprland
        );
        assert_eq!(detect_compositor_from(Some(""), None), Compositor::Hyprland);
        assert_eq!(parse_compositor_arg("auto"), Ok(None));
        assert_eq!(
            parse_compositor_arg("umbriel"),
            Ok(Some(Compositor::Umbriel))
        );
        assert_eq!(
            parse_compositor_arg("hyprland"),
            Ok(Some(Compositor::Hyprland))
        );
        assert!(parse_compositor_arg("sway").is_err());
    }

    #[test]
    fn desktop_fallback_covers_pid_zero_sandbox_and_deleted_exe() {
        let dir = scratch_dir("fallback");
        let apps = dir.join("apps");
        assert!(fs::create_dir_all(&apps).is_ok());
        assert!(
            fs::write(
                apps.join("com.example.App.desktop"),
                "[Desktop Entry]\nType=Application\nExec=/opt/app/launch --ok %U\n"
            )
            .is_ok()
        );
        let dirs = [apps];
        let probe = |program: &str| program == "/opt/app/launch" || launchable(program);

        // pid == 0
        assert_eq!(
            resolve_command_full(
                &dir,
                "com.example.App",
                0,
                &BTreeMap::new(),
                Some(&dirs),
                Some(&probe)
            ),
            "/opt/app/launch --ok"
        );

        // sandboxed bwrap cmdline with no valid exe
        let proc_dir = dir.join("proc");
        assert!(fs::create_dir_all(proc_dir.join("88")).is_ok());
        assert!(
            fs::write(
                proc_dir.join("88/cmdline"),
                b"/usr/bin/bwrap\0--ro-bind\0/\0/\0"
            )
            .is_ok()
        );
        assert_eq!(
            resolve_command_full(
                &proc_dir,
                "com.example.App",
                88,
                &BTreeMap::new(),
                Some(&dirs),
                Some(&probe)
            ),
            "/opt/app/launch --ok"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_launcher_matches_usr_share_and_canonical_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = scratch_dir("canonical");
        let apps = dir.join("apps");
        assert!(fs::create_dir_all(&apps).is_ok());
        assert!(
            fs::write(
                apps.join("antigravity.desktop"),
                "[Desktop Entry]\nType=Application\nExec=/bin/echo agy %U\n"
            )
            .is_ok()
        );
        assert!(
            fs::write(
                apps.join("shareapp.desktop"),
                "[Desktop Entry]\nType=Application\nExec=/bin/echo share\n"
            )
            .is_ok()
        );
        let dirs = [apps];
        let probe = |program: &str| {
            program == "/usr/share/shareapp/bin"
                || program == "/usr/bin/antigravity"
                || launchable(program)
        };
        assert_eq!(
            desktop_launcher(Some(&dirs), "shareapp", "/usr/share/shareapp/bin", &probe),
            Some("/bin/echo share".to_string())
        );

        // Symlink targeting a /usr/share/ or /opt/ path triggers canonical check
        let link = dir.join("fake-bin");
        let fake_target = dir.join("real-bin");
        assert!(fs::write(&fake_target, b"#!/bin/sh\n").is_ok());
        assert!(fs::set_permissions(&fake_target, fs::Permissions::from_mode(0o755)).is_ok());
        assert!(symlink(&fake_target, &link).is_ok());
        assert!(!matches_system_install_path(&link.to_string_lossy()));
        assert!(matches_system_install_path("/usr/share/foo/bar"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_desktop_override_beats_builtin_class_commands_and_dedupes_steam() {
        let dir = scratch_dir("user-override");
        let user_apps = dir.join("user");
        let sys_apps = dir.join("sys");
        assert!(fs::create_dir_all(&user_apps).is_ok());
        assert!(fs::create_dir_all(&sys_apps).is_ok());
        assert!(
            fs::write(
                user_apps.join("steam.desktop"),
                "[Desktop Entry]\nType=Application\nExec=/usr/bin/steam -cef-disable-gpu -pipewire %U\n"
            )
            .is_ok()
        );
        let dirs = [user_apps, sys_apps];
        let probe = |program: &str| program == "/usr/bin/steam";
        let resolve = |class: &str, cfg: &BTreeMap<String, String>| {
            resolve_command_full(&dir, class, 0, cfg, Some(&dirs), Some(&probe))
        };
        let empty = BTreeMap::new();
        assert_eq!(
            resolve("steam", &empty),
            "/usr/bin/steam -cef-disable-gpu -pipewire"
        );
        assert_eq!(
            resolve("steam_app_123", &empty),
            "/usr/bin/steam -cef-disable-gpu -pipewire"
        );
        let mut custom = BTreeMap::new();
        custom.insert("steam".to_string(), "custom-steam".to_string());
        assert_eq!(resolve("steam", &custom), "custom-steam");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_matching_priority_hidden_nodisplay_tryexec_and_sort() {
        let dir = scratch_dir("priority");
        let apps = dir.join("apps");
        assert!(fs::create_dir_all(&apps).is_ok());
        let probe = |program: &str| program == "/bin/ok";

        // Hidden entry is skipped; TryExec missing is skipped.
        assert!(
            fs::write(
                apps.join("MyApp.desktop"),
                "[Desktop Entry]\nType=Application\nHidden=true\nExec=/bin/ok hidden\n"
            )
            .is_ok()
        );
        assert!(
            fs::write(
                apps.join("myapp.desktop"),
                "[Desktop Entry]\nType=Application\nTryExec=/bin/missing\nExec=/bin/ok badtry\n"
            )
            .is_ok()
        );
        // NoDisplay=true vs NoDisplay=false for StartupWMClass; visible wins.
        assert!(
            fs::write(
                apps.join("a-hidden.desktop"),
                "[Desktop Entry]\nType=Application\nNoDisplay=true\nStartupWMClass=MyApp\nExec=/bin/ok nodisplay\n"
            )
            .is_ok()
        );
        assert!(
            fs::write(
                apps.join("z-visible.desktop"),
                "[Desktop Entry]\nType=Application\nStartupWMClass=MyApp\nExec=/bin/ok visible\n"
            )
            .is_ok()
        );
        assert!(
            fs::write(
                apps.join("ci-wm.desktop"),
                "[Desktop Entry]\nType=Application\nStartupWMClass=myapp\nExec=/bin/ok ciwm\n"
            )
            .is_ok()
        );

        let dirs = [apps.clone()];
        assert_eq!(
            resolve_desktop_command_with_probe("MyApp", &dirs, &probe),
            Some("/bin/ok visible".to_string())
        );

        // Case-insensitive stem beats exact StartupWMClass.
        assert!(
            fs::write(
                apps.join("myapp.desktop"),
                "[Desktop Entry]\nType=Application\nTryExec=/bin/ok\nExec=/bin/ok cistem\n"
            )
            .is_ok()
        );
        assert_eq!(
            resolve_desktop_command_with_probe("MyApp", &dirs, &probe),
            Some("/bin/ok cistem".to_string())
        );

        // Case-insensitive StartupWMClass still matches when nothing better exists.
        assert_eq!(
            resolve_desktop_command_with_probe("OTHER", &dirs, &probe),
            None
        );
        assert!(
            fs::write(
                apps.join("other-case.desktop"),
                "[Desktop Entry]\nType=Application\nStartupWMClass=otherapp\nExec=/bin/ok other\n"
            )
            .is_ok()
        );
        assert_eq!(
            resolve_desktop_command_with_probe("OtherApp", &dirs, &probe),
            Some("/bin/ok other".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_exec_strips_flatpak_markers_flags_dangling_and_unclosed_quotes() {
        assert_eq!(
            parse_desktop_exec(
                "flatpak run --branch=stable --file-forwarding org.example.App @@u %U @@"
            ),
            Some(vec![
                "flatpak".to_string(),
                "run".to_string(),
                "--branch=stable".to_string(),
                "org.example.App".to_string(),
            ])
        );
        assert_eq!(
            parse_desktop_exec("app -qwindowtitle %c --icon %i --keep"),
            Some(vec!["app".to_string(), "--keep".to_string()])
        );
        assert_eq!(
            parse_desktop_exec("vlc VPN=%f bluray://%f --ok"),
            Some(vec!["vlc".to_string(), "--ok".to_string()])
        );
        assert_eq!(parse_desktop_exec("app \"unclosed arg"), None);
    }

    #[test]
    fn desktop_dirs_ignore_empty_env_and_include_flatpak_exports() {
        let dirs = desktop_dirs_from(Some(""), Some(""), Some("/home/alice"));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/home/alice/.local/share/applications"),
                PathBuf::from("/home/alice/.local/share/flatpak/exports/share/applications"),
                PathBuf::from("/var/lib/flatpak/exports/share/applications"),
                PathBuf::from("/usr/local/share/applications"),
                PathBuf::from("/usr/share/applications"),
            ]
        );
        let custom = desktop_dirs_from(Some("/data"), Some("/s1::/s2"), Some("/home/alice"));
        assert_eq!(
            custom,
            vec![
                PathBuf::from("/data/applications"),
                PathBuf::from("/s1/applications"),
                PathBuf::from("/s2/applications"),
            ]
        );
    }

    #[test]
    fn write_atomic_preserves_dotfiles_and_sets_mode_600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("atomic-dot");
        let dotfile = dir.join(".saved-session.json");
        assert!(write_atomic(&dotfile, "first\n", true).is_ok());
        let mode = fs::metadata(&dotfile).map(|m| m.permissions().mode() & 0o777);
        assert_eq!(mode.ok(), Some(0o600));
        assert!(write_atomic(&dotfile, "second\n", true).is_ok());
        assert_eq!(
            fs::read_to_string(&dotfile).ok().as_deref(),
            Some("second\n")
        );
        assert_eq!(
            fs::read_to_string(prev_path(&dotfile)).ok().as_deref(),
            Some("first\n")
        );
        assert!(!temp_path(&dotfile).exists());
        let expected_tmp = dotfile.as_os_str().to_string_lossy().into_owned()
            + ".tmp."
            + &std::process::id().to_string();
        assert_eq!(temp_path(&dotfile), PathBuf::from(expected_tmp));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_special_workspace_and_system_classes_updated() {
        assert!(is_special_workspace("special"));
        assert!(is_special_workspace("special:magic"));
        assert!(!is_special_workspace("special-projects"));
        assert!(SYSTEM_CLASSES.contains(&"hyprpolkitagent"));
        assert!(SYSTEM_CLASSES.contains(&"polkit-gnome-authentication-agent-1"));
        assert!(SYSTEM_CLASSES.contains(&"xdg-desktop-portal-kde"));
        assert!(umbriel::UMBRIEL_SYSTEM_CLASSES.contains(&"dev.noctalia.UmbrielShortcuts"));
        assert!(umbriel::UMBRIEL_SYSTEM_CLASSES.contains(&"org.gnupg.pinentry-qt"));
        assert!(umbriel::UMBRIEL_SYSTEM_CLASSES.contains(&"pinentry-qt"));
        assert!(umbriel::UMBRIEL_SYSTEM_CLASSES.contains(&"gcr-prompter"));
        assert!(umbriel::UMBRIEL_SYSTEM_CLASSES.contains(&"xdg-desktop-portal-kde"));
    }

    #[test]
    fn apply_umbriel_event_skips_unchanged_windows() {
        let mut tracker = Tracker::with_compositor(Config::default(), Compositor::Umbriel);
        let ev = r#"{"event":"windows","data":[{"id":"w1","app_id":"kitty","workspace":"ws-1","pid":123}]}"#;
        let ev_reordered = r#"{"event":"windows","data":[{"pid":123,"workspace":"ws-1","app_id":"kitty","id":"w1","title":"changed"}]}"#;
        let ev_moved = r#"{"event":"windows","data":[{"id":"w1","app_id":"kitty","workspace":"ws-2","pid":123}]}"#;
        assert_eq!(tracker.apply_umbriel_event(ev), Ok(true));
        assert_eq!(tracker.apply_umbriel_event(ev_reordered), Ok(false));
        assert_eq!(tracker.apply_umbriel_event(ev_moved), Ok(true));
    }

    #[test]
    fn umbriel_workspaces_named_and_restore_toml_rules() {
        let ws = r#"[
            {"id":"a","index":1,"name":"code","named":true},
            {"id":"b","index":2,"name":"two","named":false},
            {"id":"c","index":3,"name":"","named":true},
            {"id":"d","index":4,"name":"four"}
        ]"#;
        assert_eq!(
            umbriel::parse_workspaces_json(ws),
            Ok(vec![
                ("a".to_string(), "code".to_string()),
                ("b".to_string(), "2".to_string()),
                ("c".to_string(), "3".to_string()),
                ("d".to_string(), "4".to_string()),
            ])
        );

        let entries = vec![
            Entry {
                workspace: "work".to_string(),
                cmd: "kitty".to_string(),
                class: "kitty".to_string(),
            },
            Entry {
                workspace: "special:magic".to_string(),
                cmd: "zen".to_string(),
                class: "zen".to_string(),
            },
            Entry {
                workspace: "2".to_string(),
                cmd: "steam".to_string(),
                class: "steam_app_12345".to_string(),
            },
        ];
        assert_restore_toml(
            &entries,
            "[[window_rule]]\n\
             match.at_startup = true\n\
             match.app_id = \"^kitty$\"\n\
             default_workspace = \"work\"\n\n\
             [[window_rule]]\n\
             match.at_startup = true\n\
             match.app_id = \"^zen$\"\n\
             default_workspace = 1\n",
        );
    }

    #[test]
    fn first_shell_token_and_restore_command_rescue() {
        assert_eq!(
            first_shell_token("/usr/bin/steam -cef-disable-gpu -pipewire"),
            Some("/usr/bin/steam".to_string())
        );
        assert_eq!(
            first_shell_token("'/opt/My App/run' --flag"),
            Some("/opt/My App/run".to_string())
        );
        assert_eq!(
            first_shell_token("'/opt/it'\\''s/run' arg"),
            Some("/opt/it's/run".to_string())
        );
        assert_eq!(first_shell_token("   "), None);
        assert_eq!(first_shell_token("'unclosed"), None);

        let dir = scratch_dir("restore-rescue");
        let apps = dir.join("apps");
        assert!(fs::create_dir_all(&apps).is_ok());
        assert!(
            fs::write(
                apps.join("com.example.App.desktop"),
                "[Desktop Entry]\nType=Application\nExec=/bin/rescued --run\n"
            )
            .is_ok()
        );
        let dirs = [apps];
        let probe = |prog: &str| prog == "/bin/rescued";
        let entry = Entry {
            workspace: "1".to_string(),
            cmd: "/bin/missing --old".to_string(),
            class: "com.example.App".to_string(),
        };
        assert_eq!(
            resolve_restore_command(&entry, &dirs, &probe),
            Some("/bin/rescued --run".to_string())
        );
        let unrescuable = Entry {
            workspace: "1".to_string(),
            cmd: "/bin/missing".to_string(),
            class: "no.such.App".to_string(),
        };
        assert_eq!(resolve_restore_command(&unrescuable, &dirs, &probe), None);
        let _ = fs::remove_dir_all(&dir);
    }

    fn apps(names: &[&str]) -> Vec<Entry> {
        names
            .iter()
            .map(|name| Entry {
                workspace: "1".to_string(),
                cmd: (*name).to_string(),
                class: (*name).to_string(),
            })
            .collect()
    }

    const FIVE: [&str; 5] = ["a", "b", "c", "d", "e"];

    #[test]
    fn shrink_gate_reboot_cascade_never_reaches_the_file() {
        let start = Instant::now();
        let secs = |n| start + Duration::from_secs(n);
        let mut gate = ShrinkGate::new(apps(&FIVE), Duration::from_secs(10));
        // 5 -> 4 -> 1 -> 0; each new disappearance restarts the delay.
        assert_eq!(gate.plan(apps(&FIVE[..4]), secs(0)), apps(&FIVE));
        assert_eq!(gate.plan(apps(&FIVE[..1]), secs(8)), apps(&FIVE));
        assert_eq!(gate.plan(Vec::new(), secs(16)), apps(&FIVE));
        assert_eq!(gate.plan(Vec::new(), secs(25)), apps(&FIVE));
        assert_eq!(gate.deadline(), Some(secs(26)));
    }

    #[test]
    fn shrink_gate_writes_a_close_that_survives_the_delay() {
        let start = Instant::now();
        let secs = |n| start + Duration::from_secs(n);
        let mut gate = ShrinkGate::new(apps(&FIVE), Duration::from_secs(10));
        assert_eq!(gate.plan(apps(&FIVE[..4]), secs(0)), apps(&FIVE));
        assert_eq!(gate.plan(apps(&FIVE[..4]), secs(9)), apps(&FIVE));
        assert_eq!(gate.plan(apps(&FIVE[..4]), secs(10)), apps(&FIVE[..4]));
        assert_eq!(gate.deadline(), None);
    }

    #[test]
    fn shrink_gate_adds_at_once_and_forgets_reappearances() {
        let start = Instant::now();
        let mut gate = ShrinkGate::new(apps(&FIVE[..4]), Duration::from_secs(10));
        assert_eq!(gate.plan(apps(&FIVE), start), apps(&FIVE));
        gate.mark_saved(apps(&FIVE[..4]));
        assert_eq!(gate.plan(apps(&["a", "e"]), start), apps(&FIVE));
        assert!(gate.deadline().is_some());
        assert_eq!(gate.plan(apps(&FIVE[..4]), start), apps(&FIVE[..4]));
        assert_eq!(gate.deadline(), None);
    }

    #[test]
    fn shrink_gate_with_zero_delay_passes_through() {
        let mut gate = ShrinkGate::new(apps(&FIVE), Duration::ZERO);
        assert_eq!(
            gate.plan(apps(&FIVE[..1]), Instant::now()),
            apps(&FIVE[..1])
        );
        let parsed = Config::parse("shrink_delay_secs = 3").map(|c| c.shrink_delay_secs);
        assert_eq!(parsed, Ok(3));
        assert!(Config::parse("shrink_delay_secs = 99999").is_err());
    }

    /// Isolated directory under the session temp root.
    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "hypr-session-track-test-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }
}
