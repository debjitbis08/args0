//! Exact line spans, including original line terminators.
use crate::entry_points::LineRange;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct EvidencePointer {
    pub path: String,
    pub lines: LineRange,
    pub content_sha256: String,
    pub file_sha256: String,
    pub policy_fingerprint: String,
    pub extractor_version: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EvidenceState {
    Unchanged,
    Relocated(LineRange),
    Changed,
    Deleted,
    Unknown,
}

fn offsets(text: &str) -> Vec<usize> {
    let mut ends = vec![0];
    for line in text.split_inclusive('\n') {
        ends.push(ends.last().unwrap() + line.len());
    }
    ends
}

fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

impl EvidencePointer {
    pub fn capture(
        path: String,
        lines: Option<LineRange>,
        text: &str,
        fingerprint: &str,
        version: u32,
    ) -> Option<Self> {
        let ends = offsets(text);
        let count = ends.len() - 1;
        let lines = match lines {
            Some(r) => LineRange::new(r.start_line, r.end_line.min(count))?,
            None => LineRange::new(1, count)?,
        };
        Some(Self {
            path,
            lines,
            content_sha256: hash(&text[ends[lines.start_line - 1]..ends[lines.end_line]]),
            file_sha256: hash(text),
            policy_fingerprint: fingerprint.into(),
            extractor_version: version,
        })
    }
}

/// The caller handles policy mismatches and unreadable files as Unknown.
pub fn validate_evidence(pointer: &EvidencePointer, live_text: Option<&str>) -> EvidenceState {
    use EvidenceState::*;
    let Some(text) = live_text else {
        return Deleted;
    };
    if hash(text) == pointer.file_sha256 {
        return Unchanged;
    }
    let ends = offsets(text);
    let start = pointer.lines.start_line;
    let width = pointer.lines.end_line - start + 1;
    let Some(last) = ends.len().checked_sub(width) else {
        return Changed;
    };
    let matches = |i: usize| {
        i > 0
            && i <= last
            && hash(&text[ends[i - 1]..ends[i - 1 + width]]) == pointer.content_sha256
    };
    if matches(start) {
        return Unchanged;
    }
    for distance in start.saturating_sub(last).max(1)..=start.max(last) {
        let left = start.saturating_sub(distance);
        let right = start.saturating_add(distance);
        let found = match (matches(left), matches(right)) {
            (true, true) => return Changed,
            (false, false) => continue,
            (true, false) => left,
            (false, true) => right,
        };
        return Relocated(LineRange {
            start_line: found,
            end_line: found + width - 1,
        });
    }
    Changed
}

#[cfg(test)]
mod tests {
    use super::{EvidenceState::*, *};
    fn validate(text: Option<&str>) -> EvidenceState {
        let p = EvidencePointer::capture("a".into(), LineRange::new(2, 2), "a\nb\nc\n", "fp", 1)
            .unwrap();
        validate_evidence(&p, text)
    }
    #[test]
    fn exact_span_independent_of_other_edits() {
        assert_eq!(validate(Some("x\nb\nc\n")), Unchanged);
        assert_eq!(validate(Some("a\nb\r\nc\n")), Changed);
    }
    #[test]
    fn nearest_unique_relocation() {
        assert_eq!(
            validate(Some("x\na\nb\nc\nb\n")),
            Relocated(LineRange::new(3, 3).unwrap())
        );
        assert_eq!(validate(Some("b\na\nb\n")), Changed);
    }
    #[test]
    fn missing_original_is_deleted() {
        assert_eq!(validate(None), Deleted);
    }
}
