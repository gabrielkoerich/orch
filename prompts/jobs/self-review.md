---
id: self-review
schedule: 0 6 * * 0
title: 'Self-review: analyze metrics and file improvement issues'
enabled: true
---

Analyze orch metrics from the last 7 days and file issues for patterns that need attention:

1. High failure rate agents (>50% failure rate with 3+ runs)
2. Recurring error patterns (same error type 2+ times)
3. Slow tasks: runs that used more than 80% of their time limit, or hit it. The limit is `workflow.timeout_seconds` (1800 by default), raised per complexity by `workflow.timeout_by_complexity`. `task_metrics` has `complexity` and `duration_seconds` for each run
4. Persistent review loops (3+ tasks with 2+ review cycles)

Use `orch task list`, `orch stats metrics`, `orch service doctor`, and SQLite queries to gather data.

## Which orch version wrote the evidence

The running service can be older than the code you read, so a log line may show a problem that a later commit already fixed.

- Find the version that wrote the log. The service logs `orch/<version>: starting orch serve` at every start: `orch log 50000 | rg 'starting orch serve' | tail -1`. Look in the rotated logs when the start is older. Do not use `orch -V` for this: it is the installed binary, which can be newer than the running service.
- Before you file, check that the problem is still in the code on HEAD. `git log v<version>..HEAD --oneline -- <file>` lists what changed in a file since that version. If a later commit fixed it, do not file.
- Write `Observed on orch <version>` in every issue and in your final report.
- State the version as a fact. Do not report that the service is behind `main`, and do not ask for an upgrade. `AGENTS.md` forbids both.

## Scope

This job looks at what only shows over a week: rates, repeats and trends. The `agent-debugger` job runs every day and files the root cause of single failures, so do not file one failure here. This job runs three hours after it on Sundays, so its issues for the day are already open. Before you file a pattern, search the open issues for its error text. If the debugger already filed the cause, add the week's numbers to that issue as a comment and file nothing new.

## File detailed issues (DO NOT fix code directly)

For each root cause, file a GitHub issue with `gh issue create`. Do NOT modify code yourself — the task pipeline handles implementation. Your job is analysis and documentation.

Each issue MUST include:
- **What you found** — the specific error, task IDs, log lines
- **Why it's happening** — root cause analysis with file paths and line numbers
- **Why it matters** — impact (how many tasks affected, how much time wasted)
- **Suggested fix** — concrete approach with files to change
- **Evidence** — actual error messages, SQL query results, log snippets

Use `gh issue create --title "bug: ..." --body "..." --label "bug"` for bugs and `--label "enhancement"` for improvements. Add `--label "self-improvement" --label "scheduled"` to both.

The database, the logs and `~/.orch/state` hold the tasks of every project orch works on. Follow the rules in `AGENTS.md` for filing issues: describe orch's behavior in generic terms, name no downstream project and no repo slug (write `<repo>`), paste no absolute path, and paraphrase a log line or SQL row that has either. A task id is fine.

## Before starting

- `gh issue list --state open` — don't duplicate existing issues
- `gh issue list --state closed --limit 50` — don't re-file resolved problems
- `git log --since="7 days ago" --oneline` — check what was already fixed
- Read `AGENTS.md` DO NOT TOUCH defined sections
- If you find any errors on /opt/homebrew/var/log/orch.error.log, first CHECK THE LAST UPDATE DATE OF THIS LOG. DO NOT REFILE issues if this log is stale.

## Rules

- Focus on ROOT CAUSES, not symptoms
- Always include the actual error message and task ID in issues
- Max 3 issues per run — prioritize by impact (looping tasks > one-off failures)
- Do NOT modify code, prompts, or config — only file issues
- Explain your reasoning: why you identified this as a problem, what data led you there

Only file issues if patterns are significant. Deduplicate against existing open issues.
