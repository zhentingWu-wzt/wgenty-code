import type { ModelTier } from "../../api/types";
import { cn } from "../../lib/utils";

/** 模型档位徽章：tier 为 null 时不渲染；否则以小徽章展示档位。 */
export function TierBadge({ tier }: { tier: ModelTier | null }) {
  if (tier === null) return null;
  return (
    <span
      className={cn(
        "rounded-sm px-1 py-0.5 text-[10px] uppercase",
        tier === "heavy" && "bg-danger/20 text-danger",
        tier === "medium" && "bg-warning/20 text-warning",
        tier === "light" && "bg-success/20 text-success",
      )}
    >
      {tier}
    </span>
  );
}

/** 跨厂商警示标签：路由选择了与会话当前厂商不同的厂商时展示。 */
export function CrossProviderTag() {
  return (
    <span
      className="rounded-sm bg-warning/20 px-1 py-0.5 text-[10px] text-warning"
      title="本次路由跨厂商：所选模型来自与会话当前不同的厂商，可能存在兼容性差异"
    >
      跨厂商
    </span>
  );
}

/** 已回归标签：路由结果回归到会话已锁定的模型时展示。 */
export function ReturnedToSessionTag() {
  return (
    <span
      className="rounded-sm bg-success/20 px-1 py-0.5 text-[10px] text-success"
      title="已回归：本次路由回归到会话已锁定的模型，未发生厂商切换"
    >
      已回归
    </span>
  );
}
