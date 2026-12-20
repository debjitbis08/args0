import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
} from "solid-js";
import { getActiveProjectId, setActiveProjectId } from "../utils/apiAuth";
import { parentDirectory } from "../utils/folderPicker";
import FolderPickerModal from "./FolderPickerModal";

interface ProjectEntry {
  id: string;
  name: string;
  root: string;
  default: boolean;
}

/**
 * Compact top-bar project switcher for the multi-project daemon. Switching projects stores
 * the new active project and reloads, which reconnects the WebSocket and refreshes state.
 */
export default function ProjectSwitcher(props: { project: string }) {
  const [open, setOpen] = createSignal(false);
  const [pickerOpen, setPickerOpen] = createSignal(false);
  const [projects, setProjects] = createSignal<ProjectEntry[]>([]);
  const [err, setErr] = createSignal<string | null>(null);

  let wrapEl: HTMLSpanElement | undefined;

  const load = async () => {
    setErr(null);
    try {
      const resp = await fetch("/api/projects");
      if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
      setProjects((await resp.json()) as ProjectEntry[]);
    } catch (error) {
      setErr(error instanceof Error ? error.message : String(error));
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

  const isActive = (p: ProjectEntry) => activeProjectId() === p.id;

  const switchTo = (id: string) => {
    setOpen(false);
    setPickerOpen(false);
    if (id === activeProjectId()) return;
    setActiveProjectId(id);
    window.location.reload();
  };

  const openPicker = () => {
    setOpen(false);
    setPickerOpen(true);
  };

  return (
    <span ref={wrapEl} class="project-switcher">
      <button
        type="button"
        class="pill pill-btn project-switcher-btn"
        title={`Switch project (${props.project})`}
        aria-haspopup="listbox"
        aria-expanded={open()}
        onClick={() => {
          const next = !open();
          setOpen(next);
          if (next) void load();
        }}
      >
        <span class="project-switcher-name">{props.project}</span>
        <span aria-hidden="true">▾</span>
      </button>
      <Show when={open()}>
        <div class="project-switcher-menu card" role="listbox">
          <For each={projects()}>
            {(p) => (
              <button
                type="button"
                role="option"
                aria-selected={isActive(p)}
                class={isActive(p) ? "active" : ""}
                title={p.root}
                onClick={() => switchTo(p.id)}
              >
                <span>{p.name}</span>
                <span class="muted mono-small">{p.root}</span>
              </button>
            )}
          </For>
          <Show when={err()}>
            <p class="danger-text mono-small">{err()}</p>
          </Show>
          <button type="button" class="link-btn" onClick={openPicker}>
            + Add Project
          </button>
        </div>
      </Show>
      <FolderPickerModal
        open={pickerOpen()}
        initialPath={parentDirectory(activeProjectRoot())}
        activeProjectId={activeProjectId()}
        onClose={() => setPickerOpen(false)}
        onSelectProject={(id) => switchTo(id)}
      />
    </span>
  );
}
