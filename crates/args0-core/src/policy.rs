use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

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
    let mut s = replaced.trim();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.trim_start_matches('/');
    }
    let s = s.trim_start_matches('/');
    let mut out = String::with_capacity(s.len());
    let mut prev_slash = false;
    for c in s.chars() {
        if c == '/' {
            if !prev_slash {
                out.push('/');
            }
            prev_slash = true;
        } else {
            out.push(c);
            prev_slash = false;
        }
    }
    out
}

fn is_windows_reserved_device_name(stem: &str) -> bool {
    let upper = stem.trim().to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if let Some(rest) = upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT")) {
        if matches!(rest, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³") {
            return true;
        }
    }
    false
}

/// Validates and normalizes a repo-relative worktree `write_paths` lease glob across
/// Linux, macOS, and Windows.
///
/// - Normalizes `\` -> `/`, collapses duplicate `/`, strips leading `./` and `/`, and
///   converts trailing `/` shorthand (`dir/` -> `dir/**`).
/// - Rejects empty strings, `.` / `..` segments, `.git` / `.args0/state.db*`, control
///   characters, Windows illegal characters (`:`, `<`, `>`, `"`, `|`), segments ending in
///   space or `.`, Windows reserved device names (`CON`, `NUL`, `COM1`..`9`, `LPT1`..`9`),
///   and unsupported glob syntax (`[`, `]`, `{`, `}`, `!`).
pub fn normalize_lease_glob(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("write_paths glob cannot be empty".to_string());
    }
    for c in trimmed.chars() {
        if c.is_control() {
            return Err(format!("write_paths glob `{raw}` contains control character"));
        }
        if matches!(c, ':' | '<' | '>' | '"' | '|') {
            return Err(format!(
                "write_paths glob `{raw}` contains illegal Windows path character `{c}`"
            ));
        }
        if matches!(c, '[' | ']' | '{' | '}' | '!') {
            return Err(format!(
                "write_paths glob `{raw}` uses unsupported glob token `{c}` (only `*`, `**`, and `?` are supported)"
            ));
        }
    }

    let slash = trimmed.replace('\\', "/");
    let had_trailing_slash = slash.ends_with('/') && slash.len() > 1;
    let mut s = slash.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s = s.trim_start_matches('/').trim_end_matches('/');
    if s.is_empty() {
        return Err(format!("write_paths glob `{raw}` resolves to root or empty path"));
    }

    let mut clean_segs: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(format!(
                "write_paths glob `{raw}` cannot contain `.` or `..` traversal segments"
            ));
        }
        if seg.ends_with(' ') || seg.ends_with('.') {
            return Err(format!(
                "write_paths glob `{raw}` segment `{seg}` cannot end with a space or `.` (invalid on Windows)"
            ));
        }
        let stem = seg.split('.').next().unwrap_or(seg);
        if !stem.contains('*') && !stem.contains('?') && is_windows_reserved_device_name(stem) {
            return Err(format!(
                "write_paths glob `{raw}` uses Windows reserved device name `{seg}`"
            ));
        }
        clean_segs.push(seg);
    }

    if clean_segs.is_empty() {
        return Err(format!("write_paths glob `{raw}` has no path segments"));
    }
    if clean_segs.iter().any(|s| s.eq_ignore_ascii_case(".git") || s.eq_ignore_ascii_case("git~1")) {
        return Err(format!("write_paths glob `{raw}` cannot target `.git`"));
    }
    let mut joined = clean_segs.join("/");
    let lower_joined = joined.to_ascii_lowercase();
    if lower_joined == ".args0/state.db" || lower_joined.starts_with(".args0/state.db") {
        return Err(format!(
            "write_paths glob `{raw}` cannot target internal `.args0/state.db*`"
        ));
    }
    if had_trailing_slash && clean_segs.last().copied() != Some("**") {
        joined.push_str("/**");
    }
    Ok(joined)
}

fn has_wildcard(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

/// Folds a single glob segment strictly for **conservative conflict detection**
/// (`globs_can_overlap`): lowercases ASCII letters and collapses contiguous non-ASCII
/// codepoints into `*` so precomposed NFC (`café`) and decomposed NFD (`cafe\u{0301}`)
/// always have non-empty intersection (`caf*` ∩ `cafe*` != ∅) with zero external crates.
///
/// NOTE: Never use this function for write authorization (`path_matches_lease`)!
fn fold_segment_for_overlap(seg: &str) -> String {
    if seg == "**" || seg == "*" {
        return seg.to_string();
    }
    let mut out = String::with_capacity(seg.len());
    for c in seg.chars() {
        if c.is_ascii() {
            let lc = c.to_ascii_lowercase();
            if lc == '*' && out.ends_with('*') {
                continue;
            }
            out.push(lc);
        } else if !out.ends_with('*') {
            out.push('*');
        }
    }
    out
}

fn expand_overlap_variants(norm_glob: &str) -> Vec<Vec<String>> {
    let raw_segs: Vec<&str> = norm_glob.split('/').filter(|s| !s.is_empty()).collect();
    if raw_segs.is_empty() {
        return Vec::new();
    }
    let folded: Vec<String> = raw_segs.iter().map(|s| fold_segment_for_overlap(s)).collect();
    let mut variants = Vec::new();
    if raw_segs.len() == 1 && raw_segs[0] != "**" {
        // Basename pattern without `/` (e.g. `*.rs` or `Cargo.toml`): `glob_match` matches at any depth,
        // and if literal (`foo`), leasing `foo` also covers directory `foo/**`.
        let mut any_depth = vec!["**".to_string(), folded[0].clone()];
        variants.push(any_depth.clone());
        if !has_wildcard(raw_segs[0]) {
            variants.push(vec![folded[0].clone(), "**".to_string()]);
            any_depth.push("**".to_string());
            variants.push(any_depth);
        }
    } else {
        variants.push(folded.clone());
        if !has_wildcard(norm_glob) {
            let mut dir_sub = folded;
            dir_sub.push("**".to_string());
            variants.push(dir_sub);
        }
    }
    variants
}

/// Exact regular-language intersection (`L(a) ∩ L(b) != ∅`) for two single-segment glob
/// patterns supporting `*` (0+ non-slash chars) and `?` (1 non-slash char).
fn segment_globs_overlap(a: &str, b: &str) -> bool {
    let pa: Vec<char> = a.chars().collect();
    let pb: Vec<char> = b.chars().collect();
    let (m, n) = (pa.len(), pb.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pa[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for j in 1..=n {
        if pb[j - 1] == '*' {
            dp[0][j] = dp[0][j - 1];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            let ca = pa[i - 1];
            let cb = pb[j - 1];
            let mut ok = false;
            if ca == '*' {
                // `*` in `a` matches empty, or consumes 1 token matched by `b[j-1]`
                ok |= dp[i - 1][j] || dp[i][j - 1];
            }
            if cb == '*' {
                ok |= dp[i][j - 1] || dp[i - 1][j];
            }
            if ca != '*' && cb != '*' && (ca == '?' || cb == '?' || ca == cb) {
                ok |= dp[i - 1][j - 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[m][n]
}

fn segment_lists_overlap(a: &[String], b: &[String]) -> bool {
    let (m, n) = (a.len(), b.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if a[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for j in 1..=n {
        if b[j - 1] == "**" {
            dp[0][j] = dp[0][j - 1];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            let sa = a[i - 1].as_str();
            let sb = b[j - 1].as_str();
            let mut ok = false;
            if sa == "**" {
                ok |= dp[i - 1][j] || dp[i][j - 1];
            }
            if sb == "**" {
                ok |= dp[i][j - 1] || dp[i - 1][j];
            }
            if sa != "**" && sb != "**" && segment_globs_overlap(sa, sb) {
                ok |= dp[i - 1][j - 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[m][n]
}

/// Conservative scheduler conflict detector: returns `true` whenever there is any relative
/// path (including case-insensitive Windows/macOS aliases, NFC/NFD Unicode aliases,
/// basename globs, or file/directory `D/F` prefix transitions) that could match both `a` and `b`.
pub fn globs_can_overlap(a: &str, b: &str) -> bool {
    let norm_a = match normalize_lease_glob(a) {
        Ok(g) => g,
        Err(_) => normalize_rel_path(a),
    };
    let norm_b = match normalize_lease_glob(b) {
        Ok(g) => g,
        Err(_) => normalize_rel_path(b),
    };
    if norm_a.is_empty() || norm_b.is_empty() {
        return true;
    }
    let vars_a = expand_overlap_variants(&norm_a);
    let vars_b = expand_overlap_variants(&norm_b);
    for va in &vars_a {
        for vb in &vars_b {
            if segment_lists_overlap(va, vb) {
                return true;
            }
        }
    }
    false
}

/// Returns `true` if any glob in `set_a` can overlap any glob in `set_b`.
pub fn lease_sets_overlap(set_a: &[String], set_b: &[String]) -> bool {
    set_a
        .iter()
        .any(|ga| set_b.iter().any(|gb| globs_can_overlap(ga, gb)))
}

fn match_segment_ascii_ci(pattern: &str, text: &str) -> bool {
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
            } else if p[i - 1] == '?' || p[i - 1].eq_ignore_ascii_case(&t[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

fn match_segments_ascii_ci(pat: &[&str], path: &[&str]) -> bool {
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
            } else if match_segment_ascii_ci(pat[i - 1], path[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

/// Precise write/diff authorization check against a run's `write_paths` lease globs.
///
/// Unlike `globs_can_overlap`, this never wildcard-expands non-ASCII literals (`src/café.rs`
/// cannot authorize `src/catalog.rs`). ASCII letters match case-insensitively, explicit
/// `*`, `**`, and `?` wildcards match normally, and a non-wildcard directory path `dir/sub`
/// authorizes files beneath `dir/sub/**`.
pub fn path_matches_lease(rel_path: &str, write_paths: &[String]) -> bool {
    if rel_path.is_empty()
        || rel_path
            .chars()
            .any(|c| c.is_control() || matches!(c, ':' | '<' | '>' | '"' | '|'))
    {
        return false;
    }
    let raw_slash = rel_path.replace('\\', "/");
    let mut raw_trimmed = raw_slash.as_str();
    while let Some(rest) = raw_trimmed.strip_prefix("./") {
        raw_trimmed = rest;
    }
    raw_trimmed = raw_trimmed.trim_start_matches('/').trim_end_matches('/');
    if raw_trimmed.is_empty() {
        return false;
    }
    let path_segs: Vec<&str> = raw_trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if path_segs.is_empty() {
        return false;
    }
    for seg in &path_segs {
        if *seg == "." || *seg == ".." {
            return false;
        }
        if seg.ends_with(' ') || seg.ends_with('.') {
            return false;
        }
        let win_trimmed = seg.trim_end_matches(['.', ' ']);
        if win_trimmed.eq_ignore_ascii_case(".git") || win_trimmed.eq_ignore_ascii_case("git~1") {
            return false;
        }
        let stem = win_trimmed.split('.').next().unwrap_or(win_trimmed);
        if is_windows_reserved_device_name(stem) {
            return false;
        }
    }
    let target = path_segs.join("/");
    let lower = target.to_ascii_lowercase();
    if lower == ".args0/state.db" || lower.starts_with(".args0/state.db") {
        return false;
    }

    write_paths.iter().any(|raw_pat| {
        let Ok(pat) = normalize_lease_glob(raw_pat) else {
            return false;
        };
        let pat_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
        if pat_segs.is_empty() {
            return false;
        }
        if match_segments_ascii_ci(&pat_segs, &path_segs) {
            return true;
        }
        if !pat.contains('/') {
            if let Some(base) = path_segs.last() {
                if match_segment_ascii_ci(pat_segs[0], base) {
                    return true;
                }
            }
        }
        if !has_wildcard(&pat) && path_segs.len() > pat_segs.len() {
            if pat_segs
                .iter()
                .zip(path_segs.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                return true;
            }
        }
        false
    })
}

/// Resolves `candidate` (absolute or worktree-relative) to a safe normalized relative path
/// strictly contained within `wt_root`, rejecting `..` escapes, symlinks / reparse points
/// at every existing path component (including hydrated `node_modules` symlinks), and
/// verifying deepest-existing-ancestor canonical containment.
pub fn resolve_contained_rel_path(wt_root: &Path, candidate: &Path) -> Result<String, String> {
    let wt_canon = wt_root
        .canonicalize()
        .map_err(|e| format!("failed canonicalizing worktree root {}: {e}", wt_root.display()))?;

    let joined: PathBuf = if candidate.is_absolute() {
        // Accept paths addressed either via `wt_root` or `wt_canon` before resolving relative tail.
        if let Ok(rel) = candidate.strip_prefix(&wt_canon) {
            wt_canon.join(rel)
        } else if let Ok(rel) = candidate.strip_prefix(wt_root) {
            wt_canon.join(rel)
        } else {
            candidate.to_path_buf()
        }
    } else {
        wt_canon.join(candidate)
    };

    // Collapse lexical `.` and `..` without touching the filesystem first so we can check
    // whether it stays under `wt_canon` and inspect each component via `symlink_metadata`.
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(format!(
                        "path `{}` escapes above filesystem root",
                        candidate.display()
                    ));
                }
            }
            Component::Normal(seg) => normalized.push(seg),
        }
    }

    let rel = normalized.strip_prefix(&wt_canon).map_err(|_| {
        format!(
            "path `{}` resolves outside worktree `{}`",
            candidate.display(),
            wt_root.display()
        )
    })?;

    let mut cur = wt_canon.clone();
    let mut deepest_existing = wt_canon.clone();
    let mut rel_parts: Vec<String> = Vec::new();
    for comp in rel.components() {
        let Component::Normal(os_seg) = comp else {
            return Err(format!(
                "path `{}` contains invalid relative component",
                candidate.display()
            ));
        };
        let seg_str = os_seg
            .to_str()
            .ok_or_else(|| format!("path `{}` is not valid UTF-8", candidate.display()))?;
        if seg_str.is_empty() || seg_str == "." || seg_str == ".." {
            return Err(format!("path `{}` contains unsafe segment", candidate.display()));
        }
        cur.push(os_seg);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "path `{}` traverses symlink `{}`",
                    candidate.display(),
                    cur.display()
                ));
            }
            deepest_existing = cur.clone();
        }
        rel_parts.push(seg_str.to_string());
    }

    if rel_parts.is_empty() {
        return Err(format!(
            "path `{}` points to the worktree root itself",
            candidate.display()
        ));
    }

    let deepest_canon = deepest_existing.canonicalize().map_err(|e| {
        format!(
            "failed canonicalizing ancestor `{}`: {e}",
            deepest_existing.display()
        )
    })?;
    if !deepest_canon.starts_with(&wt_canon) {
        return Err(format!(
            "path `{}` escapes worktree via `{}`",
            candidate.display(),
            deepest_canon.display()
        ));
    }

    Ok(rel_parts.join("/"))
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

    #[test]
    fn normalize_lease_glob_enforces_windows_macos_and_git_safety() {
        assert_eq!(
            normalize_lease_glob(r".\crates\args0-core\src\**").unwrap(),
            "crates/args0-core/src/**"
        );
        assert_eq!(normalize_lease_glob("web/src/").unwrap(), "web/src/**");

        // Rejections: traversal, .git, state.db, Windows reserved/ADS/trailing dot/space, unsupported globs
        for bad in [
            "",
            "   ",
            "/",
            "../outside.rs",
            "crates/../secret.rs",
            ".git/config",
            ".GIT/**",
            ".args0/state.db-wal",
            "src/foo:ads.txt",
            "src/CON.txt",
            "src/nul",
            "src/com1.log",
            "src/lpt9",
            "src/trailing./a.rs",
            "src/space /a.rs",
            "src/[a-z].rs",
            "src/{a,b}.rs",
            "!src/lib.rs",
        ] {
            assert!(
                normalize_lease_glob(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn globs_can_overlap_separates_conservative_conflict_from_precise_authorization() {
        // Disjoint slices
        assert!(!globs_can_overlap("crates/args0-core/**", "web/**"));
        assert!(!globs_can_overlap(
            "crates/args0-core/**",
            "crates/args0-server/**"
        ));
        assert!(!globs_can_overlap("src/alpha.rs", "src/beta.rs"));

        // Basename globs, D/F prefix transitions, Windows separators & case folding
        assert!(globs_can_overlap("*.rs", "crates/args0-core/src/lib.rs"));
        assert!(globs_can_overlap("*.rs", "src/**"));
        assert!(globs_can_overlap("foo", "foo/bar.rs"));
        assert!(globs_can_overlap("web/src", r"WEB\src\App.tsx"));
        assert!(globs_can_overlap("src/Foo.ts", "src/foo.ts"));
        assert!(globs_can_overlap("src/*_test.rs", "src/auth_*.rs"));

        // NFC vs NFD Unicode aliases conflict conservatively in scheduler...
        let nfc = "src/caf\u{00e9}.rs";
        let nfd = "src/cafe\u{0301}.rs";
        assert!(globs_can_overlap(nfc, nfd));

        // ...yet precise authorization NEVER broadens `src/café.rs` to match `src/catalog.rs`!
        let lease = vec![nfc.to_string()];
        assert!(path_matches_lease(nfc, &lease));
        assert!(path_matches_lease("SRC/caf\u{00e9}.RS", &lease));
        assert!(!path_matches_lease("src/catalog.rs", &lease));
        assert!(!path_matches_lease("src/cafe_other.rs", &lease));

        // Directory prefix authorization without wildcards
        let dir_lease = vec!["web/src".to_string()];
        assert!(path_matches_lease("web/src/App.tsx", &dir_lease));
        assert!(path_matches_lease(r"WEB\SRC\components\RunCard.tsx", &dir_lease));
        assert!(!path_matches_lease("web/package.json", &dir_lease));

        // Reject nested `.git` directories and Windows trailing-dot/space `.git.` aliases (`#906`)
        let broad_lease = vec!["sub/**".to_string()];
        assert!(normalize_lease_glob("sub/GIT~1/**").is_err());
        assert!(!path_matches_lease("sub/Git~1/config", &broad_lease));
        assert!(normalize_lease_glob("sub/.git/**").is_err());
        assert!(!path_matches_lease("sub/.git/config", &broad_lease));
        assert!(!path_matches_lease("sub/.GIT/HEAD", &broad_lease));
        assert!(!path_matches_lease(".git./config", &broad_lease));
        assert!(!path_matches_lease("sub/.git./config", &broad_lease));
        assert!(!path_matches_lease("sub/.git /config", &broad_lease));
        assert!(!path_matches_lease("sub/foo.ts.", &broad_lease));
    }

    #[test]
    fn resolve_contained_rel_path_blocks_traversal_and_symlinks() {
        let base = std::env::temp_dir().join(format!("args0-policy-test-{}", uuid::Uuid::new_v4()));
        let outside = base.join("outside");
        let wt = base.join("wt");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(wt.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();

        assert_eq!(
            resolve_contained_rel_path(&wt, Path::new("src/lib.rs")).unwrap(),
            "src/lib.rs"
        );
        // Non-existent file under valid directory is allowed
        assert_eq!(
            resolve_contained_rel_path(&wt, Path::new("src/new_dir/mod.rs")).unwrap(),
            "src/new_dir/mod.rs"
        );
        // Traversal outside worktree is rejected
        assert!(resolve_contained_rel_path(&wt, Path::new("../outside.txt")).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, wt.join("node_modules")).unwrap();
            assert!(
                resolve_contained_rel_path(&wt, Path::new("node_modules/pkg/index.js")).is_err(),
                "must reject traversal through hydrated symlink"
            );
            std::os::unix::fs::symlink(outside.join("secret.txt"), wt.join("src/link.rs"))
                .unwrap();
            assert!(
                resolve_contained_rel_path(&wt, Path::new("src/link.rs")).is_err(),
                "must reject leaf symlink"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
