//! Owned engineering tokenizer, query classifier, and bounded edit-distance helpers.
//!
//! Splits source paths (`src/read_model.rs::task_activity`), CamelCase (`ResidentBrain`),
//! and snake_case while preserving exact identifiers, handles, hex OIDs, and URLs untouched.

use std::collections::BTreeSet;

use crate::model::parse_task_selector;

/// Classified intent of a user or agent search query so exact identity hits outrank prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryClass {
    TaskHandle(i64),
    CommitPrefix(String),
    Url(String),
    Text(String),
}

pub fn classify_query(raw: &str) -> QueryClass {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return QueryClass::Text(String::new());
    }
    if !trimmed.contains(char::is_whitespace) {
        if let Ok(seq) = parse_task_selector(trimmed) {
            // Only treat as explicit handle when prefixed with letter- or # (bare integers like "2026" stay text unless small or handled by exact match)
            if trimmed.starts_with('#') || trimmed.contains('-') {
                return QueryClass::TaskHandle(seq);
            }
        }
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            return QueryClass::Url(trimmed.to_owned());
        }
        if (7..=40).contains(&trimmed.len())
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            && trimmed.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return QueryClass::CommitPrefix(trimmed.to_ascii_lowercase());
        }
    }
    QueryClass::Text(trimmed.to_owned())
}

/// Tokenize engineering text for FTS5 indexing (`identifiers` column) and query expansion.
///
/// Produces both preserved compound tokens and decomposed sub-tokens:
/// `src/read_model.rs::task_activity` -> `src/read_model.rs::task_activity`, `src/read_model.rs`,
/// `read_model.rs`, `read_model`, `task_activity`, `read`, `model`, `task`, `activity`.
/// `ResidentBrain` -> `residentbrain`, `resident`, `brain`.
/// Hex strings, task handles, and URLs are never stemmed.
pub fn tokenize_engineering(text: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for raw in text.split_whitespace() {
        let trimmed = raw.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '!' | '?'
            )
        });
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        out.insert(lower.clone());

        // Never split or stem URLs or pure hex digests
        if lower.starts_with("https://") || lower.starts_with("http://") || is_hex_token(&lower) {
            continue;
        }

        // Split Rust `::` paths first, then filesystem `/` or `\` segments on each piece
        for scope_part in trimmed.split("::") {
            let normalized = scope_part.replace('\\', "/");
            if normalized.contains('/') {
                out.insert(normalized.to_ascii_lowercase());
                for seg in normalized.split('/') {
                    if !seg.is_empty() {
                        emit_identifier_parts(seg, &mut out);
                    }
                }
            } else {
                emit_identifier_parts(&normalized, &mut out);
            }
        }
    }
    out.into_iter().collect()
}

fn emit_identifier_parts(token: &str, out: &mut BTreeSet<String>) {
    let clean =
        token.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '.' && c != '-');
    if clean.is_empty() {
        return;
    }
    let lower = clean.to_ascii_lowercase();
    out.insert(lower.clone());

    // Split on dots (`read_model.rs` -> `read_model`, `rs`)
    if clean.contains('.') {
        for piece in clean.split('.') {
            if !piece.is_empty() {
                emit_word_parts(piece, out);
            }
        }
    } else {
        emit_word_parts(clean, out);
    }
}

fn emit_word_parts(token: &str, out: &mut BTreeSet<String>) {
    let lower = token.to_ascii_lowercase();
    out.insert(lower.clone());

    // Split snake_case / kebab-case
    for piece in token.split(['_', '-']) {
        if piece.is_empty() {
            continue;
        }
        let piece_lower = piece.to_ascii_lowercase();
        out.insert(piece_lower.clone());

        // Split CamelCase / acronym boundaries (`HTTPServer` -> `http`, `server`; `ResidentBrain` -> `resident`, `brain`)
        let camel_parts = split_camel_case(piece);
        if camel_parts.len() > 1 {
            for cp in camel_parts {
                let cpl = cp.to_ascii_lowercase();
                if let Some(stem) = conservative_stem(&cpl) {
                    out.insert(stem);
                }
                out.insert(cpl);
            }
        } else if !is_hex_token(&piece_lower)
            && !is_handle_like(token)
            && let Some(stem) = conservative_stem(&piece_lower)
        {
            out.insert(stem);
        }
    }
}

fn split_camel_case(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < 2 {
        return vec![s.to_owned()];
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let curr = chars[i];
        let next = chars.get(i + 1).copied();
        let boundary = (prev.is_lowercase() && curr.is_uppercase())
            || (prev.is_uppercase() && curr.is_uppercase() && next.is_some_and(char::is_lowercase))
            || (prev.is_alphabetic() && curr.is_ascii_digit())
            || (prev.is_ascii_digit() && curr.is_alphabetic());
        if boundary {
            parts.push(chars[start..i].iter().collect());
            start = i;
        }
    }
    parts.push(chars[start..].iter().collect());
    parts
}

fn is_hex_token(lower: &str) -> bool {
    lower.len() >= 7 && lower.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_handle_like(raw: &str) -> bool {
    parse_task_selector(raw).is_ok() && raw.contains('-')
}

/// Conservative suffix stemmer for ordinary English prose words (never touches short words or hex).
pub fn conservative_stem(lower: &str) -> Option<String> {
    if lower.len() < 5 || !lower.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    for (suffix, replacement) in [
        ("ations", "ate"),
        ("ation", "ate"),
        ("ities", "y"),
        ("izing", "ize"),
        ("ised", "ise"),
        ("ized", "ize"),
        ("ings", ""),
        ("ing", ""),
        ("ied", "y"),
        ("ies", "y"),
        ("ers", ""),
        ("ed", ""),
        ("es", ""),
        ("s", ""),
    ] {
        if let Some(stem) = lower.strip_suffix(suffix)
            && stem.len() >= 3
        {
            let mut candidate = stem.to_owned();
            candidate.push_str(replacement);
            if candidate != lower {
                return Some(candidate);
            }
        }
    }
    None
}

/// Build an FTS5-safe query string from engineering search input.
pub fn build_fts5_query(raw: &str) -> Option<String> {
    let mut clauses = Vec::new();
    for raw_word in raw.split_whitespace() {
        let cleaned = raw_word
            .trim_matches(|c: char| {
                !c.is_alphanumeric() && c != '_' && c != '.' && c != '/' && c != ':'
            })
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            continue;
        }
        let mut variants = BTreeSet::new();
        // Quote literal tokens so FTS5 operators (`AND`, `-`, `:`, `.`) never cause syntax errors
        let escaped = cleaned.replace('"', "\"\"");
        variants.insert(format!("\"{escaped}\""));
        if (3..=5).contains(&cleaned.len())
            && cleaned
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            variants.insert(format!("\"{escaped}\"*"));
        }
        for sub in tokenize_engineering(raw_word) {
            let sub_esc = sub.replace('"', "\"\"");
            if sub.len() >= 3 && sub.bytes().all(|b| b.is_ascii_alphanumeric()) {
                variants.insert(format!("\"{sub_esc}\""));
            }
        }
        if variants.len() == 1 {
            if let Some(v) = variants.into_iter().next() {
                clauses.push(v);
            }
        } else {
            let joined = variants.into_iter().collect::<Vec<_>>().join(" OR ");
            clauses.push(format!("({joined})"));
        }
    }
    if clauses.is_empty() {
        None
    } else {
        Some(clauses.join(" AND "))
    }
}

/// Bounded Levenshtein edit distance returning `None` if distance exceeds `max_dist`.
pub fn levenshtein_bounded(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max_dist {
        return None;
    }
    if a.is_empty() {
        return Some(b.len());
    }
    if b.is_empty() {
        return Some(a.len());
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            let val = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            curr[j + 1] = val;
            row_min = row_min.min(val);
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[b.len()];
    (dist <= max_dist).then_some(dist)
}
