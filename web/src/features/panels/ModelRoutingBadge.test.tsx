/**
 * ModelRoutingBadge 测试：
 * - TierBadge：tier 为 null 时不渲染；light/medium/heavy 渲染对应徽章文本。
 * - CrossProviderTag：渲染跨厂商警示小标签，title 为中文说明。
 * - ReturnedToSessionTag：渲染"已回归"小标签，title 为中文说明。
 */
import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { TierBadge, CrossProviderTag, ReturnedToSessionTag } from "./ModelRoutingBadge";

describe("TierBadge", () => {
  it("tier 为 null 时不渲染任何内容", () => {
    const { container } = render(<TierBadge tier={null} />);
    expect(container).toBeEmptyDOMElement();
  });

  it.each(["light", "medium", "heavy"] as const)("tier=%s 渲染对应徽章文本", (tier) => {
    render(<TierBadge tier={tier} />);
    expect(screen.getByText(tier)).toBeInTheDocument();
  });
});

describe("CrossProviderTag", () => {
  it("渲染跨厂商警示标签并带中文 title 说明", () => {
    render(<CrossProviderTag />);
    const tag = screen.getByText(/跨厂商/);
    expect(tag).toBeInTheDocument();
    expect(tag).toHaveAttribute("title", expect.stringMatching(/./));
    expect(tag.getAttribute("title")).toContain("厂商");
  });
});

describe("ReturnedToSessionTag", () => {
  it("渲染已回归标签并带中文 title 说明", () => {
    render(<ReturnedToSessionTag />);
    const tag = screen.getByText(/已回归/);
    expect(tag).toBeInTheDocument();
    expect(tag.getAttribute("title")).toContain("会话");
  });
});
