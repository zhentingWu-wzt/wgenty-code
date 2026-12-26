import { describe, expect, it } from "vitest";
import {
  createSessionStore,
  isBackgroundTaskLive,
  taskLabel,
  tasksFromReceipts,
} from "./sessionStore";
import type { BackgroundTaskResultEntry, DisplayMessage } from "./sessionStore";

/** Wait one animation frame (rAF fallback: a macrotask). */
const nextFrame = () =>
  new Promise<void>((resolve) => {
    if (typeof requestAnimationFrame === "function") {
      requestAnimationFrame(() => resolve());
    } else {
      setTimeout(() => resolve(), 0);
    }
  });

describe("createSessionStore", () => {
  it("two instances are fully isolated", () => {
    const a = createSessionStore();
    const b = createSessionStore();
    a.getState().pushUserMessage("hello a");
    expect(a.getState().messages).toHaveLength(1);
    expect(b.getState().messages).toHaveLength(0);
  });

  it("abort registration is per-instance (stopRunning only aborts its own)", () => {
    const a = createSessionStore();
    const b = createSessionStore();
    const ctrlA = new AbortController();
    const ctrlB = new AbortController();
    a.getState().registerAbort(ctrlA);
    b.getState().registerAbort(ctrlB);
    a.getState().stopRunning();
    expect(ctrlA.signal.aborted).toBe(true);
    expect(ctrlB.signal.aborted).toBe(false);
  });

  it("streaming round: begin → append → finalize", () => {
    const s = createSessionStore();
    const id = s.getState().beginAssistantRound(0);
    s.getState().appendAssistant(id, { type: "contentDelta", text: "hi" });
    s.getState().finalizeAssistant(id);
    const msg = s.getState().messages.find((m) => m.id === id)!;
    expect(msg.content).toBe("hi");
    expect(msg.streaming).toBe(false);
  });

  it("appendAssistant batches deltas per frame; finalizeAssistant flushes synchronously", async () => {
    const s = createSessionStore();
    const id = s.getState().beginAssistantRound(1);
    s.getState().appendAssistant(id, { type: "reasoningDelta", text: "think " });
    s.getState().appendAssistant(id, { type: "contentDelta", text: "Hel" });
    s.getState().appendAssistant(id, { type: "contentDelta", text: "lo" });
    // Not committed yet — no animation frame has passed.
    expect(s.getState().messages.find((m) => m.id === id)!.content).toBe("");
    await nextFrame();
    const streamed = s.getState().messages.find((m) => m.id === id)!;
    expect(streamed.content).toBe("Hello");
    expect(streamed.reasoning).toBe("think ");
    // Finalize flushes synchronously — no frame needed for the tail.
    s.getState().appendAssistant(id, { type: "contentDelta", text: "!" });
    s.getState().finalizeAssistant(id);
    expect(s.getState().messages.find((m) => m.id === id)!.content).toBe("Hello!");
  });

  it("clear discards uncommitted deltas", async () => {
    const s = createSessionStore();
    const id = s.getState().beginAssistantRound(1);
    s.getState().appendAssistant(id, { type: "contentDelta", text: "doomed" });
    s.getState().clear();
    await nextFrame();
    await nextFrame();
    expect(s.getState().messages).toHaveLength(0);
  });

  it("applyShellOutput block-creation flushes pending stream deltas BEFORE set (F1: flush result must not be rolled back)", () => {
    const s = createSessionStore();
    const id = s.getState().beginAssistantRound(0);
    // Uncommitted streaming delta sits in the batch buffer.
    s.getState().appendAssistant(id, { type: "contentDelta", text: "streamed" });
    expect(s.getState().messages.find((m) => m.id === id)!.content).toBe("");
    // First `shell_output` event for a new generation arrives now — the
    // flush-then-set inside the block-creation branch must keep the flushed
    // assistant text AND append the shell anchor after it.
    s.getState().applyShellOutput({
      generation: 1,
      command: "ls",
      chunk: "",
      exit_code: null,
      cancelled: false,
      cwd_reset: null,
    });
    const msgs = s.getState().messages;
    expect(msgs.find((m) => m.id === id)!.content).toBe("streamed");
    const anchor = msgs[msgs.length - 1];
    expect(anchor.shell?.generation).toBe(1);
    expect(msgs.indexOf(anchor)).toBeGreaterThan(msgs.indexOf(msgs.find((m) => m.id === id)!));
  });

  it("setAgentPhase skips identical values (per-delta callers)", () => {
    const s = createSessionStore();
    s.getState().setAgentPhase({ phase: "streaming" });
    const first = s.getState().agentPhase;
    s.getState().setAgentPhase({ phase: "streaming" });
    expect(s.getState().agentPhase).toBe(first); // same reference — set was skipped
    s.getState().setAgentPhase({ phase: "executing", toolName: "grep" });
    expect(s.getState().agentPhase).toEqual({ phase: "executing", toolName: "grep" });
  });

  it("timeline tool entries: pushToolStart inserts a running placeholder, completeTool fills it", () => {
    const s = createSessionStore();
    const id = s.getState().pushToolStart("file_read", { path: "/a" });
    const running = s.getState().messages.find((m) => m.id === id)!;
    expect(running.role).toBe("tool");
    expect(running.streaming).toBe(true);
    expect(running.toolName).toBe("file_read");
    expect(running.toolArgs).toEqual({ path: "/a" });

    s.getState().completeTool(id, {
      call: { id: "c1", type: "function", function: { name: "file_read", arguments: "{}" } },
      response: { success: true, content: "ok" },
    });
    const done = s.getState().messages.find((m) => m.id === id)!;
    expect(done.streaming).toBe(false);
    expect(done.toolExec?.response.content).toBe("ok");
  });

  it("setSessionUsage ignores stale snapshots with fewer calls", () => {
    const s = createSessionStore();
    const base = {
      calls: 0,
      input_tokens: 0,
      uncached_input_tokens: 0,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      output_tokens: 0,
      total_tokens: 0,
      cost_usd: 0,
      unknown_cost_calls: 0,
    };
    const newer = { ...base, calls: 3, total_tokens: 30 };
    const older = { ...base, calls: 2, total_tokens: 20 };

    s.getState().setSessionUsage(newer);
    s.getState().setSessionUsage(older);
    expect(s.getState().sessionUsage?.calls).toBe(3);

    // A genuinely newer snapshot still lands.
    s.getState().setSessionUsage({ ...base, calls: 4, total_tokens: 40 });
    expect(s.getState().sessionUsage?.calls).toBe(4);
  });

  it("setTurnContext does not roll cumulative session usage backwards", () => {
    const s = createSessionStore();
    const base = {
      calls: 0,
      input_tokens: 0,
      uncached_input_tokens: 0,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      output_tokens: 0,
      total_tokens: 0,
      cost_usd: 0,
      unknown_cost_calls: 0,
    };
    const turnContext = (usage: typeof base) => ({
      layers: [],
      recalled_memories: [],
      new_messages: [],
      reminder: null,
      usage: {
        prompt_tokens: 10,
        completion_tokens: 5,
        total_tokens: 15,
        session_usage: usage,
      },
    });

    s.getState().setSessionUsage({ ...base, calls: 3, total_tokens: 30 });
    s.getState().setTurnContext(turnContext({ ...base, calls: 2, total_tokens: 20 }));
    expect(s.getState().sessionUsage?.calls).toBe(3);

    s.getState().setTurnContext(turnContext({ ...base, calls: 4, total_tokens: 40 }));
    expect(s.getState().sessionUsage?.calls).toBe(4);
  });

  // ── Background task tracking ─────────────────────────────────────────────

  it("background tool: pushToolStart opens a `starting` placeholder bound to the card", () => {
    const s = createSessionStore();
    const msgId = s.getState().pushToolStart("background", { command: "sleep 1" });
    expect(s.getState().backgroundTasks).toHaveLength(1);
    const t = s.getState().backgroundTasks[0];
    expect(t.status).toBe("starting");
    expect(t.task_id).toBe("");
    expect(t.command).toBe("sleep 1");
    expect(t.msgId).toBe(msgId);
  });

  it("non-background tools never open a background task", () => {
    const s = createSessionStore();
    s.getState().pushToolStart("start_shell_session", { command: "ls" });
    expect(s.getState().backgroundTasks).toHaveLength(0);
  });

  it("bindBackgroundTask attaches the daemon task_id to the placeholder and flips it to running", () => {
    const s = createSessionStore();
    const msgId = s.getState().pushToolStart("background", { command: "sleep 1" });
    s.getState().bindBackgroundTask("bg_7", { command: "sleep 1", msgId });
    const tasks = s.getState().backgroundTasks;
    expect(tasks).toHaveLength(1);
    expect(tasks[0]).toMatchObject({ task_id: "bg_7", status: "running", msgId });
  });

  it("bindBackgroundTask is idempotent (replayed tool_result does not duplicate)", () => {
    const s = createSessionStore();
    s.getState().pushToolStart("background", { command: "a" });
    s.getState().bindBackgroundTask("bg_1", { command: "a" });
    s.getState().bindBackgroundTask("bg_1", { command: "a" });
    expect(s.getState().backgroundTasks).toHaveLength(1);
  });

  it("bindBackgroundTask with no placeholder appends a fresh running task", () => {
    const s = createSessionStore();
    s.getState().bindBackgroundTask("bg_9", { command: "echo hi" });
    expect(s.getState().backgroundTasks[0]).toMatchObject({
      task_id: "bg_9",
      status: "running",
      command: "echo hi",
    });
  });

  it("dropBackgroundTaskPlaceholder removes only the unbound placeholder for that card", () => {
    const s = createSessionStore();
    const failed = s.getState().pushToolStart("background", { command: "bad" });
    const ok = s.getState().pushToolStart("background", { command: "good" });
    s.getState().bindBackgroundTask("bg_1", { command: "good", msgId: ok });
    s.getState().dropBackgroundTaskPlaceholder(failed);
    // A second call for the already-bound card is a no-op.
    s.getState().dropBackgroundTaskPlaceholder(ok);
    expect(s.getState().backgroundTasks.map((t) => t.task_id)).toEqual(["bg_1"]);
  });

  it("completeBackgroundTask fills exit/duration and keeps the observed start + card link", () => {
    const s = createSessionStore();
    const msgId = s.getState().pushToolStart("background", { command: "sleep 1" });
    s.getState().bindBackgroundTask("bg_1", { command: "sleep 1", msgId });
    const startedAt = s.getState().backgroundTasks[0].startedAt;
    const result: BackgroundTaskResultEntry = {
      task_id: "bg_1",
      command: "sleep 1",
      exit_code: 0,
      success: true,
      stdout: "ok",
      duration_ms: 1010,
    };
    s.getState().completeBackgroundTask(result, "receipt-1");
    const t = s.getState().backgroundTasks[0];
    expect(t.status).toBe("completed");
    expect(t.exit_code).toBe(0);
    expect(t.success).toBe(true);
    expect(t.stdout).toBe("ok");
    expect(t.durationMs).toBe(1010);
    expect(t.startedAt).toBe(startedAt); // live start wins over backdating
    expect(t.msgId).toBe(msgId);
    expect(t.receiptMsgId).toBe("receipt-1");
  });

  it("completeBackgroundTask for an unknown task appends it as completed (backdated)", () => {
    const s = createSessionStore();
    const before = Date.now();
    s.getState().completeBackgroundTask({
      task_id: "bg_x",
      command: "true",
      exit_code: 0,
      success: true,
      duration_ms: 5000,
    });
    const t = s.getState().backgroundTasks[0];
    expect(t.status).toBe("completed");
    expect(t.startedAt).toBeLessThanOrEqual(before);
    expect(t.startedAt).toBeGreaterThanOrEqual(before - 5000);
  });

  it("cancelBackgroundTaskLocally flips only the live target and freezes its elapsed", () => {
    const s = createSessionStore();
    s.getState().bindBackgroundTask("bg_1", { command: "sleep 30" });
    s.getState().bindBackgroundTask("bg_2", { command: "sleep 30" });
    s.getState().cancelBackgroundTaskLocally("bg_1");

    const [a, b] = s.getState().backgroundTasks;
    expect(a.status).toBe("cancelled");
    expect(a.durationMs).toBeGreaterThanOrEqual(0);
    expect(a.durationMs).toBeLessThanOrEqual(Date.now() - a.startedAt + 5);
    expect(b.status).toBe("running");
    expect(isBackgroundTaskLive(a)).toBe(false);
    expect(isBackgroundTaskLive(b)).toBe(true);

    // Terminal rows are never re-cancelled and unknown ids are a no-op.
    s.getState().cancelBackgroundTaskLocally("bg_1");
    s.getState().cancelBackgroundTaskLocally("bg_nope");
    expect(s.getState().backgroundTasks[0].status).toBe("cancelled");
    expect(s.getState().backgroundTasks).toHaveLength(2);
  });

  it("a late completion for a cancelled task still lands (the daemon won the race)", () => {
    const s = createSessionStore();
    s.getState().bindBackgroundTask("bg_1", { command: "sleep 1" });
    s.getState().cancelBackgroundTaskLocally("bg_1");
    // The cancel request raced a natural completion whose result was already
    // in flight: the real result must win over the local cancel.
    s.getState().completeBackgroundTask({
      task_id: "bg_1",
      command: "sleep 1",
      exit_code: 0,
      success: true,
      duration_ms: 1000,
    });
    expect(s.getState().backgroundTasks[0].status).toBe("completed");
  });

  // ── name plumbing ─────────────────────────────────────────────────────────

  it("pushToolStart captures the model-given name alongside the command", () => {
    const s = createSessionStore();
    s.getState().pushToolStart("background", { command: "cargo test", name: "run unit tests" });
    const t = s.getState().backgroundTasks[0];
    expect(t.name).toBe("run unit tests");
    expect(taskLabel(t)).toBe("run unit tests");
  });

  it("bindBackgroundTask keeps the tool_start name and fills it when absent", () => {
    const s = createSessionStore();
    s.getState().pushToolStart("background", { command: "cargo test", name: "from start" });
    s.getState().bindBackgroundTask("bg_1", { command: "cargo test", name: "from bind" });
    expect(s.getState().backgroundTasks[0].name).toBe("from start");

    // Placeholder with no name (older daemon) → bind's name fills in.
    s.getState().pushToolStart("background", { command: "npm test" });
    s.getState().bindBackgroundTask("bg_2", { command: "npm test", name: "web tests" });
    expect(s.getState().backgroundTasks[1].name).toBe("web tests");
  });

  it("bindBackgroundTask normalizes a blank name to null", () => {
    const s = createSessionStore();
    s.getState().bindBackgroundTask("bg_1", { command: "ls", name: "   " });
    expect(s.getState().backgroundTasks[0].name).toBeNull();
  });

  it("completeBackgroundTask takes the receipt's name, else keeps the tracked one", () => {
    const s = createSessionStore();
    s.getState().bindBackgroundTask("bg_1", { command: "cargo test", name: "seen at start" });
    // Receipt without a name (older daemon) → keep what we saw at start.
    s.getState().completeBackgroundTask({ task_id: "bg_1", command: "cargo test", exit_code: 0 });
    expect(s.getState().backgroundTasks[0].name).toBe("seen at start");

    // Receipt with a name → authoritative (that's what the daemon persisted).
    s.getState().completeBackgroundTask({
      task_id: "bg_2",
      command: "npm test",
      name: "from receipt",
      exit_code: 0,
    });
    expect(s.getState().backgroundTasks[1].name).toBe("from receipt");
  });

  it("a placeholder with no name survives until bind derives one from the command", () => {
    const s = createSessionStore();
    s.getState().pushToolStart("background", { command: "cargo build --release" });
    expect(taskLabel(s.getState().backgroundTasks[0])).toBe("cargo build");
    s.getState().bindBackgroundTask("bg_9", { command: "cargo build --release" });
    const t = s.getState().backgroundTasks[0];
    expect(t.task_id).toBe("bg_9");
    expect(t.name).toBeNull();
    expect(taskLabel(t)).toBe("cargo build");
  });

  it("pushLoadedMessage completes tracked tasks from the receipt and appends unknown ones", () => {
    const s = createSessionStore();
    const msgId = s.getState().pushToolStart("background", { command: "true" });
    s.getState().bindBackgroundTask("bg_1", { command: "true", msgId });
    const startedAt = s.getState().backgroundTasks[0].startedAt;
    const receipt: DisplayMessage = {
      id: "r1",
      role: "user",
      content: "",
      backgroundReceipt: {
        messageId: "r1",
        results: [
          { task_id: "bg_1", command: "true", exit_code: 0, success: true, duration_ms: 20 },
          { task_id: "bg_2", command: "false", exit_code: 1, success: false, duration_ms: 30 },
        ],
      },
    };
    s.getState().pushLoadedMessage(receipt);
    const tasks = s.getState().backgroundTasks;
    expect(tasks).toHaveLength(2);
    // A receipt IS the completion record: the live-tracked bg_1 flips to
    // completed while keeping its observed start and card link.
    expect(tasks.find((t) => t.task_id === "bg_1")).toMatchObject({
      status: "completed",
      startedAt,
      msgId,
      exit_code: 0,
      receiptMsgId: "r1",
    });
    // Unknown bg_2 is appended as completed.
    expect(tasks.find((t) => t.task_id === "bg_2")).toMatchObject({
      status: "completed",
      exit_code: 1,
      success: false,
    });
  });

  it("replaceMessages rebuilds the task list from the receipts it contains", () => {
    const s = createSessionStore();
    s.getState().bindBackgroundTask("bg_stale", { command: "old" });
    const messages: DisplayMessage[] = [
      { id: "a", role: "user", content: "hi" },
      {
        id: "r",
        role: "user",
        content: "",
        backgroundReceipt: {
          messageId: "r",
          results: [{ task_id: "bg_3", command: "true", exit_code: 0, success: true }],
        },
      },
    ];
    s.getState().replaceMessages(messages);
    const ids = s.getState().backgroundTasks.map((t) => t.task_id);
    expect(ids).toEqual(["bg_3"]); // stale live entry dropped
  });

  it("clear drops background tasks", () => {
    const s = createSessionStore();
    s.getState().bindBackgroundTask("bg_1", { command: "x" });
    s.getState().clear();
    expect(s.getState().backgroundTasks).toHaveLength(0);
  });
});

describe("tasksFromReceipts", () => {
  it("dedupes repeated task ids across batches and keeps receipt message ids", () => {
    const messages: DisplayMessage[] = [
      {
        id: "r1",
        role: "user",
        content: "",
        backgroundReceipt: {
          messageId: "r1",
          results: [{ task_id: "bg_1", command: "a", exit_code: 0, success: true }],
        },
      },
      {
        id: "r2",
        role: "user",
        content: "",
        backgroundReceipt: {
          messageId: "r2",
          results: [
            { task_id: "bg_1", command: "a", exit_code: 0, success: true }, // duplicate
            { task_id: "bg_2", command: "b", exit_code: 1, success: false, duration_ms: 7 },
          ],
        },
      },
    ];
    const tasks = tasksFromReceipts(messages);
    expect(tasks.map((t) => t.task_id)).toEqual(["bg_1", "bg_2"]);
    expect(tasks[0].receiptMsgId).toBe("r1");
    expect(tasks[1].receiptMsgId).toBe("r2");
    expect(tasks[1].durationMs).toBe(7);
    expect(tasks.every((t) => t.status === "completed")).toBe(true);
  });
});
