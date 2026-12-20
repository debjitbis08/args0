import type { SessionMode } from "../types";

export interface ComposerOptionsState {
  mode: "auto" | SessionMode;
  route: string;
  node: string;
  hasModels: boolean;
  hasNodes: boolean;
}

export function formatComposerRouteLabel(route: string): string {
  if (!route || route === "auto") return "Auto";
  if (route === "tier:light") return "Light";
  if (route === "tier:standard") return "Standard";
  if (route === "tier:heavy") return "Heavy";
  if (route.startsWith("binding:")) {
    const id = route.slice("binding:".length).trim();
    return id || "Auto";
  }
  return route;
}

export function countActiveComposerOverrides(
  state: ComposerOptionsState
): number {
  let count = 0;
  if (state.mode !== "auto") count += 1;
  if (state.hasModels && state.route !== "auto") count += 1;
  if (state.hasNodes && state.node !== "auto") count += 1;
  return count;
}

export function formatComposerOptionsSummary(
  state: ComposerOptionsState
): string {
  if (state.hasModels && state.route !== "auto") {
    return formatComposerRouteLabel(state.route);
  }
  if (state.mode !== "auto") {
    return state.mode === "fresh" ? "Fresh" : "Continue";
  }
  if (state.hasNodes && state.node !== "auto") {
    return state.node === "local" ? "Local" : state.node;
  }
  if (state.hasModels) {
    return "Auto";
  }
  return "";
}

export function formatComposerOptionsTooltip(
  state: ComposerOptionsState
): string {
  const parts: string[] = ["Composer options"];
  if (state.hasModels) {
    parts.push(`Model: ${formatComposerRouteLabel(state.route)}`);
  }
  const modeLabel = state.mode === "auto" ? "role default" : state.mode;
  parts.push(`Mode: ${modeLabel}`);
  if (state.hasNodes) {
    const nodeLabel = state.node === "auto" ? "role default" : state.node;
    parts.push(`Node: ${nodeLabel}`);
  }
  return parts.join(" · ");
}
