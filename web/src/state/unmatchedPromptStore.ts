/**
 * Prompts (permission asks / questions) whose trace event does not match any
 * session loaded in this browser tab.
 *
 * Why this exists: `usePermissionTrace` routes a pending prompt to the session
 * store it belongs to, looked up by `session_id`. When no entry matches (the
 * session lives in another tab of wgenty-code, or is a connector/subagent
 * session that has not been opened here yet), the prompt must NOT be pushed
 * into the currently active session — that showed someone else's approval
 * dialog on an unrelated conversation and made "Approve" act on the wrong
 * session. Instead we record it here so the status bar can show a badge and
 * the user can open the right session; opening it replays the trace and the
 * prompt shows up normally.
 */
import { create } from "zustand";
import type { QuestionPayload, StructuredApproval } from "../api/types";

export type UnmatchedPrompt =
  | { kind: "permission"; sessionId: string; requestId: string; approval: StructuredApproval }
  | { kind: "question"; sessionId: string; requestId: string; question: QuestionPayload };

interface UnmatchedPromptState {
  prompts: UnmatchedPrompt[];
  /** Record a prompt that could not be routed to a loaded session. */
  push: (prompt: UnmatchedPrompt) => void;
  /** Drop prompts for a session once its events were resolved elsewhere or the
   *  prompt showed up via replay after the session was opened. */
  resolve: (sessionId: string, requestId: string) => void;
  /** Drop every prompt of a session (session resolved / closed). */
  clearSession: (sessionId: string) => void;
  clear: () => void;
}

export const useUnmatchedPromptStore = create<UnmatchedPromptState>((set) => ({
  prompts: [],
  push: (prompt) =>
    set((s) =>
      s.prompts.some(
        (p) => p.sessionId === prompt.sessionId && p.requestId === prompt.requestId,
      )
        ? s
        : { prompts: [...s.prompts, prompt] },
    ),
  resolve: (sessionId, requestId) =>
    set((s) => ({
      prompts: s.prompts.filter(
        (p) => !(p.sessionId === sessionId && p.requestId === requestId),
      ),
    })),
  clearSession: (sessionId) =>
    set((s) => ({ prompts: s.prompts.filter((p) => p.sessionId !== sessionId) })),
  clear: () => set({ prompts: [] }),
}));

/** Number of unmatched prompts (status bar badge). */
export const selectUnmatchedPromptCount = (s: UnmatchedPromptState): number => s.prompts.length;
