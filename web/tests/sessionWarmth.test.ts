import assert from "node:assert/strict";
import test from "node:test";
import {
  formatColdResumeBadge,
  formatToolCachePill,
  formatWarmthPill,
} from "../src/utils/sessionWarmth.ts";
import type { SessionWarmthInfo } from "../src/types.ts";

test("formatWarmthPill formats warm, cold auto-rotate, cold manual, and unknown states", () => {
  const now = 1_000_000;
  const base: SessionWarmthInfo = {
    role: "Coder",
    provider: "claude-code",
    cache_status: "warm",
    cache_expires_at_ms: now + 180_000,
    last_input_tokens: 48_200,
    turn_count: 3,
    will_auto_rotate: false,
    current_thinking_level: "medium",
  };

  const warm = formatWarmthPill(base, now);
  assert.equal(warm.tone, "warm");
  assert.equal(warm.label, "Cache warm · 3m left (~48k)");

  const coldAuto = formatWarmthPill(
    {
      ...base,
      cache_status: "cold",
      cache_expires_at_ms: now - 30_000,
      last_input_tokens: 140_000,
      will_auto_rotate: true,
    },
    now
  );
  assert.equal(coldAuto.tone, "cold");
  assert.equal(coldAuto.label, "Cache cold (~140k) (auto-rotate ready)");

  const coldManual = formatWarmthPill(
    {
      ...base,
      cache_status: "cold",
      last_input_tokens: 20_000,
      will_auto_rotate: false,
    },
    now
  );
  assert.equal(coldManual.tone, "cold");
  assert.equal(coldManual.label, "Cache cold (~20k) (click to switch to fresh)");

  const unknown = formatWarmthPill(
    {
      ...base,
      cache_status: "unknown",
      cache_expires_at_ms: null,
      last_input_tokens: 0,
    },
    now
  );
  assert.equal(unknown.tone, "muted");
  assert.equal(unknown.label, "Session active");
});

test("formatToolCachePill switches from warm to cold at last usage + ttl", () => {
  const run = {
    last_usage_at_ms: 1_000_000,
    cache_ttl_ms: 300_000,
    usage: { input_tokens: 48_200 },
  };
  const warm = formatToolCachePill(run, 1_000_000 + 120_000)!;
  assert.equal(warm.tone, "warm");
  assert.equal(warm.label, "cache warm · 3m left");

  const secs = formatToolCachePill(run, 1_000_000 + 270_000)!;
  assert.equal(secs.label, "cache warm · 30s left");

  const cold = formatToolCachePill(run, 1_000_000 + 300_000)!;
  assert.equal(cold.tone, "cold");
  assert.equal(cold.label, "cache cold · ~48k prefill on resume");

  assert.equal(
    formatToolCachePill({ ...run, usage: null }, 2_000_000)!.label,
    "cache cold · full prefill on resume"
  );
  assert.equal(formatToolCachePill({ cache_ttl_ms: 300_000 }, 5), null);
  assert.equal(formatToolCachePill({ last_usage_at_ms: 5 }, 10), null);
});

test("formatColdResumeBadge summarises cold resumes", () => {
  assert.equal(formatColdResumeBadge([]), null);
  assert.equal(formatColdResumeBadge(undefined), null);
  const badge = formatColdResumeBadge([
    { tool_call_id: "a", title: "pytest", duration_ms: 600_000, est_prefill_tokens: 40_000 },
    { tool_call_id: "b", title: "build", duration_ms: 400_000, est_prefill_tokens: 60_000 },
  ])!;
  assert.equal(badge.tone, "muted");
  assert.equal(badge.label, "2 cold resumes · ~100k prefill");
});
