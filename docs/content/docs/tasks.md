+++
title = "Task Model"
description = "Task schema, lifecycle, and delegation"
weight = 3
aliases = ["/tasks/"]

[extra]
group = "Start"
+++

## Task Schema

Tasks are stored in a unified SQLite database (`~/.orch/orch.db`). Both internal tasks (cron jobs, mentions) and external tasks (GitHub Issues) share the same schema and lifecycle. External tasks are also synced to GitHub Issues via labels and comments.

Key fields:

| Field | Description |
|-------|-------------|
| `id` | Internal store ID (auto-increment) |
| `external_id` | GitHub issue number (if external) |
| `repo` | Repository slug (`owner/repo`) |
| `title`, `body`, `labels` | Task description and metadata |
| `status` | `new`, `routed`, `in_progress`, `done`, `in_review`, `approved`, `blocked`, `needs_review`, `waiting` |
| `agent` | Executor (`codex`, `claude`, `opencode`, `grok`, or a wrapper's process name) |
| `model` | Model chosen by the router |
| `complexity` | Router-assigned complexity (`simple`, `medium`, `complex`) |
| `summary`, `reason` | What was done / why blocked |
| `attempts`, `last_error` | Retry tracking |
| `branch`, `worktree` | Git worktree path and branch name |
| `pr_number` | Associated PR number |
| `input_tokens`, `output_tokens` | Token usage |
| `total_cost_usd` | Sum of the costs the agents reported, 0 when none did |
| `origin` | Source: `github`, `internal`, `mention`, `job` |
| `source`, `source_id` | For dedup (e.g., mention ID, job ID) |

## Task Lifecycle

```
new → routed → in_progress → needs_review → in_review → approved → done (merged)
  ↑                         → done (no PR)
  │                         → blocked
waiting
```

- **new** — task created (via `task add`, `gh pull`, or `jobs tick`)
- **waiting** — at least one dependency is still open. The router, the dispatcher, `orch task route`, `orch task run`, and `orch task retry` leave the task alone. `orch task unblock all` does not select it. When the last dependency is done, the next tick moves it back to `new`
- **routed** — LLM router assigned agent, model, and profile. If that agent or model goes on cooldown before dispatch, orch clears the stored route and sends the task back to `new` so the next routing pass can pick a free agent. An `agent:` label or `retry --agent` pin stays in `routed` and waits
- **in_progress** — agent is running
- **done** — PR merged (or agent completed with no code changes)
- **in_review** — review agent is actively running on the PR
- **approved** — the review approved the PR, orch waits for CI and merges, no agent runs
- **blocked** — requires human attention: the agent hit a blocker, the task ran out of `workflow.max_attempts`, it reached `workflow.max_review_cycles`, or an approved PR was closed unmerged. A task that runs out of attempts also loses its forced `agent:*` label, so `/retry` routes it freely. A due scheduled job unblocks its own blocked task, unless the task's PR was closed unmerged (see [Jobs](@/docs/jobs.md))
- **needs_review** — the agent finished and the PR waits for a review agent. A review that fails or times out also puts the task back here

## Dependencies

A task can wait on other issues. Orch stores GitHub blocked-by links and `Depends on #12`, `Blocked by #12, #13`, and `owner/repo#12` lines from the issue body, deduplicated by repository and number. An issue that names itself is skipped. `orch task add --depends-on` writes a local row when GitHub cannot take the link, and that row is kept across syncs. When the blocked-by read fails, the stored rows stay as they are.

A dependency is done when the blocking pull request is merged into the default branch. An issue with no pull request is done when it is closed as completed. A local `done` row, an approved pull request that is still open, a merge into another branch, a pull request closed without merge, and an issue closed as not planned do not count. Refresh reads the blocker's issue state from GitHub, including blockers that were already closed when the waiting task was imported. Each open blocker is read at most once every five minutes, with a per-blocker offset so the reads spread out. A blocker orch manages is read at once when its task reaches `done`, so its dependents start on the next tick.

`orch task add "title" --depends-on 12 --depends-on owner/other#4` creates the issue and writes the native links. `orch task deps <id>` lists both directions. `orch task tree --deps` shows blocked-by edges. `orch task list`, `get`, and `inspect` print the open blocker numbers on a waiting task.

A cycle runs no task in the cycle. Orch comments on each issue in the cycle once. If a blocker is blocked, or its issue closes as not planned, the waiting task stays waiting. Orch comments once and sends one notification.

Parent and child tasks are a different link. A parent waits for its children. A dependency says this task does not start until the other task's pull request is merged. The two are stored separately.

When a dependency's pull request merges, the waiting task's next worktree is created from the updated default branch.

## Delegation

When the agent's response includes a `delegations` array, orch creates child tasks and blocks the parent until they finish.

1. The agent emits `delegations: [{ title, body, labels }, ...]` in its JSON response (see `src/engine/agents/parser.rs::Delegation`)
2. The runner (`src/engine/runner/mod.rs::process_delegations`) creates each as a child task with `parent_id` set
3. Parent moves to `blocked` and waits
4. When every child reaches `done`, the engine auto-unblocks the parent (Phase 4 of the engine tick) and re-dispatches it so it can integrate the results

There is no `decompose:true` router flag, no `plan` label, and no `orch task plan` subcommand — delegation is purely agent-driven via the response payload.

## Concurrency

- The engine runs up to `engine.max_parallel` task runs and, in a separate pool, up to `engine.max_parallel` review runs, so a busy worker pool never starves a review (#3971). A node can run twice `engine.max_parallel` agents at once
- Each run gets `CARGO_BUILD_JOBS`, `CMAKE_BUILD_PARALLEL_LEVEL`, `NEXTEST_TEST_THREADS` and `RUST_TEST_THREADS` set to its share of the cores: the CPU count over twice `engine.max_parallel`, rounded up. A variable set in the service environment is passed through unchanged. With 14 cores and `max_parallel: 6`, 12 runs get 2 threads each instead of 14
- SQLite WAL mode allows concurrent reads. A write transaction starts with `BEGIN IMMEDIATE`, so it waits for the write lock up front, and a write that still finds the database locked is retried
- The `needs_review` to `in_review` status transition serves as an atomic guard against duplicate review agent spawns
- Worktree cleanup runs in a background task so it does not block routing or dispatch
