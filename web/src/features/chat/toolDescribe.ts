/**
 * Natural-language tool call descriptions for the Web UI.
 *
 * Mirrors the TUI's `tool_description_with_lang` (src/tui/util.rs) and the
 * `locales/{en,zh}.ftl` `tool-desc-*` templates. The dictionary is keyed by
 * the exact same template names so both implementations stay in sync.
 *
 * Placeholders in templates are `{arg}`, `{n}`, `{type}`, `{desc}`.
 * `detectLang()` reads `localStorage["wgenty-lang"]` first, then falls back
 * to `navigator.language`, with defensive handling for SSR/test environments.
 */

export type ToolDescLang = "en" | "zh";

type ToolDescDict = Record<string, string>;

/** English tool description templates (keyed like `tool-desc-*` in ftl). */
export const enDict: ToolDescDict = {
  "tool-desc-read": "Read file {arg}",
  "tool-desc-write": "Wrote file {arg}",
  "tool-desc-edit": "Edited file {arg}",
  "tool-desc-view": "Viewed {arg}",
  "tool-desc-patch": "Edited {n} files",
  "tool-desc-run": "Ran `{arg}`",
  "tool-desc-run-bg": "Started background command `{arg}`",
  "tool-desc-grep": 'Searched for "{arg}"',
  "tool-desc-list": "Listed {arg}",
  "tool-desc-web-search": 'Searched the web for "{arg}"',
  "tool-desc-web-fetch": "Fetched {arg}",
  "tool-desc-git": "Ran git {arg}",
  "tool-desc-test": "Ran tests {arg}",
  "tool-desc-task": "Spawned {type} subagent: {desc}",
  "tool-desc-delegate": "Delegated task: {arg}",
  "tool-desc-ask": "Asked: {arg}",
  "tool-desc-plan": "Updated the plan ({n} items)",
  "tool-desc-task-mgmt": "Managed task {arg}",
  "tool-desc-load-skill": "Loaded skill {arg}",
  "tool-desc-run-script": "Ran script {arg}",
  "tool-desc-team-msg": "Sent team message {arg}",
  "tool-desc-session": "Interacted with session {arg}",
  "tool-desc-checkpoint": "Created checkpoint {arg}",
  "tool-desc-compact": "Compacted conversation history",
  "tool-desc-think": "Thought through the problem",
  "tool-desc-undo": "Reverted the last change",
  "tool-desc-inspect": "Inspected {arg}",
  "tool-desc-fallback": "Used {arg}",
  // Running variants
  "tool-desc-read-running": "Reading {arg}…",
  "tool-desc-write-running": "Writing {arg}…",
  "tool-desc-edit-running": "Editing {arg}…",
  "tool-desc-view-running": "Viewing {arg}…",
  "tool-desc-patch-running": "Editing {n} files…",
  "tool-desc-run-running": "Running `{arg}`…",
  "tool-desc-run-bg-running": "Starting background command `{arg}`…",
  "tool-desc-grep-running": 'Searching for "{arg}"…',
  "tool-desc-list-running": "Listing {arg}…",
  "tool-desc-web-search-running": 'Searching the web for "{arg}"…',
  "tool-desc-web-fetch-running": "Fetching {arg}…",
  "tool-desc-git-running": "Running git {arg}…",
  "tool-desc-test-running": "Running tests {arg}…",
  "tool-desc-task-running": "Spawning {type} subagent: {desc}…",
  "tool-desc-delegate-running": "Delegating task: {arg}…",
  "tool-desc-ask-running": "Asking: {arg}…",
  "tool-desc-plan-running": "Updating the plan ({n} items)…",
  "tool-desc-task-mgmt-running": "Managing task {arg}…",
  "tool-desc-load-skill-running": "Loading skill {arg}…",
  "tool-desc-run-script-running": "Running script {arg}…",
  "tool-desc-team-msg-running": "Sending team message {arg}…",
  "tool-desc-session-running": "Interacting with session {arg}…",
  "tool-desc-checkpoint-running": "Creating checkpoint {arg}…",
  "tool-desc-compact-running": "Compacting conversation history…",
  "tool-desc-think-running": "Thinking…",
  "tool-desc-undo-running": "Reverting the last change…",
  "tool-desc-inspect-running": "Inspecting {arg}…",
  "tool-desc-fallback-running": "Using {arg}…",
};

/** Chinese tool description templates (keyed like `tool-desc-*` in ftl). */
export const zhDict: ToolDescDict = {
  "tool-desc-read": "读取文件 {arg}",
  "tool-desc-write": "写入文件 {arg}",
  "tool-desc-edit": "编辑文件 {arg}",
  "tool-desc-view": "查看了 {arg}",
  "tool-desc-patch": "编辑了 {n} 个文件",
  "tool-desc-run": "运行 `{arg}`",
  "tool-desc-run-bg": "在后台启动命令 `{arg}`",
  "tool-desc-grep": '搜索 "{arg}"',
  "tool-desc-list": "列出 {arg}",
  "tool-desc-web-search": '网络搜索 "{arg}"',
  "tool-desc-web-fetch": "获取网页 {arg}",
  "tool-desc-git": "执行 git {arg}",
  "tool-desc-test": "运行测试 {arg}",
  "tool-desc-task": "派出 {type} 子代理：{desc}",
  "tool-desc-delegate": "委派任务：{arg}",
  "tool-desc-ask": "提问：{arg}",
  "tool-desc-plan": "更新了计划（{n} 项）",
  "tool-desc-task-mgmt": "管理任务 {arg}",
  "tool-desc-load-skill": "加载技能 {arg}",
  "tool-desc-run-script": "运行脚本 {arg}",
  "tool-desc-team-msg": "发送团队消息 {arg}",
  "tool-desc-session": "与会话交互 {arg}",
  "tool-desc-checkpoint": "创建检查点 {arg}",
  "tool-desc-compact": "压缩了对话历史",
  "tool-desc-think": "梳理了思路",
  "tool-desc-undo": "撤销了上一次更改",
  "tool-desc-inspect": "检查了 {arg}",
  "tool-desc-fallback": "使用工具 {arg}",
  // Running variants
  "tool-desc-read-running": "正在读取 {arg}…",
  "tool-desc-write-running": "正在写入 {arg}…",
  "tool-desc-edit-running": "正在编辑 {arg}…",
  "tool-desc-view-running": "正在查看 {arg}…",
  "tool-desc-patch-running": "正在编辑 {n} 个文件…",
  "tool-desc-run-running": "正在运行 `{arg}`…",
  "tool-desc-run-bg-running": "正在后台启动命令 `{arg}`…",
  "tool-desc-grep-running": '正在搜索 "{arg}"…',
  "tool-desc-list-running": "正在列出 {arg}…",
  "tool-desc-web-search-running": '正在网络搜索 "{arg}"…',
  "tool-desc-web-fetch-running": "正在获取网页 {arg}…",
  "tool-desc-git-running": "正在执行 git {arg}…",
  "tool-desc-test-running": "正在运行测试 {arg}…",
  "tool-desc-task-running": "正在派出 {type} 子代理：{desc}…",
  "tool-desc-delegate-running": "正在委派任务：{arg}…",
  "tool-desc-ask-running": "正在提问：{arg}…",
  "tool-desc-plan-running": "正在更新计划（{n} 项）…",
  "tool-desc-task-mgmt-running": "正在管理任务 {arg}…",
  "tool-desc-load-skill-running": "正在加载技能 {arg}…",
  "tool-desc-run-script-running": "正在运行脚本 {arg}…",
  "tool-desc-team-msg-running": "正在发送团队消息 {arg}…",
  "tool-desc-session-running": "正在与会话交互 {arg}…",
  "tool-desc-checkpoint-running": "正在创建检查点 {arg}…",
  "tool-desc-compact-running": "正在压缩对话历史…",
  "tool-desc-think-running": "正在思考…",
  "tool-desc-undo-running": "正在撤销上一次更改…",
  "tool-desc-inspect-running": "正在检查 {arg}…",
  "tool-desc-fallback-running": "正在使用工具 {arg}…",
};

const MAX_DESC_ARG_CHARS = 60;

/** Truncate a dynamic value to 60 chars (Unicode-safe), appending `…` when longer. */
function truncateDescArg(value: string): string {
  const chars = [...value];
  if (chars.length <= MAX_DESC_ARG_CHARS) return value;
  return chars.slice(0, MAX_DESC_ARG_CHARS).join("") + "…";
}

/** Extract a string argument from the args record. */
function argStr(args: Record<string, unknown> | undefined, key: string): string {
  const v = args?.[key];
  return typeof v === "string" ? v : "";
}

/** Extract a numeric argument from the args record as a string. */
function argNum(args: Record<string, unknown> | undefined, key: string): string {
  const v = args?.[key];
  return typeof v === "number" ? String(v) : "";
}

/** Map a tool name to its `tool-desc-*` template key segment. */
function toolDescKeySegment(name: string): string | undefined {
  switch (name) {
    case "file_read":
    case "read_file":
      return "read";
    case "file_write":
      return "write";
    case "file_edit":
      return "edit";
    case "view":
      return "view";
    case "apply_patch":
      return "patch";
    case "start_shell_session":
    case "run_shell_command":
    case "exec_command":
    case "execute_command":
      return "run";
    case "background":
      return "run-bg";
    case "grep":
    case "search":
      return "grep";
    case "glob":
    case "glob_search":
    case "list_files":
      return "list";
    case "web_search":
      return "web-search";
    case "web_fetch":
      return "web-fetch";
    case "git_operations":
      return "git";
    case "run_test":
      return "test";
    case "task":
      return "task";
    case "delegate":
      return "delegate";
    case "ask_user_question":
      return "ask";
    case "update_plan":
    case "TodoWrite":
      return "plan";
    case "task_management":
      return "task-mgmt";
    case "load_skill":
      return "load-skill";
    case "run_script":
      return "run-script";
    case "team_message":
      return "team-msg";
    case "kill_session":
    case "write_stdin":
      return "session";
    case "checkpoint":
      return "checkpoint";
    case "compact":
      return "compact";
    case "think":
      return "think";
    case "undo":
      return "undo";
    case "codegraph_node":
    case "codegraph_explore":
    case "codegraph_search":
    case "codegraph_callers":
    case "lsp":
      return "inspect";
    default:
      return undefined;
  }
}

/** Count files touched by an `apply_patch` patch. */
function patchFileCount(patch: string): number {
  return patch
    .split("\n")
    .map((line) => line.trimStart())
    .filter(
      (line) =>
        line.startsWith("*** Add File:") ||
        line.startsWith("*** Update File:") ||
        line.startsWith("*** Delete File:"),
    ).length;
}

/** Rebuild a one-line arg preview for tools that only need a single `{arg}`. */
function toolLabel(name: string, args: Record<string, unknown> | undefined): string {
  switch (name) {
    case "start_shell_session":
    case "run_shell_command":
    case "exec_command":
    case "execute_command":
    case "background":
      return argStr(args, "command");
    case "file_read":
    case "read_file":
    case "file_write":
    case "file_edit":
    case "view":
      return argStr(args, "path");
    case "apply_patch": {
      const workdir = argStr(args, "workdir");
      return workdir || truncateDescArg(argStr(args, "patch"));
    }
    case "grep":
    case "search":
      return argStr(args, "pattern");
    case "glob_search":
    case "glob":
    case "list_files":
      return argStr(args, "path") || argStr(args, "pattern");
    case "web_search":
      return argStr(args, "query");
    case "web_fetch":
      return argStr(args, "url");
    case "ask_user_question":
      return truncateDescArg(argStr(args, "question"));
    case "checkpoint":
      return argStr(args, "description");
    case "codegraph_node":
    case "lsp":
      return argStr(args, "symbol");
    case "codegraph_explore":
      return argStr(args, "query");
    case "git_operations": {
      const operation = argStr(args, "operation");
      const branch = argStr(args, "branch");
      const path = argStr(args, "path");
      if (branch) return `${operation} ${branch}`;
      if (path && path !== ".") return `${operation} ${path}`;
      return operation;
    }
    case "kill_session":
    case "write_stdin": {
      const sessionId = argNum(args, "session_id");
      return sessionId ? `session ${sessionId}` : "";
    }
    case "load_skill": {
      const skillName = argStr(args, "name");
      return skillName || "available skills";
    }
    case "run_script":
      return truncateDescArg(argStr(args, "script"));
    case "run_test": {
      const file = argStr(args, "file");
      const filter = argStr(args, "filter");
      const framework = argStr(args, "framework");
      return [file, filter, framework].find(Boolean) || "auto";
    }
    case "update_plan":
    case "TodoWrite": {
      const itemKey = name === "TodoWrite" ? "items" : "plan";
      const items = args?.[itemKey];
      const count = Array.isArray(items) ? items.length : 0;
      return `${count} item${count === 1 ? "" : "s"}`;
    }
    case "task": {
      const desc = argStr(args, "description");
      const subType = argStr(args, "subagent_type");
      return subType ? `[${subType}] ${desc}` : desc;
    }
    case "delegate":
      return truncateDescArg(argStr(args, "task"));
    case "task_management": {
      const operation = argStr(args, "operation");
      const subject = argStr(args, "subject");
      const taskId = argStr(args, "task_id");
      if (subject) return `${operation} ${subject}`;
      if (taskId) return `${operation} ${taskId}`;
      return operation;
    }
    case "team_message": {
      const action = argStr(args, "action");
      const to = argStr(args, "to");
      const from = argStr(args, "from");
      if (to) return `${action} → ${to}`;
      if (from) return `${action} ← ${from}`;
      return action;
    }
    default:
      return "";
  }
}

/**
 * Detect the display language from localStorage or navigator.
 * Defensive for SSR/test environments where either may be missing.
 */
export function detectLang(): ToolDescLang {
  try {
    const stored = globalThis.localStorage?.getItem("wgenty-lang");
    if (stored?.startsWith("zh")) return "zh";
    if (stored?.startsWith("en")) return "en";
  } catch {
    // localStorage unavailable (SSR, test)
  }
  try {
    const nav = globalThis.navigator?.language;
    if (nav?.startsWith("zh")) return "zh";
    if (nav?.startsWith("en")) return "en";
  } catch {
    // navigator unavailable
  }
  return "en";
}

/**
 * Build a natural-language description sentence for a tool invocation.
 *
 * Pipeline:
 * 1. Map tool name → `tool-desc-*` segment (`-running` appended when running).
 * 2. Extract dynamic args (`{arg}`, `{n}`, `{type}`, `{desc}`).
 * 3. Truncate each dynamic value to 60 chars (Unicode-safe, `…` appended).
 * 4. Substitute placeholders in the template.
 * 5. Missing template key in active language → English; missing there too →
 *    raw tool name. Unknown tools → `tool-desc-fallback` with `{arg}` = name.
 */
export function describeTool(
  name: string,
  args: Record<string, unknown> | undefined,
  running: boolean,
  lang: ToolDescLang = detectLang(),
): string {
  const segment = toolDescKeySegment(name);

  let keySegment: string;
  let values: Array<[string, string, boolean]>;

  if (segment === "patch") {
    const count = patchFileCount(argStr(args, "patch"));
    if (count > 0) {
      keySegment = "patch";
      values = [["n", String(count), false]];
    } else {
      // No markers: degrade to fallback with workdir / truncated-patch hint.
      const label = toolLabel(name, args);
      const arg = label ? `${name} ${label}` : name;
      keySegment = "fallback";
      values = [["arg", arg, true]];
    }
  } else if (segment === "grep") {
    // The grep template only has `{arg}`, so fold the path scope in.
    const pattern = argStr(args, "pattern");
    const path = argStr(args, "path");
    const arg = pattern && path ? `${pattern} in ${path}` : toolLabel(name, args);
    keySegment = "grep";
    values = [["arg", arg, true]];
  } else if (segment === "task") {
    keySegment = "task";
    values = [
      ["type", argStr(args, "subagent_type"), true],
      ["desc", argStr(args, "description"), true],
    ];
  } else if (segment !== undefined) {
    keySegment = segment;
    values = [["arg", toolLabel(name, args), true]];
  } else {
    keySegment = "fallback";
    values = [["arg", name, false]];
  }

  const key = running ? `tool-desc-${keySegment}-running` : `tool-desc-${keySegment}`;
  const active = lang === "zh" ? zhDict : enDict;
  const template = active[key] ?? enDict[key];
  if (!template) {
    // Ultimate fallback: template missing in both languages.
    return name;
  }

  let sentence = template;
  for (const [placeholder, value, truncate] of values) {
    const v = truncate ? truncateDescArg(value) : value;
    sentence = sentence.replace(`{${placeholder}}`, v);
  }
  return sentence;
}
