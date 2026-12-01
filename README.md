# Orch

[![CI](https://github.com/gabrielkoerich/orch/actions/workflows/release.yml/badge.svg)](https://github.com/gabrielkoerich/orch/actions/workflows/release.yml) [![Release](https://img.shields.io/github/v/release/gabrielkoerich/orch)](https://github.com/gabrielkoerich/orch/releases/latest) [![Homebrew](https://img.shields.io/badge/homebrew-gabrielkoerich%2Ftap-orange)](https://github.com/gabrielkoerich/homebrew-tap) [![crates.io](https://img.shields.io/crates/v/orch-cli)](https://crates.io/crates/orch-cli) [![Docs](https://img.shields.io/badge/docs-orch.gabrielkoerich.com-blue)](https://orch.gabrielkoerich.com/docs/) [![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

An autonomous task orchestration engine that delegates work to AI coding agents (Claude, Codex, OpenCode, Kimi, MiniMax, Grok). Runs as a background service, manages isolated worktrees, syncs with GitHub Issues, and handles the full task lifecycle from routing to PR creation.

## Features

- **Multi-agent support** — Route tasks to Claude, Codex, OpenCode, Kimi, MiniMax, or Grok based on task complexity
- **Multi-project** — Manage multiple repositories from a single service
- **GitHub Issues integration** — Two-way sync with GitHub Issues as the source of truth
- **Issue dependencies** — a task with open blockers stays `waiting` until each blocking pull request is merged into the default branch. `orch task add --depends-on` writes the GitHub link. `orch task unblock all` does not start a waiting task
- **GitHub Projects V2** — Automatic project board column sync on status changes
- **Isolated worktrees** — Each task runs in its own git worktree, never touching the main repo
- **Live session streaming** — Watch agents work in real-time via `orch stream` (all sessions) or `orch stream <task_id>`
- **Control session** — Conversational ops assistant via `orch chat` — ask about tasks, create new ones, check status in natural language
- **Internal tasks** — SQLite-backed tasks for cron jobs and maintenance (no GitHub issue clutter)
- **Job scheduler** — Cron-like scheduled tasks with native Rust cron matching
- **Automatic PR creation** — Branches pushed, PRs created, and comments posted automatically
- **Automated PR review** — Another agent reviews each PR once CI has run. With the [GitHub App](docs/content/docs/github-app.md), the bot posts real GitHub PR reviews with inline comments. Without it, the review is a PR comment
- **Complexity-based routing** — Router assigns `simple|medium|complex` and config maps to models
- **Agent memory** — Learnings persist across retries so agents don't repeat mistakes
- **Per-task artifacts** — Organized per-repo, per-task, per-attempt directory structure

## Installation

```bash
brew tap gabrielkoerich/homebrew-tap
brew install orch
```

On Linux, install the prebuilt binary with [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), or build from source with cargo:

```bash
cargo binstall orch-cli      # prebuilt x86_64 binary
cargo install orch-cli       # from source, needs libssl-dev and pkg-config
orch service install         # systemd user unit for `orch serve`
```

`orch service start|stop|restart|status` drives it through `systemctl --user`. The unit appends stdout to `~/.orch/state/orch.log` and stderr to `~/.orch/state/orch.error.log`. A unit written by an older orch logs to journald only, rewrite it with `orch service install --force`.

## Quick Start

Log in to `gh` and one agent CLI, then:

```bash
orch init                 # probe agents, write config, start the service
orch plan PLAN.md         # turn a markdown plan into issues
```

`orch init` asks for one repository and writes `~/.orch/config.yml` with only the values that differ from the defaults. `--repo OWNER/REPO` skips the question.

### Create a task

```bash
# Create an internal task (SQLite only, no GitHub issue)
orch task add "Fix authentication bug" --body "Users can't login with OAuth"

# Create a GitHub issue task
orch task add "Update README" -l documentation -l good-first-issue
```

### Watch the service

The service automatically:
1. Routes tasks to the best agent based on content
2. Creates isolated worktrees
3. Runs the agent in a tmux session
4. Pushes branches and creates PRs
5. Updates GitHub issue status and project board

## GitHub Authentication

Orch needs a GitHub token to sync issues and open PRs. The simplest setup is `gh auth login` — no extra config needed.

Tokens are resolved in this order (first match wins):

1. `GH_TOKEN` environment variable
2. `GITHUB_TOKEN` environment variable
3. `gh.auth.token` in `~/.orch/config.yml`
4. `gh auth token` CLI

### Running as a service

The background service (`brew services`, or a systemd user unit) does not inherit your shell's environment, but it runs as your user, so `gh auth token` reads the login from `gh auth login` and the service needs nothing else. To give it a different token, set `gh.auth.token` in `~/.orch/config.yml`, as the token, `${NAME}` or `passbox:<name>`. See [Getting started](https://orch.gabrielkoerich.com/docs/getting-started/#github-authentication).

orch writes no token into runner scripts on disk. It passes `GH_TOKEN` to an agent's tmux session with `tmux new-session -e`, so the token is briefly in that command's arguments.

### GitHub App (optional)

A GitHub App gives orch real pull request reviews: an `APPROVE` or `REQUEST_CHANGES` review from the App's bot account, with inline comments and an `orch/review` check run. With a relay, the App's webhooks also reach orch as soon as GitHub sends them, so orch syncs at once instead of on the next 45 second poll. Everything else keeps using your `gh` token, and you stay the author of the pull requests.

Short version: create the App (Pull requests and Checks, read and write), install it on your repositories, store its key in passbox, then:

```yaml
# ~/.orch/config.yml
gh:
  app:
    id: "123456"
    private_key: passbox:orch/github-app-pem
review:
  mode: app
```

The full setup, the permissions, the bot commit identity and the relay for events are in [docs/content/docs/github-app.md](docs/content/docs/github-app.md).

## CLI Reference

### Service Management

```bash
orch serve                    # Run the service in the foreground (hidden, the service unit runs it)
orch service install          # Write systemd user unit and enable it (Linux)
orch service uninstall        # Disable and remove the systemd user unit (Linux)
orch service start            # Start background service
orch service stop             # Stop background service
orch service restart          # Restart service
orch service status           # Check service status
```

### Task Management

```bash
orch task list                # List all tasks
orch task list --status new   # Filter by status
orch task get <id>            # Get task details
orch task add "Title"         # Create internal task
orch task add "Title" -l bug -l urgent       # Create GitHub issue (labels or --depends-on)
orch task route <id>          # Manually route a task to an agent
orch task run <id>            # Manually run a task
orch task run                 # Run next available routed task
orch task retry <id>          # Reset task to new for re-routing
orch task unblock <id>        # Unblock a blocked task
orch task unblock all         # Unblock all blocked/needs_review tasks
orch task publish <id>        # Promote internal task to GitHub issue
orch task attach <id>         # Attach to running tmux session
orch task live                # List active agent sessions
orch task kill <id>           # Kill a running agent session
orch task cost <id>           # Show token cost breakdown
orch task close <id>          # Manually mark a task as done
orch task close <id> --note "msg"  # Mark done with a comment
orch task deps <id>           # Show what a task waits on, and what waits on it
orch task watch <id>          # Follow the agent's output live, with its review
orch task inspect <id>        # Status, priority, agent, attempts, last error, PR, block reason
orch task priority <id> high  # high, normal or low: sets the priority label
```

A `priority:high` label makes a routed task dispatch before normal ones, and it may take one slot beyond `engine.max_parallel`. A routed task with a linked PR dispatches before every other task, `priority:high` included, and may also take the extra slot. A `priority:low` task dispatches last. A label change on GitHub applies on the next sync.

### Plan

```bash
orch plan docs/PLAN.md                       # Draft a roadmap, print it, import after yes
orch plan docs/PLAN.md --yes                 # Skip the confirmation prompt
orch plan import docs/ROADMAP.md --dry-run   # Print creates, updates and links
orch plan import docs/ROADMAP.md             # Create or update one issue per task
orch plan import docs/ROADMAP.md --milestone M1
orch plan import docs/ROADMAP.md --milestone M4 --skip-unmet
```

`orch plan` sends a free-form markdown plan to an agent and writes a roadmap next to it (`PLAN.roadmap.md`). It prints the milestones, tasks and dependencies, then asks before creating issues. `--yes` skips the question. A later run keeps the same task ids so import updates the same issues.

`orch plan import` reads a roadmap and creates one GitHub issue per task. `Depends on` is stored as a blocked-by link. An open blocked-by link holds the dependent task as waiting. `Owner: human` adds the `owner:human` and `no-agent` labels, so orch skips that task. A second run edits an issue only when the title, body or labels changed. A task dropped from the file is listed and left open.

When the default branch has no GitHub Actions workflow, import adds a first CI-01 task (project skeleton, tests, workflow, and `shipcheck.toml` when that file is already in the repo) and every other task is blocked by it. After that task merges and its checks pass on the default branch, orch creates a ruleset that requires those checks. If GitHub refuses the ruleset, orch leaves the CI issue open and comments so later tasks stay waiting until branch protection is on.

`--milestone M1` imports that milestone only. A dependency outside the milestone links to the existing issue when one has the plan marker. When that issue does not exist yet, the import continues, the dependent issue body gets a `blocked-external` note, and orch holds the task as waiting. `--skip-unmet` skips creating those dependent issues. An id that is not in the roadmap is an error.

### Project Management

```bash
orch project list                        # List all registered projects
orch project add .                       # Register current directory
orch project add /path/to/repo           # Register a local path
orch project add owner/repo              # Bare clone + import issues
orch project add https://github.com/o/r  # Same, from a URL
orch project remove /path                # Unregister a project
orch project move old/slug new/slug      # Re-key stored tasks after a repo transfer or rename
```

### GitHub Projects V2 Board

```bash
orch project board list               # List accessible GitHub Projects V2 boards
orch project board link <id>          # Link current repo to a board by ID
orch project board sync               # Re-discover field IDs and update config
orch project board reconcile          # Reconcile label-managed board Status fields once
orch project board info               # Show current board config
```

### Job Management (Scheduled Tasks)

```bash
orch job list                 # List scheduled jobs
orch job add "0 9 * * *" "Morning review"     # Daily at 9am
orch job add "*/30 * * * *" "Check CI" --type bash --command "scripts/ci-check.sh"
orch job remove <id>          # Remove a job
orch job enable <id>          # Enable a job
orch job disable <id>         # Disable a job
orch job tick                 # Run one scheduler tick (for testing)
orch job run <id>             # Run a job now, ignoring its schedule
```

### Utility Commands

```bash
orch init                     # Probe agents, write config, start the service
orch init --repo owner/repo   # Same, without asking for the repository
orch config agents            # List installed agent CLIs
orch stats dashboard          # Full dashboard view (tasks, sessions, activity)
orch stats metrics            # Show task metrics summary
orch stats cost               # Cost tracking and token usage
orch stats                    # Throughput / per-project rollups
orch stats overview           # Explicit stats overview subcommand
orch task events              # Tail task events live
orch stream                   # Stream ALL running agent sessions
orch stream <task_id>         # Stream a single task
orch log                      # Show last 50 log lines
orch log 100                  # Show last N lines
orch log -f                   # Tail service logs live
orch log -f --task <task_id>  # Stream a single task
orch service doctor           # Diagnose SQLite ↔ GitHub drift
orch service prune            # Remove orphaned worktrees
orch cooldown list            # Show active cooldowns and degraded agents
orch cooldown clear <key>     # Clear a cooldown and that agent's degraded window
orch cooldown clear --all     # Clear every cooldown and degraded window
orch nodes                    # List the cluster's machines, their roles and the leader
orch webhook status           # Show webhook server health (hidden, rare public-host use)
orch task session export <id> # Export a task's session
orch notify "message"         # Send a Telegram notification
orch -V                       # Show CLI version
orch config <key>             # Read config value (e.g., orch config gh.repo)
orch completions <shell>      # Generate shell completions (hidden: bash, elvish, fish, powershell, zsh)
```

### Smart Commits

```bash
orch commit                         # Group changes and draft messages with the LLM
orch commit --dry-run               # Show the plan without committing
orch commit --yes                   # Accept the drafted messages without prompting
orch commit -m "fix: ..."           # Force a single commit with this exact message (skips LLM)
orch commit --no-llm                # Use the path/hunk heuristic instead of an LLM call
```

`orch commit` groups the working tree's staged + unstaged + untracked changes into one or more logical commits by path, then asks the current chat agent (`orch chat`'s sticky `/agent` + `/model`) to draft a Conventional Commits message for each group from the file list and unified diff. The diff is capped at `commit.max_diff_bytes` bytes per group (default 32 KB) so the call stays cheap and predictable. Edit, accept, or reject the drafts interactively; pass `--yes` to skip the prompt or `-m` to override entirely.

Fallback behaviour: if no agent is available (all cooled, no API key, offline) the heuristic message survives, a one-line warning is logged, and you still get the editor unless `--yes` was passed. Use `--no-llm` to force the heuristic path (handy for scripts and tests). The agent prompt lives at [`prompts/commit_message.md`](prompts/commit_message.md).

### Control Session (Chat)

```bash
orch chat                           # Interactive REPL
orch chat "what's running?"         # Single message mode
orch chat --session ops             # Use a named session profile
orch chat history                   # Show recent messages
orch chat history --with-cost       # Include per-message token/cost info
orch chat stats                     # Show session token/cost summary
orch chat history --search "bean"   # Search past conversations
```

In the REPL, use `/model` and `/agent` to manage the sticky agent:model selection:
```
orch> /model sonnet                 # Infer agent (claude)
orch> /model minimax:sonnet         # Explicit agent:model
orch> /model opencode:minimax-m2.5-free  # OpenCode with specific model
orch> /agent codex                  # Switch agent and its default model
orch> /agent grok                   # Switch to Grok (CLI default model)
orch> /agent                        # Show current agent:model
orch> /model                        # Show current agent:model
```

## Configuration

### Global config (`~/.orch/config.yml`)

Shared defaults and project registry. All settings here apply to every project unless overridden.

```yaml
# Project registry — list of local paths
# Each path must contain a .orch.yml with gh.repo
projects:
  - ~/Projects/my-app
  - ~/Projects/my-lib

workflow:
  auto_close: true
  enable_review_agent: true    # default true
  max_attempts: 5              # default 5, a task that runs out is blocked
  timeout_seconds: 1800        # task limit, values under 1800 are raised to 1800
  review_timeout_seconds: 900  # review limit, default 900, minimum 300

router:
  mode: "llm"              # "llm" | "round_robin" | "local" (Ollama), default round_robin
  agent: "claude"          # which LLM performs routing
  model: "haiku"           # fast/cheap model for classification
  timeout_seconds: 45      # default 45, higher values are clamped to 45
  max_route_attempts: 3    # LLM failures before falling back to round-robin
  max_tasks_per_tick: 1    # max routing decisions per engine tick
  weighted_round_robin: false
  fallback_executor: "codex"

model_map:
  simple:
    claude: haiku
    codex: gpt-5.1-codex-mini
  medium:
    claude: sonnet
    codex: gpt-5.2
  complex:
    claude: opus
    codex: gpt-5.3-codex
  review:
    claude: sonnet
    codex: gpt-5.2

# Agent CLIs to discover in $PATH
agents:
  - claude
  - codex
  - opencode
  - kimi
  - minimax
  - grok

git:
  name: "orch[bot]"
  email: "orch@orch.bot"
```

### Project config (`.orch.yml`)

Place in your project root. Values here override global defaults.

See [`.orch.yml`](.orch.yml) for a real-world example — orch uses itself to build, review, and improve its own codebase.

```yaml
# Required — identifies this project on GitHub
gh:
  repo: "owner/repo"
  project_id: "PVT_..."           # optional: GitHub Projects V2
  project_status_field_id: "..."   # optional
  project_status_map:              # optional
    backlog: "option-id-1"
    in_progress: "option-id-2"
    review: "option-id-3"
    done: "option-id-4"

# Optional overrides
workflow:
  max_attempts: 5

router:
  fallback_executor: "codex"

# Per-project scheduled jobs
jobs:
  - id: code-review
    schedule: "0 4,17 * * *"
    task:
      title: "Code review"
      body: "Review the codebase for bugs and improvements"
      labels: [review]
    enabled: true
```

## Task Statuses

| Status | Description |
|--------|-------------|
| `new` | Task created, awaiting routing |
| `routed` | Agent assigned, awaiting dispatch |
| `in_progress` | Agent actively working in tmux session |
| `needs_review` | Agent completed, awaiting review agent dispatch (automatic) |
| `in_review` | Review agent actively reviewing the PR. A review has a 15 minute limit (`workflow.review_timeout_seconds`) |
| `approved` | The review approved the PR. orch waits for CI and merges with no agent. Merged goes to `done`, a conflict or red CI goes to `routed`, a PR closed unmerged goes to `blocked` |
| `done` | PR merged, worktree cleaned up |
| `blocked` | Requires human attention (max attempts, max review cycles, agent failures) |
| `waiting` | An open blocker holds the task until its pull request merges |

## Label-Based Routing

Override the router by adding labels to GitHub issues:

| Label | Effect |
|-------|--------|
| `agent:claude` | Force Claude executor |
| `agent:codex` | Force Codex executor |
| `agent:opencode` | Force OpenCode executor |
| `agent:kimi` | Force Kimi executor |
| `agent:minimax` | Force MiniMax executor |
| `agent:grok` | Force Grok executor |
| `complexity:simple` | Use simple model tier |
| `complexity:medium` | Use medium model tier |
| `complexity:complex` | Use complex model tier |
| `no-agent` | Skip agent routing (manual task) |

## Architecture

Orch is built in Rust with a modular architecture:

```
src/
├── main.rs              # CLI entrypoint (clap)
├── control.rs           # Control session (orch chat) — context assembly, agent invocation
├── config/
│   └── mod.rs           # Config loading, hot-reload, multi-project
├── store/               # Unified SQLite task store (tasks, metrics, KV, rate limits)
├── parser.rs            # Agent response normalization
├── cron.rs              # Cron expression matching
├── template.rs          # Template rendering
├── tmux.rs              # tmux session management
├── security.rs          # Secret scanning + redaction
├── home.rs              # Home directory (~/.orch/) + per-repo state paths
├── cmd.rs               # Command execution helpers with error context
├── cmd_cache.rs         # Cached command results
├── repo_context.rs      # Per-repo task-local context
├── webhook_status.rs    # Webhook health tracking
├── backends/            # External task backends
│   ├── mod.rs           # ExternalBackend trait
│   └── github.rs        # GitHub Issues + Projects V2 sync
├── channels/            # Communication channels
│   ├── transport.rs     # Output broadcasting
│   ├── capture.rs       # tmux output capture
│   ├── notification.rs  # Unified notifications
│   ├── stream.rs        # Live output streaming
│   ├── tmux.rs          # tmux bridge
│   ├── github.rs        # GitHub webhooks
│   ├── slack.rs         # Slack integration
│   ├── telegram.rs      # Telegram bot
│   ├── discord.rs       # Discord registration + REST helpers
│   └── discord_ws.rs    # Discord Gateway websocket (real-time events)
├── cli/                 # CLI command implementations
│   ├── mod.rs           # Init, agents, board, project, metrics, stream
│   ├── chat.rs          # Control session (REPL, single-message, history)
│   ├── task.rs          # Task CRUD
│   ├── job.rs           # Job management
│   └── service.rs       # Service lifecycle
├── github/              # GitHub API helpers
│   ├── app.rs           # GitHub App installation tokens
│   ├── http.rs          # Native HTTP client (reqwest, connection pooling)
│   ├── token.rs         # Token resolution (env, config, gh CLI)
│   ├── types.rs         # Issue, Comment, Label, PR review types
│   └── projects.rs      # Projects V2 GraphQL operations
└── engine/              # Core orchestration
    ├── mod.rs           # Main event loop, project init, struct defs
    ├── tick.rs          # Core tick phases (sessions, routing, dispatch, unblock)
    ├── sync.rs          # Periodic sync (cleanup, PR review, mentions)
    ├── review.rs        # PR review pipeline (review agent, decision, re-route)
    ├── review_poll.rs   # Open PR polling, merges approved PRs
    ├── auto_merge.rs    # CI checks and merge
    ├── cooldown.rs      # Agent and model cooldowns, degraded agents
    ├── relay.rs         # orch-relay client, wakes the sync on GitHub App events
    ├── subscribers/     # Event subscribers (dispatch, review, notify, unblock)
    ├── cleanup.rs       # Worktree cleanup, merged-PR detection, store helpers
    ├── commands.rs      # Owner /slash commands in issue comments
    ├── tasks.rs         # Task manager (internal + external, unified store)
    ├── router/          # Agent routing (label, round-robin, LLM)
    │   ├── mod.rs       # Router logic and RouteResult
    │   ├── config.rs    # Router configuration
    │   └── weights.rs   # Routing weight signals
    ├── jobs.rs          # Job scheduler + self-review
    └── runner/          # Task execution
        ├── mod.rs       # Full task lifecycle
        ├── task_init.rs # Guard checks, worktree setup, invocation building
        ├── session.rs   # tmux session lifecycle and output collection
        ├── context.rs   # Prompt context building
        ├── worktree.rs  # Git worktree management
        ├── agent.rs     # Agent invocation + prompt building
        ├── agents/      # Per-agent runners (Claude, Codex, OpenCode, Kimi, MiniMax, Grok)
        ├── response.rs  # Response parsing, weight signals
        ├── response_handler.rs # Success path: commit, push, PR
        ├── fallback.rs  # Error classification and recovery strategies
        └── git_ops.rs   # Auto-commit, push, PR creation
```

## Task Artifacts

Task artifacts are organized per-repo, per-task, per-attempt:

```
~/.orch/state/{owner}/{repo}/tasks/{id}/
  attempts/
    1/
      prompt-sys.md         # System prompt
      prompt-msg.md         # Task prompt
      runner.sh             # Runner script
      exit.txt              # Exit code
      stderr.txt            # Agent stderr
      output.json           # Agent response
      result.json           # Parsed result (status, summary, etc.)
    2/                      # Retry attempt
      ...
```

Task metadata (branch, worktree, agent, model, attempts, pr_number, memory, etc.) is stored in the unified SQLite database at `~/.orch/orch.db`, not in per-task JSON files.

## Development

### Building from source

```bash
git clone https://github.com/gabrielkoerich/orch.git
cd orch
cargo build --release
```

### Running tests

```bash
cargo nextest run            # preferred (matches CI)
cargo test                   # fallback if nextest is not installed
```

Install nextest: `cargo binstall cargo-nextest` (requires [cargo-binstall](https://github.com/cargo-bins/cargo-binstall)).

### Logs

- Service log: `~/.orch/state/orch.log`
- Homebrew stdout: `/opt/homebrew/var/log/orch.log`
- Homebrew stderr: `/opt/homebrew/var/log/orch.error.log`
- systemd stderr (Linux): `~/.orch/state/orch.error.log`

## Documentation

- [AGENTS.md](AGENTS.md) — Agent and developer notes (also exposed as `CLAUDE.md` via symlink)
- [docs/architecture.md](docs/architecture.md) — System architecture and diagrams
- [docs/content/](docs/content/) — User-facing reference: getting started, CLI, configuration, routing, jobs, channels, agents, alerting, GitHub sync, GitHub App, workflow

## License

MIT
