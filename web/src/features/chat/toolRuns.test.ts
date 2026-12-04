import { describe, expect, it } from "vitest";
import { deriveToolRuns, isReadOnlyTool, TOOL_RUN_GROUP_MIN } from "./toolRuns";

interface Msg {
  id: string;
  role: string;
  toolName?: string;
  toolArgs?: unknown;
  streaming?: boolean;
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
      tool("execute_command"),
      tool("grep"),
    ];
    const items = deriveToolRuns(msgs);
    expect(items).toHaveLength(4);
    expect(items.every((i) => i.kind === "single")).toBe(true);
  });

  it("isReadOnlyTool is case-insensitive and rejects write tools", () => {
    expect(isReadOnlyTool("grep")).toBe(true);
    expect(isReadOnlyTool("GREP")).toBe(true);
    expect(isReadOnlyTool("execute_command")).toBe(false);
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
