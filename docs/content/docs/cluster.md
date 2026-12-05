+++
title = "Cluster"
description = "Run orch on several machines over a tailnet, with leader failover"
weight = 40
aliases = ["/cluster/"]

[extra]
group = "Operate"
+++

## What it is

Orch can run on several machines as one cluster. One machine is the leader and makes every decision: routing, recovery, review, merge, jobs and the GitHub poll. The machines agree on the task state through Raft ([openraft](https://github.com/databendlabs/openraft) 0.9), so when the leader goes down another machine takes over with no manual step.

The cluster is off by default. Without a `cluster` section in `~/.orch/config.yml`, orch runs on one machine exactly as before: no Raft, no listener, no network traffic.

The design and its trade-offs are in `docs/specs/2026-10-26-multi-machine-cluster-design.md`.

## Not built yet

- Silence detection and the stuck timeout of a live session on another machine. The leader checks only its own sessions, and a run with a valid lease counts as alive.
- Sending pull request writes from a non-leader to the leader: opening a pull request, reviews, check runs and pull request comments. A worker still sends them itself. Label changes and issue comments already reach the leader through the outbox, see [GitHub writes](#github-writes).

## Requirements

- [Tailscale](https://tailscale.com) on every machine, with the `tailscale` CLI on `PATH`. Nodes find each other through `tailscale status`, and the cluster listens only on the machine's Tailscale address.
- The same orch version on every machine, except during an upgrade. See [Upgrades](#upgrades).
- On a machine that can lead: the GitHub token and the `channels` section. An agent CLI lets it route with the LLM, without one routing falls back to `router.fallback_executor`. It needs no checkout, see [Projects other machines host](#projects-other-machines-host).
- On a machine that runs agents: the agent CLIs and a checkout of each project it should run, listed under `projects:` as on a single machine.

## Roles

| Role | Votes | Can lead | Runs agents | Needs |
|---|---|---|---|---|
| Voter | yes | yes | yes, for the projects it hosts | always on, token. Agents and checkouts for the projects it runs |
| Coordinator | yes | yes | no | a voter with no project in its config. Always on, token |
| Witness | yes | no | no | always on, a few MB of disk. A small VPS or a home server works |
| Learner | no | no | yes, for the projects it hosts | nothing extra, it can sleep |

The token in "Needs" is a requirement. Only the leader calls GitHub, so a voter leads only when it has a GitHub auth token: `GH_TOKEN`, `GITHUB_TOKEN`, `gh.auth.token` in the config, the login of `gh auth login`, or the GitHub App with its key. A voter with none of these acts as a witness. It votes, never leads and runs nothing, and `orch nodes` shows `witness: no GitHub auth token` for it on every machine. It logs one warning when the service starts.

The check reads the token and makes no call to GitHub, so a rejected token or an outage never turns a machine into a witness. A held machine looks for a token every 10 seconds for the first two minutes and every 2 minutes after that, and may lead from then on with no restart. The check goes one way: a machine that may lead keeps that until it restarts.

Costs:

- A machine that loses its token while it runs still leads until the next restart.
- When no voter has a token, the cluster has no leader. Each held machine says why in `orch nodes` and in its log.
- A voter whose token cannot be read at start is held too, for example a locked keychain or a `gh.auth.token` reference that fails. When it is the only machine with a login, the cluster has no leader until the token is found. A reference that fails is not tried again, so that machine stays a witness until the service restarts.

A decision needs a majority of voters, so voters must be machines that stay on. A machine that sleeps, like a laptop, should be a learner. While it sleeps, the others keep routing and running every project they host, and only tasks for projects that machine alone hosts wait.

## How the leader is chosen

The voters elect the leader. You do not set it, and openraft 0.9 cannot hand leadership over on request. You choose who can lead through the roles:

- Only a voter without `witness: true` can become leader.
- A witness votes but never starts an election, so it never leads. A machine that led and restarts as a witness comes back as a follower, and another voter takes the lead.
- A learner never votes and never leads.

So to keep the leader on two always-on machines, make them the two voters that can lead and add a witness as the third vote. The leader stays leader until it stops or loses its connection to the majority. Then the other voter takes over within about eight seconds.

### Timing

The timing is fixed in `src/store/cluster/mod.rs` and has no setting.

| What | Limit |
|---|---|
| Heartbeat, and the time one send of log entries may take | 1 s |
| Election timeout | 4 to 8 s |
| One snapshot chunk, up to 256 KiB | 60 s |

A machine that joins or falls far behind gets a snapshot. openraft allows 200 ms per chunk by default, which a machine on another continent never meets, so orch sets 60 s. A chunk goes as JSON, which takes up to four times its size, so orch sends 256 KiB chunks instead of openraft's 3 MiB. That keeps a request under the 2 MiB body a machine accepts. The limit stays at 2 MiB, because a machine reads the body before it checks the secret. The cost is that a dead peer holds one snapshot send for up to a minute. openraft has one number for the heartbeat and for the time a send of log entries may take. At 250 ms, about half of the sends to a machine 170 ms away timed out, so orch uses 1 s. The cost is a slower failover: the election timeout is four to eight heartbeats, so a new leader takes up to eight seconds instead of two.

On the leader, `orch nodes` shows `N entries behind` for a peer that has not confirmed every log entry. A peer in sync shows nothing.

## Sizes

| Machines | Setup | Failover |
|---|---|---|
| 1 | no `cluster` section | none, as before |
| 2 | one voter and one learner | none. The learner adds capacity |
| 2 + witness | two voters and a witness | either voter can fail |
| 3 or more always on | three voters, the rest learners | one voter can fail. Five voters survive two |

Two machines alone cannot fail over safely. When the link between them drops, neither can tell a crash from a network split, so either both keep deciding or both stop. No consensus protocol avoids this: they all need a majority of votes. The witness is the cheapest third vote. Any always-on machine on the tailnet can host it.

## Configure

Generate one secret and use the same value on every machine:

```sh
openssl rand -hex 32
```

Find each machine's node name. It is the first label of its MagicDNS name, in lowercase, as `tailscale status` shows it. A machine named "Node A" in the admin console is `node-a`:

```sh
tailscale status --json | jq -r '.Self.DNSName' | cut -d. -f1
```

Add the same section to `~/.orch/config.yml` on every machine. Only `witness` differs between machines. `cluster.secret` takes the same forms as the other [secret values](@/docs/configuration.md#secret-values): `passbox:<name>`, `op://<vault>/<item>/<field>`, `${NAME}` or the secret as written. orch reads a reference once when the cluster starts. A reference it cannot read stops the cluster from starting with an error that names `cluster.secret` and the kind of reference, and orch never uses the reference text as the secret. With the secret written in the file, keep the file readable by your user only (`chmod 600 ~/.orch/config.yml`).

```yaml
cluster:
  secret: "passbox:orch/cluster-secret"   # or the value from openssl
  port: 7420
  voters: [node-a, node-b, node-c]
  witness: false   # true on the witness only
```

| Key | Default | Meaning |
|---|---|---|
| `cluster.secret` | none | Turns the cluster on. Every machine must resolve it to the same value. Takes a `passbox:`, `op://` or `${NAME}` reference |
| `cluster.port` | `7420` | Port the cluster listens on, on the Tailscale address only |
| `cluster.voters` | none | Node names of the voters, the same list on every machine. A machine not in the list is a learner |
| `cluster.witness` | `false` | This machine votes but never leads and runs no agents. It must be in `voters` |
| `cluster.auto_upgrade` | `false` | This machine upgrades itself to the leader's orch version when it does not lead. See [Automatic upgrades](#automatic-upgrades) |
| `cluster.lease_renew_secs` | `30` | How often a machine renews the lease on the runs it holds |
| `cluster.lease_secs` | `90` | How long a lease lasts after a renewal. It is raised to at least two renewals |

You list no IP addresses. Each machine reads its own address and the voters' addresses from `tailscale status`, including voters that are offline.

With a `cluster` section, `orch notify` starts each message with `[<node name>]`, so a chat that gets messages from every machine shows which one sent it. When Tailscale does not answer, it uses the hostname, and when that fails too it sends the message with no name. `--from <NAME>` puts another name in front, and `--no-from` sends no name. Without a `cluster` section the message is unchanged unless `--from-node` or `--from` asks for a name.

## Allow the port on the tailnet

The secret already keeps other machines out, and an ACL also stops them from reaching the port at all. In the tailnet policy, allow `cluster.port` between the cluster machines only:

```json
{
  "hosts": {
    "node-a": "100.64.0.1",
    "node-b": "100.64.0.2",
    "node-c": "100.64.0.3",
    "node-d": "100.64.0.4"
  },
  "acls": [
    {
      "action": "accept",
      "src": ["node-a", "node-b", "node-c", "node-d"],
      "dst": ["node-a:7420", "node-b:7420", "node-c:7420", "node-d:7420"]
    }
  ]
}
```

Use your own Tailscale IPs, from `tailscale status`. If your policy has no other rules, keep a rule that allows the rest of your traffic.

## Start it

1. Restart the voters first, the witness included: `orch service restart` on each. Each voter that can lead initializes the cluster with the full voter list, and they elect a leader once a majority is up.
2. Restart the learners. Every 30 seconds a learner looks for a member on the tailnet and asks to join, until one adds it.
3. Check the result on any machine:

```sh
orch nodes
```

```
NODE                 ADDRESS                ROLE     VERSION    STATE
node-a               100.64.0.1:7420        voter    0.111.0    leader
node-b               100.64.0.2:7420        voter    0.111.0    this machine
node-c               100.64.0.3:7420        voter    0.110.0    needs upgrade to 0.111.0
```

A witness shows as a voter. `VERSION` is `-` for a machine that did not answer. `orch nodes` prints the members of the cluster as this machine's service sees them, so the service must be running.

The web UI has the same view on its Nodes page: each machine's name, role, state (leader, online, offline, needs upgrade), version, projects and running tasks. It reads from the local service only. Without a `cluster` section the page says that the cluster is off.

## Where tasks run

The leader decides which machine runs each task and each review. Every machine runs its own share.

Each machine writes an entry to the node registry in the replicated state: its node name, the projects in its config, the agent CLIs its config lists and finds on `PATH`, `engine.max_parallel` and its version. It writes the entry on start, after a config reload and every 30 seconds on its own timer, so a slow tick does not age it. An entry older than 90 seconds marks another machine offline. This machine treats itself as online while it runs. The entry stays, so its projects stay known. A machine that cannot write during a lost majority keeps its last entry, and its peers judge it by that age.

When the leader dispatches a routed task, it picks a machine that:

- is online and is not a witness,
- has the task's project in its config,
- has the agent the router picked,
- runs fewer than `engine.max_parallel` tasks. Reviews count against their own `engine.max_parallel`.

The machine with the most free slots wins, then the leader itself, then the lowest name. The leader writes `owner_node` and its Raft term with the move to `in_progress` (or `in_review` for a review), in one replicated write.

Each machine checks the replicated state on every tick for runs assigned to it that it does not run yet, and starts them in tmux through the same runner as on one machine. It reports the result through Raft like any other write. A machine that already started a run from one term rejects an assignment from an older term: it moves the task back to `routed` (or `needs_review`) and the current leader assigns it again. Any status change clears the owner.

The router only offers agents that an online machine with the project has. When no machine with the project is online, routing goes on, and the task stays `routed` with `waiting for a node with <owner/repo>` in its last error. When every machine that hosts it is full, the last error is `waiting for a free slot on <node>`. It burns no attempt, and the next tick tries again. A review with no machine to run it stays in `needs_review`.

A task with no owner runs on the leader.

## Projects other machines host

The cluster's projects are every project in the node registry, offline machines included. The leader polls GitHub, ingests issues, routes, reviews and merges for all of them, whether or not it has a checkout. A machine that hosts no project can lead, when it has a GitHub auth token (see [Roles](#roles)).

For a project it does not host, the leader reads `.orch.yml` from the default branch through the GitHub contents API. It refreshes the file every 30 seconds while it leads, with the ETag of the last answer, so an unchanged file costs no rate limit. The copy is in `~/.orch/state/cluster/projects/<owner>/<repo>/`. A file that does not parse keeps the last good one. A leader that hosts the project reads its own checkout, as before. Without a `cluster` section orch makes no such call.

Leader work that needs a checkout goes to a machine that hosts the project, the online one with the lowest name:

| Work | Where it comes from |
|---|---|
| Rebase and force push of the PR branch | A branch behind or conflicting with its base before a review, a merge conflict, red CI on a branch that is behind |
| Local `shipcheck run` | A review whose PR head has no CI run yet |
| `bash` jobs | The job scheduler |

The leader writes the request to the replicated state, the machine runs it in its checkout, writes the result back, and the leader goes on with it on a later pass. When no machine with the project is online, the work waits: the task shows `waiting for a node with <owner/repo>` in its last error, and a `bash` job shows it as its last status. When the hosts are online and full, a dispatched task shows `waiting for a free slot on <node>`. No counter changes and no attempt is used. The next tick asks again.

Costs:

- A change to `.orch.yml` reaches the cluster once it is merged to the default branch, for a leader that does not host the project.
- The leader reads only `.orch.yml`. A job with a `task.prompt` file or in `prompts/jobs/` runs only while a machine that hosts the project leads.
- A project hosted on one machine has no failover for its agent runs, its rebases and its `bash` jobs.
- The task worktree is on the machine that ran the task. With two machines hosting a project, a rebase can go to the one without it. That machine reports it, and the leader merges the base in on GitHub or routes the task back to its agent, as on one machine.

## Leases

The machine that runs a task or a review holds a lease on it. The assignment writes the first lease, and the machine renews it every `cluster.lease_renew_secs` for `cluster.lease_secs`, through Raft with the time stamped by the machine that proposes it. A renewal writes only `lease_until`, so it never makes a task look fresh to the stuck checks, which age a task from its status entry. Any status change ends the lease with the owner.

The leader's stuck-task recovery reads the owner's lease in place of its own tmux sessions:

| Lease | Effect |
|---|---|
| Valid | The run is alive. The leader leaves it alone |
| Expired | The task keeps its status and its owner, and shows `waiting for <node>, its lease expired` in its last error. It burns no attempt. A renewal clears the note |

The leader never hands a task with an expired lease to another machine. Work the machine did not push exists only there, and the machine is usually back within hours. When it comes back, it renews its leases and starts its runs again from their worktrees, as a restart does on one machine.

Rejected: renewing the lease through `updated_at`, which many writes already touch.

Cost: a machine that never comes back holds its tasks until you move them with [`orch task move`](#moving-a-task).

`orch nodes` also lists each machine's state, the number of task and review runs it has, its projects and those runs. A project only one machine hosts has no failover and is marked `*`:

```
NODE                 STATE    RUNNING  PROJECTS
node-a               online   1        owner/app, owner/site*
  owner/app#42 in_progress
node-b               online   0        owner/app
node-c               witness  0
* hosted on one node only, no failover
```

## Moving a task

`orch task move <id> [node]` hands a task to another machine. It goes through the local service like the other CLI writes, so it works from any machine.

1. With a node, the command checks that the machine hosts the project and has the task's agent, and refuses otherwise. Without one, it picks a machine other than the current owner with the assignment rules of [Where tasks run](#where-tasks-run), and fails when none is online with a free slot.
2. One Raft command sets the owner, clears the lease and the term, and returns the task to `routed`. The leader dispatches it only on that machine. A task moved to an offline machine waits for it.
3. The new machine creates its worktree from the task branch as last pushed to origin. The agent's prompt carries the task's `orch progress` records.
4. The old machine kills its session for the task now, or when it is back if it is offline, and applies nothing from that run. Its worktree and local branch stay, and nothing deletes them. The command prints this: commits made there since the last push exist only on that machine.

A done task is refused, like every other task command. A waiting task and a task with no agent yet are refused too, they have no run to move.

Rejected: moving a task when its lease expires, see [Leases](#leases). Rejected: copying the worktree between machines. The pushed branch is the hand-off point.

## Session output

Session output stays on the machine that runs the task. It never goes into the Raft log, since it is the heaviest data orch has.

- `orch stream <id>` and `orch task watch <id>` ask the local service. When another machine owns the task, the service fetches the output from that machine over the cluster listener (`GET /cluster/output`) and relays it.
- `orch stream` with no id shows the sessions of this machine and the running tasks of every other machine.
- The leader streams a session on another machine to Telegram, Discord and Slack the same way.
- When the owner is offline, the stream says so and ends. With no id, only that task's output stops.

A machine serves output only for a task in its store, and only to a request that carries the secret. The viewer keeps the file and offset it read up to, so a machine keeps no state per viewer.

Rejected: replicating the output through Raft. Cost: one HTTP request per second per remote session a viewer follows.

## When a machine goes down

| Failure | Effect |
|---|---|
| A learner stops | Its runs keep their owner and wait for it, see [Leases](#leases). New tasks go to other machines with the project |
| A machine shuts down (`orch service restart`) | It kills only its own sessions. A worker ends its leases, writes no status and moves no label, and resumes its runs on restart. The leader moves only the runs it holds back to `routed` and `needs_review`, labels included |
| A machine starts | It reconciles only the worktrees of the tasks it holds, and of done tasks. A task with no owner is the leader's to decide |
| One voter stops | The others keep the majority. If it was the leader, another voter that can lead takes over |
| The voters are split by the network | Only the side with a majority decides |
| No majority | No new decisions. Running agents continue, and decisions resume when a majority is back |

### When the leader has no majority

A leader whose peers reject or do not answer its entries cannot commit. orch handles it as a state to wait in, never as an error per attempt.

| What | Behavior |
|---|---|
| Retries to a failed peer | Each RPC failure waits before the next try. A timeout or a refused connection starts at 1 s, an error status such as 422 at 5 s, and each wait doubles up to 30 s. A success resets it, and a peer that comes back catches up on the next try |
| The log | One WARN when the majority is lost that names each peer and its reason, such as `waiting for the other machines: 10.0.0.2:7400 does not answer, 10.0.0.3:7400 rejects entries (422). 1 of 3 voters ready, 2 needed`. A new line only when the peers or reasons change, a reminder every 10 minutes, and one INFO line when the majority is back. A single peer that fails under a majority logs once when it starts and once when it ends. openraft's own line per failed append (`openraft::replication`) is off |
| Writes and the tick | A store write that does not commit fails after 10 s. Once the majority has been gone for those 10 s, a write fails at once. The tick skips its phases with one ERROR line and tries again on the next tick |
| Channels | One message after the majority is lost for a minute and one when it is back, sent from the config with no cluster write. At most one message per state every 30 minutes, and the next one says how many times the state changed |
| `orch nodes`, `orch service status`, the web UI | The leader shows `leader, no majority (1 of 3 voters answer)`, and each peer shows why it does not take entries |

The backoff uses openraft's `Unreachable` error, the one error it waits on: every failed request to a peer, an error status included, is returned as `Unreachable`, with the waits above as its backoff. A custom retry loop beside openraft's was rejected, because two loops would race on the same peer.

## GitHub writes

Only the leader writes to GitHub, and it first checks that it still leads a majority of the voters. A leader cut off from the others gets an error, or no answer within 5 seconds, and sends nothing.

Label changes, issue comments and merges go through an outbox in the replicated state:

1. The leader stores the write as a pending row through Raft.
2. It confirms the majority with openraft's `ensure_linearizable`.
3. It sends the write and removes the row.

A row stays when the leader stops or loses the majority between steps 1 and 3. On every sync the leader sends the rows no write of its own holds, so a new leader sends what the old one left. A follower stores its label changes and issue comments as rows and the leader sends them. A merge is the leader's alone, a follower refuses it.

A retry can follow a write that reached GitHub, so each one is safe to send twice:

| Write | Retry |
|---|---|
| Status label, added label, removed label | The same label set again |
| Issue comment | The body ends with a hidden `<!-- orch-outbox:<id> -->` marker. A retry lists every comment on the issue, from any author, and skips one that has it |
| Merge | Sends the head SHA the leader approved. GitHub refuses it when the head moved |

The leader sends the pending rows once per sync, before it syncs any project. A failed retry is logged and dropped. A new status for an issue deletes the older pending status rows for that issue. Comments are redacted before the row is stored, so the log holds no secret. A sent row is deleted, so the snapshot holds only what is pending.

Other writes check the majority on the leader and go straight to GitHub: new issues and sub-issues, issue dependencies, reactions, status label creation and the project board. A follower sends them itself, and a machine that knows no leader refuses them. A new issue skips the outbox because the caller needs its number, and a retry with no caller would open a second issue. Pull request writes (opening, reviews, check runs, pull request comments, branch updates) do not check yet.

Without a `cluster` section the backend is not wrapped: writes go straight to GitHub with no row and no check.

## Channels

Only the leader runs Telegram, Discord and Slack. It polls the bots, holds the Discord websocket and sends the notifications. Telegram lets one client poll a bot at a time, so two machines polling one bot would split its messages.

Every machine that can lead needs the same `channels` section. Each machine checks every second whether it leads. A machine that becomes leader starts its channels, and a machine that loses the lead stops them and closes the Discord websocket. A follower drops the messages it would send. A witness never leads, so it never starts them. Channel subscriptions are in the replicated state, so a new leader sends to the same chats.

## Upgrades

Every machine applies the same changes to its own database, so a machine never applies a change written by a newer orch. Each change carries the version of the machine that made it.

Upgrade one machine at a time. Once a newer machine writes, each older machine stops applying at that change and shows `needs upgrade to <version>` in `orch nodes`. It stays in the cluster: it votes, keeps receiving the log, and serves its own reads. It no longer leads, and if it was the leader the other voters elect a new one within a few seconds. Its database stays as it was before that change.

After `orch service restart` on the new version, the machine applies the changes it missed and catches up. A restart on the old version stays stopped.

A newer machine applies changes from older ones. Upgrade a voter that can lead first. A write from a newer learner or witness makes an older leader step aside, and the next older leader does the same, so until a voter that can lead runs the new version the cluster has no leader. A stopped machine still stores the log and counts toward the majority.

### Automatic upgrades

You upgrade the leader by hand. With `cluster.auto_upgrade: true`, a machine that does not lead upgrades itself to the version the leader runs. It learns the versions from members that proved the secret. Without the setting, the machine only shows `needs upgrade` and waits for you.

Every minute the machine checks its peers, and it upgrades when all of these hold:

- It does not lead. A leader never upgrades itself, also with the setting on.
- The leader answered, and runs a higher version. With no leader known, the machine waits. A peer above the leader does not count, and a machine never downgrades.
- It is its turn. Of the members that answer, run a lower version and upgrade themselves, the one with the lowest node id goes first.
- It is a learner, or every other voter answers.
- It has no task or review session running.

It then upgrades the way orch was installed, read from the path of the running binary, and restarts the service with the same command as `orch service restart`, so graceful shutdown runs.

| Install | Command |
|---|---|
| Homebrew | None. Brew installs only the latest release, which can be newer than the leader's, so the machine never upgrades itself |
| cargo | `cargo binstall --no-confirm orch-cli@<version>`, the exact version, into a staging directory next to orch. `cargo-binstall` must be next to orch or in the cargo bin directory, since the service has no shell `PATH`. Without it, none. Also none on a machine the releases have no binary for, which today is anything but x86_64 Linux and Apple Silicon |
| Other | None |

A machine with no command logs one warning when the service starts and waits for you, like a machine with the setting off. While it is older than the leader, it applies no change from the newer version, so it takes no new task or review and cannot lead. It still votes and stores the log. `orch nodes` shows `needs upgrade to <version>`.

When a machine shows `needs upgrade` and will not upgrade itself, the leader sends one message to the Telegram, Discord and Slack channels, for example `node-b runs 0.119.0 and needs 0.120.1. It was installed with Homebrew, so upgrade it by hand`. This covers a machine with the setting off and an install with no command. The leader keeps the version it reported in the KV store under `cluster:upgrade_notice:<node id>`, so a restart or a new leader does not send it again. A higher version sends a new message. With no channel configured, it sends nothing.

orch takes only the binary from the GitHub release, never a third-party build. Before the new binary replaces the running one, orch reads `checksums.txt` from the GitHub release of that version and compares the SHA-256 of the download with the line for this machine. On a mismatch, or when the release lists no checksum for the machine, orch deletes the download and keeps the running version. Nothing runs the download before the check.

A machine that is behind the leader and could upgrade, but has not yet, says why. `orch nodes` on any machine shows it in `STATE`, and the machine logs it once when the reason changes:

| `STATE` | Meaning |
|---|---|
| `waits: <machine> does not answer it` | A voter upgrades only when every other voter answers its own check. The leader can reach a machine that this one cannot, for example when a firewall allows the cluster port from one address only |
| `waits: <machine> upgrades first` | One machine at a time, the lowest node id first |
| `waits: N sessions run on it` | A task or review session runs on it |
| `waits: it knows no leader` | It follows the leader's version, and it sees no leader or no version from it |
| `waits: it retries after a failed upgrade` | See the next paragraph |

A failed upgrade, for example a version that crates.io does not have yet, is retried after 5 minutes, then 10, up to 2 hours. `orch nodes` shows the last error as `upgrade failed: <error>` in `STATE`.

Costs:

- The service runs `cargo binstall` on its own. It never runs `brew`.
- A bad release reaches every machine with the setting on within minutes.
- The checksum catches a broken download and a binary swapped on the way. It comes from the same release as the binary, so it does not catch someone who can change the release. A signature would, and orch has none yet.
- While versions differ, older machines apply nothing. If they are a majority of the voters, decisions pause until they finish.

## Security

- Every request between machines carries the secret, and the listener binds only to the Tailscale address. This includes session output, which can hold anything an agent printed.
- When a machine looks for members, it proves it knows the secret with an HMAC and checks the same proof in the answer, so it never sends the secret to a machine that has not proven it. Both proofs cover the address dialed, and the answer must carry the name Tailscale gives that address, so a host that relays a real member's answer is rejected.
- Only machines of your own tailnet count. A device shared in from another tailnet is ignored, and a voter name that two machines share stops startup with an error.
- The CLI reaches its local service on `127.0.0.1` with a token from `~/.orch/state/cluster.port`, a file only your user can read.

## Files

| Path | Holds |
|---|---|
| `~/.orch/raft.db` | The Raft log and vote |
| `~/.orch/orch.db` | The task state, as before. The replicated tables are kept in step by the log |
| `~/.orch/state/cluster.port` | Port, token and process id of the local endpoint |

## Turn it off

Remove the `cluster` section and run `orch service restart`. The machine goes back to writing straight to its own database. `~/.orch/raft.db` stays on disk and is not read.
