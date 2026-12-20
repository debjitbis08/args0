import { test } from "node:test";
import assert from "node:assert/strict";
import {
  formatMeterAmount,
  formatPercent,
  formatRelativeAge,
  formatResetCountdown,
  formatWindowLabel,
  isQuotaStale,
  isSafeHttpUrl,
  meterSeverity,
  summarizeQuotaHealth,
} from "../src/utils/quotaFormat.ts";
import type { ProviderQuota } from "../src/types.ts";

test("formatWindowLabel prefers explicit label, maps ISO windows, and humanizes meterId", () => {
  assert.equal(formatWindowLabel("PT5H", "Custom 5h", "five_hour"), "Custom 5h");
  assert.equal(formatWindowLabel("PT5H", null, "primary"), "5-hour limit");
  assert.equal(formatWindowLabel("P7D", undefined, "secondary"), "Weekly limit");
  assert.equal(formatWindowLabel("P1D", null, "daily"), "Daily limit");
  assert.equal(formatWindowLabel("P1M", null, "monthly"), "Monthly limit");
  assert.equal(formatWindowLabel("PT2H", null, "custom"), "2-hour limit");
  assert.equal(formatWindowLabel(null, null, "monthly_cap"), "Monthly cap");
});

test("formatPercent and formatMeterAmount handle percentages, USD currency, and Codex credits", () => {
  assert.equal(formatPercent(64.0), "64%");
  assert.equal(formatPercent(16.4), "16.4%");
  assert.equal(formatPercent(100), "100%");
  assert.equal(formatPercent(Number.NaN), "0%");

  assert.equal(
    formatMeterAmount({
      meter_id: "monthly_cap",
      used_percent: 16,
      used: 16.04,
      limit: 100,
      unit: "USD",
    }),
    "$16.04 / $100"
  );
  assert.equal(
    formatMeterAmount({
      meter_id: "balance",
      remaining: 575.40987,
      unit: "credits",
    }),
    "575.41 credits"
  );
  assert.equal(
    formatMeterAmount({
      meter_id: "overage",
      used: 12,
      unit: "requests",
    }),
    "12 requests used"
  );
  assert.equal(formatMeterAmount({ meter_id: "five_hour", used_percent: 64 }), null);
});

test("formatResetCountdown and formatRelativeAge handle boundaries and invalid inputs", () => {
  const now = Date.parse("2026-12-14T17:00:00.000Z");
  assert.equal(formatResetCountdown("2026-12-20T04:37:02Z", now), "in 5d 11h");
  assert.equal(formatResetCountdown("2026-12-14T19:14:00Z", now), "in 2h 14m");
  assert.equal(formatResetCountdown("2026-12-14T17:03:20Z", now), "in 3m");
  assert.equal(formatResetCountdown("2026-12-14T17:00:45Z", now), "soon");
  assert.equal(formatResetCountdown("2026-12-14T16:50:00Z", now), "soon");
  assert.equal(formatResetCountdown("not-a-date", now), null);
  assert.equal(formatResetCountdown(null, now), null);

  assert.equal(formatRelativeAge(now - 15_000, now), "just now");
  assert.equal(formatRelativeAge(now - 180_000, now), "3m ago");
  assert.equal(formatRelativeAge(now - 7_200_000, now), "2h ago");
  assert.equal(formatRelativeAge(null, now), null);
});

test("meterSeverity and summarizeQuotaHealth reflect exhausted Claude Pro, Antigravity, and Codex", () => {
  const quotas: ProviderQuota[] = [
    {
      provider: "agy",
      display_name: "Antigravity",
      available: true,
      supported: true,
      source: "cli",
      loading: false,
      fetched: true,
      updated_at_ms: 1000,
      pools: [
        {
          pool_id: "gemini_models",
          label: "Gemini Models",
          state: "available",
          meters: [
            { meter_id: "gemini-5h", used_percent: 23.6, window: "PT5H", status: "ok" },
            { meter_id: "gemini-weekly", used_percent: 37.4, window: "P7D", status: "ok" },
          ],
        },
      ],
    },
    {
      provider: "claude-code",
      display_name: "Claude Code",
      available: true,
      supported: true,
      source: "acp",
      loading: false,
      fetched: true,
      updated_at_ms: 3000,
      pools: [
        {
          pool_id: "plan",
          label: "Plan usage",
          state: "exhausted",
          meters: [
            { meter_id: "five_hour", used_percent: 100, window: "PT5H", status: "exceeded" },
            { meter_id: "seven_day", used_percent: 16.4, window: "P7D" },
          ],
        },
        {
          pool_id: "extra_usage",
          label: "Extra usage",
          state: "available",
          meters: [
            { meter_id: "monthly_cap", used_percent: 16, used: 16.04, limit: 100, unit: "USD" },
          ],
        },
      ],
    },
    {
      provider: "codex",
      display_name: "Codex",
      available: true,
      supported: true,
      source: "acp",
      loading: true,
      fetched: true,
      updated_at_ms: 2000,
      pools: [
        {
          pool_id: "codex",
          state: "available",
          meters: [
            { meter_id: "primary", used_percent: 82, window: "PT5H" },
            { meter_id: "secondary", used_percent: 29, window: "P7D" },
          ],
        },
        {
          pool_id: "credits",
          label: "Credits",
          state: "available",
          meters: [{ meter_id: "balance", remaining: 575.40987, unit: "credits" }],
        },
      ],
    },
  ];

  assert.equal(meterSeverity({ meter_id: "primary", used_percent: 82 }), "warn");
  assert.equal(meterSeverity({ meter_id: "primary", used_percent: 96 }), "danger");
  assert.equal(meterSeverity({ meter_id: "five_hour", used_percent: 100, status: "exceeded" }), "danger");
  assert.equal(meterSeverity({ meter_id: "five_hour", used_percent: 50, status: "warning" }), "warn");

  const summary = summarizeQuotaHealth(quotas);
  assert.equal(summary.severity, "danger");
  assert.equal(summary.anyLoading, true);
  assert.equal(summary.latestUpdatedMs, 3000);
  assert.equal(typeof summary.avgUsedPercent, "number");

  const healthyOnly = summarizeQuotaHealth([quotas[0]]);
  assert.equal(healthyOnly.severity, "ok");
  assert.equal(healthyOnly.anyLoading, false);
  assert.equal(typeof healthyOnly.avgUsedPercent, "number");

  const emptySummary = summarizeQuotaHealth([]);
  assert.equal(emptySummary.severity, "none");
  assert.equal(emptySummary.avgUsedPercent, null);
  assert.equal(emptySummary.avgElapsedPercent, null);

  const avgSummary = summarizeQuotaHealth(
    [
      {
        provider: "claude",
        display_name: "Claude",
        available: true,
        supported: true,
        source: "cli",
        loading: false,
        fetched: true,
        updated_at_ms: 1000,
        pools: [
          {
            pool_id: "default",
            state: "available",
            meters: [
              {
                meter_id: "five_hour",
                window: "PT5H",
                used_percent: 60,
                resets_at: new Date(Date.parse("2026-01-01T05:00:00Z")).toISOString(),
              },
              {
                meter_id: "daily",
                window: "P1D",
                used_percent: 20,
                resets_at: new Date(Date.parse("2026-01-01T14:30:00Z")).toISOString(),
              },
            ],
          },
        ],
      },
    ],
    Date.parse("2026-01-01T02:30:00Z")
  );
  assert.equal(avgSummary.avgUsedPercent, 40);
  assert.equal(avgSummary.avgElapsedPercent, 50);
});

test("isSafeHttpUrl and isQuotaStale validate URL schemes and freshness", () => {
  assert.equal(isSafeHttpUrl("https://claude.ai/settings/usage"), true);
  assert.equal(isSafeHttpUrl("http://localhost:8080/usage"), true);
  assert.equal(isSafeHttpUrl("javascript:alert(1)"), false);
  assert.equal(isSafeHttpUrl("data:text/html,hi"), false);
  assert.equal(isSafeHttpUrl(""), false);
  assert.equal(isSafeHttpUrl(null), false);

  const now = 100_000;
  const fresh: ProviderQuota[] = [
    {
      provider: "codex",
      display_name: "Codex",
      available: true,
      supported: true,
      source: "acp",
      loading: false,
      fetched: true,
      updated_at_ms: 80_000,
      pools: [],
    },
    {
      provider: "claude-code",
      display_name: "Claude Code",
      available: false,
      supported: false,
      source: "none",
      loading: false,
      fetched: false,
      updated_at_ms: null,
      pools: [],
    },
  ];
  assert.equal(isQuotaStale(fresh, now, 60_000), false);
  assert.equal(isQuotaStale(fresh, now, 15_000), true);
  assert.equal(
    isQuotaStale(
      [{ ...fresh[0], fetched: false, updated_at_ms: null }],
      now,
      60_000
    ),
    true
  );
});
