## Context

共享 agent loop 已具备阈值检测、摘要视图、微压缩和 413 降级；daemon 手动 compact 也已复用 `ApiCompactor`。普通 daemon run 缺失的是压缩器接线、跨轮状态，以及 400 token-limit 的恢复分类。会话持久化必须继续保留完整原始 history，手动 compact 的显式覆盖行为保持独立。

## Goals / Non-Goals

**Goals:**

- 以最小改动让共享 loop 的自动压缩能力在普通 daemon run 生效。
- 将请求视图状态与原始会话消息分离保存，兼容旧会话和进程重启。
- 对明确的上下文/token 上限错误进行有界恢复，不把其他 400 错误误判为可压缩故障。

**Non-Goals:**

- 不改变既有水位线、file_read 豁免、近期工具结果保留等微压缩策略。
- 不引入供应商专用 SDK、LiteLLM fallback 或新的前端协议。
- 不在本 change 重做摘要质量评估或上下文优化体系。

## Decisions

1. **复用 `ApiCompactor`，不另建 daemon 压缩器。** 普通 run 使用与手动 compact 相同的 LLM、usage attribution 和 project memory manager；压缩只生成摘要，不直接改写原始 history。相比把手动 compact 的持久化流程复制进 run，可避免破坏完整历史。

2. **将可恢复压缩状态存入 Session 的可选元数据。** 保存摘要、原始 history 边界、微压缩前沿及版本；运行开始验证边界/前沿和摘要一致性，非法或陈旧元数据降级为未压缩视图，不丢失原始消息。旧会话缺省为零状态。最终会话保存与运行中的 `SaveSession` 使用同一原子更新路径，防止元数据与 history 错位。

3. **把错误恢复放在共享 loop，并让 daemon 使用其摘要能力。** 对明确的 `exceeded model token limit`、`context length exceeded` 等等价 provider 错误分类；普通 400、鉴权及参数错误不匹配。token-limit 时优先让已接线的 compactor 生成摘要并重建视图；无法摘要时才使用现有微压缩降级。每轮恢复次数有界，重复超限返回原始错误，不能无限请求。

4. **保持手动 compact 与持久化语义分离。** 手动 compact 继续按用户意图保存摘要化 history；自动 compact 只保存原始 history 和视图元数据。保留现有 `context-compaction-policy` 的 file_read 豁免和请求视图规则。

5. **以回归测试驱动接线与兼容性。** 单元测试覆盖元数据往返、非法元数据降级、错误分类和恢复上限；daemon 测试覆盖 compactor 接线、跨轮恢复和原子保存；共享 loop 测试验证 token-limit 后发送的请求已缩小且不改变普通错误行为。

## Risks / Trade-offs

- [摘要元数据与原始 history 不一致可能错误省略消息] → 持久化时同一记录更新，加载时严格校验并安全降级。
- [错误字符串随 provider 变化可能误判] → 只匹配明确的上下文/token-limit 短语，其他 400 原样失败。
- [过大尾部在摘要后仍超限] → 有界微压缩兜底，仍失败则报告错误，不循环重试。
- [保存摘要增加会话文件体积] → 仅保存单一摘要和小型索引元数据，不重复完整 history。

## Migration Plan

新增可选、向后兼容的会话元数据；旧会话自动从未压缩状态开始。部署后普通 daemon run 自动生效，无需迁移命令或前端修改。回滚代码后旧版本忽略新增元数据，仍可读取完整原始 history。
