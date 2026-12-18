/**
 * Tool-aware formatting for ACP tool calls. Providers disagree on field names
 * (`command` vs `CommandLine`, `file_path` vs `Path`, ...), so every accessor below
 * tries the known spellings and falls back to generic JSON.
 */

type Obj = Record<string, unknown>;

const isObj = (v: unknown): v is Obj =>
  typeof v === "object" && v !== null && !Array.isArray(v);

function pickStr(o: unknown, keys: string[]): string | null {
  if (!isObj(o)) return null;
  for (const k of keys) {
    const v = o[k];
    if (typeof v === "string" && v.trim() !== "") return v;
  }
  return null;
}

function pickNum(o: unknown, keys: string[]): number | null {
  if (!isObj(o)) return null;
  for (const k of keys) {
    const v = o[k];
    if (typeof v === "number" && Number.isFinite(v)) return v;
  }
  return null;
}

const COMMAND_KEYS = ["command", "CommandLine", "commandLine", "cmd", "Command"];
const PATH_KEYS = ["file_path", "filePath", "path", "Path", "notebook_path", "AbsolutePath", "TargetFile"];
const QUERY_KEYS = ["query", "Query", "pattern", "Pattern", "SearchPath", "url", "Url"];
const OLD_KEYS = ["old_string", "oldString", "Target", "TargetContent", "oldText"];
const NEW_KEYS = ["new_string", "newString", "Replacement", "ReplacementContent", "newText", "content", "CodeContent"];

export interface ToolCallLike {
  title: string;
  kind?: string | null;
  input?: unknown;
  output?: unknown;
}

export type StepStatus =
  | "pending"
  | "in_progress"
  | "done"
  | "skipped"
  | "failed";

export interface StepItem {
  title: string;
  status: StepStatus;
}

export interface StepsSummary {
  total: number;
  done: number;
  inProgress: number;
  pending: number;
  skipped: number;
  failed: number;
  active: StepItem[];
  allComplete: boolean;
}

export type ToolInputView =
  | { kind: "steps"; steps: StepItem[]; summary: StepsSummary }
  | { kind: "command"; command: string; cwd: string | null; description: string | null }
  | { kind: "file"; path: string; lines: string | null }
  | { kind: "edit"; path: string | null; oldText: string; newText: string }
  | { kind: "query"; query: string }
  | { kind: "fields"; fields: { key: string; value: string; multiline: boolean }[] }
  | { kind: "none" };

/** Shortens absolute worktree/home paths for display. */
export function displayPath(path: string): string {
  const wt = /\/worktrees\/[^/]+\/(.+)$/.exec(path);
  if (wt) return wt[1];
  const home = /^\/(?:home|Users)\/[^/]+\/(.+)$/.exec(path);
  return home ? `~/${home[1]}` : path;
}

function commandOf(input: unknown): string | null {
  return (
    pickStr(input, COMMAND_KEYS) ??
    (isObj(input) ? pickStr(input.action, COMMAND_KEYS) : null)
  );
}

function lineRange(input: unknown): string | null {
  const start = pickNum(input, ["StartLine", "start_line", "startLine", "offset", "line"]);
  const end = pickNum(input, ["EndLine", "end_line", "endLine"]);
  const limit = pickNum(input, ["limit"]);
  if (start === null) return null;
  if (end !== null) return `${start}-${end}`;
  if (limit !== null) return `${start}-${start + limit - 1}`;
  return `${start}`;
}

const STEPS_TITLE_RE = /^(?:[a-z0-9_.-]+:)?(?:update[_ -]?steps|steps|checklist)$/i;
const UPDATE_STEPS_TITLE_RE = /^(?:[a-z0-9_.-]+:)?update[_ -]?steps$/i;
const TODO_TITLE_RE = /^(?:[a-z0-9_.-]+:)?todo(?:[_ -]?write)?$/i;
const PLAN_TITLE_RE = /^(?:[a-z0-9_.-]+:)?update[_ -]?plan$/i;

/** Normalizes step/todo/plan status spellings into the five canonical step statuses. */
export function normalizeStepStatus(raw: unknown): StepStatus | null {
  if (typeof raw !== "string") return null;
  const norm = raw.trim().toLowerCase().replace(/[\s-]+/g, "_");
  switch (norm) {
    case "pending":
    case "todo":
    case "not_started":
    case "queued":
      return "pending";
    case "in_progress":
    case "running":
    case "active":
      return "in_progress";
    case "done":
    case "completed":
    case "complete":
    case "finished":
      return "done";
    case "skipped":
    case "skip":
    case "cancelled":
    case "canceled":
      return "skipped";
    case "failed":
    case "fail":
    case "error":
      return "failed";
    default:
      return null;
  }
}

/** Whether a tool call title refers to an agent checklist/steps update tool. */
export function isStepsToolTitle(title: string): boolean {
  return STEPS_TITLE_RE.test(title.trim());
}

function isTodoToolTitle(title: string): boolean {
  return TODO_TITLE_RE.test(title.trim());
}

function isPlanToolTitle(title: string): boolean {
  return PLAN_TITLE_RE.test(title.trim());
}

function parseStepList(
  raw: unknown,
  titleKeys: string[],
  allowEmpty: boolean
): StepItem[] | null {
  let list: unknown = raw;
  if (typeof list === "string") {
    const trimmed = list.trim();
    if (!trimmed.startsWith("[")) return null;
    try {
      list = JSON.parse(trimmed);
    } catch {
      return null;
    }
  }
  if (!Array.isArray(list)) return null;
  if (list.length === 0) return allowEmpty ? [] : null;
  const steps: StepItem[] = [];
  for (const item of list) {
    if (!isObj(item)) return null;
    const title = pickStr(item, titleKeys);
    if (!title) return null;
    const status = normalizeStepStatus(item.status ?? item.Status);
    if (!status) return null;
    steps.push({ title: title.trim(), status });
  }
  return steps;
}

function extractStepsFromObj(obj: unknown, title: string): StepItem[] | null {
  if (!isObj(obj)) return null;
  if ("steps" in obj || "Steps" in obj) {
    const steps = parseStepList(
      obj.steps ?? obj.Steps,
      ["title", "Title"],
      isStepsToolTitle(title)
    );
    if (steps !== null) return steps;
  }
  if (isTodoToolTitle(title) && "todos" in obj) {
    const steps = parseStepList(obj.todos, ["content", "title", "Title"], true);
    if (steps !== null) return steps;
  }
  if (isPlanToolTitle(title) && "plan" in obj) {
    const steps = parseStepList(obj.plan, ["step", "title", "content"], true);
    if (steps !== null) return steps;
  }
  return null;
}

/** Extracts a validated step checklist from `update_steps` (or compatible todo/plan) payloads. */
export function extractSteps(tc: ToolCallLike): StepItem[] | null {
  const fromInput = extractStepsFromObj(tc.input, tc.title);
  if (fromInput !== null) return fromInput;
  if (isStepsToolTitle(tc.title)) {
    return extractStepsFromObj(tc.output, tc.title);
  }
  return null;
}

/** Computes counts and completion metadata for a list of steps. */
export function summarizeSteps(steps: readonly StepItem[]): StepsSummary {
  let done = 0;
  let inProgress = 0;
  let pending = 0;
  let skipped = 0;
  let failed = 0;
  const active: StepItem[] = [];
  for (const step of steps) {
    switch (step.status) {
      case "done":
        done++;
        break;
      case "in_progress":
        inProgress++;
        active.push(step);
        break;
      case "pending":
        pending++;
        break;
      case "skipped":
        skipped++;
        break;
      case "failed":
        failed++;
        break;
    }
  }
  const total = steps.length;
  return {
    total,
    done,
    inProgress,
    pending,
    skipped,
    failed,
    active,
    allComplete: total > 0 && inProgress === 0 && pending === 0 && failed === 0,
  };
}

/** Formats a compact one-line progress preview for a steps tool call. */
export function formatStepsPreview(
  summary: StepsSummary,
  steps: readonly StepItem[]
): string {
  if (summary.total === 0) return "Cleared";
  if (summary.active.length === 1) {
    return `${summary.done}/${summary.total} done · ${summary.active[0].title}`;
  }
  if (summary.active.length > 1) {
    return `${summary.done}/${summary.total} done · ${summary.active[0].title} (+${summary.active.length - 1} active)`;
  }
  if (summary.failed > 0) {
    const firstFailed = steps.find((s) => s.status === "failed");
    return `${summary.done}/${summary.total} done · ${summary.failed} failed${
      firstFailed ? ` · ${firstFailed.title}` : ""
    }`;
  }
  if (summary.allComplete) {
    return `${summary.done}/${summary.total} done${
      summary.skipped > 0 ? ` · ${summary.skipped} skipped` : ""
    }`;
  }
  const firstPending = steps.find((s) => s.status === "pending");
  return `${summary.done}/${summary.total} done${
    firstPending ? ` · Next: ${firstPending.title}` : ""
  }`;
}

/** Returns a human-friendly display title for tool calls such as `update_steps`. */
export function toolDisplayTitle(tc: Pick<ToolCallLike, "title">): string {
  if (UPDATE_STEPS_TITLE_RE.test(tc.title.trim())) {
    return "Update steps";
  }
  return tc.title;
}

/** Interprets a tool's input by tool kind and the fields present. */
export function toolInputView(tc: ToolCallLike): ToolInputView {
  const steps = extractSteps(tc);
  if (steps !== null) {
    return { kind: "steps", steps, summary: summarizeSteps(steps) };
  }
  const input = tc.input;
  const kind = (tc.kind ?? "").toLowerCase();
  const command = commandOf(input);
  if (command && (kind === "execute" || kind === "" || kind === "other" || kind === "think")) {
    return {
      kind: "command",
      command,
      cwd: pickStr(input, ["cwd", "Cwd", "workdir"]) ??
        (isObj(input) ? pickStr(input.action, ["cwd"]) : null),
      description: pickStr(input, ["description", "toolSummary", "Description"]),
    };
  }
  const path = pickStr(input, PATH_KEYS);
  const oldText = pickStr(input, OLD_KEYS);
  const newText = pickStr(input, NEW_KEYS);
  if ((kind === "edit" || kind === "delete" || kind === "move") && (oldText !== null || newText !== null)) {
    return { kind: "edit", path, oldText: oldText ?? "", newText: newText ?? "" };
  }
  if (path && (kind === "read" || kind === "edit" || kind === "delete" || kind === "move")) {
    return { kind: "file", path, lines: lineRange(input) };
  }
  const query = pickStr(input, QUERY_KEYS);
  if (query && (kind === "search" || kind === "fetch")) return { kind: "query", query };
  if (command) {
    return { kind: "command", command, cwd: pickStr(input, ["cwd"]), description: null };
  }
  if (!isObj(input) || Object.keys(input).length === 0) return { kind: "none" };
  return {
    kind: "fields",
    fields: Object.entries(input).map(([key, v]) => {
      const value = typeof v === "string" ? v : JSON.stringify(v, null, 2);
      return { key, value, multiline: value.includes("\n") || value.length > 80 };
    }),
  };
}

/** One-line preview for the collapsed header (command, path, or query). */
export function toolPreview(tc: ToolCallLike): string | null {
  const view = toolInputView(tc);
  let text: string | null = null;
  switch (view.kind) {
    case "steps":
      text = formatStepsPreview(view.summary, view.steps);
      break;
    case "command":
      text = view.command;
      break;
    case "file":
      text = view.lines ? `${displayPath(view.path)}:${view.lines}` : displayPath(view.path);
      break;
    case "edit":
      text = view.path ? displayPath(view.path) : null;
      break;
    case "query":
      text = view.query;
      break;
    default:
      text = null;
  }
  if (!text) return null;
  const firstLine = text.split("\n")[0].trim();
  // Skip previews that only repeat the title (some providers title calls by their command).
  if (tc.title.trim() === firstLine || tc.title.trim() === text.trim()) return null;
  return firstLine.length > 160 ? `${firstLine.slice(0, 157)}…` : firstLine;
}

export interface ToolOutputView {
  /** Plain text output (stdout/text blocks), or null when the output is structured. */
  text: string | null;
  exitCode: number | null;
  /** File diffs from ACP `diff` content blocks. */
  diffs: { path: string; oldText: string; newText: string }[];
  /** Structured output with no text form, rendered as JSON. */
  json: unknown;
}

function textOfBlock(block: unknown): string | null {
  if (typeof block === "string") return block;
  if (!isObj(block)) return null;
  if (block.type === "text" && typeof block.text === "string") return block.text;
  if (block.type === "content") return textOfBlock(block.content);
  if (typeof block.text === "string") return block.text;
  return null;
}

const EXIT_CODE_KEYS = ["exit_code", "exitCode", "ExitCode"];

/** Extracts a command exit code from structured tool output when present. */
export function toolExitCode(output: unknown): number | null {
  return pickNum(output, EXIT_CODE_KEYS);
}

/**
 * Returns the UI status for a tool call, treating `"completed"` calls with a non-zero
 * exit code or `isError` output flag as `"failed"`.
 */
export function effectiveToolStatus(
  tc: Pick<ToolCallLike, "output"> & { status: string }
): string {
  const norm = tc.status.trim().toLowerCase();
  if (norm === "completed") {
    const code = toolExitCode(tc.output);
    if (code !== null && code !== 0) {
      return "failed";
    }
    if (isObj(tc.output) && (tc.output.isError === true || tc.output.is_error === true)) {
      return "failed";
    }
  }
  return tc.status;
}

/** Normalizes a tool's output into text + exit code + diffs, falling back to JSON. */
export function toolOutputView(output: unknown): ToolOutputView {
  const view: ToolOutputView = { text: null, exitCode: null, diffs: [], json: undefined };
  if (output === null || output === undefined) return view;
  if (typeof output === "string") return { ...view, text: output };
  if (Array.isArray(output)) {
    const texts: string[] = [];
    let structured = false;
    for (const block of output) {
      const t = textOfBlock(block);
      if (t !== null) {
        texts.push(t);
      } else if (isObj(block) && block.type === "diff" && typeof block.path === "string") {
        view.diffs.push({
          path: block.path,
          oldText: typeof block.oldText === "string" ? block.oldText : "",
          newText: typeof block.newText === "string" ? block.newText : "",
        });
      } else {
        structured = true;
      }
    }
    if (structured) return { ...view, diffs: [], json: output };
    return { ...view, text: texts.length > 0 ? texts.join("\n") : null };
  }
  if (!isObj(output)) return { ...view, json: output };
  if (Object.keys(output).length === 0) return view;
  view.exitCode = toolExitCode(output);
  const direct = pickStr(output, ["output", "stdout", "result", "text", "content"]);
  const stderr = pickStr(output, ["stderr"]);
  if (direct !== null || stderr !== null) {
    view.text = [direct, stderr ? `[stderr]\n${stderr}` : null].filter(Boolean).join("\n");
    return view;
  }
  const rest = Object.keys(output).filter((k) => !EXIT_CODE_KEYS.includes(k));
  if (rest.length > 0) view.json = output;
  return view;
}

/** Splits long text for "Show full output (N lines)" truncation. */
export function truncateLines(
  text: string,
  maxLines: number,
  maxChars = maxLines * 200
): { shown: string; totalLines: number; truncated: boolean } {
  const lines = text.replace(/\r\n/g, "\n").replace(/\n+$/, "").split("\n");
  let shown = lines.slice(0, maxLines).join("\n");
  let truncated = lines.length > maxLines;
  if (shown.length > maxChars) {
    shown = shown.slice(0, maxChars);
    truncated = true;
  }
  return { shown, totalLines: lines.length, truncated };
}
