import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it } from "vitest";
import { AppTopbar } from "./AppTopbar";
import { useUiStore } from "../../state/uiStore";

describe("AppTopbar", () => {
  beforeEach(() => {
    useUiStore.setState({
      theme: "system",
      leftCollapsed: false,
      rightPanel: null,
      usagePageOpen: false,
      toolMetricsPageOpen: false,
      automationsPageOpen: false,
    });
  });

  it("opens automations and closes the other global pages", async () => {
    useUiStore.setState({ usagePageOpen: true, toolMetricsPageOpen: false });
    render(<AppTopbar />);

    await userEvent.click(screen.getByTitle("Automations"));

    expect(useUiStore.getState().automationsPageOpen).toBe(true);
    expect(useUiStore.getState().usagePageOpen).toBe(false);
    expect(useUiStore.getState().toolMetricsPageOpen).toBe(false);

    await userEvent.click(screen.getByTitle("Usage statistics"));
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
    expect(useUiStore.getState().usagePageOpen).toBe(true);

    await userEvent.click(screen.getByTitle("Tool-call monitoring"));
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
    expect(useUiStore.getState().usagePageOpen).toBe(false);
    expect(useUiStore.getState().toolMetricsPageOpen).toBe(true);
  });

  it("closes automations from the same topbar entry", async () => {
    render(<AppTopbar />);
    const entry = screen.getByTitle("Automations");

    await userEvent.click(entry);
    expect(entry).toHaveAttribute("aria-pressed", "true");
    await userEvent.click(entry);

    expect(useUiStore.getState().automationsPageOpen).toBe(false);
    expect(entry).toHaveAttribute("aria-pressed", "false");
  });

  it("renders brand and toggles left sidebar via uiStore", async () => {
    render(<AppTopbar />);
    expect(screen.getByText("wgenty-code")).toBeInTheDocument();
    await userEvent.click(screen.getByTitle("Toggle sidebar"));
    expect(useUiStore.getState().leftCollapsed).toBe(true);
  });

  it("switches theme via dropdown", async () => {
    render(<AppTopbar />);
    await userEvent.click(screen.getByTitle("Theme"));
    await userEvent.click(await screen.findByText("Dark"));
    expect(useUiStore.getState().theme).toBe("dark");
    expect(document.documentElement.classList.contains("dark")).toBe(true);
  });

  it("toggles the global usage statistics page", async () => {
    render(<AppTopbar />);
    await userEvent.click(screen.getByTitle("Usage statistics"));
    expect(useUiStore.getState().usagePageOpen).toBe(true);
    await userEvent.click(screen.getByTitle("Usage statistics"));
    expect(useUiStore.getState().usagePageOpen).toBe(false);
  });

  it("toggles right rail", async () => {
    render(<AppTopbar />);
    await userEvent.click(screen.getByTitle("Toggle right panel"));
    expect(useUiStore.getState().rightPanel).toBe("sessions");
    await userEvent.click(screen.getByTitle("Toggle right panel"));
    expect(useUiStore.getState().rightPanel).toBeNull();
  });
});
