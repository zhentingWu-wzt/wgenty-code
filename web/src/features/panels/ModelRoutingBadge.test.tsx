/**
 * ModelRoutingBadge 测试：
 * - TierBadge：tier 为 null 时不渲染；light/medium/heavy 渲染对应徽章文本，
 *   且使用不表达好/坏语义的中性档位配色（bg-muted / text-muted-foreground，
 *   不使用 danger / warning / success 等状态色）。
 * - CrossProviderTag：渲染跨厂商警示小标签，title 为中文说明，
 *   并带与 title 一致的完整 aria-label。
 * - ReturnedToSessionTag：渲染"已回归"小标签，title 为中文说明，
 *   并带与 title 一致的完整 aria-label。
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

  it.each(["light", "medium", "heavy"] as const)(
    "tier=%s 使用中性档位配色，不表达危险或失败语义",
    (tier) => {
      render(<TierBadge tier={tier} />);
      const badge = screen.getByText(tier);
      expect(badge.className).toContain("bg-muted");
      expect(badge.className).toContain("text-muted-foreground");
      expect(badge.className).not.toMatch(/danger|warning|success/);
    },
  );
});

describe("CrossProviderTag", () => {
  it("渲染跨厂商警示标签并带中文 title 说明与完整 aria-label", () => {
    render(<CrossProviderTag />);
    const tag = screen.getByText("跨厂商");
    expect(tag).toBeInTheDocument();
    const title = tag.getAttribute("title");
    expect(title).toContain("厂商");
    // aria-label 与 title 说明一致、完整，供辅助技术朗读
    expect(tag).toHaveAttribute("aria-label", title);
  });
});

describe("ReturnedToSessionTag", () => {
  it("渲染已回归标签并带中文 title 说明与完整 aria-label", () => {
    render(<ReturnedToSessionTag />);
    const tag = screen.getByText("已回归");
    expect(tag).toBeInTheDocument();
    const title = tag.getAttribute("title");
    expect(title).toContain("会话");
    expect(tag).toHaveAttribute("aria-label", title);
  });
});
