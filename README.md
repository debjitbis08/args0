# args[0]

**args[0]** is an open-source, single-binary Rust + SolidJS multi-agent research and engineering workbench powered by the **Agent Client Protocol (ACP)**. It lets you orchestrate coding agents such as Antigravity (`agy`), Claude Code, and Codex against a local repository using your existing CLI logins and subscriptions.

Right now, **args[0]** is best suited for iterative research, ML/scientific experimentation, and verification-heavy engineering workflows that benefit from isolated worktrees, structured records, Python kernel inspection, and cold independent review. Longer term, it may evolve into a general-purpose coding harness.

## Features

- **`@Role` Dispatch & `#ID` Context Packets**: Route targeted tasks to configured roles (`@Proposer`, `@Runner`, cold `@Referee`, etc.) with curated `#ID` message references and approval-gated delegation.
- **Shared Thread Worktrees & Merge Review**: Worker roles in a thread collaborate in a shared managed Git worktree (`thread-<id>`, or per-role if configured) with per-turn diff capture, cold `@Referee` scratch snapshots, and a Review Console for syncing, squashing, merging to `main`, and cleaning up worktrees.
- **Research Ledger & Sealed Artifacts**: Store structured verdicts, records, citations, knowledge entries, and SHA-256 verified artifact manifests in SQLite.
- **Python COW Kernel & MCP Bridge**: Inspect variables via copy-on-write Python kernel forks and expose role-scoped MCP tools to agents.
- **Deterministic Checks & Inline Review**: Declare `[[checks]]` (e.g. `cargo test --workspace`) in `.args0/config.toml`; run them per worktree with live log streaming and `tree_sha` freshness tracking from the Review Console or via the `check_list` / `check_run` MCP tools, then leave `file:line` comments in any diff and send them to `@Coder` in one batch.
- **Integrated Workspace UI**: Browse/edit repository files (Read/Quick mode or CodeMirror 6), render CommonMark + KaTeX math, and switch between coding themes.
- **Away mode** lets agents make routine, reversible decisions independently. Select **Away** in the top bar to turn it on for the whole project. It applies immediately: running turns are notified, and pending agent questions are answered automatically. Agents can still ask essential questions, and required approvals remain in effect. The setting defaults to off and is stored in the project's local state database, not in `.args0/config.toml`.

## Prerequisites

- Rust toolchain (`cargo`)
- Node.js and `pnpm` (to build the embedded web UI)
- Git
- One or more ACP-compatible agent CLIs (`agy`, `claude-agent-acp`, or `codex-acp`)

## Quick Start

1. Build the frontend assets (embedded into the Rust server binary at compile time):

   ```bash
   pnpm --dir web install
   pnpm --dir web build
   ```

2. Initialize and start the workbench server for a target repository:

   ```bash
   cargo run --release -p args0-server -- init --project /path/to/repo
   cargo run --release -p args0-server -- serve --project /path/to/repo
   ```

3. Open `http://127.0.0.1:7420` in your browser.

## Installing and Updating a Long-Running Host

For day-to-day use, run an installed binary rather than `cargo run`:

```bash
scripts/rebuild-host.sh            # build `main` in a clean checkout, install ~/.local/bin/args0
~/.local/bin/args0 serve --root ~/code   # your own flags; they never need to live in the repo
```

After that, just re-run `scripts/rebuild-host.sh` whenever `main` moves. The script replaces the
binary atomically and runs `args0 reload`. The running daemon validates the new file and
re-execs it with the same `serve` arguments once nothing is in flight. "In flight" covers agent
runs, queued messages, checks/jobs, pending prompts and a live Python kernel. Configure it in
`~/.config/args0/config.toml`:

```toml
[self_update]
mode = "auto"          # auto | manual (restart only on `args0 reload`) | off
poll_secs = 30         # also notice installs made without `args0 reload` (0 = notify only)
idle_grace_secs = 30   # required continuous idle time before restarting
```

`args0 reload --status` shows what a pending update is waiting for. `args0 reload --now` restarts
without waiting.

## Project Layout

- `crates/` — Rust workspace crates (`args0-core`, `args0-store`, `args0-acp`, `args0-kernel`, `args0-server`)
- `web/` — SolidJS + TypeScript + Vite web interface
- `kernels/` — Python kernel runtime helpers
- `DESIGN.md` — Architecture and design notes

## License

Licensed under the [BSD-3-Clause](LICENSE) license.
