# 验证报告：align-tier-routing-with-judgment-vs-labor

- 日期：2026-12-24
- 阶段：Comet verify（`verify_mode: full`）
- 分支：`feature/20261224/align-tier-routing-with-judgment-vs-labor` → 已合并到 `dev`（merge commit `02673211`，`--no-ff`），feature 分支已删除
- base-ref（plan）：`6902e5e3`；合并后 `dev` 领先 `origin/dev` 35 提交（**未推送**）
- 规模：22 任务 / 1 delta spec capability / 29 提交（含 change 制品）

## 总结

| 维度 | 状态 |
| - | - |
| Completeness | 22/22 任务勾选；9 条需求 / 29 个场景全部可定位到代码 |
| Correctness | 29/29 场景通过（25 直接映射测试，4 间接映射到 `task.rs` async 分类器/日志块与 replan 复用点） |
| Coherence | design.md D1–D7 逐条有代码证据；Design Doc 5 处实现扩展已记录于 §11 Implementation Divergence |

**最终评估：无 CRITICAL / IMPORTANT。可以归档。**

## 新鲜验证证据（verify 阶段，合并前后各跑一次，结果一致）

| 检查 | 结果 |
| - | - |
| `cargo build -p wgenty_code --lib` | 通过 |
| `cargo test --lib task::` | 84 passed |
| `cargo test --lib rlm::` | 42 passed |
| `cargo test --lib routing::` | 23 passed |
| `cargo test --lib lenient_json` | 9 passed |
| 集成 `tests/task*_tiered_*`（6 个 target） | 8 passed |
| `cargo fmt -- --check` | clean |
| `cargo clippy -p wgenty_code --lib -- -D warnings` | 0 warning |
| 全量 `cargo test --lib` | 2412 passed / 1 failed / 1 ignored |
| `openspec validate --strict` | valid |
| diff 中硬编码密钥 / `unsafe` | 0 |

### 唯一失败项（预存，与本 change 无关）

`config::watcher::tests::watcher_detects_atomic_rename_write`（`src/config/watcher.rs:128`）

- `src/config/watcher.rs` 与 `dev` 合并前字节一致（`git diff --quiet dev HEAD` → 相同），本分支零改动
- 该文件最后改动为 2026-11-09 `f5b65c62`（hot-reload skills panel），早于本 change
- 两个独立 subagent 在干净 `dev` 工作树上分别复现 3/3、5/5
- 性质：fs-event 沙箱环境下 atomic-rename 事件未按预期到达，是环境问题
- **处置：接受为预存偏差，不阻塞本 change。** 建议单独立 issue 处理（在 CI 或非沙箱环境验证）。

## 7 项完整验证对照

| # | 检查项 | 结果 | 证据 |
| - | - | - | - |
| 1 | tasks.md 全部 `[x]` | ✅ 22/22 | `grep -c '\- \[ \]'` = 0 |
| 2 | 符合 design.md D1–D7 | ✅ | D1 `routing.rs:39` `from_fields`；D2/D3 `routing.rs:160-179` 顺序 + `models.rs:307` `type_tiers` / `:346` `builtin_type_tier`；D4 `heuristic.rs:291` `judgment_score` 独立，`complexity_score`/`is_complex_task`/`extract_signals` 签名零改动；D5 `classifier.rs:26-27`；D6 `pipeline.rs:120` `planner_endpoint` / `:142` `tier_for_subtask` / `:994` 聚合 main，`Planner::plan`/`replan_incremental` 均接收 `client`；D7 `task.rs:956` + `pipeline.rs:184` 日志含 `source` |
| 3 | 符合 Design Doc | ✅（含 §11 记录的 5 处扩展） | §11.1 `tier_for_subtask` 三元组；§11.2 `judgment_score` 再导出；§11.3 `ModelChoice::score()`；§11.4 `model_tier: null` 视为缺省；§11.5 场景措辞修订 |
| 4 | 29 个场景全部通过 | ✅ | coverage map `.comet/handoff/scenario-coverage.md`（本地），37 个引用测试名全部 grep 核实存在 |
| 5 | proposal 目标满足 | ✅ | 「What Changes」7 条全部落地；「不在范围内」5 条守住：`endpoint_for_tier`/`has_tier` 实现零改动、Plan Mode planner 角色未动、无 reviewer/`verify_node`、`is_complex_task` 调用点未动、delegate 子任务仍为 `GeneralPurpose` |
| 6 | delta spec ↔ design doc 无矛盾 | ✅ | 唯一漂移（final fix wave 的接口扩展）已按用户选择 A 记录于 Design Doc §11 |
| 7 | Design Doc 可定位 | ✅ | `docs/superpowers/specs/2026-12-24-align-tier-routing-with-judgment-vs-labor-design.md`，frontmatter `comet_change` 匹配 |

## 设计决策落地核对（design.md D1–D7）

- **D1** 显式 `model_tier`；`use_small_model: true → light`，`false → 未指定`；同时出现 `model_tier` 优先 — `routing.rs:39-47`
- **D2** 类型默认在打分之前且受总开关约束 — `routing.rs:160`（enabled 先于 `:170` type default 先于 `:179` score）
- **D3** `models.routing.type_tiers` 可配置、内置默认 — `models.rs:307`、`:337-354`
- **D4** `judgment_score` 独立、`complexity_score` 不动 — `heuristic.rs:123` `SHAPE_CAP`、`:291`；`is_complex_task` 的 5 个测试与 heuristic 既有 9 个测试零改动
- **D5** 分类器两端改为判断密度 — `classifier.rs:26-29`，测试 `prompt_describes_judgment_density_not_step_count`
- **D6** delegate 仅规划用 heavy，执行按档位，聚合用会话模型 — `pipeline.rs:120-127`、`:142-165`、`:300`、`:739`、`:994`
- **D7** 判定来源进日志 — `task.rs:953-961`（`tier/source/fallback_reason/score/model/subagent_type`）、`pipeline.rs:181-187`（`delegate sub-task routed`）

## 行为变更（BREAKING，已在 proposal / WGENTY.md 标注）

- `task` 工具 `use_small_model: false` 不再映射 heavy，改为「未指定」；依赖它升档的调用方之后得到类型默认 / 打分 / 会话当前模型
- `delegate` 执行阶段不再整体使用 heavy；规划阶段从会话当前模型升到 heavy（可用时）
- 配置 `models.routing.type_tiers` 可选，现有 `settings.json` 无需修改

## 终审（final whole-branch review）与修复波

- 终审发现 2 Important（I-1 `model_tier: null` 被拒；I-2 delegate 子任务路由无日志）+ 11 Minor
- 修复波 `ebac404b` + `53bf47af` 全部处理；scoped re-review 裁定「全部已处理，无新损坏」
- 修复引入的接口扩展已记录于 Design Doc §11

## 已接受的 fix-later 项（不阻塞归档）

- 判断信号词表子串过匹配（"weight"→weigh、"user interface"→interface、"db schema"→schema → 0.85）：设计 §3.3 已知局限，误判方向是成本非正确性；词表调优需真实样本
- 繁体中文词条未覆盖（比較/取捨 → 0.0）
- `task/tests.rs` 源码顺序守卫测试依赖 4 个字符串锚点（已标 BRITTLE 注释）
- `config/tests.rs:1678` 冗余 `use ModelTier`
- prompts（`base.md` / `init_instructions.md`）仍教模型用 `use_small_model`，属 prompt 范畴，不在本 spec 内

## 分支处理

- 用户选择：**本地合并到 `dev`**
- 执行：`git merge --no-ff` → `02673211`；合并后测试与合并前一致；`git branch -d` 删除 feature 分支
- **未推送**：`dev` 领先 `origin/dev` 35 提交（31 本 change + 4 合并前既有），push 由用户决定
