import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { RuntimeNoticeCard } from "./RuntimeNoticeCard";

describe("RuntimeNoticeCard", () => {
  it("renders the title on a collapsed row; body hidden until expanded", () => {
    render(
      <RuntimeNoticeCard
        notice={{
          kind: "guidance",
          title: "运行时提示",
          body: "<system-reminder>\nmalformed JSON arguments\n</system-reminder>",
        }}
      />,
    );
    expect(screen.getByText("运行时提示")).toBeInTheDocument();
    const el = document.querySelector("details[data-notice-kind='guidance']");
    expect(el).not.toBeNull();
    expect((el as HTMLDetailsElement).open).toBe(false);
  });
});
