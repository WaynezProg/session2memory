//! One-shot setup planner: install memory hooks and nightly schedule.
//!
//! Mirrors Python's `src/session2memory/setup.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use s2m_core::llm_extract::shlex_split;
use s2m_core::models::{expand_user, path_to_posix};
use serde::Serialize;

use crate::hook_install::{
    agent_hooks, default_executable, pinned_openclaw_state_dir, update_settings,
};
use crate::timestamps::{path_realpath, shlex_join, shlex_quote};

pub const LABEL: &str = "com.session2memory.nightly";
pub const NIGHTLY_STEPS: &[&str] = &["scan", "archive", "curate", "reconcile", "embed", "export"];
pub const NIGHTLY_MAX_LLM_CALLS: usize = 40;
pub const SYSTEM_PATH: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"];

pub const AGENT_HOMES: &[(&str, &str)] = &[
    ("claude", "~/.claude"),
    ("codex", "~/.codex"),
    ("muse", "~/.config/muse"),
    ("grok", "~/.grok"),
    ("antigravity", "~/.gemini"),
    ("cursor", "~/.cursor"),
    ("opencode", "~/.config/opencode"),
];

pub type Launcher = dyn Fn(&[String]) -> i32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookStep {
    pub agent: String,
    pub action: String,
    pub settings: String,
    pub backup: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduleStep {
    pub kind: String,
    pub action: String,
    pub path: Option<String>,
    pub detail: String,
    pub command: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupPlan {
    pub applied: bool,
    pub removing: bool,
    pub executable: String,
    pub checks: Vec<Check>,
    pub hooks: Vec<HookStep>,
    pub schedule: ScheduleStep,
    pub has_store: bool,
}

impl SetupPlan {
    pub fn failed(&self) -> bool {
        self.hooks.iter().any(|s| s.error.is_some()) || self.schedule.error.is_some()
    }

    pub fn pending(&self) -> bool {
        self.hooks
            .iter()
            .any(|s| matches!(s.action.as_str(), "add" | "replace" | "remove"))
            || matches!(self.schedule.action.as_str(), "add" | "replace" | "remove")
    }
}

pub fn agents_present() -> Vec<String> {
    AGENT_HOMES
        .iter()
        .filter(|(_, home)| expand_user(Path::new(home)).is_dir())
        .map(|(agent, _)| (*agent).to_string())
        .collect()
}

fn which(program: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn checks(executable: &Path) -> Vec<Check> {
    let mut found = Vec::new();
    let zstd = which("zstd");
    found.push(Check {
        name: "zstd".to_string(),
        ok: zstd.is_some(),
        detail: zstd
            .map(|p| path_to_posix(&p))
            .unwrap_or_else(|| "not on PATH; the archive step needs it (brew install zstd)".to_string()),
    });
    let custom = env::var("SESSION2MEMORY_AUTO_LLM_CMD")
        .ok()
        .filter(|s| !s.is_empty());
    let claude = which("claude").map(|p| path_to_posix(&p));
    found.push(Check {
        name: "model command".to_string(),
        ok: custom.is_some() || claude.is_some(),
        detail: match (&custom, &claude) {
            (Some(c), _) => format!("SESSION2MEMORY_AUTO_LLM_CMD={c}"),
            (None, Some(c)) => c.clone(),
            (None, None) => {
                "no `claude` on PATH; the curate and reconcile steps need it (or --llm-cmd)"
                    .to_string()
            }
        },
    });
    let inside_checkout = executable
        .components()
        .any(|c| c.as_os_str() == ".venv");
    let exe_posix = path_to_posix(executable);
    let detail = if inside_checkout {
        format!(
            "{exe_posix} is in a checkout's virtualenv: the hook and the nightly job point at it \
             and stop working if the checkout moves. `uv tool install` gives a path that stays."
        )
    } else if executable.is_file() {
        exe_posix
    } else {
        format!("{exe_posix} does not exist")
    };
    found.push(Check {
        name: "command".to_string(),
        ok: executable.is_file() && !inside_checkout,
        detail,
    });
    found
}

pub fn plan_hooks(
    executable: &Path,
    remove: bool,
    apply: bool,
    agents: Option<&[String]>,
) -> Vec<HookStep> {
    let present: BTreeSet<String> = agents_present().into_iter().collect();
    let specs = agent_hooks();
    let selected: Vec<String> = match agents {
        Some(list) => list.to_vec(),
        None => specs.keys().map(|k| (*k).to_string()).collect(),
    };
    let oc_dir = pinned_openclaw_state_dir();
    let mut steps = Vec::new();
    for agent in selected {
        let Some(spec) = specs.get(agent.as_str()) else {
            continue;
        };
        let settings = expand_user(Path::new(spec.settings));
        let settings_str = path_to_posix(&settings);
        if !present.contains(&agent) {
            steps.push(HookStep {
                agent,
                action: "skipped".to_string(),
                settings: settings_str,
                backup: None,
                error: None,
            });
            continue;
        }
        match update_settings(
            &settings,
            &agent,
            Some(executable),
            crate::hook_install::DEFAULT_SEEN_DIR,
            oc_dir.as_deref(),
            remove,
            apply,
            None,
        ) {
            Ok(plan) => steps.push(HookStep {
                agent,
                action: plan.action,
                settings: settings_str,
                backup: plan.backup_path.as_deref().map(path_to_posix),
                error: None,
            }),
            Err(err) => steps.push(HookStep {
                agent,
                action: "none".to_string(),
                settings: settings_str,
                backup: None,
                error: Some(err.to_string()),
            }),
        }
    }
    steps
}

pub fn nightly_command(executable: &Path, store: &Path, compress: bool) -> Vec<String> {
    let mut steps: Vec<&str> = Vec::new();
    if compress {
        steps.push("scan");
        steps.push("compress");
        steps.extend_from_slice(&NIGHTLY_STEPS[1..]);
    } else {
        steps.extend_from_slice(NIGHTLY_STEPS);
    }
    let mut command = vec![
        path_to_posix(executable),
        "auto".to_string(),
        "run".to_string(),
        "--store".to_string(),
        path_to_posix(store),
        "--save-report".to_string(),
        "--max-llm-calls".to_string(),
        NIGHTLY_MAX_LLM_CALLS.to_string(),
        "--curate-scope".to_string(),
        "coding".to_string(),
    ];
    for step in steps {
        command.push("--step".to_string());
        command.push(step.to_string());
    }
    command
}

fn job_environment() -> BTreeMap<String, String> {
    let mut env_map = BTreeMap::new();
    if let Some(home) = dirs::home_dir() {
        env_map.insert("HOME".to_string(), path_to_posix(&home));
    }
    env_map.insert("PATH".to_string(), job_path());
    for name in ["OPENCLAW_STATE_DIR", "SESSION2MEMORY_AUTO_LLM_CMD"] {
        if let Ok(val) = env::var(name) {
            if !val.is_empty() {
                env_map.insert(name.to_string(), val);
            }
        }
    }
    env_map
}

pub fn job_path() -> String {
    let mut programs = vec!["claude".to_string(), "zstd".to_string(), "uv".to_string()];
    if let Ok(raw) = env::var("SESSION2MEMORY_AUTO_LLM_CMD") {
        if let Ok(tokens) = shlex_split(&raw) {
            if let Some(first) = tokens.into_iter().next() {
                programs.insert(0, first);
            }
        }
    }
    let mut found: Vec<String> = Vec::new();
    for program in &programs {
        if let Some(located) = which(program) {
            if let Some(parent) = located.parent() {
                let dir = path_to_posix(parent);
                if !found.contains(&dir) {
                    found.push(dir);
                }
            }
        }
    }
    for &sys in SYSTEM_PATH {
        if !found.iter().any(|d| d == sys) {
            found.push(sys.to_string());
        }
    }
    found.join(":")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn launchd_plist(command: &[String], store: &Path, hour: u32, minute: u32) -> Vec<u8> {
    let logs = store.join("logs");
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    out.push_str(&format!("\t<key>Label</key>\n\t<string>{}</string>\n", xml_escape(LABEL)));
    out.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    for arg in command {
        out.push_str(&format!("\t\t<string>{}</string>\n", xml_escape(arg)));
    }
    out.push_str("\t</array>\n");
    out.push_str("\t<key>EnvironmentVariables</key>\n\t<dict>\n");
    for (k, v) in job_environment() {
        out.push_str(&format!(
            "\t\t<key>{}</key>\n\t\t<string>{}</string>\n",
            xml_escape(&k),
            xml_escape(&v)
        ));
    }
    out.push_str("\t</dict>\n");
    out.push_str("\t<key>StartCalendarInterval</key>\n\t<dict>\n");
    out.push_str(&format!("\t\t<key>Hour</key>\n\t\t<integer>{hour}</integer>\n"));
    out.push_str(&format!("\t\t<key>Minute</key>\n\t\t<integer>{minute}</integer>\n"));
    out.push_str("\t</dict>\n");
    out.push_str(&format!(
        "\t<key>StandardOutPath</key>\n\t<string>{}</string>\n",
        xml_escape(&path_to_posix(&logs.join("launchd.out.log")))
    ));
    out.push_str(&format!(
        "\t<key>StandardErrorPath</key>\n\t<string>{}</string>\n",
        xml_escape(&path_to_posix(&logs.join("launchd.err.log")))
    ));
    out.push_str("</dict>\n</plist>\n");
    out.into_bytes()
}

pub fn cron_line(command: &[String], store: &Path, hour: u32, minute: u32) -> String {
    let mut env_map = job_environment();
    env_map.remove("HOME");
    let settings = env_map
        .iter()
        .map(|(k, v)| format!("{k}={}", shlex_quote(v)))
        .collect::<Vec<_>>()
        .join(" ");
    let log = shlex_quote(&path_to_posix(&store.join("logs").join("cron.log")));
    let line = format!("{minute} {hour} * * * {settings} {} >> {log} 2>&1", shlex_join(command));
    line.replace('%', "\\%")
}

/// Extract `<key>Label</key>` and `<key>ProgramArguments</key>` strings from a launchd plist XML.
pub fn parse_plist_summary(raw: &str) -> (Option<String>, Vec<String>) {
    let label = extract_plist_string(raw, "Label");
    let mut args = Vec::new();
    if let Some(key_pos) = raw.find("<key>ProgramArguments</key>") {
        let rest = &raw[key_pos..];
        if let Some(a_start) = rest.find("<array>") {
            let body_start = a_start + "<array>".len();
            if let Some(a_end_rel) = rest[body_start..].find("</array>") {
                let slice = &rest[body_start..body_start + a_end_rel];
                let mut cursor = 0usize;
                while let Some(s_rel) = slice[cursor..].find("<string>") {
                    let s_start = cursor + s_rel + 8;
                    let Some(e_rel) = slice[s_start..].find("</string>") else {
                        break;
                    };
                    args.push(xml_unescape(&slice[s_start..s_start + e_rel]));
                    cursor = s_start + e_rel + 9;
                }
            }
        }
    }
    (label, args)
}

fn extract_plist_string(raw: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let pos = raw.find(&marker)?;
    let rest = &raw[pos + marker.len()..];
    let s_rel = rest.find("<string>")?;
    let s_start = s_rel + 8;
    let e_rel = rest[s_start..].find("</string>")?;
    Some(xml_unescape(&rest[s_start..s_start + e_rel]))
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn job_tokens(raw_args: &[String]) -> Vec<String> {
    if let Some(first) = raw_args.first() {
        let name = Path::new(first)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if matches!(name, "sh" | "bash" | "zsh") {
            for (idx, word) in raw_args.iter().enumerate().skip(1) {
                if word.starts_with('-') && !word.starts_with("--") && word.contains('c') {
                    if let Some(cmd) = raw_args.get(idx + 1) {
                        if let Ok(parsed) = shlex_split(cmd) {
                            return parsed;
                        }
                    }
                    return raw_args.to_vec();
                }
                if !word.starts_with('-') {
                    break;
                }
            }
        }
    }
    raw_args.to_vec()
}

pub fn runs_the_pipeline(plist_xml: &str) -> bool {
    let (_, raw_args) = parse_plist_summary(plist_xml);
    let tokens = job_tokens(&raw_args);
    for (idx, token) in tokens.iter().enumerate() {
        let name = Path::new(token)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if name == "nightly-auto.sh" {
            return true;
        }
        if name == "session2memory"
            && tokens.get(idx + 1).map(String::as_str) == Some("auto")
            && tokens.get(idx + 2).map(String::as_str) == Some("run")
        {
            return true;
        }
    }
    false
}

pub fn written_by_setup(plist_xml: &str) -> bool {
    let (label, raw_args) = parse_plist_summary(plist_xml);
    let tokens = job_tokens(&raw_args);
    label.as_deref() == Some(LABEL)
        && tokens.iter().any(|t| t == "--save-report")
        && runs_the_pipeline(plist_xml)
}

pub fn other_schedule(agents_dir: &Path) -> Option<String> {
    let entries = fs::read_dir(agents_dir).ok()?;
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("plist"))
        .collect();
    paths.sort();
    for path in paths {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        if !written_by_setup(&raw) && runs_the_pipeline(&raw) {
            let (label, _) = parse_plist_summary(&raw);
            return Some(label.unwrap_or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            }));
        }
    }
    None
}

fn default_launch(args: &[String]) -> i32 {
    let Some((cmd, rest)) = args.split_first() else {
        return 1;
    };
    Command::new(cmd)
        .args(rest)
        .output()
        .ok()
        .and_then(|o| o.status.code())
        .unwrap_or(1)
}

#[cfg(unix)]
fn current_uid() -> u32 {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

#[allow(clippy::too_many_arguments)]
pub fn plan_schedule(
    executable: &Path,
    store: &Path,
    hour: u32,
    minute: u32,
    compress: bool,
    remove: bool,
    apply: bool,
    platform: &str,
    launch: Option<&Launcher>,
) -> ScheduleStep {
    let command = nightly_command(executable, store, compress);
    let when = format!("every day at {hour:02}:{minute:02}");
    if platform != "darwin" {
        return cron_step(&command, store, hour, minute, remove, apply);
    }
    let launch_fn = launch.unwrap_or(&default_launch);
    let agents_dir = expand_user(Path::new("~/Library/LaunchAgents"));
    let path = agents_dir.join(format!("{LABEL}.plist"));
    let path_str = path_to_posix(&path);
    let target = format!("gui/{}/{LABEL}", current_uid());
    let present = path.exists();
    if present {
        let raw = fs::read_to_string(&path).unwrap_or_default();
        if !written_by_setup(&raw) {
            return ScheduleStep {
                kind: "launchd".to_string(),
                action: "kept".to_string(),
                path: Some(path_str),
                detail: "this file was not written by setup; it is left as it is".to_string(),
                command: Vec::new(),
                error: None,
            };
        }
    }
    if remove {
        if !present {
            return ScheduleStep {
                kind: "launchd".to_string(),
                action: "none".to_string(),
                path: Some(path_str),
                detail: "no job installed".to_string(),
                command: Vec::new(),
                error: None,
            };
        }
        if !apply {
            return ScheduleStep {
                kind: "launchd".to_string(),
                action: "remove".to_string(),
                path: Some(path_str),
                detail: when,
                command: Vec::new(),
                error: None,
            };
        }
        let loaded = launch_fn(&["launchctl".into(), "print".into(), target.clone()]) == 0;
        if loaded && launch_fn(&["launchctl".into(), "bootout".into(), target.clone()]) != 0 {
            return ScheduleStep {
                kind: "launchd".to_string(),
                action: "remove".to_string(),
                path: Some(path_str),
                detail: when,
                command: Vec::new(),
                error: Some(format!(
                    "launchd did not unload the job, so its file was kept; try `launchctl bootout {target}`"
                )),
            };
        }
        let _ = fs::remove_file(&path);
        return ScheduleStep {
            kind: "launchd".to_string(),
            action: "remove".to_string(),
            path: Some(path_str),
            detail: when,
            command: Vec::new(),
            error: None,
        };
    }

    if let Some(other) = other_schedule(&agents_dir) {
        if !present {
            return ScheduleStep {
                kind: "launchd".to_string(),
                action: "kept".to_string(),
                path: None,
                detail: format!("already scheduled by the job {other}; a second one is not added"),
                command: Vec::new(),
                error: None,
            };
        }
    }

    let wanted = launchd_plist(&command, store, hour, minute);
    let same = present && fs::read(&path).ok().as_deref() == Some(wanted.as_slice());
    let loaded = same && launch_fn(&["launchctl".into(), "print".into(), target.clone()]) == 0;
    if same && loaded {
        return ScheduleStep {
            kind: "launchd".to_string(),
            action: "none".to_string(),
            path: Some(path_str),
            detail: when,
            command,
            error: None,
        };
    }
    let action = if present { "replace" } else { "add" };
    let detail = if same {
        format!("{when}; the file is in place but launchd has not loaded it")
    } else {
        when.clone()
    };
    if !apply {
        return ScheduleStep {
            kind: "launchd".to_string(),
            action: action.to_string(),
            path: Some(path_str),
            detail,
            command,
            error: None,
        };
    }
    let _ = fs::create_dir_all(&agents_dir);
    let _ = fs::create_dir_all(store.join("logs"));
    if !same {
        let _ = fs::write(&path, &wanted);
    }
    if launch_fn(&["launchctl".into(), "print".into(), target.clone()]) == 0 {
        let _ = launch_fn(&["launchctl".into(), "bootout".into(), target]);
    }
    let domain = format!("gui/{}", current_uid());
    if launch_fn(&[
        "launchctl".into(),
        "bootstrap".into(),
        domain.clone(),
        path_str.clone(),
    ]) != 0
    {
        return ScheduleStep {
            kind: "launchd".to_string(),
            action: action.to_string(),
            path: Some(path_str.clone()),
            detail: when,
            command,
            error: Some(format!(
                "the file was written but launchd did not load it; run setup --apply again, \
                 or `launchctl bootstrap {domain} {}`",
                shlex_quote(&path_str)
            )),
        };
    }
    ScheduleStep {
        kind: "launchd".to_string(),
        action: action.to_string(),
        path: Some(path_str),
        detail: when,
        command,
        error: None,
    }
}

fn cron_step(
    command: &[String],
    store: &Path,
    hour: u32,
    minute: u32,
    remove: bool,
    apply: bool,
) -> ScheduleStep {
    if remove {
        return ScheduleStep {
            kind: "cron".to_string(),
            action: "manual".to_string(),
            path: None,
            detail: "if you added the line to your crontab, remove it there".to_string(),
            command: Vec::new(),
            error: None,
        };
    }
    if apply {
        let _ = fs::create_dir_all(store.join("logs"));
    }
    let line = cron_line(command, store, hour, minute);
    ScheduleStep {
        kind: "cron".to_string(),
        action: "manual".to_string(),
        path: None,
        detail: format!("add this line with `crontab -e` (every day at {hour:02}:{minute:02}):\n{line}"),
        command: command.to_vec(),
        error: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_setup(
    store: &Path,
    apply: bool,
    remove: bool,
    hooks: bool,
    schedule: bool,
    hour: u32,
    minute: u32,
    compress: bool,
    executable: Option<&Path>,
    platform: Option<&str>,
    launch: Option<&Launcher>,
) -> SetupPlan {
    let default_exe = default_executable();
    let exe = executable.unwrap_or(&default_exe);
    let abs_store = path_realpath(&expand_user(store));
    let plat = platform.unwrap_or(if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    });
    SetupPlan {
        applied: apply,
        removing: remove,
        executable: path_to_posix(exe),
        checks: checks(exe),
        hooks: if hooks {
            plan_hooks(exe, remove, apply, None)
        } else {
            Vec::new()
        },
        schedule: if schedule {
            plan_schedule(exe, &abs_store, hour, minute, compress, remove, apply, plat, launch)
        } else {
            ScheduleStep {
                kind: "none".to_string(),
                action: "none".to_string(),
                path: None,
                detail: String::new(),
                command: Vec::new(),
                error: None,
            }
        },
        has_store: abs_store.join("session2memory.db").is_file(),
    }
}

pub fn render(plan: &SetupPlan) -> String {
    let done = plan.applied;
    let mut lines = vec![
        format!(
            "session2memory setup{}{}",
            if plan.removing { " --remove" } else { "" },
            if done {
                ""
            } else {
                "  (preview: nothing is changed without --apply)"
            }
        ),
        String::new(),
        "Checks".to_string(),
    ];
    for check in &plan.checks {
        lines.push(format!(
            "  {}  {:<14} {}",
            if check.ok { "ok  " } else { "note" },
            check.name,
            check.detail
        ));
    }
    if !plan.hooks.is_empty() {
        lines.push(String::new());
        lines.push("Memory hook (gives new agent sessions the memory of their workspace)".to_string());
        for step in &plan.hooks {
            let word = match step.action.as_str() {
                "add" if done => "added",
                "add" => "add",
                "replace" if done => "updated",
                "replace" => "update",
                "remove" if done => "removed",
                "remove" => "remove",
                "none" if plan.removing => "nothing to remove",
                "none" => "already installed",
                "skipped" => "not on this machine",
                other => other,
            };
            let text = if let Some(ref err) = step.error {
                format!("  {:<12} {:<20} {err}", step.agent, "failed")
            } else if step.action == "skipped" {
                format!("  {:<12} {:<20}", step.agent, word)
            } else if let Some(ref bak) = step.backup {
                format!("  {:<12} {:<20} {}  (backup: {bak})", step.agent, word, step.settings)
            } else {
                format!("  {:<12} {:<20} {}", step.agent, word, step.settings)
            };
            lines.push(text.trim_end().to_string());
        }
    }
    let job = &plan.schedule;
    if job.kind != "none" {
        lines.push(String::new());
        lines.push("Nightly run".to_string());
        let word = match job.action.as_str() {
            "add" if done => "installed",
            "add" => "install",
            "replace" if done => "updated",
            "replace" => "update",
            "remove" if done => "removed",
            "remove" => "remove",
            "none" if plan.removing => "nothing to remove",
            "none" => "already installed",
            "kept" => "kept",
            "manual" => "by hand",
            other => other,
        };
        let mut head = format!("  {word}");
        if let Some(ref p) = job.path {
            head.push_str(&format!("  {p}"));
        }
        lines.push(head);
        for one in job.detail.lines() {
            lines.push(format!("    {one}"));
        }
        if !job.command.is_empty() && job.kind == "launchd" {
            lines.push(format!("    runs: {}", shlex_join(&job.command)));
        }
        if let Some(ref err) = job.error {
            lines.push(format!("    failed: {err}"));
        }
    }
    lines.push(String::new());
    if plan.failed() {
        lines.push("Finished with errors; see above. Nothing else was changed.".to_string());
    } else if !done && plan.pending() {
        lines.push("Run it again with --apply to make these changes.".to_string());
    } else if !done {
        lines.push("Nothing to change.".to_string());
    } else if !plan.removing && !plan.has_store {
        lines.push(
            "Next: `session2memory auto run --dry-run` shows what a run would pick up; \
             `session2memory auto run` does it."
                .to_string(),
        );
    } else {
        lines.push("Done.".to_string());
    }
    lines.join("\n")
}
