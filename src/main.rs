#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the CLI writes its output to the terminal"
)]

use std::env;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process;

use orch::{
    cli, config, engine, engine::agents::parser, engine::runner::template,
    engine::tasks::jobs::cron, sys::home, ui,
};

use clap::{ArgAction, CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};
use orch::cli::service::notify::Sender;
use orch::cli::task::session::ExportFormat;
use tokio::runtime::Builder;

const MAX_SERVICE_LOG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ROTATED_SERVICE_LOGS: usize = 3;

/// Ensure common tool directories are on PATH.
///
/// Sources `$HOME/.path` if it exists (user-managed PATH exports), then adds
/// the well-known directories that are still missing. This is needed because launchd services
/// inherit a minimal PATH that excludes Homebrew, Cargo, npm globals, etc.
fn ensure_path() {
    let home = env::var("HOME").unwrap_or_default();

    // Source ~/.path — a shell snippet that exports PATH entries.
    // We parse `export PATH="..."` lines and extract the directories.
    let dotpath = format!("{home}/.path");
    if Path::new(&dotpath).is_file()
        && let Ok(contents) = fs::read_to_string(&dotpath)
    {
        let current = env::var("PATH").unwrap_or_default();
        let mut path = current.clone();
        for line in contents.lines() {
            let line = line.trim();
            // Match: export PATH="...:$PATH" or export PATH="...$PATH"
            if let Some(value) = line
                .strip_prefix("export PATH=\"")
                .and_then(|s| s.strip_suffix('"'))
            {
                // Extract the new directory (only the part before the first $PATH)
                // Use strip_prefix to handle $PATH only at the end, preserving any
                // additional path components that come before it
                let dir = if let Some((before, _)) = value.split_once("$PATH") {
                    before
                } else {
                    value
                }
                .replace("$HOME", &home)
                .trim_end_matches(':')
                .to_string();
                if !dir.is_empty() && !path.split(':').any(|d| d == dir) && Path::new(&dir).is_dir()
                {
                    path = format!("{dir}:{path}");
                }
            }
        }
        if path != current {
            // SAFETY: main calls this before it builds the tokio runtime, so the process has one thread
            unsafe { env::set_var("PATH", &path) };
        }
    }

    // Also add each well-known directory ~/.path left out, a service may need a tool from any of them
    let extra = [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        &format!("{home}/.cargo/bin"),
        &format!("{home}/.local/bin"),
        &format!("{home}/.bun/bin"),
    ];
    let current = env::var("PATH").unwrap_or_default();
    let mut new_path = current.clone();
    for dir in &extra {
        if !new_path.split(':').any(|d| d == *dir) && Path::new(dir).is_dir() {
            new_path = format!("{dir}:{new_path}");
        }
    }
    if new_path != current {
        // SAFETY: main calls this before it builds the tokio runtime, so the process has one thread
        unsafe { env::set_var("PATH", &new_path) };
    }
}

fn rotate_log_if_needed(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };

    if meta.len() <= MAX_SERVICE_LOG_BYTES {
        return;
    }

    let oldest = rotated_log_path(path, MAX_ROTATED_SERVICE_LOGS);
    let _ = fs::remove_file(&oldest);

    for suffix in (1..MAX_ROTATED_SERVICE_LOGS).rev() {
        let from = rotated_log_path(path, suffix);
        let to = rotated_log_path(path, suffix + 1);
        let _ = fs::rename(from, to);
    }

    // Copy then truncate so launchd's already-open stdout keeps writing to this path
    // A rename would move the inode it holds, and later writes would land in orch.log.1
    let backup = rotated_log_path(path, 1);
    if fs::copy(path, &backup).is_err() {
        return;
    }
    let _ = OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_len(0));
}

fn rotate_service_logs_if_needed() {
    let brew_prefix = env::var("HOMEBREW_PREFIX").unwrap_or_else(|_| "/opt/homebrew".into());
    let brew_log_dir = PathBuf::from(&brew_prefix).join("var/log");
    rotate_log_if_needed(&brew_log_dir.join("orch.log"));
    // Truncate error log on every startup so agents never see stale panics from previous runs
    // and file duplicate issues based on old errors.
    let _ = File::create(brew_log_dir.join("orch.error.log"));

    if let Ok(state_dir) = home::state_dir() {
        rotate_log_if_needed(&state_dir.join("orch.log"));
        // The systemd unit writes stderr here, truncate it like the brew error log
        let _ = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(state_dir.join("orch.error.log"));
    }
}

fn rotated_log_path(path: &Path, suffix: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{suffix}"));
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::path::Path;
    use std::path::PathBuf;

    use super::{
        Cli, Commands, MAX_SERVICE_LOG_BYTES, PlanAction, rotate_log_if_needed, rotated_log_path,
    };
    use clap::{CommandFactory, Parser, error::ErrorKind};

    #[test]
    fn rotated_log_path_appends_suffix() {
        let path = Path::new("/opt/homebrew/var/log/orch.log");
        assert_eq!(
            rotated_log_path(path, 2),
            PathBuf::from("/opt/homebrew/var/log/orch.log.2")
        );
    }

    #[test]
    fn rotate_log_if_needed_keeps_three_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orch.log");

        fs::write(
            &path,
            vec![b'a'; usize::try_from(MAX_SERVICE_LOG_BYTES + 1).unwrap()],
        )
        .unwrap();
        fs::write(path.with_file_name("orch.log.1"), b"one").unwrap();
        fs::write(path.with_file_name("orch.log.2"), b"two").unwrap();
        fs::write(path.with_file_name("orch.log.3"), b"three").unwrap();

        rotate_log_if_needed(&path);

        assert_eq!(fs::read(&path).unwrap(), b"");
        assert_eq!(
            fs::read(path.with_file_name("orch.log.1")).unwrap().len() as u64,
            MAX_SERVICE_LOG_BYTES + 1
        );
        assert_eq!(fs::read(path.with_file_name("orch.log.2")).unwrap(), b"one");
        assert_eq!(fs::read(path.with_file_name("orch.log.3")).unwrap(), b"two");
    }

    #[test]
    fn rotate_log_if_needed_keeps_an_open_append_fd_on_the_live_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orch.log");
        fs::write(
            &path,
            vec![b'a'; usize::try_from(MAX_SERVICE_LOG_BYTES + 1).unwrap()],
        )
        .unwrap();

        let mut live = OpenOptions::new().append(true).open(&path).unwrap();

        rotate_log_if_needed(&path);

        live.write_all(b"after-rotate").unwrap();
        live.flush().unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"after-rotate");
        assert_eq!(
            fs::read(path.with_file_name("orch.log.1")).unwrap().len() as u64,
            MAX_SERVICE_LOG_BYTES + 1
        );
    }

    #[test]
    fn rotate_log_if_needed_leaves_small_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orch.log");
        fs::write(&path, b"small").unwrap();

        rotate_log_if_needed(&path);

        assert_eq!(fs::read(&path).unwrap(), b"small");
        assert!(!path.with_file_name("orch.log.1").exists());
    }

    #[test]
    fn stream_defaults_to_formatted_output() {
        let cli = Cli::parse_from(["orch", "stream"]);
        match cli.command {
            Commands::Stream { formatted, raw, .. } => {
                assert!(formatted);
                assert!(!raw);
            }
            _ => panic!("expected stream command"),
        }
    }

    #[test]
    fn stream_allows_disabling_formatted_output() {
        let cli = Cli::parse_from(["orch", "stream", "--formatted=false"]);
        match cli.command {
            Commands::Stream { formatted, raw, .. } => {
                assert!(!formatted);
                assert!(!raw);
            }
            _ => panic!("expected stream command"),
        }
    }

    #[test]
    fn stream_raw_flag_still_parses_for_backwards_compat() {
        let cli = Cli::parse_from(["orch", "stream", "--raw"]);
        match cli.command {
            Commands::Stream { formatted, raw, .. } => {
                assert!(formatted);
                assert!(raw);
            }
            _ => panic!("expected stream command"),
        }
    }

    #[test]
    fn help_lists_trimmed_top_level_commands() {
        let mut cmd = Cli::command();
        let mut output = Vec::new();
        cmd.write_long_help(&mut output).unwrap();
        let help = String::from_utf8(output).unwrap();

        for command in [
            "init", "log", "commit", "stream", "notify", "chat", "task", "job", "plan", "service",
            "project", "stats", "cooldown", "config",
        ] {
            assert!(help.contains(&format!("  {command}")), "{command} missing");
        }

        for hidden in [
            "agents",
            "metrics",
            "cost",
            "dashboard",
            "doctor",
            "prune",
            "board",
            "version",
            "help",
            "parse",
            "template",
            "completions",
            "webhook",
        ] {
            assert!(!help.contains(&format!("  {hidden}")), "{hidden} visible");
        }
    }

    #[test]
    fn version_and_help_subcommands_are_removed() {
        fn parse_error_kind(args: &[&str]) -> ErrorKind {
            match Cli::try_parse_from(args) {
                Ok(_) => panic!("expected clap display/error for {args:?}"),
                Err(err) => err.kind(),
            }
        }

        assert!(Cli::try_parse_from(["orch", "version"]).is_err());
        assert!(Cli::try_parse_from(["orch", "help"]).is_err());
        assert_eq!(
            parse_error_kind(&["orch", "--version"]),
            ErrorKind::DisplayVersion
        );
        assert_eq!(
            parse_error_kind(&["orch", "--help"]),
            ErrorKind::DisplayHelp
        );
    }

    #[test]
    fn nested_cli_surface_parses() {
        assert!(Cli::try_parse_from(["orch", "stats", "metrics"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "stats", "cost"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "stats", "overview"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "stats", "dashboard"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "service", "doctor"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "service", "prune"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "project", "board", "info"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "orch",
                "project",
                "board",
                "reconcile",
                "--repo",
                "owner/repo"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["orch", "config", "agents"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "log", "-f", "--task", "123"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "task", "unblock", "owner/repo#58"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "task", "retry", "internal:58"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "task", "get", "owner/other#58"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "plan", "docs/PLAN.md"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "plan", "docs/PLAN.md", "--yes"]).is_ok());
        assert!(Cli::try_parse_from(["orch", "plan", "import", "docs/ROADMAP.md"]).is_ok());
        assert!(
            Cli::try_parse_from(["orch", "plan", "import", "docs/ROADMAP.md", "--dry-run"]).is_ok()
        );
    }

    #[test]
    fn plan_file_takes_yes_and_import_stays_a_subcommand() {
        match Cli::parse_from(["orch", "plan", "docs/PLAN.md", "-y"]).command {
            Commands::Plan {
                file: Some(file),
                yes: true,
                action: None,
            } => assert_eq!(file, "docs/PLAN.md"),
            _ => panic!("expected plan file"),
        }
        match Cli::parse_from(["orch", "plan", "import", "docs/ROADMAP.md", "--dry-run"]).command {
            Commands::Plan {
                file: None,
                yes: false,
                action:
                    Some(PlanAction::Import {
                        file,
                        dry_run: true,
                        ..
                    }),
            } => assert_eq!(file, "docs/ROADMAP.md"),
            _ => panic!("expected plan import"),
        }
        assert!(Cli::try_parse_from(["orch", "plan"]).is_err());
        assert!(
            Cli::try_parse_from(["orch", "plan", "import", "docs/ROADMAP.md", "--yes"]).is_err()
        );
    }
}

#[derive(Parser)]
#[command(
    name = "orch",
    version = env!("ORCH_VERSION"),
    about = "Orch — The Agent Orchestration Engine",
    disable_help_subcommand = true,
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the orch service
    #[command(hide = true)]
    Serve,
    /// Detect agents, write a minimal config, and start the service
    Init {
        /// Repository in OWNER/REPO format
        #[arg(long)]
        repo: Option<String>,
    },
    /// Tail orch logs (or stream a single task with --task)
    Log {
        /// Number of lines to show (ignored with --follow or --task)
        #[arg(default_value = "50")]
        lines: String,
        /// Follow log output in real time
        #[arg(long, short = 'f')]
        follow: bool,
        /// Scope to a single task ID (streams live task output)
        #[arg(long)]
        task: Option<String>,
    },
    /// Parse and normalize agent JSON response
    #[command(hide = true)]
    Parse {
        /// Path to JSON file (or - for stdin)
        path: String,
    },
    /// List the cluster's machines, their roles and the leader
    Nodes,
    /// Record what a task finished and what is left. Commits, and the service pushes
    Progress {
        /// What this step finished
        #[arg(long)]
        done: String,
        /// What is left to do
        #[arg(long, default_value = "")]
        left: String,
        /// Where things stand: failing tests, open questions
        #[arg(long, default_value = "")]
        state: String,
    },
    /// Create smart logical commits from current git changes
    Commit {
        /// Show proposed commit plan without creating commits
        #[arg(long)]
        dry_run: bool,
        /// Skip confirmation prompt
        #[arg(long)]
        yes: bool,
        /// Use this commit message as a single commit override
        #[arg(long = "message", short = 'm')]
        message: Option<String>,
        /// Skip the LLM and use the path-based heuristic for commit messages
        #[arg(long = "no-llm")]
        no_llm: bool,
    },
    /// Deprecated: use `orch job cron`
    #[command(hide = true)]
    Cron {
        /// Cron expression (5 fields)
        expression: String,
        /// Check if schedule fired since this timestamp
        #[arg(long)]
        since: Option<String>,
    },
    /// Read config values and inspect installed agents
    #[command(
        subcommand_precedence_over_arg = true,
        args_conflicts_with_subcommands = true
    )]
    Config {
        /// Config key (dot-separated path)
        key: Option<String>,
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// Stream live output from running tasks (all if no ID given)
    Stream {
        /// Task ID to stream (omit to stream all running tasks)
        task_id: Option<String>,
        /// Format NDJSON into human-readable output (`--formatted=false` for raw)
        #[arg(long, default_value_t = true, action = ArgAction::Set)]
        formatted: bool,
        /// Print raw NDJSON instead of human-readable output (deprecated: use `--formatted=false`)
        #[arg(long, hide = true)]
        raw: bool,
    },
    /// Open the web UI in the browser
    Ui {
        /// Print the sign-in address instead of opening it
        #[arg(long)]
        print: bool,
        /// Serve the UI from this binary against the running service, to try a change
        #[arg(long, hide = true)]
        dev: bool,
    },
    /// Chat with the orch control session
    #[command(
        subcommand_precedence_over_arg = true,
        args_conflicts_with_subcommands = true
    )]
    Chat {
        /// Session profile (default: "default")
        #[arg(long, short, default_value = "default")]
        session: String,
        /// Send a single message (omit for interactive mode)
        message: Vec<String>,
        #[command(subcommand)]
        action: Option<ChatAction>,
    },
    /// Render a template file with environment variables
    #[command(hide = true)]
    Template {
        /// Path to template file
        path: String,
        /// Additional KEY=VALUE pairs (optional)
        vars: Vec<String>,
    },
    /// Task management
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Job management (scheduled tasks)
    Job {
        #[command(subcommand)]
        action: JobAction,
    },
    /// Turn a markdown plan into GitHub issues
    #[command(
        subcommand_precedence_over_arg = true,
        args_conflicts_with_subcommands = true,
        arg_required_else_help = true
    )]
    Plan {
        /// Path to a free-form markdown plan
        file: Option<String>,
        /// Import without asking
        #[arg(long, short = 'y')]
        yes: bool,
        #[command(subcommand)]
        action: Option<PlanAction>,
    },
    /// Service management
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Deprecated: use `orch stats metrics`
    #[command(hide = true)]
    Metrics {
        /// Show slow tasks and error distribution
        #[arg(long)]
        details: bool,
        /// Time window to report on (e.g. "24h", "7d", "30d"; default: "24h")
        #[arg(long, default_value = "24h")]
        since: String,
    },
    /// Deprecated: use `orch stats dashboard`
    #[command(hide = true)]
    Dashboard {
        /// Show tasks across all projects (default when outside a project directory)
        #[arg(long, short = 'g')]
        global: bool,
        /// Filter to a specific project (e.g. owner/repo or just repo name)
        #[arg(long)]
        project: Option<String>,
    },
    /// Deprecated: use `orch project board`
    #[command(hide = true)]
    Board {
        #[command(subcommand)]
        action: BoardAction,
    },
    /// Project management
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Manage agent and model cooldowns
    Cooldown {
        #[command(subcommand)]
        action: CooldownAction,
    },
    /// Deprecated: use `orch stats cost`
    #[command(hide = true)]
    Cost {
        /// Task ID to show cost for
        task_id: Option<String>,
        /// Show aggregate cost summary (24h, 7d, 30d)
        #[arg(long)]
        summary: bool,
        /// Show costs grouped by agent
        #[arg(long)]
        agent: bool,
        /// Show costs grouped by model
        #[arg(long)]
        model: bool,
    },
    /// Task metrics and statistics
    #[command(
        subcommand_precedence_over_arg = true,
        args_conflicts_with_subcommands = true
    )]
    Stats {
        /// Aggregate all projects into one table
        #[arg(long)]
        all: bool,
        /// Time window to report on (e.g. "24h", "7d", "30d"; default: "24h")
        #[arg(long, default_value = "24h")]
        since: String,
        #[command(subcommand)]
        action: Option<StatsAction>,
    },
    /// Generate shell completions
    #[command(hide = true)]
    Completions {
        /// Shell type
        shell: Shell,
    },
    /// Deprecated: use `orch task events`
    #[command(hide = true)]
    Events {
        /// Filter by repo (substring match)
        #[arg(long)]
        repo: Option<String>,
        /// Filter by task ID
        #[arg(long)]
        task: Option<String>,
    },
    /// Webhook server management
    #[command(hide = true)]
    Webhook {
        #[command(subcommand)]
        action: WebhookAction,
    },
    /// Deprecated: use `orch service doctor`
    #[command(hide = true)]
    Doctor {
        /// Run a full (expensive) audit including historical done tasks
        #[arg(long)]
        full: bool,
        /// Attempt automatic repairs for fixable issues
        #[arg(long)]
        fix: bool,
        /// Show what --fix would do without applying changes
        #[arg(long)]
        dry_run: bool,
    },
    /// Deprecated: use `orch service prune`
    #[command(hide = true)]
    Prune {
        /// Show what would be removed without making changes
        #[arg(long)]
        dry_run: bool,
    },
    /// Deprecated: use `orch config agents`
    #[command(hide = true)]
    Agents,
    /// Deprecated: use `orch task session`
    #[command(hide = true)]
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Send a Telegram notification message
    ///
    /// Agents can use this to notify about job results:
    ///
    ///   orch notify "Backup completed successfully"
    ///   orch notify --target 602365815 "Deploy failed"
    ///   orch notify --from backup "Backup finished"
    ///
    /// Falls back to channels.telegram.chat_id from config when --target is omitted.
    /// With a `cluster` section in the config, the message starts with `[<node name>]`.
    Notify {
        /// Message text to send
        message: String,
        /// Telegram chat_id override (falls back to channels.telegram.chat_id from config)
        #[arg(long, short = 't')]
        target: Option<String>,
        /// Start the message with `[NAME]` in place of the node name
        #[arg(long, value_name = "NAME", conflicts_with_all = ["from_node", "no_from"])]
        from: Option<String>,
        /// Start the message with `[<node name>]`, also without a `cluster` section
        #[arg(long, conflicts_with = "no_from")]
        from_node: bool,
        /// Send the message with no name in front, also with a `cluster` section
        #[arg(long)]
        no_from: bool,
    },
}

#[derive(Subcommand)]
enum CooldownAction {
    /// List all active agent and model cooldowns
    List,
    /// Clear a specific cooldown or all cooldowns
    Clear {
        /// Key to clear (e.g. "claude" or "claude:sonnet")
        key: Option<String>,
        /// Clear all active cooldowns
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum WebhookAction {
    /// Show webhook server health status
    Status,
}

#[derive(Subcommand)]
enum SessionAction {
    /// Export session output for a task in human-readable format
    Export {
        /// Task ID: a number, owner/repo#N or internal:N
        task_id: String,
        /// Attempt number (defaults to latest)
        #[arg(long, short = 'a')]
        attempt: Option<u32>,
        /// Output format: markdown (default), json, raw
        #[arg(long, short = 'f', default_value = "markdown")]
        format: String,
    },
}

#[derive(Subcommand)]
enum ChatAction {
    /// Search conversation history
    History {
        /// Search term
        #[arg(long)]
        search: Option<String>,
        /// Only show messages from the last N duration (e.g. 7d, 24h, 30m)
        #[arg(long)]
        since: Option<String>,
        /// Max results
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Include cost per message
        #[arg(long)]
        with_cost: bool,
    },
    /// Show session cost statistics
    Stats,
}

#[derive(Subcommand)]
enum TaskAction {
    /// List tasks (internal + external)
    List {
        /// Filter by status
        #[arg(long)]
        status: Option<String>,
        /// Filter by source
        #[arg(long)]
        source: Option<String>,
        /// Show tasks across all configured projects
        #[arg(short = 'g', long = "global")]
        global: bool,
        /// Filter to a specific project repo slug or name
        #[arg(long)]
        project: Option<String>,
    },
    /// Create a task
    Add {
        /// Task title
        title: String,
        /// Task body
        #[arg(short, long)]
        body: Option<String>,
        /// Labels to add
        #[arg(short, long)]
        labels: Vec<String>,
        /// Task source (e.g., manual, cron, mention)
        #[arg(short, long, default_value = "manual")]
        source: String,
        /// Issue this task waits on. Repeat for more than one. A bare number uses the current repo. `owner/repo#N` names another repo
        #[arg(long = "depends-on")]
        depends_on: Vec<String>,
    },
    /// Get task details
    Get {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
    },
    /// Show task status summary
    Status {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Route a task to an agent
    Route {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
    },
    /// Run a task (manual execution)
    Run {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`). If omitted, picks next routed task
        id: Option<String>,
    },
    /// Retry a task (reset to new)
    Retry {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
        /// Force routing to a specific agent (e.g. claude, codex, opencode)
        #[arg(long)]
        agent: Option<String>,
        /// Force routing to a specific model (e.g. opus, sonnet). Requires --agent.
        #[arg(long, requires = "agent")]
        model: Option<String>,
    },
    /// Reroute a task to a different agent/model (alias for retry with forced routing)
    Reroute {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
        /// Force routing to a specific agent (e.g. claude, codex, opencode)
        #[arg(long)]
        agent: Option<String>,
        /// Force routing to a specific model (e.g. opus, sonnet). Requires --agent.
        #[arg(long, requires = "agent")]
        model: Option<String>,
    },
    /// Unblock a task or all blocked tasks
    Unblock {
        /// Task ID (`58`, `owner/repo#58`, `internal:58`) or "all"
        id: String,
    },
    /// Attach to a running agent's tmux session
    Attach {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
    },
    /// List active agent tmux sessions
    Live,
    /// Kill a running agent tmux session
    Kill {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
    },
    /// Publish internal task to GitHub
    Publish {
        /// Task ID
        id: i64,
        /// Labels to add
        #[arg(short, long)]
        labels: Vec<String>,
    },
    /// Show token cost breakdown for a task
    Cost {
        /// Task ID
        id: String,
    },
    /// Show task tree view (parent-child relationships)
    Tree {
        /// Task ID (if omitted, shows all root tasks)
        id: Option<i64>,
        /// Show blocked-by edges instead of parent and child edges
        #[arg(long)]
        deps: bool,
    },
    /// Show what a task waits on, and what waits on it
    Deps {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
    },
    /// Show logs / post-mortem for a task (internal or external)
    Logs {
        /// Task ID (e.g. "internal:8" or issue number)
        id: String,
    },
    /// Show task activity timeline
    Log {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
        /// Max number of events to show
        #[arg(long)]
        limit: Option<usize>,
        /// Print raw JSON details
        #[arg(long)]
        json: bool,
    },
    /// Show task routing history with attempt timeline
    History {
        /// Task ID (e.g. "internal:8" or issue number)
        id: String,
    },
    /// Show task run history and audit details
    Runs {
        /// Task ID (e.g. "internal:8" or issue number)
        id: String,
        /// Show full stdout/stderr/parsed response for each run
        #[arg(long)]
        verbose: bool,
    },
    /// Mark a task as done (without running an agent)
    Close {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
        /// Optional note to add as a comment on external tasks
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Watch a task's agent work live, including its review (status changes: `orch task events`)
    Watch {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
    },
    /// Unified diagnostic view: status, agent, attempts, last error, PR, block reason
    Inspect {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
    },
    /// Hand a task to another node of the cluster. It starts there from its branch as last pushed
    Move {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
        /// The node to move it to. Without one, the leader's assignment rules pick it
        node: Option<String>,
    },
    /// Set a task's dispatch priority (high tasks dispatch first and may use an extra slot)
    Priority {
        /// Task ID (`58`, `owner/repo#58`, or `internal:58`)
        id: String,
        /// high, normal or low
        level: String,
    },
    /// Stream task state-transition events in real-time
    Events {
        /// Filter by repo (substring match)
        #[arg(long)]
        repo: Option<String>,
        /// Filter by task ID
        #[arg(long)]
        task: Option<String>,
    },
    /// Export task session output in human-readable format
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
}

#[derive(Subcommand)]
enum JobAction {
    /// List scheduled jobs
    List,
    /// Add a scheduled job
    Add {
        /// Cron schedule expression
        schedule: String,
        /// Job title
        title: String,
        /// Job body
        #[arg(short, long)]
        body: Option<String>,
        /// Job type: task or bash
        #[arg(short = 't', long, default_value = "task")]
        r#type: String,
        /// Bash command (for type=bash)
        #[arg(short, long)]
        command: Option<String>,
    },
    /// Remove a job
    Remove {
        /// Job ID
        id: String,
    },
    /// Enable a job
    Enable {
        /// Job ID
        id: String,
    },
    /// Disable a job
    Disable {
        /// Job ID
        id: String,
    },
    /// Run one job scheduler tick
    Tick,
    /// Run a single job immediately (ignoring schedule)
    Run {
        /// Job ID
        id: String,
        /// Project filter (repo slug substring) to disambiguate jobs with the same ID
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Check if a cron expression matches now
    Cron {
        /// Cron expression (5 fields)
        expression: String,
        /// Check if schedule fired since this timestamp
        #[arg(long)]
        since: Option<String>,
    },
}

#[derive(Subcommand)]
enum PlanAction {
    /// Create or update one issue per roadmap task
    Import {
        /// Path to the roadmap file
        file: String,
        /// Print creates, updates and links without writing
        #[arg(long)]
        dry_run: bool,
        /// Limit the import to one milestone id, such as M1
        #[arg(long)]
        milestone: Option<String>,
        /// Do not create a task whose blocker outside the milestone has no issue yet
        #[arg(long)]
        skip_unmet: bool,
    },
}

#[derive(Subcommand)]
enum BoardAction {
    /// List accessible GitHub Projects V2 boards
    List,
    /// Link current repo to a project board by ID
    Link {
        /// Project node ID (PVT_...)
        id: String,
    },
    /// Re-discover field IDs and update config
    Sync,
    /// Reconcile label-managed board Status fields once, without starting agents
    Reconcile {
        /// Repository to reconcile (defaults to the current repository)
        #[arg(long)]
        repo: Option<String>,
    },
    /// Show current board config
    Info,
}

#[derive(Subcommand)]
enum ProjectAction {
    /// Add a project to the global registry (local path or GitHub slug)
    Add {
        /// Local path, GitHub slug (owner/repo), or GitHub URL
        #[arg(default_value = ".")]
        path: String,
    },
    /// Remove a project from the global registry
    Remove {
        /// Path to the project directory
        path: String,
    },
    /// List all registered projects
    List,
    /// Re-key stored tasks after a repository transfer or rename
    Move {
        /// Old slug (owner/repo)
        old: String,
        /// New slug (owner/repo)
        new: String,
    },
    /// GitHub Projects V2 board management
    Board {
        #[command(subcommand)]
        action: BoardAction,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Start the orch service
    Start,
    /// Stop the orch service
    Stop,
    /// Restart the orch service
    Restart,
    /// Show service status
    Status,
    /// Write the systemd user unit and enable it (Linux)
    Install {
        /// Overwrite an existing unit file
        #[arg(long)]
        force: bool,
    },
    /// Disable and remove the systemd user unit (Linux)
    Uninstall,
    /// Diagnose state inconsistencies between SQLite and GitHub
    Doctor {
        /// Run a full (expensive) audit including historical done tasks
        #[arg(long)]
        full: bool,
        /// Attempt automatic repairs for fixable issues
        #[arg(long)]
        fix: bool,
        /// Show what --fix would do without applying changes
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove orphaned worktrees not owned by any task
    Prune {
        /// Show what would be removed without making changes
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum StatsAction {
    /// Show task metrics summary (default)
    Overview {
        /// Aggregate all projects into one table
        #[arg(long)]
        all: bool,
        /// Time window to report on (e.g. "24h", "7d", "30d"; default: "24h")
        #[arg(long, default_value = "24h")]
        since: String,
    },
    /// Show detailed task metrics
    Metrics {
        /// Show slow tasks and error distribution
        #[arg(long)]
        details: bool,
        /// Time window to report on (e.g. "24h", "7d", "30d"; default: "24h")
        #[arg(long, default_value = "24h")]
        since: String,
    },
    /// Write the merged PRs per day, the agent of each and the time to merge, as JSON
    Export {
        /// Repository as owner/name (default: the current project)
        #[arg(long)]
        repo: Option<String>,
        /// Time window to export (e.g. "30d", "720h")
        #[arg(long, default_value = "30d")]
        since: String,
        /// Write to this file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Show cost tracking and token usage
    Cost {
        /// Task ID to show cost for
        task_id: Option<String>,
        /// Show aggregate cost summary (24h, 7d, 30d)
        #[arg(long)]
        summary: bool,
        /// Show costs grouped by agent
        #[arg(long)]
        agent: bool,
        /// Show costs grouped by model
        #[arg(long)]
        model: bool,
    },
    /// Combined dashboard: tasks, sessions, recent activity
    Dashboard {
        /// Show tasks across all projects (default when outside a project directory)
        #[arg(long, short = 'g')]
        global: bool,
        /// Filter to a specific project (e.g. owner/repo or just repo name)
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// List installed agent CLIs
    Agents,
    /// Get a config value
    Get {
        /// Config key (dot-separated path)
        key: String,
    },
}

async fn run_board_action(action: BoardAction) -> anyhow::Result<()> {
    match action {
        BoardAction::List => cli::board_list().await,
        BoardAction::Link { id } => cli::board_link(&id).await,
        BoardAction::Sync => cli::board_sync().await,
        BoardAction::Reconcile { repo } => cli::board_reconcile(repo.as_deref()).await,
        BoardAction::Info => cli::board_info(),
    }
}

async fn run_cost(
    task_id: Option<String>,
    _summary: bool,
    agent: bool,
    model: bool,
) -> anyhow::Result<()> {
    if let Some(id) = task_id {
        cli::task::cost::show_task(&id).await
    } else if agent {
        cli::task::cost::show_by_agent().await
    } else if model {
        cli::task::cost::show_by_model().await
    } else {
        cli::task::cost::show_summary().await
    }
}

fn parse_since_or_default(since: &str) -> u32 {
    cli::parse_since(since).unwrap_or_else(|| {
        eprintln!("Warning: unrecognised --since value {since:?}, defaulting to 24h");
        24
    })
}

fn main() -> anyhow::Result<()> {
    // Augment PATH with common tool locations.
    // launchd services inherit a minimal PATH (/usr/bin:/bin:/usr/sbin:/sbin)
    // that excludes Homebrew, Cargo, npm globals, etc.
    // Env writes must happen before the runtime starts its worker threads.
    ensure_path();

    Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if matches!(cli.command, Commands::Serve) {
        rotate_service_logs_if_needed();
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("orch=info".parse()?)
                // One line per failed append buried the log, orch logs the peer's state instead
                .add_directive("openraft::replication=off".parse()?),
        )
        .init();

    match cli.command {
        Commands::Serve => {
            let _span = tracing::info_span!(concat!("orch/", env!("ORCH_VERSION"))).entered();
            tracing::info!("starting orch serve");
            engine::serve(&ui::Server).await?;
        }
        Commands::Init { repo } => {
            cli::init(repo)?;
        }
        Commands::Log {
            lines,
            follow,
            task,
        } => {
            if let Some(id) = task {
                cli::task::stream::run(Some(&id), true).await?;
            } else if follow {
                cli::log("watch")?;
            } else {
                cli::log(&lines)?;
            }
        }
        Commands::Agents => {
            eprintln!("warning: `orch agents` is deprecated; use `orch config agents` instead");
            cli::agents();
        }
        Commands::Parse { path } => {
            parser::parse_and_print(&path)?;
        }
        Commands::Nodes => {
            cli::service::nodes::run().await?;
        }
        Commands::Progress { done, left, state } => {
            cli::task::progress::run(&done, &left, &state).await?;
        }
        Commands::Commit {
            dry_run,
            yes,
            message,
            no_llm,
        } => {
            cli::commit::run(dry_run, yes, message, no_llm).await?;
        }
        Commands::Cron { expression, since } => {
            eprintln!("warning: `orch cron` is deprecated; use `orch job cron` instead");
            let matches = cron::check(&expression, since.as_deref())?;
            process::exit(i32::from(!matches));
        }
        Commands::Config { key, action } => match (action, key) {
            (Some(ConfigAction::Agents), _) => cli::agents(),
            (Some(ConfigAction::Get { key }), _) => {
                let val = config::get(&key)?;
                println!("{val}");
            }
            (None, Some(k)) => {
                let val = config::get(&k)?;
                println!("{val}");
            }
            (None, None) => {
                eprintln!("Usage: orch config <key>");
                eprintln!("       orch config agents");
                process::exit(2);
            }
        },
        Commands::Stream {
            task_id,
            formatted,
            raw,
        } => {
            let formatted = if raw { false } else { formatted };
            cli::task::stream::run(task_id.as_deref(), formatted).await?;
        }
        Commands::Ui { print, dev } => {
            ui::open(print, dev).await?;
        }
        Commands::Chat {
            action,
            message,
            session,
        } => match action {
            Some(ChatAction::History {
                search,
                since,
                limit,
                with_cost,
            }) => {
                cli::chat::history(&session, search, since, limit, with_cost).await?;
            }
            Some(ChatAction::Stats) => {
                cli::chat::stats(&session).await?;
            }
            None if !message.is_empty() => {
                cli::chat::single_message(&session, &message.join(" ")).await?;
            }
            None => {
                cli::chat::interactive(&session).await?;
            }
        },
        Commands::Template { path, vars } => {
            template::render_and_print(&path, &vars)?;
        }
        Commands::Task { action } => match action {
            TaskAction::List {
                status,
                source,
                global,
                project,
            } => {
                cli::task::list(status, source, global, project).await?;
            }
            TaskAction::Add {
                title,
                body,
                labels,
                source,
                depends_on,
            } => {
                cli::task::add(title, body, labels, source, depends_on).await?;
            }
            TaskAction::Get { id } => {
                cli::task::get(&id).await?;
            }
            TaskAction::Status { json } => {
                cli::task::status(json).await?;
            }
            TaskAction::Route { id } => {
                cli::task::route(&id).await?;
            }
            TaskAction::Run { id } => {
                cli::task::run(id).await?;
            }
            TaskAction::Retry { id, agent, model } | TaskAction::Reroute { id, agent, model } => {
                cli::task::retry(&id, agent, model).await?;
            }
            TaskAction::Unblock { id } => {
                cli::task::unblock(&id).await?;
            }
            TaskAction::Attach { id } => {
                cli::task::attach(&id).await?;
            }
            TaskAction::Live => {
                cli::task::live().await?;
            }
            TaskAction::Kill { id } => {
                cli::task::kill(&id).await?;
            }
            TaskAction::Publish { id, labels } => {
                cli::task::publish(id, labels).await?;
            }
            TaskAction::Cost { id } => {
                cli::task::cost(&id).await?;
            }
            TaskAction::Tree { id, deps } => {
                cli::task::tree(id, deps).await?;
            }
            TaskAction::Deps { id } => {
                cli::task::deps(&id).await?;
            }
            TaskAction::Logs { id } => {
                cli::task::logs(&id).await?;
            }
            TaskAction::Log { id, limit, json } => {
                cli::task::activity_log(&id, limit, json).await?;
            }
            TaskAction::History { id } => {
                cli::task::history(&id).await?;
            }
            TaskAction::Runs { id, verbose } => {
                cli::task::runs(&id, verbose).await?;
            }
            TaskAction::Close { id, note } => {
                cli::task::close(&id, note.as_deref()).await?;
            }
            TaskAction::Watch { id } => {
                cli::task::stream::run(Some(&id), true).await?;
            }
            TaskAction::Inspect { id } => {
                cli::task::inspect(&id).await?;
            }
            TaskAction::Move { id, node } => {
                cli::task::move_task(&id, node.as_deref()).await?;
            }
            TaskAction::Priority { id, level } => {
                cli::task::priority(&id, &level).await?;
            }
            TaskAction::Events { repo, task } => {
                cli::service::events::stream(repo.as_deref(), task.as_deref()).await?;
            }
            TaskAction::Session { action } => match action {
                SessionAction::Export {
                    task_id,
                    attempt,
                    format,
                } => {
                    let fmt = format
                        .parse::<ExportFormat>()
                        .unwrap_or(ExportFormat::Markdown);
                    cli::task::session::export(&task_id, attempt, fmt).await?;
                }
            },
        },
        Commands::Job { action } => match action {
            JobAction::List => {
                cli::job::list().await?;
            }
            JobAction::Add {
                schedule,
                title,
                body,
                r#type,
                command,
            } => {
                cli::job::add(
                    &schedule,
                    &title,
                    body.as_deref(),
                    &r#type,
                    command.as_deref(),
                )?;
            }
            JobAction::Remove { id } => {
                cli::job::remove(&id)?;
            }
            JobAction::Enable { id } => {
                cli::job::enable(&id)?;
            }
            JobAction::Disable { id } => {
                cli::job::disable(&id)?;
            }
            JobAction::Tick => {
                cli::job::tick().await?;
            }
            JobAction::Run { id, project } => {
                cli::job::run(&id, project.as_deref()).await?;
            }
            JobAction::Cron { expression, since } => {
                let matches = cron::check(&expression, since.as_deref())?;
                process::exit(i32::from(!matches));
            }
        },
        Commands::Plan { file, yes, action } => match action {
            Some(PlanAction::Import {
                file,
                dry_run,
                milestone,
                skip_unmet,
            }) => {
                cli::plan::import(&file, dry_run, milestone.as_deref(), skip_unmet).await?;
            }
            None => {
                let Some(file) = file else {
                    anyhow::bail!("usage: orch plan <file>");
                };
                cli::plan::from_plan(&file, yes).await?;
            }
        },
        Commands::Service { action } => match action {
            ServiceAction::Start => {
                cli::service::start()?;
            }
            ServiceAction::Stop => {
                cli::service::stop()?;
            }
            ServiceAction::Restart => {
                cli::service::restart()?;
            }
            ServiceAction::Status => {
                cli::service::status()?;
                cli::service::nodes::print_majority().await;
            }
            ServiceAction::Install { force } => {
                cli::service::install(force)?;
            }
            ServiceAction::Uninstall => {
                cli::service::uninstall()?;
            }
            ServiceAction::Doctor { full, fix, dry_run } => {
                cli::doctor::run(full, fix, dry_run).await?;
            }
            ServiceAction::Prune { dry_run } => {
                cli::prune::run(dry_run).await?;
            }
        },
        Commands::Metrics { details, since } => {
            eprintln!("warning: `orch metrics` is deprecated; use `orch stats metrics` instead");
            let hours = cli::parse_since(&since).unwrap_or_else(|| {
                eprintln!("Warning: unrecognised --since value {since:?}, defaulting to 24h");
                24
            });
            cli::metrics(details, hours).await?;
        }
        // Combined dashboard view: tasks, sessions, recent activity
        Commands::Dashboard { global, project } => {
            eprintln!(
                "warning: `orch dashboard` is deprecated; use `orch stats dashboard` instead"
            );
            cli::stats::dashboard::dashboard(global, project).await?;
        }
        Commands::Board { action } => {
            eprintln!("warning: `orch board` is deprecated; use `orch project board` instead");
            run_board_action(action).await?;
        }
        Commands::Project { action } => match action {
            ProjectAction::Add { path } => {
                cli::project_add(&path)?;
            }
            ProjectAction::Remove { path } => {
                cli::project_remove(&path)?;
            }
            ProjectAction::List => {
                cli::project_list()?;
            }
            ProjectAction::Move { old, new } => {
                cli::project_move(&old, &new).await?;
            }
            ProjectAction::Board { action } => {
                run_board_action(action).await?;
            }
        },
        Commands::Cooldown { action } => match action {
            CooldownAction::List => {
                cli::cooldown::list().await?;
            }
            CooldownAction::Clear { key, all } => {
                cli::cooldown::clear(key, all).await?;
            }
        },
        Commands::Cost {
            task_id,
            summary,
            agent,
            model,
        } => {
            eprintln!("warning: `orch cost` is deprecated; use `orch stats cost` instead");
            run_cost(task_id, summary, agent, model).await?;
        }
        Commands::Stats { all, since, action } => match action {
            Some(StatsAction::Overview { all, since }) => {
                let hours = parse_since_or_default(&since);
                cli::stats::stats(all, hours).await?;
            }
            Some(StatsAction::Metrics { details, since }) => {
                let hours = parse_since_or_default(&since);
                cli::metrics(details, hours).await?;
            }
            Some(StatsAction::Export { repo, since, out }) => {
                cli::task::proof::export(repo, &since, out.as_deref())?;
            }
            Some(StatsAction::Cost {
                task_id,
                summary,
                agent,
                model,
            }) => {
                run_cost(task_id, summary, agent, model).await?;
            }
            Some(StatsAction::Dashboard { global, project }) => {
                cli::stats::dashboard::dashboard(global, project).await?;
            }
            None => {
                let hours = parse_since_or_default(&since);
                cli::stats::stats(all, hours).await?;
            }
        },
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            generate(shell, &mut cmd, "orch", &mut io::stdout());
        }
        Commands::Events { repo, task } => {
            eprintln!("warning: `orch events` is deprecated; use `orch task events` instead");
            cli::service::events::stream(repo.as_deref(), task.as_deref()).await?;
        }
        Commands::Webhook { action } => match action {
            WebhookAction::Status => {
                cli::service::webhook::status()?;
            }
        },
        Commands::Doctor { full, fix, dry_run } => {
            eprintln!("warning: `orch doctor` is deprecated; use `orch service doctor` instead");
            cli::doctor::run(full, fix, dry_run).await?;
        }
        Commands::Prune { dry_run } => {
            eprintln!("warning: `orch prune` is deprecated; use `orch service prune` instead");
            cli::prune::run(dry_run).await?;
        }
        Commands::Session { action } => {
            eprintln!("warning: `orch session` is deprecated; use `orch task session` instead");
            match action {
                SessionAction::Export {
                    task_id,
                    attempt,
                    format,
                } => {
                    let fmt = format
                        .parse::<ExportFormat>()
                        .unwrap_or(ExportFormat::Markdown);
                    cli::task::session::export(&task_id, attempt, fmt).await?;
                }
            }
        }
        Commands::Notify {
            message,
            target,
            from,
            from_node,
            no_from,
        } => {
            let sender = match (from, from_node, no_from) {
                (Some(name), _, _) => Sender::Named(name),
                (None, true, _) => Sender::Node,
                (None, false, true) => Sender::Nobody,
                (None, false, false) => Sender::Default,
            };
            cli::service::notify::send(&message, target.as_deref(), &sender).await?;
        }
    }

    Ok(())
}
