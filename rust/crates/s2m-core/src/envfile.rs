//! Settings every invocation shares, read from one file (`~/.config/session2memory/env`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::models::{expand_user, path_to_posix};

pub const ENV_FILE_ENV: &str = "SESSION2MEMORY_ENV_FILE";
pub const DEFAULT_ENV_FILE: &str = "~/.config/session2memory/env";
pub const PREFIX: &str = "SESSION2MEMORY_";

static LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)=(.*)$").expect("regex"));

/// Locate the shared settings file from `environ`.
pub fn env_file(environ: &HashMap<String, String>) -> PathBuf {
    let raw = environ
        .get(ENV_FILE_ENV)
        .filter(|s| !s.is_empty())
        .map_or(DEFAULT_ENV_FILE, String::as_str);
    expand_user(Path::new(raw))
}

/// Locate the shared settings file from the current process environment.
pub fn env_file_from_process() -> PathBuf {
    let raw = std::env::var(ENV_FILE_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ENV_FILE.to_string());
    expand_user(Path::new(&raw))
}

/// Parse `NAME=value` lines (`export` and matching single/double quotes allowed)
/// for variables prefixed with `SESSION2MEMORY_`.
pub fn parse_env(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(caps) = LINE_RE.captures(line) else {
            continue;
        };
        let key = &caps[1];
        if !key.starts_with(PREFIX) {
            continue;
        }
        let mut value = caps[2].trim();
        if value.len() >= 2 {
            let bytes = value.as_bytes();
            let first = bytes[0];
            let last = bytes[bytes.len() - 1];
            if first == last && (first == b'"' || first == b'\'') {
                value = &value[1..value.len() - 1];
            }
        }
        values.insert(key.to_string(), value.to_string());
    }
    values
}

/// Read the shared settings file and insert missing `SESSION2MEMORY_*` entries into `environ`.
///
/// Returns `Some(note)` when the file existed but could not be used (e.g. group/world readable).
pub fn load_env_file(environ: &mut HashMap<String, String>) -> Option<String> {
    let path = env_file(environ);
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Some(format!(
                "{} is readable by others and was ignored (chmod 600 it)",
                path_to_posix(&path)
            ));
        }
    }
    let text = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            return Some(format!(
                "{} could not be read ({})",
                path_to_posix(&path),
                err.kind()
            ));
        }
    };
    for (name, value) in parse_env(&text) {
        if name != ENV_FILE_ENV {
            environ.entry(name).or_insert(value);
        }
    }
    None
}

/// Read the shared settings file into the current process environment.
/// Existing environment variables win.
pub fn load_env_file_into_process() -> Option<String> {
    let path = env_file_from_process();
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Some(format!(
                "{} is readable by others and was ignored (chmod 600 it)",
                path_to_posix(&path)
            ));
        }
    }
    let text = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            return Some(format!(
                "{} could not be read ({})",
                path_to_posix(&path),
                err.kind()
            ));
        }
    };
    for (name, value) in parse_env(&text) {
        if name != ENV_FILE_ENV && std::env::var_os(&name).is_none() {
            std::env::set_var(name, value);
        }
    }
    None
}
