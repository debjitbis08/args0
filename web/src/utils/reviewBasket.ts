import type { ReviewComment } from "../types";
import type { NewReviewComment } from "../components/DiffViewer";
import { getActiveProjectId } from "./apiAuth";

const STORAGE_KEY = "args0.review_basket.v1";
/** Max chars of the anchored diff line quoted per comment in the prompt. */
const MAX_QUOTED_LINE_CHARS = 200;

function storageKey(): string {
  const project = getActiveProjectId();
  return project ? `${STORAGE_KEY}:${project}` : STORAGE_KEY;
}

export type ReviewBasket = Record<string, ReviewComment[]>;

export function basketKeyForWorktree(slug: string): string {
  return `wt:${slug}`;
}

export function basketKeyForMessage(messageId: number): string {
  return `msg:${messageId}`;
}

export function loadReviewBasket(): ReviewBasket {
  try {
    const raw = localStorage.getItem(storageKey());
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return {};
    const out: ReviewBasket = {};
    for (const [key, list] of Object.entries(parsed)) {
      if (!Array.isArray(list)) continue;
      const valid = list.filter(
        (c): c is ReviewComment =>
          !!c &&
          typeof c.id === "string" &&
          typeof c.path === "string" &&
          typeof c.line === "number" &&
          (c.side === "old" || c.side === "new") &&
          typeof c.body === "string"
      );
      if (valid.length > 0) out[key] = valid;
    }
    return out;
  } catch {
    return {};
  }
}

export function saveReviewBasket(basket: ReviewBasket): void {
  try {
    const compact: ReviewBasket = {};
    for (const [k, v] of Object.entries(basket)) {
      if (v.length > 0) compact[k] = v;
    }
    localStorage.setItem(storageKey(), JSON.stringify(compact));
  } catch {
    // Storage may be unavailable (private mode / quota); the basket stays in memory.
  }
}

export function makeReviewComment(c: NewReviewComment): ReviewComment {
  const id =
    typeof crypto !== "undefined" && "randomUUID" in crypto
      ? crypto.randomUUID()
      : `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  return { ...c, id, created_at: Date.now() };
}

export function sortComments(comments: ReviewComment[]): ReviewComment[] {
  return [...comments].sort(
    (a, b) =>
      a.path.localeCompare(b.path) ||
      a.line - b.line ||
      (a.side === b.side ? 0 : a.side === "old" ? -1 : 1) ||
      a.created_at - b.created_at
  );
}

function quoteLine(text: string): string {
  const trimmed = text.replace(/\s+$/, "");
  if (!trimmed.trim()) return "";
  return trimmed.length > MAX_QUOTED_LINE_CHARS
    ? `${trimmed.slice(0, MAX_QUOTED_LINE_CHARS)}…`
    : trimmed;
}

/** Formats accumulated inline review comments into a single dispatch for the coder role. */
export function buildReviewCommentsPrompt(opts: {
  coderRole: string;
  comments: ReviewComment[];
  worktree?: string | null;
  messageId?: number | null;
}): string {
  const sorted = sortComments(opts.comments);
  const n = sorted.length;
  const where = opts.messageId
    ? `the changes in #${opts.messageId}${
        opts.worktree ? ` (worktree \`${opts.worktree}\`)` : ""
      }`
    : opts.worktree
    ? `worktree \`${opts.worktree}\``
    : "the current changes";
  const lines: string[] = [
    `@${opts.coderRole} Please address ${n} inline review comment${
      n === 1 ? "" : "s"
    } on ${where}:`,
    "",
  ];
  sorted.forEach((c, i) => {
    const loc = `${c.path}:${c.line}${c.side === "old" ? " (removed line)" : ""}`;
    const body = c.body.trim().replace(/\n/g, "\n   ");
    lines.push(`${i + 1}. \`${loc}\` — ${body}`);
    const quoted = quoteLine(c.line_text);
    if (quoted) lines.push(`   > \`${quoted.replace(/`/g, "'")}\``);
  });
  lines.push(
    "",
    "Reply briefly per comment with what you changed (or why not), and keep tests/checks passing."
  );
  return lines.join("\n");
}
