//! Shared parsing for file sections in Git patches.

use crate::policy::normalize_rel_path;

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('\r');
    if !(trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2) {
        return trimmed.to_string();
    }
    let inner = &trimmed.as_bytes()[1..trimmed.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == b'\\' && i + 1 < inner.len() {
            let next = inner[i + 1];
            match next {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 2;
                }
                b'0'..=b'7' => {
                    let mut val = (next - b'0') as u16;
                    let mut adv = 2;
                    for k in 2..=3 {
                        if i + k < inner.len() && (b'0'..=b'7').contains(&inner[i + k]) {
                            val = val * 8 + (inner[i + k] - b'0') as u16;
                            adv += 1;
                        } else {
                            break;
                        }
                    }
                    out.push((val & 0xff) as u8);
                    i += adv;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_git_header_path(raw: &str, prefix: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches('\r');
    if trimmed == "/dev/null" {
        return None;
    }
    let clean = if trimmed.starts_with('"') {
        unquote_git_path(trimmed)
    } else {
        // Unquoted diff header lines append a trailing tab when the path contains spaces.
        trimmed.trim_end_matches('\t').to_string()
    };
    let stripped = clean.strip_prefix(prefix).unwrap_or(&clean);
    let norm = normalize_rel_path(stripped);
    if norm.is_empty() {
        None
    } else {
        Some(norm)
    }
}

fn split_two_git_args(rest: &str) -> Option<(String, String)> {
    let bytes = rest.as_bytes();
    let mut idx = 0usize;
    let mut args = Vec::with_capacity(2);
    while idx < bytes.len() && args.len() < 2 {
        while idx < bytes.len() && bytes[idx] == b' ' {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        if bytes[idx] == b'"' {
            let start = idx;
            idx += 1;
            while idx < bytes.len() {
                if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
                    idx += 2;
                } else if bytes[idx] == b'"' {
                    idx += 1;
                    break;
                } else {
                    idx += 1;
                }
            }
            args.push(unquote_git_path(&rest[start..idx]));
        } else if args.is_empty() {
            return None;
        }
    }
    if args.len() == 2 {
        Some((args.remove(0), args.remove(0)))
    } else {
        None
    }
}

fn parse_diff_git_header_target(rest: &str) -> Option<String> {
    let trimmed = rest.trim_end_matches('\r');
    if trimmed.starts_with('"') || trimmed.ends_with('"') {
        if let Some((_, b_side)) = split_two_git_args(trimmed) {
            let clean = b_side.strip_prefix("b/").unwrap_or(&b_side);
            let norm = normalize_rel_path(clean);
            if !norm.is_empty() {
                return Some(norm);
            }
        }
    }
    if let Some(after_a) = trimmed.strip_prefix("a/") {
        if let Some((left, right)) = after_a.rsplit_once(" b/") {
            if left == right {
                let norm = normalize_rel_path(right);
                return if norm.is_empty() { None } else { Some(norm) };
            }
        }
        if let Some((_, right)) = trimmed.rsplit_once(" b/") {
            let norm = normalize_rel_path(right);
            return if norm.is_empty() { None } else { Some(norm) };
        }
    }
    None
}

pub fn extract_section_path(section: &str) -> Option<String> {
    let mut fallback_del: Option<String> = None;
    let mut fallback_rename: Option<String> = None;
    let mut fallback_binary: Option<String> = None;
    let mut fallback_git: Option<String> = None;

    for line in section.lines() {
        if line.starts_with("@@") {
            break;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            if let Some(p) = parse_git_header_path(rest, "b/") {
                return Some(p);
            }
        } else if let Some(rest) = line.strip_prefix("--- ") {
            if fallback_del.is_none() {
                fallback_del = parse_git_header_path(rest, "a/");
            }
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            if fallback_rename.is_none() {
                let norm = normalize_rel_path(&unquote_git_path(rest.trim_end_matches('\r')));
                if !norm.is_empty() {
                    fallback_rename = Some(norm);
                }
            }
        } else if let Some(rest) = line.strip_prefix("Binary files ") {
            if fallback_binary.is_none() {
                if let Some(inner) = rest.trim_end_matches('\r').strip_suffix(" differ") {
                    if let Some((left, right)) = inner.split_once(" and ") {
                        fallback_binary = parse_git_header_path(right, "b/")
                            .or_else(|| parse_git_header_path(left, "a/"));
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            if fallback_git.is_none() {
                fallback_git = parse_diff_git_header_target(rest);
            }
        }
    }

    fallback_del
        .or(fallback_rename)
        .or(fallback_binary)
        .or(fallback_git)
}

pub fn split_unified_diff_sections(unified_diff: &str) -> Vec<(Option<String>, &str)> {
    if unified_diff.is_empty() {
        return Vec::new();
    }
    let mut starts = Vec::new();
    if unified_diff.starts_with("diff --git ") {
        starts.push(0);
    }
    let mut search_from = 0usize;
    while let Some(rel) = unified_diff[search_from..].find("\ndiff --git ") {
        let sec_start = search_from + rel + 1;
        starts.push(sec_start);
        search_from = sec_start + "diff --git ".len();
    }
    if starts.is_empty() {
        return vec![(extract_section_path(unified_diff), unified_diff)];
    }

    let mut sections = Vec::with_capacity(starts.len());
    if starts[0] > 0 {
        let preamble = &unified_diff[..starts[0]];
        if !preamble.trim().is_empty() {
            sections.push((extract_section_path(preamble), preamble));
        }
    }
    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(unified_diff.len());
        let slice = &unified_diff[start..end];
        if !slice.is_empty() {
            sections.push((extract_section_path(slice), slice));
        }
    }
    sections
}
