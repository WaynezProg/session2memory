use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use anyhow::{anyhow, Result};
use s2m_core::models::{PipelineAdapter, SessionReader};

use crate::antigravity::AntigravityAdapter;
use crate::claude::{ClaudeAdapter, ClaudeDesktopAdapter};
use crate::codex::CodexAdapter;
use crate::cursor::{CursorAdapter, CursorCliAdapter};
use crate::grok::GrokAdapter;
use crate::muse::MuseAdapter;
use crate::openclaw_native::OpenClawNativeAdapter;

pub type AdapterFactory = Arc<dyn Fn(PathBuf) -> Box<dyn PipelineAdapter> + Send + Sync>;

fn global_registry() -> &'static RwLock<BTreeMap<String, AdapterFactory>> {
    static REGISTRY: OnceLock<RwLock<BTreeMap<String, AdapterFactory>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(BTreeMap::new()))
}

/// Register a custom adapter factory under `tool`.
pub fn register_adapter(tool: impl Into<String>, factory: AdapterFactory) -> Result<()> {
    let name = tool.into();
    if name.trim().is_empty() {
        return Err(anyhow!("tool name is required"));
    }
    let mut reg = global_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    reg.insert(name, factory);
    Ok(())
}

/// Return all registered plugin adapter factories.
pub fn load_plugin_adapters() -> BTreeMap<String, AdapterFactory> {
    global_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// One `SessionReader` per registry-tracked tool, matching Python's `source_readers.default_readers()`.
pub fn default_readers() -> BTreeMap<String, SessionReader> {
    let mut map: BTreeMap<String, SessionReader> = BTreeMap::new();
    let root = PathBuf::new();

    let codex = Arc::new(CodexAdapter::new(&root));
    map.insert(
        "codex".to_string(),
        Arc::new(move |path: &Path, session_id: &str| codex.read_session(path, session_id)),
    );

    let claude = Arc::new(ClaudeAdapter::new(&root));
    map.insert(
        "claude".to_string(),
        Arc::new(move |path: &Path, session_id: &str| claude.read_session(path, session_id)),
    );

    let claude_desktop = Arc::new(ClaudeDesktopAdapter::new(&root));
    map.insert(
        "claude-desktop".to_string(),
        Arc::new(move |path: &Path, session_id: &str| {
            claude_desktop.read_session(path, session_id)
        }),
    );

    let openclaw_native = Arc::new(OpenClawNativeAdapter::new(&root));
    map.insert(
        "openclaw-native".to_string(),
        Arc::new(move |path: &Path, session_id: &str| {
            openclaw_native.read_session(path, session_id)
        }),
    );

    let grok = Arc::new(GrokAdapter::new(&root));
    map.insert(
        "grok".to_string(),
        Arc::new(move |path: &Path, session_id: &str| grok.read_session(path, session_id)),
    );

    let muse = Arc::new(MuseAdapter::new(&root));
    map.insert(
        "muse".to_string(),
        Arc::new(move |path: &Path, session_id: &str| muse.read_session(path, session_id)),
    );

    let antigravity = Arc::new(AntigravityAdapter::new(&root));
    map.insert(
        "antigravity".to_string(),
        Arc::new(move |path: &Path, session_id: &str| antigravity.read_session(path, session_id)),
    );

    let cursor = Arc::new(CursorAdapter::new(&root));
    map.insert(
        "cursor".to_string(),
        Arc::new(move |path: &Path, session_id: &str| cursor.read_session(path, session_id)),
    );

    let cursor_cli = Arc::new(CursorCliAdapter::new(&root));
    map.insert(
        "cursor-cli".to_string(),
        Arc::new(move |path: &Path, session_id: &str| cursor_cli.read_session(path, session_id)),
    );

    map
}
