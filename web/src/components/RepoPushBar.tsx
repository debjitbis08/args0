import { createEffect, createMemo, createSignal, on, Show } from "solid-js";
import { Button } from "../ui";
import { describeRepoPush, formatPushNotice } from "../utils/repoPush";
import type { PushResult, RepoStatusInfo } from "../types";

export default function RepoPushBar(props: {
  refreshKey?: number;
  active?: boolean;
  onRefresh?: () => void;
  onNotice?: (msg: string) => void;
}) {
  const [status, setStatus] = createSignal<RepoStatusInfo | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [loadError, setLoadError] = createSignal<string | null>(null);
  const [pushing, setPushing] = createSignal(false);
  const [pushError, setPushError] = createSignal<string | null>(null);
  const [pushOk, setPushOk] = createSignal<string | null>(null);

  const info = createMemo(() => describeRepoPush(status()));

  let loadSeq = 0;
  const loadStatus = async () => {
    const seq = ++loadSeq;
    setLoading(true);
    setLoadError(null);
    try {
      const res = await fetch("/api/repo/status");
      if (seq !== loadSeq) return;
      if (!res.ok) {
        setLoadError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: RepoStatusInfo = await res.json();
      if (seq !== loadSeq) return;
      setStatus(data);
    } catch (err) {
      if (seq !== loadSeq) return;
      setLoadError(err instanceof Error ? err.message : String(err));
    } finally {
      if (seq === loadSeq) setLoading(false);
    }
  };

  createEffect(
    on(
      () => [props.active ?? true, props.refreshKey ?? 0] as const,
      ([active]) => {
        if (!active) return;
        void loadStatus();
      }
    )
  );

  const handlePush = async () => {
    if (!info().canPush || pushing()) return;
    setPushing(true);
    setPushError(null);
    setPushOk(null);
    try {
      const res = await fetch("/api/repo/push", { method: "POST" });
      if (!res.ok) {
        setPushError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: PushResult = await res.json();
      const msg = formatPushNotice(data);
      setPushOk(msg);
      props.onNotice?.(msg);
      props.onRefresh?.();
      await loadStatus();
    } catch (err) {
      setPushError(err instanceof Error ? err.message : String(err));
    } finally {
      setPushing(false);
    }
  };

  return (
    <Show when={info().visible}>
      <div class="repo-push-bar" aria-label="Push local main to origin/main">
        <div class="repo-push-row">
          <div class="repo-push-meta">
            <code class="mono-small">origin/main</code>
            <span class={`pill ${info().badgeTone}`}>{info().badgeText}</span>
          </div>
          <div class="repo-push-actions">
            <Button
              size="sm"
              lamp={info().behind > 0 ? "amber" : "green"}
              lampOn={
                info().canPush && (info().hasUnpushed || info().behind > 0)
              }
              pending={pushing()}
              pendingLabel="Pushing…"
              disabled={!info().canPush || loading()}
              title={
                info().disabledReason ??
                "Push local main to origin/main (fast-forward only)"
              }
              onClick={() => void handlePush()}
            >
              Push to origin/main
            </Button>
            <button
              type="button"
              class="compact-btn"
              aria-label="Refresh origin/main status"
              title="Refresh origin/main status"
              disabled={loading() || pushing()}
              onClick={() => {
                setPushError(null);
                setPushOk(null);
                void loadStatus();
              }}
            >
              {loading() ? "…" : "↻"}
            </button>
          </div>
        </div>
        <Show when={loadError()}>
          {(err) => <div class="banner-err">{err()}</div>}
        </Show>
        <Show when={pushError()}>
          {(err) => <div class="banner-err">{err()}</div>}
        </Show>
        <Show when={pushOk()}>
          {(ok) => <div class="banner-ok">{ok()}</div>}
        </Show>
      </div>
    </Show>
  );
}
