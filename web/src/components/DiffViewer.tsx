import { createMemo, For, Show } from "solid-js";
import type { DiffFileStat } from "../types";

interface DiffSection {
  path: string;
  additions: number;
  deletions: number;
  lines: string[];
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
    .map((lines) => {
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
      return { path, additions, deletions, lines };
    });
}

function lineClass(line: string): string {
  if (line.startsWith("@@")) return "diff-line hunk";
  if (line.startsWith("+++") || line.startsWith("---") || line.startsWith("diff --git ") || line.startsWith("index ") || line.startsWith("new file mode") || line.startsWith("deleted file mode")) {
    return "diff-line meta";
  }
  if (line.startsWith("+")) return "diff-line add";
  if (line.startsWith("-")) return "diff-line del";
  return "diff-line ctx";
}

export default function DiffViewer(props: {
  unifiedDiff: string;
  files?: DiffFileStat[];
}) {
  const sections = createMemo(() =>
    parseSections(props.unifiedDiff, props.files)
  );

  return (
    <div class="diff-viewer">
      <Show
        when={sections().length > 0}
        fallback={<p class="muted">No diff hunks recorded.</p>}
      >
        <For each={sections()}>
          {(sec) => (
            <details open class="diff-file">
              <summary class="diff-file-hdr">
                <span class="diff-path">{sec.path}</span>
                <span class="diff-stats">
                  <span class="stat-add">+{sec.additions}</span>{" "}
                  <span class="stat-del">-{sec.deletions}</span>
                </span>
              </summary>
              <div class="diff-lines">
                <For each={sec.lines}>
                  {(line) => <div class={lineClass(line)}>{line || " "}</div>}
                </For>
              </div>
            </details>
          )}
        </For>
      </Show>
    </div>
  );
}
