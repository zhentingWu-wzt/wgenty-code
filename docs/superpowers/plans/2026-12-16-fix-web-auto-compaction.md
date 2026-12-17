---
archived-with: 2026-12-17-fix-web-auto-compaction
status: final
---
# Web 自动上下文压缩与恢复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 Web/daemon 普通会话复用既有 compact 能力自动压缩，跨轮保存请求视图状态，并在 Kimi/LiteLLM 的 400 token-limit 错误下进行有界恢复。

**Architecture:** 共享 runtime 定义纯压缩状态及其校验，daemon 将状态版本化写入 Session metadata，和完整原始 history 通过同一 `update_session_record` 保存。普通 run 接线现有 `ApiCompactor`，token-limit 在共享 loop 中优先摘要、失败后微压缩，每轮最多恢复一次。

**Tech Stack:** Rust, Tokio, Axum, serde, existing runtime compaction helpers.

## Global Constraints

- 原始 `Session.messages` 必须保持完整；自动压缩不能把摘要或占位符写回 history。
- 旧会话、缺少 metadata、版本不支持或索引非法时必须安全降级。
- 仅明确的上下文/token 上限错误可恢复；普通 400、鉴权、参数错误不得恢复。
- 不修改 LiteLLM fallback、微压缩 `file_read` 豁免和最近工具结果保留策略。
- 中文输出与提交说明；使用现有测试替身，不调用真实付费模型。

---

### Task 1: 增加可校验、版本化的压缩视图状态

**Files:**
- Modify: `src/agent/runtime/compaction.rs`
- Modify: `src/agent/runtime/loop_.rs`
- Modify: `src/agent/runtime/mod.rs`
- Test: `src/agent/runtime/compaction.rs` (unit tests)

**Interfaces:**
- Consumes: `LoopTurnState::{compacted_summary, compaction_boundary, micro_compact_frontier}` and raw `history: &[ChatMessage]`.
- Produces: `CompactionState { version, summary: String, boundary: usize, micro_compact_frontier: usize }`, plus validation/restore/export helpers used by daemon metadata mapping.

- [x] **Step 1: Write failing tests in `src/agent/runtime/compaction.rs`**

Add tests covering: valid boundary/frontier round-trip; empty summary with non-zero boundary rejected; frontier below boundary rejected; indices past history rejected; unsupported version rejected; legacy `None` accepted as uncompressed.

- [x] **Step 2: Run focused test to verify failure**

Run: `cargo test --lib agent::runtime::compaction::tests::compaction_state -- --nocapture`
Expected: FAIL because `CompactionState` and validation helpers do not exist.

- [x] **Step 3: Implement minimal pure state model**

Add `#[derive(Debug, Clone, PartialEq, Eq)] pub struct CompactionState` in `compaction.rs` with a current-version constant and `validate(&self, history_len: usize) -> bool`, `from_loop_state(...)`, and `restore_into_loop_state(...)` helpers. In `loop_.rs` derive or implement `PartialEq` for the persisted fields and expose export/restore methods without coupling runtime to daemon/session types. Re-export from `runtime/mod.rs`.

- [x] **Step 4: Run focused tests**

Run: `cargo test --lib agent::runtime::compaction::tests::compaction_state -- --nocapture`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add src/agent/runtime/compaction.rs src/agent/runtime/loop_.rs src/agent/runtime/mod.rs
git commit -m "feat(runtime): add validated compaction view state"
```

### Task 2: 在 Session metadata 中读写压缩状态并保护手动替换

**Files:**
- Modify: `src/context/memory_session.rs`
- Modify: `src/daemon/handlers/sessions.rs`
- Modify: `src/daemon/run_loop.rs`
- Test: `src/context/memory_session.rs`, `src/daemon/run_loop.rs`

**Interfaces:**
- Consumes: `CompactionState` and validation helpers from Task 1.
- Produces: metadata decode/encode helpers; history save helper accepting optional state snapshot and clearing metadata when state is absent/invalid.

- [x] **Step 1: Write failing tests**

Add tests for metadata JSON round-trip, legacy session without key, malformed/unsupported metadata ignored, and `update_session` clearing stale auto-compaction metadata when messages are overwritten. Add daemon save-bridge tests asserting history and state are written in one `update_session_record` update and stale saves cannot overwrite newer state.

- [x] **Step 2: Run focused tests to verify failure**

Run: `cargo test --lib daemon::run_loop::tests::compaction_metadata -- --nocapture`
Expected: FAIL because metadata helpers/save state are absent.

- [x] **Step 3: Implement metadata and atomic save**

Use a single namespaced metadata key containing versioned JSON. Decode invalid metadata to `None` with a warn log. Change daemon save path to accept a compaction-state snapshot alongside history and write both inside the same `update_session_record` closure; clear the key when snapshot is `None`. In `update_session` remove the key when `body.messages` is supplied. In manual `run_compaction_turn`, clear the key after replacing history.

- [x] **Step 4: Run focused tests**

Run: `cargo test --lib daemon::run_loop::tests::compaction_metadata -- --nocapture`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add src/context/memory_session.rs src/daemon/handlers/sessions.rs src/daemon/run_loop.rs
git commit -m "fix(daemon): persist compaction view state atomically"
```

### Task 3: 将普通 daemon run 接入 ApiCompactor，并跨轮恢复

**Files:**
- Modify: `src/daemon/run_loop.rs`
- Modify: `src/agent/runtime/loop_.rs`
- Test: `src/daemon/run_loop.rs`, `src/agent/runtime/loop_tests.rs`

**Interfaces:**
- Consumes: Task 1 state helpers and Task 2 metadata/save helpers.
- Produces: ordinary `run_session_turn` passes `Some(&compactor)` in `LoopHooks`, restores validated state, and shares a state snapshot with save bridge/final save.

- [x] **Step 1: Write failing tests**

Add a daemon test proving ordinary run passes an `ApiCompactor`/calls compaction before model request, preserves raw history, and a second run restores the summary/boundary. Add a loop test proving restored state affects the next request view and external history replacement is ignored.

- [x] **Step 2: Run focused test to verify failure**

Run: `cargo test --lib daemon::run_loop::tests::auto_compaction -- --nocapture`
Expected: FAIL because ordinary run has no compactor and no restored state.

- [x] **Step 3: Implement ordinary-run wiring**

Construct `ApiCompactor` with session-resolved LLM and project memory manager; initialize `LoopTurnState` from validated metadata; wire a shared state snapshot into the save bridge and final save; include the compactor in `LoopHooks`. Keep `run_compaction_turn` manual semantics separate.

- [x] **Step 4: Run focused tests**

Run: `cargo test --lib daemon::run_loop::tests::auto_compaction -- --nocapture && cargo test --lib agent::runtime::loop_tests::restored`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add src/daemon/run_loop.rs src/agent/runtime/loop_.rs src/agent/runtime/loop_tests.rs
git commit -m "fix(daemon): wire auto-compaction into web runs"
```

### Task 4: 识别上下文/token-limit 错误并实现摘要优先、微压缩兜底恢复

**Files:**
- Modify: `src/agent/runtime/compactor.rs`
- Modify: `src/agent/runtime/loop_.rs`
- Modify: `src/agent/runtime/mod.rs`
- Test: `src/agent/runtime/loop_tests.rs`, `src/agent/runtime/compactor.rs`

**Interfaces:**
- Consumes: `ApiCompactor`/`Compactor`, existing `fallback_micro_compact` and the active request-view builder.
- Produces: error classifier for explicit token/context limit messages and a bounded per-round recovery path that rebuilds the view.

- [x] **Step 1: Write failing tests**

Add tests for exact LiteLLM/Kimi sample `400 ... exceeded model token limit`, common context-length variants, and negative cases (`400 invalid api key`, `400 invalid parameter`, timeout). In loop tests cover: token-limit with compactor summarizes then retries once; summary unavailable/fails falls back to micro-compact; retry token-limit returns error without another compaction; unchanged view does not retry.

- [x] **Step 2: Run focused tests to verify failure**

Run: `cargo test --lib is_context_limit_error -- --nocapture`
Expected: FAIL because classifier and recovery branch do not exist.

- [x] **Step 3: Implement bounded recovery**

Add `is_context_limit_error(&str) -> bool` using explicit phrases, never bare `400`. In both non-stream and streaming branches, route token-limit errors through one bounded helper that first invokes the active compactor (updating summary/boundary/view), then micro-compaction if needed; only continue when the view actually shrinks and recovery budget remains. Preserve original error if recovery cannot help.

- [x] **Step 4: Run focused tests**

Run: `cargo test --lib is_context_limit_error -- --nocapture && cargo test --lib agent::runtime::loop_tests::token_limit -- --nocapture`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add src/agent/runtime/compactor.rs src/agent/runtime/loop_.rs src/agent/runtime/mod.rs src/agent/runtime/loop_tests.rs
git commit -m "fix(runtime): recover from context token limit errors"
```

### Task 5: 完整验证与回归

**Files:**
- No product files expected unless verification finds a defect.

- [x] **Step 1: Run focused regression suites**

Run: `cargo test --lib agent::runtime`, `cargo test --lib daemon::run_loop`, `cargo test --lib context::memory_session`.
Expected: all PASS.

- [x] **Step 2: Run formatting and lint**

Run: `cargo fmt --check && cargo clippy --all-targets -- -D warnings`.
Expected: PASS; fix only concrete warnings caused by this change.

- [x] **Step 3: Run full Rust tests**

Run: `cargo test --all-targets`.
Expected: PASS.

- [x] **Step 4: Review delta specs and record verification**

Check each changed spec scenario against tests and record results in the Comet verification report before requesting review.
