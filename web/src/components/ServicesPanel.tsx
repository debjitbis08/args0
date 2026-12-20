import { createEffect, createSignal, For, on, onCleanup, Show } from "solid-js";
import { Lamp, type LampColor } from "../ui";
import type {
  ServiceInstanceView,
  ServiceLogEvent,
  ServiceStatus,
  ServiceUpdatedEvent,
  ServiceView,
  WorktreeServicesView,
} from "../types";
import { onServerEvent } from "../utils/serverEvents";
import { setApiToken } from "../utils/apiAuth";
import {
  fetchServiceLogs,
  fetchServicesConfig,
  fetchWorktreeServices,
  parseServicesJson,
  safePreviewHref,
  saveServicesConfig,
  serviceAction,
  ServicesApiError,
  type ServiceAction,
} from "../utils/servicesApi";

/** Max live log lines kept client-side for the open log viewer. */
const MAX_LIVE_LINES = 2000;
/** Lines fetched when opening a log viewer. */
const INITIAL_LOG_LINES = 500;

const STATUS_LABEL: Record<ServiceStatus, string> = {
  starting: "starting",
  ready: "ready",
  failed: "failed",
  stopped: "stopped",
};

/** Maps service status onto the shared check-dot/check-state palette. */
function statusClass(status?: ServiceStatus | null): string {
  switch (status) {
    case "ready":
      return "passed";
    case "starting":
      return "running";
    case "failed":
      return "failed";
    default:
      return "never-run";
  }
}

function statusLamp(status?: ServiceStatus | null): {
  color: LampColor;
  on: boolean;
  blink: boolean;
} {
  switch (status) {
    case "ready":
      return { color: "green", on: true, blink: false };
    case "starting":
      return { color: "blue", on: true, blink: true };
    case "failed":
      return { color: "red", on: true, blink: false };
    default:
      return { color: "neutral", on: false, blink: false };
  }
}

const EXAMPLE_TOML = `[[services]]
name = "web"
cmd = "pnpm dev --port $PORT --strictPort"
cwd = "web"
health_path = "/"`;

export default function ServicesPanel(props: {
  slug: string;
  onNotice?: (msg: string) => void;
}) {
  const [view, setView] = createSignal<WorktreeServicesView | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal<string | null>(null);
  const [authRequired, setAuthRequired] = createSignal(false);
  const [tokenInput, setTokenInput] = createSignal("");
  const [openLog, setOpenLog] = createSignal<string | null>(null);
  const [logLines, setLogLines] = createSignal<string[]>([]);
  const [logInstance, setLogInstance] = createSignal<string | null>(null);
  const [logLoading, setLogLoading] = createSignal(false);
  const [editing, setEditing] = createSignal(false);
  const [configText, setConfigText] = createSignal("");
  const [configError, setConfigError] = createSignal<string | null>(null);
  const [savingConfig, setSavingConfig] = createSignal(false);
  let logEl: HTMLPreElement | undefined;
  let loadGen = 0;
  let refreshTimer: ReturnType<typeof setTimeout> | undefined;

  const handleError = (err: unknown) => {
    if (err instanceof ServicesApiError && err.status === 401) setAuthRequired(true);
    setError(err instanceof Error ? err.message : String(err));
  };

  const load = async () => {
    const slug = props.slug;
    if (!slug) return;
    const gen = ++loadGen;
    setLoading(true);
    try {
      const data = await fetchWorktreeServices(slug);
      if (gen !== loadGen) return;
      setAuthRequired(false);
      setError(null);
      setView(data);
    } catch (err) {
      if (gen !== loadGen) return;
      setView(null);
      handleError(err);
    } finally {
      if (gen === loadGen) setLoading(false);
    }
  };

  const scheduleRefresh = (delay = 200) => {
    if (refreshTimer) clearTimeout(refreshTimer);
    refreshTimer = setTimeout(() => void load(), delay);
  };

  const scrollLogToEnd = () => {
    queueMicrotask(() => {
      if (logEl) logEl.scrollTop = logEl.scrollHeight;
    });
  };

  const appendLog = (lines: string[]) => {
    setLogLines((prev) => {
      const merged = prev.concat(lines);
      return merged.length > MAX_LIVE_LINES
        ? merged.slice(merged.length - MAX_LIVE_LINES)
        : merged;
    });
    scrollLogToEnd();
  };

  const loadLog = async (name: string) => {
    setLogLoading(true);
    try {
      const chunk = await fetchServiceLogs(props.slug, name, { limit: INITIAL_LOG_LINES });
      if (openLog() !== name) return;
      setLogInstance(chunk.instance_id ?? null);
      setLogLines(
        chunk.truncated ? ["… [earlier output omitted] …", ...chunk.lines] : chunk.lines
      );
      scrollLogToEnd();
    } catch (err) {
      if (openLog() !== name) return;
      if (err instanceof ServicesApiError && err.status === 404) {
        setLogLines([]);
      } else {
        handleError(err);
      }
    } finally {
      if (openLog() === name) setLogLoading(false);
    }
  };

  createEffect(
    on(
      () => props.slug,
      () => {
        setView(null);
        setOpenLog(null);
        setLogLines([]);
        void load();
      }
    )
  );

  const patchInstance = (inst: ServiceInstanceView) => {
    const current = view();
    if (!current || inst.worktree !== props.slug || inst.project_id !== current.project_id) {
      return;
    }
    if (!current.services.some((s) => s.spec.name === inst.name)) {
      scheduleRefresh(0);
      return;
    }
    setView({
      ...current,
      services: current.services.map((s) =>
        s.spec.name === inst.name ? { ...s, instance: inst } : s
      ),
    });
  };

  const unsubscribe = onServerEvent((ev) => {
    if (ev.type === "service_updated") {
      const inst = (ev as unknown as ServiceUpdatedEvent).instance;
      if (!inst) return;
      patchInstance(inst);
      if (openLog() === inst.name && inst.worktree === props.slug && logInstance() !== inst.instance_id) {
        // A new instance of the open service started: follow it.
        setLogInstance(inst.instance_id);
        setLogLines([]);
      }
    } else if (ev.type === "service_log") {
      const log = ev as unknown as ServiceLogEvent;
      if (
        log.worktree !== props.slug ||
        log.name !== openLog() ||
        !Array.isArray(log.lines)
      ) {
        return;
      }
      if (logInstance() && log.instance_id !== logInstance()) return;
      appendLog(log.lines);
    } else if (ev.type === "services_config_updated") {
      scheduleRefresh(0);
    } else if (ev.type === "checks_auth" && ev.authorized === true && !view()) {
      scheduleRefresh(0);
    }
  });

  onCleanup(() => {
    unsubscribe();
    if (refreshTimer) clearTimeout(refreshTimer);
  });

  const act = async (name: string, action: ServiceAction) => {
    setBusy(`${name}:${action}`);
    setError(null);
    try {
      const inst = await serviceAction(props.slug, name, action);
      setAuthRequired(false);
      patchInstance(inst);
      if (action !== "stop" && openLog() === name) {
        setLogInstance(inst.instance_id);
        setLogLines([]);
      }
    } catch (err) {
      handleError(err);
    } finally {
      setBusy(null);
    }
  };

  const toggleLog = (name: string) => {
    if (openLog() === name) {
      setOpenLog(null);
      setLogLines([]);
      setLogInstance(null);
      return;
    }
    setOpenLog(name);
    setLogLines([]);
    setLogInstance(null);
    void loadLog(name);
  };

  const openEditor = async () => {
    setConfigError(null);
    try {
      const cfg = await fetchServicesConfig();
      setConfigText(JSON.stringify(cfg.services, null, 2));
      setEditing(true);
    } catch (err) {
      handleError(err);
    }
  };

  const saveConfig = async () => {
    setConfigError(null);
    let specs;
    try {
      specs = parseServicesJson(configText());
    } catch (err) {
      setConfigError(String(err instanceof Error ? err.message : err));
      return;
    }
    setSavingConfig(true);
    try {
      await saveServicesConfig(specs);
      setEditing(false);
      props.onNotice?.("Saved [[services]] to .args0/config.toml");
      await load();
    } catch (err) {
      if (err instanceof ServicesApiError && err.status === 401) setAuthRequired(true);
      setConfigError(err instanceof Error ? err.message : String(err));
    } finally {
      setSavingConfig(false);
    }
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

  const activeCount = () =>
    (view()?.services ?? []).filter(
      (s) => s.instance?.status === "ready" || s.instance?.status === "starting"
    ).length;

  const workbenchOrigin = () =>
    typeof window !== "undefined" ? window.location.origin : null;

  const renderRow = (s: ServiceView) => {
    const inst = () => s.instance ?? null;
    const status = () => inst()?.status ?? null;
    const active = () => status() === "ready" || status() === "starting";
    const isBusy = () => busy()?.startsWith(`${s.spec.name}:`) ?? false;
    const href = () => safePreviewHref(inst(), workbenchOrigin());
    return (
      <div class={`check-row service-row check-${statusClass(status())}`}>
        <div class="check-row-main">
          <Lamp
            color={statusLamp(status()).color}
            on={statusLamp(status()).on}
            blink={statusLamp(status()).blink}
          />
          <span class="check-name" title={s.spec.description ?? s.spec.cmd}>
            {s.spec.name}
          </span>
          <span class={`check-state check-state-${statusClass(status())}`}>
            {status() ? STATUS_LABEL[status()!] : "not running"}
            <Show when={status() === "failed" && inst()?.exit_code != null}>
              {` (exit ${inst()?.exit_code})`}
            </Show>
          </span>
          <code class="check-cmd mono-small" title={s.spec.cmd}>
            {s.spec.cwd ? `${s.spec.cwd}$ ` : "$ "}
            {s.spec.cmd}
          </code>
          <Show when={active() && inst()?.local_port}>
            <span class="check-meta muted" title="Loopback port on the hub (${PORT})">
              :{inst()?.local_port}
            </span>
          </Show>
          <div class="check-actions">
            <Show
              when={active()}
              fallback={
                <button
                  type="button"
                  class="link-btn"
                  disabled={isBusy()}
                  onClick={() => void act(s.spec.name, "start")}
                >
                  Start
                </button>
              }
            >
              <button
                type="button"
                class="link-btn"
                disabled={isBusy()}
                onClick={() => void act(s.spec.name, "stop")}
              >
                Stop
              </button>
              <button
                type="button"
                class="link-btn"
                disabled={isBusy()}
                onClick={() => void act(s.spec.name, "restart")}
              >
                Restart
              </button>
            </Show>
            <Show when={href()}>
              {(url) => (
                <a
                  class="link-btn service-preview-link"
                  href={url()}
                  target="_blank"
                  rel="noopener noreferrer"
                  title="Opens on the isolated preview origin"
                >
                  Open Preview ↗
                </a>
              )}
            </Show>
            <Show when={inst()}>
              <button
                type="button"
                class="link-btn"
                aria-expanded={openLog() === s.spec.name}
                onClick={() => toggleLog(s.spec.name)}
              >
                {openLog() === s.spec.name ? "Hide log" : "Log"}
              </button>
            </Show>
          </div>
        </div>
        <Show when={inst()?.error && !active()}>
          <div class="check-error mono-small">{inst()?.error}</div>
        </Show>
        <Show when={openLog() === s.spec.name}>
          <pre class="check-log" ref={(el) => (logEl = el)} aria-live="polite">
            {logLoading() && logLines().length === 0
              ? "Loading log…"
              : logLines().length
              ? logLines().join("\n")
              : "(no output yet)"}
          </pre>
        </Show>
      </div>
    );
  };

  return (
    <div class="card checks-strip services-panel">
      <div class="checks-hdr">
        <strong>Services</strong>
        <Show when={activeCount() > 0}>
          <span class="pill checks-summary-pill ok-pill">{activeCount()} running</span>
        </Show>
        <Show when={view() && !view()!.preview_enabled}>
          <span
            class="pill muted"
            title="Start args0 with --preview-bind to enable the isolated preview origin"
          >
            previews disabled
          </span>
        </Show>
        <div class="checks-hdr-actions">
          <button
            type="button"
            class="compact-btn"
            onClick={() => (editing() ? setEditing(false) : void openEditor())}
          >
            {editing() ? "Close editor" : "Configure"}
          </button>
          <button
            type="button"
            class="compact-btn"
            disabled={loading()}
            title="Refresh service status"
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
          <button type="submit" class="compact-btn primary" disabled={!tokenInput().trim()}>
            Save token
          </button>
        </form>
      </Show>

      <Show when={editing()}>
        <div class="service-config-editor">
          <p class="muted mono-small">
            <code>[[services]]</code> as JSON (saved to <code>.args0/config.toml</code>).
            Fields: <code>name</code>, <code>cmd</code>, <code>cwd</code>, <code>env</code>,{" "}
            <code>health_path</code>, <code>ready_timeout_secs</code>, <code>description</code>.
            Use <code>$PORT</code> for the assigned loopback port.
          </p>
          <textarea
            class="service-config-text"
            spellcheck={false}
            rows={10}
            value={configText()}
            onInput={(e) => setConfigText(e.currentTarget.value)}
            aria-label="Services configuration JSON"
          />
          <Show when={configError()}>
            {(err) => <div class="banner-err">{err()}</div>}
          </Show>
          <div class="checks-hdr-actions">
            <button
              type="button"
              class="compact-btn primary"
              disabled={savingConfig()}
              onClick={() => void saveConfig()}
            >
              Save services
            </button>
          </div>
        </div>
      </Show>

      <Show
        when={(view()?.services.length ?? 0) > 0}
        fallback={
          <Show when={view() && !loading() && !editing()}>
            <p class="muted checks-empty">
              No <code>[[services]]</code> configured. Add long-running dev servers to{" "}
              <code>.args0/config.toml</code> to preview them per worktree, e.g.
              <code class="checks-example">{EXAMPLE_TOML}</code>
            </p>
          </Show>
        }
      >
        <div class="checks-list">
          <For each={view()?.services ?? []}>{(s) => renderRow(s)}</For>
        </div>
      </Show>
    </div>
  );
}
