import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";

import { SessionStoreContext } from "../../state/sessionContext";
import { createSessionStore, type SessionStore } from "../../state/sessionStore";
import { ShellBlockCard } from "./ShellBlockCard";

/** 用两条事件驱动 store 到目标状态：建块（空 chunk 回执，F1）+ 终态。 */
function seedFinished(
  command: string,
  terminal: { exit_code: number | null; cancelled?: boolean; cwd_reset?: string | null },
): SessionStore {
  const store = createSessionStore();
  store.getState().applyShellOutput({
    generation: 1,
    command,
    chunk: "",
    exit_code: null,
    cancelled: false,
    cwd_reset: null,
    seq: 1,
  });
  store.getState().applyShellOutput({
    generation: 1,
    command,
    chunk: "",
    exit_code: terminal.exit_code,
    cancelled: terminal.cancelled ?? false,
    cwd_reset: terminal.cwd_reset ?? null,
    seq: 2,
  });
  return store;
}

function renderCard(store: SessionStore) {
  return render(
    <SessionStoreContext.Provider value={store}>
      <ShellBlockCard generation={1} />
    </SessionStoreContext.Provider>,
  );
}

describe("ShellBlockCard", () => {
  it("renders the $ command header and live output while running", () => {
    const store = createSessionStore();
    store.getState().applyShellOutput({
      generation: 1,
      command: "sleep 30",
      chunk: "",
      exit_code: null,
      cancelled: false,
      cwd_reset: null,
      seq: 1,
    });
    renderCard(store);
    expect(screen.getByText("$")).toBeInTheDocument();
    expect(screen.getByText("sleep 30")).toBeInTheDocument();
    expect(screen.getByText("running…")).toBeInTheDocument();
  });

  it("zero exit with no output: shows (no output) and NO exit-code line", () => {
    renderCard(seedFinished("true", { exit_code: 0 }));
    expect(screen.getByText("(no output)")).toBeInTheDocument();
    expect(screen.queryByText("[exit code 0]")).not.toBeInTheDocument();
  });

  it("zero exit with output: shows the output, no placeholder, no exit-code line", () => {
    const store = createSessionStore();
    store.getState().applyShellOutput({
      generation: 1,
      command: "echo hi",
      chunk: "",
      exit_code: null,
      cancelled: false,
      cwd_reset: null,
      seq: 1,
    });
    store.getState().applyShellOutput({
      generation: 1,
      command: "echo hi",
      chunk: "hi\n",
      exit_code: 0,
      cancelled: false,
      cwd_reset: null,
      seq: 2,
    });
    renderCard(store);
    expect(screen.getByText("hi")).toBeInTheDocument();
    expect(screen.queryByText("(no output)")).not.toBeInTheDocument();
    expect(screen.queryByText("[exit code 0]")).not.toBeInTheDocument();
  });

  it("non-zero exit: shows [exit code N] instead of (no output)", () => {
    renderCard(seedFinished("false", { exit_code: 1 }));
    expect(screen.getByText("[exit code 1]")).toBeInTheDocument();
    expect(screen.queryByText("(no output)")).not.toBeInTheDocument();
  });

  it("cancelled: shows ^C (priority over the exit code)", () => {
    renderCard(seedFinished("sleep 30", { exit_code: null, cancelled: true }));
    expect(screen.getByText("^C")).toBeInTheDocument();
    expect(screen.queryByText(/\[exit code/)).not.toBeInTheDocument();
  });

  it("killed by a signal (terminal, exit_code null, not cancelled): [terminated by signal]", () => {
    // daemon 对信号死亡的终态事件与空流式 chunk 同构（exit_code=null、未取消、
    // 空 chunk），store 尚未做 TUI 的 signal-death 推断——这里直接播种该终态
    // 以锁定 Card 的渲染契约（store 侧缺口见 task-8 报告）。
    const store = seedFinished("kill -9 $$", { exit_code: null, cancelled: false });
    store.setState({
      shellBlocks: {
        "1": { ...store.getState().shellBlocks["1"], running: false },
      },
    });
    renderCard(store);
    expect(screen.getByText("[terminated by signal]")).toBeInTheDocument();
  });

  it("cwd_reset: appends the reset notice", () => {
    renderCard(seedFinished("cd /", { exit_code: 0, cwd_reset: "/repo" }));
    expect(screen.getByText("Shell cwd was reset to /repo")).toBeInTheDocument();
  });

  it("unknown generation renders nothing", () => {
    const { container } = render(
      <SessionStoreContext.Provider value={createSessionStore()}>
        <ShellBlockCard generation={99} />
      </SessionStoreContext.Provider>,
    );
    expect(container).toBeEmptyDOMElement();
  });
});
