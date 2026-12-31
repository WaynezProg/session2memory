use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::models::{path_to_posix, SessionRecord, WorkspaceIdentity};

static SLUG_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9]+").expect("valid slug regex"));

fn slug_base(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let cleaned = SLUG_SPLIT_RE.replace_all(&name, "-");
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "workspace".to_string()
    } else {
        trimmed.to_string()
    }
}

fn short_digest(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(path_to_posix(path).as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..8].to_string()
}

/// Deterministic workspace identifier: `<slug>-<8-char sha256 prefix of posix path>`.
pub fn workspace_id_for(canonical: &Path) -> String {
    format!("{}-{}", slug_base(canonical), short_digest(canonical))
}

/// Resolve a path similarly to Python's `Path.resolve(strict=False)`.
///
/// Makes relative paths absolute, normalizes `.` and `..`, and resolves symlinks on
/// existing prefixes (including macOS `/var` -> `/private/var`) without failing when
/// trailing components do not exist.
pub fn resolve_non_strict(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };

    let mut out = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => {
                out.push(seg);
                if let Ok(canon) = fs::canonicalize(&out) {
                    out = canon;
                }
            }
        }
    }
    out
}

/// Return the enclosing git repository root for `cwd`, if any.
pub fn find_git_root(cwd: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if root.is_empty() {
        return None;
    }
    Some(resolve_non_strict(Path::new(&root)))
}

/// Derive canonical workspace identity for a `SessionRecord`.
pub fn resolve_workspace(record: &SessionRecord) -> WorkspaceIdentity {
    let opened_cwd = record.cwd.as_deref().map(resolve_non_strict);
    let source_parent = record
        .source_path
        .parent()
        .map(resolve_non_strict)
        .unwrap_or_else(|| resolve_non_strict(Path::new("")));

    let (repo_root, canonical) = match &opened_cwd {
        Some(cwd) if cwd.exists() => {
            let root = find_git_root(cwd);
            let canon = root.clone().unwrap_or_else(|| cwd.clone());
            (root, canon)
        }
        Some(cwd) => (None, cwd.clone()),
        None => (None, source_parent),
    };

    let workspace_id = workspace_id_for(&canonical);
    WorkspaceIdentity {
        workspace_id,
        canonical_path: canonical,
        repo_root,
        opened_cwd,
        tool_workspace_id: record.tool_workspace_id.clone(),
    }
}
