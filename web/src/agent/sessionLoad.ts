/**
 * Lossless conversion of a saved session's wire messages into display
 * messages. Lives outside SessionList.tsx so the component file only exports
 * components (react-refresh) and the mapping stays unit-testable in isolation.
 */
import type { ExecuteToolResponse, SessionMessage } from "../api/types";
import type { ToolExecution } from "./types";
import { isSteeredUserMessage, stripSteeredUserMessage } from "./steering";
import type {
  BackgroundTaskResultEntry,
  DisplayMessage,
  RuntimeNotice,
} from "../state/sessionStore";

/**
 * Classify a runtime-injected user message (producers, all in src/):
 * - `<system-reminder>…</system-reminder>` — JSON-parse-error guidance
 *   (`agent/runtime/loop_.rs`).
 * - `<steered-user-message>…` — a queued message steered into the active
 *   run (`daemon/run_loop.rs` SteerInbox).
 * - `<child-results>…` — subagent synthesis delivery (`daemon/run_loop.rs`
 *   structured_task_group_continuation; TUI agent/mod.rs uses the same tag).
 * - `Continue exactly where it stopped…` / `Conversation history was just
 *   compacted…` — auto-continue after token-limit truncation and the
 *   post-compaction bridge (`agent/runtime/loop_.rs`, `compaction.rs`).
 *
 * TUI keeps all of these out of its display track (they never enter
 * `ui_messages`); web shows them as a collapsed notice row so the timeline
 * stays readable without hiding the fact that an injection happened.
 */
function parseRuntimeNotice(content: string): RuntimeNotice | null {
  const text = content.trim();
  if (text.startsWith("<system-reminder>")) {
    return { kind: "guidance", title: "运行时提示", body: text };
  }
  if (isSteeredUserMessage(text)) {
    // The body shows only what the user typed (the envelope + model-facing
    // instruction tail are stripped), so the expandable card is readable
    // instead of dumping the raw wrapper.
    return {
      kind: "steered",
      title: "用户即时消息（注入运行中回合）",
      body: stripSteeredUserMessage(text),
    };
  }
  if (text.startsWith("<child-results>")) {
    return { kind: "child-results", title: "子代理结果投递", body: text };
  }
  // Exact-match producers (loop_.rs auto-continue / compaction.rs bridge):
  // prefix-match the stable openings, not full sentences, so wording tweaks
  // on the Rust side don't silently un-hide them.
  if (text.startsWith("Your previous response was cut off")) {
    return { kind: "continuation", title: "输出截断自动续写", body: text };
  }
  if (text.startsWith("Conversation history was just compacted")) {
    return { kind: "continuation", title: "上下文已压缩", body: text };
  }
  // Legacy-repair demotion (api/types.rs): an orphan tool result whose
  // pairing was lost on restore becomes a bracketed user message.
  if (text.startsWith("[Previous tool result, pairing lost on restore:")) {
    return { kind: "guidance", title: "孤立工具结果（恢复降级）", body: text };
  }
  return null;
}

/**
 * Split a reminder-prepended user message: the daemon persists
 * `<system-reminder>…</system-reminder>\n\n<user text>` as ONE message
 * (run_loop.rs prepends the reminder to the seed user turn). Strip the
 * leading block (it folds into the notice) and keep the trailing user text
 * as the rendered bubble content — never hide the user's own words.
 */
function stripLeadingReminder(content: string): string {
  const text = content.trimStart();
  if (!text.startsWith("<system-reminder>")) return content;
  const close = text.indexOf("</system-reminder>");
  if (close < 0) return content;
  return text.slice(close + "</system-reminder>".length).trim();
}

// Module-level counter for loaded-history message ids (same pattern as
// sessionStore's genId; avoids impure Math.random in component scope).
let loadedCounter = 0;
const loadedId = (): string => `loaded-${++loadedCounter}`;

/** Sentinel for a tool call whose result never arrived in the saved history. */
const MISSING_RESULT = "tool result missing from saved history";

/**
 * Parse the daemon's structured background continuation message. The payload
 * is `{"type":"background_task_results","results":[<BackgroundResult>…]}`
 * with `session_id` on each entry (see `structured_background_continuation`
 * in src/daemon/run_loop.rs). Returns `null` for anything else — including a
 * malformed body, which falls back to plain-text rendering.
 */
function parseBackgroundReceipt(raw: unknown): BackgroundTaskResultEntry[] | null {
  if (typeof raw !== "string" || raw.length === 0) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null) return null;
  const o = parsed as Record<string, unknown>;
  if (o["type"] !== "background_task_results") return null;
  if (!Array.isArray(o["results"])) return null;
  const results: BackgroundTaskResultEntry[] = [];
  for (const item of o["results"]) {
    if (typeof item !== "object" || item === null) return null;
    const r = item as Record<string, unknown>;
    if (typeof r["task_id"] !== "string" || r["task_id"].length === 0) return null;
    results.push({
      task_id: r["task_id"],
      command: typeof r["command"] === "string" ? r["command"] : "",
      exit_code: typeof r["exit_code"] === "number" ? r["exit_code"] : null,
      success: typeof r["success"] === "boolean" ? r["success"] : undefined,
      stdout: typeof r["stdout"] === "string" ? r["stdout"] : undefined,
      stderr: typeof r["stderr"] === "string" ? r["stderr"] : undefined,
      duration_ms: typeof r["duration_ms"] === "number" ? r["duration_ms"] : null,
      sandbox_bypassed:
        typeof r["sandbox_bypassed"] === "boolean" ? r["sandbox_bypassed"] : undefined,
    });
  }
  return results;
}

/**
 * Flatten a non-string `error`/`content` field to text. Older daemon builds
 * persisted structured errors (Rust `ToolError` → `{code, message}` objects)
 * in place of the string the wire type promises; rendering those raw crashes
 * React ("objects are not valid as a React child"), so coerce here.
 */
function toText(v: unknown): string | undefined {
  if (typeof v === "string") return v;
  if (v === null || v === undefined) return undefined;
  if (typeof v === "object") {
    const o = v as Record<string, unknown>;
    if (typeof o.message === "string") {
      return typeof o.code === "string" ? `${o.message} (${o.code})` : o.message;
    }
    return JSON.stringify(v, null, 2);
  }
  return String(v);
}

/**
 * Best-effort reconstruction of an `ExecuteToolResponse` from a stored tool
 * message content. The daemon persists tool results as
 * `JSON.stringify(exec.response)`, so JSON.parse usually recovers the original
 * shape; anything else is wrapped as plain-text content. Never throws.
 */
function parseToolResponse(raw: unknown): ExecuteToolResponse {
  if (typeof raw === "string" && raw.length > 0) {
    try {
      const parsed = JSON.parse(raw) as unknown;
      if (parsed !== null && typeof parsed === "object") {
        const o = parsed as Record<string, unknown>;
        // Bare-answer JSON shape (e.g. `{"selected":["A"]}` from
        // ask_user_question, persisted by loop_.rs without the
        // ExecuteToolResponse wrapper): neither `content` nor `success` exists.
        // Spreading alone would coerce content to undefined (toText of a
        // missing key), losing the answer on replay — keep the original string
        // as `content` so replay matches the live path (sessionRunner.ts
        // stores the raw answer JSON string in response.content).
        // Objects WITH `content`/`success`/`error` fields (including
        // `{"success":true,"task_id":…}` from background) keep the original
        // spread-based logic; `{content: null}` still maps to undefined
        // (toText(null) — existing behavior).
        const hasContent = "content" in o;
        const hasSuccess = "success" in o;
        const hasError = "error" in o;
        if (!hasContent && !hasSuccess && !hasError) {
          return { success: true, content: raw };
        }
        return {
          ...(o as unknown as ExecuteToolResponse),
          content: toText(o.content),
          error: toText(o.error),
        };
      }
      // A JSON scalar (e.g. `"ok"`, `42`) — keep it as text content.
      return { success: true, content: raw };
    } catch {
      return { success: true, content: raw };
    }
  }
  // Missing/empty result — mark it so a re-save doesn't fabricate a success.
  return { success: false, error: MISSING_RESULT };
}

/**
 * Convert a saved session's wire messages into display messages WITHOUT
 * dropping tool-call structure (a naive mapping collapses every non-user
 * message to an empty assistant bubble).
 *
 * Pairing: an assistant message's `tool_calls[i]` is matched to the following
 * tool message with the same `tool_call_id` (falling back to the next
 * unmatched call of the same assistant message). Tool messages with no
 * matching call stay as standalone `role: "tool"` display messages so they
 * remain visible (and survive a reload).
 */
export function sessionMessagesToDisplay(messages: SessionMessage[]): DisplayMessage[] {
  const out: DisplayMessage[] = [];
  // Tool calls of the most recent assistant message, awaiting their results.
  let pending: ToolExecution[] = [];

  // Receipt dedup is task-id based (bug fix): the daemon may re-deliver a
  // background task's result (e.g. the same task id appears in a later batch
  // after a requeue). The first delivery wins; later duplicates render
  // nothing instead of repeating the receipt.
  const seenTaskIds = new Set<string>();

  for (const msg of messages) {
    if (msg.role === "user") {
      pending = [];
      const content = msg.content ?? "";
      const receipt = parseBackgroundReceipt(content);
      if (receipt) {
        const fresh = receipt.filter((r) => !seenTaskIds.has(r.task_id));
        if (fresh.length === 0) continue; // duplicate delivery of known tasks
        for (const r of fresh) seenTaskIds.add(r.task_id);
        const id = loadedId();
        out.push({
          id,
          role: "user",
          content: "",
          backgroundReceipt: { messageId: id, results: fresh },
        });
      } else {
        const notice = content ? parseRuntimeNotice(content) : null;
        if (notice) {
          // Reminder-prepended mixed messages keep the trailing user text
          // visible; pure injections render the notice alone.
          const rest = stripLeadingReminder(content);
          out.push({
            id: loadedId(),
            role: "user",
            content: rest,
            runtimeNotice: notice,
          });
        } else {
          out.push({ id: loadedId(), role: "user", content });
        }
      }
    } else if (msg.role === "assistant") {
      pending = (msg.tool_calls ?? []).map((call) => ({
        call,
        // Placeholder until the matching tool message fills in the result.
        response: { success: false, error: MISSING_RESULT },
      }));
      out.push({
        id: loadedId(),
        role: "assistant",
        content: typeof msg.content === "string" ? msg.content : "",
      });
    } else if (msg.role === "tool") {
      const response = parseToolResponse(msg.content);
      const exec =
        pending.find(
          (e) => e.call.id === msg.tool_call_id && e.response.error === MISSING_RESULT,
        ) ?? pending.find((e) => e.response.error === MISSING_RESULT);
      if (exec) {
        exec.response = response;
        // Standalone entry at the wire position — the assistant message is
        // already in the list above, so the card lands right after its text.
        out.push({
          id: loadedId(),
          role: "tool",
          content: "",
          toolCallId: msg.tool_call_id,
          toolExec: exec,
        });
      } else {
        // No assistant tool_call to fold into — keep it as a tool message
        // rather than an empty assistant bubble.
        out.push({
          id: loadedId(),
          role: "tool",
          content: typeof msg.content === "string" ? msg.content : "",
          toolCallId: msg.tool_call_id,
        });
      }
    }
    // system/other roles: not displayable, skip.
  }
  return out;
}
