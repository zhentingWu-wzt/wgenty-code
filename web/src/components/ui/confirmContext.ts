import { createContext, useContext, type ReactNode } from "react";

export interface ConfirmOptions {
  title: string;
  message: ReactNode;
  /** Confirm button label (defaults to "Confirm"). */
  confirmLabel?: string;
  /** Cancel button label (defaults to "Cancel"). */
  cancelLabel?: string;
  /** Red destructive confirm button + alertdialog semantics. */
  destructive?: boolean;
}

export type ConfirmFn = (options: ConfirmOptions) => Promise<boolean>;

export const ConfirmContext = createContext<ConfirmFn | null>(null);

/**
 * Imperative confirmation dialog hook. Resolves `true` on confirm, `false` on
 * cancel (backdrop click, Esc, or Cancel button). Drop-in for the control
 * flow of the old `if (!window.confirm(...)) return;` pattern:
 *
 *   const confirm = useConfirm();
 *   if (!(await confirm({ title: "...", message: "...", destructive: true }))) return;
 *
 * Must be rendered inside <ConfirmProvider>.
 */
export function useConfirm(): ConfirmFn {
  const fn = useContext(ConfirmContext);
  if (!fn) throw new Error("useConfirm must be used within <ConfirmProvider>");
  return fn;
}
