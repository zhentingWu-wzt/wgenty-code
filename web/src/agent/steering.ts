/**
 * Steering envelope — the web-side mirror of `src/agent/runtime/steering.rs`.
 *
 * When the user sends a message while a turn is running ("send now"), the
 * daemon injects it into the next LLM round wrapped in a
 * `<steered-user-message>` envelope plus a model-facing instruction tail
 * (main agent: `daemon/run_loop.rs` SteerInbox; subagent:
 * `teams/subagent_loop.rs` SubagentInbox). The wrapper is for the model;
 * display surfaces strip it and show only what the user typed.
 *
 * The tag name and parse logic must stay in sync with the Rust producer —
 * both sides read/write the same wire format.
 */

const OPEN_TAG = "<steered-user-message>";
const CLOSE_TAG = "</steered-user-message>";

/**
 * Whether a message is a steering envelope. Matches the opening tag only;
 * the instruction tail after the close tag is irrelevant to classification.
 */
export function isSteeredUserMessage(content: string): boolean {
  return content.trimStart().startsWith(OPEN_TAG);
}

/**
 * Strip the steering envelope (and its instruction tail) from an injected
 * user message, returning only what the user actually typed.
 *
 * Returns the input unchanged when it is not a steering envelope. An
 * unterminated envelope is returned unchanged (defensive: never hide user
 * text we don't recognize).
 */
export function stripSteeredUserMessage(content: string): string {
  const trimmed = content.trimStart();
  if (!trimmed.startsWith(OPEN_TAG)) return content;
  const afterOpen = trimmed.slice(OPEN_TAG.length);
  const end = afterOpen.indexOf(CLOSE_TAG);
  if (end < 0) return content;
  return afterOpen.slice(0, end).trim();
}
