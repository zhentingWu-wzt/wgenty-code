---
comet_change: daemon-turn-host-alignment
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-27-daemon-turn-host-alignment
status: final
---

# Daemon Turn Host Alignment — Technical Design

> Status: design confirmed (2026-12-27). Canonical requirements live in
> `openspec/changes/daemon-turn-host-alignment/specs/`; this document only
> records the implementation design, trade-offs, and test strategy.

## 1. Problem

The daemon must be a competent **turn host** so Orca-style unattended runs
work. Today it is not, for four verified reasons:

| # | Gap | Evidence |
|---|-----|----------|
| G1 | `RootToolPort::execute` calls `registry.execute_with_context` directly, bypassing `ToolExecutor::execute_with_hooks` | `src/daemon/run_loop.rs:897` |
| G2 | daemon only fires `UserPromptSubmit`; `Stop` never fires server-side | `run_loop.rs:2983` |
| G3 | `Notification` (`permission_prompt` / `idle_prompt`) never fires server-side | `resolve_ask` / `ask_user_question` have no `hook_manager` call |
| G4 | TUI defaults to the client-side loop | `src/tui/app/mod.rs:500` |

The comment at `run_loop.rs:2965` claims the daemon "already handles
PreToolUse/PostToolUse" — that is false and gets corrected (D5).

## 2. Verified Code Facts (input to every decision below)

- `DaemonState.tool_executor: ToolExecutor` (owned, not `Arc`) exists; `handlers/tools.rs` already uses `execute_with_hooks`.
- `ToolExecutor { registry, policy, session_rules, hook_manager, guardian, state_handle: Option<Arc<RwLock<String>>> }`. `session_rules` is the same handle `RootToolPort` already holds.
- `execute_with_hooks` returns `ChatMessage::tool(id, wrapped_json)` where the body is `{"success","output_type","content","metadata"}` or `{"success":false,"error":{message,code}}`.
- `RootToolPort` holds `state: Option<Weak<DaemonState>>`, `hub`, `buffer`, `next_seq`, its own `registry: Arc<ToolRegistry>` + `policy`, and can `publish_event`.
- `run_session_turn` has exactly three exits (see §4.2).
- `RuntimeError { StreamTimeout, Stream, MaxRoundsExceeded, Planner, EmptyResponse, Tool }`.
- `HookContext.variables: HashMap<String,String>` already exists; `expand_hook_variables` only knows `%tool%` / `%input%`.
- `HookManager::fire(event, ctx, state: Option<&str>, notification_subtype)`; `state` drives `when_state` filtering.
- `FIRE_TIMEOUT_SECS` is the existing per-hook timeout.
- TUI: `event.rs:2338–2435` `server_side_loop = false` sites are **tests only**; production has `mod.rs:500` default + `input.rs:325` toggle.

## 3. Goals / Non-Goals

**Goals**

- Server-side hook behaviour is semantically equivalent to the client loop: same `HookManager`, same `settings.json`, same `when_state` filtering.
- `Stop` fires **exactly once** on every turn that entered the agent loop.
- `Notification` subtypes `permission_prompt` / `idle_prompt` are observable from user hooks on the server-side path.
- TUI defaults to server-side; `/server-side` toggles back; no capability regression on either side.

**Non-Goals**

- No new `HookEvent` / `HookAction` variants (`Webhook` belongs to `automation-event-triggers`).
- No change to hook config format or `cc_adapter`.
- No change to client-loop hook timing.
- No persistence or UI surface for hook results.

## 4. Design

### 4.1 D1 — PreToolUse / PostToolUse via `ToolExecutor::execute_with_hooks_raw`

**Decision.** Add to `ToolExecutor`:

```rust
pub async fn execute_with_hooks_raw(
    &self,
    ctx: &ToolContext,
    tool_call_id: &str,
    tool_name: &str,
    args: Value,
) -> Result<ToolOutput, ToolError>
```

Pipeline (unchanged semantics from today's `execute_with_hooks`):

1. `PreToolUse` fire — honour `when_state`, `InjectContext`, and deny.
   - On deny: `record_denial("hook_blocked")`, `tokio::spawn` the
     `Notification` (same as today), return `Err(ToolError { code: "hook_blocked", message })`.
2. `registry.execute_with_context(ctx, tool_name, args)`.
3. `PostToolUse` fire with tool response summary in `variables`.

`execute_with_hooks` becomes a thin wrapper: call `_raw`, then serialise to
`ChatMessage::tool` using **byte-identical** logic to today. Existing
`handlers/tools.rs` callers are untouched.

**Why raw, not "parse the wrapped body".** `RootToolPort` currently returns
`ToolResponse { content, success, metadata }` built from the raw `ToolOutput`.
If we instead parsed the JSON wrapper back into `ToolResponse`, we would add a
format round-trip that can lose `metadata` fidelity and silently change what
the model sees. Returning the raw `ToolOutput` removes the problem at the root.

**`RootToolPort::execute` wiring.** Keep steps 1–3b exactly as today
(policy → guardian → `task_management` routing). Replace step 4 with:

```rust
let result = match self.tool_executor() {
    Some(exec) => exec.execute_with_hooks_raw(ctx, id, name, args).await,
    None      => self.registry.execute_with_context(ctx, name, args).await,
};
match result {
    Ok(output) => /* existing Ok mapping, content/metadata lossless */,
    Err(e)     => Self::fail(&e.code, &e.message),
}
```

`tool_executor()` upgrades the existing `state: Option<Weak<DaemonState>>` and
borrows `state.tool_executor`. **No new field** on `RootToolPort`. The test
constructor (`state = None`) falls back to `registry` — i.e. today's
behaviour — and a new test constructor that takes a `hook_manager` is added so
hook paths are unit-testable without a full `DaemonState`.

**Ordering guarantee.** policy → guardian → `task_management` → `PreToolUse`
→ registry → `PostToolUse`. Comet guard (guardian) still precedes
`PreToolUse`, satisfying `hook-event-alignment` REQ-HEA-005.

**Documented intentional difference.** The `task_management` branch returns
before hooks, so it fires no `PreToolUse`/`PostToolUse`. It is a project-level
route, not a registry tool. Documented in code; no hook added.

**`when_state` on the daemon path.** `ToolExecutor.state_handle` stays `None`
on the daemon (there is no Comet state handle wired there today). Effect: a
hook with `when_state` does not match on this path — identical to the legacy
`/tools/execute` path. Not changed in this change.

### 4.2 D2 — `Stop` fires once per entered loop, via `fire_stop`

**Placement** in `run_session_turn`, after the `tokio::select!` resolves:

```
select! ──► final save ──► fire_stop ──► steer restore ──► TurnContext
```

**Which turns fire.** Only turns that **entered the loop**. The three exits:

| Exit | Path | `stop_reason` | Fires? |
|------|------|---------------|--------|
| ① pre-loop failure (session gone / history convert / settings / root ctx) | `publish_turn_error` + `return false` | — | **No** |
| ② `select!` → `cancelled` branch | `publish_turn_error("run cancelled")` | `cancelled` | Yes |
| ② `select!` → `loop_future` → `Err(e)` | `publish_turn_error("run failed: ..")` | `error` (or `aborted`) | Yes |
| ③ `select!` → `Ok(())` | no explicit event | `stop` | Yes |

Mapping: `Err(MaxRoundsExceeded)` → `aborted`; any other `Err(e)` → `error`
with `error_summary = truncate(e.to_string(), 500)`.

**Exactly-once.** `RunClaimGuard` guarantees a single exit point per run, so
`stop_reason` is derived solely from the `select!` result. Unit tests assert
the count on all four reasons.

**Event ordering.** `turn_error` is published **before** `fire_stop`; a slow or
failing hook can never swallow the error event.

**`fire_stop(state, session_id, cwd, stop_reason, error_summary)`:**

```rust
let ctx = HookContext {
    event: HookEvent::Stop,
    tool_name: None,
    tool_input: None,
    session_id: Some(session_id),
    working_directory: Some(cwd),
    timestamp: Utc::now(),
    variables: /* stop_reason, error_summary?, + common keys (D4) */,
};
let _ = tokio::time::timeout(FIRE_TIMEOUT_SECS, hook_manager.fire(HookEvent::Stop, ctx, None, None)).await;
```

Synchronous await (decided): a slow Stop hook delays steer restore and the
`TurnContext` broadcast, but is capped by `FIRE_TIMEOUT_SECS`.

### 4.3 D3 — `Notification` on the two "needs a human" entry points

Both fire **asynchronously** via `tokio::spawn` so the bridge waiter is never
blocked by a hook (consistent with the deny path inside `execute_with_hooks`).

| Site | Subtype | `tool_name` | `tool_input` | `variables` |
|------|---------|-------------|--------------|-------------|
| `RootToolPort::resolve_ask`, when the decision is to wait on the bridge | `permission_prompt` | `Some(req.name)` | — | `permission` |
| `InteractionPort::ask_user_question`, after `publish_event(AskUser)` | `idle_prompt` | — | `Some(question)` | — |

`hook_manager` is obtained by upgrading `state: Weak<DaemonState>`; when
`state` is `None` (test construction) the fire is skipped.

### 4.4 D4 — Variable expansion: `%<variables-key>%`

`expand_hook_variables(cmd, tool, input, variables: &HashMap<String,String>)`:

1. Expand `%tool%` / `%input%` exactly as today.
2. For each `(k, v)` in `variables`, expand `%k%` → `shell_escape(v)`.

All existing call sites pass `&ctx.variables`. Additionally, the
`HookManager` context constructors (`pre_tool_context`, `post_tool_context`,
`notification_context`, and the new `stop_context`) populate common keys —
`session_id`, `tool_name`, `event`, plus `stop_reason` / `error_summary` for
Stop — so command hooks can use `%session_id%`, `%stop_reason%`, etc.
uniformly.

**Namespace note.** `%key%` shares the namespace with `%tool%` / `%input%`.
The constructors never write keys named `tool` or `input`, and this is stated
in the doc comment. Spec patch → `hook-event-alignment` REQ-HEA-003.

### 4.5 D5 — TUI default and fallback key

- `App::new` reads `settings.agent.client_side_loop: bool` (default `false`)
  → `server_side_loop = !client_side_loop`.
- `event.rs:2338–2435` are tests; no change.
- `settings.json.example` + `docs/API.md` (config section) document the key.

> Note: the open-phase `design.md` floated `agent.tui.client_side_loop_default`.
> The confirmed key is **`agent.client_side_loop`** (sibling of `agent.plan_mode`).

### 4.6 D6 — Comment fix

Rewrite the comment block around `run_loop.rs:2965` to state accurately:
`PreToolUse`/`PostToolUse` are fired by `RootToolPort::execute` through
`ToolExecutor::execute_with_hooks_raw`; `Stop` by `run_session_turn::fire_stop`;
`Notification` by `resolve_ask` / `ask_user_question`.

## 5. Trade-offs and Risks

| Risk / Trade-off | Decision | Mitigation |
|------------------|----------|------------|
| raw entry vs. parsing wrapped body | raw `ToolOutput` | zero format risk; cost = one thin wrapper |
| `Weak<DaemonState>` borrow vs. new `executor` field | borrow via existing `Weak` | avoids a second registry/policy; new test constructor with `hook_manager` covers the `state=None` gap |
| `Stop` sync await | sync | delays steer restore by ≤ `FIRE_TIMEOUT_SECS` |
| `%key%` collides with `%tool%`/`%input%` | shared namespace | constructors never emit `tool`/`input` keys; documented |
| 2 extra hook fires per server-side tool call | accepted | `FIRE_TIMEOUT_SECS`; `fire` with no matching hooks is O(config) no-op |
| `Stop` double-fire on cancel | single `select!` result | unit test asserts count == 1 |
| TUI default flip exposes unaligned edge capabilities | per-task verification | `/undo`, plan mode, subagent panel, permission prompt, `/clear` verified individually; task not checked unless it passes |
| `hook_blocked` vs `policy_error` denial accounting | distinct reasons | `record_denial("hook_blocked")` only in executor; `RootToolPort` only records `policy_error` |

## 6. Test Strategy

**Unit (Rust)**

- `src/tools/executor.rs`
  - raw deny → `Err(code = "hook_blocked")`, `record_denial("hook_blocked")` recorded, `Notification` spawned.
  - `execute_with_hooks` output byte-identical before/after (snapshot / golden string).
  - `PostToolUse` receives tool name + result summary in `variables`.
- `src/daemon/run_loop.rs`
  - `fire_stop` populates `stop_reason`, `error_summary` (truncated at 500), `session_id`, `working_directory`.
  - Each of `stop` / `cancelled` / `error` / `aborted` → `Stop` exactly once.
  - Pre-loop failure (①) → no `Stop`.
  - `turn_error` published before `Stop` (compare event sequence numbers).
- `matching.rs`
  - `%stop_reason%`, `%session_id%` expand with `shell_escape`.
  - `%tool%` / `%input%` unchanged.
- `permission_bridge` / `interaction_bridge`
  - `Notification` fire does not block the waiter (recording hook manager asserts it observed the fire before `resolve`).
- TUI `App::new`
  - key absent → `server_side_loop == true`; `client_side_loop = true` → `false`.

**Manual (TUI, both modes)**

`/undo`, plan mode, subagent panel, permission / question dialogs, `/clear`, `/server-side` toggle — each recorded per task.

## 7. Spec Patches (delta spec write-back)

Applied to this change's delta specs; the `hook-event-alignment` delta is **new** in this change.

1. `hook-lifecycle-complete` → MODIFIED「Stop」: add scenarios *pre-loop failure does not fire Stop* and *`MaxRoundsExceeded → stop_reason = "aborted"`*.
2. `hook-event-alignment` → MODIFIED「REQ-HEA-003 — variable expansion」: add requirement text and scenarios for `%<variables-key>%` expansion.
3. `daemon-session-orchestration` → MODIFIED「向后兼容」: the fallback key `agent.client_side_loop` is named explicitly in the scenario text.

## 8. Migration / Rollback

- Pure code change; no data migration. `agent.client_side_loop` is optional, default `false`.
- Rollback: set `agent.client_side_loop = true` to restore the old TUI default immediately; hook-alignment code is a no-op with no hooks configured and can roll back with the release.
