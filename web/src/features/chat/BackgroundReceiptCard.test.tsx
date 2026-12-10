import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { BackgroundReceiptCard } from "./BackgroundReceiptCard";

const entry = (
  task_id: string,
  over: Partial<Parameters<typeof BackgroundReceiptCard>[0]["results"][number]> = {},
) => ({
  task_id,
  command: `echo ${task_id}`,
  exit_code: 0,
  success: true,
  stdout: "ok",
  stderr: "",
  ...over,
});

describe("BackgroundReceiptCard", () => {
  it("renders one collapsed row per task with id, command and exit code", () => {
    render(
      <BackgroundReceiptCard
        results={[entry("bg_1"), entry("bg_2", { exit_code: 1, success: false })]}
      />,
    );
    expect(screen.getByText("bg_1")).toBeInTheDocument();
    expect(screen.getByText("bg_2")).toBeInTheDocument();
    expect(screen.getByText("exit 0")).toBeInTheDocument();
    expect(screen.getByText("exit 1")).toBeInTheDocument();
    // Collapsed by default (jsdom does not implement <details> visibility):
    // assert via the open attribute instead of text absence.
    const rows = document.querySelectorAll("details[data-task-id]");
    expect(rows).toHaveLength(2);
    rows.forEach((r) => expect((r as HTMLDetailsElement).open).toBe(false));
  });

  it("never renders the serialized payload", () => {
    const results = [entry("bg_1")];
    render(<BackgroundReceiptCard results={results} />);
    expect(screen.queryByText(JSON.stringify(results))).not.toBeInTheDocument();
  });
});
