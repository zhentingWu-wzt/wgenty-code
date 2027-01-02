# Verification Report — im-connector-framework-feishu

- Date: 2027-01-01
- Mode: full（scale 评估：13 tasks / 5 delta capabilities / 54 files，三项均超阈值）
- Base: `486f0011` (dev) → HEAD `bfdca074`（37+ commits，branch `feature/20261231/im-connector-framework-feishu`）

## Summary

| Dimension | Status |
|---|---|
| Completeness | 13/13 tasks checked；5 delta-spec capability 全部有实现 |
| Correctness | 全部 Requirement 有实现与测试；真机联调覆盖私聊/群聊/卡片/命令/话题 |
| Coherence | 遵循 Design Doc 与 design.md 的高层决策（个别偏差见下） |

## Fresh Verification Evidence

| Check | Command | Result |
|---|---|---|
| Format | `cargo fmt --all -- --check` | CLEAN（修复 `bfdca074`：联调期间 `/model` 代码未格式化） |
| Lint | `cargo clippy --all-targets -- -D warnings` | 0 warnings |
| Unit tests | `cargo test -p wgenty_code --lib connectors` | 152 passed / 0 failed |
| Full lib suite | `cargo test --lib` | 3146 passed / 0 failed / 1 ignored |
| Integration | `cargo test --test integration` | 247 passed / 0 failed / 3 ignored |
| Web | `cd web && npm test -- --run` + `npm run typecheck` | 71 files / 710 tests passed；tsc 0 errors |
| Spec | `openspec validate im-connector-framework-feishu --strict` | valid |

## 真机联调（Task 4.1，飞书真实应用 `cli_abbdfeee43f85d3c`）

| 项 | 结果 |
|---|---|
| 私聊往返 | ✅ `accepted` → session `Feishu · f8432ea5` → 回复卡片回到飞书 |
| allowlist 拒绝→放行 | ✅ `rejected_allowlist` → 填 `allow_users` → 热重载生效 |
| `/status` `/needs` `/new` `/stop` | ✅ |
| 单选提问卡片 + 回写 | ✅ |
| 多选卡片（form 提交） | ✅（`红, 绿` 以 `", "` 拼接） |
| 审批卡片 Approve/Deny | ✅ |
| 群聊 `@bot`（`allow_chats: ["*"]`） | ✅ |
| 群聊不带 @ → `ignored_no_mention` | ✅ |
| 群聊提问卡片 | ✅ |
| 话题（thread）回复 | ✅（独立会话 `20569847`，`reply_in_thread` 生效） |
| 断网重连 | ⏭️ 按用户决定跳过 |

## Issues Discovered During Build / Live Smoke Test

| # | Severity | Finding | Disposition |
|---|---|---|---|
| 1 | CRITICAL（联调） | 卡片回调 ACK 的 `data` 是嵌套 JSON 对象，官方 SDK 为 base64 字符串 → 点击卡片弹报错 | 已修 `a53f4412` |
| 2 | CRITICAL（联调） | 多选卡片 `form` 缺必填 `name` → 发卡 400 / 230099 | 已修 `a740a6ec` |
| 3 | CRITICAL（联调） | ACK 带 `card.type="raw"` 却无 `data` → 非法响应 | 已修 `ad662bd5` |
| 4 | CRITICAL（联调） | 卡片缺 `config.update_multi` → PATCH 回写不生效 | 已修 `94047adb` |
| 5 | IMPORTANT（整分支审查） | 运行中 connector 配置变更不重启（allowlist 撤销不生效） | 已修 `62ce5a64`（配置指纹重启） |
| 6 | IMPORTANT（整分支审查） | `file:~/...` 不解析 `~` | 已修 `62ce5a64` |
| 7 | IMPORTANT（整分支审查） | 话题线程未传到出站回复 | 已修 `62ce5a64` |
| 8 | IMPORTANT（任务审查） | CardPumpHandle 无 Drop → 禁用/启用后 pump 泄漏 | 已修 `b3156010` |
| 9 | IMPORTANT（任务审查） | reconcile 持锁跨 await | 已修 `b3156010` |
| 10 | MINOR（verify） | `/model` 提交（ebfb5505）未 `cargo fmt` | 已修 `bfdca074` |
| 11 | IMPORTANT（verify 轻量审查） | `event_id` 去重环在每个 `run_session` 重建 → 重连后重推的事件会重复派发 | 已修 `f06d4a02`（去重环提升到 `run_connection_loop`，跨重连保留；回归测试模拟重连+重推） |
| 12 | IMPORTANT（verify 轻量审查） | 平台下发的 `PingInterval` 只设下限 → `*2` / `Instant +` 溢出 panic 且 `connected` 长期为真 | 已修 `f06d4a02`（clamp 1..=600s + saturating 算术） |
| 13 | IMPORTANT（verify 轻量审查） | 未知/缺失 `chat_type` 当 DM → 绕过 @bot 与 `allow_chats` 两道门 | 已修 `f06d4a02`（fail closed 当群聊） |

## 已知遗留（非阻塞）

- 断网重连未实测（用户决定跳过）。
- 既有缺陷（非本次引入）：`cargo check --no-default-features --features daemon` 因 `src/tui/util.rs:4` i18n 门控失败；`src/utils/mod.rs:300` 未加 `#[serial]` 的 `WGENTY_HOME` 测试与 serial 测试竞态。
- 若干 Minor 见 `.superpowers/sdd/2026-12-31-im-connector-framework-feishu/progress.md` 的 ledger。
- `connector-feishu` 现已在 `default` 内（接受 ~+1.1MB release 增量；原 500KB 预算规则已按用户要求删除）。

## Final Assessment

CRITICAL/IMPORTANT 均已修复；测试与构建全绿；仅剩 WARNING/SUGGESTION 级别遗留（重连未实测、既有 i18n 门控、若干 Minor）。**Ready for archive.**
