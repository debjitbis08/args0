import { createEffect, createMemo, createResource, createSignal, For, onMount, Show } from "solid-js";
import type {
  EntryPointCohortRow,
  ExternalPluginProbeResponse,
  OffloadOpportunitiesResponse,
  OptimizerConfig,
  OptimizerConfigView,
  OptimizerTestResult,
  PromotionReport,
  ConfidenceInterval,
  RepoAnalysisStatus,
  Role,
  TokenMetricsDashboard,
  TurnSample,
} from "../types";

type OptSubTab = "metrics" | "pipeline" | "lab";

function splitCmdLine(raw: string): string[] {
  const out: string[] = [];
  let cur = "";
  let quote: '"' | "'" | null = null;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i];
    if (quote) {
      if (ch === quote) {
        quote = null;
      } else {
        cur += ch;
      }
    } else if (ch === '"' || ch === "'") {
      quote = ch;
    } else if (/\s/.test(ch)) {
      if (cur.length > 0) {
        out.push(cur);
        cur = "";
      }
    } else {
      cur += ch;
    }
  }
  if (cur.length > 0) out.push(cur);
  return out;
}

function joinCmdLine(cmd?: string[] | null): string {
  if (!cmd || cmd.length === 0) return "";
  return cmd
    .map((part) => (/\s/.test(part) ? `"${part.replace(/"/g, '\\"')}"` : part))
    .join(" ");
}

function envToLines(env?: Record<string, string>): string {
  if (!env) return "";
  return Object.entries(env)
    .map(([k, v]) => `${k}=${v}`)
    .join("\n");
}

function linesToEnv(raw: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of raw.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const eq = trimmed.indexOf("=");
    if (eq > 0) {
      const k = trimmed.slice(0, eq).trim();
      const v = trimmed.slice(eq + 1).trim();
      if (k) out[k] = v;
    }
  }
  return out;
}

const repoAnalysisUrl = "/api/optimizer/repo-analysis";
const offloadOpportunitiesUrl = "/api/optimizer/offload-opportunities";
const promotionReportUrl = "/api/optimizer/promotion-report";

function analysisDate(seconds: number | null) {
  return seconds == null ? "—" : new Date(seconds * 1000).toLocaleString();
}

function analysisNumber(value: number | null, suffix = "") {
  return value == null ? "—" : `${value.toFixed(1)}${suffix}`;
}

function pct(value: number | null) {
  return value == null ? "—" : `${(value * 100).toFixed(1)}%`;
}

/** Arm-level outcomes. Every assigned turn counts; denominators stay visible. */
function EntryPointCohortTable(props: { cohorts: EntryPointCohortRow[]; legacyTurns: number }) {
  return (
    <Show
      when={props.cohorts.length > 0}
      fallback={<p class="muted">No versioned entry-point observations yet.</p>}
    >
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Experiment</th>
              <th>Arm</th>
              <th>Exposure</th>
              <th>Role</th>
              <th>Start</th>
              <th>Turns</th>
              <th title="Turns with changed targets scored / with known targets · unknown diff basis">Scored</th>
              <th title="Top-five changed matches / all eligible changed paths">Recall@5</th>
              <th>Precision@5</th>
              <th>Nav calls</th>
              <th>Context lookups</th>
              <th>Total calls</th>
              <th title="Average over turns that edited (edit turns)">Calls before edit</th>
              <th>Acquire ms</th>
              <th>Acquire p50 / p95</th>
              <th title="Over turns with token ledger rows">Input tokens</th>
            </tr>
          </thead>
          <tbody>
            <For each={props.cohorts}>
              {(row) => (
                <tr>
                  <td class="mono-small">{row.experiment_id || "—"}</td>
                  <td>{row.arm}</td>
                  <td>{row.exposure}</td>
                  <td>{row.role_class}</td>
                  <td>{row.cold == null ? "—" : row.cold ? "cold" : "warm"}</td>
                  <td>{row.turns}</td>
                  <td>
                    {row.scored_turns}/{row.target_known_turns}
                    <Show when={row.target_unknown_turns > 0}>
                      <span class="muted"> · {row.target_unknown_turns} unknown</span>
                    </Show>
                  </td>
                  <td>{pct(row.mean_recall_at_5)}</td>
                  <td>{pct(row.mean_precision_at_5)}</td>
                  <td>{analysisNumber(row.avg_navigation_calls)}</td>
                  <td>{analysisNumber(row.avg_context_lookup_calls)}</td>
                  <td>{analysisNumber(row.avg_total_calls)}</td>
                  <td>
                    {analysisNumber(row.avg_calls_before_edit)}
                    <span class="muted"> · {row.edit_turns}</span>
                  </td>
                  <td>{analysisNumber(row.avg_acquisition_ms)}</td>
                  <td>
                    {analysisNumber(row.p50_acquisition_ms ?? null)} / {analysisNumber(row.p95_acquisition_ms ?? null)}
                  </td>
                  <td>
                    {row.avg_input_tokens == null ? "—" : Math.round(row.avg_input_tokens).toLocaleString()}
                    <span class="muted"> · {row.cost_known_turns}</span>
                  </td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </div>
      <Show when={props.legacyTurns > 0}>
        <p class="muted">
          {props.legacyTurns} older turns have legacy hint metrics only and are excluded from cohorts.
        </p>
      </Show>
    </Show>
  );
}

function formatCi(ci: ConfidenceInterval | null, digits = 1): string {
  if (!ci) return "—";
  const mean = ci.mean.toFixed(digits);
  if (ci.lower == null || ci.upper == null) return `${mean} (n=${ci.n_clusters})`;
  return `${mean} [${ci.lower.toFixed(digits)}, ${ci.upper.toFixed(digits)}]`;
}

function PromotionReadinessCard(props: { optimizerTick?: number }) {
  const [report] = createResource(
    () => props.optimizerTick ?? 0,
    async (): Promise<PromotionReport | null> => {
      const res = await fetch(promotionReportUrl);
      if (!res.ok) return null;
      return res.json();
    },
  );

  return (
    <Show when={report()?.comparisons.length ? report() : null}>
      {(r) => (
        <div class="card">
          <div class="section-header-row">
            <div>
              <h4>Promotion Readiness</h4>
              <p class="muted">
                Overall verdict: <strong>{r().overall_verdict.toUpperCase()}</strong> · Min clusters/arm:{" "}
                {r().thresholds.min_conversations_per_arm}
              </p>
            </div>
          </div>
          <div class="table-wrap">
            <table class="data-table">
              <thead>
                <tr>
                  <th>Experiment</th>
                  <th>Role / Start</th>
                  <th>Verdict</th>
                  <th>Samples (act / ctrl)</th>
                  <th>Nav calls (95% CI)</th>
                  <th>Tokens (95% CI)</th>
                  <th>Acquire p50 / p95 ms</th>
                  <th>Gate reasons</th>
                </tr>
              </thead>
              <tbody>
                <For each={r().comparisons}>
                  {(c) => (
                    <tr>
                      <td class="mono-small">{c.experiment_id || "—"}</td>
                      <td>
                        {c.role_class} · {c.cold == null ? "—" : c.cold ? "cold" : "warm"}
                      </td>
                      <td>
                        <strong>{c.verdict}</strong>
                      </td>
                      <td>
                        {c.active.conversations} conv ({c.active.turns}t) / {c.control.conversations} conv ({c.control.turns}t)
                      </td>
                      <td>
                        {formatCi(c.active.navigation_calls_ci)} vs {formatCi(c.control.navigation_calls_ci)}
                      </td>
                      <td>
                        {formatCi(c.active.input_tokens_ci, 0)} vs {formatCi(c.control.input_tokens_ci, 0)}
                      </td>
                      <td>
                        {analysisNumber(c.active.p50_acquisition_ms)} / {analysisNumber(c.active.p95_acquisition_ms)}
                      </td>
                      <td class="muted">
                        {c.reasons.length > 0 ? c.reasons.join("; ") : "All promotion gates satisfied"}
                      </td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </div>
        </div>
      )}
    </Show>
  );
}

function OffloadOpportunitiesCard(props: { optimizerTick?: number }) {
  const [data] = createResource(
    () => props.optimizerTick ?? 0,
    async (): Promise<OffloadOpportunitiesResponse | null> => {
      const res = await fetch(offloadOpportunitiesUrl);
      if (!res.ok) return null;
      return res.json();
    },
  );

  return (
    <Show when={data()?.enabled && (data()?.opportunities.length ?? 0) > 0}>
      <div class="card">
        <div class="section-header-row">
          <div>
            <h4>Offload opportunities</h4>
            <p class="muted">
              Repeated deterministic tool sequences (estimates only; no commands or paths stored).
            </p>
          </div>
        </div>
        <div class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th>Sequence</th>
                <th>Role</th>
                <th>Session</th>
                <th>Occurrences</th>
                <th>Avoidable calls (est.)</th>
                <th>Cost coverage</th>
                <th>Candidate</th>
              </tr>
            </thead>
            <tbody>
              <For each={data()?.opportunities ?? []}>
                {(row) => (
                  <tr>
                    <td class="mono-small">{row.sequence}</td>
                    <td>{row.role_class}</td>
                    <td>{row.session_kind}</td>
                    <td>{row.occurrences}</td>
                    <td>{row.estimated_avoidable_calls}</td>
                    <td>{pct(row.cost_coverage)}</td>
                    <td>{row.candidate_replacement}</td>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </div>
      </div>
    </Show>
  );
}

function RepoAnalysisCard(props: { optimizerTick?: number }) {
  const [status, { refetch }] = createResource(
    () => props.optimizerTick ?? 0,
    async () => {
      try {
        const response = await fetch(repoAnalysisUrl);
        if (!response.ok) throw new Error(await response.text() || "Failed loading repo analysis");
        return { status: await response.json() as RepoAnalysisStatus, error: null };
      } catch (error) {
        return { status: null, error: String(error) };
      }
    }
  );
  const [analyzing, setAnalyzing] = createSignal(false);
  const [refreshError, setRefreshError] = createSignal<string | null>(null);

  const analyze = async () => {
    setAnalyzing(true);
    setRefreshError(null);
    try {
      const response = await fetch(`${repoAnalysisUrl}/refresh`, { method: "POST" });
      if (!response.ok) throw new Error(await response.text() || "Analysis refresh failed");
    } catch (error) {
      setRefreshError(String(error));
    } finally {
      await refetch();
      setAnalyzing(false);
    }
  };

  return (
    <section class="card opt-section">
      <div class="opt-section-hdr">
        <h3>Repo Analysis &amp; Entry Points</h3>
        <button
          type="button"
          class="secondary compact-btn"
          disabled={analyzing() || status.latest?.status?.running}
          onClick={() => void analyze()}
        >
          {analyzing() || status.latest?.status?.running ? "Analyzing…" : "Analyze Now"}
        </button>
      </div>
      <Show when={refreshError() ?? status.latest?.error ?? status.latest?.status?.last_error}>
        {(error) => <div class="alert-err" role="alert">{error()}</div>}
      </Show>
      <Show when={status.latest?.status}>
        {(analysis) => {
          const accuracy = () => analysis().entry_points;
          const precision = () => accuracy().mean_precision_at_5;
          return (
            <>
              <div class="opt-controls-left muted">
                <span>Last run {analysisDate(analysis().last_run_at)}</span>
                <span>Next run {analysisDate(analysis().next_run_at)}</span>
                <span>
                  {analysis().enabled && analysis().interval_mins > 0
                    ? `Interval ${analysis().interval_mins}m`
                    : "Scheduled analysis off"}
                </span>
              </div>
              <Show when={analysis().snapshot} fallback={<div class="muted">No repository snapshot yet.</div>}>
                {(snapshot) => (
                  <>
                    <div class="opt-controls-left muted">
                      <span>HEAD <code title={snapshot().head_sha}>{snapshot().head_sha.slice(0, 12)}</code></span>
                      <span>{snapshot().indexed_files.toLocaleString()} files</span>
                      <span>{snapshot().indexed_symbols.toLocaleString()} symbols</span>
                      <span>{snapshot().git_commits.toLocaleString()} commits</span>
                      <span>{snapshot().threads_mined.toLocaleString()} tasks mined</span>
                    </div>
                    <Show when={snapshot().repo_orientation}>
                      <div class="muted">{snapshot().repo_orientation}</div>
                    </Show>
                  </>
                )}
              </Show>
              <div class="kpi-grid">
                <div class="card kpi-card">
                  <span class="kpi-label" title="Legacy metric: delivered hints only, scored against edits and response mentions">Live Hit@5 (legacy)</span>
                  <strong class="kpi-value">{analysisNumber(accuracy().live_hit_at_5_pct, "%")}</strong>
                  <span class="kpi-sub muted">{accuracy().turns_with_hints} hinted · {accuracy().abstained_turns} abstained</span>
                </div>
                <div class="card kpi-card">
                  <span class="kpi-label">Mean Precision@5</span>
                  <strong class="kpi-value">
                    {analysisNumber(precision() == null ? null : Number(precision()) * 100, "%")}
                  </strong>
                </div>
                <div class="card kpi-card">
                  <span class="kpi-label">Pre-edit tool calls</span>
                  <strong class="kpi-value">{analysisNumber(accuracy().avg_pre_edit_calls_with_hints)}</strong>
                  <span class="kpi-sub muted">With hints · Historical cold baseline {analysisNumber(analysis().avg_pre_edit_calls_baseline)}</span>
                </div>
              </div>
              <EntryPointCohortTable
                cohorts={accuracy().cohorts ?? []}
                legacyTurns={accuracy().legacy_unobserved_turns ?? 0}
              />
              <Show when={analysis().usage_profile}>
                {(profile) => (
                  <div class="card kpi-card">
                    <strong>Repo Waste Profile</strong>
                    <span class="muted">{analysisNumber(profile().unique_reads > 0 ? profile().unused_read_pct : null, "%")} unused reads across {profile().turns_analyzed} analyzed turns</span>
                    <Show when={profile().chunk_hunted_files.length > 0}>
                      <span class="kpi-label">Most repeated ranged reads</span>
                      <For each={profile().chunk_hunted_files.slice(0, 5)}>
                        {([path, count]) => <div><code>{path}</code> <span class="muted">· {count} reads</span></div>}
                      </For>
                    </Show>
                    <Show when={analysis().calibrated_weights}>
                      {(weights) => (
                        <div class="opt-controls-left muted">
                          <span>Signal weights</span>
                          <For each={Object.entries(weights())}>
                            {([signal, weight]) => <span>{signal} {weight.toFixed(1)}</span>}
                          </For>
                        </div>
                      )}
                    </Show>
                    <Show when={analysis().backtest_summary}>
                      {(test) => (
                        <div class="opt-controls-left muted">
                          <span>Backtest · {test().evaluated_tasks} tasks</span>
                          <Show when={test().evaluated_tasks > 0}>
                            <span>Hit@1 {test().hit_at_1}/{test().evaluated_tasks}</span>
                            <span>Hit@3 {test().hit_at_3}/{test().evaluated_tasks}</span>
                            <span>Hit@5 {test().hit_at_5}/{test().evaluated_tasks}</span>
                          </Show>
                        </div>
                      )}
                    </Show>
                  </div>
                )}
              </Show>
            </>
          );
        }}
      </Show>
    </section>
  );
}

export default function OptimizerPanel(props: {
  activeConversationId: string;
  roles: Role[];
  optimizerTick?: number;
  onCiteId: (id: number) => void;
}) {
  const [subTab, setSubTab] = createSignal<OptSubTab>("metrics");

  // Metrics state
  const [days, setDays] = createSignal<number>(14);
  const [scopeThread, setScopeThread] = createSignal<boolean>(false);
  const [dashboard, setDashboard] = createSignal<TokenMetricsDashboard | null>(
    null
  );
  const [metricsLoading, setMetricsLoading] = createSignal(false);
  const [metricsErr, setMetricsErr] = createSignal<string | null>(null);

  // Config & Plugin state
  const [configView, setConfigView] = createSignal<OptimizerConfigView | null>(
    null
  );
  const [maxThreadTurns, setMaxThreadTurns] = createSignal("24");
  const [threadStep, setThreadStep] = createSignal("12");
  const [maxToolChars, setMaxToolChars] = createSignal("4000");
  const [maxPacketChars, setMaxPacketChars] = createSignal("0");
  const [diffContextLines, setDiffContextLines] = createSignal("3");
  const [enableRefDedup, setEnableRefDedup] = createSignal(true);
  const [enableSessionRefDedup, setEnableSessionRefDedup] = createSignal(true);
  const [enableDiffCompaction, setEnableDiffCompaction] = createSignal(true);
  const [enableToolCompaction, setEnableToolCompaction] = createSignal(true);
  const [dailyBudget, setDailyBudget] = createSignal("");
  const [budgetWarnPct, setBudgetWarnPct] = createSignal("80");
  const [pluginCmdText, setPluginCmdText] = createSignal("");
  const [pluginTimeoutMs, setPluginTimeoutMs] = createSignal("5000");
  const [pluginFailOpen, setPluginFailOpen] = createSignal(true);
  const [pluginEnvText, setPluginEnvText] = createSignal("");
  const [cfgSaving, setCfgSaving] = createSignal(false);
  const [cfgMsg, setCfgMsg] = createSignal<string | null>(null);
  const [cfgErr, setCfgErr] = createSignal<string | null>(null);
  const [probing, setProbing] = createSignal(false);
  const [probeResult, setProbeResult] =
    createSignal<ExternalPluginProbeResponse | null>(null);

  // Dry-Run Lab state
  const [labRole, setLabRole] = createSignal("");
  const [labIncludeSys, setLabIncludeSys] = createSignal(true);
  const [labRefs, setLabRefs] = createSignal("");
  const [labSysPrompt, setLabSysPrompt] = createSignal("");
  const [labUserPrompt, setLabUserPrompt] = createSignal(
    "## Referenced Items\n### #1 [Result / @Runner]\n```text\n\x1b[32mINFO\x1b[0m starting gate run...\n" +
      "line\n".repeat(40) +
      "```\n\n## Instruction\nVerify #1"
  );
  const [labTurnsText, setLabTurnsText] = createSignal("");
  const [labBusy, setLabBusy] = createSignal(false);
  const [labErr, setLabErr] = createSignal<string | null>(null);
  const [labResult, setLabResult] = createSignal<OptimizerTestResult | null>(
    null
  );

  const loadMetrics = async () => {
    setMetricsLoading(true);
    setMetricsErr(null);
    try {
      const params = new URLSearchParams();
      params.set("days", String(days()));
      if (scopeThread() && props.activeConversationId) {
        params.set("conversation_id", props.activeConversationId);
      }
      const res = await fetch(`/api/optimizer/metrics?${params.toString()}`);
      if (!res.ok) {
        setMetricsErr((await res.text()) || "Failed loading token metrics");
        return;
      }
      setDashboard(await res.json());
    } catch (err) {
      setMetricsErr(String(err));
    } finally {
      setMetricsLoading(false);
    }
  };

  const applyConfigToForm = (view: OptimizerConfigView) => {
    setConfigView(view);
    const c = view.config;
    setMaxThreadTurns(String(c.max_thread_turns));
    setThreadStep(String(c.thread_step));
    setMaxToolChars(String(c.max_tool_output_chars));
    setMaxPacketChars(String(c.max_packet_chars));
    setDiffContextLines(String(c.diff_context_lines));
    setEnableRefDedup(Boolean(c.enable_ref_dedup));
    setEnableSessionRefDedup(Boolean(c.enable_session_ref_dedup));
    setEnableDiffCompaction(Boolean(c.enable_diff_compaction));
    setEnableToolCompaction(Boolean(c.enable_tool_compaction));
    setDailyBudget(c.daily_token_budget ? String(c.daily_token_budget) : "");
    setBudgetWarnPct(String(c.budget_warn_pct ?? 80));
    setPluginCmdText(joinCmdLine(c.external_plugin_cmd));
    setPluginTimeoutMs(String(c.external_plugin_timeout_ms ?? 5000));
    setPluginFailOpen(Boolean(c.external_plugin_fail_open));
    setPluginEnvText(envToLines(c.external_plugin_env));
  };

  const loadConfig = async () => {
    const res = await fetch("/api/optimizer/config");
    if (res.ok) {
      applyConfigToForm(await res.json());
    }
  };

  onMount(() => {
    void loadMetrics();
    void loadConfig();
  });

  createEffect(() => {
    void props.optimizerTick;
    void days();
    void scopeThread();
    void props.activeConversationId;
    void loadMetrics();
  });

  createEffect(() => {
    void props.optimizerTick;
    void loadConfig();
  });

  const buildConfigPayload = (): OptimizerConfig => {
    const existingPricing = configView()?.config.pricing ?? {};
    const cmdArr = splitCmdLine(pluginCmdText());
    const budgetVal = dailyBudget().trim()
      ? Math.max(0, Number(dailyBudget().trim()) || 0)
      : null;
    return {
      max_thread_turns: Math.max(0, Number(maxThreadTurns()) || 0),
      thread_step: Math.max(1, Number(threadStep()) || 1),
      max_tool_output_chars: Math.max(0, Number(maxToolChars()) || 0),
      max_packet_chars: Math.max(0, Number(maxPacketChars()) || 0),
      enable_ref_dedup: enableRefDedup(),
      enable_session_ref_dedup: enableSessionRefDedup(),
      enable_diff_compaction: enableDiffCompaction(),
      enable_tool_compaction: enableToolCompaction(),
      diff_context_lines: Math.max(0, Number(diffContextLines()) || 0),
      external_plugin_cmd: cmdArr.length > 0 ? cmdArr : null,
      external_plugin_timeout_ms: Math.max(
        50,
        Number(pluginTimeoutMs()) || 5000
      ),
      external_plugin_fail_open: pluginFailOpen(),
      external_plugin_env: linesToEnv(pluginEnvText()),
      daily_token_budget: budgetVal && budgetVal > 0 ? budgetVal : null,
      budget_warn_pct: Math.min(
        100,
        Math.max(0, Number(budgetWarnPct()) || 80)
      ),
      pricing: existingPricing,
    };
  };

  const saveConfig = async (e: Event) => {
    e.preventDefault();
    setCfgSaving(true);
    setCfgErr(null);
    setCfgMsg(null);
    try {
      const res = await fetch("/api/optimizer/config", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(buildConfigPayload()),
      });
      if (!res.ok) {
        setCfgErr((await res.text()) || "Failed saving optimizer config");
        return;
      }
      applyConfigToForm(await res.json());
      setCfgMsg("Saved [optimizer] settings to .args0/config.toml");
      void loadMetrics();
    } catch (err) {
      setCfgErr(String(err));
    } finally {
      setCfgSaving(false);
    }
  };

  const probePlugin = async () => {
    setProbing(true);
    setProbeResult(null);
    try {
      const cmdArr = splitCmdLine(pluginCmdText());
      const res = await fetch("/api/optimizer/probe", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          cmd: cmdArr.length > 0 ? cmdArr : undefined,
          timeout_ms: Math.max(50, Number(pluginTimeoutMs()) || 5000),
          env: linesToEnv(pluginEnvText()),
        }),
      });
      if (res.ok) {
        setProbeResult(await res.json());
      } else {
        setProbeResult({
          ok: false,
          cmd: cmdArr,
          error: await res.text(),
          latency_ms: 0,
        });
      }
    } finally {
      setProbing(false);
    }
  };

  const parseLabTurns = (): TurnSample[] => {
    const raw = labTurnsText().trim();
    if (!raw) return [];
    if (raw.startsWith("[")) {
      try {
        const arr = JSON.parse(raw);
        if (Array.isArray(arr)) {
          return arr.map((t) => ({
            role: String(t.role ?? "user"),
            content: String(t.content ?? ""),
          }));
        }
      } catch {
        // fall through to line parser
      }
    }
    return raw
      .split("\n")
      .map((l) => l.trim())
      .filter(Boolean)
      .map((line) => {
        const idx = line.indexOf(":");
        if (idx > 0) {
          return {
            role: line.slice(0, idx).trim(),
            content: line.slice(idx + 1).trim(),
          };
        }
        return { role: "user", content: line };
      });
  };

  const runDryRun = async (e: Event) => {
    e.preventDefault();
    setLabBusy(true);
    setLabErr(null);
    try {
      const refIds = labRefs()
        .split(/[\s,]+/)
        .map((s) => Number(s.replace(/^#/, "").trim()))
        .filter((n) => Number.isInteger(n) && n > 0);
      const res = await fetch("/api/optimizer/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          system_prompt: labSysPrompt() || undefined,
          user_prompt: labUserPrompt(),
          history_turns: parseLabTurns(),
          include_system: labIncludeSys(),
          role: labRole() || undefined,
          ref_ids: refIds,
          config: buildConfigPayload(),
        }),
      });
      if (!res.ok) {
        setLabErr((await res.text()) || "Dry-run optimization failed");
        return;
      }
      setLabResult(await res.json());
    } catch (err) {
      setLabErr(String(err));
    } finally {
      setLabBusy(false);
    }
  };

  const maxDayTokens = createMemo(() => {
    const daysList = dashboard()?.by_day ?? [];
    let m = 1;
    for (const d of daysList) {
      const total = d.input_tokens + d.output_tokens + d.saved_tokens_estimate;
      if (total > m) m = total;
    }
    return m;
  });

  return (
    <div class="opt-panel">
      <div class="opt-header">
        <div>
          <h2>Token Optimization & Plugin Hook</h2>
          <p class="muted">
            Curated <code>#ID</code> compaction, stepped prompt-cache windows,
            and external stdio optimizer plugins.
          </p>
        </div>
        <div class="subtab-bar">
          <button
            type="button"
            class={subTab() === "metrics" ? "active" : ""}
            onClick={() => setSubTab("metrics")}
          >
            Metrics
          </button>
          <button
            type="button"
            class={subTab() === "pipeline" ? "active" : ""}
            onClick={() => setSubTab("pipeline")}
          >
            Pipeline & Plugin
          </button>
          <button
            type="button"
            class={subTab() === "lab" ? "active" : ""}
            onClick={() => setSubTab("lab")}
          >
            Dry-Run Lab
          </button>
        </div>
      </div>

      <Show when={subTab() === "metrics"}>
        <div class="opt-controls card">
          <div class="opt-controls-left">
            <label class="mode-select-wrap">
              <span class="muted">Window</span>
              <select
                value={days()}
                onChange={(e) => setDays(Number(e.currentTarget.value))}
              >
                <option value={7}>Last 7 days</option>
                <option value={14}>Last 14 days</option>
                <option value={30}>Last 30 days</option>
                <option value={0}>All time</option>
              </select>
            </label>
            <label class="checkbox-inline">
              <input
                type="checkbox"
                checked={scopeThread()}
                onChange={(e) => setScopeThread(e.currentTarget.checked)}
              />
              <span>Only active thread (#{props.activeConversationId})</span>
            </label>
          </div>
          <button
            type="button"
            class="secondary compact-btn"
            onClick={() => void loadMetrics()}
            disabled={metricsLoading()}
          >
            {metricsLoading() ? "Refreshing..." : "Refresh"}
          </button>
        </div>

        <p class="muted opt-sub-note">
          ACP harnesses run via your CLI subscriptions ($0 per-call API billing).
          USD amounts reflect estimated API-equivalent value &amp; savings.
        </p>

        <Show when={metricsErr()}>
          {(err) => <div class="alert-err">{err()}</div>}
        </Show>

        <RepoAnalysisCard optimizerTick={props.optimizerTick} />
        <PromotionReadinessCard optimizerTick={props.optimizerTick} />
        <OffloadOpportunitiesCard optimizerTick={props.optimizerTick} />

        <Show when={dashboard()}>
          {(dash) => {
            const t = () => dash().totals;
            return (
              <>
                <div class="kpi-grid">
                  <div class="card kpi-card">
                    <span class="kpi-label">Tokens Processed</span>
                    <strong class="kpi-value">
                      {(t().input_tokens + t().output_tokens).toLocaleString()}
                    </strong>
                    <span class="muted kpi-sub">
                      {t().input_tokens.toLocaleString()} in ·{" "}
                      {t().output_tokens.toLocaleString()} out ·{" "}
                      {t().cached_tokens.toLocaleString()} cached (
                      {t().cache_hit_rate_pct.toFixed(1)}% hit)
                    </span>
                  </div>

                  <div class="card kpi-card">
                    <span class="kpi-label">Tokens Saved (Compaction)</span>
                    <strong class="kpi-value ok-text">
                      {t().saved_tokens_estimate.toLocaleString()}
                    </strong>
                    <span class="muted kpi-sub">
                      {t().compaction_ratio_pct.toFixed(1)}% packet reduction ·{" "}
                      {t().runs} dispatches
                    </span>
                  </div>

                  <div class="card kpi-card">
                    <span class="kpi-label">Cache Prefix Stability</span>
                    <strong class="kpi-value">
                      {t().cache_prefix_stability_pct.toFixed(1)}%
                    </strong>
                    <span class="muted kpi-sub">
                      External plugin: {t().external_plugin_runs} ok ·{" "}
                      {t().external_plugin_fallbacks} fallbacks
                    </span>
                  </div>

                  <div class="card kpi-card">
                    <span class="kpi-label">Est. API-Equivalent Value</span>
                    <strong class="kpi-value">
                      ${t().cost_equivalent_usd.toFixed(4)}
                    </strong>
                    <span class="muted kpi-sub">
                      Est. saved: ${t().saved_cost_equivalent_usd.toFixed(4)}
                    </span>
                  </div>

                  <Show when={dash().hygiene}>
                    {(h) => (
                      <div class="card kpi-card">
                        <span class="kpi-label">Session Hygiene</span>
                        <strong class="kpi-value ok-text">
                          {h().estimated_uncached_prefill_avoided.toLocaleString()}
                        </strong>
                        <span class="muted kpi-sub">
                          prefill avoided ·{" "}
                          {h().cold_cache_rotations + h().context_ceiling_rotations}{" "}
                          rotations · {h().thinking_step_downs} thinking step-downs
                          {h().circuit_breaker_hits > 0
                            ? ` · ${h().circuit_breaker_hits} breakers`
                            : ""}
                        </span>
                      </div>
                    )}
                  </Show>
                </div>

                <Show when={t().daily_token_budget}>
                  {(budget) => {
                    const pct = Math.min(100, t().budget_used_pct ?? 0);
                    return (
                      <div class="card budget-card">
                        <div class="budget-hdr">
                          <span>
                            Daily Token Budget:{" "}
                            <strong>
                              {t().today_tokens.toLocaleString()} /{" "}
                              {budget().toLocaleString()}
                            </strong>{" "}
                            tokens today ({(t().budget_used_pct ?? 0).toFixed(1)}%)
                          </span>
                          <span
                            class={`pill ${
                              t().budget_status === "exceeded"
                                ? "danger-pill"
                                : t().budget_status === "warning"
                                ? "verdict"
                                : "ok-pill"
                            }`}
                          >
                            {t().budget_status}
                          </span>
                        </div>
                        <div class="budget-track">
                          <div
                            class={`budget-fill status-${t().budget_status}`}
                            style={{ width: `${pct}%` }}
                          />
                        </div>
                      </div>
                    );
                  }}
                </Show>

                <Show when={dash().by_day.length > 0}>
                  <section class="card opt-section">
                    <div class="opt-section-hdr">
                      <h3>Daily Token Activity</h3>
                      <div class="chart-legend">
                        <span class="legend-item">
                          <i class="swatch in-sw" /> Input
                        </span>
                        <span class="legend-item">
                          <i class="swatch cache-sw" /> Cached
                        </span>
                        <span class="legend-item">
                          <i class="swatch out-sw" /> Output
                        </span>
                        <span class="legend-item">
                          <i class="swatch saved-sw" /> Saved
                        </span>
                      </div>
                    </div>
                    <div class="day-chart">
                      <For each={dash().by_day}>
                        {(d) => {
                          const scale = maxDayTokens();
                          const uncached = Math.max(
                            0,
                            d.input_tokens - d.cached_tokens
                          );
                          const hUncached = (uncached / scale) * 100;
                          const hCached = (d.cached_tokens / scale) * 100;
                          const hOut = (d.output_tokens / scale) * 100;
                          const hSaved = (d.saved_tokens_estimate / scale) * 100;
                          return (
                            <div
                              class="day-col"
                              title={`${d.date}: ${d.input_tokens} in (${d.cached_tokens} cached), ${d.output_tokens} out, ${d.saved_tokens_estimate} saved (${d.runs} runs)`}
                            >
                              <div class="day-bars">
                                <div class="day-stack">
                                  <div
                                    class="bar-seg out-sw"
                                    style={{ height: `${hOut}%` }}
                                  />
                                  <div
                                    class="bar-seg cache-sw"
                                    style={{ height: `${hCached}%` }}
                                  />
                                  <div
                                    class="bar-seg in-sw"
                                    style={{ height: `${hUncached}%` }}
                                  />
                                </div>
                                <div class="day-saved-wrap">
                                  <div
                                    class="bar-seg saved-sw"
                                    style={{ height: `${hSaved}%` }}
                                  />
                                </div>
                              </div>
                              <span class="day-lbl">{d.date.slice(5)}</span>
                            </div>
                          );
                        }}
                      </For>
                    </div>
                  </section>
                </Show>

                <div class="opt-tables-grid">
                  <section class="card opt-section">
                    <h3>Per-Stage Compaction Breakdown</h3>
                    <Show
                      when={dash().by_stage.length > 0}
                      fallback={<p class="muted">No stage metrics recorded yet.</p>}
                    >
                      <div class="table-wrap">
                        <table class="data-table">
                          <thead>
                            <tr>
                              <th>Stage</th>
                              <th>Runs</th>
                              <th>Chars Saved</th>
                              <th>Est. Tokens</th>
                              <th>Avg ms</th>
                            </tr>
                          </thead>
                          <tbody>
                            <For each={dash().by_stage}>
                              {(st) => (
                                <tr>
                                  <td>
                                    <span class="mono-small">{st.name}</span>
                                    <Show when={st.external}>
                                      <span class="pill model-pill">ext</span>
                                    </Show>
                                    <Show when={st.error_count > 0}>
                                      <span class="pill danger-pill">
                                        {st.error_count} err
                                      </span>
                                    </Show>
                                  </td>
                                  <td>{st.runs}</td>
                                  <td>{st.chars_saved.toLocaleString()}</td>
                                  <td>{st.tokens_saved.toLocaleString()}</td>
                                  <td>{st.avg_duration_ms.toFixed(1)}</td>
                                </tr>
                              )}
                            </For>
                          </tbody>
                        </table>
                      </div>
                    </Show>
                  </section>

                  <section class="card opt-section">
                    <h3>Per-Role Usage</h3>
                    <Show
                      when={dash().by_role.length > 0}
                      fallback={<p class="muted">No role usage recorded yet.</p>}
                    >
                      <div class="table-wrap">
                        <table class="data-table">
                          <thead>
                            <tr>
                              <th>Role</th>
                              <th>Runs</th>
                              <th>In / Out</th>
                              <th>Saved</th>
                              <th>Est. Value</th>
                            </tr>
                          </thead>
                          <tbody>
                            <For each={dash().by_role}>
                              {(r) => (
                                <tr>
                                  <td>
                                    <span class="role">@{r.role}</span>{" "}
                                    <span class="muted">({r.provider})</span>
                                  </td>
                                  <td>{r.runs}</td>
                                  <td>
                                    {r.input_tokens.toLocaleString()} /{" "}
                                    {r.output_tokens.toLocaleString()}
                                  </td>
                                  <td>
                                    {r.saved_tokens_estimate.toLocaleString()}
                                  </td>
                                  <td>${r.cost_equivalent_usd.toFixed(4)}</td>
                                </tr>
                              )}
                            </For>
                          </tbody>
                        </table>
                      </div>
                    </Show>
                  </section>
                </div>

                <Show when={(dash().by_binding?.length ?? 0) > 0}>
                  <section class="card opt-section">
                    <h3>By Role &amp; Tier / Binding</h3>
                    <div class="table-wrap">
                      <table class="data-table">
                        <thead>
                          <tr>
                            <th>Role</th>
                            <th>Binding</th>
                            <th>Tier</th>
                            <th>Provider / Model</th>
                            <th>Runs</th>
                            <th>Cache Hit %</th>
                            <th>In / Out</th>
                            <th>Cost-Eq</th>
                            <th>Cold resumes</th>
                          </tr>
                        </thead>
                        <tbody>
                          <For each={dash().by_binding ?? []}>
                            {(b) => {
                              const hitPct =
                                b.input_tokens > 0
                                  ? Math.min(
                                      100,
                                      (b.cached_tokens / b.input_tokens) * 100
                                    )
                                  : 0;
                              return (
                                <tr>
                                  <td>
                                    <span class="role">@{b.role}</span>
                                  </td>
                                  <td>
                                    <code>{b.binding_id}</code>
                                  </td>
                                  <td>
                                    <Show when={b.tier} fallback={<span class="muted">—</span>}>
                                      {(t) => <span class="pill tier-pill">{t()}</span>}
                                    </Show>
                                  </td>
                                  <td class="muted">
                                    {b.provider}
                                    {b.model ? ` / ${b.model}` : ""}
                                  </td>
                                  <td>{b.runs}</td>
                                  <td>{hitPct.toFixed(1)}%</td>
                                  <td>
                                    {b.input_tokens.toLocaleString()} /{" "}
                                    {b.output_tokens.toLocaleString()}
                                  </td>
                                  <td>${b.cost_equivalent_usd.toFixed(4)}</td>
                                  <td class="muted">
                                    {(b.cold_resume_count ?? 0) > 0
                                      ? `${b.cold_resume_count} · ~${Math.round(
                                          (b.cold_resume_est_prefill_tokens ?? 0) / 1000
                                        )}k prefill`
                                      : "—"}
                                  </td>
                                </tr>
                              );
                            }}
                          </For>
                        </tbody>
                      </table>
                    </div>
                  </section>
                </Show>

                <section class="card opt-section">
                  <h3>Recent Dispatches</h3>
                  <Show
                    when={dash().recent_runs.length > 0}
                    fallback={
                      <p class="muted">
                        Dispatch an agent turn to see live packet &amp; token
                        telemetry.
                      </p>
                    }
                  >
                    <div class="table-wrap">
                      <table class="data-table">
                        <thead>
                          <tr>
                            <th>Msg</th>
                            <th>Role</th>
                            <th>Node</th>
                            <th>In / Out / Cached</th>
                            <th>Packet Chars</th>
                            <th>Saved Est.</th>
                            <th>Flags</th>
                          </tr>
                        </thead>
                        <tbody>
                          <For each={dash().recent_runs}>
                            {(run) => (
                              <tr>
                                <td>
                                  <Show
                                    when={run.message_id}
                                    fallback={<span class="muted">-</span>}
                                  >
                                    {(mid) => (
                                      <button
                                        type="button"
                                        class="id-btn"
                                        onClick={() => props.onCiteId(mid())}
                                      >
                                        #{mid()}
                                      </button>
                                    )}
                                  </Show>
                                </td>
                                <td>
                                  <span class="role">@{run.role}</span>{" "}
                                  <span class="pill muted">
                                    {run.session_mode}
                                  </span>
                                </td>
                                <td>
                                  <span class="pill muted">
                                    {run.runner_node}
                                  </span>
                                </td>
                                <td>
                                  {run.input_tokens} / {run.output_tokens} /{" "}
                                  {run.cached_tokens}
                                </td>
                                <td>
                                  {run.chars_before} → {run.chars_after}
                                </td>
                                <td>{run.saved_tokens_estimate}</td>
                                <td>
                                  <div class="flag-pills">
                                    <Show when={run.cache_prefix_reused}>
                                      <span class="pill ok-pill">
                                        cache-stable
                                      </span>
                                    </Show>
                                    <Show when={run.external_plugin_used}>
                                      <span class="pill model-pill">
                                        plugin
                                      </span>
                                    </Show>
                                    <Show when={run.external_plugin_fallback}>
                                      <span class="pill verdict">
                                        plugin-fallback
                                      </span>
                                    </Show>
                                    <Show when={(run.delegation_depth ?? 0) > 0}>
                                      <span class="pill provenance-pill">
                                        d{run.delegation_depth}
                                        <Show when={run.delegated_by_message_id}>
                                          {(pid) => ` ← #${pid()}`}
                                        </Show>
                                      </span>
                                    </Show>
                                  </div>
                                </td>
                              </tr>
                            )}
                          </For>
                        </tbody>
                      </table>
                    </div>
                  </Show>
                </section>
              </>
            );
          }}
        </Show>
      </Show>

      <Show when={subTab() === "pipeline"}>
        <form class="card opt-form" onSubmit={saveConfig}>
          <div class="opt-section-hdr">
            <h3>Built-In OSS Optimization Stages</h3>
            <Show when={configView()}>
              {(v) => (
                <span class="muted mono-small">{v().config_path}</span>
              )}
            </Show>
          </div>

          <div class="form-grid">
            <label>
              <span>Max Thread Turns (0 = unlimited)</span>
              <input
                type="number"
                min="0"
                value={maxThreadTurns()}
                onInput={(e) => setMaxThreadTurns(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Stepped Window Jump (`thread_step`)</span>
              <input
                type="number"
                min="1"
                value={threadStep()}
                onInput={(e) => setThreadStep(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Max Tool / Diff Output Chars</span>
              <input
                type="number"
                min="0"
                value={maxToolChars()}
                onInput={(e) => setMaxToolChars(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Max Packet Chars (0 = 6x tool chars)</span>
              <input
                type="number"
                min="0"
                value={maxPacketChars()}
                onInput={(e) => setMaxPacketChars(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Diff Context Lines Kept</span>
              <input
                type="number"
                min="0"
                value={diffContextLines()}
                onInput={(e) => setDiffContextLines(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Daily Token Budget (blank = off)</span>
              <input
                type="number"
                min="0"
                placeholder="e.g. 500000"
                value={dailyBudget()}
                onInput={(e) => setDailyBudget(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Budget Warning Threshold (%)</span>
              <input
                type="number"
                min="0"
                max="100"
                value={budgetWarnPct()}
                onInput={(e) => setBudgetWarnPct(e.currentTarget.value)}
              />
            </label>
          </div>

          <div class="checkbox-grid">
            <label class="checkbox-inline">
              <input
                type="checkbox"
                checked={enableRefDedup()}
                onChange={(e) => setEnableRefDedup(e.currentTarget.checked)}
              />
              <span>Deduplicate repeated #IDs in same packet</span>
            </label>
            <label class="checkbox-inline">
              <input
                type="checkbox"
                checked={enableSessionRefDedup()}
                onChange={(e) =>
                  setEnableSessionRefDedup(e.currentTarget.checked)
                }
              />
              <span>Elide unchanged #IDs already in live Continue session</span>
            </label>
            <label class="checkbox-inline">
              <input
                type="checkbox"
                checked={enableDiffCompaction()}
                onChange={(e) =>
                  setEnableDiffCompaction(e.currentTarget.checked)
                }
              />
              <span>Diff-only compaction (strip index/context &amp; file dumps)</span>
            </label>
            <label class="checkbox-inline">
              <input
                type="checkbox"
                checked={enableToolCompaction()}
                onChange={(e) =>
                  setEnableToolCompaction(e.currentTarget.checked)
                }
              />
              <span>Strip ANSI escapes &amp; compact oversized tool fences</span>
            </label>
          </div>

          <hr class="opt-divider" />

          <div class="opt-section-hdr">
            <h3>Proprietary / External Stdio Plugin Hook</h3>
            <button
              type="button"
              class="secondary compact-btn"
              onClick={() => void probePlugin()}
              disabled={probing()}
            >
              {probing() ? "Probing..." : "Probe Plugin (optimizer/info)"}
            </button>
          </div>

          <div class="form-grid">
            <label class="span-2">
              <span>External Command (`external_plugin_cmd`)</span>
              <input
                type="text"
                placeholder="e.g. python3 /path/to/my_optimizer.py"
                value={pluginCmdText()}
                onInput={(e) => setPluginCmdText(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Plugin Timeout (ms)</span>
              <input
                type="number"
                min="50"
                value={pluginTimeoutMs()}
                onInput={(e) => setPluginTimeoutMs(e.currentTarget.value)}
              />
            </label>
            <label class="checkbox-inline align-end">
              <input
                type="checkbox"
                checked={pluginFailOpen()}
                onChange={(e) => setPluginFailOpen(e.currentTarget.checked)}
              />
              <span>Fail-open on plugin error/timeout</span>
            </label>
          </div>

          <label class="full-field">
            <span>Plugin Environment Variables (`KEY=VALUE` per line)</span>
            <textarea
              rows={2}
              placeholder="ARGS0_OPT_MODE=aggressive"
              value={pluginEnvText()}
              onInput={(e) => setPluginEnvText(e.currentTarget.value)}
            />
          </label>

          <Show when={probeResult()}>
            {(pr) => (
              <div class={pr().ok ? "alert-ok" : "alert-err"}>
                <Show
                  when={pr().ok && pr().info}
                  fallback={
                    <span>
                      Probe failed ({pr().latency_ms} ms):{" "}
                      {pr().error ?? "unknown error"}
                    </span>
                  }
                >
                  {(info) => (
                    <div>
                      <strong>
                        {info().name ?? "external-plugin"}{" "}
                        {info().version ? `v${info().version}` : ""}
                      </strong>{" "}
                      ({pr().latency_ms} ms) · protocol{" "}
                      {info().protocol_version ?? (info().legacy ? "legacy" : "1.0")}
                      <Show when={info().capabilities.length > 0}>
                        <span>
                          {" "}
                          · capabilities: {info().capabilities.join(", ")}
                        </span>
                      </Show>
                      <Show when={info().description}>
                        <div class="muted">{info().description}</div>
                      </Show>
                    </div>
                  )}
                </Show>
              </div>
            )}
          </Show>

          <details class="protocol-box">
            <summary>Stdio JSON-RPC 2.0 Plugin Protocol Reference</summary>
            <pre class="tool-io">{`# 1. Probe (stdin line):
{"jsonrpc":"2.0","id":1,"method":"optimizer/info","params":{"protocol_version":"1.0"}}
# stdout line:
{"jsonrpc":"2.0","id":1,"result":{"name":"my-opt","version":"0.1.0","protocol_version":"1.0","capabilities":["semantic-prune"]}}

# 2. Optimize (stdin line):
{"jsonrpc":"2.0","id":2,"method":"optimizer/optimize","params":{"protocol_version":"1.0","context":{...},"packet":{...}}}
# stdout line:
{"jsonrpc":"2.0","id":2,"result":{"packet":{...},"notes":"pruned 320 chars"}}`}</pre>
          </details>

          <Show when={cfgErr()}>
            {(e) => <div class="alert-err">{e()}</div>}
          </Show>
          <Show when={cfgMsg()}>
            {(m) => <div class="alert-ok">{m()}</div>}
          </Show>

          <div class="form-actions">
            <button type="submit" class="primary" disabled={cfgSaving()}>
              {cfgSaving() ? "Saving..." : "Save Optimizer Config"}
            </button>
          </div>
        </form>
      </Show>

      <Show when={subTab() === "lab"}>
        <form class="card opt-form" onSubmit={runDryRun}>
          <div class="opt-section-hdr">
            <h3>Dry-Run Optimization Lab</h3>
            <button
              type="button"
              class="secondary compact-btn"
              onClick={() =>
                setLabTurnsText(
                  Array.from({ length: 10 }, (_, i) =>
                    `${i % 2 === 0 ? "user" : "assistant"}: Sample turn #${i + 1}`
                  ).join("\n")
                )
              }
            >
              Fill 10 Sample Turns
            </button>
          </div>

          <div class="form-grid">
            <label>
              <span>Role Profile (optional)</span>
              <select
                value={labRole()}
                onChange={(e) => setLabRole(e.currentTarget.value)}
              >
                <option value="">Custom / Raw</option>
                <For each={props.roles}>
                  {(r) => <option value={r.name}>@{r.name}</option>}
                </For>
              </select>
            </label>
            <label>
              <span>Cite #IDs (comma-separated, optional)</span>
              <input
                type="text"
                placeholder="e.g. 3, 7"
                value={labRefs()}
                onInput={(e) => setLabRefs(e.currentTarget.value)}
              />
            </label>
            <label class="checkbox-inline align-end">
              <input
                type="checkbox"
                checked={labIncludeSys()}
                onChange={(e) => setLabIncludeSys(e.currentTarget.checked)}
              />
              <span>Include system prompt (`include_system`)</span>
            </label>
          </div>

          <label class="full-field">
            <span>System Prompt Override (optional)</span>
            <textarea
              rows={2}
              value={labSysPrompt()}
              onInput={(e) => setLabSysPrompt(e.currentTarget.value)}
            />
          </label>

          <label class="full-field">
            <span>User Prompt / Packet Input</span>
            <textarea
              rows={5}
              value={labUserPrompt()}
              onInput={(e) => setLabUserPrompt(e.currentTarget.value)}
            />
          </label>

          <label class="full-field">
            <span>History Turns (`role: content` lines or JSON array)</span>
            <textarea
              rows={3}
              placeholder="user: Step 1&#10;assistant: Done"
              value={labTurnsText()}
              onInput={(e) => setLabTurnsText(e.currentTarget.value)}
            />
          </label>

          <Show when={labErr()}>
            {(e) => <div class="alert-err">{e()}</div>}
          </Show>

          <div class="form-actions">
            <button type="submit" class="primary" disabled={labBusy()}>
              {labBusy() ? "Running..." : "Run Pipeline Dry-Run"}
            </button>
          </div>
        </form>

        <Show when={labResult()}>
          {(res) => {
            const rep = () => res().report;
            return (
              <section class="card opt-section">
                <div class="opt-section-hdr">
                  <h3>Dry-Run Result</h3>
                  <div class="flag-pills">
                    <span class="pill ok-pill">
                      {rep().chars_before} → {rep().chars_after} chars
                    </span>
                    <span class="pill model-pill">
                      -{rep().saved_tokens_estimate} est. tokens
                    </span>
                    <Show when={rep().cache_prefix_hash}>
                      {(h) => (
                        <span class="pill muted">prefix:{h()}</span>
                      )}
                    </Show>
                  </div>
                </div>

                <div class="table-wrap">
                  <table class="data-table">
                    <thead>
                      <tr>
                        <th>Stage</th>
                        <th>Before → After</th>
                        <th>Saved</th>
                        <th>ms</th>
                        <th>Notes / Status</th>
                      </tr>
                    </thead>
                    <tbody>
                      <For each={rep().stage_metrics}>
                        {(st) => (
                          <tr>
                            <td class="mono-small">{st.name}</td>
                            <td>
                              {st.chars_before} → {st.chars_after}
                            </td>
                            <td>{st.chars_saved}</td>
                            <td>{st.duration_ms}</td>
                            <td>
                              <Show when={st.error}>
                                {(err) => (
                                  <span class="danger-text">{err()}</span>
                                )}
                              </Show>
                              <Show when={!st.error}>
                                <span class="muted">{st.notes ?? "ok"}</span>
                              </Show>
                            </td>
                          </tr>
                        )}
                      </For>
                    </tbody>
                  </table>
                </div>

                <details class="protocol-box" open>
                  <summary>
                    Rendered Prompt After Optimization (
                    {res().rendered_prompt_after.length} chars)
                  </summary>
                  <pre class="card-body">{res().rendered_prompt_after}</pre>
                </details>
              </section>
            );
          }}
        </Show>
      </Show>
    </div>
  );
}
