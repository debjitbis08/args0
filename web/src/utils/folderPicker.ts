export interface BrowseBreadcrumb {
  name: string;
  path: string;
}

export interface BrowseDirEntry {
  name: string;
  path: string;
  is_git_repo: boolean;
  is_args0_project: boolean;
  is_loaded: boolean;
  loaded_project_id?: string | null;
  is_symlink: boolean;
}

export interface BrowseDirsResponse {
  path: string;
  parent?: string | null;
  home?: string | null;
  breadcrumbs: BrowseBreadcrumb[];
  is_git_repo: boolean;
  is_args0_project: boolean;
  is_loaded: boolean;
  loaded_project_id?: string | null;
  entries: BrowseDirEntry[];
  hidden_count: number;
  truncated: boolean;
}

export interface TargetFolderResolution {
  path: string;
  loadedProjectId: string | null;
  source: "selected" | "draft" | "current";
}

export function buildBrowseUrl(
  path?: string | null,
  showHidden?: boolean
): string {
  const params = new URLSearchParams();
  const trimmed = path?.trim();
  if (trimmed) {
    params.set("path", trimmed);
  }
  if (showHidden) {
    params.set("show_hidden", "true");
  }
  const qs = params.toString();
  return qs ? `/api/projects/browse?${qs}` : "/api/projects/browse";
}

export function parentDirectory(path?: string | null): string | undefined {
  const trimmed = path?.trim();
  if (!trimmed) return undefined;

  if (/^[A-Za-z]:/.test(trimmed)) {
    const clean = trimmed.replace(/[\\/]+$/, "");
    if (clean.length <= 2) return undefined;
    const sepIdx = Math.max(clean.lastIndexOf("\\"), clean.lastIndexOf("/"));
    if (sepIdx < 0) return undefined;
    if (sepIdx === 2) return clean.slice(0, 3);
    return clean.slice(0, sepIdx);
  }

  if (/^\/+$/.test(trimmed)) return undefined;
  const clean = trimmed.replace(/\/+$/, "");
  const slashIdx = clean.lastIndexOf("/");
  if (slashIdx < 0) return undefined;
  if (slashIdx === 0) return "/";
  return clean.slice(0, slashIdx);
}

export function filterBrowseEntries(
  entries: BrowseDirEntry[],
  query: string
): BrowseDirEntry[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return entries;
  return entries.filter((entry) => entry.name.toLowerCase().includes(needle));
}

export function resolveTargetFolder(opts: {
  currentPath: string | null;
  currentLoadedProjectId: string | null;
  selectedEntry: BrowseDirEntry | null;
  pathDraft: string;
}): TargetFolderResolution {
  if (opts.selectedEntry) {
    return {
      path: opts.selectedEntry.path,
      loadedProjectId: opts.selectedEntry.loaded_project_id ?? null,
      source: "selected",
    };
  }
  const draft = opts.pathDraft.trim();
  if (draft && draft !== (opts.currentPath ?? "")) {
    return {
      path: draft,
      loadedProjectId: null,
      source: "draft",
    };
  }
  return {
    path: opts.currentPath ?? "",
    loadedProjectId: opts.currentLoadedProjectId,
    source: "current",
  };
}
