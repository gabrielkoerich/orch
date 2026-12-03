+++
title = "Routing"
description = "How orch picks an agent for each task"
weight = 10
aliases = ["/routing/"]

[extra]
group = "Concepts"
+++

Orch uses an LLM-as-classifier to route each task to the best agent. This is a non-agentic call (`--print`) — fast and cheap, no tool access needed.

## How It Works

1. The Rust router (`src/engine/router/`) sends the task title, body, and labels to a lightweight LLM (default: `claude --model haiku --print`).
2. The router LLM returns JSON:
   ```json
   {
     "executor": "claude",
     "complexity": "medium",
     "reason": "why this agent/model",
     "profile": {
       "role": "DeFi Protocol Engineer",
       "tools": ["Bash", "Edit", "Read"],
       "constraints": ["audit with sealevel attacks"]
     }
   }
   ```
3. Sanity checks run -- e.g. warns if a backend task gets routed to claude, or a docs task to codex. If the router fails repeatedly (configurable via `max_route_attempts`, default 3), it falls back to round-robin.
4. If the router fails, it falls back to `config.yml`'s `router.fallback_executor` (default: `codex`).

## Config

```yaml
router:
  mode: "llm"               # "llm" | "round_robin" | "local" | "profile", default round_robin
  agent: "claude"           # which LLM does the routing
  model: "haiku"            # fast/cheap model for classification
  timeout_seconds: 45       # values over 45 are lowered to 45
  max_route_attempts: 3     # LLM failures before falling back to round-robin
  max_tasks_per_tick: 1     # routing concurrency cap
  weighted_round_robin: false
  fallback_executor: "codex"
  allowed_tools:            # default tool allowlist
    - yq
    - jq
    - bash
```

To exclude an agent from routing entirely, remove it from the `agents:` discovery list (the router only considers installed, listed agents) — there is no separate `disabled_agents` knob.

## Available Executors

| Executor | Best for |
|----------|----------|
| `codex` | Coding, repo changes, automation, tooling |
| `claude` | Analysis, synthesis, planning, writing |
| `opencode` | Lightweight coding and quick iterations |
| `grok` | Coding agent (Grok CLI) |

Agents are auto-discovered from PATH. The router only picks from installed agents. A `grok` task also needs a `grok` model in the matching `model_map` tier. Take the id from `grok models`.

### Wrappers

A wrapper is a script that runs an agent CLI against another provider, for example Claude Code with `ANTHROPIC_BASE_URL` set. orch's code names no wrapper. List one in `agents:` as `runner:process`:

```yaml
agents:
  - claude
  - claude:kimi      # the `kimi` script, driven as Claude Code

model_map:
  simple:
    claude: sonnet
    kimi: sonnet     # the key is the process name
```

Outside the `agents:` list the agent's name is the process: in `model_map`, in an `agent:kimi` label, in cooldowns and in the task's agent. The rejected alternative was to nest wrappers under their runner in `model_map`, which would change the shape of every existing config.

| Entry | What runs |
|-------|-----------|
| `claude` | The `claude` binary |
| `claude:kimi` | The `kimi` binary with Claude Code's flags, sessions and tool allowlist. The only login variable orch knows for it is `KIMI_API_KEY`, see below |
| `kimi` (a bare unknown name) | The `kimi` binary with Claude Code's flags and a warning in the log, with no sessions and no tool allowlist |

Only `claude` can be wrapped today. The codex, opencode and grok runners have their binary name fixed.

A name is one word of letters, digits, `.`, `_` and `-`, because it goes into a shell command as written. orch skips an entry it cannot route to and logs the reason each time the router loads its config, which is at service start, on a config change, and in CLI commands that build a router: `codex:mine` (not wrappable), `claude:codex` (a CLI orch knows, list it as `codex`), `claude:~/bin/kimi` (a path). A name listed twice counts once.

The control chat removes every secret from the agent's environment but the agent's own login. For a wrapper that login is the variable named after its process, in capitals with `_API_KEY`: `claude:kimi` keeps `KIMI_API_KEY`. A wrapper that reads its key under another name must set it inside the script.

Some models behind a Claude Code wrapper end their stream with no `result` line. orch already recovers most of those runs for every agent: it takes the JSON answer from the last assistant message, or reads plain text that clearly says the work is done. What is left is a stream whose last text is vague. For Claude that usually means the run was killed, so orch reports it as interrupted and retries. List an agent under `workflow.done_without_result` and orch reads that last case as a finished run too, with the last assistant text as the summary. The worktree check that follows every run still routes the task again when nothing changed.

```yaml
workflow:
  done_without_result:
    - kimi
```

The rejected alternative was to treat every stream with no `result` line as done, which would mark a killed Claude run as finished.

## Complexity-Based Model Selection

The router assigns a `complexity` level (`simple`, `medium`, `complex`) which maps to agent-specific models:

```yaml
model_map:
  simple:
    claude: "haiku"
    codex: "gpt-5.1-codex-mini"
  medium:
    claude: "sonnet"
    codex: "gpt-5.2"
  complex:
    claude: "opus"
    codex: "gpt-5.3-codex"
  review:
    claude: "sonnet"
    codex: "gpt-5.2"
```

The routing prompt is in `prompts/route.md`. The router only classifies — it never touches code or files.

When a task's stored model is no longer in its agent's model pools, orch replaces it with the agent's model for the task's complexity and records the reason in `last_error`.

## Named Profiles

`router.mode: profile` picks the agent, model and reasoning effort from a named entry in a top-level `profiles:` map, the way `model_map` maps complexity tiers. Two profiles can use the same CLI with different models or effort:

```yaml
router:
  mode: profile
profiles:
  designer:
    agent: codex
    model: gpt-5.3-codex
    effort: high
  implementer:
    agent: codex
    model: gpt-5.2
    effort: medium
```

Label an issue `profile:designer` or `profile:implementer`. Profile names are case-sensitive and `agent:` keeps its executor meaning. Other router modes ignore `profile:` labels.

- A task without a `profile:` label routes as in `round_robin` mode.
- More than one profile label, an unknown name, a malformed `profiles:` map, an empty model or effort, an agent missing from `agents:`, or a CLI that is not installed is a routing error. The task stays `new` and is retried on the next tick.
- The dependency hold runs first, so a task blocked by an open issue waits before any profile is read.
- The effort reaches the CLI as `-c model_reasoning_effort=...` for Codex, `--effort` for Claude and `--variant` for OpenCode (it takes precedence over a `provider/model@variant` suffix). Other agents accept profiles without `effort`. The CLI itself checks that it supports the model and effort.
- The task then goes through the normal route, dispatch and review flow. The choice is stored with the route and survives a restart. If the profile's agent or model is in cooldown, the task routes as in `round_robin` mode. After failover changes the agent or model, the stored failover choice wins and the profile's effort is dropped. Reviews use the usual review agent selection.

A profile changes only the agent, model and effort; it adds no role prompt, so the issue body carries the role. For a design then implementation handoff, open two issues and mark the implementation issue as blocked by the design issue.

## Pre-emptive Routability

The router performs a pre-emptive routability check before attempting to invoke agents or the router LLM. This does two things:

- It excludes agents that are currently in cooldown or have been marked degraded by the health check (rate-limit signals). These checks are authoritative — if an agent is degraded, it will be skipped regardless of weight.
- When `router.weighted_round_robin` is enabled, an additional weight-based threshold is applied after the degraded check. Agents whose routing weight has decayed below this threshold are skipped proactively to avoid sending work to recently rate-limited agents. This weight-based exclusion only layers on top of existing cooldown/degraded logic and does not replace it.

The threshold is fixed at `0.3`. No config key changes it.

## Cooldown after routing

Routing and dispatch run on different ticks. If the stored agent or model goes on cooldown in between, dispatch clears that route and sends the task back to `new`. The next routing pass calls `available_agents_for_complexity()` and picks from agents that are free. An `agent:` label or `retry --agent` pin stays in `routed` and waits for that agent. There is no per-task timer: the cooldown store is the only source of truth. When every agent is cooled, `AllAgentsCooledError` keeps the task in `new` and retries on the next tick.
