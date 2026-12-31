//! Who may read what: OpenClaw agents only see what OpenClaw agents produced.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;

use regex::Regex;
use s2m_core::models::{expand_user, path_to_posix};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const READER_ENV: &str = "SESSION2MEMORY_READER";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Coding,
    Openclaw,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Scope::Coding => "coding",
            Scope::Openclaw => "openclaw",
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "coding" => Ok(Scope::Coding),
            "openclaw" => Ok(Scope::Openclaw),
            other => Err(format!("unknown scope {other}")),
        }
    }
}

/// Reader identity controls isolation: `Coding` reads coding + openclaw;
/// `Openclaw` reads only openclaw.
pub type Reader = Scope;

static WORKING_DIRECTORY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^Working directory: (/.+)$").ok());

/// Normalize a path lexically (similar to Python's `os.path.abspath`) without
/// requiring it to exist on disk.
pub fn abspath(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// Resolve symlinks as far as possible, mirroring Python's `Path.resolve(strict=False)`.
pub fn resolve_non_strict(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    let abs = abspath(path);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = abs.as_path();
    loop {
        if let Ok(resolved) = fs::canonicalize(cursor) {
            let mut out = resolved;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        if let Some(name) = cursor.file_name() {
            tail.push(name.to_os_string());
        }
        match cursor.parent() {
            Some(parent) if parent != cursor => cursor = parent,
            _ => return abs,
        }
    }
}

fn absolute_posix(path: &Path) -> String {
    path_to_posix(&abspath(&expand_user(path)))
}

fn plugin_session_folders(state_dir: &Path) -> Vec<PathBuf> {
    let base = state_dir.join("plugin-state");
    let Ok(entries) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let candidate = entry.path().join("sessions");
        if candidate.is_dir() {
            found.push(candidate);
        }
    }
    found.sort();
    found
}

fn profile_workspaces(state_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("workspace-") {
            let path = entry.path();
            if path.is_dir() {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

fn configured_workspaces(state_dir: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(state_dir.join("openclaw.json")) else {
        return Vec::new();
    };
    let Ok(loaded) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(agents) = loaded.get("agents").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut sections: Vec<&Value> = Vec::new();
    if let Some(defaults) = agents.get("defaults") {
        sections.push(defaults);
    }
    for key in ["entries", "list"] {
        if let Some(val) = agents.get(key) {
            match val {
                Value::Object(map) => sections.extend(map.values()),
                Value::Array(arr) => sections.extend(arr.iter()),
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    for section in sections {
        if let Some(raw) = section.get("workspace").and_then(Value::as_str) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let path = expand_user(Path::new(trimmed));
                if path.is_absolute() {
                    found.push(path);
                }
            }
        }
    }
    found
}

/// Directories whose sessions belong to OpenClaw agents, given OpenClaw's state dir.
pub fn openclaw_roots(state_dir: &Path) -> Vec<PathBuf> {
    let configured = configured_workspaces(state_dir);
    let mut roots = vec![state_dir.join("agents"), state_dir.join("workspace")];
    roots.extend(profile_workspaces(state_dir));
    roots.extend(plugin_session_folders(state_dir));
    roots.extend(configured.iter().cloned());

    if let Some(parent) = state_dir.parent() {
        let sibling = parent.join("workspaces");
        let in_home = dirs::home_dir()
            .map(|h| absolute_posix(parent) == absolute_posix(&h))
            .unwrap_or(false);
        let name_is_state = state_dir
            .file_name()
            .is_some_and(|n| n == "state");
        let configured_in_sibling = configured
            .iter()
            .any(|one| within(one, std::slice::from_ref(&sibling)));
        if (name_is_state || configured_in_sibling) && !in_home {
            roots.push(sibling);
        }
    }

    let mut seen = BTreeSet::new();
    roots
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// The agent workspace a plugin's session folder was working for, if declared in `AGENTS.md`.
pub fn plugin_session_owner(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let abs = abspath(path);
    let parts: Vec<std::ffi::OsString> = abs.components().map(|c| c.as_os_str().to_os_string()).collect();
    let mut folder: Option<PathBuf> = None;
    if parts.len() >= 4 {
        for index in 0..(parts.len() - 3) {
            if parts[index] == "plugin-state" && parts[index + 2] == "sessions" {
                let mut buf = PathBuf::new();
                for part in &parts[..index + 4] {
                    buf.push(part);
                }
                folder = Some(buf);
                break;
            }
        }
    }
    let folder = folder?;
    if !within(&folder, roots) {
        return None;
    }
    let mut file = File::open(folder.join("AGENTS.md")).ok()?;
    let mut bytes = vec![0u8; 200_000];
    let n = file.read(&mut bytes).ok()?;
    bytes.truncate(n);
    let text = String::from_utf8_lossy(&bytes);
    let re = WORKING_DIRECTORY_RE.as_ref()?;
    let caps = re.captures(&text)?;
    let workspace = PathBuf::from(caps.get(1)?.as_str().trim());
    if within(&workspace, roots) && workspace != folder {
        Some(workspace)
    } else {
        None
    }
}

/// Whether `path` is under one of `roots`, as written or after following symlinks.
pub fn within(path: &Path, roots: &[PathBuf]) -> bool {
    let spellings = [
        path_to_posix(&resolve_non_strict(path)),
        path_to_posix(&abspath(path)),
    ];
    for root in roots {
        let bases = [
            path_to_posix(&resolve_non_strict(root)),
            path_to_posix(&abspath(root)),
        ];
        for base in &bases {
            let prefix = format!("{base}/");
            if spellings
                .iter()
                .any(|one| one == base || one.starts_with(&prefix))
            {
                return true;
            }
        }
    }
    false
}

/// Returns `Some(Scope::Openclaw)` when the calling process is an OpenClaw agent.
pub fn forced_reader(
    env: &HashMap<String, String>,
    cwd: &Path,
    state_dir: &Path,
) -> Option<Reader> {
    forced_reader_lookup(|k| env.get(k).map(String::as_str), cwd, state_dir)
}

/// Generic lookup form of `forced_reader` avoiding map copies.
pub fn forced_reader_lookup<'a>(
    get_env: impl Fn(&str) -> Option<&'a str>,
    cwd: &Path,
    state_dir: &Path,
) -> Option<Reader> {
    let roots = openclaw_roots(state_dir);
    if get_env(READER_ENV) == Some("openclaw")
        || get_env("OPENCLAW_SHELL").is_some_and(|v| !v.is_empty())
        || within(cwd, &roots)
    {
        return Some(Scope::Openclaw);
    }
    for name in ["PWD", "CODEX_HOME"] {
        if let Some(value) = get_env(name) {
            if !value.is_empty() && within(Path::new(value), &roots) {
                return Some(Scope::Openclaw);
            }
        }
    }
    None
}
