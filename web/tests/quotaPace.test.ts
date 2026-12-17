import { test } from "node:test";
import assert from "node:assert/strict";
import {
  computeMeterPace,
  summarizeOverallPace,
  windowDurationMs,
} from "../src/utils/quotaFormat.ts";
import type { ProviderQuota, QuotaMeter } from "../src/types.ts";

const DAY = 86_400_000;
const NOW = Date.parse("2026-12-17T12:00:00Z");

function weekly(usedPct: number, daysElapsed: number): QuotaMeter {
  const reset = NOW + (7 - daysElapsed) * DAY;
  return {
    meter_id: "weekly",
    used_percent: usedPct,
    window: "P7D",
    resets_at: new Date(reset).toISOString(),
  };
}

test("windowDurationMs parses hour/day/week windows", () => {
  assert.equal(windowDurationMs("PT5H"), 5 * 3_600_000);
  assert.equal(windowDurationMs("P7D"), 7 * DAY);
  assert.equal(windowDurationMs("P2W"), 14 * DAY);
  assert.equal(windowDurationMs("P1M"), null);
  assert.equal(windowDurationMs(null), null);
});

test("on pace when usage tracks below elapsed time", () => {
  const p = computeMeterPace(weekly(30, 3.5), NOW)!;
  assert.equal(p.verdict, "ok");
  assert.ok(Math.abs(p.projectedPercent - 60) < 0.01);
  assert.ok(Math.abs(p.elapsedFraction - 0.5) < 1e-9);
  assert.match(p.shortLabel, /^On pace · ~60% by reset$/);
});

test("tight when projection lands between 85% and 100%", () => {
  const p = computeMeterPace(weekly(45, 3.5), NOW)!;
  assert.equal(p.verdict, "tight");
  assert.match(p.shortLabel, /^Tight · ~90% by reset · ≤15\.7%\/day$/);
});

test("over pace reports time to exhaustion and daily budget", () => {
  // 60% used after 3 days → 20%/day → 40% left lasts 2 days, reset in 4 days.
  const p = computeMeterPace(weekly(60, 3), NOW)!;
  assert.equal(p.verdict, "over");
  assert.ok(Math.abs(p.ratePerDay! - 20) < 1e-9);
  assert.ok(Math.abs(p.budgetPerDay! - 10) < 1e-9);
  assert.equal(p.exhaustInMs, 2 * DAY);
  assert.equal(p.shortfallMs, 2 * DAY);
  assert.equal(p.shortLabel, "Slow down · runs out in 2d (2d early) · ≤10%/day");
});

test("returns null when too early, exhausted, or window unknown", () => {
  assert.equal(computeMeterPace(weekly(5, 0.2), NOW), null);
  assert.equal(computeMeterPace(weekly(100, 3), NOW), null);
  assert.equal(computeMeterPace({ ...weekly(30, 3), window: null }, NOW), null);
  assert.equal(computeMeterPace({ ...weekly(30, 3), resets_at: null }, NOW), null);
});

test("5-hour windows project without per-day budget", () => {
  const meter: QuotaMeter = {
    meter_id: "five_hour",
    used_percent: 80,
    window: "PT5H",
    resets_at: new Date(NOW + 2.5 * 3_600_000).toISOString(),
  };
  const p = computeMeterPace(meter, NOW)!;
  assert.equal(p.verdict, "over");
  assert.equal(p.budgetPerDay, null);
  assert.equal(p.shortLabel, "Slow down · runs out in 37m (1h 52m early)");
});

test("monthly windows use calendar month length", () => {
  const meter: QuotaMeter = {
    meter_id: "monthly",
    used_percent: 50,
    window: "P1M",
    resets_at: "2027-01-01T00:00:00Z",
  };
  // Dec has 31 days; NOW is Dec 17 12:00 → 16.5/31 elapsed.
  const p = computeMeterPace(meter, NOW)!;
  assert.ok(Math.abs(p.elapsedFraction - 16.5 / 31) < 1e-9);
  assert.equal(p.verdict, "tight");
});

function agent(provider: string, meters: QuotaMeter[]): ProviderQuota {
  return {
    provider,
    display_name: provider,
    available: true,
    supported: true,
    source: "acp",
    loading: false,
    fetched: true,
    pools: [{ pool_id: "default", meters }],
  };
}

test("overall pace is ok when every long window is on pace and ignores 5h windows", () => {
  const fiveHourOver: QuotaMeter = {
    meter_id: "five_hour",
    used_percent: 90,
    window: "PT5H",
    resets_at: new Date(NOW + 3_600_000).toISOString(),
  };
  const o = summarizeOverallPace(
    [agent("claude", [fiveHourOver, weekly(30, 3.5)]), agent("codex", [weekly(10, 2)])],
    NOW
  )!;
  assert.equal(o.verdict, "ok");
  assert.equal(o.forecastCount, 2);
  assert.equal(o.atRisk.length, 0);
  assert.match(o.headline, /^On pace/);
});

test("overall pace surfaces the worst limits first", () => {
  const o = summarizeOverallPace(
    [
      agent("claude", [weekly(45, 3.5)]),
      agent("codex", [weekly(60, 3)]),
      agent("gemini", [weekly(10, 3)]),
    ],
    NOW
  )!;
  assert.equal(o.verdict, "over");
  assert.equal(o.headline, "Slow down — 1 limit will run out before it resets");
  assert.deepEqual(
    o.atRisk.map((i) => [i.provider, i.verdict]),
    [["codex", "over"], ["claude", "tight"]]
  );
  assert.equal(o.atRisk[0].text, "runs out in 2d (2d before reset) · keep under 10%/day");
});

test("overall pace counts exhausted limits and skips unavailable or errored agents", () => {
  const errored = { ...agent("broken", [weekly(99, 1)]), error: "boom" };
  const o = summarizeOverallPace([agent("claude", [weekly(100, 5)]), errored], NOW)!;
  assert.equal(o.verdict, "over");
  assert.equal(o.atRisk.length, 1);
  assert.equal(o.atRisk[0].text, "limit reached, resets in 2d");
  assert.equal(summarizeOverallPace([errored], NOW), null);
});
