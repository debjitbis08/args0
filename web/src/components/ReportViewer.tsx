import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
} from "solid-js";
import type { FileContentResponse } from "../types";
import MarkdownView from "./MarkdownView";

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

function parseDelimited(raw: string, delimiter: string): string[][] {
  const rows: string[][] = [];
  let row: string[] = [];
  let field = "";
  let inQuotes = false;
  const text = raw.replace(/\r\n/g, "\n");

  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (inQuotes) {
      if (ch === '"') {
        if (text[i + 1] === '"') {
          field += '"';
          i += 1;
        } else {
          inQuotes = false;
        }
      } else {
        field += ch;
      }
    } else if (ch === '"') {
      inQuotes = true;
    } else if (ch === delimiter) {
      row.push(field);
      field = "";
    } else if (ch === "\n") {
      row.push(field);
      if (row.some((c) => c.length > 0)) {
        rows.push(row);
      }
      row = [];
      field = "";
    } else {
      field += ch;
    }
  }
  if (field.length > 0 || row.length > 0) {
    row.push(field);
    if (row.some((c) => c.length > 0)) {
      rows.push(row);
    }
  }
  return rows;
}

export default function ReportViewer(props: {
  file: FileContentResponse;
  worktree?: string | null;
}) {
  const [rawMode, setRawMode] = createSignal(false);
  const [tableFilter, setTableFilter] = createSignal("");
  const [imgFit, setImgFit] = createSignal(true);
  const [copied, setCopied] = createSignal(false);

  const supportsPreview = () =>
    props.file.kind === "markdown" ||
    props.file.kind === "csv" ||
    props.file.kind === "tsv" ||
    props.file.kind === "json" ||
    props.file.kind === "jsonl";

  const rawUrl = () => {
    const params = new URLSearchParams({ path: props.file.path });
    if (props.worktree) params.set("worktree", props.worktree);
    return `/api/files/raw?${params.toString()}`;
  };

  // `<img src>` bypasses the fetch interceptor (no bearer token, no project scoping), so load
  // images through `fetch` and render them from an object URL.
  const [imgSrc, setImgSrc] = createSignal<string | null>(null);
  const [imgErr, setImgErr] = createSignal<string | null>(null);
  createEffect(() => {
    setImgSrc(null);
    setImgErr(null);
    if (!props.file.is_image) return;
    const url = rawUrl();
    const ctrl = new AbortController();
    let objectUrl: string | null = null;
    onCleanup(() => {
      ctrl.abort();
      if (objectUrl) URL.revokeObjectURL(objectUrl);
    });
    fetch(url, { signal: ctrl.signal })
      .then(async (resp) => {
        if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
        const blob = await resp.blob();
        if (ctrl.signal.aborted) return;
        objectUrl = URL.createObjectURL(blob);
        setImgSrc(objectUrl);
      })
      .catch((error) => {
        if (ctrl.signal.aborted) return;
        setImgErr(error instanceof Error ? error.message : String(error));
      });
  });

  const tableData = createMemo(() => {
    if (
      (props.file.kind !== "csv" && props.file.kind !== "tsv") ||
      !props.file.content
    ) {
      return { headers: [] as string[], rows: [] as string[][] };
    }
    const delim = props.file.kind === "tsv" ? "\t" : ",";
    const all = parseDelimited(props.file.content, delim);
    if (all.length === 0) return { headers: [], rows: [] };
    return { headers: all[0], rows: all.slice(1) };
  });

  const filteredTableRows = createMemo(() => {
    const q = tableFilter().trim().toLowerCase();
    const rows = tableData().rows;
    if (!q) return rows.slice(0, 500);
    return rows
      .filter((r) => r.some((cell) => cell.toLowerCase().includes(q)))
      .slice(0, 500);
  });

  const formattedJson = createMemo(() => {
    if (props.file.kind !== "json" || !props.file.content) return null;
    try {
      return JSON.stringify(JSON.parse(props.file.content), null, 2);
    } catch {
      return null;
    }
  });

  const jsonlEntries = createMemo(() => {
    if (props.file.kind !== "jsonl" || !props.file.content) return [];
    return props.file.content
      .split("\n")
      .map((l) => l.trim())
      .filter(Boolean)
      .slice(0, 300)
      .map((line, idx) => {
        try {
          return {
            idx: idx + 1,
            pretty: JSON.stringify(JSON.parse(line), null, 2),
          };
        } catch {
          return { idx: idx + 1, pretty: line };
        }
      });
  });

  const copyContent = async () => {
    if (!props.file.content || !navigator.clipboard) return;
    await navigator.clipboard.writeText(props.file.content);
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };

  return (
    <div class="report-viewer">
      <div class="report-toolbar">
        <div class="report-meta">
          <strong class="mono-small">{props.file.path}</strong>
          <span class="pill muted">{props.file.kind}</span>
          <Show when={props.file.language}>
            {(lang) => <span class="pill muted">{lang()}</span>}
          </Show>
          <Show when={!props.file.is_image && !props.file.is_binary}>
            <span class="pill muted">{props.file.line_count} lines</span>
          </Show>
          <span class="pill muted">{formatBytes(props.file.total_bytes)}</span>
          <Show when={props.file.truncated}>
            <span class="pill verdict">truncated preview</span>
          </Show>
        </div>

        <div class="report-actions">
          <Show when={supportsPreview()}>
            <button
              type="button"
              class={`compact-btn ${!rawMode() ? "primary" : ""}`}
              onClick={() => setRawMode(false)}
            >
              Preview
            </button>
            <button
              type="button"
              class={`compact-btn ${rawMode() ? "primary" : ""}`}
              onClick={() => setRawMode(true)}
            >
              Raw
            </button>
          </Show>
          <Show when={props.file.is_image}>
            <button
              type="button"
              class="compact-btn"
              onClick={() => setImgFit((v) => !v)}
            >
              {imgFit() ? "Actual Size" : "Fit Width"}
            </button>
          </Show>
          <Show when={props.file.content}>
            <button type="button" class="compact-btn" onClick={copyContent}>
              {copied() ? "Copied" : "Copy"}
            </button>
          </Show>
        </div>
      </div>

      <Show when={props.file.is_binary}>
        <p class="muted">
          Binary file ({formatBytes(props.file.total_bytes)}). Text preview is
          disabled.
        </p>
      </Show>

      <Show when={props.file.is_image}>
        <div class={`report-image-wrap ${imgFit() ? "fit" : "actual"}`}>
          <Show
            when={imgSrc()}
            fallback={
              <p class="muted">
                {imgErr() ? `Failed to load image (${imgErr()})` : "Loading image…"}
              </p>
            }
          >
            {(src) => <img src={src()} alt={props.file.path} />}
          </Show>
        </div>
      </Show>

      <Show
        when={
          !props.file.is_image &&
          !props.file.is_binary &&
          props.file.content !== null
        }
      >
        <Show
          when={!rawMode() && supportsPreview()}
          fallback={
            <div class="code-viewer">
              <For each={(props.file.content ?? "").split("\n")}>
                {(line, idx) => (
                  <div class="code-line">
                    <span class="code-num">{idx() + 1}</span>
                    <span class="code-text">{line || " "}</span>
                  </div>
                )}
              </For>
            </div>
          }
        >
          <Show when={props.file.kind === "markdown"}>
            <MarkdownView
              content={props.file.content ?? ""}
              breaks={false}
              class="md-doc"
            />
          </Show>

          <Show when={props.file.kind === "csv" || props.file.kind === "tsv"}>
            <div class="csv-wrap">
              <div class="csv-controls">
                <input
                  type="search"
                  placeholder="Filter rows..."
                  value={tableFilter()}
                  onInput={(e) => setTableFilter(e.currentTarget.value)}
                />
                <span class="muted mono-small">
                  {filteredTableRows().length} / {tableData().rows.length} rows
                </span>
              </div>
              <div class="table-scroll">
                <table class="data-table">
                  <thead>
                    <tr>
                      <For each={tableData().headers}>{(h) => <th>{h}</th>}</For>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={filteredTableRows()}>
                      {(row) => (
                        <tr>
                          <For each={row}>{(cell) => <td>{cell}</td>}</For>
                        </tr>
                      )}
                    </For>
                  </tbody>
                </table>
              </div>
            </div>
          </Show>

          <Show when={props.file.kind === "json"}>
            <pre class="md-code">
              <code>{formattedJson() ?? props.file.content}</code>
            </pre>
          </Show>

          <Show when={props.file.kind === "jsonl"}>
            <div class="jsonl-list">
              <For each={jsonlEntries()}>
                {(item) => (
                  <div class="jsonl-item">
                    <span class="pill muted">#{item.idx}</span>
                    <pre class="md-code">
                      <code>{item.pretty}</code>
                    </pre>
                  </div>
                )}
              </For>
            </div>
          </Show>
        </Show>
      </Show>
    </div>
  );
}
