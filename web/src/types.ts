export type SessionMode = "fresh" | "continue";

export type AcpProvider = string | Record<string, string>;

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
  kernel_access: boolean;
  want_verdict: boolean;
  can_record?: boolean;
  can_search_records?: boolean;
  can_delegate?: boolean;
  auto_approve_permissions?: boolean | null;
  standing_discipline: string;
}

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
}

export type VerdictKind =
  | "confirmed"
  | "artifact"
  | "needs-this-null"
  | "inconclusive";

export interface Verdict {
  verdict: VerdictKind;
  null_test: string;
  null_result: string;
  evidence: string;
  reasoning: string;
}

export interface Conversation {
  id: string;
  title: string;
  created_at: number;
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
  created_at: number;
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
  status: string;
  text: string;
  thinking: string;
  tool_calls: ToolCallState[];
  usage: TokenUsage | null;
  started_at: number;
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
  total_additions: number;
  total_deletions: number;
  ahead_of_repo_head: number;
  committed_diff: string;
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

export interface PromoteResult {
  mode: "branch" | "head";
  worktree: string;
  target_branch: string;
  commit_sha: string;
  commit_short: string;
  files: string[];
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
}

export interface WorktreeInfo {
  slug: string;
  path: string;
  branch: string | null;
  head: string | null;
  dirty_files: number;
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
