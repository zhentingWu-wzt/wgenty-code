import { afterEach, describe, expect, it } from "vitest";
import { useSessionManager } from "./sessionManager";
import { useUiStore } from "./uiStore";
import { startUiSync } from "./uiSync";

describe("uiSync", () => {
  afterEach(() => {
    useSessionManager.setState({ entries: {}, order: [], activeId: null });
    useUiStore.setState({ openTabs: [] });
  });

  it("auto-opens a tab for the newly activated session", () => {
    const stop = startUiSync();
    const id = useSessionManager.getState().createLocalSession("S1");
    expect(useUiStore.getState().openTabs).toEqual([id]);
    stop();
  });

  it("backfills a tab for the session activated before subscribe (cold start)", () => {
    const id = useSessionManager.getState().createLocalSession("S1");
    const stop = startUiSync();
    expect(useUiStore.getState().openTabs).toEqual([id]);
    stop();
  });

  it("prunes tabs of removed sessions", () => {
    const stop = startUiSync();
    const id = useSessionManager.getState().createLocalSession("S1");
    useSessionManager.getState().removeSession(id);
    expect(useUiStore.getState().openTabs).toEqual([]);
    stop();
  });

  it("does not prune workgraph tabs when sessions change", () => {
    useUiStore.setState({ openTabs: ["workgraph:s1"] });
    const stop = startUiSync();
    useSessionManager.getState().createLocalSession("S1");
    expect(useUiStore.getState().openTabs).toContain("workgraph:s1");
    stop();
  });
});
