# subagent-tier-routing Specification

## Purpose
子代理模型档位（light / medium / heavy）的自动路由规则：按「显式指定 > 类型默认 > 判断密度打分 > 会话当前模型」的优先级决定一次派发使用哪一档，使需要判断的工作交给强模型、按已定方案执行的劳动交给轻量模型，并覆盖 `task` 与 `delegate` 两条派发路径。

## Requirements

### Requirement: 档位判定优先级

派发子代理时，系统 SHALL 按以下顺序决定档位，先命中者生效：

1. 调用方显式指定了档位。
2. 未显式指定，自动路由已启用，子代理类型有默认档位，且会话厂商范围内存在该档位的模型，使用类型默认档位。
3. 未显式指定，自动路由已启用，子代理类型没有默认档位，按判断密度打分。
4. 以上均未命中，使用会话当前模型。

任何情况下，选定的档位在该子代理所属会话的厂商范围内没有可用模型时，系统 SHALL 使用会话当前模型，SHALL NOT 跨厂商补档位，也 SHALL NOT 降级到同厂商的其他档位。类型默认档位在会话厂商范围内没有模型时同样适用，SHALL NOT 转而进入判断密度打分。

#### Scenario: 显式指定优先于类型默认

- **WHEN** 派发一个类型为 `plan` 的子代理并显式指定档位为 `light`
- **THEN** 该子代理使用 light 档位

#### Scenario: 自动路由关闭时类型默认不生效

- **WHEN** 自动路由被关闭
- **AND** 派发一个类型为 `explore` 的子代理，未显式指定档位
- **THEN** 该子代理使用会话当前模型

#### Scenario: 会话厂商内没有类型默认档位时使用会话当前模型

- **WHEN** 会话锁定的厂商范围内没有 heavy 档位的模型
- **AND** 派发一个类型为 `plan` 的子代理，未显式指定档位
- **THEN** 该子代理使用会话当前模型
- **AND** 系统 SHALL NOT 为该子任务进行判断密度打分
- **AND** 系统 SHALL NOT 选用同厂商的 light 或 medium 模型

#### Scenario: 没有任何模型声明档位时使用会话当前模型

- **WHEN** 配置中没有任何模型声明档位
- **AND** 派发一个类型为 `plan` 的子代理，未显式指定档位
- **THEN** 该子代理使用会话当前模型

### Requirement: 显式档位指定

派发子代理的请求 SHALL 支持可选的显式档位字段，取值为 `light`、`medium` 或 `heavy`。取值不合法时，系统 SHALL 拒绝该请求并返回说明可选取值的错误。

显式指定 `medium` 且会话厂商范围内没有 medium 档位的模型时，系统 SHALL 使用会话当前模型。

#### Scenario: 显式指定 heavy

- **WHEN** 派发请求指定档位为 `heavy`
- **AND** 会话厂商范围内存在 heavy 档位的模型
- **THEN** 该子代理使用 heavy 档位

#### Scenario: 显式指定不合法的档位

- **WHEN** 派发请求指定档位为 `ultra`
- **THEN** 系统拒绝该请求
- **AND** 返回的错误说明可选取值为 light、medium、heavy

### Requirement: 旧版布尔字段的兼容语义

旧的布尔字段（表示「使用小模型」）SHALL 继续被接受：`true` 等价于显式指定 `light`；`false` 等价于未显式指定档位，SHALL NOT 被解释为 heavy。

旧字段与新档位字段同时出现时，系统 SHALL 以新档位字段为准。

系统 SHALL 在工具描述中将旧字段标为废弃，并引导调用方使用新的档位字段。

#### Scenario: 旧字段为 true

- **WHEN** 派发请求通过旧字段请求使用小模型
- **THEN** 该子代理使用 light 档位

#### Scenario: 旧字段为 false

- **WHEN** 派发请求通过旧字段传入 `false`
- **AND** 会话厂商范围内存在 heavy 档位的模型
- **THEN** 该子代理 SHALL NOT 因该字段被升到 heavy
- **AND** 其档位由类型默认或判断密度打分决定；两者均不适用时使用会话当前模型

#### Scenario: 两个字段同时出现

- **WHEN** 派发请求同时通过旧字段传入 `true` 并指定档位为 `heavy`
- **THEN** 该子代理使用 heavy 档位

#### Scenario: 工具描述标明废弃

- **WHEN** 读取 `task` 工具的输入定义
- **THEN** 旧字段的描述标明其已废弃，并指向新的档位字段

### Requirement: 按子代理类型设置默认档位

自动路由启用时，系统 SHALL 为以下子代理类型提供默认档位；未显式指定档位的派发使用对应默认值：

| 子代理类型 | 默认档位 |
| - | - |
| `explore` | light |
| `root-cause` | medium |
| `plan` | heavy |
| `general-purpose` | 无（进入判断密度打分） |

不在上表中的其他类型 SHALL 视为无默认档位，进入判断密度打分。

#### Scenario: explore 默认使用 light

- **WHEN** 派发一个类型为 `explore` 的子代理，未显式指定档位
- **AND** 会话厂商范围内存在 light 档位的模型
- **THEN** 该子代理使用 light 档位

#### Scenario: root-cause 默认使用 medium

- **WHEN** 派发一个类型为 `root-cause` 的子代理，未显式指定档位
- **AND** 会话厂商范围内存在 medium 档位的模型
- **THEN** 该子代理使用 medium 档位

#### Scenario: plan 默认使用 heavy

- **WHEN** 派发一个类型为 `plan` 的子代理，未显式指定档位
- **AND** 会话厂商范围内存在 heavy 档位的模型
- **THEN** 该子代理使用 heavy 档位

#### Scenario: general-purpose 进入打分

- **WHEN** 派发一个类型为 `general-purpose` 的子代理，未显式指定档位
- **THEN** 其档位由判断密度打分决定

### Requirement: 类型默认档位可配置

系统 SHALL 允许在路由配置中按子代理类型覆盖默认档位。未配置的类型使用内置默认值。配置值必须是 `light`、`medium`、`heavy` 之一。

#### Scenario: 覆盖某类型的默认档位

- **WHEN** 配置将 `explore` 的默认档位设为 `medium`
- **AND** 派发一个类型为 `explore` 的子代理，未显式指定档位
- **AND** 会话厂商范围内存在 medium 档位的模型
- **THEN** 该子代理使用 medium 档位

#### Scenario: 未配置的类型使用内置默认

- **WHEN** 配置中没有 `plan` 的默认档位
- **AND** 派发一个类型为 `plan` 的子代理，未显式指定档位
- **THEN** 该子代理使用 heavy 档位

### Requirement: 按判断密度分档

进入打分的派发，系统 SHALL 依据任务描述中「需要做出设计判断的程度」而非步骤数量或文件数量来评定分数。判断类信号包括但不限于：方案比较与取舍、接口或数据结构的决定、验收条件的确定、兼容性或迁移影响、安全或权限边界、架构或依赖关系的权衡。

分数低于下阈值时使用 light，高于上阈值时使用 heavy，介于两者之间时咨询 LLM 分类器。会话厂商范围内不存在对应档位的模型时，按「档位判定优先级」回退。

#### Scenario: 方案比较类任务得到高分

- **WHEN** 任务描述为「比较客户端筛选和服务端筛选的取舍，检查分页和旧接口兼容性，给出改动范围与验收用例」
- **THEN** 该任务的分数高于上阈值
- **AND** 会话厂商范围内存在 heavy 档位的模型时使用 heavy

#### Scenario: 机械批量修改不因文件数得到高分

- **WHEN** 任务描述为「把 `src/a.rs`、`src/b.rs`、`src/c.rs`、`src/d.rs`、`src/e.rs`、`src/f.rs`、`src/g.rs`、`src/h.rs` 这 8 个文件的 import 路径从 `old_mod` 改成 `new_mod`」
- **THEN** 该任务的分数介于下阈值与上阈值之间，SHALL NOT 高于上阈值
- **AND** 系统 SHALL NOT 仅因涉及文件数为该任务使用 heavy

#### Scenario: 中英文判断信号同样有效

- **WHEN** 两份任务描述语义相同，一份使用中文的判断类表述，一份使用对应的英文表述
- **THEN** 两份描述落在相同的档位

#### Scenario: 边界分数咨询分类器

- **WHEN** 任务的分数介于下阈值与上阈值之间
- **AND** LLM 分类器已启用
- **THEN** 系统咨询分类器，并按其返回的分数分档

#### Scenario: 分类器不可用时使用会话当前模型

- **WHEN** 任务的分数介于两个阈值之间
- **AND** 分类器调用失败或未启用
- **THEN** 该子代理使用会话当前模型

### Requirement: 分类器衡量判断密度

LLM 分类器收到的评分标准 SHALL 与判断密度一致：分值两端分别对应「按既定规则执行、无需取舍」与「需要比较方案并承担取舍后果」，SHALL NOT 以步骤数或涉及文件数作为评分依据。

#### Scenario: 分类器提示词描述判断密度

- **WHEN** 读取发给分类器的评分说明
- **THEN** 说明的两端分别描述为无需取舍的执行类工作与需要承担取舍后果的判断类工作

### Requirement: delegate 流水线的档位使用

`delegate` 流水线 SHALL 仅在规划阶段（任务分解与增量重规划）使用 heavy：会话厂商范围内存在 heavy 档位的模型时，规划阶段使用该模型；否则使用会话当前模型。

执行阶段 SHALL NOT 整体使用 heavy。每个子任务 SHALL 按其自身指定的档位执行；未指定时按判断密度打分决定，打分落在两个阈值之间时使用会话当前模型。子任务通过旧布尔字段请求小模型时 SHALL 使用 light。

#### Scenario: 规划阶段使用 heavy

- **WHEN** 调用 `delegate`
- **AND** 会话厂商范围内存在 heavy 档位的模型
- **THEN** 任务分解阶段使用 heavy 档位

#### Scenario: 执行阶段不整体使用 heavy

- **WHEN** 调用 `delegate`
- **AND** 会话厂商范围内存在 heavy 档位的模型
- **AND** 某个子任务未指定档位
- **THEN** 该子任务 SHALL NOT 仅因 heavy 可用而使用 heavy
- **AND** 其档位由判断密度打分决定

#### Scenario: 子任务请求小模型

- **WHEN** 某个子任务通过旧布尔字段请求使用小模型
- **THEN** 该子任务使用 light 档位

#### Scenario: 子任务显式指定档位

- **WHEN** 某个子任务指定档位为 `heavy`
- **AND** 会话厂商范围内存在 heavy 档位的模型
- **THEN** 该子任务使用 heavy 档位

#### Scenario: 重规划阶段使用 heavy

- **WHEN** `delegate` 进入增量重规划
- **AND** 会话厂商范围内存在 heavy 档位的模型
- **THEN** 重规划阶段使用 heavy 档位

#### Scenario: delegate 边界分数不咨询分类器

- **WHEN** 某个子任务未指定档位
- **AND** 其判断密度分数介于下阈值与上阈值之间
- **THEN** 该子任务使用会话当前模型
- **AND** 系统 SHALL NOT 为该子任务调用 LLM 分类器

### Requirement: 路由依据可追溯

系统 SHALL 为每次自动路由记录所采用的档位、判定来源（显式指定、类型默认、打分、回退）以及最终使用的模型。

#### Scenario: 日志包含判定来源

- **WHEN** 一个子代理经类型默认被路由到 light
- **THEN** 路由日志记录档位 light、判定来源为类型默认，以及最终使用的模型名
