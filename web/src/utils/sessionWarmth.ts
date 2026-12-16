import type { ColdResume, SessionWarmthInfo } from "../types";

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

/**
 * Cache-warmth pill shown while a tool call is in progress. The cache is warm until the
 * last usage event plus the provider cache lifetime; after that the agent's next request
 * re-sends the whole context.
 */
export function formatToolCachePill(
  run: {
    last_usage_at_ms?: number | null;
    cache_ttl_ms?: number;
    usage?: { input_tokens: number } | null;
  },
  nowMs: number
): WarmthPillView | null {
  const ttl = run.cache_ttl_ms ?? 0;
  const last = run.last_usage_at_ms ?? 0;
  if (ttl <= 0 || last <= 0) return null;

  const expiresAt = last + ttl;
  if (nowMs < expiresAt) {
    const remSec = Math.max(0, Math.floor((expiresAt - nowMs) / 1000));
    const remText =
      remSec >= 60 ? `${Math.ceil(remSec / 60)}m left` : `${remSec}s left`;
    return {
      label: `cache warm · ${remText}`,
      tone: "warm",
      title: `Prompt cache is warm for ${remText}; a tool call that finishes later resumes cold`,
    };
  }
  const tokens = run.usage?.input_tokens ?? 0;
  const prefill = tokens > 0 ? `~${formatShortTokens(tokens)} prefill` : "full prefill";
  return {
    label: `cache cold · ${prefill} on resume`,
    tone: "cold",
    title: `Prompt cache expired while this tool call ran; the next request re-sends ${
      tokens > 0 ? `~${tokens.toLocaleString()} input tokens` : "the whole context"
    }`,
  };
}

/** Muted badge for completed runs that resumed from tool calls past the cache lifetime. */
export function formatColdResumeBadge(
  resumes: ColdResume[] | null | undefined
): WarmthPillView | null {
  if (!resumes || resumes.length === 0) return null;
  const tokens = resumes.reduce((n, c) => n + (c.est_prefill_tokens || 0), 0);
  const count = `${resumes.length} cold resume${resumes.length === 1 ? "" : "s"}`;
  return {
    label: tokens > 0 ? `${count} · ~${formatShortTokens(tokens)} prefill` : count,
    tone: "muted",
    title: resumes
      .map((c) => `${c.title}: ${Math.round(c.duration_ms / 1000)}s`)
      .join("\n"),
  };
}
