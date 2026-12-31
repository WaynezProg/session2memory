//! OpenCode JavaScript plugin template and command extractor.
//!
//! Mirrors Python's `src/session2memory/opencode_plugin.py`.

use std::sync::LazyLock;

use regex::Regex;

pub const PLUGIN_MARKER: &str = "// session2memory-managed:";

static COMMAND_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^const COMMAND = (".*")$"#).expect("valid command line regex")
});

const TEMPLATE: &str = r#"{marker} written by `session2memory hook-install --agent opencode`; reinstalling replaces it.
// Adds other agents' memory index and a one-time handoff to a new OpenCode session.
// Auto-loaded from ~/.config/opencode/plugins/; do not list it in opencode.json.
import { spawn } from "node:child_process"

const COMMAND = {command}
const TIMEOUT_MS = {timeout_ms}
const answers = new Map()

// The hook's answer for one session, or null. It never throws.
function ask(sessionID, directory) {
  return new Promise((resolve) => {
    let out = ""
    let done = false
    let child
    const finish = (value) => {
      if (done) return
      done = true
      clearTimeout(timer)
      resolve(value)
    }
    const timer = setTimeout(() => {
      try { child?.kill() } catch {}
      finish(null)
    }, TIMEOUT_MS)
    try {
      child = spawn("/bin/sh", ["-c", COMMAND], { stdio: ["pipe", "pipe", "ignore"] })
    } catch {
      return finish(null)
    }
    child.on("error", () => finish(null))
    child.stdout.on("data", (chunk) => { out += chunk })
    child.on("close", () => {
      try {
        const answer = JSON.parse(out || "{}")
        const text = answer?.additionalContext
        finish(typeof text === "string" && text ? text : null)
      } catch {
        finish(null)
      }
    })
    child.stdin.on("error", () => {})
    child.stdin.end(JSON.stringify({
      session_id: sessionID,
      cwd: directory,
      source: "startup",
      hook_event_name: "SessionStart",
    }))
  })
}

// Asked once per session in this process; every later request reuses the answer.
function memoryFor(sessionID, lookup) {
  let answer = answers.get(sessionID)
  if (!answer) {
    answer = lookup().then((found) => (found ? ask(sessionID, found) : null)).catch(() => null)
    answers.set(sessionID, answer)
    if (answers.size > 512) answers.delete(answers.keys().next().value)
  }
  return answer
}

const Session2MemoryPlugin = {
  id: "session2memory",

  async setup(ctx) {
    if (typeof ctx?.session?.hook !== "function") return
    await ctx.session.hook("context", async (event) => {
      const id = event?.sessionID
      if (typeof id !== "string" || !Array.isArray(event?.system)) return
      const text = await memoryFor(id, async () => {
        let info
        try { info = await ctx.session.get({ sessionID: id }) } catch {}
        if (info?.parentID) return null // a subagent's session: its parent has the memory
        return info?.location?.directory ?? ctx.location?.directory ?? process.cwd()
      })
      if (text) event.system.push({ type: "text", text })
    })
  },

  async server(input) {
    const directory = input?.directory ?? process.cwd()
    return {
      "experimental.chat.system.transform": async (hook, output) => {
        const id = hook?.sessionID
        if (typeof id !== "string" || !Array.isArray(output?.system)) return
        const text = await memoryFor(id, async () => directory)
        if (text) output.system.push(text)
      },
    }
  },
}

export default Session2MemoryPlugin
export { Session2MemoryPlugin }
"#;

/// Render the OpenCode JavaScript plugin source that runs `command`.
pub fn render(command: &str, timeout_seconds: u64) -> String {
    let encoded_command = serde_json::to_string(command).unwrap_or_else(|_| "\"\"".to_string());
    TEMPLATE
        .replace("{marker}", PLUGIN_MARKER)
        .replace("{command}", &encoded_command)
        .replace("{timeout_ms}", &(timeout_seconds * 1000).to_string())
}

/// Extract the embedded command from a plugin file written by [`render`], or `None`.
pub fn embedded_command(source: &str) -> Option<String> {
    if !source.starts_with(PLUGIN_MARKER) {
        return None;
    }
    let caps = COMMAND_LINE_RE.captures(source)?;
    let raw = caps.get(1)?.as_str();
    serde_json::from_str::<String>(raw).ok()
}
