# paseo-router

paseo-router is a small local daemon that watches the Paseo daemon on this Mac. When a Claude or Codex subscription runs out in the middle of a task, it continues the same Paseo conversation on the other provider at the same capability tier. If both subscriptions are out, it waits for the earliest reset and then continues. It does not create conversations, replace Paseo's UI, or add a model framework; it only sends messages that Paseo already supports.

## Everyday use

- `paseo-router status`: daemon state, subscription usage, interrupted conversations, recent recoveries.
- `paseo-router providers`, `models`, `sessions`: usage windows and reset times, models per tier, and conversations with their provider, model and tier.
- `paseo-router queue`: interrupted conversations, what each is waiting for, and whether it needs you.
- `paseo-router pause` / `resume`: stop or restart all automatic actions.
- `paseo-router retry <id>`: release a conversation marked "NEEDS YOU" (for example after you checked a cut-off tool).
- `paseo-router cancel <id>`: stop recovering a conversation.
- `paseo-router logs [n]`: last n log lines (default 40).
- `paseo-router doctor`: checks the config, the launchd service, the daemon, the Paseo version, and whether each provider's usage can be read.

`<id>` may be a unique prefix of the conversation ID.

Opt one conversation out, from the Paseo CLI:

    paseo agent update <id> --label paseo-router=off

Force a tier for one conversation:

    paseo agent update <id> --label paseo-router.tier=architect

Exclude whole directories with `exclude_paths` in `config.toml` (conversations whose working directory is under one of these paths are never touched). Background and internal agents are always excluded.

## Turning it off

- Temporarily: `paseo-router pause`. The state survives restarts until `paseo-router resume`.
- Observe only: set `enabled = false` in `config.toml`, then `paseo-router restart`. Failures are still classified and logged as `dry_run.would_resume`, but nothing is sent and profiles are not changed.
- Permanently: `paseo-router uninstall`. It stops the service, removes the three profiles it created (if Paseo is reachable; otherwise it says to remove them in Paseo's settings), and deletes the launchd plist and the binary. Config and state remain.
- Dry run in the foreground: `paseo-router run --dry-run` logs decisions without sending. It takes the same lock as the service, so stop the service first:

      launchctl bootout gui/$(id -u)/com.leoaudibert.paseo-router

## How it works

Modules in `src/`:

| Module | Role |
| --- | --- |
| `main.rs` | CLI, daemon loop, reconnect with backoff, lock file, command files |
| `client.rs` | Paseo WebSocket protocol: hello, requests, event subscriptions |
| `model.rs` | Parsing of agents, timelines, usage reports; error classification; tiers; time conversion |
| `engine.rs` | Decisions: quota, failure handling, routing, recovery, profiles. Takes time as an argument and is tested with a mock Paseo |
| `state.rs` | State file, written atomically (temp file, sync, rename) |
| `config.rs` | `config.toml` loading and validation; built-in defaults from `config.default.toml` |
| `install.rs` | launchd plist, install, restart, uninstall |

The router connects to `ws://127.0.0.1:6767/ws` (loopback only) and requires Paseo 0.23.0 or later with provider switching. It subscribes to `agent_update` and `usage_report_changed` events, so it reacts without polling. Timers stop while the Mac sleeps; a jump in the wall clock triggers a full re-read.

Flow from failure to continuation:

1. An agent update reports the conversation in `error` (or `closed` with an error attention reason). The router queues it for inspection and re-checks briefly if Paseo has not yet written the error entry.
2. It reads the end of the conversation timeline. If the agent is still busy, or this failure was already settled, it stops.
3. The last entry must read `[System Error] ...` followed by `code: <code>`. Codex quota errors use `code: usageLimitExceeded`; Claude quota errors use `code: rate_limit` with "hit your ... limit". The code gives the category (see the policy table).
4. Failures older than `max_failure_age_hours` (24) or from before the router first started are settled without action.
5. For quota and rate-limit failures, usage is refreshed with `forceRefresh`. A rate limit that usage shows as spent is treated as a quota failure.
6. A quota failure is recorded with the reset time, or "now" if usage has not yet caught up (the provider is then blocked for 15 minutes). Transient failures get a retry time with backoff.
7. When due, the conversation is read again. If it has moved on (new turn, different epoch or sequence, archived, different provider), the recovery is dropped. Pending permission requests and cut-off tools hold it for you.
8. The router picks a target (see section 6). If none is ready, it waits until the earliest reset plus a 30-second margin.
9. The state is written to disk before anything is sent.
10. The continuation is one `send_agent_message_request` with `activeTurnBehavior: "queue"`, a message ID of the form `paseo-router:<epoch>:<seq>:<provider>`, the text "[paseo-router] ... Continue my last request ...", and a `providerSwitch` block when the provider changes. Paseo keeps a receipt per conversation and message ID, so a repeat after a crash is not delivered twice.
11. The recovery stays "Sent" until the conversation is seen running (checked again after 30 seconds, up to three attempts). Then it is confirmed and removed.

## Failure policy

| Category | Codes | What happens |
| --- | --- | --- |
| Quota | `usageLimitExceeded`; `rate_limit` with "hit your ... limit" | Same tier on whichever provider has quota (the routing strategy sets the order); otherwise wait for the reset |
| Rate limit | `rate_limit`, `rateLimitExceeded` | Treated as quota if usage shows the subscription spent. Otherwise retried on the same provider with backoff (starts at 2 minutes, doubles, capped at 1 hour), only if `retry_transient` is true. Three recoveries in an hour: needs you |
| Outage | `overloaded`, `server_error`, connection and stream failures, and similar | Same as rate limit |
| Auth | `authentication_failed`, `unauthorized`, `oauth_org_not_allowed` | Not resumed; logged for you to fix |
| Billing | `billing_error` | Not resumed |
| Context | `contextWindowExceeded`, `model_context_window_exceeded` | Not resumed |
| Other | any other code | Not resumed |
| User cancel | `paseo-router cancel` | Recovery dropped; the same failure is not picked up again |
| Pending permission | a permission request is waiting | Needs you; released by `paseo-router retry <id>`. If you continue the conversation yourself, the recovery is dropped |
| Cut-off tool | a tool call of the interrupted turn never reported a result | Needs you; `paseo-router retry <id>` after you have checked the outcome |
| User continues | you send a message to the conversation yourself | Recovery dropped |

Limits: at most `max_failovers_per_hour` (10) provider switches and `max_recoveries_per_conversation_per_hour` (4) recoveries per conversation per hour. A quota block on a provider lasts until its reset, or 15 minutes if the router only knows from a refusal.

## Tiers and permission modes

Tiers are `architect`, `worker` and `mechanical`. A conversation's tier comes from the `paseo-router.tier` label if set. Otherwise it is found from the model: an exact match in `models`, or a family name match in `families`. The defaults are: architect = Claude Opus or Fable, Codex Astra; worker = Claude Sonnet, Codex Sol or Terra; mechanical = Claude Haiku, Codex Luna.

`"auto"` in `models`, or a named model Paseo no longer offers, means the first family listed for the tier (in config order) that Paseo offers, choosing the highest version number. Model IDs containing `[` are skipped in the family search. Reasoning effort comes from `reasoning`, and is dropped if the target model does not offer it. When a conversation returns to a provider it used before, its earlier model and effort are reused if they are in the same tier.

Permission modes are carried over only through `mode_from`. A mode with no entry for the target provider blocks the switch, so a Claude conversation in `plan` or `default` mode waits for the reset rather than switching. The config states this rule explicitly: permission modes never gain access. Resuming on the same provider keeps the conversation's own mode.

## Changes made to Paseo

- Three agent profiles in `~/.paseo/config.json`: `paseo-router-architect`, `paseo-router-worker`, `paseo-router-mechanical` (names architect, worker, mechanical). They point at an available provider and are refreshed when usage changes or every 15 minutes. Set `[profiles] manage = false` to stop this.
- The original file is backed up at `~/.paseo/config.json.before-paseo-router`.
- No Paseo plugin is installed, and remote access is not changed.

## Files and paths

| Item | Path |
| --- | --- |
| Config | `~/Library/Application Support/paseo-router/config.toml` (created on install from the defaults) |
| State | `~/Library/Application Support/paseo-router/state.json` |
| Lock | `~/Library/Application Support/paseo-router/lock` |
| Command files | `~/Library/Application Support/paseo-router/commands/` |
| Log | `~/Library/Logs/paseo-router/router.log` (rotated to `router.log.1` at 5 MB) |
| Stderr | `~/Library/Logs/paseo-router/stderr.log` |
| launchd plist | `~/Library/LaunchAgents/com.leoaudibert.paseo-router.plist` |
| Binary | `~/.local/bin/paseo-router` |

`PASEO_ROUTER_HOME` overrides the config and state directory and the log location.

Edit `config.toml`, then run `paseo-router restart`.

## Measurements

Installed service on this Mac, 2026-12-29, Paseo 0.23.0, connected, with one conversation streaming:

| | Measured |
| --- | --- |
| Memory | 2.9 MB RSS, 1.8 MB physical footprint |
| CPU | 0.0% over 25 s, 0.01 s in total since start |
| Context switches | 113 since start, about a minute |
| Threads / child processes | 1 / 0 |
| Binary | 935 KB, no runtime dependencies |
| Startup | connected within the same second; `paseo-router queue` finishes in under 10 ms |

With no events the daemon wakes once a minute, to notice sleep and CLI requests.

Integration tests against the live Paseo with disposable conversations, using a Codex window that was already spent:

- Codex `gpt-6-luna` was refused. The same conversation continued on `claude-haiku-5-5` within a second and finished the task once.
- With the exhaustion threshold set to 1%, both providers counted as spent and the conversation waited. The router was killed with `kill -9` and restarted with the normal threshold, and `retry` then continued the conversation.

## Known limitations

- Not yet seen live: a Claude limit moving a conversation to Codex, and an unattended resume at a real reset. Only mock tests cover them.
- Paseo hands over at most the last 80 history items, within a size budget, when it switches provider. Older context is dropped.
- Paseo's protocol is internal. An update can break the router; `paseo-router doctor` and the log show it.
- A Mac that is asleep resumes nothing. The router catches up within about a minute of waking.
- Stop does nothing on a conversation that already failed, so it does not cancel a wait. Archive the conversation, send a message, or use `paseo-router cancel`.
- If a parent agent reacts to a failed worker by starting another, the failed worker may also be continued.
- When only a model-specific window (such as an Opus weekly limit) is spent, the router uses the other provider. It does not try another model of the same provider.
- A Paseo daemon that requires a password is not supported.
- `retry` and `cancel` can take up to a minute to be picked up.

## Development

    cargo test
    cargo build --release
    target/release/paseo-router install

`install` copies the running binary to `~/.local/bin/paseo-router`, writes the plist, and starts the service.
