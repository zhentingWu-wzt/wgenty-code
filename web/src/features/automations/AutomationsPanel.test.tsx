import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { DaemonClient } from "../../api/client";
import type {
  Automation,
  AutomationInput,
  AutomationPatch,
  GlobalEvent,
  RunRecord,
} from "../../api/types";
import { AutomationForm, AutomationsPanel, RunHistory } from "./AutomationsPanel";

const wsTest = vi.hoisted(() => ({
  globalHandlers: new Set<(event: GlobalEvent) => void>(),
  reconnectHandlers: new Set<() => void>(),
}));

vi.mock("../../api/wsChannel", () => ({
  wsChannel: {
    connect: vi.fn(),
    subscribeGlobal: (handler: (event: GlobalEvent) => void) => {
      wsTest.globalHandlers.add(handler);
      return () => wsTest.globalHandlers.delete(handler);
    },
    onReconnected: (handler: () => void) => {
      wsTest.reconnectHandlers.add(handler);
      return () => wsTest.reconnectHandlers.delete(handler);
    },
  },
}));

function serverSendGlobal(event: GlobalEvent): void {
  for (const handler of wsTest.globalHandlers) handler(event);
}

function automation(overrides: Partial<Automation> = {}): Automation {
  return {
    id: "a1",
    name: "standup",
    when: { kind: "cron", expr: "0 9 * * 1-5", tz: "Asia/Shanghai" },
    prompt: "Summarize the day",
    target: { kind: "repo", project: "/repo", worktree: true },
    session_policy: "fresh",
    report_to: "session",
    permission_mode: "propose",
    enabled: false,
    precheck: null,
    missed_run_grace_minutes: 0,
    last_run_at: "2026-12-29T09:00:00Z",
    created_at: "2026-12-01T00:00:00Z",
    updated_at: "2026-12-01T00:00:00Z",
    created_by: "user",
    last_session_id: null,
    ...overrides,
  };
}

function run(overrides: Partial<RunRecord> = {}): RunRecord {
  return {
    run_id: "run-new",
    automation_id: "a1",
    scheduled_for: "2026-12-29T09:00:00Z",
    started_at: "2026-12-29T09:00:01Z",
    finished_at: "2026-12-29T09:00:02Z",
    status: "failed",
    session_id: "session-1",
    worktree_path: "/repo/.worktrees/automation-a1",
    flags: ["missed_catchup"],
    note: "boom",
    ...overrides,
  };
}

interface AutomationClientStub {
  listAutomations: ReturnType<typeof vi.fn>;
  getAutomation: ReturnType<typeof vi.fn>;
  createAutomation: ReturnType<typeof vi.fn>;
  patchAutomation: ReturnType<typeof vi.fn>;
  deleteAutomation: ReturnType<typeof vi.fn>;
  runAutomation: ReturnType<typeof vi.fn>;
  pauseAutomation: ReturnType<typeof vi.fn>;
  resumeAutomation: ReturnType<typeof vi.fn>;
  listAutomationRuns: ReturnType<typeof vi.fn>;
  rerunAutomationRun: ReturnType<typeof vi.fn>;
  loadSession: ReturnType<typeof vi.fn>;
}

function automationClientStub(): AutomationClientStub {
  return {
    listAutomations: vi.fn().mockResolvedValue({ automations: [automation()] }),
    getAutomation: vi.fn().mockImplementation(async () => automation()),
    createAutomation: vi.fn().mockResolvedValue(automation()),
    patchAutomation: vi.fn().mockResolvedValue(automation()),
    deleteAutomation: vi.fn().mockResolvedValue(undefined),
    runAutomation: vi.fn().mockResolvedValue(run({ status: "running" })),
    pauseAutomation: vi.fn().mockResolvedValue(automation({ enabled: false })),
    resumeAutomation: vi.fn().mockResolvedValue(automation({ enabled: true })),
    listAutomationRuns: vi.fn().mockResolvedValue([run()]),
    rerunAutomationRun: vi.fn().mockResolvedValue(run({ run_id: "rerun-1", status: "running" })),
    loadSession: vi.fn().mockResolvedValue({ id: "session-1" }),
  };
}

function asClient(stub: AutomationClientStub): DaemonClient {
  return stub as unknown as DaemonClient;
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, resolve, reject };
}

async function fillRequiredForm(user: ReturnType<typeof userEvent.setup>) {
  await user.type(screen.getByLabelText("Name"), "release check");
  await user.type(screen.getByLabelText("Prompt"), "Check the release");
}

beforeAll(() => {
  (
    globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  wsTest.globalHandlers.clear();
  wsTest.reconnectHandlers.clear();
  vi.clearAllMocks();
  vi.unstubAllGlobals();
});

describe("AutomationsPanel", () => {
  it("keeps the newest list response when an older request resolves last", async () => {
    const client = automationClientStub();
    const first = deferred<{ automations: Automation[] }>();
    const newest = deferred<{ automations: Automation[] }>();
    client.listAutomations
      .mockReset()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => newest.promise);
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);

    await act(async () => {
      serverSendGlobal({ seq: 90, kind: "automation_changed", data: { automation_id: "a1" } });
    });
    await waitFor(() => expect(client.listAutomations).toHaveBeenCalledTimes(2));
    await act(async () => {
      newest.resolve({ automations: [automation({ id: "new", name: "newest schedule" })] });
      await newest.promise;
    });
    expect(await screen.findByText("newest schedule")).toBeInTheDocument();

    await act(async () => {
      first.resolve({ automations: [automation({ id: "old", name: "stale schedule" })] });
      await first.promise;
    });
    expect(screen.getByText("newest schedule")).toBeInTheDocument();
    expect(screen.queryByText("stale schedule")).not.toBeInTheDocument();
  });

  it("ignores an older list failure after a newer refresh succeeds", async () => {
    const client = automationClientStub();
    const first = deferred<{ automations: Automation[] }>();
    const newest = deferred<{ automations: Automation[] }>();
    client.listAutomations
      .mockReset()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => newest.promise);
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);

    await act(async () => {
      serverSendGlobal({ seq: 91, kind: "automation_changed", data: { automation_id: "a1" } });
    });
    await act(async () => {
      newest.resolve({ automations: [automation({ name: "current" })] });
      await newest.promise;
    });
    expect(await screen.findByText("current")).toBeInTheDocument();

    await act(async () => {
      first.reject(new Error("stale offline error"));
      await Promise.resolve();
    });
    expect(screen.getByText("current")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("renders daemon fields, performs authoritative actions, and refreshes on deduped events", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.listAutomations.mockResolvedValue({ automations: [automation()] });
    const view = render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);

    expect(screen.getByRole("status")).toHaveTextContent(/loading automations/i);
    expect(await screen.findByText("standup")).toBeInTheDocument();
    expect(screen.getByText(/0 9 \* \* 1-5/)).toBeInTheDocument();
    expect(screen.getByText(/Asia\/Shanghai/)).toBeInTheDocument();
    expect(screen.getByText(/repo: \/repo/)).toBeInTheDocument();
    expect(screen.getByText(/worktree/i)).toBeInTheDocument();
    expect(screen.getByText(/2026-12-29T09:00:00Z/)).toBeInTheDocument();
    expect(screen.getByText(/created by user/)).toBeInTheDocument();
    expect(wsTest.globalHandlers.size).toBe(1);

    const resume = screen.getByRole("button", { name: "Resume standup" });
    await user.click(resume);
    expect(client.resumeAutomation).toHaveBeenCalledWith("a1");
    await waitFor(() => expect(client.listAutomations).toHaveBeenCalledTimes(2));
    expect(screen.getByRole("button", { name: "Resume standup" })).toBeEnabled();
    expect(screen.queryByText(/run accepted:/i)).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Run now standup" }));
    expect(client.runAutomation).toHaveBeenCalledWith("a1");
    expect(await screen.findByText(/run accepted: run-new/i)).toBeInTheDocument();
    await waitFor(() => expect(client.listAutomations).toHaveBeenCalledTimes(3));

    const before = client.listAutomations.mock.calls.length;
    await act(async () => {
      serverSendGlobal({ seq: 10, kind: "automation_changed", data: { automation_id: "a1" } });
    });
    await waitFor(() => expect(client.listAutomations).toHaveBeenCalledTimes(before + 1));
    serverSendGlobal({ seq: 10, kind: "automation_changed", data: { automation_id: "a1" } });
    serverSendGlobal({ seq: 11, kind: "mode_changed", data: {} });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(client.listAutomations).toHaveBeenCalledTimes(before + 1);

    await act(async () => {
      serverSendGlobal({
        seq: 11,
        kind: "automation_run_changed",
        data: { automation_id: "a1", run_id: "run-new", status: "succeeded" },
      });
      await Promise.resolve();
    });
    await waitFor(() => expect(client.listAutomations).toHaveBeenCalledTimes(before + 2));
    // An event invalidates the view; it does not manufacture a terminal status.
    await expect(client.listAutomations.mock.results.at(-1)?.value).resolves.toEqual(
      expect.objectContaining({ automations: [expect.objectContaining({ enabled: false })] }),
    );

    const beforeReconnect = client.listAutomations.mock.calls.length;
    await act(async () => {
      for (const callback of wsTest.reconnectHandlers) callback();
    });
    await waitFor(() => expect(client.listAutomations).toHaveBeenCalledTimes(beforeReconnect + 1));

    view.unmount();
    expect(wsTest.globalHandlers.size).toBe(0);
    expect(wsTest.reconnectHandlers.size).toBe(0);
  });

  it("pauses an enabled automation and refreshes the open history for run events", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.listAutomations.mockResolvedValue({
      automations: [automation({ enabled: true })],
    });
    client.listAutomationRuns.mockImplementation(async () => {
      const loads = client.listAutomationRuns.mock.calls.length;
      return [
        loads >= 2
          ? run({ status: "succeeded", flags: ["manual"], note: null })
          : run({ status: "running", finished_at: null, note: null }),
      ];
    });
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);

    await user.click(await screen.findByRole("button", { name: "Pause standup" }));
    expect(client.pauseAutomation).toHaveBeenCalledWith("a1");
    const historyTrigger = screen.getByRole("button", { name: "History standup" });
    await user.click(historyTrigger);
    expect(await screen.findByRole("dialog", { name: /standup run history/i })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Close run history" })).toHaveFocus();
    expect(client.listAutomationRuns).toHaveBeenCalledWith("a1", 100);
    expect(await screen.findByText("running")).toBeInTheDocument();

    await act(async () => {
      serverSendGlobal({
        seq: 1,
        kind: "automation_run_changed",
        data: { automation_id: "a1", run_id: "run-new", status: "succeeded" },
      });
      await Promise.resolve();
    });
    await waitFor(() => expect(client.listAutomationRuns).toHaveBeenCalledTimes(2));
    expect(await screen.findByText("succeeded")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Close run history" }));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(historyTrigger).toHaveFocus();
    await user.click(screen.getByRole("button", { name: "History standup" }));
    expect(await screen.findByRole("dialog", { name: /standup run history/i })).toBeInTheDocument();
  });

  it("keeps the accepted run notice and explains a following refresh failure", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.listAutomations
      .mockResolvedValueOnce({ automations: [automation()] })
      .mockRejectedValueOnce(new Error("refresh offline"));
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);

    await user.click(await screen.findByRole("button", { name: "Run now standup" }));
    expect(await screen.findByText(/run accepted: run-new/i)).toBeInTheDocument();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      /run-new.*accepted.*refresh.*failed.*refresh offline/i,
    );
  });

  it("traps Tab within run history and restores the trigger focus on Escape", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    const historyTrigger = await screen.findByRole("button", { name: "History standup" });
    await user.click(historyTrigger);

    const close = screen.getByRole("button", { name: "Close run history" });
    const rerun = await screen.findByRole("button", { name: "Rerun run run-new" });
    const session = screen.getByRole("link", { name: "Open session session-1" });
    expect(close).toHaveFocus();
    await user.tab();
    expect(rerun).toHaveFocus();
    await user.tab();
    expect(session).toHaveFocus();
    await user.tab();
    expect(close).toHaveFocus();
    await user.tab({ shift: true });
    expect(session).toHaveFocus();

    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(historyTrigger).toHaveFocus();
  });

  it("makes the panel background inert only while run history is open", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    const newAutomation = await screen.findByRole("button", { name: "New automation" });
    await user.click(screen.getByRole("button", { name: "History standup" }));

    expect(await screen.findByRole("dialog")).toHaveAttribute("aria-modal", "true");
    expect(newAutomation.closest("[inert]")).not.toBeNull();
    await user.click(screen.getByRole("button", { name: "Close run history" }));
    expect(newAutomation.closest("[inert]")).toBeNull();
  });

  it("shows concrete load and mutation errors without inventing a new state", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.listAutomations.mockRejectedValueOnce(new Error("daemon offline"));
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    expect(await screen.findByRole("alert")).toHaveTextContent("daemon offline");
    client.listAutomations.mockResolvedValue({ automations: [] });
    // A direct retry remains available after a failed initial request.
    await user.click(screen.getByRole("button", { name: "Retry automations" }));
    expect(await screen.findByText(/no automations yet/i)).toBeInTheDocument();
  });

  it("creates with safe defaults and sends explicit user choices", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "New automation" }));

    expect(screen.getByLabelText("Enabled")).not.toBeChecked();
    expect(screen.getByLabelText("Permission mode")).toHaveValue("propose");
    expect(screen.getByLabelText("Worktree")).toBeChecked();
    expect(screen.getByLabelText("Session policy")).toHaveValue("fresh");
    expect(screen.getByLabelText("Report to")).toHaveValue("session");
    expect(screen.getByText(/disabled until you enable it/i)).toBeInTheDocument();
    expect(screen.getByText(/five fields/i)).toBeInTheDocument();
    await fillRequiredForm(user);
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(client.createAutomation).toHaveBeenCalledWith({
      name: "release check",
      when: { kind: "cron", expr: "0 9 * * 1-5", tz: "Asia/Shanghai" },
      prompt: "Check the release",
      target: { kind: "repo", project: "", worktree: true },
      session_policy: "fresh",
      report_to: "session",
      permission_mode: "propose",
      enabled: false,
      precheck: null,
      missed_run_grace_minutes: 0,
      allow_yolo: false,
    });
  });

  it("blocks invalid fields and exposes the daemon validation error", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "New automation" }));
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(client.createAutomation).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent(/name is required/i);

    await fillRequiredForm(user);
    const cron = screen.getByLabelText("Cron expression");
    await user.clear(cron);
    await user.type(cron, "* * * *");
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(screen.getByRole("alert")).toHaveTextContent(/five fields/i);
    expect(client.createAutomation).not.toHaveBeenCalled();

    await user.clear(cron);
    await user.type(cron, "0 9 * * 1-5");
    client.createAutomation.mockRejectedValueOnce(new Error("when.tz: invalid IANA timezone"));
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("invalid IANA timezone");
    expect(screen.getByRole("button", { name: "Create automation" })).toBeEnabled();
  });

  it("edits only changed fields and keeps an existing precheck when unchanged", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.listAutomations.mockResolvedValue({
      automations: [
        automation({
          precheck: { cmd: "git diff --quiet", timeout_secs: 30 },
          missed_run_grace_minutes: 15,
        }),
      ],
    });
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));

    expect(screen.getByLabelText("Precheck command")).toHaveValue("git diff --quiet");
    expect(screen.getByLabelText("Precheck timeout (seconds)")).toHaveValue(30);
    expect(screen.getByLabelText("Missed-run grace (minutes)")).toHaveValue(15);
    await user.type(screen.getByLabelText("Name"), " updated");
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(client.patchAutomation).toHaveBeenCalledWith("a1", {
      name: "standup updated",
    });
  });

  it("rebases an open edit onto a fresh GET after another client changes the schedule", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const remote = automation({
      name: "remote name",
      prompt: "Remote prompt",
      when: { kind: "cron", expr: "30 11 * * 2", tz: "UTC" },
      updated_at: "2026-12-30T00:00:00Z",
    });
    client.listAutomations
      .mockResolvedValueOnce({ automations: [automation()] })
      .mockResolvedValueOnce({ automations: [remote] })
      .mockResolvedValue({ automations: [remote] });
    client.getAutomation.mockResolvedValue(remote);
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));

    await act(async () => {
      serverSendGlobal({ seq: 92, kind: "automation_changed", data: { automation_id: "a1" } });
    });
    expect(await screen.findByText("remote name")).toBeInTheDocument();
    await user.clear(screen.getByLabelText("Name"));
    await user.type(screen.getByLabelText("Name"), "local name");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() => expect(client.patchAutomation).toHaveBeenCalled());
    expect(client.getAutomation).toHaveBeenCalledWith("a1");
    expect(client.getAutomation.mock.invocationCallOrder[0]).toBeLessThan(
      client.patchAutomation.mock.invocationCallOrder[0],
    );
    expect(client.patchAutomation).toHaveBeenCalledWith("a1", { name: "local name" });
  });

  it("rebases a timezone-only edit onto the latest remote cron expression", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.getAutomation.mockResolvedValue(
      automation({ when: { kind: "cron", expr: "45 6 * * 0", tz: "UTC" } }),
    );
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));

    await user.clear(screen.getByLabelText("IANA timezone"));
    await user.type(screen.getByLabelText("IANA timezone"), "Europe/Berlin");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() =>
      expect(client.patchAutomation).toHaveBeenCalledWith("a1", {
        when: { kind: "cron", expr: "45 6 * * 0", tz: "Europe/Berlin" },
      }),
    );
  });

  it("rebases a worktree-only edit onto the latest remote project", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.getAutomation.mockResolvedValue(
      automation({ target: { kind: "repo", project: "/remote-project", worktree: true } }),
    );
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));

    await user.click(screen.getByLabelText("Worktree"));
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() =>
      expect(client.patchAutomation).toHaveBeenCalledWith("a1", {
        target: { kind: "repo", project: "/remote-project", worktree: false },
      }),
    );
  });

  it("rebases a project-only edit onto the latest remote worktree setting", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.getAutomation.mockResolvedValue(
      automation({ target: { kind: "repo", project: "/repo", worktree: false } }),
    );
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));

    await user.clear(screen.getByLabelText("Project path"));
    await user.type(screen.getByLabelText("Project path"), "/local-project");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() =>
      expect(client.patchAutomation).toHaveBeenCalledWith("a1", {
        target: { kind: "repo", project: "/local-project", worktree: false },
      }),
    );
  });

  it("rebases a precheck timeout edit onto the latest remote command", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const opened = automation({ precheck: { cmd: "git status", timeout_secs: 30 } });
    client.listAutomations.mockResolvedValue({ automations: [opened] });
    client.getAutomation.mockResolvedValue(
      automation({ precheck: { cmd: "git diff --quiet", timeout_secs: 30 } }),
    );
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));

    await user.clear(screen.getByLabelText("Precheck timeout (seconds)"));
    await user.type(screen.getByLabelText("Precheck timeout (seconds)"), "45");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() =>
      expect(client.patchAutomation).toHaveBeenCalledWith("a1", {
        precheck: { cmd: "git diff --quiet", timeout_secs: 45 },
      }),
    );
  });

  it("rebases a precheck command edit onto the latest remote timeout", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const opened = automation({ precheck: { cmd: "git status", timeout_secs: 30 } });
    client.listAutomations.mockResolvedValue({ automations: [opened] });
    client.getAutomation.mockResolvedValue(
      automation({ precheck: { cmd: "git status", timeout_secs: 90 } }),
    );
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));

    await user.clear(screen.getByLabelText("Precheck command"));
    await user.type(screen.getByLabelText("Precheck command"), "git diff --check");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() =>
      expect(client.patchAutomation).toHaveBeenCalledWith("a1", {
        precheck: { cmd: "git diff --check", timeout_secs: 90 },
      }),
    );
  });

  it("keeps the edit busy while loading the latest baseline", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const latest = deferred<Automation>();
    client.getAutomation.mockReturnValue(latest.promise);
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));
    await user.type(screen.getByLabelText("Name"), " updated");

    await user.click(screen.getByRole("button", { name: "Save changes" }));
    const saving = screen.queryByRole("button", { name: "Saving…" });
    await act(async () => {
      latest.resolve(automation({ name: "standup updated" }));
      await latest.promise;
    });
    await waitFor(() => expect(client.patchAutomation).toHaveBeenCalled());
    expect(saving).not.toBeNull();
    expect(saving).toBeDisabled();
  });

  it("shows an actionable fresh-baseline error, restores save, and never patches", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.getAutomation.mockRejectedValue(new Error("daemon offline"));
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));
    await user.type(screen.getByLabelText("Name"), " local edit");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      /could not load the latest automation.*daemon offline.*retry save changes/i,
    );
    expect(screen.getByRole("button", { name: "Save changes" })).toBeEnabled();
    expect(client.patchAutomation).not.toHaveBeenCalled();
    expect(screen.getByLabelText("Name")).toHaveValue("standup local edit");
  });

  it("cleans up deleted history and does not close a different selected history", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const other = automation({ id: "a2", name: "other" });
    client.listAutomations
      .mockResolvedValueOnce({ automations: [automation(), other] })
      .mockResolvedValueOnce({ automations: [other] })
      .mockResolvedValue({ automations: [automation({ id: "a2", name: "other latest" })] });
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    const newAutomation = await screen.findByRole("button", { name: "New automation" });
    await user.click(screen.getByRole("button", { name: "History standup" }));
    expect(await screen.findByRole("dialog", { name: /standup run history/i })).toBeInTheDocument();

    await act(async () => {
      serverSendGlobal({ seq: 95, kind: "automation_changed", data: { automation_id: "a1" } });
    });
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(newAutomation.closest("[inert]")).toBeNull();
    await waitFor(() => expect(newAutomation).toHaveFocus());
    expect(newAutomation).toBeEnabled();

    await user.click(screen.getByRole("button", { name: "History other" }));
    expect(await screen.findByRole("dialog", { name: /other run history/i })).toBeInTheDocument();
    await act(async () => {
      serverSendGlobal({ seq: 96, kind: "automation_changed", data: { automation_id: "a2" } });
    });
    expect(
      await screen.findByRole("dialog", { name: /other latest run history/i }),
    ).toBeInTheDocument();
    expect(newAutomation.closest("[inert]")).not.toBeNull();
  });

  it.each(["create", "edit"] as const)(
    "focuses an enabled form control when deleted history closes over an open %s form",
    async (context) => {
      const user = userEvent.setup();
      const client = automationClientStub();
      const other = automation({ id: "a2", name: "other" });
      client.listAutomations
        .mockResolvedValueOnce({ automations: [automation(), other] })
        .mockResolvedValue({ automations: [other] });
      render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
      const newAutomation = await screen.findByRole("button", { name: "New automation" });
      await user.click(
        screen.getByRole("button", {
          name: context === "create" ? "New automation" : "Edit standup",
        }),
      );
      const form = screen.getByRole("form", {
        name: context === "create" ? "New automation form" : "Edit standup",
      });
      expect(newAutomation).toBeDisabled();

      await user.click(screen.getByRole("button", { name: "History standup" }));
      expect(
        await screen.findByRole("dialog", { name: /standup run history/i }),
      ).toBeInTheDocument();
      await act(async () => {
        serverSendGlobal({
          seq: context === "create" ? 97 : 98,
          kind: "automation_changed",
          data: { automation_id: "a1" },
        });
      });

      await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
      expect(newAutomation.closest("[inert]")).toBeNull();
      await waitFor(() => {
        const active = document.activeElement;
        expect(active).not.toBe(document.body);
        expect(active).not.toBe(newAutomation);
        expect(active).toBeEnabled();
        expect(form).toContainElement(active as HTMLElement);
      });
    },
  );

  it("shows a failed panel rerun inside history and allows a successful retry", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const failed = run({
      run_id: "failed-run",
      status: "failed",
      note: null,
      session_id: null,
    });
    const accepted = run({
      run_id: "rerun-accepted",
      status: "running",
      finished_at: null,
      note: null,
      session_id: null,
    });
    client.listAutomationRuns.mockResolvedValueOnce([failed]).mockResolvedValue([accepted]);
    client.rerunAutomationRun
      .mockRejectedValueOnce(new Error("server 409: only failed runs may be rerun"))
      .mockResolvedValueOnce(accepted);
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);

    await user.click(await screen.findByRole("button", { name: "History standup" }));
    const dialog = await screen.findByRole("dialog", { name: /standup run history/i });
    const retry = await within(dialog).findByRole("button", { name: "Rerun run failed-run" });
    await user.click(retry);

    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      /server 409: only failed runs may be rerun/i,
    );
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.getAllByRole("alert", { hidden: true })).toHaveLength(1);
    expect(retry).toBeEnabled();

    await user.click(retry);
    await waitFor(() => expect(client.rerunAutomationRun).toHaveBeenCalledTimes(2));
    expect(await screen.findByText(/run accepted: rerun-accepted/i)).toBeInTheDocument();
    await waitFor(() => expect(client.listAutomationRuns).toHaveBeenCalledTimes(2));
    expect(await within(dialog).findByText("running")).toBeInTheDocument();
    expect(within(dialog).queryByRole("alert")).not.toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: "Close run history" }));
    expect(screen.getByRole("status")).toHaveTextContent(/run accepted: rerun-accepted/i);
  });

  it("keeps an accepted panel rerun notice and refreshes history without an error", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const accepted = run({
      run_id: "rerun-accepted",
      status: "running",
      finished_at: null,
      note: null,
      session_id: null,
    });
    client.listAutomationRuns
      .mockResolvedValueOnce([run({ run_id: "failed-run", note: null, session_id: null })])
      .mockResolvedValueOnce([accepted]);
    client.rerunAutomationRun.mockResolvedValue(accepted);
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);

    await user.click(await screen.findByRole("button", { name: "History standup" }));
    const dialog = await screen.findByRole("dialog", { name: /standup run history/i });
    await user.click(await within(dialog).findByRole("button", { name: "Rerun run failed-run" }));

    expect(await screen.findByText(/run accepted: rerun-accepted/i)).toBeInTheDocument();
    await waitFor(() => expect(client.listAutomations).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(client.listAutomationRuns).toHaveBeenCalledTimes(2));
    expect(await within(dialog).findByText("running")).toBeInTheDocument();
    expect(within(dialog).queryByRole("alert")).not.toBeInTheDocument();
  });

  it("supports explicit precheck clearing on edit", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const existing = automation({ precheck: { cmd: "true", timeout_secs: 60 } });
    client.getAutomation.mockResolvedValue(existing);
    client.listAutomations.mockResolvedValue({
      automations: [existing],
    });
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Edit standup" }));
    await user.clear(screen.getByLabelText("Precheck command"));
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(client.patchAutomation).toHaveBeenCalledWith("a1", {
      precheck: null,
    });
  });

  it("deletes only after confirmation and refetches", async () => {
    const user = userEvent.setup();
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    const client = automationClientStub();
    render(<AutomationsPanel client={asClient(client)} onOpenSession={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: "Delete standup" }));
    expect(client.deleteAutomation).not.toHaveBeenCalled();
    confirm.mockReturnValue(true);
    await user.click(screen.getByRole("button", { name: "Delete standup" }));
    expect(client.deleteAutomation).toHaveBeenCalledWith("a1");
    confirm.mockRestore();
  });
});

describe("AutomationForm", () => {
  it("requires an independent yolo acknowledgement and clears it when leaving yolo", async () => {
    const user = userEvent.setup();
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    render(<AutomationForm onSubmit={onSubmit} onCancel={vi.fn()} />);
    await fillRequiredForm(user);
    await user.selectOptions(screen.getByLabelText("Permission mode"), "yolo");
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent(/confirm.*yolo/i);

    await user.click(screen.getByLabelText("I understand yolo allows unattended writes"));
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(onSubmit).toHaveBeenCalledWith(
      expect.objectContaining({ permission_mode: "yolo", allow_yolo: true, enabled: false }),
    );

    onSubmit.mockClear();
    await user.selectOptions(screen.getByLabelText("Permission mode"), "propose");
    expect(
      screen.queryByLabelText("I understand yolo allows unattended writes"),
    ).not.toBeInTheDocument();
    await user.selectOptions(screen.getByLabelText("Permission mode"), "yolo");
    expect(screen.getByLabelText("I understand yolo allows unattended writes")).not.toBeChecked();
  });

  it("requires yolo confirmation for edits and supports tagged targets and precheck", async () => {
    const user = userEvent.setup();
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    render(
      <AutomationForm
        initial={automation({ target: { kind: "workspace", path: "/workspace" } })}
        onSubmit={onSubmit}
        onCancel={vi.fn()}
      />,
    );
    await user.selectOptions(screen.getByLabelText("Target type"), "session");
    await user.clear(screen.getByLabelText("Target session id"));
    await user.type(screen.getByLabelText("Target session id"), "session-2");
    await user.type(screen.getByLabelText("Precheck command"), "git status");
    await user.selectOptions(screen.getByLabelText("Permission mode"), "yolo");
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(onSubmit).not.toHaveBeenCalled();
    await user.click(screen.getByLabelText("I understand yolo allows unattended writes"));
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(onSubmit).toHaveBeenCalledWith({
      target: { kind: "session", id: "session-2" },
      precheck: { cmd: "git status", timeout_secs: 60 },
      permission_mode: "yolo",
      allow_yolo: true,
    });
  });

  it("sends allow_yolo when editing an already-yolo automation after confirmation", async () => {
    const user = userEvent.setup();
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    const getAutomation = vi
      .fn()
      .mockResolvedValue(automation({ permission_mode: "yolo" }));
    const client = {
      ...automationClientStub(),
      getAutomation,
    };
    render(
      <AutomationForm
        initial={automation({ permission_mode: "yolo" })}
        client={asClient(client)}
        onSubmit={onSubmit}
        onCancel={vi.fn()}
      />,
    );
    await user.clear(screen.getByLabelText("Name"));
    await user.type(screen.getByLabelText("Name"), "renamed");
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent(/confirm.*yolo/i);

    await user.click(screen.getByLabelText("I understand yolo allows unattended writes"));
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(onSubmit).toHaveBeenCalledWith(
      expect.objectContaining({ name: "renamed", allow_yolo: true }),
    );
  });

  it("rejects an empty cron without counting it as five fields", async () => {
    const user = userEvent.setup();
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    render(<AutomationForm onSubmit={onSubmit} onCancel={vi.fn()} />);
    await fillRequiredForm(user);
    await user.clear(screen.getByLabelText("Cron expression"));
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(/five fields/i);
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("replaces a corrected target error with the next validation error", async () => {
    const user = userEvent.setup();
    render(<AutomationForm onSubmit={vi.fn()} onCancel={vi.fn()} />);
    await fillRequiredForm(user);
    await user.selectOptions(screen.getByLabelText("Target type"), "workspace");
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(/workspace path is required/i);
    await user.type(screen.getByLabelText("Workspace path"), "/workspace");
    await user.clear(screen.getByLabelText("Missed-run grace (minutes)"));
    await user.type(screen.getByLabelText("Missed-run grace (minutes)"), "-1");
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(/grace.*non-negative/i);
  });

  it("validates numeric bounds and a non-empty target before submitting", async () => {
    const user = userEvent.setup();
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    render(<AutomationForm onSubmit={onSubmit} onCancel={vi.fn()} />);
    await fillRequiredForm(user);
    await user.selectOptions(screen.getByLabelText("Target type"), "workspace");
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    expect(screen.getByRole("alert")).toHaveTextContent(/workspace path is required/i);

    await user.type(screen.getByLabelText("Workspace path"), "/workspace");
    expect(screen.getByLabelText("Workspace path")).toHaveValue("/workspace");
    expect(screen.getByLabelText("Target type")).toHaveValue("workspace");
    await user.clear(screen.getByLabelText("Missed-run grace (minutes)"));
    await user.type(screen.getByLabelText("Missed-run grace (minutes)"), "-1");
    expect(screen.getByLabelText("Missed-run grace (minutes)")).toHaveValue(-1);
    await user.click(screen.getByRole("button", { name: "Create automation" }));
    await waitFor(() =>
      expect(screen.getByRole("alert")).toHaveTextContent(/grace.*non-negative/i),
    );
    expect(onSubmit).not.toHaveBeenCalled();
  });
});

describe("RunHistory", () => {
  it("keeps the newest history response when an older request resolves last", async () => {
    const client = automationClientStub();
    const first = deferred<RunRecord[]>();
    const newest = deferred<RunRecord[]>();
    client.listAutomationRuns
      .mockReset()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => newest.promise);
    render(
      <RunHistory
        automationId="a1"
        client={asClient(client)}
        onRerun={vi.fn()}
        onOpenSession={vi.fn()}
      />,
    );

    await act(async () => {
      serverSendGlobal({
        seq: 93,
        kind: "automation_run_changed",
        data: { automation_id: "a1", run_id: "run-new" },
      });
    });
    await act(async () => {
      newest.resolve([run({ run_id: "latest", status: "succeeded" })]);
      await newest.promise;
    });
    expect(await screen.findByText("succeeded")).toBeInTheDocument();

    await act(async () => {
      first.resolve([run({ run_id: "stale", status: "failed" })]);
      await first.promise;
    });
    expect(screen.getByText("succeeded")).toBeInTheDocument();
    expect(screen.queryByText("failed")).not.toBeInTheDocument();
  });

  it("ignores an older history failure after a newer refresh succeeds", async () => {
    const client = automationClientStub();
    const first = deferred<RunRecord[]>();
    const newest = deferred<RunRecord[]>();
    client.listAutomationRuns
      .mockReset()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => newest.promise);
    render(
      <RunHistory
        automationId="a1"
        client={asClient(client)}
        onRerun={vi.fn()}
        onOpenSession={vi.fn()}
      />,
    );

    await act(async () => {
      serverSendGlobal({
        seq: 94,
        kind: "automation_run_changed",
        data: { automation_id: "a1", run_id: "run-new" },
      });
    });
    await act(async () => {
      newest.resolve([run({ run_id: "latest", status: "succeeded" })]);
      await newest.promise;
    });
    expect(await screen.findByText("succeeded")).toBeInTheDocument();

    await act(async () => {
      first.reject(new Error("stale history error"));
      await Promise.resolve();
    });
    expect(screen.getByText("succeeded")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("reads back the current history after a websocket reconnect", async () => {
    const client = automationClientStub();
    client.listAutomationRuns
      .mockResolvedValueOnce([run({ status: "running", finished_at: null })])
      .mockResolvedValueOnce([run({ run_id: "after-reconnect", status: "succeeded" })]);
    render(
      <RunHistory
        automationId="a1"
        client={asClient(client)}
        onRerun={vi.fn()}
        onOpenSession={vi.fn()}
      />,
    );
    expect(await screen.findByText("running")).toBeInTheDocument();

    await act(async () => {
      for (const callback of wsTest.reconnectHandlers) callback();
    });
    expect(await screen.findByText("succeeded")).toBeInTheDocument();
    expect(client.listAutomationRuns).toHaveBeenCalledTimes(2);
  });

  it("shows records and only reruns failed or cancelled daemon runs", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    client.listAutomationRuns.mockResolvedValue([
      run(),
      run({
        run_id: "run-old",
        status: "succeeded",
        flags: [],
        note: null,
        worktree_path: null,
        session_id: null,
      }),
    ]);
    const onOpenSession = vi.fn().mockResolvedValue(undefined);
    const onRerun = vi.fn().mockResolvedValue(undefined);
    render(
      <RunHistory
        automationId="a1"
        client={asClient(client)}
        onRerun={onRerun}
        onOpenSession={onOpenSession}
      />,
    );
    expect(await screen.findByText(/missed_catchup/)).toBeInTheDocument();
    expect(screen.getByText(/boom/)).toBeInTheDocument();
    expect(screen.getByText("/repo/.worktrees/automation-a1")).toBeInTheDocument();
    expect(screen.getAllByText(/2026-12-29T09:00:00Z/).length).toBeGreaterThan(0);
    expect(screen.getByRole("button", { name: "Rerun run run-new" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Rerun run run-old" })).not.toBeInTheDocument();

    await user.click(screen.getByRole("link", { name: /open session session-1/i }));
    expect(client.loadSession).toHaveBeenCalledWith("session-1");
    await waitFor(() => expect(onOpenSession).toHaveBeenCalledWith({ id: "session-1" }));
    await user.click(screen.getByRole("button", { name: "Rerun run run-new" }));
    expect(onRerun).toHaveBeenCalledWith("run-new");
  });

  it("forwards rerun through the panel callback without claiming success", async () => {
    const user = userEvent.setup();
    const client = automationClientStub();
    const onRerun = vi.fn().mockRejectedValue(new Error("only failed runs may rerun"));
    render(
      <RunHistory
        automationId="a1"
        client={asClient(client)}
        onRerun={onRerun}
        onOpenSession={vi.fn()}
      />,
    );
    await user.click(await screen.findByRole("button", { name: "Rerun run run-new" }));
    expect(onRerun).toHaveBeenCalledWith("run-new");
    expect(await screen.findByRole("alert")).toHaveTextContent("only failed runs may rerun");
    expect(screen.queryByText(/rerun accepted/i)).not.toBeInTheDocument();
  });

  it("refreshes only its matching history event and removes its subscription", async () => {
    const client = automationClientStub();
    const view = render(
      <RunHistory
        automationId="a1"
        client={asClient(client)}
        onRerun={vi.fn()}
        onOpenSession={vi.fn()}
      />,
    );
    expect(await screen.findByText("failed")).toBeInTheDocument();
    const before = client.listAutomationRuns.mock.calls.length;
    await act(async () => {
      serverSendGlobal({
        seq: 2,
        kind: "automation_run_changed",
        data: { automation_id: "other", run_id: "run-other" },
      });
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(client.listAutomationRuns).toHaveBeenCalledTimes(before);
    await act(async () => {
      serverSendGlobal({
        seq: 2,
        kind: "automation_run_changed",
        data: { automation_id: "a1", run_id: "run-new" },
      });
    });
    await waitFor(() => expect(client.listAutomationRuns).toHaveBeenCalledTimes(before + 1));
    view.unmount();
    expect(wsTest.globalHandlers.size).toBe(0);
  });
});

describe("AutomationsPanel real HTTP integration", () => {
  it("uses the real DaemonClient for list, run acceptance, and run history", async () => {
    const user = userEvent.setup();
    const item = automation();
    const record = run({ status: "succeeded" });
    const fetchSpy = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url === "/__daemon-info") return new Response("not found", { status: 404 });
      if (url === "/api/v1/automations") return Response.json({ automations: [item] });
      if (url === "/api/v1/automations/a1/run" && init?.method === "POST")
        return Response.json({ ...record, run_id: "manual-1", status: "running" }, { status: 202 });
      if (url === "/api/v1/automations/a1/runs?limit=100") return Response.json([record]);
      return new Response("not found", { status: 404 });
    });
    vi.stubGlobal("fetch", fetchSpy);
    render(<AutomationsPanel client={new DaemonClient()} onOpenSession={vi.fn()} />);

    expect(await screen.findByText("standup")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Run now standup" }));
    expect(await screen.findByText(/run accepted: manual-1/i)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "History standup" }));
    expect(await screen.findByRole("dialog", { name: /standup run history/i })).toBeInTheDocument();
    expect(await screen.findByText("succeeded")).toBeInTheDocument();
    expect(fetchSpy.mock.calls.map((call) => String(call[0]))).toContain(
      "/api/v1/automations/a1/runs?limit=100",
    );
  });
});

// Type-level use also guards the request/response split used by panel callbacks.
const input: AutomationInput = {
  name: "type check",
  when: { kind: "now" },
  prompt: "check",
  target: { kind: "workspace", path: "/tmp" },
};
const patch: AutomationPatch = { precheck: null };
void input;
void patch;
