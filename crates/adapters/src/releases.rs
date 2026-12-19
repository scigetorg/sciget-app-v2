//! Release history parser for domain version pickers.

use std::collections::BTreeSet;

use sciget_core::catalog::is_valid_tag;

/// Extracts unique, validated release tags (e.g. `2026-09-23`, `20260711`, `v1.2.0`)
/// from a Neurodesk release history Markdown/MDX document, newest first.
pub fn parse_release_tags(markdown: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut tags = Vec::new();

    for line in markdown.lines() {
        let trimmed = line.trim();
        let candidate = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("- "));
        let Some(rest) = candidate else {
            continue;
        };
        let token = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| matches!(c, '`' | '[' | ']' | '*' | ':' | '(' | ')'));
        if is_release_tag_shape(token) && is_valid_tag(token) && seen.insert(token.to_owned()) {
            tags.push(token.to_owned());
        }
    }
    tags
}

fn is_release_tag_shape(tok: &str) -> bool {
    // Match YYYY-MM-DD, YYYYMMDD, or vX.Y.Z / X.Y.Z
    let b = tok.as_bytes();
    if b.len() == 10 && b[4] == b'-' && b[7] == b'-' {
        return b[0..4].iter().all(u8::is_ascii_digit)
            && b[5..7].iter().all(u8::is_ascii_digit)
            && b[8..10].iter().all(u8::is_ascii_digit);
    }
    if b.len() == 8 && b.iter().all(u8::is_ascii_digit) {
        return true;
    }
    let stripped = tok.strip_prefix('v').unwrap_or(tok);
    stripped.split('.').count() == 3
        && stripped
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_date_and_semver_tags_in_order() {
        let md = "\
# Release History
## 2026-09-23
- Highlights...
### 2026-07-11 (Summer)
- `2026-05-01`: bug fixes
## v2.1.0
## NotATag
";
        assert_eq!(
            parse_release_tags(md),
            vec!["2026-09-23", "2026-07-11", "2026-05-01", "v2.1.0"]
        );
    }
}
