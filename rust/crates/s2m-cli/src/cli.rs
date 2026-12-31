//! Clap CLI definition mirroring `src/session2memory/cli.py`.

use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand};

use crate::common::{
    DEFAULT_AGENTIC_OS_ROOT, DEFAULT_AUTO_STORE, DEFAULT_CODEX_MEMORY_ROOT,
    DEFAULT_HANDOFF_LEDGER, DEFAULT_HOOK_MAX_CHARS, DEFAULT_SEEN_DIR_PATH,
};

#[derive(Debug, Parser)]
#[command(
    name = "session2memory",
    version,
    about = "Compile local coding-agent sessions into HKS-ingestable memory output.",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Discover local session stores and installed executables.
    Discover {
        #[arg(long = "tool", help = "Limit discovery to one or more tools.")]
        tools: Vec<String>,
        #[arg(long = "source-root", help = "Override source root as tool=path.")]
        source_roots: Vec<String>,
        #[arg(long = "json", help = "Print machine-readable discovery rows.")]
        json_output: bool,
        #[arg(long = "agentic-os-root", default_value = DEFAULT_AGENTIC_OS_ROOT)]
        agentic_os_root: PathBuf,
        #[arg(long = "no-agentic-os", help = "Skip agentic-os evidence discovery.")]
        no_agentic_os: bool,
        #[arg(long = "include-openclaw-codex-homes")]
        include_openclaw_codex_homes: bool,
    },

    /// Import sessions for a date into daily logs, evidence, and review queues.
    Import {
        #[arg(long = "date", help = "Date to import in YYYY-MM-DD format.")]
        date: String,
        #[arg(long = "output", help = "Generated HKS-ingestable folder.")]
        output: PathBuf,
        #[arg(long = "tool", help = "Limit import to one or more tools.")]
        tools: Vec<String>,
        #[arg(long = "workspace", help = "Limit to one workspace path.")]
        workspace: Option<PathBuf>,
        #[arg(long = "source-root", help = "Override source root as tool=path.")]
        source_roots: Vec<String>,
        #[arg(long = "dry-run", help = "Scan and report without writing output.")]
        dry_run: bool,
        #[arg(long = "agentic-os-root", default_value = DEFAULT_AGENTIC_OS_ROOT)]
        agentic_os_root: PathBuf,
        #[arg(long = "no-agentic-os")]
        no_agentic_os: bool,
        #[arg(long = "agentic-os-sessions-only")]
        agentic_os_sessions_only: bool,
        #[arg(long = "llm-extract")]
        llm_extract: bool,
        #[arg(long = "llm-backend", default_value = "subprocess")]
        llm_backend: String,
        #[arg(long = "llm-cmd")]
        llm_cmd: Option<String>,
        #[arg(long = "llm-timeout", default_value_t = 120)]
        llm_timeout: u64,
        #[arg(long = "llm-input", default_value = "argument")]
        llm_input: String,
        #[arg(long = "strict-llm")]
        strict_llm: bool,
        #[arg(long = "use-state", action = ArgAction::SetTrue, overrides_with = "no_state")]
        use_state: bool,
        #[arg(long = "no-state", action = ArgAction::SetTrue, overrides_with = "use_state")]
        no_state: bool,
        #[arg(long = "state-db")]
        state_db: Option<PathBuf>,
        #[arg(long = "agent-metadata-file", default_value = s2m_core::agent_metadata::DEFAULT_AGENT_METADATA_FILE)]
        agent_metadata_file: PathBuf,
        #[arg(long = "agent-metadata-log", default_value = s2m_core::agent_metadata::DEFAULT_AGENT_METADATA_LOG_FILE)]
        agent_metadata_log: PathBuf,
        #[arg(long = "include-openclaw-codex-homes")]
        include_openclaw_codex_homes: bool,
    },

    /// Distill approved review rows for a date.
    Distill {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output", default_value = "./out/session-memory")]
        output: PathBuf,
    },

    /// Validate a distill output directory.
    Validate {
        #[arg(long = "distill")]
        distill: PathBuf,
    },

    /// Solidify a validated distill output directory.
    Solidify {
        #[arg(long = "distill")]
        distill: PathBuf,
    },

    /// Aggregate candidates from session2memory.db into worklogs/.
    Worklog {
        #[arg(help = "Aggregation period: yesterday, last-week, or last-month.")]
        period: Option<String>,
        #[arg(long = "output", default_value = "./out/session-memory")]
        output: PathBuf,
        #[arg(long = "from")]
        date_from: Option<String>,
        #[arg(long = "to")]
        date_to: Option<String>,
        #[arg(long = "state-db")]
        state_db: Option<PathBuf>,
    },

    /// Write promoted memories back into harness context files.
    Sync {
        #[arg(long = "workspace")]
        workspace: PathBuf,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "target")]
        targets: Vec<String>,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long = "force")]
        force: bool,
        #[arg(long = "since-last-sync")]
        since_last_sync: bool,
    },

    /// Legacy alias for `review promote`.
    Promote {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
    },

    /// Print a handoff packet for the latest session of a workspace.
    Handoff {
        #[arg(long = "workspace")]
        workspace: PathBuf,
        #[arg(long = "from-tool")]
        from_tools: Vec<String>,
        #[arg(long = "max-chars", default_value_t = s2m_state::handoff::DEFAULT_MAX_CHARS)]
        max_chars: usize,
        #[arg(long = "source-root")]
        source_roots: Vec<String>,
        #[arg(long = "out")]
        out: Option<PathBuf>,
        #[arg(long = "session")]
        session: Option<String>,
    },

    /// Print the full source message behind a packet reference.
    #[command(name = "handoff-show")]
    HandoffShow {
        #[arg(help = "Evidence reference: <tool>:<session id>#<locator>.")]
        reference: String,
        #[arg(long = "workspace")]
        workspace: PathBuf,
        #[arg(long = "source-root")]
        source_roots: Vec<String>,
    },

    /// SessionStart hook: add other agents' memory index and a one-time handoff.
    #[command(name = "session-start-hook")]
    SessionStartHook {
        #[arg(long = "agent", default_value = "claude")]
        agent: String,
        #[arg(long = "event", default_value = "SessionStart")]
        event: String,
        #[arg(long = "once")]
        once: bool,
        #[arg(long = "observe")]
        observe: bool,
        #[arg(long = "seen-dir", default_value = DEFAULT_SEEN_DIR_PATH)]
        seen_dir: PathBuf,
        #[arg(long = "max-chars", default_value_t = DEFAULT_HOOK_MAX_CHARS)]
        max_chars: usize,
        #[arg(long = "max-age-hours", default_value_t = s2m_state::session_start::DEFAULT_MAX_AGE_HOURS)]
        max_age_hours: f64,
        #[arg(long = "include-automated")]
        include_automated: bool,
        #[arg(long = "memory", action = ArgAction::SetTrue, overrides_with = "no_memory")]
        memory: bool,
        #[arg(long = "no-memory", action = ArgAction::SetTrue, overrides_with = "memory")]
        no_memory: bool,
        #[arg(long = "handoff", action = ArgAction::SetTrue, overrides_with = "no_handoff")]
        handoff: bool,
        #[arg(long = "no-handoff", action = ArgAction::SetTrue, overrides_with = "handoff")]
        no_handoff: bool,
        #[arg(long = "ledger", default_value = DEFAULT_HANDOFF_LEDGER)]
        ledger: PathBuf,
        #[arg(long = "codex-memory-root", default_value = DEFAULT_CODEX_MEMORY_ROOT)]
        codex_memory_root: PathBuf,
        #[arg(long = "source-root")]
        source_roots: Vec<String>,
        #[arg(long = "explain")]
        explain: bool,
        #[arg(long = "auto-store", default_value = DEFAULT_AUTO_STORE)]
        auto_store: PathBuf,
        #[arg(long = "openclaw-state-dir")]
        openclaw_state_dir: Option<PathBuf>,
    },

    /// Add or remove the memory hook in an agent's settings.
    #[command(name = "hook-install")]
    HookInstall {
        #[arg(long = "agent", default_value = "claude")]
        agent: String,
        #[arg(long = "settings")]
        settings: Option<PathBuf>,
        #[arg(long = "remove")]
        remove: bool,
        #[arg(long = "apply")]
        apply: bool,
    },

    /// Add the memory hook to every agent on this machine and schedule the nightly run.
    Setup {
        #[arg(long = "apply")]
        apply: bool,
        #[arg(long = "remove")]
        remove: bool,
        #[arg(long = "hooks", action = ArgAction::SetTrue, overrides_with = "no_hooks")]
        hooks: bool,
        #[arg(long = "no-hooks", action = ArgAction::SetTrue, overrides_with = "hooks")]
        no_hooks: bool,
        #[arg(long = "schedule", action = ArgAction::SetTrue, overrides_with = "no_schedule")]
        schedule: bool,
        #[arg(long = "no-schedule", action = ArgAction::SetTrue, overrides_with = "schedule")]
        no_schedule: bool,
        #[arg(long = "hour", default_value_t = 5, value_parser = clap::value_parser!(u32).range(0..=23))]
        hour: u32,
        #[arg(long = "minute", default_value_t = 30, value_parser = clap::value_parser!(u32).range(0..=59))]
        minute: u32,
        #[arg(long = "compress")]
        compress: bool,
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
        #[arg(long = "json")]
        json_output: bool,
    },

    /// Review queue operations.
    Review {
        #[command(subcommand)]
        command: ReviewCommands,
    },

    /// Promoted memory lifecycle operations.
    Memory {
        #[command(subcommand)]
        command: MemoryCommands,
    },

    /// Unattended session maintenance.
    Auto {
        #[command(subcommand)]
        command: AutoCommands,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReviewCommands {
    List {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "status")]
        status: Option<String>,
    },
    Ui {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
    },
    Web {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "host", default_value = "127.0.0.1")]
        host: String,
        #[arg(long = "port", default_value_t = 8765)]
        port: u16,
    },
    Inspect {
        review_id: String,
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
    },
    Approve {
        review_id: String,
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "note")]
        note: Option<String>,
        #[arg(long = "durable")]
        durable: bool,
    },
    Reject {
        review_id: String,
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "note")]
        note: Option<String>,
    },
    #[command(name = "approve-bulk")]
    ApproveBulk {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "status", default_value = "pending")]
        status: String,
        #[arg(long = "kind")]
        kinds: Vec<String>,
        #[arg(long = "workspace-id")]
        workspace_id: Option<String>,
        #[arg(long = "tool")]
        tool: Option<String>,
        #[arg(long = "id")]
        review_ids: Vec<String>,
        #[arg(long = "durable")]
        durable: bool,
        #[arg(long = "note")]
        note: Option<String>,
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    #[command(name = "reject-bulk")]
    RejectBulk {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "status", default_value = "pending")]
        status: String,
        #[arg(long = "kind")]
        kinds: Vec<String>,
        #[arg(long = "workspace-id")]
        workspace_id: Option<String>,
        #[arg(long = "tool")]
        tool: Option<String>,
        #[arg(long = "id")]
        review_ids: Vec<String>,
        #[arg(long = "note")]
        note: Option<String>,
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    Conflicts {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "json")]
        json_output: bool,
    },
    Promote {
        #[arg(long = "date")]
        date: String,
        #[arg(long = "output")]
        output: PathBuf,
        #[arg(long = "resolve")]
        resolve: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum MemoryCommands {
    Revoke {
        memory_entry_id: String,
        #[arg(long = "output")]
        output: PathBuf,
    },
    Supersede {
        #[arg(long = "old")]
        old_id: String,
        #[arg(long = "new")]
        new_id: String,
        #[arg(long = "output")]
        output: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum AutoCommands {
    /// Scan, compress/archive, curate memory, export and index once.
    Run {
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
        #[arg(long = "step")]
        steps: Vec<String>,
        #[arg(long = "since-days", default_value_t = 30.0)]
        since_days: f64,
        #[arg(long = "rescan")]
        rescan: bool,
        #[arg(long = "max-llm-calls", default_value_t = 20)]
        max_llm_calls: usize,
        #[arg(long = "max-reconcile-calls", default_value_t = 5)]
        max_reconcile_calls: usize,
        #[arg(long = "max-retopic-calls", default_value_t = 6)]
        max_retopic_calls: usize,
        #[arg(
            long = "llm-concurrency",
            help = "Max concurrent LLM calls across independent projects/topics (default: SESSION2MEMORY_AUTO_LLM_CONCURRENCY or 4)."
        )]
        llm_concurrency: Option<usize>,
        #[arg(
            long = "embed-concurrency",
            help = "Max concurrent HTTP embedding batches (default: SESSION2MEMORY_EMBED_CONCURRENCY or 4)."
        )]
        embed_concurrency: Option<usize>,
        #[arg(long = "curate-scope")]
        curate_scopes: Vec<String>,
        #[arg(long = "llm-cmd")]
        llm_cmd: Option<String>,
        #[arg(long = "index-cmd")]
        index_cmd: Option<String>,
        #[arg(long = "openclaw", action = ArgAction::SetTrue, overrides_with = "no_openclaw")]
        openclaw: bool,
        #[arg(long = "no-openclaw", action = ArgAction::SetTrue, overrides_with = "openclaw")]
        no_openclaw: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long = "json")]
        json_output: bool,
        #[arg(long = "save-report")]
        save_report: bool,
    },

    /// Counts and the report of the last run.
    Status {
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
    },

    /// Search distilled memory and session summaries.
    Search {
        query: String,
        #[arg(long = "mode", default_value = "auto")]
        mode: String,
        #[arg(long = "rerank", action = ArgAction::SetTrue, overrides_with = "no_rerank")]
        rerank: bool,
        #[arg(long = "no-rerank", action = ArgAction::SetTrue, overrides_with = "rerank")]
        no_rerank: bool,
        #[arg(long = "workspace")]
        workspace: Option<PathBuf>,
        #[arg(long = "reader", default_value = "coding")]
        reader: String,
        #[arg(long = "limit", default_value_t = 8)]
        limit: usize,
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
    },

    /// List the topics memory is filed under, or one topic's memory.
    Topics {
        name: Option<String>,
        #[arg(long = "reader", default_value = "coding")]
        reader: String,
        #[arg(long = "limit", default_value_t = 40)]
        limit: usize,
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
    },

    /// File active memory that has no topic yet.
    Retopic {
        #[arg(long = "max-calls", default_value_t = 20)]
        max_calls: usize,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long = "refile")]
        refile_topics: bool,
        #[arg(long = "llm-command")]
        llm_command: Option<String>,
        #[arg(
            long = "llm-concurrency",
            help = "Max concurrent LLM calls across independent batches (default: SESSION2MEMORY_AUTO_LLM_CONCURRENCY or 4)."
        )]
        llm_concurrency: Option<usize>,
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
    },

    /// Ensure SQLite performance indexes, triggers, and mmap sidecars.
    Optimize {
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
        #[arg(long = "no-sidecars", help = "Skip building search.s2mi and vectors.*.s2mv sidecar files.")]
        no_sidecars: bool,
        #[arg(long = "json", help = "Print the optimization report as JSON.")]
        json_output: bool,
    },

    /// Persistent NDJSON daemon serving `auto console` views over stdin/stdout.
    Serve {
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
    },

    /// Give OpenClaw agents the sessions plugins ran for them.
    Rehome {
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
    },

    /// List or retire the distilled memory of a workspace.
    Memory {
        #[arg(long = "workspace")]
        workspace: PathBuf,
        #[arg(long = "retire")]
        retire: Option<String>,
        #[arg(long = "all")]
        all_statuses: bool,
        #[arg(long = "reader", default_value = "coding")]
        reader: String,
        #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
        store: PathBuf,
    },

    /// JSON views of the store for the operator console.
    Console(Box<ConsoleCliArgs>),
}

#[derive(Debug, Args)]
pub struct ConsoleCliArgs {
    pub view: String,
    #[arg(long = "project")]
    pub project: Option<String>,
    #[arg(long = "id")]
    pub memory_id: Option<String>,
    #[arg(long = "key")]
    pub key: Option<String>,
    #[arg(long = "status", default_value = "active")]
    pub status: String,
    #[arg(long = "tool")]
    pub tool: Option<String>,
    #[arg(long = "reason", default_value = "")]
    pub reason: String,
    #[arg(long = "query")]
    pub query: Option<String>,
    #[arg(long = "text")]
    pub text: Option<String>,
    #[arg(long = "kind")]
    pub kind: Option<String>,
    #[arg(long = "pending")]
    pub pending: bool,
    #[arg(long = "scope")]
    pub scope: Option<String>,
    #[arg(long = "topic")]
    pub topic: Option<String>,
    #[arg(long = "into")]
    pub into: Option<String>,
    #[arg(long = "name")]
    pub name: Option<String>,
    #[arg(long = "description")]
    pub description: Option<String>,
    #[arg(long = "limit", default_value_t = 200)]
    pub limit: usize,
    #[arg(long = "offset", default_value_t = 0)]
    pub offset: usize,
    #[arg(long = "store", default_value = DEFAULT_AUTO_STORE)]
    pub store: PathBuf,
}
