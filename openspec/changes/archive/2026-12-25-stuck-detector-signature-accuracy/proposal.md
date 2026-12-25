# Proposal: stuck-detector-signature-accuracy

## Why

`StuckDetector` 把「连续 10 轮工具调用签名完全相同」判定为卡死并终止整个 run。签名由工具名 + 参数键值对构成，但字符串值被截断为**前 80 个字符**（`value_fragment`）。这会误判：

- 长参数同构前缀的命令（`run_shell_command` 的 `command`、`grep` 的长 regex、长路径）——每条都不同，但前 80 字符相同 → 签名相同 → 被计入「重复」。
- 实例：2026-12-25 一个规划子代理启动后 64 秒即被 `Stuck in loop: repeated identical tool calls 10+ times` 终止，而它当时还在并行读代码阶段，并未重复任何调用。

误杀的代价是整个 run 的进度全部丢失，且报错文案不含工具名，用户/运维无法区分「真卡死」与「误判」。

## What

1. 签名中的字符串值改为**稳定哈希**（不再截断）：不同内容必产生不同签名，相同内容签名相同。
2. `Abort` / `Warn` 文案附带被重复的工具名与轮次计数，便于诊断。
3. 不改阈值（10/8）、不改 `Abort` 处置、不按工具名豁免（重复读同一文件 10 次仍是卡死信号，既有测试 `stuck_detector_aborts_on_repeat` 依赖此语义）。

## Scope

- `src/utils/stuck_detector.rs`（签名 + 文案 + 测试）
- 不涉及 `loop_.rs` / `subagent_loop.rs` 的处置逻辑。

## Non-Goals

- 不调整阈值或增加「硬提示」中间台阶（处置语义变化，另行立项）。
- 不区分只读 / 写工具。
