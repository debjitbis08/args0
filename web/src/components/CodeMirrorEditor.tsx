import { closeBrackets, closeBracketsKeymap } from "@codemirror/autocomplete";
import {
  defaultKeymap,
  history,
  historyKeymap,
  indentWithTab,
} from "@codemirror/commands";
import { cpp } from "@codemirror/lang-cpp";
import { css } from "@codemirror/lang-css";
import { html } from "@codemirror/lang-html";
import { javascript } from "@codemirror/lang-javascript";
import { json } from "@codemirror/lang-json";
import { markdown } from "@codemirror/lang-markdown";
import { python } from "@codemirror/lang-python";
import { rust } from "@codemirror/lang-rust";
import { sql } from "@codemirror/lang-sql";
import { yaml } from "@codemirror/lang-yaml";
import {
  bracketMatching,
  defaultHighlightStyle,
  foldGutter,
  foldKeymap,
  indentOnInput,
  indentUnit,
  syntaxHighlighting,
} from "@codemirror/language";
import {
  gotoLine,
  highlightSelectionMatches,
  searchKeymap,
} from "@codemirror/search";
import { Compartment, EditorState, type Extension } from "@codemirror/state";
import { oneDark } from "@codemirror/theme-one-dark";
import {
  EditorView,
  crosshairCursor,
  drawSelection,
  dropCursor,
  highlightActiveLine,
  highlightActiveLineGutter,
  highlightSpecialChars,
  keymap,
  lineNumbers,
  rectangularSelection,
} from "@codemirror/view";
import { createEffect, createSignal, onCleanup, onMount, Show } from "solid-js";
import type {
  EditorCursor,
  EditorEngineProps,
  EditorHandle,
  EditorSettings,
  LineRange,
} from "../editor/types";

function resolveLanguageExtension(language: string | null): Extension {
  switch ((language ?? "").toLowerCase()) {
    case "rust":
      return rust();
    case "python":
      return python();
    case "typescript":
      return javascript({ typescript: true, jsx: true });
    case "javascript":
      return javascript({ jsx: true });
    case "json":
    case "jsonl":
      return json();
    case "markdown":
      return markdown();
    case "css":
      return css();
    case "html":
      return html();
    case "sql":
      return sql();
    case "yaml":
      return yaml();
    case "c":
    case "h":
    case "cpp":
    case "hpp":
      return cpp();
    default:
      return [];
  }
}

const args0Theme = EditorView.theme({
  "&": {
    height: "100%",
    backgroundColor: "var(--bg)",
    color: "var(--text)",
  },
  ".cm-scroller": {
    overflow: "auto",
    fontFamily:
      "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace",
    lineHeight: "1.5",
  },
  ".cm-gutters": {
    backgroundColor: "var(--surface-alt)",
    color: "var(--muted)",
    borderRight: "1px solid var(--border)",
  },
  ".cm-activeLineGutter": {
    backgroundColor: "rgba(88, 166, 255, 0.12)",
    color: "var(--text)",
  },
  ".cm-activeLine": {
    backgroundColor: "rgba(88, 166, 255, 0.06)",
  },
  "&.cm-focused": {
    outline: "none",
  },
});

function buildFontExtension(fontSize: number): Extension {
  return EditorView.theme({
    "&": { fontSize: `${fontSize}px` },
  });
}

function buildIndentExtension(settings: EditorSettings): Extension {
  return [
    indentUnit.of(settings.insertSpaces ? " ".repeat(settings.tabSize) : "\t"),
    EditorState.tabSize.of(settings.tabSize),
  ];
}

function buildReadOnlyExtension(readOnly: boolean): Extension {
  return [EditorState.readOnly.of(readOnly), EditorView.editable.of(!readOnly)];
}

function extractCursorAndRange(state: EditorState): {
  cursor: EditorCursor;
  range: LineRange | null;
} {
  const sel = state.selection.main;
  const lineInfo = state.doc.lineAt(sel.head);
  const cursor: EditorCursor = {
    line: lineInfo.number,
    col: sel.head - lineInfo.from + 1,
    selectionLength: Math.abs(sel.to - sel.from),
  };
  let range: LineRange | null = null;
  if (!sel.empty) {
    const startLine = state.doc.lineAt(sel.from).number;
    const endPos =
      sel.to > sel.from && state.doc.sliceString(sel.to - 1, sel.to) === "\n"
        ? sel.to - 1
        : sel.to;
    const endLine = Math.max(startLine, state.doc.lineAt(endPos).number);
    range = { startLine, endLine };
  }
  return { cursor, range };
}

export default function CodeMirrorEditor(props: EditorEngineProps) {
  let hostEl: HTMLDivElement | undefined;
  let view: EditorView | undefined;
  let lastDocKey = "";
  let syncingFromProp = false;
  const stateCache = new Map<string, EditorState>();

  const langComp = new Compartment();
  const readOnlyComp = new Compartment();
  const wrapComp = new Compartment();
  const indentComp = new Compartment();
  const fontComp = new Compartment();

  const [cursor, setCursor] = createSignal<EditorCursor>({
    line: 1,
    col: 1,
    selectionLength: 0,
  });
  const [lineCount, setLineCount] = createSignal(1);

  const syncStatsFromState = (state: EditorState) => {
    setLineCount(state.doc.lines);
    const { cursor: c, range } = extractCursorAndRange(state);
    setCursor(c);
    props.onCursorChange?.(c);
    props.onLineRangeChange?.(range);
  };

  const buildExtensions = (): Extension[] => [
    lineNumbers(),
    highlightActiveLineGutter(),
    highlightSpecialChars(),
    history(),
    foldGutter(),
    drawSelection(),
    dropCursor(),
    EditorState.allowMultipleSelections.of(true),
    indentOnInput(),
    syntaxHighlighting(defaultHighlightStyle, { fallback: true }),
    bracketMatching(),
    closeBrackets(),
    rectangularSelection(),
    crosshairCursor(),
    highlightActiveLine(),
    highlightSelectionMatches(),
    oneDark,
    args0Theme,
    langComp.of(resolveLanguageExtension(props.language)),
    readOnlyComp.of(buildReadOnlyExtension(Boolean(props.readOnly))),
    wrapComp.of(props.settings.wordWrap ? EditorView.lineWrapping : []),
    indentComp.of(buildIndentExtension(props.settings)),
    fontComp.of(buildFontExtension(props.settings.fontSize)),
    keymap.of([
      {
        key: "Mod-s",
        run: () => {
          props.onSave?.();
          return true;
        },
      },
      {
        key: "Mod-g",
        run: gotoLine,
      },
      ...closeBracketsKeymap,
      ...defaultKeymap,
      ...searchKeymap,
      ...historyKeymap,
      ...foldKeymap,
      indentWithTab,
    ]),
    EditorView.updateListener.of((update) => {
      if (update.docChanged) {
        if (!syncingFromProp) {
          props.onChange(update.state.doc.toString());
        }
        setLineCount(update.state.doc.lines);
      }
      if (update.selectionSet || update.docChanged) {
        const { cursor: c, range } = extractCursorAndRange(update.state);
        setCursor(c);
        props.onCursorChange?.(c);
        props.onLineRangeChange?.(range);
      }
    }),
  ];

  const handle: EditorHandle = {
    focus() {
      view?.focus();
    },
    jumpToLine(rawLine: number) {
      if (!view) return;
      const target = Math.max(1, Math.min(Math.floor(rawLine), view.state.doc.lines));
      const info = view.state.doc.line(target);
      view.dispatch({
        selection: { anchor: info.from },
        effects: EditorView.scrollIntoView(info.from, { y: "center" }),
      });
      view.focus();
    },
    insertText(text: string) {
      if (!view || props.readOnly) return;
      const sel = view.state.selection.main;
      view.dispatch({
        changes: { from: sel.from, to: sel.to, insert: text },
        selection: { anchor: sel.from + text.length },
      });
      view.focus();
    },
    getSelection() {
      if (!view) return { start: 0, end: 0, text: "" };
      const sel = view.state.selection.main;
      return {
        start: sel.from,
        end: sel.to,
        text: view.state.doc.sliceString(sel.from, sel.to),
      };
    },
  };

  onMount(() => {
    if (!hostEl) return;
    lastDocKey = props.docKey;
    const state = EditorState.create({
      doc: props.value,
      extensions: buildExtensions(),
    });
    view = new EditorView({
      state,
      parent: hostEl,
    });
    syncStatsFromState(view.state);
    props.onMountHandle?.(handle);
  });

  // Isolate per-tab undo history when switching docKey, and sync external reloads.
  createEffect(() => {
    const nextKey = props.docKey;
    const nextVal = props.value;
    if (!view) return;

    if (nextKey !== lastDocKey) {
      if (lastDocKey) {
        if (stateCache.size >= 20) {
          const oldest = stateCache.keys().next().value;
          if (oldest !== undefined) stateCache.delete(oldest);
        }
        stateCache.set(lastDocKey, view.state);
      }

      const cached = stateCache.get(nextKey);
      if (cached && cached.doc.toString() === nextVal) {
        view.setState(cached);
        view.dispatch({
          effects: [
            langComp.reconfigure(resolveLanguageExtension(props.language)),
            readOnlyComp.reconfigure(
              buildReadOnlyExtension(Boolean(props.readOnly))
            ),
            wrapComp.reconfigure(
              props.settings.wordWrap ? EditorView.lineWrapping : []
            ),
            indentComp.reconfigure(buildIndentExtension(props.settings)),
            fontComp.reconfigure(buildFontExtension(props.settings.fontSize)),
          ],
        });
      } else {
        const fresh = EditorState.create({
          doc: nextVal,
          extensions: buildExtensions(),
        });
        view.setState(fresh);
      }
      lastDocKey = nextKey;
      syncStatsFromState(view.state);
      return;
    }

    const cur = view.state.doc.toString();
    if (cur !== nextVal) {
      syncingFromProp = true;
      try {
        view.dispatch({
          changes: { from: 0, to: cur.length, insert: nextVal },
        });
      } finally {
        syncingFromProp = false;
      }
      syncStatsFromState(view.state);
    }
  });

  // Reactively update language, readOnly, wrap, indentation, and font size.
  createEffect(() => {
    const lang = props.language;
    const ro = Boolean(props.readOnly);
    const settings = props.settings;
    if (!view) return;
    view.dispatch({
      effects: [
        langComp.reconfigure(resolveLanguageExtension(lang)),
        readOnlyComp.reconfigure(buildReadOnlyExtension(ro)),
        wrapComp.reconfigure(settings.wordWrap ? EditorView.lineWrapping : []),
        indentComp.reconfigure(buildIndentExtension(settings)),
        fontComp.reconfigure(buildFontExtension(settings.fontSize)),
      ],
    });
  });

  onCleanup(() => {
    stateCache.clear();
    view?.destroy();
    view = undefined;
  });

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
      <div class="cm-editor-wrap" ref={hostEl} />

      <div class="code-editor-statusbar">
        <div class="code-editor-status-left">
          <button
            type="button"
            class="link-btn mono-small"
            title="Go to line (Ctrl/Cmd+G)"
            onClick={() => {
              if (view) {
                gotoLine(view);
                view.focus();
              }
            }}
          >
            Ln {cursor().line}, Col {cursor().col}
          </button>
          <Show when={cursor().selectionLength > 0}>
            <span class="muted mono-small">
              ({cursor().selectionLength} selected)
            </span>
          </Show>
          <span class="muted mono-small">Ctrl/Cmd+F find</span>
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
          <span class="pill model-pill">
            {props.readOnly ? "Read-only" : "Editor: CodeMirror 6"}
          </span>
        </div>
      </div>
    </div>
  );
}
