+++
title = "GitHub App"
description = "Real PR reviews from a bot account, and GitHub events through a relay instead of polling"
weight = 31
aliases = ["/github-app/"]

[extra]
group = "Integrations"
+++

A GitHub App is optional. Without one, orch reviews with an `## Automated Review` comment and polls GitHub every 45 seconds. With one:

- **Reviews** are real `APPROVE` or `REQUEST_CHANGES` reviews from the App's bot account, with each issue on a changed line as an inline comment, and an `orch/review` check run. See [Review Agent](@/docs/review-agent.md).
- **Events** reach orch as soon as GitHub sends them, through a relay. orch reads the one item each event names, and the full read of every project drops to a slower reconciliation pass.

The App only reviews. Every other call (pushes, pull requests, comments, labels, reads) uses your `gh` token, and you stay the author of the pull requests. GitHub refuses a review from a pull request's author, so the App must never open the pull requests it reviews.

## Create the App

On GitHub: **Settings → Developer settings → GitHub Apps → New GitHub App**, or the same under an organization.

| Field | Value |
|---|---|
| Name | Any, for example `the-orch`. The bot account is `<slug>[bot]` |
| Homepage URL | Any |
| Webhook | Off for reviews only. For events, the relay URL and secret, see [Events](#events) |
| Where can it be installed | Only on this account, unless organizations need it |

Repository permissions:

| Permission | Access | Why |
|---|---|---|
| Pull requests | Read and write | Submit the review and its inline comments |
| Checks | Read and write | Post the `orch/review` check run |
| Metadata | Read | Required by GitHub |
| Issues | Read | Only for events: `issues` and `issue_comment` |
| Contents | Read | Only for events: `push` |
| Actions | Read | Only for events: `workflow_run` |

Then:

1. **Generate a private key** on the App page. GitHub downloads a `.pem` file.
2. **Install the App** on the repositories orch works on: the App page → **Install App**. Your account and each organization are separate installations, and orch finds the right one per repository.
3. **Upload a logo**, if you like. GitHub shows it as a circle, so keep the drawing centered.

## Configure orch

Store the key in passbox. passbox keeps only the first line of a value, so put the PEM on one line with a literal `\n` for each newline. orch turns them back into newlines:

```bash
awk 'NF {printf "%s\\n", $0}' your-app.private-key.pem | passbox add orch/github-app-pem
```

Then in `~/.orch/config.yml`:

```yaml
gh:
  app:
    id: "123456"                           # the App ID, a number, from the App page
    private_key: passbox:orch/github-app-pem

review:
  mode: app                                # or in one project's .orch.yml
```

`private_key_path` (a path to the `.pem` file) and `private_key_env` (a variable holding the PEM) work instead of `private_key`. See [Configuration](@/docs/configuration.md#github-app).

orch reads the key once after it starts, in the background, and keeps it in memory. A passbox read waits on Touch ID, so approve the prompt after a restart. Until the key loads, reviews fall back to the comment. The log confirms it:

```
GitHub App loaded, App reviews are on app_id=123456
```

`GitHub App unavailable` on the same line names the reason, for example a key that does not match the App.

### Commits as the bot

To show agent commits as the bot, with its logo, use the bot account's no-reply address. GitHub links a commit to an App only through this address, and it needs the bot account's user ID, not the App ID:

```bash
gh api "users/the-orch%5Bbot%5D" --jq .id    # use your App's slug
```

```yaml
git:
  name: the-orch[bot]
  email: <bot user id>+the-orch[bot]@users.noreply.github.com
```

You still open the pull requests, so the App can review them.

## Events

GitHub sends App webhooks to a URL, and orch has no public endpoint. A relay receives them instead: a small service, for example a Cloudflare Worker, that checks GitHub's signature, stores each event in order, and streams them to orch. orch connects out, so nothing listens on your machine.

### Set up the relay

The relay is [orch-relay](https://github.com/gabrielkoerich/orch-relay): one Cloudflare Worker with one Durable Object that stores events in SQLite, which the Workers Free plan allows. Its endpoints:

| Endpoint | Caller | Auth | Does |
|---|---|---|---|
| `POST /github` | GitHub, the App's webhook URL | the webhook signature, `X-Hub-Signature-256` | Checks the signature on the raw body, stores the event, answers `202` |
| `GET /ws` | orch | `Authorization: Bearer <RELAY_TOKEN>` | Websocket: replays events after orch's cursor, then streams new ones |
| `GET /events?after=<seq>` | orch | the same bearer token | The same events as JSON, the fallback when the websocket is down |
| `GET /health` | anyone | none | `200 ok` |

1. **Make two secrets.** A webhook secret for GitHub and a bearer token for orch, both long and random. Keep them in passbox, for example `orch/github-webhook-secret` and `orch/relay-token`:

   ```bash
   openssl rand -hex 32 | passbox add orch/github-webhook-secret
   openssl rand -hex 32 | passbox add orch/relay-token
   ```

2. **Point the Worker at your domain.** Clone orch-relay and set the route in `wrangler.toml` to a host on a zone in your Cloudflare account:

   ```toml
   routes = [{ pattern = "relay.example.com", custom_domain = true }]
   ```

3. **Store the secrets in the Worker and deploy.** With a Cloudflare API token that can edit Workers (`CLOUDFLARE_API_TOKEN`):

   ```bash
   bun install
   passbox exec --env VALUE=orch/github-webhook-secret -- sh -c 'printf %s "$VALUE" | bunx wrangler secret put GITHUB_WEBHOOK_SECRET'
   passbox exec --env VALUE=orch/relay-token -- sh -c 'printf %s "$VALUE" | bunx wrangler secret put RELAY_TOKEN'
   bunx wrangler deploy
   curl https://relay.example.com/health    # ok
   ```

   The values go from passbox to Cloudflare and are never printed. orch-relay's `just secret` and `just deploy` do the same.

4. **Send the App's webhooks to it.** On the App page, turn **Webhook** on, set the URL to `https://relay.example.com/github` and the secret to the webhook secret (`passbox copy orch/github-webhook-secret` puts it on the clipboard for a few seconds), and subscribe to **Issues, Issue comment, Pull request, Pull request review, Check suite, Check run, Workflow run** and **Push**. GitHub's **Recent Deliveries** tab should show `202` answers.

5. **Point orch at it** in `~/.orch/config.yml`, then restart orch and approve the Touch ID prompt for the token:

   ```yaml
   relay:
     url: https://relay.example.com
     token: passbox:orch/relay-token
   ```

### What orch does with events

orch opens a websocket to `<url>/ws` with the token and keeps a cursor, so it resumes where it stopped after a restart. The log shows `relay stream connected` when the stream is up.

An event is a hint. orch never uses the payload as data: it reads the item the event names from GitHub, through the endpoint for that item, and runs the step the sync runs for it. The trusted-author and duplicate-title checks apply as on the sync. Only the cluster leader acts on events, as it is the only node that syncs. After the step, the tick runs at once, so routing, dispatch, the CI gate and merges see the change.

| Event | orch |
|---|---|
| `issues` opened, edited, reopened, labeled, unlabeled and other actions | Reads that issue alone and upserts it through ingest |
| `issues` closed | Releases tasks waiting on that issue, since a merged orch PR closes its issue, then syncs that one repository |
| `issues` deleted, transferred | Syncs that one repository |
| `issue_comment` | Runs the mention and slash-command scan of that repository, from its mention cursor |
| `pull_request`, `pull_request_review`, `pull_request_review_comment`, `pull_request_review_thread` | Reads that PR and runs the merge check and the review step for the task that owns it |
| `check_run`, `check_suite`, `workflow_run` (`completed`) | The same for each PR the check lists. A check with no PR only wakes the tick. Other actions are ignored |
| `push` to the default branch | The merge check and the review step for every task with a PR in that repository, since they may be behind. A push to another branch only wakes the tick |
| Any other event | Syncs that one repository |
| A truncated event (payload over 1 MB) | The event and repository still say where to look: `issues` reads the open issues of the repository, `issue_comment` and `push` act as above, the rest sync that one repository |

An event that names no number syncs that one repository. An event and the sync never run for the same project at once.

### Reconciliation

With `gh.app.id`, a private key and `relay.url` all set, the full sync of every project runs every `engine.reconcile_interval` (600 seconds) while the relay is connected. It catches what no event announced. The schedule:

| State | Full sync |
|---|---|
| Relay connected | Once on connect, then every `engine.reconcile_interval` |
| Relay disconnects | Once at once, then every `engine.sync_interval` until it connects again |
| Relay reports a gap (it dropped events orch never read) | Once at once |
| A node becomes the cluster leader | Once at once |
| No App or no relay | Every `engine.sync_interval`, and each relay event starts a full sync, as before |

The tick (routing, dispatch, recovery, merges of approved tasks) keeps `engine.tick_interval` in every state.

Costs:

- A change that sends no event, or whose event is lost, is seen at the next reconciliation pass, up to `engine.reconcile_interval` later. The App has no event for blocked-by links between issues, so a dependency change waits for that pass.
- More paths reach ingest and the review step, so both must stay safe to run twice for the same item.
