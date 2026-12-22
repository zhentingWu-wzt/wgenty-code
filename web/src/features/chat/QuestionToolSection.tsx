import { Check } from "lucide-react";
import type { ToolExecution } from "../../agent/types";
import { cn } from "../../lib/utils";

/**
 * ask_user_question 卡片的专属展开区（设计 D2/D5）：发起态渲染问题全文 +
 * 选项列表；tool_result 到达后回填用户所选答案。只读展示——作答仍走弹窗
 * (QuestionModal)，这是范围控制（design Non-Goals）。
 *
 * 答案解析：content 是 resolve 端点的答案 JSON（`{"selected":["A"]}` 或
 * waiter-dropped 默认 `{"selected":[],"text":""}`）；解析失败降级原文展示。
 */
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

export function QuestionToolSection({ exec }: { exec: ToolExecution }) {
  const toolName = exec.call.function.name;
  if (toolName !== "ask_user_question") return null;

  let args: { question?: unknown; options?: unknown };
  try {
    args = JSON.parse(exec.call.function.arguments) as typeof args;
  } catch {
    return null; // 退回 ToolCallCard 的通用 args 预览渲染
  }
  const question = typeof args.question === "string" ? args.question : "";
  const options = Array.isArray(args.options)
    ? args.options.filter(
        (o): o is { label: string; description?: string } =>
          typeof o === "object" &&
          o !== null &&
          typeof (o as { label?: unknown }).label === "string",
      )
    : [];

  const content = exec.response.content;
  let selected: string[] | null = null;
  let rawFallback: string | null = null;
  if (typeof content === "string" && content.length > 0) {
    try {
      const parsed = JSON.parse(content) as { selected?: unknown };
      selected = Array.isArray(parsed.selected)
        ? parsed.selected.filter((s): s is string => typeof s === "string")
        : [];
    } catch {
      rawFallback = content;
    }
  }

  return (
    <div className="flex flex-col gap-1.5">
      <p className="text-[12px] leading-relaxed text-foreground">
        {question || "Choose an option:"}
      </p>
      <div className="flex flex-col gap-1">
        {options.map((opt) => {
          const picked = selected?.includes(opt.label) ?? false;
          return (
            <div
              key={opt.label}
              className={cn(
                "flex flex-col gap-0.5 rounded-md border px-2 py-1.5",
                picked ? "border-success" : "border-border",
              )}
              data-testid={picked ? `ask-answer-${opt.label}` : undefined}
            >
              <span className="flex items-center gap-1.5 text-[12px] font-medium">
                {picked && <Check size={12} className="shrink-0 text-success" />}
                {opt.label}
              </span>
              {opt.description && (
                <span className="text-[11px] text-muted-foreground">{opt.description}</span>
              )}
            </div>
          );
        })}
        {selected !== null &&
          // 选中项可能是自由文本（Other），不在 options 里——原样列出。
          selected
            .filter((s) => !options.some((o) => o.label === s))
            .map((s) => (
              <div
                key={s}
                className="flex items-center gap-1.5 rounded-md border border-success px-2 py-1.5 text-[12px] font-medium"
                data-testid={`ask-answer-${s}`}
              >
                <Check size={12} className="shrink-0 text-success" />
                {s}
              </div>
            ))}
      </div>
      {selected !== null && selected.length === 0 && (
        <p className="text-[11px] text-muted-foreground">未回答</p>
      )}
      {rawFallback !== null && (
        <pre className="max-h-40 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-muted-foreground">
          {rawFallback}
        </pre>
      )}
    </div>
  );
}
