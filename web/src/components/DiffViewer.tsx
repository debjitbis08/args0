import {
  createEffect,
  createMemo,
  createSignal,
  For,
  Show,
  untrack,
} from "solid-js";
import type { DiffFileStat, DiffLineSide, ReviewComment } from "../types";
import { Lamp, SegmentGroup } from "../ui";

export type NewReviewComment = Omit<ReviewComment, "id" | "created_at">;

export interface FetchedFileDiff {
  unified_diff: string;
  truncated?: boolean;
  total_bytes?: number;
}

interface ParsedDiffLine {
  kind: "meta" | "hunk" | "ctx" | "add" | "del";
  oldLine: number | null;
  newLine: number | null;
  text: string;
}

interface SplitDiffRow {
  kind: "meta" | "hunk" | "pair";
  metaText?: string;
  oldLine: number | null;
  oldText: string;
  oldKind: "ctx" | "del" | "empty";
  newLine: number | null;
  newText: string;
  newKind: "ctx" | "add" | "empty";
}

interface IndexedDiffSection {
  path: string;
  additions: number;
  deletions: number;
  binary: boolean;
  start: number;
  end: number;
  rawLen: number;
  hasInlineDiff: boolean;
}

const FILES_PAGE_SIZE = 50;
const FILES_MORE_STEP = 200;
const LINES_INITIAL_LIMIT = 400;
const LINES_MORE_STEP = 2000;
const MAX_DISPLAY_LINE_CHARS = 4000;
const AUTO_EXPAND_MAX_TOTAL_CHARS = 100_000;
const AUTO_EXPAND_MAX_FILE_CHARS = 40_000;
const AUTO_EXPAND_MAX_FILE_CHANGES = 400;
const FALLBACK_STAT_SCAN_MAX_CHARS = 256 * 1024;
const MAX_EXPAND_ALL_FILES = 15;
const MAX_TOC_FILES = 12;
const DIFF_WRAP_STORAGE_KEY = "args0.diff_wrap_lines";

function loadDiffWrapPreference(): boolean {
  try {
    if (typeof localStorage === "undefined") return false;
    return localStorage.getItem(DIFF_WRAP_STORAGE_KEY) === "1";
  } catch {
    return false;
  }
}

function saveDiffWrapPreference(val: boolean): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(DIFF_WRAP_STORAGE_KEY, val ? "1" : "0");
  } catch {
    // ignore storage errors
  }
}

function splitPathDisplay(path: string): { dir: string; file: string } {
  const idx = path.lastIndexOf("/");
  if (idx === -1) return { dir: "", file: path };
  return { dir: path.slice(0, idx), file: path.slice(idx + 1) };
}

const utf8Encoder = new TextEncoder();
const utf8Decoder = new TextDecoder("utf-8", { fatal: false });

function normalizeRelPath(path: string): string {
  return path
    .replace(/\\/g, "/")
    .trim()
    .replace(/^(\.\/)+/, "")
    .replace(/^\/+/, "");
}

function unquoteGitPath(raw: string): string {
  const trimmed = raw.replace(/\r$/, "");
  if (!(trimmed.startsWith('"') && trimmed.endsWith('"') && trimmed.length >= 2)) {
    return trimmed;
  }
  const inner = trimmed.slice(1, -1);
  const bytes: number[] = [];
  for (let i = 0; i < inner.length; i++) {
    const ch = inner[i];
    if (ch === "\\" && i + 1 < inner.length) {
      const next = inner[i + 1];
      if (next === "\\") {
        bytes.push(0x5c);
        i += 1;
        continue;
      }
      if (next === '"') {
        bytes.push(0x22);
        i += 1;
        continue;
      }
      if (next === "a") {
        bytes.push(0x07);
        i += 1;
        continue;
      }
      if (next === "b") {
        bytes.push(0x08);
        i += 1;
        continue;
      }
      if (next === "f") {
        bytes.push(0x0c);
        i += 1;
        continue;
      }
      if (next === "n") {
        bytes.push(0x0a);
        i += 1;
        continue;
      }
      if (next === "r") {
        bytes.push(0x0d);
        i += 1;
        continue;
      }
      if (next === "t") {
        bytes.push(0x09);
        i += 1;
        continue;
      }
      if (next === "v") {
        bytes.push(0x0b);
        i += 1;
        continue;
      }
      if (next >= "0" && next <= "7") {
        let val = next.charCodeAt(0) - 48;
        let adv = 1;
        for (let k = 2; k <= 3; k++) {
          const d = inner[i + k];
          if (d !== undefined && d >= "0" && d <= "7") {
            val = val * 8 + (d.charCodeAt(0) - 48);
            adv += 1;
          } else {
            break;
          }
        }
        bytes.push(val & 0xff);
        i += adv;
        continue;
      }
      bytes.push(next.charCodeAt(0) & 0xff);
      i += 1;
    } else {
      const encoded = utf8Encoder.encode(ch);
      for (const b of encoded) bytes.push(b);
    }
  }
  return utf8Decoder.decode(new Uint8Array(bytes));
}

function parseGitHeaderPath(raw: string, prefix: string): string | null {
  const trimmed = raw.replace(/\r$/, "");
  if (trimmed === "/dev/null") return null;
  const clean = trimmed.startsWith('"')
    ? unquoteGitPath(trimmed)
    : trimmed.replace(/\t+$/, "");
  const stripped = clean.startsWith(prefix) ? clean.slice(prefix.length) : clean;
  const norm = normalizeRelPath(stripped);
  return norm || null;
}

function splitTwoGitArgs(rest: string): [string, string] | null {
  let idx = 0;
  const args: string[] = [];
  while (idx < rest.length && args.length < 2) {
    while (idx < rest.length && rest[idx] === " ") idx += 1;
    if (idx >= rest.length) break;
    if (rest[idx] === '"') {
      const start = idx;
      idx += 1;
      while (idx < rest.length) {
        if (rest[idx] === "\\" && idx + 1 < rest.length) {
          idx += 2;
        } else if (rest[idx] === '"') {
          idx += 1;
          break;
        } else {
          idx += 1;
        }
      }
      args.push(unquoteGitPath(rest.slice(start, idx)));
    } else {
      return null;
    }
  }
  return args.length === 2 ? [args[0], args[1]] : null;
}

function parseDiffGitHeaderTarget(rest: string): string | null {
  const trimmed = rest.replace(/\r$/, "");
  if (trimmed.startsWith('"') || trimmed.endsWith('"')) {
    const pair = splitTwoGitArgs(trimmed);
    if (pair) {
      const bSide = pair[1].startsWith("b/") ? pair[1].slice(2) : pair[1];
      const norm = normalizeRelPath(bSide);
      if (norm) return norm;
    }
  }
  if (trimmed.startsWith("a/")) {
    const afterA = trimmed.slice(2);
    const sepIdx = afterA.lastIndexOf(" b/");
    if (sepIdx >= 0) {
      const left = afterA.slice(0, sepIdx);
      const right = afterA.slice(sepIdx + 3);
      if (left === right) {
        return normalizeRelPath(right) || null;
      }
    }
    const anySep = trimmed.lastIndexOf(" b/");
    if (anySep >= 0) {
      return normalizeRelPath(trimmed.slice(anySep + 3)) || null;
    }
  }
  return null;
}

function extractSectionPath(
  source: string,
  start: number,
  end: number
): string | null {
  let pos = start;
  let linesScanned = 0;
  let fallbackDel: string | null = null;
  let fallbackRename: string | null = null;
  let fallbackBinary: string | null = null;
  let fallbackGit: string | null = null;

  while (pos < end && linesScanned < 32) {
    const nl = source.indexOf("\n", pos);
    const lineEnd = nl === -1 || nl > end ? end : nl;
    const line = source.slice(pos, lineEnd).replace(/\r$/, "");
    pos = nl === -1 || nl >= end ? end : nl + 1;
    linesScanned += 1;

    if (line.startsWith("@@")) break;
    if (line.startsWith("+++ ")) {
      const p = parseGitHeaderPath(line.slice(4), "b/");
      if (p) return p;
    } else if (line.startsWith("--- ") && !fallbackDel) {
      fallbackDel = parseGitHeaderPath(line.slice(4), "a/");
    } else if (line.startsWith("rename to ") && !fallbackRename) {
      const norm = normalizeRelPath(unquoteGitPath(line.slice(10)));
      if (norm) fallbackRename = norm;
    } else if (line.startsWith("Binary files ") && !fallbackBinary) {
      const rest = line.slice(13);
      if (rest.endsWith(" differ")) {
        const inner = rest.slice(0, -7);
        const andIdx = inner.indexOf(" and ");
        if (andIdx >= 0) {
          const left = inner.slice(0, andIdx);
          const right = inner.slice(andIdx + 5);
          fallbackBinary =
            parseGitHeaderPath(right, "b/") ?? parseGitHeaderPath(left, "a/");
        }
      }
    } else if (line.startsWith("diff --git ") && !fallbackGit) {
      fallbackGit = parseDiffGitHeaderTarget(line.slice(11));
    }
  }

  return fallbackDel ?? fallbackRename ?? fallbackBinary ?? fallbackGit;
}

function scanSectionStats(
  source: string,
  start: number,
  end: number
): { additions: number; deletions: number } {
  let additions = 0;
  let deletions = 0;
  let pos = start;
  while (pos < end) {
    const nl = source.indexOf("\n", pos);
    const lineEnd = nl === -1 || nl > end ? end : nl;
    if (lineEnd > pos) {
      const first = source[pos];
      if (first === "+") {
        if (!source.startsWith("+++", pos)) additions += 1;
      } else if (first === "-") {
        if (!source.startsWith("---", pos)) deletions += 1;
      }
    }
    if (nl === -1 || nl >= end) break;
    pos = nl + 1;
  }
  return { additions, deletions };
}

function indexDiffSections(
  unifiedDiff: string,
  fileStats?: DiffFileStat[]
): IndexedDiffSection[] {
  const statMap = new Map<string, DiffFileStat>();
  for (const s of fileStats ?? []) {
    const norm = normalizeRelPath(s.path);
    if (norm) statMap.set(norm, { ...s, path: norm });
  }

  const out: IndexedDiffSection[] = [];
  const seenPaths = new Set<string>();

  if (unifiedDiff.length > 0) {
    const starts: number[] = [];
    if (unifiedDiff.startsWith("diff --git ")) {
      starts.push(0);
    }
    let searchFrom = 0;
    while (searchFrom < unifiedDiff.length) {
      const idx = unifiedDiff.indexOf("\ndiff --git ", searchFrom);
      if (idx === -1) break;
      const secStart = idx + 1;
      starts.push(secStart);
      searchFrom = secStart + 11;
    }

    const slices: Array<[number, number]> = [];
    if (starts.length === 0) {
      slices.push([0, unifiedDiff.length]);
    } else {
      if (starts[0] > 0 && unifiedDiff.slice(0, starts[0]).trim().length > 0) {
        slices.push([0, starts[0]]);
      }
      for (let i = 0; i < starts.length; i++) {
        const s = starts[i];
        const e = i + 1 < starts.length ? starts[i + 1] : unifiedDiff.length;
        if (e > s) slices.push([s, e]);
      }
    }

    for (const [start, end] of slices) {
      if (unifiedDiff.slice(start, Math.min(end, start + 64)).trim().length === 0 &&
          unifiedDiff.slice(start, end).trim().length === 0) {
        continue;
      }
      const path = extractSectionPath(unifiedDiff, start, end) ?? "patch";
      seenPaths.add(path);
      const stat = statMap.get(path);
      let additions = stat?.additions ?? 0;
      let deletions = stat?.deletions ?? 0;
      const binary = stat?.binary ?? false;
      const rawLen = end - start;
      if (!stat && rawLen <= FALLBACK_STAT_SCAN_MAX_CHARS) {
        const scanned = scanSectionStats(unifiedDiff, start, end);
        additions = scanned.additions;
        deletions = scanned.deletions;
      }
      out.push({
        path,
        additions,
        deletions,
        binary,
        start,
        end,
        rawLen,
        hasInlineDiff: true,
      });
    }
  }

  for (const s of fileStats ?? []) {
    const norm = normalizeRelPath(s.path);
    if (!norm || seenPaths.has(norm)) continue;
    seenPaths.add(norm);
    out.push({
      path: norm,
      additions: s.additions,
      deletions: s.deletions,
      binary: s.binary,
      start: 0,
      end: 0,
      rawLen: 0,
      hasInlineDiff: false,
    });
  }

  return out;
}

function parseHunkHeader(
  line: string
): { oldStart: number; newStart: number } | null {
  const match = line.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/);
  if (!match) return null;
  return {
    oldStart: Number(match[1]),
    newStart: Number(match[2]),
  };
}

function annotateLines(lines: string[]): ParsedDiffLine[] {
  const out: ParsedDiffLine[] = [];
  let oldCur: number | null = null;
  let newCur: number | null = null;

  for (const line of lines) {
    if (line.startsWith("@@")) {
      const parsed = parseHunkHeader(line);
      if (parsed) {
        oldCur = parsed.oldStart;
        newCur = parsed.newStart;
      }
      out.push({ kind: "hunk", oldLine: null, newLine: null, text: line });
      continue;
    }

    if (
      line.startsWith("+++") ||
      line.startsWith("---") ||
      line.startsWith("diff --git ") ||
      line.startsWith("index ") ||
      line.startsWith("new file mode") ||
      line.startsWith("deleted file mode") ||
      line.startsWith("similarity index") ||
      line.startsWith("rename from ") ||
      line.startsWith("rename to ") ||
      line.startsWith("Binary files ")
    ) {
      out.push({ kind: "meta", oldLine: null, newLine: null, text: line });
      continue;
    }

    if (line.startsWith("+")) {
      const n = newCur;
      if (newCur !== null) newCur += 1;
      out.push({ kind: "add", oldLine: null, newLine: n, text: line });
      continue;
    }

    if (line.startsWith("-")) {
      const o = oldCur;
      if (oldCur !== null) oldCur += 1;
      out.push({ kind: "del", oldLine: o, newLine: null, text: line });
      continue;
    }

    if (line.startsWith("\\ No newline at end of file")) {
      out.push({ kind: "meta", oldLine: null, newLine: null, text: line });
      continue;
    }

    const o = oldCur;
    const n = newCur;
    if (oldCur !== null) oldCur += 1;
    if (newCur !== null) newCur += 1;
    out.push({ kind: "ctx", oldLine: o, newLine: n, text: line });
  }

  return out;
}

function buildSplitRows(parsed: ParsedDiffLine[]): SplitDiffRow[] {
  const rows: SplitDiffRow[] = [];
  let i = 0;

  while (i < parsed.length) {
    const item = parsed[i];
    if (item.kind === "meta" || item.kind === "hunk") {
      rows.push({
        kind: item.kind,
        metaText: item.text,
        oldLine: null,
        oldText: "",
        oldKind: "empty",
        newLine: null,
        newText: "",
        newKind: "empty",
      });
      i += 1;
      continue;
    }

    if (item.kind === "ctx") {
      const display = item.text.startsWith(" ") ? item.text.slice(1) : item.text;
      rows.push({
        kind: "pair",
        oldLine: item.oldLine,
        oldText: display,
        oldKind: "ctx",
        newLine: item.newLine,
        newText: display,
        newKind: "ctx",
      });
      i += 1;
      continue;
    }

    const dels: ParsedDiffLine[] = [];
    while (i < parsed.length && parsed[i].kind === "del") {
      dels.push(parsed[i]);
      i += 1;
    }
    const adds: ParsedDiffLine[] = [];
    while (i < parsed.length && parsed[i].kind === "add") {
      adds.push(parsed[i]);
      i += 1;
    }

    const pairCount = Math.max(dels.length, adds.length);
    for (let k = 0; k < pairCount; k++) {
      const d = dels[k];
      const a = adds[k];
      rows.push({
        kind: "pair",
        oldLine: d?.oldLine ?? null,
        oldText: d ? d.text.slice(1) : "",
        oldKind: d ? "del" : "empty",
        newLine: a?.newLine ?? null,
        newText: a ? a.text.slice(1) : "",
        newKind: a ? "add" : "empty",
      });
    }
  }

  return rows;
}

function clipDisplayLine(text: string): string {
  if (text.length <= MAX_DISPLAY_LINE_CHARS) return text;
  const omitted = text.length - MAX_DISPLAY_LINE_CHARS;
  return `${text.slice(0, MAX_DISPLAY_LINE_CHARS)} … (+${omitted.toLocaleString()} chars)`;
}

function formatBytes(bytes?: number): string {
  if (!bytes || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function commentKey(side: DiffLineSide, line: number): string {
  return `${side}:${line}`;
}

function CommentComposer(props: {
  path: string;
  side: DiffLineSide;
  line: number;
  onSubmit: (body: string) => void;
  onCancel: () => void;
}) {
  const [body, setBody] = createSignal("");
  const submit = () => {
    const text = body().trim();
    if (!text) return;
    props.onSubmit(text);
    setBody("");
  };
  return (
    <div class="diff-comment-composer">
      <div class="diff-comment-anchor mono-small">
        {props.path}:{props.line}
        {props.side === "old" ? " (removed line)" : ""}
      </div>
      <textarea
        ref={(el) => queueMicrotask(() => el.focus())}
        rows={3}
        placeholder="Leave a review comment… (Ctrl/⌘+Enter to add, Esc to cancel)"
        value={body()}
        onInput={(e) => setBody(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
            e.preventDefault();
            submit();
          } else if (e.key === "Escape") {
            e.preventDefault();
            props.onCancel();
          }
        }}
      />
      <div class="diff-comment-actions">
        <button
          type="button"
          class="compact-btn primary"
          disabled={!body().trim()}
          onClick={submit}
        >
          Add to review
        </button>
        <button type="button" class="compact-btn" onClick={() => props.onCancel()}>
          Cancel
        </button>
      </div>
    </div>
  );
}

function InlineCommentThread(props: {
  comments: ReviewComment[];
  onRemove?: (id: string) => void;
}) {
  return (
    <div class="diff-comment-thread">
      <For each={props.comments}>
        {(c) => (
          <div class="diff-comment">
            <span class="diff-comment-body">{c.body}</span>
            <Show when={props.onRemove}>
              <button
                type="button"
                class="link-btn diff-comment-remove"
                title="Remove comment"
                aria-label="Remove comment"
                onClick={() => props.onRemove?.(c.id)}
              >
                ✕
              </button>
            </Show>
          </div>
        )}
      </For>
    </div>
  );
}

function LineGutter(props: {
  line: number | null;
  side: DiffLineSide;
  class: string;
  commentable: boolean;
  hasComments: boolean;
  onActivate: (side: DiffLineSide, line: number) => void;
}) {
  return (
    <Show
      when={props.commentable && props.line !== null}
      fallback={<span class={props.class}>{props.line ?? ""}</span>}
    >
      <button
        type="button"
        class={`${props.class} diff-gutter-btn ${
          props.hasComments ? "has-comments" : ""
        }`}
        title={`Comment on line ${props.line}`}
        onClick={() => props.onActivate(props.side, props.line as number)}
      >
        {props.line}
      </button>
    </Show>
  );
}

function DiffFileBody(props: {
  path: string;
  rawDiff: string;
  mode: "unified" | "split";
  comments?: ReviewComment[];
  onAddComment?: (comment: NewReviewComment) => void;
  onRemoveComment?: (id: string) => void;
  loading: boolean;
  error?: string;
  serverTruncated?: boolean;
  totalBytes?: number;
  canFetchFull: boolean;
  onFetchFull: () => void;
  onRetry?: () => void;
}) {
  const [lineLimit, setLineLimit] = createSignal(LINES_INITIAL_LIMIT);
  const [draftAt, setDraftAt] = createSignal<string | null>(null);

  createEffect(() => {
    props.rawDiff;
    setLineLimit(LINES_INITIAL_LIMIT);
    setDraftAt(null);
  });

  const commentable = () => Boolean(props.onAddComment);

  const commentsByKey = createMemo(() => {
    const map = new Map<string, ReviewComment[]>();
    for (const c of props.comments ?? []) {
      const key = commentKey(c.side, c.line);
      const list = map.get(key);
      if (list) list.push(c);
      else map.set(key, [c]);
    }
    return map;
  });

  const commentsAt = (side: DiffLineSide, line: number | null) =>
    line === null ? [] : commentsByKey().get(commentKey(side, line)) ?? [];

  const toggleDraft = (side: DiffLineSide, line: number) => {
    const key = commentKey(side, line);
    setDraftAt((cur) => (cur === key ? null : key));
  };

  const submitDraft = (
    side: DiffLineSide,
    line: number,
    lineText: string,
    body: string
  ) => {
    props.onAddComment?.({
      path: props.path,
      side,
      line,
      line_text: lineText,
      body,
    });
    setDraftAt(null);
  };

  /** Inline comments + composer rendered beneath a diff row anchored at old/new lines. */
  const renderAnnotations = (
    oldLine: number | null,
    newLine: number | null,
    oldText: string,
    newText: string
  ) => {
    const anchors: { side: DiffLineSide; line: number; text: string }[] = [];
    if (oldLine !== null) anchors.push({ side: "old", line: oldLine, text: oldText });
    if (newLine !== null) anchors.push({ side: "new", line: newLine, text: newText });
    return (
      <For each={anchors}>
        {(a) => (
          <>
            <Show when={commentsAt(a.side, a.line).length > 0}>
              <InlineCommentThread
                comments={commentsAt(a.side, a.line)}
                onRemove={props.onRemoveComment}
              />
            </Show>
            <Show when={draftAt() === commentKey(a.side, a.line)}>
              <CommentComposer
                path={props.path}
                side={a.side}
                line={a.line}
                onSubmit={(body) => submitDraft(a.side, a.line, a.text, body)}
                onCancel={() => setDraftAt(null)}
              />
            </Show>
          </>
        )}
      </For>
    );
  };

  const parsedLines = createMemo(() => {
    if (!props.rawDiff) return [];
    return annotateLines(props.rawDiff.split("\n"));
  });

  const splitRows = createMemo(() => {
    if (props.mode !== "split") return [];
    return buildSplitRows(parsedLines());
  });

  const totalCount = () =>
    props.mode === "split" ? splitRows().length : parsedLines().length;

  const remainingCount = () => Math.max(0, totalCount() - lineLimit());

  return (
    <Show
      when={!props.loading}
      fallback={<div class="diff-file-state muted">Loading file diff...</div>}
    >
      <Show
        when={!props.error}
        fallback={
          <div class="diff-file-state">
            <span class="warn-text">{props.error}</span>
            <Show when={props.onRetry}>
              <button
                type="button"
                class="compact-btn"
                onClick={() => props.onRetry?.()}
              >
                Retry
              </button>
            </Show>
          </div>
        }
      >
        <Show
          when={props.rawDiff.length > 0}
          fallback={
            <div class="diff-file-state muted">
              No inline diff text recorded for this file.
            </div>
          }
        >
          <Show
            when={props.mode === "split"}
            fallback={
              <div class="diff-lines">
                <div class="diff-lines-inner">
                  <For each={parsedLines().slice(0, lineLimit())}>
                    {(line) => {
                      const body = line.text.slice(1);
                      return (
                        <>
                          <div class={`diff-line-row ${line.kind}`}>
                            <LineGutter
                              class="diff-gutter diff-gutter-old"
                              line={line.oldLine}
                              side="old"
                              commentable={commentable() && line.kind === "del"}
                              hasComments={commentsAt("old", line.oldLine).length > 0}
                              onActivate={toggleDraft}
                            />
                            <LineGutter
                              class="diff-gutter diff-gutter-new"
                              line={line.newLine}
                              side="new"
                              commentable={commentable()}
                              hasComments={commentsAt("new", line.newLine).length > 0}
                              onActivate={toggleDraft}
                            />
                            <span class="diff-code">
                              {line.text ? clipDisplayLine(line.text) : " "}
                            </span>
                          </div>
                          <Show when={commentable() || (props.comments?.length ?? 0) > 0}>
                            {renderAnnotations(
                              line.kind === "del" ? line.oldLine : null,
                              line.kind === "del" ? null : line.newLine,
                              body,
                              body
                            )}
                          </Show>
                        </>
                      );
                    }}
                  </For>
                </div>
              </div>
            }
          >
            <div class="diff-split-table">
              <For each={splitRows().slice(0, lineLimit())}>
                {(row) => (
                  <Show
                    when={row.kind === "pair"}
                    fallback={
                      <div class={`diff-split-banner ${row.kind}`}>
                        {row.metaText ? clipDisplayLine(row.metaText) : ""}
                      </div>
                    }
                  >
                    <div class="diff-split-row">
                      <div class={`diff-split-cell ${row.oldKind}`}>
                        <LineGutter
                          class="diff-gutter"
                          line={row.oldLine}
                          side="old"
                          commentable={commentable() && row.oldKind === "del"}
                          hasComments={commentsAt("old", row.oldLine).length > 0}
                          onActivate={toggleDraft}
                        />
                        <span class="diff-code">
                          {row.oldText ? clipDisplayLine(row.oldText) : " "}
                        </span>
                      </div>
                      <div class={`diff-split-cell ${row.newKind}`}>
                        <LineGutter
                          class="diff-gutter"
                          line={row.newLine}
                          side="new"
                          commentable={commentable()}
                          hasComments={commentsAt("new", row.newLine).length > 0}
                          onActivate={toggleDraft}
                        />
                        <span class="diff-code">
                          {row.newText ? clipDisplayLine(row.newText) : " "}
                        </span>
                      </div>
                    </div>
                    <Show when={commentable() || (props.comments?.length ?? 0) > 0}>
                      <div class="diff-split-annotations">
                        {renderAnnotations(
                          row.oldKind === "del" ? row.oldLine : null,
                          row.newLine,
                          row.oldText,
                          row.newText
                        )}
                      </div>
                    </Show>
                  </Show>
                )}
              </For>
            </div>
          </Show>

          <Show when={remainingCount() > 0 || (props.serverTruncated && props.canFetchFull)}>
            <div class="diff-more-bar">
              <Show when={remainingCount() > 0}>
                <span class="muted">
                  Showing {Math.min(lineLimit(), totalCount()).toLocaleString()} of{" "}
                  {totalCount().toLocaleString()} lines
                </span>
                <button
                  type="button"
                  class="compact-btn"
                  onClick={() =>
                    setLineLimit((n) => n + LINES_INITIAL_LIMIT)
                  }
                >
                  Show +{Math.min(LINES_INITIAL_LIMIT, remainingCount())} lines
                </button>
                <Show when={remainingCount() > LINES_INITIAL_LIMIT}>
                  <button
                    type="button"
                    class="compact-btn"
                    onClick={() =>
                      setLineLimit((n) => n + LINES_MORE_STEP)
                    }
                  >
                    {remainingCount() <= LINES_MORE_STEP
                      ? `Show all (${remainingCount().toLocaleString()} more)`
                      : `Show +${LINES_MORE_STEP.toLocaleString()} lines`}
                  </button>
                </Show>
              </Show>
              <Show when={props.serverTruncated && props.canFetchFull}>
                <button
                  type="button"
                  class="compact-btn primary"
                  onClick={() => props.onFetchFull()}
                >
                  Load full file diff ({formatBytes(props.totalBytes)})
                </button>
              </Show>
            </div>
          </Show>
        </Show>
      </Show>
    </Show>
  );
}

export default function DiffViewer(props: {
  unifiedDiff: string;
  files?: DiffFileStat[];
  ignoredPaths?: string[];
  truncated?: boolean;
  totalBytes?: number;
  compact?: boolean;
  diffKey?: string;
  onOpenFile?: (path: string) => void;
  onRequestExpand?: () => void;
  onFetchFileDiff?: (
    path: string,
    full?: boolean
  ) => Promise<FetchedFileDiff | null>;
  /** Inline review comments to render (all files); enables the comment basket UX with onAddComment. */
  comments?: ReviewComment[];
  onAddComment?: (comment: NewReviewComment) => void;
  onRemoveComment?: (id: string) => void;
}) {
  const commentsForPath = (path: string) =>
    (props.comments ?? []).filter((c) => c.path === path);
  const [mode, setMode] = createSignal<"unified" | "split">("unified");
  const [wrapLines, setWrapLines] = createSignal(loadDiffWrapPreference());
  const [filter, setFilter] = createSignal("");
  const [showIgnored, setShowIgnored] = createSignal(false);
  const [fileLimit, setFileLimit] = createSignal(FILES_PAGE_SIZE);
  const [expandedPaths, setExpandedPaths] = createSignal<Record<string, boolean>>({});
  const [fetchedDiffs, setFetchedDiffs] = createSignal<Record<string, FetchedFileDiff>>({});
  const [loadingPaths, setLoadingPaths] = createSignal<Record<string, boolean>>({});
  const [fetchErrors, setFetchErrors] = createSignal<Record<string, string>>({});

  let fetchGen = 0;
  let rootEl: HTMLDivElement | undefined;

  const sections = createMemo(() =>
    indexDiffSections(props.unifiedDiff, props.files)
  );

  const ignoredSet = createMemo(
    () => new Set((props.ignoredPaths ?? []).map(normalizeRelPath))
  );

  const ignoredCount = createMemo(() => {
    const ig = ignoredSet();
    if (ig.size === 0) return 0;
    let count = 0;
    for (const sec of sections()) {
      if (ig.has(sec.path)) count += 1;
    }
    return count;
  });

  const activeSections = createMemo(() => {
    const ig = ignoredSet();
    if (showIgnored() || ig.size === 0) return sections();
    return sections().filter((s) => !ig.has(s.path));
  });

  const visibleSections = createMemo(() => {
    const q = filter().trim().toLowerCase();
    const list = activeSections();
    if (!q) return list;
    return list.filter((s) => s.path.toLowerCase().includes(q));
  });

  const paginatedSections = createMemo(() =>
    visibleSections().slice(0, fileLimit())
  );

  const anyExpanded = createMemo(() =>
    Object.values(expandedPaths()).some(Boolean)
  );

  // Reset per-diff UI state & caches whenever the displayed diff changes.
  createEffect(() => {
    const _key = props.diffKey;
    const secs = sections();
    const ig = ignoredSet();
    const maxAutoFiles = untrack(() => props.compact) ? 3 : 5;
    const inlineChars = props.unifiedDiff.length;

    fetchGen += 1;
    setShowIgnored(false);
    setFilter("");
    setFileLimit(FILES_PAGE_SIZE);
    setFetchedDiffs({});
    setLoadingPaths({});
    setFetchErrors({});

    const nonIgnored = secs.filter((s) => !ig.has(s.path));
    const initialExpanded: Record<string, boolean> = {};
    if (
      nonIgnored.length > 0 &&
      nonIgnored.length <= maxAutoFiles &&
      inlineChars <= AUTO_EXPAND_MAX_TOTAL_CHARS
    ) {
      for (const s of nonIgnored) {
        if (
          s.hasInlineDiff &&
          s.rawLen <= AUTO_EXPAND_MAX_FILE_CHARS &&
          s.additions + s.deletions <= AUTO_EXPAND_MAX_FILE_CHANGES
        ) {
          initialExpanded[s.path] = true;
        }
      }
    }
    setExpandedPaths(initialExpanded);
  });

  createEffect(() => {
    filter();
    setFileLimit(FILES_PAGE_SIZE);
  });

  const toggleWrapLines = () => {
    setWrapLines((prev) => {
      const next = !prev;
      saveDiffWrapPreference(next);
      return next;
    });
  };

  const selectSplitMode = () => {
    setMode("split");
    if (
      props.onRequestExpand &&
      rootEl &&
      rootEl.clientWidth > 0 &&
      rootEl.clientWidth < 740
    ) {
      props.onRequestExpand();
    }
  };

  const loadFileDiff = async (path: string, full = false) => {
    if (!props.onFetchFileDiff) return;
    const gen = fetchGen;
    setLoadingPaths((prev) => ({ ...prev, [path]: true }));
    setFetchErrors((prev) => {
      if (!(path in prev)) return prev;
      const next = { ...prev };
      delete next[path];
      return next;
    });
    try {
      const res = await props.onFetchFileDiff(path, full);
      if (gen !== fetchGen) return;
      if (res) {
        setFetchedDiffs((prev) => ({ ...prev, [path]: res }));
      } else {
        setFetchErrors((prev) => ({
          ...prev,
          [path]: "No diff details available for this file.",
        }));
      }
    } catch (err) {
      if (gen !== fetchGen) return;
      setFetchErrors((prev) => ({
        ...prev,
        [path]: String(err),
      }));
    } finally {
      if (gen === fetchGen) {
        setLoadingPaths((prev) => {
          if (!(path in prev)) return prev;
          const next = { ...prev };
          delete next[path];
          return next;
        });
      }
    }
  };

  const toggleSection = (sec: IndexedDiffSection) => {
    const currentlyOpen = Boolean(expandedPaths()[sec.path]);
    const nextOpen = !currentlyOpen;
    setExpandedPaths((prev) => ({ ...prev, [sec.path]: nextOpen }));
    if (
      nextOpen &&
      !sec.hasInlineDiff &&
      !fetchedDiffs()[sec.path] &&
      !loadingPaths()[sec.path] &&
      props.onFetchFileDiff
    ) {
      void loadFileDiff(sec.path, false);
    }
  };

  const expandAllVisible = () => {
    const list = visibleSections();
    if (list.length > MAX_EXPAND_ALL_FILES) return;
    const next: Record<string, boolean> = { ...expandedPaths() };
    for (const sec of list) {
      next[sec.path] = true;
      if (
        !sec.hasInlineDiff &&
        !fetchedDiffs()[sec.path] &&
        !loadingPaths()[sec.path] &&
        props.onFetchFileDiff
      ) {
        void loadFileDiff(sec.path, false);
      }
    }
    setExpandedPaths(next);
  };

  const openAndScrollToSection = (sec: IndexedDiffSection, idx: number) => {
    setExpandedPaths((prev) => ({ ...prev, [sec.path]: true }));
    if (
      !sec.hasInlineDiff &&
      !fetchedDiffs()[sec.path] &&
      !loadingPaths()[sec.path] &&
      props.onFetchFileDiff
    ) {
      void loadFileDiff(sec.path, false);
    }
    if (idx >= fileLimit()) {
      setFileLimit(idx + FILES_PAGE_SIZE);
    }
    requestAnimationFrame(() => {
      const el = rootEl?.querySelector(`[data-diff-idx="${idx}"]`);
      if (el instanceof HTMLElement) {
        el.scrollIntoView({ behavior: "smooth", block: "start" });
      }
    });
  };

  const remainingFiles = () =>
    Math.max(0, visibleSections().length - paginatedSections().length);

  return (
    <div
      class={`diff-viewer ${props.compact ? "is-compact" : ""} ${
        wrapLines() ? "is-wrapped" : ""
      }`}
      ref={rootEl}
    >
      <Show when={sections().length > 0}>
        <div class="diff-toolbar">
          <div class="diff-mode-toggle">
            <SegmentGroup<"unified" | "split">
              aria-label="Diff view mode"
              value={mode()}
              onValueChange={(next) => {
                if (next === "split") {
                  selectSplitMode();
                } else {
                  setMode("unified");
                }
              }}
              options={[
                { value: "unified", label: "Unified" },
                { value: "split", label: "Split" },
              ]}
            />
            <Show when={mode() === "unified"}>
              <button
                type="button"
                class="compact-btn diff-lamp-btn"
                title="Toggle soft line wrapping"
                aria-pressed={wrapLines()}
                onClick={toggleWrapLines}
              >
                <Lamp color="amber" on={wrapLines()} />
                <span>Wrap</span>
              </button>
            </Show>
            <Show
              when={
                anyExpanded() ||
                (visibleSections().length > 0 &&
                  visibleSections().length <= MAX_EXPAND_ALL_FILES)
              }
            >
              <button
                type="button"
                class="compact-btn diff-lamp-btn"
                aria-pressed={anyExpanded()}
                onClick={() =>
                  anyExpanded() ? setExpandedPaths({}) : expandAllVisible()
                }
              >
                <Lamp color="amber" on={anyExpanded()} />
                <span>{anyExpanded() ? "Collapse all" : "Expand all"}</span>
              </button>
            </Show>
          </div>
          <Show when={activeSections().length > 1 || filter().trim().length > 0}>
            <input
              type="search"
              class="diff-filter-input"
              placeholder={`Filter ${activeSections().length} files...`}
              value={filter()}
              onInput={(e) => setFilter(e.currentTarget.value)}
            />
          </Show>
        </div>

        <Show when={ignoredCount() > 0}>
          <div class="diff-banner">
            <span>
              {ignoredCount()} gitignored/ignored file
              {ignoredCount() === 1 ? "" : "s"}{" "}
              {showIgnored() ? "shown" : "hidden"}
            </span>
            <button
              type="button"
              class="compact-btn"
              onClick={() => setShowIgnored((v) => !v)}
            >
              {showIgnored() ? "Hide ignored" : "Show ignored"}
            </button>
          </div>
        </Show>

        <Show when={props.truncated}>
          <div class="diff-banner">
            <span>
              Large diff ({formatBytes(props.totalBytes)},{" "}
              {sections().length.toLocaleString()} files) — truncated inline for
              responsiveness. Expand any file to load its diff on demand.
            </span>
          </div>
        </Show>

        <Show
          when={
            visibleSections().length > 1 &&
            visibleSections().length <= MAX_TOC_FILES
          }
        >
          <div class="diff-toc">
            <For each={visibleSections()}>
              {(sec, idx) => (
                <button
                  type="button"
                  class="chip-btn"
                  title={sec.path}
                  onClick={() => openAndScrollToSection(sec, idx())}
                >
                  <span>{splitPathDisplay(sec.path).file}</span>
                  <span class="stat-add">+{sec.additions}</span>
                  <span class="stat-del">-{sec.deletions}</span>
                </button>
              )}
            </For>
          </div>
        </Show>
      </Show>

      <Show
        when={visibleSections().length > 0}
        fallback={
          <Show
            when={ignoredCount() > 0 && !showIgnored() && !filter().trim()}
            fallback={<p class="muted">No diff hunks recorded.</p>}
          >
            <p class="muted">
              All {ignoredCount()} changed file
              {ignoredCount() === 1 ? "" : "s"} match ignore rules. Click
              "Show ignored" above to inspect them.
            </p>
          </Show>
        }
      >
        <div class="diff-file-list">
        <For each={paginatedSections()}>
          {(sec, idx) => {
            const isExpanded = () => Boolean(expandedPaths()[sec.path]);
            const fetched = () => fetchedDiffs()[sec.path];
            const rawDiff = () => {
              const f = fetched();
              if (f) return f.unified_diff;
              if (!sec.hasInlineDiff) return "";
              return props.unifiedDiff.slice(sec.start, sec.end);
            };

            return (
              <div class="diff-file" data-diff-idx={idx()}>
                <div class="diff-file-hdr">
                  <button
                    type="button"
                    class="diff-file-toggle"
                    aria-expanded={isExpanded()}
                    onClick={() => toggleSection(sec)}
                  >
                    <span class="diff-chevron">
                      {isExpanded() ? "▾" : "▸"}
                    </span>
                    {(() => {
                      const parts = splitPathDisplay(sec.path);
                      return (
                        <span class="diff-path" title={sec.path}>
                          <Show when={parts.dir}>
                            <span class="diff-path-dir">{parts.dir}</span>
                            <span class="diff-path-sep">/</span>
                          </Show>
                          <span class="diff-path-file">{parts.file}</span>
                        </span>
                      );
                    })()}
                  </button>
                  <span class="diff-hdr-right">
                    <Show when={commentsForPath(sec.path).length > 0}>
                      <span
                        class="pill diff-comment-count"
                        title="Review comments on this file"
                      >
                        💬 {commentsForPath(sec.path).length}
                      </span>
                    </Show>
                    <span class="diff-stats">
                      <span class="stat-add">+{sec.additions}</span>
                      <span class="stat-del">-{sec.deletions}</span>
                    </span>
                    <Show when={props.onOpenFile}>
                      <button
                        type="button"
                        class="compact-btn diff-open-btn"
                        title={`Open ${sec.path}`}
                        onClick={() => props.onOpenFile?.(sec.path)}
                      >
                        <span class="diff-open-label-full">Open File</span>
                        <span class="diff-open-label-short">Open</span>
                      </button>
                    </Show>
                  </span>
                </div>

                <Show when={isExpanded()}>
                  <DiffFileBody
                    path={sec.path}
                    rawDiff={rawDiff()}
                    mode={mode()}
                    comments={commentsForPath(sec.path)}
                    onAddComment={props.onAddComment}
                    onRemoveComment={props.onRemoveComment}
                    loading={Boolean(loadingPaths()[sec.path])}
                    error={fetchErrors()[sec.path]}
                    serverTruncated={Boolean(fetched()?.truncated)}
                    totalBytes={fetched()?.total_bytes}
                    canFetchFull={Boolean(props.onFetchFileDiff)}
                    onFetchFull={() => void loadFileDiff(sec.path, true)}
                    onRetry={
                      props.onFetchFileDiff
                        ? () => void loadFileDiff(sec.path, false)
                        : undefined
                    }
                  />
                </Show>
              </div>
            );
          }}
        </For>
        </div>

        <Show when={remainingFiles() > 0}>
          <div class="diff-more-bar">
            <span class="muted">
              Showing {paginatedSections().length.toLocaleString()} of{" "}
              {visibleSections().length.toLocaleString()} files
            </span>
            <button
              type="button"
              class="compact-btn"
              onClick={() => setFileLimit((n) => n + FILES_PAGE_SIZE)}
            >
              Show {Math.min(FILES_PAGE_SIZE, remainingFiles())} more
            </button>
            <Show when={remainingFiles() > FILES_PAGE_SIZE}>
              <button
                type="button"
                class="compact-btn"
                onClick={() => setFileLimit((n) => n + FILES_MORE_STEP)}
              >
                Show {Math.min(FILES_MORE_STEP, remainingFiles())} more
              </button>
            </Show>
          </div>
        </Show>
      </Show>
    </div>
  );
}
