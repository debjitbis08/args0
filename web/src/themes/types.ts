export type ThemeMode = "dark" | "light";
export type UiStyle = "flat" | "tactile";

export interface ThemePalette {
  bg: string;
  surface: string;
  surfaceAlt: string;
  border: string;
  text: string;
  muted: string;
  accent: string;
  onAccent: string;
  ok: string;
  warn: string;
  danger: string;
  purple: string;
  // Syntax highlighting tokens
  synKeyword: string;
  synVariable: string;
  synFunction: string;
  synString: string;
  synNumber: string;
  synType: string;
  synOperator: string;
  synBracket: string;
  synComment: string;
  // Optional editor chrome overrides
  selection?: string;
  cursor?: string;
  activeLine?: string;
}

export interface ThemeDefinition {
  id: string;
  name: string;
  family: string;
  mode: ThemeMode;
  description: string;
  palette: ThemePalette;
}
