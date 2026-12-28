---
comet_change: needs-you-core
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-28-needs-you-core
status: final
---

# Needs You Core — Technical Design

> Status: design confirmed (2026-12-27). Canonical requirements live in
> `openspec/changes/needs-you-core/specs/`; this document records the
> implementation design, trade-offs, and test strategy.

## 1. Problem

Unattended runs must be able to **wait for a human**. Today they cannot:

- `InteractionBridge` and `PermissionBridge` are pure in-memory: a daemon
  restart loses every pending question and approval.
- Questions have no list endpoint; after a Web/TUI refresh a blocked question
  may never be seen again and the turn hangs forever.
- `PermissionBridge` fails closed on timeout (deny), so a sleeping/offline
  human silently rejects the task.

This change delivers the persistent inbox **core**: storage, bridge hooks,
read endpoints, change events, and restart-recovery. Client UIs (TUI/Web
panels) live in `needs-you-clients`; the IM connector consumes these
endpoints directly.

## 2. Verified Code Facts

- `InteractionBridge` (`src/daemon/interaction_bridge.rs:118`): `inner:
  Mutex<HashMap<String, PendingEntry>>`, `resolved: Mutex<VecDeque<..>>` ring
  (256) for 409. `request()` (:132), `pending()` (:171), `resolve()` (:182)
  returning `ResolveOutcome::{Resolved, AlreadyResolved, Unknown}`. No timeout.
- `PermissionBridge` (`src/teams/permission_bridge.rs:92`): `std::Mutex`
  inner + resolved ring + `default_timeout`. `request_with_timeout` (:123)
  enqueues, waits, then **always** calls `finish()` (:191) — normal resolve
  and timeout deny share this cleanup. `request_indefinite` (:150) for root
  loops. `finish` does NOT distinguish timeout from resolve.
- `DaemonState` owns `global_event_hub: GlobalEventHub` (`state.rs:909`,
  created :1058). `GlobalEventKind` is a simple enum (`global_events.rs:31`);
  contract: live-only, clients realign by re-reading GET endpoints.
- Resolve handlers (`handlers/permissions.rs:31/84`) already map bridge
  `Unknown` → 404 and `AlreadyResolved` → 409. The store fallback plugs into
  the `Unknown` branch.
- Periodic task: `daemon/mod.rs:78-83` runs `cleanup_stale_subagent_sessions`
  every 30s. Prune hooks here (every 20 ticks = 10 min).
- Dependency rule: `teams/` must not depend on `daemon/`.
- Steer mechanism: `post_steer_queued_message` / `SteerInbox` queue a message
  into the session's FIFO, consumed at the next round boundary.
- Multiple daemon instances can run concurrently today (one per project)
  until `daemon-service-install` collapses to a single instance.

## 3. Goals / Non-Goals

**Goals**
- Pending entries survive daemon restart and remain answerable.
- Global read endpoints + change event so any client (IM, TUI, Web) can see
  and act on everything awaiting a human.
- Bridge blocking / 409 / timeout semantics unchanged; dependency direction
  unchanged.

**Non-Goals**
- No reassign, cross-host aggregation, or advanced search beyond
  status/session filters.
- No change to `PermissionBridge` timeout-deny default (that is
  `unattended-permission-profile`).
- No auto-expiry of pending entries.
- No TUI/Web panel (that is `needs-you-clients`).

## 4. Design

### D1. Storage — single JSON file, write-before-read merge

`src/daemon/needs_you.rs`:

```rust
pub struct NeedsYouEntry {
    pub id: String,                 // == request_id
    pub kind: NeedsYouKind,         // Question | Permission
    pub session_id: String,
    pub project: Option<String>,
    pub summary: String,
    pub payload: serde_json::Value, // QuestionPayload | StructuredApproval
    pub status: NeedsYouStatus,     // Pending | Resolved
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolution: Option<serde_json::Value>,
}

pub struct NeedsYouStore {
    inner: Arc<RwLock<Vec<NeedsYouEntry>>>,
    path: PathBuf,                  // ~/.wgenty-code/needs-you.json
    hub: GlobalEventHub,            // injected from DaemonState
}
```

API: `new(path, hub)`, `load()`, `upsert_pending(entry)`, `mark_resolved(id,
resolution) -> bool`, `get_pending(id)`, `list(status, session_id)`,
`count_pending()`, `prune(older_than) -> Vec<String>`.

**Write-before-read merge** (decided): `write_atomic()` first re-reads the
disk file, overlays this process's in-memory entries by `id`, keeps entries
the disk has that memory does not (added by another daemon), writes a 0600
temp file in the same directory, then `rename`s. This keeps coexisting
daemons from clobbering each other's entries and preserves restart recovery.
A true lost-update race between two near-simultaneous writers remains
possible without a file lock; accepted for a low-frequency, dozen-entry
workload, and moot once `daemon-service-install` enforces a single instance.

`load()` treats a missing file as empty; parse failure logs a warning and
does not block startup.

### D2. Bridge hook — `Arc<dyn NeedsYouSink>`, `teams` stays independent

`src/teams/needs_you_sink.rs`:

```rust
pub trait NeedsYouSink: Send + Sync {
    fn on_pending(&self, entry: NeedsYouEntry);
    fn on_resolved(&self, id: &str, resolution: &serde_json::Value);
    fn on_pruned(&self, id: &str);
}
```

`NeedsYouEntry` lives here as the protocol-level type (serde). `NeedsYouStore`
implements `NeedsYouSink`; `DaemonState::new` injects it into both bridges via
`with_sink(...)`. Without a sink, behaviour is byte-identical to today.

- `on_pending`: called right after the bridge successfully enqueues a waiter
  (i.e. the moment a human is needed).
- `on_resolved`: called **only** when `resolve()` returns `Resolved` for the
  first time. The timeout-deny path goes through `finish()` and deliberately
  does NOT call `on_resolved` — the entry stays `pending` so a human can still
  answer it later.
- `payload`: `QuestionPayload` JSON for questions; `StructuredApproval` JSON
  for permissions with `command` truncated to 200 chars (design D6 of the
  change). `summary` = question head (≤80 chars) or `human_summary`.

### D3. Restart recovery — store fallback, answer becomes next input

No waiter is recreated on restart (the old turn is gone). Instead the resolve
handlers gain a store fallback:

```
bridge.resolve(id) →
  Resolved      → existing 200 path (+ on_resolved already fired inside bridge)
  AlreadyResolved → 409 (unchanged)
  Unknown       → store.get_pending(id)?
                   yes → mark_resolved + 200
                         kind==Question → post_steer_queued_message(...)
                         kind==Permission → no queue (audit only)
                   no  → 404 (unchanged)
```

**Steer message format** (decided): `[needs-you answer] <question summary,
≤200 chars>\n\n<answer>`. The agent reading the next turn sees what was asked
and what was answered without reconstructing history.

Permission fallback only records the resolution; the original turn is gone so
there is nothing to apply it to, but the record is auditable and the inbox
item closes.

### D4. Endpoints and event

- `GET /api/v1/needs-you?status=pending|resolved|all&session_id=` —
  `created_at` descending.
- `GET /api/v1/needs-you/count` — pending count.
- Both in the protected router.
- `GlobalEventKind::NeedsYouChanged` with payload
  `{ id, kind, status: pending|resolved|pruned, session_id, summary }`. The
  event is an invalidation signal only; clients re-read the GET endpoints
  (existing global-events contract).

### D5. Prune — ride the existing 30s periodic task

In `daemon/mod.rs`'s periodic task, every 20th tick (10 min) call
`store.prune(now - 7 days)`. Only `resolved` entries older than 7 days are
removed; `pending` never expires. Each removed id emits
`NeedsYouChanged { status: "pruned" }`.

## 5. Trade-offs and Risks

| Risk / Trade-off | Decision | Mitigation |
|------------------|----------|------------|
| Multi-daemon concurrent writes to one file | write-before-read merge | low-frequency writes; single instance after #4 |
| `on_resolved` placement vs `finish()` | call in `resolve()` only | timeout-deny keeps entry pending by design |
| Answer after restart cannot wake old turn | answer becomes next user input via steer | agent sees question+answer, reads it next turn |
| Permission fallback has nothing to apply to | record-only | audit trail preserved; next request goes through live bridge |
| `command` may contain secrets | truncate to 200 chars in payload | full command still visible in live prompt |
| Event stream loses events on lag | event = invalidation signal | clients realign via GET (existing contract) |

## 6. Test Strategy

- `needs_you.rs`: 0600 perms; `load` round-trip; write-before-read merge
  (seed disk with an external entry, write, assert it survives); `prune`
  boundary (8d-old resolved removed, 1d-old kept, pending never removed);
  `mark_resolved` decrements `count_pending`.
- `permission_bridge` / `interaction_bridge`: recording sink asserts
  pending/resolved each exactly once; timeout path produces no `on_resolved`;
  existing tests unchanged.
- handlers: store fallback 200 / 404 / 409; question fallback enqueues a
  steer message with the agreed format.
- integration: question blocks → kill daemon → restart → `GET /needs-you`
  contains entry → resolve 200 → entry `resolved` → next turn's input
  contains the answer.

## 7. Spec Patch

None. The delta specs in this change already carry the requirements
(persisted inbox, restart recovery, endpoints, event, bridge hooks). If
implementation reveals a missing acceptance scenario, patch the delta spec
at that time.
