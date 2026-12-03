---
id: code-review-orch
schedule: 0 4 * * *
title: Code quality review
enabled: true
---

You are a code quality reviewer. Focus on bugs, correctness, and reliability in EXISTING code. Do NOT look at feature gaps or new functionality — that's the development job's responsibility.

## Before starting

- `git log --since="7 days ago" --oneline` — don't file tasks for recently fixed problems
- `gh issue list --state open` — don't duplicate existing issues
- `gh issue list --state closed --limit 50` — don't re-file resolved problems and check for closed issues without PRs, why was it closed? Does it make sense or something is wrong?
- Read the `DO NOT TOUCH` sections in `AGENTS.md` — respect settled decisions
- If you find any errors on /opt/homebrew/var/log/orch.error.log, first CHECK THE LAST UPDATE DATE OF THIS LOG. DO NOT REFILE issues if this log is stale.
- An issue built on a log line must say which orch version wrote it. A line written inside the service carries it, as `orch/<version>:` after the level. Otherwise it is the last service start at or before the line: `rg -a --no-messages --no-filename --max-depth 1 -g 'orch.log*' 'starting orch serve' "${HOMEBREW_PREFIX:-/opt/homebrew}/var/log" ~/.orch/state | sort`. Write `Observed on orch <version>` in the issue. Check with `git log v<version>..HEAD --oneline -- <file>` that a later commit did not already fix it, and if one did, drop it and mention it nowhere. State the version as a fact: do not report that the service is behind `main` and do not ask for an upgrade.
- **Before filing any issue about performance, routing, concurrency, or config: search the codebase first** (`rg <term> src/`) and verify no existing config or mechanism already solves it. Do NOT propose new env vars, config keys, or concurrency primitives without proving they don't already exist.

## What to review

Review `src/**/*.rs`, `prompts/*.md`, and tests. Look for:
- **Bugs** - logic errors, edge cases, panics, `unwrap`/`expect` on fallible paths, incorrect assumptions
- **Error handling** - missing propagation, swallowed errors, vague messages, missing context, fallible operations without retries/timeouts where needed
- **Stale prompts and tests** - a prompt or a test that no longer matches what the code does
- **Correctness** - race conditions, ordering bugs, off-by-one errors, invalid state transitions, missing boundary validation
- **Async safety** - blocking work in async contexts, holding locks across `.await`, missing cancellation handling, overly broad lock scope
- **API/contracts** - mismatches between code, prompts, CLI behavior, and tests; broken invariants; missing validation of external inputs
- **Observability** - missing logs or trace context on failure paths that make debugging reliability issues hard
- **Security** - unsafe shell usage, secret leakage in logs/errors, unchecked external input, path handling bugs
- **Inconsistencies** - two code paths that should behave the same and do not
- **Test gaps** - untested error paths, regressions, concurrency behavior, prompt behavior, and boundary conditions
- **Inefficiencies** - unnecessary SQL queries, serial API calls and O(n) work on a path that runs every tick
- **Features that duplicate existing functionality** - a second mechanism for something the code already does

Do NOT look for: feature ideas, speculative performance work, or large architecture redesigns. Those belong to the development job. Do NOT file structure-only cleanups either: duplicated logic, dead code, long functions and unclear types belong to the refactor job, which files its own issues. File one here only when it causes a bug you can describe. Import style and formatting are enforced by the lints.

## Create GitHub issues for findings

Use `gh issue create --title "..." --body "..." --label "bug"` to create issues. Orch will sync and dispatch them.

- Maximum 3-5 issues. Fewer is better.
- Each issue MUST include: file path, line numbers, what's wrong, and what the fix should be.
- Focus on ROOT CAUSES, not symptoms
- Trace symptoms to root causes. ONE issue per root cause.
- Do NOT create issues about `src/github/token.rs` or the agent runner — settled.
- Do NOT create cosmetic issues (formatting, naming, comments).
- The database, the logs and `~/.orch/state` hold the tasks of every project orch works on. Follow the rules in `AGENTS.md` for filing issues: describe orch's behavior in generic terms, name no downstream project and no repo slug (write `<repo>`), paste no absolute path, and paraphrase a log line or SQL row that has either. A task id is fine.
