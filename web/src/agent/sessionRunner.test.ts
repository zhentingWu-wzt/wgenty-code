import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useSessionManager } from "../state/sessionManager";
import {
  applyShellOutput,
  awaitTurnOverWs,
  compactSessionTurn,
  ensureDaemonSessionId,
  isTerminalEvent,
  mapSessionEvent,
  runSessionTurn,
  stopSessionShellCommands,
  stopSessionTurn,
} from "./sessionRunner";
import { createSessionStore } from "../state/sessionStore";
import type { DaemonClient } from "../api/client";
import type { SessionEvent, ShellOutputData } from "../api/types";

// ── Fake ws push channel ─────────────────────────────────────────────────────
// sessionRunner consumes the wsChannel singleton; tests swap it for a local
// dispatcher whose handlers register synchronously (like the real channel's
// subscribeSession), so delivering events from inside the POST /run mock is
// deterministic — the subscribe always happened first (the fast-turn race).

const wsTest = vi.hoisted(() => {
  const state = {
    sessionHandlers: new Map<string, Set<(ev: never) => void>>(),
    status: "open" as "idle" | "connecting" | "open" | "backoff",
    sent: [] as Array<{ op: string; session_id: string; after?: number }>,
  };
  return state;
});

vi.mock("../api/wsChannel", () => ({
  wsChannel: {
    connect: () => {},
    status: () => wsTest.status,
    subscribeTrace: () => () => {},
    subscribeGlobal: () => () => {},
    subscribeSession: (
      sessionId: string,
      handler: (ev: never) => void,
      opts?: { after?: number },
    ) => {
      let set = wsTest.sessionHandlers.get(sessionId);
      if (!set) {
        set = new Set();
        wsTest.sessionHandlers.set(sessionId, set);
      }
      set.add(handler);
      wsTest.sent.push({ op: "subscribe", session_id: sessionId, after: opts?.after });
      return {
        unsubscribe: () => {
          set?.delete(handler);
          wsTest.sent.push({ op: "unsubscribe", session_id: sessionId });
        },
      };
    },
    onReconnected: () => () => {},
  },
}));

/** Deliver a session event to every registered subscriber (server → client). */
function serverSend(sessionId: string, ev: SessionEvent): void {
  for (const h of wsTest.sessionHandlers.get(sessionId) ?? []) h(ev as never);
}

/** Minimal fake client: only the methods runSessionTurn touches. Events are
 *  pushed onto the ws channel when POST /run resolves (subscribe-first order
 *  guaranteed — see awaitTurnOverWs). */
function fakeClient(opts: {
  runId?: string;
  events?: SessionEvent[];
  runRejects?: Error;
}): Pick<DaemonClient, "runSession" | "cancelRun" | "createSession"> {
  const sessionId = "daemon-s1";
  return {
    createSession: vi.fn().mockResolvedValue({ id: sessionId, name: "s1" }) as never,
    runSession: opts.runRejects
      ? (vi.fn().mockRejectedValue(opts.runRejects) as never)
      : (vi.fn().mockImplementation(async () => {
          // Deliver after the subscribe: these events reach the awaiter
          // (buffered until the run id arrives, exactly like the wire).
          for (const ev of opts.events ?? []) serverSend(sessionId, ev);
          return { run_id: opts.runId ?? "r1", session_id: sessionId };
        }) as never),
    cancelRun: vi.fn().mockResolvedValue(undefined) as never,
  };
}

function reset() {
  useSessionManager.setState({
    entries: {},
    order: [],
    activeId: null,
    connection: "unknown",
  });
  wsTest.sessionHandlers.clear();
  wsTest.status = "open";
  wsTest.sent = [];
}

function makeEvent(
  seq: number,
  kind: SessionEvent["kind"],
  data: Record<string, unknown>,
): SessionEvent {
  return { seq, session_id: "daemon-s1", run_id: "r1", kind, data };
}

describe("runSessionTurn (server-side observer)", () => {
  beforeEach(() => {
    reset();
    vi.clearAllMocks();
  });

  it("POSTs /run, streams content_delta into the store, then goes idle", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "Hello" }),
        makeEvent(2, "content_delta", { text: ", world" }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "hi");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.messages.some((m) => m.content === "Hello, world")).toBe(true);
    expect(store.isRunning).toBe(false);
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
    expect(client.runSession).toHaveBeenCalledWith("daemon-s1", "hi", expect.any(AbortSignal));
  });

  it("derives the TUI-aligned agentPhase from the event stream", async () => {
    // Phase transitions mirror src/tui/components/status.rs: thinking on
    // send → streaming on first delta → preparing_tools at a tool_calls
    // round boundary → executing{tool} at tool_start → thinking after
    // tool_result → cleared when the turn settles. Tracked via a store
    // subscription (pre-runId events are buffered by the awaiter, so the
    // transitions only surface when they are replayed).
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "plan" }),
        makeEvent(2, "turn_done", { finish_reason: "tool_calls" }),
        makeEvent(3, "tool_start", { name: "file_read", args: {} }),
        makeEvent(4, "tool_result", { name: "file_read", args: {}, content: "ok" }),
        makeEvent(5, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    const seen: Array<string | null> = [];
    const unsub = useSessionManager.getState().entries[id].store.subscribe((s, prev) => {
      const phase = s.agentPhase?.phase ?? null;
      if (phase !== (prev.agentPhase?.phase ?? null)) seen.push(phase);
    });
    await runSessionTurn(client as unknown as DaemonClient, id, "go");
    unsub();

    expect(seen).toEqual([
      "thinking",
      "streaming",
      "preparing_tools",
      "executing",
      "thinking",
      null,
    ]);
    // Turn settled: timer cleared alongside the phase.
    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.agentPhase).toBeNull();
    expect(store.turnStartedAt).toBeNull();
  });

  it("daemon phase_changed events are authoritative (connecting/compacting)", async () => {
    // v2 status contract: phases thin clients cannot derive arrive as
    // `phase_changed` SessionEvents; the local derivation keeps serving the
    // rest. A retrying connect and a mid-turn compaction must surface, with
    // the retry position riding along.
    const client = fakeClient({
      events: [
        makeEvent(1, "phase_changed", { phase: "connecting", attempt: 2, max_retries: 3 }),
        makeEvent(2, "content_delta", { text: "hi" }),
        makeEvent(3, "phase_changed", { phase: "compacting" }),
        makeEvent(4, "phase_changed", { phase: "thinking" }),
        makeEvent(5, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    const transitions: Array<string | null> = [];
    let connectingInfo: unknown = null;
    const unsub = useSessionManager.getState().entries[id].store.subscribe((s, prev) => {
      const phase = s.agentPhase?.phase ?? null;
      if (phase !== (prev.agentPhase?.phase ?? null)) {
        transitions.push(phase);
        if (phase === "connecting") connectingInfo = s.agentPhase;
      }
    });
    await runSessionTurn(client as unknown as DaemonClient, id, "go");
    unsub();

    expect(transitions).toEqual([
      "thinking",
      "connecting",
      "streaming",
      "compacting",
      "thinking",
      null,
    ]);
    expect(connectingInfo).toMatchObject({ phase: "connecting", attempt: 2, maxRetries: 3 });
  });

  it("auto-compaction success appends one inline compacted notice card", async () => {
    // Daemon-truth: after a mid-turn auto-compaction the loop emits
    // phase_changed thinking with `compacted: true` (+ summary_chars). The
    // observer surfaces a display-only notice card; nothing else in the
    // timeline changes.
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "working…" }),
        makeEvent(2, "phase_changed", { phase: "compacting" }),
        makeEvent(3, "phase_changed", {
          phase: "thinking",
          compacted: true,
          summary_chars: 900,
          compressed_len: 42,
        }),
        makeEvent(4, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "go");

    const messages = useSessionManager.getState().entries[id].store.getState().messages;
    const notices = messages.filter((m) => m.runtimeNotice);
    expect(notices).toHaveLength(1);
    expect(notices[0].runtimeNotice).toMatchObject({
      kind: "continuation",
      title: "上下文已压缩",
      body: "Summary ~900 chars · 42 messages summarized",
    });
  });

  it("plain phase_changed thinking (no compacted flag) adds no notice", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "hi" }),
        makeEvent(2, "phase_changed", { phase: "thinking" }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "go");

    const messages = useSessionManager.getState().entries[id].store.getState().messages;
    expect(messages.filter((m) => m.runtimeNotice)).toHaveLength(0);
  });

  it("surfaces turn_done finish_reason length as an inline truncation notice", async () => {
    // Reasoning models can burn the whole max_tokens budget on
    // reasoning_content: the provider answers finish_reason "length"
    // (Anthropic "max_tokens" is normalized to "length" daemon-side) and the
    // turn ENDS with no visible content. The observer must say so inline
    // instead of looking like the agent just stopped.
    const client = fakeClient({
      events: [
        makeEvent(1, "reasoning_delta", { text: "very long thinking…" }),
        makeEvent(2, "turn_done", { finish_reason: "length" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "go");

    const messages = useSessionManager.getState().entries[id].store.getState().messages;
    const notice = messages.find((m) => m.runtimeNotice?.title === "响应已截断");
    expect(notice?.runtimeNotice?.body).toContain("max_tokens");
    // The turn itself still settles normally (idle, not error).
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
  });

  it("tool_start + tool_result renders as a standalone tool entry", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "tool_start", { name: "file_read", args: { path: "/a" } }),
        makeEvent(2, "tool_result", { name: "file_read", args: { path: "/a" }, content: "ok" }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "read it");

    const store = useSessionManager.getState().entries[id].store.getState();
    const tool = store.messages.find((m) => m.role === "tool")!;
    expect(tool.toolExec?.call.function.name).toBe("file_read");
    expect(tool.toolExec?.response.content).toBe("ok");
  });

  it("ask_user_question tool_start/tool_result pair renders as a tool card with the question args", async () => {
    const args = { question: "选哪个？", options: [{ label: "A", description: "a" }] };
    const client = fakeClient({
      events: [
        makeEvent(1, "tool_start", { name: "ask_user_question", args }),
        makeEvent(2, "tool_result", {
          name: "ask_user_question",
          args,
          content: JSON.stringify({ selected: ["A"] }),
        }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "ask me");

    const store = useSessionManager.getState().entries[id].store.getState();
    const tool = store.messages.find((m) => m.role === "tool")!;
    expect(tool.toolExec?.call.function.name).toBe("ask_user_question");
    // Args survive the pendingTools pairing (feeds Task 6's card section).
    expect(tool.toolExec?.call.function.arguments).toBe(JSON.stringify(args));
    expect(tool.toolExec?.response.content).toBe(JSON.stringify({ selected: ["A"] }));
    // The running placeholder is resolved (not stuck streaming).
    expect(tool.streaming ?? false).toBe(false);
  });

  it("background tool_start/tool_result tracks a running task bound to the card", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "tool_start", { name: "background", args: { command: "sleep 30" } }),
        makeEvent(2, "tool_result", {
          name: "background",
          args: { command: "sleep 30" },
          content: JSON.stringify({
            success: true,
            task_id: "bg_42",
            message: "Background task 'bg_42' started.",
          }),
        }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "run it in the background");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.backgroundTasks).toHaveLength(1);
    const task = store.backgroundTasks[0];
    expect(task).toMatchObject({ task_id: "bg_42", status: "running", command: "sleep 30" });
    // The task is linked to the tool card in the timeline.
    const card = store.messages.find((m) => m.id === task.msgId);
    expect(card?.role).toBe("tool");
    expect(card?.toolName).toBe("background");
  });

  it("a failed background start (no task_id) leaves no tracked task", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "tool_start", { name: "background", args: { command: "rm -rf /" } }),
        makeEvent(2, "tool_result", {
          name: "background",
          args: { command: "rm -rf /" },
          content: JSON.stringify({ error: "command denied by policy" }),
        }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "nope");

    const store = useSessionManager.getState().entries[id].store.getState();
    // The unbound `starting` placeholder never became a real task; it must
    // not linger as a phantom entry in the panel.
    expect(store.backgroundTasks).toHaveLength(0);
  });

  it("turn_done with finish_reason tool_calls is a round boundary, not turn end", async () => {
    // Regression: the daemon used to alias every round's StreamDone to
    // turn_done, so the first tool-deciding round stopped the observer and
    // tool calls never rendered. The observer must keep going past it.
    const client = fakeClient({
      events: [
        makeEvent(1, "turn_done", { finish_reason: "tool_calls" }),
        makeEvent(2, "tool_start", { name: "file_read", args: { path: "/a" } }),
        makeEvent(3, "tool_result", { name: "file_read", args: { path: "/a" }, content: "ok" }),
        makeEvent(4, "content_delta", { text: "final answer" }),
        makeEvent(5, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "read it");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.messages.map((m) => m.role)).toEqual(["user", "tool", "assistant"]);
    const tool = store.messages.find((m) => m.role === "tool")!;
    expect(tool.toolExec?.call.function.name).toBe("file_read");
    expect(store.messages.find((m) => m.role === "assistant")?.content).toBe("final answer");
    expect(store.isRunning).toBe(false);
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
  });

  it("text-less tool rounds render as standalone entries between text bubbles", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "first" }),
        makeEvent(2, "turn_done", { finish_reason: "tool_calls" }),
        makeEvent(3, "tool_start", { name: "grep", args: { pattern: "x" } }),
        makeEvent(4, "tool_result", { name: "grep", args: { pattern: "x" }, content: "hit" }),
        makeEvent(5, "turn_done", { finish_reason: "tool_calls" }),
        makeEvent(6, "tool_start", { name: "file_read", args: { path: "/b" } }),
        makeEvent(7, "tool_result", { name: "file_read", args: { path: "/b" }, content: "body" }),
        makeEvent(8, "content_delta", { text: "done" }),
        makeEvent(9, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "go");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.messages.map((m) => m.role)).toEqual([
      "user",
      "assistant",
      "tool",
      "tool",
      "assistant",
    ]);
    const tools = store.messages.filter((m) => m.role === "tool");
    expect(tools.map((t) => t.toolExec?.call.function.name)).toEqual(["grep", "file_read"]);
    const assistants = store.messages.filter((m) => m.role === "assistant");
    expect(assistants[0].content).toBe("first");
    expect(assistants[1].content).toBe("done");
    expect(assistants[1].round).toBe(2);
  });

  it("tool entries interleave as separate messages in stream order", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "checking…" }),
        makeEvent(2, "turn_done", { finish_reason: "tool_calls" }),
        makeEvent(3, "tool_start", { name: "file_read", args: { path: "/a" } }),
        makeEvent(4, "tool_result", { name: "file_read", args: { path: "/a" }, content: "ok" }),
        makeEvent(5, "content_delta", { text: "final answer" }),
        makeEvent(6, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "read it");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.messages.map((m) => m.role)).toEqual(["user", "assistant", "tool", "assistant"]);
    const tool = store.messages.find((m) => m.role === "tool")!;
    expect(tool.streaming).toBe(false);
    expect(tool.toolExec?.call.function.name).toBe("file_read");
    expect(tool.toolExec?.response.content).toBe("ok");
  });

  it("turn_error marks the session error with the message", async () => {
    const client = fakeClient({
      events: [makeEvent(1, "turn_error", { message: "upstream rejected" })],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const entry = useSessionManager.getState().entries[id];
    expect(entry.status).toBe("error");
    expect(entry.store.getState().lastError?.kind).toBe("upstream");
    expect(entry.store.getState().lastError?.message).toContain("upstream rejected");
  });

  it("run_error_distinguishes_cancel_reason_without_changing_terminal_behavior", async () => {
    // 1. Pure helpers (no store side effects): a cancelled turn_error is
    //    still a daemon-declared terminal event, and mapSessionEvent surfaces
    //    the daemon's machine-readable reason — the automations watcher keys
    //    on data.reason (mirrored as stop_reason), never on message text.
    //    Ordinary failures carry no reason and must not throw.
    expect(
      isTerminalEvent(
        makeEvent(1, "turn_error", { message: "run cancelled", reason: "cancelled" }),
      ),
    ).toBe(true);
    const cancelled = mapSessionEvent(
      makeEvent(2, "turn_error", {
        message: "run cancelled",
        reason: "cancelled",
        stop_reason: "cancelled",
      }),
    );
    expect(cancelled).toMatchObject({
      message: "run cancelled",
      reason: "cancelled",
      terminal: true,
    });
    const ordinaryEvent = makeEvent(3, "turn_error", { message: "run failed: provider" });
    expect(() => mapSessionEvent(ordinaryEvent)).not.toThrow();
    expect(mapSessionEvent(ordinaryEvent)).toMatchObject({
      message: "run failed: provider",
      reason: null,
      terminal: true,
    });

    // 2. Behavioral regression through runSessionTurn (not just the pure
    //    helpers): a cancelled turn_error still lands in the error terminal
    //    state and releases the running gate — the additive reason/stop_reason
    //    fields change nothing client-side.
    const client = fakeClient({
      events: [
        makeEvent(4, "turn_error", {
          message: "run cancelled",
          reason: "cancelled",
          stop_reason: "cancelled",
        }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "stop me");

    const entry = useSessionManager.getState().entries[id];
    expect(entry.status).toBe("error");
    expect(entry.store.getState().lastError?.kind).toBe("upstream");
    expect(entry.store.getState().lastError?.message).toContain("run cancelled");
    expect(entry.store.getState().isRunning).toBe(false);
  });

  it("a recoverable stream error does not end the turn or block the answer", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "stream_error", { message: "upstream disconnected", terminal: false }),
        makeEvent(2, "phase_changed", { phase: "connecting", attempt: 2, max_retries: 3 }),
        makeEvent(3, "content_delta", { text: "recovered" }),
        makeEvent(4, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "retry");

    const entry = useSessionManager.getState().entries[id];
    expect(entry.status).toBe("idle");
    expect(entry.store.getState().isRunning).toBe(false);
    expect(entry.store.getState().lastError).toBeNull();
    expect(entry.store.getState().messages.some((m) => m.content === "recovered")).toBe(true);
  });

  it("a terminal run failure does not prevent observing the next user turn", async () => {
    const client = fakeClient({});
    vi.mocked(client.runSession).mockImplementationOnce(async () => {
      serverSend("daemon-s1", {
        ...makeEvent(1, "turn_error", { message: "upstream rejected" }),
        run_id: "failed-run",
      });
      return { run_id: "failed-run", session_id: "daemon-s1" };
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "first");

    expect(useSessionManager.getState().entries[id].store.getState().isRunning).toBe(false);

    vi.mocked(client.runSession).mockImplementationOnce(async () => {
      serverSend("daemon-s1", {
        ...makeEvent(2, "content_delta", { text: "second answer" }),
        run_id: "next-run",
      });
      serverSend("daemon-s1", {
        ...makeEvent(3, "turn_done", { finish_reason: "stop" }),
        run_id: "next-run",
      });
      return { run_id: "next-run", session_id: "daemon-s1" };
    });
    await runSessionTurn(client as unknown as DaemonClient, id, "second");

    const entry = useSessionManager.getState().entries[id];
    expect(entry.status).toBe("idle");
    expect(entry.store.getState().lastError).toBeNull();
    expect(entry.store.getState().messages.some((m) => m.content === "second answer")).toBe(true);
    expect(wsTest.sent.filter((s) => s.op === "subscribe")).toHaveLength(2);
  });

  it("reasoning_delta appends to the reasoning block", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "reasoning_delta", { text: "thinking..." }),
        makeEvent(2, "content_delta", { text: "answer" }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const assistant = useSessionManager
      .getState()
      .entries[id].store.getState()
      .messages.find((m) => m.role === "assistant");
    expect(assistant?.reasoning).toContain("thinking");
  });

  it("stopSessionTurn POSTs /cancel and unwinds the observer", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "partial" }),
        // No turn_done — the turn is still "running" when we cancel.
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    // Start the turn but don't await (it's still streaming).
    const p = runSessionTurn(client as unknown as DaemonClient, id, "x");
    // Give it a tick to subscribe and deliver the partial event.
    await new Promise((r) => setTimeout(r, 50));
    await stopSessionTurn(client as unknown as DaemonClient, id);
    await p;

    expect(client.cancelRun).toHaveBeenCalledWith("daemon-s1");
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
    // The ws subscription was released with the turn.
    expect(wsTest.sent.at(-1)).toEqual({ op: "unsubscribe", session_id: "daemon-s1" });
  });

  it("subscribes to the ws session stream BEFORE POST /run (no missed fast turns)", async () => {
    // Regression: subscribing after POST /run let a fast turn's whole event
    // batch (turn_done included) fire before the live-only stream attached —
    // the observer then waited forever ("sent a message, nothing happens").
    const order: string[] = [];
    const client = fakeClient({
      events: [makeEvent(1, "turn_done", { finish_reason: "stop" })],
    });
    (client.runSession as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      order.push("run");
      for (const ev of [makeEvent(1, "turn_done", { finish_reason: "stop" })]) {
        serverSend("daemon-s1", ev);
      }
      return { run_id: "r1", session_id: "daemon-s1" };
    });
    wsTest.sent.length = 0;
    const push = wsTest.sent.push.bind(wsTest.sent);
    wsTest.sent.push = (op) => {
      order.push(op.op);
      return push(op);
    };
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "hi");

    expect(order.slice(0, 2)).toEqual(["subscribe", "run"]);
  });

  it("stale events from an older run do not end our turn (reconnect filter)", async () => {
    // Successor of the SSE `after=<lastSeq>` resubscribe test: the channel
    // now owns cursor resume (covered in wsChannel.test); what must hold at
    // THIS layer is that a replayed/repeated event stream cannot smuggle in
    // a terminal event from another run id.
    const stale = { ...makeEvent(2, "turn_done", { finish_reason: "stop" }), run_id: "old-run" };
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "partial" }),
        stale,
        makeEvent(2, "content_delta", { text: " rest" }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.messages.some((m) => m.content === "partial rest")).toBe(true);
    expect(store.isRunning).toBe(false);
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
  });

  it("completes the turn even though the channel keeps delivering after terminal", async () => {
    // Successor of the "daemon never closes the stream" regression: the ws
    // channel stays open by design; the observer must resolve on turn_done,
    // not on connection end — trailing events are simply not consumed.
    const late = makeEvent(3, "content_delta", { text: "late" });
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "answer" }),
        makeEvent(2, "turn_done", { finish_reason: "stop" }),
        late,
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.messages.some((m) => m.content === "answer")).toBe(true);
    expect(store.messages.some((m) => m.content === "late")).toBe(false);
    expect(store.isRunning).toBe(false);
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
  });

  it("captures turn_context published after turn_done (grace window)", async () => {
    // The daemon publishes turn_context AFTER turn_done (final save first).
    // The observer must keep its subscription through a short grace window,
    // consume that snapshot, and settle early — not drop it by unsubscribing
    // on turn_done.
    const client = fakeClient({
      events: [
        makeEvent(1, "content_delta", { text: "answer" }),
        makeEvent(2, "turn_done", { finish_reason: "stop" }),
        makeEvent(3, "turn_context", {
          layers: [],
          recalled_memories: [],
          new_messages: [],
          reminder: null,
          usage: {
            prompt_tokens: 900,
            completion_tokens: 100,
            total_tokens: 1000,
            context_tokens: 900,
          },
        }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.turnContext?.usage.context_tokens).toBe(900);
    // The turn-end snapshot also syncs the live occupancy field.
    expect(store.contextTokens).toBe(900);
    expect(store.isRunning).toBe(false);
  });

  it("usage_update events set contextTokens live mid-turn", async () => {
    // Real-time context occupancy: each LLM call pushes usage_update; the
    // store must reflect it without waiting for the turn-end snapshot.
    const client = fakeClient({
      events: [
        makeEvent(1, "usage_update", { prompt_tokens: 4321 }),
        makeEvent(2, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.contextTokens).toBe(4321);
  });

  it("usage_update carries the cache hit; null clears the badge", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "usage_update", { prompt_tokens: 10000, cached_tokens: 8000 }),
        makeEvent(2, "usage_update", { prompt_tokens: 11000, cached_tokens: null }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.contextTokens).toBe(11000);
    expect(store.cachedTokens).toBeNull();

    // Missing field (older daemons) also collapses to null.
    const client2 = fakeClient({
      events: [
        makeEvent(1, "usage_update", { prompt_tokens: 5000, cached_tokens: 4000 }),
        makeEvent(2, "usage_update", { prompt_tokens: 5500 }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id2 = useSessionManager.getState().createLocalSession("s2");
    await runSessionTurn(client2 as unknown as DaemonClient, id2, "y");
    expect(useSessionManager.getState().entries[id2].store.getState().cachedTokens).toBeNull();
  });

  it("usage_update session_totals drive the weighted hit rate badge", async () => {
    // Totals are server-recomputed per call — the badge source of truth is
    // whatever the latest event carries, not client-side accumulation.
    const client = fakeClient({
      events: [
        makeEvent(1, "usage_update", {
          prompt_tokens: 10000,
          cached_tokens: 8000,
          session_totals: { prompt_tokens: 10000, cached_tokens: 8000, cache_write_tokens: 200 },
        }),
        makeEvent(2, "usage_update", {
          prompt_tokens: 11000,
          cached_tokens: 10500,
          session_totals: { prompt_tokens: 21000, cached_tokens: 18500, cache_write_tokens: 200 },
        }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s3");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.sessionCacheTotals).toEqual({
      prompt_tokens: 21000,
      cached_tokens: 18500,
      cache_write_tokens: 200,
    });
  });

  it("usage_update session_usage refreshes the current session summary live", async () => {
    const first = {
      calls: 1,
      input_tokens: 100,
      uncached_input_tokens: 100,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      output_tokens: 20,
      total_tokens: 120,
      cost_usd: 0.01,
      unknown_cost_calls: 0,
    };
    const second = { ...first, calls: 2, total_tokens: 240, cost_usd: null, unknown_cost_calls: 1 };
    const client = fakeClient({
      events: [
        makeEvent(1, "usage_update", { prompt_tokens: 100, session_usage: first }),
        makeEvent(2, "usage_update", { prompt_tokens: 200, session_usage: second }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s-usage");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");
    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.sessionUsage).toEqual(second);
    expect(store.sessionUsage?.cost_usd).toBeNull();
  });

  it("turn_context session_usage populates the session summary", async () => {
    const usage = {
      calls: 3,
      input_tokens: 300,
      uncached_input_tokens: 300,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      output_tokens: 30,
      total_tokens: 330,
      cost_usd: 0,
      unknown_cost_calls: 0,
    };
    const client = fakeClient({
      events: [
        makeEvent(1, "turn_done", { finish_reason: "stop" }),
        makeEvent(2, "turn_context", {
          layers: [],
          recalled_memories: [],
          new_messages: [],
          reminder: null,
          usage: {
            prompt_tokens: 300,
            completion_tokens: 30,
            total_tokens: 330,
            session_usage: usage,
          },
        }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s-usage-ctx");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");
    expect(useSessionManager.getState().entries[id].store.getState().sessionUsage).toEqual(usage);
  });

  it("turn_context session_cache_totals sync the totals after the turn", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "usage_update", {
          prompt_tokens: 5000,
          cached_tokens: 4000,
          session_totals: { prompt_tokens: 5000, cached_tokens: 4000, cache_write_tokens: 0 },
        }),
        makeEvent(2, "turn_context", {
          layers: [],
          recalled_memories: [],
          new_messages: [],
          reminder: null,
          usage: {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            context_tokens: 5000,
            cached_tokens: 4000,
            session_cache_totals: {
              prompt_tokens: 5000,
              cached_tokens: 4000,
              cache_write_tokens: 0,
            },
          },
        }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s4");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");

    const store = useSessionManager.getState().entries[id].store.getState();
    expect(store.sessionCacheTotals).not.toBeNull();
    expect(store.sessionCacheTotals!.cached_tokens).toBe(4000);
  });

  it("older daemons without session_totals leave the totals untouched", async () => {
    const client = fakeClient({
      events: [
        makeEvent(1, "usage_update", { prompt_tokens: 3000, cached_tokens: 2000 }),
        makeEvent(2, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s5");
    await runSessionTurn(client as unknown as DaemonClient, id, "x");
    expect(useSessionManager.getState().entries[id].store.getState().sessionCacheTotals).toBeNull();
  });
});

// ── compactSessionTurn (user-initiated /compact) ─────────────────────────────

describe("compactSessionTurn", () => {
  beforeEach(() => {
    reset();
    vi.clearAllMocks();
  });

  /** Fake client with compact/loadSession mocks (the other methods are
   *  unused by the compact runner). */
  function compactClient(opts: {
    compacted?: boolean;
    summaryChars?: number;
    contextTokens?: number | null;
    messages?: Array<{ role: string; content: string }>;
    compactRejects?: Error;
  }): Pick<DaemonClient, "compactSession" | "loadSession"> {
    return {
      compactSession: opts.compactRejects
        ? (vi.fn().mockRejectedValue(opts.compactRejects) as never)
        : (vi.fn().mockResolvedValue({
            run_id: "cr1",
            session_id: "daemon-s1",
            compacted: opts.compacted ?? true,
            summary_chars: opts.summaryChars ?? 120,
            context_tokens: opts.contextTokens ?? null,
          }) as never),
      loadSession: vi.fn().mockResolvedValue({
        id: "daemon-s1",
        messages: opts.messages ?? [{ role: "user", content: "summary of everything" }],
      }) as never,
    };
  }

  it("POSTs /compact, shows the compacting phase, and replaces messages from the daemon", async () => {
    const client = compactClient({
      compacted: true,
      summaryChars: 200,
      contextTokens: 12_345,
      messages: [{ role: "user", content: "Conversation history was just compacted…" }],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    entry.daemonId = "daemon-s1";
    entry.store.getState().pushUserMessage("old long message");
    entry.store.getState().setContextTokens(54_000);
    const phases: Array<string | null> = [];
    const unsub = entry.store.subscribe((s, prev) => {
      const phase = s.agentPhase?.phase ?? null;
      if (phase !== (prev.agentPhase?.phase ?? null)) phases.push(phase);
    });

    await compactSessionTurn(client as unknown as DaemonClient, id);
    unsub();

    expect(client.compactSession).toHaveBeenCalledWith("daemon-s1");
    expect(client.loadSession).toHaveBeenCalledWith("daemon-s1");
    expect(phases).toEqual(["compacting", null]);
    const store = entry.store.getState();
    expect(store.isRunning).toBe(false);
    // The local list is replaced with the daemon's stored history — the raw
    // transcript is authoritative (the compacted request view is metadata) —
    // followed by one display-only "context compacted" notice card.
    expect(store.messages.map((m) => m.content)).toEqual([
      "Conversation history was just compacted…",
      "",
    ]);
    expect(store.messages.at(-1)?.runtimeNotice).toMatchObject({
      kind: "continuation",
      title: "上下文已压缩",
    });
    // The response's estimate refreshes the StatusBar occupancy immediately,
    // without waiting for a live usage_update event.
    expect(store.contextTokens).toBe(12_345);
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
  });

  it("surfaces the daemon's no-op answer without touching the message list", async () => {
    const client = compactClient({ compacted: false });
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    entry.daemonId = "daemon-s1";
    entry.store.getState().pushUserMessage("kept");
    entry.store.getState().setContextTokens(54_000);

    await compactSessionTurn(client as unknown as DaemonClient, id);

    // Even a no-op compaction reloads from the daemon — display follows the
    // stored history either way — and appends one inline no-op notice.
    expect(entry.store.getState().messages.map((m) => m.content)).toEqual([
      "summary of everything",
      "",
    ]);
    expect(entry.store.getState().messages.at(-1)?.runtimeNotice).toMatchObject({
      title: "无需压缩",
    });
    // A no-op response carries no estimate and must not clobber the bar.
    expect(entry.store.getState().contextTokens).toBe(54_000);
    expect(entry.store.getState().lastError).toBeNull();
    expect(useSessionManager.getState().entries[id].status).toBe("idle");
  });

  it("records a transport error and returns to idle when POST /compact fails", async () => {
    const client = compactClient({ compactRejects: new Error("409 busy") });
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    entry.daemonId = "daemon-s1";
    entry.store.getState().pushUserMessage("kept");

    await compactSessionTurn(client as unknown as DaemonClient, id);

    const store = entry.store.getState();
    expect(store.lastError?.message).toContain("409 busy");
    // History untouched on failure.
    expect(store.messages.map((m) => m.content)).toEqual(["kept"]);
    expect(store.isRunning).toBe(false);
    // Error path marks the manager status so the failure stays visible.
    expect(useSessionManager.getState().entries[id].status).toBe("error");
  });

  it("a watchdog TimeoutError explains the daemon may still be compacting instead of a bare transport error", async () => {
    // `AbortSignal.timeout()` rejects with a DOMException named
    // "TimeoutError". The daemon keeps summarizing and holds the run claim
    // until its own deadline or a Stop, so the user must be told to wait or
    // press Stop — not shown "signal timed out" as if the request died.
    const timeout = new DOMException("signal timed out", "TimeoutError");
    const client = compactClient({ compactRejects: timeout as unknown as Error });
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    entry.daemonId = "daemon-s1";

    await compactSessionTurn(client as unknown as DaemonClient, id);

    const store = entry.store.getState();
    expect(store.lastError?.message).toContain("timed out");
    expect(store.lastError?.message).toContain("Stop");
    expect(store.lastError?.message).not.toContain("signal timed out");
    expect(store.lastError?.kind).toBe("upstream");
    expect(store.isRunning).toBe(false);
  });

  it("a daemon-side timeout reason is reported as an aborted compaction, not a benign no-op", async () => {
    // The daemon races the summarizer against a 240s deadline and answers
    // 200 with reason:"timeout" and history intact. That must not fall into
    // the "无需压缩" branch.
    const base = compactClient({ compacted: false });
    const client = {
      ...base,
      compactSession: vi.fn().mockResolvedValue({
        run_id: "cr1",
        session_id: "daemon-s1",
        compacted: false,
        summary_chars: 0,
        context_tokens: null,
        reason: "timeout",
      }) as never,
    } as Pick<DaemonClient, "compactSession" | "loadSession">;
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    entry.daemonId = "daemon-s1";

    await compactSessionTurn(client as unknown as DaemonClient, id);

    const store = entry.store.getState();
    expect(store.lastError?.message).toContain("timed out");
    expect(store.lastError?.kind).toBe("upstream");
    expect(store.messages.some((m) => m.content === "无需压缩")).toBe(false);
  });

  it("subscribes to session events so compacting phase/context update live", async () => {
    // The daemon publishes phase_changed(compacting) → usage_update →
    // phase_changed(thinking, compacted:true) → turn_done on the session ws
    // stream while POST /compact is still pending. The runner must subscribe
    // before the POST (event-driven progress, not a toast after the fact) and
    // keep the final notice exactly once after the authoritative reload.
    const client = {
      compactSession: vi.fn(async () => {
        serverSend("daemon-s1", makeEvent(1, "phase_changed", { phase: "compacting" }));
        serverSend("daemon-s1", makeEvent(2, "usage_update", { prompt_tokens: 900 }));
        serverSend(
          "daemon-s1",
          makeEvent(3, "phase_changed", {
            phase: "thinking",
            compacted: true,
            summary_chars: 200,
            compressed_len: 42,
          }),
        );
        serverSend("daemon-s1", makeEvent(4, "turn_done", { finish_reason: "stop" }));
        return {
          run_id: "r1",
          session_id: "daemon-s1",
          compacted: true,
          summary_chars: 200,
          compressed_len: 42,
          context_tokens: 900,
        };
      }) as never,
      loadSession: vi.fn().mockResolvedValue({
        id: "daemon-s1",
        messages: [{ role: "user", content: "compact view" }],
      }) as never,
    };
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    entry.daemonId = "daemon-s1";
    entry.store.getState().setContextTokens(54_000);

    await compactSessionTurn(client as unknown as DaemonClient, id);

    const store = entry.store.getState();
    // usage_update from the stream already refreshed the bar mid-compaction.
    expect(store.contextTokens).toBe(900);
    // The streamed compacted:true notice must not be duplicated by the
    // post-reload append (replaceMessages wipes it, then one notice lands).
    const notices = store.messages.filter((m) => m.runtimeNotice?.title === "上下文已压缩");
    expect(notices).toHaveLength(1);
  });

  it("is a no-op without a daemon-bound session", async () => {
    const client = compactClient({});
    const id = useSessionManager.getState().createLocalSession("s1");
    await compactSessionTurn(client as unknown as DaemonClient, id);
    expect(client.compactSession).not.toHaveBeenCalled();
  });
});

// ── awaitTurnOverWs state machine (injected seams) ──────────────────────────
// Regression coverage for the "web freezes with wrong status" bugs:
// 1. legacy queued POST /run (empty run_id) must not filter every event out;
// 2. run-scoped filtering must drop a busy session's earlier-run tail;
// 3. a sync_lost that swallows the terminal event must reconcile via the
//    run-state endpoint instead of waiting forever.

function seamEvent(
  seq: number,
  runId: string,
  kind: SessionEvent["kind"],
  data: Record<string, unknown> = {},
): SessionEvent {
  return { seq, session_id: "s", run_id: runId, kind, data };
}

function seamSyncLost(latestSeq: number): SessionEvent {
  return {
    seq: 0,
    session_id: "s",
    run_id: "",
    kind: "sync_lost",
    data: { reason: "lagged", latest_seq: latestSeq },
  };
}

describe("awaitTurnOverWs (run adoption / sync_lost reconcile)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  /** Captures the subscribe handler; drives the awaiter with an always-open
   *  fake channel. Returns the event push function. */
  function harness(onEvent: (ev: SessionEvent) => void) {
    let handler: ((ev: SessionEvent) => void) | null = null;
    const push = (ev: SessionEvent) => handler?.(ev);
    const opts = {
      daemonSessionId: "s",
      abort: new AbortController().signal,
      onEvent,
      isTerminal: (e: SessionEvent) =>
        (e.kind === "turn_done" || e.kind === "turn_error") &&
        e.data.finish_reason !== "tool_calls",
      subscribe: (_sid: string, h: (ev: SessionEvent) => void) => {
        handler = h;
        return { unsubscribe: () => (handler = null) };
      },
      channelStatus: () => "open" as const,
    };
    return { push, opts };
  }

  /** Flush pending microtask chains (resolve → await → resolve …). */
  async function flush(): Promise<void> {
    for (let i = 0; i < 20; i++) await Promise.resolve();
  }

  /** Advance past TURN_CONTEXT_GRACE_MS so a seen terminal settles. */
  async function settleGrace(): Promise<void> {
    await vi.advanceTimersByTimeAsync(600);
    await flush();
  }

  it("settles finished on the terminal event of the acquired run", async () => {
    const kinds: string[] = [];
    const h = harness((e) => kinds.push(e.kind));
    const p = awaitTurnOverWs({ ...h.opts, acquireRunId: async () => "r2" });
    await flush();
    // Busy session's earlier-run tail must be filtered out.
    h.push(seamEvent(1, "r1", "content_delta", { text: "stale" }));
    h.push(seamEvent(2, "r2", "content_delta", { text: "ours" }));
    h.push(seamEvent(3, "r2", "turn_done", { finish_reason: "stop" }));
    await settleGrace();
    await expect(p).resolves.toBe("finished");
    expect(kinds.filter((k) => k === "content_delta")).toHaveLength(1);
  });

  it("queued legacy response (null run id) adopts the live run instead of freezing", async () => {
    const kinds: string[] = [];
    const h = harness((e) => kinds.push(e.kind));
    const p = awaitTurnOverWs({ ...h.opts, acquireRunId: async () => null });
    await flush();
    h.push(seamEvent(1, "r1", "content_delta", { text: "active run tail" }));
    h.push(seamEvent(2, "r1", "turn_done", { finish_reason: "stop" }));
    await settleGrace();
    // Pre-fix this hung forever: the empty-string filter dropped every event.
    await expect(p).resolves.toBe("finished");
    expect(kinds).toContain("content_delta");
  });

  it("reconciles a sync_lost that swallowed the terminal event (run went idle)", async () => {
    const h = harness(() => {});
    const probe = vi.fn(async () => ({ run_id: null, queued: 0 }));
    const p = awaitTurnOverWs({
      ...h.opts,
      acquireRunId: async () => "r1",
      fetchRunState: probe,
    });
    await flush();
    h.push(seamEvent(1, "r1", "content_delta", { text: "partial" }));
    h.push(seamSyncLost(9));
    // No further events: the probe's first tick must settle "finished".
    await vi.advanceTimersByTimeAsync(5_000);
    await flush();
    await expect(p).resolves.toBe("finished");
    expect(probe).toHaveBeenCalledTimes(1);
  });

  it("keeps waiting through sync_lost while the run is still active", async () => {
    const h = harness(() => {});
    let active = true;
    const p = awaitTurnOverWs({
      ...h.opts,
      acquireRunId: async () => "r1",
      fetchRunState: async () => ({ run_id: active ? "r1" : null, queued: 0 }),
    });
    await flush();
    h.push(seamSyncLost(5));
    await vi.advanceTimersByTimeAsync(5_000);
    await flush();
    // Run finishes for real after realignment — terminal arrives late.
    h.push(seamEvent(6, "r1", "turn_done", { finish_reason: "stop" }));
    active = false;
    await settleGrace();
    await expect(p).resolves.toBe("finished");
  });

  it("adoption mode keeps waiting while messages are still queued", async () => {
    const h = harness(() => {});
    let queued = 1;
    const p = awaitTurnOverWs({
      ...h.opts,
      acquireRunId: async () => null,
      fetchRunState: async () => ({ run_id: null, queued }),
    });
    await flush();
    h.push(seamSyncLost(3));
    // Queue still holds our message — the probe must not settle yet.
    await vi.advanceTimersByTimeAsync(5_000);
    await flush();
    // Scheduler drains the queue and runs our turn to completion.
    queued = 0;
    h.push(seamEvent(4, "rq", "turn_done", { finish_reason: "stop" }));
    await settleGrace();
    await expect(p).resolves.toBe("finished");
  });

  it("observer idle timeout probes the run slot before settling idle", async () => {
    // Refresh-reattach regression: the run is mid-LLM-round (silent for the
    // whole idle window). Silence alone must NOT settle "idle" — the probe
    // sees an active run and the observer keeps waiting for the terminal.
    const h = harness(() => {});
    const probe = vi.fn(async () => ({ run_id: "r-live", queued: 0 }));
    const p = awaitTurnOverWs({
      ...h.opts,
      idleTimeoutMs: 20_000,
      fetchRunState: probe,
    });
    await flush();
    await vi.advanceTimersByTimeAsync(20_000);
    await flush();
    expect(probe).toHaveBeenCalledTimes(1);
    // Still pending (not "idle") — the run is alive server-side.
    h.push(seamEvent(1, "r-live", "turn_done", { finish_reason: "stop" }));
    await settleGrace();
    await expect(p).resolves.toBe("finished");
  });

  it("observer idle timeout settles idle when the probe sees no activity", async () => {
    // The run finished inside the attach gap: probe says idle → settle idle
    // (history loads the persisted turn the normal way).
    const h = harness(() => {});
    const probe = vi.fn(async () => ({ run_id: null, queued: 0 }));
    const p = awaitTurnOverWs({
      ...h.opts,
      idleTimeoutMs: 20_000,
      fetchRunState: probe,
    });
    await flush();
    await vi.advanceTimersByTimeAsync(20_000);
    await flush();
    await expect(p).resolves.toBe("idle");
  });

  it("observer idle timeout falls back to idle when the probe fails", async () => {
    const h = harness(() => {});
    const p = awaitTurnOverWs({
      ...h.opts,
      idleTimeoutMs: 20_000,
      fetchRunState: async () => {
        throw new Error("daemon down");
      },
    });
    await flush();
    await vi.advanceTimersByTimeAsync(20_000);
    await flush();
    await expect(p).resolves.toBe("idle");
  });
});

describe("applyShellOutput", () => {
  // `seq` is the SessionEvent envelope field passed through by the WS consumer
  // (useShellOutput); the daemon payload itself has no seq. The helper
  // auto-increments it so well-ordered events are the default; tests construct
  // replays by reusing one event object (same seq).
  let seqCounter = 0;
  const ev = (
    p: Partial<ShellOutputData> & { generation: number; command: string; seq?: number },
  ): ShellOutputData => ({
    chunk: "",
    exit_code: null,
    cancelled: false,
    cwd_reset: null,
    seq: ++seqCounter,
    ...p,
  });

  it("builds one block per generation and appends chunks in order", () => {
    const store = createSessionStore();
    applyShellOutput(store, ev({ generation: 1, command: "ls", chunk: "a\n" }));
    applyShellOutput(store, ev({ generation: 2, command: "pwd", chunk: "/x\n" }));
    applyShellOutput(store, ev({ generation: 1, command: "ls", chunk: "b\n" }));
    const s = store.getState();
    expect(s.shellBlocks["1"].content).toBe("a\nb\n");
    expect(s.shellBlocks["1"].running).toBe(true);
    expect(s.shellBlocks["2"].content).toBe("/x\n");
    // 时间线里有两个锚点消息，顺序 = 首次出现顺序
    const anchors = s.messages.filter((m) => m.shell);
    expect(anchors.map((m) => m.shell!.generation)).toEqual([1, 2]);
    expect(anchors.every((m) => m.role === "tool")).toBe(true);
  });

  it("closes the block with exit code / ^C / cwd reset and ignores later events", () => {
    const store = createSessionStore();
    applyShellOutput(store, ev({ generation: 3, command: "false" }));
    applyShellOutput(store, ev({ generation: 3, command: "false", exit_code: 1 }));
    expect(store.getState().shellBlocks["3"]).toMatchObject({ running: false, exitCode: 1, cancelled: false });
    applyShellOutput(store, ev({ generation: 3, command: "false", chunk: "late" }));
    expect(store.getState().shellBlocks["3"].content).toBe("");

    applyShellOutput(store, ev({ generation: 4, command: "sleep 9", cancelled: true }));
    expect(store.getState().shellBlocks["4"]).toMatchObject({ running: false, cancelled: true, exitCode: null });

    applyShellOutput(store, ev({ generation: 5, command: "cd /", exit_code: 0, cwd_reset: "/root" }));
    expect(store.getState().shellBlocks["5"]).toMatchObject({ running: false, exitCode: 0, cwdReset: "/root" });
  });

  it("is idempotent for a replayed event (same generation, same seq)", () => {
    const store = createSessionStore();
    const first = ev({ generation: 6, command: "echo", chunk: "x" });
    applyShellOutput(store, first);
    applyShellOutput(store, { ...first }); // WS 重放：seq 相同 → 丢弃
    expect(store.getState().shellBlocks["6"].content).toBe("x");
  });

  it("keeps consecutive identical-text chunks when seq advances (F2: no (lastChunk, lastTerminal) tuple dedup)", () => {
    const store = createSessionStore();
    // `printf 'a\n'; sleep 0.3; printf 'a\n'` — two legitimate chunks with the
    // exact same text; the old (lastChunk, lastTerminal) heuristic swallowed
    // the second one (deterministic output loss, diverging from the TUI).
    applyShellOutput(store, ev({ generation: 8, command: "printf 'a'", chunk: "a\n" }));
    applyShellOutput(store, ev({ generation: 8, command: "printf 'a'", chunk: "a\n" }));
    expect(store.getState().shellBlocks["8"].content).toBe("a\na\n");
  });

  it("drops an out-of-order / replayed event whose seq regresses", () => {
    const store = createSessionStore();
    const first = ev({ generation: 9, command: "tail", chunk: "one" });
    applyShellOutput(store, first);
    applyShellOutput(store, ev({ generation: 9, command: "tail", chunk: "two" }));
    // Stale replay of the FIRST event (seq below the block's lastSeq) — must
    // be dropped even though its text no longer matches the last chunk.
    applyShellOutput(store, { ...first });
    expect(store.getState().shellBlocks["9"].content).toBe("onetwo");
  });

  it("a late subscriber receiving only the terminal event builds an already-closed block (Minor #4 half)", () => {
    const store = createSessionStore();
    applyShellOutput(
      store,
      ev({ generation: 10, command: "echo done", chunk: "", exit_code: 0, cwd_reset: null }),
    );
    const block = store.getState().shellBlocks["10"];
    expect(block).toBeDefined();
    expect(block.running).toBe(false);
    expect(block.exitCode).toBe(0);
  });

  it("clearShellBlocks drops every block", () => {
    const store = createSessionStore();
    applyShellOutput(store, ev({ generation: 7, command: "sleep" }));
    store.getState().clearShellBlocks();
    expect(store.getState().shellBlocks).toEqual({});
  });
});

// ── ensureDaemonSessionId (final review I-2) ────────────────────────────────
// Regression: the `!` shell endpoints must be addressed by the DAEMON session
// id, never the local tab id. `createLocalSession()` yields `daemonId: null`
// and the local tab keeps a `web-*` id forever, so posting to `activeId`
// either 404s or addresses a session whose events nobody subscribes to —
// "command runs, zero feedback".

function shellClient(): Pick<DaemonClient, "createSession"> & {
  createSession: ReturnType<typeof vi.fn>;
} {
  return {
    createSession: vi.fn().mockResolvedValue({ id: "daemon-shell", name: "s" }) as never,
  };
}

describe("ensureDaemonSessionId", () => {
  beforeEach(() => {
    reset();
    vi.clearAllMocks();
  });

  it("returns the bound daemon id without creating a session", async () => {
    const client = shellClient();
    const id = useSessionManager.getState().createLocalSession("s1");
    useSessionManager.getState().setDaemonId(id, "daemon-bound");

    const resolved = await ensureDaemonSessionId(client as unknown as DaemonClient, id);

    expect(resolved).toBe("daemon-bound");
    expect(client.createSession).not.toHaveBeenCalled();
  });

  it("creates the daemon session and binds it when daemonId is null", async () => {
    // WelcomeView / NewSessionModal path: a fresh local tab has no daemon id.
    const client = shellClient();
    const id = useSessionManager.getState().createLocalSession("s1");
    expect(useSessionManager.getState().entries[id].daemonId).toBeNull();

    const resolved = await ensureDaemonSessionId(client as unknown as DaemonClient, id);

    expect(resolved).toBe("daemon-shell");
    expect(client.createSession).toHaveBeenCalledTimes(1);
    expect(useSessionManager.getState().entries[id].daemonId).toBe("daemon-shell");
  });

  it("does not send a placeholder tab name when creating", async () => {
    // Matches runSessionTurn: unnamed tabs let the daemon auto-title.
    const client = shellClient();
    const id = useSessionManager.getState().createLocalSession();

    await ensureDaemonSessionId(client as unknown as DaemonClient, id);

    expect(client.createSession).toHaveBeenCalledWith({ name: undefined });
  });

  it("surfaces a creation failure as a rejection (caller shows a notice)", async () => {
    const client = shellClient();
    client.createSession.mockRejectedValue(new Error("daemon down"));
    const id = useSessionManager.getState().createLocalSession("s1");

    await expect(
      ensureDaemonSessionId(client as unknown as DaemonClient, id),
    ).rejects.toThrow("daemon down");
    expect(useSessionManager.getState().entries[id].daemonId).toBeNull();
  });

  it("rejects for an unknown local session id", async () => {
    const client = shellClient();
    await expect(
      ensureDaemonSessionId(client as unknown as DaemonClient, "nope"),
    ).rejects.toThrow();
    expect(client.createSession).not.toHaveBeenCalled();
  });
});

// ── stopSessionShellCommands (final review N-7) ─────────────────────────────
// `App.tsx` calls this fire-and-forget (`void stopSessionShellCommands(...)`),
// so a rejected cancel promise became an unhandled rejection on every network
// blip. Cancel is best-effort: swallow it.

function cancelClient(cancel: ReturnType<typeof vi.fn>): DaemonClient {
  return {
    createSession: vi.fn().mockResolvedValue({ id: "daemon-shell", name: "s" }),
    postShellCancel: cancel,
  } as unknown as DaemonClient;
}

describe("stopSessionShellCommands", () => {
  beforeEach(() => {
    reset();
    vi.clearAllMocks();
  });

  it("cancels every running block by generation, addressed by the daemon id", async () => {
    const cancel = vi.fn().mockResolvedValue(undefined);
    const client = cancelClient(cancel);
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    applyShellOutput(entry.store, { generation: 1, command: "sleep 1", chunk: "", exit_code: null, cwd_reset: null });
    applyShellOutput(entry.store, { generation: 2, command: "sleep 2", chunk: "", exit_code: null, cwd_reset: null });
    applyShellOutput(entry.store, { generation: 3, command: "true", chunk: "", exit_code: 0, cwd_reset: null });

    await stopSessionShellCommands(client, id);

    expect(cancel).toHaveBeenCalledTimes(2);
    expect(cancel).toHaveBeenCalledWith("daemon-shell", 1);
    expect(cancel).toHaveBeenCalledWith("daemon-shell", 2);
  });

  it("resolves instead of rejecting when a cancel request fails (N-7)", async () => {
    const cancel = vi.fn().mockRejectedValue(new Error("network down"));
    const client = cancelClient(cancel);
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    applyShellOutput(entry.store, { generation: 1, command: "sleep 1", chunk: "", exit_code: null, cwd_reset: null });

    await expect(stopSessionShellCommands(client, id)).resolves.toBeUndefined();
    expect(cancel).toHaveBeenCalledTimes(1);
  });

  it("does nothing when no block is running", async () => {
    const cancel = vi.fn().mockResolvedValue(undefined);
    const client = cancelClient(cancel);
    const id = useSessionManager.getState().createLocalSession("s1");
    const entry = useSessionManager.getState().entries[id];
    applyShellOutput(entry.store, { generation: 1, command: "true", chunk: "", exit_code: 0, cwd_reset: null });

    await stopSessionShellCommands(client, id);
    expect(cancel).not.toHaveBeenCalled();
    expect(client.createSession).not.toHaveBeenCalled();
  });
});
