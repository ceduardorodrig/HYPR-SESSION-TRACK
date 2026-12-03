-- Example Hyprland Lua autostart using `session-restore.lua`
-- Demonstrates UWSM launch prefix, secondary-monitor workspace fallback,
-- gaming class rule-skipping, and Steam splash-window match overrides.

local session_restore = require("session-restore")

local MONITOR2 = "HDMI-A-1"

local function is_secondary_connected(monitors)
    for _, m in ipairs(monitors or {}) do
        if m.enabled and m.name and (m.name == MONITOR2 or m.name:find("^PF")) then
            return true
        end
    end
    return false
end

hl.on("hyprland.start", function()
    hl.exec_cmd("xrdb -merge ~/.Xresources")
    hl.exec_cmd("uwsm app -- noctalia")
    hl.exec_cmd("xhost +SI:localuser:root")

    session_restore.restore({
        launch_prefix = "uwsm app -- ",
        rule_timeout_ms = 60000,
        skip_classes = {
            "gamescope",
            "org.prismlauncher.PrismLauncher",
            "PrismLauncher",
            "prismlauncher",
            "^steam_app",
            "^valheim",
            "^[Mm]inecraft",
            "^pcsx2",
            "^PCSX2",
            "^[Aa]zimuth",
        },
        match_overrides = {
            steam = { title = "negative:^(Launching\\.{3})$" },
        },
        map_workspace = function(ws, monitors)
            if not is_secondary_connected(monitors) and (ws == "4" or ws == "5" or ws == "6") then
                return "1"
            end
            return ws
        end,
    })
end)
