+++
title = "Scheduled Jobs"
description = "Cron-based scheduled tasks and bash jobs"
weight = 34
aliases = ["/jobs/"]

[extra]
group = "Integrations"
+++

Define recurring work with cron expressions. Jobs create tasks on schedule (or run bash commands directly).

## Commands

```bash
orch job list                                                # list scheduled jobs
orch job add "0 9 * * *" "Daily report" -b "what to do"      # task job (positional: schedule, title)
orch job add "@hourly" "Ping" -t bash -c "./scripts/ping.sh" # bash job
orch job enable <id>
orch job disable <id>
orch job remove <id>
orch job tick                                                # run one scheduler tick
orch job run <id> [-p repo-slug]                             # run a job immediately, ignoring schedule
orch job cron "0 9 * * *" [--since <ts>]                      # check whether a cron expression matches now
```

## Job Types

| Type | Description |
|------|-------------|
| **task** (default) | Creates a task that goes through routing → agent execution |
| **bash** | Runs a shell command directly, no LLM involved |

## Running a job outside the sandbox

A `task` job whose agent must script an app, such as Mail.app over AppleScript, sets `sandbox: false` in its frontmatter or inline definition. Its tasks run outside the OS sandbox, and the project's other jobs and tasks keep it. No sandboxed process may send Apple Events: Mail refuses them with `-10004` even when the profile allows them. orch reads the setting from the main checkout, so an agent cannot turn it off for itself, and a change takes effect only once merged.

## Secrets for a job

An unattended run cannot answer a Touch ID prompt, so a job that reads passbox secrets lists them:

```yaml
passbox: [mail/password, bank/pdf-password]
```

When orch dispatches one of the job's tasks, it runs `passbox grant` over those names for 24 hours, and hands the token to the task as `PASSBOX_TOKEN`. One approval covers the day: on the Mac, or on the phone when Touch ID goes unanswered. A tool that reads `PASSBOX_TOKEN`, such as `passbox exec --token-stdin`, then reads those names with no prompt, and no other name. orch keeps the token in memory, checks it still works before each reuse, since a grant dies when the passbox broker restarts, and asks for a new one an hour before it expires. When passbox is missing or the approval does not come within two minutes, the task runs without a token and the log names the job.

Only an internal job's tasks get a grant. An external job (`external: true`) makes GitHub issues that other people can edit, so orch gives their agent no token and logs a warning. orch reads the list from the main checkout, so an agent cannot widen it for itself. Each job gets its own grant, even when two jobs list the same names, so the approval always names the job. orch also treats the token as a secret: a post to GitHub that contains it is blocked, like one with any other token. The token works inside the sandbox, which lets an agent reach the passbox broker's socket.

## How It Works

1. Jobs are loaded from **two sources**:
   - Per-project `.orch.yml` under the `jobs:` key
   - Per-project `prompts/jobs/*.md` files with frontmatter (`id`, `schedule`, `title`, `type`, `enabled`, `external`, `agent`, `command`, `dir`)
2. The engine's scheduler checks cron schedules on each tick (tick interval configurable via `engine.tick_interval`).
3. When a schedule matches, a task is created (or command is run)
4. Jobs skip if a previous task from the same job is still in-flight (`active_task_id`)
5. Job-created tasks get `scheduled` and `job:{id}` labels

## Cron Expressions

Standard cron syntax with aliases:

```
┌───────── minute (0-59)
│ ┌─────── hour (0-23)
│ │ ┌───── day of month (1-31)
│ │ │ ┌─── month (1-12)
│ │ │ │ ┌─ day of week (0-6, Sun=0)
│ │ │ │ │
* * * * *
```

Aliases: `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`. Each takes an optional parameter: `@hourly 30`, `@daily 9:30`, `@weekly 1`, `@monthly 15`, `@yearly 3-15`.

## Example

```bash
# Run code quality check every weekday morning
orch job add "0 9 * * 1-5" "Code quality review" -b "Run lints, check for TODO items, update docs"

# Database backup every night (bash, no agent)
orch job add "0 2 * * *" "DB backup" -t bash -c "pg_dump mydb > /backups/nightly.sql"
```

A task job creates an internal SQLite task by default. Set `external: true` on the job to create a GitHub issue instead.
