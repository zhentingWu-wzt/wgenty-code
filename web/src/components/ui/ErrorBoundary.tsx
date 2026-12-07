import { Component, type ErrorInfo, type ReactNode } from "react";
import { Button } from "./button";

/**
 * Root error boundary — a render crash anywhere below <App> shows a readable
 * error card instead of an unmounted (black) page. Class component because
 * React still has no hook-based error boundary. Reload is the recovery path:
 * durable state (sessions, runs) lives in the daemon, so nothing is lost.
 */
export class ErrorBoundary extends Component<
  { children: ReactNode },
  { error: Error | null }
> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("UI crashed (caught by ErrorBoundary):", error, info.componentStack);
  }

  render() {
    if (!this.state.error) return this.props.children;
    return (
      <div
        role="alert"
        className="flex min-h-screen flex-col items-center justify-center gap-3 bg-background p-6 text-center"
      >
        <h1 className="text-lg font-semibold text-foreground">界面渲染出错</h1>
        <pre className="max-w-[640px] overflow-x-auto rounded-md border border-border bg-card px-3 py-2 text-left font-mono text-[12px] whitespace-pre-wrap text-danger">
          {this.state.error.message}
        </pre>
        <Button onClick={() => window.location.reload()}>重新加载</Button>
      </div>
    );
  }
}
