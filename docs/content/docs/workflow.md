+++
title = "Workflow"
description = "How orch runs tasks end-to-end"
weight = 2
aliases = ["/workflow/"]

[extra]
group = "Start"
+++

How orch runs tasks end-to-end.

## Full Development Cycle

```
Issue → Branch + Worktree → Agent works → Push → PR → Review Agent → Merge → Cleanup
```

1. **Issue** — created via `orch task add` or a scheduled job (`orch job tick`). An issue that is blocked by another issue stays `waiting` until that pull request is merged into the default branch
2. **Branch + Worktree** — engine creates via `gh issue develop` + `git worktree add`
3. **Agent works** — runs inside worktree, edits files, commits changes
4. **Push** — engine pushes the branch after agent finishes
5. **PR** — engine creates PR and links it to the issue
6. **Review:** a different agent reviews the PR when one is available, the authoring agent reviews otherwise (approve / request changes)
7. **Fix + Reply** — fix review findings, commit fixes (engine pushes)
8. **Merge** — an approving review moves the task to `approved`. The engine waits for CI and merges the PR with no agent running. A CI bootstrap task stays `approved` after merge until its checks pass on the default branch and orch creates a ruleset that requires them. Failed or missing default-branch checks get a comment. Repeated failures route the task back or block it. If GitHub refuses the ruleset, orch comments and leaves the issue open so later tasks stay waiting until branch protection is on
9. **Cleanup** — engine detects merged PR, removes worktree + local branch. Blocked tasks with an open PR keep their remote branch. Stale worktree metadata is auto-pruned during sync.

## Mention-Driven Tasks

When someone comments `@orch ...` (or legacy `@orchestrator ...`) on a GitHub issue/PR, the GitHub mentions listener can create a task like:

```
Respond to @orch mention in #<N>
```

Expected outcome:

- Read the mention body + any referenced issues/PRs
- Reply back on the *target* issue with a concise status update and clear next steps
- Avoid including `@orch` in automated replies or agent summaries (use `orch` without the `@`) to prevent mention-task feedback loops
- If no code/docs changes are required, the task can be completed without opening a PR

## Task Lifecycle

```
new → routed → in_progress → needs_review → in_review → approved → done (merged)
                            → done (no PR)
                            → blocked
```

- **new**: task created (via `orch task add` or a scheduled job)
- **routed**: LLM router assigned agent, model, and profile
- **in_progress**: agent is running
- **needs_review**: PR exists and is queued for review
- **in_review**: review agent is actively running on the PR
- **approved**: the review approved the PR, orch waits for CI and merges, no agent runs
- **done**: PR merged (or agent completed with no code changes)
- **blocked**: needs a person (max attempts, max review cycles, an approved PR closed unmerged), or a parent waiting on child tasks

## Engine Tick

The Rust engine ticks every `engine.tick_interval` seconds (default 10s). Each tick runs sequential phases:

1. **Poll sessions** — checks tmux for finished agent sessions, collects results
2. **Recover stuck tasks** — resets `in_progress` tasks with no tmux session after `engine.no_session_stuck_timeout` (10 min) to `new`, and `in_review` tasks with no review session after `engine.in_review_no_session_stuck_timeout` to `needs_review`. This is the only periodic path that resets an orphaned review. An `approved` task is never reset
3. **Route** — assigns agent, model, and profile to `new` tasks (round-robin by default, LLM router with `router.mode: llm`)
4. **Dispatch** — launches routed tasks in tmux sessions inside worktrees; breaks the loop early if work is already merged
5. **Unblock** — if all children of a blocked parent are `done`, resets parent to `new`
6. **Jobs** — runs due scheduled jobs (cron, per-project)

A separate **sync tick** (~45s) handles less-frequent operations. With the GitHub App and `relay.url` set, orch acts on the item each relay event names, and the sync runs every `engine.reconcile_interval` (600s) while the relay is connected (see [GitHub App](@/docs/github-app.md#events)):

1. **Cleanup** — removes worktrees for done tasks (runs in background), deletes orphaned remote branches, auto-prunes stale worktree metadata, pulls main once per cycle; remote branch is kept when a blocked task has an open PR
2. **Merged PR detection** — marks tasks done when their PRs are merged, and merges `approved` PRs once CI passes
3. **Mention scanning** — detects `@orch` (and legacy `@orchestrator`) mentions in issue comments
4. **PR review processing** — re-routes tasks when reviews request changes (not child task creation), resets `ci_merge_failures` counter on re-route
5. **Owner commands** — scans for `/slash` commands in issue comments

The review agent does not wait for a tick. A subscriber starts it when a task enters `needs_review`, once CI has run on the PR head. Running checks hold the review, red CI routes the task back to its agent once per head SHA, and with no CI, or no started check after 15 minutes, the review starts at once. In a shipcheck repository with no started check, orch runs `shipcheck run` first and the review starts when it ends.

### Channels & Live Sessions

The engine supports bidirectional channels (Telegram, Discord, Slack, GitHub, tmux). Incoming messages are routed to tmux sessions or turned into internal tasks. The capture service polls tmux panes and broadcasts diffs to all connected channel threads with per-channel rate limiting and message-splitting to satisfy platform limits.

## Worktrees

The engine creates worktrees before launching agents. Agents do NOT create worktrees themselves.

**Worktree path:** `~/.orch/worktrees/<owner>.<repo>/<branch>/`

**Steps:**
1. `gh issue develop <issue> --base main --name <branch>` — registers branch with GitHub
2. `git branch <branch> main` — creates branch from main
3. `git worktree add ~/.orch/worktrees/<owner>.<repo>/<branch> <branch>` — creates worktree
4. Agent runs inside the worktree directory (`PROJECT_DIR` is set to worktree)

**After agent finishes:**
- Engine pushes the branch (`git push -u origin <branch>`) if there are unpushed commits
- Engine creates the PR and links it to the issue
- Engine checks CI status and triggers the review agent
- Agents should NOT push, create PRs, or call GitHub write APIs — the engine handles all git operations beyond committing

## State cleanup

Each task has a folder `~/.orch/state/<owner>/<repo>/tasks/<id>/`, and its review has `<id>-review/`. They hold the prompts, the agent command, the output and the result of every attempt. Once a day the sync pass on each machine removes:

- the folders of a task done for more than 30 days. The database cleared the stored output of its runs at the same age
- a folder whose task is not in the database, after 30 days with no change
- every folder of a project that is not in the config, after 30 days with no change

A folder of a task in any other status stays, whatever its age. A folder with a live agent session, or with a change in the last 6 hours, also stays. The pass never removes a worktree or a branch. `orch service prune --dry-run` lists what the pass would remove with sizes, and `orch service prune` removes it.

At service start, before the cluster and the engine start, orch runs `VACUUM` on `orch.db` when free pages are more than half of the file and more than 500 MB. It skips with a warning when the disk has less free space than twice the live data plus 512 MB, because in WAL mode the copy goes to a temp file and to the WAL. The `VACUUM` is local to each machine and writes nothing to the Raft log. `auto_vacuum` stays off.

## Agent Invocation

The Rust runner spawns the agent inside a tmux session:

```bash
claude -p \
  --model <model> \
  --permission-mode bypassPermissions \   # autonomous (default); acceptEdits in supervised mode
  --allowedTools "Write" \
  --disallowedTools "Bash(rm *)" \
  --output-format json \
  --append-system-prompt-file <system_prompt_file> \
  <agent_message>
```

## Agent Output

```json
{
  "status": "done|in_progress|blocked|needs_review",
  "summary": "what was done",
  "reason": "why blocked/needs_review (empty if done)",
  "accomplished": ["list of completed items"],
  "remaining": ["list of remaining items"],
  "blockers": ["list of blockers"],
  "files_changed": ["list of modified files"],
  "needs_help": false,
  "delegations": [{"title": "...", "body": "...", "labels": [], "suggested_agent": "codex"}]
}
```

## Review Agent

After agent completion, if a PR is open and `enable_review_agent` is true:

1. Status transitions to `needs_review`, then `in_review` (this transition is the atomic guard)
2. Reviewer selected via round-robin, excluding the task executor and all prior review agents for this task
3. PR diff fetched via `gh pr diff`
4. Review agent evaluates and posts a comment with `## Automated Review — Approve/Changes Requested` header. The run is limited to `workflow.review_timeout_seconds` (default 900)
5. orch sets the `orch/review` gate on the PR head and, on approve, moves the task to `approved`

See the [Review Agent](@/docs/review-agent.md) page for full details.

## Stuck Task Recovery

The engine detects stuck tasks:

1. **Live session past its limit** — see the note below
2. **No tmux session found** — task `in_progress` with no live session and age >10 min → reset to `new`
3. **Review session gone** — task `in_review` with no review session after `engine.in_review_no_session_stuck_timeout` → reset to `needs_review`. orch keeps this limit above the review timeout plus 120 seconds, so a finished review still on its way is not dropped. On startup, every `in_review` task with no review session goes back to `needs_review` at once
4. **Max attempts exceeded** — see [Max Attempts](#max-attempts)

An `in_progress` task with a live session is reset after `engine.stuck_timeout` or after its run timeout plus 5 minutes, whichever is longer, counted from when it entered `in_progress`. The run timeout is `workflow.timeout_seconds`, raised by `workflow.timeout_by_complexity` for medium and complex tasks. orch kills the session before the reset, so the next dispatch can start.

## Max Attempts

Default: 5 attempts per task (`workflow.max_attempts`). After max attempts, the task goes to `blocked` and the forced `agent:*` label is removed, so `/retry` routes it freely.
