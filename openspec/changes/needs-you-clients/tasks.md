# Tasks

## 1. Web 面板

- [ ] 1.1 `web/src/api/types.ts` 新增 `NeedsYouEntry`、`NeedsYouChangedEvent`；`client.ts` 新增 `listNeedsYou(status?, sessionId?)`、`needsYouCount()`；订阅全局事件在收到 `NeedsYouChanged` 时失效重读列表/计数。验证：vitest——收到 pending 事件后计数 +1。
- [ ] 1.2 新增 `web/src/features/needs-you/NeedsYouPanel.tsx` + 顶栏 bell（`App.tsx`）：列出 pending（kind/session/summary/created_at），未读数实时；列表项点击后把 `payload` 推入现有 `QuestionModal` / `PermissionModal` store；对 `kind == permission` 且原请求已超时的条目显示提示。验证：vitest——点击条目后对应 modal 打开；回答后条目消失。

## 2. TUI 面板

- [ ] 2.1 新增 `/needs-you` 命令与面板：列出 pending（kind/session/summary/时间），回车跳转 session 并触发与实时场景相同的弹窗（构造 `AppEvent::ServerPermissionRequired` 或提问弹窗事件）；状态栏显示 pending 计数徽标（>0 时）。`locales/en.ftl`、`zh.ftl` 补文案。验证：TUI 单测/快照——有 pending 时徽标显示数量；面板列出条目；`/needs-you` 命令解析正确。

## 3. 集成验证

- [ ] 3.1 端到端：core 收件箱有 pending 条目 → Web bell 显示未读数 → 点击打开弹窗 → 回答 → 条目 resolved、未读数减一；TUI 同样路径。验证：vitest/TUI 测试断言通过。
- [ ] 3.2 `cd web && npm test` 全绿；`cargo test -p wgenty_code --lib` 全绿（TUI 部分）；`cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning。验证：命令零 error。
- [ ] 3.3 `openspec validate needs-you-clients --strict` 通过；`CHANGELOG.md` 新增 `feat(ui): Needs you inbox panels for TUI and Web`。
