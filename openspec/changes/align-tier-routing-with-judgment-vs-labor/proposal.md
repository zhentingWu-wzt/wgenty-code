## Why

子代理的 tier 自动路由目前按 prompt 的「形状复杂度」分档，而团队约定的分界线是「做判断还是做劳动」：设计取舍、跨模块依赖、兼容性这类需要判断的工作应交给强模型，按已定方案实现、补测试、跑用例这类劳动交给 flash 档。两者经常错位——「比较两种方案并定下接口」因为短、没有编号步骤而被判成简单，路由到 light；「把 8 个文件的 import 路径改掉」因为文件引用多而被判成复杂，用 heavy 做机械劳动。

同时存在一个与「主线强、子代理弱」相反的行为：`task` 工具把显式的 `use_small_model: false` 映射成 heavy。会话锁定在只有 flash 的厂商组、或会话模型本身弱于 heavy 档时，子代理会比父代理更强且更贵。`delegate`（RLM）流水线更进一步：只要配置里存在 heavy 端点，整条流水线（含执行阶段）都被抬到 heavy，与子任务性质无关。

## What Changes

- `task` 工具中，显式 `use_small_model: false` 不再映射为 heavy，改为使用会话当前模型。**BREAKING**：依赖 `false → heavy` 升档行为的调用方，之后得到的是会话当前模型。
- `task` 工具新增可选字段 `model_tier`（`light` / `medium` / `heavy`），供调用方显式指定档位。`use_small_model` 保留兼容并标为废弃；两者同时出现时以 `model_tier` 为准。
- 未显式指定档位时，先按 `subagent_type` 取类型默认档位：`explore` → light，`root-cause` → medium，`plan` → heavy，`general-purpose` 进入打分。显式指定优先于类型默认。
- 类型默认档位可配置（`models.routing.type_tiers`），带上述默认值。
- 打分逻辑从「复杂度」改为「判断密度」：启发式加入判断类信号（方案比较、取舍、验收条件、兼容性等），LLM 分类器的问题与分值含义同步调整。
- `delegate`（RLM）流水线不再把执行阶段整体抬到 heavy；规划阶段（分解与重规划）在存在 heavy 端点时使用 heavy，子任务按各自指定的档位执行，未指定时走与 `task` 一致的打分判定。规划器输出支持可选档位字段，`use_small_model` 继续兼容。
- tier 路由规则（`task` 与 `delegate` 两条路径）此前没有任何规格覆盖，本次新增 capability 把它写成需求。

## Capabilities

### New Capabilities

- `subagent-tier-routing`: 子代理模型档位（tier）的自动路由规则。覆盖判定优先级（显式指定 > 类型默认 > 打分 > 会话当前模型）、类型默认档位及其配置、判断密度打分、`task` 与 `delegate` 两条派发路径的差异、会话厂商锁下的回退行为。

### Modified Capabilities

<!-- 无。以下现有 capability 经核对不被本次改动触及：
     - provider-model-config「tier 路由跨厂商归并」：只规定选定 tier 之后如何在候选中选模型，本次不改该选择规则。
     - session-scoped-model-mode「Subagent 继承会话覆盖」：规定 tier 路由在会话模型的厂商范围内解析，本次保持不变。
     - rlm-replan「Replacement sub-task execution path」：只规定调度路径（permit / structural fallback），不规定模型选择。
     - task-complexity-detection：规定 is_complex_task() 决定走 RLM 还是直接派子代理，以及 analysis/modification/mixed 分类，与 tier 路由无关。 -->

## Impact

**代码**

- `src/tools/meta/task/routing.rs`：`decide()` 加入 `model_tier` 与类型默认，调整 `false` 的映射。
- `src/tools/meta/task/heuristic.rs`：打分加入判断类信号。
- `src/tools/meta/rlm/classifier.rs`：分类器的问题与分值含义。
- `src/tools/meta/task.rs`：schema 新增 `model_tier`、`use_small_model` 标废弃、调用点接入新参数。
- `src/tools/meta/rlm/pipeline.rs`：执行阶段不再使用 heavy 客户端作为默认；规划/重规划使用 heavy。
- `src/tools/meta/rlm/planner.rs`：子任务输出支持可选档位字段。
- `src/config/models.rs`：`ModelRoutingConfig` 新增 `type_tiers`。
- `src/utils/lenient_json.rs`：`model_tier` 作为字符串字段宽松解析。
- 相关测试：`routing.rs`、`heuristic.rs`、`task/tests.rs`、`pipeline.rs`、`config/models.rs` 中断言旧映射的用例需更新。

**配置**

- `settings.json` 新增可选 `models.routing.type_tiers`，缺省时使用内置默认，现有配置文件无需修改。
- `settings.json` 中各模型的 `tier` 标注不变。

**不在范围内**

- 不改 `endpoint_for_tier` 的候选选择规则（厂商锁、字母序），不跨组补档位。
- 不改 Plan Mode 的 `planner` 角色。
- 不新增 reviewer 角色，不接 `verify_node`。
- 不改 `is_complex_task()` 决定走 RLM 还是直接派子代理的逻辑。
- 不给 `delegate` 的子任务引入节点类型，它们仍按 `general-purpose` 执行。
- 不做线路层、配额感知、按价格选模型。
