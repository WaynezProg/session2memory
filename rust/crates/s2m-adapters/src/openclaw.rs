use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use s2m_core::models::{PipelineAdapter, SessionRecord};

use crate::text_log::{discover_text_log_files, iter_text_log_sessions, read_log_file};

pub struct OpenClawAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl OpenClawAdapter {
    pub const TOOL: &'static str = "openclaw";

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            skipped: Mutex::new(Vec::new()),
        }
    }

    pub fn skipped(&self) -> Vec<String> {
        self.skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl PipelineAdapter for OpenClawAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, date: &str) -> Result<Vec<PathBuf>> {
        Ok(discover_text_log_files(&self.root, date))
    }

    fn read_session(&self, path: &Path, session_id: &str) -> Result<Option<SessionRecord>> {
        let record = read_log_file(path, Self::TOOL)?;
        if record.session_id == session_id {
            Ok(Some(record))
        } else {
            Ok(None)
        }
    }

    fn iter_sessions(&self, date: &str) -> Result<Vec<SessionRecord>> {
        let mut skipped = Vec::new();
        let records = iter_text_log_sessions(&self.root, Self::TOOL, date, &mut skipped);
        *self.skipped.lock().unwrap_or_else(|e| e.into_inner()) = skipped;
        Ok(records)
    }
}
