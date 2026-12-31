//! Persistent NDJSON daemon for `session2memory auto serve`.
//!
//! Keeps a warm read-only `AutoStore` (with cached `MmapSearchIndex`) open across
//! requests while opening writable handles only for the duration of mutations.
//! Matches `apps/mac/Sources/S2MConsole/Backend.swift`'s `PersistentConsole` protocol:
//! - Request line:  `{"id": <u64>, "args": ["memories", "--scope", "coding"]}`
//! - Response line: `{"id": <u64>, "ok": true, "data": ...}` or `{"id": <u64>, "ok": false, "error": "..."}`

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use clap::Parser;
use s2m_auto::console;
use s2m_auto::run::DB_NAME as AUTO_DB_NAME;
use s2m_auto::AutoStore;
use s2m_core::models::{expand_user, path_to_posix};
use serde_json::{json, Value};

use crate::cli::ConsoleCliArgs;
use crate::commands::{execute_console_view, ConsoleArgs};
use crate::common::{CONSOLE_VIEWS, CONSOLE_WRITES};

#[derive(Debug, Parser)]
#[command(name = "console", no_binary_name = false)]
struct ServeConsoleParser {
    #[command(flatten)]
    args: ConsoleCliArgs,
}

/// Persistent session state shared across NDJSON requests.
pub struct ServeSession {
    store_dir: PathBuf,
    db_path: PathBuf,
    ro_store: Option<AutoStore>,
    #[cfg(unix)]
    ro_inode: Option<(u64, u64)>,
}

impl ServeSession {
    pub fn new(store: &Path) -> Self {
        let store_dir = expand_user(store);
        let db_path = store_dir.join(AUTO_DB_NAME);
        Self {
            store_dir,
            db_path,
            ro_store: None,
            #[cfg(unix)]
            ro_inode: None,
        }
    }

    fn ensure_ro_store(&mut self) -> Result<&AutoStore, String> {
        let Ok(meta) = std::fs::metadata(&self.db_path) else {
            self.ro_store = None;
            #[cfg(unix)]
            {
                self.ro_inode = None;
            }
            return Err(format!(
                "no store at {}; run `session2memory auto run` first",
                path_to_posix(&self.store_dir)
            ));
        };
        if !meta.is_file() {
            self.ro_store = None;
            #[cfg(unix)]
            {
                self.ro_inode = None;
            }
            return Err(format!(
                "no store at {}; run `session2memory auto run` first",
                path_to_posix(&self.store_dir)
            ));
        }
        #[cfg(unix)]
        let current_inode = {
            use std::os::unix::fs::MetadataExt;
            Some((meta.dev(), meta.ino()))
        };
        #[cfg(unix)]
        if self.ro_store.is_some() && self.ro_inode != current_inode {
            self.ro_store = None;
            self.ro_inode = None;
        }
        if self.ro_store.is_none() {
            let opened = AutoStore::open_read_only(&self.db_path)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("cannot open {}", path_to_posix(&self.db_path)))?;
            self.ro_store = Some(opened);
            #[cfg(unix)]
            {
                self.ro_inode = current_inode;
            }
        }
        match self.ro_store.as_ref() {
            Some(store) => Ok(store),
            None => Err("store unavailable".to_string()),
        }
    }

    /// Handle a single decoded NDJSON request line and return the JSON response object.
    pub fn handle_line(&mut self, line: &str) -> Value {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                return json!({
                    "id": Value::Null,
                    "ok": false,
                    "error": format!("invalid request: {err}"),
                });
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let Some(raw_args) = req.get("args").and_then(Value::as_array) else {
            return err_response(&id, "request missing `args` array");
        };
        let mut argv = Vec::with_capacity(raw_args.len() + 1);
        argv.push("console".to_string());
        for item in raw_args {
            match item.as_str() {
                Some(s) => argv.push(s.to_string()),
                None => return err_response(&id, "`args` entries must be strings"),
            }
        }
        let parsed = match ServeConsoleParser::try_parse_from(&argv) {
            Ok(p) => p.args,
            Err(err) => return err_response(&id, &err.to_string()),
        };

        let view = parsed.view.as_str();
        if !CONSOLE_VIEWS.contains(&view) {
            return err_response(
                &id,
                &format!("unknown view {view}; choose from {}", CONSOLE_VIEWS.join(", ")),
            );
        }
        if parsed.status != "all" && !console::STATUSES.contains(&parsed.status.as_str()) {
            return err_response(&id, &format!("unknown status {}", parsed.status));
        }
        if !matches!(parsed.scope.as_deref(), None | Some("coding") | Some("openclaw")) {
            return err_response(
                &id,
                &format!("unknown scope {}", parsed.scope.as_deref().unwrap_or("")),
            );
        }

        let store_dir = self.store_dir.clone();
        let c_args = ConsoleArgs {
            view,
            project: parsed.project.as_deref(),
            memory_id: parsed.memory_id.as_deref(),
            key: parsed.key.as_deref(),
            status: &parsed.status,
            tool: parsed.tool.as_deref(),
            reason: &parsed.reason,
            query: parsed.query.as_deref(),
            text: parsed.text.as_deref(),
            kind: parsed.kind.as_deref(),
            pending: parsed.pending,
            scope: parsed.scope.as_deref(),
            topic: parsed.topic.as_deref(),
            into: parsed.into.as_deref(),
            name: parsed.name.as_deref(),
            description: parsed.description.as_deref(),
            limit: parsed.limit,
            offset: parsed.offset,
            store: &store_dir,
        };

        let writes = CONSOLE_WRITES.contains(&view);
        let outcome = if writes {
            if !self.db_path.is_file() {
                Err(format!(
                    "no store at {}; run `session2memory auto run` first",
                    path_to_posix(&store_dir)
                ))
            } else {
                match AutoStore::open(&self.db_path) {
                    Ok(rw) => {
                        let res = execute_console_view(&rw, &store_dir, &c_args);
                        rw.shrink_memory();
                        drop(rw);
                        if let Some(ro) = self.ro_store.as_ref() {
                            ro.shrink_memory();
                        }
                        res
                    }
                    Err(err) => Err(err.to_string()),
                }
            }
        } else {
            match self.ensure_ro_store() {
                Ok(ro) => {
                    let res = execute_console_view(ro, &store_dir, &c_args);
                    if matches!(view, "memories" | "sessions" | "projects" | "search") {
                        ro.shrink_memory();
                    }
                    res
                }
                Err(err) => Err(err),
            }
        };

        match outcome {
            Ok(Some(data)) => json!({ "id": id, "ok": true, "data": data }),
            Ok(None) => err_response(&id, "not found"),
            Err(err) => err_response(&id, &err),
        }
    }
}

fn err_response(id: &Value, error: &str) -> Value {
    json!({
        "id": id,
        "ok": false,
        "error": error,
    })
}

/// Run the NDJSON daemon loop reading from `stdin` and writing to `stdout`.
pub fn run_serve(store: &Path) -> io::Result<()> {
    let mut session = ServeSession::new(store);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = session.handle_line(trimmed);
        let write_res = serde_json::to_writer(&mut writer, &response)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush());
        if let Err(err) = write_res {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(err);
        }
    }
    Ok(())
}
