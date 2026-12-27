## Purpose

定义 `! <command>` bash 模式的行为契约：用户在 TUI 与 Web 输入以 `!` 开头的命令时，系统直接执行该命令、流式展示输出、支持中断，且不经过 LLM；命令间仅传递工作目录，不保留环境变量。该能力让用户在不离开对话界面的情况下完成目录切换、环境变量设置、构建与检查等本地操作。

## ADDED Requirements

### Requirement: `!` 前缀触发直接执行

系统 SHALL 在用户输入（trim 后首行）以 `!` 开头时，将其识别为 bash 命令而非对话消息：不启动 agent turn、不消耗 LLM token、不写入对话历史。`!` 与命令体之间 MUST 允许零个或多个空格（`!ls`、`! ls` 等价）。裸 `!`（无命令体）MUST 显示用法提示且不执行任何命令。

#### Scenario: 无空格形式

- **WHEN** 用户输入 `!ls`
- **THEN** 系统执行 `ls` 并把输出显示在聊天区，不产生 agent turn

#### Scenario: 有空格形式

- **WHEN** 用户输入 `! ls -la`
- **THEN** 系统执行 `ls -la`，与 `!ls -la` 产生相同结果

#### Scenario: 裸 `!` 显示用法

- **WHEN** 用户仅输入 `!`（或 `!` 后只有空白）
- **THEN** 系统显示用法提示（说明 `! <command>` 的用法）且不执行任何命令

#### Scenario: 非首行的 `!` 不触发

- **WHEN** 用户输入多行文本且首行不以 `!` 开头
- **THEN** 该输入按普通对话消息处理

#### Scenario: agent turn 运行中仍可执行

- **WHEN** 一个 agent turn 正在运行，用户输入 `!pwd`
- **THEN** 命令立即执行并显示输出，不打断也不排队到该 turn 之后

### Requirement: 工作目录跨命令保留

每条 `!` 命令 SHALL 在独立 shell 进程中执行，不复用长驻进程。工作目录 SHALL 按以下规则在命令间传递：仅当命令以退出码 0 结束且其结束目录仍位于会话工作根目录（或已登记的附加工作目录）之内时，该目录 MUST 成为后续命令的起始目录；命令以非零退出码结束时，起始目录 MUST 保持不变；命令成功结束但目录越出工作根时，系统 MUST 将起始目录重置为工作根，并在输出中追加重置说明。

环境变量 MUST NOT 跨命令保留：一条命令中的 `export` 对后续命令不可见。Shell 函数与别名同样 MUST NOT 跨命令保留。

#### Scenario: 成功切换目录后保留

- **WHEN** 用户依次执行 `!cd src` 和 `!pwd`
- **THEN** 第二条命令输出以 `/src` 结尾的路径

#### Scenario: 失败的 cd 不改变目录

- **WHEN** 用户执行 `!cd does-not-exist`（退出码非零）后执行 `!pwd`
- **THEN** `pwd` 输出仍为执行前的目录

#### Scenario: 越出工作根被重置

- **WHEN** 用户执行 `!cd /`（成功但越出工作根）后执行 `!pwd`
- **THEN** 第一条命令的输出末尾包含目录被重置的说明，`pwd` 输出为工作根目录

#### Scenario: 环境变量不保留

- **WHEN** 用户依次执行 `!export FOO=bar` 和 `!echo "[$FOO]"`
- **THEN** 第二条命令输出 `[]`

#### Scenario: 首条命令以会话根为起点

- **WHEN** 会话绑定了工作树目录，用户首次执行 `!pwd`
- **THEN** 输出为该绑定目录，而非 daemon 进程的当前目录

### Requirement: 输出流式展示

命令输出 SHALL 边产生边显示，而非等待命令结束后一次性展示。stdout 与 stderr MUST 均被展示；同一命令的输出 MUST 归入聊天区同一条消息块中，命令行本身显示在该块首部。用户未手动上滚时，新输出 MUST 自动滚动到底部。

#### Scenario: 长命令逐行出现

- **WHEN** 用户执行 `for i in 1 2 3; do echo $i; sleep 1; done`
- **THEN** 三行输出每秒出现一行，而非三秒后同时出现

#### Scenario: 命令行与输出同块

- **WHEN** 用户执行 `!echo hi`
- **THEN** 聊天区出现一个消息块，首行为 `$ echo hi`，随后为 `hi`

#### Scenario: 手动上滚时不抢滚动

- **WHEN** 命令正在流式输出且用户已向上滚动查看历史
- **THEN** 新输出不改变当前滚动位置

### Requirement: 命令完成与退出码上报

每条命令结束后，系统 MUST 在输出块末尾标明非零退出码；零退出码 MUST NOT 显示（避免噪音）。命令产生的输出为空且退出码为零时，系统 MUST 显示明确的「无输出」提示。

#### Scenario: 非零退出码可见

- **WHEN** 用户执行 `!false`
- **THEN** 输出块末尾出现 `[exit code 1]`

#### Scenario: 零退出码不显示

- **WHEN** 用户执行 `!true`
- **THEN** 输出块不含任何退出码信息

#### Scenario: 空输出且成功

- **WHEN** 用户执行一条无任何输出且退出码为 0 的命令
- **THEN** 输出块显示「无输出」提示

### Requirement: 中断当前命令

系统 SHALL 允许用户中断正在执行的 `!` 命令。中断后 MUST 在输出块末尾显示 `^C` 标记，且随后的 `!` 命令 MUST 仍可正常执行。中断 MUST 仅终止被中断的那条命令，不得影响会话的起始目录（中断视为非零退出），不得终止其他正在运行的命令。

#### Scenario: 中断长命令

- **WHEN** 用户执行 `sleep 100` 并在运行中触发中断
- **THEN** 命令停止，输出块末尾出现 `^C`

#### Scenario: 中断不改变起始目录

- **WHEN** 用户执行 `cd src && sleep 100` 并在运行中中断，随后执行 `!pwd`
- **THEN** `pwd` 输出仍为执行 `cd` 之前的目录

#### Scenario: 中断不影响并行命令

- **WHEN** 用户先后启动命令 A（长）与命令 B（短），并在 A 运行中中断 A
- **THEN** B 正常完成并显示输出，仅 A 的块标记为 `^C`

### Requirement: 会话隔离与生命周期

会话的起始目录状态 MUST 按会话隔离：不同会话的 `!` 命令互不影响彼此的起始目录。会话被清除、切换或删除时，该会话的起始目录状态 MUST 被丢弃，其值 MUST NOT 泄漏到新会话；该会话仍在运行的命令 MUST 被终止。

#### Scenario: 两会话互不影响

- **WHEN** 会话 A 执行 `cd /tmp/a`，会话 B 随后执行 `!pwd`
- **THEN** 会话 B 输出其自身的工作根，与 `/tmp/a` 无关

#### Scenario: 清除会话后目录重置

- **WHEN** 用户在执行过 `cd src` 后清除当前会话，再执行 `!pwd`
- **THEN** 输出为工作根目录，而非 `/src`

#### Scenario: 删除会话终止运行中命令

- **WHEN** 会话中一条 `!` 命令仍在运行，用户删除该会话
- **THEN** 该命令进程被终止，不再产生输出

### Requirement: TUI 与 Web 行为一致

同一 `!` 命令在 TUI 与 Web 端 MUST 产生相同的执行语义（起始目录、流式输出、退出码、中断）。两端的差异 MUST 仅限于视觉呈现。

#### Scenario: 双端输出一致

- **WHEN** 同一会话分别在 TUI 与 Web 执行 `!echo $FOO`（此前已 `export FOO=bar`）
- **THEN** 两端均输出 `bar`

#### Scenario: 双端共享起始目录

- **WHEN** 用户在 TUI 执行 `cd src`，随后在 Web 对同一会话执行 `!pwd`
- **THEN** Web 端输出以 `/src` 结尾的路径

### Requirement: 失败可诊断

命令进程无法启动（如 shell 不存在、起始目录已被删除）时，系统 MUST 在聊天区显示可操作的错误说明；该失败 MUST 不影响后续 `!` 命令的执行。

#### Scenario: 起始目录失效后恢复

- **WHEN** 起始目录已被删除，用户执行 `!ls`
- **THEN** 系统显示说明目录不可用的错误，并在用户下一次执行时以工作根为起始目录重试

#### Scenario: 启动失败可见

- **WHEN** 系统 shell 无法启动
- **THEN** 聊天区显示说明启动失败原因的错误信息

### Requirement: 平台边界

POSIX 平台（Linux / macOS）MUST 完整支持上述全部行为。Windows 在本 change 中列为非目标：`!` 命令在 Windows 上 MUST 执行并显示输出，但 MAY 不传递工作目录（每条命令均以工作根为起始目录），且 MUST NOT 静默失败。

#### Scenario: Windows 回退不静默失败

- **WHEN** Windows 用户输入 `!echo hi`
- **THEN** 系统执行并显示输出（或显示明确的平台不支持提示），不得无响应
