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

## How It Works

1. Jobs are loaded from **two sources**:
   - Per-project `.orch.yml` under the `jobs:` key
   - Per-project `prompts/jobs/*.md` files with frontmatter (`id`, `schedule`, `title`, `type`, `enabled`, `external`, `agent`, `command`, `dir`)
2. The engine's scheduler checks cron schedules on each tick (tick interval configurable via `engine.tick_interval`).
3. When a schedule matches, a task is created (or command is run)
4. Jobs skip if a previous task from the same job is still in-flight (`active_task_id`)
5. Job-created tasks get `scheduled` and `job:{id}` labels

## A blocked job task

When a job is due and its last task (`active_task_id`) is blocked, orch unblocks that task and creates no new one. It resets the task's counters and moves it to `new`, as `orch task unblock` does, or to `waiting` while a dependency is open. The task resumes from its own worktree, branch and PR. `last_run` is written, so the retry happens once per schedule slot, and the cron schedule is the only pacing. A block that needs a person, such as a GitHub Actions billing failure, blocks again on each due run.

When the task's PR was closed unmerged, a person rejected the work, so the task stays blocked and the job creates a new task. A done task also gets a new task. Bash jobs create no task and are not affected.

A retry runs the body the task was created with, on the old branch. For a job whose prompt depends on the date, such as "review the last 7 days", a retry one slot later puts two periods in one PR.

Skipping the job while its task is blocked was rejected: only a person clears a block, so the schedule would stop with no sign. Creating a new task on each run was rejected too: cleanup keeps blocked tasks, so their worktrees and branches pile up, and unblocking an old run later duplicates the newer one.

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

Day of week follows crontab: 0 and 7 are Sunday, 1 is Monday, and names such as `MON-FRI` work too. The `cron` crate that does the matching counts Sunday as 1, so orch converts the numbers before it builds the schedule (`cron_crate_dow` in `src/engine/tasks/jobs/cron.rs`). A number over 7 or a range that runs backwards is an error when the job loads.

Aliases: `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`. Each takes an optional parameter: `@hourly 30`, `@daily 9:30`, `@weekly 1`, `@monthly 15`, `@yearly 3-15`.

## Example

```bash
# Run code quality check every weekday morning
orch job add "0 9 * * 1-5" "Code quality review" -b "Run lints, check for TODO items, update docs"

# Database backup every night (bash, no agent)
orch job add "0 2 * * *" "DB backup" -t bash -c "pg_dump mydb > /backups/nightly.sql"
```

A task job creates an internal SQLite task by default. Set `external: true` on the job to create a GitHub issue instead.
