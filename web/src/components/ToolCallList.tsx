import {
  createEffect,
  createMemo,
  createSignal,
  For,
  Index,
  Match,
  onCleanup,
  Show,
  Switch,
} from "solid-js";
import type { ToolCallState } from "../types";
import { Lamp, type LampColor } from "../ui";
import {
  formatDurationMs,
  isTerminalToolStatus,
  toolCallElapsedMs,
} from "../utils/duration";
import {
  displayPath,
  effectiveToolStatus,
  toolDisplayTitle,
  toolExitCode,
  toolInputView,
  toolOutputView,
  toolPreview,
  truncateLines,
  type ToolInputView,
} from "../utils/toolFormat";
import StepChecklist from "./StepChecklist";

const OUTPUT_PREVIEW_LINES = 40;
const INPUT_PREVIEW_LINES = 20;

const isRunning = (tc: ToolCallState) =>
  tc.finished_at_ms == null && !isTerminalToolStatus(tc.status);

const statusLamp = (
  status: string,
): { color: LampColor; on: boolean; blink: boolean } => {
  switch (status.trim().toLowerCase().replace(/[^a-z_]/g, "")) {
    case "completed":
      return { color: "green", on: true, blink: false };
    case "failed":
    case "error":
    case "denied":
      return { color: "red", on: true, blink: false };
    case "pending":
    case "in_progress":
      return { color: "blue", on: true, blink: true };
    case "cancelled":
    default:
      return { color: "neutral", on: false, blink: false };
  }
};

function CopyButton(props: { text: () => string; label?: string }) {
  const [copied, setCopied] = createSignal(false);
  return (
    <button
      type="button"
      class="tool-copy-btn"
      title={props.label ?? "Copy"}
      onClick={async (e) => {
        e.preventDefault();
        try {
          await navigator.clipboard?.writeText(props.text());
          setCopied(true);
          setTimeout(() => setCopied(false), 1400);
        } catch {
          // ignore clipboard errors
        }
      }}
    >
      {copied() ? "Copied" : props.label ?? "Copy"}
    </button>
  );
}

/** Text block truncated to `maxLines`, with "Show full output (N lines)". */
function TruncatedBlock(props: {
  text: string;
  maxLines: number;
  class?: string;
  prefix?: string;
}) {
  const [full, setFull] = createSignal(false);
  const t = createMemo(() => truncateLines(props.text, props.maxLines));
  return (
    <div class="tool-block">
      <div class="tool-block-actions">
        <CopyButton text={() => props.text} />
      </div>
      <pre class={`tool-io ${props.class ?? ""}`}>
        {props.prefix}
        {full() ? props.text : t().shown}
      </pre>
      <Show when={t().truncated}>
        <button
          type="button"
          class="link-btn tool-more-btn"
          onClick={() => setFull((v) => !v)}
        >
          {full() ? "Show less" : `Show full output (${t().totalLines} lines)`}
        </button>
      </Show>
    </div>
  );
}

function MiniDiff(props: { path: string | null; oldText: string; newText: string }) {
  const lines = () => [
    ...(props.oldText ? props.oldText.split("\n").map((l) => `- ${l}`) : []),
    ...(props.newText ? props.newText.split("\n").map((l) => `+ ${l}`) : []),
  ];
  const [full, setFull] = createSignal(false);
  const shown = () => (full() ? lines() : lines().slice(0, INPUT_PREVIEW_LINES * 2));
  return (
    <div class="tool-block">
      <Show when={props.path}>
        <div class="tool-path">{displayPath(props.path ?? "")}</div>
      </Show>
      <pre class="tool-io tool-mini-diff">
        <For each={shown()}>
          {(l) => (
            <span class={l.startsWith("+") ? "tool-diff-add" : "tool-diff-del"}>
              {l}
              {"\n"}
            </span>
          )}
        </For>
      </pre>
      <Show when={lines().length > INPUT_PREVIEW_LINES * 2}>
        <button
          type="button"
          class="link-btn tool-more-btn"
          onClick={() => setFull((v) => !v)}
        >
          {full() ? "Show less" : `Show full edit (${lines().length} lines)`}
        </button>
      </Show>
    </div>
  );
}

function ToolInput(props: {
  tc: ToolCallState;
  view: ToolInputView;
  live: boolean;
}) {
  return (
    <Switch>
      <Match when={props.view.kind === "steps" && props.view} keyed>
        {(v) =>
          v.kind === "steps" && (
            <div class="tool-section">
              <StepChecklist
                steps={v.steps}
                summary={v.summary}
                live={props.live}
                compact
                showProgressHeader
              />
            </div>
          )
        }
      </Match>
      <Match when={props.view.kind === "command" && props.view} keyed>
        {(v) =>
          v.kind === "command" && (
            <div class="tool-section">
              <Show when={v.description}>
                <div class="tool-desc">{v.description}</div>
              </Show>
              <TruncatedBlock
                text={v.command}
                prefix="$ "
                maxLines={INPUT_PREVIEW_LINES}
                class="tool-command"
              />
              <Show when={v.cwd}>
                <div class="tool-meta">in {displayPath(v.cwd ?? "")}</div>
              </Show>
            </div>
          )
        }
      </Match>
      <Match when={props.view.kind === "file" && props.view} keyed>
        {(v) =>
          v.kind === "file" && (
            <div class="tool-section tool-path">
              {displayPath(v.path)}
              <Show when={v.lines}>
                <span class="tool-meta"> · lines {v.lines}</span>
              </Show>
            </div>
          )
        }
      </Match>
      <Match when={props.view.kind === "edit" && props.view} keyed>
        {(v) =>
          v.kind === "edit" && (
            <div class="tool-section">
              <MiniDiff path={v.path} oldText={v.oldText} newText={v.newText} />
            </div>
          )
        }
      </Match>
      <Match when={props.view.kind === "query" && props.view} keyed>
        {(v) =>
          v.kind === "query" && (
            <div class="tool-section tool-query">{v.query}</div>
          )
        }
      </Match>
      <Match when={props.view.kind === "fields" && props.view} keyed>
        {(v) =>
          v.kind === "fields" && (
            <div class="tool-section">
              <div class="tool-block-actions">
                <CopyButton
                  text={() => JSON.stringify(props.tc.input, null, 2)}
                  label="Copy JSON"
                />
              </div>
              <dl class="tool-fields">
                <For each={v.fields}>
                  {(f) => (
                    <>
                      <dt>{f.key}</dt>
                      <dd>
                        <Show when={f.multiline} fallback={<code>{f.value}</code>}>
                          <TruncatedBlock text={f.value} maxLines={INPUT_PREVIEW_LINES} />
                        </Show>
                      </dd>
                    </>
                  )}
                </For>
              </dl>
            </div>
          )
        }
      </Match>
    </Switch>
  );
}

function ToolOutput(props: { tc: ToolCallState }) {
  const view = createMemo(() => toolOutputView(props.tc.output));
  const json = createMemo(() =>
    view().json === undefined ? null : JSON.stringify(view().json, null, 2)
  );
  return (
    <Show
      when={
        view().text !== null ||
        view().diffs.length > 0 ||
        json() !== null ||
        view().exitCode !== null
      }
    >
      <div class="tool-section">
        <div class="tool-section-label">
          Output
          <Show when={view().exitCode !== null}>
            <span
              class="tool-exit"
              classList={{ "tool-exit-fail": view().exitCode !== 0 }}
            >
              exit {view().exitCode}
            </span>
          </Show>
        </div>
        <Show when={view().text}>
          {(text) => <TruncatedBlock text={text()} maxLines={OUTPUT_PREVIEW_LINES} />}
        </Show>
        <For each={view().diffs}>
          {(d) => <MiniDiff path={d.path} oldText={d.oldText} newText={d.newText} />}
        </For>
        <Show when={json()}>
          {(j) => <TruncatedBlock text={j()} maxLines={OUTPUT_PREVIEW_LINES} />}
        </Show>
      </div>
    </Show>
  );
}

function ToolCallItem(props: { tc: ToolCallState; now: () => number }) {
  // Details render lazily so large inputs/outputs cost no DOM until expanded.
  const [open, setOpen] = createSignal(false);
  const inputView = createMemo(() => toolInputView(props.tc));
  const isSteps = () => inputView().kind === "steps";
  const displayTitle = () => toolDisplayTitle(props.tc);
  const kindLabel = () =>
    isSteps() && (!props.tc.kind || props.tc.kind.toLowerCase() === "other")
      ? "steps"
      : props.tc.kind;
  const preview = createMemo(() => toolPreview(props.tc));
  const displayStatus = createMemo(() => effectiveToolStatus(props.tc));
  const exitCode = createMemo(() => toolExitCode(props.tc.output));
  const statusTitle = () => {
    const s = displayStatus();
    const code = exitCode();
    return s === "failed" && code !== null && code !== 0
      ? `failed (exit ${code})`
      : s;
  };
  const elapsed = () => toolCallElapsedMs(props.tc, props.now());
  return (
    <details
      class="tool-item"
      onToggle={(e) => setOpen(e.currentTarget.open)}
    >
      <summary class="tool-summary">
        <Lamp
          color={statusLamp(displayStatus()).color}
          on={statusLamp(displayStatus()).on}
          blink={statusLamp(displayStatus()).blink}
          title={statusTitle()}
        />
        <span class="tool-title" title={props.tc.title}>
          {displayTitle()}
        </span>
        <Show when={preview()}>
          <Show
            when={isSteps()}
            fallback={
              <code class="tool-preview" title={preview() ?? ""}>
                {preview()}
              </code>
            }
          >
            <span class="tool-preview tool-preview-text" title={preview() ?? ""}>
              {preview()}
            </span>
          </Show>
        </Show>
        <Show when={kindLabel()}>
          {(k) => <span class="pill muted tool-kind">{k()}</span>}
        </Show>
        <Show when={elapsed() !== null}>
          <span
            class="tool-duration"
            classList={{ "tool-duration-live": isRunning(props.tc) }}
          >
            {formatDurationMs(elapsed() ?? 0)}
          </span>
        </Show>
      </summary>
      <Show when={open()}>
        <div class="tool-detail">
          <ToolInput
            tc={props.tc}
            view={inputView()}
            live={isRunning(props.tc)}
          />
          <Show when={!isSteps() || displayStatus() === "failed"}>
            <ToolOutput tc={props.tc} />
          </Show>
        </div>
      </Show>
    </details>
  );
}

/**
 * Shared tool call list for live runs (`live`: ticking elapsed timers) and persisted
 * message cards.
 */
export default function ToolCallList(props: {
  calls: ToolCallState[];
  live?: boolean;
}) {
  const [now, setNow] = createSignal(Date.now());
  const hasRunning = createMemo(
    () => Boolean(props.live) && props.calls.some(isRunning)
  );
  // Tick only while some tool call in a live run is still running.
  createEffect(() => {
    if (!hasRunning()) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 250);
    onCleanup(() => clearInterval(timer));
  });
  return (
    <div class="tool-list">
      {/* Index (not For): live updates replace call objects; keep DOM + open state. */}
      <Index each={props.calls}>
        {(tc) => <ToolCallItem tc={tc()} now={now} />}
      </Index>
    </div>
  );
}
