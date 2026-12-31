//! Session source adapters for session2memory.

pub mod antigravity;
pub mod base;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod grok;
pub mod hermes;
pub mod muse;
pub mod openclaw;
pub mod openclaw_native;
pub mod opencode;
pub mod qwen;
pub mod registry;
pub mod text_log;

pub use antigravity::{
    conversation_id, conversation_info, conversations_of, data_root, transcript_path,
    AntigravityAdapter, ConversationInfo,
};
pub use claude::{ClaudeAdapter, ClaudeDesktopAdapter};
pub use codex::{discover_codex_homes, latest_state_db, CodexAdapter, MAIN_HOME_ID};
pub use cursor::{
    cursor_clean_text, cursor_texts_from_content, session_title, CursorAdapter, CursorCliAdapter,
};
pub use grok::GrokAdapter;
pub use hermes::HermesAdapter;
pub use muse::MuseAdapter;
pub use openclaw::OpenClawAdapter;
pub use openclaw_native::OpenClawNativeAdapter;
pub use opencode::OpenCodeAdapter;
pub use qwen::QwenAdapter;
pub use registry::{default_readers, load_plugin_adapters, register_adapter, AdapterFactory};
pub use s2m_core::models::{PipelineAdapter, SessionReader};
pub use text_log::touch_file_mtime;
