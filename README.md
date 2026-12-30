# session-track (hypr-session-track)

[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-blue?style=flat-square)](LICENSE)

Event-sourced Wayland session tracker for **Hyprland** and **Umbriel** (Rust `std`-only) with workspace-aware session restore.

`session-track` (also installed as the compatibility symlink `hypr-session-track`) keeps `$XDG_CONFIG_HOME/hypr/saved-session.json` (on Hyprland) or `$XDG_CONFIG_HOME/umbriel/saved-session.json` (on Umbriel) continuously accurate from the compositor's event stream, so sessions are restored on the same workspaces after a reboot or crash — without polling timers or unreliable shutdown hooks.

## Features

- **Zero external crates & crash-durable writes:** Rust `std`-only, `#![forbid(unsafe_code)]`, atomic writes (temp file `sync_all` + `.prev` backup + rename + parent-directory `fsync` durability).
- **Multi-compositor (`--compositor <auto|hyprland|umbriel>`):** auto-detects Umbriel (`UMBRIEL_SOCKET`) or Hyprland (`HYPRLAND_INSTANCE_SIGNATURE`) and supports explicit override.
- **Event-sourced:** on Hyprland, seeds from `hyprctl workspaces`/`hyprctl clients` and follows `.socket2.sock` (`openwindow`, `closewindow`, `movewindow(v2)`, `renameworkspace`, workspace events). On Umbriel, seeds from `umbriel workspaces --json` and `umbriel windows --json`, and follows `umbriel subscribe windows,workspaces`.
- **Umbriel native restore (`--restore`):** generates `$XDG_CONFIG_HOME/umbriel/session-restore.toml` with `[[window_rule]]` entries (`match.at_startup = true`, `match.app_id`, `default_workspace`), validates with `umbriel config validate`, reloads with `umbriel msg config-reload`, and spawns each saved command via `umbriel msg spawn`.
- **AppImage & sandbox aware:** resolves `/proc/<pid>/cmdline` and `/proc/<pid>/exe`, detects AppImage FUSE mounts (`/.mount_`) and recovers `APPIMAGE` from `/proc/<pid>/environ` (dropping dead mount paths from `argv[1..]`), and ignores `bwrap`/Flatpak shims.
- **Desktop-entry aware:** a binary under `/usr/lib*` or `/opt` is restored through the `Exec=` of its desktop entry (matched by class stem, then by `StartupWMClass`), because such packages ship a wrapper that exports environment the ELF cannot start without. `%u`/`%f` field codes are dropped and `Terminal=true`/`DBusActivatable=true` entries are skipped. `/usr/bin` and user paths are never rewritten.
- **`BootSettleGuard`:** protects an existing non-empty `saved-session.json` from being overwritten by a smaller partial session during the startup settle window (`boot_settle_secs`, default `30`s) until either the pre-boot entry count is reached or the window expires.
- **Generic Lua restorer (`lua/session-restore.lua`):** parses `saved-session.json`, creates named `hl.window_rule` entries (`session_restore_<idx>`) with automatic `hl.timer` cleanup, and supports custom `map_workspace`, `launch_prefix`, `skip_classes`, and `match_overrides`.

## Installation

```sh
git clone https://github.com/ceduardorodrig/HYPR-SESSION-TRACK.git
cd hypr-session-track
./scripts/install.sh
systemctl --user daemon-reload
systemctl --user enable --now hypr-session-track.service
```

By default `scripts/install.sh` installs the binary to `/usr/local/bin/session-track` with a `hypr-session-track -> session-track` symlink (override with `BINDIR=$HOME/.local/bin`) and the systemd user unit to `${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/hypr-session-track.service`.

## CLI Flags

| Flag | Meaning |
|---|---|
| `--once` | Print the JSON that would be written and exit (reads compositor IPC only, never the event stream) |
| `--write` | Write the current session now (repairs a stale file, bypassing `BootSettleGuard`), then exit |
| `--compositor C` | `auto`, `hyprland`, or `umbriel` (default: `auto` from `UMBRIEL_SOCKET` / `HYPRLAND_INSTANCE_SIGNATURE`) |
| `--restore` | Restore saved session (Umbriel: generates `session-restore.toml` with `match.at_startup = true`, validates, reloads, and runs `umbriel msg spawn`) |
| `--dry-run` | Log each write (or Umbriel restore plan) instead of performing it |
| `--socket PATH` | Explicit Hyprland event socket (default: `$XDG_RUNTIME_DIR/hypr/<sig>/.socket2.sock`) |
| `--out PATH` | Explicit output file (default: `$XDG_CONFIG_HOME/<hypr\|umbriel>/saved-session.json`) |
| `--config PATH` | Explicit config file (default: `$XDG_CONFIG_HOME/hypr-session-track/config.conf`) |
| `--settle-secs N` | Override `boot_settle_secs` (default: `30`) |
| `-h`, `--help` | Show help |

## Configuration (`config.conf`)

Optional INI/KV file at `$XDG_CONFIG_HOME/hypr-session-track/config.conf` (see [`examples/config.conf`](examples/config.conf)):

```ini
# Appended to built-in compositor classes:
# "", xdg-desktop-portal-hyprland, xdg-desktop-portal-gtk, hyprlock
extra_ignore_classes = noctalia, polkit-gnome-authentication-agent-1, waybar

# Boot settle guard window in seconds (0 disables)
boot_settle_secs = 30

# Special workspace handling: "1" (remap to workspace 1), "keep", or "skip"
special_workspace_target = 1

[class_commands]
# Custom class -> launch command mappings (merged over built-in defaults)
zen = zen-browser --new-window
```

## Lua Restorer (`lua/session-restore.lua`)

Copy or symlink `lua/session-restore.lua` into your Hyprland Lua config directory and call `setup(opts)` (or `restore(opts)` inside `hyprland.start`):

```lua
local session_restore = require("session-restore")

session_restore.setup({
    launch_prefix = "uwsm app -- ", -- optional, default ""
    rule_timeout_ms = 60000,        -- optional, default 60000
    skip_classes = { "gamescope", "^steam_app" },
    match_overrides = {
        steam = { title = "negative:^(Launching\\.{3})$" },
    },
    map_workspace = function(ws, monitors)
        return ws
    end,
})
```

See [`examples/psicopompo-autostart.lua`](examples/psicopompo-autostart.lua) for a full multi-monitor UWSM example.

## AppImage & `BootSettleGuard` Behavior

- **AppImage resolution:** When `/proc/<pid>/cmdline` or `/proc/<pid>/exe` points inside a `/.mount_` FUSE directory, `hypr-session-track` reads `APPIMAGE=` from `/proc/<pid>/environ` and replaces `argv[0]`. If `argv[1..]` also contains a `/.mount_` path (e.g. `app.asar`), `argv[1..]` is dropped so vanished FUSE mount paths never leak into `saved-session.json`. Child processes (e.g. `/bin/sh`) that merely inherit `APPIMAGE` in their environment are not rewritten.
- **`ShrinkGate`:** additions are saved at once; a disappearance is saved only after `shrink_delay_secs` (default `10`) without further closes. Pending removals are dropped if the tracker is stopped or loses the compositor, so apps closing during a reboot or logout stay saved. An app closed less than the delay before a shutdown is therefore restored.
- **`BootSettleGuard`:** At startup, the daemon counts the entries already present in `saved-session.json` (`pre_boot_len`) and **does not** write the initial `hyprctl` seed. During the settle window (`boot_settle_secs`), any event that would shrink the session below `pre_boot_len` is deferred (a 2s socket read timeout ensures a pending flush commits promptly once the window expires). Once `entries.len() >= pre_boot_len` or the window elapses, normal immediate writes resume.

## License

**GPL-3.0-only** — see [`LICENSE`](LICENSE). Copyright (C) 2026 Carlos Eduardo Rodrigues (SUMÆNIMÁ).

Copyleft by policy: you may run, study, share and modify this software at no cost, and every
distributed derivative must stay under the same licence. Permissive licences (MIT/Apache) are not
used for SUMÆNIMÁ public tools.

<div align="center">

### 🛡️ Human-in-the-Loop Agentic Engineering

Developed by [Carlos Eduardo Rodrigues](https://github.com/ceduardorodrig) with AI coding agents.
Every change is verified by the deterministic quality gate [StenioSentinel](https://github.com/ceduardorodrig/STENIO-SENTINEL).

</div>
