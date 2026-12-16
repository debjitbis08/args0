# args0 — Cache-TTL-Aware Session Lifecycle & Token Hygiene

**Status:** Draft Specification (Design Only — Not Yet Implemented)  
**Scope:** `args0-core`, `args0-store`, `args0-acp`, `args0-server`, `web`

---

## 1. Motivation & Problem Statement

`args0` already eliminates a large share of baseline prompt bloat through curated `#ID` packets (`crates/args0-core/src/packet.rs`) and its built-in optimizer pipeline (`crates/args0-core/src/optimizer.rs`): `RefDeduplicator`, `DiffOnlyCompactor`, `ToolOutputCompactor`, and `SteppedWindowCompactor`.

However, seven structural token multipliers remain outside the packet compactor—mostly in **session lifecycle, reasoning budgets, tool-call round trips, and queue/check plumbing**:

1. **Cold-cache re-prefill after provider cache TTL expiry:** `LiveSessionEntry` (`crates/args0-server/src/state.rs`) does not track `last_turn_finished_at_ms` or `last_input_tokens`. When a `Continue` session sits idle past the provider's prompt-cache TTL (~5 min on Claude/Codex, ~4–5 min on Gemini implicit cache), sending a small follow-up forces a **full uncached re-prefill** of the entire stale transcript (often 5–10× more expensive than a cached turn). Worse, `acquire_or_spawn_session` (`crates/args0-server/src/dispatch.rs`) also attempts `load_session_with_mcp` on old `SavedAgentSession` rows after restarts, replaying unbounded cold transcripts.
2. **Unbounded live-session context growth:** `SteppedWindowCompactor` only bounds `history_turns` when spawning a *new* session (`include_system == true`). Across multi-turn `Continue` sessions, the ACP harness's internal transcript grows monotonically with old file reads and tool stdout, inflating every turn's prefix even when cached.
3. **Static `thinking_level` burning uncached output tokens:** Reasoning tokens are billed as output tokens (~5× input price) and are never cached. Mechanical follow-ups (Gate 0 check-fix retries, lint/format passes, small doc edits) do not need the same `thinking_level` as initial planning or critical reviews.
4. **Runaway single-turn loops & accidental lockfile/artifact reads:** `OptimizerConfig::daily_token_budget` is warning-only, and `DelegationConfig::max_chain_tokens` only guards multi-hop chains. A single stuck turn can burn 200k+ tokens looping on failing tests or reading `Cargo.lock`, `pnpm-lock.yaml`, `target/`, or `web/dist/`.
5. **Cold `@Reviewer` multi-turn tool-call overhead:** Cold reviewers start with zero prompt cache and frequently spend 5–10 tool turns running `git status`, `git diff`, and reading files before reviewing a small patch—re-sending the growing context on every tool round trip.
6. **MCP tool schema bloat & lost `sent_ref_hashes` on `session/load`:** Every registered MCP tool's JSON schema is injected on every turn, `build_mcp_workbench_instruction` (`crates/args0-core/src/packet.rs`) repeats prose descriptions alongside those schemas, and `load_session_with_mcp` resets `sent_ref_hashes` to an empty `HashMap`, forcing `RefDeduplicator` to resend unchanged `#ID` blocks in full.
7. **Uncoalesced queued messages, verbose failing check logs, and redundant trivial reviews:** Rapid sequential user messages trigger N separate prefill passes; Gate 0 / check retries feed raw multi-kilobyte build logs instead of distilled error diagnostics; and trivial docs/comment-only diffs still incur a full cold `@Reviewer` turn when checks are already green.

### Design Goal

Make `args0` **cache-TTL-aware, context-bounded, and round-trip-lean** without sacrificing correctness or cache stability:

- **Never blindly pay for a cold re-prefill** past provider cache TTL (`Warn`, `AutoRotate` to a compact handoff packet, or `BlockAutoDispatch` for automated turns).
- **Expire `WarmSessionAffinity`** (`docs/role-model-routing.md` Section 3.3 Step 2) once a session's cache TTL has elapsed so cold sessions never pin pressured quota pools.
- **Cap live-session context size** (`max_session_context_tokens`) with clean turn-boundary rotation.
- **Scale `thinking_level` dynamically** for mechanical retries, and enforce **per-turn token/tool-call circuit breakers** + **lockfile/artifact read guards**.
- **Cut round trips and boilerplate** via cold-reviewer diff pre-packing, role/turn-scoped MCP tool pruning, persisted `sent_ref_hashes`, queue coalescing, and deterministic check-log distillation.

---

## 2. Configuration & Data Model (`args0-core`, `args0-server`, `args0-store`)

### 2.1 `SessionOptimizerConfig` & `OptimizerConfig` Extensions (`crates/args0-core/src/config.rs`)

Extend `OptimizerConfig` with a nested `[optimizer.session]` block (`SessionOptimizerConfig`) plus per-turn hygiene controls:

```rust
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ColdCacheAction {
    /// Surface a cold-cache warning in UI/telemetry, but still dispatch on `Continue`.
    Warn,
    /// Automatically rotate to a fresh session seeded with a compact handoff packet
    /// when `idle > ttl` and `last_input_tokens >= cold_cache_prefill_threshold_tokens`.
    #[default]
    AutoRotate,
    /// Pause automated/background dispatches when the cache just expired above threshold;
    /// prompt the user or require explicit confirmation / fresh start.
    BlockAutoDispatch,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionOptimizerConfig {
    /// Action when a `Continue` session exceeds provider cache TTL and `last_input_tokens` threshold.
    #[serde(default)]
    pub cold_cache_action: ColdCacheAction,
    /// Minimum `last_input_tokens` before cold-cache rotation/blocking triggers (default: 30_000).
    #[serde(default = "default_cold_cache_prefill_threshold")]
    pub cold_cache_prefill_threshold_tokens: u64,
    /// Per-provider prompt-cache TTL in seconds (defaults: claude-code=300, codex=300, agy=240).
    #[serde(default = "default_provider_cache_ttl_secs")]
    pub provider_cache_ttl_secs: HashMap<String, u64>,
    /// Skip `session/load` on saved sessions older than provider cache TTL (default: true).
    #[serde(default = "default_true")]
    pub disable_session_load_past_ttl: bool,
    /// Soft ceiling on `last_input_tokens` in a live `Continue` session before rotating to a
    /// compact handoff packet at the next turn/slice boundary (default: 100_000; 0 disables).
    #[serde(default = "default_max_session_context_tokens")]
    pub max_session_context_tokens: u64,
    /// Optional hard per-turn token ceiling (input + output) enforced via streaming `AcpEvent::Usage`.
    #[serde(default)]
    pub max_turn_tokens: Option<u64>,
    /// Optional hard per-turn tool-call ceiling before canceling / requesting escalation.
    #[serde(default)]
    pub max_turn_tool_calls: Option<u32>,
    /// Dynamically step `thinking_level` down on mechanical follow-up turns (default: true).
    #[serde(default = "default_true")]
    pub dynamic_thinking_scaling: bool,
    /// Coalesce rapid queued user messages targeting the same role into one turn (default: true).
    #[serde(default = "default_true")]
    pub coalesce_queued_messages: bool,
    /// Distill failing `[[checks]]` logs to deduplicated error lines before retry injection (default: true).
    #[serde(default = "default_true")]
    pub distill_check_failures: bool,
    /// Optional opt-in line threshold below which docs/comment-only diffs with green checks
    /// skip `@Reviewer` dispatch (default: None = always review).
    #[serde(default)]
    pub skip_review_trivial_max_lines: Option<usize>,
}
```

### 2.2 Example `.args0/config.toml`

```toml
[optimizer]
max_thread_turns = 12
thread_step = 4
enable_ref_dedup = true
enable_session_ref_dedup = true
enable_diff_compaction = true
enable_tool_compaction = true

[optimizer.session]
cold_cache_action = "auto-rotate"
cold_cache_prefill_threshold_tokens = 30000
disable_session_load_past_ttl = true
max_session_context_tokens = 100000
max_turn_tokens = 250000
max_turn_tool_calls = 40
dynamic_thinking_scaling = true
coalesce_queued_messages = true
distill_check_failures = true
check_detach_after_secs = 240     # waiting check_run detaches; results arrive as a follow-up (0 = off)
long_tool_call_action = "warn"    # or "rotate": after a mid-turn tool call outlived the cache TTL, start the next turn from a compact handoff
# skip_review_trivial_max_lines = 15

[optimizer.session.provider_cache_ttl_secs]
claude-code = 300
codex = 300
agy = 240
```

### 2.3 `LiveSessionEntry` & `SavedAgentSession` Extensions

- **`LiveSessionEntry` (`crates/args0-server/src/state.rs`):**
  - Add `pub last_turn_finished_at_ms: i64`
  - Add `pub last_input_tokens: u64`
  - Add `pub last_cached_tokens: u64`
  - Add `pub turn_count: u32`
  - Updated at turn completion from `AcpEvent::Usage` (`crates/args0-acp/src/client.rs`).
- **`SavedAgentSession` (`crates/args0-store/src/db.rs`):**
  - Additive nullable columns on `agent_sessions` (idempotent `ALTER TABLE`):
    - `last_input_tokens INTEGER`
    - `sent_ref_hashes_json TEXT` (serialized `HashMap<i64, String>` so `RefDeduplicator` survives warm `session/load` reconnects)

---

## 3. Cache-TTL-Aware Dispatch, Stale `session/load` Bypass & Compact Handoff Rotation

### 3.1 Decision Flow in `acquire_or_spawn_session` (`crates/args0-server/src/dispatch.rs`)

When `effective_mode == SessionMode::Continue`:

1. **Compute session warmth:**
   - Look up `ttl_ms = provider_cache_ttl_secs.get(provider).copied().unwrap_or(300) * 1000`.
   - For an in-memory `LiveSessionEntry`, `idle_ms = now_ms - live.last_turn_finished_at_ms`.
   - `is_cache_cold = idle_ms > ttl_ms && live.last_input_tokens >= cold_cache_prefill_threshold_tokens`.
   - `exceeds_context_ceiling = max_session_context_tokens > 0 && live.last_input_tokens >= max_session_context_tokens`.
2. **Enforce `ColdCacheAction` / Context Ceiling:**
   - If `is_cache_cold` and `cold_cache_action == BlockAutoDispatch` and turn is automated (delegation retry / workflow auto-step / queued background turn): abort dispatch cleanly, emit a `cache_expired_blocked` thread notice with `last_input_tokens`, and let the user choose **"Start fresh with `#ID`"** or **"Continue anyway"**.
   - If `(is_cache_cold && cold_cache_action == AutoRotate)` OR `exceeds_context_ceiling`:
     - Close and shut down the stale/oversized `LiveSessionEntry` gracefully.
     - Spawn a **fresh** ACP session seeded with a **Compact Handoff Packet** (Section 3.3) instead of replaying the full `history_turns` window.
     - Record `rotation_reason` (`"cold-cache-ttl"` or `"context-ceiling"`) and `estimated_uncached_prefill_avoided = live.last_input_tokens` in turn telemetry.
3. **Warm `LiveSessionEntry` reuse:**
   - If `!is_cache_cold && !exceeds_context_ceiling && live.session.is_alive() && live.worktree_path == wt_path && mcp_matches`: reuse the live session (`include_system = false`), preserving KV cache locality.

### 3.2 Stale `session/load` Bypass (`crates/args0-server/src/dispatch.rs`)

When no live slot exists and `SavedAgentSession` is found in SQLite:

- If `disable_session_load_past_ttl == true` and `(now_ms - saved.updated_at * 1000) > ttl_ms`:
  - **Skip `session.load_session_with_mcp(...)`** (which would reload an unbounded cold harness transcript and pay full uncached prefill).
  - Fall through to `new_session_with_mcp`, which uses `SteppedWindowCompactor`'s bounded `history_turns` (or the Compact Handoff Packet if `saved.last_input_tokens >= cold_cache_prefill_threshold_tokens`).
- If `saved` is still within TTL and `load_session_with_mcp` succeeds:
  - Hydrate `sent_ref_hashes` from `saved.sent_ref_hashes_json` instead of resetting to `HashMap::new()`, so `RefDeduplicator` continues stubbing unchanged `#ID` references.

### 3.3 Compact Handoff Packet Format

When rotating a session due to cold-cache TTL or `max_session_context_tokens`, replace raw `history_turns` replay with a bounded handoff section (~2k–10k tokens vs. 100k+):

1. **Active Slice / Task Reference:** The latest `#ID` spec / `SliceContract` (or last user goal).
2. **Last Assistant Outcome:** Summary/last message excerpt + any active `verdict` (`args0-verdict`) or `request_escalation` note.
3. **Current Worktree Delta:** `git diff --stat` + compacted diff of uncommitted worktree edits (via `DiffOnlyCompactor`), if in a worktree.
4. **Latest Check State:** Summary of passing/failing `[[checks]]` (distilled per Section 5.4).

### 3.4 Alignment with `WarmSessionAffinity` (`docs/role-model-routing.md`)

In `docs/role-model-routing.md` Section 3.3 Step 2, `WarmSessionAffinity` keeps a pressured binding to protect its warm prompt cache. Once `now_ms - warm.last_turn_finished_at_ms > cache_ttl_ms`, that session is **cold**: `resolve_role_binding` MUST treat it as ineligible for `WarmSessionAffinity`, allowing the router to move freely to a cheaper tier or healthier quota pool with zero cache penalty.

---

## 4. Dynamic `thinking_level` Scaling & Per-Turn Circuit Breakers

### 4.1 Configurable `thinking_level` Decision Ladder (User-Level & Project Overrides)

The decision ladder is configured via `[optimizer.thinking]` (`ThinkingLadderConfig`) with clear precedence:

```
explicit turn/binding override  >  project .args0/config.toml  >  user ~/.config/args0/config.toml ($XDG_CONFIG_HOME/args0/config.toml)  >  built-in defaults
```

This lets users set global preferences once (for example, `max_level = "medium"` if they rarely want `"high"`, or custom `default_level` / `min_warm_level` / per-turn-class targets) without duplicating them across every repository.

| Rule / Field | Default | Purpose |
| :--- | :--- | :--- |
| `enabled` | `true` | Enable/disable dynamic thinking ladder. |
| `default_level` | `None` (uses `Role.thinking_level`) | Global fallback level when a role does not pin one. |
| `max_level` | `None` | Global ceiling (e.g., `"medium"` caps `"high"` / `"max"` down to `"medium"` unless explicitly overridden for a single turn). |
| `min_warm_level` | `"low"` | Floor on warm `Continue` sessions so thinking is never toggled `"off"` mid-session (protecting KV caches). |
| `check_retry_level` | `"low"` | Target for Gate 0 / `[[checks]]` error retries (stderr already localizes the fix). |
| `warm_short_followup_level` | `"low"` | Target for short (`<= short_prompt_max_chars`, 0 refs) follow-ups in warm sessions. |
| `mechanical_prompt_level` | `"low"` | Target for short prompts matching `mechanical_keywords` (`typo`, `fmt`, `lint`, `rename`, `docs`, `commit`, ...). |
| `planner_initial_level`, `reviewer_level`, `escalation_level`, `complex_prompt_level` | `None` (uses role/default) | Optional per-class overrides for high-leverage turns. |

Every resolved target is clamped to the active ACP model's advertised `available_thinking_levels` (case-insensitive exact match, else nearest rank).

### 4.2 Per-Turn Token & Tool-Call Circuit Breakers

Using streaming `AcpEvent::Usage` (`crates/args0-acp/src/client.rs`) and MCP/ACP tool-call events during an active turn in `crates/args0-server/src/dispatch.rs`:

- **Token ceiling (`max_turn_tokens`):**
  - At **80%**: inject a concise `[args0 system notice: turn token budget at 80%; wrap up or call request_escalation]` via tool-result inbox / steer if supported.
  - At **100%**: cancel the ACP turn cleanly, persist partial worktree state + usage, and surface a structured `TurnBudgetExceeded` notice (or auto-escalate if inside an orchestrated `Light` slice).
- **Tool-call ceiling (`max_turn_tool_calls`):**
  - Track tool invocations per turn; at **100%**, terminate runaway grep/test loops before they compound prefix re-sends.

### 4.3 Lockfile & Build-Artifact Read Guard (`crates/args0-acp/src/files.rs`)

In ACP file-read handlers (`crates/args0-acp/src/files.rs`), detect known high-noise, low-signal generated files (`Cargo.lock`, `pnpm-lock.yaml`, `package-lock.json`, `yarn.lock`, `target/**`, `web/dist/**`, `*.min.js`, `*.map`):

- Unless explicitly requested with a narrow `StartLine`..`EndLine` range (`<= 150` lines), either refuse with an actionable hint (`"Omitted generated/lockfile; pass explicit line range if needed"`) or head/tail-truncate to a small cap (e.g., 4 KB) so a single `read_file` never pollutes a live session with 80k tokens of lockfile hashes.

---

## 5. Cold Reviewer Pre-Packing, MCP Schema Pruning, Queue Coalescing & Check Distillation

### 5.1 Pre-Packed Cold `@Reviewer` Context (`crates/args0-core/src/packet.rs`)

Cold `@Reviewer` turns run in `SessionMode::Fresh` + `GitPolicy::Scratch` with zero prior cache. To eliminate 4–8 exploratory tool-call round trips:

- Automatically pre-attach in the initial packet:
  1. `git diff --stat` against the base branch/checkpoint.
  2. Compacted unified diff (`DiffOnlyCompactor`, bounded by `max_diff_chars`).
  3. Latest `[[checks]]` status summary (`checks_summary`).
- Routine reviews on bounded slices can then complete in **1–2 turns** instead of 8–10.

### 5.2 MCP Tool Schema Pruning & System-Prompt Trimming

- **Turn/Role-scoped MCP tool registration (`crates/args0-server/src/mcp.rs`):** Only expose tool schemas actually relevant to the role and workspace state (e.g., omit `kernel_*` unless `role.kernel_access && cfg.kernel.enabled`, omit `service_*` when `[[services]]` is empty, omit `artifact_*` when `artifacts_enabled == false`, and expose `request_escalation` only to `Light`/`Standard` workers).
- **Trim duplicate instruction prose (`crates/args0-core/src/packet.rs`):** In `build_mcp_workbench_instruction`, replace the verbose per-tool summary list with a 2-line behavioral rule (user inbox `[args0 user message]` handling + `check_user_messages` cadence), since the MCP tool schemas already carry exact tool names and parameter docs.

### 5.3 Queued User Message Coalescing (`crates/args0-server/src/thread_queue.rs`)

When `coalesce_queued_messages == true` and multiple queued user messages sit behind an active run targeting the **same `(role, tier, binding_id)`** without conflicting `#ID` modes:

- Merge consecutive user messages into a single combined turn (preserving chronological order and `#ID` references) before dispatch, paying the prompt prefill cost **once** instead of N times.

### 5.4 Deterministic Check-Log Distillation & Trivial-Diff Review Bypass

- **Check distillation (`crates/args0-core/src/checks.rs` / `crates/args0-server/src/checks.rs`):** When `distill_check_failures == true`, extract compiler error blocks (`error[E...]:`, `error:`, `FAILED`, assertion panics, file:line headers, and ±2 context lines) and deduplicate repeated warnings before injecting stderr into a retry turn, rather than dumping megabytes of `cargo` / `tsc` progress lines.
- **Opt-in trivial-diff review bypass:** When `skip_review_trivial_max_lines = Some(n)` is configured, if all required `[[checks]]` are green, no `critical_paths` were touched, and the diff is strictly `<= n` lines of docs/comments/formatting, the workflow router may skip cold `@Reviewer` dispatch.

---

## 6. API, WebSocket & Web UI Surface

1. **Session Warmth Telemetry (`crates/args0-server/src/api.rs`):**
   - Expose per-role `cache_status` (`"warm" | "cold" | "unknown"`), `cache_expires_at_ms`, `last_input_tokens`, and `will_auto_rotate` on thread status and `POST /api/roles/preview-route` (`docs/role-model-routing.md` Section 6.2).
2. **Composer Cache Indicator (`web/src/App.tsx`):**
   - Show a compact warmth pill next to the active `@Role` / model selector:
     - Warm: `Cache warm · 3m 20s left (~48k)`
     - Cold: `Cache cold · ~140k re-prefill (auto-rotate ready)` with a 1-click toggle to force **"Fresh with `#ID`"** or **"Continue anyway"**.
3. **Optimizer Panel (`web/src/components/OptimizerPanel.tsx`):**
   - Add metrics cards for:
     - **Cold-Cache Rotations & Uncached Prefill Tokens Avoided**
     - **Context-Ceiling Rotations**
     - **Dynamic Thinking Savings (output tokens avoided)**
     - **Circuit-Breaker & Lockfile Guard Triggers**

---

## 7. Security & Invariant Alignment (`SECURITY.md`)

| Invariant | How This Spec Preserves It |
| :--- | :--- |
| **`SEC-1` / `SEC-2`** | Session warmth endpoints and `POST /api/roles/preview-route` remain behind existing bearer-auth and `Host`/`Origin` allowlist middleware. |
| **`SEC-5`** | `LiveSessionEntry` cache timestamps, `sent_ref_hashes_json`, and Compact Handoff Packets are strictly scoped to `(project, conversation_id, role, binding_id)`. |
| **`SEC-6`** | `request_escalation`, circuit-breaker cancellations, and `ColdCacheAction` rotations never elevate role permissions (`can_delegate`, `kernel_access`, `may_git_commit()`) and never bypass cold-reviewer `Fresh` + `Scratch` isolation or `critical_paths` review requirements. |
| **`SEC-8`** | Only numeric counters (`last_input_tokens`, `cold_cache_rotations`, `circuit_breaker_hits`) are surfaced in aggregate telemetry; prompt bodies, diffs, and `sent_ref_hashes` stay local/E2EE. |

---

## 8. Phased Implementation Plan & Verification

### Phase 1 — Session Warmth Tracking, TTL Expiry & Stale `session/load` Bypass
- Add `SessionOptimizerConfig` (`[optimizer.session]`) in `crates/args0-core/src/config.rs`.
- Track `last_turn_finished_at_ms`, `last_input_tokens`, `last_cached_tokens`, and `turn_count` on `LiveSessionEntry` (`crates/args0-server/src/state.rs`).
- Persist `last_input_tokens` and `sent_ref_hashes_json` in `agent_sessions` (`crates/args0-store/src/db.rs`).
- Implement TTL-based cold-cache detection, `ColdCacheAction` handling, stale `session/load` bypass, and Compact Handoff Packet rotation in `crates/args0-server/src/dispatch.rs`.
- Expire `WarmSessionAffinity` past cache TTL in `resolve_role_binding` (`docs/role-model-routing.md`).
- **Verification:** Unit tests for TTL boundary (`idle_ms <= ttl_ms` vs `> ttl_ms`), `ColdCacheAction::{Warn, AutoRotate, BlockAutoDispatch}`, stale `session/load` skip, and `sent_ref_hashes` restoration across warm `session/load`.

### Phase 2 — Context Ceiling, Dynamic `thinking_level` & Per-Turn Circuit Breakers
- Implement `max_session_context_tokens` turn-boundary rotation in `dispatch.rs`.
- Add turn-class `thinking_level` stepping for mechanical retries.
- Wire streaming `AcpEvent::Usage` and tool-call counters to `max_turn_tokens` / `max_turn_tool_calls` circuit breakers.
- Add lockfile/build-artifact read guards in `crates/args0-acp/src/files.rs`.
- **Verification:** Tests simulating runaway `AcpEvent::Usage` cancellation at 100%, 80% soft warning injection, lockfile read truncation/rejection, and `thinking_level` step-down on check retries.

### Phase 3 — Cold Reviewer Pre-Packing, MCP Pruning, Queue Coalescing & Check Distillation
- Pre-pack `git diff --stat`, compacted diff, and `checks_summary` into cold `@Reviewer` packets (`crates/args0-core/src/packet.rs`).
- Scope MCP tool schema registration per role/capabilities (`crates/args0-server/src/mcp.rs`) and trim duplicate prose in `build_mcp_workbench_instruction`.
- Add same-role queued message coalescing in `crates/args0-server/src/thread_queue.rs`.
- Implement deterministic check-log distillation (`crates/args0-core/src/checks.rs` / `crates/args0-server/src/checks.rs`) and opt-in `skip_review_trivial_max_lines`.
- **Verification:** Packet snapshot tests verifying cold reviewer pre-pack size bounds, MCP tool list filtering per role, queue coalescing order/ref preservation, and check-error distillation accuracy.

### Phase 4 — Web UI Warmth Indicator & Optimizer Telemetry
- Expose `cache_status`, `cache_expires_at_ms`, and `last_input_tokens` in server API/WS payloads.
- Add Composer cache-warmth pill (`web/src/App.tsx`) and hygiene metrics in `OptimizerPanel.tsx`.
- **Verification:** `pnpm --dir web test` and `pnpm --dir web build` plus `cargo test --workspace`.
