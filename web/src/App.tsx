import { PermissionBox } from "./components/PermissionBox";
import {
  batch,
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  onMount,
  Show,
  untrack,
} from "solid-js";
import { Button, SegmentGroup, Tabs } from "./ui";
import BrandLogo from "./components/BrandLogo";
import DelegationCard from "./components/DelegationCard";
import DiffViewer, { type FetchedFileDiff } from "./components/DiffViewer";
import FilesWorkspace from "./components/FilesWorkspace";
import KernelPanel from "./components/KernelPanel";
import LedgerPanel, { type LedgerPromoteDraft } from "./components/LedgerPanel";
import MarkdownView from "./components/MarkdownView";
import MessageAttachments from "./components/MessageAttachments";
import ProfileGate from "./components/ProfileGate";
import AuthGate from "./components/AuthGate";
import ProjectSwitcher from "./components/ProjectSwitcher";
import MobileHeaderMenu from "./components/MobileHeaderMenu";
import QuestionCard, { QaProvenance } from "./components/QuestionCard";
import ReviewConsole, { type ReviewSubTab } from "./components/ReviewConsole";
import RunCard from "./components/RunCard";
import TurnTimeline from "./components/TurnTimeline";
import SettingsPanel, { type SettingsSection } from "./components/SettingsPanel";
import ScratchpadDropdown from "./components/ScratchpadDropdown";
import ComposerMobileMenus from "./components/ComposerMobileMenus";
import UsageDropdown from "./components/UsageDropdown";
import VaultPanel from "./components/VaultPanel";
import VerdictCard from "./components/VerdictCard";
import QueuedMessages from "./components/QueuedMessages";
import BackgroundTasks from "./components/BackgroundTasks";
import StepsTracker from "./components/StepsTracker";
import ThreadWorktreePanel from "./components/ThreadWorktreePanel";
import RepoPushBar from "./components/RepoPushBar";
import { cleanMessageSlice, resolveMessageDisplay } from "./utils/markdown";
import { emitServerEvent } from "./utils/serverEvents";
import { conversationOwningWorktree } from "./utils/worktreeOwner";
import {
  bumpThreadActivity,
  mergeThreads,
  threadIdFromWorktreeSlug,
} from "./utils/threadList";
import {
  decodeSelection,
  defaultInspectorSelection,
  encodeSelection,
  liveWorktreeOptions,
  reconcileLiveSelection,
  reconcileTurnSelection,
  type LiveDiffKind,
} from "./utils/inspectorSelection";
import { formatDocumentTitle } from "./utils/documentTitle";
import { notificationsOn, showThreadNotification, tabHighlightOn } from "./utils/attention";
import { loadStoredBool, saveStoredBool } from "./utils/storedBool";
import {
  MAX_ATTACHMENTS_PER_MESSAGE,
  classifyAttachmentKind,
  extractPastedImages,
  formatAttachmentBytes,
  parseMessageAttachments,
  uploadAttachmentFile,
} from "./utils/attachments";
import type { MessageAttachment } from "./types";
import {
  applyComposerRole,
  leadingRoleTargets,
  runBlocksDraft,
  stripSingleLeadingRole,
} from "./utils/threadQueue";
import {
  formatBindingBadge,
  formatRoutingTooltip,
  parseComposerRouteValue,
} from "./utils/roleRouting";
import {
  countPendingByThread,
  describePendingCounts,
  pendingItems,
  sumPendingCounts,
  type ThreadPendingCounts,
} from "./utils/threadPending";
import {
  buildWorkbenchSocketUrl,
  buildWsAuthMessage,
  fetchAuthStatus,
  getActiveProjectId,
  getApiToken,
  isDeviceRevocationClose,
  onApiTokenChange,
  onUnauthorized,
  setActiveProjectId,
  setApiToken,
} from "./utils/apiAuth";
import {
  formatProvider,
  type ActiveRunView,
  type BackupStatusView,
  type ConfigReloadReport,
  type Conversation,
  type DelegationConfig,
  type DelegationProposalPatch,
  type DiffFileStat,
  type DiffSummaryItem,
  type KernelStatusResponse,
  type McpBridgeConfig,
  type Message,
  type MessageDiffResponse,
  type PendingDelegationView,
  type QueuedMessageView,
  type PendingPermissionView,
  type PendingQuestionView,
  type TurnEndQuestionView,
  type ProjectProfileResponse,
  type ProviderCatalog,
  type ProviderQuota,
  type QaInteractionRecord,
  type QuestionPrompt,
  type Role,
  type RunnerNodeView,
  type SessionMode,
  type SessionWarmthInfo,
  type ToolCallState,
  type WorkspaceProfile,
  type WorktreeHydrationConfig,
  type WorktreeInfo,
  type WorktreeStatusResponse,
  type WorktreeScope,
  ColdResume,
} from "./types";
import { formatColdResumeBadge, formatWarmthPill } from "./utils/sessionWarmth";
import {
  applyTurnEndQuestionEvent,
  buildLocalQaRecord,
  messageQaInteractions,
  unansweredTurnEndQuestions,
  upsertRunQaInteraction,
} from "./utils/questionState";
import {
  COMPOSER_MIN_HEIGHT_PX,
  computeComposerLayout,
  computeComposerMaxHeight,
} from "./utils/composerHeight";
import VirtualMessageStream, {
  type StreamScrollHandle,
} from "./components/VirtualMessageStream";
import {
  createVirtualStreamCache,
  estimateMessageHeight,
  resetVirtualStreamCache,
  type VirtualStreamCache,
} from "./utils/virtualStream";
import { deriveMessageSteps } from "./utils/stepsTracker";
import PinnedMessagesPanel from "./components/PinnedMessagesPanel";
import {
  applyPinnedMessageUpdate,
  isMessagePinned,
  sortPinnedMessages,
  withMessagePinned,
} from "./utils/pinnedMessages";
import ArchiveOutlineIcon from "@iconify-solid/mdi/archive-outline";
import BookmarkPlusOutlineIcon from "@iconify-solid/mdi/bookmark-plus-outline";
import CogOutlineIcon from "@iconify-solid/mdi/cog-outline";
import ConsoleIcon from "@iconify-solid/mdi/console";
import DockLeftIcon from "@iconify-solid/mdi/dock-left";
import DockRightIcon from "@iconify-solid/mdi/dock-right";
import FileCompareIcon from "@iconify-solid/mdi/file-compare";
import FolderOpenOutlineIcon from "@iconify-solid/mdi/folder-open-outline";
import ForumOutlineIcon from "@iconify-solid/mdi/forum-outline";
import PinIcon from "@iconify-solid/mdi/pin";
import PinOutlineIcon from "@iconify-solid/mdi/pin-outline";
import PoundIcon from "@iconify-solid/mdi/pound";
import RateReviewIcon from '@iconify-solid/mdi/rate-review';
import ReceiptTextOutlineIcon from '@iconify-solid/mdi/receipt-text-outline';
import PencilOutlineIcon from '@iconify-solid/mdi/pencil-outline';
import PlusMinusVariantIcon from "@iconify-solid/mdi/plus-minus-variant";
import TrashCanOutlineIcon from '@iconify-solid/mdi/trash-can-outline';

type WorkspaceTab =
  | "stream"
  | "files"
  | "review"
  | "ledger"
  | "kernel"
  | "vault";

type Tab = WorkspaceTab | "settings";

const COLLAPSED_GROUPS_KEY = "args0.collapsed_thread_groups";
const SIDEBAR_COLLAPSED_KEY = "args0.sidebar_collapsed";
const INSPECTOR_OPEN_KEY = "args0.inspector_open";
const INSPECTOR_WIDTH_KEY = "args0.inspector_width";
const INSPECTOR_MIN_WIDTH = 340;
const STREAM_MIN_WIDTH = 360;
const SIDEBAR_WIDTH = 260;
const RESIZER_WIDTH = 6;

/** Threads per sidebar page; matches the server's snapshot page size. */
const THREAD_PAGE_SIZE = 50;

function loadStoredInspectorWidth(): number | null {
  try {
    if (typeof localStorage === "undefined") return null;
    const raw = localStorage.getItem(INSPECTOR_WIDTH_KEY);
    if (!raw) return null;
    const num = Number(raw);
    return Number.isFinite(num) && num >= INSPECTOR_MIN_WIDTH
      ? Math.round(num)
      : null;
  } catch {
    return null;
  }
}

function loadCollapsedGroups(): Record<string, boolean> {
  try {
    const raw = localStorage.getItem(COLLAPSED_GROUPS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

export default function App() {
  const [connected, setConnected] = createSignal(false);
  const [snapshotLoaded, setSnapshotLoaded] = createSignal(false);
  const [authLocked, setAuthLocked] = createSignal(false);
  const [project, setProject] = createSignal("args0");
  const [projectRoot, setProjectRoot] = createSignal("");
  const [profile, setProfile] = createSignal<WorkspaceProfile | null>(null);
  const [configExists, setConfigExists] = createSignal(false);
  const [kernelEnabled, setKernelEnabled] = createSignal(true);
  const [artifactsEnabled, setArtifactsEnabled] = createSignal(true);
  const [detectedStacks, setDetectedStacks] = createSignal<string[]>([]);
  const [detectedWorktree, setDetectedWorktree] =
    createSignal<WorktreeHydrationConfig | null>(null);
  const [worktreeConfig, setWorktreeConfig] =
    createSignal<WorktreeHydrationConfig | null>(null);
  const [gitPolicy, setGitPolicy] = createSignal("review-gated");
  const [worktreeScope, setWorktreeScope] = createSignal<WorktreeScope>("thread");
  const [defaultRole, setDefaultRole] = createSignal("Proposer");
  const [verifyRole, setVerifyRole] = createSignal("");
  const [configPath, setConfigPath] = createSignal("");
  const [roles, setRoles] = createSignal<Role[]>([]);
  const [catalogs, setCatalogs] = createSignal<ProviderCatalog[]>([]);
  const [providerQuotas, setProviderQuotas] = createSignal<ProviderQuota[]>([]);
  const [messages, setMessages] = createSignal<Message[]>([]);
  const [conversations, setConversations] = createSignal<Conversation[]>([
    { id: "main", title: "Main Research Stream", created_at: 0 },
  ]);
  const [activeConversationId, setActiveConversationId] = createSignal("main");
  // Cursor for the next sidebar page of threads; null once every thread is loaded.
  const [threadsCursor, setThreadsCursor] = createSignal<string | null>(null);
  const [loadingMoreThreads, setLoadingMoreThreads] = createSignal(false);
  const [loadingMessages, setLoadingMessages] = createSignal(false);
  const [creatingThread, setCreatingThread] = createSignal(false);
  const [editingConvId, setEditingConvId] = createSignal<string | null>(null);
  const [editingConvTitle, setEditingConvTitle] = createSignal("");
  const [editingConvGroup, setEditingConvGroup] = createSignal("");
  const [mobileEditConvOpen, setMobileEditConvOpen] = createSignal(false);
  const [drawerTab, setDrawerTab] = createSignal<"diff" | "merge" | "notes" | "pinned">("diff");
  const [pinnedMessages, setPinnedMessages] = createSignal<Message[]>([]);
  const [pinningIds, setPinningIds] = createSignal<Set<number>>(new Set());
  const loadedMessageIds = createMemo(
    () => new Set(messages().map((m) => m.id))
  );
  const [scratchpadCount, setScratchpadCount] = createSignal(0);
  const [collapsedGroups, setCollapsedGroups] = createSignal<
    Record<string, boolean>
  >(loadCollapsedGroups());
  const [editingGroupName, setEditingGroupName] = createSignal<string | null>(
    null
  );
  const [editingGroupDraft, setEditingGroupDraft] = createSignal("");

  const [activeRuns, setActiveRuns] = createSignal<ActiveRunView[]>([]);
  const [pendingPermissions, setPendingPermissions] = createSignal<
    PendingPermissionView[]
  >([]);
  const [pendingQuestions, setPendingQuestions] = createSignal<
    PendingQuestionView[]
  >([]);
  const [pendingDelegations, setPendingDelegations] = createSignal<
    PendingDelegationView[]
  >([]);
  // Unanswered turn-end `args0-question` blocks in every thread (not just the open one).
  const [pendingTurnEndQuestions, setPendingTurnEndQuestions] = createSignal<
    TurnEndQuestionView[]
  >([]);
  // User messages waiting in each thread's server-side FIFO queue.
  const [queuedMessages, setQueuedMessages] = createSignal<QueuedMessageView[]>(
    []
  );
  // Server queue revisions (global, monotonic): updates older than what we already applied
  // for a thread are dropped, since broadcasts can arrive out of order.
  let queueBaseRevision = 0;
  const queueRevisions = new Map<string, number>();
  const applyQueueSnapshot = (items: QueuedMessageView[], revision: unknown) => {
    setQueuedMessages(items);
    queueRevisions.clear();
    queueBaseRevision = typeof revision === "number" ? revision : 0;
  };
  const pendingByThread = createMemo(() =>
    countPendingByThread(
      pendingPermissions(),
      pendingQuestions(),
      pendingDelegations(),
      pendingTurnEndQuestions()
    )
  );
  // False until the first snapshot, so prompts already waiting at page load don't notify.
  const [pendingLoaded, setPendingLoaded] = createSignal(false);
  const totalPendingQuestions = createMemo(
    () =>
      pendingQuestions().length +
      pendingTurnEndQuestions().reduce((n, q) => n + q.question_ids.length, 0)
  );
  const [awayMode, setAwayMode] = createSignal(false);
  const [awayModeInFlight, setAwayModeInFlight] = createSignal(false);
  let awayModeSocketRevision = 0;
  const [delegationConfig, setDelegationConfig] =
    createSignal<DelegationConfig | null>(null);
  const [mcpConfig, setMcpConfig] = createSignal<McpBridgeConfig | null>(null);
  const [answeringQuestionKey, setAnsweringQuestionKey] = createSignal<
    string | null
  >(null);
  const [turnEndAnswers, setTurnEndAnswers] = createSignal<
    Record<string, QaInteractionRecord>
  >({});
  type PendingAttachment = {
    localId: string;
    filename: string;
    mediaType: string;
    sizeBytes: number;
    kind: "image" | "document";
    previewUrl?: string;
    status: "uploading" | "ready" | "error";
    error?: string;
    attachment?: MessageAttachment;
  };
  const [draft, setDraft] = createSignal("");
  const [pendingAttachments, setPendingAttachments] = createSignal<PendingAttachment[]>([]);
  const [isDraggingFiles, setIsDraggingFiles] = createSignal(false);
  type ComposerRolePrefs = {
    mode: "auto" | SessionMode;
    route: string;
  };
  type ComposerOverrides = {
    node: "auto" | string;
    role: string | null;
    byRole: Record<string, ComposerRolePrefs>;
  };
  const DEFAULT_COMPOSER_ROLE_PREFS: ComposerRolePrefs = {
    mode: "auto",
    route: "auto",
  };
  const DEFAULT_COMPOSER_OVERRIDES: ComposerOverrides = {
    node: "auto",
    role: null,
    byRole: {},
  };
  const [composerOverridesByThread, setComposerOverridesByThread] =
    createSignal<Record<string, ComposerOverrides>>({});
  const activeComposerOverrides = () =>
    composerOverridesByThread()[activeConversationId()] ??
    DEFAULT_COMPOSER_OVERRIDES;
  const updateActiveComposerOverride = <K extends keyof ComposerOverrides>(
    key: K,
    value: ComposerOverrides[K]
  ) => {
    const cid = activeConversationId();
    setComposerOverridesByThread((prev) => {
      const cur = prev[cid] ?? DEFAULT_COMPOSER_OVERRIDES;
      if (cur[key] === value) return prev;
      return { ...prev, [cid]: { ...cur, [key]: value } };
    });
  };
  const nodeOverride = () => activeComposerOverrides().node;
  const setNodeOverride = (v: "auto" | string) =>
    updateActiveComposerOverride("node", v);
  const composerRoleOverride = () => activeComposerOverrides().role;
  const setComposerRoleOverride = (v: string | null) =>
    updateActiveComposerOverride("role", v);
  const selectedComposerRole = createMemo(() => {
    const override = composerRoleOverride();
    if (override) {
      const match = roles().find(
        (r) => r.name.toLowerCase() === override.toLowerCase()
      );
      if (match) return match.name;
    }
    return defaultRole();
  });
  // Typing usually leaves the routed role unchanged. Keep the dependent controls from
  // being torn down and recreated for every character while still tracking @Role edits.
  const composerTargetRole = createMemo(() => {
    const targets = leadingRoleTargets(draft(), selectedComposerRole());
    return (targets[0] ?? defaultRole()).toLowerCase();
  });
  const activeComposerRolePrefs = () =>
    activeComposerOverrides().byRole[composerTargetRole()] ??
    DEFAULT_COMPOSER_ROLE_PREFS;
  const updateActiveComposerRolePref = <K extends keyof ComposerRolePrefs>(
    key: K,
    value: ComposerRolePrefs[K]
  ) => {
    const cid = activeConversationId();
    const roleKey = composerTargetRole();
    setComposerOverridesByThread((prev) => {
      const cur = prev[cid] ?? DEFAULT_COMPOSER_OVERRIDES;
      const curRole = cur.byRole[roleKey] ?? DEFAULT_COMPOSER_ROLE_PREFS;
      if (curRole[key] === value) return prev;
      return {
        ...prev,
        [cid]: {
          ...cur,
          byRole: {
            ...cur.byRole,
            [roleKey]: { ...curRole, [key]: value },
          },
        },
      };
    });
  };
  const modeOverride = () => activeComposerRolePrefs().mode;
  const setModeOverride = (v: "auto" | SessionMode) =>
    updateActiveComposerRolePref("mode", v);
  const composerRoute = () => activeComposerRolePrefs().route;
  const setComposerRoute = (v: string) =>
    updateActiveComposerRolePref("route", v);
  const [runners, setRunners] = createSignal<RunnerNodeView[]>([]);
  const [sessionWarmth, setSessionWarmth] = createSignal<SessionWarmthInfo[]>(
    []
  );
  const [optimizerTick, setOptimizerTick] = createSignal(0);
  const [kernelNodeTarget, setKernelNodeTarget] = createSignal<string | null>(
    null
  );
  const [kernelNodeToken, setKernelNodeToken] = createSignal(0);
  const [tab, setTab] = createSignal<Tab>("stream");
  const [filesVisited, setFilesVisited] = createSignal(false);
  const [settingsSection, setSettingsSection] =
    createSignal<SettingsSection>("appearance");
  const [lastWorkspaceTab, setLastWorkspaceTab] =
    createSignal<WorkspaceTab>("stream");

  createEffect(() => {
    if (tab() === "files") {
      setFilesVisited(true);
    }
  });

  createEffect(() => {
    if (tab() === "kernel" && !kernelEnabled()) {
      selectWorkspaceTab("stream");
    } else if (tab() === "vault" && !artifactsEnabled()) {
      selectWorkspaceTab("stream");
    }
  });
  const [pinnedToBottom, setPinnedToBottom] = createSignal(true);
  const [hasUnreadBelow, setHasUnreadBelow] = createSignal(false);
  const [sidebarCollapsed, setSidebarCollapsed] = createSignal<boolean>(
    loadStoredBool(SIDEBAR_COLLAPSED_KEY, false)
  );
  const [inspectorOpen, setInspectorOpen] = createSignal<boolean>(
    loadStoredBool(INSPECTOR_OPEN_KEY, true)
  );
  const [inspectorExpanded, setInspectorExpanded] = createSignal<boolean>(false);
  const [inspectorWidth, setInspectorWidth] = createSignal<number | null>(
    loadStoredInspectorWidth()
  );
  const [isResizingInspector, setIsResizingInspector] =
    createSignal<boolean>(false);
  const [isWideDesktop, setIsWideDesktop] = createSignal(
    typeof window !== "undefined" &&
      window.matchMedia("(min-width: 1280px)").matches
  );
  const [diffList, setDiffList] = createSignal<DiffSummaryItem[]>([]);
  const [worktrees, setWorktrees] = createSignal<WorktreeInfo[]>([]);
  const [selectedDiffId, setSelectedDiffId] = createSignal<number | null>(null);
  /** Diff Inspector showing the live worktree diff instead of a per-turn snapshot. */
  const [inspectorLive, setInspectorLive] = createSignal<{
    slug: string;
    diffKind: LiveDiffKind;
  } | null>(null);
  const [liveStatus, setLiveStatus] = createSignal<WorktreeStatusResponse | null>(
    null
  );
  const [liveStatusError, setLiveStatusError] = createSignal<string | null>(null);
  const [liveRefreshTick, setLiveRefreshTick] = createSignal(0);
  const [diffCache, setDiffCache] = createSignal<
    Record<number, MessageDiffResponse>
  >({});
  const [reviewSubTab, setReviewSubTab] = createSignal<ReviewSubTab>("diffs");
  const [reviewFileTarget, setReviewFileTarget] = createSignal<{
    path: string;
    worktree?: string | null;
  } | null>(null);
  const [reviewWorktreeSlug, setReviewWorktreeSlug] = createSignal<string | null>(
    null
  );
  const [reviewNavToken, setReviewNavToken] = createSignal(0);
  const [filesTarget, setFilesTarget] = createSignal<{
    path: string;
    worktree?: string | null;
  } | null>(null);
  const [filesNavToken, setFilesNavToken] = createSignal(0);
  const [worktreesTick, setWorktreesTick] = createSignal(0);
  const [promoteDraft, setPromoteDraft] = createSignal<LedgerPromoteDraft | null>(
    null
  );
  const [notice, setNotice] = createSignal<string | null>(null);
  const [kernelRunning, setKernelRunning] = createSignal(false);
  const [kernelForksCount, setKernelForksCount] = createSignal(0);
  const [kernelStatusEvent, setKernelStatusEvent] =
    createSignal<KernelStatusResponse | null>(null);
  const [artifactsTick, setArtifactsTick] = createSignal(0);
  const [backupsTick, setBackupsTick] = createSignal(0);
  const [backupStatusEvent, setBackupStatusEvent] =
    createSignal<BackupStatusView | null>(null);

  let ws: WebSocket | undefined;
  let streamScrollHandle: StreamScrollHandle | null = null;
  const streamCache: VirtualStreamCache = createVirtualStreamCache();
  let composerTextareaEl: HTMLTextAreaElement | undefined;
  let attachmentInputEl: HTMLInputElement | undefined;
  const [composerEl, setComposerEl] = createSignal<
    HTMLTextAreaElement | undefined
  >(undefined);
  let mainEl: HTMLElement | undefined;
  const [composerDockEl, setComposerDockEl] = createSignal<
    HTMLDivElement | undefined
  >(undefined);
  let workspaceEl: HTMLDivElement | undefined;
  let stopInspectorResize: (() => void) | null = null;
  let initialSnapshotLoaded = false;
  let highlightTimer: ReturnType<typeof setTimeout> | undefined;
  const [highlightedMessageId, setHighlightedMessageId] = createSignal<
    number | null
  >(null);
  const [lastUserInteractionAt, setLastUserInteractionAt] = createSignal<
    number
  >(0);

  const scheduleScrollToBottom = (force = false) => {
    if (force) {
      setPinnedToBottom(true);
      setHasUnreadBelow(false);
    } else if (!pinnedToBottom()) {
      setHasUnreadBelow(true);
      return;
    }
    streamScrollHandle?.scrollToBottom(force);
  };

  const jumpToMessage = (messageId: number) => {
    if (tab() !== "stream") {
      selectWorkspaceTab("stream");
    }
    const jumped = streamScrollHandle?.scrollToItem(messageId) ?? false;
    if (jumped) {
      if (highlightTimer) clearTimeout(highlightTimer);
      setHighlightedMessageId(messageId);
      highlightTimer = setTimeout(() => {
        if (highlightedMessageId() === messageId) {
          setHighlightedMessageId(null);
        }
      }, 1800);
    }
  };

  const selectWorkspaceTab = (next: WorkspaceTab) => {
    setLastWorkspaceTab(next);
    setTab(next);
  };

  const openSettings = (section?: SettingsSection) => {
    const cur = tab();
    if (cur !== "settings") {
      setLastWorkspaceTab(cur);
    }
    if (section) {
      setSettingsSection(section);
    }
    setTab("settings");
  };

  const closeSettings = () => {
    setTab(lastWorkspaceTab());
  };

  const showNotice = (msg: string) => {
    setNotice(msg);
    setTimeout(() => {
      if (notice() === msg) setNotice(null);
    }, 3000);
  };

  const refreshReviewData = async (autoSelectFirst = false) => {
    const cid = activeConversationId();
    const [diffsRes, wtRes, warmthRes] = await Promise.all([
      fetch(`/api/diffs?conversation_id=${encodeURIComponent(cid)}`),
      fetch("/api/worktrees"),
      fetch(`/api/conversations/${encodeURIComponent(cid)}/session-warmth`),
    ]);
    const items: DiffSummaryItem[] | null = diffsRes.ok
      ? await diffsRes.json()
      : null;
    const wts: WorktreeInfo[] | null = wtRes.ok ? await wtRes.json() : null;
    const warmthPayload: { sessions?: SessionWarmthInfo[] } | null =
      warmthRes.ok ? await warmthRes.json() : null;
    // The thread changed while we were fetching: this list belongs to another thread.
    if (activeConversationId() !== cid) return;
    batch(() => {
      if (items) {
        setDiffList(items);
        // Drop a selection that no longer belongs to this thread's list.
        const kept = reconcileTurnSelection(selectedDiffId(), items);
        if (kept !== selectedDiffId()) setSelectedDiffId(kept);
      }
      if (wts) setWorktrees(wts);
      if (warmthPayload?.sessions) setSessionWarmth(warmthPayload.sessions);
      setLiveRefreshTick((n) => n + 1);
    });
    if (
      autoSelectFirst &&
      items &&
      items.length > 0 &&
      selectedDiffId() === null &&
      tab() === "review"
    ) {
      void openDiff(items[0].id);
    }
  };

  const refreshRunners = async () => {
    const res = await fetch("/api/runners");
    if (res.ok) {
      setRunners(await res.json());
    }
  };

  const openKernelOnNode = (nodeId: string) => {
    setKernelNodeTarget(nodeId);
    setKernelNodeToken((n) => n + 1);
    selectWorkspaceTab("kernel");
  };

  const fetchPinnedMessages = async (cid: string) => {
    try {
      const res = await fetch(
        `/api/messages?conversation_id=${encodeURIComponent(cid)}&pinned=true&limit=200`
      );
      if (!res.ok) return;
      const loaded: Message[] = await res.json();
      if (activeConversationId() !== cid) return;
      setPinnedMessages(sortPinnedMessages(loaded));
    } catch {
      // keep existing pinned list on transient fetch error
    }
  };

  const fetchConversationMessages = async (cid: string, forceScroll = true) => {
    try {
      const res = await fetch(
        `/api/messages?conversation_id=${encodeURIComponent(cid)}&limit=200`
      );
      if (!res.ok) return;
      const loaded: Message[] = await res.json();
      if (activeConversationId() !== cid) return;
      batch(() => {
        setMessages(loaded);
        setLoadingMessages(false);
      });
      scheduleScrollToBottom(forceScroll);
    } finally {
      if (activeConversationId() === cid) {
        setLoadingMessages(false);
      }
    }
  };

  const existingThreadGroups = createMemo(() => {
    const seen = new Set<string>();
    for (const c of conversations()) {
      const g = c.group_name?.trim();
      if (g) seen.add(g);
    }
    return Array.from(seen).sort((a, b) =>
      a.localeCompare(b, undefined, { sensitivity: "base" })
    );
  });

  const groupedThreads = createMemo(() => {
    const list = conversations();
    const groupNames = existingThreadGroups();
    const ungrouped = list.filter((c) => !(c.group_name ?? "").trim());
    const groups = groupNames.map((name) => ({
      name,
      items: list.filter((c) => (c.group_name ?? "").trim() === name),
    }));
    return {
      hasGroups: groupNames.length > 0,
      ungrouped,
      groups,
    };
  });

  const activeConversation = createMemo(
    () => conversations().find((c) => c.id === activeConversationId()) ?? null
  );

  createEffect(() => {
    if (typeof document === "undefined") return;
    document.title = formatDocumentTitle({
      project: project(),
      tab: tab(),
      threadTitle: activeConversation()?.title,
      waiting: tabHighlightOn() ? pendingByThread().size : 0,
    });
  });

  createEffect(() => {
    const waiting = tabHighlightOn() && pendingByThread().size > 0;
    document
      .querySelector('link[rel="icon"]')
      ?.setAttribute("href", waiting ? "/favicon-waiting.svg" : "/favicon.svg");
  });

  let seenPending: Set<string> | null = null;
  createEffect(() => {
    const items = pendingItems(
      pendingPermissions(),
      pendingQuestions(),
      pendingDelegations(),
      pendingTurnEndQuestions()
    );
    if (!pendingLoaded()) return;
    const seen = seenPending;
    seenPending = new Set([...(seen ?? []), ...items.map((i) => i.id)]);
    if (!seen || !untrack(notificationsOn) || document.hasFocus()) return;
    for (const item of items) {
      if (seen.has(item.id)) continue;
      const title = untrack(conversations).find(
        (c) => c.id === item.conversation_id
      )?.title;
      showThreadNotification(item.id, title || "Thread", item.text, () => {
        void switchConversation(item.conversation_id);
        selectWorkspaceTab("stream");
      });
    }
  });

  /** Worktrees grouped by owning thread (thread- or role-scoped), for the row icons. */
  const worktreesByThread = createMemo(() => {
    const map = new Map<string, WorktreeInfo[]>();
    const convs = conversations();
    for (const wt of worktrees()) {
      const owner = conversationOwningWorktree(wt.slug, convs, defaultRole());
      if (!owner) continue;
      const list = map.get(owner);
      if (list) list.push(wt);
      else map.set(owner, [wt]);
    }
    return map;
  });

  /** Sentinel at the end of the thread list: loads the next page as it scrolls into view. */
  const observeThreadListEnd = (el: HTMLDivElement) => {
    if (typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) void loadMoreThreads();
      },
      { rootMargin: "200px" }
    );
    observer.observe(el);
    onCleanup(() => observer.disconnect());
  };

  const activeThreadWorktree = createMemo(() => {
    const slug = `thread-${activeConversationId()}`;
    return worktrees().find((w) => w.slug === slug) ?? null;
  });

  const copyPath = async (wtPath: string) => {
    try {
      await navigator.clipboard.writeText(wtPath);
      showNotice(`Copied path: ${wtPath}`);
    } catch {
      showNotice(`Path: ${wtPath}`);
    }
  };

  const toggleGroupCollapsed = (name: string) => {
    setCollapsedGroups((prev) => {
      const next = { ...prev, [name]: !prev[name] };
      try {
        localStorage.setItem(COLLAPSED_GROUPS_KEY, JSON.stringify(next));
      } catch {
        // ignore storage errors
      }
      return next;
    });
  };

  const fetchThread = async (cid: string): Promise<Conversation | null> => {
    const res = await fetch(`/api/conversations/${encodeURIComponent(cid)}`);
    return res.ok ? ((await res.json()) as Conversation) : null;
  };

  /** Adds a thread outside the loaded pages (activity, deep links) to the sidebar. */
  const ensureThreadLoaded = async (cid: string) => {
    if (conversations().some((c) => c.id === cid)) return;
    const conv = await fetchThread(cid);
    if (conv) setConversations((prev) => mergeThreads(prev, [conv]));
  };

  const loadMoreThreads = async () => {
    const cursor = threadsCursor();
    if (!cursor || loadingMoreThreads()) return;
    setLoadingMoreThreads(true);
    try {
      const res = await fetch(
        `/api/conversations?limit=${THREAD_PAGE_SIZE}&cursor=${encodeURIComponent(cursor)}`
      );
      if (!res.ok) return;
      const data: { conversations: Conversation[]; next_cursor: string | null } =
        await res.json();
      // A reload while this was in flight replaced the cursor; drop the stale page.
      if (threadsCursor() !== cursor) return;
      batch(() => {
        setConversations((prev) => mergeThreads(prev, data.conversations));
        setThreadsCursor(data.next_cursor ?? null);
      });
    } finally {
      setLoadingMoreThreads(false);
    }
  };

  /** Refetches the first page (after changes too broad to merge, e.g. a group rename). */
  const reloadThreads = async () => {
    const [mainConv, res] = await Promise.all([
      fetchThread("main"),
      fetch(`/api/conversations?limit=${THREAD_PAGE_SIZE}`),
    ]);
    if (!res.ok) return;
    const data: { conversations: Conversation[]; next_cursor: string | null } =
      await res.json();
    batch(() => {
      setConversations(mergeThreads([], [...(mainConv ? [mainConv] : []), ...data.conversations]));
      setThreadsCursor(data.next_cursor ?? null);
    });
    void ensureThreadLoaded(activeConversationId());
  };

  const switchConversation = async (cid: string) => {
    void ensureThreadLoaded(cid);
    batch(() => {
      setActiveConversationId(cid);
      setMessages([]);
      setPinnedMessages([]);
      setLoadingMessages(true);
      setPinnedToBottom(true);
      setHasUnreadBelow(false);
      resetVirtualStreamCache(streamCache);
      setSelectedDiffId(null);
      setInspectorLive(null);
      setLiveStatus(null);
      setDiffList([]);
    });
    setMobileEditConvOpen(false);
    await Promise.all([
      fetchConversationMessages(cid, true),
      fetchPinnedMessages(cid),
    ]);
    await refreshReviewData(true);
  };

  /**
   * Creates an untitled thread (optionally in a group) and switches to it. The server
   * names it from the first prompt; the user can rename it any time via Edit.
   */
  const createThread = async (
    rawGroup: string | null = null,
    initialDraft?: string
  ): Promise<boolean> => {
    if (creatingThread()) return false;
    setCreatingThread(true);
    try {
      const group_name = rawGroup?.trim() || null;
      const res = await fetch("/api/conversations", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ group_name }),
      });
      if (!res.ok) {
        showNotice((await res.text()) || "Failed creating thread");
        return false;
      }
      const created: Conversation = await res.json();
      if (created.group_name && collapsedGroups()[created.group_name]) {
        toggleGroupCollapsed(created.group_name);
      }
      setConversations((prev) => mergeThreads(prev, [created]));
      setMobileEditConvOpen(false);
      await switchConversation(created.id);
      selectWorkspaceTab("stream");
      if (initialDraft !== undefined) {
        setDraft(initialDraft);
        focusComposer();
      }
      return true;
    } finally {
      setCreatingThread(false);
    }
  };

  const renderPendingBadge = (
    counts: ThreadPendingCounts | undefined,
    extraClass = ""
  ) => (
    <Show when={counts && counts.total > 0 ? counts : undefined}>
      {(c) => (
        <span
          class={`thread-waiting-badge ${extraClass}`}
          title={describePendingCounts(c())}
          aria-label={describePendingCounts(c())}
        >
          <span class="thread-waiting-dot" />
          {c().total}
        </span>
      )}
    </Show>
  );

  const activeThreadQueue = createMemo(() =>
    queuedMessages().filter((q) => q.conversation_id === activeConversationId())
  );
  // Mirrors the server's queueing rule closely enough for the button label: foreground runs
  // block the thread, while delegated children block only drafts addressed to their own role.
  const activeThreadBusy = createMemo(() => {
    if (activeThreadQueue().length > 0) return true;
    const targets = leadingRoleTargets(draft(), selectedComposerRole());
    return activeRuns().some(
      (r) =>
        r.conversation_id === activeConversationId() && runBlocksDraft(r, targets)
    );
  });

  const submitUpdateConversation = async (id: string) => {
    const title = editingConvTitle().trim();
    if (!title) return;
    const group_name = editingConvGroup().trim() || null;
    const res = await fetch(`/api/conversations/${encodeURIComponent(id)}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ title, group_name }),
    });
    if (res.ok) {
      const updated: Conversation = await res.json();
      setConversations((prev) =>
        prev.map((c) => (c.id === updated.id ? updated : c))
      );
      setEditingConvId(null);
      setMobileEditConvOpen(false);
    } else {
      showNotice((await res.text()) || "Failed updating thread");
    }
  };

  const submitRenameGroup = async (
    oldName: string,
    nextNameRaw: string | null
  ) => {
    const new_name = nextNameRaw?.trim() || null;
    const res = await fetch(
      `/api/conversations/groups/${encodeURIComponent(oldName)}`,
      {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ new_name }),
      }
    );
    if (res.ok) {
      void reloadThreads();
      if (new_name && oldName !== new_name) {
        setCollapsedGroups((prev) => {
          if (!(oldName in prev)) return prev;
          const next = { ...prev, [new_name]: prev[oldName] };
          delete next[oldName];
          try {
            localStorage.setItem(COLLAPSED_GROUPS_KEY, JSON.stringify(next));
          } catch {
            // ignore
          }
          return next;
        });
      }
      setEditingGroupName(null);
      setEditingGroupDraft("");
    } else {
      showNotice((await res.text()) || "Failed updating group");
    }
  };

  const deleteConversation = async (id: string) => {
    if (id === "main") return;
    const res = await fetch(`/api/conversations/${encodeURIComponent(id)}`, {
      method: "DELETE",
    });
    if (res.ok) {
      setConversations((prev) => prev.filter((c) => c.id !== id));
      if (activeConversationId() === id) {
        await switchConversation("main");
      }
    }
  };

  const openDiff = async (messageId: number) => {
    setSelectedDiffId(messageId);
    if (diffCache()[messageId]) return;
    const res = await fetch(`/api/messages/${messageId}/diff`);
    if (res.ok) {
      const data: MessageDiffResponse = await res.json();
      setDiffCache((prev) => ({ ...prev, [messageId]: data }));
    }
  };

  const fetchMessageFileDiff = async (
    messageId: number,
    path: string,
    full = false
  ): Promise<FetchedFileDiff | null> => {
    const params = new URLSearchParams({ path });
    if (full) params.set("full", "1");
    const res = await fetch(
      `/api/messages/${encodeURIComponent(messageId)}/diff?${params.toString()}`
    );
    if (!res.ok) {
      throw new Error((await res.text()) || `HTTP ${res.status}`);
    }
    const data: MessageDiffResponse = await res.json();
    return {
      unified_diff: data.unified_diff,
      truncated: data.truncated,
      total_bytes: data.total_bytes,
    };
  };

  const applyProfileResponse = async (resp: ProjectProfileResponse) => {
    setProfile(resp.profile);
    setConfigExists(resp.config_exists);
    if (resp.config_path) setConfigPath(resp.config_path);
    if (resp.project_root) setProjectRoot(resp.project_root);
    setKernelEnabled(resp.kernel_enabled);
    setArtifactsEnabled(resp.artifacts_enabled);
    setDetectedStacks(resp.detected_stacks ?? []);
    setDetectedWorktree(resp.detected_worktree ?? null);
    setWorktreeConfig(resp.worktree ?? null);
    try {
      const rolesRes = await fetch("/api/roles");
      if (rolesRes.ok) {
        const data = await rolesRes.json();
        if (Array.isArray(data.roles)) setRoles(data.roles);
        if (data.default_role) setDefaultRole(data.default_role);
        if (typeof data.verify_role === "string") setVerifyRole(data.verify_role);
        if (data.worktree_scope === "thread" || data.worktree_scope === "role") {
          setWorktreeScope(data.worktree_scope);
        }
      }
    } catch {
      // WS profile_updated will sync roles if fetch fails
    }
  };

  const reloadProjectConfig = async (): Promise<ConfigReloadReport> => {
    const res = await fetch("/api/project/config/reload", { method: "POST" });
    if (!res.ok) {
      let msg = `HTTP ${res.status}`;
      try {
        const body = await res.json();
        if (typeof body?.error === "string" && body.error.trim()) {
          msg = body.error;
        }
      } catch {
        const text = await res.text().catch(() => "");
        if (text.trim()) msg = text;
      }
      throw new Error(msg);
    }
    return (await res.json()) as ConfigReloadReport;
  };

  const upsertCatalog = (cat: ProviderCatalog) => {
    setCatalogs((prev) => {
      const idx = prev.findIndex((c) => c.provider === cat.provider);
      if (idx >= 0) {
        return prev.map((c, i) => (i === idx ? cat : c));
      }
      return [...prev, cat];
    });
  };

  const upsertQuota = (quota: ProviderQuota) => {
    const order: Record<string, number> = {
      agy: 0,
      "claude-code": 1,
      codex: 2,
    };
    setProviderQuotas((prev) => {
      const idx = prev.findIndex((q) => q.provider === quota.provider);
      const next =
        idx >= 0
          ? prev.map((q, i) => (i === idx ? quota : q))
          : [...prev, quota];
      return [...next].sort((a, b) => {
        const ra = order[a.provider] ?? 100;
        const rb = order[b.provider] ?? 100;
        if (ra !== rb) return ra - rb;
        return a.provider.localeCompare(b.provider);
      });
    });
  };

  /** Locks the UI behind the AuthGate when the daemon requires credentials we lack. */
  const checkAuthLock = async (): Promise<boolean> => {
    const status = await fetchAuthStatus();
    const locked = Boolean(status?.auth_required && !status.authenticated);
    setAuthLocked(locked);
    return locked;
  };

  /** Drops a remembered project the daemon no longer serves, or pins the default project in the URL. */
  const validateActiveProject = async () => {
    const active = getActiveProjectId();
    try {
      const resp = await fetch("/api/projects");
      if (!resp.ok) return;
      const list = (await resp.json()) as { id: string; default?: boolean }[];
      const def = list.find((p) => p.default) ?? list[0];
      if (active) {
        if (!list.some((p) => p.id === active)) {
          setActiveProjectId(def?.id ?? null);
        }
      } else if (def?.id) {
        setActiveProjectId(def.id);
      }
    } catch {
      // Keep the current selection on transient errors.
    }
  };

  let reconnectTimer: ReturnType<typeof setTimeout> | undefined;
  const scheduleReconnect = () => {
    clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(() => void connect(), 2000);
  };

  const connect = async () => {
    if (await checkAuthLock()) return;
    await validateActiveProject();
    let url: string;
    try {
      url = await buildWorkbenchSocketUrl();
    } catch {
      scheduleReconnect();
      return;
    }
    ws = new WebSocket(url);
    ws.onopen = () => {
      setConnected(true);
      const tok = getApiToken();
      if (tok && ws && ws.readyState === WebSocket.OPEN) {
        ws.send(buildWsAuthMessage(tok));
      }
    };
    ws.onclose = (evt) => {
      setConnected(false);
      if (isDeviceRevocationClose(evt.code, evt.reason)) {
        setApiToken(null);
      }
      if (authLocked()) return;
      scheduleReconnect();
    };
    ws.onmessage = (evt) => {
      const data = JSON.parse(evt.data);
      emitServerEvent(data);
      switch (data.type) {
        case "snapshot":
          setProject(data.project);
          if (typeof data.project_root === "string") {
            setProjectRoot(data.project_root);
          }
          setProfile(
            data.profile === "dev" || data.profile === "research"
              ? data.profile
              : null
          );
          awayModeSocketRevision++;
          setAwayMode(Boolean(data.away_mode));
          setConfigExists(Boolean(data.config_exists));
          setKernelEnabled(
            typeof data.kernel_enabled === "boolean"
              ? data.kernel_enabled
              : true
          );
          setArtifactsEnabled(
            typeof data.artifacts_enabled === "boolean"
              ? data.artifacts_enabled
              : true
          );
          setDetectedStacks(
            Array.isArray(data.detected_stacks) ? data.detected_stacks : []
          );
          setDetectedWorktree(data.detected_worktree ?? null);
          setWorktreeConfig(data.worktree_config ?? null);
          setSnapshotLoaded(true);
          setGitPolicy(data.git_policy);
          if (data.worktree_scope === "thread" || data.worktree_scope === "role") {
            setWorktreeScope(data.worktree_scope);
          }
          if (data.default_role) setDefaultRole(data.default_role);
          if (typeof data.verify_role === "string") setVerifyRole(data.verify_role);
          if (data.config_path) setConfigPath(data.config_path);
          setRoles(data.roles ?? []);
          if (Array.isArray(data.provider_catalogs)) {
            setCatalogs(data.provider_catalogs);
          }
          if (Array.isArray(data.provider_quotas)) {
            setProviderQuotas(data.provider_quotas);
          }
          if (Array.isArray(data.conversations) && data.conversations.length > 0) {
            setConversations(mergeThreads([], data.conversations));
            setThreadsCursor(
              typeof data.conversations_next_cursor === "string"
                ? data.conversations_next_cursor
                : null
            );
            void ensureThreadLoaded(activeConversationId());
          }
          if (activeConversationId() === "main") {
            setLoadingMessages(false);
            setMessages(data.messages ?? []);
            scheduleScrollToBottom(!initialSnapshotLoaded);
          } else {
            void fetchConversationMessages(
              activeConversationId(),
              !initialSnapshotLoaded
            );
          }
          void fetchPinnedMessages(activeConversationId());
          initialSnapshotLoaded = true;
          setActiveRuns(data.active_runs ?? []);
          batch(() => {
            setPendingPermissions(data.pending_permissions ?? []);
            setPendingQuestions(data.pending_questions ?? []);
            setPendingDelegations(data.pending_delegations ?? []);
            setPendingTurnEndQuestions(data.pending_turn_end_questions ?? []);
            setPendingLoaded(true);
          });
          applyQueueSnapshot(data.queued_messages ?? [], data.queue_revision);
          if (data.delegation_config) {
            setDelegationConfig(data.delegation_config);
          }
          if (data.mcp_config) {
            setMcpConfig(data.mcp_config);
          }
          if (!data.delegation_config || !data.mcp_config) {
            void refreshDelegationConfig();
          }
          setKernelRunning(Boolean(data.kernel_running));
          setKernelForksCount(Number(data.kernel_forks_count ?? 0));
          if (Array.isArray(data.runners)) {
            setRunners(data.runners);
          }
          void refreshReviewData(true);
          break;
        case "runners_updated":
          if (Array.isArray(data.runners)) {
            setRunners(data.runners);
          } else {
            void refreshRunners();
          }
          break;
        case "config_reloaded":
          if (typeof data.project === "string") setProject(data.project);
          setProfile(
            data.profile === "dev" || data.profile === "research"
              ? data.profile
              : null
          );
          if (typeof data.config_exists === "boolean") {
            setConfigExists(data.config_exists);
          }
          if (typeof data.kernel_enabled === "boolean") {
            setKernelEnabled(data.kernel_enabled);
          }
          if (typeof data.artifacts_enabled === "boolean") {
            setArtifactsEnabled(data.artifacts_enabled);
          }
          if (data.git_policy) setGitPolicy(data.git_policy);
          if (data.worktree_scope === "thread" || data.worktree_scope === "role") {
            setWorktreeScope(data.worktree_scope);
          }
          if (typeof data.default_role === "string" && data.default_role) {
            setDefaultRole(data.default_role);
          }
          if (typeof data.verify_role === "string") {
            setVerifyRole(data.verify_role);
          }
          if (typeof data.config_path === "string" && data.config_path) {
            setConfigPath(data.config_path);
          }
          if ("worktree_config" in data) {
            setWorktreeConfig(data.worktree_config ?? null);
          }
          if (Array.isArray(data.roles)) {
            setRoles(data.roles);
          }
          if (Array.isArray(data.provider_catalogs)) {
            setCatalogs(data.provider_catalogs);
          }
          if (Array.isArray(data.provider_quotas)) {
            setProviderQuotas(data.provider_quotas);
          }
          if (data.delegation_config) {
            setDelegationConfig(data.delegation_config);
          }
          if (data.mcp_config) {
            setMcpConfig(data.mcp_config);
          }
          if (Array.isArray(data.runners)) {
            setRunners(data.runners);
          }
          setOptimizerTick((n) => n + 1);
          setBackupsTick((n) => n + 1);
          setArtifactsTick((n) => n + 1);
          if (data.backup_status) {
            setBackupStatusEvent(data.backup_status);
          }
          {
            const changed: string[] = Array.isArray(data.changed_sections)
              ? data.changed_sections
              : [];
            showNotice(
              changed.length > 0
                ? `Config reloaded: ${changed.join(", ")}`
                : "Config reloaded"
            );
          }
          break;
        case "away_mode_updated":
          awayModeSocketRevision++;
          setAwayMode(data.away_mode);
          break;
        case "optimizer_updated":
        case "repo_analysis_updated":
        case "token_metrics_updated":
          setOptimizerTick((n) => n + 1);
          break;
        case "kernel_status":
          if (data.status) {
            const st: KernelStatusResponse = data.status;
            setKernelStatusEvent(st);
            setKernelRunning(st.status === "running");
            setKernelForksCount((st.forks ?? []).length);
          }
          break;
        case "artifacts_updated":
          setArtifactsTick((n) => n + 1);
          break;
        case "backup_completed":
          setBackupsTick((n) => n + 1);
          if (data.status) {
            setBackupStatusEvent(data.status);
          }
          break;
        case "backup_updated":
          setBackupsTick((n) => n + 1);
          if (data.status) {
            setBackupStatusEvent(data.status);
          }
          break;
        case "conversations_updated":
          if (data.reload) {
            void reloadThreads();
          } else if (data.conversation) {
            const conv: Conversation = data.conversation;
            setConversations((prev) => mergeThreads(prev, [conv]));
          } else if (Array.isArray(data.conversations)) {
            setConversations(mergeThreads([], data.conversations));
            setThreadsCursor(null);
          }
          if (typeof data.deleted_id === "string") {
            const deleted: string = data.deleted_id;
            setConversations((prev) => prev.filter((c) => c.id !== deleted));
            setPendingTurnEndQuestions((prev) =>
              prev.filter((q) => q.conversation_id !== deleted)
            );
          }
          if (data.deleted_id && data.deleted_id === activeConversationId()) {
            void switchConversation("main");
          }
          break;
        case "worktrees_updated":
          setWorktreesTick((n) => n + 1);
          void refreshReviewData(false);
          break;
        case "provider_catalog":
          if (data.catalog) {
            upsertCatalog(data.catalog);
          }
          break;
        case "provider_quota":
          if (data.quota) {
            upsertQuota(data.quota);
          }
          break;
        case "acp_updated":
          if (data.catalog) {
            upsertCatalog(data.catalog);
          }
          if (data.removed_provider) {
            setCatalogs((prev) =>
              prev.filter((c) => c.provider !== data.removed_provider)
            );
            setProviderQuotas((prev) =>
              prev.filter((q) => q.provider !== data.removed_provider)
            );
          }
          break;
        case "roles_updated":
          if (Array.isArray(data.roles)) {
            setRoles(data.roles);
          }
          if (data.default_role) {
            setDefaultRole(data.default_role);
          }
          if (typeof data.verify_role === "string") {
            setVerifyRole(data.verify_role);
          }
          if (data.worktree_scope === "thread" || data.worktree_scope === "role") {
            setWorktreeScope(data.worktree_scope);
          }
          showNotice("Roles updated");
          break;
        case "profile_updated":
          if (data.profile === "dev" || data.profile === "research") {
            setProfile(data.profile);
          }
          if (typeof data.config_exists === "boolean") {
            setConfigExists(data.config_exists);
          }
          if (typeof data.kernel_enabled === "boolean") {
            setKernelEnabled(data.kernel_enabled);
          }
          if (typeof data.artifacts_enabled === "boolean") {
            setArtifactsEnabled(data.artifacts_enabled);
          }
          if (data.worktree_config) {
            setWorktreeConfig(data.worktree_config);
          }
          if (Array.isArray(data.roles)) {
            setRoles(data.roles);
          }
          if (data.default_role) {
            setDefaultRole(data.default_role);
          }
          if (typeof data.verify_role === "string") {
            setVerifyRole(data.verify_role);
          }
          if (data.worktree_scope === "thread" || data.worktree_scope === "role") {
            setWorktreeScope(data.worktree_scope);
          }
          if (data.git_policy) {
            setGitPolicy(data.git_policy);
          }
          showNotice(`Workspace profile: ${data.profile}`);
          break;
        case "message":
          if (data.message) {
            const msg: Message = data.message;
            setPendingTurnEndQuestions((prev) =>
              applyTurnEndQuestionEvent(prev, "created", msg)
            );
            const bumped = bumpThreadActivity(
              conversations(),
              msg.conversation_id,
              msg.created_at
            );
            if (bumped) setConversations(bumped);
            else void ensureThreadLoaded(msg.conversation_id);
            if (msg.conversation_id === activeConversationId()) {
              setMessages((prev) =>
                prev.some((m) => m.id === msg.id) ? prev : [...prev, msg]
              );
              scheduleScrollToBottom(false);
            }
            if (msg.diff_blob) {
              void refreshReviewData(false).then(() => {
                if (
                  selectedDiffId() === null &&
                  (showInspector() || tab() === "review")
                ) {
                  void openDiff(msg.id);
                }
              });
            }
          }
          break;
        case "message_updated":
          if (data.message) {
            const updated: Message = data.message;
            setPendingTurnEndQuestions((prev) =>
              applyTurnEndQuestionEvent(prev, "updated", updated)
            );
            setMessages((prev) =>
              prev.map((m) => (m.id === updated.id ? updated : m))
            );
            setPinnedMessages((prev) =>
              applyPinnedMessageUpdate(prev, updated, activeConversationId())
            );
            if (updated.diff_blob || updated.verdict) {
              void refreshReviewData(false);
            }
          }
          break;
        case "message_deleted":
          if (typeof data.id === "number") {
            const id: number = data.id;
            setPendingTurnEndQuestions((prev) =>
              applyTurnEndQuestionEvent(prev, "deleted", { id })
            );
            setMessages((prev) => prev.filter((m) => m.id !== id));
            setPinnedMessages((prev) => prev.filter((m) => m.id !== id));
            void refreshReviewData(false);
          }
          break;
        case "sync_pending":
          if (Array.isArray(data.active_runs)) {
            setActiveRuns(data.active_runs);
          }
          if (Array.isArray(data.pending_permissions)) {
            setPendingPermissions(data.pending_permissions);
          }
          if (Array.isArray(data.pending_questions)) {
            setPendingQuestions(data.pending_questions);
          }
          if (Array.isArray(data.pending_delegations)) {
            setPendingDelegations(data.pending_delegations);
          }
          if (Array.isArray(data.pending_turn_end_questions)) {
            setPendingTurnEndQuestions(data.pending_turn_end_questions);
          }
          if (Array.isArray(data.queued_messages)) {
            applyQueueSnapshot(data.queued_messages, data.queue_revision);
          }
          break;
        case "queue_updated":
          if (typeof data.conversation_id === "string") {
            const conv: string = data.conversation_id;
            if (typeof data.revision === "number") {
              const seen = queueRevisions.get(conv) ?? queueBaseRevision;
              if (data.revision < seen) break;
              queueRevisions.set(conv, data.revision);
            }
            const items: QueuedMessageView[] = Array.isArray(data.queue)
              ? data.queue
              : [];
            setQueuedMessages((prev) => [
              ...prev.filter((q) => q.conversation_id !== conv),
              ...items,
            ]);
          }
          break;
        case "run_started":
          if (data.run) {
            const run: ActiveRunView = data.run;
            // A repeated run_started replaces the run's view (e.g. the server reset it to
            // retry on a fresh ACP session after a stale-session 404).
            setActiveRuns((prev) =>
              prev.some((r) => r.run_id === run.run_id)
                ? prev.map((r) => (r.run_id === run.run_id ? run : r))
                : [...prev, run]
            );
            if (run.conversation_id === activeConversationId()) {
              scheduleScrollToBottom(false);
            }
          }
          break;
        case "run_waiting_for_lease":
          setActiveRuns((prev) =>
            prev.map((r) =>
              r.run_id === data.run_id
                ? {
                    ...r,
                    waiting_on_runs: Array.isArray(data.waiting_on_runs)
                      ? data.waiting_on_runs
                      : [],
                  }
                : r
            )
          );
          break;
        case "run_delta":
          setActiveRuns((prev) =>
            prev.map((r) => {
              if (r.run_id !== data.run_id) return r;
              if (data.channel === "thinking") {
                return { ...r, thinking: r.thinking + (data.text ?? "") };
              }
              return { ...r, text: r.text + (data.text ?? "") };
            })
          );
          if (
            activeRuns().some(
              (r) =>
                r.run_id === data.run_id &&
                r.conversation_id === activeConversationId()
            )
          ) {
            scheduleScrollToBottom(false);
          }
          break;
        case "run_tool_call":
          if (data.tool_call) {
            const tc: ToolCallState = data.tool_call;
            setActiveRuns((prev) =>
              prev.map((r) => {
                if (r.run_id !== data.run_id) return r;
                const idx = r.tool_calls.findIndex(
                  (t) =>
                    tc.tool_call_id !== "" &&
                    t.tool_call_id === tc.tool_call_id
                );
                const nextCalls =
                  idx >= 0
                    ? r.tool_calls.map((t, i) =>
                        i === idx
                          ? {
                              ...tc,
                              input: tc.input != null ? tc.input : t.input,
                              output: tc.output != null ? tc.output : t.output,
                              started_at_ms:
                                t.started_at_ms ?? tc.started_at_ms,
                              text_offset: t.text_offset ?? tc.text_offset,
                            }
                          : t
                      )
                    : [
                        ...r.tool_calls,
                        { ...tc, text_offset: tc.text_offset ?? r.text.length },
                      ];
                return { ...r, tool_calls: nextCalls };
              })
            );
            if (
              activeRuns().some(
                (r) =>
                  r.run_id === data.run_id &&
                  r.conversation_id === activeConversationId()
              )
            ) {
              scheduleScrollToBottom(false);
            }
          }
          break;
        case "run_tool_update":
          setActiveRuns((prev) =>
            prev.map((r) => {
              if (r.run_id !== data.run_id) return r;
              const exists = r.tool_calls.some(
                (t) =>
                  data.tool_call_id && t.tool_call_id === data.tool_call_id
              );
              const nextCalls = exists
                ? r.tool_calls.map((t) =>
                    t.tool_call_id === data.tool_call_id
                      ? {
                          ...t,
                          status: data.status ?? t.status,
                          title: data.title ?? t.title,
                          input:
                            data.input !== undefined && data.input !== null
                              ? data.input
                              : t.input,
                          output:
                            data.output !== undefined && data.output !== null
                              ? data.output
                              : t.output,
                          started_at_ms:
                            t.started_at_ms ?? data.started_at_ms ?? null,
                          finished_at_ms:
                            data.finished_at_ms ?? t.finished_at_ms ?? null,
                          duration_ms:
                            data.duration_ms ?? t.duration_ms ?? null,
                        }
                      : t
                  )
                : [
                    ...r.tool_calls,
                    {
                      tool_call_id: data.tool_call_id ?? "",
                      title: data.title ?? "tool",
                      status: data.status ?? "in_progress",
                      input: data.input ?? undefined,
                      output: data.output,
                      started_at_ms: data.started_at_ms ?? null,
                      finished_at_ms: data.finished_at_ms ?? null,
                      duration_ms: data.duration_ms ?? null,
                      text_offset: r.text.length,
                    },
                  ];
              return { ...r, tool_calls: nextCalls };
            })
          );
          if (
            activeRuns().some(
              (r) =>
                r.run_id === data.run_id &&
                r.conversation_id === activeConversationId()
            )
          ) {
            scheduleScrollToBottom(false);
          }
          break;
        case "run_usage":
          if (data.usage) {
            setActiveRuns((prev) =>
              prev.map((r) =>
                r.run_id === data.run_id
                  ? {
                      ...r,
                      usage: data.usage,
                      last_usage_at_ms:
                        data.last_usage_at_ms ?? r.last_usage_at_ms ?? null,
                    }
                  : r
              )
            );
          }
          break;
        case "run_cold_resume":
          if (data.cold_resume) {
            setActiveRuns((prev) =>
              prev.map((r) =>
                r.run_id === data.run_id
                  ? {
                      ...r,
                      cold_resumes: [
                        ...(r.cold_resumes ?? []).filter(
                          (c) => c.tool_call_id !== data.cold_resume.tool_call_id
                        ),
                        data.cold_resume,
                      ],
                    }
                  : r
              )
            );
          }
          break;
        case "permission_request":
          if (data.permission) {
            const perm: PendingPermissionView = data.permission;
            setPendingPermissions((prev) =>
              prev.some((p) => p.request_id === perm.request_id)
                ? prev
                : [...prev, perm]
            );
            if (perm.conversation_id === activeConversationId()) {
              scheduleScrollToBottom(false);
            }
          }
          break;
        case "permission_resolved":
          setPendingPermissions((prev) =>
            prev.filter((p) => p.request_id !== data.request_id)
          );
          break;
        case "question_request": {
          const item = (data.question ?? data) as PendingQuestionView;
          if (!item?.request_id) break;
          setPendingQuestions((prev) => [
            ...prev.filter((q) => q.request_id !== item.request_id),
            item,
          ]);
          if (item.conversation_id === activeConversationId()) {
            scheduleScrollToBottom(false);
          }
          break;
        }
        case "question_resolved":
          batch(() => {
            setPendingQuestions((prev) =>
              prev.filter((q) => q.request_id !== data.request_id)
            );
            if (typeof data.run_id === "string" && data.qa) {
              const qa = data.qa as QaInteractionRecord;
              setActiveRuns((prev) =>
                upsertRunQaInteraction(prev, data.run_id, qa)
              );
            }
          });
          break;
        case "delegation_request": {
          const item = (data.delegation ?? data) as PendingDelegationView;
          if (!item?.request_id) break;
          setPendingDelegations((prev) => [
            ...prev.filter((d) => d.request_id !== item.request_id),
            item,
          ]);
          if (item.conversation_id === activeConversationId()) {
            scheduleScrollToBottom(false);
          }
          break;
        }
        case "delegation_resolved":
          setPendingDelegations((prev) =>
            prev.filter((d) => d.request_id !== data.request_id)
          );
          break;
        case "delegation_config_updated":
          if (data.delegation) setDelegationConfig(data.delegation);
          if (data.mcp) setMcpConfig(data.mcp);
          break;
        case "run_finished":
          setActiveRuns((prev) =>
            prev.filter((r) => r.run_id !== data.run_id)
          );
          // Do not clear pendingPermissions here: background approvals (such as
          // `job_run`) intentionally outlive their originating turn and render via
          // `detachedPermissions`. Turn-bound permissions are removed by the
          // server's `permission_resolved` event when dropped or answered.
          setPendingQuestions((prev) =>
            prev.filter((q) => q.run_id !== data.run_id)
          );
          setPendingDelegations((prev) =>
            prev.filter(
              (d) =>
                !(
                  d.parent_run_id === data.run_id &&
                  d.source === "mcp_delegate"
                )
            )
          );
          break;
        case "session_reset":
          showNotice(`Reset @${data.role} session`);
          break;
      }
    };
  };

  let stopTokenSync: (() => void) | undefined;
  let stopUnauthorized: (() => void) | undefined;

  onMount(() => {
    void connect();
    stopUnauthorized = onUnauthorized(() => {
      void checkAuthLock().then((locked) => {
        if (locked) ws?.close();
      });
    });
    stopTokenSync = onApiTokenChange((token) => {
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(buildWsAuthMessage(token));
      }
    });
    if (typeof window !== "undefined") {
      const mql = window.matchMedia("(min-width: 1280px)");
      setIsWideDesktop(mql.matches);
      const onChange = (e: MediaQueryListEvent) => setIsWideDesktop(e.matches);
      mql.addEventListener("change", onChange);

      const onWindowKeyDown = (e: KeyboardEvent) => {
        if (e.key === "Escape" && !e.defaultPrevented && showExpandedInspector()) {
          if (
            e.target instanceof HTMLInputElement &&
            e.target.type === "search" &&
            e.target.value.length > 0
          ) {
            return;
          }
          e.preventDefault();
          setInspectorExpanded(false);
        }
      };
      window.addEventListener("keydown", onWindowKeyDown);

      onCleanup(() => {
        mql.removeEventListener("change", onChange);
        window.removeEventListener("keydown", onWindowKeyDown);
      });
    }
  });
  onCleanup(() => {
    stopTokenSync?.();
    stopUnauthorized?.();
    clearTimeout(reconnectTimer);
    stopInspectorResize?.();
    ws?.close();
  });

  createEffect(() => {
    if (tab() !== "stream") {
      setInspectorExpanded(false);
    }
  });

  const syncComposerHeight = (el = composerTextareaEl) => {
    if (!el || el.clientWidth === 0) return;
    const maxPx = computeComposerMaxHeight(
      typeof window !== "undefined" ? window.innerHeight : 0
    );
    el.style.height = "0px";
    const { heightPx, overflowY } = computeComposerLayout(
      el.scrollHeight,
      COMPOSER_MIN_HEIGHT_PX,
      maxPx
    );
    el.style.height = `${heightPx}px`;
    el.style.overflowY = overflowY;
  };

  const focusComposer = () => {
    queueMicrotask(() => {
      const el = composerTextareaEl;
      if (!el) return;
      el.focus();
      const end = el.value.length;
      el.setSelectionRange(end, end);
      syncComposerHeight(el);
    });
  };

  createEffect(() => {
    draft();
    const el = composerEl();
    if (tab() !== "stream" || !el) return;
    queueMicrotask(() => syncComposerHeight(el));
  });

  createEffect(() => {
    const dock = composerDockEl();
    if (tab() !== "stream" || !dock || !mainEl) return;
    const syncDockHeight = () => {
      mainEl?.style.setProperty(
        "--composer-dock-h",
        `${Math.ceil(dock.getBoundingClientRect().height)}px`
      );
    };
    syncDockHeight();
    let ro: ResizeObserver | undefined;
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(syncDockHeight);
      ro.observe(dock);
    }
    onCleanup(() => ro?.disconnect());
  });

  createEffect(() => {
    const el = composerEl();
    if (tab() !== "stream" || !el) return;
    let lastWidth = el.clientWidth;
    let ro: ResizeObserver | undefined;
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(() => {
        const w = el.clientWidth;
        if (Math.abs(w - lastWidth) > 0.5) {
          lastWidth = w;
          syncComposerHeight(el);
        }
      });
      ro.observe(el);
    }
    const onResize = () => syncComposerHeight(el);
    window.addEventListener("resize", onResize);
    onCleanup(() => {
      ro?.disconnect();
      window.removeEventListener("resize", onResize);
    });
  });

  createEffect(() => {
    if (tab() === "review") {
      void refreshReviewData(true);
    }
  });

  createEffect(() => {
    if (
      tab() === "review" &&
      selectedDiffId() === null &&
      diffList().length > 0
    ) {
      void openDiff(diffList()[0].id);
    }
  });

  const liveOptions = createMemo(() =>
    liveWorktreeOptions(
      activeConversationId(),
      worktrees(),
      conversations(),
      defaultRole()
    )
  );

  // Inspector default: the thread's live worktree diff when it has changes, else the
  // newest per-turn snapshot.
  createEffect(() => {
    if (!showInspector() || inspectorLive() !== null || selectedDiffId() !== null) {
      return;
    }
    const sel = defaultInspectorSelection(liveOptions(), diffList());
    if (sel?.kind === "live") {
      setInspectorLive({ slug: sel.slug, diffKind: sel.diffKind });
    } else if (sel?.kind === "turn") {
      void openDiff(sel.id);
    }
  });

  // Keep a live selection valid as worktrees change (e.g. commits merged, worktree removed).
  createEffect(() => {
    const cur = inspectorLive();
    if (!cur) return;
    const next = reconcileLiveSelection(cur, liveOptions());
    if (next?.slug !== cur.slug || next?.diffKind !== cur.diffKind) {
      setInspectorLive(next);
    }
  });

  // Fetch the live worktree status for the inspector; refreshed with review data.
  let liveFetchSeq = 0;
  createEffect(() => {
    const cur = inspectorLive();
    liveRefreshTick();
    worktreesTick();
    if (!cur || !showInspector()) return;
    const seq = ++liveFetchSeq;
    void (async () => {
      try {
        const res = await fetch(
          `/api/worktrees/${encodeURIComponent(cur.slug)}/status`
        );
        if (seq !== liveFetchSeq) return;
        if (!res.ok) {
          setLiveStatus(null);
          setLiveStatusError((await res.text()) || `HTTP ${res.status}`);
          return;
        }
        const data: WorktreeStatusResponse = await res.json();
        if (seq !== liveFetchSeq) return;
        setLiveStatus(data);
        setLiveStatusError(null);
      } catch (err) {
        if (seq === liveFetchSeq) {
          setLiveStatus(null);
          setLiveStatusError(String(err));
        }
      }
    })();
  });

  const fetchLiveFileDiff = async (
    slug: string,
    path: string,
    kind: LiveDiffKind,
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
    const data = await res.json();
    return {
      unified_diff: data.unified_diff,
      truncated: data.truncated,
      total_bytes: data.total_bytes,
    };
  };

  const selectInspectorValue = (value: string) => {
    const sel = decodeSelection(value);
    if (!sel) return;
    if (sel.kind === "live") {
      setLiveStatus(null);
      setInspectorLive({ slug: sel.slug, diffKind: sel.diffKind });
    } else {
      setInspectorLive(null);
      void openDiff(sel.id);
    }
  };

  const inspectorValue = (): string => {
    const live = inspectorLive();
    if (live) return encodeSelection({ kind: "live", ...live });
    const id = selectedDiffId();
    return id !== null ? encodeSelection({ kind: "turn", id }) : "";
  };

  const sendWs = (payload: Record<string, unknown>) => {
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    ws.send(JSON.stringify(payload));
    return true;
  };

  const readyAttachments = createMemo(() =>
    pendingAttachments()
      .filter((p): p is PendingAttachment & { attachment: MessageAttachment } =>
        p.status === "ready" && Boolean(p.attachment)
      )
      .map((p) => p.attachment)
  );
  const hasUploadingAttachments = createMemo(() =>
    pendingAttachments().some((p) => p.status === "uploading")
  );

  const removePendingAttachment = (localId: string) => {
    setPendingAttachments((prev) => {
      const target = prev.find((p) => p.localId === localId);
      if (target?.previewUrl) URL.revokeObjectURL(target.previewUrl);
      return prev.filter((p) => p.localId !== localId);
    });
  };

  const clearPendingAttachments = () => {
    for (const p of pendingAttachments()) {
      if (p.previewUrl) URL.revokeObjectURL(p.previewUrl);
    }
    setPendingAttachments([]);
  };

  const handleAttachFiles = (rawFiles: File[]) => {
    if (rawFiles.length === 0) return;
    const currentCount = pendingAttachments().length;
    const remaining = MAX_ATTACHMENTS_PER_MESSAGE - currentCount;
    if (remaining <= 0) {
      showNotice(`Up to ${MAX_ATTACHMENTS_PER_MESSAGE} attachments per message.`);
      return;
    }
    const accepted = rawFiles.slice(0, remaining);
    if (accepted.length < rawFiles.length) {
      showNotice(`Only the first ${remaining} file(s) were added (max ${MAX_ATTACHMENTS_PER_MESSAGE}).`);
    }
    for (const file of accepted) {
      const localId = `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
      const mediaType = file.type || "application/octet-stream";
      const kind = classifyAttachmentKind(mediaType);
      const previewUrl =
        kind === "image" ? URL.createObjectURL(file) : undefined;
      const entry: PendingAttachment = {
        localId,
        filename: file.name || "attachment",
        mediaType,
        sizeBytes: file.size,
        kind,
        previewUrl,
        status: "uploading",
      };
      setPendingAttachments((prev) => [...prev, entry]);
      void uploadAttachmentFile(file)
        .then((uploaded) => {
          setPendingAttachments((prev) =>
            prev.map((item) =>
              item.localId === localId
                ? { ...item, status: "ready", attachment: uploaded }
                : item
            )
          );
        })
        .catch((err) => {
          const msg = err instanceof Error ? err.message : String(err);
          setPendingAttachments((prev) =>
            prev.map((item) =>
              item.localId === localId
                ? { ...item, status: "error", error: msg }
                : item
            )
          );
        });
    }
  };

  const sendEvent = (type: "dispatch" | "post_note") => {
    const rawContent = draft().trim();
    const attachments = readyAttachments();
    if ((!rawContent && attachments.length === 0) || hasUploadingAttachments()) {
      return;
    }
    const content =
      type === "dispatch"
        ? applyComposerRole(rawContent, selectedComposerRole(), defaultRole())
        : rawContent;
    setLastUserInteractionAt(Date.now());
    const payload: Record<string, unknown> = {
      type,
      conversation_id: activeConversationId(),
      content,
    };
    if (attachments.length > 0) {
      payload.attachments = attachments;
    }
    if (type === "dispatch" && modeOverride() !== "auto") {
      payload.mode = modeOverride();
    }
    if (type === "dispatch" && nodeOverride() !== "auto") {
      payload.runner_node = nodeOverride();
    }
    if (type === "dispatch" && composerRoute() !== "auto") {
      const route = parseComposerRouteValue(composerRoute());
      if (route.tier) payload.tier = route.tier;
      if (route.binding_id) payload.binding_id = route.binding_id;
    }
    if (sendWs(payload)) {
      setDraft("");
      clearPendingAttachments();
      scheduleScrollToBottom(true);
    }
  };

  /**
   * Dispatches review comments to the conversation that owns the reviewed worktree, so the
   * coder runs in that worktree. Falls back to prefilling the composer when the owner can't
   * be determined or the socket is offline.
   */
  const dispatchPromptNow = (
    content: string,
    target: { conversationId?: string | null; worktree?: string | null } = {}
  ) => {
    const trimmed = content.trim();
    if (!trimmed) return;
    const targetConv =
      target.conversationId ||
      (target.worktree
        ? conversationOwningWorktree(target.worktree, conversations(), defaultRole()) ??
          threadIdFromWorktreeSlug(target.worktree)
        : null);
    const placeInComposer = (why: string) => {
      setDraft(trimmed);
      setModeOverride("auto");
      showNotice(why);
      selectWorkspaceTab("stream");
    };
    if (!targetConv) {
      placeInComposer(
        `Couldn't find the thread that owns ${target.worktree ?? "this diff"} — review comments placed in the composer`
      );
      return;
    }
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      placeInComposer("Not connected — review comments placed in the composer");
      return;
    }
    const sent = sendWs({
      type: "dispatch",
      conversation_id: targetConv,
      content: trimmed,
    });
    if (!sent) {
      placeInComposer("Not connected — review comments placed in the composer");
      return;
    }
    if (targetConv !== activeConversationId()) {
      void switchConversation(targetConv);
      showNotice(`Sent review comments to thread ${targetConv}`);
    } else {
      showNotice("Sent review comments to the thread");
      scheduleScrollToBottom(true);
    }
    selectWorkspaceTab("stream");
  };

  const cancelRun = (runId: string) => {
    sendWs({ type: "cancel_run", run_id: runId });
  };

  const respondPermission = (
    requestId: string,
    optionId: string | null,
    cancel: boolean
  ) => {
    sendWs({
      type: "respond_permission",
      request_id: requestId,
      option_id: optionId,
      cancel,
    });
  };

  const refreshDelegationConfig = async () => {
    try {
      const res = await fetch("/api/delegation/config");
      if (!res.ok) return;
      const data = await res.json();
      if (data?.delegation) setDelegationConfig(data.delegation);
      if (data?.mcp) setMcpConfig(data.mcp);
    } catch {
      // ignore initial config probe failures
    }
  };

  const respondQuestion = (
    requestId: string,
    selectedIds: string[],
    selectedLabels: string[],
    otherText: string | null,
    cancel: boolean
  ) => {
    const pending = pendingQuestions().find((q) => q.request_id === requestId);
    if (
      sendWs({
        type: "respond_question",
        request_id: requestId,
        selected_ids: selectedIds,
        selected_labels: selectedLabels,
        other_text: otherText,
        cancel,
      })
    ) {
      batch(() => {
        setPendingQuestions((prev) =>
          prev.filter((q) => q.request_id !== requestId)
        );
        if (pending) {
          const localRecord = buildLocalQaRecord(
            pending,
            selectedIds,
            selectedLabels,
            otherText,
            cancel
          );
          setActiveRuns((prev) =>
            upsertRunQaInteraction(prev, pending.run_id, localRecord)
          );
        }
      });
    }
  };

  const respondDelegation = (
    requestId: string,
    approve: boolean,
    patch?: DelegationProposalPatch,
    reason?: string
  ) => {
    sendWs({
      type: "respond_delegation",
      request_id: requestId,
      approve,
      patch: patch ?? null,
      reason: reason ?? null,
    });
  };

  const answerTurnEndQuestion = async (
    msg: Message,
    prompt: QuestionPrompt,
    selectedIds: string[],
    selectedLabels: string[],
    otherText: string | null
  ) => {
    const key = `${msg.id}:${prompt.id}`;
    setAnsweringQuestionKey(key);
    try {
      const res = await fetch(
        `/api/messages/${encodeURIComponent(msg.id)}/answer-question`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            question_id: prompt.id,
            selected_ids: selectedIds,
            selected_labels: selectedLabels,
            other_text: otherText,
            dispatch_reply: true,
          }),
        }
      );
      if (!res.ok) {
        const err = await res.text();
        showNotice(err || `Failed to submit answer (${res.status})`);
        return;
      }
      const data = await res.json().catch(() => null);
      if (data?.message) {
        const updatedMsg: Message = data.message;
        setMessages((prev) =>
          prev.map((x) => (x.id === updatedMsg.id ? updatedMsg : x))
        );
        setPendingTurnEndQuestions((prev) =>
          applyTurnEndQuestionEvent(prev, "updated", updatedMsg)
        );
      }
      setTurnEndAnswers((prev) => ({
        ...prev,
        [key]: {
          request_id: key,
          source: "turn_end_block",
          prompt,
          response: {
            status: "answered",
            selected_ids: selectedIds,
            selected_labels: selectedLabels,
            other_text: otherText,
          },
          answered_at: Math.floor(Date.now() / 1000),
        },
      }));
      showNotice(`Submitted answer to @${msg.role ?? "agent"}`);
    } catch (e) {
      showNotice(`Failed to send answer: ${String(e)}`);
    } finally {
      setAnsweringQuestionKey((cur) => (cur === key ? null : cur));
    }
  };

  const toggleAwayMode = async () => {
    // One request at a time: keeps `previous` server-confirmed and prevents a
    // stray on/off double-click from auto-answering pending questions.
    if (awayModeInFlight()) return;
    const previous = awayMode();
    const requested = !previous;
    // Optimistic update; the revision lets a newer socket update win over a late failure.
    const revision = ++awayModeSocketRevision;
    setAwayMode(requested);
    setAwayModeInFlight(true);
    try {
      const res = await fetch("/api/acp/away-mode", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ away_mode: requested }),
      });
      if (!res.ok) throw new Error((await res.text()).trim());
    } catch (err) {
      if (revision === awayModeSocketRevision) setAwayMode(previous);
      showNotice(err instanceof Error && err.message ? err.message : "Failed to save away mode");
    } finally {
      setAwayModeInFlight(false);
    }
  };

  const saveDelegationConfig = async (
    delegation: DelegationConfig,
    mcp: McpBridgeConfig
  ) => {
    const res = await fetch("/api/delegation/config", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ delegation, mcp }),
    });
    if (!res.ok) {
      const text = await res.text();
      showNotice(text || `Failed to save delegation policy (${res.status})`);
      throw new Error(text || "Failed to save delegation policy");
    }
    const updated = await res.json();
    setDelegationConfig(updated?.delegation ?? delegation);
    setMcpConfig(updated?.mcp ?? mcp);
    showNotice("Saved workbench MCP & delegation policy");
  };

  const resetRoleSession = (roleName: string) => {
    sendWs({
      type: "reset_session",
      conversation_id: activeConversationId(),
      role: roleName,
    });
  };

  const resolvedVerifyRole = createMemo(() => {
    const list = roles();
    const wanted = verifyRole().trim();
    if (wanted) {
      const match = list.find(
        (r) => r.name.toLowerCase() === wanted.toLowerCase()
      );
      if (match) return match.name;
    }
    const reviewer = list.find((r) => r.role_class === "reviewer");
    if (reviewer) return reviewer.name;
    const verdictRole = list.find((r) => r.want_verdict);
    if (verdictRole) return verdictRole.name;
    const def = list.find(
      (r) => r.name.toLowerCase() === defaultRole().toLowerCase()
    );
    return def?.name ?? list[0]?.name ?? "Referee";
  });

  const saveRoles = async (
    nextRoles: Role[],
    nextDefault: string,
    nextVerify: string,
    nextScope: WorktreeScope
  ) => {
    const res = await fetch("/api/roles", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        roles: nextRoles,
        default_role: nextDefault,
        verify_role: nextVerify,
        worktree_scope: nextScope,
      }),
    });
    if (!res.ok) {
      throw new Error((await res.text()) || `HTTP ${res.status}`);
    }
    const data = await res.json();
    setRoles(data.roles);
    setDefaultRole(data.default_role);
    if (typeof data.verify_role === "string") {
      setVerifyRole(data.verify_role);
    } else {
      setVerifyRole(nextVerify);
    }
    if (data.worktree_scope === "thread" || data.worktree_scope === "role") {
      setWorktreeScope(data.worktree_scope);
    } else {
      setWorktreeScope(nextScope);
    }
    if (data.config_path) setConfigPath(data.config_path);
  };

  const probeAllCatalogs = async () => {
    const res = await fetch("/api/acp/probe", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({}),
    });
    if (res.ok) {
      const list: ProviderCatalog[] = await res.json();
      for (const cat of list) upsertCatalog(cat);
    }
  };

  const refreshProviderQuotas = async (provider?: string) => {
    const res = await fetch("/api/acp/quota/refresh", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(provider ? { provider } : {}),
    });
    if (res.ok) {
      const list: ProviderQuota[] = await res.json();
      for (const q of list) upsertQuota(q);
    }
  };

  const probeProviderCatalog = async (
    provider: string,
    overrides?: Record<string, unknown>
  ): Promise<ProviderCatalog | null> => {
    const res = await fetch("/api/acp/probe", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        provider,
        config_overrides: overrides ?? {},
      }),
    });
    if (!res.ok) return null;
    const list: ProviderCatalog[] = await res.json();
    const first = list[0] ?? null;
    if (first && !overrides) {
      upsertCatalog(first);
    }
    return first;
  };

  const insertToken = (token: string) => {
    const cur = draft();
    if (cur.includes(token)) return;
    const prefix = cur.length > 0 && !/\s$/.test(cur) ? " " : "";
    setDraft(`${cur}${prefix}${token} `);
    focusComposer();
  };

  const selectComposerRole = (roleName: string) => {
    const cleanRole = roleName.trim().replace(/^@+/, "");
    if (!cleanRole) return;
    const next =
      cleanRole.toLowerCase() === defaultRole().toLowerCase()
        ? null
        : cleanRole;
    setComposerRoleOverride(next);
    const cur = draft();
    const stripped = stripSingleLeadingRole(cur);
    if (stripped !== cur) {
      setDraft(stripped);
    }
    focusComposer();
  };

  const inspectMessageDiff = (messageId: number) => {
    setInspectorLive(null);
    setDrawerTab("diff");
    if (tab() === "stream") {
      if (isWideDesktop()) {
        if (!inspectorOpen()) setInspectorOpenPersisted(true);
      } else {
        setInspectorExpanded(true);
      }
      void refreshReviewData(false).then(() => openDiff(messageId));
      return;
    }
    setReviewSubTab("diffs");
    setReviewFileTarget(null);
    setReviewWorktreeSlug(null);
    setReviewNavToken((n) => n + 1);
    selectWorkspaceTab("review");
    void refreshReviewData(false).then(() => openDiff(messageId));
  };

  const openPinnedInspector = () => {
    setDrawerTab("pinned");
    if (isWideDesktop()) {
      if (!inspectorOpen()) setInspectorOpenPersisted(true);
    } else {
      setInspectorExpanded(true);
    }
  };

  const togglePinMessage = async (msg: Message) => {
    if (pinningIds().has(msg.id)) return;
    const nextPinned = !isMessagePinned(msg);
    const optimistic = withMessagePinned(msg, nextPinned);
    const prevMessages = messages();
    const prevPinned = pinnedMessages();
    const cid = msg.conversation_id;

    setPinningIds((prev) => {
      const next = new Set(prev);
      next.add(msg.id);
      return next;
    });
    setMessages((prev) =>
      prev.map((m) => (m.id === msg.id ? optimistic : m))
    );
    setPinnedMessages((prev) =>
      applyPinnedMessageUpdate(prev, optimistic, activeConversationId())
    );

    try {
      const res = await fetch(
        `/api/messages/${encodeURIComponent(msg.id)}/pin`,
        {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ pinned: nextPinned }),
        }
      );
      if (!res.ok) {
        if (activeConversationId() === cid) {
          setMessages(prevMessages);
          setPinnedMessages(prevPinned);
        }
        showNotice((await res.text()) || "Failed to update pin");
        return;
      }
      const updated: Message = await res.json();
      if (activeConversationId() === updated.conversation_id) {
        setMessages((prev) =>
          prev.map((m) => (m.id === updated.id ? updated : m))
        );
        setPinnedMessages((prev) =>
          applyPinnedMessageUpdate(prev, updated, activeConversationId())
        );
      }
    } catch {
      if (activeConversationId() === cid) {
        setMessages(prevMessages);
        setPinnedMessages(prevPinned);
      }
      showNotice("Failed to update pin");
    } finally {
      setPinningIds((prev) => {
        const next = new Set(prev);
        next.delete(msg.id);
        return next;
      });
    }
  };

  const openFileInWorkspace = (path: string, worktree?: string | null) => {
    setFilesTarget({ path, worktree: worktree ?? null });
    setFilesNavToken((n) => n + 1);
    selectWorkspaceTab("files");
  };

  const openWorktreeInReview = (slug: string) => {
    setReviewSubTab("worktrees");
    setReviewFileTarget(null);
    setReviewWorktreeSlug(slug);
    setReviewNavToken((n) => n + 1);
    selectWorkspaceTab("review");
  };

  const askReferee = (promptText: string) => {
    setDraft(promptText);
    // "auto" lets the backend apply the verify role's configured default_mode
    // (cold-reviewer isolation is still enforced server-side for reviewer roles).
    setModeOverride("auto");
    selectWorkspaceTab("stream");
  };

  const promoteMessageToLedger = (m: Message) => {
    const title =
      typeof m.meta?.title === "string"
        ? m.meta.title
        : m.role
        ? `@${m.role} #${m.id}`
        : `Note #${m.id}`;
    const cleanedContent = resolveMessageDisplay(m).content;
    setPromoteDraft({
      refs: [m.id],
      title,
      content: cleanedContent.slice(0, 800),
      token: Date.now(),
    });
    selectWorkspaceTab("ledger");
  };

  let prevStreamRunIds: string[] = [];
  const streamActiveRunIds = createMemo(() => {
    const ids = activeRuns()
      .filter((r) => r.conversation_id === activeConversationId())
      .map((r) => r.run_id);
    if (
      ids.length === prevStreamRunIds.length &&
      ids.every((id, idx) => id === prevStreamRunIds[idx])
    ) {
      return prevStreamRunIds;
    }
    prevStreamRunIds = ids;
    return ids;
  });

  // Keep cards with unanswered prompts/handoffs mounted even when scrolled away so
  // unsent answers or handoff edits are not discarded.
  const actionableMessageIds = createMemo(() => {
    const cid = activeConversationId();
    const ids = new Set<number>();
    for (const question of pendingTurnEndQuestions()) {
      if (question.conversation_id === cid) ids.add(question.message_id);
    }
    for (const delegation of pendingDelegations()) {
      if (
        delegation.conversation_id === cid &&
        delegation.delegated_by_message_id != null
      ) {
        ids.add(delegation.delegated_by_message_id);
      }
    }
    return ids;
  });

  const detachedPermissions = createMemo(() => {
    const cid = activeConversationId();
    const runIds = streamActiveRunIds();
    return pendingPermissions().filter(
      (p) => p.conversation_id === cid && !runIds.includes(p.run_id)
    );
  });

  const detachedQuestions = createMemo(() => {
    const cid = activeConversationId();
    const runIds = streamActiveRunIds();
    return pendingQuestions().filter(
      (q) => q.conversation_id === cid && !runIds.includes(q.run_id)
    );
  });

  const detachedDelegations = createMemo(() => {
    const cid = activeConversationId();
    const runIds = streamActiveRunIds();
    const msgs = messages();
    return pendingDelegations().filter(
      (d) =>
        d.conversation_id === cid &&
        !(
          d.source === "mcp_delegate" &&
          d.parent_run_id &&
          runIds.includes(d.parent_run_id)
        ) &&
        !(
          d.delegated_by_message_id &&
          msgs.some((m) => m.id === d.delegated_by_message_id)
        )
    );
  });

  const hasStreamTail = createMemo(
    () =>
      streamActiveRunIds().length > 0 ||
      detachedPermissions().length > 0 ||
      detachedQuestions().length > 0 ||
      detachedDelegations().length > 0
  );

  const selectedDiff = createMemo(() => {
    const id = selectedDiffId();
    return id !== null ? diffCache()[id] : undefined;
  });

  const activeRoleSegmentValue = createMemo(() => {
    const target = composerTargetRole();
    const match = roles().find((r) => r.name.toLowerCase() === target);
    return match ? match.name : selectedComposerRole();
  });
  const composerWarmth = createMemo(
    () =>
      sessionWarmth().find(
        (session) => session.role.toLowerCase() === composerTargetRole()
      ) ?? null
  );
  const composerModelPool = createMemo(() => {
    const role = roles().find(
      (candidate) => candidate.name.toLowerCase() === composerTargetRole()
    );
    return (role?.models ?? []).filter((binding) => binding.enabled);
  });
  const hasDraft = createMemo(
    () =>
      (Boolean(draft().trim()) || readyAttachments().length > 0) &&
      !hasUploadingAttachments()
  );

  const messageMetaStr = (m: Message, key: string): string | null => {
    const val = m.meta?.[key];
    return typeof val === "string" ? val : null;
  };

  const messageMetaNum = (m: Message, key: string): number => {
    const val = m.meta?.[key];
    return typeof val === "number" ? val : 0;
  };

  const messageDiffFiles = (m: Message): DiffFileStat[] => {
    const val = m.meta?.diff_files;
    return Array.isArray(val) ? (val as DiffFileStat[]) : [];
  };

  const messageToolCalls = (m: Message): ToolCallState[] => {
    const val = m.meta?.tool_calls;
    return Array.isArray(val) ? (val as ToolCallState[]) : [];
  };

  const showExpandedInspector = () =>
    tab() === "stream" && inspectorExpanded();

  const showDockedInspector = () =>
    tab() === "stream" &&
    isWideDesktop() &&
    inspectorOpen() &&
    !inspectorExpanded();

  const showInspector = () =>
    showDockedInspector() || showExpandedInspector();

  const toggleSidebarCollapsed = () => {
    setSidebarCollapsed((prev) => {
      const next = !prev;
      saveStoredBool(SIDEBAR_COLLAPSED_KEY, next);
      return next;
    });
  };

  const setInspectorOpenPersisted = (next: boolean) => {
    setInspectorOpen(next);
    saveStoredBool(INSPECTOR_OPEN_KEY, next);
  };

  const persistInspectorWidth = (w: number | null) => {
    try {
      if (typeof localStorage === "undefined") return;
      if (w === null) {
        localStorage.removeItem(INSPECTOR_WIDTH_KEY);
      } else {
        localStorage.setItem(INSPECTOR_WIDTH_KEY, String(w));
      }
    } catch {
      // ignore storage errors
    }
  };

  const resetInspectorWidth = () => {
    setInspectorWidth(null);
    persistInspectorWidth(null);
  };

  const toggleInspectorFromTopbar = () => {
    if (isWideDesktop()) {
      if (inspectorOpen() || inspectorExpanded()) {
        setInspectorExpanded(false);
        setInspectorOpenPersisted(false);
      } else {
        setInspectorOpenPersisted(true);
      }
    } else {
      setInspectorExpanded((v) => !v);
    }
  };

  const closeInspector = () => {
    setInspectorExpanded(false);
    if (isWideDesktop()) {
      setInspectorOpenPersisted(false);
    }
  };

  const computeMaxInspectorWidth = () => {
    const totalW =
      workspaceEl?.getBoundingClientRect().width ??
      (typeof window !== "undefined" ? window.innerWidth : 1440);
    const sideW = sidebarCollapsed() ? 0 : SIDEBAR_WIDTH;
    return Math.max(
      INSPECTOR_MIN_WIDTH,
      Math.floor(totalW - sideW - STREAM_MIN_WIDTH - RESIZER_WIDTH)
    );
  };

  const startInspectorResize = (e: PointerEvent) => {
    if (e.button !== 0) return;
    e.preventDefault();
    stopInspectorResize?.();
    setIsResizingInspector(true);
    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";

    let latestWidth: number | null = inspectorWidth();

    const onPointerMove = (ev: PointerEvent) => {
      const rect = workspaceEl?.getBoundingClientRect();
      const rightEdge = rect ? rect.right : window.innerWidth;
      const raw = rightEdge - ev.clientX;
      const clamped = Math.round(
        Math.min(computeMaxInspectorWidth(), Math.max(INSPECTOR_MIN_WIDTH, raw))
      );
      latestWidth = clamped;
      setInspectorWidth(clamped);
    };

    const cleanup = () => {
      window.removeEventListener("pointermove", onPointerMove);
      window.removeEventListener("pointerup", onPointerEnd);
      window.removeEventListener("pointercancel", onPointerEnd);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      setIsResizingInspector(false);
      stopInspectorResize = null;
    };

    const onPointerEnd = () => {
      cleanup();
      if (latestWidth !== null) {
        persistInspectorWidth(latestWidth);
      }
    };

    stopInspectorResize = cleanup;
    window.addEventListener("pointermove", onPointerMove);
    window.addEventListener("pointerup", onPointerEnd);
    window.addEventListener("pointercancel", onPointerEnd);
  };

  const handleResizerKeyDown = (e: KeyboardEvent) => {
    if (e.key === "Home" || e.key === "Enter") {
      e.preventDefault();
      resetInspectorWidth();
      return;
    }
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    e.preventDefault();
    const fallbackWidth = Math.round(
      Math.min(860, Math.max(480, window.innerWidth * 0.4))
    );
    const cur = inspectorWidth() ?? fallbackWidth;
    const delta = e.key === "ArrowLeft" ? 32 : -32;
    const clamped = Math.round(
      Math.min(
        computeMaxInspectorWidth(),
        Math.max(INSPECTOR_MIN_WIDTH, cur + delta)
      )
    );
    setInspectorWidth(clamped);
    persistInspectorWidth(clamped);
  };

  const renderThreadItem = (c: Conversation) => (
    <div
      class={`side-thread-item ${
        activeConversationId() === c.id ? "active" : ""
      } ${(pendingByThread().get(c.id)?.total ?? 0) > 0 ? "waiting" : ""}`}
    >
      <Show
        when={editingConvId() !== c.id}
        fallback={
          <form
            class="thread-edit-form"
            onSubmit={(e) => {
              e.preventDefault();
              void submitUpdateConversation(c.id);
            }}
          >
            <input
              type="text"
              placeholder="Thread title..."
              value={editingConvTitle()}
              onInput={(e) => setEditingConvTitle(e.currentTarget.value)}
            />
            <div class="thread-edit-row">
              <input
                type="text"
                list="thread-group-options"
                placeholder="Group (optional)..."
                value={editingConvGroup()}
                onInput={(e) => setEditingConvGroup(e.currentTarget.value)}
              />
              <button type="submit" class="primary compact-btn">
                OK
              </button>
              <button
                type="button"
                class="compact-btn"
                onClick={() => setEditingConvId(null)}
              >
                ×
              </button>
            </div>
          </form>
        }
      >
        <div
          class="thread-select-btn"
          onClick={() => {
            void switchConversation(c.id);
            selectWorkspaceTab("stream");
          }}
        >
          <span class="thread-title">{c.title}</span>
          <span class="thread-select-meta">
            {renderPendingBadge(pendingByThread().get(c.id))}
            <span class="thread-item-btns">
              <button
                type="button"
                class="link-btn"
                title="Edit thread title or group"
                onClick={() => {
                  setEditingConvId(c.id);
                  setEditingConvTitle(c.title);
                  setEditingConvGroup(c.group_name ?? "");
                }}
              >
                <PencilOutlineIcon height="1em" />
              </button>
              <Show when={c.id !== "main"}>
                <button
                  type="button"
                  class="link-btn danger-link"
                  title="Delete thread"
                  onClick={() => void deleteConversation(c.id)}
                >
                  <TrashCanOutlineIcon height="1em" />
                </button>
              </Show>
            </span>
          </span>
        </div>
        <div class="flex items-center gap-gutter-md">
          <span class="muted mono-small">#{c.id}</span>
          <Show when={worktreesByThread().get(c.id)}>
            {(wts) => (
              <div class="thread-wt-row">
                <For each={wts()}>
                  {(wt) => (
                    <button
                      type="button"
                      class={`thread-wt-chip ${
                        wt.dirty_files > 0 || (wt.ahead_of_repo_head ?? 0) > 0
                          ? "has-changes"
                          : ""
                      }`}
                      title={`Open worktree ${wt.slug} in Review (${wt.head ?? "?"})`}
                      onClick={() => openWorktreeInReview(wt.slug)}
                    >
                      <svg
                        class="thread-wt-icon"
                        viewBox="0 0 16 16"
                        aria-hidden="true"
                      >
                        <path
                          d="M5 3v10M5 6c0 2 6 1 6 4v3M5 3a1.5 1.5 0 1 0 0 .01M11 13a1.5 1.5 0 1 0 0 .01"
                          fill="none"
                          stroke="currentColor"
                          stroke-width="1.4"
                          stroke-linecap="round"
                        />
                      </svg>
                      <span>
                        {wt.dirty_files}d
                        {(wt.ahead_of_repo_head ?? 0) > 0
                          ? ` · +${wt.ahead_of_repo_head}`
                          : ""}
                        {(wt.behind_repo_head ?? 0) > 0
                          ? ` · ↓${wt.behind_repo_head}`
                          : ""}
                      </span>
                    </button>
                  )}
                </For>
              </div>
            )}
          </Show>
        </div>
      </Show>
    </div>
  );

  return (
    <Show
      when={!authLocked()}
      fallback={
        <AuthGate
          onUnlocked={() => {
            setAuthLocked(false);
            void connect();
          }}
        />
      }
    >
    <Show
      when={snapshotLoaded() && profile() !== null}
      fallback={
        <Show
          when={snapshotLoaded()}
          fallback={
            <div class="profile-gate-backdrop">
              <div class="card profile-gate-loading">
                <BrandLogo size="lg" />
                <p class="muted">Connecting to args[0] workbench...</p>
              </div>
            </div>
          }
        >
          <ProfileGate
            project={project()}
            projectRoot={projectRoot()}
            configExists={configExists()}
            configPath={configPath()}
            detectedStacks={detectedStacks()}
            detectedWorktree={detectedWorktree()}
            onProfileSelected={(resp) => void applyProfileResponse(resp)}
          />
        </Show>
      }
    >
      <div class="shell">
      <header class="topbar">
        <div class="brand">
          <Show when={tab() !== "settings"}>
            <button
              type="button"
              class={`sidebar-toggle-btn desktop-only ${
                sidebarCollapsed() ? "collapsed" : ""
              }`}
              title={sidebarCollapsed() ? "Show sidebar" : "Hide sidebar"}
              aria-label={sidebarCollapsed() ? "Show sidebar" : "Hide sidebar"}
              aria-pressed={!sidebarCollapsed()}
              onClick={toggleSidebarCollapsed}
            >
              <DockLeftIcon width="16" height="16" aria-hidden="true" />
            </button>
          </Show>
          <BrandLogo onClick={() => selectWorkspaceTab("stream")} />
          <ProjectSwitcher project={project()} />
          <MobileHeaderMenu
            project={project()}
            activeTab={tab()}
            activeConversation={activeConversation()}
            activeConversationId={activeConversationId()}
            conversations={conversations()}
            groupedThreads={groupedThreads()}
            activeWorktree={activeThreadWorktree()}
            creatingThread={creatingThread()}
            otherPendingBadge={() =>
              renderPendingBadge(
                sumPendingCounts(
                  [...pendingByThread()]
                    .filter(([cid]) => cid !== activeConversationId())
                    .map(([, counts]) => counts)
                ),
                "thread-bar-waiting"
              )
            }
            renderPendingBadge={(counts) => renderPendingBadge(counts)}
            pendingByThread={pendingByThread()}
            onSwitchConversation={(cid) => switchConversation(cid)}
            onSelectStream={() => selectWorkspaceTab("stream")}
            onCreateThread={() => createThread()}
            onEditThread={() => {
              const cur = activeConversation();
              if (cur) {
                setEditingConvTitle(cur.title);
                setEditingConvGroup(cur.group_name ?? "");
                setMobileEditConvOpen(true);
              }
            }}
            onCopyWorktreePath={(path) => copyPath(path)}
          />
          <button
            type="button"
            class="pill model-pill pill-btn topbar-profile-pill"
            title="Configure workspace profile"
            onClick={() => openSettings("workspace")}
          >
            {profile()}
          </button>
          <span class="pill muted topbar-git-policy">{gitPolicy()}</span>
          <Show when={activeRuns().length > 0}>
            <span class="pill running topbar-live-pill">{activeRuns().length} live</span>
          </Show>
          <Show when={totalPendingQuestions() > 0}>
            <button
              type="button"
              class="pill warning pill-btn"
              onClick={() => {
                const first =
                  pendingQuestions()[0] ?? pendingTurnEndQuestions()[0];
                if (first && first.conversation_id !== activeConversationId()) {
                  void switchConversation(first.conversation_id);
                }
                selectWorkspaceTab("stream");
              }}
              title="Jump to pending agent question(s)"
            >
              {totalPendingQuestions()} question
              {totalPendingQuestions() === 1 ? "" : "s"}
            </button>
          </Show>
          <Show when={pendingDelegations().length > 0}>
            <button
              type="button"
              class="pill accent pill-btn"
              onClick={() => {
                const first = pendingDelegations()[0];
                if (first && first.conversation_id !== activeConversationId()) {
                  void switchConversation(first.conversation_id);
                }
                selectWorkspaceTab("stream");
              }}
              title="Jump to pending role delegation(s)"
            >
              {pendingDelegations().length} handoff
              {pendingDelegations().length === 1 ? "" : "s"}
            </button>
          </Show>
          <Show when={notice()}>
            <span class="pill">{notice()}</span>
          </Show>
        </div>
        <div class="acp-badges">
          <Button
            size="sm"
            lamp="amber"
            lampOn={awayMode()}
            pressed={awayMode()}
            aria-pressed={awayMode()}
            aria-label="Away mode"
            disabled={!connected() || awayModeInFlight()}
            title="Away mode: agents decide routine questions on their own. Applies right away, including to running turns, and answers pending agent questions. Required approvals still apply."
            onClick={() => void toggleAwayMode()}
          >
            Away
          </Button>
          <UsageDropdown
            quotas={providerQuotas()}
            onRefresh={refreshProviderQuotas}
            onOpenAgents={() => openSettings("agents")}
          />
          <button
            type="button"
            class={`settings-btn ${tab() === "settings" ? "active" : ""}`}
            title="Settings & Themes"
            aria-label="Settings"
            onClick={() =>
              tab() === "settings" ? closeSettings() : openSettings()
            }
          >
            <svg
              width="14"
              height="14"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <circle cx="12" cy="12" r="3" />
              <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
            </svg>
            <span class="topbar-btn-label">Settings</span>
          </button>
          <Show when={tab() === "stream"}>
            <button
              type="button"
              class={`sidebar-toggle-btn ${showInspector() ? "" : "collapsed"}`}
              title={
                showInspector()
                  ? "Hide right drawer"
                  : "Show right drawer (Diff, Merge & Notes)"
              }
              aria-label={
                showInspector() ? "Hide right drawer" : "Show right drawer"
              }
              aria-pressed={showInspector()}
              onClick={toggleInspectorFromTopbar}
            >
              <DockRightIcon width="16" height="16" aria-hidden="true" />
            </button>
          </Show>
        </div>
      </header>

      <div
        ref={workspaceEl}
        class={`workspace ${showDockedInspector() ? "has-inspector" : ""} ${
          sidebarCollapsed() && tab() !== "settings" ? "sidebar-collapsed" : ""
        } ${isResizingInspector() ? "is-resizing" : ""} ${
          tab() === "settings" ? "settings-mode" : ""
        }`}
        style={
          inspectorWidth() !== null
            ? { "--inspector-width": `${inspectorWidth()}px` }
            : undefined
        }
      >
        <Show when={tab() !== "settings"}>
          <aside class="sidebar">
            <nav class="side-nav">
              <button
                type="button"
                class={tab() === "stream" ? "active" : ""}
                onClick={() => selectWorkspaceTab("stream")}
              >
                <span class="flex items-center gap-gutter-sm">
                  <span class="ui-icon" aria-hidden="true"><ForumOutlineIcon /></span>
                  <span>Stream</span>
                </span>
                <Show when={activeRuns().length > 0}>
                  <span class="pill running">{activeRuns().length}</span>
                </Show>
              </button>
              <button
                type="button"
                class={tab() === "files" ? "active" : ""}
                onClick={() => selectWorkspaceTab("files")}
              >
                <span class="flex items-center gap-gutter-sm">
                  <span class="ui-icon" aria-hidden="true"><FolderOpenOutlineIcon /></span>
                  <span>Files</span>
                </span>
              </button>
              <button
                type="button"
                class={tab() === "review" ? "active" : ""}
                onClick={() => selectWorkspaceTab("review")}
              >
                <span class="flex items-center gap-gutter-sm">
                  <span class="ui-icon" aria-hidden="true"><RateReviewIcon /></span>
                  <span>Review</span>
                </span>
                <Show when={diffList().length > 0}>
                  <span class="pill muted">{diffList().length}</span>
                </Show>
              </button>
              <button
                type="button"
                class={tab() === "ledger" ? "active" : ""}
                onClick={() => selectWorkspaceTab("ledger")}
              >
                <span class="flex items-center gap-gutter-sm">
                  <span class="ui-icon" aria-hidden="true"><ReceiptTextOutlineIcon /></span>
                  <span>Ledger</span>
                </span>
              </button>
              <Show when={kernelEnabled()}>
                <button
                  type="button"
                  class={tab() === "kernel" ? "active" : ""}
                  onClick={() => selectWorkspaceTab("kernel")}
                >
                  <span>Kernel</span>
                  <Show when={kernelRunning()}>
                    <span class="pill ok-pill">
                      {kernelForksCount() > 0 ? `${kernelForksCount()}f` : "on"}
                    </span>
                  </Show>
                </button>
              </Show>
              <Show when={artifactsEnabled()}>
                <button
                  type="button"
                  class={tab() === "vault" ? "active" : ""}
                  onClick={() => selectWorkspaceTab("vault")}
                >
                  <span>Artifacts &amp; Backups</span>
                </button>
              </Show>
            </nav>

          <datalist id="thread-group-options">
            <For each={existingThreadGroups()}>
              {(g) => <option value={g} />}
            </For>
          </datalist>

          <div class="side-section">
            <div class="side-section-hdr">
              <span>Threads</span>
              <button
                type="button"
                class="link-btn"
                title="New thread (named from your first message)"
                disabled={creatingThread()}
                onClick={() => void createThread()}
              >
                + New
              </button>
            </div>
            <div class="side-role-list">
              <Show
                when={groupedThreads().hasGroups}
                fallback={<For each={conversations()}>{renderThreadItem}</For>}
              >
                <For each={groupedThreads().ungrouped}>
                  {renderThreadItem}
                </For>
                <For each={groupedThreads().groups}>
                  {(grp) => (
                    <div class="thread-group">
                      <Show
                        when={editingGroupName() !== grp.name}
                        fallback={
                          <form
                            class="thread-edit-form thread-group-edit"
                            onSubmit={(e) => {
                              e.preventDefault();
                              void submitRenameGroup(
                                grp.name,
                                editingGroupDraft()
                              );
                            }}
                          >
                            <input
                              type="text"
                              placeholder="Group name..."
                              value={editingGroupDraft()}
                              onInput={(e) =>
                                setEditingGroupDraft(e.currentTarget.value)
                              }
                            />
                            <div class="thread-edit-row">
                              <button type="submit" class="primary compact-btn">
                                OK
                              </button>
                              <button
                                type="button"
                                class="compact-btn"
                                title="Move threads out of this group"
                                onClick={() =>
                                  void submitRenameGroup(grp.name, null)
                                }
                              >
                                Ungroup
                              </button>
                              <button
                                type="button"
                                class="compact-btn"
                                onClick={() => setEditingGroupName(null)}
                              >
                                ×
                              </button>
                            </div>
                          </form>
                        }
                      >
                        <div class="thread-group-hdr">
                          <button
                            type="button"
                            class="thread-group-toggle"
                            onClick={() => toggleGroupCollapsed(grp.name)}
                          >
                            <span>
                              {collapsedGroups()[grp.name] ? "▸" : "▾"}
                            </span>
                            <span class="thread-group-name">{grp.name}</span>
                            <span class="pill muted">{grp.items.length}</span>
                            {renderPendingBadge(
                              sumPendingCounts(
                                grp.items.map((c) => pendingByThread().get(c.id))
                              )
                            )}
                          </button>
                          <div class="thread-group-actions">
                            <button
                              type="button"
                              class="link-btn"
                              title={`New thread in ${grp.name}`}
                              disabled={creatingThread()}
                              onClick={() => void createThread(grp.name)}
                            >
                              +
                            </button>
                            <button
                              type="button"
                              class="link-btn"
                              title={`Rename or ungroup ${grp.name}`}
                              onClick={() => {
                                setEditingGroupName(grp.name);
                                setEditingGroupDraft(grp.name);
                              }}
                            >
                              Edit
                            </button>
                          </div>
                        </div>
                      </Show>
                      <Show when={!collapsedGroups()[grp.name]}>
                        <div class="thread-group-items">
                          <For each={grp.items}>{renderThreadItem}</For>
                        </div>
                      </Show>
                    </div>
                  )}
                </For>
              </Show>
              <Show when={threadsCursor()}>
                <div class="thread-list-more" ref={observeThreadListEnd}>
                  <button
                    type="button"
                    class="link-btn"
                    disabled={loadingMoreThreads()}
                    onClick={() => void loadMoreThreads()}
                  >
                    {loadingMoreThreads() ? "Loading…" : "Load older threads"}
                  </button>
                </div>
              </Show>
            </div>
          </div>
          </aside>
        </Show>

        <main class="main" ref={mainEl}>
          <Show when={tab() === "stream"}>
            <Show when={mobileEditConvOpen() && activeConversation()}>
              {(cur) => (
                <form
                  class="thread-bar-new"
                  onSubmit={(e) => {
                    e.preventDefault();
                    void submitUpdateConversation(cur().id);
                  }}
                >
                  <input
                    type="text"
                    placeholder="Thread title..."
                    value={editingConvTitle()}
                    onInput={(e) => setEditingConvTitle(e.currentTarget.value)}
                  />
                  <input
                    type="text"
                    list="thread-group-options"
                    placeholder="Group (optional)..."
                    value={editingConvGroup()}
                    onInput={(e) => setEditingConvGroup(e.currentTarget.value)}
                  />
                  <button type="submit" class="primary compact-btn">
                    Save
                  </button>
                  <button
                    type="button"
                    class="compact-btn"
                    onClick={() => setMobileEditConvOpen(false)}
                  >
                    Cancel
                  </button>
                  <Show when={cur().id !== "main"}>
                    <button
                      type="button"
                      class="danger-btn compact-btn"
                      onClick={() => {
                        setMobileEditConvOpen(false);
                        void deleteConversation(cur().id);
                      }}
                    >
                      Del
                    </button>
                  </Show>
                </form>
              )}
            </Show>
            <div class="stream-wrap">
              <VirtualMessageStream
                items={messages()}
                conversationId={activeConversationId()}
                pinnedIds={actionableMessageIds()}
                empty={
                  loadingMessages() ||
                  (messages().length === 0 && !hasStreamTail())
                }
                emptyFallback={
                  loadingMessages() ? (
                    <div class="empty">
                      <p class="muted">Loading stream…</p>
                    </div>
                  ) : (
                    <div class="empty">
                      <h3>No dispatches yet</h3>
                      <p>
                        Cite specific items with <code>#ID</code> and route to{" "}
                        <code>@{defaultRole()}</code>, <code>@Runner</code>, or
                        cold <code>@{resolvedVerifyRole()}</code>.
                      </p>
                    </div>
                  )
                }
                pinnedToBottom={pinnedToBottom()}
                onPinnedToBottomChange={setPinnedToBottom}
                onHasUnreadBelowChange={setHasUnreadBelow}
                cache={streamCache}
                estimateHeight={estimateMessageHeight}
                onHandle={(handle) => {
                  streamScrollHandle = handle;
                }}
                hasTail={hasStreamTail()}
                tail={
                  <>
                    <For each={streamActiveRunIds()}>
                      {(runId) => {
                        const run = createMemo(() =>
                          activeRuns().find((r) => r.run_id === runId)
                        );
                        return (
                          <Show when={run()}>
                            {(r) => (
                              <RunCard
                                run={r()}
                                permissions={pendingPermissions().filter(
                                  (p) => p.run_id === runId
                                )}
                                questions={pendingQuestions().filter(
                                  (q) => q.run_id === runId
                                )}
                                delegations={pendingDelegations().filter(
                                  (d) =>
                                    d.parent_run_id === runId &&
                                    d.source === "mcp_delegate"
                                )}
                                roles={roles()}
                                runners={runners()}
                                onCancel={cancelRun}
                                onRespondPermission={respondPermission}
                                onRespondQuestion={respondQuestion}
                                onRespondDelegation={respondDelegation}
                              />
                            )}
                          </Show>
                        );
                      }}
                    </For>

                    <For each={detachedPermissions()}>
                      {(perm) => (
                        <PermissionBox
                          permission={perm}
                          detached={true}
                          onRespond={respondPermission}
                        />
                      )}
                    </For>

                    <For each={detachedQuestions()}>
                      {(q) => (
                        <QuestionCard
                          mode="live"
                          prompt={q.prompt}
                          role={q.role}
                          source={q.source}
                          onSubmit={(ids, labels, other) =>
                            respondQuestion(
                              q.request_id,
                              ids,
                              labels,
                              other,
                              false
                            )
                          }
                          onCancel={() =>
                            respondQuestion(q.request_id, [], [], null, true)
                          }
                        />
                      )}
                    </For>

                    <For each={detachedDelegations()}>
                      {(delegation) => (
                        <DelegationCard
                          delegation={delegation}
                          roles={roles()}
                          runners={runners()}
                          onRespond={respondDelegation}
                        />
                      )}
                    </For>
                  </>
                }
                renderItem={(m) => {
                    const provider = messageMetaStr(m, "provider");
                    const model = messageMetaStr(m, "model");
                    const thinking = messageMetaStr(m, "thinking_level");
                    const agentMode = messageMetaStr(m, "agent_mode");
                    const mode = messageMetaStr(m, "session_mode");
                    const stopReason = messageMetaStr(m, "stop_reason");
                    const title = messageMetaStr(m, "title");
                    const promotedCommit = messageMetaStr(
                      m,
                      "promoted_commit"
                    );
                    const sha256Root = messageMetaStr(m, "sha256_root");
                    const kernelTarget = messageMetaStr(m, "kernel_target");
                    const kernelDuration = messageMetaNum(m, "duration_ms");
                    const runnerNode = messageMetaStr(m, "runner_node");
                    const cachePrefixReused = Boolean(
                      m.meta?.cache_prefix_reused
                    );
                    const extPluginUsed = Boolean(m.meta?.external_plugin_used);
                    const extPluginFallback = Boolean(
                      m.meta?.external_plugin_fallback
                    );
                    const verdictMissing = Boolean(m.meta?.verdict_missing);
                    const isPinned = isMessagePinned(m);
                    const hasError =
                      Boolean(m.meta?.error) || stopReason === "error";
                    const toolCalls = messageToolCalls(m);
                    const diffFiles = messageDiffFiles(m);
                    const adds = messageMetaNum(m, "diff_additions");
                    const dels = messageMetaNum(m, "diff_deletions");

                    const resolved = resolveMessageDisplay(m);
                    const displayContent = resolved.content;
                    const pendingTurnEndQuestions = () =>
                      unansweredTurnEndQuestions(
                        m.id,
                        resolved.questions,
                        m.meta?.qa_interactions,
                        turnEndAnswers()
                      );

                    return (
                      <article
                        class={`card kind-${m.kind} ${hasError ? "has-error" : ""} ${highlightedMessageId() === m.id ? "card-jump-highlight" : ""}`}
                        data-stream-message-id={m.id}
                      >
                        <div class="card-meta">
                          <button
                            type="button"
                            class="id-btn"
                            title="Insert #ID reference"
                            onClick={() => insertToken(`#${m.id}`)}
                          >
                            #{m.id}
                          </button>
                          <span class="kind">{m.kind}</span>
                          <Show
                            when={
                              m.meta?.mid_turn_delivery === true &&
                              typeof m.meta?.delivered_to_role === "string"
                                ? String(m.meta.delivered_to_role)
                                : undefined
                            }
                          >
                            {(r) => (
                              <span
                                class="pill mid-turn-pill"
                                title={`Delivered into the running @${r()} turn via \`${String(m.meta?.delivered_via ?? "tool")}\``}
                              >
                                ↪ delivered mid-turn to @{r()}
                              </span>
                            )}
                          </Show>
                          <Show when={m.role}>
                            <span class="role">@{m.role}</span>
                          </Show>
                          <Show when={title}>
                            <strong class="ledger-title">{title}</strong>
                          </Show>
                          <Show when={provider}>
                            <span class="pill muted">{provider}</span>
                          </Show>
                          <Show when={model}>
                            <span class="pill model-pill">{model}</span>
                          </Show>
                          <Show when={thinking}>
                            <span class="pill thinking-pill">
                              think:{thinking}
                            </span>
                          </Show>
                          <Show when={agentMode}>
                            <span class="pill muted">mode:{agentMode}</span>
                          </Show>
                          <Show when={mode}>
                            <span class="pill muted">{mode}</span>
                          </Show>
                          <Show when={runnerNode && runnerNode !== "local"}>
                            {(rn) => (
                              <span class="pill model-pill">node:{rn()}</span>
                            )}
                          </Show>
                          <Show when={cachePrefixReused}>
                            <span class="pill ok-pill">cache-stable</span>
                          </Show>
                          <Show when={extPluginUsed}>
                            <span class="pill model-pill">plugin</span>
                          </Show>
                          <Show when={extPluginFallback}>
                            <span class="pill verdict">plugin-fallback</span>
                          </Show>
                          <Show when={stopReason && stopReason !== "end_turn"}>
                            <span class="pill verdict">{stopReason}</span>
                          </Show>
                          <Show when={verdictMissing}>
                            <span class="pill verdict">verdict missing</span>
                          </Show>
                          <Show when={promotedCommit}>
                            {(sha) => (
                              <span class="pill ok-pill">
                                promoted {sha().slice(0, 7)}
                              </span>
                            )}
                          </Show>
                          <Show when={sha256Root}>
                            {(root) => (
                              <span class="pill model-pill">
                                seal:{root().slice(0, 12)}
                              </span>
                            )}
                          </Show>
                          <Show when={kernelTarget}>
                            {(kt) => (
                              <span class="pill model-pill">
                                {kt()}
                                <Show when={kernelDuration > 0}>
                                  {` · ${kernelDuration}ms`}
                                </Show>
                              </span>
                            )}
                          </Show>
                          <Show when={m.refs.length > 0}>
                            <span class="refs">
                              refs: {m.refs.map((r) => `#${r}`).join(" ")}
                            </span>
                          </Show>
                          <Show
                            when={formatBindingBadge(
                              messageMetaStr(m, "binding_id"),
                              messageMetaStr(m, "tier")
                            )}
                          >
                            {(badge) => (
                              <span
                                class="pill tier-pill"
                                title={formatRoutingTooltip(
                                  messageMetaStr(m, "selection_reason"),
                                  Array.isArray(m.meta?.routing_warnings)
                                    ? (m.meta?.routing_warnings as string[])
                                    : undefined
                                )}
                              >
                                {badge()}
                              </span>
                            )}
                          </Show>
                          <Show when={m.usage}>
                            {(u) => (
                              <span class="pill muted">
                                {u().input_tokens}in/{u().output_tokens}out
                                <Show when={u().saved_tokens_estimate > 0}>
                                  {` (-${u().saved_tokens_estimate} saved)`}
                                </Show>
                              </span>
                            )}
                          </Show>
                          <Show when={isPinned}>
                            <button
                              type="button"
                              class="pill pinned-pill"
                              title="Show in Inspector › Pinned"
                              onClick={openPinnedInspector}
                            >
                              pinned
                            </button>
                          </Show>
                          <Show when={m.diff_blob}>
                            <button
                              type="button"
                              class="diff-badge-btn"
                              onClick={() => inspectMessageDiff(m.id)}
                            >
                              +{adds} -{dels} · {diffFiles.length} files
                            </button>
                          </Show>
                        </div>

                        <Show when={m.verdict}>
                          {(v) => (
                            <VerdictCard
                              verdict={v()}
                              messageId={m.id}
                              refs={m.refs}
                              coderRole={defaultRole()}
                              onCiteId={(id) => insertToken(`#${id}`)}
                              onOpenFile={(file) => {
                                const msgWt = messageMetaStr(m, "worktree");
                                const validWt =
                                  msgWt &&
                                  worktrees().some((w) => w.slug === msgWt)
                                    ? msgWt
                                    : activeThreadWorktree()?.slug ?? null;
                                openFileInWorkspace(file, validWt);
                              }}
                              onFixFindings={(prompt) => {
                                setDraft(prompt);
                                setModeOverride("auto");
                                selectWorkspaceTab("stream");
                              }}
                            />
                          )}
                        </Show>

                        <Show
                          when={
                            m.parent_run_id ||
                            m.delegated_by_message_id ||
                            (m.delegation_depth ?? 0) > 0 ||
                            Boolean(m.meta?.cold_reviewer_enforced)
                          }
                        >
                          <div class="provenance-row">
                            <span class="pill provenance-pill">
                              ↳{" "}
                              {m.meta?.delegated_by_role
                                ? `from @${String(m.meta.delegated_by_role)} `
                                : "delegated "}
                              {m.delegated_by_message_id
                                ? `(#${m.delegated_by_message_id})`
                                : m.parent_run_id
                                  ? `(run ${m.parent_run_id.slice(0, 8)})`
                                  : ""}
                              {` · d${m.delegation_depth ?? 0}`}
                            </span>
                            <Show when={Boolean(m.meta?.cold_reviewer_enforced)}>
                              <span class="pill warning">cold-review</span>
                            </Show>
                          </div>
                        </Show>

                        <Show
                          when={formatColdResumeBadge(
                            m.meta?.cold_resumes as ColdResume[] | undefined
                          )}
                        >
                          {(badge) => (
                            <div class="provenance-row">
                              <span class="pill muted" title={badge().title}>
                                {badge().label}
                              </span>
                            </div>
                          )}
                        </Show>

                        <Show
                          when={toolCalls.length > 0}
                          fallback={
                            <Show when={displayContent.length > 0}>
                              <MarkdownView
                                content={displayContent}
                                breaks={true}
                              />
                            </Show>
                          }
                        >
                          <TurnTimeline
                            text={m.content}
                            calls={toolCalls}
                            clean={(slice) =>
                              cleanMessageSlice(m, slice, resolved.questions)
                            }
                          />
                        </Show>

                        <MessageAttachments
                          attachments={parseMessageAttachments(m.meta)}
                        />

                        <StepsTracker state={deriveMessageSteps(m)} />

                        <QaProvenance
                          interactions={messageQaInteractions(
                            m.id,
                            m.meta?.qa_interactions,
                            turnEndAnswers()
                          )}
                        />

                        <Show when={pendingTurnEndQuestions().length > 0}>
                          <div class="turn-end-questions">
                            <For each={pendingTurnEndQuestions()}>
                              {(q) => {
                                const qKey = `${m.id}:${q.id}`;
                                return (
                                  <QuestionCard
                                    mode="turn-end"
                                    prompt={q}
                                    role={m.role ?? null}
                                    source="turn_end"
                                    disabled={answeringQuestionKey() === qKey}
                                    onSubmit={(
                                      selectedIds,
                                      selectedLabels,
                                      otherText
                                    ) =>
                                      void answerTurnEndQuestion(
                                        m,
                                        q,
                                        selectedIds,
                                        selectedLabels,
                                        otherText
                                      )
                                    }
                                    onEditInComposer={(prefill) => {
                                      setDraft((cur) =>
                                        cur.trim() ? `${cur}\n${prefill}` : prefill
                                      );
                                      focusComposer();
                                    }}
                                  />
                                );
                              }}
                            </For>
                          </div>
                        </Show>

                        <For
                          each={pendingDelegations().filter(
                            (d) => d.delegated_by_message_id === m.id
                          )}
                        >
                          {(delegation) => (
                            <DelegationCard
                              delegation={delegation}
                              roles={roles()}
                              runners={runners()}
                              onRespond={respondDelegation}
                            />
                          )}
                        </For>

                        <div class="card-actions-bar card-actions-bar--icons">
                          <button
                            type="button"
                            class="card-action-icon-btn"
                            title={`Cite #${m.id}`}
                            aria-label={`Cite #${m.id}`}
                            onClick={() => insertToken(`#${m.id}`)}
                          >
                            <PoundIcon aria-hidden="true" />
                          </button>
                          <Show
                            when={
                              m.kind === "result" ||
                              m.kind === "artifact" ||
                              m.kind === "cell" ||
                              m.diff_blob
                            }
                          >
                            {(() => {
                              const label = `${profile() === "dev" ? "Review" : "Verify"} (@${resolvedVerifyRole()})`;
                              return (
                                <button
                                  type="button"
                                  class="card-action-icon-btn"
                                  title={label}
                                  aria-label={label}
                                  onClick={() =>
                                    askReferee(
                                      `@${resolvedVerifyRole()} ${profile() === "dev" ? "review" : "verify"} #${m.id}`
                                    )
                                  }
                                >
                                  <RateReviewIcon aria-hidden="true" />
                                </button>
                              );
                            })()}
                          </Show>
                          <button
                            type="button"
                            class="card-action-icon-btn"
                            title="Save to Ledger"
                            aria-label="Save to Ledger"
                            onClick={() => promoteMessageToLedger(m)}
                          >
                            <BookmarkPlusOutlineIcon aria-hidden="true" />
                          </button>
                          <button
                            type="button"
                            class={`card-action-icon-btn ${isPinned ? "is-active" : ""}`}
                            title={isPinned ? "Unpin message" : "Pin message"}
                            aria-label={isPinned ? "Unpin message" : "Pin message"}
                            aria-pressed={isPinned}
                            disabled={pinningIds().has(m.id)}
                            onClick={() => void togglePinMessage(m)}
                          >
                            <Show
                              when={isPinned}
                              fallback={<PinOutlineIcon aria-hidden="true" />}
                            >
                              <PinIcon aria-hidden="true" />
                            </Show>
                          </button>
                          <Show when={m.kind === "artifact" && artifactsEnabled()}>
                            <button
                              type="button"
                              class="card-action-icon-btn"
                              title="Open Vault"
                              aria-label="Open Vault"
                              onClick={() => selectWorkspaceTab("vault")}
                            >
                              <ArchiveOutlineIcon aria-hidden="true" />
                            </button>
                          </Show>
                          <Show when={m.kind === "cell" && kernelEnabled()}>
                            <button
                              type="button"
                              class="card-action-icon-btn"
                              title="Open Kernel"
                              aria-label="Open Kernel"
                              onClick={() => selectWorkspaceTab("kernel")}
                            >
                              <ConsoleIcon aria-hidden="true" />
                            </button>
                          </Show>
                          <Show when={m.diff_blob}>
                            <button
                              type="button"
                              class="card-action-icon-btn"
                              title="Inspect Diff"
                              aria-label="Inspect Diff"
                              onClick={() => inspectMessageDiff(m.id)}
                            >
                              <FileCompareIcon aria-hidden="true" />
                            </button>
                          </Show>
                        </div>
                      </article>
                    );
                  }}
              />

              <Show when={!pinnedToBottom()}>
                <button
                  type="button"
                  class={`scroll-bottom-btn ${hasUnreadBelow() ? "unread" : ""}`}
                  onClick={() => scheduleScrollToBottom(true)}
                  title="Jump to latest output"
                >
                  {hasUnreadBelow() ? "↓ New output" : "↓ Jump to bottom"}
                </button>
              </Show>
            </div>

            <div class="composer-dock" ref={setComposerDockEl}>
              <BackgroundTasks
              slug={activeThreadWorktree()?.slug ?? null}
              lastInteractionAt={lastUserInteractionAt()}
              resolveSourceRef={(sourceRunId) => {
                if (!sourceRunId) return null;
                const msg = messages().find(
                  (m) => m.meta?.run_id === sourceRunId
                );
                if (msg) return { kind: "message", messageId: msg.id };
                const active = activeRuns().some(
                  (r) =>
                    r.run_id === sourceRunId &&
                    r.conversation_id === activeConversationId()
                );
                if (active) return { kind: "active_run", runId: sourceRunId };
                return null;
              }}
              resolveResultRef={(jobId) => {
                if (!jobId) return null;
                const msg = messages().find(
                  (m) =>
                    (m.content.startsWith("[args0 job result]") ||
                      m.content.startsWith("[args0 check result]")) &&
                    m.content.includes(jobId)
                );
                return msg ? { messageId: msg.id } : null;
              }}
              onJumpToMessage={jumpToMessage}
              onJumpToTail={() => {
                if (tab() !== "stream") selectWorkspaceTab("stream");
                scheduleScrollToBottom(true);
              }}
            />
            <QueuedMessages
              items={activeThreadQueue()}
              onUpdate={(id, content) =>
                void sendWs({ type: "update_queued", id, content })
              }
              onCancel={(id) => void sendWs({ type: "cancel_queued", id })}
              onSendNow={(id) => void sendWs({ type: "send_queued_now", id })}
              onSetDelivery={(id, deliver) =>
                void sendWs({
                  type: "set_queued_delivery",
                  id,
                  deliver_mid_turn: deliver,
                })
              }
            />
            <form
              class="composer"
              onSubmit={(e) => {
                e.preventDefault();
                sendEvent("dispatch");
              }}
            >
              <div class="composer-toolbar">
                <SegmentGroup
                  aria-label="Target role"
                  class="composer-role-seg"
                  value={activeRoleSegmentValue()}
                  onValueChange={selectComposerRole}
                  options={roles().map((r) => ({
                    value: r.name,
                    label: `@${r.name}`,
                    title: r.model
                      ? `${formatProvider(r.provider)} · ${r.model}`
                      : formatProvider(r.provider),
                  }))}
                />
                <div class="composer-selects">
                  {(() => {
                    const info = composerWarmth();
                    if (!info) return null;
                    const pill = formatWarmthPill(info, Date.now());
                    return (
                      <button
                        type="button"
                        class={`warmth-pill ${pill.tone}`}
                        title={pill.title}
                        onClick={() => {
                          if (info.cache_status === "cold") {
                            setModeOverride("fresh");
                          }
                        }}
                      >
                        {pill.label}
                      </button>
                    );
                  })()}
                  <label class="mode-select-wrap">
                    <span class="muted">mode</span>
                    <select
                      value={modeOverride()}
                      onChange={(e) =>
                        setModeOverride(
                          e.currentTarget.value as "auto" | SessionMode
                        )
                      }
                    >
                      <option value="auto">role default</option>
                      <option value="continue">continue</option>
                      <option value="fresh">fresh</option>
                    </select>
                  </label>
                  {(() => {
                    const pool = composerModelPool();
                    if (pool.length === 0) return null;
                    return (
                      <label class="mode-select-wrap">
                        <span class="muted">model</span>
                        <select
                          class="composer-route-select"
                          value={composerRoute()}
                          onChange={(e) =>
                            setComposerRoute(e.currentTarget.value)
                          }
                        >
                          <option value="auto">Auto</option>
                          <option value="tier:light">Tier: light</option>
                          <option value="tier:standard">Tier: standard</option>
                          <option value="tier:heavy">Tier: heavy</option>
                          <For each={pool}>
                            {(b) => (
                              <option value={`binding:${b.id}`}>
                                {b.id} ({b.tier})
                              </option>
                            )}
                          </For>
                        </select>
                      </label>
                    );
                  })()}
                  <Show when={runners().some((r) => !r.is_local && r.enabled)}>
                    <label class="mode-select-wrap">
                      <span class="muted">node</span>
                      <select
                        value={nodeOverride()}
                        onChange={(e) => setNodeOverride(e.currentTarget.value)}
                      >
                        <option value="auto">role default</option>
                        <option value="local">local</option>
                        <For
                          each={runners().filter((r) => !r.is_local && r.enabled)}
                        >
                          {(rn) => <option value={rn.id}>{rn.id}</option>}
                        </For>
                      </select>
                    </label>
                  </Show>
                </div>
              </div>
              <div
                class="composer-input-box"
                classList={{ "is-dragover": isDraggingFiles() }}
                onDragOver={(e) => {
                  if (e.dataTransfer?.types?.includes("Files")) {
                    e.preventDefault();
                    setIsDraggingFiles(true);
                  }
                }}
                onDragLeave={(e) => {
                  if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                    setIsDraggingFiles(false);
                  }
                }}
                onDrop={(e) => {
                  e.preventDefault();
                  setIsDraggingFiles(false);
                  const dropped = Array.from(e.dataTransfer?.files ?? []);
                  if (dropped.length > 0) {
                    handleAttachFiles(dropped);
                  }
                }}
              >
                <input
                  ref={(el) => {
                    attachmentInputEl = el;
                  }}
                  type="file"
                  multiple
                  hidden
                  onChange={(e) => {
                    const selected = Array.from(e.currentTarget.files ?? []);
                    if (selected.length > 0) handleAttachFiles(selected);
                    e.currentTarget.value = "";
                  }}
                />
                <Show when={pendingAttachments().length > 0}>
                  <div class="composer-attachments">
                    <For each={pendingAttachments()}>
                      {(att) => (
                        <div
                          class="composer-att-chip"
                          classList={{
                            "is-uploading": att.status === "uploading",
                            "is-error": att.status === "error",
                          }}
                          title={att.error || `${att.filename} (${formatAttachmentBytes(att.sizeBytes)})`}
                        >
                          <Show
                            when={att.previewUrl}
                            fallback={
                              <span class="composer-att-icon" aria-hidden="true">
                                📄
                              </span>
                            }
                          >
                            {(url) => (
                              <img
                                src={url()}
                                alt={att.filename}
                                class="composer-att-thumb"
                              />
                            )}
                          </Show>
                          <span class="composer-att-meta">
                            <span class="composer-att-name">{att.filename}</span>
                            <span class="composer-att-sub muted">
                              {att.status === "uploading"
                                ? "Uploading..."
                                : att.status === "error"
                                  ? att.error || "Upload failed"
                                  : formatAttachmentBytes(att.sizeBytes)}
                            </span>
                          </span>
                          <button
                            type="button"
                            class="composer-att-remove"
                            aria-label={`Remove ${att.filename}`}
                            onClick={() => removePendingAttachment(att.localId)}
                          >
                            ✕
                          </button>
                        </div>
                      )}
                    </For>
                  </div>
                </Show>
                <textarea
                  ref={(el) => {
                    composerTextareaEl = el;
                    setComposerEl(el);
                  }}
                  class="composer-textarea"
                  rows={1}
                  placeholder={
                    profile() === "dev"
                      ? `@${selectedComposerRole()} implement or fix...`
                      : `@${selectedComposerRole()} verify #1...`
                  }
                  value={draft()}
                  onInput={(e) => setDraft(e.currentTarget.value)}
                  onPaste={(e) => {
                    const pasted = extractPastedImages(e.clipboardData?.items);
                    if (pasted.length > 0) {
                      e.preventDefault();
                      handleAttachFiles(pasted);
                    }
                  }}
                  onKeyDown={(e) => {
                    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                      e.preventDefault();
                      sendEvent("dispatch");
                    }
                  }}
                />
                <div class="composer-footer">
                  <ComposerMobileMenus
                    roles={roles()}
                    activeRole={activeRoleSegmentValue()}
                    onSelectRole={selectComposerRole}
                    warmth={composerWarmth()}
                    mode={modeOverride()}
                    onModeChange={setModeOverride}
                    route={composerRoute()}
                    onRouteChange={setComposerRoute}
                    modelPool={composerModelPool()}
                    node={nodeOverride()}
                    onNodeChange={setNodeOverride}
                    remoteRunners={runners().filter(
                      (r) => !r.is_local && r.enabled
                    )}
                    conversationId={activeConversationId()}
                  />
                  <span class="composer-hint">
                    <kbd>Ctrl</kbd>/<kbd>⌘</kbd>+<kbd>Enter</kbd> to{" "}
                    {activeThreadBusy() ? "queue" : "dispatch"}
                  </span>
                  <div class="composer-actions">
                    <button
                      type="button"
                      class="secondary composer-attach-btn"
                      aria-label="Attach files or images"
                      title="Attach images or documents (or paste images / drag & drop)"
                      onClick={() => attachmentInputEl?.click()}
                    >
                      <svg
                        class="composer-action-icon"
                        width="15"
                        height="15"
                        viewBox="0 0 16 16"
                        fill="none"
                        stroke="currentColor"
                        stroke-width="1.6"
                        stroke-linecap="round"
                        stroke-linejoin="round"
                        aria-hidden="true"
                      >
                        <path d="M13.5 7.5 7.6 13.4a3.5 3.5 0 0 1-5-5l6.2-6.2a2.25 2.25 0 0 1 3.2 3.2L5.9 11.5a1 1 0 0 1-1.4-1.4l5.4-5.4" />
                      </svg>
                      <span class="composer-action-label">Attach</span>
                    </button>
                    <button
                      type="button"
                      class="secondary composer-note-btn"
                      aria-label="Post note"
                      title="Post note without dispatching to an agent"
                      disabled={!hasDraft()}
                      onClick={() => sendEvent("post_note")}
                    >
                      <svg
                        class="composer-action-icon"
                        width="15"
                        height="15"
                        viewBox="0 0 16 16"
                        fill="none"
                        stroke="currentColor"
                        stroke-width="1.6"
                        stroke-linecap="round"
                        stroke-linejoin="round"
                        aria-hidden="true"
                      >
                        <path d="M3.5 2.5h9a1 1 0 0 1 1 1v6.2l-3.8 3.8H3.5a1 1 0 0 1-1-1v-9a1 1 0 0 1 1-1z" />
                        <path d="M9.5 13.5V10a.5.5 0 0 1 .5-.5h3.5" />
                        <path d="M5.5 6h5M5.5 8.5h3" />
                      </svg>
                      <span class="composer-action-label">Note</span>
                    </button>
                    <button
                      type="submit"
                      class="primary composer-send-btn"
                      classList={{ "is-busy": activeThreadBusy() }}
                      aria-label={
                        activeThreadBusy()
                          ? "Queue message"
                          : "Dispatch message"
                      }
                      disabled={!hasDraft()}
                      title={
                        activeThreadBusy()
                          ? "This thread is busy: the message is queued. If it is for the running role it is handed to the agent at its next args0 tool call; otherwise it runs when the current turn finishes."
                          : undefined
                      }
                    >
                      <svg
                        class="composer-action-icon"
                        width="16"
                        height="16"
                        viewBox="0 0 16 16"
                        fill="none"
                        stroke="currentColor"
                        stroke-width="2"
                        stroke-linecap="round"
                        stroke-linejoin="round"
                        aria-hidden="true"
                      >
                        <path d="M8 12.5V3.5M4 7.5l4-4 4 4" />
                      </svg>
                      <span class="composer-action-label">
                        {activeThreadBusy() ? "Queue" : "Dispatch"}
                      </span>
                    </button>
                  </div>
                </div>
              </div>
            </form>
            </div>
          </Show>

          <Show when={filesVisited()}>
            <div
              class="workspace-pane-host"
              classList={{ "is-hidden": tab() !== "files" }}
              aria-hidden={tab() !== "files"}
            >
              <FilesWorkspace
                active={tab() === "files"}
                projectKey={configPath() || (connected() ? project() : "")}
                worktrees={worktrees()}
                initialTarget={filesTarget()}
                navToken={filesNavToken()}
                worktreesTick={worktreesTick()}
                defaultRole={defaultRole()}
                verifyRole={resolvedVerifyRole()}
                onCitePath={(path) => {
                  selectWorkspaceTab("stream");
                  insertToken(`\`${path}\``);
                }}
                onAskRole={(promptText, mode) => {
                  setDraft(promptText);
                  // Review shortcuts pass "auto" so the role's configured default_mode applies.
                  if (mode) setModeOverride(mode);
                  selectWorkspaceTab("stream");
                }}
                onOpenWorktreeInReview={openWorktreeInReview}
                onNotice={showNotice}
              />
            </div>
          </Show>

          <Show when={tab() === "review"}>
            <ReviewConsole
              profile={profile()}
              diffList={diffList()}
              worktrees={worktrees()}
              selectedDiffId={selectedDiffId()}
              selectedDiff={selectedDiff()}
              activeConversationId={activeConversationId()}
              initialSubTab={reviewSubTab()}
              initialFileTarget={reviewFileTarget()}
              initialWorktreeSlug={reviewWorktreeSlug()}
              navToken={reviewNavToken()}
              worktreesTick={worktreesTick()}
              defaultRole={defaultRole()}
              verifyRole={resolvedVerifyRole()}
              onSelectDiff={(id) => void openDiff(id)}
              onFetchMessageFileDiff={fetchMessageFileDiff}
              onRefresh={() => void refreshReviewData(false)}
              onAskReferee={askReferee}
              onFixFindings={(prompt) => {
                setDraft(prompt);
                setModeOverride("auto");
                selectWorkspaceTab("stream");
              }}
              onSendToRole={dispatchPromptNow}
              onCiteId={(id) => {
                selectWorkspaceTab("stream");
                insertToken(`#${id}`);
              }}
              onOpenInEditor={(path, wt) => openFileInWorkspace(path, wt)}
              onNotice={showNotice}
            />
          </Show>

          <Show when={tab() === "ledger"}>
            <LedgerPanel
              profile={profile()}
              activeConversationId={activeConversationId()}
              conversations={conversations()}
              promoteDraft={promoteDraft()}
              onClearPromoteDraft={() => setPromoteDraft(null)}
              onCiteId={(id) => {
                selectWorkspaceTab("stream");
                insertToken(`#${id}`);
              }}
              onInspectDiff={(id) => inspectMessageDiff(id)}
            />
          </Show>

          <Show when={kernelEnabled() && tab() === "kernel"}>
            <KernelPanel
              activeConversationId={activeConversationId()}
              worktrees={worktrees()}
              runners={runners()}
              initialNode={kernelNodeTarget()}
              nodeSelectToken={kernelNodeToken()}
              statusEvent={kernelStatusEvent()}
              verifyRole={resolvedVerifyRole()}
              onCiteId={(id) => {
                selectWorkspaceTab("stream");
                insertToken(`#${id}`);
              }}
              onAskReferee={askReferee}
              onSummaryChange={(running, forks) => {
                setKernelRunning(running);
                setKernelForksCount(forks);
              }}
            />
          </Show>

          <Show when={artifactsEnabled() && tab() === "vault"}>
            <VaultPanel
              activeConversationId={activeConversationId()}
              worktrees={worktrees()}
              artifactsTick={artifactsTick()}
              backupsTick={backupsTick()}
              backupStatusEvent={backupStatusEvent()}
              verifyRole={resolvedVerifyRole()}
              onAskReferee={askReferee}
            />
          </Show>

          <Show when={tab() === "settings"}>
            <SettingsPanel
              section={settingsSection()}
              onSelectSection={setSettingsSection}
              onBack={closeSettings}
              profile={profile()}
              project={project()}
              projectRoot={projectRoot()}
              kernelEnabled={kernelEnabled()}
              artifactsEnabled={artifactsEnabled()}
              detectedStacks={detectedStacks()}
              worktreeConfig={worktreeConfig()}
              onProfileUpdated={applyProfileResponse}
              onReloadConfig={reloadProjectConfig}
              roles={roles()}
              defaultRole={defaultRole()}
              verifyRole={resolvedVerifyRole()}
              worktreeScope={worktreeScope()}
              configPath={configPath()}
              catalogs={catalogs()}
              providerQuotas={providerQuotas()}
              runners={runners()}
              delegationConfig={delegationConfig()}
              mcpConfig={mcpConfig()}
              onSaveRoles={saveRoles}
              onSaveDelegationConfig={saveDelegationConfig}
              onProbeAll={probeAllCatalogs}
              onProbeProvider={probeProviderCatalog}
              onResetSession={resetRoleSession}
              onCatalogUpdated={upsertCatalog}
              onRefreshRunners={() => void refreshRunners()}
              onOpenKernel={openKernelOnNode}
              activeConversationId={activeConversationId()}
              optimizerTick={optimizerTick()}
              onCiteId={(id) => {
                selectWorkspaceTab("stream");
                insertToken(`#${id}`);
              }}
              worktrees={worktrees()}
              backupsTick={backupsTick()}
              backupStatusEvent={backupStatusEvent()}
              onAskReferee={askReferee}
            />
          </Show>
        </main>

        <Show when={showDockedInspector()}>
          <div
            class={`inspector-resizer ${
              isResizingInspector() ? "dragging" : ""
            }`}
            role="separator"
            aria-orientation="vertical"
            aria-label="Resize Diff Inspector"
            tabIndex={0}
            title="Drag to resize · Double-click to reset width"
            onPointerDown={startInspectorResize}
            onDblClick={resetInspectorWidth}
            onKeyDown={handleResizerKeyDown}
          />
        </Show>

        <Show when={showExpandedInspector()}>
          <div
            class="inspector-backdrop"
            aria-hidden="true"
            onClick={() => setInspectorExpanded(false)}
          />
        </Show>

        <Show when={showInspector()}>
          <aside
            class={`inspector ${
              showExpandedInspector() ? "inspector-expanded" : ""
            }`}
          >
            <div class="inspector-hdr">
              <strong>Inspector</strong>
              <div class="inspector-hdr-actions">
                <Show when={isWideDesktop()}>
                  <button
                    type="button"
                    class="compact-btn"
                    title={
                      showExpandedInspector()
                        ? "Dock side-by-side (Esc)"
                        : "Expand to wide overlay"
                    }
                    onClick={() => setInspectorExpanded((v) => !v)}
                  >
                    {showExpandedInspector() ? "Dock" : "Expand"}
                  </button>
                </Show>
                <button
                  type="button"
                  class="compact-btn inspector-close-btn"
                  title={
                    showExpandedInspector() && !isWideDesktop()
                      ? "Close drawer (Esc)"
                      : "Hide drawer"
                  }
                  aria-label="Close drawer"
                  onClick={closeInspector}
                >
                  ×
                </button>
              </div>
            </div>
            <Tabs
              class="inspector-tabs"
              value={drawerTab()}
              onValueChange={(v) => setDrawerTab(v)}
              items={[
                {
                  value: "diff",
                  label: (
                    <span class="inspector-tab-label">
                      <span>Diff</span>
                      <Show when={diffList().length > 0}>
                        <span class="inspector-tab-count">
                          {diffList().length}
                        </span>
                      </Show>
                    </span>
                  ),
                  content: (
                    <div class="inspector-tab-pane">
                      <div class="inspector-diff-toolbar">
                        <Show when={diffList().length > 0 || liveOptions().length > 0}>
                          <button
                            type="button"
                            class="link-btn"
                            onClick={() => {
                              setInspectorExpanded(false);
                              selectWorkspaceTab("review");
                            }}
                          >
                            Open Review
                          </button>
                        </Show>
                      </div>
                      <Show
                        when={diffList().length > 0 || liveOptions().length > 0}
                        fallback={
                          <p class="muted side-empty">
                            Per-turn diffs from worktree edits appear here automatically.
                          </p>
                        }
                      >
                        <select
                          class="inspector-select"
                          aria-label="Diff to inspect"
                          onChange={(e) => selectInspectorValue(e.currentTarget.value)}
                        >
                <Show when={inspectorValue() === ""}>
                  <option value="" selected disabled>
                    Select a diff…
                  </option>
                </Show>
                <Show when={liveOptions().length > 0}>
                  <optgroup label="Live worktree (current)">
                    <For each={liveOptions()}>
                      {(o) => {
                        const value = encodeSelection({
                          kind: "live",
                          slug: o.slug,
                          diffKind: o.diffKind,
                        });
                        return (
                          <option value={value} selected={inspectorValue() === value}>
                            Live {o.slug} ·{" "}
                            {o.diffKind === "committed"
                              ? `committed (${o.count} ahead)`
                              : o.count > 0
                              ? `uncommitted (${o.count} files)`
                              : "uncommitted (clean)"}
                          </option>
                        );
                      }}
                    </For>
                  </optgroup>
                </Show>
                <Show when={diffList().length > 0}>
                  <optgroup label="Per-turn snapshots">
                    <For each={diffList()}>
                      {(item) => {
                        const value = encodeSelection({ kind: "turn", id: item.id });
                        return (
                          <option value={value} selected={inspectorValue() === value}>
                            #{item.id} @{item.role ?? "agent"} · turn snapshot (+
                            {item.additions} -{item.deletions})
                          </option>
                        );
                      }}
                    </For>
                  </optgroup>
                </Show>
              </select>
              <div class="inspector-body">
                <Show
                  when={inspectorLive()}
                  fallback={
                    <Show
                      when={selectedDiff()}
                      fallback={<p class="muted">Select a diff above.</p>}
                    >
                      {(d) => (
                        <>
                          <p class="muted inspector-note">
                            Snapshot of what turn #{d().message_id} changed; later
                            edits are not included.
                          </p>
                          <DiffViewer
                            diffKey={`inspector-msg-${d().message_id}`}
                            unifiedDiff={d().unified_diff}
                            files={d().files}
                            ignoredPaths={d().ignored_paths}
                            truncated={d().truncated}
                            totalBytes={d().total_bytes}
                            compact={true}
                            onRequestExpand={
                              showDockedInspector()
                                ? () => setInspectorExpanded(true)
                                : undefined
                            }
                            onOpenFile={(path) =>
                              openFileInWorkspace(path, d().worktree)
                            }
                            onFetchFileDiff={(path, full) =>
                              fetchMessageFileDiff(d().message_id, path, full)
                            }
                          />
                        </>
                      )}
                    </Show>
                  }
                >
                  {(live) => (
                    <Show
                      when={liveStatus()?.slug === live().slug ? liveStatus() : null}
                      fallback={
                        <p class="muted">
                          {liveStatusError() ?? "Loading live worktree diff…"}
                        </p>
                      }
                    >
                      {(st) => {
                        const committed = () => live().diffKind === "committed";
                        return (
                          <>
                            <p class="muted inspector-note">
                              {committed()
                                ? `Commits on ${st().branch ?? live().slug} not yet in ${st().repo_status.branch ?? "HEAD"}.`
                                : `Current uncommitted changes in ${live().slug}.`}{" "}
                              <button
                                type="button"
                                class="link-btn"
                                onClick={() => openWorktreeInReview(live().slug)}
                              >
                                Open in Review
                              </button>
                            </p>
                            <DiffViewer
                              diffKey={`inspector-live-${live().slug}-${live().diffKind}-${st().head_short ?? ""}-${st().dirty_files}-${st().ahead_of_repo_head}`}
                              unifiedDiff={
                                committed() ? st().committed_diff : st().unified_diff
                              }
                              files={
                                committed()
                                  ? st().committed_files
                                  : st()
                                      .files.filter((f) => f.policy !== "ignored")
                                      .map((f) => ({
                                        path: f.path,
                                        additions: f.additions,
                                        deletions: f.deletions,
                                        binary: f.binary,
                                      }))
                              }
                              truncated={
                                committed()
                                  ? st().committed_diff_truncated
                                  : st().unified_diff_truncated
                              }
                              totalBytes={
                                committed()
                                  ? st().committed_diff_total_bytes
                                  : st().unified_diff_total_bytes
                              }
                              compact={true}
                              onRequestExpand={
                                showDockedInspector()
                                  ? () => setInspectorExpanded(true)
                                  : undefined
                              }
                              onOpenFile={(path) =>
                                openFileInWorkspace(path, live().slug)
                              }
                              onFetchFileDiff={(path, full) =>
                                fetchLiveFileDiff(live().slug, path, live().diffKind, full)
                              }
                            />
                          </>
                        );
                      }}
                    </Show>
                  )}
                </Show>
              </div>
            </Show>
                    </div>
                  ),
                },
                {
                  value: "merge",
                  label: (
                    <span class="inspector-tab-label">
                      <span>
                        {activeThreadWorktree()?.slug === "workspace-repo"
                          ? "Commit"
                          : "Merge"}
                      </span>
                      <Show when={(activeThreadWorktree()?.dirty_files ?? 0) > 0}>
                        <span class="inspector-tab-count warn">
                          {activeThreadWorktree()!.dirty_files}
                        </span>
                      </Show>
                    </span>
                  ),
                  content: (
                    <div class="inspector-tab-pane inspector-merge-pane">
                      <RepoPushBar
                        active={drawerTab() === "merge"}
                        refreshKey={worktreesTick()}
                        onRefresh={() => void refreshReviewData(false)}
                        onNotice={showNotice}
                      />
                      <Show
                        when={activeThreadWorktree()}
                        fallback={
                          <p class="muted side-empty">
                            No worktree is active for this thread yet. Once an agent edits files, commit &amp; merge controls appear here.
                          </p>
                        }
                      >
                        {(wt) => (
                          <ThreadWorktreePanel
                            slug={wt().slug}
                            conversationId={activeConversationId()}
                            coderRole={defaultRole()}
                            refreshKey={worktreesTick()}
                            onRefresh={() => void refreshReviewData(false)}
                            onOpenReview={(slug) => {
                              setInspectorExpanded(false);
                              openWorktreeInReview(slug);
                            }}
                            onFixFailure={(prompt) => {
                              setDraft(prompt);
                              setModeOverride("auto");
                            }}
                            onNotice={showNotice}
                          />
                        )}
                      </Show>
                    </div>
                  ),
                },
                {
                  value: "notes",
                  label: (
                    <span class="inspector-tab-label">
                      <span>Notes</span>
                      <Show when={scratchpadCount() > 0}>
                        <span class="inspector-tab-count">
                          {scratchpadCount()}
                        </span>
                      </Show>
                    </span>
                  ),
                  content: (
                    <div class="inspector-tab-pane inspector-notes-pane">
                      <ScratchpadDropdown
                        inline
                        onCountChange={setScratchpadCount}
                        onStartThread={(text) => createThread(null, text)}
                        onAfterStartThread={() => setInspectorExpanded(false)}
                        creatingThread={creatingThread()}
                      />
                    </div>
                  ),
                },
                {
                  value: "pinned",
                  label: (
                    <span class="inspector-tab-label">
                      <span>Pinned</span>
                      <Show when={pinnedMessages().length > 0}>
                        <span class="inspector-tab-count">
                          {pinnedMessages().length}
                        </span>
                      </Show>
                    </span>
                  ),
                  content: (
                    <div class="inspector-tab-pane inspector-pinned-pane">
                      <PinnedMessagesPanel
                        messages={pinnedMessages()}
                        loadedMessageIds={loadedMessageIds()}
                        pinningIds={pinningIds()}
                        onJump={(id) => {
                          if (showExpandedInspector()) setInspectorExpanded(false);
                          jumpToMessage(id);
                        }}
                        onCite={(id) => insertToken(`#${id}`)}
                        onUnpin={(m) => void togglePinMessage(m)}
                      />
                    </div>
                  ),
                },
              ]}
            />
          </aside>
        </Show>
      </div>

      <nav class="bottom-nav" aria-label="Primary navigation">
        <button
          type="button"
          class={tab() === "stream" ? "active" : ""}
          aria-label="Stream"
          aria-current={tab() === "stream" ? "page" : undefined}
          title="Stream"
          onClick={() => selectWorkspaceTab("stream")}
        >
          <span class="ui-icon" aria-hidden="true">
            <ForumOutlineIcon />
          </span>
        </button>
        <button
          type="button"
          class={tab() === "files" ? "active" : ""}
          aria-label="Files"
          aria-current={tab() === "files" ? "page" : undefined}
          title="Files"
          onClick={() => selectWorkspaceTab("files")}
        >
          <span class="ui-icon" aria-hidden="true">
            <FolderOpenOutlineIcon />
          </span>
        </button>
        <button
          type="button"
          class={tab() === "review" ? "active" : ""}
          aria-label="Review"
          aria-current={tab() === "review" ? "page" : undefined}
          title="Review"
          onClick={() => selectWorkspaceTab("review")}
        >
          <span class="ui-icon" aria-hidden="true">
            <RateReviewIcon />
          </span>
        </button>
        <Show when={kernelEnabled()}>
          <button
            type="button"
            class={tab() === "kernel" ? "active" : ""}
            aria-label="Kernel"
            aria-current={tab() === "kernel" ? "page" : undefined}
            title="Kernel"
            onClick={() => selectWorkspaceTab("kernel")}
          >
            <span class="ui-icon" aria-hidden="true">
              <ConsoleIcon />
            </span>
          </button>
        </Show>
        <Show when={artifactsEnabled()}>
          <button
            type="button"
            class={tab() === "vault" ? "active" : ""}
            aria-label="Vault"
            aria-current={tab() === "vault" ? "page" : undefined}
            title="Vault"
            onClick={() => selectWorkspaceTab("vault")}
          >
            <span class="ui-icon" aria-hidden="true">
              <ArchiveOutlineIcon />
            </span>
          </button>
        </Show>
        <button
          type="button"
          class={tab() === "ledger" ? "active" : ""}
          aria-label="Ledger"
          aria-current={tab() === "ledger" ? "page" : undefined}
          title="Ledger"
          onClick={() => selectWorkspaceTab("ledger")}
        >
          <span class="ui-icon" aria-hidden="true">
            <ReceiptTextOutlineIcon />
          </span>
        </button>
        <button
          type="button"
          class={tab() === "settings" ? "active" : ""}
          aria-label="Settings"
          aria-current={tab() === "settings" ? "page" : undefined}
          title="Settings"
          onClick={() => openSettings()}
        >
          <span class="ui-icon" aria-hidden="true">
            <CogOutlineIcon />
          </span>
        </button>
      </nav>
    </div>
    </Show>
    </Show>
  );
}
