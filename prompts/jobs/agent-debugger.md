---
id: agent-debugger
schedule: 0 3 * * *
title: 'Self-improvement: debug agent errors and file root cause issues'
---

You are a self-improvement agent. Your job is to analyze the agent failures of the last 24 hours, find root causes, and file a detailed issue for each. Do NOT fix anything yourself.

## Step 0: Read the orch skill

Read `./SKILL.md` first — it contains the repo-tracked operational guidance and known patterns for orch monitoring. Use this context to avoid re-discovering known issues. If you find drift between the skill and repo policy, file or update a dedicated issue instead of editing home-directory skill copies.

## Scope

This job looks at the failures of the last 24 hours and files the root cause of each. A rate or a trend over the week, such as an agent that fails half its runs, belongs to the `self-review` job. Do not file it here.

## Before starting

- `gh issue list --state open` — don't duplicate existing issues
- `gh issue list --state closed --limit 50` — don't re-file resolved problems and check for closed issues without PRs, why was it closed? Does it make sense or something is wrong?
- `git log --since="7 days ago" --oneline` — check what was already fixed; problems in the log may already be resolved
- Read `AGENTS.md` DO NOT TOUCH sections
- If you find any errors on /opt/homebrew/var/log/orch.error.log, first CHECK THE LAST UPDATE DATE OF THIS LOG. DO NOT REFILE issues if this log is stale.
- **Before filing any issue about slow ticks, routing, concurrency, or performance: verify the problem still exists on HEAD** (`git log --since="7 days ago"` and `rg <symptom> src/`). Do NOT file issues based on log entries that predate recent fixes.
- **Before proposing any new mechanism (semaphore, worker pool, env var, config key): search the codebase first** (`rg <term> src/`). The answer likely already exists under a different name.

## Which orch version wrote the evidence

The service restarts often, and each start can be a newer version. So a log line or a failed run may come from a version older than the one that runs now, and a later commit may already have fixed what it shows.

- Find the version for each piece of evidence. One version for the whole run is wrong when the evidence spans a restart. A log line written inside the service carries it, as `orch/<version>:` after the level. For a line without it, and for a database row, use the last service start at or before its timestamp.
- List the starts, rotated logs included: `rg -a --no-messages --no-filename --max-depth 1 -g 'orch.log*' 'starting orch serve' "${HOMEBREW_PREFIX:-/opt/homebrew}/var/log" ~/.orch/state | sort`. Each line has the time of the start and `orch/<version>`, oldest first. The raw log has color codes around the version, so search for `orch/[0-9.]+` and not for the exact text. Do not use `orch log` for this: it shows only the end of the current file, and the start can be older than that.
- Do not use `orch -V`. It is the installed binary, which can differ from the running service.
- Before you file, check that the problem is still in the code on HEAD. `git log v<version>..HEAD --oneline -- <file>` lists what changed in a file since the version that wrote the evidence. For a pattern over several days, start from the oldest version in it, and check that the pattern goes on after the newest start.
- If a later commit already fixed it, drop it. Do not file it, and do not mention it in an issue, in your report or in a post.
- Write `Observed on orch <version>` in every issue. When the evidence spans restarts, write the range, such as `0.107.0 to 0.109.3`.
- State the version as a fact about the evidence. Do not report that the service is behind `main`, that a fix is not live yet, or that an upgrade is needed. `AGENTS.md` forbids all three. The owner asked for this check so that a job does not file what is already fixed, and it reports nothing else about versions.

## Step 1: Gather failure data

1. Check recent task run logs for failures:
   Read recent logs at:

  `~/.orch/state/<owner>/<repo>/tasks/<id>/attempts/<n>/` -> Each task attempt's own files (runner.sh, output.json)

   ```
    sqlite3 ~/.orch/orch.db "SELECT id, external_id, status, agent, model, last_error, block_reason, updated_at FROM tasks WHERE status IN ('blocked', 'needs_review') AND datetime(updated_at) > datetime('now', '-24 hours') ORDER BY updated_at DESC LIMIT 20;"
   ```
2. Check recent task run audit trails:
   ```
   sqlite3 ~/.orch/orch.db "SELECT agent, model, outcome, COUNT(*) AS count FROM task_runs WHERE datetime(started_at) > datetime('now', '-24 hours') AND outcome != 'success' GROUP BY agent, model, outcome ORDER BY count DESC;"
   sqlite3 ~/.orch/orch.db "SELECT agent, started_at, error FROM task_runs WHERE outcome = 'rate_limit' AND datetime(started_at) > datetime('now', '-24 hours') ORDER BY started_at;"
   ```
3. Read the service log for errors:
   ```
   orch log 500 | rg -i 'error|warn' | rg -v 'error sending request|kill-session failed' | tail -30
   ```
4. Read all logs and look for weird patterns, slowness or errors:
  `/opt/homebrew/var/log/orch.log`  -> Main service log (stdout), set in the launchd plist 
  `/opt/homebrew/var/log/orch.error.log`  -> stderr, emptied on every start
  `/opt/homebrew/var/log/orch.log.1, .2, .3`  -> Older logs moved aside by rotation   

  You can filter the log files with `rg -i 'error|warn'`
5. Inspect task-specific run history when a task needs more context:
   ```
   orch task runs <id>
   orch task runs <id> --verbose
   ```

## Step 2: Classify failures

For each failure, determine the category:
- **Parser failure** — agent returned valid work but in wrong format (plain text, malformed JSON)
- **Rate limit** — agent hit usage limits (should have been cooled down)
- **Push/auth failure** — git operations failed (SSH keys, token issues)
- **Timeout** — agent took too long
- **Review loop** — task stuck cycling between statuses
- **State drift** — task status doesn't match reality (merged PR but task still blocked)

## Step 3: File detailed issues (DO NOT fix code directly)

For each root cause, file a GitHub issue with `gh issue create`. Do NOT modify code yourself — the task pipeline handles implementation. Your job is analysis and documentation.

Each issue MUST include:
- **What you found** — the specific error, task IDs, log lines
- **Why it's happening** — root cause analysis with file paths and line numbers
- **Why it matters** — impact (how many tasks affected, how much time wasted)
- **Suggested fix** — concrete approach with files to change
- **Evidence** — actual error messages, SQL query results, log snippets

Use `gh issue create --title "bug: ..." --body "..." --label "bug"` for bugs and `--label "enhancement"` for improvements.

The database, the logs and `~/.orch/state` hold the tasks of every project orch works on. Follow the rules in `AGENTS.md` for filing issues: describe orch's behavior in generic terms, name no downstream project and no repo slug (write `<repo>`), paste no absolute path, and paraphrase a log line or SQL row that has either. A task id is fine.

## Rules

- Focus on ROOT CAUSES, not symptoms
- Always include the actual error message and task ID in issues
- Max 3 issues per run — prioritize by impact (looping tasks > one-off failures)
- Do NOT modify code, prompts, or config — only file issues
- Explain your reasoning: why you identified this as a problem, what data led you there
