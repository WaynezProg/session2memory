//! Add or remove the session-start memory hook in agent settings files.
//!
//! Mirrors Python's `src/session2memory/hook_install.py`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use s2m_core::llm_extract::shlex_split;
use s2m_core::models::{expand_user, path_to_posix};
use serde_json::{json, Map, Value};

use crate::opencode_plugin;
use crate::timestamps::{atomic_write_text_preserve_mode, local_stamp_seconds, path_realpath};

pub const HOOK_COMMAND_MARKER: &str = "session-start-hook --agent";
pub const HOOK_MATCHER: &str = "startup|clear";
pub const HOOK_TIMEOUT_SECONDS: u64 = 5;
pub const DEFAULT_SEEN_DIR: &str = "~/.local/share/session2memory/hook-seen";
pub const ANTIGRAVITY_HOOK_NAME: &str = "session2memory";
pub const CURSOR_HOOKS_VERSION: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHook {
    pub settings: &'static str,
    pub event: &'static str,
    pub matcher: Option<&'static str>,
    pub once_per_session: bool,
    pub session_env: Option<&'static str>,
    pub observe_event: Option<&'static str>,
    pub layout: &'static str,
}

impl AgentHook {
    pub fn output(&self) -> &'static str {
        self.layout
    }
}

pub fn agent_hooks() -> BTreeMap<&'static str, AgentHook> {
    let mut m = BTreeMap::new();
    m.insert(
        "claude",
        AgentHook {
            settings: "~/.claude/settings.json",
            event: "SessionStart",
            matcher: Some(HOOK_MATCHER),
            once_per_session: false,
            session_env: None,
            observe_event: None,
            layout: "claude",
        },
    );
    m.insert(
        "codex",
        AgentHook {
            settings: "~/.codex/hooks.json",
            event: "SessionStart",
            matcher: None,
            once_per_session: false,
            session_env: None,
            observe_event: None,
            layout: "claude",
        },
    );
    m.insert(
        "muse",
        AgentHook {
            settings: "~/.config/muse/settings.json",
            event: "SessionStart",
            matcher: None,
            once_per_session: false,
            session_env: None,
            observe_event: None,
            layout: "claude",
        },
    );
    m.insert(
        "grok",
        AgentHook {
            settings: "~/.grok/hooks/session2memory.json",
            event: "PostToolUse",
            matcher: None,
            once_per_session: true,
            session_env: Some("GROK_SESSION_ID"),
            observe_event: Some("SessionStart"),
            layout: "claude",
        },
    );
    m.insert(
        "antigravity",
        AgentHook {
            settings: "~/.gemini/config/hooks.json",
            event: "SessionStart",
            matcher: None,
            once_per_session: true,
            session_env: None,
            observe_event: None,
            layout: "antigravity",
        },
    );
    m.insert(
        "cursor",
        AgentHook {
            settings: "~/.cursor/hooks.json",
            event: "sessionStart",
            matcher: None,
            once_per_session: false,
            session_env: None,
            observe_event: None,
            layout: "cursor",
        },
    );
    m.insert(
        "opencode",
        AgentHook {
            settings: "~/.config/opencode/plugins/session2memory.js",
            event: "SessionStart",
            matcher: None,
            once_per_session: true,
            session_env: None,
            observe_event: None,
            layout: "opencode",
        },
    );
    m
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    pub settings_path: PathBuf,
    pub action: String,
    pub command: String,
    pub backup_path: Option<PathBuf>,
}

pub fn default_executable() -> PathBuf {
    env::current_exe().unwrap_or_else(|_| PathBuf::from("session2memory"))
}

pub fn hook_command(
    executable: &Path,
    agent: &str,
    seen_dir: &str,
    openclaw_state_dir: Option<&str>,
) -> anyhow::Result<String> {
    let hooks = agent_hooks();
    let Some(spec) = hooks.get(agent) else {
        anyhow::bail!("unknown agent {agent:?}");
    };
    let mut base = format!(
        "'{}' session-start-hook --agent {agent}",
        path_to_posix(executable)
    );
    if let Some(oc) = openclaw_state_dir.filter(|s| !s.is_empty()) {
        base.push_str(&format!(
            " --openclaw-state-dir {}",
            crate::timestamps::shlex_quote(oc)
        ));
    }
    if !spec.once_per_session {
        return Ok(base);
    }
    let command = format!("{base} --event {} --once{}", spec.event, seen_option(seen_dir));
    let Some(session_env) = spec.session_env else {
        return Ok(command);
    };
    let dir = if let Some(rest) = seen_dir.strip_prefix('~') {
        format!("$HOME{rest}")
    } else {
        seen_dir.to_string()
    };
    let marker = format!("\"{dir}/{agent}-${{{session_env}:-}}\"");
    Ok(format!("[ -s {marker} ] && exit 0; {command}"))
}

fn seen_option(seen_dir: &str) -> String {
    if seen_dir == DEFAULT_SEEN_DIR {
        String::new()
    } else {
        format!(" --seen-dir '{seen_dir}'")
    }
}

pub fn hook_entries(
    executable: &Path,
    agent: &str,
    seen_dir: &str,
    openclaw_state_dir: Option<&str>,
) -> anyhow::Result<Map<String, Value>> {
    let hooks = agent_hooks();
    let Some(spec) = hooks.get(agent) else {
        anyhow::bail!("unknown agent {agent:?}");
    };
    let make_group = |command: String| -> Value {
        let inner = json!([{
            "type": "command",
            "command": command,
            "timeout": HOOK_TIMEOUT_SECONDS,
        }]);
        match spec.matcher {
            Some(matcher) => json!({ "matcher": matcher, "hooks": inner }),
            None => json!({ "hooks": inner }),
        }
    };
    let mut entries = Map::new();
    entries.insert(
        spec.event.to_string(),
        make_group(hook_command(executable, agent, seen_dir, openclaw_state_dir)?),
    );
    if let Some(observe_event) = spec.observe_event {
        let observer = format!(
            "'{}' session-start-hook --agent {agent} --event {observe_event} --observe{}",
            path_to_posix(executable),
            seen_option(seen_dir)
        );
        entries.insert(observe_event.to_string(), make_group(observer));
    }
    Ok(entries)
}

pub fn pinned_openclaw_state_dir() -> Option<String> {
    let raw = env::var("OPENCLAW_STATE_DIR").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = expand_user(Path::new(trimmed));
    Some(path_to_posix(&path_realpath(&expanded)))
}

pub fn is_our_command(command: &str) -> bool {
    let segment = command.rsplit(';').next().unwrap_or(command).trim();
    let Ok(tokens) = shlex_split(segment) else {
        return false;
    };
    tokens.len() >= 3 && tokens[1] == "session-start-hook" && tokens[2] == "--agent"
}

fn is_our_hook(hook: &Value) -> bool {
    hook.as_object()
        .and_then(|o| o.get("command"))
        .and_then(Value::as_str)
        .is_some_and(is_our_command)
}

fn without_ours(groups: &[Value]) -> (Vec<Value>, bool) {
    let mut kept = Vec::new();
    let mut found = false;
    for group in groups {
        let Some(obj) = group.as_object() else {
            kept.push(group.clone());
            continue;
        };
        let Some(hooks) = obj.get("hooks").and_then(Value::as_array) else {
            kept.push(group.clone());
            continue;
        };
        if !hooks.iter().any(is_our_hook) {
            kept.push(group.clone());
            continue;
        }
        found = true;
        let others: Vec<Value> = hooks.iter().filter(|h| !is_our_hook(h)).cloned().collect();
        if !others.is_empty() {
            let mut updated = obj.clone();
            updated.insert("hooks".to_string(), Value::Array(others));
            kept.push(Value::Object(updated));
        }
    }
    (kept, found)
}

#[allow(clippy::too_many_arguments)]
pub fn update_settings(
    settings_path: &Path,
    agent: &str,
    executable: Option<&Path>,
    seen_dir: &str,
    openclaw_state_dir: Option<&str>,
    remove: bool,
    apply: bool,
    now: Option<DateTime<Local>>,
) -> anyhow::Result<InstallPlan> {
    let specs = agent_hooks();
    let Some(spec) = specs.get(agent) else {
        let names: Vec<&str> = specs.keys().copied().collect();
        anyhow::bail!("unknown agent {agent:?}; expected one of {}", names.join(", "));
    };
    let default_exe = default_executable();
    let exe = executable.unwrap_or(&default_exe);
    let command = hook_command(exe, agent, seen_dir, openclaw_state_dir)?;

    match spec.layout {
        "antigravity" => {
            return update_named_hook(settings_path, &command, spec.event, remove, apply, now);
        }
        "opencode" => {
            return update_opencode_plugin(settings_path, &command, remove, apply);
        }
        "cursor" => {
            return update_cursor_hooks(settings_path, &command, spec.event, remove, apply, now);
        }
        _ => {}
    }

    let entries = hook_entries(exe, agent, seen_dir, openclaw_state_dir)?;
    let mut settings = read_json_object(settings_path)?;
    let mut hooks = match settings.get("hooks") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => anyhow::bail!("{}: 'hooks' is not an object", path_to_posix(settings_path)),
    };

    let mut events: Vec<String> = hooks.keys().cloned().collect();
    for name in entries.keys() {
        if !events.contains(name) {
            events.push(name.clone());
        }
    }

    let mut updated: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut found = false;
    for event in &events {
        let groups_val = hooks.get(event);
        let groups = match groups_val {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => arr.clone(),
            Some(_) => {
                if entries.contains_key(event) {
                    anyhow::bail!(
                        "{}: 'hooks.{event}' is not a list",
                        path_to_posix(settings_path)
                    );
                }
                continue;
            }
        };
        let (others, had) = without_ours(&groups);
        found |= had;
        let next = if remove || !entries.contains_key(event) {
            others
        } else {
            let mut v = others;
            if let Some(entry) = entries.get(event) {
                v.push(entry.clone());
            }
            v
        };
        updated.insert(event.clone(), next);
    }

    let unchanged = updated.iter().all(|(event, next)| {
        let current = hooks
            .get(event)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        next.as_slice() == current
    });

    let action = if remove {
        if found { "remove" } else { "none" }
    } else if unchanged {
        "none"
    } else if found {
        "replace"
    } else {
        "add"
    };

    if action == "none" || !apply {
        return Ok(InstallPlan {
            settings_path: settings_path.to_path_buf(),
            action: action.to_string(),
            command,
            backup_path: None,
        });
    }

    let backup = backup_file(settings_path, now)?;
    for (event, groups) in updated {
        if groups.is_empty() {
            hooks.remove(&event);
        } else {
            hooks.insert(event, Value::Array(groups));
        }
    }
    if hooks.is_empty() {
        settings.remove("hooks");
    } else {
        settings.insert("hooks".to_string(), Value::Object(hooks));
    }
    write_settings(settings_path, &settings)?;
    Ok(InstallPlan {
        settings_path: settings_path.to_path_buf(),
        action: action.to_string(),
        command,
        backup_path: backup,
    })
}

fn update_named_hook(
    settings_path: &Path,
    command: &str,
    event: &str,
    remove: bool,
    apply: bool,
    now: Option<DateTime<Local>>,
) -> anyhow::Result<InstallPlan> {
    let mut settings = read_json_object(settings_path)?;
    let current = settings.get(ANTIGRAVITY_HOOK_NAME);
    if let Some(cur) = current {
        if !named_entry_is_ours(cur) {
            anyhow::bail!(
                "{}: the entry named {ANTIGRAVITY_HOOK_NAME} was not written by this tool; \
                 it is left as it is",
                path_to_posix(settings_path)
            );
        }
    }
    let wanted = json!({
        event: [{
            "type": "command",
            "command": command,
            "timeout": HOOK_TIMEOUT_SECONDS,
        }]
    });
    let action = if remove {
        if current.is_some() { "remove" } else { "none" }
    } else if current == Some(&wanted) {
        "none"
    } else if current.is_some() {
        "replace"
    } else {
        "add"
    };
    if action == "none" || !apply {
        return Ok(InstallPlan {
            settings_path: settings_path.to_path_buf(),
            action: action.to_string(),
            command: command.to_string(),
            backup_path: None,
        });
    }
    let backup = backup_file(settings_path, now)?;
    if remove {
        settings.remove(ANTIGRAVITY_HOOK_NAME);
    } else {
        settings.insert(ANTIGRAVITY_HOOK_NAME.to_string(), wanted);
    }
    write_settings(settings_path, &settings)?;
    Ok(InstallPlan {
        settings_path: settings_path.to_path_buf(),
        action: action.to_string(),
        command: command.to_string(),
        backup_path: backup,
    })
}

fn named_entry_is_ours(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    if obj.is_empty() {
        return false;
    }
    let mut handlers = Vec::new();
    for val in obj.values() {
        if let Some(arr) = val.as_array() {
            handlers.extend(arr.iter());
        }
    }
    !handlers.is_empty() && handlers.into_iter().all(is_our_hook)
}

fn update_cursor_hooks(
    settings_path: &Path,
    command: &str,
    event: &str,
    remove: bool,
    apply: bool,
    now: Option<DateTime<Local>>,
) -> anyhow::Result<InstallPlan> {
    let mut settings = read_json_object(settings_path)?;
    let mut hooks = match settings.get("hooks") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => anyhow::bail!(
            "{}: expected hooks to be an object",
            path_to_posix(settings_path)
        ),
    };
    let handlers = match hooks.get(event) {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => anyhow::bail!(
            "{}: expected hooks.{event} to be a list",
            path_to_posix(settings_path)
        ),
    };
    let wanted = json!({
        "command": command,
        "timeout": HOOK_TIMEOUT_SECONDS,
    });
    let ours: Vec<Value> = handlers.iter().filter(|h| is_our_hook(h)).cloned().collect();
    let others: Vec<Value> = handlers.iter().filter(|h| !is_our_hook(h)).cloned().collect();
    let action = if remove {
        if !ours.is_empty() { "remove" } else { "none" }
    } else if ours.len() == 1 && ours[0] == wanted {
        "none"
    } else if !ours.is_empty() {
        "replace"
    } else {
        "add"
    };
    if action == "none" || !apply {
        return Ok(InstallPlan {
            settings_path: settings_path.to_path_buf(),
            action: action.to_string(),
            command: command.to_string(),
            backup_path: None,
        });
    }
    let backup = backup_file(settings_path, now)?;
    let mut kept = others;
    if !remove {
        kept.push(wanted);
    }
    if kept.is_empty() {
        hooks.remove(event);
    } else {
        hooks.insert(event.to_string(), Value::Array(kept));
    }
    settings
        .entry("version".to_string())
        .or_insert_with(|| json!(CURSOR_HOOKS_VERSION));
    settings.insert("hooks".to_string(), Value::Object(hooks));
    write_settings(settings_path, &settings)?;
    Ok(InstallPlan {
        settings_path: settings_path.to_path_buf(),
        action: action.to_string(),
        command: command.to_string(),
        backup_path: backup,
    })
}

fn update_opencode_plugin(
    plugin_path: &Path,
    command: &str,
    remove: bool,
    apply: bool,
) -> anyhow::Result<InstallPlan> {
    let current = if plugin_path.exists() {
        let content = fs::read_to_string(plugin_path)?;
        let embedded = opencode_plugin::embedded_command(&content);
        if !embedded.as_deref().is_some_and(is_our_command) {
            anyhow::bail!(
                "{}: this plugin was not written by this tool; it is left as it is",
                path_to_posix(plugin_path)
            );
        }
        Some(content)
    } else {
        None
    };
    let wanted = opencode_plugin::render(command, HOOK_TIMEOUT_SECONDS);
    let action = if remove {
        if current.is_some() { "remove" } else { "none" }
    } else if current.as_deref() == Some(wanted.as_str()) {
        "none"
    } else if current.is_some() {
        "replace"
    } else {
        "add"
    };
    if action == "none" || !apply {
        return Ok(InstallPlan {
            settings_path: plugin_path.to_path_buf(),
            action: action.to_string(),
            command: command.to_string(),
            backup_path: None,
        });
    }
    if remove {
        fs::remove_file(plugin_path)?;
    } else {
        atomic_write_text_preserve_mode(plugin_path, &wanted, 0o644)?;
    }
    Ok(InstallPlan {
        settings_path: plugin_path.to_path_buf(),
        action: action.to_string(),
        command: command.to_string(),
        backup_path: None,
    })
}

fn read_json_object(path: &Path) -> anyhow::Result<Map<String, Value>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path)?;
    let loaded: Value = serde_json::from_str(&raw)?;
    match loaded {
        Value::Object(map) => Ok(map),
        _ => anyhow::bail!("{}: expected a JSON object", path_to_posix(path)),
    }
}

fn backup_file(settings_path: &Path, now: Option<DateTime<Local>>) -> anyhow::Result<Option<PathBuf>> {
    if !settings_path.exists() {
        return Ok(None);
    }
    let stamp = local_stamp_seconds(now);
    let file_name = settings_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("settings.json");
    let backup = settings_path.with_file_name(format!("{file_name}.bak-session2memory-{stamp}"));
    fs::copy(settings_path, &backup)?;
    Ok(Some(backup))
}

fn write_settings(settings_path: &Path, settings: &Map<String, Value>) -> anyhow::Result<()> {
    let mut text = serde_json::to_string_pretty(&Value::Object(settings.clone()))?;
    text.push('\n');
    atomic_write_text_preserve_mode(settings_path, &text, 0o600)?;
    Ok(())
}
