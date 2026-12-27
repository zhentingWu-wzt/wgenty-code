import { useSessionStore } from "../../state/sessionContext";

/**
 * Terminal-style card for one daemon-owned `!` shell command. Reads the live
 * block from `shellBlocks[generation]` so chunk appends re-render without
 * touching the message list. Status line mirrors the TUI block: `^C` when the
 * user interrupted it, `[exit code N]` otherwise (`[terminated by signal]`
 * when killed by a signal), plus the cwd reset notice when present.
 */
export function ShellBlockCard({ generation }: { generation: number }) {
  const block = useSessionStore((s) => s.shellBlocks[String(generation)]);
  if (!block) return null;
  const status = block.running
    ? null
    : block.cancelled
      ? "^C"
      : // 对齐 TUI（spec 4.6）：零退出码不显示，避免噪音；仅当整块除头部外
        // 无任何输出时补「无输出」提示；非零才显示 [exit code N]。
        block.exitCode === 0
        ? null
        : block.exitCode !== null
          ? `[exit code ${block.exitCode}]`
          : "[terminated by signal]";
  const noOutput = !block.running && block.exitCode === 0 && !block.content;
  return (
    <div className="w-full rounded-md border border-border bg-muted/30 font-mono text-[12px]">
      <div className="flex items-center gap-2 border-b border-border px-3 py-1 text-muted-foreground">
        <span className="select-none">$</span>
        <span className="truncate">{block.command}</span>
        {block.running && <span className="ml-auto animate-pulse text-primary">running…</span>}
      </div>
      <pre className="max-h-80 overflow-auto px-3 py-2 whitespace-pre-wrap [overflow-wrap:anywhere]">
        {block.content || (noOutput ? "(no output)" : "")}
      </pre>
      {status && <div className="px-3 pb-2 text-muted-foreground">{status}</div>}
      {block.cwdReset && (
        <div className="px-3 pb-2 text-warning">Shell cwd was reset to {block.cwdReset}</div>
      )}
    </div>
  );
}
