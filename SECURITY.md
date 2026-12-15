# args0 — Security Model, Invariants & Verification Suite

`args0` is a **dispatch-first** multi-agent workbench. Unlike a read-only code viewer, an authenticated `args0` client can trigger ACP coding agents (`agy`, `claude-code`, `codex`), approve tool permissions, execute Python kernel cells, edit files, and merge Git worktrees. **Compromising an `args0` control plane is equivalent to remote code execution (RCE) as the host OS user.**

This document defines the threat model, formal security invariants (`SEC-1` through `SEC-8`), proof obligations, and the concrete automated security test suite required before exposing `args0` beyond `127.0.0.1` (over Tailscale, Cloudflare Tunnel, reverse proxies, or a future relay).

---

## 1. Threat Model & Trust Boundaries

### Trust Zones
1. **Localhost (`127.0.0.1` / `::1`):** Single-user desktop access. Still vulnerable to **malicious browser tabs** via **DNS rebinding** and **Cross-Site WebSocket Hijacking (CSWSH)** if `Host`/`Origin` checks are missing.
2. **Private Overlay (Tailscale / WireGuard / LAN):** Network-layer authentication, but other devices or users on a shared LAN/Tailnet must not gain unauthenticated agent execution.
3. **Public Tunnel / Reverse Proxy (Cloudflare Tunnel, Caddy, ngrok):** Exposed to the public internet; must withstand unauthenticated scanning, brute-force pairing attempts, CSRF/CSWSH, and stolen-cookie/XSS attacks.
4. **Multi-Project & Preview Services:** Multiple repositories hosted by one daemon, plus untrusted dev preview apps (`/preview/...`). A bug or XSS in a previewed app must **never** escalate to the `args0` control plane.
5. **Optional Relay (`args0-relay`, future):** Untrusted network intermediary; must not be able to read source code, diffs, prompts, or inject commands.

### Out of Scope (Non-Goals for v1)
- Multi-tenant OS sandboxing between untrusted *local* Linux/macOS users sharing one `args0` process.
- Protecting against an attacker who already has shell access as the host OS user.

---

## 2. Current Baseline Audit (Implemented vs. Gaps)

### Already Implemented
- **Workspace path containment:** `resolve_safe_path` in `crates/args0-acp/src/files.rs` blocks `..` traversal and escapes outside the target repo/worktree.
- **Backup filename validation:** `validate_backup_filename` in `crates/args0-store/src/backup.rs` restricts backup operations to safe filenames.
- **Per-session MCP bearer tokens:** `crates/args0-server/src/mcp.rs` issues 256-bit random tokens per live ACP session and binds them to role capability flags.
- **RunnerNode token verification:** `verify_runner_token` (`crates/args0-core/src/config.rs`, used in `crates/args0-server/src/runner/daemon.rs`).
- **Worktree hydration hygiene:** `check_ignored_paths` prevents hydrated symlinks/caches from leaking into Git diffs/commits.
- **Cold-reviewer isolation:** `SessionMode::Fresh` + `scratch` worktree prevents `@Reviewer` / `@Referee` from seeing private worker thread history.

### Known Gaps (Must Close Before Remote Exposure)
1. **Permissive CORS:** `crates/args0-server/src/api.rs` currently attaches `CorsLayer::permissive()`, allowing any browser origin to issue cross-origin requests against a running local or remote daemon.
2. **No HTTP/WebSocket client authentication:** Control-plane routes (`/api/*`, `/ws`) have no bearer-token or pairing middleware.
3. **No `Host` / `Origin` DNS-rebinding or CSWSH guard:** Any webpage opened in the user's browser can currently connect to `ws://127.0.0.1:7420/ws` and dispatch agents.
4. **Single-project `AppState`:** Multi-project isolation boundaries (`project_id` scoping) are not yet implemented.
5. **Preview proxy origin isolation (M8):** *Addressed in M8* — `/preview/{project_id}/{slug}/{service}/...` is served only on a dedicated preview listener (`--preview-bind`, default `127.0.0.1:7422`), see `SEC-7`.

---

## 3. Formal Security Invariants & Proof Obligations

Every invariant below has a **required property** and a **proof obligation** (the automated evidence required in CI to claim the invariant holds).

### `SEC-1`: Default-Deny Remote Authentication Gate
- **Invariant:** Every HTTP endpoint and WebSocket upgrade—*except* the explicit public surface below—MUST reject unauthenticated requests with `401 Unauthorized` whenever:
  - the server is bound to a non-loopback interface, **or**
  - the request arrives via a non-loopback `Host`, `X-Forwarded-Host`, `Forwarded`, or `X-Forwarded-For` header (e.g., tunnel/proxy forwarding to `127.0.0.1`), **or**
  - `--require-auth` is enabled.
- **Permitted Public Surface (Unauthenticated):**
  - `GET /api/health` — when auth is required and the caller is unauthenticated, returns only `{ ok, version, web_embedded, auth_required, multi_project }` with no host paths, project names, or ACP probes.
  - `GET /api/auth/status` — when auth is required and the caller is unauthenticated, returns only `{ auth_required, authenticated: false, principal: null, multi_project }` with no project IDs/names, host paths, device details, or secrets (`default_project_id` and non-null `principal` are only included when authenticated or when auth is not required).
  - `POST /api/pair/exchange` — rate-limited single-use pairing code exchange.
  - Static PWA shell assets.
- **Proof Obligation:** Exhaustive router-introspection test verifying that **every** registered `/api/*` and `/ws` route outside the permitted public surface returns `401` without a valid token (prevents newly added routes from accidentally bypassing auth), and verifying the minimal unauthenticated response contracts for `GET /api/health` and `GET /api/auth/status`.

### `SEC-2`: DNS-Rebinding, CSRF & Cross-Site WebSocket Hijacking (CSWSH) Defense
- **Invariant:**
  1. `CorsLayer::permissive()` is forbidden. Only explicitly configured origins (default: same-origin + configured PWA origins) are allowed.
  2. Every request MUST pass a **`Host` header allowlist** (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`, plus explicitly configured external hostnames / `*.ts.net` if enabled). Unknown `Host` headers return `403 Forbidden`.
  3. Every WebSocket upgrade (`/ws`) and every state-mutating HTTP request (`POST`, `PUT`, `PATCH`, `DELETE`) MUST validate the `Origin` header against the allowlist (rejecting missing/mismatched `Origin` on browser-originated requests with `403 Forbidden`).
- **Proof Obligation:** Integration test suite simulating DNS-rebinding (`Host: attacker.com`), CSRF (`POST` with `Origin: https://evil.example`), and CSWSH (`GET /ws` upgrade with `Origin: https://evil.example`)—all must fail before reaching handlers.

### `SEC-3`: Cryptographic Token Hygiene & Constant-Time Verification
- **Invariant:**
  1. Device tokens and pairing codes are generated from OS CSPRNG (`getrandom` / `rand::rngs::OsRng`) with **>= 256 bits** of entropy for device tokens.
  2. Device tokens are stored **hashed at rest** (SHA-256 or BLAKE3) in `~/.local/share/args0/devices.toml` (file mode `0600` on Unix); plaintext tokens are never persisted on the server.
  3. Token comparison MUST be **constant-time** (e.g., `subtle::ConstantTimeEq` over fixed-length digest bytes).
  4. Tokens MUST NOT be logged by `tracing`, error messages, or audit trails.
  5. WebSocket auth SHOULD use short-lived single-use tickets (`POST /api/ws-ticket` -> 30s TTL) or `Sec-WebSocket-Protocol` rather than putting long-lived bearer tokens in query strings (`?token=...`) where reverse proxies log them.
- **Proof Obligation:** Unit tests for constant-time digest comparison, `devices.toml` file-mode (`0600`) and no-plaintext assertion, and log-capture test verifying zero token substrings appear in `tracing` output across normal + error paths.

### `SEC-4`: Safe Device Pairing & Revocation
- **Invariant:**
  1. `args0 pair` creates a **single-use**, **short-lived** (default TTL <= 5 minutes) pairing code.
  2. Exchanging a pairing code (`POST /api/pair/exchange`) atomically consumes/burns it so concurrent or replay requests fail with `401`.
  3. `POST /api/pair/exchange` is **rate-limited** (e.g., <= 5 attempts / minute / IP, global lockout or exponential backoff on repeated failures).
  4. Revoking a device (`args0 device revoke <id>` or UI) immediately invalidates its token on subsequent HTTP requests **and actively closes** any open WebSocket connections belonging to that device.
- **Proof Obligation:** Concurrency test (N parallel exchange requests for the same pairing code -> exactly 1 succeeds), expiry test (mock clock / short TTL), rate-limit `429` test, and live-WS-disconnect-on-revocation test.

### `SEC-5`: Workspace & Multi-Project Isolation
- **Invariant:**
  1. File, diff, worktree, backup, and artifact APIs MUST canonicalize and enforce containment within the target project's repo/worktree root—blocking `../`, null bytes, URL-encoded traversal (`%2e%2e`), and **symlinks pointing outside the root** (except explicitly configured read-only Tier-2 CAS links).
  2. In multi-project mode (`/api/p/:project_id/...`), every handler resolves state strictly from `:project_id`. Cross-project IDOR (e.g., passing a `conversation_id`, `run_id`, `worktree_slug`, or `blob_hash` belonging to Project B into Project A's endpoint) MUST fail with `404`/`403`.
- **Proof Obligation:** Property/fuzz tests over adversarial path inputs (symlinks, nested `..`, Windows/Unix separators, non-UTF8/null bytes) + multi-project IDOR integration tests with two live `AppState` instances.

### `SEC-6`: Role Capability & Cold-Reviewer Isolation
- **Invariant:**
  1. Embedded MCP tools (`kernel_*`, `ledger_record`, `artifact_*`, `delegate_to_role`) MUST enforce role capability flags server-side; an agent calling an unauthorized tool receives a hard error regardless of prompt injection.
  2. Delegating to a `Fresh` / reviewer role MUST NOT pass parent thread history, and MUST enforce `max_delegation_depth` and cycle detection.
- **Proof Obligation:** Negative MCP dispatch tests (unauthorized role invokes `delegate_to_role` / `kernel_exec` / `ledger_record` -> rejected) and packet-assembly snapshot test proving zero parent-turn leakage into cold reviewer packets.

### `SEC-7`: Preview Proxy Origin Isolation (M8)
- **Invariant:** Managed preview services (`[services]`) MUST NOT run on the same web origin (scheme + host + port) as the `args0` workbench UI, OR the workbench MUST NOT store credentials accessible to same-origin scripts/cookies on the preview path.
  - *Recommended mechanism:* Serve previews on a distinct origin (e.g., dedicated port or subdomain `<slug>.preview.<host>`) **and** set strict CSP (`default-src 'self'`, no inline eval) on the workbench UI.
- **Proof Obligation:** Integration test verifying that requests to preview endpoints do not receive workbench auth cookies, cannot access `/api/*` via CORS from the preview origin, and include isolation headers (`Cross-Origin-Opener-Policy`, `X-Content-Type-Options: nosniff`).
- **Implementation (M8):**
  - The preview proxy (`crates/args0-server/src/preview.rs`) runs only on the `--preview-bind` listener (disable with `--no-preview` / `--preview-bind none`; `--preview-base-url` overrides the advertised origin for Tailscale/self-hosted proxies). `serve` refuses a preview bind/origin equal to the workbench one and drops from `--allow-origin` / `ARGS0_ALLOWED_ORIGINS` both the advertised preview origin and *every* origin on the preview listener's port (so `127.0.0.1`, `localhost` or LAN/tailnet aliases of the real listener stay untrusted under `--preview-base-url`). The workbench returns `404` for `/preview/...` (including the SPA fallback), and the PWA service worker's navigation fallback denylists `/preview`, `/api` and `/ws`.
  - Targets resolve through `PreviewTargetResolver(project_id, slug, service)` → loopback `SocketAddr` only; mismatched `project_id`, unknown/stopped services and non-loopback targets are `404`.
  - Inbound `Cookie`, `Authorization`, `Proxy-Authorization`, `X-Args0-Token` and the entire client-supplied `Forwarded` / `X-Forwarded-*` / `X-Real-IP` family are stripped (HTTP and WebSocket upgrades); trusted `X-Forwarded-Host`/`-Proto` come only from the configured preview origin, never from the inbound `Host`; upstream `Set-Cookie` is dropped (cookies ignore ports, so a preview app could otherwise plant cookies on the workbench host). Upstream sees the path with the mount prefix stripped plus `X-Forwarded-Prefix`; root-relative redirects are rewritten under the prefix. Tokens never appear in preview URLs (the PWA only opens server-generated `/preview/...` URLs with no query or fragment). Services and checks never inherit `ARGS0_API_TOKEN` / `ARGS0_MCP_TOKEN`, the `--auth-token-env` variable, or any variable whose value is the API token.
  - Lifecycle: service starts re-validate the definition against the live config under the registry lock, and restart re-resolves it after the stop completes, so removed/redefined services are never resurrected. Process groups are signalled via `killpg` with errors surfaced, and termination is verified after SIGKILL; worktree removal is refused (`409` / skipped) unless every service process group is verified gone.
  - Preview responses always carry `Cross-Origin-Opener-Policy: same-origin`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer` (overriding upstream values). Workbench responses carry `default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'` (no `unsafe-eval`, no inline scripts) plus `style-src 'self' 'unsafe-inline'`, which the bundled PWA needs for Solid/KaTeX/CodeMirror inline styles.
  - Service control endpoints are bearer-auth gated; `service_*` / `services_*` WS events and the `services_config` / `active_services` snapshot fields are withheld from unauthenticated sockets (fail closed).

### `SEC-8`: End-to-End Encrypted Control Plane Blindness (First-Class Requirement)
- **Invariant:** Whenever `args0` traffic traverses a hosted or self-hosted Control Plane / Relay, the Control Plane MUST be **cryptographically blind** to all repository and conversation content:
  1. **Zero-Knowledge Key Hierarchy:** Each user holds a client-side **Root Identity Key** (derived/backed up via recovery phrase or WebAuthn PRF; **never** transmitted to the Control Plane). Each device (phone, laptop, GPU node) generates a local Ed25519 signing key + X25519 keypair, signed by the user's Root Key (or verified out-of-band via QR / Safety Number on first pair) to prevent Control Plane MITM key-substitution.
  2. **Forward-Secret Transport Envelope:** Each Phone ↔ Node session establishes ephemeral X25519 + HKDF-SHA256 session keys and encrypts all RPC/WebSocket frames with **AEAD** (`AES-256-GCM` in WebCrypto / `ChaCha20-Poly1305`) using strict monotonic nonces and replay windows.
  3. **Strict Plaintext Boundary:** The Control Plane may only observe routing metadata (`user_id`, `machine_id`, opaque `project_id`, timestamp, ciphertext length) and opt-in numeric analytics rollups (token counts, cache hit rates, verdict enum counts). Source code, file paths, prompts, diffs, tool outputs, and ledger text MUST never appear in plaintext on the Control Plane.
  4. **Blind Push Notifications:** Web Push / APNs / FCM payloads MUST contain only generic opaque wake-up metadata (e.g., `type: "attention_required"`, `machine_id`)—never prompt text, file names, or code snippets.
  5. **Offline & Self-Hosted Parity:** `args0 serve --local` MUST operate with zero outbound network calls and zero account requirements.
- **Proof Obligation:**
  - Relay MITM / wire-capture test verifying: (a) Control Plane sees zero plaintext substrings from prompts, diffs, or file contents; (b) 1-bit ciphertext tamper fails AEAD decryption; (c) replayed frames are rejected; (d) a malicious Control Plane substituting a rogue device public key is rejected by signature/fingerprint verification; and (e) push notification payloads contain zero prompt/code/path substrings.

---

## 4. Concrete Security Test Suite Plan

All security tests live in dedicated test targets so they can be run independently in CI (`cargo test --test 'security_*'`):

| Test File | Invariants Covered | Key Adversarial Scenarios |
|---|---|---|
| `crates/args0-server/tests/security_auth_gate.rs` | `SEC-1`, `SEC-3` | Enumerates all routes; asserts `401` unauthenticated; asserts `401` on malformed/expired/revoked tokens; asserts `0600` perms and hashed storage in `devices.toml`; asserts zero token leakage in `tracing` logs. |
| `crates/args0-server/tests/security_origin_rebinding.rs` | `SEC-2` | Spoofed `Host: evil.com` on loopback; `Origin: https://evil.com` on `POST /api/*` and `GET /ws`; preflight `OPTIONS` rejected for untrusted origins; verifies `CorsLayer::permissive()` is absent. |
| `crates/args0-server/tests/security_pairing.rs` | `SEC-4` | 20 concurrent `/api/pair/exchange` calls on one code (exactly 1 wins); expired code rejected; brute-force triggers `429`; revoking device forcibly closes active WebSocket. |
| `crates/args0-server/tests/security_isolation.rs` | `SEC-5`, `SEC-6` | Symlink escape outside repo/worktree; `../` + URL-encoded traversal; cross-project IDOR (`project A` endpoint with `project B` IDs); unauthorized MCP tool calls; cold-reviewer packet zero-leakage check. |
| `crates/args0-server/tests/security_preview.rs` | `SEC-7`, `SEC-5` | Preview response headers; cross-origin fetch/preflight/WS from preview origin to `/api/*` and `/ws` blocked (even if allow-listed); `Cookie`/`Authorization`/`X-Args0-Token` stripped (HTTP + WebSocket); `Set-Cookie` dropped; workbench CSP without `unsafe-eval`; no `/preview/...` on the workbench origin; `404` on mismatched `project_id` / non-loopback targets; end-to-end supervised service proxied and reaped on stop and daemon shutdown. *(implemented)* |
| `crates/args0-server/tests/security_relay_e2e.rs` | `SEC-8` | Plaintext absence in Control Plane wire capture; 1-bit flip tamper rejection; frame replay rejection; malicious Control Plane public-key substitution (MITM) rejection; blind push-payload zero-leakage check; offline `--local` zero-egress check. |

---

## 5. Continuous Verification & Release Gate

Before tagging any release that advertises remote or multi-project access:
1. **Automated Security Suite:** `cargo test --workspace --test 'security_*'` passes with zero skipped tests.
2. **Dependency & Supply-Chain Audit:** `cargo audit` (RustSec advisories) and `pnpm audit --prod` (PWA dependencies) pass with no unacknowledged high/critical advisories.
3. **Static Guardrails:**
   - CI grep check fails if `CorsLayer::permissive()` appears anywhere in `crates/args0-server/src/`.
   - New routes added to `api.rs` are automatically caught by the `SEC-1` route-table test if they bypass auth.
4. **Threat-Model Review:** Any change touching `api.rs` middleware, `mcp.rs`, `files.rs`, `runner/`, or `web/` auth storage requires a cold `@Reviewer` pass citing this document.
