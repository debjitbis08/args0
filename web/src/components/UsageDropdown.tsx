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
  formatMeterAmount,
  formatPercent,
  formatRelativeAge,
  formatResetCountdown,
  formatWindowLabel,
  isQuotaStale,
  isSafeHttpUrl,
  meterSeverity,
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

  const summary = createMemo(() => summarizeQuotaHealth(props.quotas));
  const isBusy = createMemo(() => summary().anyLoading || refreshingAll());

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

  const dotClass = createMemo(() => {
    if (isBusy()) return "usage-dot loading";
    const sev = summary().severity;
    return sev === "none" ? "usage-dot" : `usage-dot ${sev}`;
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
        title="Quick agent usage & quota"
        onClick={toggleOpen}
      >
        <svg
          width="14"
          height="14"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          stroke-width="2"
          stroke-linecap="round"
          stroke-linejoin="round"
          aria-hidden="true"
        >
          <path d="M12 14l4-4" />
          <path d="M3.34 19a10 10 0 1 1 17.32 0" />
        </svg>
        <span>Usage</span>
        <span class={dotClass()} aria-hidden="true" />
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
                                                  <div class="usage-bar">
                                                    <div
                                                      class={`usage-bar-fill ${meterSeverity(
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
