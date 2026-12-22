import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { QuestionToolSection } from "./QuestionToolSection";
import type { ToolExecution } from "../../agent/types";

function askExec(args: string, content?: string, success = true): ToolExecution {
  return {
    call: {
      id: "server-1",
      type: "function",
      function: { name: "ask_user_question", arguments: args },
    },
    response: { success, content },
  } as ToolExecution;
}

const ARGS = JSON.stringify({
  question: "用哪个框架？",
  options: [
    { label: "React", description: "生态最大" },
    { label: "Vue", description: "上手快" },
  ],
  multiSelect: false,
});

describe("QuestionToolSection", () => {
  it("发起态：渲染问题全文与选项 label+description", () => {
    render(<QuestionToolSection exec={askExec(ARGS)} />);
    expect(screen.getByText("用哪个框架？")).toBeInTheDocument();
    expect(screen.getByText("React")).toBeInTheDocument();
    expect(screen.getByText("生态最大")).toBeInTheDocument();
    expect(screen.getByText("Vue")).toBeInTheDocument();
    expect(screen.getByText("上手快")).toBeInTheDocument();
  });

  it("完成态：解析 tool_result content 的 selected 数组并回填", () => {
    const content = JSON.stringify({ selected: ["React"] });
    render(<QuestionToolSection exec={askExec(ARGS, content)} />);
    expect(screen.getByText("React")).toBeInTheDocument();
    // 选中项带选中标记（具体标记见实现）。
    expect(screen.getByTestId("ask-answer-React")).toBeInTheDocument();
  });

  it("完成态：解析失败降级原文展示", () => {
    render(<QuestionToolSection exec={askExec(ARGS, "not json at all")} />);
    expect(screen.getByText(/not json at all/)).toBeInTheDocument();
  });

  it("未回答：selected 为空数组时显示未回答", () => {
    const content = JSON.stringify({ selected: [], text: "" });
    render(<QuestionToolSection exec={askExec(ARGS, content)} />);
    expect(screen.getByText("未回答")).toBeInTheDocument();
  });

  it("非 ask 工具返回 null（不渲染）", () => {
    const exec = {
      ...askExec(ARGS),
      call: {
        id: "server-1",
        type: "function",
        function: { name: "file_read", arguments: ARGS },
      },
    } as ToolExecution;
    const { container } = render(<QuestionToolSection exec={exec} />);
    expect(container.firstChild).toBeNull();
  });

  it("arguments JSON 解析失败返回 null（退回通用卡片）", () => {
    const { container } = render(<QuestionToolSection exec={askExec("{bad")} />);
    expect(container.firstChild).toBeNull();
  });
});
