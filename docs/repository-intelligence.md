# Repository intelligence and independent review

Implementation design following [the original entry-point specification](repo-entry-points.md). The phases below are proposed work. Phase numbers are delivery order. Each phase should leave the existing system usable and independently testable. Release gates control activation, so work on later phases can proceed while data accumulates.

## Implementation status

| Phase | Status | Notes |
|---|---|---|
| P0 | Implemented | `optimizer.entry_points.experiment`; `entry_point_observation` v1 with `outcome` (target basis, Recall@5/Precision@5, navigation/total calls, calls before edit); grouped `cohorts` plus `legacy_unobserved_turns` in the accuracy query; cohort table in OptimizerPanel. Latency is mean only; p50/p95 is deferred to P6. Renames count the new path only. |
| P1 | Implemented | `Role.review_strategy`, `optimizer.entry_points.review_strategy_allocation` (default off), `ReviewSlot` assigned from the invocation's declared reviewer order. Strategy changes only the card. Reviewer prepack takes budget priority and the card uses spare room. Corpus in `crates/args0-server/tests/fixtures/review_corpus`, answer key outside the root. `args0_core::review_eval` computes paired metrics from adjudicated dispositions; human dispositions persist in `review_dispositions` via `GET/POST /api/optimizer/review-dispositions`. Not yet: Scratch-worktree corpus variant. |
| P2 | Implemented | Persisted one-hop references with live overlays, Impact cards, lone Correctness summaries, and opt-in worker rows (`include_relation_rows`, default off). |
| P3 | Implemented, opt-in | Live batched `context_lookup` and navigation telemetry |
| P4 | Implemented, opt-in | Worker evidence on compact handoff and deterministic check summary labels |
| P5 | Implemented, opt-in | Background watermarked category-only sequence mining (`offload_discovery`), ranked top-20 API, and OptimizerPanel proposals table (no execution or packet changes) |
| P6 | Implemented | `args0_core::eval_promotion` with p50/p95 acquisition latency, conversation-clustered 95% CIs, comparable-cohort promotion-gate evaluation (`Promote` / `Hold` / `Block`), and time-bounded historical replay harness; `GET /api/optimizer/promotion-report` and OptimizerPanel Promotion Readiness & cohort p50/p95 UI. |

### Symbol and relation extraction

Extractor version 3 uses tree-sitter for Rust, TypeScript (including TSX, MTS and CTS), JavaScript (including JSX, MJS and CJS), Python and Go. Symbol spans use inclusive, one-based lines and keep nested declarations inside their enclosing spans. Imports point to each identifier’s line, including in multiline lists. Comments and string literals contribute no reference postings. A recovered syntax tree can still supply declarations and references around incomplete edits.

TOML, shell scripts and other unsupported extensions retain the lexical scanner. Changing the extractor version invalidates older relation snapshots. References indicate syntactic matches and do not establish call targets.

## Decisions

- **ADR-01** Optimise total cost and elapsed time through verified completion. Treat navigation calls, card hits and first-edit time as diagnostics. Reading a file to rule out a change can be valuable.
- **ADR-02** Share immutable repository facts. Select evidence independently by role. Preserve SEC-5 path exclusions and SEC-6 isolation for every packet, index, cache and tool. An isolated reviewer can use the task, explicit references, live tree and independently derived repository facts. Never supply uncited prior turns, worker usage weights, working sets, private notes or peer verdicts.
- **ADR-03** Keep the existing card cap (default 1,400 Unicode characters), overall packet limit and normal search access. Optional hints yield to instructions and authoritative review evidence. Use one bounded read-only tool for deeper investigation. No inference call on the retrieval path.
- **ADR-04** Preserve existing defaults and wire contracts. New experiments, review strategies, retrieval tooling and reuse are opt-in. A disabled entry-point configuration wins over experiment settings. No new external service. Persist derived state only under the project data directory. Apply settings through the existing config validation, API and web round trip.
- **ADR-05** Separate measured outcomes from predictions. Never train on a reviewer’s investigation trail. Historical replay uses only evidence available at task start. Label existing current-snapshot calibration as retrospective and keep it out of evaluation results.

## P0 — Trustworthy measurements and controlled exposure

**Owners in code** — core entry_points.rs and entry_points/working_set.rs, server dispatch.rs and repo_index.rs, store db.rs, web types.ts and OptimizerPanel.tsx.

1. Add a defaulted experiment config under optimizer.entry_points with an experiment ID and integer percentages for control and shadow (both zero initially, sum at most 100). Use a versioned SHA-256 over length-delimited experiment ID, stable project identity and conversation ID, modulo 100. Assign control first, then shadow, then active. Never use a random per-turn draw. Keep warm turns ineligible for cold cards. Persist assignment separately from actual exposure.
2. Control bypasses ranking. Shadow builds the same plan as active without injecting the card, reserving its budget or adding working-set handoff hints. Keep orientation, applicable instructions, checks, prepack and explicit references identical between control and shadow. No missing live review diff when only the card is disabled. Freeze rank weights per experiment cohort, or record the snapshot and weight version and stratify. Exclude experimental results from online retuning during a trial.
3. Carry an internal observation beside the plan through packet assembly and finalization. Measure elapsed time around all acquisition work including overlay Git calls, history, reads and ranking. Preserve existing build_ms. Count a card as delivered only if retained in the final optimized packet. Use structured retention information or verify the complete attachment at its intended location. Record partial, dropped, abstained, unavailable and disabled separately. Keep legacy metrics for delivered hints only. A shadow prediction must never count as an exposed hint.
4. Add a versioned optional result metadata object entry_point_observation. Store arm, experiment ID, role class, cold/warm, strategy, candidate mode, exposure, snapshot revision, acquisition_ms, candidate and delivered character counts, eligible target count, top-five intersections, navigation calls, total calls and nullable calls_before_edit. Reuse existing model, token, cost, check and timing records by result ID. Record missing observations as unknown. No raw command output or new prompt copies.
5. Worker targets are distinct policy-allowed per-turn changed paths independent of prediction, including added files and deletions. Exclude inherited dirty state. If the diff basis is ambiguous or unavailable mark unknown. Keep response mentions and reads separate. Recall@5 = distinct top-five changed matches / all eligible changed paths. Precision@5 uses actual returned top-five count. Empty target sets do not contribute to either edit metric. No observed edit means null calls_before_edit. Never score reviewers against worker edits.
6. Extend the existing accuracy query with grouped rows by experiment, arm, exposure, role, cold status and mode. Preserve date and conversation filters and deleted-result accounting. Show counts, denominators, recall, calls, latency and unknowns in the optimizer panel. Keep old records readable and label legacy mixed metrics. Compare assigned arms including abstentions. Report delivered-only metrics separately.

**Tests** — fixed assignment vectors, invalid percentages, unchanged control/shadow prompt bytes including compact handoffs, active card removed by optimizer, no edit, missing diff, two of seven targets, duplicate paths, unrelated citations, legacy/malformed metadata, deleted results and reviewer separation. Exercise both dispatch paths and offline config defaults.

## P1 — Independent review and a quality baseline

**Owners in code** — role configuration, review dispatch, reviewer_entry_points, build_review_card, security_isolation.rs.

Add optional review_strategy values current, correctness, impact and independent. Resolve explicit per-role override first. For an opted-in review group use stable declared reviewer order, never completion order. Assign correctness, impact, independent in order, then cycle. For a single reviewer use correctness plus a bounded impact summary when available. For unrelated dispatches without a group use the configured strategy or current. Record the resolved value.

- Current preserves the existing selection. Correctness focuses on changed contracts, error paths and deleted behaviour. Include old-side symbols for removals when available.
- Impact starts from changed identifiers and asks about unchanged consumers, configuration defaults, serialization, migrations and tests. When no relationships are available, give the review question without fabricated locations. Independent omits ranked locations, co-change history and suggested investigation order.
- All strategies receive identical task constraints and access to the live diff. Render the review prepack first within its budget, then use spare capacity for hints. Keep explicit truncation and omitted-file reporting. Never let the strategy reduce visible diff coverage. Preserve explicit historical comparisons and existing tree-matched check rules.
- Use the existing isolated_review decision in both dispatch paths. Do not read previous reviews to allocate strategies. Independent evidence gathering precedes any referee reconciliation.

Build a small checked-in fixture corpus with pre-change tree, patch, task, hidden expected defect IDs and evidence locations, plus clean controls. Include an unchanged deserializer, deleted public API, cross-crate caller, missing default, stale check, error path and clean refactor. Keep answer keys outside the indexed fixture root. Test packet differences and equal evidence in Scratch and shared Thread worktrees, including tiny budgets, missing snapshots and explicit references. Assert no history-only markers in packets or tool results.

For paired reviews of the same task and tree measure confirmed unique defects, false positives, joint misses and marginal discoveries. Compute overlap on observed unchanged reads excluding mandatory evidence. Missing traces or empty unions are unknown. Never infer a confirmed defect from a path mention. Use adjudicated fixture labels or explicit human dispositions. Compare joint misses within defect category and difficulty against the current strategy. Low overlap alone is not success.

## P2 — Repository relationships and impact selection

Extend RepoAnalysisSnapshot with a versioned optional relationship index built by RepoAnalysisManager during refresh. Rebuild incompatible snapshots in the background. Include extractor version and policy fingerprint in invalidation. Reuse IndexedFile symbols and AnalysisPathPolicy. Keep source bodies out of persisted indexes.

- Index exact identifier occurrences, import/module links and test references first. Store compact postings by identifier with file ID, line, relation kind and provenance. Stable symbol identity uses path, qualified name, kind and disambiguating span within a revision. Separate textual matches, syntactic imports, verified resolutions and historical co-changes. A lexical occurrence cannot establish a caller. Keep ambiguous matches visible as such.
- Bound indexing by existing file and byte caps, cap postings per common term and record overflow. Replace changed-file postings using the worker overlay semantics, including both sides of renames, deletions and untracked files. Validate revision and worktree ownership before use. On stale or incomplete analysis report coverage and abstain from unsupported claims.
- Query one reverse hop from changed old/new symbols. Deduplicate by path and span, exclude changed files for impact, prefer resolved references then imports then lexical evidence. Break ties by distinct matching symbols, path and line. Reserve room for an associated test where available. Never use usage history or Git co-change rankings for isolated review. Show reason, omitted count and limitations. For workers keep the strongest direct anchor and use spare rows for consumers and tests.
- Benchmark refresh time, snapshot bytes, peak memory and p50/p95 acquisition time on small and capped fixtures. No full repository scan per request. Add syntax-aware or compiler-backed resolution only after measuring ambiguous cases and incremental cost.

**Tests** — ambiguous names, unchanged consumer, test-only reference, deleted definition, rename, dirty overlay, stale revision, excluded file, symlink escape, oversized file, common-term overflow and deterministic ordering.

## P3 — Bounded context retrieval

Set `optimizer.entry_points.context_lookup_roles` to a list of role names (case insensitive) or `["*"]`. The default empty list disables the tool. Omitted role lists survive optimizer updates. The hub advertises the tool only to eligible roles. Remote worktrees return `unavailable`.

For a matched task, compare ordinary navigation calls with batched calls using `avg_navigation_calls` and `avg_context_lookup_calls` alongside completion quality. Count compact JSON characters of the additional tools/list entry (732 plus one separator). Each batch accepts 1–8 queries and defaults to 4000 output characters. The 256–12000 range is further limited by the optimizer output cap. When metadata alone cannot fit, results shrink to truncated statuses, then a truncation summary or the smallest valid JSON under exceptionally small caps.


Expose one opt-in context_lookup MCP tool through server mcp.rs. Use the same capability gate in discovery, direct invocation and forwarded calls. Derive project, role and worktree from the authenticated invocation. If the local tree cannot be verified return unavailable. Never fall back to another checkout.

Example request

```json
{"queries":[{"op":"impact","symbol":"EntryPointsConfig"},{"op":"tests","path":"crates/args0-core/src/config.rs"}],"max_chars":4000}
```

Support definitions, references, impact, tests and read in the first slice. A read requires a path and bounded span or symbol. Add changes relative to an authorised tree and patterns from similar declarations after the first slice is measured. Limit to eight queries, a 4,000 character default and a 12,000 character hard cap further bounded by configured tool output limits. Allocate fairly across queries. Return per-query status, revision, path, span, evidence kind, optional excerpt, omitted count and coverage flags. Preserve valid JSON and UTF-8. Return ambiguous matches without silently choosing one. Revalidate paths and content at read time. No command execution, arbitrary revision access or raw source persistence.

Test mixed success, stale spans, malicious paths, role denial even on direct calls, remote worktrees, budget boundaries and equivalence to fixture source. Compare batched versus ordinary navigation for tool calls, input tokens and elapsed time including tool schema overhead.

### Optional local language servers

The `lsp_servers` map defaults to empty and survives optimizer updates that omit it. To enable semantic lookup for Rust, configure a trusted local executable and grant the desired roles access to `context_lookup`.

```toml
[optimizer.entry_points.lsp_servers.rust]
command = "rust-analyzer"
args = []
extensions = [".rs"]
timeout_ms = 2500
```

For local `definitions`, `references` and `impact` queries with a unique indexed definition, the hub starts the first matching server in key order. It opens the live worktree text and requests a definition or references. Impact excludes the defining file. Successful queries carry `"provider": "lsp"` and share the normal response budget. Missing anchors, unmatched extensions, startup failures, protocol errors and timeouts silently fall back to the tree-sitter relation index. The per-query deadline covers startup through shutdown and defaults to 2500 ms (allowed range 100–30000 ms).

The hub accepts only local file locations inside the canonical worktree that pass the analysis path policy. It sorts and deduplicates by path and line. The child receives a limited environment without workbench credentials. These filters govern what the hub passes and returns. The executable itself runs with the hub user's filesystem permissions and can read project files or run project tooling. Enable it only for trusted projects and servers.

## P4 — Evidence reuse across worker sessions

Enable `[optimizer.entry_points] evidence_reuse = true` to capture up to 200 pointers per successful local worker turn. The project LRU limit `evidence_cache_max_bytes` defaults to 8 MiB (minimum 64 KiB). Hashes describe finalization-time bytes. Rotation prioritizes changed, moved and gone ranges over unchanged ranges within 1,200 characters. Unknown ranges contribute only to counts. Deleting a conversation deletes its pointers.

The `reused` label requires a passed or failed run on the same tree with the same check fingerprint. This covers command, working directory, timeout and configured environment, without probing toolchain versions or external state. Set `deterministic = false` on checks that depend on such inputs. Requested checks still run.

Use a bounded per-project cache of derived spans and relationships keyed by policy version, extractor version, relative path and content SHA-256. Store only evidence pointers with tree and originating turn in the conversation scope. On rotation validate against live bytes. Return changed, unchanged, relocated or unknown and fetch requested source from the current worktree. Never infer model knowledge from a hash match. Invalidate on policy change, deletion, scope change or mismatched content. Evict oldest unused entries under a configurable byte ceiling. No worker evidence pointers in reviewer scope.

Only reuse checks when existing check policy allows it and tree, command definition, toolchain, relevant environment and dependency inputs match. Unknown, external-state or nondeterministic inputs force a fresh check. Never skip a requested run. Test same-path edits, rename, changed dependencies, stale tools, cross-conversation isolation and cold review.

## P5 — Continuous deterministic offload discovery

Run a watermarked background pass on completed result metadata outside dispatch. Normalise recognised calls to operation categories such as status, diff, search, range read, test discovery and diagnostic parsing. Ignore opaque commands. Aggregate bounded sequences of two to four operations by repository, role and session type. Use an idempotent result watermark with atomic aggregate updates. Respect deletion policy and avoid double counting archived telemetry. Store counts and cost aggregates without command strings, source, secrets or raw arguments.

Rank opportunities by observed frequency times expected avoided model and tool cost minus added prefix, computation and recovery costs. Show missing cost inputs as unknown and keep estimated savings separate from measured deltas. Surface counts, evidence window, candidate replacement, quality metrics and rollback switch in OptimizerPanel. Start with repeated status/diff and search-then-read sequences. Compare output equivalence in shadow against the same tree. Only reviewed, allowlisted adapters may graduate to opt-in execution. Novel patterns produce proposals only. Never replay mined shell commands.

Test interrupted refresh, duplicate result ingestion, missing token data, redaction, disabled adapters, policy changes and failed equivalence. Verify repeat analysis is idempotent.

## P6 — Evaluation and promotion

Replay historical tasks against their original base, original explicit references and time-bounded Git history. Exclude future commits, subsequent turns, answer keys and calibration examples from evaluation. Split by conversation and time. If a base cannot be reconstructed, report it as skipped. Pair fixture runs by model, provider, repository and task. Include all assigned conversations in live comparisons. Count retries and corrective turns through acceptance. If acceptance or verification is unavailable, label the outcome unknown.

Before enabling a new default, publish sample counts, uncertainty intervals clustered by conversation, p50/p95 latency, total cost per verified outcome, first-check pass rate, rework, confirmed defect recall, clean-control false positives and joint misses. Compare against control within comparable cohorts. Require zero isolation failures, no lost known critical defects and no evidence of worse quality. Inconclusive evidence keeps the feature opt-in. Proposed experimental goals are 30% fewer cold navigation calls, 25% fewer acquisition tokens and 15% lower cost per accepted task. These are hypotheses. Disable an adapter or strategy independently on regression.

## Delivery checks

For each phase run targeted tests first, then the affected crate suites (cargo test -p args0-core, cargo test -p args0-store, cargo test -p args0-server as applicable), including the security_isolation integration suite for packet or tool changes. Run web type checking and relevant Vitest tests for UI changes using the package scripts. Report changed contracts, commands, results, unavailable checks and remaining phases. Keep code changes reviewable by phase. Do not commit or change defaults as part of the handoff.
