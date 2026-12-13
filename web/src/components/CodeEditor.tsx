import {
  createEffect,
  createMemo,
  createSignal,
  onMount,
  Show,
} from "solid-js";
import {
  FOUNDATION_EDITOR_CAPABILITIES,
  type EditorCursor,
  type EditorEngineProps,
  type EditorHandle,
  type LineRange,
} from "../editor/types";

function lineAtOffset(value: string, offset: number): number {
  const safe = Math.max(0, Math.min(offset, value.length));
  let line = 1;
  for (let i = 0; i < safe; i++) {
    if (value.charCodeAt(i) === 10) line += 1;
  }
  return line;
}

function computeLineRange(
  value: string,
  start: number,
  end: number
): LineRange | null {
  if (start === end) return null;
  const from = Math.min(start, end);
  let to = Math.max(start, end);
  if (to > from && value.charCodeAt(to - 1) === 10) {
    to -= 1;
  }
  const startLine = lineAtOffset(value, from);
  const endLine = Math.max(startLine, lineAtOffset(value, to));
  return { startLine, endLine };
}

function computeCursor(value: string, start: number, end: number): EditorCursor {
  const safeStart = Math.max(0, Math.min(start, value.length));
  const before = value.slice(0, safeStart);
  const lastNl = before.lastIndexOf("\n");
  let line = 1;
  for (let i = 0; i < before.length; i++) {
    if (before.charCodeAt(i) === 10) line += 1;
  }
  const col = lastNl === -1 ? safeStart + 1 : safeStart - lastNl;
  return {
    line,
    col,
    selectionLength: Math.abs(end - start),
  };
}

export default function CodeEditor(props: EditorEngineProps) {
  let textareaEl: HTMLTextAreaElement | undefined;
  let gutterEl: HTMLDivElement | undefined;
  let goToInputEl: HTMLInputElement | undefined;

  const [cursor, setCursor] = createSignal<EditorCursor>({
    line: 1,
    col: 1,
    selectionLength: 0,
  });
  const [goToOpen, setGoToOpen] = createSignal(false);
  const [goToDraft, setGoToDraft] = createSignal("1");

  const lineCount = createMemo(() => {
    const val = props.value;
    if (!val) return 1;
    let count = 1;
    for (let i = 0; i < val.length; i++) {
      if (val.charCodeAt(i) === 10) count += 1;
    }
    return count;
  });

  const gutterText = createMemo(() => {
    const n = lineCount();
    const lines = new Array<string>(n);
    for (let i = 0; i < n; i++) {
      lines[i] = String(i + 1);
    }
    return lines.join("\n");
  });

  const syncScroll = () => {
    if (gutterEl && textareaEl) {
      gutterEl.scrollTop = textareaEl.scrollTop;
    }
  };

  const refreshCursor = () => {
    if (!textareaEl) return;
    const start = textareaEl.selectionStart ?? 0;
    const end = textareaEl.selectionEnd ?? 0;
    const next = computeCursor(textareaEl.value, start, end);
    setCursor(next);
    props.onCursorChange?.(next);
    props.onLineRangeChange?.(computeLineRange(textareaEl.value, start, end));
  };

  const applyEdit = (
    nextValue: string,
    selStart: number,
    selEnd: number
  ) => {
    if (!textareaEl) return;
    textareaEl.value = nextValue;
    textareaEl.selectionStart = selStart;
    textareaEl.selectionEnd = selEnd;
    props.onChange(nextValue);
    refreshCursor();
  };

  const jumpToLine = (rawLine: number) => {
    if (!textareaEl) return;
    const target = Math.max(1, Math.min(Math.floor(rawLine), lineCount()));
    const text = textareaEl.value;
    let offset = 0;
    let current = 1;
    while (current < target && offset < text.length) {
      const idx = text.indexOf("\n", offset);
      if (idx === -1) {
        offset = text.length;
        break;
      }
      offset = idx + 1;
      current += 1;
    }
    textareaEl.focus();
    textareaEl.selectionStart = offset;
    textareaEl.selectionEnd = offset;
    const lineHeight = props.settings.fontSize * 1.5;
    const targetTop = Math.max(
      0,
      (target - 1) * lineHeight - textareaEl.clientHeight / 3
    );
    textareaEl.scrollTop = targetTop;
    syncScroll();
    refreshCursor();
  };

  const handle: EditorHandle = {
    focus() {
      textareaEl?.focus();
    },
    jumpToLine,
    insertText(text: string) {
      if (!textareaEl || props.readOnly) return;
      const start = textareaEl.selectionStart ?? 0;
      const end = textareaEl.selectionEnd ?? start;
      const cur = textareaEl.value;
      const next = cur.slice(0, start) + text + cur.slice(end);
      const pos = start + text.length;
      applyEdit(next, pos, pos);
      textareaEl.focus();
    },
    getSelection() {
      if (!textareaEl) return { start: 0, end: 0, text: "" };
      const start = textareaEl.selectionStart ?? 0;
      const end = textareaEl.selectionEnd ?? 0;
      return {
        start,
        end,
        text: textareaEl.value.slice(start, end),
      };
    },
    refreshLayout() {
      syncScroll();
    },
  };

  onMount(() => {
    if (textareaEl && textareaEl.value !== props.value) {
      textareaEl.value = props.value;
    }
    props.onMountHandle?.(handle);
    refreshCursor();
  });

  createEffect(() => {
    const val = props.value;
    if (textareaEl && textareaEl.value !== val) {
      textareaEl.value = val;
      refreshCursor();
    }
  });

  const handleKeyDown = (e: KeyboardEvent) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
      e.preventDefault();
      props.onSave?.();
      return;
    }

    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "g") {
      e.preventDefault();
      setGoToDraft(String(cursor().line));
      setGoToOpen(true);
      queueMicrotask(() => {
        goToInputEl?.focus();
        goToInputEl?.select();
      });
      return;
    }

    if (!textareaEl || props.readOnly) return;

    if (e.key === "Tab") {
      e.preventDefault();
      const val = textareaEl.value;
      const start = textareaEl.selectionStart ?? 0;
      const end = textareaEl.selectionEnd ?? 0;
      const unit = props.settings.insertSpaces
        ? " ".repeat(props.settings.tabSize)
        : "\t";

      if (start === end && !e.shiftKey) {
        const next = val.slice(0, start) + unit + val.slice(end);
        applyEdit(next, start + unit.length, start + unit.length);
        return;
      }

      const lineStart = val.lastIndexOf("\n", Math.max(0, start - 1)) + 1;
      const endNl = val.indexOf("\n", end);
      const blockEnd = endNl === -1 ? val.length : endNl;
      const block = val.slice(lineStart, blockEnd);
      const lines = block.split("\n");

      let firstLineDelta = 0;
      let totalDelta = 0;
      const updatedLines = lines.map((ln, idx) => {
        if (e.shiftKey) {
          let removed = 0;
          if (ln.startsWith("\t")) {
            removed = 1;
          } else {
            while (
              removed < props.settings.tabSize &&
              removed < ln.length &&
              ln[removed] === " "
            ) {
              removed += 1;
            }
          }
          if (idx === 0) firstLineDelta = -removed;
          totalDelta -= removed;
          return ln.slice(removed);
        } else {
          if (idx === 0) firstLineDelta = unit.length;
          totalDelta += unit.length;
          return unit + ln;
        }
      });

      const next =
        val.slice(0, lineStart) + updatedLines.join("\n") + val.slice(blockEnd);
      const nextStart = Math.max(lineStart, start + firstLineDelta);
      const nextEnd = Math.max(nextStart, end + totalDelta);
      applyEdit(next, nextStart, nextEnd);
      return;
    }

    if (
      e.key === "Enter" &&
      !e.shiftKey &&
      !e.ctrlKey &&
      !e.metaKey &&
      !e.altKey
    ) {
      const val = textareaEl.value;
      const start = textareaEl.selectionStart ?? 0;
      const end = textareaEl.selectionEnd ?? 0;
      const lineStart = val.lastIndexOf("\n", Math.max(0, start - 1)) + 1;
      const linePrefix = val.slice(lineStart, start);
      const match = linePrefix.match(/^[ \t]+/);
      if (match) {
        e.preventDefault();
        const insert = "\n" + match[0];
        const next = val.slice(0, start) + insert + val.slice(end);
        const pos = start + insert.length;
        applyEdit(next, pos, pos);
      }
    }
  };

  const toggleIndentStyle = () => {
    if (!props.onSettingsChange) return;
    const s = props.settings;
    if (s.insertSpaces && s.tabSize === 2) {
      props.onSettingsChange({ ...s, insertSpaces: true, tabSize: 4 });
    } else if (s.insertSpaces && s.tabSize === 4) {
      props.onSettingsChange({ ...s, insertSpaces: false, tabSize: 4 });
    } else {
      props.onSettingsChange({ ...s, insertSpaces: true, tabSize: 2 });
    }
  };

  const toggleWordWrap = () => {
    if (!props.onSettingsChange) return;
    props.onSettingsChange({
      ...props.settings,
      wordWrap: !props.settings.wordWrap,
    });
  };

  return (
    <div class="code-editor">
      <div
        class="code-editor-body"
        style={{ "font-size": `${props.settings.fontSize}px` }}
      >
        <Show when={!props.settings.wordWrap}>
          <div class="code-editor-gutter" ref={gutterEl} aria-hidden="true">
            <pre class="code-editor-gutter-text">{gutterText()}</pre>
          </div>
        </Show>
        <textarea
          ref={textareaEl}
          class={`code-editor-textarea ${
            props.settings.wordWrap ? "wrap-on" : "wrap-off"
          }`}
          readOnly={props.readOnly}
          spellcheck={false}
          autocapitalize="off"
          autocomplete="off"
          wrap={props.settings.wordWrap ? "soft" : "off"}
          onInput={(e) => {
            props.onChange(e.currentTarget.value);
            refreshCursor();
          }}
          onScroll={syncScroll}
          onKeyUp={refreshCursor}
          onClick={refreshCursor}
          onSelect={refreshCursor}
          onKeyDown={handleKeyDown}
        />
      </div>

      <div class="code-editor-statusbar">
        <div class="code-editor-status-left">
          <button
            type="button"
            class="link-btn mono-small"
            title="Go to line (Ctrl/Cmd+G)"
            onClick={() => {
              setGoToDraft(String(cursor().line));
              setGoToOpen((v) => !v);
              queueMicrotask(() => {
                goToInputEl?.focus();
                goToInputEl?.select();
              });
            }}
          >
            Ln {cursor().line}, Col {cursor().col}
          </button>
          <Show when={cursor().selectionLength > 0}>
            <span class="muted mono-small">
              ({cursor().selectionLength} selected)
            </span>
          </Show>
          <Show when={goToOpen()}>
            <form
              class="code-editor-goto"
              onSubmit={(e) => {
                e.preventDefault();
                const parsed = Number(goToDraft());
                if (!Number.isNaN(parsed) && parsed >= 1) {
                  jumpToLine(parsed);
                }
                setGoToOpen(false);
              }}
            >
              <input
                ref={goToInputEl}
                type="number"
                min="1"
                max={lineCount()}
                value={goToDraft()}
                onInput={(e) => setGoToDraft(e.currentTarget.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape") setGoToOpen(false);
                }}
              />
              <button type="submit" class="compact-btn">
                Go
              </button>
            </form>
          </Show>
        </div>

        <div class="code-editor-status-right">
          <span class="muted mono-small">{lineCount()} lines</span>
          <button
            type="button"
            class="link-btn mono-small"
            title="Cycle indentation (Spaces: 2 / Spaces: 4 / Tabs)"
            onClick={toggleIndentStyle}
          >
            {props.settings.insertSpaces
              ? `Spaces: ${props.settings.tabSize}`
              : "Tabs"}
          </button>
          <button
            type="button"
            class="link-btn mono-small"
            title="Toggle word wrap"
            onClick={toggleWordWrap}
          >
            Wrap: {props.settings.wordWrap ? "On" : "Off"}
          </button>
          <span class="pill muted">{props.language ?? "plain text"}</span>
          <span class="pill muted">UTF-8</span>
          <span
            class="pill muted"
            title={`Engine: ${FOUNDATION_EDITOR_CAPABILITIES.engine} (ready for CodeMirror/LSP adapter)`}
          >
            {props.readOnly ? "Read-only" : "Editor: Foundation"}
          </span>
        </div>
      </div>
    </div>
  );
}
