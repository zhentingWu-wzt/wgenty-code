## 1. 配置：类型默认档位

- [ ] 1.1 `src/config/models.rs`：`ModelRoutingConfig` 新增 `type_tiers: HashMap<String, ModelTier>`（`#[serde(default, skip_serializing_if = "HashMap::is_empty")]`），新增 `default_tier_for_type(subagent_type) -> Option<ModelTier>`：先查配置覆盖，再查内置默认（`explore → Light`、`root-cause → Medium`、`plan → Heavy`、`general-purpose` 及未知类型 → `None`）；配置了未知类型名时忽略
- [ ] 1.2 `src/config/tests.rs`：配置往返（缺省序列化不含 `type_tiers`、显式配置可解析）、覆盖生效、未配置走内置默认、非法取值反序列化失败的用例

## 2. 判定链：`decide()` 接入显式档位与类型默认

- [ ] 2.1 `src/tools/meta/task/routing.rs`：新增 `TierRequest`（`explicit: Option<ModelTier>` 来自 `model_tier`，旧布尔 `true` 映射为 `Some(Light)`，`false` 映射为 `None`）；新增 `RouteSource`（`Explicit` / `TypeDefault` / `Scored` / `Fallback`）；`ModelChoice` 增 `TypeDefault(tier)`、`Scored(tier)`、`Fallback` 变体；`decide()` 增 `subagent_type` 与类型默认档位入参；优先级改为 显式指定 → 路由开关 → 无任何档位模型 → 类型默认（组内有候选才采用，否则 `Fallback`，不进打分）→ 打分 → `NeedsLlm`；`Fallback` 不再映射成 medium
- [ ] 2.2 `routing.rs` 单测：更新断言 `false → Heavy` 的 `explicit_false_wins_over_everything` 与 `light_only_available_no_heavy_profile`；新增「`false` 不升 heavy」「显式 `model_tier` 优先于类型默认」「类型默认在路由关闭时不生效」「类型默认档位在组内无候选时返回 `Fallback`」用例
- [ ] 2.3 `routing.rs` 单测：`ModelChoice` 携带判定来源（`RouteSource`），供日志使用

## 3. `task` 工具：schema、解析与日志

- [ ] 3.1 `src/tools/meta/task.rs`：`input_schema` 新增 `model_tier`（enum `light|medium|heavy`，说明其含义与默认行为）；`use_small_model` 描述改为「已废弃，等价于 `model_tier: "light"`；传 `false` 不再升档」，移除与实现不符的 `Default: false`
- [ ] 3.2 `task.rs` 执行路径：解析 `model_tier`；取值不合法时返回参数错误并在消息中列出可选取值；构造 `TierRequest` 并与 `_subagent_type` 传给 `decide()`；`Fallback` 时直接沿用 `settings.models.main`，不调用 `endpoint_for_tier`；其余结果沿用 `has_tier` 判定，不跨厂商
- [ ] 3.3 `task.rs`：路由日志增加判定来源与最终模型名（`tracing::debug!(target: "routing", ...)`）
- [ ] 3.4 `src/utils/lenient_json.rs`：`model_tier` 加入字符串字段宽松解析列表；补对应单测
- [ ] 3.5 `src/tools/meta/task/tests.rs`：更新断言 `is_complex_task` 与旧映射的用例；新增 `model_tier` 解析、非法取值报错、旧字段兼容的用例

## 4. 打分与分类器改为判断密度

- [ ] 4.1 `src/tools/meta/task/heuristic.rs`：**新增** `judgment_score()`，与 `complexity_score()` 并列；`complexity_score()` 保持不动（`is_complex_task()` 与 RLM 分流仍使用它）。新增判断类信号提取（6 类中英文词表：方案比较与取舍、接口或数据结构决定、验收条件、兼容性与迁移、安全与权限边界、架构与依赖权衡）与「按方案执行」表述提取；合成规则：无判断信号 → 0，有判断信号 → 无「按方案执行」表述取 0.85、有则取 0.45；最终分数 = `max(judgment_score, complexity_score * 0.6)`，限定在 `[0, 1]`。词表与常数写成具名常量
- [ ] 4.2 `heuristic.rs` 单测：「比较客户端/服务端筛选并定接口与验收条件」> 上阈值；「8 个文件 import 路径批量替换」不超过 0.6（落在边界带）；判断信号 + 「按以下步骤实现」落在边界带；中英文同义描述得分相同；6 类信号各至少一条用例；`complexity_score` 的原有用例全部保持不变
- [ ] 4.3 `src/tools/meta/rlm/classifier.rs`：评分说明两端改为「按既定规则执行、无需取舍」与「需要比较方案并承担取舍后果」，移除以步骤数、文件数描述的措辞；更新文档注释
- [ ] 4.4 阈值核对：用 4.2 的样例跑 `judgment_score`，确认 0.85 与 0.45 两个档位相对 `boundary_low` / `boundary_high`（0.3 / 0.7）的位置符合设计；如调整默认阈值，在 Design Doc 记录取值依据后再改

## 5. `delegate` 流水线：仅规划阶段使用 heavy

- [ ] 5.1 `src/tools/meta/rlm/pipeline.rs`：移除以 heavy 作为执行阶段默认客户端的做法；子任务与替换子任务按各自档位选择客户端，未指定档位时经 `judgment_score` 判定（低于下阈值且有 light → light；高于上阈值且有 heavy → heavy；**边界带直接使用会话当前模型，不调用分类器**）；聚合阶段使用会话当前模型。档位选择抽成与 `task` 共用的小函数，`delegate` 传入的子代理类型为 `general-purpose`（不命中类型默认）
- [ ] 5.2 `src/tools/meta/rlm/planner.rs`：`Planner::plan` 与 `Planner::replan_incremental` 增加 `client: &ApiClient` 参数（不再在函数内部用会话设置构造客户端）；`pipeline.rs` 在调用处传入规划客户端：heavy 可用时为 heavy，否则为会话当前模型并保留现有告警语义
- [ ] 5.3 `src/tools/meta/rlm/planner.rs`：`SubTask` 与 `ReplacementSubTask` 增可选档位字段；解析时读取新字段 `model_tier`，缺失则回退到 `use_small_model`（`true → light`，`false → 未指定`）；规划器与重规划器的提示词说明新字段，示例改用 `model_tier`
- [ ] 5.4 `pipeline.rs` 单测：规划客户端在 heavy 可用时为 heavy、不可用时为会话当前模型；未指定档位的子任务按打分选择客户端，边界带为会话当前模型且不产生分类器调用；指定档位与旧布尔字段的映射；聚合阶段为会话当前模型；重规划路径同样覆盖

## 6. 回归与收尾

- [ ] 6.1 运行受影响模块的测试（`config`、`tools::meta`、`utils`）与相关集成测试（`tests/task*_tiered_*`）
- [ ] 6.2 `cargo fmt -- --check`、`cargo clippy --all-targets -- -D warnings`
- [ ] 6.3 更新用户文档中 `use_small_model` 与 tier 路由的说明（`WGENTY.md` / `docs` 下相关段落），写明 `model_tier`、类型默认与 `type_tiers`
- [ ] 6.4 场景对照：逐条核对 `specs/subagent-tier-routing/spec.md` 的场景有对应测试或验证说明，结果写入验证报告

## Verification — 场景 → 任务

| 规格场景 | 覆盖任务 |
| - | - |
| 显式指定优先于类型默认 | 2.2 |
| 自动路由关闭时类型默认不生效 | 2.2 |
| 会话厂商内没有类型默认档位时使用会话当前模型 | 2.2、3.2 |
| 没有任何模型声明档位时使用会话当前模型 | 2.2 |
| 显式指定 heavy / medium | 2.2、3.2 |
| 显式指定不合法的档位 | 3.2、3.5 |
| 旧字段为 true / false / 同时出现 | 2.1、2.2、3.5 |
| 工具描述标明废弃 | 3.1 |
| explore / root-cause / plan 默认档位 | 1.1、2.2 |
| general-purpose 进入打分 | 2.2 |
| 类型默认档位可配置 | 1.1、1.2 |
| 方案比较类任务得到高分 | 4.2 |
| 机械批量修改不因文件数得到高分 | 4.2 |
| 中英文判断信号同样有效 | 4.2 |
| 边界分数咨询分类器 / 分类器不可用时使用会话当前模型 | 2.1、4.3（现有流程不变，回归） |
| 分类器提示词描述判断密度 | 4.3 |
| delegate 规划阶段使用 heavy | 5.2、5.4 |
| delegate 执行阶段不整体使用 heavy | 5.1、5.4 |
| 子任务请求小模型 / 子任务显式指定档位 | 5.3、5.4 |
| delegate 重规划阶段使用 heavy | 5.2、5.4 |
| delegate 边界分数不咨询分类器 | 5.1、5.4 |
| 日志包含判定来源 | 2.3、3.3 |
