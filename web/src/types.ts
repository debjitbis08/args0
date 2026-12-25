export type SessionMode = "fresh" | "continue";

export type WorktreeScope = "thread" | "role";

export type DefaultLeaseMode = "auto" | "read-only";

export type AcpProvider = string | Record<string, string>;

export type WorkspaceProfile = "research" | "dev";

export type VerdictSchema = "research" | "code-review";

export interface WorktreeHydrationConfig {
  env: Record<string, string>;
  symlink_paths: string[];
  copy_paths: string[];
  setup_cmd?: string | null;
}

export interface ProjectProfileResponse {
  profile: WorkspaceProfile | null;
  config_exists: boolean;
  config_path: string;
  project_root: string;
  kernel_enabled: boolean;
  artifacts_enabled: boolean;
  detected_stacks: string[];
  detected_worktree: WorktreeHydrationConfig;
  worktree: WorktreeHydrationConfig;
}

export type ModelTier = "light" | "standard" | "heavy";

export type QuotaRoutingMode =
  | "priority-then-headroom"
  | "pacing-aware"
  | "balanced-pacing"
  | "prefer-headroom"
  | "strict-priority"
  | "ignore-quota";

export type CrossFamilyReviewPolicy =
  | "prefer-different-family"
  | "require-different-family"
  | "disabled";

export interface RoleModelBinding {
  id: string;
  provider: AcpProvider;
  model?: string | null;
  thinking_level?: string | null;
  agent_mode?: string | null;
  acp_config?: Record<string, unknown>;
  tier: ModelTier;
  family?: string | null;
  quota_pool?: string | null;
  runner_node?: string | null;
  priority: number;
  enabled: boolean;
  description?: string | null;
}

export interface RoleRoutingPolicy {
  default_tier: ModelTier;
  quota_mode: QuotaRoutingMode;
  soft_warn_percent: number;
  hard_block_percent: number;
  quota_stale_secs: number;
  allow_tier_fallback_on_exhaustion: boolean;
  allow_credit_overflow: boolean;
  allow_tier_downgrade_under_pressure: boolean;
  auto_failover_on_zero_progress_rate_limit: boolean;
  slice_fresh_for_light: boolean;
  cross_family_review: CrossFamilyReviewPolicy;
}

export interface PreviewRouteResponse {
  binding_id: string;
  provider: AcpProvider;
  model?: string | null;
  tier: ModelTier;
  family: string;
  selection_reason: string;
  quota_health?: {
    state: string;
    pool_id?: string | null;
    overflow_pool_id?: string | null;
    used_percent?: number | null;
    pacing_ratio?: number | null;
    expiring_surplus_ratio?: number | null;
    resets_at?: string | null;
    stale: boolean;
  };
  warnings: string[];
}

export interface Role {
  name: string;
  provider: AcpProvider;
  model?: string | null;
  thinking_level?: string | null;
  agent_mode?: string | null;
  acp_config?: Record<string, unknown>;
  role_class: string;
  default_mode: SessionMode;
  git_policy: string;
  worktree_scope?: WorktreeScope | null;
  default_lease?: DefaultLeaseMode | null;
  kernel_access: boolean;
  want_verdict: boolean;
  verdict_schema?: VerdictSchema | null;
  can_record?: boolean;
  can_search_records?: boolean;
  can_delegate?: boolean;
  auto_approve_permissions?: boolean | null;
  runner_node?: string | null;
  standing_discipline: string;
  /** Instruction packs (by name) appended after the discipline. */
  packs?: string[];
  models?: RoleModelBinding[];
  routing?: RoleRoutingPolicy;
  /** Explicit reviewer hint strategy; overrides group allocation. */
  review_strategy?: ReviewStrategy | null;
}

export type ReviewStrategy = "current" | "correctness" | "impact" | "independent";

export interface AgentConfigChoice {
  value: string;
  name: string;
  description?: string | null;
  group?: string | null;
}

export interface AgentConfigOption {
  id: string;
  name: string;
  description?: string | null;
  category?: string | null;
  option_type: string;
  current_value: unknown;
  options: AgentConfigChoice[];
}

export interface AgentModelInfo {
  model_id: string;
  name: string;
  description?: string | null;
  group?: string | null;
}

export interface AgentModeInfo {
  id: string;
  name: string;
  description?: string | null;
}

export interface AuthMethodInfo {
  id: string;
  name: string;
  description?: string | null;
}

export interface ExternalDefaultEntry {
  label: string;
  value: string;
}

export interface ExternalDefaultsInfo {
  settings_path?: string | null;
  settings_exists: boolean;
  entries: ExternalDefaultEntry[];
  how_to_change: string;
}

export interface ProviderCatalog {
  provider: string;
  program: string;
  available: boolean;
  probing: boolean;
  probed: boolean;
  agent_name?: string | null;
  agent_version?: string | null;
  error?: string | null;
  config_options: AgentConfigOption[];
  models: AgentModelInfo[];
  current_model_id?: string | null;
  model_config_id?: string | null;
  modes: AgentModeInfo[];
  current_mode_id?: string | null;
  mode_config_id?: string | null;
  thinking_config_id?: string | null;
  thinking_levels: AgentConfigChoice[];
  current_thinking_level?: string | null;
  auth_methods?: AuthMethodInfo[];
  latency_ms?: number | null;
  native_cli_detected?: string | null;
  external_defaults?: ExternalDefaultsInfo | null;
  supports_quota?: boolean;
}

export interface QuotaMeter {
  meter_id: string;
  label?: string | null;
  used_percent?: number | null;
  used?: number | null;
  limit?: number | null;
  remaining?: number | null;
  unit?: string | null;
  window?: string | null;
  resets_at?: string | null;
  status?: string | null;
}

export interface QuotaPool {
  pool_id: string;
  label?: string | null;
  description?: string | null;
  url?: string | null;
  state?: string | null;
  meters: QuotaMeter[];
}

export interface ProviderQuota {
  provider: string;
  display_name: string;
  available: boolean;
  supported: boolean;
  source: string;
  loading: boolean;
  fetched: boolean;
  updated_at_ms?: number | null;
  error?: string | null;
  pools: QuotaPool[];
}

export interface AcpCommandSpec {
  program: string;
  args: string[];
  env: Record<string, string>;
}

export interface ConfiguredAgentView {
  provider: string;
  display_name: string;
  is_builtin: boolean;
  command: AcpCommandSpec;
  available: boolean;
  native_cli_detected?: string | null;
  catalog: ProviderCatalog;
}

export interface AgentsOverviewResponse {
  auto_approve_permissions: boolean;
  config_path: string;
  agents: ConfiguredAgentView[];
}

export interface RegistryAgentView {
  id: string;
  provider_key: string;
  name: string;
  version?: string | null;
  description?: string | null;
  repository?: string | null;
  supported_on_platform: boolean;
  installed: boolean;
  connected: boolean;
  installed_version?: string | null;
  update_available: boolean;
}

export interface RegistryResponse {
  from_network: boolean;
  warning?: string | null;
  agents: RegistryAgentView[];
}

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  saved_tokens_estimate: number;
}

export interface DiffFileStat {
  path: string;
  additions: number;
  deletions: number;
  binary: boolean;
}

export interface ToolCallState {
  tool_call_id: string;
  title: string;
  kind?: string | null;
  status: string;
  input?: unknown;
  output?: unknown;
  /** Unix epoch ms when the server first observed the call. */
  started_at_ms?: number | null;
  /** Unix epoch ms when the call reached a terminal status. */
  finished_at_ms?: number | null;
  duration_ms?: number | null;
  /** Run text length (UTF-16 units) when the call first appeared; orders text vs. tools. */
  text_offset?: number | null;
}

export type VerdictKind =
  | "confirmed"
  | "artifact"
  | "needs-this-null"
  | "inconclusive"
  | "approve"
  | "request-changes"
  | "needs-tests"
  | "comment";

export interface ReviewFinding {
  severity: string;
  file?: string | null;
  line?: number | null;
  message: string;
}

export interface ReviewCheckResult {
  name: string;
  status: string;
  detail?: string;
}

export interface Verdict {
  verdict: VerdictKind;
  schema?: VerdictSchema | null;
  null_test?: string;
  null_result?: string;
  evidence?: string;
  reasoning?: string;
  summary?: string;
  checks_run?: ReviewCheckResult[];
  findings?: ReviewFinding[];
  risks?: string;
}

export interface Conversation {
  id: string;
  title: string;
  group_name?: string | null;
  created_at: number;
  /** Newest message time; the sidebar sorts on it. */
  last_activity_at?: number;
}

export type AttachmentKind = "image" | "document";

export interface MessageAttachment {
  id: string;
  blob_hash: string;
  filename: string;
  media_type: string;
  size_bytes: number;
  kind: AttachmentKind;
}

export interface AttachmentStats {
  blob_count: number;
  total_bytes: number;
}

export interface AttachmentGcReport {
  scanned: number;
  deleted_blobs: number;
  deleted_tmp: number;
  kept_referenced: number;
  kept_recent: number;
  reclaimed_bytes: number;
  pruned_dirs: number;
}

export interface Message {
  id: number;
  conversation_id: string;
  kind: string;
  role: string | null;
  content: string;
  refs: number[];
  verdict?: Verdict | null;
  diff_blob?: string | null;
  usage?: TokenUsage | null;
  meta?: Record<string, unknown>;
  parent_run_id?: string | null;
  delegated_by_message_id?: number | null;
  delegation_depth?: number;
  created_at: number;
}

/** A tool call that outlasted the provider prompt-cache lifetime. */
export interface ColdResume {
  tool_call_id: string;
  title: string;
  duration_ms: number;
  est_prefill_tokens: number;
}

export interface ActiveRunView {
  run_id: string;
  conversation_id: string;
  invocation_id: number;
  role: string;
  provider: string;
  model?: string | null;
  thinking_level?: string | null;
  agent_mode?: string | null;
  session_mode: SessionMode;
  worktree: string;
  runner_node?: string | null;
  status: string;
  text: string;
  thinking: string;
  tool_calls: ToolCallState[];
  usage: TokenUsage | null;
  parent_run_id?: string | null;
  delegated_by_message_id?: number | null;
  delegated_by_role?: string | null;
  delegation_depth?: number;
  chain_id?: string | null;
  cold_reviewer_enforced?: boolean;
  binding_id?: string | null;
  tier?: ModelTier | null;
  family?: string | null;
  selection_reason?: string | null;
  routing_warnings?: string[];
  cold_resumes?: ColdResume[];
  qa_interactions?: QaInteractionRecord[];
  /** Unix epoch ms of the most recent usage event in this turn. */
  last_usage_at_ms?: number | null;
  /** Provider prompt-cache lifetime in ms (0/absent = unknown). */
  cache_ttl_ms?: number;
  started_at: number;
  lease_mode?: "read-only" | "scoped" | "exclusive" | string | null;
  write_paths?: string[];
  waiting_on_runs?: string[];
  ephemeral_session?: boolean;
}

export interface PermissionOption {
  option_id: string;
  name: string;
  kind: string;
}

export interface PendingPermissionView {
  request_id: string;
  run_id: string;
  conversation_id: string;
  role: string;
  tool_call: Record<string, unknown> | null;
  options: PermissionOption[];
}

export interface DiffSummaryItem {
  id: number;
  conversation_id: string;
  role: string | null;
  created_at: number;
  diff_blob: string;
  worktree: string | null;
  base_commit: string | null;
  files: DiffFileStat[];
  additions: number;
  deletions: number;
  committed_sha?: string | null;
  promoted_commit?: string | null;
  verdict_summary?: VerdictKind | null;
}

export interface SearchHit {
  message: Message;
  snippet: string | null;
}

export interface LedgerCounts {
  total: number;
  records: number;
  citations: number;
  knowledge: number;
  verdicts: number;
  diffs: number;
}

export interface LedgerResponse {
  hits: SearchHit[];
  counts: LedgerCounts;
}

export type FileKind =
  | "markdown"
  | "csv"
  | "tsv"
  | "json"
  | "jsonl"
  | "image"
  | "code"
  | "text"
  | "binary";

export interface FileEntry {
  path: string;
  name: string;
  is_dir: boolean;
  size: number;
  modified_at: number;
  kind: FileKind | null;
}

export interface FileListResponse {
  root_label: string;
  dir: string;
  entries: FileEntry[];
  truncated: boolean;
}

export interface FileContentResponse {
  path: string;
  kind: FileKind;
  language: string | null;
  mime_type: string;
  is_image: boolean;
  is_binary: boolean;
  content: string | null;
  line_count: number;
  total_bytes: number;
  truncated: boolean;
  etag?: string | null;
  modified_at?: number;
  editable?: boolean;
}

export interface FileSaveResponse {
  path: string;
  etag: string;
  modified_at: number;
  total_bytes: number;
  line_count: number;
  kind: FileKind;
  language: string | null;
}

export interface FileConflictError {
  error: string;
  current_etag?: string | null;
}

export interface GitFileStatusResponse {
  is_git: boolean;
  files: Record<string, string>;
}

export type PathPolicyStatus = "allowed" | "outside-allowed" | "ignored";

export interface WorktreeFileStatus {
  path: string;
  status: string;
  additions: number;
  deletions: number;
  binary: boolean;
  policy: PathPolicyStatus;
}

export interface RepoStatusInfo {
  is_git: boolean;
  branch: string | null;
  head: string | null;
  head_short: string | null;
  is_detached: boolean;
  is_clean: boolean;
  dirty_files: number;
  has_origin?: boolean;
  has_main_branch?: boolean;
  origin_main_ahead?: number | null;
  origin_main_behind?: number | null;
}

export interface PushResult {
  remote: string;
  branch: string;
  commit_sha: string;
  commit_short: string;
  up_to_date: boolean;
  summary: string;
}

export interface CommitSummary {
  sha: string;
  short_sha: string;
  subject: string;
  author: string;
  timestamp: number;
}

export interface WorktreeStatusResponse {
  slug: string;
  path: string;
  is_git: boolean;
  branch: string | null;
  head: string | null;
  head_short: string | null;
  is_detached: boolean;
  dirty_files: number;
  files: WorktreeFileStatus[];
  unified_diff: string;
  unified_diff_truncated?: boolean;
  unified_diff_total_bytes?: number;
  total_additions: number;
  total_deletions: number;
  ahead_of_repo_head: number;
  behind_repo_head: number;
  can_fast_forward: boolean;
  ahead_commits: CommitSummary[];
  committed_diff: string;
  committed_diff_truncated?: boolean;
  committed_diff_total_bytes?: number;
  committed_files?: DiffFileStat[];
  repo_status: RepoStatusInfo;
  diff_message_ids: number[];
  verdicts: Message[];
  has_confirmed_verdict: boolean;
}

export interface CommitResult {
  worktree: string;
  branch: string;
  commit_sha: string;
  commit_short: string;
  files: string[];
}

export interface GeneratedCommitMessageResponse {
  message: string;
  source: "ai" | "fallback";
  model?: string | null;
}

export interface PromoteResult {
  mode: "branch" | "head";
  worktree: string;
  target_branch: string;
  commit_sha: string;
  commit_short: string;
  files: string[];
  synced_to_head?: boolean;
  worktree_removed?: boolean;
  sync_warning?: string | null;
}

export type SyncStrategy = "rebase" | "merge";

export interface SyncResult {
  worktree: string;
  strategy: SyncStrategy;
  repo_branch: string | null;
  old_head: string;
  new_head: string;
  new_head_short: string;
  ahead_of_repo_head: number;
  behind_repo_head: number;
  stashed_dirty: boolean;
}

export interface MessageDiffResponse {
  message_id: number;
  role: string | null;
  created_at: number;
  diff_blob: string;
  worktree: string | null;
  base_commit: string | null;
  files: DiffFileStat[];
  additions: number;
  deletions: number;
  unified_diff: string;
  truncated?: boolean;
  total_bytes?: number;
  omitted_files?: number;
  ignored_paths?: string[];
}

export interface WorktreeFileDiffResponse {
  path: string;
  unified_diff: string;
  truncated: boolean;
  total_bytes: number;
}

export interface WorktreeInfo {
  slug: string;
  path: string;
  branch: string | null;
  head: string | null;
  dirty_files: number;
  ahead_of_repo_head?: number;
  behind_repo_head?: number;
  is_detached?: boolean;
}

export interface AcpAvailability {
  agy: boolean;
  claude_code: boolean;
  codex: boolean;
}

export function formatProvider(p: AcpProvider): string {
  if (typeof p === "string") return p;
  if ("custom" in p && typeof p.custom === "string") return p.custom;
  const entries = Object.entries(p);
  if (entries.length === 0) return "custom";
  return entries[0][1] || entries[0][0];
}

export function toAcpProviderValue(key: string): AcpProvider {
  if (key === "agy" || key === "claude-code" || key === "codex") {
    return key;
  }
  return { custom: key };
}

// M3: Python COW Kernel
export interface BindingInfo {
  name: string;
  kind: string;
  summary: string;
  size_hint?: string | null;
}

export interface ExecResult {
  stdout: string;
  stderr: string;
  value?: string | null;
  error?: string | null;
  duration_ms: number;
  bindings: BindingInfo[];
  fork_terminated: boolean;
}

export interface ForkInfo {
  fork_id: string;
  pid: number;
  label?: string | null;
  created_at: number;
  exec_count: number;
  bindings: BindingInfo[];
}

export interface KernelCellEntry {
  id: string;
  target: string;
  fork_id?: string | null;
  code: string;
  stdout: string;
  stderr: string;
  value?: string | null;
  error?: string | null;
  duration_ms: number;
  fork_terminated: boolean;
  created_at: number;
  message_id?: number | null;
}

export interface KernelStatusResponse {
  enabled: boolean;
  status: string;
  pid?: number | null;
  python_bin: string;
  python_version?: string | null;
  cwd: string;
  cwd_label: string;
  timeout_secs: number;
  started_at?: number | null;
  last_error?: string | null;
  runner_node?: string;
  main_bindings: BindingInfo[];
  forks: ForkInfo[];
  cells: KernelCellEntry[];
}

export interface KernelExecResponse {
  cell: KernelCellEntry;
  result: ExecResult;
  status: KernelStatusResponse;
}

export interface PromoteFailure {
  name: string;
  error: string;
}

export interface PromoteBindingsResult {
  fork_id: string;
  promoted: string[];
  failed: PromoteFailure[];
  main_bindings: BindingInfo[];
  fork_bindings: BindingInfo[];
}

export interface BindingDetail {
  found: boolean;
  name: string;
  kind: string;
  module?: string | null;
  summary: string;
  repr: string;
  size_hint?: string | null;
  length?: number | null;
  shape?: number[] | null;
  dtype?: string | null;
  doc?: string | null;
  attributes: string[];
}

// M3: Sealed Artifacts CAS
export type LinkMode = "symlink" | "hardlink";

export interface ArtifactFileEntry {
  rel_path: string;
  sha256: string;
  bytes: number;
}

export interface ArtifactManifest {
  name: string;
  sha256_root: string;
  git_commit?: string | null;
  source_message_id?: number | null;
  command?: string | null;
  total_bytes: number;
  files: ArtifactFileEntry[];
  created_at: number;
}

export interface ArtifactSummary {
  name: string;
  sha256_root: string;
  git_commit?: string | null;
  source_message_id?: number | null;
  command?: string | null;
  total_bytes: number;
  file_count: number;
  present_objects: number;
  created_at: number;
  refs: string[];
}

export interface ArtifactsOverviewResponse {
  cas_dir: string;
  remote?: string | null;
  object_count: number;
  object_bytes: number;
  artifacts: ArtifactSummary[];
}

export interface VerifyReport {
  ok: boolean;
  name: string;
  sha256_root: string;
  checked_files: number;
  total_bytes: number;
  missing: string[];
  modified: string[];
  extra: string[];
  root_hash_mismatch: boolean;
  verified_at: number;
}

export interface LinkResult {
  name: string;
  sha256_root: string;
  dest: string;
  mode: LinkMode;
  file_count: number;
  total_bytes: number;
}

export interface TransferReport {
  direction: string;
  name: string;
  sha256_root: string;
  remote: string;
  transferred_objects: number;
  skipped_objects: number;
  transferred_bytes: number;
  total_files: number;
}

export interface GcReport {
  removed_objects: number;
  reclaimed_bytes: number;
  remaining_objects: number;
}

// M3: Scheduled Hot Backups
export interface BackupSnapshot {
  filename: string;
  path: string;
  bytes: number;
  sha256: string;
  created_at: number;
}

export interface BackupRunResult {
  snapshot: BackupSnapshot;
  pruned: string[];
  remote_pushed: boolean;
  remote_uri?: string | null;
  remote_error?: string | null;
}

export interface BackupStatusView {
  enabled: boolean;
  target_dir: string;
  interval_hours: number;
  keep_snapshots: number;
  remote?: string | null;
  running: boolean;
  last_run_at?: number | null;
  next_run_at?: number | null;
  last_error?: string | null;
  last_result?: BackupRunResult | null;
}

export interface BackupsOverviewResponse {
  status: BackupStatusView;
  snapshots: BackupSnapshot[];
}

export interface BackupVerifyReport {
  ok: boolean;
  filename: string;
  bytes: number;
  uncompressed_bytes: number;
  sha256: string;
  integrity_check: string;
  conversation_count: number;
  message_count: number;
  error?: string | null;
}

// M4: Token Optimization Pipeline, Metrics & External Plugin
export interface StageMetric {
  name: string;
  chars_before: number;
  chars_after: number;
  chars_saved: number;
  duration_ms: number;
  external: boolean;
  error?: string | null;
  notes?: string | null;
}

export interface OptimizationReport {
  chars_before: number;
  chars_after: number;
  estimated_tokens_before: number;
  estimated_tokens_after: number;
  saved_tokens_estimate: number;
  history_turns_before: number;
  history_turns_after: number;
  cache_prefix_hash?: string | null;
  cache_prefix_reused: boolean;
  stages_applied: string[];
  stage_metrics: StageMetric[];
  external_plugin_used: boolean;
  external_plugin_fallback: boolean;
}

export interface TokenPricing {
  input_per_million_usd: number;
  output_per_million_usd: number;
  cached_per_million_usd: number;
}

export interface OptimizerConfig {
  max_thread_turns: number;
  thread_step: number;
  max_tool_output_chars: number;
  max_packet_chars: number;
  enable_ref_dedup: boolean;
  enable_session_ref_dedup: boolean;
  enable_diff_compaction: boolean;
  enable_tool_compaction: boolean;
  diff_context_lines: number;
  external_plugin_cmd?: string[] | null;
  external_plugin_timeout_ms: number;
  external_plugin_fail_open: boolean;
  external_plugin_env: Record<string, string>;
  daily_token_budget?: number | null;
  budget_warn_pct: number;
  pricing: Record<string, TokenPricing>;
}

export interface OptimizerConfigView {
  config: OptimizerConfig;
  config_path: string;
  plugin_configured: boolean;
  plugin_program_available: boolean;
}

export interface ExternalPluginInfo {
  name?: string | null;
  version?: string | null;
  protocol_version?: string | null;
  description?: string | null;
  capabilities: string[];
  legacy: boolean;
}

export interface ExternalPluginProbeResponse {
  ok: boolean;
  cmd: string[];
  info?: ExternalPluginInfo | null;
  error?: string | null;
  latency_ms: number;
}

export interface TurnSample {
  role: string;
  content: string;
}

export interface ContextPacket {
  system_prompt: string;
  user_prompt: string;
  referenced_ids: number[];
  estimated_input_chars: number;
  history_turns: TurnSample[];
  include_system: boolean;
}

export interface OptimizerTestResult {
  report: OptimizationReport;
  packet_before: ContextPacket;
  packet_after: ContextPacket;
  rendered_prompt_after: string;
}

export interface TokenLedgerEntry {
  id: number;
  message_id?: number | null;
  conversation_id: string;
  role: string;
  provider: string;
  model?: string | null;
  runner_node: string;
  session_mode: string;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  chars_before: number;
  chars_after: number;
  saved_tokens_estimate: number;
  history_turns_before: number;
  history_turns_after: number;
  cache_prefix_hash?: string | null;
  cache_prefix_reused: boolean;
  stages: StageMetric[];
  external_plugin_used: boolean;
  external_plugin_fallback: boolean;
  cost_equivalent_usd: number;
  saved_cost_equivalent_usd: number;
  parent_run_id?: string | null;
  delegated_by_message_id?: number | null;
  delegation_depth?: number;
  chain_id?: string | null;
  /** Instruction packs active for the role, as `name@rev7` labels. */
  packs?: string[];
  created_at: number;
}

export interface TokenMetricsTotals {
  runs: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  saved_tokens_estimate: number;
  chars_before: number;
  chars_after: number;
  compaction_ratio_pct: number;
  cache_hit_rate_pct: number;
  cache_prefix_stability_pct: number;
  cost_equivalent_usd: number;
  saved_cost_equivalent_usd: number;
  external_plugin_runs: number;
  external_plugin_fallbacks: number;
  today_tokens: number;
  daily_token_budget?: number | null;
  budget_used_pct?: number | null;
  budget_status: string;
}

export interface RoleTokenStats {
  role: string;
  provider: string;
  runs: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  saved_tokens_estimate: number;
  cost_equivalent_usd: number;
  saved_cost_equivalent_usd: number;
}

export interface DailyTokenStats {
  date: string;
  runs: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  saved_tokens_estimate: number;
  cost_equivalent_usd: number;
  saved_cost_equivalent_usd: number;
}

export interface StageTokenStats {
  name: string;
  runs: number;
  chars_saved: number;
  tokens_saved: number;
  avg_duration_ms: number;
  error_count: number;
  external: boolean;
}

export interface SessionHygieneSummary {
  cold_cache_rotations: number;
  context_ceiling_rotations: number;
  estimated_uncached_prefill_avoided: number;
  circuit_breaker_hits: number;
  thinking_step_downs: number;
}

export interface SessionWarmthInfo {
  role: string;
  binding_id?: string | null;
  provider: string;
  cache_status: "warm" | "cold" | "unknown";
  cache_expires_at_ms?: number | null;
  last_input_tokens: number;
  turn_count: number;
  will_auto_rotate: boolean;
  current_thinking_level?: string | null;
}

export interface BindingTokenStats {
  role: string;
  binding_id: string;
  tier?: string | null;
  provider: string;
  model?: string | null;
  runs: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  saved_tokens_estimate: number;
  cost_equivalent_usd: number;
  saved_cost_equivalent_usd: number;
  cold_resume_count?: number;
  cold_resume_est_prefill_tokens?: number;
}

/** Per-role usage split by active instruction packs (`packs` empty = none). */
export interface PackTokenStats {
  role: string;
  packs: string;
  runs: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  cost_equivalent_usd: number;
}

export interface TokenMetricsDashboard {
  days: number;
  conversation_id?: string | null;
  totals: TokenMetricsTotals;
  by_role: RoleTokenStats[];
  by_binding?: BindingTokenStats[];
  by_pack?: PackTokenStats[];
  by_day: DailyTokenStats[];
  by_stage: StageTokenStats[];
  recent_runs: TokenLedgerEntry[];
  hygiene?: SessionHygieneSummary;
  entry_point_hints_shown?: number;
  entry_point_hit_rate?: number;
  avg_pre_edit_tool_calls?: number;
}

export interface RepoAnalysisStatus {
  enabled: boolean;
  interval_mins: number;
  running: boolean;
  last_run_at: number | null;
  last_checked_at: number | null;
  next_run_at: number | null;
  last_error: string | null;
  snapshot: {
    head_sha: string;
    generated_at: number;
    indexed_files: number;
    indexed_symbols: number;
    git_commits: number;
    threads_mined: number;
    build_ms: number;
    repo_orientation: string;
    instruction_files: Record<string, boolean>;
  } | null;
  usage_profile: {
    turns_analyzed: number;
    unused_read_pct: number;
    unique_reads: number;
    chunk_hunted_files: [path: string, rangedReads: number][];
  } | null;
  calibrated_weights: Record<string, number> | null;
  backtest_summary: {
    evaluated_tasks: number;
    hit_at_1: number;
    hit_at_3: number;
    hit_at_5: number;
  } | null;
  entry_points: {
    turns_with_hints: number;
    abstained_turns: number;
    live_hit_at_5_pct: number | null;
    mean_precision_at_5: number | null;
    avg_pre_edit_calls_with_hints: number | null;
    legacy_unobserved_turns?: number;
    cohorts?: EntryPointCohortRow[];
  };
  avg_pre_edit_calls_baseline: number | null;
}

/** One experiment cohort of entry-point observations (all assigned turns). */
export interface EntryPointCohortRow {
  experiment_id: string;
  arm: string;
  exposure: string;
  role_class: string;
  cold: boolean | null;
  candidate_mode: string | null;
  turns: number;
  target_known_turns: number;
  target_unknown_turns: number;
  scored_turns: number;
  mean_recall_at_5: number | null;
  mean_precision_at_5: number | null;
  avg_context_lookup_calls: number | null;
  avg_navigation_calls: number | null;
  avg_total_calls: number | null;
  edit_turns: number;
  avg_calls_before_edit: number | null;
  avg_acquisition_ms: number | null;
  cost_known_turns: number;
  avg_input_tokens: number | null;
  avg_cost_usd: number | null;
  conversations?: number;
  p50_acquisition_ms?: number | null;
  p95_acquisition_ms?: number | null;
}

export type PromotionVerdict = "promote" | "hold" | "block";

export interface ConfidenceInterval {
  mean: number;
  lower: number | null;
  upper: number | null;
  n_clusters: number;
}

export interface ArmMetricsSummary {
  arm: string;
  turns: number;
  conversations: number;
  p50_acquisition_ms: number | null;
  p95_acquisition_ms: number | null;
  navigation_calls_ci: ConfidenceInterval | null;
  input_tokens_ci: ConfidenceInterval | null;
  cost_usd_ci: ConfidenceInterval | null;
  recall_at_5_ci: ConfidenceInterval | null;
  verified_outcomes: number;
  unknown_outcomes: number;
  cost_per_verified_outcome_usd: number | null;
  first_check_pass_rate: number | null;
  avg_rework_turns: number | null;
}

export interface PromotionGoalsStatus {
  nav_calls_goal_met: boolean | null;
  tokens_goal_met: boolean | null;
  cost_goal_met: boolean | null;
}

export interface CohortPromotionComparison {
  experiment_id: string;
  role_class: string;
  cold: boolean | null;
  candidate_mode: string | null;
  verdict: PromotionVerdict;
  reasons: string[];
  active: ArmMetricsSummary;
  control: ArmMetricsSummary;
  nav_call_reduction_pct: number | null;
  token_reduction_pct: number | null;
  cost_per_verified_reduction_pct: number | null;
  goals: PromotionGoalsStatus;
}

export interface ReviewSafetySummary {
  isolation_failures: number;
  lost_critical_defects: number;
  confirmed_defect_recall: number | null;
  control_defect_recall: number | null;
  clean_control_false_positives: number;
  control_false_positives: number;
  joint_misses: number;
  control_joint_misses: number;
}

export interface PromotionThresholds {
  min_conversations_per_arm: number;
  target_nav_call_reduction_pct: number;
  target_token_reduction_pct: number;
  target_cost_reduction_pct: number;
}

export interface PromotionReport {
  overall_verdict: PromotionVerdict;
  comparisons: CohortPromotionComparison[];
  safety: ReviewSafetySummary;
  thresholds: PromotionThresholds;
}

/** Ranked deterministic offload opportunity aggregated from completed results. */
export interface OffloadOpportunityRow {
  sequence: string;
  role_class: string;
  session_kind: string;
  occurrences: number;
  results: number;
  avg_calls_in_pattern: number;
  estimated_avoidable_calls: number;
  cost_known_results: number;
  cost_coverage: number;
  avg_input_tokens: number | null;
  avg_cost_usd: number | null;
  first_seen: number;
  last_seen: number;
  candidate_replacement: string;
}

export interface OffloadOpportunitiesResponse {
  enabled: boolean;
  watermark: number | null;
  opportunities: OffloadOpportunityRow[];
}

// M4: Multi-Machine RunnerNode
export type RunnerTransport =
  | { kind: "tcp"; address: string }
  | {
      kind: "ssh";
      destination: string;
      port?: number | null;
      project_path: string;
      binary?: string | null;
    }
  | { kind: "stdio"; program: string; args: string[] };

export interface RunnerHardwareInfo {
  hostname: string;
  os: string;
  arch: string;
  cpu_cores: number;
  gpus: string[];
}

export interface RunnerNodeStatus {
  id: string;
  name: string;
  online: boolean;
  is_local: boolean;
  latency_ms?: number | null;
  project_root?: string | null;
  hardware?: RunnerHardwareInfo | null;
  acp?: AcpAvailability | null;
  worktree_count: number;
  kernel_running: boolean;
  kernel_forks: number;
  active_runs: number;
  error?: string | null;
  checked_at: number;
}

export interface RunnerNodeView {
  id: string;
  name: string;
  is_local: boolean;
  enabled: boolean;
  transport?: RunnerTransport | null;
  auth_token_env?: string | null;
  has_auth_token: boolean;
  tags: string[];
  timeout_secs: number;
  status?: RunnerNodeStatus | null;
}

// M5: Interactive Agent Q&A, Embedded MCP Bridge & Role Delegation
export interface QuestionOption {
  id: string;
  label: string;
  description?: string | null;
  recommended: boolean;
}

export interface QuestionPrompt {
  id: string;
  question: string;
  context?: string | null;
  options: QuestionOption[];
  multi_select: boolean;
  allow_other: boolean;
  other_placeholder?: string | null;
}

export type QuestionResponse =
  | {
      status: "answered";
      selected_ids: string[];
      selected_labels: string[];
      other_text?: string | null;
    }
  | {
      status: "cancelled";
    };

export interface QaInteractionRecord {
  request_id: string;
  source: string;
  prompt: QuestionPrompt;
  response: QuestionResponse;
  answered_at: number;
}

export interface PendingQuestionView {
  request_id: string;
  run_id: string;
  conversation_id: string;
  role: string;
  source: string;
  prompt: QuestionPrompt;
  created_at: number;
}

/**
 * A turn-end `args0-question` block still awaiting an answer: unanswered prompts on a result
 * message posted since its thread's latest human invocation.
 */
export interface TurnEndQuestionView {
  conversation_id: string;
  message_id: number;
  role: string | null;
  question_ids: string[];
  created_at: number;
}

export type DelegationPolicy = "approval-gated" | "auto";
export type McpTransport = "stdio" | "http";

export interface DelegationConfig {
  policy: DelegationPolicy;
  max_depth: number;
  max_chain_runs: number;
  max_chain_tokens?: number | null;
  detect_cycles: boolean;
  allow_peer_delegation?: boolean;
}

export interface McpBridgeConfig {
  enabled: boolean;
  transport: McpTransport;
}

export interface DelegationProposal {
  target_role: string;
  instruction: string;
  refs: number[];
  mode?: SessionMode | null;
  runner_node?: string | null;
  tier?: ModelTier | null;
  binding_id?: string | null;
  await_result: boolean;
  reason?: string | null;
}

export interface DelegationProposalPatch {
  target_role?: string;
  instruction?: string;
  refs?: number[];
  mode?: SessionMode;
  runner_node?: string;
  tier?: ModelTier;
  binding_id?: string;
  await_result?: boolean;
  reason?: string;
  write_paths?: string[];
  read_only?: boolean;
}

export interface PendingDelegationView {
  request_id: string;
  conversation_id: string;
  source: string;
  parent_run_id?: string | null;
  delegated_by_message_id?: number | null;
  from_role: string;
  proposal: DelegationProposal;
  effective_mode: SessionMode;
  cold_reviewer_enforced: boolean;
  delegation_depth: number;
  chain_id: string;
  created_at: number;
}

/** A user message waiting in a thread's FIFO queue until no active turn blocks its path. */
export interface QueuedMessageView {
  id: string;
  conversation_id: string;
  content: string;
  explicit_roles?: string[];
  mode?: SessionMode | null;
  runner_node?: string | null;
  attachments?: MessageAttachment[];
  queued_at: number;
  /** May be delivered into a running turn of its role at that turn's next args0 tool call. */
  deliver_mid_turn: boolean;
}

// ---------------------------------------------------------------------------
// M7: Deterministic verification checks ([[checks]]) & inline review comments
// ---------------------------------------------------------------------------

export interface CheckSpec {
  name: string;
  cmd: string;
  description?: string | null;
  required?: boolean;
  timeout_secs?: number | null;
  cwd?: string | null;
  env?: Record<string, string>;
}

export type CheckRunStatus =
  | "queued"
  | "running"
  | "passed"
  | "failed"
  | "timed-out"
  | "cancelled"
  | "error";

export type CheckState =
  | "never-run"
  | "queued"
  | "running"
  | "passed"
  | "failed"
  | "stale";

export interface CheckRun {
  id: string;
  worktree: string;
  name: string;
  cmd: string;
  required: boolean;
  tree_sha?: string | null;
  status: CheckRunStatus;
  exit_code?: number | null;
  created_at: number;
  started_at?: number | null;
  finished_at?: number | null;
  duration_ms?: number | null;
  output: string;
  output_truncated: boolean;
  triggered_by: string;
  spec_fingerprint?: string | null;
  error?: string | null;
  source_run_id?: string | null;
}

export type CheckStaleReason = "tree-changed" | "tree-unknown" | "definition-changed";

export interface CheckView {
  spec: CheckSpec;
  state: CheckState;
  latest?: CheckRun | null;
  stale: boolean;
  stale_reason?: CheckStaleReason | null;
}

/** Pre-merge verification state as seen by the Review Console. */
export type ChecksReadiness =
  | { kind: "loading" }
  | { kind: "unavailable"; error: string }
  | { kind: "none" }
  | { kind: "summary"; summary: ChecksSummary };

export interface ChecksSummary {
  total: number;
  required: number;
  passed: number;
  failed: number;
  stale: number;
  running: number;
  never_run: number;
  ready: boolean;
  blocking: string[];
}

export interface WorktreeChecksView {
  worktree: string;
  tree_sha?: string | null;
  checks: CheckView[];
  summary: ChecksSummary;
}

export interface CheckLogEvent {
  type: "check_log";
  run_id: string;
  worktree: string;
  name: string;
  lines: string[];
}

/** A `job_run` job still waiting for the user's approval (no run exists yet). */
export interface PendingJobView {
  run_id: string;
  name: string;
  cmd: string;
  status: "awaiting_approval";
  created_at: number;
  triggered_by?: string;
  source_run_id?: string | null;
  conversation_id?: string;
}

/** `GET /api/worktrees/{slug}/background`: a worktree's background work. */
export interface BackgroundView {
  worktree: string;
  pending: PendingJobView[];
  /** Every queued/running check or job (output omitted). */
  active: CheckRun[];
  /** Most recent finished jobs, newest first (output omitted). */
  recent_jobs: CheckRun[];
}

export interface CheckUpdatedEvent {
  type: "check_updated";
  run: CheckRun;
}

// ---------------------------------------------------------------------------
// M8: Managed app preview services ([[services]])
// ---------------------------------------------------------------------------

export interface ServiceSpec {
  name: string;
  cmd: string;
  description?: string | null;
  cwd?: string | null;
  env?: Record<string, string>;
  health_path?: string | null;
  ready_timeout_secs?: number | null;
  auto_start?: boolean;
}

export type ServiceStatus = "starting" | "ready" | "failed" | "stopped";

export interface ServiceInstanceView {
  project_id: string;
  worktree: string;
  name: string;
  instance_id: string;
  status: ServiceStatus;
  cmd: string;
  pid?: number | null;
  local_port?: number | null;
  /** Origin of the isolated preview listener (null when previews are disabled). */
  preview_origin?: string | null;
  preview_path: string;
  /** Server-built preview URL; the only URL the UI may open. */
  preview_url?: string | null;
  health: string;
  started_at: number;
  ready_at?: number | null;
  stopped_at?: number | null;
  exit_code?: number | null;
  error?: string | null;
  triggered_by: string;
}

export interface ServiceView {
  spec: ServiceSpec;
  instance?: ServiceInstanceView | null;
}

export interface WorktreeServicesView {
  project_id: string;
  worktree: string;
  preview_enabled: boolean;
  preview_origin?: string | null;
  services: ServiceView[];
}

export interface ServicesConfig {
  project_id: string;
  preview_enabled: boolean;
  preview_origin?: string | null;
  services: ServiceSpec[];
  active: ServiceInstanceView[];
}

export interface ServiceLogChunk {
  project_id: string;
  worktree: string;
  name: string;
  instance_id?: string | null;
  first_seq: number;
  next_seq: number;
  truncated: boolean;
  lines: string[];
}

export interface ServiceUpdatedEvent {
  type: "service_updated";
  project_id: string;
  instance: ServiceInstanceView;
}

export interface ServiceLogEvent {
  type: "service_log";
  project_id: string;
  worktree: string;
  name: string;
  instance_id: string;
  next_seq: number;
  lines: string[];
}

export type DiffLineSide = "old" | "new";

export interface ReviewComment {
  id: string;
  path: string;
  line: number;
  side: DiffLineSide;
  /** Diff line text (without +/- marker) the comment anchors to. */
  line_text: string;
  body: string;
  created_at: number;
}

export interface ScratchpadItem {
  id: string;
  text: string;
  done: boolean;
  created_at: number;
  updated_at: number;
}

export interface ConfigReloadReport {
  project: string;
  config_path: string;
  changed_sections: string[];
  sessions_reset: boolean;
}
