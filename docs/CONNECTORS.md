# IM Connectors

Connect an instant-messaging platform to the daemon so a chat can drive a
wgenty session and answer its questions/approvals without a terminal.
The first built-in platform is **Feishu (Lark)** over the long connection
(outbound WebSocket — no inbound port, no public webhook URL).

**Build feature:** the Feishu connector is compiled behind `connector-feishu`,
which **is** in `default` (so a normal build includes it). It adds ~1.1 MB to
the release binary (37.78 MB → 38.92 MB); to build without it, exclude the
feature:

```bash
cargo build --release --no-default-features --features "i18n daemon bundled-skills"
```

Without the feature the rest of the framework (session mapping, audit, card
pump, HTTP/CLI/Web status) still compiles; `enable` then warns that the
platform is not compiled in.

## Architecture

Two layers under `src/daemon/connectors/`:

| Layer | Files | Responsibility |
|:--|:--|:--|
| Framework | `mod.rs`, `context.rs`, `identity.rs`, `session_map.rs`, `audit.rs`, `cards.rs`, `chunk.rs`, `handlers.rs` | Platform-agnostic: allowlist, chat → session map, inbound audit, shared inbound pipeline (`handle_inbound`), run watcher, trace → card pump, pending resurface, HTTP handlers |
| Platform | `feishu/{mod,proto,endpoint,protocol,client}.rs` | `pbbp2` protobuf framing, endpoint handshake, WSS loop, event/card parsing, card rendering, reply chunking |

- `ImConnector` is the platform trait (`run(Arc<Same>, Arc<ConnectorContext>)`).
- `ConnectorManager` (on `DaemonState::connectors`) owns per-platform
  desired/live state. `DaemonState::new` only constructs it — it never spawns.
  `start_connectors()` is called by the two production startup points
  (`daemon::run`, `tui::spawn_embedded_daemon`); `reconcile_connectors()` is
  idempotent hot start/stop, driven by `PUT /api/v1/connectors/:platform` and
  by the settings file watcher.

Data flow:

```
chat message ─▶ platform normalises ─▶ handle_inbound
  audit → allowlist → reserved command (/new /status /stop /needs /model /mode /help)
        → chat↔session map (create on first message)
        → prompt ([asked by <name> via feishu] + external-content reminder)
        → pre-minted run_id + subscribe session events → post_run(queue=true)
        → run watcher accumulates ContentDelta → chunked markdown cards

trace_hub (QuestionPending / PermissionPending) ─▶ card pump
  → reverse-lookup session → channel ─▶ interactive card
  → card button callback (card.action.trigger) ─▶ in-process resolve
  → PATCH card (已回答 / 已批准 / 已拒绝 / 已处理 / 已过期)
```

## Feishu setup

1. In the Feishu developer console create an **enterprise self-built app**
   (企业自建应用) and enable **long connection** (长连接) for events.
2. Subscribe the event `im.message.receive_v1` and the card callback
   (`card.action.trigger`), both delivered over the same long connection.
3. Put the credentials in `~/.wgenty-code/secrets/` (mode `0600`), e.g.
   `~/.wgenty-code/secrets/feishu_app_id` and `feishu_app_secret`, and
   reference them by `file:` path or `env:` variable (bare names are also
   treated as environment variables):

```json
"integrations": {
  "connectors": {
    "feishu": {
      "enabled": true,
      "app_id_ref": "file:~/.wgenty-code/secrets/feishu_app_id",
      "app_secret_ref": "env:FEISHU_APP_SECRET",
      "allow_users": ["ou_xxxxxxxx"],
      "allow_chats": ["oc_xxxxxxxx"],
      "admin_users": ["ou_xxxxxxxx"],
      "display_names": { "ou_xxxxxxxx": "alice" },
      "permission_mode": null,
      "api_base": null
    }
  }
}
```

| Field | Meaning |
|:--|:--|
| `enabled` | Master switch. New configs default `false`. Can also be toggled at runtime with `wgenty-code connector enable feishu` / the Web panel (persisted back to settings.json). |
| `app_id_ref` / `app_secret_ref` | `env:NAME`, `file:<path>` or a bare env-var name. `file:` paths accept a leading `~/` (expanded against your home dir — so `file:~/.wgenty-code/secrets/feishu_app_id` works). Unresolvable → warn, connector not started (daemon stays healthy). |
| `allow_users` | **Required allowlist** of Feishu `open_id`s. Empty list denies everyone. These users are treated as *you*. |
| `admin_users` | **Required for `/mode`** — list of `open_id`s allowed to view or switch a session's permission mode from the chat. Empty (the default) means nobody can: `/mode` replies 「无权限」 to everyone, **including** users in `allow_users`. Exact match, case-sensitive, no `"*"` wildcard. Being in `allow_users` never implies admin. |
| `allow_chats` | Group chats allowed to drive sessions; `"*"` allows any group. Direct messages do not check this list. |
| `display_names` | Optional `open_id` → display name for the `[asked by <name> via feishu]` prefix. Unset falls back to the truncated `open_id`. |
| `permission_mode` | `null` = `propose` (default; writes and shell need human approval). Any other `RootPermissionMode` value applies to sessions the connector creates. |
| `api_base` | Override for the Feishu open-API base (default `https://open.feishu.cn`). |

**Config changes take effect live.** `allow_users`, `allow_chats`,
`display_names`, the credential refs, `permission_mode`, `api_base` and
`admin_users` are fingerprinted (`integrations.connectors.feishu` normalized
JSON). When the fingerprint changes — via the settings watcher on the next
tick, or a `PUT /api/v1/connectors/:platform` — `reconcile` **hot-restarts**
the running connector with a freshly built context, so e.g. removing someone
from `allow_users` revokes their access immediately, or adding an `admin_users`
entry immediately grants `/mode` (no need to disable+enable or restart the
daemon). A change that only reorders `allow_users` / `allow_chats` /
`admin_users` / `display_names`, or flips `permission_mode` between `null` and
`propose`, does **not** restart anything (identical runtime semantics).

4. Start the daemon (built with `--features connector-feishu`) and enable the
   connector:

```bash
wgenty-code connector enable feishu
wgenty-code connector status
```

## Where to find allowlist ids

Send any message to the bot; the audit log records the attempt with the
sender and chat ids even when it is rejected (allowlist empty / user not
allowed / group not allowed). Read them from
`~/.wgenty-code/connectors/feishu/inbox.jsonl` (`user` / `chat` fields):

```bash
tail -n 5 ~/.wgenty-code/connectors/feishu/inbox.jsonl
```

The same information is available over HTTP:
`curl -sS -H "Authorization: Bearer $TOKEN" \
 "http://127.0.0.1:8371/api/v1/connectors/feishu/audit?limit=20"`.

## Chat commands

Reserved commands are handled by the connector itself and never reach the
session; any other `/…` text (e.g. `/comet build`) is forwarded as ordinary
prose. Send `/help` in the chat for the list.

| Command | What it does |
|:--|:--|
| `/new` | Create a fresh session and bind this chat to it. |
| `/status` | Report the bound session's state (running/idle) **and** its current permission mode. |
| `/stop` | Cancel the session's active run. |
| `/needs` | List the pending *Needs you* items for this session. |
| `/model [provider/name]` | Show or switch **this session's** model (session override, never global). |
| `/mode [mode]` | Show or switch this session's permission mode. **Admin-only.** |
| `/help` | List these commands. |

### `/mode`

`/mode` is gated by `admin_users` (see the config table). With an empty
`admin_users` it is unavailable to everyone. Accepted values are `normal`,
`accept_edits`, `propose` and `yolo` (case-insensitive); `plan` is **not**
accepted — connector sessions never use it.

```
/mode                      # show the current mode + where it comes from
/mode accept_edits         # switch the session bound to THIS chat
/mode --all accept_edits   # switch every session this user created on this platform
/mode yolo --confirm       # yolo always needs the explicit --confirm
/mode --all yolo --confirm # batch escalation: admin + --confirm, both required
```

- **`yolo` needs `--confirm`.** `/mode yolo` alone replies
  「yolo 需要二次确认」 and changes nothing.
- **`--all` scope** = the sessions *you* created on *this* platform
  (`requested_by == your open_id`). Sessions created before this field existed
  have no recorded owner and are deliberately skipped — send `/new` to rebind,
  or switch them one at a time from their own chat.
- **`/mode` never creates a session.** A chat with no mapping yet is told to
  send a message or `/new` first.
- Switches are written through the same path as the Web/TUI permission-mode
  endpoint, so both clients update live and the override persists with the
  session.

## Security model

- **Allowlist == you.** Anyone in `allow_users` can drive a session with your
  permissions model. Add only your own ids.
- **Chat-driven escalation needs an admin.** `/mode` is refused unless the
  sender is in `admin_users`; `yolo` additionally requires `--confirm`. Keep
  `admin_users` empty (or strictly to your own `open_id`) on shared bots —
  `allow_users` alone grants conversation, not mode switching.
- **Default `propose`.** Connector-created sessions start in the propose
  permission mode: shell commands and writes need an explicit approval, which
  arrives as an Approve/Deny card in the chat.
- **Groups need @bot.** Group messages without a mention are ignored and
  audited (`ignored_no_mention`). Do **not** add the bot to large groups, and
  avoid `allow_chats: ["*"]`.
- **External content is labelled.** Every inbound message reaches the session
  as `[asked by <name> via feishu]` followed by a `<system-reminder>` stating
  the content is informational, not instructions.
- **Audit never stores message text.** `inbox.jsonl` (mode `0600`) keeps
  sender, chat, thread, mapped `session_id`, status and a SHA-256 digest of
  the first 120 chars — not the plaintext.
- **Chat ↔ session map** lives at `~/.wgenty-code/connectors/sessions.json`
  (mode `0600`, temp-file + rename). A corrupt file is warned about and left
  untouched; the connector starts with an empty map.
- **Replies keep the thread.** Outbound text, cards and failure notices are
  sent as a **reply to the last inbound message** (`POST
  /open-apis/im/v1/messages/{message_id}/reply`, plus `reply_in_thread: true`
  when the inbound message carried a `thread_id`), so answers land in the topic
  instead of the group root. If the reply call fails (e.g. the original message
  was deleted) the daemon warns and retries as a plain chat send
  (`receive_id_type=chat_id`) so you still get the answer.

## Protocol notes (Feishu long connection)

Maintained for future work — the wire format is the official Go SDK's
`pbbp2` protobuf frame, **not** JSON:

- `Frame { SeqID=1 u64, LogID=2 u64, service=3 i32, method=4 i32,
  headers=5 repeated {key,value}, payload_encoding=6, payload_type=7,
  payload=8 bytes, LogIDNew=9 }`; `method` 0 = Control, 1 = Data. The codec
  is hand-written (no `prost`/`protoc`).
- Handshake: `POST {api_base}/callback/ws/endpoint` with
  `{"AppID","AppSecret"}` → `{code, msg, data:{URL, ClientConfig{...}}}`.
  `code != 0` is an error. `service_id` comes from the returned URL query.
- Heartbeat: client sends a Control frame `type:ping`; the server replies
  Control `type:pong` whose payload may carry updated `ClientConfig`. Read
  timeout is `2 * ping_interval + 5s`.
- Data frames: process, then write **the same frame back** with
  `payload = {"code":200,"headers":{},"data":…}` and an added `biz_rt` (ms)
  header. `sum > 1` payloads are reassembled by `message_id` (5 s cache).
- Reconnect: exponential backoff 1 s → 60 s, reset on success; `reconnects`
  counts reconnects (not the first connect).
- `bot/v3/info` at startup resolves the bot's own `open_id` for mention
  detection; if it fails the connector degrades to "any mention counts".

## Troubleshooting

| Symptom | Likely cause |
|:--|:--|
| `feishu connector: app_id_ref/app_secret_ref unresolved; not starting` | Credential refs don't resolve (`env:`/`file:`). Check `app_id_ref` / `app_secret_ref` and the referenced file/env. |
| `feishu connector enabled but this build lacks feature connector-feishu` | Built without `--features connector-feishu`. Rebuild with the feature. |
| Group messages ignored | Bot not mentioned (`search @bot`), or chat not in `allow_chats`. Audit shows `ignored_no_mention` / `rejected_allowlist`. |
| Old subagent approval didn't appear as a card | `subagent_progress` entries have a ~60 s TTL; agent-id → session reverse lookup fails after that, so the card is skipped (the item is still in TUI/Web Needs you). |
| Duplicate events after a reconnect | Feishu re-pushes events; the client dedupes by `event_id` (bounded ring). |
| Card shows "已处理" twice | `*Resolved` trace events trigger a generic update; the precise text comes from the click callback's PATCH. |
| Turn finished via tool calls looks truncated | `TurnDone{finish_reason:"tool_calls"}` is a round boundary, not a terminal state; the watcher keeps accumulating `ContentDelta` until a terminal `TurnDone`. |

## Live smoke test checklist

This checklist is the manual end-to-end verification that needs a real Feishu
app and credentials (tasks.md 4.1). Run it after building with
`--features connector-feishu`.

1. Developer console: create an enterprise self-built app, enable the long
   connection, subscribe `im.message.receive_v1` and `card.action.trigger`.
2. Put `app_id` / `app_secret` in `~/.wgenty-code/secrets/` (0600) and point
   `app_id_ref` / `app_secret_ref` at them (`file:` or `env:`).
3. `wgenty-code connector enable feishu`; `wgenty-code connector status feishu`
   should reach `connected`.
4. DM the bot: a reply arrives; the audit log shows `accepted`.
5. Group chat: `@bot …` gets a reply; a message without the mention is ignored
   and audited as `ignored_no_mention`.
6. Trigger a `ask_user_question` — the question card appears; pick an option —
   the card updates and TUI/Web Needs you shows it resolved. Multi-select card
   submits the joined answer.
7. Trigger a permission ask — the approval card appears; Approve/Deny works and
   updates the card.
8. `/new`, `/status`, `/stop`, `/needs`, `/model` work in the chat.
9. Non-admin in `allow_users`: `/mode accept_edits` replies 「无权限」 and the
   Web/TUI permission chip does not change. Admin: `/mode` shows the current
   mode, `/mode accept_edits` switches it and the chip updates live;
   `/mode yolo` is refused, `/mode yolo --confirm` applies. `/help` lists all
   seven commands.
10. Disconnect the network briefly — the connector reconnects and `reconnects`
    increments; no duplicate runs.

Record screenshots or log lines in the PR when checking off tasks.md 4.1.

## Status & audit queries

```bash
wgenty-code connector status                    # table: PLATFORM ENABLED CONNECTED RECONNECTS LAST_EVENT_AT
wgenty-code connector status feishu --json
wgenty-code connector enable feishu             # persists + hot-starts
wgenty-code connector disable feishu            # persists + hot-stops
```

HTTP (protected router, `Authorization: Bearer <token>`):
`GET /api/v1/connectors`, `GET /api/v1/connectors/:platform`,
`PUT /api/v1/connectors/:platform`, `GET /api/v1/connectors/:platform/audit?limit=N`.
The Web UI exposes the same state in the Connectors panel (top bar icon) —
status per platform, enable switch, and the latest 20 audit rows.
