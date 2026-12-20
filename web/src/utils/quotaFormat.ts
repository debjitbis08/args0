import type { ProviderQuota, QuotaMeter } from "../types";

export type QuotaSeverity = "ok" | "warn" | "danger";
export type QuotaOverallSeverity = QuotaSeverity | "none";

const WINDOW_LABELS: Record<string, string> = {
  PT5H: "5-hour limit",
  P7D: "Weekly limit",
  P1D: "Daily limit",
  P1M: "Monthly limit",
  PT1M: "1-minute limit",
};

function humanizeId(id?: string | null): string {
  const raw = id?.trim();
  if (!raw) return "Usage";
  const words = raw.replace(/[_-]+/g, " ").trim();
  return words.charAt(0).toUpperCase() + words.slice(1);
}

export function formatWindowLabel(
  window?: string | null,
  label?: string | null,
  meterId?: string
): string {
  const explicit = label?.trim();
  if (explicit) return explicit;

  const w = window?.trim();
  if (w) {
    if (WINDOW_LABELS[w]) return WINDOW_LABELS[w];
    const hourMatch = /^PT(\d+)H$/i.exec(w);
    if (hourMatch) return `${hourMatch[1]}-hour limit`;
    const minMatch = /^PT(\d+)M$/i.exec(w);
    if (minMatch) return `${minMatch[1]}-minute limit`;
    const dayMatch = /^P(\d+)D$/i.exec(w);
    if (dayMatch) return `${dayMatch[1]}-day limit`;
    const weekMatch = /^P(\d+)W$/i.exec(w);
    if (weekMatch) return `${weekMatch[1]}-week limit`;
    const monthMatch = /^P(\d+)M$/i.exec(w);
    if (monthMatch) return `${monthMatch[1]}-month limit`;
  }

  return humanizeId(meterId);
}

export function formatPercent(pct: number): string {
  if (!Number.isFinite(pct)) return "0%";
  const rounded = Math.round(pct * 10) / 10;
  if (Object.is(rounded, -0)) return "0%";
  return Number.isInteger(rounded) ? `${rounded}%` : `${rounded.toFixed(1)}%`;
}

function formatNumberCompact(n: number): string {
  const rounded = Math.round(n * 100) / 100;
  if (Object.is(rounded, -0)) return "0";
  if (Number.isInteger(rounded)) return String(rounded);
  return rounded.toFixed(2).replace(/0$/, "");
}

function formatCurrency(amount: number, currency: string): string {
  const rounded = Math.round(amount * 100) / 100;
  const hasCents = !Number.isInteger(rounded);
  try {
    return new Intl.NumberFormat("en-US", {
      style: "currency",
      currency,
      minimumFractionDigits: hasCents ? 2 : 0,
      maximumFractionDigits: 2,
    }).format(rounded);
  } catch {
    return `${formatNumberCompact(rounded)} ${currency}`;
  }
}

export function formatMeterAmount(meter: QuotaMeter): string | null {
  const unit = meter.unit?.trim() || null;
  const isCurrency = unit !== null && /^[A-Z]{3}$/.test(unit);

  const fmtVal = (n: number): string => {
    if (isCurrency && unit) return formatCurrency(n, unit);
    if (unit) return `${formatNumberCompact(n)} ${unit}`;
    return formatNumberCompact(n);
  };

  if (
    typeof meter.used === "number" &&
    Number.isFinite(meter.used) &&
    typeof meter.limit === "number" &&
    Number.isFinite(meter.limit)
  ) {
    if (isCurrency && unit) {
      return `${formatCurrency(meter.used, unit)} / ${formatCurrency(meter.limit, unit)}`;
    }
    if (unit) {
      return `${formatNumberCompact(meter.used)} / ${formatNumberCompact(meter.limit)} ${unit}`;
    }
    return `${formatNumberCompact(meter.used)} / ${formatNumberCompact(meter.limit)}`;
  }

  if (typeof meter.used === "number" && Number.isFinite(meter.used)) {
    return `${fmtVal(meter.used)} used`;
  }

  if (typeof meter.remaining === "number" && Number.isFinite(meter.remaining)) {
    return fmtVal(meter.remaining);
  }

  return null;
}

export function formatResetCountdown(
  resetsAt?: string | null,
  nowMs = Date.now()
): string | null {
  const raw = resetsAt?.trim();
  if (!raw) return null;
  const targetMs = Date.parse(raw);
  if (Number.isNaN(targetMs)) return null;

  const diffMs = targetMs - nowMs;
  if (diffMs <= 60_000) return "soon";

  const totalMins = Math.floor(diffMs / 60_000);
  const days = Math.floor(totalMins / (60 * 24));
  const hours = Math.floor((totalMins % (60 * 24)) / 60);
  const mins = totalMins % 60;

  if (days > 0) {
    return hours > 0 ? `in ${days}d ${hours}h` : `in ${days}d`;
  }
  if (hours > 0) {
    return mins > 0 ? `in ${hours}h ${mins}m` : `in ${hours}h`;
  }
  return `in ${mins}m`;
}

export function formatRelativeAge(
  updatedAtMs?: number | null,
  nowMs = Date.now()
): string | null {
  if (updatedAtMs == null || !Number.isFinite(updatedAtMs)) return null;
  const diffSec = Math.max(0, Math.floor((nowMs - updatedAtMs) / 1000));
  if (diffSec < 45) return "just now";
  if (diffSec < 3600) return `${Math.max(1, Math.floor(diffSec / 60))}m ago`;
  if (diffSec < 86_400) return `${Math.floor(diffSec / 3600)}h ago`;
  return `${Math.floor(diffSec / 86_400)}d ago`;
}

export function meterSeverity(meter: QuotaMeter): QuotaSeverity {
  const status = meter.status?.trim().toLowerCase();
  if (status === "exceeded") return "danger";
  if (status === "warning") return "warn";
  if (status === "ok") return "ok";

  if (typeof meter.used_percent === "number" && Number.isFinite(meter.used_percent)) {
    if (meter.used_percent >= 95) return "danger";
    if (meter.used_percent >= 80) return "warn";
  }
  return "ok";
}

export function summarizeQuotaHealth(
  quotas: ProviderQuota[],
  nowMs = Date.now()
): {
  severity: QuotaOverallSeverity;
  anyLoading: boolean;
  latestUpdatedMs: number | null;
  avgUsedPercent: number | null;
  avgElapsedPercent: number | null;
} {
  let anyLoading = false;
  let latestUpdatedMs: number | null = null;
  let usedSum = 0;
  let usedCount = 0;
  let elapsedSum = 0;
  let elapsedCount = 0;
  let hasData = false;
  let hasWarn = false;
  let hasDanger = false;

  for (const agent of quotas) {
    if (agent.loading) anyLoading = true;
    if (
      typeof agent.updated_at_ms === "number" &&
      Number.isFinite(agent.updated_at_ms) &&
      (latestUpdatedMs === null || agent.updated_at_ms > latestUpdatedMs)
    ) {
      latestUpdatedMs = agent.updated_at_ms;
    }
    if (agent.fetched && agent.pools.length > 0) {
      hasData = true;
    }
    for (const pool of agent.pools) {
      const isExhausted = pool.state?.trim().toLowerCase() === "exhausted";
      if (isExhausted) {
        hasDanger = true;
      }
      let poolHasUsedPercent = false;
      for (const meter of pool.meters) {
        if (typeof meter.used_percent === "number" && Number.isFinite(meter.used_percent)) {
          poolHasUsedPercent = true;
          usedSum += Math.min(100, Math.max(0, meter.used_percent));
          usedCount += 1;
        }
        const elapsed = meterElapsedFraction(meter, nowMs);
        if (elapsed !== null) {
          elapsedSum += elapsed * 100;
          elapsedCount += 1;
        }
        const sev = meterSeverity(meter);
        if (sev === "danger") hasDanger = true;
        else if (sev === "warn") hasWarn = true;
      }
      if (isExhausted && !poolHasUsedPercent) {
        usedSum += 100;
        usedCount += 1;
      }
    }
  }

  const severity: QuotaOverallSeverity = hasDanger
    ? "danger"
    : hasWarn
    ? "warn"
    : hasData
    ? "ok"
    : "none";

  const avgUsedPercent = usedCount > 0 ? usedSum / usedCount : null;
  const avgElapsedPercent = elapsedCount > 0 ? elapsedSum / elapsedCount : null;

  return { severity, anyLoading, latestUpdatedMs, avgUsedPercent, avgElapsedPercent };
}

export function isSafeHttpUrl(url?: string | null): boolean {
  const raw = url?.trim();
  if (!raw) return false;
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

export function isQuotaStale(
  quotas: ProviderQuota[],
  nowMs: number,
  maxAgeMs = 60_000
): boolean {
  const available = quotas.filter((q) => q.available);
  if (available.length === 0) return false;
  return available.some(
    (q) =>
      !q.fetched ||
      q.updated_at_ms == null ||
      !Number.isFinite(q.updated_at_ms) ||
      nowMs - q.updated_at_ms >= maxAgeMs
  );
}

/**
 * Parse a simple ISO-8601 duration (PTnH, PTnM, PnD, PnW) into milliseconds.
 * Months (PnM) are handled separately by {@link windowStartMs} since their length varies.
 */
export function windowDurationMs(window?: string | null): number | null {
  const w = window?.trim().toUpperCase();
  if (!w) return null;
  let m = /^PT(\d+)H$/.exec(w);
  if (m) return Number(m[1]) * 3_600_000;
  m = /^PT(\d+)M$/.exec(w);
  if (m) return Number(m[1]) * 60_000;
  m = /^P(\d+)D$/.exec(w);
  if (m) return Number(m[1]) * 86_400_000;
  m = /^P(\d+)W$/.exec(w);
  if (m) return Number(m[1]) * 7 * 86_400_000;
  return null;
}

function windowStartMs(window: string | null | undefined, resetMs: number): number | null {
  const w = window?.trim().toUpperCase();
  const month = w ? /^P(\d+)M$/.exec(w) : null;
  if (month) {
    const d = new Date(resetMs);
    d.setUTCMonth(d.getUTCMonth() - Number(month[1]));
    return d.getTime();
  }
  const dur = windowDurationMs(w);
  return dur == null ? null : resetMs - dur;
}

/**
 * Fraction (0..1) of a meter's window that has elapsed, or null if unknown/expired.
 */
export function meterElapsedFraction(meter: QuotaMeter, nowMs = Date.now()): number | null {
  const resetMs = meter.resets_at ? Date.parse(meter.resets_at) : Number.NaN;
  if (Number.isNaN(resetMs) || resetMs <= nowMs) return null;
  const startMs = windowStartMs(meter.window, resetMs);
  if (startMs == null || startMs >= resetMs) return null;
  const windowMs = resetMs - startMs;
  return Math.min(1, Math.max(0, (nowMs - startMs) / windowMs));
}

export function formatDurationShort(ms: number): string {
  const totalMins = Math.max(0, Math.floor(ms / 60_000));
  const days = Math.floor(totalMins / 1440);
  const hours = Math.floor((totalMins % 1440) / 60);
  const mins = totalMins % 60;
  if (days > 0) return hours > 0 ? `${days}d ${hours}h` : `${days}d`;
  if (hours > 0) return mins > 0 ? `${hours}h ${mins}m` : `${hours}h`;
  return `${Math.max(1, mins)}m`;
}

export type PaceVerdict = "ok" | "tight" | "over";

export interface MeterPace {
  verdict: PaceVerdict;
  /** Linear projection of `used_percent` at reset time (may exceed 100). */
  projectedPercent: number;
  /** Fraction of the window elapsed, 0..1. */
  elapsedFraction: number;
  /** When `verdict === "over"`: ms from now until the meter hits 100% at the current rate. */
  exhaustInMs: number | null;
  /** When `verdict === "over"`: ms between projected exhaustion and the reset. */
  shortfallMs: number | null;
  /** Percent of the window consumed per day so far (only for windows >= 2 days). */
  ratePerDay: number | null;
  /** Percent per day you can afford for the rest of the window (only for windows >= 2 days). */
  budgetPerDay: number | null;
  shortLabel: string;
  detail: string;
}

/** Below this fraction of the window elapsed, the burn rate is too noisy to extrapolate. */
const MIN_ELAPSED_FRACTION = 0.05;
const TIGHT_THRESHOLD = 85;

/**
 * Project whether a meter will last until its reset at the current average burn rate.
 * Returns null when the window/reset is unknown, too little of the window has elapsed,
 * or the meter is already exhausted.
 */
export function computeMeterPace(meter: QuotaMeter, nowMs = Date.now()): MeterPace | null {
  const used = meter.used_percent;
  if (typeof used !== "number" || !Number.isFinite(used)) return null;
  if (used >= 100) return null;
  const resetMs = meter.resets_at ? Date.parse(meter.resets_at) : Number.NaN;
  if (Number.isNaN(resetMs) || resetMs <= nowMs) return null;
  const startMs = windowStartMs(meter.window, resetMs);
  if (startMs == null || startMs >= resetMs) return null;

  const windowMs = resetMs - startMs;
  const elapsedMs = Math.min(windowMs, Math.max(0, nowMs - startMs));
  const elapsedFraction = elapsedMs / windowMs;
  if (elapsedFraction < MIN_ELAPSED_FRACTION) return null;

  const usedPct = Math.max(0, used);
  const remainingMs = resetMs - nowMs;
  const projectedPercent = usedPct / elapsedFraction;
  const ratePerMs = usedPct / elapsedMs;

  const multiDay = windowMs >= 2 * 86_400_000;
  const ratePerDay = multiDay ? ratePerMs * 86_400_000 : null;
  const budgetPerDay = multiDay ? ((100 - usedPct) / remainingMs) * 86_400_000 : null;

  let verdict: PaceVerdict;
  let exhaustInMs: number | null = null;
  let shortfallMs: number | null = null;
  if (projectedPercent > 100) {
    verdict = "over";
    exhaustInMs = ratePerMs > 0 ? (100 - usedPct) / ratePerMs : null;
    shortfallMs = exhaustInMs != null ? Math.max(0, remainingMs - exhaustInMs) : null;
  } else if (projectedPercent >= TIGHT_THRESHOLD) {
    verdict = "tight";
  } else {
    verdict = "ok";
  }

  const proj = formatPercent(Math.round(projectedPercent));
  let shortLabel: string;
  if (verdict === "over" && exhaustInMs != null) {
    shortLabel = `Slow down · runs out in ${formatDurationShort(exhaustInMs)}`;
    if (shortfallMs != null && shortfallMs >= 60_000) {
      shortLabel += ` (${formatDurationShort(shortfallMs)} early)`;
    }
  } else if (verdict === "tight") {
    shortLabel = `Tight · ~${proj} by reset`;
  } else {
    shortLabel = `On pace · ~${proj} by reset`;
  }
  if (verdict !== "ok" && budgetPerDay != null) {
    shortLabel += ` · ≤${formatPercent(Math.round(budgetPerDay * 10) / 10)}/day`;
  }

  const parts = [
    `${formatPercent(usedPct)} used in ${formatDurationShort(elapsedMs)} (${formatPercent(
      Math.round(elapsedFraction * 100)
    )} of window).`,
    `At this average rate you'd reach ~${proj} by reset.`,
  ];
  if (ratePerDay != null && budgetPerDay != null) {
    parts.push(
      `Current pace ${formatPercent(Math.round(ratePerDay * 10) / 10)}/day; ` +
        `budget to last ${formatPercent(Math.round(budgetPerDay * 10) / 10)}/day ` +
        `for the remaining ${formatDurationShort(remainingMs)}.`
    );
  }
  parts.push("Linear projection of average usage since the window started.");

  return {
    verdict,
    projectedPercent,
    elapsedFraction,
    exhaustInMs,
    shortfallMs,
    ratePerDay,
    budgetPerDay,
    shortLabel,
    detail: parts.join(" "),
  };
}

export interface PaceRiskItem {
  provider: string;
  agentName: string;
  meterLabel: string;
  verdict: PaceVerdict;
  /** Already at/over 100% (no projection possible). */
  exhausted: boolean;
  pace: MeterPace | null;
  text: string;
}

export interface OverallPace {
  verdict: PaceVerdict;
  headline: string;
  /** Meters that are tight or over, worst first. */
  atRisk: PaceRiskItem[];
  /** Number of long-window meters that had enough data to forecast. */
  forecastCount: number;
}

/** Only windows at least this long feed the overall forecast; 5-hour limits reset too fast to matter. */
const OVERALL_MIN_WINDOW_MS = 86_400_000;

function meterWindowMs(meter: QuotaMeter): number | null {
  const resetMs = meter.resets_at ? Date.parse(meter.resets_at) : Number.NaN;
  if (Number.isNaN(resetMs)) return windowDurationMs(meter.window);
  const start = windowStartMs(meter.window, resetMs);
  return start == null ? null : resetMs - start;
}

const VERDICT_RANK: Record<PaceVerdict, number> = { ok: 0, tight: 1, over: 2 };

/**
 * Combine every agent's daily-or-longer quota meters into one forecast:
 * will current usage last until each limit resets?
 */
export function summarizeOverallPace(
  quotas: ProviderQuota[],
  nowMs = Date.now()
): OverallPace | null {
  const atRisk: PaceRiskItem[] = [];
  let forecastCount = 0;

  for (const agent of quotas) {
    if (!agent.available || agent.error || !agent.fetched) continue;
    for (const pool of agent.pools) {
      for (const meter of pool.meters) {
        const winMs = meterWindowMs(meter);
        if (winMs == null || winMs < OVERALL_MIN_WINDOW_MS) continue;
        const label = formatWindowLabel(meter.window, meter.label, meter.meter_id);
        const meterLabel =
          agent.pools.length > 1 && pool.label ? `${pool.label} ${label.toLowerCase()}` : label;

        const resetMs = meter.resets_at ? Date.parse(meter.resets_at) : Number.NaN;
        const used = meter.used_percent;
        if (
          typeof used === "number" &&
          used >= 100 &&
          !Number.isNaN(resetMs) &&
          resetMs > nowMs
        ) {
          forecastCount++;
          atRisk.push({
            provider: agent.provider,
            agentName: agent.display_name,
            meterLabel,
            verdict: "over",
            exhausted: true,
            pace: null,
            text: `limit reached, resets in ${formatDurationShort(resetMs - nowMs)}`,
          });
          continue;
        }

        const pace = computeMeterPace(meter, nowMs);
        if (!pace) continue;
        forecastCount++;
        if (pace.verdict === "ok") continue;

        const budget =
          pace.budgetPerDay != null
            ? ` · keep under ${formatPercent(Math.round(pace.budgetPerDay * 10) / 10)}/day`
            : "";
        const text =
          pace.verdict === "over" && pace.exhaustInMs != null
            ? `runs out in ${formatDurationShort(pace.exhaustInMs)}` +
              (pace.shortfallMs != null && pace.shortfallMs >= 60_000
                ? ` (${formatDurationShort(pace.shortfallMs)} before reset)`
                : "") +
              budget
            : `~${formatPercent(Math.round(pace.projectedPercent))} by reset${budget}`;
        atRisk.push({
          provider: agent.provider,
          agentName: agent.display_name,
          meterLabel,
          verdict: pace.verdict,
          exhausted: false,
          pace,
          text,
        });
      }
    }
  }

  if (forecastCount === 0) return null;

  atRisk.sort((a, b) => {
    const r = VERDICT_RANK[b.verdict] - VERDICT_RANK[a.verdict];
    if (r !== 0) return r;
    // Sooner exhaustion / higher projection first.
    const ax = a.exhausted ? -1 : a.pace?.exhaustInMs ?? Infinity;
    const bx = b.exhausted ? -1 : b.pace?.exhaustInMs ?? Infinity;
    if (ax !== bx) return ax - bx;
    return (b.pace?.projectedPercent ?? 0) - (a.pace?.projectedPercent ?? 0);
  });

  const verdict: PaceVerdict = atRisk[0]?.verdict ?? "ok";
  const overCount = atRisk.filter((i) => i.verdict === "over").length;
  let headline: string;
  if (verdict === "ok") {
    headline = "On pace — all limits should last until they reset";
  } else if (verdict === "tight") {
    headline = "Tight — you'll make it, but with little to spare";
  } else {
    headline =
      overCount === 1
        ? "Slow down — 1 limit will run out before it resets"
        : `Slow down — ${overCount} limits will run out before they reset`;
  }

  return { verdict, headline, atRisk, forecastCount };
}
