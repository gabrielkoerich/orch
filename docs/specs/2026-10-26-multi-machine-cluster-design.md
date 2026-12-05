# Multi-machine cluster design

- Date: 2026-10-26
- Status: Proposed
- Issues: #3727 (cluster), #3728 (decisions), #3729 (single-instance guards)

## What this is

Orch on one or more machines, as one cluster. Every machine runs the same binary. One node is the leader and makes every decision: routing, claims, recovery, review and merge, jobs, and the GitHub poll. Every node that has a project checked out can run its agents. When the leader goes offline, another node takes over with no manual step. One machine stays the default and behaves like orch today.

## Problem

Orch assumes one instance per machine and per repo. Two instances on the same project race on almost every transition, because each treats its own SQLite store as the truth and never reads the other's changes. Ingest copies a status label only the first time it sees an issue (`src/engine/sync/mod.rs:1090`).

| Race | Where | Result |
|---|---|---|
| Both dispatch one task | `tick_route_tasks` in `src/engine/tick/mod.rs` and `dispatch_tasks_for_repo` in `src/engine/tick/dispatch.rs` | Two agents on one issue |
| Same branch pushed from both | `branch_name` in `src/engine/git/worktree.rs`, `push_branch` in `src/engine/git/git_ops/push.rs` | Each machine overwrites the other's commits |
| One machine resets the other's running task | `tick_recover_stuck_tasks` in `src/engine/tick/recovery.rs`, recovery in `sync_tick` in `src/engine/sync/mod.rs` | Recovery checks local tmux only |
| Shutdown resets the other's tasks | graceful shutdown in `serve` in `src/engine/service/serve.rs` | A restart moves labels of tasks another machine runs |
| Merge and re-route at once | `auto_merge_pr` in `src/engine/review/auto_merge/mod.rs`, `merge_pr` in `src/github/http/pulls.rs` | Agent dispatched to a merged branch, or a merge of a head just force-pushed |
| Duplicate reviews | `spawn` in `src/engine/subscribers/review/mod.rs` | The guard is in-process only |
| Duplicate job issues | `execute_job` in `src/engine/tasks/jobs/mod.rs` | Each machine creates the issue |
| Split counters | `max_attempts`, `review_cycles`, cooldowns | Each machine enforces its own limit |
| `internal:N` collisions | ids are SQLite row ids | Two sets of internal tasks with the same ids |

The only single-instance guard today is `kill_other_orch_serve_processes` (`src/sys/home.rs:153`), which works on one machine only.

## Why three votes

Two nodes have no majority. If the link between them drops, each side sees the other as dead and takes the work. Consensus needs `N/2+1` votes, so failover needs a third vote: a full node, a witness that runs no agents, or an external compare-and-swap service.

## Decision

Embedded Raft ([openraft](https://github.com/databendlabs/openraft) 0.9) between orch nodes. Only coordination state goes through the Raft log. The leader decides and every node runs agents. The third vote is an always-on node, either a full voter or a witness.

| Question from #3728 | Answer |
|---|---|
| Where the third vote lives | An always-on node as a voter. A witness voter runs orch with no agents. No external service |
| One cluster or one per project | One cluster for every project. Orch already runs one daemon over a single shared database (`open_shared_store` in `src/engine/service/startup.rs:56`) |
| Timeouts | Heartbeat 250 ms, election timeout 1 to 2 s, task lease about 90 s renewed every 30 s. All configurable |
| Network listener | Off by default. With a `cluster` section it binds only to the node's Tailscale address, and every request carries a cluster secret. Nodes find each other through `tailscale status`. "No external endpoints" changes to allow this one opt-in listener |

## Options considered

| Leader election | Third vote | Why not chosen |
|---|---|---|
| NATS JetStream lease (KV compare-and-swap) | the NATS server | One more service to run, and one server is a single point of failure. State still needs a separate replica |
| Object storage lease (`If-Match` on the etag) | the bucket | Cloud credentials on every node. State still needs a separate replica and a reconcile step on promotion |
| GitHub ref lease | GitHub | Ties cluster health to GitHub uptime and the rate limit, every renewal is an API write, and a ref under `refs/heads/` fires push events |

| State | Why not chosen |
|---|---|
| Replicate all of SQLite (rqlite, dqlite, hiqlite) | Copies every table, including the heavy ones, and replicating SQL statements breaks on `now()` and random values |
| Leader SQLite plus a streamed replica | A replica can lag, and the reconcile step on promotion is where the bugs would be |
| CRDT SQLite (Corrosion, cr-sqlite) | Last-write-wins cannot give one node exclusive ownership of a task |
| GitHub labels as the truth | No compare-and-swap, rate limits, and slow reads |

| Transport | Why not chosen |
|---|---|
| iroh | New dependency, and its public relays are run by a third party unless self-hosted |
| tailscale-rs | Pre-alpha |

Also rejected: two peers with no third vote (split brain), a shared SQLite file on a network filesystem (unsafe locking), a fixed leader with no failover, and sharding by host label (no failover, no shared view).

## Source of truth

SQLite is already authoritative for task status. `TaskManager::update_task_status` writes the store first and mirrors the `status:*` label as best effort (`src/engine/tasks.rs:488`). GitHub is the source for what happens on GitHub: new issues, title and body edits, comments and mentions, PR state, reviews and CI.

The cluster keeps that model and replaces the local store with a replicated one for coordination state. GitHub stays an input for those events and an output the leader writes to in the background. Orch never reads its own decisions back from GitHub.

## What goes through Raft

Orch writes tens of rows a minute and nothing per agent output line. The heavy payloads are `task_runs` (prompts and stdout) and `upsert_external`, which rewrites every open issue on each sync. Those stay local.

| Replicated | Local to each node |
|---|---|
| `tasks`: status, routing, counters (`attempts`, `review_cycles` and the rest), `block_reason`, `pr_number`, `parent_id`, and new `owner_node`, `lease_until`, `term` | `task_runs`, `task_metrics`, `rate_limits`, `control_messages`, `metrics:*` keys |
| `task_dependencies`, `job_state`, `channel_subscriptions` | `tasks.worktree`, token and cost columns |
| `kv` coordination keys: cooldowns and failure counts, approved SHAs, `ci_pending_since`, `github:rate_limited_until`, ingest cursors, `control:*` | tmux sessions, worktrees, `output.json`, `orch.log` |
| Node registry, progress records, GitHub outbox, and an internal id counter | `task_activity`, written by each node when it applies a status change |

Issue title and body are replicated so a worker never calls GitHub to start a task. They are written only when they change, and only while the task is active. When a task reaches `done`, the replicated row shrinks to a tombstone: id, `external_id`, repo, origin, title, status, `pr_number`, `parent_id` and the timestamps. The full row with its body stays in the local database of each node that had it. The tombstone keeps `done` terminal and resolves dependencies on that task.

Measured on the current single-machine database: `orch.db` is 4.0 GB. 16 tasks are active, with about 60 KB of title and body. 6,333 tasks are done, with 29 MB of title and body. Non-metric kv rows total 194 KB. Without tombstones, a snapshot of today's database is 11.5 MB, mostly `agent_profile` and `route_reason` on done tasks. With tombstones it is about 2 MB, so a new node catches up from one snapshot in a few seconds.

The in-memory guards (the `dispatching` map in `src/engine/tasks/dispatch_guard.rs`, the cooldown map in `src/cooldown/mod.rs`) stay on the leader. They only guard decisions, and a new leader rebuilds them from the replicated state.

## How it fits the store

`TaskStore` is the only write path: "All task state, metrics, KV, and rate limits flow through this module" (`src/store/mod.rs:9`). Raw SQL outside it is in tests only. The engine call sites stay as they are. The write methods for the replicated tables propose a Raft command, and apply runs that command against SQLite on every node, so reads stay local.

- Commands mirror the store methods. `update_status_if` (`src/store/tasks/mod.rs:855`) and `kv_insert_if_absent` (`src/store/kv.rs:60`) are already compare-and-swap, and as Raft commands they hold across machines.
- Apply is deterministic: the proposer stamps the time, and ids are allocated inside apply.
- A snapshot is the replicated rows serialized as JSON. Install deletes and inserts those rows in one transaction and never touches local columns or tables. This is the approach in `../agents-coordination` (`src/store.rs`). It works because the replicated state is under 1 MB. Rejected: copying the SQLite file and swapping it in, which would overwrite local tables.
- The Raft log and vote live in their own file, `~/.orch/raft.db`, so orch's migrations never touch them.
- With one node, a write commits locally, so a single-machine install pays no network cost.

The CLI opens the database directly (`src/cli/mod.rs:766`, `:772`, about 33 write sites). Those writes move to the local daemon over the existing localhost websocket, so they also go through Raft.

## Leader and workers

Only the Raft leader runs the decide phases of the tick and sync loops. One node polls GitHub for the whole cluster.

Each node watches the replicated state for tasks assigned to it, runs them in tmux, renews a lease, and reports completion as a Raft command. The log carries the messages, so there is no separate leader to worker protocol. Review runs are assigned to workers like any agent run.

Fencing:

- Every assignment carries the leader's term, and workers reject an older term.
- Before a GitHub side effect, the leader confirms it still has a majority (`ensure_linearizable`).
- Merges send the head SHA (#3729).

GitHub writes go through an outbox in the Raft state. The leader records a label, comment or merge as pending, runs it, and marks it done. A new leader retries what is pending, so every outbox operation must be idempotent. The rate limit state is shared, so a 429 pauses every node.

The outbox is built in `src/backends/outbox/`:

| Piece | How |
|---|---|
| Row | A replicated kv row `outbox:<nanos>-<id>` holding `{repo, op}`. The proposer makes the key, so apply stays deterministic. A sent row is deleted, so the snapshot holds only pending rows. No migration |
| Ops | `status`, `add_labels`, `remove_label`, `comment`, `merge` |
| Live write | `outbox::wrap` wraps the engine's `ExternalBackend` when a node is attached. On the leader: claim the key in memory, record the row (5 s timeout, a leader with no majority never commits), `ensure_majority` (`ensure_linearizable`, 5 s timeout), send, delete. On failure it returns `outbox::Fenced` and the row stays |
| Follower | Records the row, forwarded to the leader, and returns. A merge, or a row no leader committed within 5 s, returns `Fenced` |
| Retry | `retry_pending` once per sync pass on the leader, before the per-project syncs, so a retried merge never runs next to `auto_merge_pr`. It skips keys this process holds, sends the newest status per issue and drops older ones, and drops a failed retry with a warning. `auto_merge_pr` takes "already merged" as success |
| Newer status | Recording a status deletes the older pending status rows for the same issue, so a retry never sends a label older than one already sent |
| Comment | The body is redacted, then ends with `<!-- orch-outbox:<id> -->`. A retry lists every comment on the issue, from any author, and skips a posted one |
| Merge | `outbox::merge` in `auto_merge_pr` and the CI recovery merge. It carries the head SHA, so GitHub refuses a stale head. A `Fenced` merge leaves the task approved |
| Fence only | `create_task`, `create_sub_task`, `add_dependency`, reactions, `ensure_status_label`, project board writes. Checked on the leader, sent directly on a follower that knows a leader, refused on a node that knows none |
| One machine | No node, so `wrap` returns the backend itself and `outbox::merge` calls `merge_pr` |

Rejected:

- Retrying from the engine's in-memory state. A new leader does not have it.
- Reading back from GitHub to find what was written. It costs rate limit and has no compare-and-swap. A comment lists the issue's comments on a retry only.
- Keeping a failed write for another retry. A status label could then land after a newer one the engine sent.

Costs:

- Each label change or comment on the leader adds two Raft commits and one heartbeat round.
- A leader that lost the majority waits up to 10 s per write before it gives up.
- Pull request writes (opening, reviews, check runs, pull request comments, branch updates) are not fenced yet.

Recovery checks the owner node's lease in place of the local tmux check. A task on an offline node waits for it (see Progress records). A worker shutdown touches only that worker's sessions and never labels.

## Leading and hosting are separate

The leader needs the replicated state, the GitHub token, the router config, and one agent CLI for LLM routing. Without an agent CLI, routing falls back to `router.fallback_executor`. It needs no checkouts and no clones. Running an agent needs a checkout of the project and its toolchain.

A node with no projects is a coordinator. It votes, and it can lead if it has the token. The witness is a coordinator that never leads (see Roles).

So the machine with the most projects is the main worker, and it does not need to lead. A machine that sleeps can host every project and still be a learner. While it sleeps, the leader keeps ingesting and routing for all projects, and only tasks for projects that machine alone hosts wait.

## Nodes with different projects

The global `config.yml` lists local checkouts. Each project's settings are in its committed `.orch.yml`.

- On start and on config reload, each node writes `{node, projects, agents, max_parallel}` to the node registry. An offline node keeps its entry, marked offline, so its projects stay in the cluster.
- The cluster's projects are the union of those lists. The leader polls only those.
- For a project it does not host, the leader reads `.orch.yml` from the default branch through the GitHub contents API, with an ETag. A 304 response does not count against the rate limit. A coordinator needs no clone. Rejected: bare clones in `~/.orch/projects/` on every node that can lead, which add a fetch loop per project on coordinators.
- A leader that hosts a project keeps reading its local `.orch.yml`. Chosen because one machine and a cluster whose leader hosts every project then make no extra GitHub call and behave as before. Rejected: reading every project from GitHub, which gives every leader the same file but adds a call per project and a dependency on GitHub for a single machine. Cost: a leader whose checkout lags the default branch decides from its own copy until it pulls.
- The file is kept in `~/.orch/state/cluster/projects/<owner>/<repo>/.orch.yml` with its ETag next to it, refreshed every 30 seconds while the node leads. The engine uses that directory as the project directory, so every setting lookup works unchanged. A file that does not parse keeps the last good one. Only `.orch.yml` is read: `prompts/jobs/*.md` and `task.prompt` files of such a project are not on the leader, and a job that needs one is reported invalid there.
- A task goes only to a node that has its repo, has the agent the router picked, and has a free slot. The eligible agents are an input to routing (`src/engine/router/`), so the router does not pick an agent no host can run.
- When no eligible node is online, the task stays `routed` and shows "waiting for a node with owner/repo". When every host is full, it shows "waiting for a free slot on <node>". It does not burn attempts.
- Leader work that needs a working tree goes to a node that hosts the project: the rebase and force push of a PR branch (`rebase_on_host` in `src/engine/review/auto_merge/rebase.rs`, used before a review, before a merge and after red CI on a branch that is behind), the local shipcheck run before a review, and `bash` jobs. The code is `src/engine/chore.rs`.

| Piece | How |
|---|---|
| Row | A replicated kv row `chore:<repo>#<kind>#<subject>` holding the node, the leader's term, the request and the outcome. No migration |
| Placement | This node when it hosts the repo or has no registry entry yet. Otherwise the online, non-witness host with the lowest name, so every leader picks the same one |
| Worker | Each tick a node starts the rows assigned to it that have no outcome, in the background, and writes the outcome into the row while the row is still its own |
| Leader | Reads the outcome on a later pass and deletes the row, so it is used once. A row whose node went offline goes to another host. A row nobody collected for 24 hours is dropped |
| Wait | With no online host, nothing is written. The task shows "waiting for a node with <repo>" and no counter changes. A dispatched task whose hosts are full shows "waiting for a free slot on <node>". A `bash` job keeps its schedule, so the next tick tries again. No timer and no repo-wide marker |
| Rebase | The host checks that the task worktree sits on the PR head, rebases, force pushes, and before a review or merge carries the approval to the new head, since that needs the worktree. A host without the worktree answers `Unavailable` and the leader falls back as on one machine |

Rejected: a new Raft command per kind of work. A kv row reuses the replicated store as it is, and the work is rare.

Costs:

- The worktree lives on the node that ran the task, and the registry does not record which one. With two hosts of a project the rebase can go to the one without the worktree, which then falls back to GitHub's update-branch or routes the task back to its agent.
- Each piece of delegated work costs three Raft writes. A shipcheck that runs for a while asks again on every pass until it reports a result.

A project hosted on one machine has no failover, for its agent runs, its rebases or its `bash` jobs. `orch nodes` lists those projects. A later option is a per-node setting to clone any cluster project on demand, for nodes that have the toolchains.

## Progress records

The session, its logs and the worktree stay on the node that runs the task. Only a short progress record goes through Raft.

The prompt asks the agent to commit and push after each step and then call `orch progress`:

```
orch progress --done "parser handles quoted args" --left "wire into CLI, tests" --state "tests fail on empty input"
```

`orch progress` first runs `git add -A` and `git commit` in the worktree with the `--done` text as the message, so a step the agent forgot to commit is still committed. The sandbox can deny that commit or the push, so the CLI then hands the text to the local daemon over the localhost websocket. The daemon runs outside the sandbox, holds the git credentials, and:

1. Commits what is still uncommitted with `auto_commit` (`src/engine/git/git_ops/mod.rs:382`).
2. Pushes the task branch with `push_branch` (`:941`) when origin is behind.
3. Proposes `{task, node, ts, branch, commit, committed_by, pushed_by, done, left, state}` to Raft. `committed_by` is `agent`, `cli`, `orch` or `none`, and `pushed_by` is `agent`, `orch` or `none`. `none` comes with the git error. `commit` is the head after step 1.

Session end already runs the same two helpers (`src/engine/runner/response_handler/mod.rs:328`, `:462`), so a step and a session end share one path. Each text field is capped at a few hundred characters. Raft keeps the last 5 records per task. `orch task show` and the channels read them from any node. When the session ends, the leader posts the last record as an issue comment through the outbox.

A task stays with the node that started it:

- The node renews a lease while it is online. When the lease expires, the task shows "waiting for m4" and is not reassigned. It burns no attempts.
- When the node comes back, it resumes its own tasks from their worktrees, as a restart does today.
- `orch task move <id> [node]` hands a task to another node. The new node starts from the task branch as last pushed, and the new agent gets the progress records as context. Because the daemon pushes after each step, only work since the last `orch progress` call stays on the old node.

Rejected: snapshot commits of the worktree pushed to `refs/orch/checkpoints/<task>` so another node can take over automatically. They copy code on a timer, need a temporary index to keep the agent's index untouched, and move work off a machine that will be back in a few hours. Automatic takeover after a long hold can come later if a node goes away for good.

## Roles and deployment sizes

Raft needs a majority of voters up, so voters are machines that stay on.

| Role | Runs agents | Needs |
|---|---|---|
| Voter | yes | always on |
| Witness voter | no | always on, a few MB for the coordination state and the log, little CPU. A small VPS works |
| Learner | yes | nothing extra. It receives the full state and can go offline without affecting the majority |

Machines that sleep, like laptops, join as learners. A witness runs with openraft's `enable_elect: false`. It votes but never starts an election, so it never leads and needs no GitHub token, router config or agent CLI. openraft 0.9.25 has no `transfer_leader`, which exists only in the 0.10 alphas. `enable_elect` removes the case where a witness stays leader.

| Machines | Setup | Failover |
|---|---|---|
| 1 | one voter, the default | none, same as today |
| 2 | two voters plus a witness, or one voter and one learner | with the witness, either machine can fail. Without it, the learner adds capacity only |
| 3 or more always on | three voters, the rest learners | one voter can fail. Five voters survive two |

A fourth voter adds no fault tolerance, because four voters still survive only one failure. A voter that sleeps costs tolerance every time it sleeps, and forces an election if it was leader.

| Failure | Effect |
|---|---|
| A learner goes offline | Its tasks wait for it and resume from its worktrees when it is back. New tasks go to other nodes that host the project |
| One voter down | The others keep the majority |
| A network partition splits the voters | Only the side with a majority commits. The other side stops deciding |
| No majority | No new decisions. Running agents continue and completions retry |

Commit latency is one round trip from the leader to the nearest voter. On a LAN that is a few milliseconds, well under a GitHub API call.

## Transport and discovery

Nodes find each other on the tailnet. The operator lists no addresses.

| Piece | How |
|---|---|
| Node name | The first label of `DNSName` from `tailscale status --json`, for example `m1-max`. `HostName` can hold spaces |
| Node id | A hash of the node name, so the Raft id survives a reinstall of orch |
| Listen address | The node's own Tailscale IPv4 on `cluster.port`. Never `0.0.0.0` |
| Peers | Every 30 s, online peers from `tailscale status --json` get `GET /cluster/hello` with a 1 s timeout. Peers without orch time out, and peers with a different secret answer 401. Both are ignored |
| Auth | Every request carries `cluster.secret`. Tailscale encrypts the link. A tailnet ACL can restrict `cluster.port` to the cluster nodes |
| RPC | JSON over HTTP with axum and reqwest, as in `../agents-coordination` (`src/node.rs`). A follower forwards writes to the leader |

`/cluster/hello` returns `{name, id, role, leader, term, projects}`. `tailscale` is called as a CLI on macOS and Linux. Rejected: requiring a `tag:orch` ACL tag, because tagging m1 and m4 moves them from user-owned to tag-owned devices.

Membership:

- Voters are fixed by name in config, the same list on every voter: `cluster.voters`. When a voter has found an address for every name, it calls `initialize` with that membership. openraft accepts the same `initialize` from every voter, so no voter is special. Rejected: voters found by discovery, where two voters that start apart can each initialize a cluster of their own.
- Every other node with the secret is a learner. It sends `POST /cluster/join` to any peer, the peer forwards it to the leader, and the leader calls `add_learner`. An offline learner stays in the membership.
- A node with `cluster.witness: true` runs with `enable_elect: false` and runs no agents. It does not call `initialize`, because openraft's `initialize` starts an election whatever `enable_elect` says. It learns the membership from the leader.
- With no `cluster` section, orch starts no Raft, no listener and no local write endpoint, and calls no `tailscale`. Writes run the same SQL straight against SQLite, and agents get no `orch progress` step. Orch behaves exactly as before. Rejected: a one-node Raft by default, which adds a log write per change and an election at startup for no gain on one machine.

```yaml
cluster:
  secret: "${ORCH_CLUSTER_SECRET}"
  port: 7420
  voters: [m1-max, legion, vpsbr-16153223]
  witness: false   # true on vpsbr only
```

## Versions

Every node applies the same commands to its own SQLite schema, so a node must never apply an entry written by a newer orch. It could fail to parse the command or apply it differently, and the nodes would then hold different state with no error.

| Piece | How |
|---|---|
| Version | `CARGO_PKG_VERSION`, compared as three numbers. A pre-release suffix is dropped. `NodeConfig.version` sets it, so a test runs nodes of different versions in one process |
| `hello` | Carries `version` and `needs_upgrade`, both `#[serde(default)]`, so an older peer still parses |
| Entry stamp | `Request.version` is the version of the node that proposed it. A forwarded write keeps the stamp of the node it came from. An entry with no stamp is older than any version |
| Snapshot stamp | `SnapshotData.version` is the version of the node that built it |
| Peer versions | Every Raft RPC sends `x-orch-version`. A node records it once the secret matches, along with the `hello` answers and the stamps on forwarded writes. `Node::highest_peer_version()` returns the highest |
| Single node | `mine` is None: no stamp, no check |

When `apply_to_state_machine` reaches an entry stamped higher than the node's version, it commits the entries before it and stops. `raft:applied` stays before that entry, and the node is "needs upgrade". `install_snapshot` does the same for a newer snapshot: it changes nothing and holds. The required version goes to `needs_upgrade` in `raft.db`, so a restart on the same version stays held, and a restart on that version or a later one clears it.

How the hold lives inside openraft 0.9:

- A storage error shuts the Raft core down, so the node never returns one for a newer entry.
- Waiting inside `apply_to_state_machine` deadlocks. `Adaptor` keeps the log and the state machine behind one lock, so the core could no longer append.
- So apply returns `Reply::Err` for the newer entry and every entry after it, and writes nothing. openraft moves its in-memory applied index, the disk does not.
- Raft keeps running. The node votes, receives and stores the log, answers `hello` and serves local reads.
- While held, `save_committed` saves no index past `raft:applied`. A restart re-applies up to the saved index, and after a refused snapshot the log may have a gap.
- While held, `purge_logs_upto` purges nothing. The upgraded node needs those entries.
- While held, `build_snapshot` returns the stored snapshot. The state does not move, and a new build would only repeat it.
- `step_aside` turns off `elect` and `heartbeat` in the runtime config. openraft 0.9 cannot hand the lead over, so the other voters elect a leader once the lease runs out. `Node::is_leader` is false, so the engine runs no leader phase there.
- A leader that gets a forwarded write stamped higher than itself holds in memory and answers 421. The sender retries until the newer node leads, and the write is then applied once. Without this, the old leader would apply nothing and send an error for a write the other nodes applied.

On restart with the newer version, the hold clears and the node applies from `raft:applied` as the leader sends the commit index.

Rejected:

- Refusing to join on any version difference. A rolling upgrade would be impossible, because the first upgraded node could never rejoin.
- Following the leader's version. A node that sleeps is often not the leader, and a node cannot go back to an older version once its migrations ran.
- Blocking inside apply until an upgrade. It holds `Adaptor`'s lock and stops the Raft core.

### Automatic upgrade

`cluster.auto_upgrade` (default `false`) lets a node upgrade itself to the highest version in the cluster. The owner approved it as the one exception to the operator-only upgrade rule in `AGENTS.md`. The code is `src/engine/service/upgrade.rs`.

| Piece | How |
|---|---|
| Target | `Versions::target()`: the highest of the peer versions and the held version, when above the node's own. Peer versions come only from nodes that proved the secret, and parse as three numbers |
| Turn | `turn()`: among the members that answered `hello`, run a lower version and report `auto_upgrade`, the lowest node id goes first. A node with the setting off holds no one. A voter waits until every other voter answers |
| Sessions | The node waits until it has no live tmux task or review session |
| Install | Read from the running binary's path: a `/Cellar/orch/` keg is Homebrew, a cargo bin directory is cargo. Tools are found by full path |
| Upgrade | `brew upgrade orch`, or `cargo-binstall binstall --no-confirm --disable-strategies compile --install-path <bin dir> orch-cli@<target>`. The version is an argument, never a shell string. The new binary's `--version` must be above the running one |
| Restart | The command `orch service restart` runs, spawned in its own process group so stopping the service does not stop it |
| Failure | Retries after 5 minutes, doubling to 2 hours, kept in memory. `hello` and `orch nodes` carry the last error |

`hello` gains `auto_upgrade` and `upgrade_error`, both `#[serde(default)]`. `Member.answered` is set for a node that answered.

Rejected:

- Downloading release binaries directly. It would replace a binary that Homebrew or cargo owns.
- Upgrading while sessions run. A restart resets the node's running tasks.

Costs:

- The service runs `brew` or `cargo binstall` on its own when the setting is on.
- A bad release reaches every node with the setting on within minutes.
- While versions differ, older nodes apply nothing. If they are a majority of voters, decisions pause until they finish.
- A node checks, then restarts. A session the leader dispatches in between is reset by graceful shutdown.
- Two learners can overlap when the first restarts between the second's checks, since a restarting node does not answer.

## Deployment on the current tailnet

| Node | OS | Role | Projects | Why |
|---|---|---|---|---|
| `m1-max` | macOS | voter | some | always on |
| `legion` | Linux, systemd | voter | some | always on |
| `vpsbr-16153223` | Linux, systemd | witness voter | none | always on, the third vote. Never leads, so it needs no token or agent CLI |
| `m4` | macOS | learner | all | almost always on, sleeps |

Any one of the three voters can fail and the cluster keeps deciding. m1 and legion trade the leader between them. While m4 sleeps, the leader keeps ingesting and routing. Tasks for projects only m4 hosts wait for it, and tasks for projects also on m1 or legion run there. Projects that need failover also need a checkout on m1 or legion.

Rejected: m4 as the third voter. When m4 sleeps and m1 or legion fails, no majority is left. A fourth voter adds no fault tolerance.

## Rollout

Today only m4 has orch, the agents and the projects, so it keeps running with no `cluster` section. Setup, in order:

1. Install orch on m1 and legion, with the agent CLIs, the GitHub token, and checkouts of the projects that need failover.
2. Install orch on vpsbr. As the witness it needs no token, agents or checkouts.
3. Allow `cluster.port` between the four machines in the tailnet ACL.
4. Add the same `cluster` section to all four configs: the secret and `voters: [m1-max, legion, vpsbr-16153223]`, with `witness: true` on vpsbr only.
5. Restart m1, legion and vpsbr first, so the voters form the cluster, then m4, which joins as a learner.

## Single-instance guards

#3729 adds two guards that hold on one machine and in a cluster: `push_branch` and the auto-merge rebase push pass an expected SHA to `--force-with-lease`, and `merge_pr` sends the head SHA. It is on hold for a regression: after orch's own `update_pr_branch` call in `poll_and_merge_recovered_pr` (`src/engine/sync/unblock.rs`), the recorded lease is stale and the next push fails. The review on #3729 lists the fix.

## PR order

1. Fix the push lease regression in #3729 and merge it.
2. Vetting PR for `openraft` 0.9. axum, reqwest and sqlx are already dependencies.
3. CLI writes go through the local daemon.
4. Cluster store: Raft commands for the replicated tables, one-node cluster as the default.
5. Leader-only decide phases, fencing, and the GitHub outbox.
6. Node registry, project-aware assignment, worker leases, recovery from the owner's lease, `orch task move`, and shutdown of own sessions only.
7. Listener on the tailnet address, cluster secret, tailnet discovery, voter bootstrap, learner join, `orch nodes`, and `orch stream` reading output from the node that runs the task.
8. `orch progress` and progress records.

## Dependency vetting

openraft 0.9.25 with the `serde` feature, released 2026-07-28.

| Check | Result |
|---|---|
| License | MIT OR Apache-2.0. Its new dependencies are MIT, Apache-2.0, or both |
| Advisories | `cargo audit` reports the same 7 advisories with and without it (`rsa`, `h2`, `rustls`, `rustls-webpki`). It adds none |
| New compiled crates | `openraft`, `openraft-macros` (proc macro), `anyerror`, `byte-unit`, `utf8-width`, `derive_more` and `derive_more-impl` (proc macro), `maplit`, `tracing-futures`, `validit`. `Cargo.lock` lists 32 new entries, and the rest belong to optional features that are not compiled |
| Already in orch | `tokio`, `serde`, `futures`, `tracing`, `thiserror`, `chrono`, `clap`, `rand` |
| API used | `initialize`, `add_learner`, `change_membership`, `ensure_linearizable`, `client_write`, `Config::enable_elect`, `trigger().elect()`. No `transfer_leader` in 0.9 |

Rejected: 0.10, which is still alpha (0.10.0-alpha.37).

## To verify before building

- Whether `tailscale status --json` reports the same `DNSName` on macOS (the App Store build and the standalone build) and on Linux.

## Costs

- Step 4 is the large one.
- Apply must be deterministic, which rules out clock reads and random values inside it.
- Failover pauses decisions for about one election timeout. Running agents continue.
- `.orch.yml` changes reach the cluster after they merge to the default branch.
- A project on one machine waits while that machine is offline.
- The daemon pushes after each step, so a repo whose CI runs on every push starts one CI run per step. A workflow with `cancel-in-progress` keeps only the newest.
- Work on an offline node waits for that node, and work it never pushed is reachable only there.
- A cluster needs Tailscale on every node. Discovery reads the `tailscale` CLI output, which Tailscale does not promise to keep stable.
- Adding or removing a voter is a config change on every voter.
- A rolling upgrade holds each older node from the first entry a newer node writes until that node is upgraded. A held node lags, and the cluster loses a vote that can lead when the held node was one.
- A held leader steps aside only after its lease runs out, so writes pause for about one election timeout.
- The listener changes the "No external endpoints" rule (`CLAUDE.md:372-374`, `AGENTS.md`), and the rule text has to change with it.
