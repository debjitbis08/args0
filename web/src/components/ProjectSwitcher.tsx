import { createSignal, For, Show } from "solid-js";
import { getActiveProjectId, setActiveProjectId } from "../utils/apiAuth";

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
  const [projects, setProjects] = createSignal<ProjectEntry[]>([]);
  const [err, setErr] = createSignal<string | null>(null);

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

  const isActive = (p: ProjectEntry) =>
    (getActiveProjectId() ?? projects().find((x) => x.default)?.id) === p.id;

  const switchTo = (id: string) => {
    setOpen(false);
    if (id === getActiveProjectId()) return;
    setActiveProjectId(id);
    window.location.reload();
  };

  const addProject = async () => {
    const path = window.prompt("Path of the project directory on the host:");
    if (!path?.trim()) return;
    const resp = await fetch("/api/projects", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path: path.trim() }),
    });
    if (!resp.ok) {
      setErr(await resp.text());
      return;
    }
    const created = (await resp.json()) as ProjectEntry | null;
    if (created?.id) switchTo(created.id);
  };

  return (
    <span class="project-switcher">
      <button
        type="button"
        class="pill pill-btn"
        title="Switch project"
        aria-haspopup="listbox"
        aria-expanded={open()}
        onClick={() => {
          const next = !open();
          setOpen(next);
          if (next) void load();
        }}
      >
        {props.project} ▾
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
          <button type="button" class="link-btn" onClick={() => void addProject()}>
            + Add Project
          </button>
        </div>
      </Show>
    </span>
  );
}
