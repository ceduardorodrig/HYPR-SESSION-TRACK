//! Umbriel compositor IPC parsing and `--restore` rule generation.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use crate::json::{self, JsonValue};
use crate::{Entry, escape, is_special_workspace, xdg_config_home};

/// Built-in compositor / portal / shell classes filtered out of Umbriel snapshots.
pub const UMBRIEL_SYSTEM_CLASSES: &[&str] = &[
    "",
    "xdg-desktop-portal-umbriel",
    "xdg-desktop-portal-gtk",
    "xdg-desktop-portal-kde",
    "dev.noctalia.Noctalia",
    "dev.noctalia.UmbrielSharePicker",
    "dev.noctalia.UmbrielShortcuts",
    "polkit-gnome-authentication-agent-1",
    "hyprpolkitagent",
    "org.gnupg.pinentry-qt",
    "pinentry-qt",
    "gcr-prompter",
    "noctalia",
];

/// Minimum and maximum workspace index accepted by Umbriel `window_rule.default_workspace`.
const MIN_WORKSPACE_INDEX: i64 = 1;
const MAX_WORKSPACE_INDEX: i64 = 64;

/// Parsed non-scratchpad window from `umbriel windows --json` or `umbriel subscribe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UmbrielWindow {
    pub id: String,
    pub app_id: String,
    pub workspace: String,
    pub pid: u32,
}

/// Parsed NDJSON event from `umbriel subscribe windows,workspaces`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UmbrielEvent {
    Workspaces(Vec<(String, String)>),
    Windows(Vec<UmbrielWindow>),
    Ignore,
}

/// Computes the default Umbriel session output path from explicit env values.
pub fn default_umbriel_out_path_from(
    xdg: Option<&str>,
    home: Option<&str>,
) -> Result<PathBuf, String> {
    Ok(xdg_config_home(xdg, home)?
        .join("umbriel")
        .join("saved-session.json"))
}

/// Computes `$XDG_CONFIG_HOME/umbriel/session-restore.toml` from explicit env values.
pub fn default_umbriel_restore_path_from(
    xdg: Option<&str>,
    home: Option<&str>,
) -> Result<PathBuf, String> {
    Ok(xdg_config_home(xdg, home)?
        .join("umbriel")
        .join("session-restore.toml"))
}

/// Parses `umbriel workspaces --json` (or `data` array of a `workspaces` event)
/// into `(id, index_string)` pairs.
pub fn parse_workspaces_json(input: &str) -> Result<Vec<(String, String)>, String> {
    let value = json::parse(input)?;
    let items = value
        .as_array()
        .ok_or_else(|| "expected JSON array of workspaces".to_string())?;
    Ok(extract_workspaces(items))
}

fn extract_workspaces(items: &[JsonValue]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(JsonValue::as_str) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let named = obj.get("named").and_then(JsonValue::as_bool) == Some(true);
        let non_empty_name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .filter(|n| !n.is_empty());
        let label = if named && let Some(name) = non_empty_name {
            name.to_string()
        } else if let Some(index) = obj.get("index").and_then(JsonValue::as_i64) {
            index.to_string()
        } else if let Some(name) = non_empty_name {
            name.to_string()
        } else {
            id.to_string()
        };
        out.push((id.to_string(), label));
    }
    out
}

/// Parses `umbriel windows --json` (or `data` array of a `windows` event),
/// filtering out scratchpad windows (`scratchpad != ""`).
pub fn parse_windows_json(input: &str) -> Result<Vec<UmbrielWindow>, String> {
    let value = json::parse(input)?;
    let items = value
        .as_array()
        .ok_or_else(|| "expected JSON array of windows".to_string())?;
    Ok(extract_windows(items))
}

fn extract_windows(items: &[JsonValue]) -> Vec<UmbrielWindow> {
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let scratchpad = obj
            .get("scratchpad")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        if !scratchpad.is_empty() {
            continue;
        }
        let id = obj.get("id").and_then(JsonValue::as_str).unwrap_or("");
        let app_id = obj.get("app_id").and_then(JsonValue::as_str).unwrap_or("");
        let workspace = obj
            .get("workspace")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let pid = obj
            .get("pid")
            .and_then(JsonValue::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .unwrap_or(0);
        if id.is_empty() || app_id.is_empty() || workspace.is_empty() {
            continue;
        }
        out.push(UmbrielWindow {
            id: id.to_string(),
            app_id: app_id.to_string(),
            workspace: workspace.to_string(),
            pid,
        });
    }
    out
}

/// Parses one NDJSON line from `umbriel subscribe windows,workspaces`.
pub fn parse_subscribe_line(line: &str) -> Result<UmbrielEvent, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(UmbrielEvent::Ignore);
    }
    let value = json::parse(trimmed)?;
    let obj = value
        .as_object()
        .ok_or_else(|| "expected JSON object in subscribe stream".to_string())?;
    let event = obj.get("event").and_then(JsonValue::as_str).unwrap_or("");
    let Some(data) = obj.get("data").and_then(JsonValue::as_array) else {
        return Ok(UmbrielEvent::Ignore);
    };
    match event {
        "workspaces" => Ok(UmbrielEvent::Workspaces(extract_workspaces(data))),
        "windows" => Ok(UmbrielEvent::Windows(extract_windows(data))),
        _ => Ok(UmbrielEvent::Ignore),
    }
}

/// Parses `saved-session.json` into [`Entry`] values.
pub fn parse_saved_session(input: &str) -> Result<Vec<Entry>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let value = json::parse(trimmed)?;
    let items = value
        .as_array()
        .ok_or_else(|| "saved-session.json must be a JSON array".to_string())?;
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let workspace = obj
            .get("workspace")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .trim();
        let cmd = obj
            .get("cmd")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .trim();
        let class = obj
            .get("class")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .trim();
        if cmd.is_empty() {
            continue;
        }
        entries.push(Entry {
            workspace: workspace.to_string(),
            cmd: cmd.to_string(),
            class: class.to_string(),
        });
    }
    Ok(entries)
}

/// Escapes regex metacharacters so `app_id` matches literally inside `^...$`.
pub fn escape_regex_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn format_default_workspace(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(idx) = trimmed.parse::<i64>() {
        if (MIN_WORKSPACE_INDEX..=MAX_WORKSPACE_INDEX).contains(&idx) {
            return idx.to_string();
        }
        return "1".to_string();
    }
    if !trimmed.is_empty() && !is_special_workspace(trimmed) {
        return format!("\"{}\"", escape(trimmed));
    }
    "1".to_string()
}

/// Generates `~/.config/umbriel/session-restore.toml` containing `[[window_rule]]`
/// entries with ONLY `match.at_startup = true`, `match.app_id = "^<escaped>$"`,
/// and `default_workspace = <index|"name">`. Entries with an empty `class` or
/// `steam_app_*` are skipped.
pub fn generate_session_restore_toml(entries: &[Entry]) -> String {
    let mut out = String::from("# Generated by hypr-session-track --restore\n");
    for entry in entries {
        let class = entry.class.trim();
        if class.is_empty() || class.starts_with("steam_app_") {
            continue;
        }
        let workspace = format_default_workspace(&entry.workspace);
        let pattern = format!("^{}$", escape_regex_literal(class));
        out.push_str("\n[[window_rule]]\n");
        out.push_str("match.at_startup = true\n");
        out.push_str("match.app_id = \"");
        out.push_str(&escape(&pattern));
        out.push_str("\"\n");
        out.push_str(&format!("default_workspace = {workspace}\n"));
    }
    out
}
