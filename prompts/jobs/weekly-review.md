---
id: weekly-review
schedule: 0 23 * * 0
title: Weekly review (last 7 days)
---

End-of-week review covering the last 7 days. Your output is a summary post, and issues for the operational problems you find. Do NOT modify code.

## Gather context (last 7 days)

1. `git log --since="7 days ago" --oneline` — everything that landed this week
2. Read the most recent post in `./docs/content/posts/` — current state and prior context
3. `gh issue list --state open` — what's still pending
4. `gh issue list --state closed --limit 100 --json number,title,closedAt` — keep the ones closed in the last 7 days
5. `orch task list` — stuck, blocked, or failing tasks
6. Read `./SKILL.md` — repo-tracked monitoring guidance and settled operational policy

## Check operational health (last 7 days)

1. Which tasks completed? What went well?
2. Which tasks failed or needed retries? Why?
3. Task/agent/model failure patterns: `sqlite3 ~/.orch/orch.db "SELECT agent, model, outcome, COUNT(*) FROM task_runs WHERE datetime(started_at) > datetime('now', '-7 days') GROUP BY agent, model, outcome ORDER BY COUNT(*) DESC;"`
4. If `task_activity` exists: `sqlite3 ~/.orch/orch.db "SELECT event_type, COUNT(*) FROM task_activity WHERE datetime(timestamp) > datetime('now', '-7 days') GROUP BY event_type ORDER BY COUNT(*) DESC;" 2>/dev/null`
5. Error patterns in `orch log 1000`.
6. Is routing accurate? Any models failing silently? Any agents repeatedly cooled?
7. Are agent prompts effective or do they need tuning?
8. Performance bottlenecks (slow syncs, lock contention, API rate limits, dead models)?
9. Does current operational behavior still match `./SKILL.md` and the settled repo policy?

## Which orch version wrote the evidence

The service restarts often, and each start can be a newer version. So a log line or a failed run may come from a version older than the one that runs now, and a later commit may already have fixed what it shows.

- Find the version for each piece of evidence. One version for the whole run is wrong when the evidence spans a restart. A log line written inside the service carries it, as `orch/<version>:` after the level. For a line without it, and for a database row, use the last service start at or before its timestamp.
- List the starts, rotated logs included: `rg -a --no-messages --no-filename --max-depth 1 -g 'orch.log*' 'starting orch serve' "${HOMEBREW_PREFIX:-/opt/homebrew}/var/log" ~/.orch/state | sort`. Each line has the time of the start and `orch/<version>`, oldest first. The raw log has color codes around the version, so search for `orch/[0-9.]+` and not for the exact text. Do not use `orch log` for this: it shows only the end of the current file, and the start can be older than that.
- Do not use `orch -V`. It is the installed binary, which can differ from the running service.
- Before you file, check that the problem is still in the code on HEAD. `git log v<version>..HEAD --oneline -- <file>` lists what changed in a file since the version that wrote the evidence. For a pattern over several days, start from the oldest version in it, and check that the pattern goes on after the newest start.
- If a later commit already fixed it, drop it. Do not file it, and do not mention it in an issue or in the post.
- Write `Observed on orch <version>` in every issue, and next to each problem in the post. When the evidence spans restarts, write the range, such as `0.107.0 to 0.109.3`.
- State the version as a fact about the evidence. Do not report that the service is behind `main`, that a fix is not live yet, or that an upgrade is needed. `AGENTS.md` forbids all three. The owner asked for this check so that a job does not file what is already fixed, and it reports nothing else about versions.

## Write the summary

Save to `./docs/content/posts/weekly-review-YYYY-MM-DD.md` (today's UTC date).
If the file already exists, update it with new information or improvements. If there's nothing new to add, skip — don't rewrite or duplicate.

Include: what shipped (commits + closed issues), what failed and why, operational health, stuck tasks, routing accuracy, and clear priorities for next week.

The post is published. The database, the logs and `~/.orch/state` hold the tasks of every project orch works on. Follow the rules in `AGENTS.md` for filing issues: describe orch's behavior in generic terms, name no downstream project and no repo slug (write `<repo>`), paste no absolute path, and paraphrase a log line or SQL row that has either. A task id is fine. The same goes for the issues below.

## Create GitHub issues if needed

If you find operational problems (stuck tasks, recurring failures, broken workflows, prompt issues, error patterns), create issues with `gh issue create --title "..." --body "..." --label "bug"`.

Before creating any issue:
- `gh issue list --state open` — don't duplicate existing issues
- `gh issue list --state closed --limit 50` — don't re-file resolved problems
- `git log --since="7 days ago" --oneline` — verify the problem wasn't already fixed recently
- If you find any errors on /opt/homebrew/var/log/orch.error.log, first CHECK THE LAST UPDATE DATE OF THIS LOG. DO NOT REFILE issues if this log is stale.
- **Before filing about routing, performance, or config: `rg <term> src/` to verify no existing mechanism already addresses it.**

- Maximum 2-3 issues. Only for operational problems found during this review.
- The `agent-debugger` job files the root cause of single failures every day, and the `self-review` job files the week's failure patterns. Do not file either kind here. The one exception is a single failure that is older than 24 hours and that no open issue covers, which the debugger missed. A weekly pattern stays with `self-review`, also when it did not file it. File what neither of them looks at: a task stuck with no failure, a broken workflow, a prompt that misleads agents. The post can still describe everything.
- Focus on ROOT CAUSES, not symptoms
- Do NOT create feature/improvement issues — that's the development job's responsibility.

Commit the summary post. Do not push: orch pushes the branch and opens the PR.
