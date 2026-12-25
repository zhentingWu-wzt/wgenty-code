import { describe, expect, it } from "vitest";
import { taskLabel } from "./sessionStore";

/** Minimal shape `taskLabel` reads — everything else on BackgroundTask is
 *  irrelevant to labeling. */
const t = (command: string, name?: string | null, task_id = "bg_1") =>
  ({ command, name, task_id }) as Parameters<typeof taskLabel>[0];

describe("taskLabel", () => {
  it("prefers the model-given name over anything derived", () => {
    expect(taskLabel(t("cargo test --all-features", "run unit tests"))).toBe("run unit tests");
    // Blank names are not names.
    expect(taskLabel(t("cargo test", "  "))).toBe("cargo test");
    expect(taskLabel(t("cargo test", null))).toBe("cargo test");
    expect(taskLabel(t("cargo test", undefined))).toBe("cargo test");
  });

  it("keeps the verb and its subcommand / script, drops flags and paths", () => {
    expect(taskLabel(t("cargo test --release -- --nocapture"))).toBe("cargo test");
    expect(taskLabel(t("cargo build --release"))).toBe("cargo build");
    expect(taskLabel(t("npm run build -- --watch"))).toBe("npm run build");
    expect(taskLabel(t("npm test"))).toBe("npm test");
    expect(taskLabel(t("pnpm dev"))).toBe("pnpm dev");
    expect(taskLabel(t("yarn lint --fix"))).toBe("yarn lint");
    expect(taskLabel(t("go test ./... -v"))).toBe("go test");
    expect(taskLabel(t("docker compose up -d"))).toBe("docker compose up");
    expect(taskLabel(t("sleep 30"))).toBe("sleep 30");
    expect(taskLabel(t("pytest tests/ -q"))).toBe("pytest");
  });

  it("keeps the module for `python -m X`", () => {
    expect(taskLabel(t("python -m pytest tests/ -q"))).toBe("python -m pytest");
    expect(taskLabel(t("python3 -m http.server 8000"))).toBe("python3 -m http.server");
  });

  it("skips env assignments, wrappers and everything after a pipe / && / ;", () => {
    expect(taskLabel(t("FOO=1 BAR=x npm test"))).toBe("npm test");
    // `cd x &&` is setup, not the task.
    expect(taskLabel(t("cd app && npm test"))).toBe("npm test");
    expect(taskLabel(t("cd app && FOO=1 cargo build && echo done"))).toBe("cargo build");
    expect(taskLabel(t("sh -c 'cargo test --release'"))).toBe("cargo test");
    expect(taskLabel(t('bash -c "npm run build"'))).toBe("npm run build");
    expect(taskLabel(t("nohup python server.py &"))).toBe("python server.py");
    expect(taskLabel(t("npm test 2>&1 | tee out.log"))).toBe("npm test");
    expect(taskLabel(t("cargo build > build.log 2>&1"))).toBe("cargo build");
    expect(taskLabel(t("sleep 5; echo done"))).toBe("sleep 5");
  });

  it("uses the basename when the command is invoked by path", () => {
    expect(taskLabel(t("./target/debug/wgenty_code --version"))).toBe("wgenty_code");
    expect(taskLabel(t("/usr/local/bin/python3 -m pytest"))).toBe("python3 -m pytest");
  });

  it("truncates long labels and long names on a code-point boundary", () => {
    expect(taskLabel(t("x".repeat(80)))).toBe(`${"x".repeat(28)}…`);
    expect(taskLabel(t("echo hi", "测".repeat(40)))).toBe(`${"测".repeat(28)}…`);
  });

  it("falls back to the task id, then 'background', when nothing else is known", () => {
    expect(taskLabel(t("", null))).toBe("bg_1");
    expect(taskLabel(t("   ", null, ""))).toBe("background");
    // Only setup / nothing executable → nothing to derive → id.
    expect(taskLabel(t("cd app", null))).toBe("bg_1");
    expect(taskLabel(t("export FOO=1", null))).toBe("bg_1");
  });
});
