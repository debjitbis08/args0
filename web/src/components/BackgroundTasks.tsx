import {
  createEffect,
  createSignal,
  For,
  on,
  onCleanup,
  Show,
} from "solid-js";
import type {
  BackgroundView,
  CheckLogEvent,
  CheckRun,
  CheckUpdatedEvent,
} from "../types";
import { onServerEvent } from "../utils/serverEvents";
import { authorizedFetch } from "../utils/apiAuth";
import { formatElapsed, mergeLogSnapshot, taskLabel } from "../utils/backgroundTasks";

/** Max live log lines kept client-side for the expanded task. */
const MAX_LIVE_LINES = 1000;
/** Finished jobs stay listed this long after finishing. */
const RECENT_WINDOW_MS = 30 * 60_000;
/**
 * Running background work for the active thread's worktree: `job_run` jobs (including
 * ones awaiting approval) and queued/running checks, including detached `check_run`s
 * whose results arrive later as follow-up messages. Recently finished jobs stay listed
 * briefly so their outcome is visible without opening the Review Console.
 */
export default function BackgroundTasks(props: { slug: string | null }) {
  const [view, setView] = createSignal<BackgroundView | null>(null);
  const [collapsed, setCollapsed] = createSignal(false);
  const [now, setNow] = createSignal(Date.now());
  const [openRunId, setOpenRunId] = createSignal<string | null>(null);
  const [logText, setLogText] = createSignal("");
  let refreshTimer: ReturnType<typeof setTimeout> | undefined;
  let loadGen = 0;
  /** Bumped whenever the open log changes or is reloaded; stale fetches check it. */
  let logLoadGen = 0;
  /** True while a log snapshot is being fetched; streamed lines are buffered meanwhile. */
  let logLoading = false;
  let bufferedLines: string[] = [];
  let logEl: HTMLPreElement | undefined;

  const load = async () => {
    const slug = props.slug;
    const gen = ++loadGen;
    if (!slug) {
      setView(null);
      return;
    }
    try {
      const res = await authorizedFetch(
        `/api/worktrees/${encodeURIComponent(slug)}/background`
      );
      if (gen !== loadGen || props.slug !== slug || !res.ok) return;
      const body = (await res.json()) as BackgroundView;
      if (gen !== loadGen || props.slug !== slug) return;
      setView(body);
    } catch {
      /* transient: the next event or slug change retries */
    }
  };

  const scheduleRefresh = (delay = 150) => {
    if (refreshTimer) clearTimeout(refreshTimer);
    refreshTimer = setTimeout(() => void load(), delay);
  };

  const scrollLogToEnd = () =>
    queueMicrotask(() => {
      if (logEl) logEl.scrollTop = logEl.scrollHeight;
    });

  const resetLogStream = () => {
    logLoading = false;
    bufferedLines = [];
  };

  const loadLog = async (runId: string) => {
    const gen = ++logLoadGen;
    logLoading = true;
    bufferedLines = [];
    const stale = () => gen !== logLoadGen || openRunId() !== runId;
    try {
      const res = await authorizedFetch(`/api/checks/runs/${encodeURIComponent(runId)}`);
      if (stale()) return;
      if (!res.ok) {
        const text = await res.text();
        if (stale()) return;
        setLogText(text || `HTTP ${res.status}`);
        return;
      }
      const run: CheckRun = await res.json();
      if (stale()) return;
      if (run.status !== "running" && run.status !== "queued") {
        // Final output is authoritative; anything streamed meanwhile is already in it.
        setLogText(run.output || "(no output yet)");
      } else {
        const merged = mergeLogSnapshot(run.output ?? "", bufferedLines, MAX_LIVE_LINES);
        setLogText(merged || "(no output yet)");
      }
      scrollLogToEnd();
    } catch {
      if (!stale()) setLogText("Failed to load log.");
    } finally {
      if (gen === logLoadGen) resetLogStream();
    }
  };

  const toggleLog = (runId: string) => {
    if (openRunId() === runId) {
      logLoadGen++;
      resetLogStream();
      setOpenRunId(null);
      setLogText("");
      return;
    }
    logLoadGen++;
    resetLogStream();
    setOpenRunId(runId);
    setLogText("Loading log…");
    void loadLog(runId);
  };

  /** Refetches everything after events may have been missed (reconnect, lag, auth). */
  const resync = () => {
    scheduleRefresh(0);
    const runId = openRunId();
    if (runId) void loadLog(runId);
  };

  const cancel = async (runId: string) => {
    await authorizedFetch(`/api/checks/runs/${encodeURIComponent(runId)}/cancel`, {
      method: "POST",
    });
  };

  createEffect(
    on(
      () => props.slug,
      () => {
        if (refreshTimer) clearTimeout(refreshTimer);
        refreshTimer = undefined;
        logLoadGen++;
        resetLogStream();
        setView(null);
        setOpenRunId(null);
        setLogText("");
        void load();
      }
    )
  );

  const unsubscribe = onServerEvent((ev) => {
    if (ev.type === "check_updated") {
      const run = (ev as unknown as CheckUpdatedEvent).run;
      if (run.worktree !== props.slug) return;
      scheduleRefresh();
      if (openRunId() === run.id && run.status !== "running" && run.status !== "queued") {
        void loadLog(run.id);
      }
    } else if (ev.type === "jobs_changed") {
      if ((ev as { worktree?: string }).worktree === props.slug) scheduleRefresh();
    } else if (
      ev.type === "snapshot" ||
      ev.type === "sync_pending" ||
      (ev.type === "checks_auth" && (ev as { authorized?: unknown }).authorized === true)
    ) {
      resync();
    } else if (ev.type === "check_log") {
      const log = ev as unknown as CheckLogEvent;
      if (log.run_id !== openRunId() || !Array.isArray(log.lines)) return;
      if (logLoading) {
        bufferedLines.push(...log.lines);
        if (bufferedLines.length > MAX_LIVE_LINES) {
          bufferedLines = bufferedLines.slice(bufferedLines.length - MAX_LIVE_LINES);
        }
        return;
      }
      setLogText((prev) => {
        const base = prev === "(no output yet)" || prev === "Loading log…" ? "" : prev;
        const lines = (base + log.lines.join("\n") + "\n").split("\n");
        return lines.slice(Math.max(0, lines.length - MAX_LIVE_LINES)).join("\n");
      });
      scrollLogToEnd();
    }
  });

  const recentJobs = () =>
    (view()?.recent_jobs ?? []).filter(
      (r) => r.finished_at && now() - r.finished_at < RECENT_WINDOW_MS
    );
  const runningCount = () =>
    (view()?.active.length ?? 0) + (view()?.pending.length ?? 0);
  const hasAnything = () => runningCount() > 0 || recentJobs().length > 0;

  // Tick elapsed timers only while something is listed.
  const ticker = setInterval(() => {
    if (hasAnything()) setNow(Date.now());
  }, 1000);

  onCleanup(() => {
    unsubscribe();
    clearInterval(ticker);
    if (refreshTimer) clearTimeout(refreshTimer);
  });

  const statusText = (r: CheckRun): string => {
    if (r.status === "running" && r.started_at) {
      return `running ${formatElapsed(now() - r.started_at)}`;
    }
    if (r.status === "failed" && r.exit_code !== null && r.exit_code !== undefined) {
      return `failed (exit ${r.exit_code})`;
    }
    return r.status;
  };

  const RunRow = (p: { run: CheckRun }) => {
    const label = () => taskLabel(p.run.name);
    const active = () => p.run.status === "running" || p.run.status === "queued";
    const finishedText = () => {
      const parts: string[] = [];
      if (p.run.duration_ms != null) parts.push(formatElapsed(p.run.duration_ms));
      if (p.run.finished_at) parts.push(`${formatElapsed(now() - p.run.finished_at)} ago`);
      return parts.join(" · ");
    };
    return (
      <div class={`bg-task bg-task-${p.run.status}`}>
        <div class="bg-task-main">
          <span class={`check-dot check-dot-${active() ? p.run.status : p.run.status === "passed" ? "passed" : "failed"}`} aria-hidden="true" />
          <span class="pill muted bg-task-kind">{label().kind}</span>
          <span class="bg-task-name">{label().name}</span>
          <span class="bg-task-status">{statusText(p.run)}</span>
          <code class="bg-task-cmd mono-small" title={p.run.cmd}>
            $ {p.run.cmd}
          </code>
          <span class="muted bg-task-meta">
            <Show when={!active()}>{finishedText()}</Show>
            <Show when={p.run.triggered_by && p.run.triggered_by !== "user"}>
              {!active() ? " · " : ""}
              {p.run.triggered_by}
            </Show>
          </span>
          <div class="bg-task-actions">
            <Show when={active()}>
              <button type="button" class="link-btn" onClick={() => void cancel(p.run.id)}>
                Cancel
              </button>
            </Show>
            <button
              type="button"
              class="link-btn"
              aria-expanded={openRunId() === p.run.id}
              onClick={() => toggleLog(p.run.id)}
            >
              {openRunId() === p.run.id ? "Hide log" : "Log"}
            </button>
          </div>
        </div>
        <Show when={p.run.error && !active()}>
          <div class="check-error mono-small">{p.run.error}</div>
        </Show>
        <Show when={openRunId() === p.run.id}>
          <pre class="check-log" ref={(el) => (logEl = el)} aria-live="polite">
            {logText()}
          </pre>
        </Show>
      </div>
    );
  };

  return (
    <Show when={hasAnything()}>
      <div class="background-tasks" aria-label="Background tasks">
        <div class="bg-tasks-hdr">
          <button
            type="button"
            class="link-btn bg-tasks-title"
            aria-expanded={!collapsed()}
            onClick={() => setCollapsed(!collapsed())}
          >
            {collapsed() ? "▸" : "▾"} Background
            {runningCount() > 0 ? ` (${runningCount()} running)` : ""}
          </button>
          <span class="muted">
            Results are sent back to the requesting agent when they finish.
          </span>
        </div>
        <Show when={!collapsed()}>
          <For each={view()?.pending ?? []}>
            {(p) => (
              <div class="bg-task bg-task-awaiting">
                <div class="bg-task-main">
                  <span class="check-dot check-dot-queued" aria-hidden="true" />
                  <span class="pill muted bg-task-kind">job</span>
                  <span class="bg-task-name">{taskLabel(p.name).name}</span>
                  <span class="bg-task-status">
                    awaiting approval · {formatElapsed(now() - p.created_at)}
                  </span>
                  <code class="bg-task-cmd mono-small" title={p.cmd}>
                    $ {p.cmd}
                  </code>
                </div>
              </div>
            )}
          </For>
          <For each={view()?.active ?? []}>{(r) => <RunRow run={r} />}</For>
          <For each={recentJobs()}>{(r) => <RunRow run={r} />}</For>
        </Show>
      </div>
    </Show>
  );
}
