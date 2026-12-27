import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Composer } from "./Composer";

import { SessionStoreContext } from "../../state/sessionContext";
import { createSessionStore, type SessionStore } from "../../state/sessionStore";
import { useSessionManager } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";
import {
  setChildMessagesForTest,
  useSubagentComposerStore,
} from "../../state/subagentComposerStore";
import { DaemonError } from "../../api/client";
import type { SlashCommand } from "../../components/slashCommands";

function renderComposer(
  onSend: (t: string) => void,
  store: SessionStore = createSessionStore(),
  onCommand: (cmd: SlashCommand) => void = () => {},
  onStop: () => void = () => {},
  onSteer: (index: number) => void = () => {},
  onShell: (command: string) => void = () => {},
  onShellUsage: () => void = () => {},
) {
  return render(
    <SessionStoreContext.Provider value={store}>
      <Composer
        onSend={onSend}
        onCommand={onCommand}
        onStop={onStop}
        onSteer={onSteer}
        onShell={onShell}
        onShellUsage={onShellUsage}
      />
    </SessionStoreContext.Provider>,
  );
}

describe("Composer", () => {
  beforeEach(() => {
    useSessionManager.setState({
      entries: {},
      order: [],
      activeId: null,
      connection: "connected",
      contextWindow: null,
    });
  });
  it("sends the trimmed message on Enter and clears the input", async () => {
    const onSend = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend);

    const input = screen.getByRole("textbox");
    await user.type(input, "  hello agent  ");
    await user.keyboard("{Enter}");

    expect(onSend).toHaveBeenCalledWith("hello agent");
    expect(input).toHaveValue("");
  });

  it("inserts a newline on Shift+Enter instead of sending", async () => {
    const onSend = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend);

    const input = screen.getByRole("textbox");
    await user.type(input, "line one{Shift>}{Enter}{/Shift}line two");

    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("line one\nline two");
  });

  it("does not send on Enter while an IME composition is active", async () => {
    const onSend = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend);

    const input = screen.getByRole("textbox");
    await user.type(input, "你好");
    // Simulate Enter used to confirm an IME candidate (Chinese/Japanese/Korean).
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });

    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("你好");
  });

  it("disables Send when the input is empty or whitespace", async () => {
    const user = userEvent.setup();
    renderComposer(vi.fn());

    const send = screen.getByRole("button", { name: "Send" });
    expect(send).toBeDisabled();

    await user.type(screen.getByRole("textbox"), "   ");
    expect(send).toBeDisabled();
  });

  it("shows Stop instead of Send while a turn is running", () => {
    const store = createSessionStore();
    store.getState().setRunning(true);
    renderComposer(vi.fn(), store);

    expect(screen.getByRole("button", { name: "Stop" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Send" })).not.toBeInTheDocument();
    // The textarea stays enabled so the user can queue a follow-up message;
    // the running placeholder hints at this.
    expect(screen.getByRole("textbox")).not.toBeDisabled();
    expect(screen.getByRole("textbox")).toHaveAttribute(
      "placeholder",
      "Agent is working… type to queue your next message",
    );
  });

  it("calls onSend via Enter while running so the parent can queue", async () => {
    const store = createSessionStore();
    store.getState().setRunning(true);
    const onSend = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, store);

    const input = screen.getByRole("textbox");
    // Input is enabled while running — typing + Enter queues.
    expect(input).not.toBeDisabled();
    await user.type(input, "follow up");
    await user.keyboard("{Enter}");

    expect(onSend).toHaveBeenCalledWith("follow up");
    expect(input).toHaveValue("");
  });

  /** The input frame mirrors the status-bar state (same palette/priority):
   *  pending decision → warning, errored last turn → danger, running →
   *  primary, idle → default. */
  describe("input frame follows the turn state", () => {
    const frame = () => screen.getByRole("textbox").parentElement!.className;

    it("idle keeps the default input border", () => {
      renderComposer(vi.fn());
      expect(frame()).toContain("border-input");
    });

    it("a running turn tints the frame primary", () => {
      const store = createSessionStore();
      store.getState().setRunning(true);
      renderComposer(vi.fn(), store);
      expect(frame()).toContain("border-primary/60");
      expect(frame()).toContain("focus-within:ring-primary");
    });

    it("the frame hue follows the phase (thinking → sky, executing → teal)", () => {
      const thinking = createSessionStore();
      thinking.getState().setRunning(true);
      thinking.getState().setAgentPhase({ phase: "thinking" });
      const first = renderComposer(vi.fn(), thinking);
      expect(frame()).toContain("border-sky-500/60");
      first.unmount();

      const executing = createSessionStore();
      executing.getState().setRunning(true);
      executing.getState().setAgentPhase({ phase: "executing", toolName: "file_read" });
      renderComposer(vi.fn(), executing);
      expect(frame()).toContain("border-teal-500/60");
    });

    it("a pending decision (permission/question) wins over running → warning", () => {
      const store = createSessionStore();
      store.getState().setRunning(true);
      store.getState().pushSubagentPermission({} as never);
      renderComposer(vi.fn(), store);
      expect(frame()).toContain("border-warning");
    });

    it("an errored last turn tints the frame danger and persists at idle", () => {
      const store = createSessionStore();
      store.getState().setRunning(true);
      store.getState().setError({ message: "boom", kind: "upstream" });
      store.getState().setRunning(false);
      renderComposer(vi.fn(), store);
      expect(frame()).toContain("border-danger");
      expect(frame()).toContain("focus-within:ring-danger");
    });
  });

  it("routes !ls and ! ls to onShell (not onSend) and clears the input", async () => {
    const onSend = vi.fn();
    const onShell = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, undefined, undefined, undefined, onShell);
    const input = screen.getByRole("textbox");
    await user.type(input, "!ls -la{Enter}");
    expect(onShell).toHaveBeenCalledWith("ls -la");
    await user.type(input, "! pwd{Enter}");
    expect(onShell).toHaveBeenLastCalledWith("pwd");
    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("");
  });

  it("shows the usage hint for a bare ! without calling onShell", async () => {
    const onSend = vi.fn();
    const onShell = vi.fn();
    const onShellUsage = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, undefined, undefined, undefined, onShell, onShellUsage);
    await user.type(screen.getByRole("textbox"), "!{Enter}");
    expect(onShell).not.toHaveBeenCalled();
    expect(onShellUsage).toHaveBeenCalledTimes(1);
    expect(onSend).not.toHaveBeenCalled();
  });

  it("treats ! on a non-first line as a normal message", async () => {
    const onSend = vi.fn();
    const onShell = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, undefined, undefined, undefined, onShell);
    await user.type(screen.getByRole("textbox"), "hello{Shift>}{Enter}{/Shift}!ls{Enter}");
    expect(onSend).toHaveBeenCalledTimes(1);
    expect(onShell).not.toHaveBeenCalled();
  });

  it("shows Stop while a shell block is running even when no turn is active", () => {
    const store = createSessionStore();
    store.getState().applyShellOutput({
      generation: 1,
      command: "sleep 30",
      chunk: "",
      exit_code: null,
      cancelled: false,
      cwd_reset: null,
    });
    renderComposer(vi.fn(), store);
    expect(screen.getByRole("button", { name: /stop/i })).toBeInTheDocument();
  });
});

describe("Composer pending queue", () => {
  it("renders each queued message as an editable field", () => {
    const store = createSessionStore();
    store.getState().enqueueInput("first");
    store.getState().enqueueInput("second");
    renderComposer(vi.fn(), store);

    expect(screen.getByLabelText("Queued message 1")).toHaveValue("first");
    expect(screen.getByLabelText("Queued message 2")).toHaveValue("second");
  });

  it("edits a queued message in place and keeps it queued", async () => {
    const store = createSessionStore();
    store.getState().enqueueInput("draft");
    const user = userEvent.setup();
    renderComposer(vi.fn(), store);

    const field = screen.getByLabelText("Queued message 1");
    await user.clear(field);
    await user.type(field, "revised");
    expect(field).toHaveValue("revised");
    // Still queued (not sent): store reflects the edit.
    expect(store.getState().pendingInputs).toEqual(["revised"]);
  });

  it("removes a queued message via its remove button", async () => {
    const store = createSessionStore();
    store.getState().enqueueInput("keep");
    store.getState().enqueueInput("drop");
    const user = userEvent.setup();
    renderComposer(vi.fn(), store);

    await user.click(screen.getAllByLabelText("Remove queued message")[1]);
    expect(store.getState().pendingInputs).toEqual(["keep"]);
    expect(screen.queryByLabelText("Queued message 2")).not.toBeInTheDocument();
  });

  it("steers a queued message via its send-now button", async () => {
    const store = createSessionStore();
    store.getState().enqueueInput("urgent");
    const onSteer = vi.fn();
    const user = userEvent.setup();
    renderComposer(vi.fn(), store, () => {}, () => {}, onSteer);

    await user.click(screen.getByLabelText("Send queued message 1 now"));
    expect(onSteer).toHaveBeenCalledWith(0);
    // The store list is untouched here: the parent runner removes the entry
    // only after the daemon-side steer handoff succeeds.
    expect(store.getState().pendingInputs).toEqual(["urgent"]);
  });
});

function renderComposerWithChildQueue(
  onSend: (t: string) => void,
  queue: { messageId: string; text: string; sentAt: number }[],
  overrides: Partial<Parameters<typeof Composer>[0]> = {},
) {
  // Real tab-id shape is `subagent:<nodeId>` (uiStore.ts), and nodeId === agent id.
  useUiStore.setState({ activeTabId: "subagent:n1" });
  useSubagentComposerStore.getState().setTarget("cap-1", "sess-1", false, "n1");
  useSubagentComposerStore.getState().clearAllQueues();
  setChildMessagesForTest("n1", queue);
  return render(
    <SessionStoreContext.Provider value={createSessionStore()}>
      <Composer
        onSend={onSend}
        onCommand={() => {}}
        onStop={() => {}}
        onSteer={() => {}}
        onShell={() => {}}
        onShellUsage={() => {}}
        {...overrides}
      />
    </SessionStoreContext.Provider>,
  );
}

describe("Composer child queue", () => {
  beforeEach(() => {
    useUiStore.setState({ activeTabId: null });
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().clear();
  });
  // The tab id and queue live in module-level stores that outlive a test:
  // without this reset, the subagent tab + seeded queue would leak into the
  // later `describe("Composer slash commands")` block and render an extra
  // textarea there.
  afterEach(() => {
    useUiStore.setState({ activeTabId: null });
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().clear();
    vi.restoreAllMocks();
  });

  it("子代理 tab 显示子代理队列，文案为『下一轮读取』且无 Send now", () => {
    renderComposerWithChildQueue(() => {}, [{ messageId: "m-1", text: "check tests", sentAt: 1 }]);
    expect(screen.getByText(/1 queued — 子代理下一轮读取/)).toBeInTheDocument();
    expect(screen.getByLabelText("Queued child message 1")).toHaveValue("check tests");
    expect(screen.queryByLabelText(/Send queued message \d+ now/)).not.toBeInTheDocument();
    expect(screen.queryByText(/sends when the current turn finishes/)).not.toBeInTheDocument();
  });

  it("主 tab 行为不变：仍显示主会话 pendingInputs 与 Send now", () => {
    useUiStore.setState({ activeTabId: "chat" });
    const store = createSessionStore();
    act(() => {
      store.getState().enqueueInput("main pending");
    });
    renderComposer(() => {}, store);
    expect(screen.getByText(/sends when the current turn finishes/)).toBeInTheDocument();
    expect(screen.getByLabelText("Send queued message 1 now")).toBeInTheDocument();
  });

  it("✕ 调 onRemoveChildMessage；not_found 也移出", async () => {
    const onRemoveChildMessage = vi.fn(async () => "not_found" as const);
    const onChildQueueNotice = vi.fn();
    renderComposerWithChildQueue(
      () => {},
      [{ messageId: "m-1", text: "x", sentAt: 1 }],
      { onRemoveChildMessage, onChildQueueNotice },
    );
    await userEvent.setup().click(screen.getByLabelText("Remove queued child message"));
    expect(onRemoveChildMessage).toHaveBeenCalledWith("m-1");
    await waitFor(() =>
      expect(useSubagentComposerStore.getState().pendingChildMessages.n1 ?? []).toHaveLength(0),
    );
    expect(onChildQueueNotice).toHaveBeenCalledWith({
      kind: "info",
      text: "消息已被子代理读取，无法撤回。",
    });
  });

  it("✕ 在 removed 时同样移出；409 时保留并提示", async () => {
    const onChildQueueNotice = vi.fn();
    const onRemoveChildMessage = vi
      .fn()
      .mockResolvedValueOnce("removed")
      .mockRejectedValueOnce(new DaemonError("terminal", 409));
    renderComposerWithChildQueue(
      () => {},
      [
        { messageId: "m-1", text: "a", sentAt: 1 },
        { messageId: "m-2", text: "b", sentAt: 1 },
      ],
      { onRemoveChildMessage, onChildQueueNotice },
    );
    const user = userEvent.setup();
    await user.click(screen.getAllByLabelText("Remove queued child message")[0]);
    expect(useSubagentComposerStore.getState().pendingChildMessages.n1.map((m) => m.messageId)).toEqual(["m-2"]);
    expect(onChildQueueNotice).not.toHaveBeenCalled();
    await user.click(screen.getAllByLabelText("Remove queued child message")[0]);
    expect(useSubagentComposerStore.getState().pendingChildMessages.n1.map((m) => m.messageId)).toEqual(["m-2"]);
    expect(onChildQueueNotice).toHaveBeenCalledWith({
      kind: "error",
      text: expect.stringContaining("删除失败"),
    });
  });

  it("编辑后点 ✕ 只删除，不触发重发（blur 不得先于 click 提交）", async () => {
    const onResendChildMessage = vi.fn(async () => {});
    const onRemoveChildMessage = vi.fn(async () => "removed" as const);
    renderComposerWithChildQueue(() => {}, [{ messageId: "m-1", text: "old", sentAt: 1 }], {
      onResendChildMessage,
      onRemoveChildMessage,
    });
    const user = userEvent.setup();
    await user.click(screen.getByLabelText("Queued child message 1"));
    await user.keyboard(" more");
    await user.click(screen.getByLabelText("Remove queued child message"));
    expect(onResendChildMessage).not.toHaveBeenCalled();
    expect(onRemoveChildMessage).toHaveBeenCalledTimes(1);
    expect(onRemoveChildMessage).toHaveBeenCalledWith("m-1");
    await waitFor(() =>
      expect(useSubagentComposerStore.getState().pendingChildMessages.n1 ?? []).toHaveLength(0),
    );
  });

  it("双击 ✕ 只发一次删除请求", async () => {
    const onRemoveChildMessage = vi.fn(async () => "removed" as const);
    renderComposerWithChildQueue(() => {}, [{ messageId: "m-1", text: "x", sentAt: 1 }], { onRemoveChildMessage });
    const btn = screen.getByLabelText("Remove queued child message");
    await userEvent.setup().dblClick(btn);
    expect(onRemoveChildMessage).toHaveBeenCalledTimes(1);
  });

  it("编辑后失焦触发删除+重发（文本未变不触发）", async () => {
    const onResendChildMessage = vi.fn(async () => {});
    const onRemoveChildMessage = vi.fn(async () => "removed" as const);
    renderComposerWithChildQueue(() => {}, [{ messageId: "m-1", text: "old", sentAt: 1 }], {
      onResendChildMessage,
      onRemoveChildMessage,
    });
    const ta = screen.getByLabelText("Queued child message 1");
    const user = userEvent.setup();
    await user.click(ta);
    await user.keyboard(" more");
    await user.tab(); // blur
    expect(onResendChildMessage).toHaveBeenCalledWith("m-1", "old more");

    onResendChildMessage.mockClear();
    const ta2 = screen.getByLabelText("Queued child message 1");
    await user.click(ta2);
    await user.tab();
    expect(onResendChildMessage).not.toHaveBeenCalled();
  });

  it("子代理队列 textarea 内 Enter 为换行，不发送", async () => {
    const onSend = vi.fn();
    renderComposerWithChildQueue(onSend, [{ messageId: "m-1", text: "x", sentAt: 1 }]);
    const ta = screen.getByLabelText("Queued child message 1");
    await userEvent.setup().click(ta);
    await userEvent.setup().keyboard("{Enter}");
    expect(onSend).not.toHaveBeenCalled();
    expect(ta).toHaveValue("x\n");
  });
});

describe("Composer slash commands", () => {
  it("shows the command menu while typing a slash prefix", async () => {
    const user = userEvent.setup();
    renderComposer(vi.fn());

    expect(screen.queryByRole("listbox")).not.toBeInTheDocument();
    await user.type(screen.getByRole("textbox"), "/m");
    expect(screen.getByRole("listbox")).toBeInTheDocument();
    expect(screen.getByRole("option", { name: /\/model/ })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: /\/memory/ })).toBeInTheDocument();
  });

  it("Enter on an exact command fires onCommand, not onSend", async () => {
    const onSend = vi.fn();
    const onCommand = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, onCommand);

    const input = screen.getByRole("textbox");
    await user.type(input, "/model");
    await user.keyboard("{Enter}");

    expect(onCommand).toHaveBeenCalledWith(expect.objectContaining({ name: "/model" }));
    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("");
  });

  it("clicking a menu item fires onCommand and clears the input", async () => {
    const onCommand = vi.fn();
    const user = userEvent.setup();
    renderComposer(vi.fn(), undefined, onCommand);

    const input = screen.getByRole("textbox");
    await user.type(input, "/se");
    await user.click(screen.getByRole("option", { name: /\/sessions/ }));

    expect(onCommand).toHaveBeenCalledWith(expect.objectContaining({ name: "/sessions" }));
    expect(input).toHaveValue("");
  });

  it("blocks sending until the active session resolves a model", async () => {
    // Session without a model: the chip shows "-" and the daemon would have
    // nothing to run the turn on.
    useSessionManager.getState().createLocalSession("no-model", { id: "local-nm" });
    const onSend = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend);

    expect(screen.getByRole("note")).toHaveTextContent(/No model selected/);

    const input = screen.getByRole("textbox");
    await user.type(input, "hello agent");
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();

    await user.keyboard("{Enter}");
    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("hello agent");
  });

  it("keeps /model available when no model is selected", async () => {
    useSessionManager.getState().createLocalSession("no-model", { id: "local-nm" });
    const onSend = vi.fn();
    const onCommand = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, onCommand);

    const input = screen.getByRole("textbox");
    await user.type(input, "/model");
    await user.keyboard("{Enter}");

    expect(onCommand).toHaveBeenCalledWith(expect.objectContaining({ name: "/model" }));
    expect(onSend).not.toHaveBeenCalled();
  });

  it("sends again once the session has a model", async () => {
    const manager = useSessionManager.getState();
    const id = manager.createLocalSession("with-model", { id: "local-wm" });
    manager.setSessionModel(id, { provider: "zhipu", model: "glm-5.3", isOverride: false });
    const onSend = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend);

    const input = screen.getByRole("textbox");
    await user.type(input, "hello agent");
    await user.keyboard("{Enter}");

    expect(onSend).toHaveBeenCalledWith("hello agent");
  });
});
