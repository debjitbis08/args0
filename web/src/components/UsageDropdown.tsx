import { Progress } from "@ark-ui/solid/progress";
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
} from "solid-js";
import type { ProviderQuota, QuotaMeter, QuotaPool } from "../types";
import {
  computeMeterPace,
  formatMeterAmount,
  formatPercent,
  formatRelativeAge,
  formatResetCountdown,
  formatWindowLabel,
  isQuotaStale,
  isSafeHttpUrl,
  meterSeverity,
  summarizeOverallPace,
  summarizeQuotaHealth,
} from "../utils/quotaFormat";

export interface UsageDropdownProps {
  quotas: ProviderQuota[];
  onRefresh: (provider?: string) => Promise<void> | void;
  onOpenAgents: () => void;
}

function sourceTooltip(agent: ProviderQuota): string {
  if (!agent.available) return `${agent.display_name}: not installed`;
  if (agent.source === "acp") return `${agent.display_name}: via ACP quota/status`;
  if (agent.source === "cli") return `${agent.display_name}: via CLI usage`;
  return `${agent.display_name}: quota not reported`;
}

function notableStatusTag(
  agent: ProviderQuota
): { text: string; tone: "muted" | "danger" } | null {
  if (!agent.available) return { text: "Not installed", tone: "muted" };
  if (agent.error) return { text: "Error", tone: "danger" };
  if (agent.pools.some((p) => p.state === "exhausted")) {
    return { text: "Limit reached", tone: "danger" };
  }
  if (agent.loading) return { text: "Checking…", tone: "muted" };
  if (agent.fetched && !agent.supported) {
    return { text: "Unsupported", tone: "muted" };
  }
  return null;
}

function formatMeterReadout(meter: QuotaMeter): string {
  const amt = formatMeterAmount(meter);
  if (meter.used_percent != null) {
    const pct = formatPercent(meter.used_percent);
    return amt ? `${amt} (${pct})` : `${pct} used`;
  }
  return amt ?? "—";
}

function formatResetTooltip(resetsAt?: string | null): string | undefined {
  if (!resetsAt) return undefined;
  const ms = Date.parse(resetsAt);
  if (Number.isNaN(ms)) return undefined;
  return new Date(ms).toLocaleString();
}

function shouldShowPoolHeader(agent: ProviderQuota, pool: QuotaPool): boolean {
  return (
    agent.pools.length > 1 ||
    Boolean(pool.label) ||
    Boolean(pool.state && pool.state !== "available") ||
    isSafeHttpUrl(pool.url)
  );
}

export default function UsageDropdown(props: UsageDropdownProps) {
  const [open, setOpen] = createSignal(false);
  const [refreshingAll, setRefreshingAll] = createSignal(false);
  const [nowMs, setNowMs] = createSignal(Date.now());

  let wrapEl: HTMLDivElement | undefined;
  let triggerEl: HTMLButtonElement | undefined;

  const summary = createMemo(() => summarizeQuotaHealth(props.quotas, nowMs()));
  const isBusy = createMemo(() => summary().anyLoading || refreshingAll());
  const overallPace = createMemo(() =>
    summarizeOverallPace(props.quotas, nowMs())
  );

  const triggerRefresh = async (provider?: string) => {
    if (!provider) {
      setRefreshingAll(true);
    }
    try {
      await props.onRefresh(provider);
    } finally {
      if (!provider) {
        setRefreshingAll(false);
      }
      setNowMs(Date.now());
    }
  };

  const toggleOpen = () => {
    const next = !open();
    setOpen(next);
    if (next) {
      const now = Date.now();
      setNowMs(now);
      if (!isBusy() && isQuotaStale(props.quotas, now, 60_000)) {
        void triggerRefresh();
      }
    }
  };

  createEffect(() => {
    if (!open()) return;

    const onPointerDown = (evt: PointerEvent) => {
      const target = evt.target as Node | null;
      if (wrapEl && target && !wrapEl.contains(target)) {
        setOpen(false);
      }
    };

    const onKeyDown = (evt: KeyboardEvent) => {
      if (evt.key === "Escape") {
        setOpen(false);
        triggerEl?.focus();
      }
    };

    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, 30_000);

    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
      window.clearInterval(timer);
    });
  });

  const ringClass = createMemo(() => {
    if (isBusy()) return "usage-ring-stack loading";
    const sev = summary().severity;
    return sev === "none" ? "usage-ring-stack" : `usage-ring-stack ${sev}`;
  });

  const outerRingValue = createMemo(() =>
    isBusy() ? null : (summary().avgUsedPercent ?? 0)
  );

  const innerRingValue = createMemo(() =>
    isBusy() ? null : (summary().avgElapsedPercent ?? 0)
  );

  const triggerTitle = createMemo(() => {
    const used = summary().avgUsedPercent;
    if (used == null) return "Quick agent usage & quota";
    const elapsed = summary().avgElapsedPercent;
    if (elapsed == null) {
      return `Quick agent usage & quota (${formatPercent(used)} avg used)`;
    }
    return `Quick agent usage & quota (${formatPercent(used)} avg used · ${formatPercent(
      elapsed
    )} avg window elapsed)`;
  });

  const ageLabel = createMemo(() => {
    if (isBusy()) return "Updating…";
    const rel = formatRelativeAge(summary().latestUpdatedMs, nowMs());
    return rel ? `Updated ${rel}` : "Cached";
  });

  return (
    <div ref={wrapEl} class="usage-dropdown-wrap">
      <button
        ref={triggerEl}
        type="button"
        class={`usage-trigger-btn ${open() ? "open" : ""}`}
        aria-expanded={open()}
        aria-haspopup="dialog"
        title={triggerTitle()}
        aria-label="Usage"
        onClick={toggleOpen}
      >
        <span class={ringClass()} aria-hidden="true">
          <Progress.Root
            class="usage-ark-ring outer"
            value={outerRingValue()}
            min={0}
            max={100}
          >
            <Progress.Circle>
              <Progress.CircleTrack />
              <Progress.CircleRange />
            </Progress.Circle>
          </Progress.Root>
          <Progress.Root
            class="usage-ark-ring inner"
            value={innerRingValue()}
            min={0}
            max={100}
          >
            <Progress.Circle>
              <Progress.CircleTrack />
              <Progress.CircleRange />
            </Progress.Circle>
          </Progress.Root>
        </span>
        <span class="topbar-btn-label">Usage</span>
        <svg
          class={`usage-chevron ${open() ? "open" : ""}`}
          width="12"
          height="12"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          stroke-width="2"
          stroke-linecap="round"
          stroke-linejoin="round"
          aria-hidden="true"
        >
          <polyline points="6 9 12 15 18 9" />
        </svg>
      </button>

      <Show when={open()}>
        <div
          class="usage-popover"
          role="dialog"
          aria-label="Agent usage and quota"
        >
          <div class="usage-popover-hdr">
            <div class="usage-popover-title-wrap">
              <strong class="usage-popover-title">Agent Usage</strong>
              <span class="usage-popover-age">{ageLabel()}</span>
            </div>
            <div class="usage-popover-actions">
              <button
                type="button"
                class="usage-hdr-btn"
                disabled={isBusy()}
                onClick={() => void triggerRefresh()}
              >
                {isBusy() ? "Refreshing…" : "Refresh"}
              </button>
              <button
                type="button"
                class="usage-hdr-btn subtle"
                onClick={() => {
                  setOpen(false);
                  props.onOpenAgents();
                }}
              >
                Agents
              </button>
            </div>
          </div>

          <Show when={overallPace()}>
            {(op) => (
              <div
                class={`usage-forecast ${op().verdict}`}
                title={`Forecast from ${op().forecastCount} daily-or-longer limit${
                  op().forecastCount === 1 ? "" : "s"
                }, assuming you keep using them at your average rate since each window started.`}
              >
                <div class="usage-forecast-headline">{op().headline}</div>
                <Show when={op().atRisk.length > 0}>
                  <ul class="usage-forecast-list">
                    <For each={op().atRisk}>
                      {(item) => (
                        <li
                          class={item.verdict}
                          title={item.pace?.detail ?? undefined}
                        >
                          <span class="usage-forecast-meter">
                            {item.agentName} · {item.meterLabel}
                          </span>
                          <span class="usage-forecast-text">{item.text}</span>
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
              </div>
            )}
          </Show>

          <Show
            when={props.quotas.length > 0}
            fallback={
              <div class="usage-empty">No configured agents found.</div>
            }
          >
            <div class="usage-agent-list">
              <For each={props.quotas}>
                {(agent) => {
                  const tag = () => notableStatusTag(agent);
                  return (
                    <section class="usage-agent">
                      <div class="usage-agent-hdr">
                        <div class="usage-agent-ident">
                          <span
                            class="usage-agent-name"
                            title={sourceTooltip(agent)}
                          >
                            {agent.display_name}
                          </span>
                          <Show when={tag()}>
                            {(t) => (
                              <span class={`usage-tag ${t().tone}`}>
                                {t().text}
                              </span>
                            )}
                          </Show>
                        </div>
                        <button
                          type="button"
                          class={`usage-mini-refresh ${
                            agent.loading ? "spinning" : ""
                          }`}
                          disabled={agent.loading}
                          title={`Refresh ${agent.display_name} usage`}
                          aria-label={`Refresh ${agent.display_name} usage`}
                          onClick={() => void triggerRefresh(agent.provider)}
                        >
                          ↻
                        </button>
                      </div>

                      <Show
                        when={agent.available}
                        fallback={
                          <div class="usage-muted-note">Not installed</div>
                        }
                      >
                        <Show
                          when={!agent.error}
                          fallback={
                            <div class="usage-error" title={agent.error ?? undefined}>
                              {agent.error}
                            </div>
                          }
                        >
                          <Show
                            when={!(agent.loading && !agent.fetched)}
                            fallback={
                              <div class="usage-muted-note">
                                Fetching quota…
                              </div>
                            }
                          >
                            <Show
                              when={!(!agent.supported && agent.fetched)}
                              fallback={
                                <div class="usage-muted-note">
                                  Quota not supported by this adapter
                                </div>
                              }
                            >
                              <Show
                                when={agent.pools.length > 0}
                                fallback={
                                  <div class="usage-muted-note">
                                    No quota pools reported (e.g. API key auth)
                                  </div>
                                }
                              >
                                <div class="usage-pools">
                                  <For each={agent.pools}>
                                    {(pool) => (
                                      <div class="usage-pool">
                                        <Show when={shouldShowPoolHeader(agent, pool)}>
                                          <div class="usage-pool-hdr">
                                            <span
                                              class="usage-pool-label"
                                              title={
                                                pool.meters.length > 0
                                                  ? pool.description ?? undefined
                                                  : undefined
                                              }
                                            >
                                              {pool.label || pool.pool_id}
                                            </span>
                                            <div class="usage-pool-meta">
                                              <Show
                                                when={
                                                  pool.state === "exhausted" ||
                                                  pool.state === "unavailable"
                                                }
                                              >
                                                <span
                                                  class={`usage-pool-state ${pool.state}`}
                                                >
                                                  {pool.state}
                                                </span>
                                              </Show>
                                              <Show when={isSafeHttpUrl(pool.url)}>
                                                <a
                                                  class="usage-pool-link"
                                                  href={pool.url!}
                                                  target="_blank"
                                                  rel="noopener noreferrer"
                                                  title="Manage quota on provider site"
                                                  aria-label="Manage quota on provider site"
                                                >
                                                  ↗
                                                </a>
                                              </Show>
                                            </div>
                                          </div>
                                        </Show>

                                        <Show
                                          when={
                                            pool.meters.length === 0 &&
                                            Boolean(pool.description)
                                          }
                                        >
                                          <div class="usage-muted-note">
                                            {pool.description}
                                          </div>
                                        </Show>

                                        <For each={pool.meters}>
                                          {(meter) => {
                                            const label = () =>
                                              formatWindowLabel(
                                                meter.window,
                                                meter.label,
                                                meter.meter_id
                                              );
                                            const countdown = () =>
                                              formatResetCountdown(
                                                meter.resets_at,
                                                nowMs()
                                              );
                                            const pace = () =>
                                              computeMeterPace(meter, nowMs());
                                            return (
                                              <Show
                                                when={meter.used_percent != null}
                                                fallback={
                                                  <div class="usage-balance-row">
                                                    <span class="usage-meter-label">
                                                      {label()}
                                                    </span>
                                                    <span class="usage-meter-val">
                                                      {formatMeterReadout(meter)}
                                                    </span>
                                                  </div>
                                                }
                                              >
                                                <div class="usage-meter">
                                                  <div class="usage-meter-row">
                                                    <span class="usage-meter-label">
                                                      {label()}
                                                    </span>
                                                    <span class="usage-meter-val">
                                                      {formatMeterReadout(meter)}
                                                    </span>
                                                  </div>
                                                  <div class="ui-progress-track usage-bar">
                                                    <div
                                                      class={`ui-progress-fill usage-bar-fill ${meterSeverity(
                                                        meter
                                                      )}`}
                                                      style={{
                                                        width: `${Math.min(
                                                          100,
                                                          Math.max(
                                                            0,
                                                            meter.used_percent ?? 0
                                                          )
                                                        )}%`,
                                                      }}
                                                    />
                                                    <Show when={pace()}>
                                                      {(p) => (
                                                        <div
                                                          class="usage-bar-pace"
                                                          title={`Time elapsed in this window. ${p().detail}`}
                                                          style={{
                                                            left: `${(
                                                              p().elapsedFraction * 100
                                                            ).toFixed(1)}%`,
                                                          }}
                                                        />
                                                      )}
                                                    </Show>
                                                  </div>
                                                  <Show when={countdown()}>
                                                    {(c) => (
                                                      <div
                                                        class="usage-reset"
                                                        title={formatResetTooltip(
                                                          meter.resets_at
                                                        )}
                                                      >
                                                        Resets {c()}
                                                      </div>
                                                    )}
                                                  </Show>
                                                </div>
                                              </Show>
                                            );
                                          }}
                                        </For>
                                      </div>
                                    )}
                                  </For>
                                </div>
                              </Show>
                            </Show>
                          </Show>
                        </Show>
                      </Show>
                    </section>
                  );
                }}
              </For>
            </div>
          </Show>
        </div>
      </Show>
    </div>
  );
}
