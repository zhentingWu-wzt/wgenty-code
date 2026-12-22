---
archived-with: 2026-12-22-hermetic-test-isolation
status: final
status: final
---
# Design Doc — hermetic-test-isolation

---
comet_change: hermetic-test-isolation
role: technical-design
canonical_spec: openspec
---

- Date: 2026-12-21
- Change: `openspec/changes/hermetic-test-isolation/`（proposal/design/tasks/specs 为 canonical）
- Status: 已获用户批准（分节确认）

## 0. 兜底原则（D0，用户裁定，最高优先级）

注入是第一道防线；**机制性兜底是第二道、不可绕过的防线**：无论隔离失败成什么样（漏迁移调用点、未来代码绕过注入），测试进程绝不能写真实的 `~/.wgenty-code/settings.json`。

**定稿机制（经两轮用户确认简化，最终形态 = 真实路径判定，非哨兵）**

`Settings::save` 开头（`create_dir_all` 之前）加 `#[cfg(test)]` 检查：

```rust
#[cfg(test)]
{
    // 默认解析 = 完全绕过 WGENTY_HOME，等价于开发机真实路径
    let default_path = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".wgenty-code")
        .join("settings.json");
    if path == default_path && default_path.exists() {
        panic!(
            "test attempted to write the real settings.json at {}",
            path.display()
        );
    }
}
```

- **拒绝条件**（二者同时成立）：`path == 绕过 WGENTY_HOME 的默认解析路径` **且** 该文件已存在
- **放行**：`WGENTY_HOME` 已设置（guard/tempdir 任意目标）——此时 `path != default_path`；或默认路径文件不存在
- 检查必须前置到 `create_dir_all` 之前，否则测试自己建的目录会污染判定
- 生产 `#[cfg(not(test))]`：零代码、零开销、行为逐字节不变
- 覆盖面：`save()` 是全部 12 个生产写入调用点的唯一收口，单点拦截即全覆盖
- 边界取舍：tempdir 复用导致误拒是 fail-fast 安全侧倾斜；同测试内多次 save 不误拒（`WGENTY_HOME` 已设 → path ≠ default_path）

## 1. AppPaths 注入（第一道防线）

**方案 A（已定稿）**：

- `AppPaths { config_dir: PathBuf }` 定义于 `src/utils/mod.rs`（紧邻 `home_dir()`/`config_dir()`），附 `AppPaths::from_env()`（现逻辑原样搬迁：`WGENTY_HOME` → `dirs::home_dir()` → `"."` fallback）
- `AppState`（`src/state/mod.rs`）新增 `pub paths: AppPaths` 字段；`AppState::new(settings)` → `AppPaths::from_env()`；新增 `AppState::with_paths(settings, paths)`
- 单字段 `config_dir` 足够：核验过 projects.json、permission-modes.json、daemon.token、daemon.json、global memory、sessions fallback 全部是 `config_dir()` 直下或一层子目录；`data_dir()` 在 daemon 构造链零消费（YAGNI）

**否决项**：
- 塞进 `Settings`（方案 B）：Settings 是 serde 磁盘模型，运行时路径混入会污染序列化契约
- `DaemonState::new(app_state, paths)` 双参数（方案 C）：handlers/system.rs 深处也用 `config_dir()`，拿不到参数；56 调用点改动面更大

## 2. 构造链切换（D2）

`DaemonState::new` 内所有用户级持久路径改从 `app_state.paths.config_dir` 派生：

| 消费点 | 现状 | 改后 |
|---|---|---|
| `ProjectRegistry` | `load_default(main_root)` → 内部 `config_dir()/projects.json` | `ProjectRegistry::load(main_root, paths.config_dir.join("projects.json"))`（`load` 已存在） |
| `PermissionModeStore` | `with_persist_path(config_dir().join(PERSIST_FILE))` | `with_persist_path(paths.config_dir.join(PERSIST_FILE))` |
| memory global dir | `utils::global_memory_dir()` → `config_dir()/memory` | 从 paths 派生 |
| daemon.token / daemon.json / sessions fallback | `config_dir()` 直下 | 从 paths 派生 |

生产默认（`AppState::new` → `from_env()`）解析结果与现状逐字节一致。

**范围外（只读，本次不动，验收时审计留档）**：logging、discovery、migration 等 daemon 构造链外的 `config_dir()` 只读消费点。

## 3. 测试迁移（D3）

- `src/daemon/handlers/tests.rs`：统一 fixture `test_app_state()`（tempdir + `AppState::with_paths`），48 个 `DaemonState::new` 调用点机械替换；`global_event_test_state` 中"构造后替换 ProjectRegistry"补丁段删除（构造期已隔离）
- `src/daemon/run_loop.rs`（5）、`src/daemon/global_events.rs`（2）、`src/daemon/ws_push.rs`（1）同迁移
- 完成判据：`rg "DaemonState::new\(" src --type rust` 在测试代码中仅出现在注入 paths 的 fixture 内
- `src/daemon/state.rs` 自身 8 个测试（现用 `WGENTY_HOME`+serial）一并迁移到新 fixture

## 4. config 测试加固（D4）

- `WgentyHomeGuard` RAII：构造时 set 环境变量，Drop 恢复先前值（None → remove）——panic-safe，替代现手工 set/remove
- 全部触碰 `WGENTY_HOME` / `Settings::set` / `Settings::save` 的测试补 `#[serial_test::serial]`（现有 18/64，补齐缺口）
- guard 单测：`catch_unwind` 断言 panic 后环境变量已恢复

## 5. 错误处理

- 拦截 panic 信息携带 `%display()` 真实路径——测试失败输出直指漏网点，修复路径明确
- 拦截是 fail-fast：宁可在测试里炸，不放行任何真实配置写入

## 6. 验收策略（四层）

1. **单测层**：派生路径断言（tempdir 下/与 `home_dir()` 一致）、guard panic-safe、拦截生效（无 WGENTY_HOME + 默认路径存在 → panic）
2. **全量并行**：`cargo test` 默认线程数连跑 3 次无 flake
3. **进程外证据**：真实 `~/.wgenty-code/{settings,projects,permission-modes}.json` hash → 全量测试 → hash 不变
4. **生产回归**：`wgenty-code config set models.context_window 123` 写真实目录生效（生产二进制无检查代码）

## 7. 与 OpenSpec 产物的关系

- `openspec/changes/hermetic-test-isolation/`（proposal/design/tasks/specs）是 canonical spec；本文件是 Superpowers 侧实现设计，不重复需求定义
- 实现顺序遵循 tasks.md：1 AppPaths → 2 迁移 → 3 加固 → 4 兜底（tasks 4.x 对应本文件 §0）→ 5 验收
