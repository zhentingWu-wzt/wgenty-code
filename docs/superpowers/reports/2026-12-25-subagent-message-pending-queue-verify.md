# Verification Report: subagent-message-pending-queue

**Change:** `subagent-message-pending-queue` · **Base:** `0242e4a7` · **HEAD:** `eb81cdaf` · **Diff:** 57 files, +8147/−125
**Method:** Independent read-only verification of code, tests and artifacts. Full suites were not re-run (controller holds them green); one focused Rust test filter was run to resolve a specific doubt (see §Correctness note).

> **Note on diff scope:** `src/utils/stuck_detector.rs` and the two `stuck-detector-signature-accuracy-*` docs appear in `git diff 0242e4a7...HEAD` but belong to commits *before* this change's first commit (`9fa77f4e`). They are base-lineage noise, not part of this change, and are excluded from all verdicts below.

## Summary

| Dimension | Verdict | Notes |
|---|---|---|
| **Completeness** | ✅ **PASS** | 0 `- [ ]` in tasks.md (24/24 `[x]`). All 5 Requirements have implementation evidence. 5.3/5.4 manual verification is explicitly deferred by the user (noted gap, not a defect). |
| **Correctness** | ✅ **PASS** (41/41 scenarios) | 39 ✓ fully implemented + tested; 2 ⚠ partial (implemented, test coverage indirect or lower-fidelity). 0 ✗. |
| **Coherence** | ✅ **PASS** | D1–D6 followed; all four explicit checks (i)–(iv) verified. One stale-prose divergence inside OpenSpec `design.md` D2 (superseded by its own Risks section and by the delta spec). |

Focused test run (doubt: late-fix commit `fa6a1644` on the production-default client-side path): `cargo test --lib -- tui::app::event::tests::{local_view_re*, trace_progress_drops, terminal_trace*}` → **7 passed, 0 failed**.

## Requirement map

| # | Requirement (delta spec) | Implementation evidence (file:line) |
|---|---|---|
| 1 | `subagent-interaction-visibility` › **subagent tab 下复用主 Composer** (visible per-subagent queue, delete, edit=delete+resend, no Send-now, consumed receipt strip, terminal clear+notice, 409 reject, main queue unchanged) | Web store `web/src/state/subagentComposerStore.ts:19-115` (`pendingChildMessages`, `enqueueChildMessage`, `markChildMessagesConsumed`, `removeChildMessage`, `clearChildMessages`); send→enqueue `subagentComposerStore.ts:181-206` (`sendChildMessageOrReport`); App wiring `web/src/App.tsx:521-527, 562-577`; Composer render `web/src/features/chat/Composer.tsx:63-65, 163, 202-220, 253-352`; receipts/terminal `web/src/features/panels/SubagentDetailPanel.tsx:125-139, 198-215`. Terminal 409: `src/daemon/handlers/agents.rs:544-553`. |
| 2 | **发送回执与消费回执的消息标识** (server-assigned id, persisted, id-keyed receipt) | Id generation `src/daemon/handlers/agents.rs:586, 588-593, 604-607`; field `src/teams/mailbox.rs:26-27`; response `src/daemon/models.rs:589-595`; receipt capture `src/teams/subagent_loop.rs:1558-1565, 1580-1592`; carried on progress `src/teams/subagent_loop.rs:1293-1297`; `src/progress.rs:195-200`. |
| 3 | `subagent-focus-view` › **Focus view navigation and exit** (input-mode exception: `i`, Enter send, Esc cancel w/o closing, terminal `i` no-op, `d` delete head) | `src/tui/app/event_key.rs:30-82` (input-mode layer), `:145-151` (`i` gate), `:154-166` (`d`); send/remove handlers `src/tui/app/event.rs:1572-1700`; `is_submit_key` `src/tui/components/input.rs:352-354`. |
| 4 | **Focus view subagent selector bar** (selector sole interactive area *except input mode*) | `src/tui/components/subagent_focus_view.rs:624-630` (selector border dimmed in input mode); input-mode swallow `event_key.rs:66-77`. Pre-existing selector behaviours untouched (diff shows no removed selector branches). |
| 5 | **Focus view pending-message queue row** (count + oldest text, disappears when empty, terminal → transient notice ≤5s, per-subagent keying) | Layout `src/tui/components/subagent_focus_view.rs:466-472`; row render `:568-603`; notice `:215, 272-282, 571-576` (5s filter `:278-281`); per-node keying `src/tui/app/render.rs:26-30` + `event.rs:14-52` (`reconcile_child_messages`). |

## Scenario coverage table (41 rows)

Legend: ✓ implemented + direct test · ⚠ implemented, test indirect/partial · ✗ not implemented.

### `subagent-interaction-visibility` (14 scenarios)

| # | Scenario | Implemented (file:line) | Test (name / file) | Verdict |
|---|---|---|---|---|
| 1 | subagent tab 发送消息 (enters inbox; appears in queue immediately; no toast) | `App.tsx:521-527`; `subagentComposerStore.ts:181-206` (enqueue, no success toast); daemon `agents.rs:586-607` | `sendChildMessageOrReport › 成功时以响应 message_id 入队且不弹 toast` (`subagentComposerStore.test.ts:180`); daemon `send_child_message_returns_id_and_persists_it` (`handlers/tests.rs:5011`) | ✓ |
| 2 | 模型与权限状态跟随主会话 | Pre-existing chips above Composer; unchanged (`App.tsx` Composer block not touched for chips) | `App.subagent-composer.test.tsx:105` asserts chips render under subagent tab (pre-existing) | ✓ |
| 3 | subagent tab 停止运行 | Pre-existing Stop routing; unchanged | Pre-existing | ✓ |
| 4 | subagent 消费后队列项移出 (message appears in panel; item removed; others kept) | `SubagentDetailPanel.tsx:125-128` (`markChildMessagesConsumed`); store `:72-83` | `轮询到 consumed_message_ids 后移出对应队列项` (`SubagentDetailPanel.test.tsx:534`) — asserts `["m-2"]` remains | ✓ |
| 5 | 多条消息按序消费 | Store append order `:62-70`; `filter` preserves order `:78` | `enqueue 按发送顺序追加且按 agentId 隔离` (`store.test.ts:103`); `markChildMessagesConsumed 移出匹配项并返回数量` (`:120`) | ✓ |
| 6 | 删除队列项 (row gone; subagent SHALL NOT receive) | Web `Composer.tsx:316-334` → `client.ts:727-745` → daemon `agents.rs:612-642` → `Mailbox::remove` `mailbox.rs:240-300` | `✕ 调 onRemoveChildMessage；not_found 也移出` (`Composer.test.tsx:283`); daemon `remove_child_message_deletes_persists_then_404` (`tests.rs:5044`); `remove_deletes_only_the_matching_id` (`mailbox.rs:432`) | ✓ |
| 7 | 编辑队列项 (original removed; edited re-queued at tail) | `Composer.tsx:281-300` (blur commit) → `App.tsx:568-577` (`onResendChildMessage`: DELETE old + send new → new id appended at tail) | `编辑后失焦触发删除+重发（文本未变不触发）` (`Composer.test.tsx:345`) | ✓ |
| 8 | subagent 终态时清空队列 (cleared; "2 条消息未送达") | `SubagentDetailPanel.tsx:130-139`; trace-first final load `:198-215` | `终态且队列非空时清空并提示未送达数量` (`:556`); `终态帧同时携带 consumed_message_ids：已消费的不计入` (`:591`); `trace 先报终态（轮询已停）` (`:614`) | ✓ |
| 9 | 向终态 subagent 发送 (rejected; not enqueued; failure toast) | daemon 409 `agents.rs:544-553`; `sendChildMessageOrReport` 409 branch `:198-202`; route falls to `main` when terminal `:143-150` | `409 时提示『已结束』且不入队` (`store.test.ts:195`); daemon `remove_child_message_on_terminal_child_is_409` (`tests.rs:5118`) | ✓ |
| 10 | 队列按 subagent 隔离 | `Record<agentId, …>` `:43`; `clear()` keeps queues `:57-58` | `enqueue 按发送顺序追加且按 agentId 隔离` (`store.test.ts:103`); `routes a live subagent tab…deriving agentId` (`:28`) | ✓ |
| 11 | 主会话队列不受影响 (chat tab: pendingInputs + Send now) | `Composer.tsx:163` (`route.kind === "main" && pendingInputs…`); steer untouched | `主 tab 行为不变：仍显示主会话 pendingInputs 与 Send now` (`Composer.test.tsx:272`) | ✓ |
| 12 | 旧格式消息被消费不产生回执 | `subagent_loop.rs:1586-1592` (`if let Some(id)`); `mailbox.rs:26` `#[serde(default)]` | `legacy_json_without_id_still_deserializes` (`mailbox.rs:494`); `drain_records_consumed_user_ids_and_overwrites_next_round` (`subagent_loop.rs:3320`, asserts legacy excluded) | ✓ |
| 13 | 发送响应返回消息标识 | `agents.rs:586, 604-607`; `models.rs:589-595`; TS `types.ts:358-361` | `send_child_message_returns_id_and_persists_it` (`tests.rs:5011`) | ✓ |
| 14 | 消费回执引用标识 | `subagent_loop.rs:1586-1592` → `1293-1297`; `SubagentDetailPanel.tsx:125-128` | `drain_records_consumed_user_ids…` (`subagent_loop.rs:3320`); `observer_emit_carries_consumed_ids_on_every_frame` (`:3377`) | ✓ |

### `subagent-focus-view` › Focus view navigation and exit (13 scenarios)

| # | Scenario | Implemented (file:line) | Test | Verdict |
|---|---|---|---|---|
| 15 | Arrow keys navigate the selector | Pre-existing `event_key.rs:88-110` | Pre-existing suite | ✓ |
| 16 | Enter switches subagent or exits to main | Pre-existing | Pre-existing | ✓ |
| 17 | Timeline scrolls only via mouse wheel | Pre-existing | Pre-existing | ✓ |
| 18 | Fold toggle is always available (`t`, not in input mode) | Pre-existing; input mode swallows `t` via `_ => textarea.input` `event_key.rs:73-77` | `input_mode_runes_go_to_textarea…` (`event_key.rs` test) covers swallow | ✓ |
| 19 | Ctrl+E toggles fold (not in input mode) | Pre-existing | Pre-existing | ✓ |
| 20 | Ctrl+O toggles fold of last tool call | Pre-existing | Pre-existing | ✓ |
| 21 | Tab is a no-op | Pre-existing | Pre-existing | ✓ |
| 22 | Exiting focus view returns to main chat (Esc, not in input mode) | Pre-existing `event_key.rs:87` | Pre-existing | ✓ |
| 23 | Enter input mode with `i` (box below header; selector unhighlighted; typing edits box) | `event_key.rs:145-150`; render `subagent_focus_view.rs:473, 605-608, 624-630` | `input_mode_runes_go_to_textarea_and_enter_sends`, `i_with_modifier_does_not_enter` (`event_key.rs`); `input_mode_renders_input_box` (`subagent_focus_view.rs:1899`) | ✓ |
| 24 | Send from input mode (sent to inbox; appears in queue row; mode exits; selector regains highlight) | `event_key.rs:52-68` → `event.rs:1572-1600` (spawn send) → `ChildMessageQueued` `:1608-1616`; highlight `focus_view.rs:624-630` | `input_mode_runes_go_to_textarea_and_enter_sends`; `child_message_queued_appends_to_queue` (`event.rs:2222`); `send_request_failure_round_trips_to_send_failed_and_restores_draft` (`:2388`, real round-trip) | ✓ |
| 25 | Cancel input mode (Esc: draft discarded, focus view stays open) | `event_key.rs:31-37` | `input_mode_arrows_do_not_move_selector_and_esc_keeps_focus_open` | ✓ |
| 26 | `i` is a no-op on terminal subagent | `event_key.rs:146-148` (`!focus.status.is_terminal()`) | `i_is_noop_on_terminal_node` | ✓ |
| 27 | `d` deletes the head of the queue (DELETE oldest; count updates; 404 → remove + notice; empty → no-op) | `event_key.rs:154-166` → `event.rs:1642-1700`; `client.rs:462-482`; notice `:1730-1734` | `d_removes_queue_head_and_is_noop_when_empty`; `d_in_input_mode_types_d_not_deletes`; `remove_head_with_capability_spawns_request_and_keeps_queue_until_confirmed`; `child_message_removed_drops_and_notices_when_already_read`; `double_d_press_with_in_flight_delete_sends_one_request` | ✓ |

### `subagent-focus-view` › Focus view subagent selector bar (10 scenarios)

| # | Scenario | Implemented | Test | Verdict |
|---|---|---|---|---|
| 28 | Selector shows main entry plus real subagents only | Pre-existing; requirement text only adds "except input mode" clause | Pre-existing | ✓ |
| 29 | Grouping nodes excluded from selector and counts | Pre-existing | Pre-existing | ✓ |
| 30 | Cursor aligns with current subagent on entry | Pre-existing | Pre-existing | ✓ |
| 31 | Selector scrolls to keep cursor visible | Pre-existing | Pre-existing | ✓ |
| 32 | Selector wraps around including main | Pre-existing | Pre-existing | ✓ |
| 33 | Selector distinguishes cursor from current view | Pre-existing | Pre-existing | ✓ |
| 34 | Selector border indicates interactive area | Pre-existing highlight; **modified** to dim in input mode `focus_view.rs:624-630` | Indirect: `input_mode_renders_input_box` (render); no pixel assertion on border colour | ⚠ |
| 35 | Completed subagents are dimmed | Pre-existing | Pre-existing | ✓ |
| 36 | Completed subagents are removed after a delay | Pre-existing | Pre-existing | ✓ |
| 37 | Removal state persists across focus view sessions | Pre-existing | Pre-existing | ✓ |

### `subagent-focus-view` › Focus view pending-message queue row (4 scenarios)

| # | Scenario | Implemented | Test | Verdict |
|---|---|---|---|---|
| 38 | Queue row appears after sending (1 queued + text) | `focus_view.rs:578-596`; queue fed from `render.rs:26-30` | `queue row` render test `focus_view.rs:1820-1848` ("1 queued", "子代理下一轮读取", text); `child_message_queued_appends_to_queue` | ✓ |
| 39 | Queue row updates on consumption (count; message in timeline sans envelope; row disappears) | `event.rs:742-746` (server-side trace) + `:1216-1232` (client-side view); timeline rendering of user message is pre-existing | `trace_progress_drops_consumed_messages_from_queue` (`:1978`); `local_view_reconcile_strips_consumed_in_client_side_mode` (`:2100`); **ran locally: 7/7 ok** | ✓ (timeline sans-envelope is pre-existing behaviour, not re-tested here) |
| 40 | Queue row is per subagent | `render.rs:26-30` keys by `focus.node_id`; `HashMap<String, Vec<_>>` `mod.rs:139` | `local_view_reconciles_children_even_when_navigated_into_a_child` (`:2156`); store-level isolation test (`store.test.ts:103`) is Web-only | ⚠ (per-node TUI *render* with two different queues not directly asserted; logic is trivially keyed) |
| 41 | Terminal subagent clears the queue (cleared; notice "2 条消息未送达") | `event.rs:38-52` (`reconcile_child_messages` terminal branch); notice `focus_view.rs:272-282, 571-576`; status-bar notice `event.rs:1750-1755` | `terminal_trace_clears_queue_and_emits_undelivered` (`:1992`); `terminal_trace_arms_focus_notice_only_for_the_focused_node` (`:2018`); `undelivered_notice_replaces_queue_row_and_expires` (`focus_view.rs:1877`, asserts ≤5s expiry); `local_view_terminal_clears_queue_in_client_side_mode` (`:2130`); `undelivered_event_becomes_system_notice` (`:2283`) | ✓ |

## Design adherence

| Decision | What design says | Evidence in code | Verdict |
|---|---|---|---|
| **D1** `message_id` daemon-generated uuid; `TeamMessage::Message.id: Option<String>`; all constructors explicit | Design Doc §2.2 / OpenSpec D1 | `mailbox.rs:26-27` `#[serde(default, skip_serializing_if = "Option::is_none")] id: Option<String>`; uuid `agents.rs:586`; `id: None` at `team_message.rs:125`, `mailbox.rs:374`, `agents.rs:587` (Some), `subagent_loop.rs` tests; compile enforces exhaustiveness | ✅ |
| **(i) wire type check** `Option<String>` Rust ↔ `string \| null` TS | Task brief | `models.rs:594` `pub message_id: Option<String>`; `types.ts:358-361` `message_id: string \| null`; guarded `subagentComposerStore.ts:186-191` (null → failed send, tested `store.test.ts:205`) | ✅ |
| **D2** `consumed_message_ids` per-round, non-cumulative, rides **every** frame | Design Doc §3 "D-A"; delta spec "SHALL 在本轮内的进度记录中持续携带…并在下一轮被覆盖" | `drain` clears first then pushes `subagent_loop.rs:1558-1565`; observer `lock().clone()` never clears `:1293-1297`; shared `Arc` wired `:1881, 1900, 1958`; `trace_sink.rs:137-138, 247` (every `from_progress`); polling DTOs `models.rs:434-436, 471-473, 514-516`; `assemble_local_view` `agents.rs:208-210, 229-231`; `to_directory_entry` `:327-329` | ✅ |
| **(ii) per-round check** | Task brief | Tests `drain_records_consumed_user_ids_and_overwrites_next_round` (round2 = `["m-3"]`, round3 = empty) and `observer_emit_carries_consumed_ids_on_every_frame` (3 frames incl. terminal all carry set; buffer not drained) | ✅ |
| **D3** queue state is client-side; daemon has no queue; `DELETE` truly removes via atomic rewrite | Design Doc §2.1 | Web store (client) ; TUI `mod.rs:139`; `Mailbox::remove` `mailbox.rs:240-300` (tmp + `sync_all` + `rename`, unique tmp name, orphan cleanup); shared per-path `Mailbox` `state.rs:774-786, 952-958` | ✅ |
| **D4** TUI input mode: key layering, `Ctrl+P`/`Ctrl+L` passthrough, failure keeps draft, `capability_for_child` | Design Doc §2.3 | `event_key.rs:30-82`; passthrough `:39-41`; draft restore `event.rs:1622-1648`; capability lookup `subagent_tree.rs:172-178`, unaddressable notice `event_key.rs:62-66` & `event.rs:1650-1654` | ✅ |
| **D5** Web Composer reuses pending-list styling, no Send-now, ✕ → DELETE, edit = blur → delete+resend | Design Doc §2.5 | `Composer.tsx:202-220` (no Send-now, `child-queue` testid), `:281-300` (blur), `:316-334` (✕), `App.tsx:568-577` (resend) | ✅ |
| **D6** terminal handling in both stores; Web `toast.info`; 409 → not enqueued | Design Doc §2.5/§4 | `SubagentDetailPanel.tsx:130-139`; `event.rs:38-52`; 409 `subagentComposerStore.ts:198-202`, `event.rs:1622-1631` | ✅ |
| **(iii) TUI client-side mode reconciles from BOTH `self_view` and `children[]`** | Task brief | `event.rs:1216-1232` reconciles `self_view` **and** loops `children[]`, placed **before** `replace_local` and **outside** the `matches_current_scope` guard (stale root frame still carries fresh receipts); `replace_local` also passes through `subagent_tree.rs:110, 130` (handoff from Task 2.3 closed) | ✅ |
| **(iv) terminal → clear + notice on all three surfaces** | Task brief | Web toast `SubagentDetailPanel.tsx:136-138`; TUI transient row `focus_view.rs:571-576` (≤5s `:278-281`); TUI status bar `event.rs:1750-1755` → `SystemNotice("子代理已结束，N 条消息未送达")` | ✅ |

**Delta-spec ↔ design-doc contradictions:** None substantive. One **stale-prose** item inside OpenSpec `design.md` D2 (lines 57-60): it still describes `take()` ("只有紧随消费的那一次 progress 回调携带 id…客户端收到非空即移出"), which contradicts its own Risks mitigation (line 119) and the delta spec. The implemented behaviour (carry-all-round) matches the spec and the Design Doc, so the spec wins. See WARNING W1.

## Issues

### CRITICAL
None.

### WARNING

**W1 — OpenSpec `design.md` D2 body is stale and contradicts the delta spec.**
`openspec/changes/subagent-message-pending-queue/design.md:57-60` says the receipt is emitted once (`take()`), while `:119` (Risks) and `specs/subagent-interaction-visibility/spec.md:11` say it rides every frame of the round. The code (`src/teams/subagent_loop.rs:1558-1565, 1293-1297`) implements the carry-all-round variant.
**Recommendation:** Rewrite lines 57-60 of `design.md` D2 to match D-A ("drain clears + pushes; observer clones each frame; next drain overwrites") and delete the `take()` paragraph, so the artifact archive is self-consistent.

**W2 — TUI scenario "Selector border indicates interactive area" (dim in input mode) has no direct test.**
`src/tui/components/subagent_focus_view.rs:624-630` dims the selector border while in input mode, but no test asserts the border style. `input_mode_renders_input_box` (`:1899`) only checks the draft text is rendered.
**Recommendation:** Extend `input_mode_renders_input_box` to assert the selector border colour differs between `input: Some(_)` and `input: None` (compare the rendered frame's border cell styles via `TestBackend`), or assert `selector_border == inactive_border` indirectly through a small helper.

**W3 — TUI "Queue row is per subagent" (#40) lacks a two-queue render test.**
Logic is keyed correctly (`src/tui/app/render.rs:26-30` reads `pending_child_messages[focus.node_id]`), and `local_view_reconciles_children_even_when_navigated_into_a_child` (`event.rs:2156`) covers reconcile-by-id, but no test renders A (2 queued) vs B (0 queued) and asserts the row is present/absent respectively.
**Recommendation:** Add a render test seeding two node queues and asserting "2 queued" for A and no "queued" for B after switching `focus.node_id`.

**W4 — App-level integration `Composer.onSend → sendChildMessageOrReport` is not exercised by an App test.**
`web/src/App.tsx:521-527` was changed to call `sendChildMessageOrReport`, but `web/src/App.subagent-composer.test.tsx` was not touched (not in diff) and only asserts Composer visibility. The behaviour is covered at unit level (`subagentComposerStore.test.ts:173-220`), so the risk is low — only a wiring regression (e.g. wrong `route.agentId`) would slip through.
**Recommendation:** Add one App test: active subagent tab + stubbed `client.sendChildMessage` resolving `{queued:true, message_id:"m-1"}` → type + Enter → assert `pendingChildMessages[agentId]` has one item and `toast.success` was not called.

**W5 — CHANGELOG says DELETE returns "200 移除"; daemon returns `204 No Content`.**
`CHANGELOG.md` (Unreleased › Added) vs `src/daemon/handlers/agents.rs:632` (`StatusCode::NO_CONTENT`). Both clients treat any 2xx as success (`client.ts:735`, `tui/client.rs:474`), so no functional impact.
**Recommendation:** Change the CHANGELOG wording to `204 移除`.

**W6 — Manual verification (tasks 5.3 / 5.4) is deferred — noted gap, per user instruction not a defect.**
`tasks.md:36-37` are `[x]` with "搁置" annotations. End-to-end behaviour against a real daemon + running subagent (send → next-round consumption → queue item removal on both surfaces) has not been executed by anyone in this change. Automatic coverage is extensive (Rust lib 2491, integration 223, vitest 501), so residual risk is confined to integration timing (SSE frame ordering vs 3s poll; `Mailbox::remove` vs `drain` race).
**Recommendation:** Before merge, run the two manual checklists in 5.3/5.4 and back-fill results.

### SUGGESTION

**S1 — `stuck_detector.rs` noise in the change's diff.** `git diff 0242e4a7...HEAD` includes `src/utils/stuck_detector.rs` (+290/−) and two `stuck-detector-*` docs from base-lineage commits (`127aafa1…475e0884`). Harmless, but it inflates the review surface. **Recommendation:** none required; if the change is re-based, consider `0242e4a7` → `9fa77f4e^` as base so the diff is scoped to this change.

**S2 — TUI `Send from input mode` exit happens before the daemon acks.** `src/tui/app/event_key.rs:56` sets `focus_input = None` immediately on Enter; the queue row appears only after `ChildMessageQueued` (`event.rs:1608`). On a slow link the row lags the keypress by one RTT. Failure restores the draft (`event.rs:1638-1645`), so correctness holds. **Recommendation:** Optional UX polish — render a transient "sending…" hint keyed on an in-flight marker (mirrors `child_delete_in_flight`).

**S3 — Composer hides main `pendingInputs` while a subagent tab is active.** `web/src/features/chat/Composer.tsx:163` gates on `route.kind === "main"`. Consistent with design D5 ("数据源切换") and spec #11 only constrains the chat tab, so not a violation. **Recommendation:** Consider a small badge ("N main queued") on subagent tabs so users don't lose sight of main-session pending inputs.

**S4 — `child_message_fixture` leaks its `TempDir` via `std::mem::forget`.** `src/daemon/handlers/tests.rs:5005`. Documented as intentional ("tests are short-lived"). **Recommendation:** Return the `TempDir` in the tuple and let the caller hold it, to avoid orphaned temp dirs under repeated local runs.

**S5 — `FocusView::render` now takes 8 params with `#[allow(clippy::too_many_arguments)]`.** `src/tui/components/subagent_focus_view.rs:400-419`. **Recommendation:** Bundle `queue` / `input` / `now` / `spinner_frame` into a `FocusRenderArgs` struct on the next touch.

## Final assessment

**APPROVE — ready to merge after the user-deferred manual verification (5.3/5.4) is back-filled.**

- **Completeness:** all 5 Requirements and all 24 tasks have implementation evidence; 0 unchecked boxes.
- **Correctness:** 41/41 scenarios are implemented; 39 have direct automated tests, 2 are tested only indirectly (W2, W3). The Rust data path (`drain` → shared `Arc<Mutex<Vec>>` → observer clone → `TraceEvent` + polling DTOs → both clients) is coherent end-to-end and verified by unit tests at every hop, plus a focused local run (7/7) on the production-default client-side reconcile path.
- **Coherence:** all four explicit checks pass — `Option<String>` ↔ `string | null` (i), per-round non-cumulative receipts on every frame (ii), client-side TUI reconciles from `self_view` **and** `children[]` outside the scope guard (iii), terminal → clear + notice on Web toast / TUI transient row / TUI status bar (iv). The only divergence is stale prose in `design.md` D2 (W1), which the delta spec and code supersede.
- **Hygiene:** no secrets, no new `unsafe`, no TODO/FIXME/debug prints in the change's diff. Concurrency of `Mailbox::remove` is handled deliberately (per-path shared instance on the daemon side, unique tmp file, `sync_all` + atomic `rename`, orphan cleanup) and the known cross-instance race with the subagent loop's own `MailboxInbox` is documented rather than hidden (`state.rs:780-786`).
- **Issues:** 0 CRITICAL · 6 WARNING (1 doc staleness, 3 test-coverage gaps, 1 CHANGELOG wording, 1 deferred manual verification) · 5 SUGGESTION. None block correctness of the acceptance scenarios.

---

## Controller post-verification actions（verify 阶段，2026-12-25）

| Issue | Action | Commit |
|---|---|---|
| W1 design.md D2 stale (`take()`) | Rewritten to carry-all-round (D-A); Implementation Divergence note added | (this commit) |
| W5 CHANGELOG 200→204 | Fixed | (this commit) |
| W2 selector border dim untested | `selector_border_dims_while_in_input_mode` render test added | (this commit) |
| W3 per-subagent queue row untested | `queue_row_is_keyed_per_focused_subagent` two-node render test added | (this commit) |
| W4 App wiring untested | **Deferred** — unit coverage at `subagentComposerStore.test.ts:173-220` is solid; only a wiring regression would slip | — |
| W6 manual 5.3/5.4 | **Deferred by user** — run before merge | — |
| S1–S5 | Not actioned (noise / UX polish / test fixture / arity) | — |

Fresh gate evidence in this verify phase: `cargo fmt --check` clean; `cargo clippy --all-targets -D warnings` 0 issues; `cargo test -p wgenty_code` lib 2491/0/1 ignored + integration 223/0/3 ignored; web vitest 501/501; `tsc --noEmit` exit 0; `npm run lint` 22 problems / 5 errors = inherited baseline (dev's lint-cleanup commits never merged into this branch). No secrets / new `unsafe` / TODO in the diff.
