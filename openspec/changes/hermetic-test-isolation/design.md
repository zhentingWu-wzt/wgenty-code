# Design: hermetic-test-isolation

## Context

所有用户级持久状态路径经由两个单点解析：`Settings::config_path()`（settings.json）与 `utils::home_dir()` → `config_dir()`（projects.json、permission-modes.json、daemon.token、daemon.json、logs、global memory、sessions fallback、migration，共 10+ 消费点）。两者都以 `WGENTY_HOME` 环境变量为唯一覆盖手段——进程级全局，`cargo test` 默认多线程下并行测试互相踩踏。现有缓解手段碎片化：config 测试用 `#[serial]`（覆盖 18/64）+ 手工 set/remove（非 panic-safe）；daemon 测试靠 `global_event_test_state` 构造后替换 `ProjectRegistry`（仅 1 处，其余 55 个 `DaemonState::new` 调用点裸奔）。

构造链关键事实：`DaemonState::new(app_state)` 内部创建 `ProjectRegistry::load_default(...)` 与 `PermissionModeStore::with_persist_path(config_dir()...)`；`AppState` 只有 settings。测试侧 `AppState::new(settings)` 是唯一注入窗口。

## Goals / Non-Goals

**Goals:**
- 测试可与真实 `~/.wgenty-code/` 完全隔离（byte 级不触碰）
- 隔离机制 panic-safe、并行安全、构造期生效（消灭"构造后再替换"）
- 生产路径零改动：`WGENTY_HOME` 语义、CLI `config set` 写真实目录不变

**Non-Goals:**
- 不引入依赖注入框架；不用全局 test harness 宏魔法
- 不改 usage/tool_metrics 账本自身的隔离（已独立工作）
- 不处理无 HOME 环境退化

## Decisions

### D0（兜底原则，最高优先级）：测试永不写真实 settings.json

注入是第一道防线；**机制性兜底是第二道、也是不可绕过的防线**：无论调用点遗漏多少、未来代码如何绕过注入，测试进程绝不能修改真实的 `~/.wgenty-code/settings.json`。

实现（两层互补）：
1. **进程级写入前哨兵**：测试专用 `cargo test` cfg 下（`#[cfg(test)]` 编译进 lib test crate），`Settings::save`/`save_to` 在解析出目标路径后检查哨兵——测试运行期由测试 harness 入口（`fn main` of test harness 或首个 serial guard）在 tempdir 写入 `.wgenty-test-sentinel`，`Settings::save` 发现目标目录无哨兵即拒绝写入并 panic（测试中 panic = 测试失败，信息含真实路径）。生产二进制（`#[cfg(not(test))]`）零开销、零行为变化。
   - 注意覆盖面：`Settings::save` 是所有 settings 落盘的必经收口（proposal 里 13 个调用点全部经它），单点拦截即可全覆盖
2. **验收期 hash 断言**（tasks 4.1 既有项）：机制层的进程内断言 + CI/本地验收的进程外 byte 级比对，双保险

风险与取舍：`save` 拒绝会导致依赖"测试写真实文件"的既有测试失败——这正是目的（暴露漏网者），迁移清单以编译+测试失败为准绳机械推进；非 daemon 的 `config_dir()` 读路径（logs/discovery/migration）本次只读不写，不在哨兵范围，在 tasks 中列为检查项而非阻塞项。

### D1: `AppState` 增加 `paths: TestPaths` 字段（默认生产路径）

```rust
pub struct AppPaths {
    pub config_dir: PathBuf,   // 派生: projects.json / permission-modes.json / daemon.token / daemon.json / global memory / sessions
    // data_dir 如有独立消费点则并列，否则 config_dir 足够
}
```

- `AppState::new(settings)` → `AppPaths::from_env()`（即现 `utils::home_dir()` 逻辑，生产不变）
- 新增 `AppState::with_paths(settings, paths)` → 测试用 tempdir
- **生产代码消费点改从 `app_state.paths` 取，环境变量读取收敛到 `AppPaths::from_env()` 单点**；`utils::home_dir()`/`config_dir()` 保留（CLI/其他调用者仍可用），但 daemon 构造链不再直接调它们

### D2: `DaemonState` 构造链改走 `app_state.paths`

- `ProjectRegistry::load_default(main_root)` → `ProjectRegistry::load(main_root, paths.config_dir.join("projects.json"))`（`load` 已存在，测试已在用）
- `PermissionModeStore::with_persist_path(paths.config_dir.join(PERSIST_FILE))`（已是注入形态，只换路径来源）
- `MemoryRouter`/memory manager 的 global dir 同步走 paths
- 备选（否决）：全局 `OnceCell` 测试锁——引入隐式顺序依赖，比显式注入更脆

### D3: 测试迁移模式

- `handlers/tests.rs` 提供统一 fixture：`test_app_state()`（tempdir paths）替代裸 `AppState::new`；56 个调用点机械替换
- `global_event_test_state` 的 ProjectRegistry 替换段删除（构造期已隔离）
- run_loop / global_events / ws_push 的 8 处同样替换

### D4: config 测试加固（独立可先行）

- 全部触碰 `WGENTY_HOME` / `Settings::set` / `save` 的测试补 `#[serial_test::serial]`
- set/remove 换 `WgentyHomeGuard` RAII（Drop 恢复先前值，panic-safe）
- 备选（否决）：把 `Settings::set/save` 也改成注入式——`wgenty-code config set` 是 CLI 入口，注入会把生产代码复杂化，环境变量本身就是它的产品语义

## Risks / Trade-offs

- **56 个调用点机械替换**量大但低风险（同构改动，编译器兜底）
- **AppPaths 字段扩散**：消费点必须显式传递而非随手 `config_dir()`——靠 code review + 现实测试约束（验收场景 1/2 会抓住回归）
- **`utils::config_dir()` 仍被 logging/discovery/migration 等非 daemon 路径使用**：本次只收口 daemon 构造链与测试，其余路径保持现状（在 tasks 中显式列为非目标检查项）

## Migration Plan

纯测试基础设施 + 构造链内部重构，无用户可见行为变化、无数据迁移。旧测试代码一次性迁移，不留双轨。

## Open Questions

- 无（路径消费点清单已在探索阶段查清）
