import { createEffect, createMemo, createSignal, For, onMount, Show } from "solid-js";
import type {
  ArtifactManifest,
  ArtifactsOverviewResponse,
  ArtifactSummary,
  BackupRunResult,
  BackupsOverviewResponse,
  BackupStatusView,
  BackupVerifyReport,
  GcReport,
  LinkMode,
  LinkResult,
  TransferReport,
  VerifyReport,
  WorktreeInfo,
} from "../types";

type VaultSubTab = "artifacts" | "backups";

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 * 1024 * 1024)
    return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
}

function formatTs(unixSec?: number | null): string {
  if (!unixSec) return "never";
  return new Date(unixSec * 1000).toLocaleString();
}

export default function VaultPanel(props: {
  mode?: "all" | "backups";
  activeConversationId: string;
  worktrees: WorktreeInfo[];
  artifactsTick?: number;
  backupsTick?: number;
  backupStatusEvent?: BackupStatusView | null;
  verifyRole?: string;
  onAskReferee: (prompt: string) => void;
}) {
  const backupsOnly = () => props.mode === "backups";
  const verifyRoleName = () => props.verifyRole?.trim() || "Referee";
  const [subTab, setSubTab] = createSignal<VaultSubTab>(
    backupsOnly() ? "backups" : "artifacts"
  );

  // Sealed Artifacts state
  const [overview, setOverview] = createSignal<ArtifactsOverviewResponse | null>(
    null
  );
  const [selectedId, setSelectedId] = createSignal<string | null>(null);
  const [manifest, setManifest] = createSignal<ArtifactManifest | null>(null);
  const [fileFilter, setFileFilter] = createSignal("");
  const [artBusy, setArtBusy] = createSignal(false);
  const [artErr, setArtErr] = createSignal<string | null>(null);
  const [artOk, setArtOk] = createSignal<string | null>(null);
  const [verifyRep, setVerifyRep] = createSignal<VerifyReport | null>(null);

  // Artifact action panels
  const [sealOpen, setSealOpen] = createSignal(false);
  const [sealName, setSealName] = createSignal("");
  const [sealDir, setSealDir] = createSignal("");
  const [sealWt, setSealWt] = createSignal("");
  const [sealManifestOut, setSealManifestOut] = createSignal("");
  const [sealCmd, setSealCmd] = createSignal("");
  const [sealRecord, setSealRecord] = createSignal(true);

  const [pullOpen, setPullOpen] = createSignal(false);
  const [pullName, setPullName] = createSignal("");
  const [pullManifestPath, setPullManifestPath] = createSignal("");
  const [pullRemote, setPullRemote] = createSignal("");
  const [pullRecord, setPullRecord] = createSignal(true);

  const [cfgOpen, setCfgOpen] = createSignal(false);
  const [cfgCasDir, setCfgCasDir] = createSignal("");
  const [cfgRemote, setCfgRemote] = createSignal("");

  const [linkOpen, setLinkOpen] = createSignal(false);
  const [linkDest, setLinkDest] = createSignal("");
  const [linkWt, setLinkWt] = createSignal("");
  const [linkMode, setLinkMode] = createSignal<LinkMode>("symlink");

  const [verifyDirOpen, setVerifyDirOpen] = createSignal(false);
  const [verifyDirPath, setVerifyDirPath] = createSignal("");
  const [verifyDirWt, setVerifyDirWt] = createSignal("");
  const [verifyStrict, setVerifyStrict] = createSignal(false);

  const [pushRemoteInput, setPushRemoteInput] = createSignal("");

  // Backups state
  const [backups, setBackups] = createSignal<BackupsOverviewResponse | null>(
    null
  );
  const [bkpBusy, setBkpBusy] = createSignal(false);
  const [bkpErr, setBkpErr] = createSignal<string | null>(null);
  const [bkpOk, setBkpOk] = createSignal<string | null>(null);
  const [bkpVerify, setBkpVerify] = createSignal<BackupVerifyReport | null>(
    null
  );
  const [bkpCfgOpen, setBkpCfgOpen] = createSignal(false);
  const [bkpTargetDir, setBkpTargetDir] = createSignal("");
  const [bkpInterval, setBkpInterval] = createSignal("24");
  const [bkpKeep, setBkpKeep] = createSignal("14");
  const [bkpRemote, setBkpRemote] = createSignal("");
  const [confirmDeleteBkp, setConfirmDeleteBkp] = createSignal<string | null>(
    null
  );

  const loadArtifacts = async (selectRoot?: string) => {
    const res = await fetch("/api/artifacts");
    if (!res.ok) {
      setArtErr((await res.text()) || `HTTP ${res.status}`);
      return;
    }
    const data: ArtifactsOverviewResponse = await res.json();
    setOverview(data);
    if (!cfgOpen()) {
      setCfgCasDir(data.cas_dir);
      setCfgRemote(data.remote ?? "");
    }
    const targetRoot = selectRoot || selectedId();
    if (
      targetRoot &&
      data.artifacts.some((a) => a.sha256_root === targetRoot)
    ) {
      await openArtifact(targetRoot);
    } else if (data.artifacts.length > 0 && !selectedId()) {
      await openArtifact(data.artifacts[0].sha256_root);
    } else if (data.artifacts.length === 0) {
      setSelectedId(null);
      setManifest(null);
    }
  };

  const openArtifact = async (shaOrName: string) => {
    setSelectedId(shaOrName);
    setVerifyRep(null);
    const res = await fetch(`/api/artifacts/${encodeURIComponent(shaOrName)}`);
    if (res.ok) {
      const m: ArtifactManifest = await res.json();
      setManifest(m);
      setSelectedId(m.sha256_root);
    }
  };

  const loadBackups = async () => {
    const res = await fetch("/api/backups");
    if (!res.ok) {
      setBkpErr((await res.text()) || `HTTP ${res.status}`);
      return;
    }
    const data: BackupsOverviewResponse = await res.json();
    setBackups(data);
    if (!bkpCfgOpen()) {
      setBkpTargetDir(data.status.target_dir);
      setBkpInterval(String(data.status.interval_hours));
      setBkpKeep(String(data.status.keep_snapshots));
      setBkpRemote(data.status.remote ?? "");
    }
  };

  onMount(() => {
    if (!backupsOnly()) {
      void loadArtifacts();
    }
    void loadBackups();
  });

  createEffect(() => {
    if ((props.artifactsTick ?? 0) > 0 && !backupsOnly()) {
      void loadArtifacts();
    }
  });

  createEffect(() => {
    if ((props.backupsTick ?? 0) > 0) {
      void loadBackups();
    }
  });

  createEffect(() => {
    const st = props.backupStatusEvent;
    if (st) {
      setBackups((prev) => (prev ? { ...prev, status: st } : prev));
    }
  });

  const filteredFiles = createMemo(() => {
    const m = manifest();
    if (!m) return [];
    const q = fileFilter().trim().toLowerCase();
    if (!q) return m.files;
    return m.files.filter(
      (f) =>
        f.rel_path.toLowerCase().includes(q) ||
        f.sha256.toLowerCase().includes(q)
    );
  });

  const submitSeal = async (e: Event) => {
    e.preventDefault();
    if (!sealName().trim() || !sealDir().trim()) return;
    setArtBusy(true);
    setArtErr(null);
    setArtOk(null);
    try {
      const res = await fetch("/api/artifacts/seal", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: sealName().trim(),
          dir: sealDir().trim(),
          worktree: sealWt() || null,
          manifest_out: sealManifestOut().trim() || null,
          command: sealCmd().trim() || null,
          record_message: sealRecord(),
          conversation_id: props.activeConversationId,
        }),
      });
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const created: ArtifactManifest = await res.json();
      setSealOpen(false);
      setSealName("");
      setSealDir("");
      setSealManifestOut("");
      setSealCmd("");
      setArtOk(
        `Sealed ${created.name} (${created.files.length} files, root=${created.sha256_root.slice(0, 12)})`
      );
      await loadArtifacts(created.sha256_root);
    } finally {
      setArtBusy(false);
    }
  };

  const submitPull = async (e: Event) => {
    e.preventDefault();
    if (!pullName().trim() && !pullManifestPath().trim()) return;
    setArtBusy(true);
    setArtErr(null);
    setArtOk(null);
    try {
      const res = await fetch("/api/artifacts/pull", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name_or_root: pullName().trim() || null,
          manifest_path: pullManifestPath().trim() || null,
          remote: pullRemote().trim() || null,
          record_message: pullRecord(),
          conversation_id: props.activeConversationId,
        }),
      });
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const rep: TransferReport = await res.json();
      setPullOpen(false);
      setArtOk(
        `Pulled ${rep.name}: ${rep.transferred_objects} downloaded (${formatBytes(rep.transferred_bytes)}), ${rep.skipped_objects} cached`
      );
      await loadArtifacts(rep.sha256_root);
    } finally {
      setArtBusy(false);
    }
  };

  const saveArtConfig = async (e: Event) => {
    e.preventDefault();
    setArtBusy(true);
    setArtErr(null);
    setArtOk(null);
    try {
      const res = await fetch("/api/artifacts/config", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          cas_dir: cfgCasDir().trim() || null,
          remote: cfgRemote().trim() || null,
        }),
      });
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: ArtifactsOverviewResponse = await res.json();
      setOverview(data);
      setCfgOpen(false);
      setArtOk("Saved artifact CAS settings");
    } finally {
      setArtBusy(false);
    }
  };

  const runVerifyCas = async () => {
    const m = manifest();
    if (!m) return;
    setArtBusy(true);
    setArtErr(null);
    try {
      const res = await fetch(
        `/api/artifacts/${encodeURIComponent(m.sha256_root)}/verify`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({}),
        }
      );
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setVerifyRep(await res.json());
    } finally {
      setArtBusy(false);
    }
  };

  const submitVerifyDir = async (e: Event) => {
    e.preventDefault();
    const m = manifest();
    if (!m || !verifyDirPath().trim()) return;
    setArtBusy(true);
    setArtErr(null);
    try {
      const res = await fetch(
        `/api/artifacts/${encodeURIComponent(m.sha256_root)}/verify`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            dir: verifyDirPath().trim(),
            worktree: verifyDirWt() || null,
            strict: verifyStrict(),
          }),
        }
      );
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setVerifyRep(await res.json());
    } finally {
      setArtBusy(false);
    }
  };

  const submitLink = async (e: Event) => {
    e.preventDefault();
    const m = manifest();
    if (!m || !linkDest().trim()) return;
    setArtBusy(true);
    setArtErr(null);
    setArtOk(null);
    try {
      const res = await fetch(
        `/api/artifacts/${encodeURIComponent(m.sha256_root)}/link`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            dest: linkDest().trim(),
            worktree: linkWt() || null,
            mode: linkMode(),
          }),
        }
      );
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const rep: LinkResult = await res.json();
      setLinkOpen(false);
      setLinkDest("");
      setArtOk(
        `Linked ${rep.name} (${rep.mode}, ${rep.file_count} files) -> ${rep.dest}`
      );
    } finally {
      setArtBusy(false);
    }
  };

  const runPush = async () => {
    const m = manifest();
    if (!m) return;
    setArtBusy(true);
    setArtErr(null);
    setArtOk(null);
    try {
      const res = await fetch(
        `/api/artifacts/${encodeURIComponent(m.sha256_root)}/push`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            remote: pushRemoteInput().trim() || null,
          }),
        }
      );
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const rep: TransferReport = await res.json();
      setArtOk(
        `Pushed ${rep.name} to ${rep.remote}: ${rep.transferred_objects} uploaded (${formatBytes(rep.transferred_bytes)}), ${rep.skipped_objects} skipped`
      );
    } finally {
      setArtBusy(false);
    }
  };

  const runGc = async () => {
    setArtBusy(true);
    setArtErr(null);
    setArtOk(null);
    try {
      const res = await fetch("/api/artifacts/gc", { method: "POST" });
      if (!res.ok) {
        setArtErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const rep: GcReport = await res.json();
      setArtOk(
        `GC complete: removed ${rep.removed_objects} orphan(s), reclaimed ${formatBytes(rep.reclaimed_bytes)} (${rep.remaining_objects} kept)`
      );
      await loadArtifacts();
    } finally {
      setArtBusy(false);
    }
  };

  const runBackupNow = async () => {
    setBkpBusy(true);
    setBkpErr(null);
    setBkpOk(null);
    try {
      const res = await fetch("/api/backups/run", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ push_remote: true }),
      });
      if (!res.ok) {
        setBkpErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const rep: BackupRunResult = await res.json();
      if (rep.remote_error) {
        setBkpErr(
          `Snapshot ${rep.snapshot.filename} saved, but remote push failed: ${rep.remote_error}`
        );
      } else {
        setBkpOk(
          `Created ${rep.snapshot.filename} (${formatBytes(rep.snapshot.bytes)})${
            rep.remote_pushed ? " · pushed to remote" : ""
          }`
        );
      }
      await loadBackups();
    } finally {
      setBkpBusy(false);
    }
  };

  const verifyBackup = async (filename: string) => {
    setBkpBusy(true);
    setBkpErr(null);
    try {
      const res = await fetch("/api/backups/verify", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ filename }),
      });
      if (!res.ok) {
        setBkpErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setBkpVerify(await res.json());
    } finally {
      setBkpBusy(false);
    }
  };

  const deleteBackup = async (filename: string) => {
    setBkpBusy(true);
    setBkpErr(null);
    try {
      const res = await fetch(
        `/api/backups/${encodeURIComponent(filename)}`,
        { method: "DELETE" }
      );
      if (!res.ok) {
        setBkpErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setConfirmDeleteBkp(null);
      setBkpOk(`Deleted snapshot ${filename}`);
      await loadBackups();
    } finally {
      setBkpBusy(false);
    }
  };

  const saveBackupConfig = async (e: Event) => {
    e.preventDefault();
    setBkpBusy(true);
    setBkpErr(null);
    setBkpOk(null);
    try {
      const interval = Math.max(0, Number(bkpInterval()) || 0);
      const keep = Math.max(0, Number(bkpKeep()) || 0);
      const res = await fetch("/api/backups/config", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          target_dir: bkpTargetDir().trim() || null,
          interval_hours: interval,
          keep_snapshots: keep,
          remote: bkpRemote().trim() || null,
        }),
      });
      if (!res.ok) {
        setBkpErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setBkpCfgOpen(false);
      setBkpOk("Saved backup schedule & retention policy");
      await loadBackups();
    } finally {
      setBkpBusy(false);
    }
  };

  return (
    <section class="panel vault-panel">
      <div class="review-topbar">
        <div>
          <h3>
            {backupsOnly()
              ? "Hot SQLite Backups"
              : "Sealed Artifacts & Hot Backups"}
          </h3>
          <p class="muted studio-sub">
            {backupsOnly() ? (
              <>
                Scheduled <code>VACUUM INTO</code> zstd backups of{" "}
                <code>state.db</code>.
              </>
            ) : (
              <>
                SHA-256 content-addressed Tier-2 experiment blocks and scheduled{" "}
                <code>VACUUM INTO</code> zstd backups.
              </>
            )}
          </p>
        </div>
        <Show when={!backupsOnly()}>
          <div class="review-subtabs">
            <button
              type="button"
              class={`chip-btn ${subTab() === "artifacts" ? "active-chip" : ""}`}
              onClick={() => setSubTab("artifacts")}
            >
              Sealed Artifacts ({overview()?.artifacts.length ?? 0})
            </button>
            <button
              type="button"
              class={`chip-btn ${subTab() === "backups" ? "active-chip" : ""}`}
              onClick={() => setSubTab("backups")}
            >
              Backups ({backups()?.snapshots.length ?? 0})
            </button>
          </div>
        </Show>
      </div>

      <Show when={!backupsOnly() && subTab() === "artifacts"}>
        <div class="card vault-summary-bar">
          <div class="wt-status-bar">
            <span class="pill muted mono-small">
              CAS: {overview()?.cas_dir ?? "..."}
            </span>
            <span class="pill muted">
              {overview()?.object_count ?? 0} objects ·{" "}
              {formatBytes(overview()?.object_bytes ?? 0)}
            </span>
            <Show when={overview()?.remote}>
              {(r) => <span class="pill model-pill">remote: {r()}</span>}
            </Show>
          </div>
          <div class="wt-action-bar">
            <button
              type="button"
              class="primary compact-btn"
              onClick={() => setSealOpen((v) => !v)}
            >
              {sealOpen() ? "Close Seal" : "+ Seal Directory"}
            </button>
            <button
              type="button"
              class="compact-btn"
              onClick={() => setPullOpen((v) => !v)}
            >
              {pullOpen() ? "Close Pull" : "Pull Remote"}
            </button>
            <button
              type="button"
              class="compact-btn"
              onClick={() => setCfgOpen((v) => !v)}
            >
              {cfgOpen() ? "Close Settings" : "CAS Settings"}
            </button>
            <button
              type="button"
              class="compact-btn"
              disabled={artBusy()}
              onClick={() => void runGc()}
            >
              Run GC
            </button>
            <button
              type="button"
              class="compact-btn"
              onClick={() => void loadArtifacts()}
            >
              Refresh
            </button>
          </div>
        </div>

        <Show when={artErr()}>
          <div class="banner-err">{artErr()}</div>
        </Show>
        <Show when={artOk()}>
          <div class="banner-ok">{artOk()}</div>
        </Show>

        <Show when={sealOpen()}>
          <form class="card ledger-form" onSubmit={submitSeal}>
            <strong>Seal Experiment Directory into Tier-2 CAS</strong>
            <div class="field-grid">
              <label class="field">
                <span>Artifact Name</span>
                <input
                  type="text"
                  required
                  placeholder="sri-seed42"
                  value={sealName()}
                  onInput={(e) => setSealName(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Relative Directory Path</span>
                <input
                  type="text"
                  required
                  placeholder="reports/exp1"
                  value={sealDir()}
                  onInput={(e) => setSealDir(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Source Root (Repo or Worktree)</span>
                <select
                  value={sealWt()}
                  onChange={(e) => setSealWt(e.currentTarget.value)}
                >
                  <option value="">repo</option>
                  <For each={props.worktrees}>
                    {(wt) => <option value={wt.slug}>{wt.slug}</option>}
                  </For>
                </select>
              </label>
              <label class="field">
                <span>Tier-1 Manifest Output Path (optional)</span>
                <input
                  type="text"
                  placeholder="manifests/sri-seed42.json"
                  value={sealManifestOut()}
                  onInput={(e) => setSealManifestOut(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Command Provenance (optional)</span>
                <input
                  type="text"
                  placeholder="python run_gate.py --seed 42"
                  value={sealCmd()}
                  onInput={(e) => setSealCmd(e.currentTarget.value)}
                />
              </label>
            </div>
            <label class="checkbox-row">
              <input
                type="checkbox"
                checked={sealRecord()}
                onChange={(e) => setSealRecord(e.currentTarget.checked)}
              />
              <span>Record Artifact #ID in active Stream thread</span>
            </label>
            <div class="composer-actions">
              <button
                type="button"
                class="secondary"
                onClick={() => setSealOpen(false)}
              >
                Cancel
              </button>
              <button type="submit" class="primary" disabled={artBusy()}>
                Seal Directory
              </button>
            </div>
          </form>
        </Show>

        <Show when={pullOpen()}>
          <form class="card ledger-form" onSubmit={submitPull}>
            <strong>Pull Sealed Artifact from Remote (SHA-256 Verified)</strong>
            <div class="field-grid">
              <label class="field">
                <span>Artifact Name or Root SHA-256</span>
                <input
                  type="text"
                  placeholder="sri-seed42"
                  value={pullName()}
                  onInput={(e) => setPullName(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Or Tier-1 Manifest Path (relative)</span>
                <input
                  type="text"
                  placeholder="manifests/sri-seed42.json"
                  value={pullManifestPath()}
                  onInput={(e) => setPullManifestPath(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Remote URI (optional if configured)</span>
                <input
                  type="text"
                  placeholder={
                    overview()?.remote || "ssh://host/data/cas or s3://bucket/cas"
                  }
                  value={pullRemote()}
                  onInput={(e) => setPullRemote(e.currentTarget.value)}
                />
              </label>
            </div>
            <label class="checkbox-row">
              <input
                type="checkbox"
                checked={pullRecord()}
                onChange={(e) => setPullRecord(e.currentTarget.checked)}
              />
              <span>Record Pulled Artifact #ID in active Stream thread</span>
            </label>
            <div class="composer-actions">
              <button
                type="button"
                class="secondary"
                onClick={() => setPullOpen(false)}
              >
                Cancel
              </button>
              <button type="submit" class="primary" disabled={artBusy()}>
                Pull & Verify
              </button>
            </div>
          </form>
        </Show>

        <Show when={cfgOpen()}>
          <form class="card ledger-form" onSubmit={saveArtConfig}>
            <strong>Artifact CAS Settings (.args0/config.toml)</strong>
            <div class="field-grid">
              <label class="field">
                <span>External CAS Directory (blank = project data dir)</span>
                <input
                  type="text"
                  placeholder="/data/args0-cas"
                  value={cfgCasDir()}
                  onInput={(e) => setCfgCasDir(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Default Remote URI</span>
                <input
                  type="text"
                  placeholder="file:///..., ssh://host/path, s3://bucket/prefix, rclone:..."
                  value={cfgRemote()}
                  onInput={(e) => setCfgRemote(e.currentTarget.value)}
                />
              </label>
            </div>
            <div class="composer-actions">
              <button
                type="button"
                class="secondary"
                onClick={() => setCfgOpen(false)}
              >
                Cancel
              </button>
              <button type="submit" class="primary" disabled={artBusy()}>
                Save Config
              </button>
            </div>
          </form>
        </Show>

        <div class="review-layout">
          <div class="diff-list">
            <Show
              when={(overview()?.artifacts.length ?? 0) > 0}
              fallback={
                <div class="card muted">
                  No sealed artifacts yet. Seal an experiment directory above or
                  via <code>args0 artifact seal</code>.
                </div>
              }
            >
              <For each={overview()?.artifacts ?? []}>
                {(art: ArtifactSummary) => (
                  <button
                    type="button"
                    class={`diff-item-btn ${
                      selectedId() === art.sha256_root ? "selected" : ""
                    }`}
                    onClick={() => void openArtifact(art.sha256_root)}
                  >
                    <div class="role-card-hdr">
                      <strong>{art.name}</strong>
                      <span class="pill ok-pill">
                        {art.file_count} files · {formatBytes(art.total_bytes)}
                      </span>
                    </div>
                    <div class="diff-item-sub">
                      <span class="mono-small">
                        {art.sha256_root.slice(0, 12)}
                      </span>
                      <span>
                        {art.present_objects} objs ·{" "}
                        {new Date(art.created_at * 1000).toLocaleDateString()}
                      </span>
                    </div>
                  </button>
                )}
              </For>
            </Show>
          </div>

          <div class="diff-detail">
            <Show
              when={manifest()}
              fallback={
                <div class="empty">
                  <h3>Select a sealed artifact</h3>
                  <p class="muted">
                    Inspect SHA-256 manifests, verify integrity, link read-only
                    into worktrees, or push to remote storage.
                  </p>
                </div>
              }
            >
              {(m) => (
                <div class="card vault-detail-card">
                  <div class="role-card-hdr">
                    <div>
                      <strong style="font-size:15px">{m().name}</strong>
                      <div class="mono-small muted" style="margin-top:3px">
                        root: {m().sha256_root}
                      </div>
                    </div>
                    <button
                      type="button"
                      class="compact-btn"
                      onClick={() => {
                        void navigator.clipboard?.writeText(m().sha256_root);
                        setArtOk("Copied sha256_root to clipboard");
                      }}
                    >
                      Copy Root SHA
                    </button>
                  </div>

                  <div class="wt-status-bar">
                    <span class="pill muted">{m().files.length} files</span>
                    <span class="pill muted">
                      {formatBytes(m().total_bytes)}
                    </span>
                    <Show when={m().git_commit}>
                      {(gc) => (
                        <span class="pill muted">git: {gc().slice(0, 7)}</span>
                      )}
                    </Show>
                    <Show when={m().command}>
                      {(cmd) => (
                        <span class="pill model-pill">cmd: {cmd()}</span>
                      )}
                    </Show>
                  </div>

                  <div class="wt-action-bar">
                    <button
                      type="button"
                      class="primary compact-btn"
                      disabled={artBusy()}
                      onClick={() => void runVerifyCas()}
                    >
                      Verify CAS
                    </button>
                    <button
                      type="button"
                      class="compact-btn"
                      onClick={() => setVerifyDirOpen((v) => !v)}
                    >
                      Verify Dir
                    </button>
                    <button
                      type="button"
                      class="compact-btn"
                      onClick={() => setLinkOpen((v) => !v)}
                    >
                      Link Read-Only
                    </button>
                    <button
                      type="button"
                      class="compact-btn"
                      disabled={artBusy()}
                      onClick={() => void runPush()}
                    >
                      Push Remote
                    </button>
                    <button
                      type="button"
                      class="compact-btn"
                      onClick={() =>
                        props.onAskReferee(
                          `@${verifyRoleName()} verify sealed artifact ${m().name} (root=${m().sha256_root.slice(0, 12)})`
                        )
                      }
                    >
                      Ask @{verifyRoleName()}
                    </button>
                    <input
                      type="text"
                      class="diff-filter-input"
                      placeholder="Optional push remote URI..."
                      value={pushRemoteInput()}
                      onInput={(e) => setPushRemoteInput(e.currentTarget.value)}
                    />
                  </div>

                  <Show when={verifyDirOpen()}>
                    <form class="card ledger-form" onSubmit={submitVerifyDir}>
                      <strong>Verify Directory Against Manifest</strong>
                      <div class="field-grid">
                        <label class="field">
                          <span>Relative Directory</span>
                          <input
                            type="text"
                            required
                            placeholder="reports/exp1"
                            value={verifyDirPath()}
                            onInput={(e) =>
                              setVerifyDirPath(e.currentTarget.value)
                            }
                          />
                        </label>
                        <label class="field">
                          <span>Root (Repo or Worktree)</span>
                          <select
                            value={verifyDirWt()}
                            onChange={(e) =>
                              setVerifyDirWt(e.currentTarget.value)
                            }
                          >
                            <option value="">repo</option>
                            <For each={props.worktrees}>
                              {(wt) => (
                                <option value={wt.slug}>{wt.slug}</option>
                              )}
                            </For>
                          </select>
                        </label>
                      </div>
                      <label class="checkbox-row">
                        <input
                          type="checkbox"
                          checked={verifyStrict()}
                          onChange={(e) =>
                            setVerifyStrict(e.currentTarget.checked)
                          }
                        />
                        <span>Strict mode (fail on unexpected extra files)</span>
                      </label>
                      <div class="composer-actions">
                        <button
                          type="submit"
                          class="primary compact-btn"
                          disabled={artBusy()}
                        >
                          Verify Directory
                        </button>
                      </div>
                    </form>
                  </Show>

                  <Show when={linkOpen()}>
                    <form class="card ledger-form" onSubmit={submitLink}>
                      <strong>Link Read-Only Block into Repo / Worktree</strong>
                      <div class="field-grid">
                        <label class="field">
                          <span>Destination Relative Path (must not exist)</span>
                          <input
                            type="text"
                            required
                            placeholder={`data/sealed/${m().name}`}
                            value={linkDest()}
                            onInput={(e) => setLinkDest(e.currentTarget.value)}
                          />
                        </label>
                        <label class="field">
                          <span>Target Root</span>
                          <select
                            value={linkWt()}
                            onChange={(e) => setLinkWt(e.currentTarget.value)}
                          >
                            <option value="">repo</option>
                            <For each={props.worktrees}>
                              {(wt) => (
                                <option value={wt.slug}>{wt.slug}</option>
                              )}
                            </For>
                          </select>
                        </label>
                        <label class="field">
                          <span>Link Mode</span>
                          <select
                            value={linkMode()}
                            onChange={(e) =>
                              setLinkMode(e.currentTarget.value as LinkMode)
                            }
                          >
                            <option value="symlink">symlink (O(1) dir)</option>
                            <option value="hardlink">
                              hardlink tree (read-only)
                            </option>
                          </select>
                        </label>
                      </div>
                      <div class="composer-actions">
                        <button
                          type="submit"
                          class="primary compact-btn"
                          disabled={artBusy()}
                        >
                          Link Artifact
                        </button>
                      </div>
                    </form>
                  </Show>

                  <Show when={verifyRep()}>
                    {(rep) => (
                      <div
                        class={rep().ok ? "banner-ok" : "banner-err"}
                      >
                        <div>
                          <strong>
                            {rep().ok
                              ? `VERIFIED OK (${rep().checked_files} files, ${formatBytes(rep().total_bytes)})`
                              : "VERIFICATION FAILED"}
                          </strong>
                        </div>
                        <Show when={rep().root_hash_mismatch}>
                          <div>Root SHA-256 mismatch!</div>
                        </Show>
                        <Show when={rep().missing.length > 0}>
                          <div>Missing: {rep().missing.join(", ")}</div>
                        </Show>
                        <Show when={rep().modified.length > 0}>
                          <div>Modified: {rep().modified.join("; ")}</div>
                        </Show>
                        <Show when={rep().extra.length > 0}>
                          <div>Extra: {rep().extra.join(", ")}</div>
                        </Show>
                      </div>
                    )}
                  </Show>

                  <div class="files-toolbar">
                    <input
                      type="text"
                      class="diff-filter-input"
                      placeholder="Filter manifest files..."
                      value={fileFilter()}
                      onInput={(e) => setFileFilter(e.currentTarget.value)}
                    />
                    <span class="muted mono-small">
                      {filteredFiles().length} / {m().files.length} files
                    </span>
                  </div>

                  <div class="table-scroll">
                    <table class="data-table">
                      <thead>
                        <tr>
                          <th>Relative Path</th>
                          <th>Size</th>
                          <th>SHA-256</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={filteredFiles()}>
                          {(f) => (
                            <tr>
                              <td>{f.rel_path}</td>
                              <td>{formatBytes(f.bytes)}</td>
                              <td>{f.sha256.slice(0, 16)}…</td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </div>
              )}
            </Show>
          </div>
        </div>
      </Show>

      <Show when={subTab() === "backups"}>
        <div class="card vault-summary-bar">
          <div class="wt-status-bar">
            <span
              class={`pill ${
                backups()?.status.enabled ? "ok-pill" : "muted"
              }`}
            >
              scheduler:{" "}
              {backups()?.status.enabled
                ? `every ${backups()!.status.interval_hours}h`
                : "manual only"}
            </span>
            <span class="pill muted">
              keep: {backups()?.status.keep_snapshots ?? 14}
            </span>
            <span class="pill muted mono-small">
              dir: {backups()?.status.target_dir ?? "..."}
            </span>
            <Show when={backups()?.status.remote}>
              {(r) => <span class="pill model-pill">remote: {r()}</span>}
            </Show>
          </div>

          <div class="wt-status-bar muted mono-small">
            <span>last run: {formatTs(backups()?.status.last_run_at)}</span>
            <span>·</span>
            <span>next run: {formatTs(backups()?.status.next_run_at)}</span>
          </div>

          <div class="wt-action-bar">
            <button
              type="button"
              class="primary compact-btn"
              disabled={bkpBusy() || backups()?.status.running}
              onClick={() => void runBackupNow()}
            >
              {backups()?.status.running ? "Backing up..." : "Backup Now"}
            </button>
            <button
              type="button"
              class="compact-btn"
              onClick={() => setBkpCfgOpen((v) => !v)}
            >
              {bkpCfgOpen() ? "Close Settings" : "Schedule & Retention"}
            </button>
            <button
              type="button"
              class="compact-btn"
              onClick={() => void loadBackups()}
            >
              Refresh
            </button>
          </div>
        </div>

        <Show when={bkpErr()}>
          <div class="banner-err">{bkpErr()}</div>
        </Show>
        <Show when={bkpOk()}>
          <div class="banner-ok">{bkpOk()}</div>
        </Show>
        <Show when={backups()?.status.last_error}>
          {(le) => <div class="banner-err">Last backup note: {le()}</div>}
        </Show>

        <Show when={bkpCfgOpen()}>
          <form class="card ledger-form" onSubmit={saveBackupConfig}>
            <strong>Backup Schedule & Retention (.args0/config.toml)</strong>
            <div class="field-grid">
              <label class="field">
                <span>Target Backup Directory</span>
                <input
                  type="text"
                  value={bkpTargetDir()}
                  onInput={(e) => setBkpTargetDir(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Interval (hours, 0 = manual only)</span>
                <input
                  type="number"
                  min="0"
                  value={bkpInterval()}
                  onInput={(e) => setBkpInterval(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Keep Latest Snapshots (0 = keep all)</span>
                <input
                  type="number"
                  min="0"
                  value={bkpKeep()}
                  onInput={(e) => setBkpKeep(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Remote Sync URI (optional)</span>
                <input
                  type="text"
                  placeholder="file:///..., ssh://host/path, s3://bucket/prefix, rclone:..."
                  value={bkpRemote()}
                  onInput={(e) => setBkpRemote(e.currentTarget.value)}
                />
              </label>
            </div>
            <div class="composer-actions">
              <button
                type="button"
                class="secondary"
                onClick={() => setBkpCfgOpen(false)}
              >
                Cancel
              </button>
              <button type="submit" class="primary" disabled={bkpBusy()}>
                Save Policy
              </button>
            </div>
          </form>
        </Show>

        <Show when={bkpVerify()}>
          {(rep) => (
            <div class={rep().ok ? "banner-ok" : "banner-err"}>
              <strong>
                {rep().ok
                  ? `Backup Verified: ${rep().filename}`
                  : `Backup Corrupt: ${rep().filename}`}
              </strong>{" "}
              — integrity: <code>{rep().integrity_check}</code> ·{" "}
              {rep().conversation_count} threads · {rep().message_count}{" "}
              messages · {formatBytes(rep().bytes)} compressed (
              {formatBytes(rep().uncompressed_bytes)} raw)
              <Show when={rep().error}>{(err) => ` — ${err()}`}</Show>
            </div>
          )}
        </Show>

        <div class="ledger-list">
          <Show
            when={(backups()?.snapshots.length ?? 0) > 0}
            fallback={
              <div class="card muted">
                No SQLite backup snapshots created yet. Click{" "}
                <strong>Backup Now</strong> to create a hot{" "}
                <code>VACUUM INTO</code> zstd snapshot.
              </div>
            }
          >
            <For each={backups()?.snapshots ?? []}>
              {(snap) => (
                <article class="card">
                  <div class="role-card-hdr">
                    <div>
                      <strong class="mono-small">{snap.filename}</strong>
                      <div class="muted mono-small">
                        {formatTs(snap.created_at)} · {formatBytes(snap.bytes)}{" "}
                        · sha256:{snap.sha256.slice(0, 12)}
                      </div>
                    </div>
                    <div class="wt-action-bar">
                      <button
                        type="button"
                        class="compact-btn"
                        disabled={bkpBusy()}
                        onClick={() => void verifyBackup(snap.filename)}
                      >
                        Verify Integrity
                      </button>
                      <Show
                        when={confirmDeleteBkp() === snap.filename}
                        fallback={
                          <button
                            type="button"
                            class="danger-btn"
                            disabled={bkpBusy()}
                            onClick={() => setConfirmDeleteBkp(snap.filename)}
                          >
                            Delete
                          </button>
                        }
                      >
                        <button
                          type="button"
                          class="danger-btn"
                          disabled={bkpBusy()}
                          onClick={() => void deleteBackup(snap.filename)}
                        >
                          Confirm Delete
                        </button>
                        <button
                          type="button"
                          class="compact-btn"
                          onClick={() => setConfirmDeleteBkp(null)}
                        >
                          Cancel
                        </button>
                      </Show>
                    </div>
                  </div>
                </article>
              )}
            </For>
          </Show>
        </div>
      </Show>
    </section>
  );
}
