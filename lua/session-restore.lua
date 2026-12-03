-- Generic workspace-aware session restorer for Hyprland Lua config.
-- Consumes the JSON array written by `hypr-session-track`.
--
-- Usage:
--   local session_restore = require("session-restore")
--   session_restore.setup({
--       launch_prefix = "uwsm app -- ",
--       rule_timeout_ms = 60000,
--       skip_classes = { "gamescope", "^steam_app" },
--       match_overrides = {
--           steam = { title = "negative:^(Launching\\.{3})$" },
--       },
--       map_workspace = function(ws, monitors) return ws end,
--   })

local M = {}

local json_escapes = {
    ['"']  = '"',
    ["\\"] = "\\",
    ["/"]  = "/",
    ["n"]  = "\n",
    ["r"]  = "\r",
    ["t"]  = "\t",
    ["b"]  = "\b",
    ["f"]  = "\f",
}

local function parse_json_string(str, pos)
    local i = pos + 1
    local len = #str
    local buf = {}
    while i <= len do
        local ch = str:sub(i, i)
        if ch == '"' then
            return table.concat(buf), i + 1
        elseif ch == "\\" then
            local nxt = str:sub(i + 1, i + 1)
            buf[#buf + 1] = json_escapes[nxt] or nxt
            i = i + 2
        else
            buf[#buf + 1] = ch
            i = i + 1
        end
    end
    return nil, len + 1
end

local function skip_ws(str, pos)
    local _, nxt = str:find("^[ \t\r\n]*", pos)
    return (nxt or pos - 1) + 1
end

--- Parses `saved-session.json` content into `{ workspace, cmd, class }` entries.
---@param content string
---@return table[]
function M.parse_entries(content)
    local entries = {}
    if type(content) ~= "string" or content == "" then
        return entries
    end
    local i = 1
    local len = #content
    while i <= len do
        local obj_start = content:find("{", i, true)
        if not obj_start then break end
        i = obj_start + 1
        local obj = {}
        while i <= len do
            i = skip_ws(content, i)
            local ch = content:sub(i, i)
            if ch == "}" then
                i = i + 1
                break
            elseif ch == "," then
                i = i + 1
            elseif ch == '"' then
                local key, after_key = parse_json_string(content, i)
                if not key then break end
                i = skip_ws(content, after_key)
                if content:sub(i, i) ~= ":" then break end
                i = skip_ws(content, i + 1)
                if content:sub(i, i) == '"' then
                    local val, after_val = parse_json_string(content, i)
                    if not val then break end
                    obj[key] = val
                    i = after_val
                else
                    local sep = content:find("[,}]", i)
                    if not sep then break end
                    i = sep
                end
            else
                i = i + 1
            end
        end
        if obj.workspace and obj.cmd then
            entries[#entries + 1] = {
                workspace = obj.workspace,
                cmd       = obj.cmd,
                class     = obj.class,
            }
        end
    end
    return entries
end

local function default_session_file()
    local xdg = os.getenv("XDG_CONFIG_HOME")
    local base = (xdg and xdg ~= "") and xdg or (os.getenv("HOME") .. "/.config")
    return base .. "/hypr/saved-session.json"
end

local function regex_escape(s)
    return (s:gsub("([\\^$.|?*+()%[%]%{%}])", "\\%1"))
end

local function is_skipped_class(cls, skip_classes)
    if not skip_classes or not cls or cls == "" then
        return false
    end
    if skip_classes[cls] == true then
        return true
    end
    for _, pat in ipairs(skip_classes) do
        if cls == pat or cls:find(pat) then
            return true
        end
    end
    return false
end

local function build_match_spec(class, match_overrides)
    local spec = { class = "^(" .. regex_escape(class) .. ")$" }
    local override = match_overrides and match_overrides[class]
    if type(override) == "table" then
        for k, v in pairs(override) do
            spec[k] = v
        end
    end
    return spec
end

--- Restores the saved session once using `hl` (Hyprland Lua API).
---@param opts table|nil
function M.restore(opts)
    opts = opts or {}
    local session_file = opts.session_file or default_session_file()
    local f = io.open(session_file, "r")
    if not f then return end
    local content = f:read("*a")
    f:close()

    local prefix = opts.launch_prefix or ""
    if prefix ~= "" and not prefix:find("%s$") then
        prefix = prefix .. " "
    end
    local rule_timeout_ms = opts.rule_timeout_ms or 60000
    local monitors = hl.get_monitors()
    local restore_rules = {}

    for idx, entry in ipairs(M.parse_entries(content)) do
        local target_ws = entry.workspace
        if type(opts.map_workspace) == "function" then
            target_ws = opts.map_workspace(entry.workspace, monitors) or entry.workspace
        end

        if entry.class and entry.class ~= "" and not is_skipped_class(entry.class, opts.skip_classes) then
            local rule = hl.window_rule({
                name = "session_restore_" .. idx,
                match = build_match_spec(entry.class, opts.match_overrides),
                workspace = target_ws .. " silent",
            })
            restore_rules[#restore_rules + 1] = rule
            hl.exec_cmd(prefix .. entry.cmd)
        else
            hl.exec_cmd(string.format("[workspace %s silent] %s%s", target_ws, prefix, entry.cmd))
        end
    end

    if #restore_rules > 0 then
        hl.timer(function()
            for _, rule in ipairs(restore_rules) do
                rule:set_enabled(false)
            end
        end, { timeout = rule_timeout_ms, type = "oneshot" })
    end
end

--- Registers `M.restore(opts)` on `hyprland.start`.
---@param opts table|nil
function M.setup(opts)
    hl.on("hyprland.start", function()
        M.restore(opts)
    end)
end

return M
