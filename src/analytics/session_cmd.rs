//! Compares RTK-routed vs raw commands in a coding session.

use crate::core::tracking::{Tracker, program_in_words};
use crate::core::utils::{days_ago_cutoff, format_tokens};
use crate::discover::is_already_rtk;
use crate::discover::lexer::{
    ShellDialect, blank_comments, shell_split, split_for_permissions, unattestable_either_reading,
};
use crate::discover::provider::{
    ClaudeProvider, ExtractedCommand, SessionProvider, TokenUsage, ToolOutputBytes, ToolTally,
    UNNAMED_TOOL,
};
use crate::discover::registry::{
    Classification, ExcludePattern, classify_command, collapse_line_continuations,
    collapse_line_continuations_ignoring_quotes, compile_exclude_patterns,
    normalize_transparent_prefixes, rewrite_command_precompiled, split_command_chain,
};
use anyhow::{Context, Result};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A summarized session for display.
struct SessionSummary {
    id: String,
    date: String,
    total_cmds: usize,
    rtk_cmds: usize,
    output_tokens: usize,
}

impl SessionSummary {
    fn adoption_pct(&self) -> f64 {
        if self.total_cmds == 0 {
            return 0.0;
        }
        self.rtk_cmds as f64 / self.total_cmds as f64 * 100.0
    }
}

/// Count RTK-covered commands from extracted commands.
/// A command is "covered" if it either:
/// - is an explicit rtk invocation, excluding `rtk bypass` (see `is_already_rtk` —
///   bypass deliberately runs the raw command unfiltered, so it must not count as
///   adopted usage), or
/// - would be rewritten by the hook (classify_command returns Supported)
///
/// Chained commands (e.g. "cd ./path && rtk ls") are split so each part
/// is classified independently — matching the discover module's behavior.
fn count_rtk_commands(cmds: &[ExtractedCommand]) -> (usize, usize, usize) {
    let mut total: usize = 0;
    let mut rtk: usize = 0;
    for c in cmds {
        let parts = split_command_chain(&c.command);
        for part in &parts {
            total += 1;
            if is_already_rtk(part)
                || matches!(classify_command(part), Classification::Supported { .. })
            {
                rtk += 1;
            }
        }
    }
    let output: usize = cmds.iter().filter_map(|c| c.output_len).sum();
    (total, rtk, output)
}

fn progress_bar(pct: f64, width: usize) -> String {
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "@".repeat(filled), ".".repeat(empty))
}

/// Total the tool output in `paths`, with how many of the logs could be read.
fn sum_tool_output(provider: &impl SessionProvider, paths: &[PathBuf]) -> (ToolOutputBytes, usize) {
    let mut total = ToolOutputBytes::default();
    let mut logs_read = 0;
    for path in paths {
        if let Ok(output) = provider.tool_output_bytes(path) {
            total.bash += output.bash;
            total.all += output.all;
            total.unparsed_lines += output.unparsed_lines;
            logs_read += 1;
        }
    }
    (total, logs_read)
}

/// Bash's share of all tool output, and what the figure covers. `rtk gain` has
/// no such denominator: it counts only the commands RTK filtered.
fn tool_output_report(output: &ToolOutputBytes, logs_read: usize, logs_total: usize) -> String {
    let mut report = if output.all == 0 {
        format!("No tool output logged in these sessions ({logs_read} of {logs_total} read).")
    } else {
        format!(
            "Bash share of tool output: {:.0}% ({} of {} bytes, {} of {} sessions)\n  \
             Only Bash reaches RTK's default hook, so `rtk gain` leaves out the rest.\n  \
             Text in logged tool results, after any filtering. \
             Images and subagent logs are not counted.",
            output.bash as f64 / output.all as f64 * 100.0,
            format_tokens(output.bash),
            format_tokens(output.all),
            logs_read,
            logs_total,
        )
    };
    if output.unparsed_lines > 0 {
        report.push_str(&format!(
            "\n  Log lines that could not be read, so are not counted: {}",
            output.unparsed_lines
        ));
    }
    report
}

/// Total API usage in `paths`, with how many of the logs could be read.
fn sum_token_usage(paths: &[PathBuf]) -> (TokenUsage, usize) {
    ClaudeProvider.token_usage(paths)
}

/// Where the billed tokens went, by kind. RTK shrinks tool results, which
/// reach the model as input, so this is the denominator its savings sit in.
fn token_usage_report(usage: &TokenUsage, logs_read: usize, logs_total: usize) -> String {
    let total = usage.total();
    if total == 0 {
        return format!(
            "No API usage logged in these sessions ({logs_read} of {logs_total} read)."
        );
    }
    let mut report = format!(
        "Where the tokens go ({} from API usage, {logs_read} of {logs_total} sessions):",
        format_tokens(total)
    );
    for (label, tokens) in [
        ("Cache reads", usage.cache_read),
        ("Cache writes", usage.cache_write),
        ("Fresh input", usage.input),
        ("Output", usage.output),
    ] {
        let pct = tokens as f64 / total as f64 * 100.0;
        report.push_str(&format!(
            "\n  {label:<13}{:>9}  {pct:>3.0}%",
            format_tokens(tokens)
        ));
    }
    report.push_str(
        "\n  Token counts, not cost: each kind bills at its own rate. Tool results reach \
         the model as input and, depending on caching, may count in the cache rows. \
         Subagent logs are not counted.",
    );
    report
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteKind {
    Single,
    Double,
    AnsiC,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeredocKind {
    Top,
    CommandSub { paren_depth: usize },
    Backtick { in_double: bool },
    Arith { paren_depth: usize },
    ParamBrace,
}

struct HeredocFrame {
    kind: HeredocKind,
    quote: Option<QuoteKind>,
    pending: Vec<(String, bool)>,
}

impl HeredocFrame {
    fn new(kind: HeredocKind) -> Self {
        Self {
            kind,
            quote: None,
            pending: Vec::new(),
        }
    }
}

fn is_shell_boundary(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>')
}

fn step_char(s: &str, i: usize) -> usize {
    i + s[i..].chars().next().expect("valid index").len_utf8()
}

fn skip_continuations(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i) == Some(&b'\\') && bytes.get(i + 1) == Some(&b'\n') {
        i += 2;
    }
    i
}

fn byte_after_continuations(bytes: &[u8], i: usize) -> Option<(u8, usize)> {
    let next = skip_continuations(bytes, i);
    bytes.get(next).map(|&b| (b, next + 1))
}

fn dollar_quote(bytes: &[u8], i: usize) -> Option<(QuoteKind, usize)> {
    if bytes.get(i) != Some(&b'$') {
        return None;
    }
    match byte_after_continuations(bytes, i + 1) {
        Some((b'\'', next)) => Some((QuoteKind::AnsiC, next)),
        Some((b'"', next)) => Some((QuoteKind::Double, next)),
        _ => None,
    }
}

fn step_back_continuations(bytes: &[u8], mut pos: usize, floor: usize) -> usize {
    while pos >= floor + 2
        && bytes[pos - 1] == b'\n'
        && bytes[floor..pos - 1]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count()
            % 2
            == 1
    {
        pos -= 2;
    }
    pos
}

fn optional_fd_start(bytes: &[u8], op: usize, copied: usize) -> usize {
    let mut fd = op;
    let mut saw_digit = false;
    loop {
        let prev = step_back_continuations(bytes, fd, copied);
        if prev > copied && bytes[prev - 1].is_ascii_digit() {
            fd = prev - 1;
            saw_digit = true;
        } else {
            fd = prev;
            break;
        }
    }
    if !saw_digit {
        return op;
    }
    if fd == 0 {
        return 0;
    }
    let before = step_back_continuations(bytes, fd, copied);
    if before == 0 || is_shell_boundary(bytes[before - 1]) {
        fd
    } else {
        op
    }
}

fn push_substitution(
    bytes: &[u8],
    i: usize,
    in_double: bool,
    allow_bare: bool,
    word_start: bool,
    frames: &mut Vec<HeredocFrame>,
) -> Option<usize> {
    if bytes[i] == b'`' {
        frames.push(HeredocFrame::new(HeredocKind::Backtick { in_double }));
        return Some(i + 1);
    }
    if !matches!(bytes[i], b'$' | b'<' | b'>' | b'(') {
        return None;
    }
    match (bytes[i], byte_after_continuations(bytes, i + 1)) {
        (b'$', Some((b'(', p1))) => {
            if let Some((b'(', p2)) = byte_after_continuations(bytes, p1) {
                frames.push(HeredocFrame::new(HeredocKind::Arith { paren_depth: 2 }));
                Some(p2)
            } else {
                frames.push(HeredocFrame::new(HeredocKind::CommandSub {
                    paren_depth: 1,
                }));
                Some(p1)
            }
        }
        (b'$', Some((b'{', p1))) => {
            frames.push(HeredocFrame::new(HeredocKind::ParamBrace));
            Some(p1)
        }
        (b'<' | b'>', Some((b'(', p1))) if allow_bare => {
            frames.push(HeredocFrame::new(HeredocKind::CommandSub {
                paren_depth: 1,
            }));
            Some(p1)
        }
        (b'(', Some((b'(', p1))) if allow_bare && word_start => {
            frames.push(HeredocFrame::new(HeredocKind::Arith { paren_depth: 2 }));
            Some(p1)
        }
        _ => None,
    }
}

fn step_paren(frames: &mut Vec<HeredocFrame>, top: usize, b: u8) -> bool {
    match &mut frames[top].kind {
        HeredocKind::Arith { paren_depth } | HeredocKind::CommandSub { paren_depth } => {
            if b == b'(' {
                *paren_depth += 1;
            } else if b == b')' {
                *paren_depth -= 1;
                if *paren_depth == 0 {
                    frames.pop();
                    return true;
                }
            }
        }
        HeredocKind::Top | HeredocKind::Backtick { .. } | HeredocKind::ParamBrace => {}
    }
    false
}

fn escape_end(src: &str, i: usize) -> (usize, bool) {
    match src.as_bytes().get(i + 1) {
        Some(&b'\n') => (i + 2, true),
        Some(_) => (step_char(src, i + 1), false),
        None => (i + 1, false),
    }
}

fn is_backtick_escape(bytes: &[u8], i: usize, in_double: bool) -> bool {
    bytes[i] == b'\\'
        && bytes.get(i + 1).is_some_and(|&next| {
            matches!(next, b'`' | b'\\' | b'$' | b'\n') || (in_double && next == b'"')
        })
}

fn comment_end(src: &str, bytes: &[u8], start: usize, kind: HeredocKind) -> usize {
    if let HeredocKind::Backtick { in_double } = kind {
        let mut i = start + 1;
        while let Some(&b) = bytes.get(i) {
            if b == b'\n' || b == b'`' {
                return i;
            }
            i += if is_backtick_escape(bytes, i, in_double) {
                2
            } else {
                1
            };
        }
        return bytes.len();
    }
    src[start..].find('\n').map_or(src.len(), |n| start + n)
}

struct HeredocScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    out: String,
    frames: Vec<HeredocFrame>,
    i: usize,
    copied: usize,
    word_start: bool,
}

impl<'a> HeredocScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            out: String::with_capacity(src.len()),
            frames: vec![HeredocFrame::new(HeredocKind::Top)],
            i: 0,
            copied: 0,
            word_start: true,
        }
    }

    fn step_double_quoted(&mut self, top: usize, b: u8) {
        if let Some(next) =
            push_substitution(self.bytes, self.i, true, false, false, &mut self.frames)
        {
            self.i = next;
            self.word_start = true;
            return;
        }
        if b == b'\\' {
            if matches!(
                self.frames[top].kind,
                HeredocKind::Backtick { in_double: true }
            ) && self.bytes.get(self.i + 1) == Some(&b'"')
            {
                self.frames[top].quote = None;
                self.word_start = false;
                self.i += 2;
                return;
            }
            self.i = escape_end(self.src, self.i).0;
            self.word_start = false;
            return;
        }
        if b == b'"' {
            self.frames[top].quote = None;
        }
        self.word_start = false;
        self.i = step_char(self.src, self.i);
    }

    fn step_quoted(&mut self, top: usize, q: QuoteKind, b: u8) {
        if matches!(self.frames[top].kind, HeredocKind::Backtick { .. }) && b == b'`' {
            self.frames.pop();
            self.word_start = false;
            self.i += 1;
            return;
        }
        match q {
            QuoteKind::Single => {
                if let HeredocKind::Backtick { in_double } = self.frames[top].kind
                    && is_backtick_escape(self.bytes, self.i, in_double)
                {
                    self.i += 2;
                    self.word_start = false;
                    return;
                }
                if b == b'\'' {
                    self.frames[top].quote = None;
                }
                self.word_start = false;
                self.i = step_char(self.src, self.i);
            }
            QuoteKind::AnsiC => {
                if b == b'\'' {
                    self.frames[top].quote = None;
                    self.i += 1;
                } else if b == b'\\' && self.bytes.get(self.i + 1).is_some_and(|&nb| nb != b'\n') {
                    self.i = step_char(self.src, self.i + 1);
                } else {
                    self.i = step_char(self.src, self.i);
                }
                self.word_start = false;
            }
            QuoteKind::Double => self.step_double_quoted(top, b),
        }
    }

    fn try_open_quote(&mut self, top: usize, b: u8) -> bool {
        if let Some((quote, next)) = dollar_quote(self.bytes, self.i) {
            self.frames[top].quote = Some(quote);
            self.i = next;
        } else if matches!(b, b'\'' | b'"') {
            self.frames[top].quote = Some(if b == b'\'' {
                QuoteKind::Single
            } else {
                QuoteKind::Double
            });
            self.i += 1;
        } else {
            return false;
        }
        self.word_start = false;
        true
    }

    fn step_nested_expansion(&mut self, top: usize, kind: HeredocKind, b: u8) {
        if let Some(next) =
            push_substitution(self.bytes, self.i, false, false, false, &mut self.frames)
        {
            self.i = next;
            self.word_start = true;
            return;
        }
        if kind == HeredocKind::ParamBrace {
            if self.try_open_quote(top, b) {
                return;
            }
            if b == b'}' {
                self.frames.pop();
                self.word_start = false;
                self.i += 1;
            } else {
                self.i = step_char(self.src, self.i);
            }
            return;
        }
        let popped = step_paren(&mut self.frames, top, b);
        self.word_start = if popped { false } else { is_shell_boundary(b) };
        self.i = step_char(self.src, self.i);
    }

    fn skip_heredoc_bodies(&mut self, top: usize) {
        while !self.frames[top].pending.is_empty() && self.i < self.src.len() {
            let raw_end = self.src[self.i..]
                .find('\n')
                .map_or(self.src.len(), |n| self.i + n + 1);
            let line = self.src[self.i..raw_end]
                .strip_suffix('\n')
                .unwrap_or(&self.src[self.i..raw_end]);
            let line_no_cr = line.strip_suffix('\r').unwrap_or(line);
            let (delim, strip_tabs) = &self.frames[top].pending[0];
            let candidate = if *strip_tabs {
                line_no_cr.trim_start_matches('\t')
            } else {
                line_no_cr
            };
            if candidate == delim {
                self.frames[top].pending.remove(0);
            }
            self.i = raw_end;
            self.copied = self.i;
        }
    }

    fn try_consume_heredoc(&mut self, top: usize) -> bool {
        let p1 = skip_continuations(self.bytes, self.i + 1);
        if self.bytes.get(p1) != Some(&b'<') {
            return false;
        }
        let p2 = skip_continuations(self.bytes, p1 + 1);
        if self.bytes.get(p2) == Some(&b'<') {
            self.i = p2 + 1;
            self.word_start = true;
            return true;
        }
        let op_start = optional_fd_start(self.bytes, self.i, self.copied);
        let strip_tabs = self.bytes.get(p2) == Some(&b'-');
        let mut d = if strip_tabs { p2 + 1 } else { p2 };
        loop {
            d = skip_continuations(self.bytes, d);
            if matches!(self.bytes.get(d), Some(b' ' | b'\t')) {
                d += 1;
            } else {
                break;
            }
        }
        let (delim, next) = read_heredoc_delimiter(self.src, d);
        if let Some(delim) = delim {
            self.out.push_str(&self.src[self.copied..op_start]);
            self.out.push(' ');
            self.copied = next;
            self.frames[top].pending.push((delim, strip_tabs));
        }
        self.i = next;
        self.word_start = true;
        true
    }

    fn step_unquoted_escape(&mut self, top: usize, kind: HeredocKind) {
        if matches!(kind, HeredocKind::Backtick { in_double: true })
            && self.bytes.get(self.i + 1) == Some(&b'"')
        {
            self.frames[top].quote = Some(QuoteKind::Double);
            self.word_start = false;
            self.i += 2;
            return;
        }
        let (next, cont) = escape_end(self.src, self.i);
        if !cont {
            self.word_start = false;
        }
        self.i = next;
    }

    fn step_code(&mut self, top: usize, kind: HeredocKind, b: u8) {
        if b == b'#' && self.word_start {
            self.i = comment_end(self.src, self.bytes, self.i, kind);
            return;
        }
        if b == b'\n' {
            self.out.push_str(&self.src[self.copied..=self.i]);
            self.i += 1;
            self.copied = self.i;
            self.word_start = true;
            self.skip_heredoc_bodies(top);
            return;
        }
        if matches!(kind, HeredocKind::Backtick { .. }) && b == b'`' {
            self.frames.pop();
            self.word_start = false;
            self.i += 1;
            return;
        }
        if b == b'<' && self.try_consume_heredoc(top) {
            return;
        }
        if let Some(next) = push_substitution(
            self.bytes,
            self.i,
            false,
            true,
            self.word_start,
            &mut self.frames,
        ) {
            self.i = next;
            self.word_start = true;
            return;
        }
        let popped = step_paren(&mut self.frames, top, b);
        if self.try_open_quote(top, b) {
            return;
        }
        self.word_start = if popped { false } else { is_shell_boundary(b) };
        self.i = step_char(self.src, self.i);
    }

    fn scan(mut self) -> String {
        while let Some(&b) = self.bytes.get(self.i) {
            let top = self.frames.len() - 1;
            let kind = self.frames[top].kind;
            if let Some(q) = self.frames[top].quote {
                self.step_quoted(top, q, b);
            } else if b == b'\\' {
                self.step_unquoted_escape(top, kind);
            } else if matches!(kind, HeredocKind::Arith { .. } | HeredocKind::ParamBrace) {
                self.step_nested_expansion(top, kind, b);
            } else {
                self.step_code(top, kind, b);
            }
        }
        self.out.push_str(&self.src[self.copied..]);
        self.out
    }
}

/// `command` with every heredoc body and closing delimiter removed, keeping
/// header lines intact, so a heredoc body line never names the call's program
/// when the heredoc's own command is `cd` or absent.
fn blank_heredoc_bodies(command: &str) -> std::borrow::Cow<'_, str> {
    if !command.contains("<<") && !command.contains("<\\\n") {
        return std::borrow::Cow::Borrowed(command);
    }
    std::borrow::Cow::Owned(HeredocScanner::new(command).scan())
}

fn read_single_delim(command: &str, mut i: usize, delim: &mut String) -> Option<usize> {
    while let Some(c) = command[i..].chars().next() {
        i += c.len_utf8();
        if c == '\'' {
            return Some(i);
        }
        delim.push(c);
    }
    None
}

fn read_ansi_c_delim(command: &str, mut i: usize, delim: &mut String) -> Option<usize> {
    let mut ansi_span = String::new();
    while let Some(c) = command[i..].chars().next() {
        i += c.len_utf8();
        if c == '\'' {
            let (decoded, _) = crate::discover::lexer::decode_ansi_c(&ansi_span);
            delim.push_str(decoded.split('\0').next().unwrap_or_default());
            return Some(i);
        }
        ansi_span.push(c);
        if c == '\\'
            && let Some(esc) = command[i..].chars().next()
        {
            ansi_span.push(esc);
            i += esc.len_utf8();
        }
    }
    None
}

fn read_double_delim(command: &str, mut i: usize, delim: &mut String) -> Option<usize> {
    while let Some(c) = command[i..].chars().next() {
        i += c.len_utf8();
        if c == '"' {
            return Some(i);
        }
        if c == '\\' {
            match command[i..].chars().next() {
                Some('\n') => i += 1,
                Some(esc @ ('$' | '`' | '"' | '\\')) => {
                    delim.push(esc);
                    i += 1;
                }
                _ => delim.push('\\'),
            }
        } else {
            delim.push(c);
        }
    }
    None
}

fn read_delim_quote(
    command: &str,
    quote: QuoteKind,
    start: usize,
    delim: &mut String,
) -> Option<usize> {
    match quote {
        QuoteKind::Single => read_single_delim(command, start, delim),
        QuoteKind::AnsiC => read_ansi_c_delim(command, start, delim),
        QuoteKind::Double => read_double_delim(command, start, delim),
    }
}

/// Read one shell delimiter word starting at byte `start`, unquoting `'...'`,
/// `"..."`, `$'...'`, `$"..."` and `\` escapes (whilst skipping unquoted and
/// double-quoted `\<LF>` continuations), and return `(delimiter, next_byte)`.
/// An empty quoted word (`<<''`, `<<""`, `<<$''`) yields `Some("")`, whereas a
/// missing or unclosed-quote word yields `None`.
fn read_heredoc_delimiter(command: &str, mut i: usize) -> (Option<String>, usize) {
    let bytes = command.as_bytes();
    let mut delim = String::new();
    let mut quoted = false;
    while let Some(c) = command[i..].chars().next() {
        if c == '\\' {
            i += 1;
            if let Some(esc) = command[i..].chars().next() {
                if esc != '\n' {
                    delim.push(esc);
                }
                i += esc.len_utf8();
            }
            continue;
        }
        if c.is_ascii() && is_shell_boundary(c as u8) {
            break;
        }
        let opened = dollar_quote(bytes, i).or_else(|| match c {
            '\'' => Some((QuoteKind::Single, i + 1)),
            '"' => Some((QuoteKind::Double, i + 1)),
            _ => None,
        });
        if let Some((quote, next)) = opened {
            quoted = true;
            let Some(end) = read_delim_quote(command, quote, next, &mut delim) else {
                return (None, command.len());
            };
            i = end;
            continue;
        }
        delim.push(c);
        i += c.len_utf8();
    }
    let valid = !delim.is_empty() || quoted;
    (valid.then_some(delim), i)
}

fn unused_substitution_marker(s1: &str, s2: &str, s3: Option<&str>) -> String {
    let mut marker = "…".to_owned();
    while s1.contains(&marker) || s2.contains(&marker) || s3.is_some_and(|s| s.contains(&marker)) {
        marker.push('_');
    }
    marker
}

/// The program a Bash call's output is credited to: the first part of its
/// chain, across lines and subshells, that runs something other than `cd`, so
/// `cd app && cargo test` is cargo. Heredoc bodies are skipped, and the chain is
/// split with its line continuations collapsed as bash joins the lines (iterating
/// with substitution blanking until convergence so nested quotes inside `$(...)`
/// do not hide a trailing `\<newline>` or another `$(...)`). A part is named as
/// RTK records it (`cat f` is `read`, for `rtk read`) only when the whole
/// command's rewrite, split the same way, has the part's own rewrite at the
/// same position; any other part, and every part when the 2 splits differ in
/// length, is named as typed. Any word holding a blanked substitution in the
/// program's place is named `(substitution)`. `excluded` and `prefixes` are the
/// hook's, compiled and normalised.
fn bash_program(command: &str, excluded: &[ExcludePattern], prefixes: &[String]) -> String {
    let stripped = blank_heredoc_bodies(command);
    // The hook defers an unattestable command (a substitution or heredoc among them) unrewritten.
    let hooked = (!unattestable_either_reading(command, ShellDialect::Posix))
        .then(|| rewrite_command_precompiled(command, excluded, prefixes))
        .flatten();
    // Split the text the rewrite split, its line continuations collapsed as bash
    // joins the lines, whether or not the hook rewrites it.
    let collapsed = collapse_line_continuations(&stripped);
    let collapsed_no_quotes = collapse_line_continuations_ignoring_quotes(&collapsed);
    let marker = unused_substitution_marker(&collapsed, &collapsed_no_quotes, hooked.as_deref());
    let blank = |text: &str| blank_substitutions_with_marker(&blank_comments(text).code, &marker);
    let hooked = hooked.map(|whole| blank(&whole).0);
    let (mut code, mut saw_subst) = blank(&collapsed);
    for _ in 0..=code.matches("\\\n").count() {
        let std::borrow::Cow::Owned(next) = collapse_line_continuations(&code) else {
            break;
        };
        if next == code {
            break;
        }
        let (reblanked, more) = blank(&next);
        saw_subst |= more;
        code = reblanked;
    }
    let parts = split_for_permissions(&code);
    let hooked_parts = hooked
        .as_deref()
        .map(split_for_permissions)
        .filter(|hooked_parts| hooked_parts.len() == parts.len());
    parts
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            let rewritten = hooked_parts.as_ref().and_then(|hooked_parts| {
                rewrite_command_precompiled(part, excluded, prefixes)
                    .filter(|rewritten| rewritten == hooked_parts[i])
            });
            match rewritten {
                Some(rewritten) => {
                    let mut words = shell_split(&rewritten);
                    // From `rtk` on, past any prefix the rewrite keeps in front.
                    let rtk = words.iter().position(|w| w == "rtk").unwrap_or(0);
                    program_in_words(words.split_off(rtk))
                }
                None => program_in_words(shell_split(part)),
            }
        })
        .find(|program| !program.is_empty() && program != "cd")
        .map(|program| {
            if saw_subst && program.contains(&marker) {
                "(substitution)".to_string()
            } else {
                program
            }
        })
        .unwrap_or_else(|| "(none)".to_string())
}

fn substitution_span_end(bytes: &[u8], i: usize, double: bool) -> Option<usize> {
    match bytes[i] {
        b'`' => Some(backtick_end(bytes, i)),
        b'$' => dollar_expansion_end(bytes, i, true),
        b'<' | b'>' if !double => match byte_after_continuations(bytes, i + 1) {
            Some((b'(', _)) => Some(substitution_end(bytes, i)),
            _ => None,
        },
        _ => None,
    }
}

fn step_outer_byte(bytes: &[u8], i: usize, double: &mut bool) -> usize {
    match bytes[i] {
        b'\\' => i + 2,
        b'"' => {
            *double = !*double;
            i + 1
        }
        b'\'' if !*double => literal_quote_end(bytes, i + 1, false),
        b'$' if !*double => match dollar_quote(bytes, i) {
            Some((QuoteKind::AnsiC, next)) => literal_quote_end(bytes, next, true),
            Some((QuoteKind::Double, next)) => {
                *double = true;
                next
            }
            _ => i + 1,
        },
        _ => i + 1,
    }
}

/// `command` with each command, arithmetic and process substitution replaced
/// by `marker`, plus whether any substitution was replaced, so its `(` starts
/// no part and its command is never the call's program: `X=$(pwd) make` is make.
/// Quoting follows the shell: single quotes are literal, and `<(`/`>(` count
/// only unquoted.
fn blank_substitutions_with_marker(command: &str, marker: &str) -> (String, bool) {
    let bytes = command.as_bytes();
    let mut out = String::with_capacity(command.len());
    let mut double = false;
    let (mut i, mut copied) = (0, 0);
    let mut replaced = false;
    while i < bytes.len() {
        if let Some(end) = substitution_span_end(bytes, i, double) {
            out.push_str(&command[copied..i]);
            out.push_str(marker);
            replaced = true;
            i = end;
            copied = i;
            continue;
        }
        i = step_outer_byte(bytes, i, &mut double);
    }
    out.push_str(&command[copied..]);
    (out, replaced)
}

fn literal_quote_end(bytes: &[u8], mut i: usize, ansi_c: bool) -> usize {
    while let Some(&b) = bytes.get(i) {
        if b == b'\'' {
            return i + 1;
        }
        i += if ansi_c && b == b'\\' { 2 } else { 1 };
    }
    bytes.len()
}

fn backtick_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b'`' {
            return i + 1;
        }
        i += if b == b'\\' { 2 } else { 1 };
    }
    bytes.len()
}

fn dollar_expansion_end(bytes: &[u8], dollar: usize, in_double: bool) -> Option<usize> {
    match byte_after_continuations(bytes, dollar + 1) {
        Some((b'{', next)) => Some(param_brace_end(bytes, next)),
        Some((b'(', _)) => Some(substitution_end(bytes, dollar)),
        Some((b'\'', next)) if !in_double => Some(literal_quote_end(bytes, next, true)),
        Some((b'"', next)) if !in_double => Some(double_quote_end(bytes, next)),
        _ => None,
    }
}

fn double_quote_end(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            i += 2;
        } else if b == b'$' {
            i = dollar_expansion_end(bytes, i, true).unwrap_or(i + 1);
        } else if b == b'`' {
            i = backtick_end(bytes, i);
        } else if b == b'"' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn param_brace_end(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            i += 2;
        } else if b == b'$' {
            i = dollar_expansion_end(bytes, i, false).unwrap_or(i + 1);
        } else if b == b'`' {
            i = backtick_end(bytes, i);
        } else if b == b'\'' {
            i = literal_quote_end(bytes, i + 1, false);
        } else if b == b'"' {
            i = double_quote_end(bytes, i + 1);
        } else if b == b'}' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

#[cfg(test)]
fn blank_substitutions(command: &str) -> String {
    blank_substitutions_with_marker(command, "…").0
}

/// The byte after the `$(...)`, `<(...)` or `>(...)` substitution opening at
/// `start`: past the `)` that balances its `(`, quoted text skipped; the end of
/// `bytes` when it never closes. Only parentheses are balanced, so an unopened
/// `)` such as a `case` pattern's ends the substitution early.
fn substitution_end(bytes: &[u8], start: usize) -> usize {
    let mut i = skip_continuations(bytes, start + 1);
    let mut depth = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            i += 2;
        } else if b == b'$' {
            i = dollar_expansion_end(bytes, i, false).unwrap_or(i + 1);
        } else if b == b'`' {
            i = backtick_end(bytes, i);
        } else if b == b'\'' {
            i = literal_quote_end(bytes, i + 1, false);
        } else if b == b'"' {
            i = double_quote_end(bytes, i + 1);
        } else if b == b'(' {
            depth += 1;
            i += 1;
        } else if b == b')' {
            depth -= 1;
            i += 1;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// Tool output in a set of session logs, by tool and, for Bash, by program.
#[derive(Default)]
struct Breakdown {
    by_tool: HashMap<String, ToolTally>,
    by_program: HashMap<String, ToolTally>,
    logs_read: usize,
    unparsed_lines: usize,
}

fn tally_breakdown(paths: &[PathBuf]) -> Breakdown {
    let mut breakdown = Breakdown::default();
    let (excluded, prefixes) = crate::core::config::hook_rewrite_params();
    let excluded = compile_exclude_patterns(&excluded);
    let prefixes = normalize_transparent_prefixes(&prefixes);
    for path in paths {
        let Ok(log) = ClaudeProvider::tool_results(path) else {
            continue;
        };
        breakdown.logs_read += 1;
        breakdown.unparsed_lines += log.unparsed_lines;
        for (id, bytes) in log.bytes {
            let tool = log.names.get(&id).map_or(UNNAMED_TOOL, String::as_str);
            add_call(
                breakdown.by_tool.entry(tool.to_string()).or_default(),
                bytes,
            );
            if tool == "Bash" {
                let program = log.bash_commands.get(&id).map_or_else(
                    || "(none)".to_string(),
                    |command| bash_program(command, &excluded, &prefixes),
                );
                add_call(breakdown.by_program.entry(program).or_default(), bytes);
            }
        }
    }
    breakdown
}

fn add_call(tally: &mut ToolTally, bytes: usize) {
    tally.calls += 1;
    tally.bytes += bytes;
}

/// A table row's name, cut to fit its 28-character column.
fn clip(name: &str) -> String {
    name.chars().take(27).collect()
}

/// Largest first, then by name, at most `limit` rows.
fn largest(tallies: &HashMap<String, ToolTally>, limit: usize) -> Vec<(&str, ToolTally)> {
    let mut rows: Vec<(&str, ToolTally)> = tallies
        .iter()
        .map(|(name, t)| (name.as_str(), *t))
        .collect();
    rows.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then_with(|| a.0.cmp(b.0)));
    rows.truncate(limit);
    rows
}

const BREAKDOWN_ROWS: usize = 10;
/// Days of session logs `rtk session` reads.
const BREAKDOWN_DAYS: u64 = 30;

/// Which tools and programs filled the agent's context, and what RTK's own
/// record says it saved on each program. `saved` is `None` when RTK's tracking
/// database could not be read.
fn breakdown_report(
    breakdown: &Breakdown,
    saved: Option<&HashMap<String, usize>>,
    logs_total: usize,
) -> String {
    let all: usize = breakdown.by_tool.values().map(|t| t.bytes).sum();
    if all == 0 {
        return format!(
            "No tool output logged in the last {BREAKDOWN_DAYS} days ({} of {logs_total} sessions read).{}",
            breakdown.logs_read,
            unread_lines_note(breakdown.unparsed_lines)
        );
    }
    let mut report = format!(
        "Tool output by tool, last {BREAKDOWN_DAYS} days ({} of {logs_total} sessions):\n  \
         {:<28}{:>7}{:>9}{:>7}",
        breakdown.logs_read, "Tool", "Calls", "Tokens", "Share"
    );
    for (tool, tally) in largest(&breakdown.by_tool, BREAKDOWN_ROWS) {
        report.push_str(&format!(
            "\n  {:<28}{:>7}{:>9}{:>6.0}%",
            clip(tool),
            tally.calls,
            format_tokens(tally.bytes / 4),
            tally.bytes as f64 / all as f64 * 100.0
        ));
    }
    report.push_str(&more_rows_note(&breakdown.by_tool, "tools"));
    if !breakdown.by_program.is_empty() {
        report.push_str(&format!(
            "\nBash output by program:\n  {:<28}{:>7}{:>9}{:>9}",
            "Program", "Calls", "Tokens", "Saved"
        ));
        for (program, tally) in largest(&breakdown.by_program, BREAKDOWN_ROWS) {
            let saved = saved.map_or_else(
                || "-".to_string(),
                |saved| format_tokens(saved.get(program).copied().unwrap_or(0)),
            );
            report.push_str(&format!(
                "\n  {:<28}{:>7}{:>9}{saved:>9}",
                clip(program),
                tally.calls,
                format_tokens(tally.bytes / 4),
            ));
        }
        report.push_str(&more_rows_note(&breakdown.by_program, "programs"));
    }
    report.push_str(
        "\n  Tokens are estimated as text bytes / 4, as RTK estimates them, from the \
         text each call returned after any filtering. Images and subagent logs are \
         not counted.",
    );
    report.push_str(match saved {
        Some(_) => {
            "\n  Saved is RTK's own record of what it cut, estimated the same way, for \
             commands run in the last 30 days, from every project and agent that ran RTK, so it need not come \
             from these sessions."
        }
        None => "\n  Saved is blank: RTK's tracking database could not be read.",
    });
    report.push_str(&unread_lines_note(breakdown.unparsed_lines));
    report
}

/// The line saying how many rows a table left out, or nothing when it left none.
fn more_rows_note(tallies: &HashMap<String, ToolTally>, what: &str) -> String {
    match tallies.len().saturating_sub(BREAKDOWN_ROWS) {
        0 => String::new(),
        more => format!("\n  ({more} more {what})"),
    }
}

/// The line saying how many log lines could not be read, or nothing when all were.
fn unread_lines_note(unparsed_lines: usize) -> String {
    if unparsed_lines == 0 {
        return String::new();
    }
    format!("\n  Log lines that could not be read, so are not counted: {unparsed_lines}")
}

/// Sort `paths` newest first, calling `mtime` once per file. A file it can't date counts as the
/// Unix epoch; files with the same time keep their order.
fn sort_newest_first(paths: &mut [PathBuf], mut mtime: impl FnMut(&Path) -> Option<SystemTime>) {
    paths.sort_by_cached_key(|p| Reverse(mtime(p).unwrap_or(SystemTime::UNIX_EPOCH)));
}

pub fn run(_verbose: u8) -> Result<()> {
    let provider = ClaudeProvider;
    let sessions = provider
        .discover_sessions(None, Some(BREAKDOWN_DAYS))
        .context("Failed to discover Claude Code sessions")?;

    if sessions.is_empty() {
        println!("No Claude Code sessions found in the last 30 days.");
        println!("Make sure Claude Code has been used at least once.");
        return Ok(());
    }

    // Group JSONL files by parent session (ignore subagent files)
    let mut session_files: Vec<PathBuf> = sessions
        .into_iter()
        .filter(|p| {
            // Skip subagent files — only top-level session JSONL
            !p.to_string_lossy().contains("subagents")
        })
        .collect();

    sort_newest_first(&mut session_files, |p| {
        fs::metadata(p).and_then(|m| m.modified()).ok()
    });

    let breakdown = tally_breakdown(&session_files);
    let logs_in_window = session_files.len();

    // Take top 10
    session_files.truncate(10);

    // Every log counts, including those the table skips for having no Bash:
    // leaving them out would flatter Bash's share.
    let (tool_output, logs_read) = sum_tool_output(&provider, &session_files);

    let mut summaries: Vec<SessionSummary> = Vec::new();

    for path in &session_files {
        let cmds = match provider.extract_commands(path) {
            Ok(c) => c,
            Err(_) => continue,
        };

        if cmds.is_empty() {
            continue;
        }

        let (total_cmds, rtk_cmds, output_tokens) = count_rtk_commands(&cmds);

        // Extract session ID from filename
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let short_id = &id[..id.floor_char_boundary(8)];

        // Extract date from mtime
        let date = fs::metadata(path)
            .and_then(|m| m.modified())
            .map(|t| {
                let elapsed = std::time::SystemTime::now()
                    .duration_since(t)
                    .unwrap_or_default();
                let days = elapsed.as_secs() / 86400;
                if days == 0 {
                    "Today".to_string()
                } else if days == 1 {
                    "Yesterday".to_string()
                } else {
                    format!("{}d ago", days)
                }
            })
            .unwrap_or_else(|_| "?".to_string());

        summaries.push(SessionSummary {
            id: short_id.to_string(),
            date,
            total_cmds,
            rtk_cmds,
            output_tokens,
        });
    }

    if summaries.is_empty() {
        println!("No sessions with Bash commands found.");
        return Ok(());
    }

    // Display table
    let header = "RTK Session Overview (last 10)";
    println!("{}", header);
    println!("{}", "-".repeat(70));
    println!(
        "{:<12} {:<12} {:>5} {:>5} {:>9} {:<7} {:>8}",
        "Session", "Date", "Cmds", "RTK", "Adoption", "", "Output"
    );
    println!("{}", "-".repeat(70));

    let mut total_cmds = 0;
    let mut total_rtk = 0;

    for s in &summaries {
        let pct = s.adoption_pct();
        let bar = progress_bar(pct, 5);
        total_cmds += s.total_cmds;
        total_rtk += s.rtk_cmds;

        println!(
            "{:<12} {:<12} {:>5} {:>5} {:>8.0}% {:<7} {:>8}",
            s.id,
            s.date,
            s.total_cmds,
            s.rtk_cmds,
            pct,
            bar,
            format_tokens(s.output_tokens),
        );
    }

    println!("{}", "-".repeat(70));

    let avg_adoption = if total_cmds > 0 {
        total_rtk as f64 / total_cmds as f64 * 100.0
    } else {
        0.0
    };
    println!("Average adoption: {:.0}%", avg_adoption);
    println!(
        "{}",
        tool_output_report(&tool_output, logs_read, session_files.len())
    );
    let (usage, usage_logs) = sum_token_usage(&session_files);
    println!(
        "{}",
        token_usage_report(&usage, usage_logs, session_files.len())
    );
    let saved = Tracker::new()
        .and_then(|tracker| tracker.saved_by_program_since(days_ago_cutoff(BREAKDOWN_DAYS)))
        .ok();
    println!(
        "{}",
        breakdown_report(&breakdown, saved.as_ref(), logs_in_window)
    );
    println!("Tip: Run `rtk discover` to find missed RTK opportunities");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tracking::program_name;
    use crate::discover::provider::ExtractedCommand;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn make_cmd(command: &str, output_len: Option<usize>) -> ExtractedCommand {
        ExtractedCommand {
            command: command.to_string(),
            output_len,
            session_id: "test".to_string(),
            tool_use_id: "toolu_test".to_string(),
            output_content: None,
            is_error: false,
            sequence_index: 0,
        }
    }

    #[test]
    fn test_sort_newest_first_dates_each_file_once() {
        let mut paths: Vec<PathBuf> = (0..100)
            .map(|i| PathBuf::from(format!("{i}.jsonl")))
            .collect();
        let mut reads = 0;
        sort_newest_first(&mut paths, |p| {
            reads += 1;
            // 0 can't be dated; 1 and 2 share a time; each later file is newer.
            let i: u64 = p.file_stem()?.to_str()?.parse().ok()?;
            (i != 0).then(|| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i.max(2) * 60))
        });
        assert_eq!(reads, 100, "one metadata read per file");
        let expected: Vec<PathBuf> = (3..100)
            .rev()
            .chain([1, 2, 0])
            .map(|i| PathBuf::from(format!("{i}.jsonl")))
            .collect();
        assert_eq!(paths, expected);
    }

    // --- Progress bar ---

    #[test]
    fn test_progress_bar_boundaries() {
        assert_eq!(progress_bar(0.0, 5), ".....");
        assert_eq!(progress_bar(100.0, 5), "@@@@@");
        assert_eq!(progress_bar(50.0, 5), "@@@..");
    }

    // --- tool output share ---

    #[test]
    fn test_sum_tool_output_counts_only_readable_logs() {
        let mut log = NamedTempFile::new().expect("create tempfile");
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"abc"}]}}"#;
        writeln!(log, "{}", line).expect("write line");
        let missing = log.path().with_extension("missing");

        let (total, logs_read) =
            sum_tool_output(&ClaudeProvider, &[log.path().to_path_buf(), missing]);

        assert_eq!(total.all, 3);
        assert_eq!(logs_read, 1);
    }

    #[test]
    fn test_tool_output_report_says_when_lines_did_not_parse() {
        let output = ToolOutputBytes {
            bash: 1,
            all: 4,
            unparsed_lines: 2,
        };
        let report = tool_output_report(&output, 9, 10);
        assert!(
            report.starts_with("Bash share of tool output: 25% (1 of 4 bytes, 9 of 10 sessions)")
        );
        assert!(report.ends_with("Log lines that could not be read, so are not counted: 2"));
    }

    #[test]
    fn test_token_usage_report_splits_by_kind() {
        let usage = TokenUsage {
            input: 20_000,
            cache_write: 80_000,
            cache_read: 1_860_000,
            output: 40_000,
        };
        let report = token_usage_report(&usage, 9, 10);
        assert_eq!(
            report,
            "Where the tokens go (2.0M from API usage, 9 of 10 sessions):\n  \
             Cache reads       1.9M   93%\n  \
             Cache writes     80.0K    4%\n  \
             Fresh input      20.0K    1%\n  \
             Output           40.0K    2%\n  \
             Token counts, not cost: each kind bills at its own rate. Tool results reach \
             the model as input and, depending on caching, may count in the cache rows. \
             Subagent logs are not counted."
        );
    }

    #[test]
    fn test_token_usage_report_without_usage() {
        let report = token_usage_report(&TokenUsage::default(), 2, 3);
        assert_eq!(
            report,
            "No API usage logged in these sessions (2 of 3 read)."
        );
    }

    /// A resumed or forked session copies its history into a new log, so the
    /// same message can sit in 2 logs: it counts once across them.
    #[test]
    fn test_sum_token_usage_counts_a_message_once_across_logs() {
        let line = r#"{"type":"assistant","message":{"id":"m","usage":{"input_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":5,"output_tokens":7}}}"#;
        let other = r#"{"type":"assistant","message":{"id":"n","usage":{"input_tokens":1,"output_tokens":1}}}"#;
        let mut first = NamedTempFile::new().expect("create tempfile");
        writeln!(first, "{line}").expect("write line");
        let mut resumed = NamedTempFile::new().expect("create tempfile");
        // A subagent turn kept inline is not the session's own.
        let sidechain = r#"{"type":"assistant","isSidechain":true,"message":{"id":"s","usage":{"input_tokens":100}}}"#;
        writeln!(resumed, "{line}\n{other}\n{sidechain}").expect("write lines");

        let (usage, logs_read) =
            sum_token_usage(&[first.path().to_path_buf(), resumed.path().to_path_buf()]);

        assert_eq!(usage.total(), 19);
        assert_eq!(logs_read, 2);
    }

    #[test]
    fn test_sum_token_usage_adds_the_logs_it_can_read() {
        let mut log = NamedTempFile::new().expect("create tempfile");
        let line = r#"{"type":"assistant","message":{"id":"m","usage":{"input_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":5,"output_tokens":7}}}"#;
        writeln!(log, "{line}").expect("write line");
        let missing = log.path().with_extension("missing");

        let (usage, logs_read) = sum_token_usage(&[log.path().to_path_buf(), missing]);

        assert_eq!(usage.total(), 17);
        assert_eq!(logs_read, 1);
    }

    #[test]
    fn test_tool_output_report_without_output() {
        let report = tool_output_report(&ToolOutputBytes::default(), 1, 1);
        assert_eq!(
            report,
            "No tool output logged in these sessions (1 of 1 read)."
        );
    }

    #[test]
    fn test_tool_output_report_without_output_still_says_what_it_missed() {
        let output = ToolOutputBytes {
            unparsed_lines: 2,
            ..ToolOutputBytes::default()
        };
        let report = tool_output_report(&output, 3, 10);
        assert!(report.starts_with("No tool output logged in these sessions (3 of 10 read)."));
        assert!(report.ends_with("could not be read, so are not counted: 2"));
    }

    // --- count_rtk_commands: core counting logic ---

    #[test]
    fn test_count_all_rtk() {
        let cmds = vec![
            make_cmd("rtk git status", Some(200)),
            make_cmd("rtk cargo test", Some(5000)),
            make_cmd("rtk git log -10", Some(800)),
        ];
        let (total, rtk, output) = count_rtk_commands(&cmds);
        assert_eq!(total, 3);
        assert_eq!(rtk, 3);
        assert_eq!(output, 6000);
    }

    #[test]
    fn test_count_hook_rewritten_commands() {
        // Hook rewrites "git status" → "rtk git status" but JSONL logs the original.
        // count_rtk_commands should detect these via classify_command.
        let cmds = vec![
            make_cmd("git status", Some(500)),
            make_cmd("cargo test", Some(3000)),
            make_cmd("echo hello", Some(100)),
        ];
        let (total, rtk, output) = count_rtk_commands(&cmds);
        assert_eq!(total, 3);
        // git status + cargo test are supported by RTK, echo is not
        assert_eq!(rtk, 2);
        assert_eq!(output, 3600);
    }

    #[test]
    fn test_count_mixed_explicit_and_hook() {
        let cmds = vec![
            make_cmd("rtk git status", Some(200)),  // explicit rtk
            make_cmd("git log -5", Some(1000)),     // hook-rewritten (logged as raw)
            make_cmd("rtk cargo test", Some(5000)), // explicit rtk
            make_cmd("echo hello", None),           // not supported
        ];
        let (total, rtk, output) = count_rtk_commands(&cmds);
        assert_eq!(total, 4);
        assert_eq!(rtk, 3); // rtk git status + git log + rtk cargo test
        assert_eq!(output, 6200);
    }

    #[test]
    fn test_count_unsupported_commands_not_counted() {
        let cmds = vec![
            make_cmd("echo hello", Some(100)),
            make_cmd("mkdir -p /tmp/foo", Some(10)),
            make_cmd("cd /tmp", Some(5)),
        ];
        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 3);
        assert_eq!(rtk, 0);
    }

    #[test]
    fn test_count_rtk_bypass_not_counted_as_adopted() {
        // `rtk bypass <cmd>` deliberately runs the raw command unfiltered — it must
        // not count as adopted rtk usage, or the session report would flatter
        // itself via its own escape hatch (mirrors discover::is_already_rtk).
        let cmds = vec![
            make_cmd("rtk bypass git log -20", Some(2000)),
            make_cmd("rtk git status", Some(200)),
        ];
        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 2);
        assert_eq!(rtk, 1, "only the explicit non-bypass rtk invocation counts");
    }

    #[test]
    fn test_count_empty_commands() {
        let cmds: Vec<ExtractedCommand> = vec![];
        let (total, rtk, output) = count_rtk_commands(&cmds);
        assert_eq!(total, 0);
        assert_eq!(rtk, 0);
        assert_eq!(output, 0);
    }

    // --- chained commands ---

    #[test]
    fn test_count_chained_commands_split() {
        // "cd ./path && rtk ls" is one ExtractedCommand but two logical commands.
        // cd is ignored/unsupported, ls is supported → 1 out of 2 covered.
        let cmds = vec![make_cmd("cd ./your/app/path && rtk ls", Some(200))];
        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 2, "chain should split into 2 commands");
        assert_eq!(rtk, 1, "only 'rtk ls' is RTK-covered");
    }

    #[test]
    fn test_count_chained_all_supported() {
        // Both parts are RTK-supported
        let cmds = vec![make_cmd("git status && git log -5", Some(500))];
        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 2, "chain should split into 2 commands");
        assert_eq!(rtk, 2, "both git commands are RTK-covered");
    }

    #[test]
    fn test_count_chained_with_semicolon() {
        let cmds = vec![make_cmd("cd /tmp; git status; echo done", Some(100))];
        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 3, "semicolon chain splits into 3 commands");
        assert_eq!(rtk, 1, "only git status is RTK-covered");
    }

    #[test]
    fn test_count_chained_no_false_inflation() {
        // Single command should still count as 1
        let cmds = vec![make_cmd("git status", Some(100))];
        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 1);
        assert_eq!(rtk, 1);
    }

    // --- adoption_pct ---

    #[test]
    fn test_adoption_pct_zero_division() {
        let s = SessionSummary {
            id: "x".to_string(),
            date: "Today".to_string(),
            total_cmds: 0,
            rtk_cmds: 0,
            output_tokens: 0,
        };
        assert_eq!(s.adoption_pct(), 0.0);
    }

    #[test]
    fn test_adoption_pct_75_percent() {
        let s = SessionSummary {
            id: "x".to_string(),
            date: "Today".to_string(),
            total_cmds: 20,
            rtk_cmds: 15,
            output_tokens: 0,
        };
        assert_eq!(s.adoption_pct(), 75.0);
    }

    // --- End-to-end: parse real JSONL and count ---

    #[test]
    fn test_parse_jsonl_session_and_count() {
        // Simulate a session with 3 Bash commands: 2 rtk, 1 raw
        let jsonl = [
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"rtk git status"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"On branch main"}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"git log -5"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"commit abc123\ncommit def456"}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"rtk cargo test"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":"test result: ok. 5 passed"}]}}"#,
        ];

        let mut tmp = NamedTempFile::new().expect("create tempfile");
        for line in &jsonl {
            writeln!(tmp, "{}", line).expect("write line");
        }

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(tmp.path()).expect("parse JSONL");

        let (total, rtk, _output) = count_rtk_commands(&cmds);
        assert_eq!(total, 3, "should find 3 Bash commands");
        // All 3 are RTK-covered: 2 explicit "rtk ..." + 1 hook-rewritten "git log"
        assert_eq!(rtk, 3, "all 3 commands should be RTK-covered");
    }

    #[test]
    fn test_parse_jsonl_ignores_non_bash_tools() {
        // Read/Grep/Edit tools should NOT be counted
        let jsonl = [
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/tmp/foo"}}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Grep","input":{"pattern":"TODO"}}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"rtk git status"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":"clean"}]}}"#,
        ];

        let mut tmp = NamedTempFile::new().expect("create tempfile");
        for line in &jsonl {
            writeln!(tmp, "{}", line).expect("write line");
        }

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(tmp.path()).expect("parse JSONL");

        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 1, "only Bash tool should be counted");
        assert_eq!(rtk, 1, "the one Bash command is rtk");
    }

    #[test]
    fn test_parse_empty_session() {
        // Session with no Bash commands at all
        let jsonl = [
            r#"{"type":"user","message":{"role":"user","content":"Hello"}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":"Hi there!"}}"#,
        ];

        let mut tmp = NamedTempFile::new().expect("create tempfile");
        for line in &jsonl {
            writeln!(tmp, "{}", line).expect("write line");
        }

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(tmp.path()).expect("parse JSONL");

        assert!(cmds.is_empty(), "no Bash commands = empty");
    }

    #[test]
    fn test_parse_jsonl_chained_command() {
        // Claude often runs "cd ./path && git status" as a single Bash call.
        // The adoption metric should split the chain and count each part.
        let jsonl = [
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cd ./your/app/path && rtk ls"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"file1.rs\nfile2.rs"}]}}"#,
        ];

        let mut tmp = NamedTempFile::new().expect("create tempfile");
        for line in &jsonl {
            writeln!(tmp, "{}", line).expect("write line");
        }

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(tmp.path()).expect("parse JSONL");

        assert_eq!(cmds.len(), 1, "one Bash tool call");
        let (total, rtk, _) = count_rtk_commands(&cmds);
        assert_eq!(total, 2, "chain splits into cd + rtk ls");
        assert_eq!(rtk, 1, "rtk ls is covered, cd is not");
    }

    fn log_file(lines: &[&str]) -> NamedTempFile {
        let mut tmp = NamedTempFile::new().expect("create tempfile");
        for line in lines {
            writeln!(tmp, "{}", line).expect("write line");
        }
        tmp
    }

    /// [`bash_program`] with no hook exclusions or prefixes.
    fn program(command: &str) -> String {
        bash_program(command, &[], &[])
    }

    #[test]
    fn test_bash_program_follows_the_hooks_exclusions_and_prefixes() {
        // An excluded `cat` runs as typed, so RTK records nothing under `read` for it.
        let excluded = compile_exclude_patterns(&["cat".to_string()]);
        assert_eq!(bash_program("cat src/main.rs", &excluded, &[]), "cat");
        assert_eq!(bash_program("head -20 src/main.rs", &excluded, &[]), "read");
        let prefixes = normalize_transparent_prefixes(&["shadowenv exec --".to_string()]);
        assert_eq!(
            bash_program("shadowenv exec -- git status", &[], &prefixes),
            "git"
        );
        assert_eq!(program("shadowenv exec -- git status"), "shadowenv");
    }

    #[test]
    fn test_bash_program_skips_cd_and_rtk() {
        assert_eq!(program("cd app && cargo test"), "cargo");
        assert_eq!(program("rtk git status"), "git");
        assert_eq!(program("FOO=1 pytest -q"), "pytest");
        assert_eq!(program("cd app"), "(none)");
        assert_eq!(program(""), "(none)");
    }

    #[test]
    fn test_bash_program_names_a_rewritten_program_as_rtk_records_it() {
        // The log keeps the command as typed; RTK's tracking keeps the name it
        // ran it as (`rtk read`, `rtk rg`), so both sides must key on that.
        assert_eq!(program("cat src/main.rs"), "read");
        assert_eq!(program("head -20 src/main.rs"), "read");
        assert_eq!(program("tail -20 src/main.rs"), "read");
        assert_eq!(program("rg foo src"), "rg");
        assert_eq!(program_name("rtk read"), "read");
        assert_eq!(program_name("rtk rg"), "rg");
    }

    #[test]
    fn test_bash_program_reads_quoted_assignments() {
        assert_eq!(program("MSG=\"hello world\" cargo test"), "cargo");
        assert_eq!(
            program("GH_TOKEN=\"$(gh auth token -u X || echo none)\" gh api y"),
            "gh"
        );
        assert_eq!(program("FOO='a b' cargo test"), "cargo");
    }

    #[test]
    fn test_bash_program_reads_past_newlines_comments_and_subshells() {
        assert_eq!(program("cd app\ncargo test"), "cargo");
        assert_eq!(program("# build\ncargo build"), "cargo");
        assert_eq!(program("(cd x && make)"), "make");
        // A substitution is an argument, never the call's program.
        assert_eq!(
            program("cd $(git rev-parse --show-toplevel) && cargo test"),
            "cargo"
        );
        assert_eq!(program("X=$(pwd) make"), "make");
        assert_eq!(program("FOO=$(date +%s) cargo test"), "cargo");
        assert_eq!(program("X=`pwd` make"), "make");
        assert_eq!(
            program("cd $(dirname $(git rev-parse --show-toplevel)) && cargo test"),
            "cargo"
        );
        assert_eq!(program("N=$((1+2)) make"), "make");
        assert_eq!(program("diff <(sort a) <(sort b)"), "diff");
        // A substitution as the program word runs a program the text cannot name.
        assert_eq!(program("$(which cargo) test"), "(substitution)");
        assert_eq!(program("`which cargo` test"), "(substitution)");
        assert_eq!(program("$(echo car)go test"), "(substitution)");
        assert_eq!(program("foo$(echo bar) baz"), "(substitution)");
        assert_eq!(program("$(pwd)/run.sh x"), "run.sh");
    }

    #[test]
    fn test_blank_substitutions_follows_quoting_and_escapes() {
        for (command, blanked) in [
            ("echo '$(a)' \"$(b)\" \\$(c)", "echo '$(a)' \"…\" \\$(c)"),
            ("x $(echo ')' \")\" \\)) y", "x … y"),
            ("x \"<(a)\" >(b) `c \\` d` y", "x \"<(a)\" … … y"),
            ("x $(never closed", "x …"),
            ("\\é $(a) ü", "\\é … ü"),
            ("x $(a) \\", "x … \\"),
            ("x '$(a)", "x '$(a)"),
        ] {
            assert_eq!(blank_substitutions(command), blanked, "{command}");
        }
    }

    #[test]
    fn test_bash_program_names_a_part_as_typed_where_the_hook_leaves_it() {
        // The hook rewrites the whole command or leaves it; `rtk read` is never
        // a pipeline stage, and a heredoc leaves the whole command as typed.
        assert_eq!(program("cat src/main.rs | sort"), "cat");
        assert_eq!(program("cat src/main.rs | grep foo"), "cat");
        assert_eq!(
            program("cat notes.txt && python3 - <<'EOF'\nprint(1)\nEOF"),
            "cat"
        );
        assert_eq!(program("cat src/main.rs"), "read");
        // A part the hook leaves stays as typed when another part's rewrite holds its rewrite.
        assert_eq!(program("cat a | sort && cat ab"), "cat");
        assert_eq!(
            program("cat a | grep x && echo 'rtk read a' && cargo test"),
            "cat"
        );
        assert_eq!(program("cat a | grep x && cat a"), "cat");
        // The hook collapses line continuations before it splits: it runs
        // `rtk read a && rtk git status`.
        assert_eq!(program("cat a \\\n&& git status"), "read");
        // Bash and the hook delete the `\<NL>` inside `&&`, so the hook reads
        // `cd x && cat a` and runs `cd x && rtk read a`.
        assert_eq!(program("cd x &\\\n& cat a"), "read");
        // Inside single quotes a `\<NL>` is no continuation: one part, as typed.
        assert_eq!(program("echo 'x \\\n&& cat a'"), "echo");
        // A command the hook leaves is split with its continuations collapsed
        // too, as bash joins the lines: no program is named after a line break.
        assert_eq!(program("cd \"$(pwd)\" && \\\n  cargo test"), "cargo");
        assert_eq!(program("cd app && \\\ncargo test > out.txt"), "cargo");
        // Bash runs make with X set; a leading assignment is not the program.
        assert_eq!(program("X=$(pwd) \\\nmake"), "make");
        // A heredoc's own command comes before its body, so a continuation in
        // the body cannot change the name unless that command is `cd` or
        // absent; heredoc bodies themselves are skipped so body lines never
        // pose as commands.
        assert_eq!(
            program("cat notes.txt && python3 - <<'EOF'\nx = 1 + \\\n2\nEOF"),
            "cat"
        );
        assert_eq!(
            program("cd x && python3 - <<'EOF'\nprint(1 + \\\n2)\nEOF"),
            "python3"
        );
        assert_eq!(program("<<'EOF'\nmake\nEOF"), "(none)");
        assert_eq!(program("cd x && << EOF\nmake\nEOF"), "(none)");
        assert_eq!(program("cd x && <<'EOF'\nmake\nEOF"), "(none)");
        assert_eq!(program("cd x && <<'EOF'\nmake \\\nEOF"), "(none)");
        assert_eq!(program("cd x <<'EOF'\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("<<'EOF' cat\nmake\nEOF"), "cat");
        assert_eq!(
            program("cd x && <<-'EOF'\n\tmake\n\tEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(program("cat <<\\EOF && echo ok\nmake\nEOF"), "cat");
        assert_eq!(program("echo ok <<\\"), "echo");
        assert_eq!(program("echo \"\\\"<<\" && \\ls"), "echo");
        assert_eq!(program("# <<EOF\ncargo test"), "cargo");
        assert_eq!(program("cd x <<< \"hello\"\nmake"), "make");
        assert_eq!(program("cd \"$(grep -l \"it's\" f)\" && \\\nmake"), "make");
        // A blank line between parts is no part on either side.
        assert_eq!(program("cd app &&\n\ncat a"), "read");
    }

    #[test]
    fn test_heredoc_utf8_delimiters() {
        assert_eq!(program("cd x <<'—'\nmake\n—\ncargo test"), "cargo");
        assert_eq!(program("cd x <<éof\nmake\néof\ncargo test"), "cargo");
        assert_eq!(program("cd x <<\\éof\nmake\néof\ncargo test"), "cargo");
        assert_eq!(
            program("echo \\é \"héllo\" <<'éof'\nmake\néof\ncargo test"),
            "echo"
        );
    }

    #[test]
    fn test_heredoc_skips_arithmetic_bitshifts() {
        assert_eq!(program("N=$((1 << 4))\ncargo test"), "cargo");
        assert_eq!(program("N=\"$((1 << 4))\"\ncargo test"), "cargo");
        assert_eq!(
            program("N=$(( (1 << 2) + $(echo 3) + $((4 << 1)) ))\ncargo test"),
            "cargo"
        );
        assert_eq!(program("N=$(( 1 + `echo 2` ))\ncargo test"), "cargo");
        assert_eq!(program("(( x=1 << 2 ))\ncargo test"), "cargo");
        assert_eq!(
            blank_heredoc_bodies("(( a << 2 ))\ncargo test"),
            "(( a << 2 ))\ncargo test"
        );
    }

    #[test]
    fn test_heredoc_isolates_quotes_and_supports_nested_substitutions() {
        assert_eq!(
            program("cd \"$(grep -l \"it's\" f)\"\ncat <<'EOF'\nmake\nEOF"),
            "cat"
        );
        assert_eq!(
            program("cd \"$(grep -l \"it's\" f)\"\n<<'EOF'\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program(
                "cd \"$( (echo \")\") && grep -l \"it's\" f)\"\n<<'EOF'\nmake\nEOF\ncargo test"
            ),
            "cargo"
        );
        assert_eq!(
            program("cd `grep -l \"it's\" f`\n<<'EOF'\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd \"`grep -l \\\"it's\\\" f`\"\n<<'EOF'\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd \"`grep -l \"it's\" f`\"\n<<'EOF'\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd `echo '`\n<<'EOF'\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("diff <(grep \"it's\" a) b\n<<'EOF'\nmake\nEOF\ncargo test"),
            "diff"
        );
        assert_eq!(
            program("X=$(cat <<'EOF'\nmake)\nEOF\n)\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("X=\"$(cat <<'EOF'\nmake\nEOF\n)\"\ncargo test"),
            "cargo"
        );
    }

    #[test]
    fn test_heredoc_backtick_single_quote_escapes_and_comments() {
        for command in [
            "X=`echo '\\`'`\n<<'EOF'\nmake\nEOF\ncargo test",
            "X=\"`echo '\\`'`\"\n<<'EOF'\nmake\nEOF\ncargo test",
            "X=\"`echo '\\\"\\`'`\"\n<<'EOF'\nmake\nEOF\ncargo test",
            "X=`echo '\\\"'`\n<<'EOF'\nmake\nEOF\ncargo test",
            "X=`echo '\\\\'`\n<<'EOF'\nmake\nEOF\ncargo test",
            "X=`echo '\\$'`\n<<'EOF'\nmake\nEOF\ncargo test",
            "X=`echo '\\\n\\`'`\n<<'EOF'\nmake\nEOF\ncargo test",
            "X=`echo '\\'`\n<<'EOF'\nmake\nEOF\ncargo test",
            "cd <<'EOF' `echo hi # `\nmake\nEOF\ncargo test",
            "cd <<'EOF' `echo hi # \\` still comment `\nmake\nEOF\ncargo test",
            "cd <<'EOF' `echo hi # \\\\`\nmake\nEOF\ncargo test",
            "cd <<'EOF' \"`echo hi # \\\" `\"\nmake\nEOF\ncargo test",
            "cd <<'EOF' `echo hi # comment\necho ok`\nmake\nEOF\ncargo test",
        ] {
            assert_eq!(program(command), "cargo", "{command}");
        }
        assert_eq!(
            blank_heredoc_bodies("X=`echo '\\`'`\n<<'EOF'\nmake\nEOF\ncargo test"),
            "X=`echo '\\`'`\n \ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("X=`echo '\\' && cat <<'EOF'\nmake\nEOF\n`\ncargo test"),
            "X=`echo '\\' && cat  \n`\ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("cat <<'EOF' `echo hi # `\nmake\nEOF\ncargo test"),
            "cat   `echo hi # `\ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("cat <<'EOF' `echo hi # unclosed"),
            "cat   `echo hi # unclosed"
        );
        assert_eq!(blank_heredoc_bodies("X=`echo 'a\\"), "X=`echo 'a\\");
    }

    #[test]
    fn test_heredoc_empty_quoted_delimiters_fd_prefixes_and_header_continuations() {
        assert_eq!(program("cd x && <<''\nmake\n\ncargo test"), "cargo");
        assert_eq!(program("cd x && <<\"\"\nmake\n\ncargo test"), "cargo");
        assert_eq!(program("echo ok <<'"), "echo");
        assert_eq!(
            program("cd x <<'EOF' && \\\ncargo test\nmake\nEOF"),
            "cargo"
        );
        assert_eq!(program("cat <<EOF && \\\ncargo test\nmake\nEOF"), "cat");
        assert_eq!(
            program("cd \"a \\\nb\" <<'EOF'\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(program("3<<EOF\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("cd x && 3<<EOF make\nbody\nEOF"), "make");
        assert_eq!(program("cat 3<<EOF make\nbody\nEOF"), "cat");
        assert_eq!(program("foo3<<EOF\nmake\nEOF\ncargo test"), "foo3");
    }

    #[test]
    fn test_heredoc_param_expansion_braces_and_nested_quotes() {
        assert_eq!(program("X=${v#<<EOF}\ncargo test"), "cargo");
        assert_eq!(program("X=\"${v#<<EOF}\"\ncargo test"), "cargo");
        assert_eq!(program("X=${v#'}<<EOF'}\ncargo test"), "cargo");
        assert_eq!(program("X=${v#$'}<<EOF'}\ncargo test"), "cargo");
        assert_eq!(program("X=${v:-\"a}\" << EOF}\ncargo test"), "cargo");
        assert_eq!(program("X=${v#\\}<<EOF}\ncargo test"), "cargo");
        assert_eq!(program("X=${a:-${b#<<EOF}}\ncargo test"), "cargo");
        assert_eq!(program("X=$(( 1 << 2 ))\ncargo test"), "cargo");
        assert_eq!(
            program("X=${v:-$(cat <<'EOF'\nmake\nEOF\n)}\ncargo test"),
            "cargo"
        );
        assert_eq!(blank_heredoc_bodies("X=${v#<<EOF"), "X=${v#<<EOF");
    }

    #[test]
    fn test_heredoc_waits_for_complete_header_line() {
        assert_eq!(program("<<EOF X=\"a\nb\" cargo test\nbody\nEOF"), "cargo");
        assert_eq!(program("<<EOF X='a\nb' cargo test\nbody\nEOF"), "cargo");
        assert_eq!(program("<<EOF X=$'a\nb' cargo test\nbody\nEOF"), "cargo");
        assert_eq!(program("<<EOF X=${v#\n} cargo test\nbody\nEOF"), "cargo");
        assert_eq!(
            blank_heredoc_bodies("<<EOF X=$'a\\'\\\nb' cargo test\nbody\nEOF"),
            "  X=$'a\\'\\\nb' cargo test\n"
        );
        assert_eq!(blank_heredoc_bodies("echo \"abc\\"), "echo \"abc\\");
        assert_eq!(
            blank_heredoc_bodies("<<EOF && echo \"abc\\"),
            "  && echo \"abc\\"
        );
        assert_eq!(blank_heredoc_bodies("echo $'abc\\"), "echo $'abc\\");
        assert_eq!(
            blank_heredoc_bodies("echo <<EOF\nmake\nEOF\necho \\"),
            "echo  \necho \\"
        );
    }

    #[test]
    fn test_heredoc_bash_delimiter_quote_removal() {
        assert_eq!(program("<<$'EOF'\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("<<$'E\\x4fF'\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("<<$'E\\u004fF'\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("<<$'E\\'OF'\nmake\nE'OF\ncargo test"), "cargo");
        assert_eq!(program("<<$''\nmake\n\ncargo test"), "cargo");
        assert_eq!(program("<<$\"EOF\"\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("<<\"E\\\"OF\"\nmake\nE\"OF\ncargo test"), "cargo");
        assert_eq!(program("<<\"E\\aOF\"\nmake\nE\\aOF\ncargo test"), "cargo");
        assert_eq!(program("<<\"EO\\\nF\"\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("echo ok <<$'"), "echo");
        assert_eq!(program("echo ok <<$'\\"), "echo");
        assert_eq!(program("echo ok <<\""), "echo");
        assert_eq!(program("echo ok <<$\""), "echo");
    }

    #[test]
    fn test_heredoc_line_continuations_in_operator_fd_and_delimiter() {
        assert_eq!(program("<<EO\\\nF\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(program("2\\\n<<EOF\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(
            blank_heredoc_bodies("2\\\\\n<<EOF\nmake\nEOF\ncargo test"),
            "2\\\\\n \ncargo test"
        );
        assert_eq!(program("echo a\\\\\n3<<EOF\nmake\nEOF\ncargo test"), "echo");
        assert_eq!(program("2 \\\n<<EOF\nmake\nEOF\ncargo test"), "2");
        assert_eq!(program("2foo\\\n<<EOF\nmake\nEOF\ncargo test"), "2foo");
        assert_eq!(
            program("<<- \\\n\t EOF\n\tmake\n\tEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(program("cat 2\\\n<<EOF\nmake\nEOF"), "cat");
    }

    #[test]
    fn test_heredoc_hash_after_closed_substitution_stays_literal() {
        assert_eq!(
            program("cd x$(pwd)#suffix <<EOF\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd $(pwd)#suffix <<EOF\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd x`pwd`#suffix <<EOF\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd x${v}#suffix <<EOF\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd x$((1+1))#suffix <<EOF\nmake\nEOF\ncargo test"),
            "cargo"
        );
    }

    #[test]
    fn test_substitution_marker_does_not_collide_with_literal_ellipsis() {
        assert_eq!(program("…tool arg"), "…tool");
        assert_eq!(program("cd $(pwd) && …tool arg"), "…tool");
        assert_eq!(program("$(echo car)go …tool"), "(substitution)");
        assert_eq!(program("${TOOL:-cargo} test"), "(substitution)");
    }

    #[test]
    fn test_blank_substitutions_covers_param_brace_edges() {
        for (command, blanked) in [
            ("X=${v#'}'} cargo test", "X=… cargo test"),
            ("X=${v#$'\\'a}'} cargo test", "X=… cargo test"),
            ("X=${v#\"\\}\"} cargo test", "X=… cargo test"),
            ("X=${v#\"${w#}}\"} cargo test", "X=… cargo test"),
            ("X=${v#\"$(echo })\"} cargo test", "X=… cargo test"),
            ("X=${v#\"a}\"} cargo test", "X=… cargo test"),
            ("X=${v#\\}} cargo test", "X=… cargo test"),
            ("X=${a:-${b#x}} cargo test", "X=… cargo test"),
            ("X=${v:-$(echo })} cargo test", "X=… cargo test"),
            ("X=${v#unclosed", "X=…"),
            ("X=${v:-$(echo $'a\\'')} && cargo test", "X=… && cargo test"),
            ("X=${v:-$(echo $'a\\')')} cargo test", "X=… cargo test"),
            (
                "X=${v:-$(echo \"${w#'\"'}\")} && cargo test",
                "X=… && cargo test",
            ),
            ("X=$(echo $'a\\'') && cargo test", "X=… && cargo test"),
            ("X=$(echo \"${v#'\"'}\") && cargo test", "X=… && cargo test"),
            ("X=$(echo ${v#'\"'}) && cargo test", "X=… && cargo test"),
            ("X=$(echo \"a\\\"\") && cargo test", "X=… && cargo test"),
            (
                "X=$(echo \"$(echo \")\")\") && cargo test",
                "X=… && cargo test",
            ),
            ("X=$(echo 'unclosed", "X=…"),
            ("X=$(echo \"unclosed", "X=…"),
        ] {
            assert_eq!(blank_substitutions(command), blanked, "{command}");
        }
        for command in [
            "X=${v:-$(echo $'a\\'')} && cargo test",
            "X=${v:-$(echo $'a\\')')} cargo test",
            "X=${v:-$(echo \"${w#'\"'}\")} && cargo test",
            "X=$(echo $'a\\'') && cargo test",
            "X=$(echo \"${v#'\"'}\") && cargo test",
        ] {
            assert_eq!(program(command), "cargo", "{command}");
        }
    }

    #[test]
    fn test_heredoc_nested_command_substitution_and_outer_queued() {
        assert_eq!(
            program(
                "cd <<OUTER $(cat <<INNER\ninner body\nINNER\n)\nouter body\nOUTER\ncargo test"
            ),
            "cargo"
        );
        assert_eq!(
            program("cd <<OUTER $(\ncat <<INNER\ninner\nINNER\n)\nouter\nOUTER\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd $(cat <<INNER\ninner\nINNER\n) <<OUTER\nouter\nOUTER\ncargo test"),
            "cargo"
        );
        assert_eq!(
            program(
                "cd <<FIRST <<SECOND $(cat <<INNER\ninner\nINNER\n)\nfirst\nFIRST\nsecond\nSECOND\ncargo test"
            ),
            "cargo"
        );
    }

    #[test]
    fn test_heredoc_fd_stops_at_comment_and_delimiter_boundaries() {
        assert_eq!(program("\\\n2<<EOF\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(
            program("# comment\\\n2<<EOF\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(program("#\\\n2<<EOF\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(
            program("cd <<'EOF\\'\nhello\nEOF\\\n2<<BAR\nmake\nBAR\ncargo test"),
            "cargo"
        );
        assert_eq!(
            blank_heredoc_bodies("cat <<'EOF\\'\nhello\nEOF\\\n2<<BAR\nmake\nBAR\n"),
            "cat  \n \n"
        );
        assert_eq!(program("foo\\\n2<<EOF\nmake\nEOF\ncargo test"), "foo2");
        assert_eq!(program("cd x <\\\n<EOF\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(
            program("cd x <\\\n<-EOF\n\tmake\n\tEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(step_back_continuations(b"a\\\\\n", 4, 0), 4);
    }

    #[test]
    fn test_heredoc_continuations_inside_sigils_and_prefixes() {
        assert_eq!(program("<<$\\\n'E\\x4fF'\nmake\nEOF\ncargo test"), "cargo");
        assert_eq!(
            program("<<$\\\n\"E\\\"OF\"\nmake\nE\"OF\ncargo test"),
            "cargo"
        );
        assert_eq!(program("<<$\\\nEOF\nmake\n$EOF\ncargo test"), "cargo");
        assert_eq!(program("X=$\\\n{v#<<EOF}\ncargo test"), "cargo");
        assert_eq!(program("X=\"$\\\n{v#<<EOF}\"\ncargo test"), "cargo");
        assert_eq!(program("X=${v#$\\\n'}<<EOF'}\ncargo test"), "cargo");
        assert_eq!(program("X=${v#$\\\n\"a}<<EOF\"}\ncargo test"), "cargo");
        assert_eq!(
            program("X=${v#$\\\n(cat <<EOF\nmake\nEOF\n)}\ncargo test"),
            "cargo"
        );
        assert_eq!(program("X=$\\\n(( 1 << 2 ))\ncargo test"), "cargo");
        assert_eq!(program("X=$\\\n(\\\n( 1 << 2 ))\ncargo test"), "cargo");
        assert_eq!(program("X=$(\\\n( 1 << 2 ))\ncargo test"), "cargo");
        assert_eq!(program("X=\"$\\\n(\\\n( 1 << 2 ))\"\ncargo test"), "cargo");
        assert_eq!(program("(\\\n( x=1 << 2 ))\ncargo test"), "cargo");
        assert_eq!(
            blank_heredoc_bodies("(\\\n( a << 2 ))\ncargo test"),
            "(\\\n( a << 2 ))\ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("( (cat <<EOF\nmake\nEOF\n) )\ncargo test"),
            "( (cat  \n) )\ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("(\\\n (cat <<EOF\nmake\nEOF\n) )\ncargo test"),
            "(\\\n (cat  \n) )\ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("( (( 1 << 2 )) )\ncargo test"),
            "( (( 1 << 2 )) )\ncargo test"
        );
        assert_eq!(program("( (( x=1 << 2 )) )\ncargo test"), "cargo");
        assert_eq!(
            blank_heredoc_bodies("X=$\\\n'a\\'<<EOF'\ncargo test"),
            "X=$\\\n'a\\'<<EOF'\ncargo test"
        );
        assert_eq!(
            program("X=$\\\n'a\\\\' <<EOF\nmake\nEOF\ncargo test"),
            "cargo"
        );
        assert_eq!(program("X=$\\\n\"a\\\"<<EOF\"\ncargo test"), "cargo");
        assert_eq!(
            program("cd <<OUTER $\\\n(cat <<INNER\ninner\nINNER\n)\nouter\nOUTER\ncargo test"),
            "cargo"
        );
        assert_eq!(
            blank_heredoc_bodies("diff <\\\n(cat <<EOF\nmake\nEOF\n) b\ncargo test"),
            "diff <\\\n(cat  \n) b\ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("tee >\\\n(cat <<EOF\nmake\nEOF\n)\ncargo test"),
            "tee >\\\n(cat  \n)\ncargo test"
        );
        assert_eq!(
            blank_heredoc_bodies("<<EOF\nmake\nEOF\necho $\\\n"),
            " \necho $\\\n"
        );
        assert_eq!(
            blank_heredoc_bodies("<<EOF\nmake\nEOF\necho <"),
            " \necho <"
        );
        assert_eq!(
            blank_heredoc_bodies("<<EOF\nmake\nEOF\necho ("),
            " \necho ("
        );
    }

    #[test]
    fn test_unused_substitution_marker_and_collapsed_collision() {
        assert_eq!(program("…\\\n_ $(pwd)"), "…_");
        assert_eq!(unused_substitution_marker("…", "…", Some("…_")), "…__");
        assert_eq!(unused_substitution_marker("ok", "ok", Some("…")), "…_");
        assert_eq!(unused_substitution_marker("…\\\n_", "…_", None), "…__");
        assert_eq!(
            program("cd \"$(grep -l \"it's\" f)\" && X=$\\\n(pwd) cargo test"),
            "cargo"
        );
        assert_eq!(
            program("cd \"$(grep -l \"it's\" f)\" && $\\\n(which cargo) test"),
            "(substitution)"
        );
        assert_eq!(
            program("cd \"$(grep -l \"it's\" f)\" && …\\\n_ $(pwd)"),
            "…_"
        );
        assert_eq!(
            program(
                "cd \"$(grep -l \"it's\" f)\" && X=$\\\n(echo \"$(grep -l \"isn't\" g)\") && Y=$\\\n(pwd) cargo test"
            ),
            "cargo"
        );
    }

    #[test]
    fn test_backticks_inside_substitutions_and_braces() {
        for (command, blanked) in [
            ("X=$(echo `echo \\\\'a`) && cargo test", "X=… && cargo test"),
            ("X=$(echo `echo \\'a`) && cargo test", "X=… && cargo test"),
            ("X=$(echo `echo 'a`) && cargo test", "X=… && cargo test"),
            (
                "X=$(echo `echo \\\\\"a`) && cargo test",
                "X=… && cargo test",
            ),
            ("X=$(echo `echo \\\"a`) && cargo test", "X=… && cargo test"),
            ("X=$(echo `echo \"a`) && cargo test", "X=… && cargo test"),
            (
                "cd $(echo `echo \\\\)` && echo ok) && cargo test",
                "cd … && cargo test",
            ),
            (
                "cd $(echo `echo \\)` && echo ok) && cargo test",
                "cd … && cargo test",
            ),
            (
                "cd $(echo `echo )` && echo ok) && cargo test",
                "cd … && cargo test",
            ),
            (
                "diff <(echo `echo \\\\)`) <(echo `echo \\\\'a`) && cargo test",
                "diff … … && cargo test",
            ),
            (
                "tee >(echo `echo \\\\\"a`) && cargo test",
                "tee … && cargo test",
            ),
            (
                "X=$(echo \"`echo \\\"`\") && cargo test",
                "X=… && cargo test",
            ),
            ("X=${v:-`echo '}'`} && cargo test", "X=… && cargo test"),
            (
                "X=$(echo `echo \\`a\\``) && cargo test",
                "X=… && cargo test",
            ),
            ("X=$(echo `unclosed", "X=…"),
        ] {
            assert_eq!(blank_substitutions(command), blanked, "{command}");
        }
        for command in [
            "X=$(echo `echo \\\\'a`) && cargo test",
            "X=$(echo `echo \\\\\"a`) && cargo test",
            "cd $(echo `echo \\\\)` && echo ok) && cargo test",
            "cd <(echo `echo \\\\'a`) && cargo test",
            "cd >(echo `echo \\\\)` && echo ok) && cargo test",
            "X=$(echo \"`echo \\\"`\") && cargo test",
            "X=${v:-`echo '}'`} && cargo test",
            "X=$(echo `echo \\`a\\``) && cargo test",
        ] {
            assert_eq!(program(command), "cargo", "{command}");
        }
    }

    #[test]
    fn test_continuations_inside_nested_dollar_sigils() {
        for command in [
            "cd \"$(grep -l \"it's\" f)\" && X=$(echo $\\\n'a\\')') && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=$(echo $\\\n{v:-a)b}) && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=$(echo \"$\\\n{v:-a\\\"b}\") && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=\"$\\\n(echo \\\"a\\\")\" && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=${v:-$\\\n'a}\\''} && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=${v:-$\\\n{w:-a}b}} && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=${v:-$\\\n(echo '}')} && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=$(echo $\\\n\"a)b\") && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=$(echo $x && echo \"$'\") && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=$\\\n\"$(pwd)\" cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=$\\\n{v:-$'a\\'}'} && cargo test",
            "cd \"$(grep -l \"it's\" f)\" && X=$x cargo test",
        ] {
            assert_eq!(program(command), "cargo", "{command}");
        }
        assert_eq!(
            blank_substitutions("X=$\\\n'a\\'b' && $(which cargo) test"),
            "X=$\\\n'a\\'b' && … test"
        );
        assert_eq!(
            blank_substitutions("X=$\\\n\"$(pwd)\" cargo test"),
            "X=$\\\n\"…\" cargo test"
        );
        assert_eq!(
            program("cd \"$(grep -l \"it's\" f)\" && diff <\\\n(echo \"it's\") b && cargo test"),
            "diff"
        );
    }

    #[test]
    fn test_bash_program_skips_only_comment_lines() {
        // A program whose name starts with `#` is not a comment.
        assert_eq!(program("./#tool && cargo build"), "#tool");
    }

    #[test]
    fn test_bash_program_names_a_wrapped_rewrite_after_its_wrapper() {
        // The shell runs `timeout 60 rtk cargo test`, so RTK records `rtk cargo test`.
        assert_eq!(program("timeout 60 cargo test"), "cargo");
        // The hook leaves a wrapper whose prefix holds the word `rtk` as typed.
        assert_eq!(program("time -o rtk cargo test"), "time");
    }

    #[test]
    fn test_tally_breakdown_counts_array_form_bash_output_under_its_program() {
        let log = log_file(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"a1","name":"Bash","input":{"command":"git log"}},{"type":"tool_use","id":"a2","name":"Bash","input":{}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"a1","content":[{"type":"text","text":"abcdef"},{"type":"text","text":"gh"}]},{"type":"tool_result","tool_use_id":"a2","content":"xyz"}]}}"#,
        ]);

        let breakdown = tally_breakdown(&[log.path().to_path_buf()]);

        assert_eq!(
            breakdown.by_tool["Bash"],
            ToolTally {
                calls: 2,
                bytes: 11
            }
        );
        assert_eq!(
            breakdown.by_program["git"],
            ToolTally { calls: 1, bytes: 8 }
        );
        // A Bash call with no command still counts, so the program rows add up
        // to the Bash row.
        assert_eq!(
            breakdown.by_program["(none)"],
            ToolTally { calls: 1, bytes: 3 }
        );
    }

    #[test]
    fn test_breakdown_report_clips_a_long_tool_name() {
        let mut breakdown = Breakdown::default();
        let long = "mcp__ab9d2063-58ca-4fd3-9557-66bcd7046ad8__apply_sensitive_message_label";
        breakdown.by_tool.insert(
            long.into(),
            ToolTally {
                calls: 1,
                bytes: 400,
            },
        );
        breakdown.by_tool.insert(
            "Bash".into(),
            ToolTally {
                calls: 1,
                bytes: 400,
            },
        );
        let report = breakdown_report(&breakdown, None, 1);
        let rows: Vec<&str> = report.lines().skip(2).take(2).collect();
        assert_eq!(rows[0].len(), rows[1].len(), "{report}");
        assert!(
            rows.iter()
                .any(|r| r.starts_with("  mcp__ab9d2063-58ca-4fd3-955 "))
        );
    }

    #[test]
    fn test_tally_breakdown_sums_tools_and_programs_across_logs() {
        let first = log_file(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cd x && cargo test"}},{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"a"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"12345678"},{"type":"tool_result","tool_use_id":"t2","content":"abcd"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","conte"#,
        ]);
        let second = log_file(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"u1","name":"Bash","input":{"command":"rtk cargo build"}},{"type":"tool_use","id":"u2","name":"Bash","input":{"command":"git log"}},{"type":"tool_use","id":"u3","name":"Bash","input":{"command":"make"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"u1","content":"1234"},{"type":"tool_result","tool_use_id":"u2","content":"12"}]}}"#,
        ]);
        let missing = first.path().with_extension("missing");

        let breakdown = tally_breakdown(&[
            first.path().to_path_buf(),
            second.path().to_path_buf(),
            missing,
        ]);

        assert_eq!(breakdown.logs_read, 2);
        assert_eq!(breakdown.unparsed_lines, 1);
        assert_eq!(
            breakdown.by_tool["Bash"],
            ToolTally {
                calls: 3,
                bytes: 14
            }
        );
        assert_eq!(breakdown.by_tool["Read"], ToolTally { calls: 1, bytes: 4 });
        assert_eq!(
            breakdown.by_program["cargo"],
            ToolTally {
                calls: 2,
                bytes: 12
            }
        );
        assert_eq!(
            breakdown.by_program["git"],
            ToolTally { calls: 1, bytes: 2 }
        );
        // A call with no logged result adds nothing.
        assert!(!breakdown.by_program.contains_key("make"));
    }

    fn sample_breakdown() -> Breakdown {
        let mut breakdown = Breakdown {
            logs_read: 2,
            ..Breakdown::default()
        };
        breakdown.by_tool.insert(
            "Bash".into(),
            ToolTally {
                calls: 3,
                bytes: 3000,
            },
        );
        breakdown.by_tool.insert(
            "Read".into(),
            ToolTally {
                calls: 1,
                bytes: 1000,
            },
        );
        breakdown.by_program.insert(
            "cargo".into(),
            ToolTally {
                calls: 2,
                bytes: 2000,
            },
        );
        breakdown.by_program.insert(
            "git".into(),
            ToolTally {
                calls: 1,
                bytes: 1000,
            },
        );
        breakdown
    }

    #[test]
    fn test_breakdown_report_ranks_tools_and_programs_with_savings() {
        let saved = HashMap::from([("cargo".to_string(), 5000), ("make".to_string(), 9)]);
        let report = breakdown_report(&sample_breakdown(), Some(&saved), 3);
        let lines: Vec<&str> = report.lines().collect();

        assert_eq!(
            lines[0],
            "Tool output by tool, last 30 days (2 of 3 sessions):"
        );
        assert!(lines[2].starts_with("  Bash ") && lines[2].ends_with("750    75%"));
        assert!(lines[3].starts_with("  Read ") && lines[3].ends_with("250    25%"));
        assert_eq!(lines[4], "Bash output by program:");
        assert!(lines[6].starts_with("  cargo ") && lines[6].ends_with("500     5.0K"));
        assert!(lines[7].starts_with("  git ") && lines[7].ends_with("250        0"));
        assert!(report.contains("bytes / 4"));
        assert!(report.contains("RTK's own record of what it cut"));
        assert!(!report.contains("could not be read"));
    }

    #[test]
    fn test_breakdown_report_without_tracking_database() {
        let report = breakdown_report(&sample_breakdown(), None, 2);
        assert!(
            report
                .lines()
                .any(|l| l.starts_with("  cargo ") && l.ends_with(" -"))
        );
        assert!(report.contains("Saved is blank: RTK's tracking database could not be read."));
    }

    #[test]
    fn test_breakdown_report_counts_hidden_tools_and_unread_lines() {
        let mut breakdown = Breakdown {
            unparsed_lines: 4,
            ..Breakdown::default()
        };
        for n in 0..12 {
            breakdown.by_tool.insert(
                format!("mcp__t{n:02}"),
                ToolTally {
                    calls: 1,
                    bytes: 100 + n,
                },
            );
        }
        let report = breakdown_report(&breakdown, None, 1);
        assert!(report.contains("\n  (2 more tools)"));
        assert!(!report.contains("Bash output by program"));
        assert!(report.contains("could not be read, so are not counted: 4"));
        // Ties and order: largest first, so the two smallest are the hidden ones.
        assert!(report.contains("mcp__t11") && !report.contains("mcp__t00 "));
    }

    #[test]
    fn test_breakdown_report_without_output_still_says_what_it_missed() {
        let breakdown = Breakdown {
            logs_read: 1,
            unparsed_lines: 2,
            ..Breakdown::default()
        };
        assert_eq!(
            breakdown_report(&breakdown, None, 1),
            "No tool output logged in the last 30 days (1 of 1 sessions read).\n  \
             Log lines that could not be read, so are not counted: 2"
        );
    }

    #[test]
    fn test_breakdown_report_counts_hidden_programs() {
        let mut breakdown = sample_breakdown();
        for n in 0..11 {
            breakdown
                .by_program
                .insert(format!("p{n:02}"), ToolTally { calls: 1, bytes: 1 });
        }
        let report = breakdown_report(&breakdown, None, 2);
        assert!(report.contains("\n  (3 more programs)"), "{report}");
        assert!(!report.contains("more tools"), "{report}");
    }

    #[test]
    fn test_breakdown_report_without_output() {
        let report = breakdown_report(&Breakdown::default(), None, 5);
        assert_eq!(
            report,
            "No tool output logged in the last 30 days (0 of 5 sessions read)."
        );
    }
}

#[cfg(test)]
#[path = "session_cmd_coverage_gen.rs"]
mod coverage_gen_src_analytics_session_cmd;
