# args0 — Architecture & Design

**args0** is an open-source, speed-first, multi-agent research & engineering workbench. It evolves the dispatch/review philosophy of `mcs_workbench` into a standalone, project-agnostic tool powered by the **Agent Client Protocol (ACP)**—letting users orchestrate **Antigravity (`agy`)**, **Claude Code**, and **Codex** using their own subscriptions (no API keys required).

It combines:
- **Single-binary Rust footprint** (~15–30 MB idle RAM, sub-ms startup) with read/review-first speed for inspecting agent diffs, code, and experiment reports.
- **Agent-first threads & isolated worktrees** with continuous per-turn diff capture ("agent blame") separated from intentional Git commits.
- **`mcs_workbench`** — curated `#ID` packet dispatch (not noisy group chats), cold scoped reviewers with structured verdicts, durable research records/citations/knowledge, stepped cache-stable context windows, and a COW-forking Python kernel.
- **`relweblearner` / `sri` discipline** — cryptographic SHA-256 manifests for sealed multi-GB experiment artifacts, cost-ledger accountability, and strict review/seed hygiene.

---

## 1. High-Level Architecture

```
┌────────────────────────────────────────────────────────────────────┐
│  SolidJS + Vite + TypeScript PWA (Desktop & Mobile over Tailscale) │
│  • Dispatch / Threads (#ID packets, @Role routing, live streams)   │
│  • Review Console (fast diffs, files, experiment reports)          │
│  • Research Ledger (Records, Verdicts, Citations, Knowledge, FTS5) │
│  • Kernel & Artifacts (Python COW fork inspector, sealed manifests)│
└───────────────────────────────┬────────────────────────────────────┘
                                │ Single WebSocket (events + RPC)
                                │ + REST (files, diffs, blobs, PWA)
┌───────────────────────────────▼────────────────────────────────────┐
│                    args0-server (Rust / axum)                      │
│  ┌──────────────┐  ┌───────────────────┐  ┌─────────────────────┐  │
│  │  Dispatcher  │  │  Token Optimizer  │  │  Worktree & Policy  │  │
│  │  (#ID packet │─▶│  Pipeline (OSS +  │─▶│  Manager (git       │  │
│  │  assembly)   │  │  private plugin)  │  │  worktrees + diffs) │  │
│  └──────┬───────┘  └───────────────────┘  └──────────┬──────────┘  │
│         │                                            │             │
│  ┌──────▼──────────────────────┐          ┌──────────▼──────────┐  │
│  │  args0-acp (JSON-RPC stdio) │          │  args0-kernel       │  │
│  │  • agy acp                  │          │  (KernelDriver)     │  │
│  │  • claude-acp               │          │  • Python COW-fork  │  │
│  │  • codex-acp                │          │  • Future drivers   │  │
│  └─────────────────────────────┘          └─────────────────────┘  │
│                                                                    │
│  ┌──────────────────────────────────────────────────────────────┐  │
│  │  args0-store (External to target repo)                       │  │
│  │  • SQLite (WAL + FTS5)  • zstd Blobs  • Sealed Artifact CAS  │  │
│  │  • Scheduled Hot Backups (VACUUM INTO → local / S3 / R2)     │  │
│  └──────────────────────────────────────────────────────────────┘  │
└────────────────────────────────────────────────────────────────────┘
```

### Cross-Machine Model
- **Phase 1 (v1):** Single-hub daemon (`args0 serve --project ../sri --bind 0.0.0.0:7420`) accessed securely over Tailscale/LAN from any laptop or phone via the installed SolidJS PWA.
- **Phase 2:** Pluggable `RunnerNode` trait so compute-heavy worktrees, GPU experiments, or remote kernels can execute on a second machine while reporting back to the same hub.

---

## 2. Repository Layout

```
args0/
├── Cargo.toml                  # Rust workspace
├── DESIGN.md                   # This document
├── crates/
│   ├── args0-core/             # Models, config.toml, #ID parser, packet builder, Optimizer trait
│   ├── args0-store/            # SQLite (WAL + FTS5), zstd blobs, backups, Artifact Seal CAS
│   ├── args0-acp/              # ACP JSON-RPC stdio client (agy/claude/codex) + git worktree/diff
│   ├── args0-kernel/           # KernelDriver trait + length-prefixed JSON wire protocol
│   └── args0-server/           # CLI + axum HTTP/WS server + embedded/static PWA serving
├── kernels/
│   └── python/
│       └── worker.py           # COW os.fork() Python kernel (zero external deps)
└── web/                        # SolidJS + Vite + TypeScript + vite-plugin-pwa
```

---

## 3. Core Subsystems

### 3.1 ACP Agent Bridge (`args0-acp`)
- Speaks the open **Agent Client Protocol (JSON-RPC 2.0 over stdio)** to local CLI harnesses:
  - **Antigravity:** `agy acp`
  - **Claude Code:** `claude-acp` (or configured ACP adapter)
  - **Codex:** `codex-acp` (or configured ACP adapter)
- Users authenticate once with their existing CLI subscription—**zero API keys** stored or needed by `args0`.
- Maps ACP session updates (text deltas, thinking deltas, tool calls, permission requests, diff/file edits) directly to `args0`'s WebSocket event stream.
- Supports **cold (`fresh`)** invocations for independent `@Referee` reviewers and **persistent (`continue`)** threads for `@Proposer` / `@Runner` workers.

### 3.2 Curated `#ID` Packets & Token Optimization (`args0-core`)
Token efficiency is a first-class architectural constraint:
1. **Explicit `#ID` references:** Agents never receive a sprawling group-chat dump. They only receive the exact `#ID` items cited (plus bounded tool/kernel output), keeping cold reviewers truly cold and input tokens minimal.
2. **Stepped cache-stable context windows:** On `continue`, older turns drop in discrete steps (e.g., step = window/2) rather than sliding every turn, preserving prompt-cache prefixes.
3. **Pluggable `TokenOptimizer` pipeline:**
   - **Built-in OSS stages:**
     - Tool/stdout truncation & smart head+tail compaction.
     - Diff-only file injection (send unified hunks instead of whole files when unchanged).
     - Stepped thread windowing + deduplication of repeated `#ID` refs.
     - Token budget telemetry & per-role/per-day cost-equivalent tracking.
   - **Private / Proprietary Optimizer Hook:**
     - Defined via an `ExternalOptimizer` stdio JSON-RPC protocol (`optimizer_cmd` in `config.toml`) and a Rust `PacketOptimizer` trait.
     - Private optimization strategies can transform `(SystemPrompt, ContextPacket, HistoryTurns)` → optimized packet without modifying the open-source core.

### 3.3 Storage, Backups, Git Policy & Sealed Artifacts (`args0-store`)
- **Inside target repo (`.args0/config.toml`, ~2 KB, optional to commit):**
  Declarative roles, ACP agent commands, Git policy, kernel venv path, artifact rules, optimizer hooks. **Never commits `.db` files or raw transcripts.**
- **Outside target repo (`~/.local/share/args0/projects/<hash>/`):**
  - `state.db` — SQLite (`WAL` + `FTS5`) for messages, threads, verdicts, records, citations, knowledge items, and token ledger.
  - `blobs/` — zstd-compressed content-addressed store for large stdout, figures, and per-turn diff snapshots.
  - **Automatic hot backups:** `VACUUM INTO` + zstd compression on schedule or via `args0 backup`, targeting a local synced folder or S3/R2.
- **Continuous per-turn diff capture + User Git Policy:**
  - Every agent turn captures a per-turn patch/diff tied to `#ID` ("agent blame") without mutating `.git/index`.
  - **Worktree scope (`worktree_scope`, configurable globally and per role):**
    - `thread` *(default)*: worker roles in the same conversation (`@Proposer`, `@Runner`, etc.) share a single worktree (`thread-<id>`) while keeping separate ACP sessions, prompt caches, and per-turn diffs—eliminating cross-worktree merging between roles.
    - `role`: isolates each worker role in `<id>-<role>`.
  - Configurable `git_policy` per project/role:
    - `review-gated` *(default)*: agents edit freely without committing; human reviews diffs and clicks **Merge to `main`** (supporting fast-forward, cherry-pick, squash, auto-sync, and optional worktree removal), **Sync with `main`**, **Reset to `main`**, or **Delete Worktree** in the Review Console.
    - `branch-auto`: agents may commit experiment code to isolated `args0/<slug>` branches (never `main`, never `push`); human merges via the Review Console.
    - `workspace-repo`: separate local Git repo for scratch/commons.
    - `scratch`: ephemeral checkout snapshotted from the thread's active worktree (including uncommitted edits) for cold `@Referee` review and test runs, discarded when the turn ends.
- **Three-Tier Artifact Seal Store (inspired by `relweblearner`):**
  - **Tier 1 (Git):** code, seed commitments, validation manifests, small CSV/JSON reports.
  - **Tier 2 (Sealed CAS + SHA-256 Manifest):** multi-GB study blocks/checkpoints sealed read-only into external CAS (`/data/args0-cas` or configured path), linked into worktrees via zero-copy read-only symlinks/hardlinks, verified by SHA-256 receipt before cold reviews.
  - **Tier 3 (Ephemeral):** plots, `.partial` runs—previewed in PWA, GC-able.

### 3.4 Kernel-Agnostic Execution (`args0-kernel`)
- `KernelDriver` trait communicates over 4-byte length-prefixed JSON frames on stdio pipes.
- **v1 driver:** `kernels/python/worker.py` — COW `os.fork()` Python kernel launched with the target project's Python venv (e.g., `../sri/.venv/bin/python`), enabling instant isolated recomputation for reviewers and explicit binding promotion.
- Future drivers (Julia, R, Jupyter/ZMQ, remote GPU worker) implement the same wire protocol.

### 3.5 Embedded MCP Workbench Bridge, Interactive Questions & Role Delegation
- **Role-Gated MCP Workbench Bridge (`mcpServers` in ACP `session/new` / `session/load`):**
  - Replaces `"mcpServers": []` in `args0-acp` by injecting a per-run, role-scoped `args0` MCP server (stdio `args0 mcp-bridge` or local authenticated HTTP/SSE MCP endpoint, also supported across remote `RunnerNode` dispatches).
  - Tool visibility and execution are strictly gated by `Role` flags in `.args0/config.toml`:
    - **COW Python Kernel (`kernel_access`):** `kernel_status`, `kernel_start`, `kernel_fork`, `kernel_exec`, `kernel_inspect`, `kernel_promote`, `kernel_close_fork` (targeting the role's configured `runner_node`).
    - **Research Ledger & `#ID` Context (`can_search_records`, `can_record`):** `ledger_search` (FTS5 + filters), `ledger_get` (`#ID` content + captured diff), `ledger_record` (`record` / `citation` / `knowledge`).
    - **Sealed Artifacts CAS:** `artifact_list`, `artifact_verify`, `artifact_link` (read-only zero-copy CAS linking into the agent's worktree).
    - **Interactive Human Questions:** `ask_user` (structured single/multi-select options + optional custom text).
    - **Role Delegation (`can_delegate`):** `delegate_to_role`.
- **Interactive Agent Questions & Option Prompts (Desktop & Mobile PWA):**
  - **Mid-turn blocking prompts** (via MCP `ask_user` or ACP interactive input/elicitation requests): parked on a `oneshot` channel (mirroring `PendingPermissionEntry`), broadcast over WebSocket as `question_request`, rendered in `RunCard` with clickable options (single/multi-select, recommended highlight, optional custom "Other" response, cancel/dismiss), and returned directly to the live turn.
  - **Turn-end structured option cards:** fenced `args0-question` JSON blocks in agent responses render as one-tap reply cards in the Stream for ergonomic desktop and mobile-over-Tailscale workflows.
  - Answered Q&A interactions are persisted in message metadata for provenance.
- **Role Delegation (`can_delegate`) & Guarded Orchestration Loops:**
  - Enforces `Role.can_delegate` (e.g., `@Proposer` → `@Runner` → cold `@Referee`) via both MCP `delegate_to_role` (awaitable sub-run or queued child dispatch) and fenced `args0-delegate` handoff blocks.
  - Configurable `delegation_policy`: `approval-gated` *(default, human approves/edits/rejects proposed handoffs in PWA)* or `auto` bounded by `max_delegation_depth`, cycle detection, and per-chain run/token caps.
  - **Cold-reviewer invariant:** delegating to a reviewer role (`role_class = reviewer` / `fresh`) always starts an isolated cold session with only explicitly cited `#ID` references—never leaking the delegator's private thread history.
  - Persists parent/child provenance (`delegated_by_message_id`, `parent_run_id`, `delegation_depth`) across SQLite, the token ledger, and Stream UI badges.

---

## 4. First Use Case: `../sri` (*Relational Core*)

Default `.args0/config.toml` preset for `../sri`:
- **`@Proposer`** (`agy` or `claude-code`, `review-gated` worktree) — architecture design, literature review, experiment contracts.
- **`@Runner`** (`codex` or `agy`, `review-gated` worktree) — implements changes, runs `unittest` + gate seeds through the phase cost-ledger wrapper.
- **`@Referee`** (`claude-code` or `codex`, `fresh` + `scratch` + `want_verdict = true`) — cold independent verification; checks `AGENTS.md` discipline (generality, no weakened gates, seed hygiene) and recomputes diagnostics on a Python kernel fork.
- **Mobile PWA workflow:** Trigger or supervise long-running `../sri` runs from phone, inspect live diffs/reports/verdicts, approve or reject commits/promotions.

---

## 5. Phased Milestones

- **M0 — Workspace & Skeleton (this session):**
  Rust workspace (`args0-core`, `args0-store`, `args0-acp`, `args0-kernel`, `args0-server`), Python COW-fork kernel worker, SolidJS + Vite + PWA shell, passing `cargo test` and `pnpm build`.
- **M1 — Live Dispatch + ACP Bridge:**
  End-to-end `@Role` dispatch over WebSocket → `#ID` packet assembly → real `agy acp` / `claude-acp` / `codex-acp` subprocess streaming → isolated git worktree + per-turn diff capture visible in the PWA.
- **M2 — Review Console + Research Ledger + Verdicts:**
  Fast diff & file/report viewer, structured `@Referee` verdicts, FTS5 search over records/citations/knowledge, one-click Commit/Promote in PWA.
- **M3 — Python COW Kernel + Sealed Artifacts + Backups:**
  Live Python kernel fork/exec/promote panel, `args0 artifact seal/verify/push/pull`, scheduled `VACUUM INTO` backups.
- **M4 — Token Optimization & Proprietary Plugin Hook:**
  Built-in compaction/windowing metrics dashboard + stdio external optimizer plugin protocol + multi-machine `RunnerNode` support.
- **M5 — Interactive Agent Q&A, Embedded MCP Workbench Tools & Role Delegation (SRI Pre-Flight):**
  Interactive mid-turn (`ask_user`) & turn-end (`args0-question`) option prompts in PWA, per-role embedded MCP server (`mcpServers`) exposing COW Python kernel, Research Ledger FTS5, and Sealed Artifacts CAS tools, and policy-gated `@Role` delegation (`can_delegate`) with provenance tracking.
