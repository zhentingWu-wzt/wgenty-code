import { describe, expect, it } from "vitest";
import { sessionMessagesToDisplay } from "./sessionLoad";
import type { SessionMessage } from "../api/types";

const CALL = {
  id: "c1",
  type: "function",
  function: { name: "file_read", arguments: "{}" },
} as const;

describe("sessionMessagesToDisplay", () => {
  it("tool results become standalone entries in wire order", () => {
    const messages: SessionMessage[] = [
      { role: "user", content: "read it" },
      { role: "assistant", content: "checking…", tool_calls: [CALL] },
      {
        role: "tool",
        tool_call_id: "c1",
        content: JSON.stringify({ success: true, content: "ok" }),
      },
    ];
    const out = sessionMessagesToDisplay(messages);
    // user → assistant text → tool entry, in wire order.
    expect(out.map((m) => m.role)).toEqual(["user", "assistant", "tool"]);
    const tool = out.find((m) => m.role === "tool")!;
    expect(tool.toolExec?.call.function.name).toBe("file_read");
    expect(tool.toolExec?.response.content).toBe("ok");
  });

  it("ask_user_question tool pair rebuilds as a question card on replay", () => {
    const ASK_CALL = {
      id: "call-q1",
      type: "function",
      function: {
        name: "ask_user_question",
        arguments: JSON.stringify({
          question: "用哪个？",
          options: [{ label: "A", description: "a" }],
        }),
      },
    } as const;
    const messages: SessionMessage[] = [
      { role: "user", content: "帮我选" },
      { role: "assistant", content: undefined, tool_calls: [ASK_CALL] },
      {
        role: "tool",
        tool_call_id: "call-q1",
        content: JSON.stringify({ selected: ["A"] }),
      },
    ];
    const out = sessionMessagesToDisplay(messages);
    const toolMsg = out.find((m) => m.role === "tool");
    expect(toolMsg).toBeDefined();
    expect(toolMsg?.toolExec?.call.function.name).toBe("ask_user_question");
    expect(toolMsg?.toolExec?.call.function.arguments).toBe(ASK_CALL.function.arguments);
    expect(toolMsg?.toolExec?.response.content).toBe(JSON.stringify({ selected: ["A"] }));
  });

  it("multiple tool calls interleave in call order", () => {
    const messages: SessionMessage[] = [
      { role: "user", content: "go" },
      {
        role: "assistant",
        content: "checking…",
        tool_calls: [
          { ...CALL, id: "c1", function: { name: "grep", arguments: "{}" } },
          { ...CALL, id: "c2", function: { name: "file_read", arguments: "{}" } },
        ],
      },
      {
        role: "tool",
        tool_call_id: "c1",
        content: JSON.stringify({ success: true, content: "hit" }),
      },
      {
        role: "tool",
        tool_call_id: "c2",
        content: JSON.stringify({ success: true, content: "body" }),
      },
    ];
    const out = sessionMessagesToDisplay(messages);
    const tools = out.filter((m) => m.role === "tool");
    expect(tools.map((t) => t.toolExec?.call.function.name)).toEqual(["grep", "file_read"]);
    expect(tools.map((t) => t.toolExec?.response.content)).toEqual(["hit", "body"]);
  });

  it("structured tool errors from old daemon builds flatten to strings", () => {
    // Older builds persisted Rust ToolError objects ({code, message}) in the
    // error field; rendering those raw crashes React (objects are not valid
    // as a React child), so they must load as readable text.
    const messages: SessionMessage[] = [
      { role: "user", content: "make a task" },
      {
        role: "assistant",
        content: "creating…",
        tool_calls: [{ ...CALL, function: { name: "task_create", arguments: "{}" } }],
      },
      {
        role: "tool",
        tool_call_id: "c1",
        content: JSON.stringify({
          success: false,
          error: { code: "missing_description", message: "description is required" },
        }),
      },
    ];
    const out = sessionMessagesToDisplay(messages);
    const tool = out.find((m) => m.role === "tool")!;
    expect(tool.toolExec?.response.error).toBe("description is required (missing_description)");
  });

  it("background_task_results user messages become receipt cards, not raw JSON", () => {
    const receipt = JSON.stringify({
      type: "background_task_results",
      results: [
        {
          task_id: "bg_1",
          session_id: "s1",
          result_type: "command",
          command: "sleep 5",
          stdout: "done",
          stderr: "",
          exit_code: 0,
          success: true,
        },
      ],
    });
    const out = sessionMessagesToDisplay([
      { role: "user", content: "run it in the background" },
      { role: "user", content: receipt },
      { role: "assistant", content: "task launched" },
    ]);
    const receiptMsg = out.find((m) => m.backgroundReceipt);
    expect(receiptMsg).toBeDefined();
    // The raw JSON never lands in a renderable content field.
    expect(receiptMsg!.content).toBe("");
    expect(receiptMsg!.backgroundReceipt!.results).toHaveLength(1);
    expect(receiptMsg!.backgroundReceipt!.results[0].task_id).toBe("bg_1");
    expect(receiptMsg!.backgroundReceipt!.results[0].exit_code).toBe(0);
    // Other user messages are untouched.
    const plain = out.filter((m) => m.role === "user" && !m.backgroundReceipt);
    expect(plain.map((m) => m.content)).toEqual(["run it in the background"]);
  });

  it("duplicate task_id receipts are deduped across deliveries", () => {
    const batch = (taskIds: string[]) =>
      JSON.stringify({
        type: "background_task_results",
        results: taskIds.map((task_id) => ({
          task_id,
          command: "echo hi",
          exit_code: 0,
          success: true,
        })),
      });
    // Requeue/re-delivery: bg_1 appears in both batches, bg_2 only in the first.
    const out = sessionMessagesToDisplay([
      { role: "user", content: batch(["bg_1", "bg_2"]) },
      { role: "user", content: batch(["bg_1"]) },
      // A later batch with a fresh task still renders.
      { role: "user", content: batch(["bg_3"]) },
    ]);
    const receipts = out.filter((m) => m.backgroundReceipt);
    expect(receipts).toHaveLength(2);
    expect(receipts[0].backgroundReceipt!.results.map((r) => r.task_id)).toEqual(["bg_1", "bg_2"]);
    expect(receipts[1].backgroundReceipt!.results.map((r) => r.task_id)).toEqual(["bg_3"]);
  });

  it("malformed background payloads fall back to plain user text", () => {
    // Right type, wrong body: must not crash and must not be eaten — the
    // user sees the raw text (better than losing the message entirely).
    const out = sessionMessagesToDisplay([
      { role: "user", content: '{"type":"background_task_results"}' },
    ]);
    expect(out).toHaveLength(1);
    expect(out[0].backgroundReceipt).toBeUndefined();
    expect(out[0].content).toBe('{"type":"background_task_results"}');
  });

  it("system-reminder injections become collapsed runtime notices", () => {
    const out = sessionMessagesToDisplay([
      {
        role: "user",
        content:
          "<system-reminder>\nYour previous tool call(s) had malformed JSON arguments.\n</system-reminder>",
      },
      { role: "assistant", content: "fixed" },
    ]);
    expect(out).toHaveLength(2);
    const notice = out[0];
    expect(notice.runtimeNotice).toBeDefined();
    expect(notice.runtimeNotice!.kind).toBe("guidance");
    // The injected body never renders as a user bubble.
    expect(notice.content).toBe("");
  });

  it("steered / child-results / auto-continue injections are all noticed", () => {
    const out = sessionMessagesToDisplay([
      { role: "user", content: "<steered-user-message>\nnow do X\n</steered-user-message>" },
      { role: "user", content: "<child-results>\n[…]\n</child-results>" },
      {
        role: "user",
        content:
          "Your previous response was cut off at the output token limit. Continue exactly where it stopped: do not repeat or rephrase text you already produced, do not re-plan, and output only the remaining part of the answer.",
      },
      {
        role: "user",
        content:
          "Conversation history was just compacted. Continue the current task using the summary above.",
      },
    ]);
    const kinds = out.map((m) => m.runtimeNotice?.kind);
    expect(kinds).toEqual(["steered", "child-results", "continuation", "continuation"]);
  });

  it("ordinary user text is never mistaken for an injection", () => {
    const out = sessionMessagesToDisplay([
      { role: "user", content: "please write <system-reminder> in a doc" },
    ]);
    expect(out[0].runtimeNotice).toBeUndefined();
    expect(out[0].content).toBe("please write <system-reminder> in a doc");
  });

  it("reminder-prepended user messages keep the user text visible", () => {
    // daemon run_loop.rs prepends the per-turn <system-reminder> to the real
    // user message before persisting (build_user_turn_reminder seam). The
    // reminder folds into a notice; the user's own text stays a bubble.
    const out = sessionMessagesToDisplay([
      {
        role: "user",
        content: "<system-reminder>\nsome hook injection\n</system-reminder>\n\nRun the build",
      },
    ]);
    expect(out).toHaveLength(1);
    expect(out[0].runtimeNotice?.kind).toBe("guidance");
    expect(out[0].content).toBe("Run the build");
  });
});
