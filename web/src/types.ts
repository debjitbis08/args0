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

export interface Message {
  id: number;
  conversation_id: string;
  kind: string;
  role: string | null;
  content: string;
  refs: number[];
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
