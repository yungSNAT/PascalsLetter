use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
use regex::Regex;
use std::borrow::Cow;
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
    // Convert bare CRs for the parser without moving any source offsets.
    let mut source = Cow::Borrowed(body);
    for (index, _) in body.match_indices('\r') {
        if !body[index + 1..].starts_with('\n') {
            source.to_mut().replace_range(index..index + 1, "\n");
        }
    }
    let mut result = String::with_capacity(body.len());
    let mut prose_start = 0;
    for (event, range) in Parser::new(&source).into_offset_iter() {
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) = event {
            // Keep container markers, indentation and the original line endings.
            let start = prose_start
                + source[prose_start..range.start]
                    .rfind('\n')
                    .map_or(0, |newline| newline + 1);
            let mut end = range.end;
            if !source[..end].ends_with('\n') {
                end += source[end..]
                    .split_inclusive('\n')
                    .next()
                    .map_or(0, str::len);
            }
            filter_prose(&mut result, &body[prose_start..start]);
            result.push_str(&body[start..end]);
            prose_start = end;
        }
    }
    filter_prose(&mut result, &body[prose_start..]);
    result.trim().to_owned()
}

fn filter_prose(output: &mut String, text: &str) {
    let text = HTML_COMMENT_RE.replace_all(text, "");
    let text = BADGE_LINE_RE.replace_all(&text, "");
    let text = IMAGE_ONLY_LINE_RE.replace_all(&text, "");
    let text = HORIZONTAL_RULE_RE.replace_all(&text, "");
    output.push_str(&MULTI_BLANK_RE.replace_all(&text, "\n\n"));
}
