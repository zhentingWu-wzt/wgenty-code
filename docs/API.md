# API Reference

Wgenty Code provides multiple integration interfaces.

## CLI

```bash
wgenty-code <subcommand> [options]
```

Full CLI reference: `wgenty-code --help`

### Subcommands

| Command | Description |
|:--------|:------------|
| `repl` | Interactive TUI session |
| `query` | One-shot query |
| `config` | Configuration management |
| `mcp` | MCP server management |
| `plugin` | Plugin management |
| `memory` | Memory and session management |
| `skills` | Skills management |
| `sandbox` | Sandbox control |
| `agent` | Run agent subcommand |
| `init` | Initialize project |
| `daemon` | Start HTTP daemon; `daemon status` / `daemon stop` inspect and stop it |

## Daemon HTTP API

Start the daemon:

```bash
wgenty-code daemon --port 8371
```

Manage a running daemon (works in any build; reads the discovery/token files
and talks HTTP to the daemon process):

```bash
wgenty-code daemon status   # discovery file state + health probe
wgenty-code daemon stop     # graceful shutdown via POST /api/v1/shutdown
```

All endpoints except `GET /api/v1/health` require `Authorization: Bearer <token>`.
The token is generated at startup and written to `~/.wgenty-code/daemon.token`
(mode `0600`).

`POST /api/v1/shutdown` requests a graceful shutdown (same effect as SIGINT:
in-flight requests finish, then the token/discovery files are removed).
It backs `wgenty-code daemon stop` and answers `{"shutting_down": true}`.

### Session event stream (resume / replay)

`GET /api/v1/sessions/:id/events` — SSE stream of one session's run events.
Each event is a JSON envelope `{seq, session_id, run_id, kind, data}`; `seq`
is monotonic within a session (across runs), starting at 1.

- **Without `after`** (default): live-only — events published before the
  subscription are not delivered.
- **With `after=<seq>`**: the server replays buffered events with
  `seq > after` in order, then attaches live; live events already replayed
  are dropped at the seam (dedup by `seq`). `after >= latest` attaches live
  directly.
- **`sync_lost`**: if `after` fell out of the replay buffer window (evicted)
  or the buffer is empty (e.g. after a daemon restart — the buffer is
  in-memory only), the connection receives a control event
  `{seq: 0, kind: "sync_lost", data: {reason: "evicted", latest_seq}}`.
  If a live subscriber falls behind the broadcast window, that connection
  alone receives `{reason: "lagged", ...}`; other subscribers are unaffected.
  The stream stays open in both cases.
- **Recovery convention**: on `sync_lost` the client must do a full
  `GET /api/v1/sessions/:id`, realign on the latest persisted state, then
  re-subscribe (without `after`, or with the newest known seq).

Buffer capacity: `daemon.event_buffer_capacity` (default 1024). Keep-alive
comment every 15s.

### Global event stream

`GET /api/v1/events` — daemon-wide (cross-project) SSE stream, live-only.
Envelope `{seq, kind, data}`; `seq` is monotonic across the daemon process
and is **not** resumable after a restart. Arrival order is not guaranteed to
equal `seq` order with concurrent publishers — clients must sort/dedup by
`seq`. Kinds: `todos_changed`, `background_result`, `mode_changed`,
`model_changed`, `task_group_result`, `config_changed`, `needs_you_changed`,
`automation_changed`, `automation_run_changed`.

There is no replay: on (re)connect or after lag, realign via the plain GET
endpoints (`GET /api/v1/todos`, `GET /api/v1/background/results`, ...).
Background results are retained (capacity 256) and `GET
/api/v1/background/results` returns a snapshot without draining, so every
client can query results produced while it was offline.

### Session versioning

`PUT /api/v1/sessions/:id` accepts an optional `expected_version` (optimistic
concurrency guard):

- omitted → legacy last-write-wins;
- matching → write succeeds and `version` advances by 1;
- stale → `409` with `{"error": "version conflict", "current_version": N}`;
  the client re-reads and retries with the fresh version.

The check-and-write is serialized server-side: two concurrent PUTs carrying
the same `expected_version` always produce exactly one success and one 409.

Server-side run saves also advance `version`, so a client holding a pre-run
version always conflicts instead of silently overwriting run output.
New sessions start at `version: 0`; legacy sessions without the field
deserialize as 0.

### Queued user messages (run queue)

One session runs one agent turn at a time. When `POST /api/v1/sessions/:id/run`
finds the run slot busy, the message joins a per-session FIFO instead of
failing (opt out with `"queue": false` in the request body to keep the legacy
immediate-409 contract). A queued submission still answers `202` with
`{"run_id": "<pre-minted>", "queued": true, "queue_position": N,
"message_id": "<queue-entry-id>"}` — the run id
is minted at POST time and the scheduler reuses it verbatim when it starts
the turn, so clients can subscribe and filter on it immediately (no
first-event adoption needed); `message_id` is the handle for the "send now"
and retract endpoints below.

After a run finishes, the daemon-owned scheduler drains pending work in a
fixed order: background results first, then ready task groups, then queued
user messages. Queue depth is capped at 8 per session; beyond that the
endpoint answers `429`.

Queue management:

| Endpoint | Effect |
|:---------|:-------|
| `GET /api/v1/sessions/:id/queue` | `{"session_id", "messages": [{message_id, message, plan_mode, run_id, status}]}` — pending first (FIFO), then steering entries; claimed heads are never listed |
| `DELETE /api/v1/sessions/:id/queue` | drop all queued messages (pending + steering); answers `{"dropped": N}` |
| `DELETE /api/v1/sessions/:id/queue/:message_id` | retract one pending message; `204` or `404` (already started/gone) |
| `POST /api/v1/sessions/:id/queue/:message_id/send` | "send now" (steer): move the message into the ACTIVE run's injection buffer; the next round boundary injects it as a user message. `202` with the fresh queue snapshot, or `409` when no run is active / the message is unknown, claimed, or already steering |

The queue is in-memory: pending messages do not survive a daemon restart.

#### Steering semantics ("send now")

A steered message is injected into the RUNNING turn's next LLM round boundary
(after the current tool call / streaming round completes — not mid-round), as
a user-role message wrapped in a `<steered-user-message>` block. Injection
consumes the queue entry for good. If the run ends before consuming it, the
entry is restored to the FIFO HEAD (still ahead of never-steered messages) —
a message can never be lost by steering. The daemon broadcasts a
`queue_update` session event (payload `{restored, snapshot}`) whenever
steering state changes, so queue views stay in sync without polling. Steered
Plan-mode entries keep `plan_mode` on the queue entry, but injection into a
running turn is a normal steering message — a Plan turn cannot start mid-run;
it would have run as Plan mode had it waited in the FIFO.

### Run-status reconciliation

`GET /api/v1/sessions/:id/run` answers `{"run_id": <string|null>, "queued": N}`:
the session's ACTIVE run id (null when idle) plus how many user messages still
wait in the FIFO. Mid-turn `sync_lost` subscribers (event buffer evicted their
replay window, or the daemon restarted) poll this to decide whether the
awaited turn is still live instead of hanging on a terminal event that fired
inside the lost window. `404` when the session is unknown.

### Turn phase events

`phase_changed` is published on the session event stream at the transitions
thin clients cannot derive from the other events:

| `data` | Meaning |
|:-------|:--------|
| `{"phase": "thinking"}` | run start / prompt assembly / compaction finished |
| `{"phase": "connecting", "attempt": N, "max_retries": M}` | LLM stream open or retry |
| `{"phase": "preparing_tools"}` | model is emitting tool calls |
| `{"phase": "compacting"}` | auto/manual history compaction started |

Clients that derive phases locally keep their derivation as the fallback
(older daemons never send `phase_changed`); when present it is authoritative.
`streaming`/`executing`/`error` remain client-derived from
`content_delta`/`tool_start`/`turn_error`.

### 409 semantics

| Endpoint | Condition | 409 body |
|:---------|:----------|:---------|
| `POST /api/v1/interactions/:id/resolve` | interaction already resolved | `{"resolved": false, "answer": <first answer>}` |
| `POST /api/v1/tools/resolve-permission` | permission already resolved | `{"success": false, "resolved": true, "approved": <first decision>}` |
| `PUT /api/v1/sessions/:id` | stale `expected_version` | `{"error": "version conflict", "current_version": N}` |
| `PUT /api/v1/sessions/:id` | a server-side run is active | `{"error": "run active"}` |
| `POST /api/v1/sessions/:id/run` | a run is already active and `"queue": false` (default queues instead) | plain text message |

Duplicate resolutions never overwrite the first decision and trigger no
second side effect; unknown interaction/permission ids return 404.

**Late answers after a daemon restart.** Both resolve endpoints fall back to
the persistent Needs you inbox (see below) when the live waiter is gone:

| Endpoint | Inbox has `pending` entry | Inbox entry already `resolved` | Neither |
|:---------|:------------------------|:-------------------------------|:---------|
| `POST /api/v1/interactions/:id/resolve` | 200 `{"resolved": true, "late": true, "delivery": "next_turn"}` — the answer is recorded and held in the durable inbox; it is injected as the session's **next-turn user input** (`[needs-you answer] …`) when that session's next turn starts, it does NOT wake the dead turn and does NOT use the bounded in-memory message queue | 409 with the standing answer | 404 |
| `POST /api/v1/tools/resolve-permission` | 200 `{"success": true, "resolved": true, "late": true}` — recorded for audit only; no live tool call is approved and no session rule is learned | 409 with the standing decision | 404 |

### Needs you inbox

Cross-session list of human decisions the agent is waiting on —
`ask_user_question` prompts (`kind: "question"`) and subagent policy `Ask`
approvals (`kind: "permission"`). Entries are persisted to
`~/.wgenty-code/needs-you.json` (0600, atomic rewrite) and survive daemon
restarts. `pending` entries never expire; `resolved` entries are pruned 7 days
after they were **delivered** to the agent (`delivered_at`) — an answered entry
whose session has not run a turn yet is never pruned.

| Endpoint | Description |
|:---------|:------------|
| `GET /api/v1/needs-you?status=pending\|resolved\|all&session_id=` | Entries (default all), `created_at` descending. Each: `{id, kind, session_id, project, summary, payload, status, created_at, resolved_at, resolution}` |
| `GET /api/v1/needs-you/count` | `{"pending": <n>}` |

`payload` is the original `QuestionPayload` / `StructuredApproval` so a
client can render the identical prompt card; for permissions `payload.command`
is truncated to 200 chars (the live prompt still shows the full command).
Answering uses the existing resolve endpoints above.

Every add / resolve / prune publishes a `needs_you_changed` global event:
`{id, kind, status: "pending"|"resolved"|"pruned", session_id, summary}`.
Clients realign by re-reading `GET /api/v1/needs-you` — there is no replay.

Permission modes and approved session rules are scoped per session
(project root): entries set for one session are not visible via
`GET /api/v1/permission-mode?session_id=` of another session. Server-side
callers must always pass `session_id` (omitting it is a 400).

### Automations API

Cron-scheduled prompts with durable definitions, run history, precheck and a
drift-free scheduler. All routes are on the **protected router** — every one
requires `Authorization: Bearer <token>` (a missing or wrong token is a `401`
before the handler runs). User-facing guide: `docs/AUTOMATIONS.md`.

| Method | Path | Success | Body / result |
|:--|:--|:--|:--|
| `GET` | `/api/v1/automations` | `200` | `{"automations": [Automation, …]}` |
| `POST` | `/api/v1/automations` | `201` | the created `Automation` |
| `GET` | `/api/v1/automations/:id` | `200` | one `Automation` |
| `PATCH` | `/api/v1/automations/:id` | `200` | the updated `Automation` |
| `DELETE` | `/api/v1/automations/:id` | `204` | *(empty body)* |
| `POST` | `/api/v1/automations/:id/run` | `202` | the `running` `RunRecord` |
| `POST` | `/api/v1/automations/:id/pause` | `200` | the `Automation` (`enabled: false`) |
| `POST` | `/api/v1/automations/:id/resume` | `200` | the `Automation` (`enabled: true`) |
| `GET` | `/api/v1/automations/:id/runs?limit=N` | `200` | `[RunRecord, …]`, `scheduled_for` desc (`limit` default 200, max 1000) |
| `POST` | `/api/v1/automations/runs/:run_id/rerun` | `202` | the new `running` `RunRecord` |

`/api/v1/automations/runs/:run_id/rerun` is registered before `/:id`, so the
static rerun path is never captured as an automation id.

#### `Automation`

```json
{
  "id": "6f3a…", "name": "standup",
  "when": {"kind": "cron", "expr": "0 9 * * 1-5", "tz": "Asia/Shanghai"},
  "prompt": "summarize yesterday's commits",
  "target": {"kind": "repo", "project": "/repo", "worktree": true},
  "session_policy": "fresh", "report_to": "session",
  "permission_mode": "propose", "enabled": false,
  "precheck": {"cmd": "git status --porcelain --quiet", "timeout_secs": 60},
  "missed_run_grace_minutes": 15,
  "last_run_at": null, "last_session_id": null,
  "created_at": "2026-12-29T01:00:00Z", "updated_at": "2026-12-29T01:00:00Z",
  "created_by": "user"
}
```

`when` is either `{"kind":"cron","expr":"<5-field>","tz":"<IANA>"}` or
`{"kind":"now"}` (a one-shot never scanned by the periodic tick). `target` is
`repo` (`project`, `worktree`), `workspace` (`path`) or `session` (`id`).
`session_policy` is `fresh | reuse`; `report_to` is `session | needs_you | both`;
`permission_mode` is `propose | normal | yolo`.

#### Create / patch request

```bash
curl -sS -X POST http://127.0.0.1:8371/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{
    "name": "standup",
    "when": {"kind":"cron","expr":"0 9 * * 1-5","tz":"Asia/Shanghai"},
    "prompt": "summarize yesterday'"'"'s commits",
    "target": {"kind":"repo","project":"/repo","worktree":true},
    "missed_run_grace_minutes": 15,
    "precheck": {"cmd":"git status --porcelain --quiet","timeout_secs":60}
  }'
# 201 Created
# {"id":"6f3a…","name":"standup",…,"enabled":false,"permission_mode":"propose",…}
```

Create accepts `name`, `when`, `prompt`, `target`, and optionally `enabled`,
`session_policy`, `report_to`, `permission_mode`, `precheck`,
`missed_run_grace_minutes` and `allow_yolo`. Server-owned fields —
`id`, `created_by`, `created_at`, `last_run_at`, `last_session_id`, `runs` —
are **not** request fields: sending them is a `400`
(`deny_unknown_fields`). `PATCH` accepts the same optional fields; `precheck:
null` clears the precheck. `enabled` defaults to `false` and `permission_mode`
to `propose` on create. `permission_mode: "yolo"` requires `allow_yolo: true` in
the same request (also on PATCH, evaluated against the merged definition).

#### Run record

```json
{
  "run_id": "b61a…", "automation_id": "6f3a…",
  "scheduled_for": "2026-12-29T01:00:00Z",
  "started_at": "2026-12-29T01:00:02Z",
  "finished_at": "2026-12-29T01:00:41Z",
  "status": "succeeded",
  "session_id": "540b…", "worktree_path": "/repo/.wgenty-worktrees/6f3a…/b61a…",
  "flags": [], "note": null
}
```

`status` ∈ `running | succeeded | failed | skipped_precheck | cancelled`.
`flags` ⊆ `worktree_fallback | missed_catchup | manual | rerun`. `note` carries
the failure/precheck reason, or `"watch timeout"` when a run's terminal event
never arrived within 24 h.

#### Pause / resume / delete

```bash
curl -sS -X POST .../api/v1/automations/6f3a…/resume -H "Authorization: Bearer $TOKEN"
# 200 {"id":"6f3a…","enabled":true,…}
curl -sS -X POST .../api/v1/automations/6f3a…/pause -H "Authorization: Bearer $TOKEN"
# 200 {"id":"6f3a…","enabled":false,…}
curl -sS -X DELETE .../api/v1/automations/6f3a… -H "Authorization: Bearer $TOKEN"
# 204
```

`DELETE` removes the definition only; the run history (append-only
`runs.jsonl`) is kept and `GET /:id/runs` for a removed definition is `404`.

#### Run now / rerun

```bash
curl -sS -X POST .../api/v1/automations/6f3a…/run -H "Authorization: Bearer $TOKEN"
# 202 {"run_id":"…","status":"running","flags":["manual"],…}

curl -sS -X POST .../api/v1/automations/runs/<failed_run_id>/rerun \
  -H "Authorization: Bearer $TOKEN"
# 202 {"run_id":"<new>","status":"running","flags":["rerun"],
#      "scheduled_for":"<original>",…}
```

`run` bypasses the precheck and stamps `manual`. `rerun` only accepts a
`failed` or `cancelled` run (`409` otherwise), keeps the original
`scheduled_for`, prefixes the prompt with
`本次为补跑，原计划时间为 <scheduled_for>` + a blank line, and returns a fresh
`run_id`.

#### Error responses

Every error is JSON `{"error": "<message>"}` except the `401` below, which is
the auth middleware's plain-text body.

| Status | When |
|:--|:--|
| `400` | Invalid cron/tz/name/prompt/target; a server-owned field (`id`, `created_by`, `runs`, `last_run_at`, …) in the body; a malformed body; `permission_mode: "yolo"` without `allow_yolo: true`; a yolo agent call. **Nothing is written** for a rejected create/patch. |
| `401` | Missing or wrong bearer token on any automation route. The body is the middleware's plain-text `unauthorized: missing or invalid bearer token` (not JSON), like every other protected route. |
| `404` | Unknown automation id; an unknown run id on rerun. |
| `409` | `rerun` for a run that is not `failed` / `cancelled`. |
| `429` | Only `POST /api/v1/sessions/:id/run` (the session FIFO is full, max 8) — an automation's queued prompt never surfaces a `429` to its caller: `run` returns `202` before the prompt is dispatched, and a full target FIFO is recorded as a `failed` run (`note` names `message queue full`). |
| `500` | The definitions file is unreadable or corrupt (the message names the path), or persistence failed. The file is never silently replaced. |

#### Global events

Automation mutations publish on `GET /api/v1/events` (live-only, no replay;
realign via the GET endpoints), sharing the daemon-wide `seq`:

| `kind` | `data` |
|:--|:--|
| `automation_changed` | `{automation_id, action}` — `action` is `created`, `updated`, `paused`, `resumed`, `deleted`, `run`, `rerun` (plus `run_id`, and `source_run_id` on rerun) |
| `automation_run_changed` | `{automation_id, run_id, status, session_id}` — published when a run reaches a terminal status |

A `report_to` of `needs_you`/`both` also publishes a `needs_you_changed` event
for the resolved `automation_result` inbox entry before
`automation_run_changed`.

#### Files

| Path | Content | Perms |
|:--|:--|:--|
| `~/.wgenty-code/automations.json` | `{"version":1,"automations":[…]}` — atomically replaced on every write | `0600` |
| `~/.wgenty-code/automations/runs.jsonl` | Append-only run history, one JSON record per line; last line per `run_id` wins | `0600` |

`~/.wgenty-code` is the daemon's `AppPaths.config_dir` (the `WGENTY_HOME`
override / `$HOME` stand-in in tests). A missing file means empty
definitions/history; a corrupt definitions file is a `500` that never
overwrites it; a corrupt history line is skipped with a warning.

### Connectors API

IM connector status, enable/disable and inbound audit. All routes are on the
**protected router** — every one requires `Authorization: Bearer <token>` (a
missing or wrong token is a `401`). User-facing guide: `docs/CONNECTORS.md`.

| Method | Path | Success | Body / result |
|:--|:--|:--|:--|
| `GET` | `/api/v1/connectors` | `200` | `{"connectors": [ConnectorStatus, …]}` (every known platform, enabled or not) |
| `GET` | `/api/v1/connectors/:platform` | `200` / `404` | one `ConnectorStatus` / `{"error": "unknown connector"}` |
| `PUT` | `/api/v1/connectors/:platform` | `200` / `404` | body `{"enabled": bool}` → updated `ConnectorStatus`; persists to settings.json, updates the live handle, reconciles (hot start/stop; a running connector whose config fingerprint changed is also restarted, e.g. after allowlist/credential edits) and publishes `config_changed` |
| `GET` | `/api/v1/connectors/:platform/audit?limit=N` | `200` / `404` | `{"platform": …, "records": [InboundRecord, …]}` oldest-first (`limit` default 20, max 200) |

`/api/v1/connectors/:platform/audit` is registered before `/:platform` so the
static `audit` segment is never captured as a platform name.

#### `ConnectorStatus`

```json
{
  "platform": "feishu",
  "enabled": true,
  "connected": false,
  "last_event_at": "2026-12-31T10:00:00Z",
  "reconnects": 3,
  "last_error": null
}
```

`connected` is the live WSS state; `enabled && !connected` renders as
"connecting" in the CLI/Web. `last_error` carries the last disconnect reason.

#### `InboundRecord`

```json
{
  "received_at": "2026-12-31T10:00:00Z",
  "user": "ou_alice",
  "chat": "oc_team",
  "thread": null,
  "session_id": "a1b2c3d4-…",
  "status": "accepted",
  "text_digest": "9f2c…"
}
```

`status` is one of `accepted`, `rejected_allowlist`, `rejected_disabled`,
`command`, `ignored_no_mention`, `ignored_unsupported`. `text_digest` is the
lowercase hex SHA-256 of the first 120 chars of the message — the plaintext is
never persisted.

#### Error responses

| Status | When |
|:--|:--|
| `401` | Missing or wrong bearer token (middleware plain-text body, as elsewhere). |
| `404` | Unknown platform on GET/PUT/audit (`{"error": "unknown connector"}`); the platform allowlist is checked before any config write. |
| `500` | Persisting settings.json failed (PUT: the live handle is left unchanged and no reconcile runs), or the audit log could not be read. |

#### Files

| Path | Content | Perms |
|:--|:--|:--|
| `~/.wgenty-code/connectors/sessions.json` | `{"version":1,"sessions":{…}}` chat → session map, atomically replaced | `0600` |
| `~/.wgenty-code/connectors/<platform>/inbox.jsonl` | Append-only inbound audit (one `InboundRecord` per line, digest only) | `0600` |

### Daemon discovery file

`~/.wgenty-code/daemon.json` lets UI processes reuse an already-running
daemon instead of spawning a duplicate:

```json
{
  "port": 8371,
  "token": "<api token>",
  "pid": 12345,
  "started_at": "2026-08-07T00:00:00Z",
  "heartbeat_at": "2026-08-07T00:00:30Z"
}
```

- Written atomically (temp file + rename, mode `0600`) at daemon startup;
  `heartbeat_at` is refreshed every **30s**; the file is removed on clean
  shutdown. The token also stays in `daemon.token` for existing readers.
- A UI process connects to the discovered daemon only when **all** hold:
  the file exists and parses, `token` matches `~/.wgenty-code/daemon.token`,
  and `heartbeat_at` is at most **120s** old. Any failure means the file is
  stale (or belongs to another daemon instance) and the UI falls back to
  spawning its own daemon — a stale file never causes a misconnection.
  `pid` liveness is advisory only; the heartbeat is authoritative.

### Workspace file preview (fs/entries, fs/file)

Read-only file tree + preview endpoints, scoped to **registered workspaces**:
the daemon's main project root, every registered project root, and each
project's linked git worktrees (`git worktree list`). Any `path` that
canonicalizes outside those roots is refused with `403 {"error": "outside
registered workspaces"}` — the daemon is not a general-purpose file server.
Paths that do not resolve return `404`. Symlinks are resolved by
canonicalization, so a link inside a workspace pointing outside is still 403.

`GET /api/v1/fs/entries?path=<dir>` — one-level listing of a workspace
directory:

```json
{
  "current": "/abs/path/to/dir",
  "entries": [
    { "name": "src", "is_dir": true, "size": 192 },
    { "name": "README.md", "is_dir": false, "size": 4096 }
  ],
  "truncated": false
}
```

- Directories first, then files; each group sorted case-insensitively by name.
- Hidden (`.`-prefixed) entries and non-file/non-dir objects (symlinks,
  sockets, fifos) are skipped.
- Collection stops at **2000** entries; `truncated: true` marks a partial
  list. A child whose metadata cannot be read is listed with `size: 0`.
- `400 {"error": "path is not a directory"}` when `path` is a file.

`GET /api/v1/fs/file?path=<file>` — preview a single workspace file. The
size limit is checked against metadata **before** the body is read;
oversized files return `413 {"error": "file too large to preview", "size":
N, "limit": M}` without reading the file.

- Whitelisted extensions `png / jpg / jpeg / gif / webp / svg / pdf` (limit
  5 MiB) stream the raw bytes with the mapped `Content-Type`
  (`image/png`, `image/jpeg`, `image/gif`, `image/webp`,
  `image/svg+xml`, `application/pdf`).
- Everything else (limit 1.5 MiB): the first 8192 bytes are probed for a NUL
  byte and the body is strict-decoded as UTF-8.

```json
{
  "lines": ["fn main() {", "    …", "}"],
  "is_binary": false,
  "version": { "mtime_ms": 1755300000000, "size": 4096 }
}
```

- Text: `lines` is split on `\n` with per-line trailing `\r` stripped (CRLF);
  an empty file yields `"lines": []`.
- Binary (NUL probe hit, or UTF-8 decode failure): the `lines` field is
  omitted and `"is_binary": true` is returned — the frontend branches on it.
- `version` lets the UI detect stale previews (`mtime` in ms + size).
- `400 {"error": "path is not a file"}` when `path` is a directory.

## Configuration File

Path: `~/.wgenty-code/settings.json` (JSON, auto-generated)

Key sections: `models`, `agent`, `prompt`, `plugins`, `storage`, `integrations`.

Notable `agent` keys:

| Key | Type | Default | Description |
|:----|:-----|:--------|:------------|
| `agent.plan_mode` | bool | `false` | Start in plan mode. |
| `agent.client_side_loop` | bool | `false` | When `true`, the TUI defaults to the legacy client-side agent loop. Default `false` = server-side loop (the daemon owns the turn). The `/server-side` command toggles this per session. |

See [WGENTY.md](../WGENTY.md#配置) for the full configuration reference.

## Environment Variables

| Variable | Priority | Description |
|:---------|:---------|:------------|
| `ANTHROPIC_API_KEY` | Highest | Anthropic API key |
| `DASHSCOPE_API_KEY` | — | DashScope API key |
| `DEEPSEEK_API_KEY` | — | DeepSeek API key |
| `API_BASE_URL` | — | Override API endpoint |
| `RUST_LOG` | — | Log level (e.g., `wgenty_code=debug`) |
