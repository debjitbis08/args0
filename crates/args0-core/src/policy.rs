use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PathPolicyStatus {
    Allowed,
    OutsideAllowed,
    Ignored,
}

/// Normalizes a relative path into slash-separated segments without leading `./`.
pub fn normalize_rel_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let trimmed = replaced.trim().trim_start_matches("./");
    trimmed.trim_start_matches('/').to_string()
}

/// Zero-dependency glob matching supporting `*`, `**`, and `?`.
///
/// Patterns without `/` (e.g. `*.pt`, `state.db*`) also match against the file's basename.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat = normalize_rel_path(pattern);
    let target = normalize_rel_path(path);
    if pat.is_empty() || target.is_empty() {
        return false;
    }

    let pat_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();

    if match_segments(&pat_segs, &path_segs) {
        return true;
    }

    if !pat.contains('/') {
        if let Some(base) = Path::new(&target).file_name().and_then(|s| s.to_str()) {
            return match_segment(pat_segs[0], base);
        }
    }

    false
}

/// Classifies a relative file path against `allowed_paths` and `ignore_paths`.
///
/// `.git/**` and `.args0/state.db*` are always classified as `Ignored`.
pub fn classify_path(
    rel_path: &str,
    allowed_paths: &[String],
    ignore_paths: &[String],
) -> PathPolicyStatus {
    let norm = normalize_rel_path(rel_path);
    if norm == ".git"
        || norm.starts_with(".git/")
        || norm == ".args0/state.db"
        || norm.starts_with(".args0/state.db")
    {
        return PathPolicyStatus::Ignored;
    }

    if ignore_paths.iter().any(|p| glob_match(p, &norm)) {
        return PathPolicyStatus::Ignored;
    }

    if allowed_paths.is_empty() || allowed_paths.iter().any(|p| glob_match(p, &norm)) {
        return PathPolicyStatus::Allowed;
    }

    PathPolicyStatus::OutsideAllowed
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    let (m, n) = (pat.len(), path.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;

    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }

    for i in 1..=m {
        for j in 1..=n {
            if pat[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if match_segment(pat[i - 1], path[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }

    dp[m][n]
}

fn match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (m, n) = (p.len(), t.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;

    for i in 1..=m {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }

    for i in 1..=m {
        for j in 1..=n {
            if p[i - 1] == '*' {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if p[i - 1] == '?' || p[i - 1] == t[j - 1] {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }

    dp[m][n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_globs_with_recursive_stars_and_basenames() {
        assert!(glob_match("src/**", "src/lib.rs"));
        assert!(glob_match("src/**", "src/nested/mod.rs"));
        assert!(!glob_match("src/**", "tests/lib.rs"));

        assert!(glob_match("*.pt", "model.pt"));
        assert!(glob_match("*.pt", "checkpoints/epoch1.pt"));
        assert!(glob_match("*.safetensors", "weights/model.safetensors"));
        assert!(glob_match(".args0/state.db*", ".args0/state.db-wal"));
        assert!(glob_match("reports/*.md", "reports/summary.md"));
        assert!(!glob_match("reports/*.md", "reports/sub/summary.md"));
        assert!(glob_match("src/a?c.rs", "src/abc.rs"));
    }

    #[test]
    fn classifies_paths_against_allowed_and_ignored_lists() {
        let allowed = vec![
            "src/**".to_string(),
            "tests/**".to_string(),
            "reports/**".to_string(),
        ];
        let ignore = vec![
            ".args0/state.db*".to_string(),
            "*.pt".to_string(),
            "*.ckpt".to_string(),
            "*.safetensors".to_string(),
        ];

        assert_eq!(
            classify_path("src/main.rs", &allowed, &ignore),
            PathPolicyStatus::Allowed
        );
        assert_eq!(
            classify_path("./reports/gate.md", &allowed, &ignore),
            PathPolicyStatus::Allowed
        );
        assert_eq!(
            classify_path("README.md", &allowed, &ignore),
            PathPolicyStatus::OutsideAllowed
        );
        assert_eq!(
            classify_path("src/model.pt", &allowed, &ignore),
            PathPolicyStatus::Ignored
        );
        assert_eq!(
            classify_path(".args0/state.db-shm", &allowed, &ignore),
            PathPolicyStatus::Ignored
        );
        assert_eq!(
            classify_path(".git/config", &allowed, &ignore),
            PathPolicyStatus::Ignored
        );
        assert_eq!(
            classify_path("README.md", &[], &ignore),
            PathPolicyStatus::Allowed
        );
    }
}
