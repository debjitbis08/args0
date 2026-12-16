import type { QuestionOption, QuestionPrompt } from "../types";

export interface StripQuestionOptions {
  stripIncomplete?: boolean;
  forceAllClosed?: boolean;
}

export interface StripQuestionResult {
  text: string;
  strippedCount: number;
  hasIncompleteQuestion: boolean;
}

export interface StripProtocolOptions {
  stripIncomplete?: boolean;
  hasQuestions?: boolean;
  hasVerdict?: boolean;
  hasDelegations?: boolean;
  stripLedgerBlocks?: boolean;
  forceAllProtocol?: boolean;
}

export interface StripProtocolResult {
  text: string;
  strippedCount: number;
  strippedTags: string[];
  pendingProtocolTag: string | null;
}

export type TableAlign = "left" | "center" | "right" | null;

export interface MdListItem {
  text: string;
  checked?: boolean;
  children: MdListBlock[];
}

export type MdListBlock = {
  type: "ul" | "ol";
  start?: number;
  items: MdListItem[];
};

export type MdBlock =
  | { type: "heading"; level: 1 | 2 | 3 | 4 | 5 | 6; text: string }
  | { type: "code"; lang: string; text: string }
  | { type: "quote"; blocks: MdBlock[] }
  | MdListBlock
  | {
      type: "table";
      headers: string[];
      alignments: TableAlign[];
      rows: string[][];
    }
  | { type: "hr" }
  | { type: "paragraph"; lines: string[] };

export type InlineToken =
  | { type: "text"; value: string }
  | { type: "code"; value: string }
  | { type: "strong"; children: InlineToken[] }
  | { type: "em"; children: InlineToken[] }
  | { type: "strike"; children: InlineToken[] }
  | { type: "link"; label: string; href: string };

interface FenceOpen {
  char: "`" | "~";
  len: number;
  tag: string;
  startLine: number;
}

const PROTOCOL_TAGS = new Set([
  "args0-question",
  "args0-verdict",
  "verdict",
  "args0-delegate",
  "args0-record",
  "args0-citation",
  "args0-knowledge",
]);

const EXPLICIT_ARGS0_TAG_OPEN_RE =
  /^(.*?[^\s`~])\s*((?:`{3,}|~{3,})args0-(?:question|verdict|delegate|record|citation|knowledge))\s*$/i;

function matchFenceOpen(line: string): {
  char: "`" | "~";
  len: number;
  tag: string;
  info: string;
} | null {
  const trimmedStart = line.replace(/^\s+/, "");
  if (trimmedStart.length < 3) return null;
  const ch = trimmedStart[0];
  if (ch !== "`" && ch !== "~") return null;
  let len = 0;
  while (len < trimmedStart.length && trimmedStart[len] === ch) {
    len += 1;
  }
  if (len < 3) return null;
  const info = trimmedStart.slice(len).trim();
  if (ch === "`" && info.includes("`")) return null;
  const tag = (info.split(/\s+/)[0] ?? "").toLowerCase();
  return { char: ch, len, tag, info };
}

function isFenceClose(
  line: string,
  fenceChar: "`" | "~",
  minLen: number
): boolean {
  const trimmedStart = line.replace(/^\s+/, "");
  if (trimmedStart.length < minLen || trimmedStart[0] !== fenceChar) {
    return false;
  }
  let len = 0;
  while (len < trimmedStart.length && trimmedStart[len] === fenceChar) {
    len += 1;
  }
  return len >= minLen && trimmedStart.slice(len).trim().length === 0;
}

function stripJsonTrailingCommas(input: string): string {
  let out = "";
  let i = 0;
  let inString = false;
  let escaped = false;

  while (i < input.length) {
    const ch = input[i];
    if (inString) {
      out += ch;
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inString = false;
      }
      i += 1;
      continue;
    }

    if (ch === '"') {
      inString = true;
      out += ch;
      i += 1;
      continue;
    }

    if (ch === "/" && input[i + 1] === "/") {
      i += 2;
      while (i < input.length && input[i] !== "\n") {
        i += 1;
      }
      continue;
    }

    if (ch === ",") {
      let j = i + 1;
      while (j < input.length) {
        const next = input[j];
        if (/\s/.test(next)) {
          j += 1;
          continue;
        }
        if (next === "/" && input[j + 1] === "/") {
          j += 2;
          while (j < input.length && input[j] !== "\n") {
            j += 1;
          }
          continue;
        }
        break;
      }
      if (j < input.length && (input[j] === "}" || input[j] === "]")) {
        i += 1;
        continue;
      }
    }

    out += ch;
    i += 1;
  }

  return out;
}

function parseLenientJsonValue(raw: string): unknown | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const tryParseVariants = (candidate: string): unknown | null => {
    try {
      const parsed: unknown = JSON.parse(candidate);
      if (parsed !== null && typeof parsed === "object") return parsed;
    } catch {
      // fall through to trailing comma stripping
    }
    try {
      const cleaned = stripJsonTrailingCommas(candidate);
      const parsed: unknown = JSON.parse(cleaned);
      return parsed !== null && typeof parsed === "object" ? parsed : null;
    } catch {
      return null;
    }
  };

  const direct = tryParseVariants(trimmed);
  if (direct !== null) return direct;

  const objStart = trimmed.indexOf("{");
  const objEnd = trimmed.lastIndexOf("}");
  if (objStart >= 0 && objEnd > objStart) {
    const parsed = tryParseVariants(trimmed.slice(objStart, objEnd + 1));
    if (parsed !== null) return parsed;
  }

  const arrStart = trimmed.indexOf("[");
  const arrEnd = trimmed.lastIndexOf("]");
  if (arrStart >= 0 && arrEnd > arrStart) {
    const parsed = tryParseVariants(trimmed.slice(arrStart, arrEnd + 1));
    if (parsed !== null) return parsed;
  }

  return null;
}

function isValidLenientJson(raw: string): boolean {
  return parseLenientJsonValue(raw) !== null;
}

function hasVerdictField(raw: string): boolean {
  const val = parseLenientJsonValue(raw);
  if (!val || Array.isArray(val)) return false;
  const obj = val as Record<string, unknown>;
  return typeof obj.verdict === "string" && obj.verdict.trim().length > 0;
}

function forwardBalancedJsonEnd(s: string): number | null {
  if (!s || (s[0] !== "{" && s[0] !== "[")) return null;
  let depth = 0;
  let inString = false;
  let escaped = false;
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (inString) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inString = false;
      }
      continue;
    }
    if (ch === '"') {
      inString = true;
    } else if (ch === "{" || ch === "[") {
      depth += 1;
    } else if (ch === "}" || ch === "]") {
      if (depth === 0) return null;
      depth -= 1;
      if (depth === 0) return i + 1;
    }
  }
  return null;
}

function parseMultipleJsonValues(raw: string): unknown[] {
  const single = parseLenientJsonValue(raw);
  if (single !== null) {
    const cleaned = stripJsonTrailingCommas(raw.trim());
    if (forwardBalancedJsonEnd(cleaned) === cleaned.length) {
      return [single];
    }
  }

  const cleaned = stripJsonTrailingCommas(raw.trim());
  const values: unknown[] = [];
  let i = 0;
  while (i < cleaned.length) {
    while (i < cleaned.length && cleaned[i] !== "{" && cleaned[i] !== "[") {
      i += 1;
    }
    if (i >= cleaned.length) break;
    const endRel = forwardBalancedJsonEnd(cleaned.slice(i));
    if (endRel === null) break;
    const chunk = cleaned.slice(i, i + endRel);
    try {
      const parsed: unknown = JSON.parse(chunk);
      if (parsed !== null && typeof parsed === "object") {
        values.push(parsed);
      }
    } catch {
      // skip invalid chunk
    }
    i += endRel;
  }
  return values.length > 0 ? values : single !== null ? [single] : [];
}

function jsonValueToText(val: unknown): string {
  if (val === null || val === undefined) return "";
  if (typeof val === "string") return val.trim();
  if (Array.isArray(val)) {
    return val
      .map(jsonValueToText)
      .filter((s) => s.length > 0)
      .join("; ");
  }
  if (typeof val === "number" || typeof val === "boolean") return String(val);
  return "";
}

function detectRecommendedLabel(raw: string): {
  label: string;
  recommended: boolean;
} {
  const trimmed = raw.trim();
  const lower = trimmed.toLowerCase();
  if (trimmed.startsWith("(Recommended)")) {
    return {
      label: trimmed.slice("(Recommended)".length).trim(),
      recommended: true,
    };
  }
  if (trimmed.startsWith("(recommended)")) {
    return {
      label: trimmed.slice("(recommended)".length).trim(),
      recommended: true,
    };
  }
  if (
    lower.endsWith("(recommended)") &&
    trimmed.length > "(recommended)".length
  ) {
    const cut = trimmed.length - "(recommended)".length;
    return { label: trimmed.slice(0, cut).trim(), recommended: true };
  }
  return { label: trimmed, recommended: false };
}

function parseQuestionOption(
  val: unknown,
  index: number
): QuestionOption | null {
  if (typeof val === "string") {
    const raw = val.trim();
    if (!raw) return null;
    const { label, recommended } = detectRecommendedLabel(raw);
    return {
      id: `opt_${index + 1}`,
      label,
      description: null,
      recommended,
    };
  }
  if (val && typeof val === "object" && !Array.isArray(val)) {
    const map = val as Record<string, unknown>;
    const rawLabel =
      ["label", "name", "title", "text", "option", "choice", "value"]
        .map((k) => jsonValueToText(map[k]))
        .find((s) => s.length > 0) ?? "";
    const rawId =
      ["id", "value", "key"]
        .map((k) => jsonValueToText(map[k]))
        .find((s) => s.length > 0) ?? "";
    if (!rawLabel && !rawId) return null;
    const explicitRec = map.recommended === true;
    const parsedLabel = rawLabel
      ? detectRecommendedLabel(rawLabel)
      : { label: rawId, recommended: false };
    const description =
      ["description", "detail"]
        .map((k) => jsonValueToText(map[k]))
        .find((s) => s.length > 0) ?? null;
    return {
      id: rawId || `opt_${index + 1}`,
      label: parsedLabel.label,
      description,
      recommended: explicitRec || parsedLabel.recommended,
    };
  }
  return null;
}

function questionPromptFromObject(
  map: Record<string, unknown>,
  fallbackIdx: number
): QuestionPrompt | null {
  const question =
    ["question", "prompt", "title", "message", "text", "header", "ask"]
      .map((k) => jsonValueToText(map[k]))
      .find((s) => s.length > 0) ?? "";
  if (!question) return null;

  const context =
    ["context", "description", "details", "rationale"]
      .map((k) => jsonValueToText(map[k]))
      .find((s) => s.length > 0) ?? null;

  const id = jsonValueToText(map.id) || `q${fallbackIdx + 1}`;
  const options: QuestionOption[] = [];
  const rawOptions = map.options ?? map.choices;
  if (Array.isArray(rawOptions)) {
    rawOptions.forEach((item, idx) => {
      const opt = parseQuestionOption(item, idx);
      if (opt) options.push(opt);
    });
  } else if (rawOptions && typeof rawOptions === "object") {
    Object.entries(rawOptions as Record<string, unknown>).forEach(
      ([k, v], idx) => {
        const key = k.trim();
        if (typeof v === "string" && v.trim()) {
          const { label, recommended } = detectRecommendedLabel(v);
          options.push({
            id: key || `opt_${idx + 1}`,
            label,
            description: null,
            recommended,
          });
        } else if (v && typeof v === "object" && !Array.isArray(v)) {
          const opt = parseQuestionOption(v, idx);
          if (opt) {
            if (opt.id === `opt_${idx + 1}` && key) opt.id = key;
            options.push(opt);
          }
        }
      }
    );
  }

  const multiSelect = Boolean(
    map.multi_select ??
      map.multiSelect ??
      map.is_multi_select ??
      map.isMultiSelect ??
      false
  );
  const allowOtherRaw = map.allow_other ?? map.allowOther;
  const allowOther = typeof allowOtherRaw === "boolean" ? allowOtherRaw : true;
  const otherPlaceholder =
    jsonValueToText(map.other_placeholder ?? map.otherPlaceholder) || null;

  return {
    id,
    question,
    context,
    options,
    multi_select: multiSelect,
    allow_other: allowOther,
    other_placeholder: otherPlaceholder,
  };
}

function extractQuestionsFromJsonValue(
  val: unknown,
  startIdx: number
): QuestionPrompt[] {
  const out: QuestionPrompt[] = [];
  if (Array.isArray(val)) {
    for (const item of val) {
      out.push(...extractQuestionsFromJsonValue(item, startIdx + out.length));
    }
    return out;
  }
  if (val && typeof val === "object") {
    const map = val as Record<string, unknown>;
    for (const key of ["questions", "prompts", "items"]) {
      const arr = map[key];
      if (Array.isArray(arr)) {
        for (const item of arr) {
          out.push(
            ...extractQuestionsFromJsonValue(item, startIdx + out.length)
          );
        }
        if (out.length > 0) return out;
      }
    }
    const direct = questionPromptFromObject(map, startIdx);
    if (direct) {
      out.push(direct);
      return out;
    }
    if (
      map.question &&
      typeof map.question === "object" &&
      !Array.isArray(map.question)
    ) {
      const nested = questionPromptFromObject(
        map.question as Record<string, unknown>,
        startIdx
      );
      if (nested) out.push(nested);
    }
  }
  return out;
}

function extractQuestionsFromRawBody(
  body: string,
  startIdx: number
): QuestionPrompt[] {
  const out: QuestionPrompt[] = [];
  for (const val of parseMultipleJsonValues(body)) {
    out.push(...extractQuestionsFromJsonValue(val, startIdx + out.length));
  }
  return out;
}

function hasOptionedQuestions(body: string): boolean {
  return extractQuestionsFromRawBody(body, 0).some(
    (q) => q.question.trim().length > 0 && q.options.length > 0
  );
}

function extractTrailingRawJsonSpan(
  text: string
): { start: number; end: number; slice: string } | null {
  const trimmed = text.replace(/\s+$/, "");
  if (!trimmed.endsWith("}") && !trimmed.endsWith("]")) return null;
  const candidates: number[] = [];
  for (let i = 0; i < trimmed.length; i++) {
    const ch = trimmed[i];
    if (ch === "{" || ch === "[") {
      if (i === 0 || /\s/.test(trimmed[i - 1])) {
        candidates.push(i);
      }
    }
  }
  const recent = candidates.slice(-48).reverse();
  for (const idx of recent) {
    const slice = trimmed.slice(idx);
    if (forwardBalancedJsonEnd(slice) === slice.length) {
      return { start: idx, end: trimmed.length, slice };
    }
  }
  return null;
}

function extractFencedBlocks(raw: string): Array<{ tag: string; body: string }> {
  const normalized = raw.replace(/\r\n/g, "\n");
  const lines = splitInlineProtocolOpeners(normalized.split("\n"));
  const blocks: Array<{ tag: string; body: string }> = [];
  let active: FenceOpen | null = null;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (active) {
      if (isFenceClose(line, active.char, active.len)) {
        blocks.push({
          tag: active.tag,
          body: lines.slice(active.startLine + 1, i).join("\n"),
        });
        active = null;
      }
      continue;
    }
    const open = matchFenceOpen(line);
    if (open) {
      active = {
        char: open.char,
        len: open.len,
        tag: open.tag,
        startLine: i,
      };
    }
  }

  if (active && (active.tag.startsWith("args0-") || active.tag === "question")) {
    blocks.push({
      tag: active.tag,
      body: lines.slice(active.startLine + 1).join("\n"),
    });
  }

  return blocks;
}

/**
 * Extracts structured questions from agent text via explicit `args0-question`/`question`
 * fenced blocks, falling back to generic `json`/untagged blocks or trailing raw JSON with options.
 */
export function extractQuestionBlocksFromText(raw: string): QuestionPrompt[] {
  if (!raw) return [];
  const blocks = extractFencedBlocks(raw);
  const out: QuestionPrompt[] = [];

  for (const b of blocks) {
    if (b.tag === "args0-question" || b.tag === "question") {
      out.push(...extractQuestionsFromRawBody(b.body, out.length));
    }
  }
  if (out.length > 0) return out;

  for (const b of blocks) {
    if (b.tag === "json" || b.tag === "") {
      for (const q of extractQuestionsFromRawBody(b.body, out.length)) {
        if (q.question.trim() && q.options.length > 0) {
          out.push(q);
        }
      }
    }
  }
  if (out.length > 0) return out;

  const trailing = extractTrailingRawJsonSpan(raw);
  if (trailing) {
    for (const q of extractQuestionsFromRawBody(trailing.slice, 0)) {
      if (q.question.trim() && q.options.length > 0) {
        out.push(q);
      }
    }
  }
  return out;
}

function splitInlineProtocolOpeners(lines: string[]): string[] {
  const out: string[] = [];
  let active: { char: "`" | "~"; len: number } | null = null;

  for (const line of lines) {
    if (active) {
      out.push(line);
      if (isFenceClose(line, active.char, active.len)) {
        active = null;
      }
      continue;
    }

    const open = matchFenceOpen(line);
    if (open) {
      out.push(line);
      active = { char: open.char, len: open.len };
      continue;
    }

    const inlineMatch = line.match(EXPLICIT_ARGS0_TAG_OPEN_RE);
    if (inlineMatch) {
      const prefix = inlineMatch[1];
      const fenceLine = inlineMatch[2];
      out.push(prefix, fenceLine);
      const inlineOpen = matchFenceOpen(fenceLine);
      if (inlineOpen) {
        active = { char: inlineOpen.char, len: inlineOpen.len };
      }
      continue;
    }

    out.push(line);
  }

  return out;
}

function stripFencedBlocks(
  raw: string,
  shouldStripClosed: (tag: string, body: string) => boolean,
  shouldStripIncomplete: (tag: string) => boolean
): StripProtocolResult {
  if (!raw) {
    return {
      text: "",
      strippedCount: 0,
      strippedTags: [],
      pendingProtocolTag: null,
    };
  }

  const normalized = raw.replace(/\r\n/g, "\n");
  const lines = splitInlineProtocolOpeners(normalized.split("\n"));
  const removeRanges: Array<[number, number]> = [];
  const strippedTags: string[] = [];
  let active: FenceOpen | null = null;
  let pendingProtocolTag: string | null = null;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (active) {
      if (isFenceClose(line, active.char, active.len)) {
        const body = lines.slice(active.startLine + 1, i).join("\n");
        if (shouldStripClosed(active.tag, body)) {
          removeRanges.push([active.startLine, i]);
          strippedTags.push(active.tag);
        }
        active = null;
      }
      continue;
    }

    const open = matchFenceOpen(line);
    if (open) {
      active = {
        char: open.char,
        len: open.len,
        tag: open.tag,
        startLine: i,
      };
    }
  }

  if (active && shouldStripIncomplete(active.tag)) {
    removeRanges.push([active.startLine, lines.length - 1]);
    pendingProtocolTag = active.tag;
  }

  if (removeRanges.length === 0) {
    return {
      text: normalized.trim(),
      strippedCount: 0,
      strippedTags: [],
      pendingProtocolTag,
    };
  }

  const kept: string[] = [];
  let rangeIdx = 0;
  for (let i = 0; i < lines.length; i++) {
    while (rangeIdx < removeRanges.length && i > removeRanges[rangeIdx][1]) {
      rangeIdx += 1;
    }
    if (
      rangeIdx < removeRanges.length &&
      i >= removeRanges[rangeIdx][0] &&
      i <= removeRanges[rangeIdx][1]
    ) {
      continue;
    }
    kept.push(lines[i]);
  }

  const cleaned = kept
    .join("\n")
    .replace(/\n{3,}/g, "\n\n")
    .trim();

  return {
    text: cleaned,
    strippedCount: strippedTags.length,
    strippedTags,
    pendingProtocolTag,
  };
}

/**
 * Strips structured `args0-*` protocol fenced blocks (`args0-verdict`, `verdict`,
 * `args0-question`, `args0-delegate`, `args0-record`, `args0-citation`, `args0-knowledge`,
 * plus `json`/untagged verdict blocks when `hasVerdict` is true) from rendered output.
 */
export function stripProtocolBlocks(
  raw: string,
  opts: StripProtocolOptions = {}
): StripProtocolResult {
  const res = stripFencedBlocks(
    raw,
    (tag, body) => {
      switch (tag) {
        case "args0-question":
        case "question":
          return Boolean(opts.hasQuestions);
        case "args0-verdict":
          return Boolean(
            opts.hasVerdict || opts.forceAllProtocol || isValidLenientJson(body)
          );
        case "verdict":
          return Boolean(opts.hasVerdict || hasVerdictField(body));
        case "args0-delegate":
          return Boolean(
            opts.hasDelegations || opts.forceAllProtocol || isValidLenientJson(body)
          );
        case "args0-record":
        case "args0-citation":
        case "args0-knowledge":
          return Boolean(
            opts.stripLedgerBlocks ||
              opts.forceAllProtocol ||
              isValidLenientJson(body)
          );
        case "json":
        case "":
          return (
            (Boolean(opts.hasVerdict) && hasVerdictField(body)) ||
            (Boolean(opts.hasQuestions) && hasOptionedQuestions(body))
          );
        default:
          return false;
      }
    },
    (tag) => Boolean(opts.stripIncomplete) && PROTOCOL_TAGS.has(tag)
  );

  // If questions came from a trailing unfenced JSON block, strip that trailing span too.
  if (
    opts.hasQuestions &&
    !res.strippedTags.some(
      (t) => t === "args0-question" || t === "question" || t === "json" || t === ""
    )
  ) {
    const trailing = extractTrailingRawJsonSpan(res.text);
    if (trailing && hasOptionedQuestions(trailing.slice)) {
      const withoutTrailing = res.text
        .slice(0, trailing.start)
        .replace(/\n{3,}/g, "\n\n")
        .trim();
      return {
        text: withoutTrailing,
        strippedCount: res.strippedCount + 1,
        strippedTags: [...res.strippedTags, "raw-question-json"],
        pendingProtocolTag: res.pendingProtocolTag,
      };
    }
  }

  return res;
}

/**
 * Strips fenced `args0-question` blocks from agent text when rendered alongside
 * the interactive QuestionCard UI. Mirrors `extract_fenced_blocks` in `args0-core`.
 */
export function stripQuestionBlocks(
  raw: string,
  opts: StripQuestionOptions = {}
): StripQuestionResult {
  const res = stripFencedBlocks(
    raw,
    (tag, body) =>
      tag === "args0-question" &&
      Boolean(opts.forceAllClosed || isValidLenientJson(body)),
    (tag) => Boolean(opts.stripIncomplete) && tag === "args0-question"
  );
  return {
    text: res.text,
    strippedCount: res.strippedCount,
    hasIncompleteQuestion: res.pendingProtocolTag === "args0-question",
  };
}

/**
 * Resolves a stored message's display text and interactive questions.
 * Falls back to extracting question blocks from `m.content` when `m.meta.questions`
 * is empty, and only strips question blocks when Question UI prompts exist.
 */
export function resolveMessageDisplay(m: {
  kind: string;
  content: string;
  verdict?: unknown;
  meta?: Record<string, unknown>;
}): { content: string; questions: QuestionPrompt[] } {
  const metaQuestions = Array.isArray(m.meta?.questions)
    ? (m.meta.questions as QuestionPrompt[])
    : [];
  const questions =
    metaQuestions.length > 0
      ? metaQuestions
      : m.kind === "result"
        ? extractQuestionBlocksFromText(m.content)
        : [];

  return { content: cleanMessageSlice(m, m.content, questions), questions };
}

/**
 * Strips rendered/extracted protocol blocks from `slice` (the whole message content or a
 * text segment of it) using the message's display rules.
 */
export function cleanMessageSlice(
  m: {
    kind: string;
    verdict?: unknown;
    meta?: Record<string, unknown>;
  },
  slice: string,
  questions: QuestionPrompt[]
): string {
  const hasVerdict = Boolean(m.verdict);
  const hasQuestions = questions.length > 0;
  const hasDelegations =
    Array.isArray(m.meta?.delegation_proposals) &&
    m.meta.delegation_proposals.length > 0;
  if (!(m.kind === "result" || hasVerdict || hasQuestions || hasDelegations)) {
    return slice;
  }
  return stripProtocolBlocks(slice, {
    hasVerdict,
    hasQuestions,
    hasDelegations,
    stripLedgerBlocks: m.kind === "result",
    stripIncomplete: m.kind === "result",
    forceAllProtocol: m.kind === "result",
  }).text;
}

/**
 * Formats stored message text for display by stripping rendered/extracted
 * `args0-*` protocol blocks (verdict, question, delegation, ledger entries).
 */
export function formatMessageDisplayContent(m: {
  kind: string;
  content: string;
  verdict?: unknown;
  meta?: Record<string, unknown>;
}): string {
  return resolveMessageDisplay(m).content;
}

function isTableSeparator(line: string): boolean {
  const trimmed = line.trim();
  if (!trimmed.includes("|") || !trimmed.includes("-")) return false;
  const cells = trimmed
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split("|");
  return (
    cells.length > 0 &&
    cells.every((c) => /^:?-+:?$/.test(c.trim()))
  );
}

function parseTableAlignments(line: string): TableAlign[] {
  return line
    .trim()
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split("|")
    .map((c) => {
      const t = c.trim();
      const left = t.startsWith(":");
      const right = t.endsWith(":");
      if (left && right) return "center";
      if (right) return "right";
      if (left) return "left";
      return null;
    });
}

function splitTableRow(line: string): string[] {
  const cells: string[] = [];
  let trimmed = line.trim();
  if (trimmed.startsWith("|")) trimmed = trimmed.slice(1);
  if (trimmed.endsWith("|") && !trimmed.endsWith("\\|")) {
    trimmed = trimmed.slice(0, -1);
  }
  let cur = "";
  let inCode = false;
  for (let i = 0; i < trimmed.length; i++) {
    const ch = trimmed[i];
    if (ch === "\\" && trimmed[i + 1] === "|") {
      cur += "|";
      i += 1;
      continue;
    }
    if (ch === "`") {
      inCode = !inCode;
      cur += ch;
      continue;
    }
    if (ch === "|" && !inCode) {
      cells.push(cur.trim());
      cur = "";
      continue;
    }
    cur += ch;
  }
  cells.push(cur.trim());
  return cells;
}

interface ListMarkerMatch {
  type: "ul" | "ol";
  indent: number;
  start: number;
  content: string;
}

function matchListLine(line: string): ListMarkerMatch | null {
  const ulMatch = line.match(/^(\s*)([-*+])\s+(.*)$/);
  if (ulMatch) {
    return {
      type: "ul",
      indent: ulMatch[1].replace(/\t/g, "  ").length,
      start: 1,
      content: ulMatch[3],
    };
  }
  const olMatch = line.match(/^(\s*)(\d+)[.)]\s+(.*)$/);
  if (olMatch) {
    return {
      type: "ol",
      indent: olMatch[1].replace(/\t/g, "  ").length,
      start: Number(olMatch[2]) || 1,
      content: olMatch[3],
    };
  }
  return null;
}

function parseTaskPrefix(content: string): {
  text: string;
  checked?: boolean;
} {
  const m = content.match(/^\[([ xX])\]\s+(.*)$/);
  if (m) {
    return { text: m[2], checked: m[1].toLowerCase() === "x" };
  }
  return { text: content };
}

function parseListBlock(
  lines: string[],
  startIndex: number,
  baseIndent: number,
  listType: "ul" | "ol"
): { block: MdListBlock; nextIndex: number } {
  const first = matchListLine(lines[startIndex]);
  const block: MdListBlock = {
    type: listType,
    start: listType === "ol" ? first?.start ?? 1 : undefined,
    items: [],
  };
  let i = startIndex;

  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      // Peek ahead to see if the same list continues after a blank line
      let look = i + 1;
      while (look < lines.length && !lines[look].trim()) look += 1;
      const nextMarker = look < lines.length ? matchListLine(lines[look]) : null;
      if (nextMarker && nextMarker.indent >= baseIndent && nextMarker.type === listType) {
        i = look;
        continue;
      }
      break;
    }

    const marker = matchListLine(line);
    if (!marker) break;

    if (marker.indent < baseIndent) break;
    if (marker.indent === baseIndent && marker.type !== listType) break;

    if (marker.indent > baseIndent) {
      // Nested list attached to previous item
      if (block.items.length > 0) {
        const sub = parseListBlock(lines, i, marker.indent, marker.type);
        block.items[block.items.length - 1].children.push(sub.block);
        i = sub.nextIndex;
        continue;
      }
    }

    const parsedTask = parseTaskPrefix(marker.content);
    const item: MdListItem = {
      text: parsedTask.text,
      checked: parsedTask.checked,
      children: [],
    };
    i += 1;

    // Collect wrapped continuation lines belonging to this list item
    while (i < lines.length) {
      const next = lines[i];
      const nextTrim = next.trim();
      if (!nextTrim) break;
      if (matchFenceOpen(next) || /^(#{1,6})\s+/.test(nextTrim) || nextTrim.startsWith(">")) {
        break;
      }
      const nextMarker = matchListLine(next);
      if (nextMarker) {
        if (nextMarker.indent > baseIndent) {
          const sub = parseListBlock(lines, i, nextMarker.indent, nextMarker.type);
          item.children.push(sub.block);
          i = sub.nextIndex;
          continue;
        }
        break;
      }
      const contIndent = next.match(/^\s*/)?.[0].replace(/\t/g, "  ").length ?? 0;
      if (contIndent > baseIndent) {
        item.text = `${item.text} ${nextTrim}`;
        i += 1;
        continue;
      }
      break;
    }

    block.items.push(item);
  }

  return { block, nextIndex: i };
}

function isHorizontalRule(trimmed: string): boolean {
  return /^(-{3,}|\*{3,}|_{3,})$/.test(trimmed.replace(/\s+/g, ""));
}

export function parseMarkdownBlocks(raw: string): MdBlock[] {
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

    const fence = matchFenceOpen(line);
    if (fence) {
      const buf: string[] = [];
      i += 1;
      while (i < lines.length && !isFenceClose(lines[i], fence.char, fence.len)) {
        buf.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1;
      blocks.push({ type: "code", lang: fence.tag || fence.info, text: buf.join("\n") });
      continue;
    }

    if (isHorizontalRule(trimmed)) {
      blocks.push({ type: "hr" });
      i += 1;
      continue;
    }

    const heading = trimmed.match(/^(#{1,6})\s+(.+?)\s*#*$/);
    if (heading) {
      blocks.push({
        type: "heading",
        level: heading[1].length as 1 | 2 | 3 | 4 | 5 | 6,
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
      const alignments = parseTableAlignments(lines[i + 1]);
      i += 2;
      const rows: string[][] = [];
      while (i < lines.length && lines[i].trim().includes("|")) {
        if (matchFenceOpen(lines[i])) break;
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      blocks.push({ type: "table", headers, alignments, rows });
      continue;
    }

    if (trimmed.startsWith(">")) {
      const qLines: string[] = [];
      while (i < lines.length && lines[i].trim().startsWith(">")) {
        qLines.push(lines[i].trim().replace(/^>\s?/, ""));
        i += 1;
      }
      blocks.push({
        type: "quote",
        blocks: parseMarkdownBlocks(qLines.join("\n")),
      });
      continue;
    }

    const listMatch = matchListLine(line);
    if (listMatch) {
      const { block, nextIndex } = parseListBlock(
        lines,
        i,
        listMatch.indent,
        listMatch.type
      );
      blocks.push(block);
      i = nextIndex;
      continue;
    }

    const pLines: string[] = [];
    while (i < lines.length) {
      const cur = lines[i];
      const t = cur.trim();
      if (
        !t ||
        matchFenceOpen(cur) ||
        /^(#{1,6})\s+/.test(t) ||
        t.startsWith(">") ||
        matchListLine(cur) ||
        isHorizontalRule(t) ||
        (t.includes("|") &&
          i + 1 < lines.length &&
          isTableSeparator(lines[i + 1]))
      ) {
        break;
      }
      pLines.push(cur);
      i += 1;
    }
    if (pLines.length > 0) {
      blocks.push({ type: "paragraph", lines: pLines });
    } else {
      i += 1;
    }
  }

  return blocks;
}

function isAllowedHref(href: string): boolean {
  const normalized = href.trim().toLowerCase();
  return (
    normalized.startsWith("https://") ||
    normalized.startsWith("http://") ||
    normalized.startsWith("mailto:")
  );
}

function isWordChar(ch: string | undefined): boolean {
  return Boolean(ch && /[A-Za-z0-9_]/.test(ch));
}

function findClosingDelimiter(
  text: string,
  start: number,
  delim: string,
  requireWordBoundary: boolean
): number {
  let idx = start;
  while (idx < text.length) {
    const found = text.indexOf(delim, idx);
    if (found === -1) return -1;
    if (found > start && text[found - 1] !== "\\") {
      if (requireWordBoundary) {
        const after = text[found + delim.length];
        if (!isWordChar(after)) return found;
      } else {
        return found;
      }
    }
    idx = found + 1;
  }
  return -1;
}

function trimAutoUrlTrailing(rawUrl: string): { url: string; tail: string } {
  let url = rawUrl;
  let tail = "";
  while (url.length > 0) {
    const last = url[url.length - 1];
    if (/[.,;:!?]/.test(last)) {
      tail = last + tail;
      url = url.slice(0, -1);
    } else if (last === ")") {
      const opens = (url.match(/\(/g) ?? []).length;
      const closes = (url.match(/\)/g) ?? []).length;
      if (closes > opens) {
        tail = last + tail;
        url = url.slice(0, -1);
      } else {
        break;
      }
    } else {
      break;
    }
  }
  return { url, tail };
}

function pushText(out: InlineToken[], value: string): void {
  if (!value) return;
  const last = out[out.length - 1];
  if (last && last.type === "text") {
    last.value += value;
  } else {
    out.push({ type: "text", value });
  }
}

export function parseInlineTokens(text: string): InlineToken[] {
  const tokens: InlineToken[] = [];
  let i = 0;

  while (i < text.length) {
    // Escaped markdown characters
    if (text[i] === "\\" && i + 1 < text.length && /[\\`*_{}[\]()#+\-.!~|]/.test(text[i + 1])) {
      pushText(tokens, text[i + 1]);
      i += 2;
      continue;
    }

    // Inline code spans (supports `code` and ``code with ` inside``)
    if (text[i] === "`") {
      let tickLen = 0;
      while (i + tickLen < text.length && text[i + tickLen] === "`") {
        tickLen += 1;
      }
      const closer = "`".repeat(tickLen);
      const end = text.indexOf(closer, i + tickLen);
      if (end !== -1) {
        const rawCode = text.slice(i + tickLen, end);
        tokens.push({
          type: "code",
          value: rawCode.replace(/^\s+|\s+$/g, (m) => (m.length === rawCode.length ? m : "")),
        });
        i = end + tickLen;
        continue;
      }
      pushText(tokens, closer);
      i += tickLen;
      continue;
    }

    // Markdown links: [label](url)
    if (text[i] === "[") {
      const closeBracket = text.indexOf("]", i + 1);
      if (
        closeBracket !== -1 &&
        text[closeBracket + 1] === "("
      ) {
        const closeParen = text.indexOf(")", closeBracket + 2);
        if (closeParen !== -1) {
          const label = text.slice(i + 1, closeBracket);
          const href = text.slice(closeBracket + 2, closeParen).trim();
          if (label && isAllowedHref(href)) {
            tokens.push({ type: "link", label, href });
            i = closeParen + 1;
            continue;
          }
        }
      }
    }

    // Bare https:// or http:// links
    if (
      (text.startsWith("https://", i) || text.startsWith("http://", i)) &&
      (i === 0 || !isWordChar(text[i - 1]))
    ) {
      const rest = text.slice(i);
      const match = rest.match(/^https?:\/\/[^\s<>\]"']+/);
      if (match) {
        const { url, tail } = trimAutoUrlTrailing(match[0]);
        if (url.length > 8) {
          tokens.push({ type: "link", label: url, href: url });
          if (tail) pushText(tokens, tail);
          i += match[0].length;
          continue;
        }
      }
    }

    // Bold + Italic (***text***)
    if (text.startsWith("***", i)) {
      const end = findClosingDelimiter(text, i + 3, "***", false);
      if (end !== -1) {
        tokens.push({
          type: "strong",
          children: [{ type: "em", children: parseInlineTokens(text.slice(i + 3, end)) }],
        });
        i = end + 3;
        continue;
      }
    }

    // Bold (**text** or word-bounded __text__)
    if (text.startsWith("**", i)) {
      const end = findClosingDelimiter(text, i + 2, "**", false);
      if (end !== -1) {
        tokens.push({
          type: "strong",
          children: parseInlineTokens(text.slice(i + 2, end)),
        });
        i = end + 2;
        continue;
      }
    }
    if (text.startsWith("__", i) && !isWordChar(text[i - 1])) {
      const end = findClosingDelimiter(text, i + 2, "__", true);
      if (end !== -1) {
        tokens.push({
          type: "strong",
          children: parseInlineTokens(text.slice(i + 2, end)),
        });
        i = end + 2;
        continue;
      }
    }

    // Strikethrough (~~text~~)
    if (text.startsWith("~~", i)) {
      const end = findClosingDelimiter(text, i + 2, "~~", false);
      if (end !== -1) {
        tokens.push({
          type: "strike",
          children: parseInlineTokens(text.slice(i + 2, end)),
        });
        i = end + 2;
        continue;
      }
    }

    // Italic (*text* or word-bounded _text_ that won't mangle snake_case_names)
    if (text[i] === "*" && text[i + 1] !== "*" && text[i + 1] && !/\s/.test(text[i + 1])) {
      const end = findClosingDelimiter(text, i + 1, "*", false);
      if (end !== -1 && !/\s/.test(text[end - 1])) {
        tokens.push({
          type: "em",
          children: parseInlineTokens(text.slice(i + 1, end)),
        });
        i = end + 1;
        continue;
      }
    }
    if (
      text[i] === "_" &&
      text[i + 1] !== "_" &&
      !isWordChar(text[i - 1]) &&
      text[i + 1] &&
      !/\s/.test(text[i + 1])
    ) {
      const end = findClosingDelimiter(text, i + 1, "_", true);
      if (end !== -1 && !/\s/.test(text[end - 1])) {
        tokens.push({
          type: "em",
          children: parseInlineTokens(text.slice(i + 1, end)),
        });
        i = end + 1;
        continue;
      }
    }

    pushText(tokens, text[i]);
    i += 1;
  }

  return tokens;
}
