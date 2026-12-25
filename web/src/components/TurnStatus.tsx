import { useEffect, useState, useSyncExternalStore } from "react";
import { Terminal } from "lucide-react";
import { useSessionManager } from "../state/sessionManager";
import { useUiStore } from "../state/uiStore";
import { isBackgroundTaskLive, type BackgroundTask } from "../state/sessionStore";
import { deriveTurnVisual, formatDuration, phaseLabel, SPINNER, SPINNER_MS } from "./statusPhase";
import { formatMs } from "../features/chat/backgroundTaskFormat";

/**
 * Turn-status strip — the phase segment ONLY (spinner + label + elapsed,
 * awaiting-decision / error variants), pinned directly above the input box
 * where the user's eyes already are. Connection, workspace root, and context
 * usage stay in the bottom StatusBar; model and permission controls sit in
 * the chip row below this strip. This strip carries the live turn state, mirrored by the
 * Composer's tinted frame. Renders the same labels as
 * src/tui/components/status.rs so both frontends read identically.
 */
export function TurnStatus() {
  const activeStore = useSessionManager((s) =>
    s.activeId ? (s.entries[s.activeId]?.store ?? null) : null,
  );
  const activeStatus = useSessionManager((s) =>
    s.activeId ? s.entries[s.activeId]?.status : undefined,
  );
  const isRunning = activeStatus === "running" || activeStatus === "awaiting_approval";

  const agentPhase = useSyncExternalStore(
    activeStore?.subscribe ?? noopSubscribe,
    () => activeStore?.getState().agentPhase ?? null,
  );
  const hasQuestion = useSyncExternalStore(
    activeStore?.subscribe ?? noopSubscribe,
    () => activeStore?.getState().pendingQuestion !== null,
  );
  const turnStartedAt = useSyncExternalStore(
    activeStore?.subscribe ?? noopSubscribe,
    () => activeStore?.getState().turnStartedAt ?? null,
  );
  // Error persists until the next send (lastError semantics) — NOT the
  // agentPhase, which the runner clears in its finally block.
  const hasError = useSyncExternalStore(
    activeStore?.subscribe ?? noopSubscribe,
    () => activeStore?.getState().lastError !== null,
  );
  const backgroundTasks = useSyncExternalStore(
    activeStore?.subscribe ?? noopSubscribe,
    () => activeStore?.getState().backgroundTasks ?? EMPTY_TASKS,
  );
  const runningTasks = backgroundTasks.filter(isBackgroundTaskLive);

  // Priority: awaiting decision > error > busy (per-phase hue) > idle.
  const awaitingDecision = activeStatus === "awaiting_approval";
  const visual = deriveTurnVisual({
    awaitingDecision,
    hasError,
    isRunning,
    agentPhase,
  });
  const busy = visual.kind === "busy" && agentPhase !== null;

  // Spinner frames + elapsed seconds advance on one 100ms tick while a turn
  // is busy (spinner needs the cadence; elapsed just rides along). Both are
  // computed in the effect — render stays pure.
  const [tick, setTick] = useState(0);
  const [elapsed, setElapsed] = useState(0);
  useEffect(() => {
    if (!busy || turnStartedAt === null) return;
    const id = setInterval(() => {
      setTick((t) => (t + 1) % 1_000_000);
      setElapsed(Math.max(0, Math.floor((Date.now() - turnStartedAt) / 1000)));
    }, SPINNER_MS);
    return () => clearInterval(id);
  }, [busy, turnStartedAt]);

  // Longest-running live background task drives the "(12s)" hint next to the
  // badge. Its own 1s clock keeps advancing after the turn ends (background
  // commands outlive the turn that started them).
  const oldestLive = runningTasks.reduce<number | null>(
    (min, t) => (min === null || t.startedAt < min ? t.startedAt : min),
    null,
  );
  const [bgNow, setBgNow] = useState(() => Date.now());
  useEffect(() => {
    if (oldestLive === null) return;
    // Prime asynchronously (never synchronously in the effect body) so a
    // newly-started task does not show a stale clock for the first second.
    const prime = setTimeout(() => setBgNow(Date.now()), 0);
    const id = setInterval(() => setBgNow(Date.now()), 1000);
    return () => {
      clearTimeout(prime);
      clearInterval(id);
    };
  }, [oldestLive]);
  const toggleRightPanel = useUiStore((s) => s.toggleRightPanel);

  return (
    <div
      className="flex h-6 shrink-0 items-center gap-2 border-t border-border bg-background px-3 text-[11px] text-muted-foreground"
      role="status"
      aria-label="Turn status"
    >
      {awaitingDecision ? (
        <span className={visual.text}>{hasQuestion ? "Question" : "Permission required"}</span>
      ) : visual.kind === "error" ? (
        <span className={visual.text}>✗ Error</span>
      ) : busy && agentPhase ? (
        <span className={`flex items-center gap-1 ${visual.text}`}>
          <span aria-hidden className="inline-block w-3 text-center">
            {SPINNER[tick % SPINNER.length]}
          </span>
          {phaseLabel(agentPhase)}
          {turnStartedAt !== null && (
            <span className="text-muted-foreground">({formatDuration(elapsed)})</span>
          )}
        </span>
      ) : (
        <span className={visual.text}>● Ready</span>
      )}
      {runningTasks.length > 0 && oldestLive !== null && (
        <button
          type="button"
          onClick={() => toggleRightPanel("background")}
          title="查看后台任务"
          data-testid="turn-status-background"
          className="ml-auto flex items-center gap-1 rounded-sm px-1.5 py-0.5 font-mono text-[10px] text-primary transition-colors hover:bg-accent"
        >
          <Terminal size={11} />
          <span>
            {runningTasks.length} background · {formatMs(Math.max(0, bgNow - oldestLive))}
          </span>
        </button>
      )}
    </div>
  );
}

const noopSubscribe = () => () => {};
const EMPTY_TASKS: BackgroundTask[] = [];
