use regex::Regex;
use std::sync::LazyLock;

static HTML_COMMENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
static BADGE_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*\[!\[[^\]]*\]\([^)]*\)\]\([^)]*\)\s*$").unwrap());
static IMAGE_ONLY_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*!\[[^\]]*\]\([^)]*\)\s*$").unwrap());
static HORIZONTAL_RULE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(?:---+|\*\*\*+|___+)\s*$").unwrap());
pub(super) static MULTI_BLANK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

/// Remove template noise from Markdown prose, keeping fenced code intact.
pub(super) fn filter_markdown_body(body: &str) -> String {
    let mut result = String::with_capacity(body.len());
    let mut fence = None;
    let mut segment_start = 0;
    let mut end = 0;

    for line in body.split_inclusive('\n') {
        let start = end;
        end += line.len();
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() > 3 {
            continue;
        }
        let Some(marker @ (b'`' | b'~')) = trimmed.bytes().next() else {
            continue;
        };
        let length = trimmed.bytes().take_while(|&byte| byte == marker).count();
        let rest = &trimmed[length..];
        if let Some((opened_with, minimum)) = fence {
            if marker == opened_with
                && length >= minimum
                && rest.trim_end_matches([' ', '\t', '\r', '\n']).is_empty()
            {
                result.push_str(&body[segment_start..end]);
                segment_start = end;
                fence = None;
            }
        } else if length >= 3 && (marker == b'~' || !rest.contains('`')) {
            filter_prose(&mut result, &body[segment_start..start]);
            segment_start = start;
            fence = Some((marker, length));
        }
    }

    if fence.is_some() {
        result.push_str(&body[segment_start..]);
    } else {
        filter_prose(&mut result, &body[segment_start..]);
    }
    result.trim().to_owned()
}

fn filter_prose(output: &mut String, text: &str) {
    let text = HTML_COMMENT_RE.replace_all(text, "");
    let text = BADGE_LINE_RE.replace_all(&text, "");
    let text = IMAGE_ONLY_LINE_RE.replace_all(&text, "");
    let text = HORIZONTAL_RULE_RE.replace_all(&text, "");
    output.push_str(&MULTI_BLANK_RE.replace_all(&text, "\n\n"));
}
