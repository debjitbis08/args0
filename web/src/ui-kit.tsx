import { createSignal, For } from "solid-js";
import { render } from "solid-js/web";
import "@fontsource-variable/geist";
import "@fontsource-variable/geist-mono";
import "katex/dist/katex.min.css";
import {
  activeThemeId,
  activeUiStyle,
  initTheme,
  listThemes,
  setTheme,
  setUiStyle,
  type UiStyle,
} from "./themes";
import {
  Button,
  Checkbox,
  Collapsible,
  Dialog,
  Lamp,
  Meter,
  SegmentGroup,
  Switch,
  Tabs,
  type LampColor,
} from "./ui";
import StepsTracker from "./components/StepsTracker";
import ToolCallList from "./components/ToolCallList";
import type { ToolCallState } from "./types";
import type { ActiveStepsState } from "./utils/stepsTracker";
import "./styles.css";
import "./styles/base.css";
import "./styles/tactile.css";

initTheme();

const LAMP_COLORS: LampColor[] = [
  "green",
  "amber",
  "red",
  "blue",
  "purple",
  "neutral",
];

const nowMs = Date.now();

const MOCK_STEP_ITEMS: ActiveStepsState["steps"] = [
  { title: "Rebase branch onto main", status: "done" },
  { title: "Resolve merge conflicts", status: "done" },
  { title: "Run unit test suite", status: "in_progress" },
  { title: "Check type errors", status: "failed" },
  { title: "Build production bundle", status: "pending" },
];

const MOCK_STEPS: ActiveStepsState = {
  key: "ui-kit-steps",
  live: true,
  role: "coder",
  runId: "ui-kit-run",
  messageId: null,
  summary: {
    total: 5,
    done: 2,
    inProgress: 1,
    pending: 1,
    skipped: 0,
    failed: 1,
    allComplete: false,
    active: [MOCK_STEP_ITEMS[2]],
  },
  steps: MOCK_STEP_ITEMS,
};

const MOCK_TOOL_CALLS: ToolCallState[] = [
  {
    tool_call_id: "tc-1",
    title: "read_file",
    kind: "read",
    status: "completed",
    input: { path: "web/src/styles/base.css", start_line: 1020, end_line: 1060 },
    output: { ok: true, lines: 41 },
    started_at_ms: nowMs - 4200,
    finished_at_ms: nowMs - 3980,
    duration_ms: 220,
  },
  {
    tool_call_id: "tc-2",
    title: "run_command",
    kind: "execute",
    status: "in_progress",
    input: { command: "pnpm --filter @vedic/bot run test:run" },
    started_at_ms: nowMs - 2400,
    finished_at_ms: null,
  },
  {
    tool_call_id: "tc-3",
    title: "run_command",
    kind: "execute",
    status: "pending",
    input: { command: "pnpm --filter @vedic/bot exec tsc --noEmit" },
    started_at_ms: nowMs - 1000,
    finished_at_ms: null,
  },
  {
    tool_call_id: "tc-4",
    title: "edit_file",
    kind: "edit",
    status: "failed",
    input: { path: "web/src/ui/Lamp.tsx" },
    output: { error: "Target string not found" },
    started_at_ms: nowMs - 6500,
    finished_at_ms: nowMs - 6200,
    duration_ms: 300,
  },
];

function Section(props: { title: string; subtitle?: string; children: any }) {
  return (
    <section
      class="card"
      style={{
        padding: "16px",
        display: "flex",
        "flex-direction": "column",
        gap: "12px",
      }}
    >
      <div>
        <h2 style={{ margin: 0, "font-size": "14px", "font-weight": 600 }}>
          {props.title}
        </h2>
        {props.subtitle && (
          <p
            class="muted"
            style={{ margin: "2px 0 0", "font-size": "12px" }}
          >
            {props.subtitle}
          </p>
        )}
      </div>
      {props.children}
    </section>
  );
}

function UiKit() {
  const [segment, setSegment] = createSignal<"coder" | "reviewer" | "referee">(
    "coder"
  );
  const [switchA, setSwitchA] = createSignal(true);
  const [switchB, setSwitchB] = createSignal(false);
  const [checkA, setCheckA] = createSignal(true);
  const [checkB, setCheckB] = createSignal(false);
  const [dialogOpen, setDialogOpen] = createSignal(false);
  const [composerDraft, setComposerDraft] = createSignal("");

  return (
    <div style={{ "min-height": "100dvh", background: "var(--bg)", color: "var(--text)" }}>
      <header
        class="topbar"
        style={{
          position: "sticky",
          top: 0,
          "z-index": 40,
          "flex-wrap": "wrap",
        }}
      >
        <div class="brand" style={{ "align-items": "center", gap: "10px" }}>
          <strong style={{ "font-size": "13px" }}>args[0] UI Kit</strong>
          <span class="pill muted">Standalone Preview</span>
        </div>
        <div
          style={{
            display: "flex",
            "align-items": "center",
            gap: "10px",
            "flex-wrap": "wrap",
          }}
        >
          <SegmentGroup<UiStyle>
            aria-label="UI Style"
            value={activeUiStyle()}
            onValueChange={(v) => setUiStyle(v)}
            options={[
              { value: "flat", label: "Flat" },
              { value: "tactile", label: "Tactile" },
            ]}
          />
          <select
            class="inspector-select"
            aria-label="Theme"
            value={activeThemeId()}
            onChange={(e) => setTheme(e.currentTarget.value)}
          >
            <For each={listThemes()}>
              {(t) => (
                <option value={t.id}>
                  {t.name} ({t.mode})
                </option>
              )}
            </For>
          </select>
        </div>
      </header>

      <main
        style={{
          "max-width": "980px",
          margin: "0 auto",
          padding: "20px 16px 48px",
          display: "flex",
          "flex-direction": "column",
          gap: "16px",
        }}
      >
        <Section
          title="Lamps"
          subtitle="All colors in off, on, and blinking (4.8s steps(1, end) with jump/skip) states"
        >
          <div
            style={{
              display: "grid",
              "grid-template-columns": "repeat(auto-fit, minmax(140px, 1fr))",
              gap: "12px",
            }}
          >
            <For each={LAMP_COLORS}>
              {(color) => (
                <div
                  style={{
                    display: "flex",
                    "flex-direction": "column",
                    gap: "8px",
                    padding: "10px",
                    border: "1px solid var(--border)",
                    "border-radius": "6px",
                    background: "var(--surface)",
                  }}
                >
                  <strong style={{ "font-size": "12px" }}>{color}</strong>
                  <Lamp color={color} label="Off" />
                  <Lamp color={color} on label="On" />
                  <Lamp color={color} on blink label="Blink" />
                </div>
              )}
            </For>
          </div>
        </Section>

        <Section title="Buttons" subtitle="Variants, sizes, pressed, lamp, and pending states">
          <div style={{ display: "flex", "flex-wrap": "wrap", gap: "8px", "align-items": "center" }}>
            <Button>Default</Button>
            <Button variant="primary">Primary</Button>
            <Button variant="destructive">Destructive</Button>
            <Button variant="ghost">Ghost</Button>
            <Button pressed>Pressed</Button>
            <Button disabled>Disabled</Button>
          </div>
          <div style={{ display: "flex", "flex-wrap": "wrap", gap: "8px", "align-items": "center" }}>
            <Button size="sm" variant="primary">Small</Button>
            <Button size="md" variant="primary">Medium</Button>
            <Button lamp="green" lampOn>Live</Button>
            <Button lamp="blue" pending pendingLabel="Running…">Run</Button>
            <Button lamp="amber" lampOn>Warning</Button>
          </div>
        </Section>

        <Section title="Switches & Checkboxes">
          <div style={{ display: "flex", "flex-wrap": "wrap", gap: "20px", "align-items": "center" }}>
            <Switch
              checked={switchA()}
              onCheckedChange={setSwitchA}
              label="Auto-scroll stream"
            />
            <Switch
              checked={switchB()}
              onCheckedChange={setSwitchB}
              label="Tactile sound"
            />
            <Switch disabled label="Disabled switch" />
          </div>
          <div style={{ display: "flex", "flex-wrap": "wrap", gap: "20px", "align-items": "center" }}>
            <Checkbox
              checked={checkA()}
              onCheckedChange={setCheckA}
              label="Include untracked files"
            />
            <Checkbox
              checked={checkB()}
              onCheckedChange={setCheckB}
              label="Keep worktree open"
            />
            <Checkbox disabled label="Disabled checkbox" />
          </div>
        </Section>

        <Section title="SegmentGroup & Tabs">
          <div style={{ display: "flex", "flex-wrap": "wrap", gap: "12px", "align-items": "center" }}>
            <SegmentGroup
              aria-label="Role selector"
              value={segment()}
              onValueChange={setSegment}
              options={[
                { value: "coder", label: "@coder" },
                { value: "reviewer", label: "@reviewer" },
                { value: "referee", label: "@referee" },
              ]}
            />
            <span class="pill">Selected: @{segment()}</span>
          </div>
          <Tabs
            defaultValue="overview"
            items={[
              {
                value: "overview",
                label: "Overview",
                content: (
                  <p style={{ margin: "8px 0 0", "font-size": "13px" }}>
                    Overview panel content rendered with the active theme and UI style.
                  </p>
                ),
              },
              {
                value: "diff",
                label: "Diff",
                content: (
                  <p style={{ margin: "8px 0 0", "font-size": "13px" }}>
                    Diff tab panel content.
                  </p>
                ),
              },
              {
                value: "logs",
                label: "Logs",
                content: (
                  <p style={{ margin: "8px 0 0", "font-size": "13px" }}>
                    Logs tab panel content.
                  </p>
                ),
              },
            ]}
          />
        </Section>

        <Section title="Meters, Pills & Badges">
          <div style={{ display: "grid", gap: "10px", "max-width": "420px" }}>
            <Meter value={35} aria-label="Low usage">
              <span class="muted" style={{ "font-size": "11px" }}>35% normal</span>
            </Meter>
            <Meter value={74} warnAt={70} dangerAt={90} aria-label="Warning usage">
              <span class="muted" style={{ "font-size": "11px" }}>74% warning</span>
            </Meter>
            <Meter value={94} warnAt={70} dangerAt={90} aria-label="Danger usage">
              <span class="muted" style={{ "font-size": "11px" }}>94% danger</span>
            </Meter>
          </div>
          <div style={{ display: "flex", "flex-wrap": "wrap", gap: "8px", "align-items": "center" }}>
            <span class="pill">default</span>
            <span class="pill muted">muted</span>
            <span class="pill tier-pill">opus · high</span>
            <span class="badge">42</span>
          </div>
        </Section>

        <Section title="Inputs & Composer Box">
          <div style={{ display: "grid", "grid-template-columns": "repeat(auto-fit, minmax(220px, 1fr))", gap: "10px" }}>
            <input class="ui-input" placeholder="Search files…" />
            <select class="inspector-select" value="auto">
              <option value="auto">Auto route</option>
              <option value="fast">Fast tier</option>
              <option value="deep">Deep tier</option>
            </select>
          </div>
          <div class="composer-input-box">
            <textarea
              class="composer-textarea"
              rows={2}
              value={composerDraft()}
              onInput={(e) => setComposerDraft(e.currentTarget.value)}
              placeholder="Ask @coder to implement something…"
            />
            <div class="composer-footer">
              <span class="composer-hint">
                Press <kbd>Enter</kbd> to send
              </span>
              <div class="composer-actions">
                <button
                  type="button"
                  class="secondary composer-note-btn"
                  disabled={!composerDraft().trim()}
                >
                  Note
                </button>
                <button
                  type="button"
                  class="primary composer-send-btn"
                  disabled={!composerDraft().trim()}
                >
                  Dispatch
                </button>
              </div>
            </div>
          </div>
        </Section>

        <Section title="Collapsible & Dialog">
          <Collapsible title="Collapsible section (click to toggle)" defaultOpen>
            <p style={{ margin: 0, "font-size": "13px" }}>
              Body content inside the recessed collapsible well.
            </p>
          </Collapsible>
          <div>
            <Button onClick={() => setDialogOpen(true)}>
              Open Dialog
            </Button>
            <Dialog
              open={dialogOpen()}
              onOpenChange={setDialogOpen}
              title="Example Dialog"
            >
              <div style={{ display: "flex", "flex-direction": "column", gap: "12px" }}>
                <p style={{ margin: 0, "font-size": "13px" }}>
                  This dialog uses the real Ark UI Dialog primitive and active theme variables.
                </p>
                <div style={{ display: "flex", "justify-content": "flex-end", gap: "8px" }}>
                  <Button onClick={() => setDialogOpen(false)}>
                    Close
                  </Button>
                </div>
              </div>
            </Dialog>
          </div>
        </Section>

        <Section title="Steps Tracker & Tool Call List" subtitle="Live mock run showing unified lamp blinking">
          <StepsTracker state={MOCK_STEPS} />
          <ToolCallList calls={MOCK_TOOL_CALLS} live />
        </Section>

        <Section title="Run Card Header">
          <article class="card run-card">
            <div class="card-meta run-hdr">
              <div class="run-hdr-left">
                <Lamp color="blue" on blink />
                <span class="role">@coder</span>
                <span class="pill">claude</span>
                <span class="pill tier-pill">opus</span>
              </div>
              <span class="muted" style={{ "font-size": "11px" }}>12s</span>
            </div>
          </article>
        </Section>
      </main>
    </div>
  );
}

const root = document.getElementById("root");
if (root) {
  render(() => <UiKit />, root);
}
