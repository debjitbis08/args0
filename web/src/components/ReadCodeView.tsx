import { createMemo, createSignal, Index, Show } from "solid-js";
import type { LineRange } from "../editor/types";

export default function ReadCodeView(props: {
  content: string;
  language: string | null;
  wordWrap: boolean;
  fontSize: number;
  selectedRange: LineRange | null;
  onSelectRange: (range: LineRange | null) => void;
  onEnterEdit?: (line?: number) => void;
}) {
  const [anchorLine, setAnchorLine] = createSignal<number | null>(null);

  const lines = createMemo(() => props.content.split("\n"));

  const isLineSelected = (lineNum: number): boolean => {
    const r = props.selectedRange;
    if (!r) return false;
    return lineNum >= r.startLine && lineNum <= r.endLine;
  };

  const handleLineNumberClick = (e: MouseEvent, lineNum: number) => {
    e.preventDefault();
    const curAnchor = anchorLine();
    if (e.shiftKey && curAnchor !== null) {
      props.onSelectRange({
        startLine: Math.min(curAnchor, lineNum),
        endLine: Math.max(curAnchor, lineNum),
      });
      return;
    }
    const curRange = props.selectedRange;
    if (
      curRange &&
      curRange.startLine === lineNum &&
      curRange.endLine === lineNum
    ) {
      setAnchorLine(null);
      props.onSelectRange(null);
      return;
    }
    setAnchorLine(lineNum);
    props.onSelectRange({ startLine: lineNum, endLine: lineNum });
  };

  const rangeLabel = createMemo(() => {
    const r = props.selectedRange;
    if (!r) return null;
    return r.startLine === r.endLine
      ? `L${r.startLine}`
      : `L${r.startLine}-L${r.endLine}`;
  });

  return (
    <div class="read-code-view">
      <div
        class={`read-code-scroll ${props.wordWrap ? "wrap-on" : "wrap-off"}`}
        style={{ "font-size": `${props.fontSize}px` }}
      >
        <Index each={lines()}>
          {(line, idx) => {
            const lineNum = idx + 1;
            return (
              <div
                class={`read-code-line ${
                  isLineSelected(lineNum) ? "selected" : ""
                }`}
                onDblClick={() => props.onEnterEdit?.(lineNum)}
              >
                <button
                  type="button"
                  class="read-code-num"
                  title="Click to select line, Shift+Click for range"
                  onClick={(e) => handleLineNumberClick(e, lineNum)}
                >
                  {lineNum}
                </button>
                <span class="read-code-text">{line() || " "}</span>
              </div>
            );
          }}
        </Index>
      </div>

      <div class="code-editor-statusbar">
        <div class="code-editor-status-left">
          <Show
            when={rangeLabel()}
            fallback={
              <span class="muted mono-small">
                Click line numbers to select (Shift+Click for range)
              </span>
            }
          >
            {(lbl) => (
              <>
                <span class="pill accent mono-small">Selected {lbl()}</span>
                <button
                  type="button"
                  class="link-btn mono-small"
                  onClick={() => {
                    setAnchorLine(null);
                    props.onSelectRange(null);
                  }}
                >
                  Clear
                </button>
              </>
            )}
          </Show>
        </div>

        <div class="code-editor-status-right">
          <span class="muted mono-small">{lines().length} lines</span>
          <span class="pill muted">{props.language ?? "plain text"}</span>
          <span class="pill muted">UTF-8</span>
          <span class="pill muted">
            {props.onEnterEdit ? "Read View (Ctrl/Cmd+E to edit)" : "Read-only"}
          </span>
        </div>
      </div>
    </div>
  );
}
