import { createEffect, createMemo, createSignal, on, Show } from "solid-js";
import ChecksStrip from "./ChecksStrip";
import { Button } from "../ui";
import {
  fetchChecksReadiness,
  readinessKey,
  readinessNeedsConfirm,
} from "../utils/checksReadiness";
import { MergeVerificationGate, verifyMergeTarget } from "../utils/mergeGate";
import type {
  ChecksReadiness,
  CommitResult,
  GeneratedCommitMessageResponse,
  PromoteResult,
  SyncResult,
  WorktreeStatusResponse,
} from "../types";

export default function ThreadWorktreePanel(props: {
  slug: string;
  conversationId: string;
  coderRole?: string;
  /** Incrementing this reloads the worktree status and checks. */
  refreshKey?: number;
  onRefresh: () => void;
  onOpenReview: (slug: string) => void;
  onFixFailure?: (prompt: string) => void;
  onNotice?: (msg: string) => void;
  onClose?: () => void;
}) {
  const [status, setStatus] = createSignal<WorktreeStatusResponse | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [loadError, setLoadError] = createSignal<string | null>(null);

  const [commitMsg, setCommitMsg] = createSignal("");
  const [generatingMsg, setGeneratingMsg] = createSignal(false);
  const [squashMerge, setSquashMerge] = createSignal(false);
  const [removeAfterMerge, setRemoveAfterMerge] = createSignal(false);
  const [allowOutside, setAllowOutside] = createSignal(false);

  const [branchPromoteOpen, setBranchPromoteOpen] = createSignal(false);
  const [branchInput, setBranchInput] = createSignal("");

  const [confirmDelete, setConfirmDelete] = createSignal(false);
  const [deleteNeedsForce, setDeleteNeedsForce] = createSignal(false);

  const [actionBusy, setActionBusy] = createSignal(false);
  const [actionError, setActionError] = createSignal<string | null>(null);
  const [actionOk, setActionOk] = createSignal<string | null>(null);

  const [readiness, setReadinessRaw] = createSignal<ChecksReadiness>({
    kind: "loading",
  });
  const [mergeVerifying, setMergeVerifying] = createSignal(false);
  const [checksRefreshKey, setChecksRefreshKey] = createSignal(0);
  const [confirmUncheckedMerge, setConfirmUncheckedMerge] = createSignal<
    string | null
  >(null);

  const setReadiness = (next: ChecksReadiness) => {
    if (readinessKey(next) !== readinessKey(readiness())) {
      setConfirmUncheckedMerge(null);
    }
    setReadinessRaw(next);
  };

  const mergeGate = new MergeVerificationGate();

  const currentMergeSlug = () =>
    status()?.slug === props.slug ? props.slug : null;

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

  const resetConfirmations = () => {
    setConfirmUncheckedMerge(null);
    setConfirmDelete(false);
    setDeleteNeedsForce(false);
  };

  let loadSeq = 0;
  const loadStatus = async (slug: string) => {
    const seq = ++loadSeq;
    setLoading(true);
    setLoadError(null);
    mergeGate.invalidate();
    resetConfirmations();
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(slug)}/status`
      );
      if (seq !== loadSeq) return;
      if (!res.ok) {
        setLoadError((await res.text()) || `HTTP ${res.status}`);
        setStatus(null);
        return;
      }
      const data: WorktreeStatusResponse = await res.json();
      if (seq !== loadSeq) return;
      setStatus(data);
      setChecksRefreshKey((n) => n + 1);
    } catch (err) {
      if (seq !== loadSeq) return;
      setLoadError(err instanceof Error ? err.message : String(err));
    } finally {
      if (seq === loadSeq) setLoading(false);
    }
  };

  createEffect(
    on(
      () => [props.slug, props.refreshKey ?? 0] as const,
      ([slug]) => {
        setActionError(null);
        void loadStatus(slug);
      }
    )
  );

  const eligibleFiles = createMemo(() => {
    const st = status();
    if (!st) return [] as string[];
    return st.files
      .filter((f) => f.policy !== "ignored")
      .map((f) => f.path);
  });

  const hasOutsideAllowed = createMemo(() => {
    const st = status();
    if (!st) return false;
    return st.files.some((f) => f.policy === "outside-allowed");
  });

  const hasChangesToShip = createMemo(() => {
    const st = status();
    if (!st) return false;
    return eligibleFiles().length > 0 || st.ahead_of_repo_head > 0;
  });

  const canMergeToHead = createMemo(() => {
    const st = status();
    if (!st) return false;
    if (st.slug === "workspace-repo") return false;
    if (!st.repo_status.is_clean || st.repo_status.is_detached) return false;
    if (!hasChangesToShip()) return false;
    if (hasOutsideAllowed() && !allowOutside()) return false;
    return true;
  });

  const requestGeneratedMessage = async (
    st: WorktreeStatusResponse
  ): Promise<string | null> => {
    setGeneratingMsg(true);
    setActionError(null);
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/commit-message`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            files: eligibleFiles(),
            conversation_id: props.conversationId,
            scope:
              eligibleFiles().length === 0 && st.ahead_of_repo_head > 0
                ? "committed"
                : "uncommitted",
          }),
        }
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return null;
      }
      const data: GeneratedCommitMessageResponse = await res.json();
      setCommitMsg(data.message);
      if (data.source === "fallback") {
        props.onNotice?.("Generated commit message from worktree summary");
      }
      return data.message;
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
      return null;
    } finally {
      setGeneratingMsg(false);
    }
  };

  const handleGenerateMessage = async () => {
    const st = status();
    if (!st) return;
    await requestGeneratedMessage(st);
  };

  const handleCommit = async () => {
    const st = status();
    if (!st || eligibleFiles().length === 0) return;
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    resetConfirmations();
    try {
      let msg = commitMsg().trim();
      if (!msg) {
        const generated = await requestGeneratedMessage(st);
        if (!generated) return;
        msg = generated.trim();
      }
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/commit`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            message: msg,
            files: eligibleFiles(),
            branch: null,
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
      const notice = `Committed ${data.files.length} file(s) to ${data.branch} (${data.commit_short})`;
      setActionOk(notice);
      setCommitMsg("");
      props.onNotice?.(notice);
      props.onRefresh();
      await loadStatus(st.slug);
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  };

  const handlePromote = async (
    mode: "branch" | "head",
    expectedSlug?: string
  ) => {
    const st = status();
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
      st.slug !== "workspace-repo";

    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    resetConfirmations();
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
            files: eligibleFiles(),
            allow_outside_allowed: allowOutside(),
            squash: mode === "head" ? squashMerge() : false,
            remove_worktree_after: doRemove,
            delete_branch: doRemove,
            conversation_id: props.conversationId,
            source_message_ids: st.diff_message_ids,
          }),
        }
      );
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: PromoteResult = await res.json();
      let msg: string;
      if (data.mode === "head") {
        msg = `Merged to ${data.target_branch} at ${data.commit_short}`;
        if (data.worktree_removed) {
          msg += "; worktree removed";
        } else if (data.synced_to_head) {
          msg += "; worktree synced";
        }
        if (data.sync_warning) {
          msg += ` (${data.sync_warning})`;
        }
      } else {
        msg = `Promoted to branch ${data.target_branch} at ${data.commit_short}`;
      }
      setActionOk(msg);
      setCommitMsg("");
      setBranchPromoteOpen(false);
      props.onNotice?.(msg);
      props.onRefresh();
      if (data.worktree_removed) {
        props.onClose?.();
      } else {
        await loadStatus(st.slug);
      }
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  };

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
      setActionError(
        `Worktree changed while verifying checks for ${slug}; merge cancelled.`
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

  const handleSync = async () => {
    const st = status();
    if (!st) return;
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    resetConfirmations();
    try {
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}/sync`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ strategy: "rebase" }),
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
      const msg = `Synced ${st.slug} with ${target} at ${data.new_head_short}${stashNote}`;
      setActionOk(msg);
      props.onNotice?.(msg);
      props.onRefresh();
      await loadStatus(st.slug);
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  };

  const handleDeleteWorktree = async (force: boolean) => {
    const st = status();
    if (!st) return;
    setActionBusy(true);
    setActionError(null);
    setActionOk(null);
    try {
      const params = new URLSearchParams({ delete_branch: "true" });
      if (force) params.set("force", "true");
      const res = await fetch(
        `/api/worktrees/${encodeURIComponent(st.slug)}?${params.toString()}`,
        { method: "DELETE" }
      );
      if (res.status === 409 && !force) {
        setDeleteNeedsForce(true);
        setActionError((await res.text()) || "Worktree has unmerged changes.");
        return;
      }
      if (!res.ok) {
        setActionError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      props.onNotice?.(`Deleted worktree ${st.slug}`);
      props.onRefresh();
      props.onClose?.();
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  };

  return (
    <section
      class="thread-wt-panel"
      aria-label={`Worktree controls for ${props.slug}`}
    >
      <div class="thread-wt-hdr">
        <div class="thread-wt-hdr-left">
          <code class="mono-small">{props.slug}</code>
          <Show when={status()}>
            {(st) => (
              <>
                <Show when={st().branch}>
                  {(b) => <span class="pill muted">{b()}</span>}
                </Show>
                <Show when={st().dirty_files > 0}>
                  <span class="pill warning">
                    {st().dirty_files} uncommitted
                  </span>
                </Show>
                <Show when={st().ahead_of_repo_head > 0}>
                  <span class="pill ok-pill">
                    {st().ahead_of_repo_head} ahead
                  </span>
                </Show>
                <Show when={st().behind_repo_head > 0}>
                  <span class="pill warning">
                    {st().behind_repo_head} behind{" "}
                    {st().repo_status.branch ?? "main"}
                  </span>
                </Show>
                <Show
                  when={
                    st().dirty_files === 0 &&
                    st().ahead_of_repo_head === 0 &&
                    st().behind_repo_head === 0
                  }
                >
                  <span class="pill muted">
                    up to date with {st().repo_status.branch ?? "main"}
                  </span>
                </Show>
              </>
            )}
          </Show>
        </div>
        <div class="thread-wt-hdr-right">
          <Show
            when={
              status() &&
              status()!.slug !== "workspace-repo" &&
              status()!.behind_repo_head > 0
            }
          >
            <button
              type="button"
              class="compact-btn"
              disabled={actionBusy()}
              onClick={() => void handleSync()}
            >
              Sync with {status()!.repo_status.branch ?? "main"}
            </button>
          </Show>
          <button
            type="button"
            class="link-btn"
            onClick={() => props.onOpenReview(props.slug)}
          >
            Open in Review
          </button>
          <button
            type="button"
            class="compact-btn"
            disabled={loading()}
            title="Refresh worktree status and checks"
            onClick={() => void loadStatus(props.slug)}
          >
            {loading() ? "…" : "↻"}
          </button>
          <Show when={props.onClose}>
            <button
              type="button"
              class="compact-btn"
              aria-label="Close worktree panel"
              onClick={() => props.onClose?.()}
            >
              ×
            </button>
          </Show>
        </div>
      </div>

      <Show when={loadError()}>
        {(err) => <div class="err-banner">{err()}</div>}
      </Show>

      <Show when={status()}>
        {(st) => (
          <div class="thread-wt-body">
            <ChecksStrip
              slug={st().slug}
              refreshKey={checksRefreshKey()}
              coderRole={props.coderRole}
              onReadiness={setReadiness}
              onFixFailure={props.onFixFailure}
              onNotice={props.onNotice}
            />

            <Show
              when={
                st().slug !== "workspace-repo" &&
                (!st().repo_status.is_clean || st().repo_status.is_detached)
              }
            >
              <div class="warn-banner">
                <span>
                  <Show
                    when={st().repo_status.is_detached}
                    fallback={
                      <>
                        Target repository{" "}
                        <code>{st().repo_status.branch ?? "HEAD"}</code> has{" "}
                        <strong>
                          {st().repo_status.dirty_files} uncommitted file(s)
                        </strong>
                        . Commit or stash them in the main repo before merging.
                      </>
                    }
                  >
                    Target repository is on a detached HEAD. Check out a branch
                    in the main repo before merging.
                  </Show>
                </span>
              </div>
            </Show>

            <Show when={hasOutsideAllowed()}>
              <label class="checkbox-inline thread-wt-warn-check">
                <input
                  type="checkbox"
                  checked={allowOutside()}
                  onChange={(e) => setAllowOutside(e.currentTarget.checked)}
                />
                <span>
                  Include changes outside <code>allowed_paths</code>
                </span>
              </label>
            </Show>

            <div class="thread-wt-msg-row">
              <input
                type="text"
                value={commitMsg()}
                onInput={(e) => setCommitMsg(e.currentTarget.value)}
                placeholder={
                  eligibleFiles().length > 0
                    ? "Commit / merge message (or leave blank to auto-generate on commit)…"
                    : `Merge message (optional, default from ${st().slug})…`
                }
              />
              <Button
                size="sm"
                lamp="amber"
                pending={generatingMsg()}
                pendingLabel="Generating…"
                disabled={actionBusy() || !hasChangesToShip()}
                title="Generate a commit message from the current worktree diff"
                onClick={() => void handleGenerateMessage()}
              >
                Generate
              </Button>
            </div>

            <Show when={readinessWarning() && hasChangesToShip()}>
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

            <Show when={actionError()}>
              {(err) => <div class="err-banner">{err()}</div>}
            </Show>
            <Show when={actionOk()}>
              {(ok) => <div class="ok-banner">{ok()}</div>}
            </Show>

            <div class="thread-wt-actions">
              <div class="wt-action-bar">
                <Show when={eligibleFiles().length > 0}>
                  <button
                    type="button"
                    class="secondary compact-btn"
                    disabled={
                      actionBusy() ||
                      generatingMsg() ||
                      (hasOutsideAllowed() && !allowOutside())
                    }
                    title={
                      commitMsg().trim()
                        ? "Commit uncommitted changes to the worktree branch"
                        : "Generate a commit message and commit uncommitted changes to the worktree branch"
                    }
                    onClick={() => void handleCommit()}
                  >
                    {commitMsg().trim() ? "Commit" : "✨ Generate & Commit"}
                  </button>
                </Show>

                <Show when={st().slug !== "workspace-repo"}>
                  <button
                    type="button"
                    class={
                      needsMergeConfirm() &&
                      confirmUncheckedMerge() === st().slug
                        ? "danger-btn compact-btn"
                        : "primary compact-btn"
                    }
                    disabled={
                      actionBusy() || mergeVerifying() || !canMergeToHead()
                    }
                    onClick={() => void handleMergeClick(st().slug)}
                  >
                    {mergeVerifying()
                      ? "Verifying checks…"
                      : needsMergeConfirm() &&
                        confirmUncheckedMerge() === st().slug
                      ? readiness().kind === "summary"
                        ? "Confirm merge without passing checks"
                        : "Confirm merge without verified checks"
                      : `Merge to ${st().repo_status.branch ?? "main"}`}
                  </button>
                </Show>

                <Show when={hasChangesToShip()}>
                  <button
                    type="button"
                    class="compact-btn"
                    disabled={actionBusy()}
                    onClick={() => setBranchPromoteOpen((v) => !v)}
                  >
                    {branchPromoteOpen() ? "Cancel Branch" : "Promote to Branch…"}
                  </button>
                </Show>

                <Show when={st().slug !== "workspace-repo"}>
                  <Show when={st().ahead_of_repo_head > 0}>
                    <label class="checkbox-inline">
                      <input
                        type="checkbox"
                        checked={squashMerge()}
                        onChange={(e) =>
                          setSquashMerge(e.currentTarget.checked)
                        }
                      />
                      <span>Squash</span>
                    </label>
                  </Show>
                  <label class="checkbox-inline">
                    <input
                      type="checkbox"
                      checked={removeAfterMerge()}
                      onChange={(e) =>
                        setRemoveAfterMerge(e.currentTarget.checked)
                      }
                    />
                    <span>Delete worktree after merge</span>
                  </label>
                </Show>
              </div>

              <Show when={st().slug !== "workspace-repo"}>
                <div class="thread-wt-delete">
                  <Show
                    when={confirmDelete()}
                    fallback={
                      <button
                        type="button"
                        class="danger-btn compact-btn"
                        disabled={actionBusy()}
                        onClick={() => {
                          resetConfirmations();
                          setConfirmDelete(true);
                        }}
                      >
                        Delete Worktree
                      </button>
                    }
                  >
                    <button
                      type="button"
                      class="danger-btn compact-btn"
                      disabled={actionBusy()}
                      onClick={() =>
                        void handleDeleteWorktree(deleteNeedsForce())
                      }
                    >
                      {deleteNeedsForce()
                        ? "Force Delete Worktree"
                        : "Confirm Delete"}
                    </button>
                    <button
                      type="button"
                      class="compact-btn"
                      onClick={() => {
                        setConfirmDelete(false);
                        setDeleteNeedsForce(false);
                      }}
                    >
                      Cancel
                    </button>
                  </Show>
                </div>
              </Show>
            </div>

            <Show when={branchPromoteOpen()}>
              <div class="thread-wt-branch-row">
                <input
                  type="text"
                  value={branchInput()}
                  onInput={(e) => setBranchInput(e.currentTarget.value)}
                  placeholder={`Target branch (default: args0/${st().slug})`}
                />
                <button
                  type="button"
                  class="secondary compact-btn"
                  disabled={
                    actionBusy() ||
                    !hasChangesToShip() ||
                    (hasOutsideAllowed() && !allowOutside())
                  }
                  onClick={() => void handlePromote("branch")}
                >
                  Promote to Branch
                </button>
              </div>
            </Show>
          </div>
        )}
      </Show>
    </section>
  );
}
