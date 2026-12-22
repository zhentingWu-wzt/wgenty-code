## 1. Composer 复用（subagent tab 交互）

- [ ] 1.1 App.tsx：activeTab 为 subagent tab 时，Composer 的 onSend 路由到 `sendChildMessage`（rootSessionId + targetCap）、onStop 路由到 `cancelChild`；targetCap 由 SubagentDetailPanel 暴露（回调/共享 store）
- [ ] 1.2 SubagentDetailPanel：移除面板内简易 textarea/sendReply/相关状态；「取消」按钮保留（等效路径）
- [ ] 1.3 验证模型与权限 chips 在 subagent tab 下跟随主会话展示（现状即跟随，确认无 tab 条件渲染）
- [ ] 1.4 前端测试：subagent tab 下 Composer 发送走 child inbox、Stop 调 cancelChild、chips 渲染

## 2. reasoning 流（后端事件）

- [ ] 2.1 `src/teams/subagent_loop.rs`：RoundObserver 增 `on_reasoning_delta`；流处理中提取 reasoning_content 并回调
- [ ] 2.2 `src/teams/trace_sink.rs`：TraceEvent 增 `reasoning_delta: Option<String>`（skip_serializing_if None，向后兼容）；from_progress 映射
- [ ] 2.3 后端单测：reasoning delta 进 TraceEvent、replay JSON 无该字段可反序列化
- [ ] 2.4 验证 TUI trace 消费不受影响（新增字段可忽略）

## 3. 流式思考展示（前端渲染）

- [ ] 3.1 `web/src/state/subagentTraceStore.ts`：SubagentNode 增 liveReasoning 缓冲（与 liveText 同语义：非终态追加、终态清除）
- [ ] 3.2 SubagentDetailPanel：LiveTextCard 升级——assistant 正文以 markdown 气泡实时渲染；reasoning 以区别样式的折叠气泡实时渲染；活跃轮次流式优先于轮询消息列表；终态权威替换保留
- [ ] 3.3 前端测试：reasoning_delta 累积、终态清除、markdown 渲染、流式优先于轮询刷新

## 4. 限流徽标

- [ ] 4.1 `src/api/mod.rs`：429 退避处（sleep 前后）挂通知回调（携带可用的 requester 标识——优先 agent_id+session_id，侵入大则降级 session_id）
- [ ] 4.2 通知→ trace 事件：新增 TraceEventKind（rate_limited / rate_limit_cleared，生命周期对称）经 trace_hub 广播；请求成功或退避结束后发 cleared
- [ ] 4.3 SubagentDetailPanel：状态 meta 行加「限流等待中 · 剩余 Ns」徽标（text-warning、倒计时），由限流事件驱动，不进持久 store
- [ ] 4.4 后端单测：429 触发 pending/cleared 事件对、Retry-After 传递；前端测试：徽标出现/消失/非限流不显示

## 5. 端到端验证与收尾

- [ ] 5.1 手工清单：subagent tab Composer 发消息→轮边界消费；正文+reasoning 流式出现；人为限流（低配额测试或 mock）→徽标出现→恢复消失
- [ ] 5.2 运行后端（teams/api 模块）与前端（panel/store/Composer）测试
- [ ] 5.3 验证报告：specs 场景逐条核对，写入 verification-report.md
