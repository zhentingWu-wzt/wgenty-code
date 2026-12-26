/** Cost display shared by the stats page and session view. Unknown pricing is
 *  an explicit em dash — distinct from a known `$0`. */
export function formatUsageCost(cost: number | null): string {
  return cost === null ? "—" : `$${cost.toFixed(6)}`;
}
