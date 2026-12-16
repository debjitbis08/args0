//! Recognizes agent shell permission requests that only run a read-only `git` command, so
//! the hub can approve them without a user prompt. Agents inspect the repo with plain git
//! (no extra MCP tool schemas in every prompt); this removes the approval round trip for the
//! harmless subset while anything that mutates state, runs a configured program (pager,
//! external diff, `-c` overrides) or uses shell syntax keeps prompting.

use serde_json::Value;

/// Keys agent CLIs use for a shell command in `rawInput` (claude-code `command`,
/// codex `command` string or argv, agy `CommandLine`).
const COMMAND_KEYS: &[&str] = &["command", "CommandLine", "commandLine", "cmd", "Command"];

/// Subcommands that only read repository state with any argument (subject to the
/// option deny-list below).
const READONLY_SUBCOMMANDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "blame",
    "rev-parse",
    "rev-list",
    "ls-files",
    "ls-tree",
    "cat-file",
    "merge-base",
    "describe",
    "shortlog",
    "grep",
    "name-rev",
    "show-ref",
    "diff-tree",
    "diff-index",
    "diff-files",
    "whatchanged",
    "check-ignore",
];

/// Long options that write files or run user-configurable programs, rejected for any
/// subcommand, including git's unambiguous abbreviations (`--out=` for `--output`).
const DENIED_LONG_OPTIONS: &[&str] = &[
    "--output",
    "--ext-diff",
    "--textconv",
    "--filters",
    "--open-files-in-pager",
    "--upload-pack",
];

/// Short options rejected in any form, including attached values (`-Ovim`).
const DENIED_SHORT_OPTIONS: &[&str] = &["-O"];

fn is_denied_option(arg: &str) -> bool {
    if let Some(long) = arg.strip_prefix("--") {
        let name = long.split('=').next().unwrap_or(long);
        return !name.is_empty() && DENIED_LONG_OPTIONS.iter().any(|d| d[2..].starts_with(name));
    }
    DENIED_SHORT_OPTIONS.iter().any(|d| arg.starts_with(d))
}

/// Global options (before the subcommand) that are safe; all others are rejected
/// (notably `-c`, `--config-env`, `--exec-path`, `--git-dir`, `--work-tree`, `-p`).
const SAFE_GLOBAL_FLAGS: &[&str] = &["--no-pager", "--no-optional-locks", "-P", "--literal-pathspecs"];

/// True when an ACP permission request is a shell call running a single read-only git command.
pub fn is_readonly_git_tool_call(tool_call: &Value) -> bool {
    if crate::mcp::mcp_tool_identity(tool_call).is_some() {
        return false;
    }
    let raw = tool_call.get("rawInput").or_else(|| tool_call.get("raw_input"));
    let Some(raw) = raw else { return false };
    let argv = command_argv(raw).or_else(|| raw.get("action").and_then(command_argv));
    argv.is_some_and(|argv| is_readonly_git_argv(&argv))
}

/// Extracts the argv of a shell command from a raw tool input, unwrapping `sh -c <script>`.
fn command_argv(raw: &Value) -> Option<Vec<String>> {
    let value = COMMAND_KEYS.iter().find_map(|k| raw.get(*k))?;
    match value {
        Value::String(s) => split_command(s),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|v| v.as_str().map(ToString::to_string))
                .collect::<Option<_>>()?;
            let shell = parts.first().map(|p| p.rsplit('/').next().unwrap_or(p));
            match (shell, parts.len()) {
                (Some("bash" | "sh" | "zsh"), 3) if matches!(parts[1].as_str(), "-c" | "-lc") => {
                    split_command(&parts[2])
                }
                (Some("bash" | "sh" | "zsh"), _) => None,
                _ => Some(parts),
            }
        }
        _ => None,
    }
}

/// Splits a shell command into words, refusing anything beyond plain words and quotes:
/// separators, pipes, redirects, substitutions, escapes, variables and newlines all yield `None`.
fn split_command(cmd: &str) -> Option<Vec<String>> {
    if cmd.chars().any(|c| matches!(c, ';' | '&' | '|' | '<' | '>' | '`' | '$' | '\\' | '\n' | '\r' | '(' | ')' | '{' | '}')) {
        return None;
    }
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in cmd.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        words.push(cur);
    }
    Some(words)
}

fn is_readonly_git_argv(argv: &[String]) -> bool {
    let mut it = argv.iter().map(String::as_str);
    if it.next().map(|p| p.rsplit('/').next().unwrap_or(p)) != Some("git") {
        return false;
    }
    let mut rest: Vec<&str> = it.collect();
    // Global options before the subcommand.
    let sub = loop {
        let Some(first) = rest.first().copied() else { return false };
        if first == "-C" {
            if rest.len() < 2 {
                return false;
            }
            rest.drain(..2);
        } else if SAFE_GLOBAL_FLAGS.contains(&first) {
            rest.remove(0);
        } else if first.starts_with('-') {
            return false;
        } else {
            rest.remove(0);
            break first;
        }
    };
    let args = rest;
    if args.iter().any(|a| is_denied_option(a)) {
        return false;
    }
    if READONLY_SUBCOMMANDS.contains(&sub) {
        return true;
    }
    match sub {
        // Listing only: any non-flag argument would create/rename a branch.
        "branch" => args.iter().all(|a| {
            matches!(
                *a,
                "--show-current" | "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose" | "--list" | "-l"
            )
        }),
        "remote" => args.iter().all(|a| matches!(*a, "-v" | "--verbose")),
        "stash" => matches!(args.first(), Some(&"list") | Some(&"show")),
        "worktree" => args.first() == Some(&"list"),
        "tag" => args.iter().all(|a| matches!(*a, "-l" | "--list")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claude(cmd: &str) -> Value {
        json!({"title": format!("`{cmd}`"), "kind": "execute", "rawInput": {"command": cmd, "description": "x"}})
    }

    #[test]
    fn approves_plain_readonly_git_across_clis() {
        for cmd in [
            "git status",
            "git status --short",
            "git diff --stat main",
            "git log --oneline -n 5",
            "git log --format='%h %s' -- src/lib.rs",
            "git diff --no-ext-diff --output-indicator-new=+ HEAD",
            "git -C crates/foo show HEAD~1:Cargo.toml",
            "git --no-pager blame -L 10,20 src/main.rs",
            "git rev-parse --abbrev-ref HEAD",
            "git branch --show-current",
            "git branch -a",
            "git stash list",
            "/usr/bin/git ls-files",
        ] {
            assert!(is_readonly_git_tool_call(&claude(cmd)), "{cmd}");
        }
        // codex argv (direct and via `bash -lc`), guardian action, agy CommandLine.
        assert!(is_readonly_git_tool_call(&json!({"kind": "execute", "rawInput": {"command": ["git", "diff", "HEAD"]}})));
        assert!(is_readonly_git_tool_call(&json!({"kind": "execute", "rawInput": {"command": ["/bin/bash", "-lc", "git log -3"]}})));
        assert!(is_readonly_git_tool_call(&json!({"kind": "think", "rawInput": {"action": {"command": "git status"}}})));
        assert!(is_readonly_git_tool_call(&json!({"kind": "execute", "rawInput": {"CommandLine": "git diff --cached"}})));
    }

    #[test]
    fn rejects_mutating_configurable_or_compound_commands() {
        for cmd in [
            "git commit -m x",
            "git push",
            "git checkout main",
            "git reset --hard",
            "git stash",
            "git stash pop",
            "git branch new-branch",
            "git branch -D old",
            "git tag v1",
            "git remote add x y",
            "git -c core.pager=sh log",
            "git -c diff.external=evil diff",
            "git --git-dir=/tmp/x log",
            "git -p log",
            "git diff --output=/tmp/x",
            "git diff --output /tmp/x",
            "git diff --ext-diff",
            "git log -p --textconv",
            "git grep -O foo",
            "git grep -Ovim foo",
            "git diff --out=/tmp/x",
            "git diff --ext",
            "git grep --open foo",
            "git cat-file --filters HEAD:x",
            "git grep --open-files-in-pager=vim foo",
            "git status; rm -rf /",
            "git status && git push",
            "git log | sh",
            "git log > out.txt",
            "git log $(whoami)",
            "git log `id`",
            "git show 'unterminated",
            "git log\nrm x",
            "cd /tmp && git status",
            "GIT_PAGER=sh git log",
            "gitx status",
            "git",
        ] {
            assert!(!is_readonly_git_tool_call(&claude(cmd)), "{cmd}");
        }
        // Wrapped shells with extra args, other shells' flags, and non-shell tools.
        assert!(!is_readonly_git_tool_call(&json!({"rawInput": {"command": ["bash", "-c", "git status", "x"]}})));
        assert!(!is_readonly_git_tool_call(&json!({"rawInput": {"command": ["bash", "script.sh"]}})));
        assert!(!is_readonly_git_tool_call(&json!({"title": "git status", "kind": "execute"})));
        // An MCP tool call whose input happens to carry a `command` is not a shell call.
        assert!(!is_readonly_git_tool_call(&json!({
            "rawInput": {"server": "other", "tool": "run", "command": "git status"}
        })));
    }
}
