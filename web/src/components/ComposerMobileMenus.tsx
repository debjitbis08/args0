import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
} from "solid-js";
import {
  formatProvider,
  type Role,
  type RoleModelBinding,
  type RunnerNodeView,
  type SessionMode,
  type SessionWarmthInfo,
} from "../types";
import { formatWarmthPill } from "../utils/sessionWarmth";
import {
  countActiveComposerOverrides,
  formatComposerOptionsSummary,
  formatComposerOptionsTooltip,
  type ComposerOptionsState,
} from "../utils/composerOptions";

export interface ComposerMobileMenusProps {
  roles: Role[];
  activeRole: string;
  onSelectRole: (name: string) => void;
  warmth: SessionWarmthInfo | null;
  mode: "auto" | SessionMode;
  onModeChange: (v: "auto" | SessionMode) => void;
  route: string;
  onRouteChange: (v: string) => void;
  modelPool: RoleModelBinding[];
  node: string;
  onNodeChange: (v: string) => void;
  remoteRunners: RunnerNodeView[];
  conversationId: string;
}

const MODE_OPTIONS: Array<{ value: "auto" | SessionMode; label: string }> = [
  { value: "auto", label: "Default" },
  { value: "continue", label: "Continue" },
  { value: "fresh", label: "Fresh" },
];

const TIER_OPTIONS: Array<{ value: string; label: string }> = [
  { value: "auto", label: "Auto" },
  { value: "tier:light", label: "Light" },
  { value: "tier:standard", label: "Standard" },
  { value: "tier:heavy", label: "Heavy" },
];

function roleSubtitle(role: Role): string {
  return role.model
    ? `${formatProvider(role.provider)} · ${role.model}`
    : formatProvider(role.provider);
}

export default function ComposerMobileMenus(props: ComposerMobileMenusProps) {
  const [openMenu, setOpenMenu] = createSignal<"role" | "options" | null>(null);
  const [nowMs, setNowMs] = createSignal(Date.now());

  let wrapEl: HTMLDivElement | undefined;

  const canSwitchRole = createMemo(() => props.roles.length > 1);

  const optionsState = createMemo<ComposerOptionsState>(() => ({
    mode: props.mode,
    route: props.route,
    node: props.node,
    hasModels: props.modelPool.length > 0,
    hasNodes: props.remoteRunners.length > 0,
  }));

  const overrideCount = createMemo(() =>
    countActiveComposerOverrides(optionsState())
  );
  const summary = createMemo(() =>
    formatComposerOptionsSummary(optionsState())
  );
  const optionsTooltip = createMemo(() =>
    formatComposerOptionsTooltip(optionsState())
  );

  const warmthView = createMemo(() => {
    const info = props.warmth;
    if (!info) return null;
    return formatWarmthPill(info, nowMs());
  });

  const activeRoleDotTone = createMemo<"warm" | "cold" | null>(() => {
    const tone = warmthView()?.tone;
    return tone === "warm" || tone === "cold" ? tone : null;
  });

  const toggleMenu = (menu: "role" | "options") => {
    const next = openMenu() === menu ? null : menu;
    if (next === "options") {
      setNowMs(Date.now());
    }
    setOpenMenu(next);
  };

  const resetOverrides = () => {
    props.onModeChange("auto");
    props.onRouteChange("auto");
    props.onNodeChange("auto");
  };

  createEffect(() => {
    props.conversationId;
    setOpenMenu(null);
  });

  createEffect(() => {
    if (!openMenu()) return;

    const onPointerDown = (evt: PointerEvent) => {
      const target = evt.target as Node | null;
      if (wrapEl && target && !wrapEl.contains(target)) {
        setOpenMenu(null);
      }
    };

    const onKeyDown = (evt: KeyboardEvent) => {
      if (evt.key === "Escape") {
        setOpenMenu(null);
      }
    };

    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    });
  });

  return (
    <div ref={wrapEl} class="composer-mobile-controls">
      <button
        type="button"
        class="composer-pill-trigger composer-role-trigger"
        classList={{ "is-open": openMenu() === "role" }}
        disabled={!canSwitchRole()}
        aria-haspopup={canSwitchRole() ? "listbox" : undefined}
        aria-expanded={canSwitchRole() ? openMenu() === "role" : undefined}
        aria-label={`Target role @${props.activeRole}`}
        title={
          canSwitchRole()
            ? `Target role: @${props.activeRole}`
            : `@${props.activeRole}`
        }
        onClick={() => {
          if (canSwitchRole()) toggleMenu("role");
        }}
      >
        <Show when={activeRoleDotTone()}>
          {(tone) => (
            <span
              class={`composer-warmth-dot ${tone()}`}
              aria-hidden="true"
            />
          )}
        </Show>
        <span class="composer-pill-text">@{props.activeRole}</span>
        <Show when={canSwitchRole()}>
          <svg
            class="composer-chevron"
            width="12"
            height="12"
            viewBox="0 0 16 16"
            fill="none"
            stroke="currentColor"
            stroke-width="1.8"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M4 6l4 4 4-4" />
          </svg>
        </Show>
      </button>

      <button
        type="button"
        class="composer-pill-trigger composer-options-trigger"
        classList={{
          "is-open": openMenu() === "options",
          "is-overridden": overrideCount() > 0,
        }}
        aria-haspopup="dialog"
        aria-expanded={openMenu() === "options"}
        aria-label={optionsTooltip()}
        title={optionsTooltip()}
        onClick={() => toggleMenu("options")}
      >
        <svg
          class="composer-opt-icon"
          width="14"
          height="14"
          viewBox="0 0 16 16"
          fill="none"
          stroke="currentColor"
          stroke-width="1.5"
          stroke-linecap="round"
          stroke-linejoin="round"
          aria-hidden="true"
        >
          <path d="M2.5 4h7M12.5 4h1M2.5 8h2M7.5 8h6M2.5 12h5.5M11 12h2.5" />
          <circle cx="11" cy="4" r="1.5" />
          <circle cx="6" cy="8" r="1.5" />
          <circle cx="9.5" cy="12" r="1.5" />
        </svg>
        <Show when={summary()}>
          <span class="composer-pill-text">{summary()}</span>
        </Show>
        <Show when={overrideCount() > 1}>
          <span class="composer-override-badge">{overrideCount()}</span>
        </Show>
      </button>

      <Show when={openMenu() === "role"}>
        <div
          class="composer-popover composer-role-popover"
          role="listbox"
          aria-label="Target role"
        >
          <For each={props.roles}>
            {(role) => {
              const selected = () =>
                role.name.toLowerCase() === props.activeRole.toLowerCase();
              return (
                <button
                  type="button"
                  role="option"
                  aria-selected={selected()}
                  class="composer-popover-item"
                  classList={{ active: selected() }}
                  onClick={() => {
                    setOpenMenu(null);
                    props.onSelectRole(role.name);
                  }}
                >
                  <span class="composer-popover-item-main">
                    <span class="composer-popover-item-title">
                      @{role.name}
                    </span>
                    <span class="composer-popover-item-sub">
                      {roleSubtitle(role)}
                    </span>
                  </span>
                  <Show when={selected()}>
                    <svg
                      class="composer-check-icon"
                      width="14"
                      height="14"
                      viewBox="0 0 16 16"
                      fill="none"
                      stroke="currentColor"
                      stroke-width="2"
                      stroke-linecap="round"
                      stroke-linejoin="round"
                      aria-hidden="true"
                    >
                      <path d="M3.5 8.5l3 3 6-6.5" />
                    </svg>
                  </Show>
                </button>
              );
            }}
          </For>
        </div>
      </Show>

      <Show when={openMenu() === "options"}>
        <div
          class="composer-popover composer-options-popover"
          role="dialog"
          aria-label="Composer options"
        >
          <div class="composer-popover-hdr">
            <span class="composer-popover-title">
              @{props.activeRole} options
            </span>
            <div class="composer-popover-hdr-actions">
              <Show when={overrideCount() > 0}>
                <button
                  type="button"
                  class="composer-popover-reset"
                  onClick={resetOverrides}
                >
                  Reset
                </button>
              </Show>
              <button
                type="button"
                class="composer-popover-close"
                aria-label="Close options"
                onClick={() => setOpenMenu(null)}
              >
                <svg
                  width="14"
                  height="14"
                  viewBox="0 0 16 16"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="1.8"
                  stroke-linecap="round"
                  aria-hidden="true"
                >
                  <path d="M4 4l8 8M12 4l-8 8" />
                </svg>
              </button>
            </div>
          </div>

          <Show when={warmthView()}>
            {(pill) => (
              <Show
                when={props.warmth?.cache_status === "cold"}
                fallback={
                  <div
                    class={`warmth-pill ${pill().tone} composer-warmth-banner`}
                    title={pill().title}
                  >
                    {pill().label}
                  </div>
                }
              >
                <button
                  type="button"
                  class={`warmth-pill ${pill().tone} composer-warmth-banner`}
                  title={pill().title}
                  onClick={() => props.onModeChange("fresh")}
                >
                  {pill().label}
                </button>
              </Show>
            )}
          </Show>

          <div class="composer-opt-section">
            <span class="composer-opt-label">Session mode</span>
            <div class="composer-opt-pills" role="group" aria-label="Session mode">
              <For each={MODE_OPTIONS}>
                {(opt) => (
                  <button
                    type="button"
                    class="composer-opt-pill"
                    classList={{ active: props.mode === opt.value }}
                    aria-pressed={props.mode === opt.value}
                    onClick={() => props.onModeChange(opt.value)}
                  >
                    {opt.label}
                  </button>
                )}
              </For>
            </div>
          </div>

          <Show when={props.modelPool.length > 0}>
            <div class="composer-opt-section">
              <span class="composer-opt-label">Model</span>
              <div class="composer-opt-pills" role="group" aria-label="Model tier">
                <For each={TIER_OPTIONS}>
                  {(opt) => (
                    <button
                      type="button"
                      class="composer-opt-pill"
                      classList={{ active: props.route === opt.value }}
                      aria-pressed={props.route === opt.value}
                      onClick={() => props.onRouteChange(opt.value)}
                    >
                      {opt.label}
                    </button>
                  )}
                </For>
              </div>
              <div
                class="composer-opt-list"
                role="listbox"
                aria-label="Model bindings"
              >
                <For each={props.modelPool}>
                  {(binding) => {
                    const value = () => `binding:${binding.id}`;
                    const selected = () => props.route === value();
                    return (
                      <button
                        type="button"
                        role="option"
                        aria-selected={selected()}
                        class="composer-popover-item"
                        classList={{ active: selected() }}
                        onClick={() => props.onRouteChange(value())}
                      >
                        <span class="composer-popover-item-title">
                          {binding.id}
                        </span>
                        <span class="composer-popover-item-meta">
                          <span class="composer-popover-item-sub">
                            {binding.tier}
                          </span>
                          <Show when={selected()}>
                            <svg
                              class="composer-check-icon"
                              width="14"
                              height="14"
                              viewBox="0 0 16 16"
                              fill="none"
                              stroke="currentColor"
                              stroke-width="2"
                              stroke-linecap="round"
                              stroke-linejoin="round"
                              aria-hidden="true"
                            >
                              <path d="M3.5 8.5l3 3 6-6.5" />
                            </svg>
                          </Show>
                        </span>
                      </button>
                    );
                  }}
                </For>
              </div>
            </div>
          </Show>

          <Show when={props.remoteRunners.length > 0}>
            <div class="composer-opt-section">
              <span class="composer-opt-label">Runner node</span>
              <div class="composer-opt-pills" role="group" aria-label="Runner node">
                <button
                  type="button"
                  class="composer-opt-pill"
                  classList={{ active: props.node === "auto" }}
                  aria-pressed={props.node === "auto"}
                  onClick={() => props.onNodeChange("auto")}
                >
                  Default
                </button>
                <button
                  type="button"
                  class="composer-opt-pill"
                  classList={{ active: props.node === "local" }}
                  aria-pressed={props.node === "local"}
                  onClick={() => props.onNodeChange("local")}
                >
                  Local
                </button>
                <For each={props.remoteRunners}>
                  {(rn) => (
                    <button
                      type="button"
                      class="composer-opt-pill"
                      classList={{ active: props.node === rn.id }}
                      aria-pressed={props.node === rn.id}
                      onClick={() => props.onNodeChange(rn.id)}
                    >
                      {rn.id}
                    </button>
                  )}
                </For>
              </div>
            </div>
          </Show>
        </div>
      </Show>
    </div>
  );
}
