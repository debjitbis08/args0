import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
import ChecksStrip from "./ChecksStrip";
import RepoPushBar from "./RepoPushBar";
import ServicesPanel from "./ServicesPanel";
import { Button } from "../ui";
import {
  fetchChecksReadiness,
  readinessKey,
  readinessNeedsConfirm,
} from "../utils/checksReadiness";
import { MergeVerificationGate, verifyMergeTarget } from "../utils/mergeGate";
import DiffViewer, {
  type FetchedFileDiff,
  type NewReviewComment,
} from "./DiffViewer";
import ReportViewer from "./ReportViewer";
import VerdictCard, { VerdictBadge } from "./VerdictCard";
import {
  basketKeyForMessage,
  basketKeyForWorktree,
  buildReviewCommentsPrompt,
  loadReviewBasket,
  makeReviewComment,
  saveReviewBasket,
  sortComments,
  type ReviewBasket,
} from "../utils/reviewBasket";
import type {
  ChecksReadiness,
  ReviewComment,
  CommitResult,
  DiffFileStat,
  DiffSummaryItem,
  FileContentResponse,
  FileEntry,
  FileListResponse,
  GeneratedCommitMessageResponse,
  MessageDiffResponse,
  PromoteResult,
  SyncResult,
  SyncStrategy,
  WorktreeFileDiffResponse,
  WorktreeInfo,
  WorktreeStatusResponse,
  WorkspaceProfile,
} from "../types";

export type ReviewSubTab = "diffs" | "worktrees" | "files";

export default function ReviewConsole(props: {
  profile?: WorkspaceProfile | null;
  diffList: DiffSummaryItem[];
  worktrees: WorktreeInfo[];
  selectedDiffId: number | null;
  selectedDiff: MessageDiffResponse | undefined;
  activeConversationId: string;
  initialSubTab?: ReviewSubTab;
  initialFileTarget?: { path: string; worktree?: string | null } | null;
  initialWorktreeSlug?: string | null;
  navToken?: number;
  worktreesTick?: number;
  defaultRole?: string;
  verifyRole?: string;
  onSelectDiff: (messageId: number) => void;
  onFetchMessageFileDiff?: (
    messageId: number,
    path: string,
    full?: boolean
  ) => Promise<FetchedFileDiff | null>;
  onRefresh: () => void;
  onAskReferee: (prompt: string) => void;
  onFixFindings?: (prompt: string) => void;
  /** Dispatches a prompt immediately (used by "Send N comments to @Coder"). */
  onSendToRole?: (
    prompt: string,
    target: { conversationId?: string | null; worktree?: string | null }
  ) => void;
  onCiteId: (id: number) => void;
  onOpenInEditor?: (path: string, worktree?: string | null) => void;
  onNotice?: (msg: string) => void;
}) {
  const isDev = () => props.profile === "dev";
  const verifyRoleName = () =>
    props.verifyRole?.trim() || (isDev() ? "Reviewer" : "Referee");
  const copyWorktreePath = async (wtPath: string) => {
    try {
      await navigator.clipboard.writeText(wtPath);
      props.onNotice?.(`Copied worktree path: ${wtPath}`);
    } catch {
      props.onNotice?.(`Worktree path: ${wtPath}`);
    }
  };
  const [subTab, setSubTab] = createSignal<ReviewSubTab>(
    props.initialSubTab ?? "diffs"
  );

  // Worktrees & Promote state
  const [selectedSlug, setSelectedSlug] = createSignal<string>("");
  const [wtStatus, setWtStatus] = createSignal<WorktreeStatusResponse | null>(
    null
  );
  const [wtLoading, setWtLoading] = createSignal(false);
  const [wtDiffKind, setWtDiffKind] = createSignal<"uncommitted" | "committed">(
    "uncommitted"
  );
  const WT_FILES_PAGE_SIZE = 100;
  const [checkedFiles, setCheckedFiles] = createSignal<string[]>([]);
  const [wtFileFilter, setWtFileFilter] = createSignal("");
  const [wtFilesLimit, setWtFilesLimit] = createSignal(WT_FILES_PAGE_SIZE);
  const [commitMsg, setCommitMsg] = createSignal("");
  const [generatingMsg, setGeneratingMsg] = createSignal(false);
  const [branchInput, setBranchInput] = createSignal("");
  const [allowOutside, setAllowOutside] = createSignal(false);
  const [squashMerge, setSquashMerge] = createSignal(false);
  const [removeAfterMerge, setRemoveAfterMerge] = createSignal(false);
  const [confirmDiscard, setConfirmDiscard] = createSignal(false);
  const [confirmResetHead, setConfirmResetHead] = createSignal(false);
  const [confirmDeleteWt, setConfirmDeleteWt] = createSignal(false);
  const [deleteNeedsForce, setDeleteNeedsForce] = createSignal(false);
  const [actionBusy, setActionBusy] = createSignal(false);
  const [actionError, setActionError] = createSignal<string | null>(null);
  const [actionOk, setActionOk] = createSignal<string | null>(null);

  // M7: deterministic checks & inline review comment basket
  // Readiness starts as "loading" (never "no checks") so Merge fails closed until verified.
  const [readiness, setReadinessRaw] = createSignal<ChecksReadiness>({
    kind: "loading",
  });
  const [mergeVerifying, setMergeVerifying] = createSignal(false);
  /** Updates readiness; any meaningful change invalidates a pending "merge anyway". */
  const setReadiness = (next: ChecksReadiness) => {
    if (readinessKey(next) !== readinessKey(readiness())) {
      setConfirmUncheckedMerge(null);
    }
    setReadinessRaw(next);
  };
  const needsMergeConfirm = () => readinessNeedsConfirm(readiness());
  const readinessWarning = (): string | null => {
    const r = readiness();
    if (r.kind === "loading") return "Check status is still loading.";
    if (r.kind === "unavailable")
      return `Check status is unavailable (${r.error.slice(0, 160)}).`;
    if (r.kind === "summary" && !r.summary.ready) {
      const running =
        r.summary.running > 0 ? `Checks still running (${r.summary.running}). ` : "";
      return `${running}Required checks not passing on the current tree: ${r.summary.blocking.join(", ")}`;
    }
    return null;
  };
  /** Invalidated on every worktree selection change / status reload. */
  const mergeGate = new MergeVerificationGate();
  createEffect(() => {
    selectedSlug();
    mergeGate.invalidate();
  });
  /** The worktree a verification result may apply to: selected *and* loaded. */
  const currentMergeSlug = () =>
    wtStatus()?.slug === selectedSlug() ? selectedSlug() : null;

  /** Re-verifies readiness against the live tree right before merging (fails closed). */
  const handleMergeClick = async (slug: string) => {
    if (currentMergeSlug() !== slug) return;
    if (confirmUncheckedMerge() === slug) {
      await handlePromote("head", slug);
      return;
    }
    setMergeVerifying(true);
    let decision;
    try {
      decision = await verifyMergeTarget(
        mergeGate,
        slug,
        currentMergeSlug,
        fetchChecksReadiness
      );
    } finally {
      setMergeVerifying(false);
    }
    if (decision.action === "stale") {
      // The user switched (or reloaded) worktrees while verifying: never apply this result
      // to whatever is selected now.
      setActionError(
        `Worktree selection changed while verifying checks for ${slug}; merge cancelled.`
      );
      return;
    }
    setReadiness(decision.readiness);
    if (decision.readiness.kind === "summary") {
      setChecksRefreshKey((n) => n + 1);
    }
    if (decision.action === "confirm") {
      setConfirmUncheckedMerge(slug);
      return;
    }
    await handlePromote("head", slug);
  };
  const [checksRefreshKey, setChecksRefreshKey] = createSignal(0);
  /** Slug the user explicitly confirmed "merge anyway" for (null = no confirmation). */
  const [confirmUncheckedMerge, setConfirmUncheckedMerge] = createSignal<
    string | null
  >(null);
  const [basket, setBasket] = createSignal<ReviewBasket>(loadReviewBasket());
  createEffect(() => saveReviewBasket(basket()));
  const coderRoleName = () =>
    props.defaultRole?.trim() || (isDev() ? "Coder" : "Proposer");
  const basketFor = (key: string): ReviewComment[] => basket()[key] ?? [];
  const addBasketComment = (key: string, c: NewReviewComment) =>
    setBasket((prev) => ({
      ...prev,
      [key]: [...(prev[key] ?? []), makeReviewComment(c)],
    }));
  const removeBasketComment = (key: string, id: string) =>
    setBasket((prev) => ({
      ...prev,
      [key]: (prev[key] ?? []).filter((c) => c.id !== id),
    }));
  const clearBasket = (key: string) =>
    setBasket((prev) => {
      const next = { ...prev };
      delete next[key];
      return next;
    });
  const sendBasket = (
    key: string,
    opts: {
      worktree?: string | null;
      messageId?: number | null;
      conversationId?: string | null;
    }
  ) => {
    const comments = basketFor(key);
    if (comments.length === 0) return;
    const prompt = buildReviewCommentsPrompt({
      coderRole: coderRoleName(),
      comments,
      worktree: opts.worktree,
      messageId: opts.messageId,
    });
    if (props.onSendToRole) {
      props.onSendToRole(prompt, {
        conversationId: opts.conversationId,
        worktree: opts.worktree,
      });
    } else {
      props.onFixFindings?.(prompt);
    }
    clearBasket(key);
  };

  const ReviewBasketBar = (barProps: {
    basketKey: string;
    worktree?: string | null;
    messageId?: number | null;
    conversationId?: string | null;
  }) => {
    const [expanded, setExpanded] = createSignal(false);
    const comments = () => sortComments(basketFor(barProps.basketKey));
    return (
      <Show
        when={comments().length > 0}
        fallback={
          <p class="muted review-basket-hint">
            Tip: click a line number in the diff to leave inline review
            comments, then send them to @{coderRoleName()} in one batch.
          </p>
        }
      >
        <div class="review-basket">
          <div class="review-basket-bar">
            <button
              type="button"
              class="link-btn"
              aria-expanded={expanded()}
              onClick={() => setExpanded((v) => !v)}
            >
              {expanded() ? "▾" : "▸"} 💬 {comments().length} review comment
              {comments().length === 1 ? "" : "s"}
            </button>
            <div class="review-basket-actions">
              <button
                type="button"
                class="compact-btn primary"
                onClick={() =>
                  sendBasket(barProps.basketKey, {
                    worktree: barProps.worktree,
                    messageId: barProps.messageId,
                    conversationId: barProps.conversationId,
                  })
                }
              >
                Send {comments().length} comment
                {comments().length === 1 ? "" : "s"} to @{coderRoleName()}
              </button>
              <button
                type="button"
                class="compact-btn"
                onClick={() => clearBasket(barProps.basketKey)}
              >
                Clear
              </button>
            </div>
          </div>
          <Show when={expanded()}>
            <ul class="review-basket-list">
              <For each={comments()}>
                {(c) => (
                  <li>
                    <code class="mono-small">
                      {c.path}:{c.line}
                      {c.side === "old" ? " (removed)" : ""}
                    </code>{" "}
                    <span>{c.body}</span>
                    <button
                      type="button"
                      class="link-btn"
                      aria-label="Remove comment"
                      onClick={() =>
                        removeBasketComment(barProps.basketKey, c.id)
                      }
                    >
                      ✕
                    </button>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        </div>
      </Show>
    );
  };

  // Files & Reports state
  const [fileSource, setFileSource] = createSignal<string>("");
  const [fileDir, setFileDir] = createSignal<string>("");
  const [fileSearch, setFileSearch] = createSignal<string>("");
  const [fileKindFilter, setFileKindFilter] = createSignal<
    "all" | "markdown" | "data" | "image"
  >("all");
  const [fileList, setFileList] = createSignal<FileListResponse | null>(null);
  const [filesLoading, setFilesLoading] = createSignal(false);
  const [openedFile, setOpenedFile] = createSignal<FileContentResponse | null>(
    null
  );
  const [fileError, setFileError] = createSignal<string | null>(null);

  const preferredWorktreeSlug = (wts: WorktreeInfo[]): string => {
    const activeThreadSlug = `thread-${props.activeConversationId}`;
    return (
      wts.find((w) => w.slug === activeThreadSlug)?.slug ?? wts[0]?.slug ?? ""
    );
  };

  const resetActionConfirmations = () => {
    setConfirmUncheckedMerge(null);
    setConfirmDiscard(false);
    setConfirmResetHead(false);
    setConfirmDeleteWt(false);
    setDeleteNeedsForce(false);
  };

  const loadWorktreeStatus = async (slug: string) => {
    if (!slug) {
      setWtStatus(null);
      return;
    }
    mergeGate.invalidate();
    setWtLoading(true);
    setActionError(null);
    resetActionConfirmations();
    setSquashMerge(false);
    setRemoveAfterMerge(false);
    setWtFileFilter("");
    setWtFilesLimit(WT_FILES_PAGE_SIZE);
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(slug)}/status`
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        setWtStatus(null);
        return;
      }
      const data: WorktreeStatusResponse = await res.json();
      setWtStatus(data);
      setChecksRefreshKey((n) => n + 1);
      const allowedDefaults = data.files
        .filter((f) => f.policy === "allowed")
        .map((f) => f.path);
      setCheckedFiles(allowedDefaults);
      setAllowOutside(false);
      if (!commitMsg().trim()) {
        setCommitMsg(`Merge changes from ${slug}`);
      }
      if (!branchInput().trim()) {
        setBranchInput(
          data.branch && !data.is_detached ? data.branch : `args0/${slug}`
        );
      }
      if (data.dirty_files === 0 && data.ahead_of_repo_head > 0) {
        setWtDiffKind("committed");
      } else {
        setWtDiffKind("uncommitted");
      }
    } finally {
      setWtLoading(false);
    }
  };

  const loadFiles = async (
    source = fileSource(),
    dir = fileDir(),
    q = fileSearch()
  ) => {
    setFilesLoading(true);
    setFileError(null);
    try {
      const params = new URLSearchParams();
      if (source) params.set("worktree", source);
      if (dir) params.set("dir", dir);
      if (q.trim()) params.set("q", q.trim());
      const res = await fetch(`/api/files?${params.toString()}`);
      if (!res.ok) {
        setFileError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setFileList(await res.json());
    } finally {
      setFilesLoading(false);
    }
  };

  const openFilePreview = async (path: string, source = fileSource()) => {
    setFileError(null);
    const params = new URLSearchParams({ path });
    if (source) params.set("worktree", source);
    const res = await fetch(`/api/files/content?${params.toString()}`);
    if (!res.ok) {
      setFileError((await res.text()) || `HTTP ${res.status}`);
      return;
    }
    setOpenedFile(await res.json());
  };

  const jumpToFile = (path: string, worktree?: string | null) => {
    const src = worktree ?? "";
    setFileSource(src);
    const slash = path.lastIndexOf("/");
    const parent = slash > 0 ? path.slice(0, slash) : "";
    setFileDir(parent);
    setFileSearch("");
    setSubTab("files");
    void loadFiles(src, parent, "");
    void openFilePreview(path, src);
  };

  // React to external navigation requests (from Stream / Inspector / DiffViewer)
  createEffect(() => {
    const _token = props.navToken;
    if (!_token) return;
    if (props.initialSubTab) {
      setSubTab(props.initialSubTab);
    }
    if (props.initialWorktreeSlug) {
      setSelectedSlug(props.initialWorktreeSlug);
      setBranchInput("");
      setCommitMsg("");
      void loadWorktreeStatus(props.initialWorktreeSlug);
    }
    if (props.initialFileTarget) {
      jumpToFile(
        props.initialFileTarget.path,
        props.initialFileTarget.worktree ?? null
      );
    }
  });

  // Auto-select active thread's worktree (or first worktree) when switching to worktrees sub-tab
  createEffect(() => {
    if (subTab() === "worktrees") {
      const wts = props.worktrees;
      if (wts.length > 0 && !wts.some((w) => w.slug === selectedSlug())) {
        const preferred = preferredWorktreeSlug(wts);
        setSelectedSlug(preferred);
        setBranchInput("");
        setCommitMsg("");
        void loadWorktreeStatus(preferred);
      }
    } else if (subTab() === "files" && !fileList()) {
      void loadFiles(fileSource(), fileDir(), fileSearch());
    }
  });

  const checkedFileSet = createMemo(() => new Set(checkedFiles()));

  const filteredWtFiles = createMemo(() => {
    const list = wtStatus()?.files ?? [];
    const q = wtFileFilter().trim().toLowerCase();
    if (!q) return list;
    return list.filter((f) => f.path.toLowerCase().includes(q));
  });

  const paginatedWtFiles = createMemo(() =>
    filteredWtFiles().slice(0, wtFilesLimit())
  );

  createEffect(() => {
    wtFileFilter();
    setWtFilesLimit(WT_FILES_PAGE_SIZE);
  });

  const fetchWorktreeFileDiff = async (
    slug: string,
    path: string,
    kind: "uncommitted" | "committed",
    full = false
  ): Promise<FetchedFileDiff | null> => {
    const params = new URLSearchParams({ path, kind });
    if (full) params.set("full", "1");
    const res = await fetch(
      `/api/worktrees/${encodeURIComponent(slug)}/diff?${params.toString()}`
    );
    if (!res.ok) {
      throw new Error((await res.text()) || `HTTP ${res.status}`);
    }
    const data: WorktreeFileDiffResponse = await res.json();
    return {
      unified_diff: data.unified_diff,
      truncated: data.truncated,
      total_bytes: data.total_bytes,
    };
  };

  const nonIgnoredWtDiffFiles = (st: WorktreeStatusResponse): DiffFileStat[] =>
    st.files
      .filter((f) => f.policy !== "ignored")
      .map((f) => ({
        path: f.path,
        additions: f.additions,
        deletions: f.deletions,
        binary: f.binary,
      }));

  const hasUncommittedDiff = (st: WorktreeStatusResponse): boolean =>
    st.unified_diff.trim().length > 0 ||
    Boolean(st.unified_diff_truncated) ||
    st.files.some((f) => f.policy !== "ignored");

  const hasCommittedDiff = (st: WorktreeStatusResponse): boolean =>
    st.committed_diff.trim().length > 0 ||
    Boolean(st.committed_diff_truncated) ||
    (st.committed_files?.length ?? 0) > 0;

  const activeWtDiffKind = (
    st: WorktreeStatusResponse
  ): "uncommitted" | "committed" => {
    if (wtDiffKind() === "committed" && hasCommittedDiff(st)) {
      return "committed";
    }
    if (hasUncommittedDiff(st)) {
      return "uncommitted";
    }
    return "committed";
  };

  const selectedHasOutsideAllowed = createMemo(() => {
    const st = wtStatus();
    if (!st) return false;
    const set = new Set(checkedFiles());
    return st.files.some(
      (f) => set.has(f.path) && f.policy === "outside-allowed"
    );
  });

  const toggleFileChecked = (path: string) => {
    setCheckedFiles((prev) =>
      prev.includes(path) ? prev.filter((p) => p !== path) : [...prev, path]
    );
  };

  const selectAllAllowed = () => {
    const st = wtStatus();
    if (!st) return;
    setCheckedFiles(
      st.files.filter((f) => f.policy === "allowed").map((f) => f.path)
    );
  };

  const selectAllEligible = () => {
    const st = wtStatus();
    if (!st) return;
    setCheckedFiles(
      st.files.filter((f) => f.policy !== "ignored").map((f) => f.path)
    );
  };

  const hasUncheckedEligibleDirty = createMemo(() => {
    const st = wtStatus();
    if (!st) return false;
    const checked = new Set(checkedFiles());
    return st.files.some((f) => f.policy !== "ignored" && !checked.has(f.path));
  });

  const handleGenerateCommitMsg = async () => {
    const st = wtStatus();
    if (!st) return;
    setGeneratingMsg(true);
    setActionError(null);
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/commit-message`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            files: checkedFiles(),
            conversation_id: props.activeConversationId,
            scope:
              st.dirty_files === 0 && st.ahead_of_repo_head > 0
                ? "committed"
                : "uncommitted",
          }),
        }
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: GeneratedCommitMessageResponse = await res.json();
      setCommitMsg(data.message);
      if (data.source === "fallback") {
        props.onNotice?.("Generated commit message from worktree summary");
      }
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setGeneratingMsg(false);
    }
  };

  const handleCommit = async () => {
    const st = wtStatus();
    if (!st) return;
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/commit`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            message: commitMsg().trim(),
            files: checkedFiles(),
            branch: branchInput().trim() || null,
            allow_outside_allowed: allowOutside(),
            source_message_ids: st.diff_message_ids,
          }),
        }
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: CommitResult = await res.json();
      setActionOk(
        `Committed ${data.files.length} file(s) to ${data.branch} (${data.commit_short})`
      );
      props.onRefresh();
      await loadWorktreeStatus(st.slug);
    } finally {
      setActionBusy(false);
    }
  };

  const handlePromote = async (
    mode: "branch" | "head",
    expectedSlug?: string
  ) => {
    const st = wtStatus();
    if (!st) return;
    if (expectedSlug !== undefined && st.slug !== expectedSlug) {
      setActionError(
        `Refusing to merge ${st.slug}: checks were verified for ${expectedSlug}.`
      );
      return;
    }
    const doRemove =
      mode === "head" &&
      removeAfterMerge() &&
      !hasUncheckedEligibleDirty() &&
      st.slug !== "workspace-repo";
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    resetActionConfirmations();
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/promote`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            mode,
            target_branch:
              mode === "branch" ? branchInput().trim() || null : null,
            message: commitMsg().trim(),
            files: checkedFiles(),
            allow_outside_allowed: allowOutside(),
            squash: mode === "head" ? squashMerge() : false,
            remove_worktree_after: doRemove,
            delete_branch: doRemove,
            conversation_id: props.activeConversationId,
            source_message_ids: st.diff_message_ids,
          }),
        }
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: PromoteResult = await res.json();
      if (data.mode === "head") {
        let msg = `Merged to ${data.target_branch} at ${data.commit_short}`;
        if (data.worktree_removed) {
          msg += "; worktree removed";
        } else if (data.synced_to_head) {
          msg += "; worktree synced";
        }
        if (data.sync_warning) {
          msg += ` (${data.sync_warning})`;
        }
        setActionOk(msg);
      } else {
        setActionOk(
          `Committed to branch ${data.target_branch} at ${data.commit_short}`
        );
      }
      props.onRefresh();
      if (data.worktree_removed) {
        setWtStatus(null);
        setSelectedSlug("");
      } else {
        await loadWorktreeStatus(st.slug);
      }
    } finally {
      setActionBusy(false);
    }
  };

  const handleSync = async (strategy: SyncStrategy = "rebase") => {
    const st = wtStatus();
    if (!st) return;
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    resetActionConfirmations();
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/sync`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ strategy }),
        }
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: SyncResult = await res.json();
      const target = data.repo_branch ?? "HEAD";
      const stashNote = data.stashed_dirty
        ? " (re-applied uncommitted edits)"
        : "";
      setActionOk(
        `Synced ${st.slug} with ${target} at ${data.new_head_short}${stashNote}`
      );
      props.onRefresh();
      await loadWorktreeStatus(st.slug);
    } finally {
      setActionBusy(false);
    }
  };

  const handleDiscard = async (resetToRepoHead: boolean) => {
    const st = wtStatus();
    if (!st) return;
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    resetActionConfirmations();
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/discard`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ reset_to_repo_head: resetToRepoHead }),
        }
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setActionOk(
        resetToRepoHead
          ? `Reset ${st.slug} to ${st.repo_status.branch ?? "repo HEAD"}`
          : `Discarded uncommitted changes in ${st.slug}`
      );
      props.onRefresh();
      await loadWorktreeStatus(st.slug);
    } finally {
      setActionBusy(false);
    }
  };

  const handleDeleteWorktree = async (force: boolean) => {
    const st = wtStatus();
    if (!st) return;
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    try {
      const params = new URLSearchParams({
        force: String(force),
        delete_branch: "true",
      });
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}?${params.toString()}`,
        { method: "DELETE" }
      );
      if (!res.ok) {
        const errText = (await res.text()) || `HTTP ${res.status}`;
        setActionError(errText);
        if (res.status === 409 && !force) {
          setDeleteNeedsForce(true);
        }
        return;
      }
      resetActionConfirmations();
      setWtStatus(null);
      setSelectedSlug("");
      setActionOk(`Removed worktree ${st.slug}`);
      props.onRefresh();
    } finally {
      setActionBusy(false);
    }
  };

  const visibleEntries = createMemo(() => {
    const list = fileList()?.entries ?? [];
    const kf = fileKindFilter();
    if (kf === "all") return list;
    return list.filter((e: FileEntry) => {
      if (e.is_dir) return true;
      if (kf === "markdown") return e.kind === "markdown";
      if (kf === "data") {
        return (
          e.kind === "csv" ||
          e.kind === "tsv" ||
          e.kind === "json" ||
          e.kind === "jsonl"
        );
      }
      if (kf === "image") return e.kind === "image";
      return true;
    });
  });

  const breadcrumbs = createMemo(() => {
    const dir = fileDir();
    if (!dir) return [];
    const parts = dir.split("/").filter(Boolean);
    return parts.map((name, idx) => ({
      name,
      path: parts.slice(0, idx + 1).join("/"),
    }));
  });

  const canCommitOrPromoteDirty = () =>
    checkedFiles().length > 0 &&
    (!selectedHasOutsideAllowed() || allowOutside());

  const canPromoteHead = () => {
    const st = wtStatus();
    if (!st || st.slug === "workspace-repo") return false;
    if (!st.repo_status.is_git || !st.repo_status.is_clean || st.repo_status.is_detached) {
      return false;
    }
    return canCommitOrPromoteDirty() || (checkedFiles().length === 0 && st.ahead_of_repo_head > 0);
  };

  return (
    <section class="panel review-console">
      <div class="review-topbar">
        <div class="review-subtabs">
          <button
            type="button"
            class={`compact-btn ${subTab() === "diffs" ? "primary" : ""}`}
            onClick={() => setSubTab("diffs")}
          >
            Turn Diffs ({props.diffList.length})
          </button>
          <button
            type="button"
            class={`compact-btn ${subTab() === "worktrees" ? "primary" : ""}`}
            onClick={() => setSubTab("worktrees")}
          >
            Worktrees &amp; Merge ({props.worktrees.length})
          </button>
          <button
            type="button"
            class={`compact-btn ${subTab() === "files" ? "primary" : ""}`}
            onClick={() => setSubTab("files")}
          >
            Files & Reports
          </button>
        </div>

        <button
          type="button"
          class="secondary compact-btn"
          onClick={() => {
            props.onRefresh();
            if (subTab() === "worktrees" && selectedSlug()) {
              void loadWorktreeStatus(selectedSlug());
            } else if (subTab() === "files") {
              void loadFiles(fileSource(), fileDir(), fileSearch());
            }
          }}
        >
          Refresh
        </button>
      </div>

      {/* 1. TURN DIFFS */}
      <Show when={subTab() === "diffs"}>
        <Show
          when={props.diffList.length > 0}
          fallback={
            <p class="muted">
              No per-turn diffs captured yet. Dispatch an agent that edits files
              in its isolated worktree to inspect diffs here.
            </p>
          }
        >
          <div class="review-layout">
            <div class="diff-list">
              <For each={props.diffList}>
                {(item) => (
                  <div
                    class={`diff-item-card ${
                      props.selectedDiffId === item.id ? "selected" : ""
                    }`}
                  >
                    <button
                      type="button"
                      class="diff-item-select"
                      onClick={() => props.onSelectDiff(item.id)}
                    >
                      <div class="card-meta">
                        <span class="id">#{item.id}</span>
                        <Show when={item.role}>
                          <span class="role">@{item.role}</span>
                        </Show>
                        <span class="stat-add">+{item.additions}</span>
                        <span class="stat-del">-{item.deletions}</span>
                        <Show when={item.verdict_summary}>
                          {(vk) => <VerdictBadge kind={vk()} />}
                        </Show>
                        <Show when={item.promoted_commit}>
                          {(sha) => (
                            <span class="pill ok-pill">
                              promoted {sha().slice(0, 7)}
                            </span>
                          )}
                        </Show>
                      </div>
                      <div class="diff-item-sub">
                        <span>{item.files.length} files</span>
                        <Show when={item.worktree}>
                          <span>{item.worktree}</span>
                        </Show>
                      </div>
                    </button>
                    <div class="diff-item-actions">
                      <button
                        type="button"
                        class="link-btn"
                        onClick={() =>
                          props.onAskReferee(
                            `@${verifyRoleName()} verify #${item.id} (${item.worktree ?? "worktree"})`
                          )
                        }
                      >
                        Send to @{verifyRoleName()}
                      </button>
                      <Show when={item.worktree}>
                        {(wt) => (
                          <button
                            type="button"
                            class="link-btn"
                            onClick={() => {
                              setSelectedSlug(wt());
                              setSubTab("worktrees");
                              void loadWorktreeStatus(wt());
                            }}
                          >
                            Review &amp; Merge...
                          </button>
                        )}
                      </Show>
                    </div>
                  </div>
                )}
              </For>
            </div>

            <div class="diff-detail">
              <Show
                when={props.selectedDiff}
                fallback={<p class="muted">Select a turn diff to inspect.</p>}
              >
                {(d) => (
                  <>
                  <ReviewBasketBar
                    basketKey={basketKeyForMessage(d().message_id)}
                    worktree={d().worktree}
                    messageId={d().message_id}
                    conversationId={
                      props.diffList.find((i) => i.id === d().message_id)
                        ?.conversation_id ?? null
                    }
                  />
                  <DiffViewer
                    comments={basketFor(basketKeyForMessage(d().message_id))}
                    onAddComment={(c) =>
                      addBasketComment(basketKeyForMessage(d().message_id), c)
                    }
                    onRemoveComment={(id) =>
                      removeBasketComment(basketKeyForMessage(d().message_id), id)
                    }
                    diffKey={`review-msg-${d().message_id}`}
                    unifiedDiff={d().unified_diff}
                    files={d().files}
                    ignoredPaths={d().ignored_paths}
                    truncated={d().truncated}
                    totalBytes={d().total_bytes}
                    onOpenFile={(path) => jumpToFile(path, d().worktree)}
                    onFetchFileDiff={
                      props.onFetchMessageFileDiff
                        ? (path, full) =>
                            props.onFetchMessageFileDiff!(
                              d().message_id,
                              path,
                              full
                            )
                        : undefined
                    }
                  />
                  </>
                )}
              </Show>
            </div>
          </div>
        </Show>
      </Show>

      {/* 2. WORKTREES & PROMOTE */}
      <Show when={subTab() === "worktrees"}>
        <RepoPushBar
          refreshKey={props.worktreesTick ?? 0}
          onRefresh={props.onRefresh}
          onNotice={props.onNotice}
        />
        <Show
          when={props.worktrees.length > 0}
          fallback={
            <p class="muted">
              No isolated worktrees created yet. Dispatch a worker role to
              create one.
            </p>
          }
        >
          <div class="worktree-strip">
            <For each={props.worktrees}>
              {(wt) => {
                const isActiveThread = () =>
                  wt.slug === `thread-${props.activeConversationId}`;
                return (
                  <button
                    type="button"
                    class={`chip-btn ${
                      selectedSlug() === wt.slug ? "active-chip" : ""
                    } ${isActiveThread() ? "wt-active-chip" : ""}`}
                    disabled={mergeVerifying()}
                    onClick={() => {
                      setSelectedSlug(wt.slug);
                      setBranchInput("");
                      setCommitMsg("");
                      void loadWorktreeStatus(wt.slug);
                    }}
                  >
                    <span>{wt.slug}</span>
                    <Show when={isActiveThread()}>
                      <span class="pill ok-pill">active thread</span>
                    </Show>
                    <span class="muted">
                      ({wt.head ?? "?"} · {wt.dirty_files} dirty
                      {(wt.ahead_of_repo_head ?? 0) > 0
                        ? ` · +${wt.ahead_of_repo_head}`
                        : ""}
                      {(wt.behind_repo_head ?? 0) > 0
                        ? ` · ↓${wt.behind_repo_head}`
                        : ""}
                      )
                    </span>
                  </button>
                );
              }}
            </For>
          </div>

          <Show when={wtLoading()}>
            <p class="muted">Inspecting worktree status...</p>
          </Show>
          <Show when={actionError()}>
            {(err) => <div class="banner-err">{err()}</div>}
          </Show>
          <Show when={actionOk()}>
            {(ok) => <div class="banner-ok">{ok()}</div>}
          </Show>

          <Show when={wtStatus()}>
            {(st) => (
              <div class="wt-console">
                <div class="wt-status-bar">
                  <span class="pill" title={st().path}>
                    worktree: {st().slug} ({st().branch ?? "detached"}{" "}
                    {st().head_short ?? "?"})
                  </span>
                  <button
                    type="button"
                    class="compact-btn"
                    title={st().path}
                    onClick={() => void copyWorktreePath(st().path)}
                  >
                    Copy Path
                  </button>
                  <Show when={st().ahead_of_repo_head > 0}>
                    <span class="pill running">
                      +{st().ahead_of_repo_head} ahead
                    </span>
                  </Show>
                  <Show when={st().behind_repo_head > 0}>
                    <span class="pill behind-pill">
                      ↓{st().behind_repo_head} behind{" "}
                      {st().repo_status.branch ?? "HEAD"}
                    </span>
                    <button
                      type="button"
                      class="secondary compact-btn"
                      disabled={actionBusy()}
                      onClick={() => void handleSync("rebase")}
                    >
                      Sync with {st().repo_status.branch ?? "main"}
                    </button>
                  </Show>
                  <span
                    class={`pill ${
                      st().repo_status.is_clean ? "ok-pill" : "verdict"
                    }`}
                  >
                    repo {st().repo_status.branch ?? "?"}:{" "}
                    {st().repo_status.is_clean
                      ? "clean"
                      : `${st().repo_status.dirty_files} dirty`}
                  </span>
                  <Show when={st().total_additions > 0 || st().total_deletions > 0}>
                    <span class="pill muted">
                      <span class="stat-add">+{st().total_additions}</span>{" "}
                      <span class="stat-del">-{st().total_deletions}</span>
                    </span>
                  </Show>
                </div>

                {/* Linked Referee / Reviewer Verdicts / Soft Warning */}
                <Show
                  when={st().has_confirmed_verdict}
                  fallback={
                    <div class="warn-banner">
                      <span>
                        No{" "}
                        <strong>{isDev() ? "Approved" : "Confirmed"}</strong>{" "}
                        @{verifyRoleName()} verdict linked to this worktree yet.
                        You can still commit or promote, or request a cold
                        review first.
                      </span>
                      <button
                        type="button"
                        class="compact-btn"
                        onClick={() => {
                          const refs = st()
                            .diff_message_ids.slice(0, 3)
                            .map((id) => `#${id}`)
                            .join(" ");
                          props.onAskReferee(
                            `@${verifyRoleName()} ${isDev() ? "review" : "verify"} ${refs || st().slug}`.trim()
                          );
                        }}
                      >
                        Ask @{verifyRoleName()}
                      </button>
                    </div>
                  }
                >
                  <div class="wt-verdicts">
                    <For each={st().verdicts}>
                      {(vm) => (
                        <Show when={vm.verdict}>
                          {(v) => (
                            <VerdictCard
                              verdict={v()}
                              messageId={vm.id}
                              role={vm.role}
                              refs={vm.refs}
                              compact
                              coderRole={props.defaultRole}
                              onCiteId={props.onCiteId}
                              onOpenFile={(file) =>
                                props.onOpenInEditor?.(file, st().slug)
                              }
                              onFixFindings={props.onFixFindings}
                            />
                          )}
                        </Show>
                      )}
                    </For>
                  </div>
                </Show>

                {/* Deterministic verification checks (pre-merge strip) */}
                <ChecksStrip
                  slug={st().slug}
                  refreshKey={checksRefreshKey()}
                  coderRole={coderRoleName()}
                  onReadiness={setReadiness}
                  onFixFailure={props.onFixFindings}
                  onNotice={props.onNotice}
                />

                {/* Managed app preview services ([[services]]) */}
                <ServicesPanel slug={st().slug} onNotice={props.onNotice} />

                {/* Dirty files & policy checklist */}
                <Show when={st().files.length > 0}>
                  <div class="card wt-files-card">
                    <div class="wt-files-hdr">
                      <strong>Changed Files ({st().files.length})</strong>
                      <div class="role-top-btns">
                        <button
                          type="button"
                          class="link-btn"
                          onClick={selectAllAllowed}
                        >
                          Select Allowed
                        </button>
                        <button
                          type="button"
                          class="link-btn"
                          onClick={selectAllEligible}
                        >
                          Select All Eligible
                        </button>
                        <button
                          type="button"
                          class="link-btn"
                          onClick={() => setCheckedFiles([])}
                        >
                          Clear
                        </button>
                      </div>
                    </div>

                    <Show when={st().files.length > 50}>
                      <input
                        type="search"
                        class="diff-filter-input"
                        placeholder={`Filter ${st().files.length} changed files...`}
                        value={wtFileFilter()}
                        onInput={(e) => setWtFileFilter(e.currentTarget.value)}
                      />
                    </Show>

                    <div class="wt-file-list">
                      <For each={paginatedWtFiles()}>
                        {(f) => {
                          const isIgnored = f.policy === "ignored";
                          const isChecked = () => checkedFileSet().has(f.path);
                          return (
                            <div class="wt-file-row">
                              <label class="wt-file-label">
                                <input
                                  type="checkbox"
                                  disabled={isIgnored}
                                  checked={isChecked()}
                                  onChange={() => toggleFileChecked(f.path)}
                                />
                                <span class="wt-file-status">{f.status}</span>
                                <span class="mono-small">{f.path}</span>
                              </label>
                              <div class="wt-file-right">
                                <span class="mono-small">
                                  <span class="stat-add">+{f.additions}</span>{" "}
                                  <span class="stat-del">-{f.deletions}</span>
                                </span>
                                <span class={`policy-pill policy-${f.policy}`}>
                                  {f.policy}
                                </span>
                                <button
                                  type="button"
                                  class="link-btn"
                                  onClick={() => jumpToFile(f.path, st().slug)}
                                >
                                  View
                                </button>
                              </div>
                            </div>
                          );
                        }}
                      </For>
                    </div>

                    <Show when={filteredWtFiles().length > paginatedWtFiles().length}>
                      <div class="diff-more-bar">
                        <span class="muted">
                          Showing {paginatedWtFiles().length} of{" "}
                          {filteredWtFiles().length} changed files
                        </span>
                        <button
                          type="button"
                          class="compact-btn"
                          onClick={() =>
                            setWtFilesLimit((n) => n + WT_FILES_PAGE_SIZE)
                          }
                        >
                          Show{" "}
                          {Math.min(
                            WT_FILES_PAGE_SIZE,
                            filteredWtFiles().length - paginatedWtFiles().length
                          )}{" "}
                          more
                        </button>
                      </div>
                    </Show>

                    <Show when={selectedHasOutsideAllowed()}>
                      <label class="checkbox-row">
                        <input
                          type="checkbox"
                          checked={allowOutside()}
                          onChange={(e) =>
                            setAllowOutside(e.currentTarget.checked)
                          }
                        />
                        <span class="warn-text">
                          Allow files outside <code>allowed_paths</code>
                        </span>
                      </label>
                    </Show>
                  </div>
                </Show>

                {/* Ahead commits ready to merge */}
                <Show when={(st().ahead_commits?.length ?? 0) > 0}>
                  <div class="card wt-ahead-commits">
                    <div class="wt-files-hdr">
                      <strong>
                        Ahead Commits ({st().ahead_commits.length})
                      </strong>
                      <span class="muted">
                        Ready to merge into {st().repo_status.branch ?? "HEAD"}
                      </span>
                    </div>
                    <div class="wt-file-list">
                      <For each={st().ahead_commits}>
                        {(c) => (
                          <div class="wt-commit-row">
                            <code class="mono-small">{c.short_sha}</code>
                            <span>{c.subject}</span>
                            <span class="muted mono-small">{c.author}</span>
                          </div>
                        )}
                      </For>
                    </div>

                    <Show when={filteredWtFiles().length > paginatedWtFiles().length}>
                      <div class="diff-more-bar">
                        <span class="muted">
                          Showing {paginatedWtFiles().length} of{" "}
                          {filteredWtFiles().length} changed files
                        </span>
                        <button
                          type="button"
                          class="compact-btn"
                          onClick={() =>
                            setWtFilesLimit((n) => n + WT_FILES_PAGE_SIZE)
                          }
                        >
                          Show{" "}
                          {Math.min(
                            WT_FILES_PAGE_SIZE,
                            filteredWtFiles().length - paginatedWtFiles().length
                          )}{" "}
                          more
                        </button>
                      </div>
                    </Show>
                  </div>
                </Show>

                {/* Commit & Merge controls */}
                <div class="card wt-actions-card">
                  <div class="wt-hint">
                    <Show
                      when={st().slug !== "workspace-repo"}
                      fallback={
                        <span>
                          Separate workspace repository — commit checkpoints to
                          a branch; cannot merge directly into target repo.
                        </span>
                      }
                    >
                      <Show
                        when={st().behind_repo_head > 0}
                        fallback={
                          <Show
                            when={
                              st().ahead_of_repo_head > 0 ||
                              st().dirty_files > 0
                            }
                            fallback={
                              <span>
                                <code>{st().slug}</code> is up to date with{" "}
                                <code>{st().repo_status.branch ?? "main"}</code>
                                .
                              </span>
                            }
                          >
                            <span>
                              Ready to merge <code>{st().slug}</code> into{" "}
                              <code>{st().repo_status.branch ?? "main"}</code>.
                              Merging updates the target branch and auto-syncs
                              this worktree.
                            </span>
                          </Show>
                        }
                      >
                        <span>
                          <code>{st().slug}</code> is{" "}
                          <strong>{st().behind_repo_head} commit(s)</strong>{" "}
                          behind{" "}
                          <code>{st().repo_status.branch ?? "main"}</code>. Sync
                          first to test against latest changes, or merge
                          directly.
                        </span>
                      </Show>
                    </Show>
                  </div>

                  <Show
                    when={
                      st().slug !== "workspace-repo" &&
                      (!st().repo_status.is_clean ||
                        st().repo_status.is_detached)
                    }
                  >
                    <div class="warn-banner">
                      <span>
                        <Show
                          when={st().repo_status.is_detached}
                          fallback={
                            <>
                              Target repository{" "}
                              <code>{st().repo_status.branch ?? "HEAD"}</code>{" "}
                              has{" "}
                              <strong>
                                {st().repo_status.dirty_files} uncommitted
                                file(s)
                              </strong>
                              . Commit or stash them in the main repo before
                              merging.
                            </>
                          }
                        >
                          Target repository is on a detached HEAD. Check out{" "}
                          <code>main</code> (or a target branch) in the repo
                          before merging.
                        </Show>
                      </span>
                    </div>
                  </Show>

                  <div class="field-grid">
                    <label class="field">
                      <span>Merge / Commit Message</span>
                      <div class="wt-msg-input-row">
                        <input
                          type="text"
                          value={commitMsg()}
                          onInput={(e) => setCommitMsg(e.currentTarget.value)}
                          placeholder={`Merge changes from ${st().slug}`}
                        />
                        <Button
                          size="sm"
                          lamp="amber"
                          pending={generatingMsg()}
                          pendingLabel="Generating…"
                          disabled={
                            actionBusy() ||
                            (st().dirty_files === 0 &&
                              st().ahead_of_repo_head === 0)
                          }
                          title="Generate a commit message from the current worktree diff"
                          onClick={() => void handleGenerateCommitMsg()}
                        >
                          Generate
                        </Button>
                      </div>
                    </label>
                    <label class="field">
                      <span>Checkpoint Branch (Branch mode)</span>
                      <input
                        type="text"
                        value={branchInput()}
                        onInput={(e) => setBranchInput(e.currentTarget.value)}
                        placeholder={`args0/${st().slug}`}
                      />
                    </label>
                  </div>

                  <Show when={st().slug !== "workspace-repo"}>
                    <div class="wt-action-bar">
                      <Show when={st().ahead_of_repo_head > 0}>
                        <label class="checkbox-inline">
                          <input
                            type="checkbox"
                            checked={squashMerge()}
                            onChange={(e) =>
                              setSquashMerge(e.currentTarget.checked)
                            }
                          />
                          <span>Squash into 1 commit</span>
                        </label>
                      </Show>
                      <label
                        class="checkbox-inline"
                        title={
                          hasUncheckedEligibleDirty()
                            ? "Select all changed files or discard extras before removing worktree"
                            : "Remove this worktree after merging cleanly"
                        }
                      >
                        <input
                          type="checkbox"
                          disabled={hasUncheckedEligibleDirty()}
                          checked={
                            removeAfterMerge() && !hasUncheckedEligibleDirty()
                          }
                          onChange={(e) =>
                            setRemoveAfterMerge(e.currentTarget.checked)
                          }
                        />
                        <span>Remove worktree after merge</span>
                      </label>
                    </div>
                  </Show>

                  <Show when={readinessWarning()}>
                    {(msg) => (
                      <div class="warn-banner checks-merge-warn">
                        <span>
                          {msg()}
                          <Show when={confirmUncheckedMerge() === st().slug}>
                            {" "}Click again to merge anyway.
                          </Show>
                        </span>
                      </div>
                    )}
                  </Show>
                  <div class="wt-action-bar">
                    <button
                      type="button"
                      class={
                        needsMergeConfirm() && confirmUncheckedMerge() === st().slug
                          ? "danger-btn"
                          : "primary"
                      }
                      disabled={
                        actionBusy() || mergeVerifying() || !canPromoteHead()
                      }
                      title={
                        st().slug === "workspace-repo"
                          ? "workspace-repo cannot be merged directly to repo HEAD"
                          : !st().repo_status.is_clean
                          ? "Target repository has uncommitted changes"
                          : st().repo_status.is_detached
                          ? "Target repository is on detached HEAD"
                          : "Merge selected changes onto target repo branch"
                      }
                      onClick={() => void handleMergeClick(st().slug)}
                    >
                      {mergeVerifying()
                        ? "Verifying checks…"
                        : needsMergeConfirm() && confirmUncheckedMerge() === st().slug
                        ? readiness().kind === "summary"
                          ? "Confirm merge without passing checks"
                          : "Confirm merge without verified checks"
                        : `Merge to ${st().repo_status.branch ?? "HEAD"}`}
                    </button>

                    <button
                      type="button"
                      class="secondary"
                      disabled={
                        actionBusy() ||
                        !canCommitOrPromoteDirty() ||
                        !commitMsg().trim()
                      }
                      onClick={() => void handleCommit()}
                    >
                      Commit to Branch
                    </button>
                  </div>

                  <div class="wt-maint-bar">
                    <Show
                      when={
                        st().slug !== "workspace-repo" &&
                        st().behind_repo_head > 0
                      }
                    >
                      <button
                        type="button"
                        class="secondary compact-btn"
                        disabled={actionBusy()}
                        onClick={() => void handleSync("rebase")}
                      >
                        Sync with {st().repo_status.branch ?? "main"}
                      </button>
                    </Show>

                    <Show when={st().dirty_files > 0}>
                      <Show
                        when={confirmDiscard()}
                        fallback={
                          <button
                            type="button"
                            class="danger-btn compact-btn"
                            disabled={actionBusy()}
                            onClick={() => {
                              resetActionConfirmations();
                              setConfirmDiscard(true);
                            }}
                          >
                            Discard Uncommitted
                          </button>
                        }
                      >
                        <button
                          type="button"
                          class="danger-btn compact-btn"
                          disabled={actionBusy()}
                          onClick={() => void handleDiscard(false)}
                        >
                          Confirm Discard
                        </button>
                        <button
                          type="button"
                          class="compact-btn"
                          onClick={() => setConfirmDiscard(false)}
                        >
                          Keep
                        </button>
                      </Show>
                    </Show>

                    <Show
                      when={
                        st().slug !== "workspace-repo" &&
                        (st().dirty_files > 0 ||
                          st().ahead_of_repo_head > 0 ||
                          st().behind_repo_head > 0)
                      }
                    >
                      <Show
                        when={confirmResetHead()}
                        fallback={
                          <button
                            type="button"
                            class="danger-btn compact-btn"
                            disabled={actionBusy()}
                            onClick={() => {
                              resetActionConfirmations();
                              setConfirmResetHead(true);
                            }}
                          >
                            Reset to {st().repo_status.branch ?? "main"}
                          </button>
                        }
                      >
                        <button
                          type="button"
                          class="danger-btn compact-btn"
                          disabled={actionBusy()}
                          onClick={() => void handleDiscard(true)}
                        >
                          Confirm Reset to{" "}
                          {st().repo_status.branch ?? "main"}
                        </button>
                        <button
                          type="button"
                          class="compact-btn"
                          onClick={() => setConfirmResetHead(false)}
                        >
                          Cancel
                        </button>
                      </Show>
                    </Show>

                    <Show
                      when={confirmDeleteWt()}
                      fallback={
                        <button
                          type="button"
                          class="danger-btn compact-btn"
                          disabled={actionBusy()}
                          onClick={() => {
                            resetActionConfirmations();
                            setConfirmDeleteWt(true);
                          }}
                        >
                          Delete Worktree
                        </button>
                      }
                    >
                      <Show
                        when={
                          !deleteNeedsForce() &&
                          st().dirty_files === 0 &&
                          st().ahead_of_repo_head === 0
                        }
                        fallback={
                          <>
                            <span class="warn-text">
                              Has unmerged/uncommitted work
                            </span>
                            <button
                              type="button"
                              class="danger-btn compact-btn"
                              disabled={actionBusy()}
                              onClick={() => void handleDeleteWorktree(true)}
                            >
                              Force Delete
                            </button>
                            <button
                              type="button"
                              class="compact-btn"
                              onClick={() => {
                                setConfirmDeleteWt(false);
                                setDeleteNeedsForce(false);
                              }}
                            >
                              Cancel
                            </button>
                          </>
                        }
                      >
                        <button
                          type="button"
                          class="danger-btn compact-btn"
                          disabled={actionBusy()}
                          onClick={() => void handleDeleteWorktree(false)}
                        >
                          Confirm Delete
                        </button>
                        <button
                          type="button"
                          class="compact-btn"
                          onClick={() => setConfirmDeleteWt(false)}
                        >
                          Cancel
                        </button>
                      </Show>
                    </Show>
                  </div>
                </div>

                {/* Cumulative Diff Viewer */}
                <Show
                  when={hasUncommittedDiff(st()) || hasCommittedDiff(st())}
                >
                  <div class="wt-diff-box">
                    <Show
                      when={hasUncommittedDiff(st()) && hasCommittedDiff(st())}
                    >
                      <div class="diff-mode-toggle">
                        <button
                          type="button"
                          class={`compact-btn ${
                            activeWtDiffKind(st()) === "uncommitted"
                              ? "primary"
                              : ""
                          }`}
                          onClick={() => setWtDiffKind("uncommitted")}
                        >
                          Uncommitted Diff
                        </button>
                        <button
                          type="button"
                          class={`compact-btn ${
                            activeWtDiffKind(st()) === "committed"
                              ? "primary"
                              : ""
                          }`}
                          onClick={() => setWtDiffKind("committed")}
                        >
                          Committed Ahead ({st().ahead_of_repo_head})
                        </button>
                      </div>
                    </Show>

                    <ReviewBasketBar
                      basketKey={basketKeyForWorktree(st().slug)}
                      worktree={st().slug}
                    />
                    <DiffViewer
                      comments={basketFor(basketKeyForWorktree(st().slug))}
                      onAddComment={(c) =>
                        addBasketComment(basketKeyForWorktree(st().slug), c)
                      }
                      onRemoveComment={(id) =>
                        removeBasketComment(basketKeyForWorktree(st().slug), id)
                      }
                      diffKey={`wt-${st().slug}-${activeWtDiffKind(st())}-${st().head_short ?? ""}-${st().dirty_files}-${st().ahead_of_repo_head}`}
                      unifiedDiff={
                        activeWtDiffKind(st()) === "committed"
                          ? st().committed_diff
                          : st().unified_diff
                      }
                      files={
                        activeWtDiffKind(st()) === "committed"
                          ? st().committed_files
                          : nonIgnoredWtDiffFiles(st())
                      }
                      truncated={
                        activeWtDiffKind(st()) === "committed"
                          ? st().committed_diff_truncated
                          : st().unified_diff_truncated
                      }
                      totalBytes={
                        activeWtDiffKind(st()) === "committed"
                          ? st().committed_diff_total_bytes
                          : st().unified_diff_total_bytes
                      }
                      onOpenFile={(path) => jumpToFile(path, st().slug)}
                      onFetchFileDiff={(path, full) =>
                        fetchWorktreeFileDiff(
                          st().slug,
                          path,
                          activeWtDiffKind(st()),
                          full
                        )
                      }
                    />
                  </div>
                </Show>
              </div>
            )}
          </Show>
        </Show>
      </Show>

      {/* 3. FILES & REPORTS */}
      <Show when={subTab() === "files"}>
        <div class="files-toolbar">
          <select
            class="inspector-select"
            value={fileSource()}
            onChange={(e) => {
              const next = e.currentTarget.value;
              setFileSource(next);
              setFileDir("");
              setOpenedFile(null);
              void loadFiles(next, "", fileSearch());
            }}
          >
            <option value="">Target Repo</option>
            <For each={props.worktrees}>
              {(wt) => <option value={wt.slug}>Worktree: {wt.slug}</option>}
            </For>
          </select>

          <form
            class="files-search-form"
            onSubmit={(e) => {
              e.preventDefault();
              void loadFiles(fileSource(), fileDir(), fileSearch());
            }}
          >
            <input
              type="search"
              placeholder="Quick open by path..."
              value={fileSearch()}
              onInput={(e) => setFileSearch(e.currentTarget.value)}
            />
            <button type="submit" class="secondary compact-btn">
              Find
            </button>
          </form>

          <div class="role-chips">
            <For
              each={
                [
                  ["all", "All"],
                  ["markdown", "Markdown"],
                  ["data", "CSV / JSON"],
                  ["image", "Images"],
                ] as const
              }
            >
              {([val, label]) => (
                <button
                  type="button"
                  class={`chip-btn ${
                    fileKindFilter() === val ? "active-chip" : ""
                  }`}
                  onClick={() => setFileKindFilter(val)}
                >
                  {label}
                </button>
              )}
            </For>
          </div>
        </div>

        <div class="files-breadcrumbs">
          <button
            type="button"
            class="link-btn"
            onClick={() => {
              setFileDir("");
              setFileSearch("");
              void loadFiles(fileSource(), "", "");
            }}
          >
            {fileSource() || "repo"}
          </button>
          <For each={breadcrumbs()}>
            {(bc) => (
              <>
                <span class="muted">/</span>
                <button
                  type="button"
                  class="link-btn"
                  onClick={() => {
                    setFileDir(bc.path);
                    setFileSearch("");
                    void loadFiles(fileSource(), bc.path, "");
                  }}
                >
                  {bc.name}
                </button>
              </>
            )}
          </For>
        </div>

        <Show when={fileError()}>
          {(err) => <div class="banner-err">{err()}</div>}
        </Show>

        <div class="review-layout">
          <div class="diff-list">
            <Show when={filesLoading()}>
              <p class="muted">Loading files...</p>
            </Show>
            <Show when={fileList()?.truncated}>
              <span class="pill muted">List truncated to 500 entries</span>
            </Show>
            <For each={visibleEntries()}>
              {(entry) => (
                <button
                  type="button"
                  class={`diff-item-btn ${
                    openedFile()?.path === entry.path ? "selected" : ""
                  }`}
                  onClick={() => {
                    if (entry.is_dir) {
                      setFileDir(entry.path);
                      setFileSearch("");
                      void loadFiles(fileSource(), entry.path, "");
                    } else {
                      void openFilePreview(entry.path, fileSource());
                    }
                  }}
                >
                  <div class="file-entry-row">
                    <span class="mono-small">
                      {entry.is_dir ? "📁 " : ""}
                      {fileSearch().trim() ? entry.path : entry.name}
                    </span>
                    <Show when={entry.kind}>
                      {(k) => <span class="pill muted">{k()}</span>}
                    </Show>
                  </div>
                </button>
              )}
            </For>
          </div>

          <div class="diff-detail">
            <Show
              when={openedFile()}
              fallback={
                <p class="muted">
                  Select a file or report on the left to inspect Markdown,
                  CSV/TSV tables, JSON, plots, or source code.
                </p>
              }
            >
              {(f) => (
                <>
                  <Show when={props.onOpenInEditor}>
                    <div class="review-file-bar">
                      <span class="muted mono-small">
                        {fileSource() ? `Worktree: ${fileSource()}` : "Target Repo"}
                      </span>
                      <button
                        type="button"
                        class="secondary compact-btn"
                        onClick={() =>
                          props.onOpenInEditor?.(f().path, fileSource() || null)
                        }
                      >
                        Open in Files Editor
                      </button>
                    </div>
                  </Show>
                  <ReportViewer file={f()} worktree={fileSource()} />
                </>
              )}
            </Show>
          </div>
        </div>
      </Show>
    </section>
  );
}
