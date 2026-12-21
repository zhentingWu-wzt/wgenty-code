# hermetic-test-isolation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 测试进程与开发者真实 `~/.wgenty-code/` 完全隔离：构造链路径注入（第一道防线）+ `Settings::save` 测试期真实路径判定拦截（兜底防线），生产行为零变化。

**Architecture:** `AppPaths { config_dir }` 定义于 `src/utils/mod.rs`，经 `AppState.paths` 注入；`DaemonState::new` 全部用户级持久路径派生自注入值。`Settings::save` 在 `#[cfg(test)]` 下拒绝"目标 == 绕过 WGENTY_HOME 的默认解析路径且文件已存在"的写入。56 个测试调用点迁移到 `AppState::with_paths`。

**Tech Stack:** Rust、tokio、serial_test、tempfile。无新依赖。

**Canonical sources:** OpenSpec 产物 `openspec/changes/hermetic-test-isolation/`（需求）+ 设计文档 `docs/superpowers/specs/2026-12-21-hermetic-test-isolation-design.md`（机制细节，§0 为 D0 定稿）。

## Global Constraints

- 生产行为零变化：`WGENTY_HOME` 语义不变；`wgenty-code config set` 仍写真实目录
- 拦截代码仅存在于 `#[cfg(test)]`；拒绝条件 = `path == dirs::home_dir()/.wgenty-code/settings.json`（绕过 WGENTY_HOME 计算）**且**该文件存在
- 检查必须前置到 `save()` 的 `create_dir_all` 之前
- 所有触碰 `WGENTY_HOME` 的测试必须 `#[serial_test::serial]`
- 全量 `cargo test` 后真实 `~/.wgenty-code/{settings,projects,permission-modes}.json` byte 级不变
- 每个任务结束：`cargo check --lib` 通过 + 独立 commit

---

### Task 1: AppPaths 类型 + AppState 注入

**Files:**
- Modify: `src/utils/mod.rs`（`home_dir()` 附近新增 `AppPaths`）
- Modify: `src/state/mod.rs:10-23`（`AppState` 结构体）与 `src/state/mod.rs:124-135`（`AppState::new`）

**Interfaces:**
- Produces: `AppPaths { config_dir: PathBuf }`、`AppPaths::from_env() -> Self`；`AppState.paths: AppPaths`；`AppState::with_paths(settings: Settings, paths: AppPaths) -> Self`。后续所有任务消费这两个名字。

- [ ] **Step 1: 写失败测试**（加到 `src/utils/mod.rs` 现有 tests 模块，或文件尾新建 `#[cfg(test)] mod app_paths_tests`）

```rust
#[test]
fn app_paths_from_env_respects_wgenty_home() {
    let dir = tempfile::tempdir().expect("tempdir");
    let prev = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", dir.path());
    let p = AppPaths::from_env();
    match prev {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    assert_eq!(p.config_dir, dir.path().join(".wgenty-code"));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test --lib app_paths_from_env -- --exact`
Expected: FAIL（`AppPaths` 未定义）

- [ ] **Step 3: 最小实现**

`src/utils/mod.rs`（`home_dir()` 之后）：

```rust
/// Injected user-level paths for the daemon construction chain.
///
/// `from_env()` reproduces the legacy `home_dir()` resolution (WGENTY_HOME
/// override, else dirs::home_dir(), else "."). Tests construct explicit
/// values via `AppState::with_paths` so no test ever derives paths from the
/// developer's real home directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
}

impl AppPaths {
    pub fn from_env() -> Self {
        Self { config_dir: home_dir().join(".wgenty-code") }
    }
}
```

`src/state/mod.rs`：`AppState` 加 `pub paths: crate::utils::AppPaths`；`new` 末尾加 `paths: crate::utils::AppPaths::from_env()`；新增：

```rust
/// Test constructor: inject explicit user-level paths (tempdir-backed) so
/// the daemon construction chain never touches the real ~/.wgenty-code/.
pub fn with_paths(settings: Settings, paths: crate::utils::AppPaths) -> Self {
    let mut state = Self::new(settings);
    state.paths = paths;
    state
}
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test --lib app_paths_from_env && cargo check --lib`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/utils/mod.rs src/state/mod.rs
git commit -m "feat(state): add AppPaths + AppState::with_paths for path injection"
```

---

### Task 2: DaemonState 构造链切换到注入路径

**Files:**
- Modify: `src/daemon/state.rs:1098-1140`（PermissionModeStore、ProjectRegistry、MemoryManager 三处）

**Interfaces:**
- Consumes: `AppState.paths`（Task 1）
- Produces: `DaemonState::new` 无签名变化，但内部全部路径来自 `app_state.paths.config_dir`

- [ ] **Step 1: 三处替换**

```rust
// PermissionModeStore（约 1102 行）
let store = crate::permissions::PermissionModeStore::with_persist_path(
    app_state.paths.config_dir.join(crate::permissions::mode_store::PERSIST_FILE),
);
```

```rust
// ProjectRegistry（约 1133 行）
let projects = crate::daemon::projects::ProjectRegistry::load(
    app_state.settings.storage.working_dir.clone(),
    app_state.paths.config_dir.join("projects.json"),
);
```

```rust
// MemoryManager global dir（约 1118 行）——加 with_global_dir 变体而非改现有签名
let memory_manager = Arc::new(crate::context::MemoryManager::with_settings_and_global(
    &app_state.settings,
    app_state.settings.storage.working_dir.clone(),
    app_state.paths.config_dir.join("memory"),
));
```

`src/context/mod.rs`：把 `with_settings` 主体抽为 `with_settings_and_global(settings, project_root, global_dir: PathBuf)`，`with_settings` 变为 `Self::with_settings_and_global(settings, project_root, crate::utils::global_memory_dir())`（生产行为不变；`new_for_test` 保持不动）。

- [ ] **Step 2: daemon.token / daemon.json / sessions 的处理**

`utils::daemon_token_path()` / `discovery` 的消费点在 **CLI/TUI 客户端路径**（daemon_admin、tui/client），不在 `DaemonState::new` 内——本次不动（只读消费，验证报告留档）。`MemorySessionManager` 主路径已 `with_project_root`（tempdir 生效）；`SessionManager::new()` 的 `dirs::home_dir()` fallback 不在构造链上，不动。

- [ ] **Step 3: 编译 + 失败测试先行核验**

Run: `cargo check --lib && cargo test --lib daemon::state`
Expected: 编译通过；daemon::state 现有 8 个 WGENTY_HOME 测试改走 Task 4 的 fixture 前可能个别失败——记录，不在本任务修

- [ ] **Step 4: Commit**

```bash
git add src/daemon/state.rs src/context/mod.rs
git commit -m "refactor(daemon): derive construction-chain paths from injected AppPaths"
```

---

### Task 3: handlers/tests.rs 统一 fixture + 48 处迁移

**Files:**
- Modify: `src/daemon/handlers/tests.rs`（fixture 新增 + 48 调用点）

**Interfaces:**
- Consumes: `AppState::with_paths`（Task 1）
- Produces: `async fn test_app_state() -> DaemonState`（tempdir paths，tempdir 需保持存活至断言结束——返回 `(DaemonState, tempfile::TempDir)` 或把 TempDir 存进 state；实现按现有 `global_event_test_state` 的 TempDir 生命周期注释选择：**TempDir 存入 DaemonState 不可行，改为返回 tuple**，48 处按需绑定 `_guard`）

- [ ] **Step 1: 定义 fixture**

```rust
/// Tempdir-backed AppState for all daemon tests. Returns (state, tempdir)
/// — the caller must keep the TempDir binding alive for the whole test.
async fn test_app_state() -> (DaemonState, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    (DaemonState::new(app).await, temp)
}
```

- [ ] **Step 2: 机械替换 48 处**

`DaemonState::new(AppState::new(settings)).await` → `test_app_state()` 形态（需要自定义 settings 的测试：把 settings 构造移到 `with_paths` 调用前）。`global_event_test_state` 改为薄包装（或直接删除，调用点改用 `test_app_state`），删除其 ProjectRegistry 替换段。

- [ ] **Step 3: 运行**

Run: `cargo test --lib daemon::handlers`
Expected: PASS（失败即漏改点，逐个补）

- [ ] **Step 4: Commit**

```bash
git add src/daemon/handlers/tests.rs
git commit -m "test(daemon): route all handler tests through tempdir AppPaths fixture"
```

---

### Task 4: run_loop / global_events / ws_push 迁移（8 处）

**Files:**
- Modify: `src/daemon/run_loop.rs`（5）、`src/daemon/global_events.rs`（2）、`src/daemon/ws_push.rs`（1）

**Interfaces:**
- Consumes: Task 1/3 同名机制；各文件自带局部 helper（不跨文件共享 fixture）

- [ ] **Step 1: 各文件加局部 helper**（复制 Task 3 Step 1 的构造体，去掉 DaemonState 部分——这几个文件的测试直接要 AppState 或自行包 DaemonState，按现有代码形态适配）

- [ ] **Step 2: 替换 8 处调用点**

- [ ] **Step 3: 运行**

Run: `cargo test --lib daemon::run_loop daemon::global_events daemon::ws_push`
Expected: PASS

- [ ] **Step 4: 完整性检查**

Run: `rg -n "DaemonState::new\(" src --type rust | rg -v "fn new|with_paths|test_app_state"`
Expected: 仅生产入口（main.rs、web_ui.rs 等非测试路径）

- [ ] **Step 5: Commit**

```bash
git add src/daemon/run_loop.rs src/daemon/global_events.rs src/daemon/ws_push.rs
git commit -m "test(daemon): migrate remaining DaemonState test call sites to injected paths"
```

---

### Task 5: config 测试加固（serial 补齐 + RAII guard）

**Files:**
- Modify: `src/config/tests.rs`（helper 区 + 各测试属性）

**Interfaces:**
- Produces: `struct WgentyHomeGuard;` `impl WgentyHomeGuard { fn set(path: &std::path::Path) -> Self }`（Drop 恢复先前值）；替代现 `seed_legacy_settings_home` 尾部与散落的 set/remove

- [ ] **Step 1: 实现 guard**（tests.rs helper 区）

```rust
/// Panic-safe WGENTY_HOME override. Set on construction, restored on drop
/// (including during unwind), so a failing test cannot leak the env var
/// into sibling tests.
struct WgentyHomeGuard;
impl WgentyHomeGuard {
    fn set(path: &std::path::Path) -> Self {
        std::env::set_var("WGENTY_HOME", path);
        WgentyHomeGuard
    }
}
impl Drop for WgentyHomeGuard {
    fn drop(&mut self) {
        match self.prev.take() {
            Some(v) => std::env::set_var("WGENTY_HOME", v),
            None => std::env::remove_var("WGENTY_HOME"),
        }
    }
}
```

（guard 需持有 `prev: Option<std::ffi::OsString>`：`set` 内先记 `prev` 再 set，结构体加字段。）

- [ ] **Step 2: 全测试扫描补 serial + 换 guard**

Run: `rg -n "WGENTY_HOME|Settings::set|\.save\(\)" src/config/tests.rs`
对每一处：确保测试有 `#[serial_test::serial]`；set/remove 对换为 `let _guard = WgentyHomeGuard::set(...)`。`restore_wgenty_home` helper 与 `seed_legacy_settings_home` 尾部手工 restore 删除。

- [ ] **Step 3: panic-safe 单测**

```rust
#[test]
#[serial_test::serial]
fn wgenty_home_guard_restores_after_panic() {
    let prev = std::env::var_os("WGENTY_HOME");
    let result = std::panic::catch_unwind(|| {
        let dir = tempfile::tempdir().unwrap();
        let _g = WgentyHomeGuard::set(dir.path());
        panic!("boom");
    });
    assert!(result.is_err());
    assert_eq!(std::env::var_os("WGENTY_HOME"), prev, "guard must restore on unwind");
}
```

- [ ] **Step 4: 运行 + Commit**

Run: `cargo test --lib config::tests`
Expected: PASS

```bash
git add src/config/tests.rs
git commit -m "test(config): panic-safe WgentyHomeGuard + full serial coverage"
```

---

### Task 6: D0 兜底拦截（save 真实路径判定）

**Files:**
- Modify: `src/config/mod.rs:224-236`（`Settings::save`）

**Interfaces:**
- Consumes: 无
- Produces: `save()` 在 `#[cfg(test)]` 下的拒绝行为（Task 8 验收依赖）

- [ ] **Step 1: 写失败测试**（`src/config/tests.rs`，serial）

```rust
#[test]
#[serial_test::serial]
fn save_rejects_real_settings_when_wgenty_home_unset() {
    // 模拟未隔离调用点：不设 WGENTY_HOME，直接改写"默认路径"。
    // 真实文件必须原样保留——拦截发生在写入前。
    let real = dirs::home_dir().unwrap().join(".wgenty-code").join("settings.json");
    let exists = real.exists();
    if !exists {
        // 开发机必有；CI 无则跳过（验收 5.1 的 hash 检查兜底）
        eprintln!("skipping: no real settings.json on this machine");
        return;
    }
    let before = std::fs::read(&real).unwrap();
    let prev = std::env::var_os("WGENTY_HOME");
    std::env::remove_var("WGENTY_HOME");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut s = crate::config::Settings::default();
        s.models.context_window = 111;
        s.save().expect("must be rejected");
    }));
    match prev {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    assert!(result.is_err(), "save to real settings.json must panic in tests");
    let after = std::fs::read(&real).unwrap();
    assert_eq!(before, after, "real settings.json must be untouched");
}

#[test]
#[serial_test::serial]
fn save_allows_wgenty_home_target_and_repeat_saves() {
    let dir = tempfile::tempdir().unwrap();
    let prev = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", dir.path());
    let s = crate::config::Settings::default();
    s.save().expect("first save to tempdir target");
    s.save().expect("repeat save to same tempdir target must not be rejected");
    match prev {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
}
```

- [ ] **Step 2: 运行确认第一个失败**

Run: `cargo test --lib save_rejects_real_settings -- --exact`
Expected: FAIL（现无拦截，真实文件被写——这正是要堵的洞；hash 已由 before 快照保护）

- [ ] **Step 3: 实现**（`save()` 开头、`config_path()` 之前）

```rust
#[cfg(test)]
{
    // D0 backstop (hermetic-test-isolation): tests must never write the
    // real settings.json. Reject when the target equals the default
    // (WGENTY_HOME-bypassing) path AND that file already exists — i.e. the
    // developer's live config. WGENTY_HOME-set targets deviate from this
    // path and are always allowed (repeat saves to the same tempdir
    // included). Must run before create_dir_all.
    let default_path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".wgenty-code")
        .join("settings.json");
    if path == default_path && default_path.exists() {
        panic!(
            "hermetic-test-isolation: test attempted to write the real settings.json at {}",
            path.display()
        );
    }
}
```

- [ ] **Step 4: 运行确认两个测试都过 + 全 config 测试**

Run: `cargo test --lib save_rejects_real_settings save_allows_wgenty_home && cargo test --lib config::`
Expected: PASS（漏网的旧测试若被拦截 panic → 逐个补 `WGENTY_HOME` 隔离，这正是兜底的目的）

- [ ] **Step 5: Commit**

```bash
git add src/config/mod.rs src/config/tests.rs
git commit -m "feat(config): reject test writes to the real settings.json (D0 backstop)"
```

---

### Task 7: 生产回归核验

**Files:** 无代码改动（验证任务）

- [ ] **Step 1: release 构建**

Run: `cargo build --release 2>&1 | tail -1`
Expected: Finished

- [ ] **Step 2: config set 生产行为**

```bash
BEFORE=$(shasum -a 256 ~/.wgenty-code/settings.json | cut -d' ' -f1)
~/.cargo/.../wgenty-code config set models.context_window 123456   # 或 cargo run -- config set ...
AFTER=$(shasum -a 256 ~/.wgenty-code/settings.json | cut -d' ' -f1)
[ "$BEFORE" != "$AFTER" ] && echo "PROD-WRITE-OK"
# 还原
wgenty-code config set models.context_window 1000000
```

Expected: `PROD-WRITE-OK`

- [ ] **Step 3: Commit（如有脚本产物）**——通常无改动，跳过

---

### Task 8: 全量验收（tasks.md 5.x）

- [ ] **Step 1: byte 级 hash 验证**

```bash
shasum -a 256 ~/.wgenty-code/settings.json ~/.wgenty-code/projects.json ~/.wgenty-code/permission-modes.json > /tmp/before.sha
cargo test
shasum -a 256 -c /tmp/before.sha
```

Expected: 全部 OK（permission-modes.json 不存在时记录该事实而非失败）

- [ ] **Step 2: 稳定性**

Run: `cargo test` 连续 3 次
Expected: 全 PASS 无 flake

- [ ] **Step 3: 门禁**

Run: `cargo clippy --all-targets -- -D warnings && cargo fmt -- --check`
Expected: 干净

- [ ] **Step 4: openspec + 勾选**

```bash
openspec validate hermetic-test-isolation --strict
```

勾选 `openspec/changes/hermetic-test-isolation/tasks.md` 全部条目 + CHANGELOG。Commit。

---

## Self-Review 结论

- **Spec coverage**：spec 4 个 requirement ↔ Task 1/2（注入）、Task 5（守卫）、Task 6（兜底）、Task 8（byte 级）——全覆盖
- **Placeholder scan**：无 TBD/TODO；Task 3 Step 2 的"按需绑定"是明确指令（返回 tuple 保持 TempDir 存活）
- **Type consistency**：`AppPaths.config_dir`、`with_paths`、`test_app_state`、`WgentyHomeGuard::set` 各任务间命名一致
