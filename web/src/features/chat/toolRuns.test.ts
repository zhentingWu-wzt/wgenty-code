import { describe, expect, it } from "vitest";
import { deriveToolRuns, isReadOnlyTool, TOOL_RUN_GROUP_MIN } from "./toolRuns";

interface Msg {
  id: string;
  role: string;
  toolName?: string;
  toolArgs?: unknown;
  streaming?: boolean;
  content?: string;
}

let seq = 0;
function tool(name: string, running = false): Msg {
  seq += 1;
  return {
    id: `m${seq}`,
    role: "tool",
    toolName: name,
    toolArgs: { path: `f${seq}.rs` },
    streaming: running,
  };
}

/** Assistant round boundary that only called tools (no visible text). */
function emptyAssistant(): Msg {
  seq += 1;
  return { id: `m${seq}`, role: "assistant", content: "" };
}

/** Assistant round boundary with text — the model spoke between calls. */
function speakingAssistant(text: string): Msg {
  seq += 1;
  return { id: `m${seq}`, role: "assistant", content: text };
}

describe("deriveToolRuns", () => {
  it("collapses 12 consecutive cross-name read-only calls into one group", () => {
    const msgs = Array.from({ length: 12 }, (_, i) =>
      tool(i % 2 === 0 ? "grep" : "file_read"),
    );
    const items = deriveToolRuns(msgs);
    expect(items).toHaveLength(1);
    expect(items[0].kind).toBe("group");
    if (items[0].kind === "group") {
      expect(items[0].members).toHaveLength(12);
      expect(items[0].lastToolName).toBe("file_read");
    }
  });

  it("keeps two calls individual", () => {
    const items = deriveToolRuns([tool("grep"), tool("file_read")]);
    expect(items).toHaveLength(2);
    expect(items.every((i) => i.kind === "single")).toBe(true);
  });

  it("a running tool breaks the run", () => {
    const msgs = [
      tool("grep"),
      tool("grep"),
      tool("grep"),
      tool("grep"),
      tool("grep"),
      tool("grep", true), // running 6th
    ];
    const items = deriveToolRuns(msgs);
    expect(items).toHaveLength(2);
    expect(items[0].kind === "group" && items[0].members).toHaveLength(5);
    expect(items[1].kind).toBe("single");
  });

  it("a non-read-only tool breaks the run", () => {
    const msgs = [
      tool("grep"),
      tool("grep"),
      tool("run_shell_command"),
      tool("grep"),
    ];
    const items = deriveToolRuns(msgs);
    expect(items).toHaveLength(4);
    expect(items.every((i) => i.kind === "single")).toBe(true);
  });

  it("isReadOnlyTool is case-insensitive and rejects write tools", () => {
    expect(isReadOnlyTool("grep")).toBe(true);
    expect(isReadOnlyTool("GREP")).toBe(true);
    expect(isReadOnlyTool("run_shell_command")).toBe(false);
    expect(isReadOnlyTool(undefined)).toBe(false);
  });

  it("group min constant matches spec threshold", () => {
    expect(TOOL_RUN_GROUP_MIN).toBe(3);
  });
});

describe("deriveToolRuns boundary cases", () => {
  it("empty array yields no items", () => {
    expect(deriveToolRuns([])).toEqual([]);
  });

  it("all-running messages stay individual", () => {
    const items = deriveToolRuns([tool("grep", true), tool("grep", true)]);
    expect(items).toHaveLength(2);
    expect(items.every((i) => i.kind === "single")).toBe(true);
  });
});

describe("deriveToolRuns round boundaries", () => {
  it("an empty assistant bubble does not break the run", () => {
    // Round 2: read; Round 3: read; Round 4: read — with no visible text in
    // between, the three calls collapse into one group.
    const msgs = [
      tool("file_read"),
      emptyAssistant(),
      tool("file_read"),
      emptyAssistant(),
      tool("file_read"),
    ];
    const items = deriveToolRuns(msgs);
    expect(items).toHaveLength(1);
    expect(items[0].kind).toBe("group");
    if (items[0].kind === "group") expect(items[0].members).toHaveLength(3);
  });

  it("a speaking assistant bubble breaks the run", () => {
    // The model commented between rounds: the text must stay positioned
    // between the calls, so the run splits around it.
    const msgs = [
      tool("file_read"),
      speakingAssistant("let me check the next file"),
      tool("file_read"),
      speakingAssistant("done"),
      tool("file_read"),
    ];
    const items = deriveToolRuns(msgs);
    expect(items).toHaveLength(5);
    expect(items.every((i) => i.kind === "single")).toBe(true);
    expect(items[1].kind === "single" && items[1].message.role).toBe("assistant");
  });

  it("a streaming assistant bubble breaks the run", () => {
    // A round still emitting text must not be skipped mid-stream.
    const streaming = { id: "s1", role: "assistant", content: "", streaming: true };
    const msgs = [tool("grep"), streaming, tool("grep"), tool("grep")];
    const items = deriveToolRuns(msgs);
    expect(items.every((i) => i.kind === "single")).toBe(true);
  });
});
