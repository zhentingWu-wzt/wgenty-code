# Tasks: hermetic-test-isolation

## 1. AppPaths 注入机制

- [ ] 1.1 在 `src/state/mod.rs`（AppState 所在处）新增 `AppPaths { config_dir: PathBuf }`（类型定义于 `src/utils/mod.rs`，紧邻 `home_dir()`）：`from_env()` 复用现 `utils::home_dir()` 逻辑；`AppState` 增加 `paths` 字段；`AppState::new` 走 `AppPaths::from_env()`，新增 `AppState::with_paths(settings, paths)`
- [ ] 1.2 `DaemonState::new` 构造链改从 `app_state.paths.config_dir` 派生：`ProjectRegistry::load`（替换 `load_default`）、`PermissionModeStore::with_persist_path`、memory router 的 global dir、daemon.token/daemon.json 等全部切换；生产默认解析结果不变
- [ ] 1.3 单测：`with_paths` 构造后全部派生路径位于 tempdir 之下；`new` 构造（无 WGENTY_HOME）派生路径与 `utils::home_dir()` 一致

## 2. 测试迁移

- [ ] 2.1 `src/daemon/handlers/tests.rs`：新增统一 fixture `test_app_state()`（tempdir paths），48 个 `DaemonState::new` 调用点机械替换；删除 `global_event_test_state` 中构造后替换 ProjectRegistry 的补丁段
- [ ] 2.2 `src/daemon/run_loop.rs`（5 处）、`src/daemon/global_events.rs`（2 处）、`src/daemon/ws_push.rs`（1 处）同样迁移到 `with_paths`
- [ ] 2.3 确认无遗漏：`rg "DaemonState::new\(" src --type rust` 在测试代码中仅出现在使用注入 paths 的 fixture 内

## 3. config 测试加固

- [ ] 3.1 `src/config/tests.rs`：为全部触碰 `WGENTY_HOME` / `Settings::set` / `Settings::save` 的测试补 `#[serial_test::serial]`（现有 18/64，补齐缺口）
- [ ] 3.2 新增 `WgentyHomeGuard` RAII（构造时 set、Drop 时恢复先前值），替换现手工 set/remove 模式
- [ ] 3.3 单测：guard 在测试 panic 后仍恢复先前值（`catch_unwind` 断言）

## 4. 兜底防线（D0：机制性拒绝写入真实配置）

- [ ] 4.1 真实路径判定拦截：`#[cfg(test)]` 下 `Settings::save` 在 `create_dir_all` 之前检查——目标路径 == 绕过 `WGENTY_HOME` 的默认解析路径（`dirs::home_dir()/.wgenty-code/settings.json`）**且**该文件已存在 → 拒绝写入并 panic（信息含目标路径）；其余一切放行；生产 `#[cfg(not(test))]` 零变化（机制详见 docs/superpowers/specs/2026-12-21-hermetic-test-isolation-design.md §0）
- [ ] 4.2 拦截器接线核验：全部 12 个生产写入调用点确认均经 `save()` 单点收口（无 `save_to` 等旁路）；`WgentyHomeGuard`（3.2）设置的 `WGENTY_HOME` 使 `config_path()` 解析偏离默认路径，天然放行
- [ ] 4.3 单测：未设 `WGENTY_HOME` 且默认路径文件存在时触发 save → panic 且真实文件未变；设置 `WGENTY_HOME` 指向 tempdir → 正常写入（含同测试内二次 save）；`#[cfg(not(test))]` 不编译检查逻辑（编译期断言）

## 5. 验收

- [ ] 5.1 真实配置 byte 级验证：记录 `~/.wgenty-code/{settings,projects,permission-modes}.json` hash → 全量 `cargo test` → hash 不变（兜底防线生效的进程外证据）
- [ ] 5.2 `cargo test` 全量并行通过，无环境变量竞态 flake（连续 3 次稳定）
- [ ] 5.3 `cargo build` + `cargo clippy --all-targets -- -D warnings` + `cargo fmt -- --check` 通过
- [ ] 5.4 `wgenty-code config set` 生产行为回归验证（写真实目录生效，生产二进制无拦截检查）
- [ ] 5.5 审计非 daemon 的 `config_dir()` 只读消费点（logs/discovery/migration/sessions fallback）确认为只读、不在本次范围，记录于验证报告
