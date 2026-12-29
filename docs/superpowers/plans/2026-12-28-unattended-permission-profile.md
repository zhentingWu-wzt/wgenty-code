---
archived-with: 2026-12-29-unattended-permission-profile
status: final
---
# Unattended Permission Profile (`Propose` mode) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

---
change: unattended-permission-profile
design-doc: docs/superpowers/specs/2026-12-28-unattended-permission-profile-design.md
base-ref: 82b18a2f1d4d12c7d52e5b1ca69d915b643117f7
---

**Goal:** 新增 `Propose` 权限模式——只读工具直跑，非只读工具调用强制等人批准（同进程内字节级相同重试免问），批准绝不沉淀为规则。

**Architecture:** 三层模式枚举（`RootPermissionMode` / `EffectiveMode` / `ModeKey`）各加 `Propose` 变体；在**三个** policy 调用点（`RootToolPort::execute`、`GuardingToolPort::execute`、`POST /tools/execute` handler）之前放置无状态 `propose_gate`；`ProposeApprovalCache` 挂在 `DaemonState`，以 `(tool, SHA-256(canonical args))` 为键记录人工批准；`POST /tools/resolve-permission` 对 `propose:` 前缀的请求忽略 `always`。TUI/Web 隐藏 "Always"。

**Tech Stack:** Rust（tokio、serde、sha2 已在依赖中——Task 1 核实）、React + vitest（web/）。

## Global Constraints

- 不改 `ToolPermissionPolicy::validate_tool_call` / `validate_tool_call_shared` 签名（设计 D1）。
- 现有四档（Plan/Normal/AcceptEdits/Yolo）行为逐字节不变；每条回归测试都必须断言旧行为。
- 穷举 `match` 一律显式列臂，**禁止**新增 `_ =>` 兜底来"修编译"（设计 D3）。
- Propose 的 `PermissionRequest.session_rule` 必须是 `propose:{tool}:{16 hex}` 形式，**绝不**是 `tool:{name}`（设计 D1）。
- 幂等缓存只在人批准时写入；deny/timeout 不写；内存态（设计 D6）。
- 每个 task 结束前：`cargo fmt --all`，并运行该 task 列出的测试命令；全绿后单独 commit。
- 验证命令统一前缀：`cargo test -p wgenty_code <filter>`；全量：`cargo test -p wgenty_code --all`（如项目 workspace 有多 crate，用 `cargo test --workspace`）。
- commit message 前缀按仓库惯例：`feat(permissions):` / `test(permissions):` / `feat(web):` / `docs:`。

---

## File Map

| 文件 | 职责 | 动作 |
|---|---|---|
| `src/config/agent.rs` | `RootPermissionMode` 枚举 + `auto_approves` | 修改 |
| `src/sandbox/policy.rs` | `EffectiveMode` 枚举、映射、sandbox 默认解析 | 修改 |
| `src/config/sandbox_settings.rs` | `ModeKey` 枚举 | 修改 |
| `src/permissions/propose.rs` | **新文件**：`ProposeDecision`、`propose_gate`、`propose_permission_request`、`is_propose_rule`、`ProposeApprovalCache` | 创建 |
| `src/permissions/mod.rs` | 导出 propose 模块 | 修改 |
| `src/daemon/state.rs` | `DaemonState.propose_cache` 字段 + 构造 | 修改 |
| `src/daemon/run_loop.rs` | `RootToolPort`：gate、缓存字段、`resolve_ask` 短路 + insert 兜底 | 修改 |
| `src/teams/guarding_tool_port.rs` | `SubagentPermissionContext.propose_cache`、gate、`resolve_ask` 短路 | 修改 |
| `src/tools/meta/task.rs` | `TaskTool::with_propose_cache` builder + 注入 `build_permission_context` | 修改 |
| `src/daemon/handlers/tools.rs` | `execute_tool` 的 gate；`approve_tool` 拒绝 `propose:` 规则 | 修改 |
| `src/daemon/handlers/permissions.rs` | resolve handler：`propose:` → 忽略 `always`、写缓存 | 修改 |
| `src/tui/app/types.rs` | `AgentMode::Propose` | 修改 |
| `src/tui/components/permission.rs` | Propose 下隐藏 `[a]` | 修改 |
| `src/cli/args.rs` | `sandbox status` 数组 | 修改 |
| `web/src/api/types.ts` | `PermissionMode` 联合 + `isProposeRule` helper | 修改 |
| `web/src/state/sessionManager.ts` | `isPermissionMode` 校验 | 修改 |
| `web/src/features/chat/ModelModeChips.tsx` | chips 顺序/标签 | 修改 |
| `web/src/features/permissions/PermissionModal.tsx` | 隐藏 Always | 修改 |
| `settings.json.example`, `docs/SANDBOX.md`, `CHANGELOG.md` | 文档 | 修改 |

---

### Task 1: 三层枚举新增 `Propose` + sandbox 解析

**Files:**
- Modify: `src/config/agent.rs:136-165`（`RootPermissionMode` + `auto_approves`）
- Modify: `src/sandbox/policy.rs:12-52`（`EffectiveMode` + 三个映射）、`:150-168`（`default_level` / `default_fail_mode`）
- Modify: `src/config/sandbox_settings.rs:11-18`（`ModeKey`）
- Modify: `src/cli/args.rs:1153-1159`（`sandbox status` 固定数组）
- Test: `src/sandbox/policy.rs`（`mod tests`）、`src/config/agent.rs`（`mod tests`，如无则新建）

**Interfaces:**
- Produces: `RootPermissionMode::Propose`、`EffectiveMode::Propose`、`ModeKey::Propose`；`EffectiveMode::from_root_permission_mode(RootPermissionMode::Propose) == EffectiveMode::Propose`；`EffectiveMode::Propose.as_str() == "propose"`；`RootPermissionMode::Propose.auto_approves(_) == false`。

- [x] **Step 1: 写失败测试（sandbox 解析）**

在 `src/sandbox/policy.rs` 的 `mod tests` 中追加：

```rust
    #[test]
    fn resolve_propose_matches_normal_defaults() {
        let settings = SandboxSettings::default();
        let p = SandboxPolicyResolver::resolve(EffectiveMode::Propose, &settings, "/tmp/ws");
        assert_eq!(p.level, SecurityLevel::Standard);
        assert_eq!(p.fail_mode, FailMode::HardFail);
        assert_eq!(p.source, PolicySource::Default);
        assert!(p.enabled);
    }

    #[test]
    fn resolve_propose_level_override() {
        let mut settings = SandboxSettings::default();
        settings
            .defaults_by_mode
            .insert(ModeKey::Propose, SandboxLevelSetting::High);
        let p = SandboxPolicyResolver::resolve(EffectiveMode::Propose, &settings, "/tmp/ws");
        assert_eq!(p.level, SecurityLevel::High);
        assert_eq!(p.source, PolicySource::SettingsOverride);
    }

    #[test]
    fn propose_maps_to_and_from_root_mode() {
        assert_eq!(
            EffectiveMode::from_root_permission_mode(RootPermissionMode::Propose),
            EffectiveMode::Propose
        );
        assert_eq!(EffectiveMode::Propose.as_mode_key(), ModeKey::Propose);
        assert_eq!(EffectiveMode::Propose.as_str(), "propose");
        assert_eq!(
            serde_json::to_string(&EffectiveMode::Propose).unwrap(),
            "\"propose\""
        );
        assert_eq!(
            serde_json::to_string(&RootPermissionMode::Propose).unwrap(),
            "\"propose\""
        );
    }
```

测试模块顶部确保有 `use crate::config::{ModeKey, RootPermissionMode, SandboxLevelSetting, SandboxSettings};`（按现有 import 补齐缺失项）。

- [x] **Step 2: 写失败测试（auto_approves）**

在 `src/config/agent.rs` 文件末尾追加（若已有 `mod tests` 则并入）：

```rust
#[cfg(test)]
mod propose_mode_tests {
    use super::*;

    #[test]
    fn propose_auto_approves_nothing() {
        for tool in ["file_write", "file_edit", "apply_patch", "run_shell_command", "file_read"] {
            assert!(
                !RootPermissionMode::Propose.auto_approves(tool),
                "Propose must never auto-approve {tool}"
            );
        }
    }

    #[test]
    fn existing_modes_auto_approve_unchanged() {
        assert!(RootPermissionMode::Yolo.auto_approves("file_write"));
        assert!(RootPermissionMode::AcceptEdits.auto_approves("file_write"));
        assert!(!RootPermissionMode::AcceptEdits.auto_approves("run_shell_command"));
        assert!(!RootPermissionMode::Normal.auto_approves("file_write"));
    }
}
```

- [x] **Step 3: 运行测试确认失败**

Run: `cargo test -p wgenty_code propose`
Expected: 编译错误 `no variant named Propose found`。

- [x] **Step 4: 实现枚举与映射**

`src/config/agent.rs`——枚举与 `auto_approves`：

```rust
/// - `Normal`: no short-circuit; `Ask` follows `ask_strategy` (escalate/deny).
/// - `AcceptEdits`: auto-approve `Ask` for mutating filesystem tools only.
/// - `Yolo`: auto-approve every `Ask` (guardian still runs afterwards).
/// - `Propose`: auto-approve nothing (unattended profile). Non-read-only
///   calls are gated to a human by `propose_gate` at the ToolPort call
///   sites BEFORE policy; session rules never short-circuit them.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RootPermissionMode {
    #[default]
    Normal,
    AcceptEdits,
    Yolo,
    Propose,
}

impl RootPermissionMode {
    /// Whether this mode auto-approves a policy `Ask` for the given tool.
    ///
    /// `Yolo` approves everything; `AcceptEdits` approves only mutating
    /// filesystem tools; `Normal` and `Propose` approve nothing.
    pub fn auto_approves(&self, tool_name: &str) -> bool {
        match self {
            RootPermissionMode::Yolo => true,
            RootPermissionMode::AcceptEdits => {
                matches!(tool_name, "file_write" | "file_edit" | "apply_patch")
            }
            RootPermissionMode::Normal | RootPermissionMode::Propose => false,
        }
    }
}
```

`src/sandbox/policy.rs`——枚举与三个映射：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveMode {
    Plan,
    #[default]
    Normal,
    AcceptEdits,
    Yolo,
    /// Unattended profile: read-only runs, every non-read-only call asks a
    /// human (see `permissions::propose`). Sandbox defaults match `Normal`.
    Propose,
}

impl EffectiveMode {
    pub fn as_mode_key(self) -> ModeKey {
        match self {
            Self::Plan => ModeKey::Plan,
            Self::Normal => ModeKey::Normal,
            Self::AcceptEdits => ModeKey::AcceptEdits,
            Self::Yolo => ModeKey::Yolo,
            Self::Propose => ModeKey::Propose,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Normal => "normal",
            Self::AcceptEdits => "accept_edits",
            Self::Yolo => "yolo",
            Self::Propose => "propose",
        }
    }

    /// Map from root permission mode (Plan is not representable → use
    /// [`EffectiveMode::Plan`] explicitly from the TUI).
    pub fn from_root_permission_mode(mode: crate::config::RootPermissionMode) -> Self {
        use crate::config::RootPermissionMode;
        match mode {
            RootPermissionMode::Normal => Self::Normal,
            RootPermissionMode::AcceptEdits => Self::AcceptEdits,
            RootPermissionMode::Yolo => Self::Yolo,
            RootPermissionMode::Propose => Self::Propose,
        }
    }
}
```

`src/sandbox/policy.rs`——`default_level` 把 Propose 并入 Normal 臂（`default_fail_mode` 已是 `_ => HardFail`，不改）：

```rust
    fn default_level(mode: EffectiveMode) -> SecurityLevel {
        match mode {
            // Plan ≈ Codex read-only / tighter isolation.
            EffectiveMode::Plan => SecurityLevel::High,
            // Normal + AcceptEdits ≈ Codex workspace-write (approval differs).
            // Propose shares Normal's isolation; its stricter approval lives
            // in `permissions::propose`, not in the sandbox.
            EffectiveMode::Normal | EffectiveMode::AcceptEdits | EffectiveMode::Propose => {
                SecurityLevel::Standard
            }
            // Metadata only when disabled: Yolo skips OS sandbox entirely.
            EffectiveMode::Yolo => SecurityLevel::Minimal,
        }
    }
```

`src/config/sandbox_settings.rs`：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeKey {
    Plan,
    Normal,
    AcceptEdits,
    Yolo,
    Propose,
}
```

`src/cli/args.rs:1153-1159`——数组补一行：

```rust
                for mode in [
                    EffectiveMode::Plan,
                    EffectiveMode::Normal,
                    EffectiveMode::AcceptEdits,
                    EffectiveMode::Yolo,
                    EffectiveMode::Propose,
                ] {
```

- [x] **Step 5: 编译定位所有穷举 match**

Run: `cargo check -p wgenty_code --all-targets 2>&1 | grep -E "^(error|warning: unreachable)" -A 6 | head -80`
Expected: 预期只有 `src/tui/app/types.rs`（`label`/`color`/`next`/`to_root_permission_mode`/`to_effective_mode`）报 `non-exhaustive patterns`。**TUI 留给 Task 8**；若出现其他文件，记录文件名与处理方式（显式列臂，加 `Propose` 到与 `Normal` 同臂并写注释"Propose 按 Normal 处理"），不要用 `_ =>`。

- [x] **Step 6: 运行测试确认通过**

Run: `cargo test -p wgenty_code propose && cargo test -p wgenty_code sandbox::policy`
Expected: PASS（Task 8 完成前 TUI 编译错误会阻塞 `--all-targets`，本步只跑 lib 测试；若 `cargo test` 因 TUI 编译失败，先临时完成 Task 8 Step 2 的 TUI 枚举改动再回来——两者同一 commit 也可接受）。

- [x] **Step 7: 格式化 + 提交**

```bash
cargo fmt --all
git add src/config/agent.rs src/sandbox/policy.rs src/config/sandbox_settings.rs src/cli/args.rs
git commit -m "feat(permissions): add Propose variant to RootPermissionMode/EffectiveMode/ModeKey

Sandbox defaults for Propose match Normal (Standard/HardFail), overridable via
integrations.sandbox.defaults_by_mode.propose. auto_approves(Propose) is false."
```

---

### Task 2: `propose_gate` + `ProposeApprovalCache`（纯函数模块）

**Files:**
- Create: `src/permissions/propose.rs`
- Modify: `src/permissions/mod.rs`（加 `pub mod propose; pub use propose::{...};`）
- Modify: `Cargo.toml`（仅当 `sha2` 不在依赖中时加 `sha2 = "0.10"`）
- Test: `src/permissions/propose.rs`（内嵌 `mod tests`）

**Interfaces:**
- Consumes: `EffectiveMode::Propose`（Task 1）、`crate::tools::Tool::is_read_only()`、`crate::permissions::policy::PermissionRequest { tool_name, reason, session_rule }`。
- Produces:
  - `pub const PROPOSE_RULE_PREFIX: &str = "propose:";`
  - `pub fn is_propose_rule(rule: &str) -> bool`
  - `pub enum ProposeDecision { Bypass, ForceAsk }`
  - `pub fn propose_gate(mode: EffectiveMode, tool: Option<&dyn Tool>, cache_hit: bool) -> ProposeDecision`
  - `pub fn propose_permission_request(tool_name: &str, args: &serde_json::Value) -> PermissionRequest`
  - `pub fn cache_key(tool_name: &str, args: &serde_json::Value) -> String`
  - `pub struct ProposeApprovalCache` with `new()`, `contains(&self, key:&str)->bool`, `insert(&self, key:String, session_id:String)`, `remove(&self, key:&str)`, `register_request(&self, request_id:String, key:String)`, `take_request(&self, request_id:&str)->Option<String>`, `retain_session(&self, session_id:&str)->usize`, `len(&self)->usize`.

- [x] **Step 1: 核实 sha2 依赖**

Run: `grep -n '^sha2' Cargo.toml || echo MISSING`
Expected: 有 `sha2 = "0.10"`（crate 已被 sandbox/tool_metrics 使用）；若 MISSING，在 `[dependencies]` 加 `sha2 = "0.10"`。

- [x] **Step 2: 写失败测试**

创建 `src/permissions/propose.rs`，先写测试（实现部分留空让编译失败）：

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::EffectiveMode;
    use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};
    use async_trait::async_trait;

    struct ReadOnly;
    struct WriteOnly;

    #[async_trait]
    impl Tool for ReadOnly {
        fn name(&self) -> &str { "file_read" }
        fn description(&self) -> &str { "" }
        fn input_schema(&self) -> serde_json::Value { serde_json::json!({"type":"object"}) }
        fn is_read_only(&self) -> bool { true }
        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            unreachable!()
        }
    }

    #[async_trait]
    impl Tool for WriteOnly {
        fn name(&self) -> &str { "file_write" }
        fn description(&self) -> &str { "" }
        fn input_schema(&self) -> serde_json::Value { serde_json::json!({"type":"object"}) }
        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            unreachable!()
        }
    }

    #[test]
    fn gate_forces_ask_only_for_non_read_only_in_propose() {
        let ro = ReadOnly;
        let wr = WriteOnly;
        assert_eq!(propose_gate(EffectiveMode::Propose, Some(&ro), false), ProposeDecision::Bypass);
        assert_eq!(propose_gate(EffectiveMode::Propose, Some(&wr), false), ProposeDecision::ForceAsk);
        assert_eq!(propose_gate(EffectiveMode::Normal, Some(&wr), false), ProposeDecision::Bypass);
        assert_eq!(propose_gate(EffectiveMode::Plan, Some(&wr), false), ProposeDecision::Bypass);
        assert_eq!(propose_gate(EffectiveMode::Propose, None, false), ProposeDecision::Bypass);
    }

    #[test]
    fn gate_downgrades_to_bypass_on_cache_hit() {
        let wr = WriteOnly;
        assert_eq!(propose_gate(EffectiveMode::Propose, Some(&wr), true), ProposeDecision::Bypass);
        // Mode is checked before the cache: a hit never leaks into other modes.
        assert_eq!(propose_gate(EffectiveMode::Normal, Some(&wr), true), ProposeDecision::Bypass);
    }

    #[test]
    fn request_uses_synthetic_rule_not_tool_rule() {
        let req = propose_permission_request("file_write", &serde_json::json!({"path":"a.txt"}));
        assert!(req.session_rule.starts_with("propose:file_write:"), "{}", req.session_rule);
        assert!(!req.session_rule.starts_with("tool:"));
        assert!(req.reason.contains("propose mode"));
        assert!(req.reason.contains("file_write"));
        assert!(is_propose_rule(&req.session_rule));
        assert!(!is_propose_rule("tool:file_write"));
        assert!(!is_propose_rule("path:/x"));
    }

    #[test]
    fn cache_key_is_canonical_across_key_order() {
        let a = cache_key("file_write", &serde_json::json!({"b":1,"a":2}));
        let b = cache_key("file_write", &serde_json::json!({"a":2,"b":1}));
        assert_eq!(a, b, "serde_json must be canonical (no preserve_order)");
        let c = cache_key("file_write", &serde_json::json!({"a":2,"b":3}));
        assert_ne!(a, c);
        let d = cache_key("file_edit", &serde_json::json!({"a":2,"b":1}));
        assert_ne!(b, d, "tool name is part of the key");
        assert!(a.starts_with("file_write:"));
    }

    #[test]
    fn cache_insert_contains_remove_and_restart() {
        let cache = ProposeApprovalCache::new();
        let k = cache_key("file_write", &serde_json::json!({"path":"x"}));
        assert!(!cache.contains(&k));
        cache.insert(k.clone(), "sess-1".into());
        assert!(cache.contains(&k));
        assert_eq!(cache.len(), 1);
        cache.remove(&k);
        assert!(!cache.contains(&k));
        // "Restart": a fresh instance is empty.
        assert!(!ProposeApprovalCache::new().contains(&k));
    }

    #[test]
    fn cache_retain_session_prunes_only_that_session() {
        let cache = ProposeApprovalCache::new();
        let k1 = cache_key("file_write", &serde_json::json!({"path":"1"}));
        let k2 = cache_key("file_write", &serde_json::json!({"path":"2"}));
        cache.insert(k1.clone(), "sess-1".into());
        cache.insert(k2.clone(), "sess-2".into());
        assert_eq!(cache.retain_session("sess-1"), 1);
        assert!(!cache.contains(&k1));
        assert!(cache.contains(&k2));
    }

    #[test]
    fn request_registry_is_one_shot() {
        let cache = ProposeApprovalCache::new();
        let k = cache_key("file_write", &serde_json::json!({"path":"x"}));
        cache.register_request("req-1".into(), k.clone());
        assert_eq!(cache.take_request("req-1").as_deref(), Some(k.as_str()));
        assert_eq!(cache.take_request("req-1"), None, "second take is None");
        assert_eq!(cache.take_request("unknown"), None);
    }

    #[test]
    fn cache_fifo_cap_evicts_oldest() {
        let cache = ProposeApprovalCache::with_capacity(2);
        for i in 0..3 {
            cache.insert(format!("k{i}"), "s".into());
        }
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains("k0"));
        assert!(cache.contains("k1") && cache.contains("k2"));
    }
}
```

- [x] **Step 3: 运行测试确认失败**

Run: `cargo test -p wgenty_code permissions::propose`
Expected: 编译错误（`propose_gate` 等未定义）。

- [x] **Step 4: 实现**

在 `src/permissions/propose.rs` 顶部（`mod tests` 之前）写入：

```rust
//! Propose mode (unattended permission profile): read-only tools run, every
//! non-read-only tool call becomes a human decision. The gate is evaluated at
//! each ToolPort call site BEFORE `ToolPermissionPolicy` (design D1 of
//! `docs/superpowers/specs/2026-12-28-unattended-permission-profile-design.md`),
//! so session rules / project rules / `auto_approves` never short-circuit it.
//!
//! Approvals are remembered in a process-local [`ProposeApprovalCache`] keyed
//! by `(tool, SHA-256(canonical args))` so a byte-identical retry in the same
//! daemon process does not re-ask (design D6). Nothing here is persisted.

use crate::permissions::policy::PermissionRequest;
use crate::sandbox::EffectiveMode;
use crate::tools::Tool;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// Prefix of the synthetic `session_rule` carried by every Propose ask. It
/// never collides with real rules (`tool:`/`path:`/`command:`), which is what
/// lets the resolve handler, Needs You and the clients recognise a Propose
/// ask and refuse to turn it into a persistent rule.
pub const PROPOSE_RULE_PREFIX: &str = "propose:";

/// Default FIFO cap (distinct approved calls per process).
pub const DEFAULT_CACHE_CAPACITY: usize = 4096;

pub fn is_propose_rule(rule: &str) -> bool {
    rule.starts_with(PROPOSE_RULE_PREFIX)
}

/// Outcome of [`propose_gate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposeDecision {
    /// Not a Propose ask: run the normal policy pipeline unchanged.
    Bypass,
    /// Propose + non-read-only + no cached approval: skip policy, ask a human.
    ForceAsk,
}

/// Decide whether a tool call must be escalated before policy runs.
///
/// Order: mode → read-only → cache. `tool == None` (unknown tool) bypasses:
/// `validate_tool_call_shared` already returns `Allow` for unknown tools and
/// the registry returns not-found, unchanged behaviour.
pub fn propose_gate(
    mode: EffectiveMode,
    tool: Option<&dyn Tool>,
    cache_hit: bool,
) -> ProposeDecision {
    if mode != EffectiveMode::Propose {
        return ProposeDecision::Bypass;
    }
    let Some(tool) = tool else {
        return ProposeDecision::Bypass;
    };
    if tool.is_read_only() || cache_hit {
        ProposeDecision::Bypass
    } else {
        ProposeDecision::ForceAsk
    }
}

/// Canonical cache key: `"{tool}:{sha256_hex(args.to_string())}"`.
///
/// `serde_json` is compiled without `preserve_order` in this crate, so
/// `Value::Object` is a `BTreeMap` and `to_string()` is already key-sorted.
/// `tests::cache_key_is_canonical_across_key_order` locks that assumption.
pub fn cache_key(tool_name: &str, args: &serde_json::Value) -> String {
    let digest = Sha256::digest(args.to_string().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{tool_name}:{hex}")
}

/// The `Ask` raised for a Propose-gated call. `session_rule` is synthetic
/// (`propose:{tool}:{first 16 hex of the cache key's digest}`), never
/// `tool:<name>`.
pub fn propose_permission_request(tool_name: &str, args: &serde_json::Value) -> PermissionRequest {
    let key = cache_key(tool_name, args);
    let digest_hex = key.rsplit(':').next().unwrap_or("");
    let short = &digest_hex[..digest_hex.len().min(16)];
    PermissionRequest {
        tool_name: tool_name.to_string(),
        reason: format!("propose mode: {tool_name} is not read-only and needs approval"),
        session_rule: format!("{PROPOSE_RULE_PREFIX}{tool_name}:{short}"),
    }
}

struct CacheEntry {
    session_id: String,
}

/// Process-local, in-memory approvals for Propose asks. Cloning shares storage.
#[derive(Clone)]
pub struct ProposeApprovalCache {
    entries: Arc<Mutex<HashMap<String, CacheEntry>>>,
    /// Insertion order for FIFO eviction.
    order: Arc<Mutex<VecDeque<String>>>,
    /// `request_id → cache_key` for asks currently pending on the bridge, so
    /// the resolve handler can learn the key without widening the HTTP payload.
    pending_requests: Arc<Mutex<HashMap<String, String>>>,
    capacity: usize,
}

impl Default for ProposeApprovalCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProposeApprovalCache {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CACHE_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            order: Arc::new(Mutex::new(VecDeque::new())),
            pending_requests: Arc::new(Mutex::new(HashMap::new())),
            capacity: capacity.max(1),
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.entries.lock().expect("propose cache lock poisoned").contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.entries.lock().expect("propose cache lock poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Record a human approval. Re-inserting the same key does not duplicate
    /// the FIFO entry.
    pub fn insert(&self, key: String, session_id: String) {
        let mut entries = self.entries.lock().expect("propose cache lock poisoned");
        if entries.insert(key.clone(), CacheEntry { session_id }).is_some() {
            return;
        }
        let mut order = self.order.lock().expect("propose cache lock poisoned");
        order.push_back(key);
        while order.len() > self.capacity {
            let Some(evict) = order.pop_front() else { break };
            entries.remove(&evict);
        }
    }

    pub fn remove(&self, key: &str) {
        self.entries.lock().expect("propose cache lock poisoned").remove(key);
        self.order.lock().expect("propose cache lock poisoned").retain(|k| k != key);
    }

    /// Drop every approval learned for `session_id`; returns the removed count.
    pub fn retain_session(&self, session_id: &str) -> usize {
        let mut entries = self.entries.lock().expect("propose cache lock poisoned");
        let before = entries.len();
        entries.retain(|_, e| e.session_id != session_id);
        let removed = before - entries.len();
        if removed > 0 {
            self.order
                .lock()
                .expect("propose cache lock poisoned")
                .retain(|k| entries.contains_key(k));
        }
        removed
    }

    /// Remember which cache key a pending bridge request corresponds to.
    pub fn register_request(&self, request_id: String, key: String) {
        self.pending_requests
            .lock()
            .expect("propose cache lock poisoned")
            .insert(request_id, key);
    }

    /// Take (and forget) the cache key for a request id. One-shot by design:
    /// a duplicate resolve must not re-learn the approval.
    pub fn take_request(&self, request_id: &str) -> Option<String> {
        self.pending_requests
            .lock()
            .expect("propose cache lock poisoned")
            .remove(request_id)
    }
}
```

`src/permissions/mod.rs` 追加：

```rust
pub mod propose;
pub use propose::{
    cache_key as propose_cache_key, is_propose_rule, propose_gate, propose_permission_request,
    ProposeApprovalCache, ProposeDecision, PROPOSE_RULE_PREFIX,
};
```

- [x] **Step 5: 运行测试确认通过**

Run: `cargo test -p wgenty_code permissions::propose`
Expected: PASS（8 个测试）。

- [x] **Step 6: 格式化 + 提交**

```bash
cargo fmt --all
git add src/permissions/propose.rs src/permissions/mod.rs Cargo.toml Cargo.lock
git commit -m "feat(permissions): add propose_gate and process-local ProposeApprovalCache

Gate: mode → is_read_only → cache. Propose asks carry a synthetic
'propose:<tool>:<digest>' session_rule so they can never collide with real
rules. Cache key = (tool, SHA-256(canonical args)); serde_json is canonical
without preserve_order (locked by test)."
```

---

### Task 3: `DaemonState` 持有缓存 + `RootToolPort` 接入 gate

**Files:**
- Modify: `src/daemon/state.rs:862-870`（字段声明）、`:1688`（构造）
- Modify: `src/daemon/run_loop.rs:575-615`（`RootToolPort` 字段）、`:622-650`（`new`）、`:667-700`（`new_for_test`）、`:764-841`（`resolve_ask`）、`:867-895`（`execute` gate）
- Test: `src/daemon/run_loop.rs`（现有 `mod tests`，参考 `:4496-4530` 的 `resolve_ask_fires_permission_prompt_notification_before_waiter` 写法）

**Interfaces:**
- Consumes: Task 2 全部导出。
- Produces: `DaemonState.propose_cache: Arc<ProposeApprovalCache>`；`RootToolPort.propose_cache: Arc<ProposeApprovalCache>`；`RootToolPort::with_propose_cache(self, cache) -> Self`（测试 builder）。

- [x] **Step 1: 写失败测试**

在 `src/daemon/run_loop.rs` 的 `mod tests` 中追加（先读 `:4496-4560` 现有测试，复用其 `state`/registry/file_write 构造方式；下面的 `make_state_with_write_tool()` 代表现有测试里构造 `Arc<DaemonState>` + 注册 `file_write` 的 helper，按实际名称替换）：

```rust
    #[tokio::test]
    async fn propose_root_port_forces_ask_for_write_despite_session_rule() {
        let state = make_state_with_write_tool().await;
        let rules = state.tool_executor.session_rules_handle();
        rules.write().await.insert("tool:file_write".to_string());
        let port = RootToolPort::new_for_test(
            Arc::clone(&state.tool_registry),
            Arc::clone(&rules),
            Arc::clone(&state.permission_bridge),
            None,
        )
        .with_propose_cache(Arc::clone(&state.propose_cache))
        .with_test_permission_entry(crate::permissions::PermissionModeEntry {
            root_mode: crate::config::RootPermissionMode::Propose,
            effective_mode: crate::sandbox::EffectiveMode::Propose,
        });

        let waiter = tokio::spawn({
            let port = clone_port(&port);
            async move {
                port.execute(ToolRequest {
                    name: "file_write".into(),
                    arguments: serde_json::json!({"path": "propose-root.txt", "content": "x"}),
                    invocation_id: None,
                    turn_id: None,
                })
                .await
            }
        });

        let pending = wait_for_pending(&state.permission_bridge).await;
        assert_eq!(pending.len(), 1);
        assert!(pending[0].session_rule.starts_with("propose:file_write:"), "{}", pending[0].session_rule);
        state.permission_bridge.resolve(&pending[0].request_id, true).await;
        let resp = waiter.await.expect("waiter join");
        assert!(!resp.success || resp.content.contains("success"), "{resp:?}");
    }

    #[tokio::test]
    async fn propose_root_port_read_only_tool_runs_without_ask() {
        let state = make_state_with_write_tool().await;
        let rules = state.tool_executor.session_rules_handle();
        let port = RootToolPort::new_for_test(/* same as above */)
            .with_propose_cache(Arc::clone(&state.propose_cache))
            .with_test_permission_entry(/* Propose entry as above */);
        let resp = port
            .execute(ToolRequest {
                name: "file_read".into(),
                arguments: serde_json::json!({"path": "Cargo.toml"}),
                invocation_id: None,
                turn_id: None,
            })
            .await;
        assert!(state.permission_bridge.pending().await.is_empty());
        assert!(resp.success, "{resp:?}");
    }

    #[tokio::test]
    async fn normal_root_port_still_honours_session_rule_regression() {
        let state = make_state_with_write_tool().await;
        let rules = state.tool_executor.session_rules_handle();
        rules.write().await.insert("tool:file_write".to_string());
        let port = RootToolPort::new_for_test(/* same */)
            .with_propose_cache(Arc::clone(&state.propose_cache))
            .with_test_permission_entry(crate::permissions::PermissionModeEntry::default());
        let resp = port.execute(ToolRequest { name: "file_write".into(), /* args */ invocation_id: None, turn_id: None }).await;
        assert!(state.permission_bridge.pending().await.is_empty(), "Normal must not ask when the rule is approved");
        assert!(resp.success);
    }
```

说明：`with_test_permission_entry` 是本 task 新增的测试 builder，用于让 `session_permission_entry()` 在 `state: None` 时返回指定 entry（现在它 fallback 到 `permission_modes.get(&root)`，测试里 root 是 cwd，不易控制）。`clone_port`/`wait_for_pending`/`make_state_with_write_tool` 若现有测试模块没有同名 helper，按现有等价模式内联实现，**不要**为此改生产代码。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty_code propose_root_port`
Expected: 编译错误（`with_propose_cache` / `with_test_permission_entry` 不存在）。

- [x] **Step 3: `DaemonState` 加字段**

`src/daemon/state.rs` 字段声明（紧跟 `needs_you_store` 之后）：

```rust
    /// Process-local approvals for Propose asks (change `unattended-permission-profile`).
    /// Shared by root + subagent ports like `tool_executor.session_rules`.
    pub propose_cache: Arc<crate::permissions::ProposeApprovalCache>,
```

构造（`needs_you_store,` 之后，约 `:1688`）：

```rust
            propose_cache: Arc::new(crate::permissions::ProposeApprovalCache::new()),
```

- [x] **Step 4: `RootToolPort` 加字段与 builder**

`run_loop.rs` 结构体字段（`state` 之前）：

```rust
    /// Propose-mode approvals shared with the daemon (design D6).
    propose_cache: Arc<crate::permissions::ProposeApprovalCache>,
    /// Test-only: overrides `session_permission_entry()` so tests can drive a
    /// specific mode without a `DaemonState` handle.
    #[cfg(test)]
    test_permission_entry: Option<crate::permissions::PermissionModeEntry>,
```

`new()` 初始化：`propose_cache: Arc::clone(&state.propose_cache),`。
`new_for_test()` 初始化：`propose_cache: Arc::new(crate::permissions::ProposeApprovalCache::new()),` + `#[cfg(test)] test_permission_entry: None,`。

测试 builder（放在 `with_executor_for_test` 旁）：

```rust
    #[cfg(test)]
    fn with_propose_cache(mut self, cache: Arc<crate::permissions::ProposeApprovalCache>) -> Self {
        self.propose_cache = cache;
        self
    }

    #[cfg(test)]
    fn with_test_permission_entry(
        mut self,
        entry: crate::permissions::PermissionModeEntry,
    ) -> Self {
        self.test_permission_entry = Some(entry);
        self
    }
```

`session_permission_entry()` 开头加：

```rust
        #[cfg(test)]
        if let Some(entry) = self.test_permission_entry.clone() {
            return entry;
        }
```

- [x] **Step 5: `execute` 接入 gate**

`RootToolPort::execute` 中把 "// 1. Policy validation" 整段替换为：

```rust
        // 1. Propose gate (design D1): evaluated BEFORE policy so session
        //    rules / project rules / auto_approves never short-circuit it.
        //    Mode is checked first, so non-Propose sessions are untouched.
        let gate = {
            let tool = self.registry.get(&req.name);
            let cache_hit = crate::permissions::propose_cache_key(&req.name, &req.arguments)
                .pipe(|k| self.propose_cache.contains(&k));
            crate::permissions::propose_gate(permission.effective_mode, tool.as_deref(), cache_hit)
        };
        let decision = if gate == crate::permissions::ProposeDecision::ForceAsk {
            Ok(PolicyDecision::Ask(crate::permissions::propose_permission_request(
                &req.name,
                &req.arguments,
            )))
        } else {
            let rules = self.session_rules.read().await;
            validate_tool_call_shared(&self.registry, &self.policy, &rules, &req.name, &req.arguments)
        };
```

**注意**：`request_id → cache_key` 的登记在 Step 6 的 `resolve_ask` 内完成（`request_id` 在那里才生成）。`self.registry.get()` 的返回类型按实际（`Option<Arc<dyn Tool>>` 或 `Option<&dyn Tool>`）调整 `.as_deref()`；若 `registry.get` 的参数形式与 `&req.name` 不同，按 `validate_tool_call_shared` 内（`src/tools/executor.rs:30`）的用法对齐。

```rust
        let gate = {
            let tool = self.registry.get(&req.name);
            let cache_hit = self.propose_cache.contains(&crate::permissions::propose_cache_key(
                &req.name,
                &req.arguments,
            ));
            crate::permissions::propose_gate(permission.effective_mode, tool.as_deref(), cache_hit)
        };
```

- [x] **Step 6: `resolve_ask` 登记请求 + 缓存短路 + insert 兜底**

`resolve_ask` 开头的 `rule_approved` 短路扩展为：

```rust
        let rule_approved = self.session_rules.read().await.contains(&perm.session_rule);
        let propose_ask = crate::permissions::is_propose_rule(&perm.session_rule);
        // Propose: a cached (identical-call) approval answers the ask without
        // the bridge, same short-circuit position as `rule_approved`.
        let propose_cached = propose_ask
            && self
                .propose_cache
                .contains(&crate::permissions::propose_cache_key(&perm.tool_name, propose_args));
        let mode_auto = !propose_ask && permission.root_mode.auto_approves(&perm.tool_name);
        if decide_ask(rule_approved || propose_cached, mode_auto) == AskDecision::Execute {
            return Ok(());
        }
```

其中 `propose_args` 来自 `resolve_ask` 新增的第三个参数——签名改为：

```rust
    async fn resolve_ask(
        &self,
        permission: &crate::permissions::PermissionModeEntry,
        perm: &crate::permissions::policy::PermissionRequest,
        args: &serde_json::Value,
    ) -> Result<(), ToolResponse>
```

`execute` 中两处调用改为 `self.resolve_ask(&permission, &perm, &req.arguments)`。

在 `let mut approval = StructuredApproval::policy_ask(...)` 之后、`publish_event` 之前插入：

```rust
        if propose_ask {
            self.propose_cache.register_request(
                approval.request_id.clone(),
                crate::permissions::propose_cache_key(&perm.tool_name, args),
            );
        }
```

在 `bridge.request_indefinite(approval)` 返回 `false` 的 deny 分支 `return Err(...)` 之前加 `self.propose_cache.take_request(&request_id_for_take);`（用 `let request_id = approval.request_id.clone();` 提前保存）。

末尾的规则写入加兜底：

```rust
        // Approved: persist the rule so future calls (and /tools/execute,
        // which shares this rule set) skip the prompt. Propose approvals are
        // never rules (design D2/D3 backstop) — the handler is the primary cut.
        if !propose_ask {
            self.session_rules
                .write()
                .await
                .insert(perm.session_rule.clone());
        }
```

- [x] **Step 7: 幂等测试**

追加：

```rust
    #[tokio::test]
    async fn propose_identical_retry_after_approval_does_not_ask_again() {
        let state = make_state_with_write_tool().await;
        let rules = state.tool_executor.session_rules_handle();
        let port = RootToolPort::new_for_test(/* Propose setup as in Step 1 */);
        let args = serde_json::json!({"path": "propose-idem.txt", "content": "same"});
        let key = crate::permissions::propose_cache_key("file_write", &args);

        // Simulate the handler's approve path (Task 5 wires it end-to-end):
        // the port registered the request id → key; approval inserts the key.
        let waiter = tokio::spawn({ let p = clone_port(&port); let a = args.clone(); async move { p.execute(ToolRequest { name: "file_write".into(), arguments: a, invocation_id: None, turn_id: None }).await } });
        let pending = wait_for_pending(&state.permission_bridge).await;
        assert_eq!(state.propose_cache.take_request(&pending[0].request_id).as_deref(), Some(key.as_str()));
        state.propose_cache.insert(key.clone(), "test".into());
        state.permission_bridge.resolve(&pending[0].request_id, true).await;
        waiter.await.expect("join");

        // Identical retry: no new bridge ask.
        let resp = port.execute(ToolRequest { name: "file_write".into(), arguments: args.clone(), invocation_id: None, turn_id: None }).await;
        assert!(state.permission_bridge.pending().await.is_empty());
        assert!(resp.success, "{resp:?}");
        assert!(!state.tool_executor.session_rules_handle().read().await.contains("tool:file_write"), "propose approval must not become a rule");

        // Different args: asks again.
        let waiter2 = tokio::spawn({ let p = clone_port(&port); async move { p.execute(ToolRequest { name: "file_write".into(), arguments: serde_json::json!({"path": "propose-idem.txt", "content": "CHANGED"}), invocation_id: None, turn_id: None }).await } });
        let pending2 = wait_for_pending(&state.permission_bridge).await;
        assert_eq!(pending2.len(), 1);
        state.permission_bridge.resolve(&pending2[0].request_id, false).await;
        let denied = waiter2.await.expect("join");
        assert!(!denied.success);
    }
```

- [x] **Step 7b: checkpoint 锁定测试**

`src/tools/mod.rs` 现有 `Plan` 跳过 `maybe_capture_pre_edit` 的测试旁（先 `rg -n "Plan" src/tools/mod.rs | rg -n "test|checkpoint"` 定位，复用其 `ToolContext` 构造方式）追加：

```rust
    #[test]
    fn propose_mode_still_captures_pre_edit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("cp.txt");
        std::fs::write(&target, "before").expect("write");
        let store = CheckpointStore::new(dir.path().to_path_buf());
        let ctx = ToolContext {
            agent: &test_agent_context(),
            invocation_id: ToolInvocationId::new("cp-1".into()),
            origin_turn_id: None,
            workdir: Some(dir.path()),
            effective_mode: crate::sandbox::EffectiveMode::Propose,
            checkpoint: Some(&store),
        };
        maybe_capture_pre_edit(&ctx, "file_write", &serde_json::json!({"path": target.to_string_lossy()}));
        assert!(
            store.list_files().iter().any(|p| p.ends_with("cp.txt")),
            "Propose-approved writes must be checkpointed for /undo"
        );
    }
```

（`CheckpointStore::new`/`list_files`/`test_agent_context` 按现有 API 与测试 helper 的实际名称调整；若 `maybe_capture_pre_edit` 的参数与示例不同，以其签名为准。）

- [x] **Step 8: 运行测试确认通过**

Run: `cargo test -p wgenty_code propose_ && cargo test -p wgenty_code run_loop && cargo test -p wgenty_code propose_mode_still_captures`
Expected: PASS（含现有 `run_loop` 测试无回归）。

- [x] **Step 9: 格式化 + 提交**

```bash
cargo fmt --all
git add src/daemon/state.rs src/daemon/run_loop.rs
git commit -m "feat(permissions): gate RootToolPort on Propose and short-circuit identical retries from the cache

DaemonState.propose_cache is shared like session_rules. The gate runs before
validate_tool_call_shared; ForceAsk skips policy. resolve_ask registers
request_id → cache_key for the resolve handler and never inserts a propose:
rule into session_rules."
```

---

### Task 4: `GuardingToolPort`（子代理）接入 gate + 缓存注入

**Files:**
- Modify: `src/teams/guarding_tool_port.rs:22-49`（`SubagentPermissionContext` 字段）、`:52-65`（`headless`）、`:154-170`（`resolve_ask`）、`:284-320`（`execute`）
- Modify: `src/tools/meta/task.rs:118-140`（`TaskTool` 字段）、`:160-172`（`new`）、`:292-320`（`build_permission_context`）+ 新 builder `with_propose_cache`
- Modify: `src/daemon/state.rs:1472-1486`（TaskTool 构造链加 `.with_propose_cache(...)`）
- Test: `src/teams/guarding_tool_port.rs`（现有 `mod tests`，参考 `:470-600` 的 bridge 测试）

**Interfaces:**
- Consumes: `DaemonState.propose_cache`（Task 3）、Task 2 导出。
- Produces: `SubagentPermissionContext.propose_cache: Arc<ProposeApprovalCache>`；`TaskTool::with_propose_cache(self, Arc<ProposeApprovalCache>) -> Self`。

- [x] **Step 1: 写失败测试**

在 `guarding_tool_port.rs` 的 `mod tests` 中追加（先读 `:470-560`，复用 `make_port`/`registry`/bridge 的现有构造方式；下面 `make_port_with(perm)` 代表现有 helper）：

```rust
    #[tokio::test]
    async fn propose_subagent_write_escalates_to_bridge_despite_rule() {
        let bridge = Arc::new(PermissionBridge::default());
        let mut perm = SubagentPermissionContext::headless(".", "sub-1");
        perm.bridge = Some(Arc::clone(&bridge));
        perm.root_mode = RootPermissionMode::Propose;
        perm.effective_mode = crate::sandbox::EffectiveMode::Propose;
        perm.propose_cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        perm.session_rules = Arc::new(RwLock::new(
            ["tool:file_write"].into_iter().map(String::from).collect(),
        ));
        let port = make_port_with(perm).await;

        let waiter = tokio::spawn({ let p = port.clone(); async move { p.execute(file_write_request("sub-propose.txt", "x")).await } });
        let pending = wait_pending(&bridge).await;
        assert_eq!(pending.len(), 1);
        assert!(pending[0].session_rule.starts_with("propose:file_write:"));
        bridge.resolve(&pending[0].request_id, true).await;
        let resp = waiter.await.expect("join");
        assert!(resp.success, "{resp:?}");
        assert!(!perm_rules_contains(&port, "tool:file_write").await);
    }

    #[tokio::test]
    async fn propose_subagent_identical_retry_uses_cache_without_bridge() {
        let bridge = Arc::new(PermissionBridge::default());
        let cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        let mut perm = SubagentPermissionContext::headless(".", "sub-1");
        perm.bridge = Some(Arc::clone(&bridge));
        perm.root_mode = RootPermissionMode::Propose;
        perm.effective_mode = crate::sandbox::EffectiveMode::Propose;
        perm.propose_cache = Arc::clone(&cache);
        let port = make_port_with(perm).await;
        let args = serde_json::json!({"path": "sub-propose-2.txt", "content": "same"});
        cache.insert(
            crate::permissions::propose_cache_key("file_write", &args),
            "sub-1".into(),
        );
        let resp = port.execute(ToolRequest { name: "file_write".into(), arguments: args, invocation_id: None, turn_id: None }).await;
        assert!(bridge.pending().await.is_empty());
        assert!(resp.success, "{resp:?}");
    }

    #[tokio::test]
    async fn normal_subagent_still_bypasses_on_session_rule_regression() {
        let bridge = Arc::new(PermissionBridge::default());
        let mut perm = SubagentPermissionContext::headless(".", "sub-1");
        perm.bridge = Some(Arc::clone(&bridge));
        perm.propose_cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        perm.session_rules = Arc::new(RwLock::new(["tool:file_write"].into_iter().map(String::from).collect()));
        let port = make_port_with(perm).await;
        let resp = port.execute(ToolRequest { name: "file_write".into(), arguments: serde_json::json!({"path": "n.txt", "content": "x"}), invocation_id: None, turn_id: None }).await;
        assert!(bridge.pending().await.is_empty());
        assert!(resp.success);
    }
```

（`port.clone()`：`GuardingToolPort<'_>` 若未实现 `Clone`，用 `Arc` 包装或按现有测试用 `tokio::spawn` + 生命周期方案——先看 `:470-535` 现有测试如何跨 await 持有 port。）

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty_code propose_subagent`
Expected: 编译错误（`propose_cache` 字段不存在）。

- [x] **Step 3: `SubagentPermissionContext` 加字段**

```rust
    /// Propose-mode approvals shared with the root port (design D6).
    pub propose_cache: Arc<crate::permissions::ProposeApprovalCache>,
```

`headless()` 初始化：`propose_cache: Arc::new(crate::permissions::ProposeApprovalCache::new()),`。
**编译器会列出所有其他 `SubagentPermissionContext { ... }` 字面量构造点**（`tools/meta/task.rs:303`、`teams/subagent_loop.rs:1113` 若为字面量、以及各测试）——逐一补字段，测试里用 `Arc::new(ProposeApprovalCache::new())`。

- [x] **Step 4: `TaskTool` builder + 注入**

`TaskTool` 字段（`session_rules` 之后）：

```rust
    /// Shared Propose approval cache (root + subagents).
    propose_cache: Option<Arc<crate::permissions::ProposeApprovalCache>>,
```

`new()` 初始化 `propose_cache: None,`。builder：

```rust
    pub fn with_propose_cache(
        mut self,
        cache: Arc<crate::permissions::ProposeApprovalCache>,
    ) -> Self {
        self.propose_cache = Some(cache);
        self
    }
```

`build_permission_context` 加：

```rust
            propose_cache: self
                .propose_cache
                .clone()
                .unwrap_or_else(|| Arc::new(crate::permissions::ProposeApprovalCache::new())),
```

`daemon/state.rs:1481-1482` 构造链追加：`.with_propose_cache(Arc::clone(&propose_cache))`（`propose_cache` 变量在 Task 3 Step 3 的 `DaemonState::new` 内是内联 `Arc::new(...)`——改为先 `let propose_cache = Arc::new(crate::permissions::ProposeApprovalCache::new());` 再在两处使用）。

- [x] **Step 5: `GuardingToolPort::execute` 接入 gate**

把 `let decision = { let rules = ...; validate_tool_call_shared(...) }` 替换为：

```rust
        // Propose gate before policy (design D1), same as RootToolPort.
        let gate = {
            let tool = self.registry.get(&req.name);
            let cache_hit = self.permission.propose_cache.contains(
                &crate::permissions::propose_cache_key(&req.name, &req.arguments),
            );
            crate::permissions::propose_gate(self.permission.effective_mode, tool.as_deref(), cache_hit)
        };
        let decision = if gate == crate::permissions::ProposeDecision::ForceAsk {
            Ok(PolicyDecision::Ask(crate::permissions::propose_permission_request(
                &req.name,
                &req.arguments,
            )))
        } else {
            let rules = self.permission.session_rules.read().await;
            match validate_tool_call_shared(
                self.registry,
                &self.permission.policy,
                &rules,
                &req.name,
                &req.arguments,
            ) {
                Ok(d) => Ok(d),
                Err(e) => Err(e),
            }
        };
        let decision = match decision {
            Ok(d) => d,
            Err(e) => {
                self.record_denial(&req.name, e.code.as_deref().unwrap_or("policy_error"));
                return Self::fail(e.code.as_deref().unwrap_or("policy_error"), e.message);
            }
        };
```

（若原代码的 `Err` 分支已经 `return`，则保持原结构，只在 `Ok` 分支前加 gate——以最小 diff 为准。）

- [x] **Step 6: `GuardingToolPort::resolve_ask` 签名 + 短路 + 登记**

签名改为 `async fn resolve_ask(&self, perm: &PermissionRequest, args: &serde_json::Value) -> Result<(), ToolResponse>`；`execute` 调用处传 `&req.arguments`。

开头 rules 短路改为：

```rust
        let propose_ask = crate::permissions::is_propose_rule(&perm.session_rule);
        let propose_cached = propose_ask
            && self.permission.propose_cache.contains(
                &crate::permissions::propose_cache_key(&perm.tool_name, args),
            );
        {
            let rules = self.permission.session_rules.read().await;
            if rules.contains(&perm.session_rule) || propose_cached {
                return Ok(());
            }
        }

        // Root agent runtime mode bypass ... (unchanged comment)
        if !propose_ask && self.permission.root_mode.auto_approves(&perm.tool_name) {
```

`let mut approval = StructuredApproval::policy_ask(...)` 之后、`self.record_event("approval_requested", ...)` 之前：

```rust
        if propose_ask {
            self.permission.propose_cache.register_request(
                approval.request_id.clone(),
                crate::permissions::propose_cache_key(&perm.tool_name, args),
            );
        }
        let request_id = approval.request_id.clone();
```

`bridge.request_with_timeout(...)` 之后、`if approved` 判断前：`self.permission.propose_cache.take_request(&request_id);`（无论结果，子代理超时路径由 `WaiterGuard` 收尾，这里显式清侧表）。

- [x] **Step 7: 运行测试确认通过**

Run: `cargo test -p wgenty_code propose_subagent && cargo test -p wgenty_code guarding_tool_port && cargo test -p wgenty_code task::`
Expected: PASS。

- [x] **Step 8: 格式化 + 提交**

```bash
cargo fmt --all
git add src/teams/guarding_tool_port.rs src/tools/meta/task.rs src/daemon/state.rs
git commit -m "feat(permissions): subagent GuardingToolPort follows Propose — gate before policy, shared approval cache

SubagentPermissionContext.propose_cache is injected from DaemonState via
TaskTool::with_propose_cache, so root-approved identical calls are not
re-asked by subagents of the same daemon."
```

---

### Task 5: resolve handler 切断 "Always" + `execute_tool` gate + `approve_tool` 拒绝 `propose:`

**Files:**
- Modify: `src/daemon/handlers/permissions.rs:31-70`（`resolve_subagent_permission`）
- Modify: `src/daemon/handlers/tools.rs:62-230`（`execute_tool`）、`:232-245`（`approve_tool`）
- Test: `src/daemon/handlers/tests.rs`（现有模块）

**Interfaces:**
- Consumes: `state.propose_cache`、`is_propose_rule`、`propose_gate`、`propose_permission_request`（Task 2/3）。
- Produces: 无新公开接口；行为变化仅限 `propose:` 前缀请求。

- [x] **Step 1: 写失败测试（handler 层）**

在 `src/daemon/handlers/tests.rs` 追加（先 grep 该文件里现有 `resolve-permission` / `permission-mode` 测试，复用其 `TestApp`/`Router` 构造 helper，名称按实际替换）：

```rust
    #[tokio::test]
    async fn resolve_permission_ignores_always_for_propose_asks() {
        let (state, app) = test_app().await;
        // Put the session in Propose.
        let mut events = state.global_event_hub.subscribe();
        let resp = post_json(&app, "/api/v1/permission-mode", &serde_json::json!({
            "session_id": "s-propose", "mode": "propose"
        })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        // Broadcast carries the serde value "propose" (no handler change needed).
        let mut saw_propose = false;
        for _ in 0..20 {
            let Ok(ev) = events.try_recv() else { break };
            if matches!(ev.kind, crate::daemon::global_events::GlobalEventKind::ModeChanged)
                && ev.data["mode"] == serde_json::json!("propose")
            {
                saw_propose = true;
            }
        }
        assert!(saw_propose, "ModeChanged broadcast must carry mode == \"propose\"");

        // Drive a root write through the port so the gate raises a Propose ask.
        let port = test_root_port(&state, "s-propose").await;
        let waiter = tokio::spawn({
            let port = clone_port(&port);
            async move {
                port.execute(ToolRequest {
                    name: "file_write".into(),
                    arguments: serde_json::json!({"path": "handler-propose.txt", "content": "x"}),
                    invocation_id: None,
                    turn_id: None,
                })
                .await
            }
        });
        let pending = state.permission_bridge.pending().await;
        assert_eq!(pending.len(), 1);
        let rule = pending[0].session_rule.clone();
        assert!(rule.starts_with("propose:file_write:"), "{rule}");
        let request_id = pending[0].request_id.clone();

        // "Always" must be ignored: no rule learned, cache populated.
        let resp = post_json(&app, "/api/v1/tools/resolve-permission", &serde_json::json!({
            "request_id": request_id, "approved": true, "always": true, "session_rule": rule
        })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!state.tool_executor.session_rules_handle().read().await.contains("tool:file_write"));
        assert!(!state.propose_cache.is_empty());
        waiter.await.expect("join");

        // GET /permission-mode reports propose.
        let get = get_json(&app, "/api/v1/permission-mode?session_id=s-propose").await;
        assert_eq!(get["mode"], serde_json::json!("propose"));
    }

    #[tokio::test]
    async fn resolve_permission_still_learns_rule_for_normal_asks_regression() {
        let (state, app) = test_app().await;
        let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
            "req-normal", "s-normal", "file_write", "test", "tool:file_write",
        );
        let waiter = tokio::spawn({
            let b = Arc::clone(&state.permission_bridge);
            async move { b.request_indefinite(approval).await }
        });
        while state.permission_bridge.pending().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let resp = post_json(&app, "/api/v1/tools/resolve-permission", &serde_json::json!({
            "request_id": "req-normal", "approved": true, "always": true, "session_rule": "tool:file_write"
        })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.tool_executor.session_rules_handle().read().await.contains("tool:file_write"));
        assert!(waiter.await.expect("join"));
    }

    #[tokio::test]
    async fn execute_tool_endpoint_returns_permission_required_for_propose_write() {
        let (state, app) = test_app().await;
        post_json(&app, "/api/v1/permission-mode", &serde_json::json!({"session_id": "s-ex", "mode": "propose"})).await;
        state.tool_executor.approve_rule("tool:file_write".into()).await;
        let resp = post_json(&app, "/api/v1/tools/execute", &serde_json::json!({
            "session_id": "s-ex", "tool_name": "file_write",
            "arguments": {"path": "ex-propose.txt", "content": "x"}
        })).await;
        let body: serde_json::Value = resp.json().await;
        assert_eq!(body["success"], serde_json::json!(false));
        let pr = body["permission_required"].as_object().expect("permission_required");
        assert!(pr["session_rule"].as_str().unwrap().starts_with("propose:file_write:"), "{pr:?}");
        let _ = state;
    }

    #[tokio::test]
    async fn approve_tool_rejects_propose_rule() {
        let (_state, app) = test_app().await;
        let resp = post_json(&app, "/api/v1/tools/approve", &serde_json::json!({
            "session_rule": "propose:file_write:abcdef0123456789"
        })).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
```

（先确认 `approve_tool` 的路由路径——`src/daemon/mod.rs` 里 `POST .../approve`——以及 `ExecuteToolRequest`/`ResolveSubagentPermissionRequest` 字段名与示例一致。）

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty_code propose_ && cargo test -p wgenty_code approve_tool_rejects`
Expected: FAIL（`always` 仍写规则 / `execute_tool` 直接放行 / `approve_tool` 返回 200）。

- [x] **Step 3: 实现 resolve handler 切断**

`handlers/permissions.rs` `resolve_subagent_permission` 中把 `Outcome::Resolved => { ... }` 分支改为：

```rust
        Outcome::Resolved => {
            // Propose asks (synthetic `propose:` rule) never become rules:
            // `always` is ignored and the approval is remembered in the
            // process-local cache instead (design D2/D3).
            let propose_rule = body
                .session_rule
                .as_deref()
                .is_some_and(crate::permissions::is_propose_rule);
            if body.approved {
                if propose_rule {
                    if let Some(key) = state.propose_cache.take_request(&body.request_id) {
                        let session_id = body.session_id.clone().unwrap_or_else(|| "unknown".into());
                        state.propose_cache.insert(key, session_id);
                    }
                } else if body.always {
                    if let Some(rule) = body.session_rule.clone() {
                        state.tool_executor.approve_rule(rule.clone()).await;
                        // deprecated(compat): legacy global rule scope, see Task 12.
                        state.approve_rule("default", rule).await;
                    }
                }
            } else {
                // Denied: forget the pending key so it cannot be learned later.
                state.propose_cache.take_request(&body.request_id);
            }
            Ok(Json(serde_json::json!({ "success": true, "resolved": true })))
        }
```

`ResolveSubagentPermissionRequest` 若没有 `session_id` 字段，则用 pending approval 的 `from`（root 端口的 `from` 就是 session id）：在 `resolve` 之前 `let from = state.permission_bridge.pending().await.into_iter().find(|a| a.request_id == body.request_id).map(|a| a.from);`，然后 `insert(key, from.unwrap_or_else(|| "unknown".into()))`。**优先用 `from`**，不改请求模型。

- [x] **Step 4: `execute_tool` gate**

`handlers/tools.rs::execute_tool` 中 `let decision = { ... validate_tool_call_shared ... }` 之前插入：

```rust
    // Propose gate before policy (design D1): this endpoint is not a
    // ToolPort, so it must apply the same gate or it would silently
    // rule-approve writes in Propose sessions.
    let propose_decision = {
        let tool = state.tool_registry.get(tool_name);
        let cache_hit = state
            .propose_cache
            .contains(&crate::permissions::propose_cache_key(tool_name, args));
        crate::permissions::propose_gate(mode_entry.effective_mode, tool.as_deref(), cache_hit)
    };
```

随后 `match decision` 之前包一层：

```rust
    let decision = if propose_decision == crate::permissions::ProposeDecision::ForceAsk {
        Ok(PolicyDecision::Ask(
            crate::permissions::propose_permission_request(tool_name, args),
        ))
    } else {
        decision
    };
```

`Ask` 分支里 `let mode_auto = mode_entry.root_mode.auto_approves(tool_name);` 改为 `let mode_auto = !crate::permissions::is_propose_rule(&req.session_rule) && mode_entry.root_mode.auto_approves(tool_name);`（Propose 的 `auto_approves` 本就 false，此处是显式防御）。该分支最终返回 `permission_required: Some(PermissionRequiredInfo { session_rule: req.session_rule, .. })`——客户端拿到的就是 `propose:` 规则，随后走 resolve handler 的 Propose 路径（Task 5 Step 3），`request_id` 由客户端用 `pending-permissions` 查询（root 端口路径）；对 `/tools/execute` 直接返回的 `permission_required`（无 request_id），客户端**不能**用 `/tools/execute` + `approve_tool` 绕过——这正是 Step 5 拒绝 `propose:` 的原因。

- [x] **Step 5: `approve_tool` 拒绝 `propose:` 规则**

```rust
pub async fn approve_tool(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<ApproveToolRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if crate::permissions::is_propose_rule(&body.session_rule) {
        return Err(StatusCode::BAD_REQUEST);
    }
    state.tool_executor.approve_rule(body.session_rule.clone()).await;
    // deprecated(compat): legacy chat_stream client path; server-side callers
    // must pass session_id. Removal is a separate change.
    state.approve_rule("default", body.session_rule).await;
    Ok(Json(serde_json::json!({"success": true})))
}
```

返回类型从 `Json<...>` 改为 `Result<Json<...>, StatusCode>`——确认 axum 路由接受（接受）。`unapprove_tool` 不改（移除无害）。

- [x] **Step 6: 运行测试确认通过**

Run: `cargo test -p wgenty_code handlers::`
Expected: PASS（含上述 4 个新测试 + 现有 handler 测试无回归）。

- [x] **Step 7: 格式化 + 提交**

```bash
cargo fmt --all
git add src/daemon/handlers/permissions.rs src/daemon/handlers/tools.rs src/daemon/handlers/tests.rs
git commit -m "feat(permissions): resolve handler ignores always for propose: asks and caches the approval; /tools/execute gated; /tools/approve rejects propose: rules"
```

---

### Task 6: 持久化 + 广播测试锁定（无生产代码改动）

**Files:**
- Test: `src/permissions/mode_store.rs`（`mod tests`）、`src/context/memory_session.rs`（`mod tests`）

**Interfaces:**
- Consumes: Task 1 枚举。
- Produces: 无。

- [x] **Step 1: 写测试**

`mode_store.rs` tests：

```rust
    #[test]
    fn propose_round_trips_through_persist_unlike_plan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("permission-modes.json");
        let store = PermissionModeStore::with_persist_path(path.clone());
        let ws = dir.path().join("ws");
        store.set(ws.clone(), RootPermissionMode::Propose, EffectiveMode::Propose);
        store.persist().expect("persist");

        let reloaded = PermissionModeStore::with_persist_path(path);
        reloaded.load_persisted();
        let entry = reloaded.get(&ws);
        assert_eq!(entry.root_mode, RootPermissionMode::Propose);
        assert_eq!(entry.effective_mode, EffectiveMode::Propose);
    }
```

`memory_session.rs` tests（先看 `:1368-1390` 现有 "Plan 不持久化" 测试，仿写）：

```rust
    #[test]
    fn propose_override_survives_session_save_load() {
        let session = Session::with_id("s-propose", None).with_permission_override(
            crate::permissions::PermissionModeEntry {
                root_mode: crate::config::RootPermissionMode::Propose,
                effective_mode: crate::sandbox::EffectiveMode::Propose,
            },
        );
        let restored = round_trip(session); // 现有测试里的序列化/反序列化 helper，按实际名称
        let entry = restored.permission_override.expect("override");
        assert_eq!(entry.root_mode, crate::config::RootPermissionMode::Propose);
        assert_eq!(entry.effective_mode, crate::sandbox::EffectiveMode::Propose);
    }
```

- [x] **Step 2: 运行测试**

Run: `cargo test -p wgenty_code mode_store && cargo test -p wgenty_code memory_session`
Expected: PASS（设计断言"无需改代码"；若 FAIL，说明持久化路径有未预见的枚举分支——按 Debug Gate 处理，不要硬改测试）。

- [x] **Step 3: 提交**

```bash
git add src/permissions/mode_store.rs src/context/memory_session.rs
git commit -m "test(permissions): lock that propose persists (unlike Plan) across mode_store and session save/load"
```

---

### Task 7: TUI — `AgentMode::Propose` + 权限面板隐藏 Always

**Files:**
- Modify: `src/tui/app/types.rs:12-70`（`AgentMode` 及其 5 个 match）
- Modify: `src/tui/components/permission.rs:95-110`（`handle_key`）、`:140-150`（`render` 提示行）
- Modify: `locales/en.ftl`、`locales/zh.ftl`（若存在 mode 描述文案 key；`rg -n "accept_edit|yolo" locales/` 定位）

**Interfaces:**
- Consumes: `RootPermissionMode::Propose`、`EffectiveMode::Propose`。
- Produces: `AgentMode::Propose`；`AgentMode::label() == "PROPOSE"`；`next()` 环 Normal → PlanMode → Propose → AcceptEdits → Yolo → Normal。

- [x] **Step 1: 写失败测试**

`types.rs` tests（现有 `mod tests` 在 `:110+`）：

```rust
    #[test]
    fn propose_mode_maps_to_propose_enums() {
        assert_eq!(AgentMode::Propose.to_root_permission_mode(), RootPermissionMode::Propose);
        assert_eq!(AgentMode::Propose.to_effective_mode(), EffectiveMode::Propose);
        assert_eq!(AgentMode::Propose.label(), "PROPOSE");
    }

    #[test]
    fn mode_cycle_includes_propose() {
        assert_eq!(AgentMode::Normal.next(), AgentMode::PlanMode);
        assert_eq!(AgentMode::PlanMode.next(), AgentMode::Propose);
        assert_eq!(AgentMode::Propose.next(), AgentMode::AcceptEdits);
        assert_eq!(AgentMode::AcceptEdits.next(), AgentMode::Yolo);
        assert_eq!(AgentMode::Yolo.next(), AgentMode::Normal);
    }
```

`permission.rs` tests（若无 `mod tests` 则新建；`PermissionState` 字段均为 pub）：

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn propose_ask_treats_always_key_as_allow_once() {
        let mut state = PermissionState::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.show("propose mode: file_write needs approval".into(), "propose:file_write:abcd".into(), PermissionResponder(Some(tx)));
        assert!(state.handle_key(&key('a')));
        assert_eq!(rx.blocking_recv(), Some(PermissionResponse::AllowOnce));
    }

    #[test]
    fn normal_ask_keeps_always_allow() {
        let mut state = PermissionState::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.show("w".into(), "tool:file_write".into(), PermissionResponder(Some(tx)));
        assert!(state.handle_key(&key('a')));
        assert_eq!(rx.blocking_recv(), Some(PermissionResponse::AlwaysAllow));
    }

    #[test]
    fn hint_hides_always_for_propose() {
        let mut state = PermissionState::new();
        state.rule = "propose:file_write:abcd".into();
        assert!(!state.hint_line().contains("Always"));
        state.rule = "tool:file_write".into();
        assert!(state.hint_line().contains("Always"));
    }
}
```

（`PermissionResponder` 的实际定义在 `tui/app/types.rs`——若不是 tuple struct 包 `Option<Sender>`，按实际调整 `rx.blocking_recv()` 的断言方式。）

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty_code propose_mode_maps && cargo test -p wgenty_code propose_ask_treats`
Expected: 编译错误（`AgentMode::Propose` 不存在）。

- [x] **Step 3: 实现 `AgentMode::Propose`**

```rust
pub enum AgentMode {
    Normal,
    PlanMode,
    AcceptEdits,
    Yolo,
    /// Unattended profile: read-only tools run, every write asks (Shift+Tab cycle).
    Propose,
}
```

五个 match 显式加臂：

```rust
            AgentMode::Propose => "PROPOSE",
            AgentMode::Propose => Color::Rgb(80, 200, 230),
            AgentMode::PlanMode => AgentMode::Propose,
            AgentMode::Propose => AgentMode::AcceptEdits,
            AgentMode::Propose => crate::config::agent::RootPermissionMode::Propose,
            AgentMode::Propose => crate::sandbox::EffectiveMode::Propose,
```

- [x] **Step 4: 权限面板隐藏 Always**

`handle_key`：

```rust
            KeyCode::Char('a') => {
                // Propose approvals are per-call: "always" degrades to "once".
                let response = if crate::permissions::is_propose_rule(&self.rule) {
                    PermissionResponse::AllowOnce
                } else {
                    PermissionResponse::AlwaysAllow
                };
                self.respond(response)
            }
```

新增 `hint_line()` 并在 `render` 使用：

```rust
impl PermissionState {
    /// Key hints; Propose asks hide "Always" because it is never honored.
    pub fn hint_line(&self) -> &'static str {
        if crate::permissions::is_propose_rule(&self.rule) {
            " [y] Allow once    [n] Deny    (propose mode: every write is approved per call)"
        } else {
            " [y] Allow once    [a] Always allow    [n] Deny"
        }
    }
}
```

`render` 中 `lines.push(Line::from(Span::styled(" [y] Allow once    [a] Always allow    [n] Deny", ...)))` 改为 `lines.push(Line::from(Span::styled(state.hint_line(), ...)))`。

- [x] **Step 5: 运行测试 + 全量编译**

Run: `cargo test -p wgenty_code tui:: && cargo check -p wgenty_code --all-targets`
Expected: PASS；`--all-targets` 零 error（Task 1 遗留的 TUI 编译错误至此消除）。

- [x] **Step 6: 格式化 + 提交**

```bash
cargo fmt --all
git add src/tui/app/types.rs src/tui/components/permission.rs
git commit -m "feat(tui): add Propose to the Shift+Tab mode cycle; permission panel hides Always for propose: asks"
```

---

### Task 8: Web — mode chips + `PermissionModal` 隐藏 Always

**Files:**
- Modify: `web/src/api/types.ts:155`（`PermissionMode`）、文件末尾加 `isProposeRule`
- Modify: `web/src/state/sessionManager.ts:126-128`（`isPermissionMode`）
- Modify: `web/src/features/chat/ModelModeChips.tsx:7-11`（labels + order）
- Modify: `web/src/features/permissions/PermissionModal.tsx:30-60`（两处 `ModalShell` 调用传 `rule`，`ModalShell` 内按 rule 隐藏）
- Test: `web/src/features/permissions/PermissionModal.test.tsx`（新建）、`web/src/state/sessionManager.test.ts`（若存在则追加）

**Interfaces:**
- Consumes: 后端 `"propose"` 字符串、`session_rule` 的 `propose:` 前缀。
- Produces: `PermissionMode` 含 `"propose"`；`export function isProposeRule(rule: string): boolean`。

- [x] **Step 1: 写失败测试**

`web/src/features/permissions/PermissionModal.test.tsx`：

```tsx
import { describe, it, expect } from "vitest";
import { render, screen } from "@testing-library/react";
import { PermissionModal } from "./PermissionModal";
import { useSessionStore } from "../../state/sessionContext";

vi.mock("../../state/sessionContext", () => ({
  useSessionStore: (selector: (s: unknown) => unknown) =>
    selector({
      pendingPermission: null,
      resolvePermission: () => {},
      pendingSubagent: {
        request_id: "r1",
        tool: "file_write",
        policy_reason: "propose mode: file_write is not read-only and needs approval",
        session_rule: "propose:file_write:abcdef0123456789",
      },
      clearSubagentPermission: () => {},
    }),
}));

describe("PermissionModal under propose", () => {
  it("hides the Always button for propose: rules", () => {
    render(<PermissionModal client={{} as never} />);
    expect(screen.getByText("Allow once")).toBeInTheDocument();
    expect(screen.queryByText(/always/i)).toBeNull();
  });
});
```

（先看 `web/src/App.test.tsx` 如何 mock `sessionContext`/渲染组件，按项目实际 testing-library 用法调整；`vi` 需要 `import { vi } from "vitest"`。）

`sessionManager` 测试：

```ts
import { describe, it, expect } from "vitest";
import { isPermissionMode } from "./sessionManager";

describe("isPermissionMode", () => {
  it("accepts propose", () => {
    expect(isPermissionMode("propose")).toBe(true);
  });
  it("still rejects unknown", () => {
    expect(isPermissionMode("yolo2")).toBe(false);
  });
});
```

（`isPermissionMode` 当前不是 `export`——本 task 导出它以便测试。）

- [x] **Step 2: 运行测试确认失败**

Run: `cd web && npx vitest run src/features/permissions src/state`
Expected: FAIL（`propose` 不是合法 mode / Always 按钮仍渲染）。

- [x] **Step 3: 实现**

`types.ts`：

```ts
/** Mirrors `RootPermissionMode` (src/config/agent.rs). serde rename_all = snake_case. */
export type PermissionMode = "normal" | "accept_edits" | "yolo" | "propose";

/** Propose asks carry a synthetic `propose:<tool>:<digest>` rule; "always" is never honored for them. */
export function isProposeRule(rule: string | undefined | null): boolean {
  return !!rule && rule.startsWith("propose:");
}
```

`sessionManager.ts`：

```ts
export function isPermissionMode(value: unknown): value is PermissionMode {
  return (
    value === "normal" ||
    value === "accept_edits" ||
    value === "yolo" ||
    value === "propose"
  );
}
```

`ModelModeChips.tsx`：

```ts
const MODE_LABELS: Record<PermissionMode, string> = {
  normal: "normal",
  accept_edits: "accept edits",
  yolo: "yolo",
  propose: "propose",
};
const MODE_ORDER: PermissionMode[] = ["normal", "accept_edits", "propose", "yolo"];
```

`PermissionModal.tsx` `ModalShell`：签名已有 `rule: string`；在按钮区：

```tsx
          <Button onClick={() => onChoose("allowOnce")}>Allow once</Button>
          {!isProposeRule(rule) && (
            <Button variant="outline" onClick={() => onChoose("alwaysAllow")}>
              {/* existing label text, unchanged */}
            </Button>
          )}
```

并把 `import type { PermissionDecision } from "../../api/types";` 改为同时导入 `isProposeRule`。

- [x] **Step 4: 运行测试 + lint + 类型检查**

Run: `cd web && npx vitest run && npx tsc --noEmit -p tsconfig.json`
Expected: PASS（若项目无 `tsc` 脚本，用 `npm run build` 或 `npm run lint` 中实际存在的命令）。

- [x] **Step 5: 提交**

```bash
git add web/src/api/types.ts web/src/state/sessionManager.ts web/src/features/chat/ModelModeChips.tsx web/src/features/permissions/PermissionModal.tsx web/src/features/permissions/PermissionModal.test.tsx
git commit -m "feat(web): add propose mode chip; PermissionModal hides Always for propose: asks"
```

---

### Task 9: 文档 + 全量验证

**Files:**
- Modify: `settings.json.example`（`agent.permission_mode` 注释）
- Modify: `docs/SANDBOX.md`（矩阵表）
- Modify: `CHANGELOG.md`

- [x] **Step 1: 文档**

`settings.json.example`：找到 `permission_mode` 行，注释追加 `// "propose": unattended — read-only tools run, every write needs approval`。
`docs/SANDBOX.md`：模式矩阵表加一行 `| Propose | Standard | HardFail | Full |`（按表头列顺序；先读表头）。
`CHANGELOG.md` 顶部：

```markdown
- `feat(permissions)`: add `Propose` mode — read-only tools run directly, every non-read-only call waits for a human; approvals cover byte-identical retries within the daemon process and are never persisted as rules. Rollback note: a `permission-modes.json` containing `"propose"` is treated as corrupt by older binaries (all projects fall back to Normal).
```

- [x] **Step 2: 全量验证**

Run: `cargo fmt --all -- --check && cargo clippy -p wgenty_code --all-targets -- -D warnings && cargo test -p wgenty_code --all && cd web && npm test`
Expected: 零 warning、全绿。

- [x] **Step 3: OpenSpec 校验 + 勾选 tasks.md**

Run: `openspec validate unattended-permission-profile --strict`
Expected: valid。然后把 `openspec/changes/unattended-permission-profile/tasks.md` 中 1.1–4.3 全部勾选（`- [ ]` → `- [x]`）。

- [x] **Step 4: 提交**

```bash
git add settings.json.example docs/SANDBOX.md CHANGELOG.md openspec/changes/unattended-permission-profile/tasks.md
git commit -m "docs(permissions): document Propose mode (settings example, sandbox matrix, changelog); check off tasks"
```

---

## Self-Review

**Spec coverage**
- 「Propose mode forces Ask for every non-read-only tool」→ Task 3（root port）、Task 4（subagent port）、Task 5（`/tools/execute`）。Scenario "Write tool escalates despite prior session approval" → T3 Step 1；"Read-only tool executes directly" → T3 Step 1；"Identical retry is not re-asked" → T3 Step 7 + T4；"Changed arguments ask again" → T3 Step 7；"Restart forgets approvals" → T2 `cache_insert_contains_remove_and_restart`；"Always answer does not become a rule" → T5 Step 1；"Approved write is checkpointed" → T3 Step 7b。
- 「Mode to sandbox profile matrix」→ T1 Step 1 两个测试。「ToolContext carries EffectiveMode」→ T1 Step 1 序列化断言。
- 「权限模式 session 覆盖 / Propose 持久化」→ T6。「事件广播携带会话标识 / propose」→ T5 Step 1 的 GET 断言 + 广播载荷断言（已并入 Step 1 测试体）。
- 「Configurable subagent permission defaults / Subagent follows Propose」→ T4 Step 1。
- proposal「TUI/Web 隐藏 Always」→ T7/T8。

**Placeholder scan**：T3/T4/T5 的测试代码引用了 `make_state_with_write_tool`/`clone_port`/`wait_for_pending`/`make_port_with`/`test_app`/`post_json` 等 helper，均已标注"按现有测试模块实际名称替换/内联"，这是对执行者的明确指令而非占位。

**Type consistency**：`propose_cache_key`（mod 导出别名）/ `cache_key`（模块内）在 T2 定义，T3–T5 一致使用 `crate::permissions::propose_cache_key`。`is_propose_rule`、`propose_gate(mode, Option<&dyn Tool>, bool)`、`propose_permission_request(&str, &Value)` 全计划一致。`ProposeApprovalCache::insert(String, String)` 三处调用一致。`resolve_ask` 第三参数 `args: &serde_json::Value` 在 T3/T4 分别声明并使用。

---

# Final Review 修复任务（范围扩展）

修复设计：`docs/superpowers/specs/2026-12-28-unattended-permission-profile-fix-design.md`（F1–F5）。这些任务在整分支 final review 判 BLOCK 后追加，目标是消除 headless 子代理的 Propose 绕过、修复遗留 `/tools/execute` 的 AllowOnce 闭环、封堵 CLI headless、并隔离缓存 key 的跨项目复用。

### Task 10: headless 子代理权限继承（F1）

**Files:** `src/teams/guarding_tool_port.rs`（builder + `SubagentPermissionSeed`）、`src/tools/meta/rlm/mod.rs`、`src/tools/meta/rlm/pipeline.rs`、`src/tools/meta/run_script.rs`、`src/teams/subagent_loop.rs`、`src/daemon/state.rs`、`src/tools/meta/task.rs`（`root_session_id` 注入若需要）
**Interfaces:** Produces `SubagentPermissionSeed { root_mode, effective_mode, bridge: Option<Arc<PermissionBridge>>, session_rules: Option<Arc<RwLock<HashSet<String>>>>, propose_cache: Option<Arc<ProposeApprovalCache>> }`；`SubagentPermissionContext::{with_inherited_mode, with_bridge, with_session_rules, with_propose_cache}`；`RlmDelegateTool::with_permission_bridge/with_session_rules/with_propose_cache`（RunScript 同）。
- [x] **Step 1:** 写失败测试——Propose root 下 RLM/RunScript/fallback 子代理调 `file_write` 与 `memory_add` 必须产生 bridge pending（当前直接 Allow）。
- [x] **Step 2:** 实现 builder + seed + 工具字段/注入 + pipeline/RunScript/fallback 穿透。
- [x] **Step 3:** 测试转绿；非 Propose 回归；clippy；提交。

### Task 11: RunScript 裸 exec 权限化（F1 收尾）

**Files:** `src/tools/meta/run_script.rs`
- [x] **Step 1:** Propose 下 RunScript `exec(cmd)` 不直接执行（禁用并报错，或改走带权限工具路径）。
- [x] **Step 2:** 测试 + 提交。

### Task 12: approve-propose 端点 + TUI AllowOnce 接线（F2）

**Files:** `src/daemon/handlers/tools.rs`（新端点）、`src/daemon/mod.rs`（路由）、`src/tui/agent/adapters.rs`、`src/tui/client/*`（`approve_propose` 方法）
**Interfaces:** `POST /api/v1/tools/approve-propose { session_rule, session_id, arguments }`；服务端校验 `is_propose_rule` + `propose_cache_key(tool, arguments)` 的 digest 前缀与 session_rule 中的短 digest 一致后 `cache.insert`。
- [x] **Step 1:** 写失败测试——端到端 AllowOnce 闭环 + 篡改 arguments → 400 + 非 propose → 400。
- [x] **Step 2:** 实现端点 + TUI 客户端接线。
- [x] **Step 3:** 测试转绿；提交。

### Task 13: CLI headless RegistryToolPort gate（F3）

**Files:** `src/cli/headless_runtime.rs`
- [x] **Step 1:** `with_effective_mode(Propose)` 下非只读 deny/Ask、只读直跑的失败测试。
- [x] **Step 2:** 加 gate（本地 cache，无 bridge fail-closed）。
- [x] **Step 3:** 测试 + 提交。

### Task 14: 缓存 key 加 session scope（F4）

**Files:** `src/permissions/propose.rs`（`ProposeScope` + `cache_key(scope, tool, args)`）、`src/daemon/run_loop.rs`、`src/teams/guarding_tool_port.rs`（`root_session_id` 字段）、`src/daemon/handlers/tools.rs`、`src/tools/meta/task.rs`
- [x] **Step 1:** A/B 跨项目同参数不命中 + 同 session 切 worktree 不命中的失败测试。
- [x] **Step 2:** 实现 scope 穿透。
- [x] **Step 3:** 测试转绿；提交。

### Task 15: 附带项 + spec 补测 + 全量验证（F5）

**Files:** `src/sandbox/policy.rs`（显式 fail_mode 臂）、`src/daemon/handlers/sessions.rs` + `src/daemon/state.rs`（retain_session 接线）、`web/src/features/permissions/PermissionModal.tsx`（Propose 文案）、各测试文件
- [x] **Step 1:** spec 补测（Needs You kind==permission、grep 只读、fail_mode_by_mode[propose]、离开 Propose 缓存被忽略）。
- [x] **Step 2:** 附带项实现 + 测试。
- [x] **Step 3:** 全量验证 + openspec validate；提交。

### Task 16: approve-propose 防伪造（round-2 Important）
- [x] 修复：`/tools/execute` 登记 ask、approve-propose 消费登记项 + 强制 16 hex + key 匹配 + 一次性。commit 6e8a750d。scoped re-review all ADDRESSED。
