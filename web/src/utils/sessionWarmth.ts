import type { SessionWarmthInfo } from "../types";

export interface WarmthPillView {
  label: string;
  tone: "warm" | "cold" | "muted";
  title: string;
}

function formatShortTokens(tokens: number): string {
  if (tokens >= 1000) {
    return `${Math.round(tokens / 1000)}k`;
  }
  return `${tokens}`;
}

export function formatWarmthPill(
  info: SessionWarmthInfo,
  nowMs: number
): WarmthPillView {
  const tokLabel =
    info.last_input_tokens > 0
      ? ` (~${formatShortTokens(info.last_input_tokens)})`
      : "";

  if (info.cache_status === "warm" && info.cache_expires_at_ms != null) {
    const remSec = Math.max(
      0,
      Math.floor((info.cache_expires_at_ms - nowMs) / 1000)
    );
    const remText =
      remSec >= 60 ? `${Math.ceil(remSec / 60)}m left` : `${remSec}s left`;
    return {
      label: `Cache warm · ${remText}${tokLabel}`,
      tone: "warm",
      title: `@${info.role} prompt cache is warm (${remText}, ${info.last_input_tokens.toLocaleString()} input tokens, turn ${info.turn_count})`,
    };
  }

  if (info.cache_status === "cold") {
    const actionNote = info.will_auto_rotate
      ? " (auto-rotate ready)"
      : " (click to switch to fresh)";
    return {
      label: `Cache cold${tokLabel}${actionNote}`,
      tone: "cold",
      title: `@${info.role} prompt cache expired (~${info.last_input_tokens.toLocaleString()} input tokens). Click to switch mode to fresh.`,
    };
  }

  return {
    label: `Session active${tokLabel}`,
    tone: "muted",
    title: `@${info.role} live session (turn ${info.turn_count})`,
  };
}
