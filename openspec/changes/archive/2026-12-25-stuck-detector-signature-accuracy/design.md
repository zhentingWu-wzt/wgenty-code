# Design: stuck-detector-signature-accuracy

## 现状

`args_signature(args_json)` 把 JSON 对象拆成排序后的 `k=v` 对；`value_fragment` 对字符串做 `s.len() > 80 → 前 80 字符 + …`。两条只在第 81 字符之后不同的命令，签名相同。

`record_round` 比较「本轮全部工具签名向量」与「上一轮」是否完全相等；相等则 `stale_rounds += 1`，第 10 轮起返回 `Abort("Stuck in loop: repeated identical tool calls 10+ times")`。

## 方案

### 1. 字符串值用稳定哈希替代截断

```rust
use std::hash::{Hash, Hasher};
fn value_fragment(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => {
            // 短字符串原样保留，便于测试与日志可读；长字符串用稳定哈希，
            // 内容不同则哈希不同（DefaultHasher 在同一进程内稳定，足够用：
            // 签名只在相邻两轮之间比较，不落盘、不跨进程）。
            if s.len() > 80 {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                s.hash(&mut h);
                format!("hash:{:016x}", h.finish())
            } else {
                s.clone()
            }
        }
        … // 其余分支不变
    }
}
```

- 用 `DefaultHasher`（SipHash-1-3，标准库，无新依赖）。不要求跨进程稳定——签名只活在 `StuckDetector` 实例内。
- 短字符串（≤80）保留原文，既有测试里 `{"path":"a"}` 的签名不变。

### 2. 文案附带诊断信息

`record_round` 构造 `Warn` / `Abort` 文案时附带工具名列表（去重）与重复轮次：

```rust
8..=9 => StuckStatus::Warn(format!(
    "\n\n⚠️ You have repeated the same tool calls {n} times in a row ({tools}). \
     Consider a different approach or ask the user for guidance.",
    n = self.stale_rounds + 1, tools = tool_names(&signatures))),
_ => StuckStatus::Abort(format!(
    "Stuck in loop: repeated identical tool calls {n}+ times ({tools})",
    …)),
```

`classify_stream_error`（`subagent_loop.rs:159`）按 `msg.contains("stuck")` 分类——新文案仍含 `Stuck in loop`，分类不变。

### 3. 不动的部分

- 阈值 `0..=7 Ok / 8..=9 Warn / 10+ Abort` 不变。
- `Abort` 仍 `return Err(RuntimeError::Stream)`。
- 不按工具名豁免：既有测试 `loop_tests.rs:656` 用 `file_read {"path":"a"}` 重复 20 次触发 Abort，且该语义本身正确。

## 风险

- `DefaultHasher` 的稳定性只在进程内——满足需求（相邻轮比较）。文档注释写明，防止将来有人把签名落盘。
- 测试里若依赖截断后签名的字面值，需同步——当前无此类测试（`stuck_detector.rs` 无测试模块）。
