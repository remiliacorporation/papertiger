//! Lossless classification, not a Markdown editor. Only the canonical plain subset can round trip.
//! All extracted native instructions are untrusted display data, never execution or proof.
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    AcceptanceCriterion, PtError, PtResult, VerificationSpec, WorkContract, require_leak_free,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyDialect {
    Plain,
    RedtapeHand,
    RedtapeForm,
    GeneratedPack,
    #[default]
    Foreign,
    Ambiguous,
}

impl BodyDialect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::RedtapeHand => "redtape_hand",
            Self::RedtapeForm => "redtape_form",
            Self::GeneratedPack => "generated_pack",
            Self::Foreign => "foreign",
            Self::Ambiguous => "ambiguous",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneCheck {
    pub command: String,
    pub exit: Option<u8>,
    pub match_text: Option<String>,
    pub fenced: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyAnalysis {
    pub dialect: BodyDialect,
    pub round_trips: bool,
    /// Half-open UTF-8 byte ranges in the original body. Never use as replacement spans.
    pub unknown_ranges: Vec<(usize, usize)>,
    pub creates: Vec<String>,
    pub exclusions: Vec<String>,
    pub acceptance_blocks: Vec<String>,
    pub needs: Vec<String>,
    pub spec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement: Option<String>,
    pub attribution: Option<String>,
    pub done_check: Option<DoneCheck>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedGitHubIssue {
    pub outcome: String,
    pub acceptance: Vec<AcceptanceCriterion>,
    pub scope: Vec<String>,
    pub verification: Vec<VerificationSpec>,
    pub proof: Vec<String>,
    /// Exact plain projection only; not evidence of ownership.
    pub structured_complete: bool,
    pub analysis: BodyAnalysis,
}

fn render_plain_fields(
    outcome: &str,
    acceptance: &[AcceptanceCriterion],
    scope: &[String],
    verification: &[VerificationSpec],
    proof: &[String],
) -> String {
    let mut out = format!("## Outcome\n\n{outcome}\n");
    if !acceptance.is_empty() {
        out.push_str("\n## Acceptance\n\n");
        for item in acceptance {
            let mark = if item.checked { 'x' } else { ' ' };
            out.push_str(&format!("- [{mark}] {}\n", item.text));
        }
    }
    if !scope.is_empty() {
        out.push_str("\n## Scope\n\n");
        for path in scope {
            out.push_str(&format!("- `{path}`\n"));
        }
    }
    if !verification.is_empty() || !proof.is_empty() {
        out.push_str("\n## Verification\n\n");
        for spec in verification {
            out.push_str(&format!("- {}\n", spec.check));
        }
        for requirement in proof {
            out.push_str(&format!("- Proof: {requirement}\n"));
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueFormat {
    #[default]
    Plain,
    Redtape,
}

impl IssueFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Redtape => "redtape",
        }
    }

    pub fn parse(raw: &str) -> PtResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "plain" => Ok(Self::Plain),
            "redtape" | "rv1" => Ok(Self::Redtape),
            _ => Err(PtError::invalid(
                "issue format must be 'plain' or 'redtape'",
            )),
        }
    }
}

fn task_slug(title: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_end_matches('-');
    if trimmed.is_empty() {
        "task".into()
    } else {
        trimmed
            .chars()
            .take(64)
            .collect::<String>()
            .trim_end_matches('-')
            .to_owned()
    }
}

pub fn render_redtape_rv1_markdown(contract: &WorkContract) -> PtResult<String> {
    contract.validate_public()?;
    if contract.verification.is_empty() {
        return Err(PtError::invalid(
            "redtape issue format requires at least one runnable verification command for Done-check",
        ));
    }
    let command = contract.verification[0].check.trim();
    if command.is_empty() || command.contains("```") {
        return Err(PtError::invalid(
            "redtape Done-check command must be non-empty and must not contain triple backticks",
        ));
    }
    let slug = task_slug(&contract.title);
    let proof = contract
        .proof
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("unit test");
    let mut out = format!(
        "> **Task:** `{slug}`\n> **Priority:** `prio:p2`\n> **Model:** `t2` · **Settlement:** `agent` · **Size:** `S` · **Proof:** `{proof}`\n> **Needs:** none\n\n## What\n\n{}\n",
        contract.outcome
    );
    if !contract.scope.is_empty() {
        let paths = contract
            .scope
            .iter()
            .map(|p| format!("`{p}`"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str("\n## Scope\n\n");
        out.push_str(&format!("- **Where** — {paths}\n"));
        out.push_str("- **Out of scope** — Changes outside the listed scope.\n");
    }
    if !contract.acceptance.is_empty() {
        out.push_str("\n## Acceptance\n\n");
        for item in &contract.acceptance {
            out.push_str(&format!("- {}\n", item.text));
        }
    }
    out.push_str("\n## Done-check\n\n```sh\n");
    out.push_str(command);
    out.push_str("\n```\n\nExit 0.\n");
    require_leak_free("redtape issue body", &out)?;
    let parsed = parse_issue_body(&out, &["task".to_string()]);
    if parsed.analysis.dialect != BodyDialect::RedtapeHand
        || !parsed.analysis.unknown_ranges.is_empty()
        || parsed.outcome != contract.outcome
        || parsed.scope != contract.scope
        || parsed
            .analysis
            .done_check
            .as_ref()
            .is_none_or(|d| d.command != command || d.exit != Some(0) || !d.fenced)
    {
        return Err(PtError::invalid(
            "public fields do not round-trip as valid Redtape RV1 Markdown",
        ));
    }
    Ok(out)
}

pub fn render_github_markdown(contract: &WorkContract) -> PtResult<String> {
    contract.validate_public()?;
    let body = render_plain_fields(
        &contract.outcome,
        &contract.acceptance,
        &contract.scope,
        &contract.verification,
        &contract.proof,
    );
    require_leak_free("issue body", &body)?;
    let parsed = parse_github_markdown(&body);
    if !parsed.structured_complete
        || parsed.outcome != contract.outcome
        || parsed.acceptance != contract.acceptance
        || parsed.scope != contract.scope
        || parsed.verification != contract.verification
        || parsed.proof != contract.proof
    {
        return Err(PtError::invalid(
            "public fields do not round-trip as unambiguous plain Markdown",
        ));
    }
    Ok(body)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Open,
    Code,
    Close,
}
struct Line {
    kind: Kind,
    text: String,
}
struct Section {
    start: usize,
    content: usize,
    end: usize,
    level: usize,
    name: String,
    lines: Vec<Line>,
}
#[derive(Default)]
struct Scan {
    sections: Vec<Section>,
    comments: Vec<(usize, usize)>,
    fenced: bool,
    unclosed: bool,
}

fn delimiter(line: &str) -> Option<(u8, usize, &str)> {
    let text = line.trim_start_matches(' ');
    if line.len() - text.len() > 3 {
        return None;
    }
    let first = *text.as_bytes().first()?;
    if !matches!(first, b'`' | b'~') {
        return None;
    }
    let n = text.bytes().take_while(|b| *b == first).count();
    (n >= 3).then_some((first, n, &text[n..]))
}

fn visible_line(
    line: &str,
    start: usize,
    comment: &mut Option<usize>,
    ranges: &mut Vec<(usize, usize)>,
) -> String {
    let mut out = String::new();
    let mut offset = 0;
    while offset < line.len() {
        if let Some(open) = *comment {
            let Some(end) = line[offset..].find("-->") else {
                break;
            };
            offset += end + 3;
            ranges.push((open, start + offset));
            *comment = None;
        } else if let Some(idx) = line[offset..].find("<!--") {
            out.push_str(&line[offset..offset + idx]);
            offset += idx;
            *comment = Some(start + offset);
            offset += 4;
        } else {
            out.push_str(&line[offset..]);
            break;
        }
    }
    out
}

fn scan(body: &str) -> Scan {
    let mut scan = Scan::default();
    let mut fence = None;
    let mut comment = None;
    let mut offset = 0;
    for raw in body.split_inclusive('\n') {
        let start = offset;
        offset += raw.len();
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (kind, text) = if let Some((ch, len)) = fence {
            if delimiter(line)
                .is_some_and(|(c, n, tail)| c == ch && n >= len && tail.trim().is_empty())
            {
                fence = None;
                (Kind::Close, String::new())
            } else {
                (Kind::Code, line.to_owned())
            }
        } else {
            let visible = visible_line(line, start, &mut comment, &mut scan.comments);
            if let Some((ch, len, tail)) = delimiter(&visible)
                && !(ch == b'`' && tail.contains('`'))
            {
                fence = Some((ch, len));
                scan.fenced = true;
                (Kind::Open, tail.trim().to_ascii_lowercase())
            } else {
                let heading = visible.trim_start_matches(' ');
                let level = heading.bytes().take_while(|b| *b == b'#').count();
                if visible.len() - heading.len() <= 3
                    && matches!(level, 2 | 3)
                    && heading[level..].starts_with([' ', '\t'])
                {
                    if let Some(prev) = scan.sections.last_mut() {
                        prev.end = start;
                    }
                    scan.sections.push(Section {
                        start,
                        content: offset,
                        end: body.len(),
                        level,
                        name: heading[level..].trim().to_ascii_lowercase(),
                        lines: Vec::new(),
                    });
                    continue;
                }
                (Kind::Text, visible)
            }
        };
        if let Some(sec) = scan.sections.last_mut() {
            sec.lines.push(Line { kind, text });
        }
    }
    scan.unclosed = fence.is_some() || comment.is_some();
    if let Some(open) = comment {
        scan.comments.push((open, body.len()));
    }
    scan
}

fn pack_marker(comment: &str) -> bool {
    let Some(inner) = comment
        .strip_prefix("<!-- task-pack ")
        .and_then(|s| s.strip_suffix(" -->"))
    else {
        return false;
    };
    let Some((key, digest)) = inner.split_once(" digest=") else {
        return false;
    };
    let Some((name, task)) = key.split_once('#') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && task.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && task.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !digest.is_empty()
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn plain_text(text: &str) -> bool {
    !text.is_empty()
        && text.trim() == text
        && !text.chars().any(char::is_control)
        && !text.contains(['<', '>'])
        && text.matches('`').count().is_multiple_of(2)
}
fn read_plain(body: &str, sections: &[Section]) -> Option<ParsedGitHubIssue> {
    let mut parsed = ParsedGitHubIssue::default();
    for section in sections {
        let text = body[section.content..section.end].trim();
        if text.is_empty() || section.level != 2 {
            return None;
        }
        if section.name == "outcome" {
            if !text.lines().all(|line| {
                line.is_empty()
                    || (plain_text(line)
                        && !line.starts_with(['#', '>'])
                        && !line.starts_with("- "))
            }) {
                return None;
            }
            parsed.outcome = text.into();
            continue;
        }
        for line in text.lines() {
            let item = line.strip_prefix("- ")?;
            match section.name.as_str() {
                "acceptance" => {
                    let checked = item.starts_with("[x] ");
                    let text = item.strip_prefix(if checked { "[x] " } else { "[ ] " })?;
                    if !plain_text(text) {
                        return None;
                    }
                    parsed.acceptance.push(AcceptanceCriterion {
                        text: text.into(),
                        checked,
                    });
                }
                "scope" => {
                    let path = item.strip_prefix('`')?.strip_suffix('`')?;
                    if !plain_text(path) || path.contains('`') {
                        return None;
                    }
                    parsed.scope.push(path.into());
                }
                "verification" => {
                    if let Some(proof) = item.strip_prefix("Proof: ") {
                        if !plain_text(proof) {
                            return None;
                        }
                        parsed.proof.push(proof.into());
                    } else {
                        if !plain_text(item) || item.to_ascii_lowercase().starts_with("proof:") {
                            return None;
                        }
                        parsed
                            .verification
                            .push(VerificationSpec { check: item.into() });
                    }
                }
                _ => return None,
            }
        }
    }
    if parsed.outcome.is_empty()
        || render_plain_fields(
            &parsed.outcome,
            &parsed.acceptance,
            &parsed.scope,
            &parsed.verification,
            &parsed.proof,
        ) != body
    {
        return None;
    }
    parsed.structured_complete = true;
    parsed.analysis.dialect = BodyDialect::Plain;
    parsed.analysis.round_trips = true;
    Some(parsed)
}

fn done_check(section: &Section) -> Option<DoneCheck> {
    let mut outside = Vec::new();
    let mut code = Vec::new();
    let mut fenced = false;
    let mut exit = None;
    let mut match_text = None;
    for line in &section.lines {
        match line.kind {
            Kind::Open => {
                let lang = line.text.split_whitespace().next().unwrap_or("");
                if fenced || !matches!(lang, "" | "sh" | "bash" | "shell" | "zsh" | "console") {
                    return None;
                }
                fenced = true;
            }
            Kind::Close => {}
            Kind::Code => code.push(line.text.as_str()),
            Kind::Text => {
                let text = line.text.trim();
                if text == "Exit" || text.starts_with("Exit ") || text.starts_with("Exit\t") {
                    if exit.is_some() {
                        return None;
                    }
                    let pin = text.strip_prefix("Exit ")?;
                    let pin = pin.strip_suffix('.').unwrap_or(pin);
                    let digits = if let Some((n, pattern)) = pin.split_once(", matching ") {
                        let pattern = pattern.strip_prefix('`')?.strip_suffix('`')?;
                        if pattern.contains('`') {
                            return None;
                        }
                        match_text = Some(pattern.into());
                        n
                    } else {
                        pin
                    };
                    if !digits.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    exit = Some(digits.parse().ok()?);
                } else {
                    outside.push(line.text.as_str());
                }
            }
        }
    }
    let command = if fenced { code } else { outside }
        .join("\n")
        .trim()
        .to_owned();
    if command.is_empty() || command == "_No response_" {
        return None;
    }
    Some(DoneCheck {
        command,
        exit,
        match_text,
        fenced,
    })
}

/// Compute the canonical lowercase hex SHA-256 digest of a raw `## Done-check` section body.
///
/// Exact normalization rule (aligned byte-for-byte with `remilia-sdk`'s `task-contract.mjs`):
/// 1. Replace CRLF (`\r\n`) with LF (`\n`).
/// 2. Trim leading and trailing whitespace (`.trim()`).
/// 3. Hash the resulting UTF-8 bytes with SHA-256 and return 64 lowercase hexadecimal digits.
pub fn done_check_command_digest(section_or_command: &str) -> String {
    let normalized = section_or_command.replace("\r\n", "\n");
    crate::sha256_hex(normalized.trim().as_bytes())
}

fn tc_fence_delimiter(line: &str) -> Option<(u8, usize, &str)> {
    let text = line.trim_start_matches(' ');
    if line.len() - text.len() > 3 {
        return None;
    }
    let first = *text.as_bytes().first()?;
    if !matches!(first, b'`' | b'~') {
        return None;
    }
    let n = text.bytes().take_while(|b| *b == first).count();
    (n >= 3).then_some((first, n, &text[n..]))
}

fn tc_strip_comments(line: &str, in_comment: &mut bool) -> String {
    let mut out = String::new();
    let mut offset = 0;
    while offset < line.len() {
        if *in_comment {
            let Some(end) = line[offset..].find("-->") else {
                break;
            };
            offset += end + 3;
            *in_comment = false;
        } else if let Some(idx) = line[offset..].find("<!--") {
            out.push_str(&line[offset..offset + idx]);
            offset += idx + 4;
            *in_comment = true;
        } else {
            out.push_str(&line[offset..]);
            break;
        }
    }
    out
}

fn tc_heading(line: &str) -> Option<&str> {
    let level = line.bytes().take_while(|b| *b == b'#').count();
    if !matches!(level, 2 | 3) {
        return None;
    }
    let rest = &line[level..];
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let name = rest.trim();
    (!name.is_empty()).then_some(name)
}

fn tc_is_exit_prefix(line: &str) -> bool {
    line == "Exit"
        || line
            .strip_prefix("Exit")
            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
}

fn tc_parse_exit(line: &str) -> Option<u8> {
    let rest = line.strip_prefix("Exit ")?;
    let trimmed = rest.trim_end_matches([' ', '\t']);
    let pin = trimmed.strip_suffix('.').unwrap_or(trimmed);
    let digits = if let Some((n, pattern)) = pin.split_once(", matching ") {
        let pattern = pattern.strip_prefix('`')?.strip_suffix('`')?;
        if pattern.contains('`') || pattern.contains('\n') {
            return None;
        }
        n
    } else {
        pin
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u8>().ok()
}

/// Extract and validate the `## Done-check` or `### Done-check` section from a GitHub issue body
/// and return its canonical lowercase hex SHA-256 digest matching `remilia-sdk`'s
/// `stack/redtape/scripts/task-contract.mjs` (`doneCheckDigest()`).
pub fn done_check_digest(body: &str) -> Option<String> {
    let normalized = body.replace("\r\n", "\n");
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut in_comment = false;

    for line in normalized.split('\n') {
        let raw = if let Some((ch, len)) = fence {
            if tc_fence_delimiter(line)
                .is_some_and(|(c, n, tail)| c == ch && n >= len && tail.trim().is_empty())
            {
                fence = None;
            }
            line.to_owned()
        } else {
            let visible = tc_strip_comments(line, &mut in_comment);
            if let Some((ch, len, tail)) = tc_fence_delimiter(&visible)
                && !(ch == b'`' && tail.contains('`'))
            {
                fence = Some((ch, len));
                visible
            } else if let Some(name) = tc_heading(&visible) {
                sections.push((name.to_owned(), Vec::new()));
                continue;
            } else {
                visible
            }
        };
        if let Some((_, lines)) = sections.last_mut() {
            lines.push(raw);
        }
    }

    let mut done_sections = sections.iter().filter(|(name, _)| name == "Done-check");
    let (_, lines) = done_sections.next()?;
    if done_sections.next().is_some() {
        return None;
    }
    let section_raw = lines.join("\n");
    let section_trimmed = section_raw.trim();
    if section_trimmed.is_empty() || section_trimmed == "_No response_" {
        return None;
    }

    let mut sec_fence: Option<(u8, usize)> = None;
    let mut block_count = 0usize;
    let mut block_char = 0u8;
    let mut block_lang = String::new();
    let mut block_lines: Vec<&str> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();
    let mut cur_text: Vec<&str> = Vec::new();

    for line in section_trimmed.split('\n') {
        if let Some((ch, len)) = sec_fence {
            if tc_fence_delimiter(line)
                .is_some_and(|(c, n, tail)| c == ch && n >= len && tail.trim().is_empty())
            {
                sec_fence = None;
            } else {
                block_lines.push(line);
            }
        } else if let Some((ch, len, tail)) = tc_fence_delimiter(line)
            && !(ch == b'`' && tail.contains('`'))
        {
            let content = cur_text.join("\n").trim().to_owned();
            if !content.is_empty() {
                text_parts.push(content);
            }
            cur_text.clear();
            block_count += 1;
            if block_count > 1 {
                return None;
            }
            block_char = ch;
            block_lang = tail
                .trim()
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            sec_fence = Some((ch, len));
        } else {
            cur_text.push(line);
        }
    }
    if sec_fence.is_some() {
        return None;
    }
    let tail_text = cur_text.join("\n").trim().to_owned();
    if !tail_text.is_empty() {
        text_parts.push(tail_text);
    }

    if block_count == 1
        && (block_char != b'`'
            || !matches!(
                block_lang.as_str(),
                "" | "sh" | "bash" | "zsh" | "shell" | "console"
            ))
    {
        return None;
    }

    let outside: Vec<&str> = text_parts.iter().flat_map(|p| p.split('\n')).collect();
    let exits: Vec<&str> = outside
        .iter()
        .copied()
        .filter(|l| tc_is_exit_prefix(l))
        .collect();
    if exits.len() > 1 {
        return None;
    }
    if let Some(exit_line) = exits.first() {
        tc_parse_exit(exit_line)?;
    }
    let command = if block_count == 1 {
        block_lines.join("\n")
    } else {
        outside
            .into_iter()
            .filter(|l| exits.first().is_none_or(|e| l != e))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let command = command.trim();
    if command.is_empty() || command == "_No response_" {
        return None;
    }

    Some(crate::sha256_hex(section_trimmed.as_bytes()))
}

fn split_scope_label(value: &str) -> Option<(&str, &str)> {
    for sep in [':', '\u{2014}'] {
        if let Some((label, rest)) = value.split_once(sep) {
            let normalized = label.trim().trim_matches('*').trim().to_ascii_lowercase();
            if matches!(normalized.as_str(), "where" | "creates" | "out of scope") {
                return Some((label, rest));
            }
        }
    }
    None
}

fn split_rv1_callout_field(segment: &str) -> Option<(String, &str)> {
    let trimmed = segment.trim();
    let rest = trimmed.strip_prefix("**")?;
    if let Some((key, after)) = rest.split_once(":**") {
        return Some((key.trim().to_ascii_lowercase(), after.trim()));
    }
    let (key, after) = rest.split_once("**:")?;
    Some((key.trim().to_ascii_lowercase(), after.trim()))
}

fn clean_rv1_scalar(raw: &str) -> Option<String> {
    let val = raw.trim().trim_matches('`').trim();
    if val.is_empty()
        || val.eq_ignore_ascii_case("none")
        || val.eq_ignore_ascii_case("_no response_")
    {
        None
    } else {
        Some(val.into())
    }
}

fn parse_rv1_callout(prefix: &str, out: &mut ParsedGitHubIssue) -> bool {
    let mut recognized = false;
    for raw in prefix.lines() {
        let line = raw.trim();
        if line.is_empty() || (line.starts_with("<!--") && line.ends_with("-->")) {
            continue;
        }
        let Some(quoted) = line.strip_prefix('>') else {
            return false;
        };
        let content = quoted.trim();
        if !content.starts_with("**") {
            return false;
        }
        recognized = true;
        for segment in content.split(['\u{00b7}', '|']) {
            let Some((key, rest)) = split_rv1_callout_field(segment) else {
                continue;
            };
            match key.as_str() {
                "spec" => {
                    if let Some(val) = clean_rv1_scalar(rest) {
                        out.analysis.spec = Some(val);
                    }
                }
                "priority" => {
                    if let Some(val) = clean_rv1_scalar(rest) {
                        out.analysis.priority = Some(val);
                    }
                }
                "settlement" => {
                    if let Some(val) = clean_rv1_scalar(rest) {
                        out.analysis.settlement = Some(val);
                    }
                }
                "needs" => {
                    for token in rest.split(',').map(str::trim) {
                        if let Some(clean) = clean_rv1_scalar(token) {
                            out.analysis.needs.push(clean);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    recognized
}

fn native_scope(section: &Section, out: &mut ParsedGitHubIssue) {
    let mut key = section.name.clone();
    for line in &section.lines {
        if line.kind != Kind::Text {
            continue;
        }
        let mut value = line.text.trim();
        value = value
            .strip_prefix("- ")
            .or_else(|| value.strip_prefix("* "))
            .unwrap_or(value);
        if let Some((label, rest)) = split_scope_label(value) {
            let normalized = label.trim().trim_matches('*').trim().to_ascii_lowercase();
            key = normalized;
            value = rest.trim().trim_start_matches('*').trim();
        }
        if value.is_empty() || value == "_No response_" {
            continue;
        }
        if key == "out of scope" {
            out.analysis.exclusions.push(value.into());
            continue;
        }
        let target = match key.as_str() {
            "where" => &mut out.scope,
            "creates" => &mut out.analysis.creates,
            _ => continue,
        };
        for path in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            target.push(path.trim_matches('`').to_owned());
        }
    }
}

fn native(body: &str, sections: &[Section], level: usize, out: &mut ParsedGitHubIssue) {
    out.analysis.dialect = if level == 2 {
        BodyDialect::RedtapeHand
    } else {
        BodyDialect::RedtapeForm
    };
    for section in sections {
        let raw = &body[section.content..section.end];
        match section.name.as_str() {
            "what" => out.outcome = raw.trim().to_owned(),
            "scope" | "where" | "creates" | "out of scope" => native_scope(section, out),
            "acceptance" | "acceptance criteria" | "rules out" => {
                out.analysis.acceptance_blocks.push(raw.into())
            }
            "needs" => out.analysis.needs.extend(
                section
                    .lines
                    .iter()
                    .filter(|l| l.kind == Kind::Text)
                    .map(|l| l.text.trim())
                    .filter(|s| {
                        let bare = s
                            .strip_prefix("- ")
                            .or_else(|| s.strip_prefix("* "))
                            .unwrap_or(s)
                            .trim();
                        !bare.is_empty()
                            && !bare.eq_ignore_ascii_case("none")
                            && !bare.eq_ignore_ascii_case("_no response_")
                    })
                    .map(str::to_owned),
            ),
            "spec" => out.analysis.spec = Some(raw.trim().into()),
            "attribution" => out.analysis.attribution = Some(raw.trim().into()),
            "done-check" => {
                out.analysis.done_check = done_check(section);
                if out.analysis.done_check.is_none() {
                    out.analysis.warnings.push("ambiguous done-check".into());
                    out.analysis.dialect = BodyDialect::Ambiguous;
                }
            }
            _ => out
                .analysis
                .unknown_ranges
                .push((section.start, section.end)),
        }
    }
}

pub fn parse_github_markdown(body: &str) -> ParsedGitHubIssue {
    parse_issue_body(body, &[])
}

pub fn parse_issue_body(body: &str, labels: &[String]) -> ParsedGitHubIssue {
    let scan = scan(body);
    let mut out = ParsedGitHubIssue {
        outcome: body.into(),
        ..Default::default()
    };
    let mut seen = BTreeSet::new();
    let duplicate = scan.sections.iter().any(|s| !seen.insert(&s.name));
    let what = scan.sections.iter().find(|s| s.name == "what");
    let plain = scan.sections.iter().any(|s| s.name == "outcome");
    let marked: Vec<_> = scan
        .comments
        .iter()
        .map(|&(a, b)| &body[a..b])
        .filter(|s| s.starts_with("<!-- task-pack"))
        .collect();
    let labeled = labels.iter().any(|s| s == "task-pack");
    let mixed = scan.sections.windows(2).any(|s| s[0].level != s[1].level);
    if scan.unclosed || duplicate || mixed || (what.is_some() && plain) {
        out.analysis.dialect = BodyDialect::Ambiguous;
        out.analysis
            .warnings
            .push("unclosed structure, duplicate or mixed headings".into());
    } else if labeled || !marked.is_empty() {
        if labeled && marked.len() == 1 && pack_marker(marked[0]) {
            out.analysis.dialect = BodyDialect::GeneratedPack;
        } else {
            out.analysis.dialect = BodyDialect::Ambiguous;
            out.analysis
                .warnings
                .push("incomplete or conflicting pack markers".into());
        }
    } else if let Some(what) = what {
        if let Some(first) = scan.sections.first()
            && first.start > 0
            && !parse_rv1_callout(&body[..first.start], &mut out)
        {
            out.analysis.unknown_ranges.push((0, first.start));
        }
        native(body, &scan.sections, what.level, &mut out);
        return out;
    } else if plain {
        if !scan.fenced
            && scan.comments.is_empty()
            && let Some(parsed) = read_plain(body, &scan.sections)
        {
            return parsed;
        }
        out.analysis.dialect = BodyDialect::Ambiguous;
        out.analysis
            .warnings
            .push("noncanonical plain body; preserve original bytes".into());
    }
    if !body.is_empty() {
        out.analysis.unknown_ranges.push((0, body.len()));
    }
    out
}
