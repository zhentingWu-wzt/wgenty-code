import { useCallback, useEffect, useRef, useState, type ChangeEvent, type FormEvent } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import { Clock3, History, Pencil, Play, Plus, Trash2, X } from "lucide-react";
import type { DaemonClient } from "../../api/client";
import type {
  Automation,
  AutomationInput,
  AutomationPatch,
  AutomationPermissionMode,
  AutomationSessionPolicy,
  AutomationTarget,
  GlobalEvent,
  RunRecord,
  SessionResponse,
} from "../../api/types";
import { wsChannel } from "../../api/wsChannel";
import { Button } from "../../components/ui/button";

interface AutomationFormProps {
  initial?: Automation;
  client?: DaemonClient;
  onSubmit: (value: AutomationInput | AutomationPatch) => void | Promise<void>;
  onCancel: () => void;
}

interface FormState {
  name: string;
  cron: string;
  tz: string;
  prompt: string;
  targetKind: AutomationTarget["kind"];
  project: string;
  worktree: boolean;
  workspacePath: string;
  targetSessionId: string;
  sessionPolicy: AutomationSessionPolicy;
  reportTo: "session" | "needs_you" | "both";
  precheckCommand: string;
  precheckTimeout: string;
  grace: string;
  permissionMode: AutomationPermissionMode;
  enabled: boolean;
  allowYolo: boolean;
}

function formState(initial?: Automation): FormState {
  return {
    name: initial?.name ?? "",
    cron: initial?.when.kind === "cron" ? initial.when.expr : "0 9 * * 1-5",
    tz: initial?.when.kind === "cron" ? initial.when.tz : "Asia/Shanghai",
    prompt: initial?.prompt ?? "",
    targetKind: initial?.target.kind ?? "repo",
    project: initial?.target.kind === "repo" ? initial.target.project : "",
    worktree: initial?.target.kind === "repo" ? initial.target.worktree : true,
    workspacePath: initial?.target.kind === "workspace" ? initial.target.path : "",
    targetSessionId: initial?.target.kind === "session" ? initial.target.id : "",
    sessionPolicy: initial?.session_policy ?? "fresh",
    reportTo: initial?.report_to ?? "session",
    precheckCommand: initial?.precheck?.cmd ?? "",
    precheckTimeout: String(initial?.precheck?.timeout_secs ?? 60),
    grace: String(initial?.missed_run_grace_minutes ?? 0),
    permissionMode: initial?.permission_mode ?? "propose",
    enabled: initial?.enabled ?? false,
    allowYolo: false,
  };
}

function sameJson(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

const focusableSelector =
  'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

function canFocus(element: HTMLElement | null): element is HTMLElement {
  if (!element?.isConnected || element.matches(":disabled") || element.closest("[inert]"))
    return false;
  if (element.closest('[hidden], [aria-hidden="true"]')) return false;
  if (element.closest('[tabindex="-1"]')) return false;
  const style = window.getComputedStyle(element);
  return style.display !== "none" && style.visibility !== "hidden";
}

const fieldClass =
  "w-full rounded-md border border-border bg-background px-2 py-1.5 text-[13px] outline-none focus-visible:border-primary focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";
const labelClass = "flex flex-col gap-1 text-[12px] text-muted-foreground";

/** Controlled create/edit form. It builds wire values but never owns automation
 * state. Edits GET a fresh baseline before diffing only locally touched fields;
 * cron and IANA validation remain daemon-authoritative. */
export function AutomationForm({ initial, client, onSubmit, onCancel }: AutomationFormProps) {
  const [form, setForm] = useState(() => formState(initial));
  const original = useRef(form);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const update = <K extends keyof FormState>(key: K, value: FormState[K]) =>
    setForm((current) => ({ ...current, [key]: value }));
  const onText =
    (key: keyof FormState) => (event: ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) => {
      const value = event.target.value as never;
      setForm((current) => ({ ...current, [key]: value }));
    };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setError(null);
    if (!form.name.trim()) return setError("Name is required.");
    if (!form.prompt.trim()) return setError("Prompt is required.");
    if (form.cron.trim().split(/\s+/).filter(Boolean).length !== 5)
      return setError("Cron expression must contain exactly five fields.");
    if (!form.tz.trim()) return setError("IANA timezone is required.");
    const grace = Number(form.grace);
    if (!Number.isInteger(grace) || grace < 0)
      return setError("Missed-run grace must be a non-negative integer.");
    if (form.targetKind === "workspace" && !form.workspacePath.trim())
      return setError("Workspace path is required.");
    if (form.targetKind === "session" && !form.targetSessionId.trim())
      return setError("Target session id is required.");
    if (form.permissionMode === "yolo" && !form.allowYolo)
      return setError("Please separately confirm yolo unattended writes before saving.");

    const when = { kind: "cron" as const, expr: form.cron.trim(), tz: form.tz.trim() };
    const target: AutomationTarget =
      form.targetKind === "repo"
        ? { kind: "repo", project: form.project.trim(), worktree: form.worktree }
        : form.targetKind === "workspace"
          ? { kind: "workspace", path: form.workspacePath.trim() }
          : { kind: "session", id: form.targetSessionId.trim() };
    const precheck = form.precheckCommand.trim()
      ? { cmd: form.precheckCommand.trim(), timeout_secs: Number(form.precheckTimeout) }
      : null;
    if (precheck && (!Number.isInteger(precheck.timeout_secs) || precheck.timeout_secs <= 0))
      return setError("Precheck timeout must be a positive integer.");

    setBusy(true);
    try {
      let value: AutomationInput | AutomationPatch;
      if (!initial) {
        value = {
          name: form.name.trim(),
          when,
          prompt: form.prompt.trim(),
          target,
          session_policy: form.sessionPolicy,
          report_to: form.reportTo,
          permission_mode: form.permissionMode,
          enabled: form.enabled,
          precheck,
          missed_run_grace_minutes: grace,
          allow_yolo: form.permissionMode === "yolo" && form.allowYolo,
        };
      } else {
        let baseline: Automation;
        try {
          baseline = client ? await client.getAutomation(initial.id) : initial;
        } catch (loadError) {
          throw new Error(
            `Could not load the latest automation: ${errorText(loadError)}. Retry Save changes.`,
          );
        }
        const changedLocally = (...keys: (keyof FormState)[]) =>
          keys.some((key) => form[key] !== original.current[key]);
        const rebasedWhen =
          changedLocally("cron", "tz") && baseline.when.kind === "cron"
            ? {
                kind: "cron" as const,
                expr: changedLocally("cron") ? when.expr : baseline.when.expr,
                tz: changedLocally("tz") ? when.tz : baseline.when.tz,
              }
            : when;
        const rebasedTarget: AutomationTarget =
          baseline.target.kind === "repo" && form.targetKind === "repo"
            ? {
                kind: "repo",
                project: changedLocally("targetKind", "project")
                  ? form.project.trim()
                  : baseline.target.project,
                worktree: changedLocally("targetKind", "worktree")
                  ? form.worktree
                  : baseline.target.worktree,
              }
            : target;
        const rebasedPrecheck =
          precheck === null
            ? null
            : {
                cmd: changedLocally("precheckCommand")
                  ? precheck.cmd
                  : (baseline.precheck?.cmd ?? precheck.cmd),
                timeout_secs: changedLocally("precheckTimeout")
                  ? precheck.timeout_secs
                  : (baseline.precheck?.timeout_secs ?? precheck.timeout_secs),
              };
        const patch: AutomationPatch = {};
        if (changedLocally("name") && form.name.trim() !== baseline.name)
          patch.name = form.name.trim();
        if (changedLocally("cron", "tz") && !sameJson(rebasedWhen, baseline.when))
          patch.when = rebasedWhen;
        if (changedLocally("prompt") && form.prompt.trim() !== baseline.prompt)
          patch.prompt = form.prompt.trim();
        if (
          changedLocally("targetKind", "project", "worktree", "workspacePath", "targetSessionId") &&
          !sameJson(rebasedTarget, baseline.target)
        )
          patch.target = rebasedTarget;
        if (changedLocally("sessionPolicy") && form.sessionPolicy !== baseline.session_policy)
          patch.session_policy = form.sessionPolicy;
        if (changedLocally("reportTo") && form.reportTo !== baseline.report_to)
          patch.report_to = form.reportTo;
        if (changedLocally("permissionMode") && form.permissionMode !== baseline.permission_mode) {
          patch.permission_mode = form.permissionMode;
        }
        // The server re-checks `allow_yolo` whenever the merged definition
        // stays yolo, even when permission_mode itself did not change. Send
        // the confirmation whenever the form is on yolo and the user ticked
        // it, so editing an already-yolo automation does not 400.
        if (form.permissionMode === "yolo" && form.allowYolo) patch.allow_yolo = true;
        if (changedLocally("enabled") && form.enabled !== baseline.enabled)
          patch.enabled = form.enabled;
        if (
          changedLocally("precheckCommand", "precheckTimeout") &&
          !sameJson(rebasedPrecheck, baseline.precheck)
        )
          patch.precheck = rebasedPrecheck;
        if (changedLocally("grace") && grace !== baseline.missed_run_grace_minutes)
          patch.missed_run_grace_minutes = grace;
        value = patch;
      }
      await onSubmit(value);
    } catch (submissionError) {
      setError(errorText(submissionError));
    } finally {
      setBusy(false);
    }
  };

  return (
    <form
      noValidate
      onSubmit={(event) => void submit(event)}
      className="flex flex-col gap-3 rounded-md border border-border bg-card p-3"
      aria-label={initial ? `Edit ${initial.name}` : "New automation form"}
    >
      <div className="flex items-start justify-between gap-2">
        <div>
          <h2 className="text-[14px] font-semibold">
            {initial ? `Edit ${initial.name}` : "New automation"}
          </h2>
          {!initial && (
            <p className="mt-0.5 text-[12px] text-muted-foreground">
              Created disabled until you enable it; Propose and isolated worktree are safe defaults.
            </p>
          )}
        </div>
        <Button type="button" variant="ghost" size="icon" aria-label="Cancel" onClick={onCancel}>
          <X size={14} />
        </Button>
      </div>
      {error && (
        <div role="alert" className="rounded-sm bg-destructive/10 p-2 text-[12px] text-danger">
          {error}
        </div>
      )}
      <div className="grid gap-3 sm:grid-cols-2">
        <label className={labelClass}>
          Name
          <input
            aria-label="Name"
            className={fieldClass}
            value={form.name}
            onChange={onText("name")}
            disabled={busy}
            autoFocus
          />
        </label>
        <label className={labelClass}>
          IANA timezone
          <input
            aria-label="IANA timezone"
            className={fieldClass}
            value={form.tz}
            onChange={onText("tz")}
            disabled={busy}
            placeholder="Asia/Shanghai"
          />
        </label>
      </div>
      <label className={labelClass}>
        Cron expression
        <input
          aria-label="Cron expression"
          className={`${fieldClass} font-mono`}
          value={form.cron}
          onChange={onText("cron")}
          disabled={busy}
          aria-describedby="cron-help"
        />
        <span id="cron-help" className="text-[11px]">
          Exactly five fields: minute, hour, day, month, weekday.
        </span>
      </label>
      <label className={labelClass}>
        Prompt
        <textarea
          aria-label="Prompt"
          className={`${fieldClass} min-h-20 resize-y`}
          value={form.prompt}
          onChange={onText("prompt")}
          disabled={busy}
        />
      </label>
      <div className="grid gap-3 sm:grid-cols-2">
        <label className={labelClass}>
          Target type
          <select
            aria-label="Target type"
            className={fieldClass}
            value={form.targetKind}
            onChange={(event) =>
              update("targetKind", event.target.value as AutomationTarget["kind"])
            }
            disabled={busy}
          >
            <option value="repo">Repository</option>
            <option value="workspace">Workspace</option>
            <option value="session">Session</option>
          </select>
        </label>
        {form.targetKind === "repo" && (
          <label className={labelClass}>
            Project path (empty = main project)
            <input
              aria-label="Project path"
              className={fieldClass}
              value={form.project}
              onChange={onText("project")}
              disabled={busy}
            />
          </label>
        )}
        {form.targetKind === "workspace" && (
          <label className={labelClass}>
            Workspace path
            <input
              aria-label="Workspace path"
              className={fieldClass}
              value={form.workspacePath}
              onChange={onText("workspacePath")}
              disabled={busy}
            />
          </label>
        )}
        {form.targetKind === "session" && (
          <label className={labelClass}>
            Target session id
            <input
              aria-label="Target session id"
              className={fieldClass}
              value={form.targetSessionId}
              onChange={onText("targetSessionId")}
              disabled={busy}
            />
          </label>
        )}
        <label className={labelClass}>
          Session policy
          <select
            aria-label="Session policy"
            className={fieldClass}
            value={form.sessionPolicy}
            onChange={(event) =>
              update("sessionPolicy", event.target.value as AutomationSessionPolicy)
            }
            disabled={busy}
          >
            <option value="fresh">Fresh session per run</option>
            <option value="reuse">Reuse last session</option>
          </select>
        </label>
        <label className={labelClass}>
          Report to
          <select
            aria-label="Report to"
            className={fieldClass}
            value={form.reportTo}
            onChange={(event) => update("reportTo", event.target.value as FormState["reportTo"])}
            disabled={busy}
          >
            <option value="session">Session</option>
            <option value="needs_you">Needs You</option>
            <option value="both">Session + Needs You</option>
          </select>
        </label>
      </div>
      {form.targetKind === "repo" && (
        <label className="flex items-center gap-2 text-[12px]">
          <input
            type="checkbox"
            aria-label="Worktree"
            checked={form.worktree}
            onChange={(event) => update("worktree", event.target.checked)}
            disabled={busy}
          />
          Worktree: isolate repository runs from the main checkout
        </label>
      )}
      <div className="grid gap-3 sm:grid-cols-2">
        <label className={labelClass}>
          Precheck command (empty = none)
          <input
            aria-label="Precheck command"
            className={fieldClass}
            value={form.precheckCommand}
            onChange={onText("precheckCommand")}
            disabled={busy}
          />
        </label>
        <label className={labelClass}>
          Precheck timeout (seconds)
          <input
            type="number"
            min={1}
            step={1}
            aria-label="Precheck timeout (seconds)"
            className={fieldClass}
            value={form.precheckTimeout}
            onChange={onText("precheckTimeout")}
            disabled={busy || !form.precheckCommand.trim()}
          />
        </label>
        <label className={labelClass}>
          Missed-run grace (minutes)
          <input
            type="number"
            min={0}
            step={1}
            aria-label="Missed-run grace (minutes)"
            className={fieldClass}
            value={form.grace}
            onChange={onText("grace")}
            disabled={busy}
          />
        </label>
        <label className={labelClass}>
          Permission mode
          <select
            aria-label="Permission mode"
            className={fieldClass}
            value={form.permissionMode}
            onChange={(event) => {
              const permissionMode = event.target.value as AutomationPermissionMode;
              setForm((current) => ({
                ...current,
                permissionMode,
                ...(permissionMode === "yolo" ? {} : { allowYolo: false }),
              }));
            }}
            disabled={busy}
          >
            <option value="propose">Propose (safe default)</option>
            <option value="normal">Normal</option>
            <option value="yolo">Yolo</option>
          </select>
        </label>
      </div>
      <label className="flex items-center gap-2 text-[12px]">
        <input
          type="checkbox"
          aria-label="Enabled"
          checked={form.enabled}
          onChange={(event) => update("enabled", event.target.checked)}
          disabled={busy}
        />
        Enabled (allow scheduled runs)
      </label>
      {form.permissionMode === "yolo" && (
        <label className="flex items-start gap-2 rounded-sm border border-destructive/50 p-2 text-[12px] text-danger">
          <input
            type="checkbox"
            className="mt-0.5"
            aria-label="I understand yolo allows unattended writes"
            checked={form.allowYolo}
            onChange={(event) => update("allowYolo", event.target.checked)}
            disabled={busy}
          />
          I understand yolo allows unattended writes
        </label>
      )}
      <div className="flex flex-wrap gap-2">
        <Button type="submit" disabled={busy}>
          {busy ? "Saving…" : initial ? "Save changes" : "Create automation"}
        </Button>
        <Button type="button" variant="outline" onClick={onCancel} disabled={busy}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

interface RunHistoryProps {
  automationId: string;
  client: DaemonClient;
  onRerun: (runId: string) => void | Promise<void>;
  onOpenSession: (session: SessionResponse) => void | Promise<void>;
}

/** Read-only run audit with explicit rerun/open-session actions. */
export function RunHistory({ automationId, client, onRerun, onOpenSession }: RunHistoryProps) {
  const [history, setHistory] = useState<{
    automationId: string;
    records: RunRecord[];
  } | null>(null);
  const records = history?.automationId === automationId ? history.records : null;
  const [error, setError] = useState<string | null>(null);
  const [busyRun, setBusyRun] = useState<string | null>(null);
  const mounted = useRef(true);
  const generation = useRef(0);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const refresh = useCallback(async () => {
    const request = ++generation.current;
    try {
      const next = await client.listAutomationRuns(automationId, 100);
      if (mounted.current && request === generation.current) {
        setHistory({ automationId, records: next });
        setError(null);
      }
    } catch (loadError) {
      if (mounted.current && request === generation.current) setError(errorText(loadError));
    }
  }, [automationId, client]);

  useEffect(() => {
    const request = ++generation.current;
    client
      .listAutomationRuns(automationId, 100)
      .then((next) => {
        if (!mounted.current || request !== generation.current) return;
        setHistory({ automationId, records: next });
        setError(null);
      })
      .catch((loadError) => {
        if (mounted.current && request === generation.current) setError(errorText(loadError));
      });
    const seen = new Set<number>();
    const unsubscribe = wsChannel.subscribeGlobal((event: GlobalEvent) => {
      if (
        event.kind !== "automation_run_changed" ||
        event.data.automation_id !== automationId ||
        seen.has(event.seq)
      )
        return;
      seen.add(event.seq);
      void refresh();
    });
    const unsubReconnected = wsChannel.onReconnected(() => void refresh());
    return () => {
      unsubscribe();
      unsubReconnected();
    };
  }, [automationId, client, refresh]);

  const rerun = async (record: RunRecord) => {
    setBusyRun(record.run_id);
    setError(null);
    try {
      await onRerun(record.run_id);
      await refresh();
    } catch (rerunError) {
      if (mounted.current) setError(errorText(rerunError));
    } finally {
      if (mounted.current) setBusyRun(null);
    }
  };

  const openSession = async (sessionId: string) => {
    setBusyRun(sessionId);
    setError(null);
    try {
      const session = await client.loadSession(sessionId);
      await onOpenSession(session);
    } catch (openError) {
      if (mounted.current) setError(errorText(openError));
    } finally {
      if (mounted.current) setBusyRun(null);
    }
  };

  return (
    <div className="flex flex-col gap-2">
      {error && (
        <div role="alert" className="rounded-sm bg-destructive/10 p-2 text-[12px] text-danger">
          {error}
        </div>
      )}
      {!records ? (
        <div role="status" className="p-2 text-[12px] text-muted-foreground">
          Loading run history…
        </div>
      ) : records.length === 0 ? (
        <div className="p-2 text-[12px] text-muted-foreground">No runs recorded.</div>
      ) : (
        <ol className="flex flex-col gap-2">
          {records.map((record) => (
            <li key={record.run_id} className="rounded-sm border border-border p-2 text-[12px]">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-medium">{record.status}</span>
                <span className="text-muted-foreground">scheduled {record.scheduled_for}</span>
                {(record.status === "failed" || record.status === "cancelled") && (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    aria-label={`Rerun run ${record.run_id}`}
                    onClick={() => void rerun(record)}
                    disabled={busyRun !== null}
                  >
                    {busyRun === record.run_id ? "Rerunning…" : "Rerun"}
                  </Button>
                )}
              </div>
              <div className="mt-1 text-[11px] text-muted-foreground">
                Started {record.started_at} · Finished {record.finished_at ?? "—"}
              </div>
              {record.flags.length > 0 && (
                <div className="mt-1">Flags: {record.flags.join(", ")}</div>
              )}
              {record.note && <div className="mt-1 text-danger">Note: {record.note}</div>}
              {record.worktree_path && (
                <div className="mt-1 break-all font-mono text-[11px]">{record.worktree_path}</div>
              )}
              {record.session_id && (
                <a
                  href={`#/sessions/${encodeURIComponent(record.session_id)}`}
                  className="mt-1 inline-block text-primary underline underline-offset-2 focus-visible:outline-2 focus-visible:outline-ring"
                  aria-label={`Open session ${record.session_id}`}
                  onClick={(event) => {
                    event.preventDefault();
                    void openSession(record.session_id!);
                  }}
                >
                  Open session {record.session_id}
                </a>
              )}
            </li>
          ))}
        </ol>
      )}
    </div>
  );
}

function targetText(target: AutomationTarget): string {
  if (target.kind === "repo")
    return `repo: ${target.project || "main"}${target.worktree ? " · worktree" : " · main checkout"}`;
  if (target.kind === "workspace") return `workspace: ${target.path}`;
  return `session: ${target.id}`;
}

interface AutomationsPanelProps {
  client: DaemonClient;
  onOpenSession: (session: SessionResponse) => void | Promise<void>;
}

/** Automation management is a daemon-backed view: event payloads invalidate
 * fetches; they never synthesize enabled/run state in the browser. */
export function AutomationsPanel({ client, onOpenSession }: AutomationsPanelProps) {
  const [automations, setAutomations] = useState<Automation[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [showCreate, setShowCreate] = useState(false);
  const [editing, setEditing] = useState<Automation | null>(null);
  const [historyId, setHistoryId] = useState<string | null>(null);
  const selectedHistory = automations?.find((item) => item.id === historyId);
  const historyOpen = selectedHistory !== undefined;
  const panelContent = useRef<HTMLDivElement>(null);
  const closeHistory = useRef<HTMLButtonElement>(null);
  const historyTrigger = useRef<HTMLButtonElement | null>(null);
  const newAutomationTrigger = useRef<HTMLButtonElement>(null);
  const historyWasOpen = useRef(false);
  const mounted = useRef(true);
  const generation = useRef(0);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const refresh = useCallback(async (): Promise<string | null> => {
    const request = ++generation.current;
    try {
      const response = await client.listAutomations();
      if (mounted.current && request === generation.current) {
        setAutomations(response.automations);
        setError(null);
        return null;
      }
    } catch (loadError) {
      if (mounted.current && request === generation.current) {
        const message = errorText(loadError);
        setError(message);
        return message;
      }
    }
    return null;
  }, [client]);

  useEffect(() => {
    const request = ++generation.current;
    client
      .listAutomations()
      .then((response) => {
        if (!mounted.current || request !== generation.current) return;
        setAutomations(response.automations);
        setError(null);
      })
      .catch((loadError) => {
        if (mounted.current && request === generation.current) setError(errorText(loadError));
      });
    const seen = new Set<number>();
    const unsubscribe = wsChannel.subscribeGlobal((event: GlobalEvent) => {
      if (
        (event.kind !== "automation_changed" && event.kind !== "automation_run_changed") ||
        seen.has(event.seq)
      )
        return;
      seen.add(event.seq);
      void refresh();
    });
    const unsubReconnected = wsChannel.onReconnected(() => void refresh());
    return () => {
      unsubscribe();
      unsubReconnected();
    };
  }, [client, refresh]);

  useEffect(() => {
    const background = panelContent.current;
    if (!historyOpen || !background) return;
    background.setAttribute("inert", "");
    return () => background.removeAttribute("inert");
  }, [historyOpen]);

  useEffect(() => {
    if (historyOpen) {
      historyWasOpen.current = true;
      return;
    }
    if (!historyId || !historyWasOpen.current) return;
    historyWasOpen.current = false;
    setHistoryId(null);
    const trigger = historyTrigger.current;
    const fallback = canFocus(trigger)
      ? trigger
      : canFocus(newAutomationTrigger.current)
        ? newAutomationTrigger.current
        : Array.from(
            panelContent.current?.querySelectorAll<HTMLElement>(focusableSelector) ?? [],
          ).find(canFocus);
    fallback?.focus();
  }, [historyId, historyOpen]);

  const act = async (id: string, action: () => Promise<unknown>, throwOnError = false) => {
    setBusyId(id);
    setError(null);
    setNotice(null);
    try {
      const acceptedRunId = (await action()) as string | undefined;
      if (typeof acceptedRunId === "string" && mounted.current) {
        setNotice(`Run accepted: ${acceptedRunId}`);
        const refreshError = await refresh();
        if (refreshError && mounted.current)
          setError(`Run ${acceptedRunId} was accepted, but refresh failed: ${refreshError}`);
      } else {
        await refresh();
      }
    } catch (actionError) {
      if (throwOnError) throw actionError;
      if (mounted.current) setError(errorText(actionError));
    } finally {
      if (mounted.current) setBusyId(null);
    }
  };

  const save = async (value: AutomationInput | AutomationPatch) => {
    if (editing) await client.patchAutomation(editing.id, value);
    else await client.createAutomation(value as AutomationInput);
    setShowCreate(false);
    setEditing(null);
    await refresh();
  };

  return (
    <div ref={panelContent} className="mx-auto flex w-full max-w-5xl flex-col gap-3 p-3 sm:p-5">
      <header className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h1 className="text-lg font-semibold">Automations</h1>
          <p className="text-[12px] text-muted-foreground">
            Cron schedules, prompts, run history, and daemon-authoritative controls.
          </p>
        </div>
        <Button
          ref={newAutomationTrigger}
          type="button"
          onClick={() => {
            setShowCreate(true);
            setEditing(null);
            setError(null);
            setNotice(null);
          }}
          disabled={showCreate || editing !== null}
        >
          <Plus size={14} /> New automation
        </Button>
      </header>
      {error && (
        <div
          role="alert"
          className="rounded-md border border-destructive/50 p-3 text-[13px] text-danger"
        >
          {error}
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="ml-2"
            aria-label="Retry automations"
            onClick={() => void refresh()}
          >
            Retry
          </Button>
        </div>
      )}
      {notice && (
        <div role="status" className="rounded-md border border-border p-2 text-[12px]">
          {notice}
        </div>
      )}
      {showCreate && !editing && (
        <AutomationForm
          onSubmit={save}
          onCancel={() => {
            setShowCreate(false);
            setError(null);
          }}
        />
      )}
      {editing && (
        <AutomationForm
          initial={editing}
          client={client}
          onSubmit={save}
          onCancel={() => {
            setEditing(null);
            setError(null);
          }}
        />
      )}
      {!automations ? (
        !error && (
          <div role="status" className="p-3 text-[13px] text-muted-foreground">
            Loading automations…
          </div>
        )
      ) : automations.length === 0 ? (
        <div className="rounded-md border border-dashed border-border p-5 text-center text-[13px] text-muted-foreground">
          No automations yet. Create one to schedule a prompt.
        </div>
      ) : (
        <ul className="grid gap-3 lg:grid-cols-2" aria-label="Automation definitions">
          {automations.map((item) => (
            <li
              key={item.id}
              className="flex flex-col gap-3 rounded-md border border-border bg-card p-3"
            >
              <div className="flex min-w-0 items-start justify-between gap-2">
                <div className="min-w-0">
                  <h2 className="truncate text-[14px] font-semibold">{item.name}</h2>
                  <div className="mt-1 flex flex-wrap gap-x-2 text-[11px] text-muted-foreground">
                    <span>{item.enabled ? "enabled" : "disabled"}</span>
                    <span>created by {item.created_by}</span>
                  </div>
                </div>
                <Clock3 size={15} className="shrink-0 text-muted-foreground" />
              </div>
              <div className="text-[12px]">
                <span className="font-mono">
                  {item.when.kind === "cron" ? item.when.expr : "now"}
                </span>
                {item.when.kind === "cron" && (
                  <span className="ml-2 text-muted-foreground">{item.when.tz}</span>
                )}
              </div>
              <div className="break-words text-[12px] text-muted-foreground">
                Target: {targetText(item.target)}
              </div>
              <div className="text-[11px] text-muted-foreground">
                Last run: {item.last_run_at ?? "never"}
              </div>
              <div className="flex flex-wrap gap-1.5 border-t border-border pt-2">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  aria-label={`${item.enabled ? "Pause" : "Resume"} ${item.name}`}
                  disabled={busyId !== null || editing !== null}
                  onClick={() =>
                    void act(item.id, () =>
                      item.enabled
                        ? client.pauseAutomation(item.id)
                        : client.resumeAutomation(item.id),
                    )
                  }
                >
                  {busyId === item.id ? "Working…" : item.enabled ? "Pause" : "Resume"}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  aria-label={`Run now ${item.name}`}
                  disabled={busyId !== null || editing !== null}
                  onClick={() =>
                    void act(item.id, async () => {
                      const accepted = await client.runAutomation(item.id);
                      return accepted.run_id;
                    })
                  }
                >
                  <Play size={12} /> Run now
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  aria-label={`History ${item.name}`}
                  onClick={(event) => {
                    historyTrigger.current = event.currentTarget;
                    setHistoryId(item.id);
                  }}
                >
                  <History size={12} /> History
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  aria-label={`Edit ${item.name}`}
                  disabled={busyId !== null || editing !== null}
                  onClick={() => {
                    setEditing(item);
                    setShowCreate(false);
                    setError(null);
                    setNotice(null);
                  }}
                >
                  <Pencil size={12} /> Edit
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  className="text-danger"
                  aria-label={`Delete ${item.name}`}
                  disabled={busyId !== null || editing !== null}
                  onClick={() => {
                    if (
                      window.confirm(`Delete automation "${item.name}"? Run history is preserved.`)
                    )
                      void act(item.id, () => client.deleteAutomation(item.id));
                  }}
                >
                  <Trash2 size={12} /> Delete
                </Button>
              </div>
            </li>
          ))}
        </ul>
      )}
      <Dialog.Root
        open={historyOpen}
        onOpenChange={(open) => {
          if (!open) setHistoryId(null);
        }}
      >
        {selectedHistory && (
          <Dialog.Portal>
            <Dialog.Overlay className="fixed inset-0 z-50 bg-background/70 backdrop-blur-[1px]" />
            <Dialog.Content
              aria-modal="true"
              aria-label={`${selectedHistory.name} run history`}
              className="fixed inset-y-0 right-0 z-50 m-2 flex w-[calc(100%-1rem)] max-w-lg flex-col gap-3 overflow-y-auto rounded-md border border-border bg-card p-4 shadow-lg sm:m-4"
              onOpenAutoFocus={(event) => {
                event.preventDefault();
                closeHistory.current?.focus();
              }}
              onCloseAutoFocus={(event) => {
                event.preventDefault();
                if (canFocus(historyTrigger.current)) historyTrigger.current?.focus();
                else if (canFocus(newAutomationTrigger.current))
                  newAutomationTrigger.current?.focus();
              }}
              onKeyDown={(event) => {
                if (event.key !== "Tab") return;
                const focusable = Array.from(
                  event.currentTarget.querySelectorAll<HTMLElement>(focusableSelector),
                );
                const first = focusable[0];
                const last = focusable.at(-1);
                if (!first || !last) return;
                if (event.shiftKey && document.activeElement === first) {
                  event.preventDefault();
                  last.focus();
                } else if (!event.shiftKey && document.activeElement === last) {
                  event.preventDefault();
                  first.focus();
                }
              }}
            >
              <div className="flex items-center justify-between gap-2">
                <Dialog.Title className="text-[14px] font-semibold">
                  {selectedHistory.name} run history
                </Dialog.Title>
                <Button
                  ref={closeHistory}
                  type="button"
                  size="icon"
                  variant="ghost"
                  aria-label="Close run history"
                  onClick={() => setHistoryId(null)}
                >
                  <X size={15} />
                </Button>
              </div>
              <RunHistory
                automationId={selectedHistory.id}
                client={client}
                onRerun={(runId) =>
                  act(
                    selectedHistory.id,
                    async () => (await client.rerunAutomationRun(runId)).run_id,
                    true,
                  )
                }
                onOpenSession={onOpenSession}
              />
            </Dialog.Content>
          </Dialog.Portal>
        )}
      </Dialog.Root>
    </div>
  );
}
