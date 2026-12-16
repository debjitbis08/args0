import type { ToolCallState } from "../types";

export type TurnSegment =
  | { kind: "text"; text: string }
  | { kind: "tools"; calls: ToolCallState[] };

/**
 * Splits a turn's streamed text at each tool call's `text_offset` so text and tool calls
 * render in arrival order. Consecutive tool calls (with no visible text between them)
 * form one group. `clean` post-processes each text slice (e.g. protocol-block stripping);
 * slices that clean to blank are dropped and the groups around them merge. Calls without
 * an offset (recorded before offsets existed) sort to the start, matching the old layout.
 */
export function buildTurnSegments(
  text: string,
  calls: ToolCallState[],
  clean: (slice: string) => string = (s) => s
): TurnSegment[] {
  const out: TurnSegment[] = [];
  const pushText = (raw: string) => {
    const t = clean(raw);
    if (t.trim()) out.push({ kind: "text", text: t });
  };
  let pos = 0;
  for (const tc of calls) {
    const off = Math.min(Math.max(tc.text_offset ?? 0, pos), text.length);
    if (off > pos) {
      pushText(text.slice(pos, off));
      pos = off;
    }
    const last = out[out.length - 1];
    if (last?.kind === "tools") last.calls.push(tc);
    else out.push({ kind: "tools", calls: [tc] });
  }
  if (pos < text.length) pushText(text.slice(pos));
  return out;
}

/** Index of the last tool group, or -1. */
export function lastToolGroupIndex(segments: TurnSegment[]): number {
  for (let i = segments.length - 1; i >= 0; i--) {
    if (segments[i].kind === "tools") return i;
  }
  return -1;
}
