/** 最长路径分层（plan 校验保证无环）。分层结果与渲染方向无关：
 * 横向还是竖向由 PlanGraph 的 layout prop 决定。 */
export function assignLayers(
  nodes: { id: string }[],
  edges: { from: string; to: string }[],
): Map<string, number> {
  const layer = new Map(nodes.map((n) => [n.id, 0]));
  for (let i = 0; i < nodes.length; i += 1) {
    let changed = false;
    for (const e of edges) {
      const next = (layer.get(e.from) ?? 0) + 1;
      if (next > (layer.get(e.to) ?? 0)) {
        layer.set(e.to, next);
        changed = true;
      }
    }
    if (!changed) break;
  }
  return layer;
}
