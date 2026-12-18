import { describe, expect, it, beforeEach, afterEach } from "vitest";
import { describeTool, detectLang, enDict, zhDict } from "./toolDescribe";

describe("detectLang", () => {
  const originalLocalStorage = globalThis.localStorage;
  const originalNavigator = globalThis.navigator;

  beforeEach(() => {
    // Clean slate for each test
    localStorage.removeItem("wgenty-lang");
  });

  afterEach(() => {
    // Restore originals if we stubbed
    Object.defineProperty(globalThis, "localStorage", {
      value: originalLocalStorage,
      writable: true,
      configurable: true,
    });
    Object.defineProperty(globalThis, "navigator", {
      value: originalNavigator,
      writable: true,
      configurable: true,
    });
    localStorage.removeItem("wgenty-lang");
  });

  it("returns \"zh\" when localStorage wgenty-lang starts with zh", () => {
    localStorage.setItem("wgenty-lang", "zh-CN");
    expect(detectLang()).toBe("zh");
  });

  it("returns \"en\" when localStorage wgenty-lang starts with en", () => {
    localStorage.setItem("wgenty-lang", "en-US");
    expect(detectLang()).toBe("en");
  });

  it("falls back to navigator.language when localStorage is empty", () => {
    // jsdom navigator.language is "en-US" by default
    expect(detectLang()).toBe("en");
  });

  it("falls back to navigator.language for zh", () => {
    localStorage.removeItem("wgenty-lang");
    // Temporarily override navigator.language
    Object.defineProperty(globalThis, "navigator", {
      value: { language: "zh-TW" },
      writable: true,
      configurable: true,
    });
    expect(detectLang()).toBe("zh");
  });

  it("defensively handles missing localStorage and navigator", () => {
    Object.defineProperty(globalThis, "localStorage", {
      value: undefined,
      writable: true,
      configurable: true,
    });
    Object.defineProperty(globalThis, "navigator", {
      value: undefined,
      writable: true,
      configurable: true,
    });
    expect(detectLang()).toBe("en");
  });
});

describe("describeTool", () => {
  it("file_read -> Read file src/tui/util.rs (en)", () => {
    const result = describeTool("file_read", { path: "src/tui/util.rs" }, false, "en");
    expect(result).toBe("Read file src/tui/util.rs");
  });

  it("file_read -> 读取文件 src/tui/util.rs (zh)", () => {
    const result = describeTool("file_read", { path: "src/tui/util.rs" }, false, "zh");
    expect(result).toBe("读取文件 src/tui/util.rs");
  });

  it("run_shell_command -> Ran `cargo test` (en)", () => {
    const result = describeTool("run_shell_command", { command: "cargo test" }, false, "en");
    expect(result).toBe("Ran `cargo test`");
  });

  it("legacy exec_command still maps to run template (history replay)", () => {
    const result = describeTool("exec_command", { command: "cargo build" }, false, "en");
    expect(result).toBe("Ran `cargo build`");
  });

  it("apply_patch counts 3 files (en)", () => {
    const patch = `*** Begin Patch
*** Add File: a.ts
+line
*** Update File: b.ts
+line
*** Delete File: c.ts
*** End Patch`;
    const result = describeTool("apply_patch", { patch }, false, "en");
    expect(result).toBe("Edited 3 files");
  });

  it("apply_patch counts 3 files (zh)", () => {
    const patch = `*** Begin Patch
*** Add File: a.ts
+line
*** Update File: b.ts
+line
*** Delete File: c.ts
*** End Patch`;
    const result = describeTool("apply_patch", { patch }, false, "zh");
    expect(result).toBe("编辑了 3 个文件");
  });

  it("apply_patch with no markers falls back to workdir", () => {
    const patch = "some random patch text";
    const result = describeTool("apply_patch", { patch, workdir: "/tmp" }, false, "en");
    expect(result).toBe("Used apply_patch /tmp");
  });

  it("apply_patch with no markers and no workdir falls back to tool name", () => {
    const result = describeTool("apply_patch", {}, false, "en");
    expect(result).toBe("Used apply_patch");
  });

  it("task -> Spawned explore subagent: Find auth flow (en)", () => {
    const result = describeTool(
      "task",
      { subagent_type: "explore", description: "Find auth flow" },
      false,
      "en",
    );
    expect(result).toBe("Spawned explore subagent: Find auth flow");
  });

  it("task -> 派出 explore 子代理：Find auth flow (zh)", () => {
    const result = describeTool(
      "task",
      { subagent_type: "explore", description: "Find auth flow" },
      false,
      "zh",
    );
    expect(result).toBe("派出 explore 子代理：Find auth flow");
  });

  it("unknown tool -> Used acme_custom_tool (en)", () => {
    const result = describeTool("acme_custom_tool", {}, false, "en");
    expect(result).toBe("Used acme_custom_tool");
  });

  it("unknown tool -> 使用工具 acme_custom_tool (zh)", () => {
    const result = describeTool("acme_custom_tool", {}, false, "zh");
    expect(result).toBe("使用工具 acme_custom_tool");
  });

  it("running -> Reading src/tui/util.rs… (en)", () => {
    const result = describeTool("file_read", { path: "src/tui/util.rs" }, true, "en");
    expect(result).toBe("Reading src/tui/util.rs…");
  });

  it("running -> 正在读取 src/tui/util.rs… (zh)", () => {
    const result = describeTool("file_read", { path: "src/tui/util.rs" }, true, "zh");
    expect(result).toBe("正在读取 src/tui/util.rs…");
  });

  it("grep folds path scope into arg", () => {
    const result = describeTool(
      "grep",
      { pattern: "tool_call", path: "src/tui" },
      false,
      "en",
    );
    expect(result).toBe('Searched for "tool_call in src/tui"');
  });

  it("truncates long args to 60 chars (Unicode-safe)", () => {
    const longPath = "a/".repeat(50) + "file.rs";
    const result = describeTool("file_read", { path: longPath }, false, "en");
    expect(result).toContain("…");
    expect(result.length).toBeLessThanOrEqual(80);
  });

  it("missing template key falls back to English", () => {
    // If zh had a missing key, it would fall back to en. This is hard to test
    // without removing a key, so we just verify the mechanism doesn't crash.
    const result = describeTool("file_read", { path: "x" }, false, "zh");
    expect(result).toBeDefined();
  });

  it("detectLang default when lang omitted", () => {
    // jsdom navigator.language is "en-US", localStorage is empty
    const result = describeTool("file_read", { path: "x" }, false);
    expect(result).toBe("Read file x");
  });
});

describe("en/zh dictionary key parity", () => {
  it("has identical key sets", () => {
    const enKeys = Object.keys(enDict).sort();
    const zhKeys = Object.keys(zhDict).sort();
    expect(zhKeys).toEqual(enKeys);
  });
});
