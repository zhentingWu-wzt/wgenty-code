import { Info } from "lucide-react";
import type { RuntimeNotice } from "../../state/sessionStore";
import { cn } from "../../lib/utils";

/**
 * Collapsed notice row for runtime-injected user messages (`<system-reminder>`,
 * steered deliveries, `<child-results>`, auto-continue/compaction bridges).
 *
 * TUI drops these from its display track entirely; web folds them into one
 * collapsed row so the replayed timeline stays readable while the injection
 * remains discoverable (expand to read the raw body). Without this, a reload
 * rendered the full injected text as a normal user bubble.
 */
export function RuntimeNoticeCard({ notice }: { notice: RuntimeNotice }) {
  const singleLine = countLines(notice.body) <= 1;
  return (
    <details
      className={cn(
        "overflow-hidden rounded-md border border-border border-l-[3px] border-l-muted-foreground",
        "text-[12px] open:bg-card",
      )}
      data-notice-kind={notice.kind}
    >
      <summary className="flex cursor-pointer items-center gap-2 px-2.5 py-1.5 text-[12px] select-none">
        <Info size={12} className="shrink-0 text-muted-foreground" />
        <span className="shrink-0 font-medium text-foreground">{notice.title}</span>
        {!singleLine && (
          <span className="ml-auto shrink-0 text-[10px] text-muted-foreground">runtime</span>
        )}
      </summary>
      <div className="border-t border-border px-2.5 pb-2">
        <pre className="mt-1.5 max-h-56 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-muted-foreground">
          {notice.body}
        </pre>
      </div>
    </details>
  );
}

function countLines(s: string): number {
  return s.length === 0 ? 0 : s.split("\n").length;
}
