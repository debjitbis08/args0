import { createMemo, createSignal, For, Show } from "solid-js";
import type { DiffFileStat } from "../types";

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

interface DiffSection {
  id: string;
  path: string;
  additions: number;
  deletions: number;
  parsedLines: ParsedDiffLine[];
  splitRows: SplitDiffRow[];
}

function parseHunkHeader(line: string): { oldStart: number; newStart: number } | null {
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

    // Group contiguous `-` followed by contiguous `+` lines side-by-side.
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

function parseSections(
  unifiedDiff: string,
  fileStats?: DiffFileStat[]
): DiffSection[] {
  const rawLines = unifiedDiff.split("\n");
  const chunks: string[][] = [];
  let current: string[] = [];

  for (const line of rawLines) {
    if (line.startsWith("diff --git ") && current.length > 0) {
      chunks.push(current);
      current = [line];
    } else {
      current.push(line);
    }
  }
  if (current.length > 0) {
    chunks.push(current);
  }

  const statMap = new Map<string, DiffFileStat>();
  for (const s of fileStats ?? []) {
    statMap.set(s.path, s);
  }

  return chunks
    .filter((lines) => lines.some((l) => l.length > 0))
    .map((lines, idx) => {
      let path = "patch";
      for (const l of lines) {
        if (l.startsWith("+++ b/")) {
          path = l.slice(6);
          break;
        }
        if (l.startsWith("diff --git ")) {
          const match = l.match(/^diff --git a\/.+ b\/(.+)$/);
          if (match) {
            path = match[1];
          }
        }
      }
      const stat = statMap.get(path);
      let additions = stat?.additions ?? 0;
      let deletions = stat?.deletions ?? 0;
      if (!stat) {
        for (const l of lines) {
          if (l.startsWith("+") && !l.startsWith("+++")) additions += 1;
          else if (l.startsWith("-") && !l.startsWith("---")) deletions += 1;
        }
      }
      const parsedLines = annotateLines(lines);
      return {
        id: `diff-sec-${idx}`,
        path,
        additions,
        deletions,
        parsedLines,
        splitRows: buildSplitRows(parsedLines),
      };
    });
}

export default function DiffViewer(props: {
  unifiedDiff: string;
  files?: DiffFileStat[];
  onOpenFile?: (path: string) => void;
}) {
  const [mode, setMode] = createSignal<"unified" | "split">("unified");
  const [filter, setFilter] = createSignal("");

  const sections = createMemo(() =>
    parseSections(props.unifiedDiff, props.files)
  );

  const visibleSections = createMemo(() => {
    const q = filter().trim().toLowerCase();
    if (!q) return sections();
    return sections().filter((s) => s.path.toLowerCase().includes(q));
  });

  const scrollToSection = (id: string) => {
    const el = document.getElementById(id);
    if (el) el.scrollIntoView({ behavior: "smooth", block: "start" });
  };

  return (
    <div class="diff-viewer">
      <Show when={sections().length > 0}>
        <div class="diff-toolbar">
          <div class="diff-mode-toggle">
            <button
              type="button"
              class={`compact-btn ${mode() === "unified" ? "primary" : ""}`}
              onClick={() => setMode("unified")}
            >
              Unified
            </button>
            <button
              type="button"
              class={`compact-btn ${mode() === "split" ? "primary" : ""}`}
              onClick={() => setMode("split")}
            >
              Split
            </button>
          </div>
          <Show when={sections().length > 1}>
            <input
              type="search"
              class="diff-filter-input"
              placeholder={`Filter ${sections().length} files...`}
              value={filter()}
              onInput={(e) => setFilter(e.currentTarget.value)}
            />
          </Show>
        </div>

        <Show when={sections().length > 1}>
          <div class="diff-toc">
            <For each={visibleSections()}>
              {(sec) => (
                <button
                  type="button"
                  class="chip-btn"
                  onClick={() => scrollToSection(sec.id)}
                >
                  <span>{sec.path}</span>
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
        fallback={<p class="muted">No diff hunks recorded.</p>}
      >
        <For each={visibleSections()}>
          {(sec) => (
            <details open class="diff-file" id={sec.id}>
              <summary class="diff-file-hdr">
                <span class="diff-path">{sec.path}</span>
                <span class="diff-hdr-right">
                  <Show when={props.onOpenFile}>
                    <button
                      type="button"
                      class="compact-btn"
                      onClick={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        props.onOpenFile?.(sec.path);
                      }}
                    >
                      Open File
                    </button>
                  </Show>
                  <span class="diff-stats">
                    <span class="stat-add">+{sec.additions}</span>{" "}
                    <span class="stat-del">-{sec.deletions}</span>
                  </span>
                </span>
              </summary>

              <Show
                when={mode() === "split"}
                fallback={
                  <div class="diff-lines">
                    <For each={sec.parsedLines}>
                      {(line) => (
                        <div class={`diff-line-row ${line.kind}`}>
                          <span class="diff-gutter">
                            {line.oldLine ?? ""}
                          </span>
                          <span class="diff-gutter">
                            {line.newLine ?? ""}
                          </span>
                          <span class="diff-code">{line.text || " "}</span>
                        </div>
                      )}
                    </For>
                  </div>
                }
              >
                <div class="diff-split-table">
                  <For each={sec.splitRows}>
                    {(row) => (
                      <Show
                        when={row.kind === "pair"}
                        fallback={
                          <div class={`diff-split-banner ${row.kind}`}>
                            {row.metaText}
                          </div>
                        }
                      >
                        <div class="diff-split-row">
                          <div class={`diff-split-cell ${row.oldKind}`}>
                            <span class="diff-gutter">{row.oldLine ?? ""}</span>
                            <span class="diff-code">{row.oldText || " "}</span>
                          </div>
                          <div class={`diff-split-cell ${row.newKind}`}>
                            <span class="diff-gutter">{row.newLine ?? ""}</span>
                            <span class="diff-code">{row.newText || " "}</span>
                          </div>
                        </div>
                      </Show>
                    )}
                  </For>
                </div>
              </Show>
            </details>
          )}
        </For>
      </Show>
    </div>
  );
}
