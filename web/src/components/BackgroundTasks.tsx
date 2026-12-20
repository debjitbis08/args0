import {
  createEffect,
  createSignal,
  For,
  on,
  onCleanup,
  Show,
} from "solid-js";
import { Lamp } from "../ui";
import type {
  BackgroundView,
  CheckLogEvent,
  CheckRun,
  CheckUpdatedEvent,
} from "../types";
import { onServerEvent } from "../utils/serverEvents";
import { authorizedFetch } from "../utils/apiAuth";
import {
  backgroundHeaderSummary,
  filterVisibleRecentJobs,
  formatElapsed,
  mergeLogSnapshot,
  RECENT_JOB_WINDOW_MS,
  shortJobId,
  taskLabel,
} from "../utils/backgroundTasks";

/** Max live log lines kept client-side for the expanded task. */
const MAX_LIVE_LINES = 1000;
const DISMISSED_STORAGE_KEY = "args0.dismissedBackgroundJobs";
const MAX_DISMISSED_IDS = 200;

export type BackgroundSourceRef =
  | { kind: "message"; messageId: number }
  | { kind: "active_run"; runId: string }
  | null;

export interface BackgroundTasksProps {
  slug: string | null;
  lastInteractionAt?: number;
  resolveSourceRef?: (sourceRunId?: string | null) => BackgroundSourceRef;
  resolveResultRef?: (jobId: string) => { messageId: number } | null;
  onJumpToMessage?: (messageId: number) => void;
  onJumpToTail?: () => void;
}

function loadDismissedIds(): Set<string> {
  try {
    const raw = localStorage.getItem(DISMISSED_STORAGE_KEY);
    if (!raw) return new Set();
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed)) {
      return new Set(parsed.filter((x): x is string => typeof x === "string"));
    }
  } catch {
    /* ignore storage errors */
  }
  return new Set();
}

function saveDismissedIds(ids: ReadonlySet<string>): void {
  try {
    const arr = Array.from(ids);
    const trimmed =
      arr.length > MAX_DISMISSED_IDS
        ? arr.slice(arr.length - MAX_DISMISSED_IDS)
        : arr;
    localStorage.setItem(DISMISSED_STORAGE_KEY, JSON.stringify(trimmed));
  } catch {
    /* ignore storage errors */
  }
}

/**
 * Running background work for the active thread's worktree: `job_run` jobs (including
 * ones awaiting approval) and queued/running checks, including detached `check_run`s
 * whose results arrive later as follow-up messages. Recently finished jobs stay listed
 * briefly until dismissed, the user interacts, or the short window elapses.
 */
export default function BackgroundTasks(props: BackgroundTasksProps) {
  const [view, setView] = createSignal<BackgroundView | null>(null);
  const [collapsed, setCollapsed] = createSignal(false);
  const [now, setNow] = createSignal(Date.now());
  const [openRunId, setOpenRunId] = createSignal<string | null>(null);
  const [logText, setLogText] = createSignal("");
  const [dismissedIds, setDismissedIds] = createSignal<Set<string>>(
    loadDismissedIds()
  );
  let refreshTimer: ReturnType<typeof setTimeout> | undefined;
  let loadGen = 0;
  /** Bumped whenever the open log changes or is reloaded; stale fetches check it. */
  let logLoadGen = 0;
  /** True while a log snapshot is being fetched; streamed lines are buffered meanwhile. */
  let logLoading = false;
  let bufferedLines: string[] = [];
  let logEl: HTMLPreElement | undefined;

  const dismissJobs = (ids: readonly string[]) => {
    if (ids.length === 0) return;
    setDismissedIds((prev) => {
      const next = new Set(prev);
      for (const id of ids) next.add(id);
      saveDismissedIds(next);
      return next;
    });
    const curOpen = openRunId();
    if (curOpen && ids.includes(curOpen)) {
      logLoadGen++;
      resetLogStream();
      setOpenRunId(null);
      setLogText("");
    }
  };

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
    filterVisibleRecentJobs(view()?.recent_jobs ?? [], {
      now: now(),
      dismissedIds: dismissedIds(),
      openRunId: openRunId(),
      lastInteractionAt: props.lastInteractionAt,
      windowMs: RECENT_JOB_WINDOW_MS,
    });
  const awaitingCount = () => view()?.pending.length ?? 0;
  const activeCount = () => view()?.active.length ?? 0;
  const headerSummary = () =>
    backgroundHeaderSummary(awaitingCount(), activeCount());
  const hasAnything = () =>
    awaitingCount() > 0 || activeCount() > 0 || recentJobs().length > 0;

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

  const BackRef = (p: {
    jobId: string;
    triggeredBy?: string;
    sourceRunId?: string | null;
    finished?: boolean;
  }) => {
    const sourceRef = () => props.resolveSourceRef?.(p.sourceRunId) ?? null;
    const resultRef = () =>
      p.finished ? (props.resolveResultRef?.(p.jobId) ?? null) : null;
    return (
      <span class="bg-task-refs">
        <code class="bg-task-id mono-small" title={`Job ID: ${p.jobId}`}>
          {shortJobId(p.jobId)}
        </code>
        <Show when={p.triggeredBy && p.triggeredBy !== "user"}>
          <span class="muted">{p.triggeredBy}</span>
        </Show>
        <Show when={sourceRef()}>
          {(ref) => {
            const r = ref();
            if (r.kind === "message") {
              return (
                <button
                  type="button"
                  class="link-btn bg-task-ref-btn"
                  title={`Jump to originating message #${r.messageId}`}
                  onClick={() => props.onJumpToMessage?.(r.messageId)}
                >
                  #{r.messageId}
                </button>
              );
            }
            return (
              <button
                type="button"
                class="link-btn bg-task-ref-btn"
                title="Jump to active turn"
                onClick={() => props.onJumpToTail?.()}
              >
                active turn
              </button>
            );
          }}
        </Show>
        <Show when={resultRef()}>
          {(res) => (
            <button
              type="button"
              class="link-btn bg-task-ref-btn"
              title={`Jump to result message #${res().messageId}`}
              onClick={() => props.onJumpToMessage?.(res().messageId)}
            >
              → #{res().messageId}
            </button>
          )}
        </Show>
      </span>
    );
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
          <Lamp
            color={
              active()
                ? "blue"
                : p.run.status === "passed"
                  ? "green"
                  : "red"
            }
            on
            blink={active()}
          />
          <span class="pill muted bg-task-kind">{label().kind}</span>
          <span class="bg-task-name">{label().name}</span>
          <span class="bg-task-status">{statusText(p.run)}</span>
          <code class="bg-task-cmd mono-small" title={p.run.cmd}>
            $ {p.run.cmd}
          </code>
          <span class="muted bg-task-meta">
            <Show when={!active()}>{finishedText()}</Show>
          </span>
          <BackRef
            jobId={p.run.id}
            triggeredBy={p.run.triggered_by}
            sourceRunId={p.run.source_run_id}
            finished={!active()}
          />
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
            <Show when={!active()}>
              <button
                type="button"
                class="link-btn bg-task-dismiss"
                title="Dismiss finished job"
                aria-label={`Dismiss ${label().name}`}
                onClick={() => dismissJobs([p.run.id])}
              >
                ×
              </button>
            </Show>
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
            {headerSummary() ? ` (${headerSummary()})` : ""}
          </button>
          <span class="muted">
            Results are sent back to the requesting agent when they finish.
          </span>
          <Show when={recentJobs().length > 0}>
            <button
              type="button"
              class="link-btn bg-tasks-clear"
              onClick={() => dismissJobs(recentJobs().map((r) => r.id))}
            >
              Clear finished
            </button>
          </Show>
        </div>
        <Show when={!collapsed()}>
          <For each={view()?.pending ?? []}>
            {(p) => (
              <div class="bg-task bg-task-awaiting">
                <div class="bg-task-main">
                  <Lamp color="amber" on blink />
                  <span class="pill muted bg-task-kind">job</span>
                  <span class="bg-task-name">{taskLabel(p.name).name}</span>
                  <span class="bg-task-status">
                    awaiting permission · {formatElapsed(now() - p.created_at)}
                  </span>
                  <code class="bg-task-cmd mono-small" title={p.cmd}>
                    $ {p.cmd}
                  </code>
                  <BackRef
                    jobId={p.run_id}
                    triggeredBy={p.triggered_by}
                    sourceRunId={p.source_run_id}
                  />
                  <div class="bg-task-actions">
                    <Show when={props.onJumpToTail}>
                      <button
                        type="button"
                        class="link-btn"
                        onClick={() => props.onJumpToTail?.()}
                      >
                        Review permission
                      </button>
                    </Show>
                  </div>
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
