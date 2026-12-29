---
comet_change: unattended-permission-profile
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-29-unattended-permission-profile
status: final
---

# Unattended Permission Profile (`Propose` mode) — Technical Design

> Status: design confirmed (2026-12-28, brainstorm summary in
> `openspec/changes/unattended-permission-profile/.comet/handoff/brainstorm-summary.md`).
> Canonical requirements live in `openspec/changes/unattended-permission-profile/specs/`;
> this document records the implementation design, trade-offs, and test strategy.
> It supersedes `openspec/changes/unattended-permission-profile/design.md`
> (the OpenSpec artifact, written before brainstorming) where the two differ;
> the differences are listed in §9.

## 1. Problem

Unattended runs (automations, IM bots, scheduled tasks) need a permission
mode with one semantic: **read-only tools run; every non-read-only call waits
for a human**. None of the four existing modes provide it:

- `Normal` auto-approves any tool once a `tool:<name>` session rule exists
  (`policy.rs:50`). A rule learned earlier in the session — or approved from
  another session, since `session_rules` is a daemon-global set on
  `DaemonState::tool_executor` — silently unlocks writes.
- `AcceptEdits` / `Yolo` auto-approve by construction.
- `Plan` refuses writes outright; the model cannot *propose* a write and have
  a human approve it.

Orca's bots default to "Ask for approval" with read-only look-around
(`docs/design/2026-12-27-orca-bots-reference.md` §2.3, Phase B.4). `Propose`
is that profile.

## 2. Verified Code Facts

- **Three mode layers.** `RootPermissionMode { Normal, AcceptEdits, Yolo }`
  (`src/config/agent.rs:143`, config/TUI layer, `auto_approves` at :155,
  exhaustive) → `EffectiveMode { Plan, Normal, AcceptEdits, Yolo }`
  (`src/sandbox/policy.rs:14`, runtime; `as_mode_key`/`as_str`/
  `from_root_permission_mode` exhaustive) → `ModeKey { Plan, Normal,
  AcceptEdits, Yolo }` (`src/config/sandbox_settings.rs:13`, settings map
  key, `serde rename_all = "snake_case"`). `default_level` /
  `default_fail_mode` (`sandbox/policy.rs`) are exhaustive / wildcard.
- **Exhaustive `match` blast radius is small.** Outside tests, the only
  exhaustive matches over these enums are `sandbox/policy.rs` (4 arms ×3),
  `config/agent.rs::auto_approves`, and `tui/app/types.rs` (`color`, `next`,
  `to_root_permission_mode`, `to_effective_mode`). Everything else in the 27
  files referencing `EffectiveMode::` is a constructor or a `_ =>` wildcard.
  `cli/args.rs:1155` iterates a fixed mode array for `sandbox status` output
  (not a match, but must gain the new variant to stay complete).
- **Policy entry does not know the mode.** `ToolPermissionPolicy::validate_tool_call`
  (`src/permissions/policy.rs:37`) receives `(tool, tool_name, args, session_rules)`
  only. `validate_tool_call_shared` (`src/tools/executor.rs:23`) adds
  `required`-parameter validation and is the single wrapper used by both ports.
- **Both ToolPort call sites already hold the mode before calling policy.**
  - `RootToolPort::execute` (`src/daemon/run_loop.rs:867`): `permission =
    session_permission_entry().await` (session override > project store >
    default) is resolved *first*, then policy runs.
  - `GuardingToolPort::execute` (`src/teams/guarding_tool_port.rs:284`):
    `self.permission.effective_mode` is on `SubagentPermissionContext`.
- **Root `resolve_ask` inserts the rule unconditionally** on approval
  (`run_loop.rs:836-841`). `decide_ask` (:555) short-circuits on
  `rule_approved || mode_auto`; `mode_auto = root_mode.auto_approves(tool)`.
- **Subagent `resolve_ask`** (`guarding_tool_port.rs:154`): rules →
  `root_mode.auto_approves` → `ask_strategy` → bridge with timeout.
- **"Always" is a handler concern, not a `resolve_ask` concern.** The only
  resolution path for *both* ports is `POST /api/v1/tools/resolve-permission`
  (`src/daemon/handlers/permissions.rs:31`). Line 44: `if body.approved &&
  body.always { approve_rule(session_rule) }` — unconditional on mode. The
  `StructuredApproval` carries `from` = session id (root) or agent id
  (subagent), `tool`, `session_rule`; `kind == "policy_ask"`.
- **Needs You inbox** already records every bridge ask as
  `NeedsYouKind::Permission` (`permission_bridge.rs:351`), and late answers
  flow through the `Unknown` branch of the resolve handler.
- **`session_rules` is daemon-global** (`DaemonState::tool_executor.session_rules_handle()`,
  `executor.rs:190`), shared across sessions and subagents. The name is
  historical.
- **Persistence.** `PermissionModeEntry::persisted` and load both normalize
  `Plan` away (`mode_store.rs:52`, `:204`; `memory_session.rs:297`, `:441`).
  Values round-trip via serde snake_case; a `"propose"` string in an old
  binary would fail to parse and the whole file is treated as corrupt
  ("starting fresh") — relevant to rollback (§10).
- **Checkpoint.** `maybe_capture_pre_edit` skips only `Plan`
  (`tools/mod.rs:889`).
- **Sandbox settings** are `HashMap<ModeKey, _>`; a `propose` key is simply a
  new enum variant, no migration.

## 3. Goals / Non-Goals

**Goals**
- `Propose`: read-only tools execute; every non-read-only tool call becomes a
  human decision, ignoring session rules, project rules and `auto_approves`.
- A human approval applies to that call **and to an identical retry** (same
  tool + same canonical arguments) within the same daemon process; it is never
  persisted as a rule and never survives a restart.
- All three mode layers know `Propose`; it is configurable, persistable, and
  broadcast like the other root modes.
- Existing four modes behave exactly as before.

**Non-Goals**
- Parameter-level rules ("allow `git status` but not `git commit`" as a
  *rule*). `is_read_only()` is the only classifier; the idempotent cache is
  per-exact-call, not a rule.
- Changing `PermissionBridge` timeouts.
- Redesigning the TUI `/mode` picker layout.

## 4. Design

### D1. Gate at the two ToolPort call sites, before policy (Option B)

A shared helper, placed in `src/permissions/policy.rs` next to the policy
types so both ports import one thing:

```rust
/// Decision for a tool call in `Propose` mode, evaluated BEFORE policy.
pub enum ProposeDecision { Bypass, ForceAsk }

pub fn propose_gate(mode: EffectiveMode, tool: &dyn Tool) -> ProposeDecision {
    match mode {
        EffectiveMode::Propose if !tool.is_read_only() => ProposeDecision::ForceAsk,
        _ => ProposeDecision::Bypass,
    }
}

pub fn propose_permission_request(tool_name: &str, args: &serde_json::Value)
    -> PermissionRequest
```

`RootToolPort::execute` and `GuardingToolPort::execute` both call
`propose_gate(mode, tool)` **before** `validate_tool_call_shared`. Order of
checks: mode → read-only. On `Bypass` the existing pipeline is untouched; on
`ForceAsk` the policy is skipped entirely and the caller proceeds straight to
`resolve_ask(propose_permission_request(...))` with the real tool arguments.

`propose_permission_request` yields:

- `reason: "propose mode: {tool} is not read-only and needs approval"`,
- `session_rule: "propose:{tool}:{<sha256 prefix>}"` — a **synthetic,
  never-matching** key. Using `tool:<name>` (as the earlier OpenSpec design
  said) would make the request look like an ordinary rule to every consumer
  (Needs You inbox, trace events, the handler's `always` branch). The
  synthetic prefix makes a Propose ask recognisable end-to-end and
  guarantees an accidental `approve_rule` could never match a real rule.

Read-only classification is the existing `Tool::is_read_only()` default +
overrides (`tools/mod.rs:48`). MCP tools and unknown tools are **not**
read-only unless they say so; unknown tools (not in registry) bypass the gate
because `validate_tool_call_shared` already returns `Allow` for them and the
registry returns not-found — unchanged behaviour.

Why not in `validate_tool_call` (OpenSpec D1): it would require threading
`mode` through `validate_tool_call` and `validate_tool_call_shared` (7 test
callers), and the subagent port builds its own `ToolPermissionPolicy`.
Both ports already have the mode in hand at the call site; the gate is
one `match` and has no state. Risk: a future ToolPort forgets the gate —
mitigated by a test that drives both existing ports (§7, T-Gate) and by the
`ToolPort` doc comment pointing at `propose_gate`.

### D2. Idempotent approval cache — `ProposeApprovalCache`

```rust
pub struct ProposeApprovalCache { /* Arc<RwLock<HashMap<String, DateTime<Utc>>>> */ }

impl ProposeApprovalCache {
    pub fn key(tool_name: &str, args: &serde_json::Value) -> String; // "{tool}:{sha256_hex}"
    pub fn contains(&self, key: &str) -> bool;
    pub fn insert(&self, key: &str);
    pub fn remove(&self, key: &str);
    pub fn retain_session(&self, session_id: &str) -> usize; // prune hook
}
```

- **Key** = `(tool_name, SHA-256(canonical_json(args)))`. `serde_json` is
  compiled **without** `preserve_order` in this crate, so `Value::Object` is
  a `BTreeMap` and `to_string()` is already key-sorted — canonical JSON is
  `args.to_string()`, no hand-written sorter. A unit test locks the
  assumption (`{"b":1,"a":2}` and `{"a":2,"b":1}` hash equal) so a future
  `preserve_order` feature flag fails loudly.
- **Scope** — in memory only; daemon restart clears it. Shared between the
  root loop and subagents the same way `session_rules` is shared, by hanging
  it on `DaemonState` next to `tool_executor` and passing `Arc` handles into
  `RootToolPort` and `SubagentPermissionContext`. Entries are tagged with the
  session id (root) / agent id (subagent) that requested them so they can be
  pruned.
- **Lookup** happens inside the gate: `ForceAsk` is downgraded to `Bypass`
  when the cache holds the key. Therefore an idempotent hit goes through
  *exactly* the same execution path as a first approval — policy validation,
  guardian, hooks, `maybe_capture_pre_edit` — with the one difference that
  policy's `Ask` (which would be raised anyway for a write) is answered from
  the cache instead of the bridge. Concretely: the ports compute `decision`
  as `ForceAsk` and then `resolve_ask` short-circuits on the cache before
  touching the bridge, mirroring the existing `rule_approved` short-circuit.
- **Write** happens only when a human approves (D3), never on deny, never on
  timeout.
- **Growth**: entries = number of distinct approved calls per session. Prune
  via `retain_session` from the existing session-cleanup path (the 30s
  periodic task already runs `cleanup_stale_subagent_sessions`; hook
  session deletion there) — plus a hard cap (e.g. 4096 entries, FIFO
  eviction) as a belt-and-braces bound.

Why not strictly one-shot (the original OpenSpec wording): the model's
most common retry is the *identical* call after a transient tool error
(e.g. `file_edit` whose `old_content` was matched but the write raced).
Re-prompting for a byte-identical call adds human work without adding
safety: the human already saw exactly this call. A call with *different*
arguments — including a changed `old_content` — is a new key and asks again.

### D3. Approval write + "Always" cut, at the resolve handler

Both ports resolve through `POST /api/v1/tools/resolve-permission`
(`handlers/permissions.rs:31`). Changes there:

1. Look up the pending approval (`bridge.pending()` → by `request_id`) before
   resolving, to obtain `session_rule`, `tool`, and `from`.
2. If `session_rule` starts with `propose:` **and** `approved`:
   - insert the approval into `ProposeApprovalCache` (key derived from the
     stored args — see below);
   - **ignore** `body.always` entirely (do not call `approve_rule`).
3. Otherwise existing behaviour, byte-for-byte.

The cache key needs the *canonical args*, which the `StructuredApproval`
does not carry today. Rather than widening the HTTP payload, the gate
records a side map `request_id → cache_key` (`ProposeApprovalCache::register_request`)
when it raises the ask; the handler looks the key up by `request_id` and
the entry is removed on resolve (any outcome) or when the waiter is dropped
(`WaiterGuard` already runs on the timeout path for subagents; root asks
use `request_indefinite` and the entry lives until resolved or restart).

Because the gate's `Bypass`-on-cache-hit already prevents the rule path from
ever being consulted for Propose asks, and `auto_approves(Propose) == false`,
`RootToolPort::resolve_ask`'s unconditional `session_rules.insert` after
approval must **also** be guarded: skip the insert when `perm.session_rule`
starts with `propose:`. This is the server-side backstop if a future client
resolves through a different path.

TUI and Web additionally hide/disable "Always" for `policy_ask` requests
whose `session_rule` has the `propose:` prefix (clients already receive
`session_rule` in the pending list and the `PermissionRequired` SSE event).

### D4. Three enum variants, compiler-driven audit

- `RootPermissionMode::Propose`: `auto_approves → false`. Doc comment gains
  the Propose bullet. Serializes as `"propose"` → `agent.permission_mode`
  accepts it automatically.
- `EffectiveMode::Propose`: `as_mode_key → ModeKey::Propose`, `as_str →
  "propose"`, `from_root_permission_mode(Propose) → Propose`.
- `ModeKey::Propose`: enables `integrations.sandbox.defaults_by_mode.propose`
  and `fail_mode_by_mode.propose` (note: the real field names are
  `defaults_by_mode` / `fail_mode_by_mode`, not `levels` as the OpenSpec
  design said).
- `sandbox/policy.rs`: `default_level(Propose) = Standard`,
  `default_fail_mode(Propose) = HardFail` (via the existing `_ =>` arm —
  but add Propose to the explicit `Normal | AcceptEdits` arm for
  readability). The `enabled == false || Yolo` short-circuit does not apply.
- `tui/app/types.rs`: `AgentMode::Propose`; `next()` cycle becomes
  Normal → PlanMode → Propose → AcceptEdits → Yolo; `color` = a distinct
  cyan; `to_root_permission_mode` = `Propose`; `to_effective_mode` =
  `Propose`.
- `cli/args.rs:1155` `sandbox status` array gains `Propose`.
- `cli/headless_runtime.rs:169` (`!= Yolo` → guardian bypass) unchanged:
  Propose keeps the guardian, like Normal.
- **Persistence** (`mode_store.rs`, `memory_session.rs`): the `Plan`-
  normalization checks are `== Plan` comparisons, so `Propose` round-trips
  with **no code change**. Tests lock it (T-Persist).

### D5. Mode switching and broadcast

`POST /api/v1/permission-mode` (`handlers/permissions.rs:195`) already
deserializes `RootPermissionMode` from the body and derives `effective_mode`
via `from_root_permission_mode`; both gain `propose` for free. The
`ModeChanged` global event carries the serde value → `"propose"`. No handler
change; tests assert the payload.

Switching **out of** Propose does not clear the cache (entries are harmless
outside Propose because the gate is mode-checked first) but switching the
session away or deleting it triggers `retain_session` pruning.

### D6. Subagent inheritance

`SubagentPermissionContext { root_mode, effective_mode }` is built from the
root session's entry when the subagent has no explicit `permission_mode`
(existing behaviour). With `root_mode = Propose`, `auto_approves` is false;
with `effective_mode = Propose`, `GuardingToolPort::execute` applies the same
gate. The cache handle is threaded alongside `session_rules` wherever
`SubagentPermissionContext` is built from `DaemonState`. Explore subagents
keep their existing read-only enforcement (unchanged).

## 5. Trade-offs and Risks

- [Gate lives at call sites → a new ToolPort could forget it] → T-Gate
  exercises both existing ports; `ToolPort` trait doc names `propose_gate` as
  a required step. A policy-level gate would be safer but costs a signature
  change across `validate_tool_call`/`_shared` and 7 tests; revisit if a
  third port appears.
- [Idempotent cache is a relaxation of "one-shot"] → bounded to byte-identical
  calls, process lifetime, explicit user decision (brainstorm). Spec wording
  updated accordingly (§8).
- [`session_rules` is daemon-global, cache follows the same pattern] →
  acceptable: entries are keyed by exact args and only ever consulted in
  Propose mode. Per-session isolation is a possible follow-up for both.
- [`"propose"` in a persisted file breaks rollback to an older binary] → the
  older `mode_store` treats an unparsable file as corrupt and starts fresh
  (all projects fall back to Normal) — fail-safe direction; documented in
  §10.
- [Propose in an interactive session is noisy] → intended; TUI/Web copy says
  so; one keypress to switch.
- [`sandbox metadata permission_mode: "propose"` unknown to old clients] →
  clients already render unknown mode strings verbatim.

##  6. Open Questions

None after brainstorm. (Original OpenSpec "Open Questions: none" stands.)

## 7. Test Strategy

| id | layer | asserts |
|---|---|---|
| T-Gate | `run_loop.rs` + `guarding_tool_port.rs` unit | Propose + `file_write` + session_rules containing `tool:file_write` → bridge receives a pending ask with `session_rule` starting `propose:`; `file_read`/`grep` execute with no ask. Normal + same rules → `Allow` (regression). |
| T-Hash | `propose cache` unit | `{"b":1,"a":2}` and `{"a":2,"b":1}` → same key; different args → different key. |
| T-Idem | `run_loop.rs` | Approve via `permission_bridge.resolve(id, true)` → cache populated, `session_rules` unchanged; identical retry executes without a new ask; different-args retry asks again. |
| T-Always | `handlers/tests.rs` | Propose ask resolved through `POST /tools/resolve-permission` with `always: true` → `approve_rule` not called (`session_rules` lacks `tool:x`), cache populated. Non-Propose ask with `always: true` still writes the rule (regression). |
| T-Restart | cache unit | New `ProposeApprovalCache` is empty → gate raises Ask again. |
| T-Sub | `task::tests` | root Propose, subagent (no explicit mode) calls `file_write` → bridge pending; root approves; same-args subagent retry executes. |
| T-Persist | `mode_store.rs` + `memory_session.rs` | save `propose` → persist → load → still `propose`; `Plan` still normalizes away. |
| T-Broadcast | `handlers/tests.rs` | `POST /permission-mode {mode: propose}` → `ModeChanged` payload `mode == "propose"`; `GET /permission-mode` returns `propose`. |
| T-Sandbox | `sandbox/policy.rs` unit | `Propose` → Standard/HardFail; `defaults_by_mode[Propose] = High` → High/SettingsOverride. |
| T-Checkpoint | `tools/mod.rs` | Propose-approved `file_write` → checkpoint store contains the file. |
| T-TUI | `tui/app/types.rs` | `AgentMode::Propose.to_effective_mode() == Propose`, `to_root_permission_mode() == Propose`, `next()` cycle includes Propose; `/mode propose` parses. |
| T-Web | vitest | `PermissionModal` with `sessionRule` prefixed `propose:` renders no "Always"; mode chips include `propose`. |

## 8. Spec Patch

- `sandbox-permission-linkage` → requirement "Propose mode forces Ask for
  every non-read-only tool": replace the one-shot sentence with the
  idempotent wording — approval applies to that invocation **and to an
  identical subsequent call (same tool, same canonical arguments) in the same
  daemon process**; never persisted as a session rule; never survives restart.
  Replace scenario "Approval is one-shot" with "Identical retry is not
  re-asked" + "Changed arguments ask again" + "Restart forgets approvals".
- `subagent-tool-permissions` → "Subagent follows Propose" scenario: same
  idempotent wording for the approval scope.

## 9. Implementation Divergence from `openspec/.../design.md`

| OpenSpec design.md | This document | Why |
|---|---|---|
| D1: gate inside `validate_tool_call` with a new `effective_mode` parameter | D1: `propose_gate` at the two ToolPort call sites, policy signature unchanged | Both ports already hold the mode; avoids touching 7 test callers; subagent port owns its own policy instance |
| D1/D2: `session_rule = tool:<name>` | D1: `session_rule = propose:{tool}:{hash}` | Makes Propose asks distinguishable for the handler cut, Needs You, clients; prevents accidental rule match |
| D2: `resolve_ask` ignores `always` | D3: cut in the resolve **handler** (where `always` actually lives) + backstop in `resolve_ask` against the insert | `always` never reaches `resolve_ask`; the bridge delivers a bare `bool` |
| "A human approval SHALL apply to that single invocation only" | D2: idempotent for identical calls | Brainstorm decision — safety-neutral, less human toil |
| `integrations.sandbox.levels.propose` | `integrations.sandbox.defaults_by_mode.propose` / `fail_mode_by_mode.propose` | Actual field names |

## 10. Migration / Rollback

- New valid config value `propose`; no migration. `sandbox status` output
  gains a row.
- Rollback to a binary without `Propose`: `permission-modes.json` and session
  files containing `"propose"` fail to parse; `mode_store` logs "corrupt …
  starting fresh" (all projects → Normal) and session records with the value
  are skipped — fail-safe (more restrictive, never auto-approve). Document in
  CHANGELOG.

archived-with: 2026-12-29-unattended-permission-profile
status: final
---

## Appendix A — Implementation Divergence (verify phase, 2026-12-29)

Recorded per comet-verify Step 2b spec-drift option A. These are deliberate, confirmed divergences between the original delta-spec wording / OpenSpec design and the final implementation. All were adjudicated during the task reviews, the final whole-branch reviews, and the verify-phase full verification.

### A1. Cache short-circuit is mode-gated, not rule-gated (Task 3)
Original design D6 said `propose_cached = propose_ask && cache.contains(key)` (rule-gated). Final: gated on `effective_mode == Propose`. Reason: `propose_gate` returns `Bypass` on a cache hit, so the call falls through to normal policy, which raises an ordinary `path:`/`tool:` Ask (never `propose:`) — a rule-gated check could never match. Adjudicated correct by Task 3's reviewer.

### A2. Cache key is scoped to (root_session_id, session_root), not just process (Task 14 / Flag A)
Original spec/design said "same daemon process". Final: key = SHA-256(root_session_id ‖ session_root ‖ canonical args). Reason: without scoping, an approval in project A leaked to project B for byte-identical calls (final-review Flag A). Root session + its subagents share (same root_session_id); different sessions/projects/worktrees are isolated. This is narrower than "same daemon process" and is the intended, safer semantics.

### A3. First approval skips policy; identical retry goes through policy (Tasks 3/5)
Spec scenario "Identical retry is not re-asked" said the retry goes through the same execution path. Final: the FIRST non-read-only call short-circuits policy entirely via `ForceAsk` → synthetic Propose ask; an identical RETRY passes through policy and is answered from the cache at `resolve_ask`'s rule_approved position. Both paths end at guardian/hooks/checkpoint identically; the difference is only whether policy's own Ask is raised first. Behaviour (every non-read-only call requires an approval the first time) is preserved.

### A4. `/tools/execute` applies policy before the gate (Task 5)
Comment/design said "gate before policy". Final: `execute_tool` computes the policy decision first, then replaces it with the synthetic Propose ask on ForceAsk. The synthetic ask wins regardless, so the ordering is semantically equivalent for Propose enforcement; malformed non-read-only calls may return a parameter error before the gate.

### A5. Reactive approval protocol for legacy client-side loop (Task 12/16)
The delta spec describes only the ToolPort→bridge→resolve-permission flow. Final adds a reactive protocol for the legacy `agent.client_side_loop` path: `/tools/execute` returns `permission_required` with a synthetic `propose:` rule and registers `session_rule → scoped key`; the client calls `POST /tools/approve-propose` with the original arguments; the endpoint consumes the registered ask (one-shot), requires an exactly-16-hex digest matching the recomputed scoped key, and inserts the approval into the cache; the client retries `/tools/execute`. `approve_tool` rejects `propose:` rules (400). This is an addition, not a contradiction.

### A6. No bridge ⇒ fail-closed deny, not wait (Tasks 10/13)
CLI headless and headless subagents without a bridge return `approval_unavailable` for non-read-only Propose calls instead of waiting for a human (no bridge to wait on). Matches fix-design F1/F3.

### A7. `/tools/execute` Propose asks do not create a Needs You entry (Task 5)
The reactive `/tools/execute` path registers its ask in a private map and returns it in the response; it does not go through `PermissionBridge`, so no `NeedsYouKind::Permission` entry is written there. The Needs You `kind == "permission"` spec scenario is covered by the ToolPort/bridge path (which all server-side root/subagent runs use). The legacy client-side-loop endpoint is a deprecated compat path.

### A8. Read-only tools are not unconditionally direct (pre-existing)
Spec scenario "Read-only tool executes directly" is scoped to the existing path policy: a read-only tool accessing a path OUTSIDE the workspace still raises the ordinary path `Ask` (pre-existing behaviour). Propose does not weaken that boundary. "Directly" means "no Propose-specific escalation".

### A9. TUI entry point is Shift+Tab, not a `/mode` command (Task 7)
OpenSpec tasks 3.3 mentioned `/mode propose` parsing + locale strings. Final: Propose is added to the Shift+Tab mode cycle (`AgentMode::Propose`); there is no `/mode` slash command in this codebase (only `/plan` exists in `input.rs`), and no locale keys for mode descriptions exist. The task wording was aspirational; the actual, consistent UI affordance is the Shift+Tab cycle. Permission panel hides "Always" for `propose:` rules.

### A10. Subagent cache owner is the child agent id (WARNING, accepted)
`resolve-permission` writes subagent approvals with owner = the child's `from` (agent_id). `retain_session(root_session_id)` therefore does not prune subagent approvals on root deletion — they persist until FIFO eviction (cap 4096) or restart. Accepted: bounded, in-memory, fail-safe direction (a stale approval only ever re-authorizes a byte-identical call in the same process). Not a correctness or security defect.

### A11. Session root for RLM children now threads the caller's workdir (round-2 follow-up)
`RlmDelegateTool` previously passed `workdir: None` to the pipeline, so RLM children's scope fell back to the daemon global cwd and mismatched the root's scope (redundant re-asks). Fixed (`ab8f517d`) to pass `context.workdir`.
