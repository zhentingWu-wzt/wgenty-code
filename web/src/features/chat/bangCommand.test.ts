import { describe, expect, it } from "vitest";
import { parseBangCommand } from "./bangCommand";

describe("parseBangCommand", () => {
  it("accepts !ls and ! ls equivalently", () => {
    expect(parseBangCommand("!ls")).toBe("ls");
    expect(parseBangCommand("! ls -la")).toBe("ls -la");
    expect(parseBangCommand("  !echo hi")).toBe("echo hi");
  });
  it("returns '' for a bare bang (usage hint)", () => {
    expect(parseBangCommand("!")).toBe("");
    expect(parseBangCommand("   !   ")).toBe("");
    // 裸 `!` 的判定只看首行：后续行不影响用法提示分支。
    expect(parseBangCommand("!\nhello")).toBe("");
  });
  it("returns null for non-bang input, including ! on a non-first line", () => {
    expect(parseBangCommand("ls")).toBeNull();
    expect(parseBangCommand("/clear")).toBeNull();
    expect(parseBangCommand("hello\n!ls")).toBeNull();
    expect(parseBangCommand("")).toBeNull();
    expect(parseBangCommand("\n!ls")).toBeNull();
  });
  it("keeps the rest of a multi-line first command", () => {
    expect(parseBangCommand("!echo a\necho b")).toBe("echo a\necho b");
  });
});
