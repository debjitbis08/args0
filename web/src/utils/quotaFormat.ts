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

export function summarizeQuotaHealth(quotas: ProviderQuota[]): {
  severity: QuotaOverallSeverity;
  anyLoading: boolean;
  latestUpdatedMs: number | null;
} {
  let anyLoading = false;
  let latestUpdatedMs: number | null = null;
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
      if (pool.state?.trim().toLowerCase() === "exhausted") {
        hasDanger = true;
      }
      for (const meter of pool.meters) {
        const sev = meterSeverity(meter);
        if (sev === "danger") hasDanger = true;
        else if (sev === "warn") hasWarn = true;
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

  return { severity, anyLoading, latestUpdatedMs };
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
