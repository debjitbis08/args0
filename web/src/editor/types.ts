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
  refreshLayout?(): void;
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

export interface PersistedFilesTab {
  path: string;
  worktree: string;
  viewMode: EditorViewMode;
}

export interface PersistedFilesState {
  activeWorktree: string;
  expandedDirsByWorktree: Record<string, string[]>;
  includeIgnored: boolean;
  tabs: PersistedFilesTab[];
  activeTabKey: string | null;
}

export function filesStateStorageKey(projectKey: string): string {
  return `args0.files.state:${projectKey || "default"}`;
}

function isValidEditorViewMode(val: unknown): val is EditorViewMode {
  return val === "read" || val === "edit" || val === "preview" || val === "split";
}

export function loadFilesWorkspaceState(
  projectKey: string
): PersistedFilesState | null {
  try {
    if (typeof localStorage === "undefined") return null;
    const raw = localStorage.getItem(filesStateStorageKey(projectKey));
    if (!raw) return null;
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return null;
    }
    const obj = parsed as Record<string, unknown>;
    const activeWorktree =
      typeof obj.activeWorktree === "string" ? obj.activeWorktree : "";
    const includeIgnored =
      typeof obj.includeIgnored === "boolean" ? obj.includeIgnored : false;

    const expandedDirsByWorktree: Record<string, string[]> = {};
    if (
      obj.expandedDirsByWorktree &&
      typeof obj.expandedDirsByWorktree === "object" &&
      !Array.isArray(obj.expandedDirsByWorktree)
    ) {
      for (const [wt, dirs] of Object.entries(
        obj.expandedDirsByWorktree as Record<string, unknown>
      )) {
        if (!Array.isArray(dirs)) continue;
        const cleanDirs: string[] = [];
        for (const d of dirs) {
          if (typeof d === "string" && d.length > 0 && !cleanDirs.includes(d)) {
            cleanDirs.push(d);
          }
        }
        expandedDirsByWorktree[wt] = cleanDirs;
      }
    }

    const tabs: PersistedFilesTab[] = [];
    const tabKeys = new Set<string>();
    if (Array.isArray(obj.tabs)) {
      for (const item of obj.tabs) {
        if (!item || typeof item !== "object" || Array.isArray(item)) continue;
        const rec = item as Record<string, unknown>;
        if (typeof rec.path !== "string" || !rec.path) continue;
        const worktree = typeof rec.worktree === "string" ? rec.worktree : "";
        const key = `${worktree}::${rec.path}`;
        if (tabKeys.has(key)) continue;
        tabKeys.add(key);
        const viewMode: EditorViewMode = isValidEditorViewMode(rec.viewMode)
          ? rec.viewMode
          : "read";
        tabs.push({ path: rec.path, worktree, viewMode });
        if (tabs.length >= 20) break;
      }
    }

    const activeTabKey =
      typeof obj.activeTabKey === "string" && tabKeys.has(obj.activeTabKey)
        ? obj.activeTabKey
        : null;

    return {
      activeWorktree,
      expandedDirsByWorktree,
      includeIgnored,
      tabs,
      activeTabKey,
    };
  } catch {
    return null;
  }
}

export function saveFilesWorkspaceState(
  projectKey: string,
  state: PersistedFilesState
): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(
      filesStateStorageKey(projectKey),
      JSON.stringify(state)
    );
  } catch {
    // ignore storage quota errors
  }
}
