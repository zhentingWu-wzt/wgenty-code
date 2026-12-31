# Automations

Automations run a saved prompt unattended on a cron schedule (or once, on
demand) inside a target workspace. Definitions and run history are persisted
under `~/.wgenty-code/` and every management entry point — CLI, protected HTTP
API, Web panel, and the agent's `automation_manage` tool — shares one service.

## Quick start (CLI)

The `automation` subcommands talk HTTP to a running daemon
(`wgenty-code daemon --port 8371`) using the discovery files / bearer token in
`~/.wgenty-code/`.

```bash
# Create a weekday 09:00 Asia/Shanghai automation on a git project.
# New automations are DISABLED by default — the command tells you how to enable.
wgenty-code automation create \
  --name standup --every weekdays --tz Asia/Shanghai \
  --prompt "summarize yesterday's commits" \
  --project /repo --worktree

# Enable it (a human step, on purpose).
wgenty-code automation resume standup

# Inspect / edit / drive / pause / remove.
wgenty-code automation list
wgenty-code automation show standup --json
wgenty-code automation edit standup --prompt "summarize yesterday's PRs"
wgenty-code automation run standup          # Run now — takes effect immediately
wgenty-code automation pause standup
wgenty-code automation remove standup       # definition gone; run history stays

# Run history (newest scheduled_for first); --limit caps the row count.
wgenty-code automation runs standup --limit 20 --json
```

`--every` maps to a five-field cron expression:

| `--every` | cron |
|:--|:--|
| `hourly` | `0 * * * *` |
| `daily` | `0 9 * * *` |
| `weekdays` | `0 9 * * 1-5` |

`--tz` defaults to `UTC` and must be an IANA name (`Asia/Shanghai`,
`America/New_York`, …). Pass `--cron "0 9 * * 1-5"` instead of `--every` for an
arbitrary five-field expression.

Names resolve to a single definition: an exact `id` always wins, then a unique
`name`. If two automations share a name, every mutating command fails with
`ambiguous` and asks for the `id` — never a silent guess.

## Safety defaults

Three defaults exist so an unattended prompt can never quietly take over your
machine:

1. **Disabled by default.** Creating an automation — from the CLI, the HTTP
   API, or the agent's `automation_manage` tool — stores `enabled: false`.
   Nothing fires until a human runs `resume` / flips the Web switch. An agent
   cannot set `enabled` or `created_by` itself — `create` forces `enabled:
   false`, and `resume` from the agent tool is rejected; an agent may only
   `pause`.
2. **Propose by default.** Every automation session starts in the `propose`
   permission mode: read-only work proceeds, and each non-read-only tool call
   stops for a human approval. `normal` is optional; `yolo` is available only
   with the explicit double confirmation described below.
3. **Fresh worktree by default.** A `repo` target creates a new branch
   worktree per run — `automation/<automation_id>/<daemon_run_id>` at
   `<project>/.wgenty-worktrees/<automation_id>/<daemon_run_id>` — and binds the
   run's session to it, so automation output never lands in your main checkout.
   Use `--no-worktree` to opt out.

`yolo` requires **two fields in the same request**: `permission_mode: "yolo"`
*and* `allow_yolo: true`. Omitting `allow_yolo` is a `400` and writes nothing.
`--allow-yolo` supplies the flag on the CLI; the Web form shows its own
confirmation checkbox. An agent call requesting `yolo` is rejected outright.
`allow_yolo` only changes the permission mode of the automation's *session* —
the precheck always stays guardian/hook/sandbox checked (see below).

## Targets

| CLI flag | HTTP `target` | Behaviour |
|:--|:--|:--|
| `--project /repo --worktree` | `{"kind":"repo","project":"/repo","worktree":true}` | New branch worktree per run, bound to the session. Falls back to the project's main checkout and records `worktree_fallback` when the worktree cannot be created (e.g. not a git repository). |
| `--project /repo --no-worktree` | `{"kind":"repo","project":"/repo","worktree":false}` | Run in the project's main checkout. |
| `--workspace /path` | `{"kind":"workspace","path":"/path"}` | Run directly in that directory. |
| `--session <id>` | `{"kind":"session","id":"<id>"}` | Reuse that session. |

`--session-policy fresh` (default) creates a new session every run.
`--session-policy reuse` reuses the automation's `last_session_id`. When the
reused session still has an active run, the prompt joins that session's FIFO
queue — a busy session is never a `409` for an automation.

## Precheck and guardian

A `precheck` is a shell command that runs in the resolved target directory
*before* any session is created:

```bash
wgenty-code automation create --name nightly --every daily --tz UTC \
  --prompt "..." --project /repo \
  --precheck-cmd "git status --porcelain --quiet" --precheck-timeout-secs 30
```

Any non-zero exit, timeout, hook block, guardian denial, or execution error
records the run as `skipped_precheck` — **no session is created and no prompt is
sent**. The precheck always runs through the daemon's own tool executor with a
trusted `ToolContext` whose `effective_mode` is `Normal`, so the guardian,
hooks and sandbox apply exactly as for an agent shell call; a `yolo` automation
does not loosen the precheck. The prompt is passed as the run's message, never
interpolated into a shell command.

## Run now and Rerun

- **Run now** (`automation run <id>` / `POST /automations/:id/run`) starts a run
  immediately. It **bypasses the precheck** and adds the `manual` audit flag.
- **Rerun** (`POST /automations/runs/:run_id/rerun`) is only valid for a
  `failed` or `cancelled` run. It keeps the original `scheduled_for`, adds the
  `rerun` flag, mints a new `run_id`, bypasses the precheck, and prefixes the
  prompt so the model knows the time anchor:

  ```
  本次为补跑，原计划时间为 <scheduled_for RFC3339>

  <original prompt>
  ```

  The first line is exactly `本次为补跑，原计划时间为 <scheduled_for>`, the second
  line is blank, and the original prompt starts on line three.

## Scheduling, grace and missed runs

The daemon owns one scheduler loop: an immediate tick at startup, then one tick
at each UTC minute boundary. A tick fires at most **one** due instant per
automation — the most recent one inside the missed-run grace window — and marks
an overdue-but-caught-up run with `missed_catchup`. Due instants older than the
grace window are not caught up. Deduplication is durable: the scheduler keys on
`(automation_id, due_at_utc)` against the persisted run history, so a **daemon
restart never re-fires an already-recorded due instant**.

`--grace-minutes N` (alias `--missed-run-grace-minutes`) sets that window
(default `0`). One automation failing never blocks the others: each definition
is scanned independently and errors are logged, not fatal.

There is no wake-hook API. Non-firing ticks do nothing; a single ticking minute
loop is the whole contract.

## Run history

Every run appends one JSON line to `~/.wgenty-code/automations/runs.jsonl`
(0600) with the shape:

```json
{
  "run_id": "…", "automation_id": "…",
  "scheduled_for": "2026-12-29T01:00:00Z",
  "started_at": "2026-12-29T01:00:02Z",
  "finished_at": "2026-12-29T01:00:41Z",
  "status": "succeeded",
  "session_id": "…", "worktree_path": "/repo/.wgenty-worktrees/…",
  "flags": [], "note": null
}
```

`status` is one of `running | succeeded | failed | skipped_precheck | cancelled`.
`flags` may contain `worktree_fallback`, `missed_catchup`, `manual`, `rerun`.
Status is decided by the automation run's own terminal session event
(`TurnDone` → `succeeded`, `TurnError` → `failed`, a cancelled run →
`cancelled`); a watch timeout of 24 h records `failed` with `note: "watch
timeout"`. History is append-only and the last line per `run_id` wins, so
deleting a definition keeps its run history; a single corrupt line is warned
about and skipped.

`--limit` caps the list returned by `automation runs` / `GET /:id/runs`
(default 200, max 1000); rows are sorted by `scheduled_for` descending.

## Needs You (optional)

Run history is the source of truth and always written. Setting
`--report-to needs-you` or `--report-to both` additionally posts a **completed**
notification to the Needs You inbox with `kind: "automation_result"` carrying
`automation_id`, `run_id`, `status` and `session_id`. It is a resolved result
notice — never a fake permission request or a pending question, and never a
substitute for the session's run history. `--report-to session` (default) sends
nothing.

## What is deliberately not here

- **No webhook / event triggers.** No HTTP callback, no "on repo push", no
  cross-host scheduling. An automation is a cron schedule (or a one-shot `Now`)
  plus a manual `run`.
- **No RRULE.** The schedule is a five-field cron expression in an IANA
  timezone; `hourly/daily/weekdays` are CLI sugar for three of those.
- **No project-level definition file.** Definitions live in one user-level
  `~/.wgenty-code/automations.json` (0600, atomically replaced); they are not
  checked into a repository.
- **Windows process-tree cleanup is a known limitation.** Precheck timeouts
  signal the shell's process group on Unix; on Windows the child process tree
  cleanup is not covered by these tests and should not be relied on. Windows is
  explicitly out of scope for this release.

## Files

| Path | Content | Perms |
|:--|:--|:--|
| `~/.wgenty-code/automations.json` | Automation definitions (`{"version":1,"automations":[…]}`), atomically replaced | `0600` |
| `~/.wgenty-code/automations/runs.jsonl` | Append-only run history, one JSON record per line | `0600` |

A missing `automations.json` means "no automations". A *corrupt* definitions
file is an actionable error naming the path (500 through the API) — it is never
overwritten with an empty list. A missing `runs.jsonl` means "no history".

## Agent tool

The `automation_manage` tool (`op: create|list|show|pause|resume|remove|run|runs`)
shares the same service. On `create` the daemon forces `enabled: false` and
`created_by: "agent"`, and the tool refuses `permission_mode: yolo` entirely —
the agent must ask a human to enable and confirm the automation.

## See also

- `docs/API.md` — the protected REST endpoints, payloads, error codes and
  global events.
