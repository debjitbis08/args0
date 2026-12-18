# args0 — Architecture & Design

**args0** is an open-source, speed-first, multi-agent research & engineering workbench. It evolves the dispatch/review philosophy of `mcs_workbench` into a standalone, project-agnostic tool powered by the **Agent Client Protocol (ACP)**—letting users orchestrate **Antigravity (`agy`)**, **Claude Code**, and **Codex** using their own subscriptions (no API keys required), across two first-class workspace personas: **Researcher (`profile = "research"`)** and **Software Developer (`profile = "dev"`)**.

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

### Cross-Machine & Deployment Model
`args0` uses a single **Hub (Control Plane) + Outbound Execution Node** protocol that supports three first-class deployment modes with zero lock-in:

1. **Offline / Local Solo (`args0 serve --local`):** Single binary running Hub + embedded `local` node on `127.0.0.1:7420`. Zero account required, zero cloud calls, works completely offline; also accessible over Tailscale/LAN or a user's own tunnel.
2. **Self-Hosted Hub (`args0 hub` + `args0 node --hub <url>`):** Users deploy one open-source Hub on their own workstation, home server, or VPS; worker machines (laptop, GPU server) dial **outbound** over WSS/TLS (no inbound ports or VPN required on worker nodes).
3. **Hosted Control Plane (Optional Cloud Hub, e.g., `app.args0.dev`):** Zero-config Claude Code / Antigravity-style UX—run `args0 login` (OAuth Device Flow) + `args0 up` on any machine and manage all projects from one phone PWA with synced **3-tier settings** (User-Global / Machine-Local / Repo-Local), **cross-project numeric analytics rollups**, and **Web Push notifications**.

**Non-Negotiable Invariants (see [SECURITY.md](SECURITY.md)):**
- **Local-first execution:** Code, Git worktrees, ACP CLIs (`agy`, `claude-code`, `codex`), and Python kernels always execute on the user's machines—never in the cloud.
- **End-to-End Encryption (`SEC-8`):** All relayed prompts, diffs, file contents, tool outputs, and ledger payloads are E2EE between the user's phone/browser and `args0` nodes; any hosted or self-hosted Control Plane is cryptographically blind to repository contents.
- **Pluggable `RunnerNode` & Multi-Project Daemon foundation:** Extends the existing `RunnerNode` trait (`crates/args0-server/src/runner/`) from single-project remote execution to multi-repo outbound nodes, enabling a single daemon instance per machine to host multiple projects (auto-discovered via `.args0/config.toml` under a parent folder or added manually, isolated by deterministic `project_id`).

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
  Declarative workspace profile (`research` or `dev`), roles, ACP agent commands, Git policy, worktree hydration (`[worktree]`), kernel venv path, artifact rules, optimizer hooks. **Never commits `.db` files or raw transcripts.**
  - **Always-on repository context:** Regardless of `profile`, `args0` always loads `.args0/memory.md`, `AGENTS.md`, and `CLAUDE.md` (deduplicated by canonical path, preferring the active worktree copy) plus any configured `context_files` into the cache-stable system prefix.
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

## 4b. Second Persona: Software Developer (`profile = "dev"`) & Dogfooding `args0` on `args0`

While **Researcher (`research`)** targets ML/scientific experimentation (null-test verdicts, Python COW kernel, Sealed Artifacts CAS), **Software Developer (`dev`)** turns the same `#ID` + shared-worktree + cold-reviewer architecture into a general-purpose software engineering workbench—capable of building and dogfooding **`args0` itself**:

- **Per-Repo `profile` & Blocking First-Run Profile Gate:**
  - Every repo stores `profile = "research"` or `profile = "dev"` in `.args0/config.toml`.
  - When a repo is opened without a configured `profile` (e.g., an unbootstrapped repo or a legacy config missing `profile`), the backend returns `profile: null` in `/api/project/profile` and the WebSocket `snapshot`, and the UI **blocks with a full-screen Profile Gate** asking the user to choose **Developer (`dev`)** or **Researcher (`research`)** before interacting with the workbench. Everything in the UI (tabs, ledger vocabulary, verdict rendering, default roles) adapts immediately to the selected profile.
  - Existing repos that already have `.args0/config.toml` can select a profile with `apply_defaults = false` to preserve custom roles/paths unchanged.
- **Default Developer Role Roster (`default_role = "Coder"`, `verify_role = "Reviewer"`, `worktree_scope = "thread"`):**
  - **`@Coder`** *(default)* (`codex` or `agy`, `Continue`, `ReviewGated`, `can_delegate = true`) — implements features/fixes directly in the shared `thread-<id>` worktree, runs tests, and optionally hands off to `@Reviewer`.
  - **`@Planner`** (`agy` or `claude-code`, `Continue`, `ReviewGated`, `can_record = true`, `can_delegate = true`) — inspects the codebase, clarifies tradeoffs with `ask_user`, writes citeable `#ID` architecture specs/ADRs, and delegates implementation to `@Coder`.
  - **`@Reviewer`** (`claude-code` or `codex` — ideally a different model family from `@Coder`, `Fresh`, `Scratch`, `want_verdict = true`, `verdict_schema = "code-review"`) — cold independent reviewer operating in an ephemeral scratch snapshot of `thread-<id>`; checks correctness, edge cases, regressions, security, and tests without seeing `@Coder`'s private chat history.
- **Code-Review Verdict Schema (`verdict_schema = "code-review"`):**
  - Stored in the existing `verdict_json` SQLite column (backward-compatible extension of `Verdict` with `#[serde(default)]` fields):
    - `verdict`: `approve` | `request-changes` | `needs-tests` | `comment` (alongside research kinds `confirmed` | `artifact` | `needs-this-null` | `inconclusive`).
    - Structured `summary`, `checks_run` (`name`, `status`, `detail`), `findings` (`severity`: `blocking | major | minor | nit`, `file`, `line`, `message`), and `risks`.
  - Pre-merge readiness treats `approve` and `confirmed` uniformly via `VerdictKind::is_passing()`. UI renders clickable `file:line` jumps and a one-click **"Fix with `@Coder`"** button on `request-changes` / `needs-tests`.
- **Worktree Hydration & Shared Build Caches (`[worktree]`):**
  - Normal apps (and Rust + Node monorepos like `args0`) fail or waste minutes per worktree if `target/` or `node_modules/` are missing from Git worktrees and ephemeral `@Reviewer` scratch snapshots.
  - `[worktree]` supports `env` (with `${REPO_ROOT}`, `${DATA_DIR}`, `${WORKTREE_PATH}`, `${WORKTREE_SLUG}` template expansion, e.g., `CARGO_TARGET_DIR = "${DATA_DIR}/cache/cargo-target"`), `symlink_paths` (e.g., `web/node_modules`, `.venv`), `copy_paths` (e.g., `.env.local`), and `setup_cmd`.
  - **Safety invariants:** `hydrate_worktree` verifies hydrated paths against `.gitignore` (`check_ignored_paths`) so they never leak into diffs/commits, hydrates both thread worktrees and ephemeral `scratch-*` snapshots, and unlinks symlinks safely on `cleanup_worktree` without deleting targets in the main repo.
- **Profile-Driven UI & MCP Progressive Disclosure:**
  - When `kernel.enabled = false` and `artifacts.enabled = false` (the `dev` profile default), the `Kernel` and `Artifacts & Backups` tabs are hidden from navigation, SQLite hot backups remain available under **Settings → Backups**, and `kernel_*` / `artifact_*` MCP tools are omitted from agent sessions to keep token overhead low.
  - In `dev` profile, the Ledger UI reframes `Record` / `Knowledge` / `Citation` / `Verdicts` as **Engineering Ledger** entries (`Decisions / ADRs`, `Specs & Runbooks`, `References`, `Code Reviews`).
- **Deterministic Verification Checks (`[[checks]]`, M7):**
  - Declarative per-repo commands (`name`, `cmd`, optional `cwd`, `env` with the same `${...}` templates as `[worktree].env`, `timeout_secs`, `required = true` by default); `dev` profile auto-detects defaults (`cargo-test`, `<dir>-build`/`<dir>-test` from `package.json` scripts via the detected package manager, `go-test`). Invalid/duplicate checks (and the reserved name `all`, which selects every check) are rejected at config load and via `PUT /api/checks`, which persists before publishing the new definition in memory.
  - Runs execute on the hub per worktree (thread worktrees from the Review Console, or the turn's thread/scratch worktree via MCP), sequentially per worktree so build caches never contend, inside their own process group (timeouts/cancel/exit reap the whole tree). Combined stdout/stderr is ANSI-stripped, streamed as batched `check_log` WebSocket events, and persisted as a bounded head+tail log in the `check_runs` SQLite table. Output is read in fixed chunks with per-line and pending-stream caps, so newline-free output can't grow memory. `cwd` is canonicalized and must stay inside the worktree (no symlink escapes). Runs left active by a previous hub are marked `error` only by the owning `args0 serve` after it binds — never by secondary store opens (backup/optimizer CLI).
  - **Staleness:** each run records the worktree `snapshot_tree` SHA at start plus a `spec_fingerprint` of what it executed (command, cwd, check env, effective timeout, shared `[worktree].env`); if the tree changes during the run the result attests to no tree. A result is *fresh* only when both match the current tree and definition, so later edits or check redefinitions flip it to `stale` (with a `stale_reason`). Pre-merge readiness (`ChecksSummary.ready`) requires every *required* check to have passed on the current tree; the Review Console shows a check strip, re-verifies readiness against the live tree when Merge is clicked, and fails closed — loading/unavailable/not-ready all require an explicit "merge anyway" confirmation that is invalidated by any readiness change. Verification and confirmation are bound to the verified worktree: switching or reloading worktrees while verifying cancels the merge rather than applying the result to the newly selected one.
  - **Lifecycle:** cancelling a queued run is durable (it never starts — the Queued→Running transition re-checks the cancel flag atomically under the same registry lock `cancel()` takes, so a cancel either lands while `Queued` and the command never spawns, or observes `Running` and kills the process group). Active-run deduplication matches `(worktree, name, spec_fingerprint)` on the latest non-cancelled run, so redefined checks queue separately behind any obsolete active run rather than reusing it. A per-worktree FIFO execution queue is populated atomically during registration so queued replacements always execute in registration order behind older runs. Registration re-validates that the worktree checkout still exists, so a request that resolved the path before a cleanup cannot enqueue against (or recreate history for) a removed worktree. Removing a worktree (or ending a scratch turn) refuses new runs, marks active runs discarded before deleting history (so finishing executors can't resurrect rows), cancels them, and waits for their process groups to die; the refusal is held by a refcounted closing guard until the directory is actually removed, so no run can be enqueued between cancellation and removal.
  - **API Security:** the HTTP/WS router enforces same-origin (`Origin` host+port matching `Host` and `Sec-Fetch-Site`) or explicit `--allow-origin` / `ARGS0_ALLOWED_ORIGINS` allowlisting instead of permissive CORS, and check configuration/execution endpoints require bearer-token authorization (`--auth-token` / `--auth-token-env` / `ARGS0_API_TOKEN` / `${DATA_DIR}/api.token` initialized after listener bind via atomic no-replace publication with `0o600` permissions and permission-validated on load, sent via `Authorization: Bearer <token>` or `X-Args0-Token`, or captured once from `?token=<token>` in the UI). WebSocket `/ws` omits `checks_config`/`active_checks` and filters `check_*`/`checks_*` broadcasts—failing closed on malformed, untyped, null, or empty-type envelopes—until authenticated via upgrade header or in-band `authenticate` event.
  - MCP `check_list` / `check_run` are listed only when checks are configured, are refused for remote-runner turns, return compact pass/fail + bounded output tails, and — for both `wait: true` and `wait: false` — cancel only the runs that call created when the turn is cancelled (runs deduplicated from other callers are left alone).
  - **Long-running work outside the turn:** a tool call that outlives the provider prompt-cache TTL forces the agent CLI into an uncached resume of its whole context mid-turn, where turn-start session hygiene can't intervene. So a waiting `check_run` detaches after `[optimizer.session] check_detach_after_secs` (default 240, under every provider TTL; `0` disables), returning `detached: true` while the runs continue. Detached and `wait: false` batches report their results as one `[args0 check result]` message to the same role and binding via the thread queue (`deliver_mid_turn`, so a still-running turn of that role receives it warm). The message is suppressed if the role already read those results, the worktree is gone, or the turn was explicitly cancelled. Ad-hoc commands use MCP `job_run` / `job_status` / `job_logs` / `job_cancel`. Jobs are hub-executed `job:<name>` runs on the check runner, but they start immediately and run concurrently rather than in the worktree's check FIFO. They have a 6 h default / 24 h max timeout, no tree-staleness tracking, and never count toward readiness (`:` is invalid in `[[checks]]` names). `job_run` is always detached, refused for Reviewer roles and remote-runner turns, and goes through the standard permission request on every call unless the role auto-approves permissions. Its result arrives as an `[args0 job result]` message. Delivery targets are persisted in `job_followups`, so after a hub restart the role is told the job was lost. Result messages are Markdown (a summary line, then one section per run with status, duration, id, cmd, error and output) rather than JSON. Every run tees its raw combined output (before per-line clipping) through a bounded channel to a single blocking writer task, which writes `<data_dir>/run-logs/<worktree>/<run_id>.log.part`. At completion the staging file is atomically renamed to `<run_id>.log` only if the output exceeded 4 KiB (or hit the 256 MiB cap, marker included) and no I/O error occurred; otherwise it is deleted and the output is inlined whole. Pruning keeps the newest 30 `.log` files per worktree, never touches `.part` files of active runs or the log just published, and the directory is removed with the worktree. Results inline an excerpt plus the path (`full_log` in `check_run`/`job_status`/`job_logs`, finished runs only); when no file exists, oversized or truncated output is still excerpted to the same budget. The thread view lists the active thread worktree's background work above the composer: jobs awaiting approval, queued/running checks and jobs (elapsed time, live log, cancel), and jobs finished in the last 30 min. It is fed by `GET /api/worktrees/{slug}/background` and refreshed on `check_updated`/`jobs_changed` events.
  - **CLI permission prompts for args0's own tools:** agent CLIs ask permission for MCP tools even in their own `auto` mode. args0 answers those requests for its own self-gated tools with a one-time allow, without prompting, because args0 policy already governs them: delegation policy, git policy, role flags, and `job_run`'s own approval. The tool is identified per CLI: codex `rawInput {server, tool}`, agy `rawInput {ServerName, ToolName}`, and claude-code titles `args0: <tool>`, trusted only for non-shell/non-edit kinds. `kernel_exec` / `kernel_start`, shell commands, edits and other servers' tools still follow `auto_approve_permissions`. A test requires every args0 tool to be classified into one of the two lists.
  - **Permission prompts never stall the agent:** the ACP client resolves `session/request_permission` concurrently with reading the agent's stream. It reads with `read_until`, which keeps partial lines across `select!` branches, so progress keeps streaming while a prompt is open. If the agent withdraws a request (a `$/cancel_request` naming it, or a terminal `tool_call_update` for its tool call, e.g. Claude Code's own approval timeout auto-rejecting), the client answers `cancelled` and drops the pending decision. That retracts the UI prompt (`permission_resolved` with `reason: "withdrawn"`). Optional `[acp] permission_timeout_secs` (0 = off) makes args0 answer `cancelled` itself (`reason: "timeout"`). Non-auto-approved `job_run` calls return `awaiting_approval` immediately and ask in the background. Approval starts the job under the announced id; rejection or timeout sends a `[args0 job result]` follow-up; `job_cancel` withdraws a pending prompt silently. Prompts that outlive their turn render in the thread view.
- **Inline Diff Review Basket (M7):** clicking a line number in `DiffViewer` (unified or split; added/context lines anchor to the new side, removed lines to the old side) opens an inline composer; comments accumulate per worktree (or per `#ID` turn diff) in a locally persisted basket and are dispatched as one structured prompt ("Send N comments to `@Coder`") with `file:line` anchors and quoted lines, routed to the conversation that owns the reviewed worktree/turn (falling back to the composer when no owner can be determined).
- **Safe Self-Hosting Rules (Dogfooding `args0` on `args0`):**
  1. Run the host workbench from a stable installed binary outside the repo (`~/.local/bin/args0 serve --project /path/to/args0`) rather than `cargo run` inside the repo, so worktree merges and builds never lock or overwrite the running host binary.
  2. **Idle-gated self-update:** building and installing stay outside the daemon (`scripts/rebuild-host.sh install` → atomic rename → `args0 reload`). The daemon (`crates/args0-server/src/self_update.rs`) only ever re-execs its own canonical startup path with its original argv. Host-specific `serve` flags therefore never enter the repo. Before restarting it validates the replacement on an `O_NOFOLLOW` descriptor: a regular file owned by the startup owner, no group/world write bit, a parent dir that is not world-writable, outside every loaded project, data dir and worktree, and `--version` printing `args0 …`. On Linux it probes and execs via `/proc/self/fd/N`, so the validated inode is the one that runs. Restart waits until the whole daemon is idle (no active runs, mid-turn threads, queued messages, check/job runs, pending permissions/questions/delegations, or running kernel) for `[self_update] idle_grace_secs`. `mode = "manual"` additionally requires `args0 reload`, and `--now` skips the idle wait. `POST /api/system/update` requires the admin token; paired devices may only read `GET /api/system/update`.
  3. When launching preview instances from thread worktrees (M8), point `--project` at an isolated disposable fixture repository under `${DATA_DIR}/preview-fixture`—never at the live `args0` working repo—so UI testing never mutates the host's `state.db` or worktrees.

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
- **M6 — Developer Persona, Profile Gate, Worktree Hydration & Code-Review Verdicts:**
  Per-repo `profile` (`research` | `dev`) with blocking UI Profile Gate when unset, always-on `AGENTS.md`/`CLAUDE.md` + `.args0/memory.md` context loading, `dev` defaults (`@Coder`, `@Planner`, cold `@Reviewer`, open `allowed_paths`, stack auto-detection), `[worktree]` build-cache hydration across thread and scratch worktrees, dual `code-review` verdict schema in `verdict_json`, and profile-driven UI/MCP progressive disclosure.
- **M7 — Deterministic Verification Checks (`[checks]`) & Inline Diff Review Basket:**
  Declarative `[[checks]]` commands run per worktree with live WebSocket log streaming, `tree_sha` staleness tracking, `check_list` / `check_run` MCP tools, pre-merge check strip, and clickable `file:line` review comment accumulation in `DiffViewer` ("Send N comments to `@Coder`").
- **M8 — Managed App Preview Services (`[[services]]`), Origin-Isolated Preview Proxy (`SEC-7`) & Safe Self-Hosting:**
  Per-worktree `[[services]]` supervisor (per-`AppState` node-local `ServiceManager` with `shutdown_all()`, `auto_start = false` default, process-group lifecycle + worktree-cleanup reaping, canonicalized worktree-contained `cwd`, ephemeral `${PORT}` allocation, HTTP/TCP health probing), **origin-isolated** daemon-wide HTTP/WS preview reverse proxy on a dedicated listener (`--preview-bind`, routing `/preview/{project_id}/{slug}/{service}/...` via a dynamic `PreviewTargetResolver`, never same-origin with the workbench UI, stripping workbench auth/cookie headers, setting `Cross-Origin-Opener-Policy` / `X-Content-Type-Options: nosniff` / `Referrer-Policy`, plus workbench CSP and `crates/args0-server/tests/security_preview.rs` per `SEC-7`), bearer-auth-gated service API & `project_id`-scoped WS `service_*` events (`SEC-1`/`SEC-2`/`SEC-5`), server-driven `preview_url` in the PWA, live log tailing + progressively disclosed `service_logs` MCP tool (`SEC-6`), and `scripts/rebuild-host.sh` for promoting merged `main` builds alongside disposable `${DATA_DIR}/preview-fixture` self-hosting.
- **M9 — Developer Git/PR Ergonomics, Fast Code Search & Worktree Terminal:**
  Human-triggered branch push, remote ahead/behind tracking, PR creation (`gh` / markdown export), adopt existing branch into a thread worktree, `Cmd+P` Quick Open + ripgrep file search (`/api/files/search`), and an optional worktree-scoped command/PTY drawer.
- **M10 — Unified Role Model Bindings, 3-Tier Orchestration & Quota-Aware Routing (`docs/role-model-routing.md`):**
  Decouple `Role` capabilities from `[[roles.models]]` (`ModelTier`: `light` / `standard` / `heavy`) with per-(conversation, role, binding) `SessionPool` keying, deterministic quota- and pacing-aware `resolve_role_binding` (plus pluggable `RouteScorer` seam), automatic cross-family `@Reviewer` selection, structured `SliceContract` + `request_escalation` bailout, and server-driven 3-tier orchestration (`Planner → Gate 0 + auto-rollback → Standard/Heavy escalation → 2-level Review`).
- **M11 — Cache-TTL-Aware Session Lifecycle & Token Hygiene (`docs/token-hygiene.md`):**
  Track per-session `last_turn_finished_at_ms` and `last_input_tokens` to enforce provider cache-TTL expiry guards (`Warn` / `AutoRotate` / `BlockAutoDispatch`), expire `WarmSessionAffinity` past TTL, bypass stale `session/load` reconnects, rotate oversized live sessions (`max_session_context_tokens`) with a Compact Handoff Packet, step `thinking_level` down on mechanical retries, enforce per-turn token/tool-call circuit breakers and lockfile read guards, pre-pack cold `@Reviewer` diffs, prune role/turn-scoped MCP schemas and persist `sent_ref_hashes`, coalesce queued user messages, and distill failing `[[checks]]` diagnostics (plus opt-in trivial-diff review bypass).
