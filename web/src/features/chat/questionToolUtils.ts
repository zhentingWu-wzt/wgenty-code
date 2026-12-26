import type { ToolExecution } from "../../agent/types";

/** Whether the ask_user_question expand section applies (tool matches and args parse). */
export function hasQuestionSection(exec: ToolExecution): boolean {
  if (exec.call.function.name !== "ask_user_question") return false;
  try {
    JSON.parse(exec.call.function.arguments);
    return true;
  } catch {
    return false; // 坏 JSON 时退回 ToolCallCard 的通用 args 预览
  }
}
