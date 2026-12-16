import assert from "node:assert/strict";
import test from "node:test";
import { formatWarmthPill } from "../src/utils/sessionWarmth.ts";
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
