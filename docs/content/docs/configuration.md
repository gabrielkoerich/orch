+++
title = "Configuration"
description = "Config reference and per-project overrides"
weight = 21
aliases = ["/configuration/"]

[extra]
group = "Reference"
+++

All runtime configuration lives in `~/.orch/config.yml` (`ORCH_HOME`), unless overridden via the `ORCH_HOME` environment variable.

## Config Reference

| Section | Key | Description | Default |
|---------|-----|-------------|---------|
| top-level | `project_dir` | Override project directory (auto-detected from CWD) | `""` |
| `engine` | `tick_interval` | Main engine tick interval in seconds | `10` |
| `engine` | `sync_interval` | Sync tick interval in seconds (GitHub ingest, cleanup) | `45` |
| `engine` | `reconcile_interval` | Seconds between full syncs while the relay is connected and the GitHub App is set up, see [Reconciliation](@/docs/github-app.md#reconciliation) | `600` |
| `engine` | `max_parallel` | Max task runs at once, and max review runs at once. A node can run twice this many agents, see [Concurrency](@/docs/tasks.md#concurrency) | `4` |
| `engine` | `stuck_timeout` | Seconds an `in_progress` task with a live session may run. orch raises it to the run's own timeout plus 300 seconds | `1800` |
| `engine` | `no_session_stuck_timeout` | Timeout (seconds) for `in_progress` tasks with no tmux session | `600` |
| `engine` | `in_review_no_session_stuck_timeout` | Seconds an `in_review` task may have no review session before it goes back to `needs_review`. orch raises it to the review timeout plus 120 seconds when it is lower | `1920` |
| `engine` | `webhook_health_check_interval` | Health check frequency for the local webhook server | `60` |
| `engine` | `silence_grace_period` | Seconds of agent silence before warning | `300` |
| `engine` | `silence_cooldown` | Seconds a model detected as silent stays in cooldown | `3600` |
| `engine` | `graceful_shutdown_timeout` | Seconds to wait for in-flight tasks on SIGTERM | `600` |
| `engine` | `upgrade_check_interval` | How often to check for new orch versions and notify channels (seconds). Upgrading is operator-only — the service never runs `brew` itself | `3600` |
| `engine` | `startup_failure_escalation_secs` | Seconds of continuous startup failure before escalating to ERROR log + push notification (0 disables). A program that cannot start, such as `tailscale` missing from `PATH`, escalates on the first failure | `3600` |
| `workflow` | `auto_close` | Auto-close GitHub issues when tasks are `done` | `true` |
| `workflow` | `enable_review_agent` | Run a [review agent](@/docs/review-agent.md) after task completion | `true` |
| `workflow` | `max_attempts` | Max attempts before marking task as blocked | `5` |
| `workflow` | `max_review_cycles` | Max PR review cycles before escalating to human | `2` |
| `workflow` | `max_reroute_attempts` | Max times a task may be re-routed automatically. Falls back to `max_attempts` when unset | `3` |
| `workflow` | `timeout_seconds` | Task execution timeout in seconds. Values under 1800 are raised to 1800 | `1800` |
| `workflow` | `review_timeout_seconds` | Review agent timeout, separate from the task timeout, never under 300 | `900` |
| `workflow` | `timeout_by_complexity` | `medium` and `complex` overrides (e.g. `complex: 7200`), never under `timeout_seconds` | `{}` |
| `workflow` | `allowed_tools` | Tool patterns the agent may use (allowlist) | `[]` |
| `workflow` | `disallowed_tools` | Tool patterns blocked via `--disallowedTools` | `["Bash(rm *)","Bash(rm -*)"]` |
| `workflow` | `permissions.mode` | Agent permission mode (`autonomous` / `supervised`) | `autonomous` |
| `workflow` | `permissions.sandbox` | Sandbox level for Codex (`workspace-write` / `full-access`) | `workspace-write` |
| `sandbox` | `write`, `read`, `sockets` | Lists of paths added to the OS sandbox: writable paths, and in the global config only, hidden credential paths to show and unix sockets to reach. See [More paths](agents.md#more-paths) | none |
| `workflow` | `sandbox` | Task and review agents run in the OS sandbox unless this is `false`. A project's `.orch.yml` can set `false` to opt out. See [OS Sandbox](agents.md#os-sandbox) | on |
| `workflow` | `worktree_janitor_ttl_hours` | Janitor TTL before pruning orphaned worktrees | `24` |
| `workflow` | `worktree_janitor_dry_run` | Log what the janitor would prune without removing anything | `false` |
| `workflow` | `auto_create_followup_on_changes` | Auto-create follow-up task when review requests changes | `true` |
| `workflow` | `ci_poll_max_wait_secs` | Max seconds the merge path waits for CI | `600` |
| `workflow` | `ci_poll_interval_secs` | Base CI poll interval in seconds | `15` |
| `workflow` | `ci_check_cooldown_secs` | Min seconds between CI checks of one task | `60` |
| `workflow` | `mergeability_poll_secs` | Seconds to wait for GitHub to compute mergeability | `10` |
| `router` | `mode` | `llm`, `round_robin`, or `local` (Ollama) | `round_robin` |
| `router` | `agent` | Default router executor | `claude` |
| `router` | `model` | Router model name | `haiku` |
| `router` | `timeout_seconds` | Router call timeout in seconds. Values over 45 are lowered to 45 | `45` |
| `router` | `max_route_attempts` | LLM failures before falling back to round-robin | `3` |
| `router` | `max_tasks_per_tick` | Max routing decisions per engine tick (concurrency cap) | `1` |
| `router` | `fallback_executor` | Fallback executor when router fails | `codex` |
| `router` | `allowed_tools` | Default tool allowlist used in routing prompts | `[yq, jq, bash, ...]` |
| `router` | `weighted_round_robin` | Use degraded-weight-aware round robin | `false` |
| `router` | `pool` | Agents and models the router may pick from | (see config.example.yml) |
| `dispatch` | `health_check_window_hours` | Lookback window for counting rate-limit rows toward degraded | `6` |
| `dispatch` | `degraded_rate_limit_threshold` | Rate-limit rows in that window that mark an agent degraded | `3` |
| `dispatch` | `min_healthy_agents` | Below this many healthy agents, dispatch runs one task at a time | `2` |
| `dispatch` | `sequential_delay_ms` | Delay between dispatches in that sequential mode | `1000` |
| `webhook` | `enabled` | Start the local webhook receiver (HTTP). It needs a readable `webhook.secret`, without one the receiver stays off | `false` |
| `webhook` | `port` | Webhook listener port | `8080` |
| `webhook` | `secret` | HMAC secret for verifying GitHub webhook payloads | `""` |
| `relay` | `url` | orch-relay base URL. orch connects out to `<url>/ws` and acts on the item each GitHub App event names. With the App, the leader also asks GitHub to send again the webhooks the relay never answered, see [Lost webhooks](@/docs/github-app.md#lost-webhooks). Without the App set up, each event wakes the full sync. Unset means off | `""` |
| `relay` | `token` | Bearer token for the relay, a secret value (see [Secret values](#secret-values)) | `""` |
| `review` | `mode` | `comment` or `app`, see [Review mode](#review-mode). A project's `.orch.yml` overrides the global value | `comment` |
| `gh.app` | `id` / `private_key` | GitHub App id and its key, `private_key` is a secret value, see [GitHub App](#github-app) | `""` |
| `gh` | `repo` | Default repo (`owner/repo`) | `"owner/repo"` |
| `gh` | `project_id` | GitHub Project v2 ID | `""` |
| `gh` | `project_status_field_id` | Status field ID in Project v2 | `""` |
| `gh` | `project_status_map` | Mapping for `backlog/in_progress/review/done` option IDs | `{}` |
| `gh.backoff` | `base_seconds` | Initial backoff duration in seconds | `30` |
| `gh.backoff` | `max_seconds` | Max backoff duration in seconds | `900` |
| `gh` | `auth.token` | Explicit Personal Access Token, a secret value (see [Secret values](#secret-values)) | `""` |
| `channels.discord` | `bot_token` | Discord bot token | `""` |
| `channels.telegram` | `bot_token` / `chat_id` | Telegram bot credentials | `""` |
| `channels.slack` | `bot_token` / `channel_id` | Slack bot credentials | `""` |
| `notifications` | `level` | Which status changes reach channels: `all` (done, in_review, approved, blocked, failed), `verbose` (every change), `errors_only` (blocked, failed) or `none` | `all` |
| `agents` | (list of strings) | Agent CLIs to discover in `$PATH` (e.g. `[claude, codex, opencode, grok]`) | `[]` |
| `model_map` | `simple/medium/complex/review` | Per-complexity model name per agent | `{}` |
| `git` | `name` / `email` | Commit identity for task and review agents | `<agent>[bot]` |
| `jobs` | `bash_timeout_seconds` | Timeout for a `bash` job | `300` |

> `config.example.yml` in the orch repo is a short starting config. This table lists every key. Run `orch config <key>` to read the live value for any dotted key (e.g. `orch config engine.tick_interval`).

## Per-Project Config

Drop a `.orch.yml` (legacy `.orchestrator.yml` is still supported) in your project root to override global config (project-level keys take precedence over global).

```yaml
# ~/projects/my-app/.orch.yml
gh:
  repo: "myorg/my-app"
  project_id: "PVT_..."
workflow:
  enable_review_agent: true
router:
  fallback_executor: "claude"
```

- Project config is deep-merged with global config (project wins)
- The engine reloads the file when it changes, without a restart (see [Hot reload](#hot-reload))
- Use `orch project board sync` to (re-)discover project / status / estimate field IDs and persist them into the project's `.orch.yml`

## Hot reload

The engine watches `~/.orch/config.yml` and every project's `.orch.yml`. A change reloads the values in place, with no restart and no interruption to a running agent. Each changed key is logged with its old and new value, so `orch log` shows what an edit did.

`engine.max_parallel` resizes the dispatch pool live. Raising it hands out the extra slots at once. Lowering it never cancels a running task: orch stops handing out slots and takes the permits back as tasks finish, so the limit in force settles at the new value. The `dispatch pool resized` log line reports `in_force` and `target` while a shrink is still settling.

A file that does not parse is ignored: the last good values stay in force and one error is logged per breakage. Fix the file and the next save reloads normally.

A project added to `projects:` is picked up on the next save — its backend connects, its subscribers start and its issues are ingested on the following sync tick. A failed GitHub health check does not hold the project back: it starts anyway and the next sync tick retries, so a project added while GitHub is rate limited or unreachable still runs.

These settings still need `orch service restart`. Editing one logs `config changed, takes effect after restart` with the key, so the reload never looks like it applied. The value is not logged, because `channels.*` holds bot tokens.

| Setting | Why |
|---------|-----|
| `channels.*` | Telegram and Discord gateways hold long-lived websocket connections |
| `webhook.*` | The HTTP listener binds its port at startup |
| `relay.*` | The relay client reads its token and opens its websocket at startup |
| Removing a project from `projects:` | Its subscriber tasks and already-dispatched agents outlive the config read |

## Skills

Install skills on the agent. Claude Code, Codex, and the other agents keep their own skill directories. Name the skill in the task body when the task should use it.

A `skills:` list or `router.default_skills` left in a config file has no effect.

## Secret values

These keys hold secrets: `channels.telegram.bot_token`, `channels.discord.bot_token`, `channels.slack.bot_token`, `webhook.secret`, `relay.token`, `gh.app.private_key`, `gh.auth.token` and `cluster.secret`. Each takes one of four forms, so the config file need not hold the secret:

| Value | orch reads |
|---|---|
| `passbox:<name>` | the first line of that passbox entry, once per daemon start (one Touch ID prompt) |
| `op://<vault>/<item>/<field>` | that 1Password field, once per daemon start, with `op read`. The 1Password desktop app must be running and unlocked |
| `${NAME}` | the environment variable `NAME` of the orch process. A service started by launchd or systemd does not see variables exported in a shell profile |
| anything else | the value as written |

Each passbox read sets `PASSBOX_AGENT` to the orch command and the key, such as `orch serve (cluster.secret)` or `orch notify (channels.telegram.bot_token)`, so the approval prompt says who asks. `op read` has no way to name the caller, so a 1Password prompt does not say it.

`orch notify` reads `channels.telegram.bot_token` the same way, but it is a new process on each call, so the once per start cache does not help it: with a `passbox:` or `op://` reference, each call raises its own approval prompt. For a script that calls `orch notify` often, use `${NAME}`.

A reference is the whole value: `${NAME}` or `op://vault/item/field` alone, not inside a longer string. An unset variable, a failed passbox read, or a failed `op read` logs a warning naming the key, and that feature stays off. `cluster.secret` is the exception: a reference orch cannot read stops the cluster from starting, with an error naming the key. A brew service finds `op` on PATH, including `/opt/homebrew/bin`. Approve the 1Password prompt after a restart.

```yaml
channels:
  telegram:
    bot_token: passbox:orch/telegram-bot-token
relay:
  token: op://Private/orch-relay/credential
```

## GitHub Authentication

Orch resolves GitHub tokens in this order — the first match wins:

1. `GH_TOKEN` environment variable
2. `GITHUB_TOKEN` environment variable
3. `gh.auth.token` config value
4. `gh auth token` CLI

The simplest setup is just `gh auth login`. No extra config needed.

### Git

orch's own git calls (fetches, rebases, pushes, `ls-remote`) all start from one helper, `git_ops::git()`. It reaches github.com over HTTPS with the same token, whether the remote is SSH or HTTPS, and sets `commit.gpgsign=false` and `tag.gpgsign=false`, so orch never asks for your SSH key or signing key. The settings are environment variables of that one process: no remote and no `.git/config` changes, and your own commits keep your signing.

Agents commit as `git.name` / `git.email` (default `<agent>[bot]`), without signing. Their shell pushes over HTTPS with gh's credentials (`pushInsteadOf`), and agents may not change remotes or `url.*` rules, since a worktree shares `.git/config` with your checkout.

### Environment Variables

```bash
export GH_TOKEN="ghp_xxxxxxxxxxxxxxxxxxxx"
```

### Explicit token in config

```yaml
# ~/.orch/config.yml
gh:
  auth:
    token: "ghp_xxxxxxxxxxxxxxxxxxxx"
```

### GitHub App

Creating the App, its permissions, installing it and the relay for events are in [GitHub App](@/docs/github-app.md). This section is the config reference.

The App posts reviews only: the `APPROVE` or `REQUEST_CHANGES` review with its inline comments, and the `orch/review` check run. Every other call, pushes, pull requests, comments, labels and reads, uses the owner's `gh` token, as agents do. GitHub refuses a review from a pull request's author, so the App must never open the pull requests it reviews.

orch looks up the installation per repository (`GET /repos/{repo}/installation`), since your account and each organization are separate installations. On a repository the App is not installed on, reviews fall back to the `## Automated Review` comment. Without `gh.app.id`, orch behaves as before.

```yaml
# ~/.orch/config.yml
gh:
  app:
    id: "123456"
    private_key: "passbox:orch/github-app-key"   # preferred, or
    private_key_env: "ORCH_APP_KEY"               # a variable that holds the PEM, or
    private_key_path: "/path/to/app.pem"          # an absolute path
```

Agents run as your user and can read any file you can, so keep the key in passbox or 1Password. orch reads a `passbox:<name>` value with `passbox exec --stdin <name> -- /bin/cat` and keeps the first line of the output, so store the PEM on one line with `\n` for each newline, for example `awk '{printf "%s\\n", $0}' app.pem | passbox add orch/github-app-key`. An `op://vault/item/field` value is read with `op read --no-newline`, so a PEM stored as a document or a multiline field keeps its newlines. orch reads the key once after it starts, in the background, and keeps it in memory for the life of the process. A passbox or 1Password read waits on approval, so until it succeeds orch posts comment reviews, logs one warning and retries every 5 minutes with at most one prompt pending. Debug builds and tests never load the App.

orch signs an RS256 JWT, exchanges it for an installation token per installation, and refreshes each token 10 minutes before it expires. If the App review cannot be submitted, orch posts the decision as the `## Automated Review` comment instead.

### Review mode

`review.mode` picks how a project's pull requests are reviewed. The project's `.orch.yml` wins, then the global config, then the default `comment`.

```yaml
review:
  mode: app   # or comment
```

| Mode | Decision | Gate |
|------|----------|------|
| `comment` | a `## Automated Review` comment | the `orch/review` commit status |
| `app` | a real `APPROVE` or `REQUEST_CHANGES` review from the App, with each issue on a changed line as an inline comment | the `orch/review` check run from the App, `in_progress` while the review runs, then `success` or `failure` |

In `app` mode the App review is the decision and no comment is posted. The `## Automated Review` comment goes out only when GitHub refuses the App review, and the gate reads it when the App has no review on the head. A review and the check run belong to the head sha the agent reviewed, so a new push makes the PR pending again, except a base update orch makes in `approved`, which carries the approval (see [Review Agent](@/docs/review-agent.md)). Issues on lines outside the diff stay in the review body, since GitHub refuses an inline comment there. A project in `app` mode whose repository does not have the App installed, or a daemon whose App key is not read yet, reviews in `comment` mode.

## Cluster

The `cluster` section runs orch on several machines. Without it orch runs on one machine. Keys, roles and setup are in [Cluster](@/docs/cluster.md).

| Key | Default | Meaning |
|---|---|---|
| `cluster.secret` | none | Turns the cluster on. Takes a [secret value](#secret-values) reference |
| `cluster.auto_upgrade` | `false` | The machine upgrades itself to the highest orch version in the cluster and restarts. See [Automatic upgrades](@/docs/cluster.md#automatic-upgrades) |
