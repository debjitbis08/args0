import { createMemo, createSignal, For, Show } from "solid-js";
import type { JSX } from "solid-js";
import type { FileContentResponse } from "../types";

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

function renderInlineMarkdown(text: string): JSX.Element[] {
  const nodes: JSX.Element[] = [];
  const pattern =
    /(\*\*[^*]+\*\*|`[^`]+`|\[[^\]]+\]\([^)]+\)|\*[^*\s][^*]*\*)/g;
  let lastIndex = 0;
  let match: RegExpExecArray | null;

  while ((match = pattern.exec(text)) !== null) {
    if (match.index > lastIndex) {
      nodes.push(text.slice(lastIndex, match.index));
    }
    const token = match[0];
    if (token.startsWith("**") && token.endsWith("**")) {
      nodes.push(<strong>{token.slice(2, -2)}</strong>);
    } else if (token.startsWith("`") && token.endsWith("`")) {
      nodes.push(<code class="md-inline-code">{token.slice(1, -1)}</code>);
    } else if (token.startsWith("[")) {
      const m = token.match(/^\[([^\]]+)\]\(([^)]+)\)$/);
      if (m) {
        const label = m[1];
        const href = m[2].trim();
        if (href.startsWith("https://") || href.startsWith("http://")) {
          nodes.push(
            <a href={href} target="_blank" rel="noopener noreferrer" class="md-link">
              {label}
            </a>
          );
        } else {
          nodes.push(token);
        }
      } else {
        nodes.push(token);
      }
    } else if (token.startsWith("*") && token.endsWith("*")) {
      nodes.push(<em>{token.slice(1, -1)}</em>);
    } else {
      nodes.push(token);
    }
    lastIndex = match.index + token.length;
  }

  if (lastIndex < text.length) {
    nodes.push(text.slice(lastIndex));
  }
  return nodes;
}

type MdBlock =
  | { type: "heading"; level: number; text: string }
  | { type: "code"; lang: string; text: string }
  | { type: "quote"; lines: string[] }
  | { type: "ul"; items: string[] }
  | { type: "ol"; items: string[] }
  | { type: "table"; headers: string[]; rows: string[][] }
  | { type: "hr" }
  | { type: "paragraph"; text: string };

function isTableSeparator(line: string): boolean {
  const trimmed = line.trim();
  if (!trimmed.includes("|") || !trimmed.includes("-")) return false;
  const cells = trimmed
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split("|");
  return cells.every((c) => /^:?-+:?$/.test(c.trim()));
}

function splitTableRow(line: string): string[] {
  return line
    .trim()
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split("|")
    .map((c) => c.trim());
}

function parseMarkdownBlocks(raw: string): MdBlock[] {
  const lines = raw.replace(/\r\n/g, "\n").split("\n");
  const blocks: MdBlock[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();

    if (!trimmed) {
      i += 1;
      continue;
    }

    if (trimmed.startsWith("```")) {
      const lang = trimmed.slice(3).trim();
      const buf: string[] = [];
      i += 1;
      while (i < lines.length && !lines[i].trim().startsWith("```")) {
        buf.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1;
      blocks.push({ type: "code", lang, text: buf.join("\n") });
      continue;
    }

    if (/^(-{3,}|\*{3,}|_{3,})$/.test(trimmed)) {
      blocks.push({ type: "hr" });
      i += 1;
      continue;
    }

    const heading = trimmed.match(/^(#{1,4})\s+(.+)$/);
    if (heading) {
      blocks.push({
        type: "heading",
        level: heading[1].length,
        text: heading[2],
      });
      i += 1;
      continue;
    }

    if (
      trimmed.includes("|") &&
      i + 1 < lines.length &&
      isTableSeparator(lines[i + 1])
    ) {
      const headers = splitTableRow(line);
      i += 2;
      const rows: string[][] = [];
      while (i < lines.length && lines[i].trim().includes("|")) {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      blocks.push({ type: "table", headers, rows });
      continue;
    }

    if (trimmed.startsWith(">")) {
      const qLines: string[] = [];
      while (i < lines.length && lines[i].trim().startsWith(">")) {
        qLines.push(lines[i].trim().replace(/^>\s?/, ""));
        i += 1;
      }
      blocks.push({ type: "quote", lines: qLines });
      continue;
    }

    if (/^[-*]\s+/.test(trimmed)) {
      const items: string[] = [];
      while (i < lines.length && /^[-*]\s+/.test(lines[i].trim())) {
        items.push(lines[i].trim().replace(/^[-*]\s+/, ""));
        i += 1;
      }
      blocks.push({ type: "ul", items });
      continue;
    }

    if (/^\d+\.\s+/.test(trimmed)) {
      const items: string[] = [];
      while (i < lines.length && /^\d+\.\s+/.test(lines[i].trim())) {
        items.push(lines[i].trim().replace(/^\d+\.\s+/, ""));
        i += 1;
      }
      blocks.push({ type: "ol", items });
      continue;
    }

    const pLines: string[] = [];
    while (i < lines.length) {
      const cur = lines[i];
      const t = cur.trim();
      if (
        !t ||
        t.startsWith("```") ||
        t.startsWith("#") ||
        t.startsWith(">") ||
        /^[-*]\s+/.test(t) ||
        /^\d+\.\s+/.test(t) ||
        /^(-{3,}|\*{3,}|_{3,})$/.test(t)
      ) {
        break;
      }
      pLines.push(cur);
      i += 1;
    }
    blocks.push({ type: "paragraph", text: pLines.join(" ") });
  }

  return blocks;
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

  const mdBlocks = createMemo(() => {
    if (props.file.kind !== "markdown" || !props.file.content) return [];
    return parseMarkdownBlocks(props.file.content);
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
          <img src={rawUrl()} alt={props.file.path} />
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
            <div class="md-doc">
              <For each={mdBlocks()}>
                {(b) => {
                  switch (b.type) {
                    case "heading":
                      return b.level === 1 ? (
                        <h1>{renderInlineMarkdown(b.text)}</h1>
                      ) : b.level === 2 ? (
                        <h2>{renderInlineMarkdown(b.text)}</h2>
                      ) : b.level === 3 ? (
                        <h3>{renderInlineMarkdown(b.text)}</h3>
                      ) : (
                        <h4>{renderInlineMarkdown(b.text)}</h4>
                      );
                    case "code":
                      return (
                        <pre class="md-code">
                          <code>{b.text}</code>
                        </pre>
                      );
                    case "quote":
                      return (
                        <blockquote class="md-quote">
                          <For each={b.lines}>
                            {(ql) => <p>{renderInlineMarkdown(ql)}</p>}
                          </For>
                        </blockquote>
                      );
                    case "ul":
                      return (
                        <ul class="md-list">
                          <For each={b.items}>
                            {(it) => <li>{renderInlineMarkdown(it)}</li>}
                          </For>
                        </ul>
                      );
                    case "ol":
                      return (
                        <ol class="md-list">
                          <For each={b.items}>
                            {(it) => <li>{renderInlineMarkdown(it)}</li>}
                          </For>
                        </ol>
                      );
                    case "table":
                      return (
                        <div class="table-scroll">
                          <table class="data-table">
                            <thead>
                              <tr>
                                <For each={b.headers}>
                                  {(h) => <th>{renderInlineMarkdown(h)}</th>}
                                </For>
                              </tr>
                            </thead>
                            <tbody>
                              <For each={b.rows}>
                                {(r) => (
                                  <tr>
                                    <For each={r}>
                                      {(c) => <td>{renderInlineMarkdown(c)}</td>}
                                    </For>
                                  </tr>
                                )}
                              </For>
                            </tbody>
                          </table>
                        </div>
                      );
                    case "hr":
                      return <hr class="md-hr" />;
                    case "paragraph":
                      return <p>{renderInlineMarkdown(b.text)}</p>;
                  }
                }}
              </For>
            </div>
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
