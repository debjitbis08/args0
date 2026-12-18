import type { ScratchpadItem } from "../types";

export function sortScratchpadItems(items: readonly ScratchpadItem[]): ScratchpadItem[] {
  return [...items].sort((a, b) => b.created_at - a.created_at);
}

export function pruneSelectedIds(
  selected: ReadonlySet<string>,
  items: readonly ScratchpadItem[]
): Set<string> {
  if (selected.size === 0) return new Set();
  const validIds = new Set(items.map((item) => item.id));
  const next = new Set<string>();
  for (const id of selected) {
    if (validIds.has(id)) next.add(id);
  }
  return next;
}

const BULLET_PREFIX_RE = /^(?:[-*+]\s+|\d+[.)]\s+)/;

function formatBulletItem(text: string): string {
  const lines = text.split("\n");
  const first = lines[0] ?? "";
  const formattedFirst = BULLET_PREFIX_RE.test(first) ? first : `- ${first}`;
  if (lines.length === 1) return formattedFirst;
  const rest = lines.slice(1).map((line) => (line.length > 0 ? `  ${line}` : ""));
  return [formattedFirst, ...rest].join("\n");
}

/**
 * Formats one or more selected scratchpad notes into composer draft text.
 * A single note is returned as-is; multiple notes are formatted as a bulleted list.
 */
export function formatScratchpadThreadText(items: readonly ScratchpadItem[]): string {
  const texts = items
    .map((item) => item.text.trim())
    .filter((text) => text.length > 0);
  if (texts.length === 0) return "";
  if (texts.length === 1) return texts[0];
  return texts.map(formatBulletItem).join("\n");
}
