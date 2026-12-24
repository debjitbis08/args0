export type AppTab =
  | "stream"
  | "files"
  | "review"
  | "ledger"
  | "kernel"
  | "vault"
  | "settings";

const TAB_LABELS: Record<AppTab, string> = {
  stream: "Stream",
  files: "Files",
  review: "Review",
  ledger: "Ledger",
  kernel: "Kernel",
  vault: "Artifacts & Backups",
  settings: "Settings",
};

/**
 * Formats the browser tab title using the active project name and either the
 * active thread title (when on the Stream tab) or the focused navigation item.
 */
export function formatDocumentTitle(params: {
  project: string | null | undefined;
  tab: AppTab;
  threadTitle?: string | null;
  /** Threads waiting for the user; shown as a "(n)" prefix. */
  waiting?: number;
}): string {
  const projectName = (params.project ?? "").trim() || "args[0]";
  const threadTitle = (params.threadTitle ?? "").trim();
  const focusLabel =
    params.tab === "stream"
      ? threadTitle || TAB_LABELS.stream
      : TAB_LABELS[params.tab];
  const prefix = params.waiting ? `(${params.waiting}) ` : "";
  return `${prefix}${projectName} — ${focusLabel}`;
}
