import type { FileKind } from "../types";

export type EditorMode = "review" | "full";

export interface LineRange {
  startLine: number;
  endLine: number;
}

export function formatLineRangeRef(
  path: string,
  range: LineRange | null
): string {
  if (!range) return path;
  if (range.startLine === range.endLine) {
    return `${path}:L${range.startLine}`;
  }
  return `${path}:L${range.startLine}-L${range.endLine}`;
}

export interface EditorCursor {
  line: number;
  col: number;
  selectionLength: number;
}

export interface EditorSettings {
  editorMode: EditorMode;
  wordWrap: boolean;
  tabSize: number;
  insertSpaces: boolean;
  fontSize: number;
}

export const DEFAULT_EDITOR_SETTINGS: EditorSettings = {
  editorMode: "review",
  wordWrap: false,
  tabSize: 2,
  insertSpaces: true,
  fontSize: 13,
};

const EDITOR_SETTINGS_STORAGE_KEY = "args0.editor.settings";

export function loadEditorSettings(): EditorSettings {
  try {
    const raw = localStorage.getItem(EDITOR_SETTINGS_STORAGE_KEY);
    if (!raw) return { ...DEFAULT_EDITOR_SETTINGS };
    const parsed = JSON.parse(raw) as Partial<EditorSettings>;
    return {
      editorMode:
        parsed.editorMode === "review" || parsed.editorMode === "full"
          ? parsed.editorMode
          : DEFAULT_EDITOR_SETTINGS.editorMode,
      wordWrap:
        typeof parsed.wordWrap === "boolean"
          ? parsed.wordWrap
          : DEFAULT_EDITOR_SETTINGS.wordWrap,
      tabSize:
        parsed.tabSize === 2 || parsed.tabSize === 4
          ? parsed.tabSize
          : DEFAULT_EDITOR_SETTINGS.tabSize,
      insertSpaces:
        typeof parsed.insertSpaces === "boolean"
          ? parsed.insertSpaces
          : DEFAULT_EDITOR_SETTINGS.insertSpaces,
      fontSize:
        typeof parsed.fontSize === "number" &&
        parsed.fontSize >= 11 &&
        parsed.fontSize <= 18
          ? parsed.fontSize
          : DEFAULT_EDITOR_SETTINGS.fontSize,
    };
  } catch {
    return { ...DEFAULT_EDITOR_SETTINGS };
  }
}

export function saveEditorSettings(settings: EditorSettings): void {
  try {
    localStorage.setItem(EDITOR_SETTINGS_STORAGE_KEY, JSON.stringify(settings));
  } catch {
    // ignore storage quota errors
  }
}

export interface EditorHandle {
  focus(): void;
  jumpToLine(line: number): void;
  insertText(text: string): void;
  getSelection(): { start: number; end: number; text: string };
}

export interface EditorCapabilities {
  engine: "foundation-textarea" | "codemirror" | "monaco";
  syntaxHighlighting: boolean;
  lsp: boolean;
  multiCursor: boolean;
}

export const FOUNDATION_EDITOR_CAPABILITIES: EditorCapabilities = {
  engine: "foundation-textarea",
  syntaxHighlighting: false,
  lsp: false,
  multiCursor: false,
};

export interface EditorEngineProps {
  docKey: string;
  value: string;
  language: string | null;
  readOnly?: boolean;
  settings: EditorSettings;
  onChange: (nextValue: string) => void;
  onSave?: () => void;
  onCursorChange?: (cursor: EditorCursor) => void;
  onLineRangeChange?: (range: LineRange | null) => void;
  onSettingsChange?: (next: EditorSettings) => void;
  onMountHandle?: (handle: EditorHandle) => void;
}

export type EditorViewMode = "read" | "edit" | "preview" | "split";

export interface EditorTabBuffer {
  key: string;
  path: string;
  worktree: string;
  kind: FileKind;
  language: string | null;
  mimeType: string;
  isImage: boolean;
  isBinary: boolean;
  truncated: boolean;
  editable: boolean;
  content: string;
  savedContent: string;
  etag: string | null;
  modifiedAt: number;
  totalBytes: number;
  lineCount: number;
  saving: boolean;
  conflictEtag: string | null;
  diskChanged?: boolean;
  error: string | null;
  viewMode: EditorViewMode;
}
