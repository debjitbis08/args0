import {
  createEffect,
  createMemo,
  createSignal,
  For,
  type JSX,
  onCleanup,
  Show,
} from "solid-js";
import type { Conversation, WorktreeInfo } from "../types";
import type { ThreadPendingCounts } from "../utils/threadPending";
import { getActiveProjectId, setActiveProjectId } from "../utils/apiAuth";
import { parentDirectory } from "../utils/folderPicker";
import FolderPickerModal from "./FolderPickerModal";

interface ProjectEntry {
  id: string;
  name: string;
  root: string;
  default: boolean;
}

export interface GroupedThreads {
  hasGroups: boolean;
  ungrouped: Conversation[];
  groups: { name: string; items: Conversation[] }[];
}

export interface MobileHeaderMenuProps {
  project: string;
  activeTab: string;
  activeConversation: Conversation | null;
  activeConversationId: string;
  conversations: Conversation[];
  groupedThreads: GroupedThreads;
  activeWorktree: WorktreeInfo | null;
  creatingThread: boolean;
  otherPendingBadge: () => JSX.Element;
  renderPendingBadge: (counts: ThreadPendingCounts | undefined) => JSX.Element;
  pendingByThread: Map<string, ThreadPendingCounts>;
  onSwitchConversation: (id: string) => void | Promise<unknown>;
  onSelectStream: () => void;
  onCreateThread: () => void | Promise<unknown>;
  onEditThread: () => void;
  onCopyWorktreePath: (path: string) => void | Promise<unknown>;
}

/**
 * Unified mobile/tablet header switcher (<=959px) that collapses the separate
 * project switcher and thread bar into a single compact dropdown pill in `.topbar`.
 */
export default function MobileHeaderMenu(props: MobileHeaderMenuProps) {
  const [open, setOpen] = createSignal(false);
  const [projectsOpen, setProjectsOpen] = createSignal(false);
  const [pickerOpen, setPickerOpen] = createSignal(false);
  const [projects, setProjects] = createSignal<ProjectEntry[]>([]);
  const [projectsErr, setProjectsErr] = createSignal<string | null>(null);
  const [loadingProjects, setLoadingProjects] = createSignal(false);

  let wrapEl: HTMLDivElement | undefined;

  const loadProjects = async () => {
    setProjectsErr(null);
    setLoadingProjects(true);
    try {
      const resp = await fetch("/api/projects");
      if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
      setProjects((await resp.json()) as ProjectEntry[]);
    } catch (error) {
      setProjectsErr(error instanceof Error ? error.message : String(error));
    } finally {
      setLoadingProjects(false);
    }
  };

  createEffect(() => {
    if (!open()) return;

    const onPointerDown = (evt: PointerEvent) => {
      const target = evt.target as Node | null;
      if (wrapEl && target && !wrapEl.contains(target)) {
        setOpen(false);
        setProjectsOpen(false);
      }
    };

    const onKeyDown = (evt: KeyboardEvent) => {
      if (evt.key === "Escape") {
        setOpen(false);
        setProjectsOpen(false);
      }
    };

    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    });
  });

  const activeProjectId = createMemo(
    () => getActiveProjectId() ?? projects().find((x) => x.default)?.id ?? null
  );

  const activeProjectRoot = createMemo(() => {
    const id = activeProjectId();
    const list = projects();
    return (
      list.find((x) => x.id === id)?.root ??
      list.find((x) => x.default)?.root ??
      null
    );
  });

  const switchProject = (id: string) => {
    setOpen(false);
    setProjectsOpen(false);
    setPickerOpen(false);
    if (id === activeProjectId()) return;
    setActiveProjectId(id);
    window.location.reload();
  };

  const triggerLabel = createMemo(() => {
    if (props.activeTab === "stream" && props.activeConversation) {
      return props.activeConversation.title;
    }
    return props.project;
  });

  const closeMenu = () => {
    setOpen(false);
    setProjectsOpen(false);
  };

  const renderThreadRow = (c: Conversation) => {
    const active = () => c.id === props.activeConversationId;
    return (
      <button
        type="button"
        role="option"
        aria-selected={active()}
        class={`mobile-header-thread-item ${active() ? "active" : ""}`}
        onClick={() => {
          closeMenu();
          void props.onSwitchConversation(c.id);
          if (props.activeTab !== "stream") {
            props.onSelectStream();
          }
        }}
      >
        <span class="mobile-header-thread-title">{c.title}</span>
        <span class="mobile-header-thread-meta">
          {props.renderPendingBadge(props.pendingByThread.get(c.id))}
          <span class="mobile-header-thread-id">#{c.id}</span>
        </span>
      </button>
    );
  };

  return (
    <div ref={wrapEl} class="mobile-header-menu-wrap">
      <button
        type="button"
        class={`mobile-header-trigger ${open() ? "open" : ""}`}
        aria-haspopup="menu"
        aria-expanded={open()}
        title={
          props.activeConversation
            ? `${props.project} — ${props.activeConversation.title}`
            : props.project
        }
        onClick={() => {
          const next = !open();
          setOpen(next);
          if (!next) {
            setProjectsOpen(false);
          }
        }}
      >
        <span class="mobile-header-trigger-label">{triggerLabel()}</span>
        {props.otherPendingBadge()}
        <span
          class={`mobile-header-chevron ${open() ? "open" : ""}`}
          aria-hidden="true"
        >
          ▾
        </span>
      </button>

      <Show when={open()}>
        <div class="mobile-header-popover" role="menu">
          <div class="mobile-header-project-bar">
            <div class="mobile-header-project-info">
              <span class="mobile-header-section-label">Project</span>
              <span class="mobile-header-project-name">{props.project}</span>
            </div>
            <button
              type="button"
              class="compact-btn"
              onClick={() => {
                const next = !projectsOpen();
                setProjectsOpen(next);
                if (next && projects().length === 0) {
                  void loadProjects();
                }
              }}
            >
              {projectsOpen() ? "Hide" : "Switch"}
            </button>
          </div>

          <Show when={projectsOpen()}>
            <div class="mobile-header-project-list" role="listbox">
              <Show when={loadingProjects()}>
                <div class="mobile-header-empty muted">Loading projects…</div>
              </Show>
              <Show when={projectsErr()}>
                <div class="mobile-header-empty danger">{projectsErr()}</div>
              </Show>
              <For each={projects()}>
                {(p) => (
                  <button
                    type="button"
                    role="option"
                    aria-selected={activeProjectId() === p.id}
                    class={`mobile-header-project-item ${
                      activeProjectId() === p.id ? "active" : ""
                    }`}
                    onClick={() => switchProject(p.id)}
                  >
                    <strong>{p.name}</strong>
                    <span class="mono-small muted">{p.root}</span>
                  </button>
                )}
              </For>
              <button
                type="button"
                class="mobile-header-project-open-btn"
                onClick={() => {
                  closeMenu();
                  setPickerOpen(true);
                }}
              >
                + Open folder…
              </button>
            </div>
          </Show>

          <div class="mobile-header-actions">
            <button
              type="button"
              class="compact-btn primary"
              disabled={props.creatingThread}
              onClick={() => {
                closeMenu();
                void props.onCreateThread();
              }}
            >
              + Thread
            </button>
            <Show when={props.activeConversation}>
              <button
                type="button"
                class="compact-btn"
                onClick={() => {
                  closeMenu();
                  props.onEditThread();
                }}
              >
                Edit
              </button>
            </Show>
            <Show when={props.activeWorktree}>
              {(wt) => (
                <button
                  type="button"
                  class="compact-btn"
                  title={wt().path}
                  onClick={() => {
                    closeMenu();
                    void props.onCopyWorktreePath(wt().path);
                  }}
                >
                  Copy WT Path
                </button>
              )}
            </Show>
          </div>

          <div class="mobile-header-threads-hdr">
            <span class="mobile-header-section-label">Threads</span>
            <span class="muted">{props.conversations.length}</span>
          </div>

          <div class="mobile-header-thread-list" role="listbox">
            <Show
              when={props.groupedThreads.hasGroups}
              fallback={
                <For each={props.conversations}>
                  {(c) => renderThreadRow(c)}
                </For>
              }
            >
              <For each={props.groupedThreads.ungrouped}>
                {(c) => renderThreadRow(c)}
              </For>
              <For each={props.groupedThreads.groups}>
                {(grp) => (
                  <div class="mobile-header-thread-group">
                    <div class="mobile-header-thread-group-label">
                      {grp.name}
                    </div>
                    <For each={grp.items}>{(c) => renderThreadRow(c)}</For>
                  </div>
                )}
              </For>
            </Show>
          </div>
        </div>
      </Show>

      <FolderPickerModal
        open={pickerOpen()}
        initialPath={parentDirectory(activeProjectRoot())}
        activeProjectId={activeProjectId()}
        onClose={() => setPickerOpen(false)}
        onSelectProject={(id) => switchProject(id)}
      />
    </div>
  );
}
