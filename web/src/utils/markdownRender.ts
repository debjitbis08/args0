import DOMPurify from "dompurify";
import katex from "katex";
import { Marked, type RendererObject, type Tokens } from "marked";

interface ExtractedMath {
  tex: string;
  displayMode: boolean;
}

const MATH_ENV_NAMES = new Set([
  "equation",
  "equation*",
  "align",
  "align*",
  "gather",
  "gather*",
  "multline",
  "multline*",
]);

const MATH_BLOCK_PLACEHOLDER_PREFIX = "ARGSMATHBLOCK";
const MATH_INLINE_PLACEHOLDER_PREFIX = "ARGSMATHINLINE";
const MATH_PLACEHOLDER_SUFFIX = "END";

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function isSafeLinkHref(href: string | null | undefined): boolean {
  if (!href) return false;
  const trimmed = href.trim();
  if (!trimmed) return false;
  if (trimmed.startsWith("#")) return true;
  const lower = trimmed.toLowerCase();
  return (
    lower.startsWith("https://") ||
    lower.startsWith("http://") ||
    lower.startsWith("mailto:")
  );
}

function countPrecedingBackslashes(text: string, idx: number): number {
  let count = 0;
  let pos = idx - 1;
  while (pos >= 0 && text[pos] === "\\") {
    count += 1;
    pos -= 1;
  }
  return count;
}

function isEscaped(text: string, idx: number): boolean {
  return countPrecedingBackslashes(text, idx) % 2 === 1;
}

function matchFenceLineAt(
  text: string,
  lineStart: number
): { char: "`" | "~"; len: number; lineEnd: number } | null {
  let pos = lineStart;
  while (pos < text.length && (text[pos] === " " || text[pos] === "\t")) {
    pos += 1;
  }
  if (pos >= text.length) return null;
  const ch = text[pos];
  if (ch !== "`" && ch !== "~") return null;
  let len = 0;
  while (pos + len < text.length && text[pos + len] === ch) {
    len += 1;
  }
  if (len < 3) return null;
  let lineEnd = text.indexOf("\n", pos + len);
  if (lineEnd === -1) lineEnd = text.length;
  const info = text.slice(pos + len, lineEnd);
  if (ch === "`" && info.includes("`")) return null;
  return { char: ch, len, lineEnd };
}

function isClosingFenceLine(
  text: string,
  lineStart: number,
  fenceChar: "`" | "~",
  minLen: number
): { matched: boolean; lineEnd: number } {
  let lineEnd = text.indexOf("\n", lineStart);
  if (lineEnd === -1) lineEnd = text.length;
  let pos = lineStart;
  while (pos < lineEnd && (text[pos] === " " || text[pos] === "\t")) {
    pos += 1;
  }
  let len = 0;
  while (pos + len < lineEnd && text[pos + len] === fenceChar) {
    len += 1;
  }
  if (len < minLen) return { matched: false, lineEnd };
  for (let k = pos + len; k < lineEnd; k++) {
    if (text[k] !== " " && text[k] !== "\t") {
      return { matched: false, lineEnd };
    }
  }
  return { matched: true, lineEnd };
}

function findMatchingCodeSpanEnd(text: string, start: number): number {
  if (text[start] !== "`") return -1;
  let tickLen = 0;
  while (start + tickLen < text.length && text[start + tickLen] === "`") {
    tickLen += 1;
  }
  let search = start + tickLen;
  while (search < text.length) {
    if (text[search] === "`") {
      let run = 0;
      while (search + run < text.length && text[search + run] === "`") {
        run += 1;
      }
      if (run === tickLen) {
        return search + tickLen;
      }
      search += run;
      continue;
    }
    search += 1;
  }
  return -1;
}

function findUnescapedSequence(
  text: string,
  from: number,
  seq: string,
  stopOnBlankLine: boolean
): number {
  let pos = from;
  while (pos < text.length) {
    if (stopOnBlankLine) {
      if (text[pos] === "\n" && text[pos + 1] === "\n") {
        return -1;
      }
      if (text[pos] === "`" && findMatchingCodeSpanEnd(text, pos) !== -1) {
        return -1;
      }
    }
    if (text.startsWith(seq, pos) && !isEscaped(text, pos)) {
      return pos;
    }
    pos += 1;
  }
  return -1;
}

function findInlineDollarClose(text: string, from: number): number {
  let pos = from;
  while (pos < text.length) {
    if (text[pos] === "\n") {
      // Stop on blank line or next fenced code block
      if (text[pos + 1] === "\n") return -1;
      if (matchFenceLineAt(text, pos + 1)) return -1;
    }
    if (text[pos] === "`" && findMatchingCodeSpanEnd(text, pos) !== -1) {
      return -1;
    }
    if (text[pos] === "$" && !isEscaped(text, pos)) {
      if (text[pos + 1] === "$") {
        pos += 2;
        continue;
      }
      const prev = text[pos - 1];
      const next = text[pos + 1];
      const prevValid = prev !== undefined && !/\s/.test(prev);
      const nextValid = next === undefined || !/[0-9]/.test(next);
      if (prevValid && nextValid) {
        return pos;
      }
      return -1;
    }
    pos += 1;
  }
  return -1;
}

/**
 * Extracts LaTeX math expressions outside fenced code blocks and inline code spans,
 * replacing them with alphanumeric placeholders safe from Markdown emphasis/escaping.
 */
export function extractMathExpressions(raw: string): {
  text: string;
  items: ExtractedMath[];
} {
  const text = raw.replace(/\r\n/g, "\n");
  const items: ExtractedMath[] = [];
  let out = "";
  let i = 0;

  while (i < text.length) {
    // 1. Preserve fenced code blocks (3+ backticks or tildes at line start)
    if (i === 0 || text[i - 1] === "\n") {
      const fence = matchFenceLineAt(text, i);
      if (fence) {
        let scan = fence.lineEnd < text.length ? fence.lineEnd + 1 : text.length;
        let closeEnd = text.length;
        while (scan < text.length) {
          const close = isClosingFenceLine(
            text,
            scan,
            fence.char,
            fence.len
          );
          if (close.matched) {
            closeEnd = close.lineEnd < text.length ? close.lineEnd + 1 : text.length;
            break;
          }
          scan = close.lineEnd < text.length ? close.lineEnd + 1 : text.length;
        }
        out += text.slice(i, closeEnd);
        i = closeEnd;
        continue;
      }
    }

    // 2. Preserve inline code spans (`...`, ``...``, etc.)
    if (text[i] === "`") {
      const codeEnd = findMatchingCodeSpanEnd(text, i);
      if (codeEnd !== -1) {
        out += text.slice(i, codeEnd);
        i = codeEnd;
      } else {
        let tickLen = 0;
        while (i + tickLen < text.length && text[i + tickLen] === "`") {
          tickLen += 1;
        }
        out += text.slice(i, i + tickLen);
        i += tickLen;
      }
      continue;
    }

    // 3. Backslash math delimiters (\[...\], \(...\), \begin{env}...\end{env}) & \$
    if (text[i] === "\\" && !isEscaped(text, i) && i + 1 < text.length) {
      const next = text[i + 1];
      if (next === "$") {
        out += "\\$";
        i += 2;
        continue;
      }
      if (next === "[") {
        const close = findUnescapedSequence(text, i + 2, "\\]", false);
        if (close !== -1) {
          const tex = text.slice(i + 2, close).trim();
          if (tex) {
            const idx = items.length;
            items.push({ tex, displayMode: true });
            out += `${MATH_BLOCK_PLACEHOLDER_PREFIX}${idx}${MATH_PLACEHOLDER_SUFFIX}`;
            i = close + 2;
            continue;
          }
        }
      }
      if (next === "(") {
        const close = findUnescapedSequence(text, i + 2, "\\)", true);
        if (close !== -1) {
          const tex = text.slice(i + 2, close).trim();
          if (tex) {
            const idx = items.length;
            items.push({ tex, displayMode: false });
            out += `${MATH_INLINE_PLACEHOLDER_PREFIX}${idx}${MATH_PLACEHOLDER_SUFFIX}`;
            i = close + 2;
            continue;
          }
        }
      }
      if (text.startsWith("\\begin{", i)) {
        const envEnd = text.indexOf("}", i + 7);
        if (envEnd !== -1) {
          const envName = text.slice(i + 7, envEnd);
          if (MATH_ENV_NAMES.has(envName)) {
            const endTag = `\\end{${envName}}`;
            const close = text.indexOf(endTag, envEnd + 1);
            if (close !== -1) {
              const tex = text.slice(i, close + endTag.length).trim();
              const idx = items.length;
              items.push({ tex, displayMode: true });
              out += `${MATH_BLOCK_PLACEHOLDER_PREFIX}${idx}${MATH_PLACEHOLDER_SUFFIX}`;
              i = close + endTag.length;
              continue;
            }
          }
        }
      }
    }

    // 4. Display math $$...$$
    if (text.startsWith("$$", i) && !isEscaped(text, i)) {
      const close = findUnescapedSequence(text, i + 2, "$$", false);
      if (close !== -1) {
        const tex = text.slice(i + 2, close).trim();
        if (tex) {
          const idx = items.length;
          items.push({ tex, displayMode: true });
          out += `${MATH_BLOCK_PLACEHOLDER_PREFIX}${idx}${MATH_PLACEHOLDER_SUFFIX}`;
          i = close + 2;
          continue;
        }
      }
    }

    // 5. Inline math $...$ (currency-safe)
    if (text[i] === "$" && !isEscaped(text, i) && text[i + 1] !== "$") {
      const next = text[i + 1];
      if (next !== undefined && !/\s/.test(next)) {
        const close = findInlineDollarClose(text, i + 1);
        if (close !== -1) {
          const tex = text.slice(i + 1, close).trim();
          if (tex) {
            const idx = items.length;
            items.push({ tex, displayMode: false });
            out += `${MATH_INLINE_PLACEHOLDER_PREFIX}${idx}${MATH_PLACEHOLDER_SUFFIX}`;
            i = close + 1;
            continue;
          }
        }
      }
    }

    out += text[i];
    i += 1;
  }

  return { text: out, items };
}

function buildRenderer(): RendererObject {
  return {
    code({ text, lang, escaped }: Tokens.Code): string {
      const cleanLang = (lang ?? "").trim().split(/\s+/)[0] || "code";
      const safeCode = escaped ? text : escapeHtml(text);
      return (
        `<div class="md-code-block">` +
        `<div class="md-code-hdr">` +
        `<span class="md-code-lang">${escapeHtml(cleanLang)}</span>` +
        `<button type="button" class="md-code-copy">Copy</button>` +
        `</div>` +
        `<pre class="md-code"><code>${safeCode}</code></pre>` +
        `</div>\n`
      );
    },

    codespan({ text }: Tokens.Codespan): string {
      return `<code class="md-inline-code">${escapeHtml(text)}</code>`;
    },

    link({ href, title, text, tokens, autolink }: Tokens.Link): string {
      const label = autolink ? escapeHtml(text) : this.parser.parseInline(tokens);
      if (!isSafeLinkHref(href)) {
        return label;
      }
      const titleAttr = title ? ` title="${escapeHtml(title)}"` : "";
      return `<a class="md-link" href="${escapeHtml(href)}"${titleAttr} target="_blank" rel="noopener noreferrer">${label}</a>`;
    },

    blockquote({ tokens }: Tokens.Blockquote): string {
      return `<blockquote class="md-quote">${this.parser.parse(tokens)}</blockquote>\n`;
    },

    checkbox({ checked }: Tokens.Checkbox): string {
      return `<span class="md-task-box ${checked ? "checked" : ""}" aria-hidden="true">${checked ? "✓" : ""}</span>`;
    },

    listitem(item: Tokens.ListItem): string {
      const body = this.parser.parse(item.tokens);
      if (item.task) {
        return `<li class="md-task-item">${body}</li>\n`;
      }
      return `<li>${body}</li>\n`;
    },

    table(token: Tokens.Table): string {
      let headerCells = "";
      for (const cell of token.header) {
        headerCells += this.tablecell(cell);
      }
      const thead = `<thead>${this.tablerow({ text: headerCells })}</thead>`;
      let bodyRows = "";
      for (const row of token.rows) {
        let cells = "";
        for (const cell of row) {
          cells += this.tablecell(cell);
        }
        bodyRows += this.tablerow({ text: cells });
      }
      const tbody = bodyRows ? `<tbody>${bodyRows}</tbody>` : "";
      return `<div class="table-scroll"><table class="data-table md-table">${thead}${tbody}</table></div>\n`;
    },

    hr(): string {
      return `<hr class="md-hr" />\n`;
    },
  };
}

const markedWithBreaks = new Marked({
  gfm: true,
  breaks: true,
  renderer: buildRenderer(),
});

const markedNoBreaks = new Marked({
  gfm: true,
  breaks: false,
  renderer: buildRenderer(),
});

function sanitizeMarkdownHtml(dirtyHtml: string): string {
  if (typeof window === "undefined" || typeof DOMPurify.sanitize !== "function") {
    return dirtyHtml;
  }
  return DOMPurify.sanitize(dirtyHtml, {
    ADD_ATTR: ["target", "rel"],
    FORBID_TAGS: [
      "script",
      "style",
      "iframe",
      "object",
      "embed",
      "form",
      "input",
      "textarea",
      "select",
    ],
  });
}

function renderKatexItem(item: ExtractedMath): string {
  try {
    return katex.renderToString(item.tex, {
      displayMode: item.displayMode,
      throwOnError: false,
      strict: "ignore",
      trust: false,
    });
  } catch {
    return `<code>${escapeHtml(item.tex)}</code>`;
  }
}

export function renderMarkdownToHtml(
  raw: string,
  opts: { breaks?: boolean; sanitize?: (html: string) => string } = {}
): string {
  if (!raw || !raw.trim()) return "";

  const { text: withoutMath, items } = extractMathExpressions(raw);
  const instance = (opts.breaks ?? true) ? markedWithBreaks : markedNoBreaks;
  const parsed = instance.parse(withoutMath);
  const rawHtml = typeof parsed === "string" ? parsed : "";
  const sanitized = (opts.sanitize ?? sanitizeMarkdownHtml)(rawHtml);

  if (items.length === 0) {
    return sanitized;
  }

  let output = sanitized.replace(
    new RegExp(
      `<p>\\s*${MATH_BLOCK_PLACEHOLDER_PREFIX}(\\d+)${MATH_PLACEHOLDER_SUFFIX}\\s*</p>`,
      "g"
    ),
    (_, idxStr: string) => {
      const item = items[Number(idxStr)];
      if (!item) return "";
      return `<div class="md-math-block">${renderKatexItem(item)}</div>`;
    }
  );

  output = output.replace(
    new RegExp(
      `${MATH_BLOCK_PLACEHOLDER_PREFIX}(\\d+)${MATH_PLACEHOLDER_SUFFIX}`,
      "g"
    ),
    (_, idxStr: string) => {
      const item = items[Number(idxStr)];
      if (!item) return "";
      return `<div class="md-math-block">${renderKatexItem(item)}</div>`;
    }
  );

  output = output.replace(
    new RegExp(
      `${MATH_INLINE_PLACEHOLDER_PREFIX}(\\d+)${MATH_PLACEHOLDER_SUFFIX}`,
      "g"
    ),
    (_, idxStr: string) => {
      const item = items[Number(idxStr)];
      if (!item) return "";
      return `<span class="md-math-inline">${renderKatexItem(item)}</span>`;
    }
  );

  return output;
}
