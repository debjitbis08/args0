import {
  createEffect,
  createSignal,
  For,
  on,
  onCleanup,
  Show,
} from "solid-js";
import { Lamp, type LampColor } from "../ui";
import type {
  CheckLogEvent,
  CheckStaleReason,
  ChecksReadiness,
  CheckRun,
  CheckState,
  CheckUpdatedEvent,
  CheckView,
  ChecksSummary,
  WorktreeChecksView,
} from "../types";
import { onServerEvent } from "../utils/serverEvents";
import { authorizedFetch, setApiToken } from "../utils/apiAuth";

/** Max live log lines kept client-side per expanded run. */
const MAX_LIVE_LINES = 2000;
/** Lines of failing output quoted into a "Fix with @Coder" prompt. */
const FIX_PROMPT_TAIL_LINES = 60;

const STATE_LABEL: Record<CheckState, string> = {
  "never-run": "not run",
  queued: "queued",
  running: "running",
  passed: "passed",
  failed: "failed",
  stale: "stale",
};

const STALE_REASON_LABEL: Record<CheckStaleReason, string> = {
  "tree-changed": "files changed since",
  "tree-unknown": "tree unknown",
  "definition-changed": "check definition changed",
};

export {
  fetchChecksReadiness,
  readinessKey,
  readinessNeedsConfirm,
} from "../utils/checksReadiness";

function formatDuration(ms?: number | null): string {
  if (ms === null || ms === undefined) return "";
  if (ms < 1000) return `${ms}ms`;
  const s = ms / 1000;
  if (s < 60) return `${s.toFixed(1)}s`;
  const m = Math.floor(s / 60);
  return `${m}m ${Math.round(s - m * 60)}s`;
}

function formatAgo(ms?: number | null): string {
  if (!ms) return "";
  const diff = Math.max(0, Date.now() - ms);
  if (diff < 60_000) return "just now";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)}m ago`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)}h ago`;
  return new Date(ms).toLocaleDateString();
}

function stateClass(state: CheckState, latest?: CheckRun | null): string {
  if (state === "stale") {
    return latest?.status === "passed" ? "stale-pass" : "stale-fail";
  }
  return state;
}

function stateLamp(state: CheckState, latest?: CheckRun | null): {
  color: LampColor;
  on: boolean;
  blink: boolean;
} {
  switch (stateClass(state, latest)) {
    case "passed":
      return { color: "green", on: true, blink: false };
    case "failed":
      return { color: "red", on: true, blink: false };
    case "running":
    case "queued":
      return { color: "blue", on: true, blink: true };
    case "stale-pass":
      return { color: "green", on: false, blink: false };
    case "stale-fail":
      return { color: "red", on: false, blink: false };
    default:
      return { color: "neutral", on: false, blink: false };
  }
}

function tailLines(text: string, n: number): string {
  const lines = text.replace(/\n+$/, "").split("\n");
  return lines.slice(Math.max(0, lines.length - n)).join("\n");
}

export function buildCheckFixPrompt(
  coderRole: string,
  worktree: string,
  run: CheckRun
): string {
  const exit =
    run.exit_code !== null && run.exit_code !== undefined
      ? `exit code ${run.exit_code}`
      : run.status;
  const tail = tailLines(run.output || "", FIX_PROMPT_TAIL_LINES);
  return [
    `@${coderRole} The \`${run.name}\` check (\`${run.cmd}\`) ${
      run.status === "timed-out" ? "timed out" : "failed"
    } (${exit}) in worktree \`${worktree}\`.`,
    "Please fix the root cause (do not weaken tests or assertions), then re-run it with the `check_run` tool.",
    "",
    "Output tail:",
    "```",
    tail || "(no output)",
    "```",
  ].join("\n");
}

export default function ChecksStrip(props: {
  slug: string;
  /** Changing this value re-snapshots the worktree and refreshes freshness. */
  refreshKey?: unknown;
  coderRole?: string;
  onReadiness?: (readiness: ChecksReadiness) => void;
  onFixFailure?: (prompt: string) => void;
  onNotice?: (msg: string) => void;
}) {
  const [view, setView] = createSignal<WorktreeChecksView | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [openLogName, setOpenLogName] = createSignal<string | null>(null);
  const [logRunId, setLogRunId] = createSignal<string | null>(null);
  const [logText, setLogText] = createSignal("");
  const [logLoading, setLogLoading] = createSignal(false);
  const [authRequired, setAuthRequired] = createSignal(false);
  const [tokenInput, setTokenInput] = createSignal("");
  let logEl: HTMLPreElement | undefined;
  let refreshTimer: ReturnType<typeof setTimeout> | undefined;
  let loadGen = 0;

  const coderRole = () => props.coderRole?.trim() || "Coder";

  const load = async () => {
    const slug = props.slug;
    if (!slug) return;
    const gen = ++loadGen;
    setLoading(true);
    try {
      const res = await authorizedFetch(
        `/api/worktrees/${encodeURIComponent(slug)}/checks`
      );
      if (gen !== loadGen) return;
      if (!res.ok) {
        if (res.status === 401) setAuthRequired(true);
        const msg = (await res.text()) || `HTTP ${res.status}`;
        setError(msg);
        setView(null);
        props.onReadiness?.({ kind: "unavailable", error: msg });
        return;
      }
      const data: WorktreeChecksView = await res.json();
      if (gen !== loadGen) return;
      setAuthRequired(false);
      setError(null);
      setView(data);
      props.onReadiness?.(
        data.checks.length > 0
          ? { kind: "summary", summary: data.summary }
          : { kind: "none" }
      );
    } catch (err) {
      if (gen === loadGen) {
        setError(String(err));
        setView(null);
        props.onReadiness?.({ kind: "unavailable", error: String(err) });
      }
    } finally {
      if (gen === loadGen) setLoading(false);
    }
  };

  const scheduleRefresh = (delay = 250) => {
    if (refreshTimer) clearTimeout(refreshTimer);
    refreshTimer = setTimeout(() => void load(), delay);
  };

  const scrollLogToEnd = () => {
    queueMicrotask(() => {
      if (logEl) logEl.scrollTop = logEl.scrollHeight;
    });
  };

  const loadLog = async (runId: string) => {
    setLogRunId(runId);
    setLogLoading(true);
    try {
      const res = await authorizedFetch(`/api/checks/runs/${encodeURIComponent(runId)}`);
      if (logRunId() !== runId) return;
      if (!res.ok) {
        if (res.status === 401) setAuthRequired(true);
        setLogText((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const run: CheckRun = await res.json();
      if (logRunId() !== runId) return;
      setAuthRequired(false);
      setLogText(run.output || "(no output yet)");
      scrollLogToEnd();
    } finally {
      if (logRunId() === runId) setLogLoading(false);
    }
  };

  createEffect(
    on(
      () => props.slug,
      () => {
        setView(null);
        setOpenLogName(null);
        setLogRunId(null);
        setLogText("");
        props.onReadiness?.({ kind: "loading" });
        void load();
      }
    )
  );

  createEffect(
    on(
      () => props.refreshKey,
      () => scheduleRefresh(0),
      { defer: true }
    )
  );

  const unsubscribe = onServerEvent((ev) => {
    if (ev.type === "check_updated") {
      const run = (ev as unknown as CheckUpdatedEvent).run;
      if (run.worktree !== props.slug) return;
      scheduleRefresh(run.status === "running" || run.status === "queued" ? 100 : 250);
      if (
        openLogName() === run.name &&
        logRunId() !== run.id &&
        (run.status === "queued" || run.status === "running")
      ) {
        // A new run of the open check started: follow it.
        setLogRunId(run.id);
        setLogText("");
      }
      if (
        logRunId() === run.id &&
        run.status !== "running" &&
        run.status !== "queued"
      ) {
        // Reload the persisted bounded log once finished.
        void loadLog(run.id);
      }
    } else if (ev.type === "check_log") {
      const log = ev as unknown as CheckLogEvent;
      if (log.run_id !== logRunId() || !Array.isArray(log.lines)) return;
      setLogText((prev) => {
        const base = prev === "(no output yet)" ? "" : prev;
        const merged = base + log.lines.join("\n") + "\n";
        const lines = merged.split("\n");
        return lines.length > MAX_LIVE_LINES
          ? lines.slice(lines.length - MAX_LIVE_LINES).join("\n")
          : merged;
      });
      scrollLogToEnd();
    } else if (ev.type === "checks_config_updated") {
      scheduleRefresh(0);
    } else if (ev.type === "checks_auth" && ev.authorized === true && !view()) {
      scheduleRefresh(0);
    }
  });

  onCleanup(() => {
    unsubscribe();
    if (refreshTimer) clearTimeout(refreshTimer);
  });

  const runChecks = async (names: string[]) => {
    setBusy(true);
    setError(null);
    try {
      const res = await authorizedFetch(
        `/api/worktrees/${encodeURIComponent(props.slug)}/checks/run`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ names }),
        }
      );
      if (!res.ok) {
        if (res.status === 401) setAuthRequired(true);
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setAuthRequired(false);
      const data: { runs: CheckRun[] } = await res.json();
      const open = openLogName();
      const followed = data.runs.find((r) => r.name === open);
      if (followed) {
        setLogRunId(followed.id);
        setLogText("");
      }
      await load();
    } finally {
      setBusy(false);
    }
  };

  const cancelRun = async (runId: string) => {
    const res = await authorizedFetch(
      `/api/checks/runs/${encodeURIComponent(runId)}/cancel`,
      { method: "POST" }
    );
    if (!res.ok && res.status !== 404) {
      if (res.status === 401) setAuthRequired(true);
      setError((await res.text()) || `HTTP ${res.status}`);
    }
  };

  const toggleLog = (c: CheckView) => {
    if (openLogName() === c.spec.name) {
      setOpenLogName(null);
      setLogRunId(null);
      setLogText("");
      return;
    }
    setOpenLogName(c.spec.name);
    setLogText("");
    if (c.latest) {
      void loadLog(c.latest.id);
    } else {
      setLogRunId(null);
    }
  };

  const fixFailure = async (c: CheckView) => {
    if (!c.latest || !props.onFixFailure) return;
    const res = await authorizedFetch(
      `/api/checks/runs/${encodeURIComponent(c.latest.id)}`
    );
    if (res.status === 401) setAuthRequired(true);
    const run: CheckRun = res.ok ? await res.json() : c.latest;
    props.onFixFailure(buildCheckFixPrompt(coderRole(), props.slug, run));
  };

  const saveAuthToken = (e: Event) => {
    e.preventDefault();
    const trimmed = tokenInput().trim();
    if (!trimmed) return;
    setApiToken(trimmed);
    setTokenInput("");
    setAuthRequired(false);
    setError(null);
    void load();
  };

  const activeRunIds = () =>
    (view()?.checks ?? [])
      .filter((c) => c.state === "running" || c.state === "queued")
      .map((c) => c.latest?.id)
      .filter((id): id is string => Boolean(id));

  const summaryText = (s: ChecksSummary): string => {
    if (s.running > 0) return `${s.running} running`;
    if (s.ready) {
      return s.required > 0
        ? "All required checks pass on the current tree"
        : "No required checks";
    }
    return `${s.blocking.length} required check${
      s.blocking.length === 1 ? "" : "s"
    } not passing on the current tree`;
  };

  return (
    <div class="card checks-strip">
      <div class="checks-hdr">
        <strong>Checks</strong>
        <Show when={view()?.checks.length}>
          <Show when={view()?.summary}>
            {(s) => (
              <span
                class={`pill checks-summary-pill ${
                  s().running > 0 ? "running" : s().ready ? "ok-pill" : "verdict"
                }`}
                title={
                  s().blocking.length
                    ? `Blocking: ${s().blocking.join(", ")}`
                    : undefined
                }
              >
                {summaryText(s())}
              </span>
            )}
          </Show>
        </Show>
        <Show when={view()?.tree_sha}>
          {(sha) => (
            <span class="mono-small muted" title={`Current tree ${sha()}`}>
              tree {sha().slice(0, 8)}
            </span>
          )}
        </Show>
        <div class="checks-hdr-actions">
          <Show when={activeRunIds().length > 0}>
            <button
              type="button"
              class="compact-btn"
              onClick={() => activeRunIds().forEach((id) => void cancelRun(id))}
            >
              Cancel all
            </button>
          </Show>
          <Show when={(view()?.checks.length ?? 0) > 0}>
            <button
              type="button"
              class="compact-btn primary"
              disabled={busy()}
              onClick={() => void runChecks([])}
            >
              Run all
            </button>
          </Show>
          <button
            type="button"
            class="compact-btn"
            disabled={loading()}
            title="Re-snapshot the worktree and refresh check freshness"
            onClick={() => void load()}
          >
            ↻
          </button>
        </div>
      </div>

      <Show when={error()}>{(err) => <div class="banner-err">{err()}</div>}</Show>

      <Show when={authRequired()}>
        <form class="checks-auth-form" onSubmit={saveAuthToken}>
          <input
            type="password"
            class="checks-auth-input"
            placeholder="Paste API token from api.token (or open UI with ?token=…)"
            value={tokenInput()}
            onInput={(e) => setTokenInput(e.currentTarget.value)}
            aria-label="API authorization token"
          />
          <button
            type="submit"
            class="compact-btn primary"
            disabled={!tokenInput().trim()}
          >
            Save token
          </button>
        </form>
      </Show>

      <Show
        when={(view()?.checks.length ?? 0) > 0}
        fallback={
          <Show when={view() && !loading()}>
            <p class="muted checks-empty">
              No <code>[[checks]]</code> configured. Add deterministic
              verification commands to <code>.args0/config.toml</code>, e.g.
              <code class="checks-example">
                {'[[checks]]\nname = "test"\ncmd = "cargo test --workspace"'}
              </code>
            </p>
          </Show>
        }
      >
        <div class="checks-list">
          <For each={view()?.checks ?? []}>
            {(c) => {
              const isOpen = () => openLogName() === c.spec.name;
              const isActive = () =>
                c.state === "running" || c.state === "queued";
              const failedLike = () =>
                c.latest &&
                (c.latest.status === "failed" ||
                  c.latest.status === "timed-out" ||
                  c.latest.status === "error");
              return (
                <div class={`check-row check-${stateClass(c.state, c.latest)}`}>
                  <div class="check-row-main">
                    <Lamp
                      color={stateLamp(c.state, c.latest).color}
                      on={stateLamp(c.state, c.latest).on}
                      blink={stateLamp(c.state, c.latest).blink}
                    />
                    <span class="check-name" title={c.spec.description ?? c.spec.cmd}>
                      {c.spec.name}
                    </span>
                    <Show when={c.spec.required === false}>
                      <span class="pill muted">optional</span>
                    </Show>
                    <span class={`check-state check-state-${stateClass(c.state, c.latest)}`}>
                      {c.state === "stale" && c.latest
                        ? `${c.latest.status} · stale${
                            c.stale_reason
                              ? ` (${STALE_REASON_LABEL[c.stale_reason]})`
                              : ""
                          }`
                        : c.latest && c.state === "failed"
                        ? c.latest.status === "failed" &&
                          c.latest.exit_code !== null &&
                          c.latest.exit_code !== undefined
                          ? `failed (exit ${c.latest.exit_code})`
                          : c.latest.status
                        : STATE_LABEL[c.state]}
                    </span>
                    <code class="check-cmd mono-small" title={c.spec.cmd}>
                      {c.spec.cwd ? `${c.spec.cwd}$ ` : "$ "}
                      {c.spec.cmd}
                    </code>
                    <span class="check-meta muted">
                      <Show when={c.latest?.duration_ms !== undefined && c.latest?.duration_ms !== null}>
                        {formatDuration(c.latest?.duration_ms)}
                        {" · "}
                      </Show>
                      <Show when={c.latest?.finished_at}>
                        {formatAgo(c.latest?.finished_at)}
                      </Show>
                      <Show when={c.latest?.triggered_by && c.latest.triggered_by !== "user"}>
                        {" · "}
                        {c.latest?.triggered_by}
                      </Show>
                    </span>
                    <div class="check-actions">
                      <Show
                        when={isActive() && c.latest}
                        fallback={
                          <button
                            type="button"
                            class="link-btn"
                            disabled={busy()}
                            onClick={() => void runChecks([c.spec.name])}
                          >
                            {c.state === "never-run" ? "Run" : "Re-run"}
                          </button>
                        }
                      >
                        <button
                          type="button"
                          class="link-btn"
                          onClick={() => void cancelRun(c.latest!.id)}
                        >
                          Cancel
                        </button>
                      </Show>
                      <Show when={c.latest}>
                        <button
                          type="button"
                          class="link-btn"
                          aria-expanded={isOpen()}
                          onClick={() => toggleLog(c)}
                        >
                          {isOpen() ? "Hide log" : "Log"}
                        </button>
                      </Show>
                      <Show when={failedLike() && !c.stale && props.onFixFailure}>
                        <button
                          type="button"
                          class="link-btn"
                          onClick={() => void fixFailure(c)}
                        >
                          Fix with @{coderRole()}
                        </button>
                      </Show>
                    </div>
                  </div>
                  <Show when={c.latest?.error && !isActive()}>
                    <div class="check-error mono-small">{c.latest?.error}</div>
                  </Show>
                  <Show when={isOpen()}>
                    <pre
                      class="check-log"
                      ref={(el) => (logEl = el)}
                      aria-live="polite"
                    >
                      {logLoading() && !logText() ? "Loading log…" : logText()}
                    </pre>
                  </Show>
                </div>
              );
            }}
          </For>
        </div>
      </Show>
    </div>
  );
}
