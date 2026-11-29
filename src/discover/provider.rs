//! Reads Claude Code session logs from disk and streams their command history.

use crate::hooks::init::resolve_claude_dir;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

/// A command extracted from a session file.
#[derive(Debug)]
pub struct ExtractedCommand {
    pub command: String,
    pub output_len: Option<usize>,
    #[allow(dead_code)]
    pub session_id: String,
    /// The Claude Code `tool_use_id` for this Bash call — the same id the
    /// PreToolUse hook receives, letting hook-decision logs join back to this
    /// exact transcript entry.
    pub tool_use_id: String,
    /// Actual output content (first ~1000 chars for error detection)
    pub output_content: Option<String>,
    /// Whether the tool_result indicated an error
    pub is_error: bool,
    /// Chronological sequence index within the session
    #[allow(dead_code)]
    pub sequence_index: usize,
}

/// Text bytes of tool output in a session log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ToolOutputBytes {
    /// Results of Bash calls.
    pub bash: usize,
    /// Results of every tool, Bash included.
    pub all: usize,
    /// Lines that mention a tool call or result but do not parse, so count for nothing.
    pub unparsed_lines: usize,
}

/// Tokens the API billed for a session's assistant messages, by kind.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub struct TokenUsage {
    /// Input read fresh, outside the prompt cache.
    pub input: usize,
    /// Input written to the prompt cache.
    pub cache_write: usize,
    /// Input read from the prompt cache.
    pub cache_read: usize,
    /// Tokens the model wrote.
    pub output: usize,
}

impl TokenUsage {
    pub fn total(&self) -> usize {
        self.input
            .saturating_add(self.cache_write)
            .saturating_add(self.cache_read)
            .saturating_add(self.output)
    }

    pub fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.output = self.output.saturating_add(other.output);
    }
}

/// Trait for session providers (Claude Code, OpenCode, etc.).
///
/// Note: Cursor Agent transcripts use a text-only format without structured
/// tool_use/tool_result blocks, so command extraction is not possible.
/// Use `rtk gain` to track savings for Cursor sessions instead.
pub trait SessionProvider {
    fn discover_sessions(
        &self,
        project_filter: Option<&str>,
        since_days: Option<u64>,
    ) -> Result<Vec<PathBuf>>;
    fn extract_commands(&self, path: &Path) -> Result<Vec<ExtractedCommand>>;
    fn tool_output_bytes(&self, path: &Path) -> Result<ToolOutputBytes>;
}

pub struct ClaudeProvider;

impl ClaudeProvider {
    /// API usage of the assistant messages in a session log. Claude Code
    /// writes one line per content block of a message, each carrying the
    /// message's usage, so a message counts once by `message.id`, at its
    /// largest figures in case an earlier line was written mid-stream. A line
    /// with no id counts alone. A resumed or forked session copies messages
    /// into a new log, so the ids are shared across `paths`. Returns the total
    /// and how many of the logs could be read.
    pub fn token_usage(&self, paths: &[PathBuf]) -> (TokenUsage, usize) {
        let mut by_id: HashMap<String, TokenUsage> = HashMap::new();
        let mut total = TokenUsage::default();
        let logs_read = paths
            .iter()
            .filter(|path| Self::fold_token_usage(path, &mut by_id, &mut total).is_ok())
            .count();
        for usage in by_id.into_values() {
            total.add(usage);
        }
        (total, logs_read)
    }

    fn fold_token_usage(
        path: &Path,
        by_id: &mut HashMap<String, TokenUsage>,
        total: &mut TokenUsage,
    ) -> Result<()> {
        let file =
            fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
        for line in BufReader::new(file).split(b'\n') {
            // A failed read would fail again, so stop there and keep what was counted.
            let Ok(line) = line else { break };
            let Ok(line) = String::from_utf8(line) else {
                continue;
            };
            if !line.contains("\"usage\"") {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            // Subagent turns kept inline in older logs are not the session's own.
            if entry.get("type").and_then(|t| t.as_str()) != Some("assistant")
                || entry.get("isSidechain") == Some(&serde_json::Value::Bool(true))
            {
                continue;
            }
            let Some(usage) = entry.pointer("/message/usage") else {
                continue;
            };
            let count = |key: &str| {
                usage
                    .get(key)
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0)
            };
            let usage = TokenUsage {
                input: count("input_tokens"),
                cache_write: count("cache_creation_input_tokens"),
                cache_read: count("cache_read_input_tokens"),
                output: count("output_tokens"),
            };
            match entry.pointer("/message/id").and_then(|i| i.as_str()) {
                Some(id) => {
                    let seen = by_id.entry(id.to_string()).or_default();
                    *seen = TokenUsage {
                        input: seen.input.max(usage.input),
                        cache_write: seen.cache_write.max(usage.cache_write),
                        cache_read: seen.cache_read.max(usage.cache_read),
                        output: seen.output.max(usage.output),
                    };
                }
                None => total.add(usage),
            }
        }
        Ok(())
    }
}

/// Text bytes of a `tool_result` block. `content` is a string for most tools and
/// an array of blocks for others, such as MCP servers and subagents; a block with
/// no text, such as an image, counts for nothing.
fn tool_result_text_len(block: &serde_json::Value) -> usize {
    match block.get("content") {
        Some(serde_json::Value::String(text)) => text.len(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text")?.as_str())
            .map(str::len)
            .sum(),
        _ => 0,
    }
}

/// Substring match of a project filter against a project directory name.
///
/// On Windows the match is case-insensitive: NTFS paths are case-insensitive
/// and Claude Code encodes the project folder from whatever cwd casing it was
/// launched with, so the same project can produce sibling folders like
/// `E--proj` and `e--proj`, while `std::env::current_dir()` reports whatever
/// casing the launching shell set (an uppercase drive letter under PowerShell).
/// Either side can differ from the other, so both are lowered; a case-sensitive
/// match finds zero sessions.
fn dir_matches_filter(dir_name: &str, filter: &str) -> bool {
    dir_matches_filter_impl(dir_name, filter, cfg!(windows))
}

fn dir_matches_filter_impl(dir_name: &str, filter: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        dir_name
            .to_ascii_lowercase()
            .contains(&filter.to_ascii_lowercase())
    } else {
        dir_name.contains(filter)
    }
}

impl ClaudeProvider {
    /// Get the base directory for Claude Code projects.
    fn projects_dir() -> Result<PathBuf> {
        let claude_dir = resolve_claude_dir().context("could not determine claude directory")?;
        Ok(claude_dir.join("projects"))
    }

    fn discover_sessions_in_projects_dir(
        projects_dir: &Path,
        project_filter: Option<&str>,
        since_days: Option<u64>,
    ) -> Result<Vec<PathBuf>> {
        if !projects_dir
            .try_exists()
            .with_context(|| format!("failed to access {}", projects_dir.display()))?
        {
            return Ok(Vec::new());
        }

        // `days * 86400` can overflow u64 for a large user-supplied `--since` (same
        // overflow class `core::utils::days_ago_cutoff` fixes for the hook_decisions
        // query) — use checked_mul and fall back to the epoch, which for "days ago"
        // naturally means "no lower bound", instead of panicking. Kept as its own
        // SystemTime-based implementation rather than reusing days_ago_cutoff
        // directly: this filters on file mtimes (SystemTime), not jiff
        // Timestamps, and days_ago_cutoff's Timestamp::MIN fallback wouldn't convert to
        // a valid SystemTime anyway. If this overflow-clamping logic needs a fix,
        // check whether the same fix applies to days_ago_cutoff too.
        let cutoff = since_days.map(|days| {
            days.checked_mul(86400)
                .and_then(|secs| SystemTime::now().checked_sub(Duration::from_secs(secs)))
                .unwrap_or(SystemTime::UNIX_EPOCH)
        });

        let mut sessions = Vec::new();

        // List project directories
        let entries = fs::read_dir(projects_dir)
            .with_context(|| format!("failed to read {}", projects_dir.display()))?;

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            // Apply project filter: substring match on directory name
            if let Some(filter) = project_filter {
                let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !dir_matches_filter(dir_name, filter) {
                    continue;
                }
            }

            // Walk the project directory recursively (catches subagents/)
            for walk_entry in WalkDir::new(&path)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                let file_path = walk_entry.path();
                if file_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }

                // Apply mtime filter
                if let Some(cutoff_time) = cutoff
                    && let Ok(meta) = fs::metadata(file_path)
                    && let Ok(mtime) = meta.modified()
                    && mtime < cutoff_time
                {
                    continue;
                }

                sessions.push(file_path.to_path_buf());
            }
        }

        Ok(sessions)
    }

    /// Encode a filesystem path to Claude Code's directory name format.
    ///
    /// Claude Code replaces `/`, `.`, `_`, `\`, `:`, ` `, `[`, `]`, and any
    /// non-ASCII character with `-` when computing the project directory slug
    /// under `~/.claude/projects/`.
    ///
    /// `/Users/foo/bar`          → `-Users-foo-bar`
    /// `/Users/first.last/bar`   → `-Users-first-last-bar`
    /// `/home/chris/2_project`   → `-home-chris-2-project`
    /// `C:\Users\foo\bar`        → `C--Users-foo-bar`
    pub fn encode_project_path(path: &str) -> String {
        // The drive-letter `:` matters on Windows: every cwd carries one, and if
        // it isn't sanitized the slug (`C:-...`) never matches Claude's real
        // folder (`C--...`), so `rtk discover` finds zero sessions (#2919).
        const SANITIZED_CHARS: &[char] = &['/', '.', '_', '\\', ' ', '[', ']', ':'];

        path.chars()
            .map(|c| {
                if !c.is_ascii() || SANITIZED_CHARS.contains(&c) {
                    '-'
                } else {
                    c
                }
            })
            .collect()
    }
}

impl SessionProvider for ClaudeProvider {
    fn discover_sessions(
        &self,
        project_filter: Option<&str>,
        since_days: Option<u64>,
    ) -> Result<Vec<PathBuf>> {
        let projects_dir = Self::projects_dir()?;
        Self::discover_sessions_in_projects_dir(&projects_dir, project_filter, since_days)
    }

    fn extract_commands(&self, path: &Path) -> Result<Vec<ExtractedCommand>> {
        let file =
            fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
        let reader = BufReader::new(file);

        let session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();

        // First pass: collect all tool_use Bash commands with their IDs and sequence
        // Second pass (same loop): collect tool_result output lengths, content, and error status
        let mut pending_tool_uses: Vec<(String, String, usize)> = Vec::new(); // (tool_use_id, command, sequence)
        let mut tool_results: HashMap<String, (usize, String, bool)> = HashMap::new(); // (len, content, is_error)
        let mut commands = Vec::new();
        let mut sequence_counter = 0;

        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => continue,
            };

            // Pre-filter: skip lines that can't contain Bash tool_use or tool_result
            if !line.contains("\"Bash\"") && !line.contains("\"tool_result\"") {
                continue;
            }

            let entry: serde_json::Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let entry_type = entry.get("type").and_then(|t| t.as_str()).unwrap_or("");

            match entry_type {
                "assistant" => {
                    // Look for tool_use Bash blocks in message.content
                    if let Some(content) =
                        entry.pointer("/message/content").and_then(|c| c.as_array())
                    {
                        for block in content {
                            if block.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                                && block.get("name").and_then(|n| n.as_str()) == Some("Bash")
                                && let (Some(id), Some(cmd)) = (
                                    block.get("id").and_then(|i| i.as_str()),
                                    block.pointer("/input/command").and_then(|c| c.as_str()),
                                )
                            {
                                pending_tool_uses.push((
                                    id.to_string(),
                                    cmd.to_string(),
                                    sequence_counter,
                                ));
                                sequence_counter += 1;
                            }
                        }
                    }
                }
                "user" => {
                    // Look for tool_result blocks
                    if let Some(content) =
                        entry.pointer("/message/content").and_then(|c| c.as_array())
                    {
                        for block in content {
                            if block.get("type").and_then(|t| t.as_str()) == Some("tool_result")
                                && let Some(id) = block.get("tool_use_id").and_then(|i| i.as_str())
                            {
                                // Get content, length, and error status
                                let content =
                                    block.get("content").and_then(|c| c.as_str()).unwrap_or("");

                                let output_len = content.len();
                                let is_error = block
                                    .get("is_error")
                                    .and_then(|e| e.as_bool())
                                    .unwrap_or(false);

                                // Store first ~1000 chars of content for error detection
                                let content_preview: String = content.chars().take(1000).collect();

                                tool_results.insert(
                                    id.to_string(),
                                    (output_len, content_preview, is_error),
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Match tool_uses with their results
        for (tool_id, command, sequence_index) in pending_tool_uses {
            let (output_len, output_content, is_error) = tool_results
                .get(&tool_id)
                .map(|(len, content, err)| (Some(*len), Some(content.clone()), *err))
                .unwrap_or((None, None, false));

            commands.push(ExtractedCommand {
                command,
                output_len,
                session_id: session_id.clone(),
                tool_use_id: tool_id,
                output_content,
                is_error,
                sequence_index,
            });
        }

        Ok(commands)
    }

    fn tool_output_bytes(&self, path: &Path) -> Result<ToolOutputBytes> {
        let log = Self::tool_results(path)?;
        Ok(ToolOutputBytes {
            bash: log
                .bytes
                .iter()
                .filter(|(id, _)| log.names.get(*id).is_some_and(|name| name == "Bash"))
                .map(|(_, len)| len)
                .sum(),
            all: log.bytes.values().sum(),
            unparsed_lines: log.unparsed_lines,
        })
    }
}

/// Calls and text bytes of one tool's results in a session log.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub struct ToolTally {
    pub calls: usize,
    pub bytes: usize,
}

/// Tool calls and results read from a session log.
pub(crate) struct ToolResults {
    /// `tool_use_id` to tool name.
    pub(crate) names: HashMap<String, String>,
    /// `tool_use_id` to the command of a Bash call that logged one.
    pub(crate) bash_commands: HashMap<String, String>,
    /// `tool_use_id` to text bytes; a result repeated under one id counts once.
    pub(crate) bytes: HashMap<String, usize>,
    /// Lines that mention a call or result but could not be read.
    pub(crate) unparsed_lines: usize,
}

/// Name of the tally for results whose `tool_use` block is not in the log.
pub const UNNAMED_TOOL: &str = "(unnamed)";

impl ClaudeProvider {
    /// Tool calls and the text bytes of their results in a session log, Bash,
    /// MCP and subagent tools alike, with the count of lines that could not be
    /// read. A result whose call is not in the log has no name.
    pub(crate) fn tool_results(path: &Path) -> Result<ToolResults> {
        let file =
            fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;

        let mut names: HashMap<String, String> = HashMap::new();
        let mut bash_commands: HashMap<String, String> = HashMap::new();
        let mut results: HashMap<String, usize> = HashMap::new(); // tool_use_id to text bytes
        let mut unparsed_lines = 0;

        for line in BufReader::new(file).split(b'\n') {
            // A failed read would fail again, so stop there and keep what was counted.
            let Ok(line) = line else {
                unparsed_lines += 1;
                break;
            };
            let Ok(line) = String::from_utf8(line) else {
                unparsed_lines += 1;
                continue;
            };

            if !line.contains("\"tool_use\"") && !line.contains("\"tool_result\"") {
                continue;
            }

            let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
                unparsed_lines += 1;
                continue;
            };

            let Some(content) = entry.pointer("/message/content").and_then(|c| c.as_array()) else {
                continue;
            };

            for block in content {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("tool_use") => {
                        if let (Some(id), Some(name)) = (
                            block.get("id").and_then(|i| i.as_str()),
                            block.get("name").and_then(|n| n.as_str()),
                        ) {
                            names.insert(id.to_string(), name.to_string());
                            if name == "Bash"
                                && let Some(command) =
                                    block.pointer("/input/command").and_then(|c| c.as_str())
                            {
                                bash_commands.insert(id.to_string(), command.to_string());
                            }
                        }
                    }
                    Some("tool_result") => {
                        if let Some(id) = block.get("tool_use_id").and_then(|i| i.as_str()) {
                            results.insert(id.to_string(), tool_result_text_len(block));
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok(ToolResults {
            names,
            bash_commands,
            bytes: results,
            unparsed_lines,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_jsonl(lines: &[&str]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(f, "{}", line).unwrap();
        }
        f.flush().unwrap();
        f
    }

    #[test]
    fn test_extract_assistant_bash() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_abc","name":"Bash","input":{"command":"git status"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_abc","content":"On branch master\nnothing to commit"}]}}"#,
        ]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command, "git status");
        assert!(cmds[0].output_len.is_some());
        assert_eq!(
            cmds[0].output_len.unwrap(),
            "On branch master\nnothing to commit".len()
        );
    }

    #[test]
    fn test_extract_non_bash_ignored() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_abc","name":"Read","input":{"file_path":"/tmp/foo"}}]}}"#,
        ]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 0);
    }

    #[test]
    fn test_extract_non_message_ignored() {
        let jsonl =
            make_jsonl(&[r#"{"type":"file-history-snapshot","messageId":"abc","snapshot":{}}"#]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 0);
    }

    #[test]
    fn test_extract_multiple_tools() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"git status"}},{"type":"tool_use","id":"toolu_2","name":"Bash","input":{"command":"git diff"}}]}}"#,
        ]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].command, "git status");
        assert_eq!(cmds[1].command, "git diff");
    }

    #[test]
    fn test_extract_malformed_line() {
        let jsonl = make_jsonl(&[
            "this is not json at all",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_ok","name":"Bash","input":{"command":"ls"}}]}}"#,
        ]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command, "ls");
    }

    #[test]
    fn test_encode_project_path() {
        assert_eq!(
            ClaudeProvider::encode_project_path("/Users/foo/bar"),
            "-Users-foo-bar"
        );
    }

    #[test]
    fn test_encode_project_path_trailing_slash() {
        assert_eq!(
            ClaudeProvider::encode_project_path("/Users/foo/bar/"),
            "-Users-foo-bar-"
        );
    }

    #[test]
    fn test_encode_project_path_dot_in_username() {
        // Claude Code replaces both '/' and '.' with '-'.
        // A cwd like /Users/first.last must produce the same slug as
        // Claude's projects directory (-Users-first-last), otherwise
        // `rtk discover` finds zero sessions for that project.
        assert_eq!(
            ClaudeProvider::encode_project_path("/Users/first.last/my-project"),
            "-Users-first-last-my-project"
        );
    }

    #[test]
    fn test_encode_project_path_multiple_dots() {
        assert_eq!(
            ClaudeProvider::encode_project_path("/Users/a.b.c/proj"),
            "-Users-a-b-c-proj"
        );
    }

    #[test]
    fn test_encode_project_path_underscore() {
        // Claude Code also replaces '_' with '-' (https://github.com/anthropics/claude-code/issues/24067)
        assert_eq!(
            ClaudeProvider::encode_project_path("/home/chris/2_project-files/proj"),
            "-home-chris-2-project-files-proj"
        );
    }

    #[test]
    fn test_encode_project_path_non_ascii() {
        // Non-ASCII characters are each replaced with '-' (https://github.com/anthropics/claude-code/issues/40946)
        // '/home/user/' + '外' + '主' + '/app' -> '-home-user' + '-' + '-' + '-' + '-' + 'app'
        assert_eq!(
            ClaudeProvider::encode_project_path("/home/user/\u{5916}\u{4e3b}/app"),
            "-home-user----app"
        );
    }

    #[test]
    fn test_encode_project_path_windows() {
        // Windows backslashes AND the drive-letter colon are replaced with '-'.
        // A real `C:\Users\foo\bar` dir lands in ~/.claude/projects/C--Users-foo-bar,
        // so keeping the colon (C:-...) made `rtk discover` find zero sessions on
        // Windows (#2919).
        assert_eq!(
            ClaudeProvider::encode_project_path(r"C:\Users\foo\bar"),
            "C--Users-foo-bar"
        );
    }

    #[test]
    fn test_dir_matches_filter_case_sensitive() {
        assert!(dir_matches_filter_impl("-Users-foo-rtk", "rtk", false));
        assert!(!dir_matches_filter_impl("-Users-foo-RTK", "rtk", false));
    }

    #[test]
    fn test_dir_matches_filter_case_insensitive_windows() {
        // Uppercase cwd drive letter vs lowercase history folder
        assert!(dir_matches_filter_impl(
            "e--PROJECT-XXX-XXX-xxxx",
            "E--PROJECT-XXX-XXX-xxxx",
            true
        ));
        // And the reverse: lowercase cwd vs uppercase folder
        assert!(dir_matches_filter_impl(
            "E--PROJECT-app",
            "e--PROJECT-app",
            true
        ));
        assert!(!dir_matches_filter_impl("e--PROJECT-app", "e--OTHER", true));
    }

    #[test]
    fn test_match_project_filter() {
        let encoded = ClaudeProvider::encode_project_path("/Users/foo/Sites/rtk");
        assert!(encoded.contains("rtk"));
        assert!(encoded.contains("Sites"));
    }

    #[test]
    fn test_encode_path_with_spaces() {
        // Even if run on Unix, encoding should replace backslashes to match Claude's behavior
        assert_eq!(
            ClaudeProvider::encode_project_path(
                r"/home/user/projects/[QZX-7K42] - Análise Genérica de Exemplo"
            ),
            "-home-user-projects--QZX-7K42----An-lise-Gen-rica-de-Exemplo"
        );
    }

    #[test]
    fn test_discover_sessions_missing_projects_dir_returns_empty() {
        let temp_home = tempfile::tempdir().unwrap();
        let missing_projects_dir = temp_home
            .path()
            .join(crate::hooks::constants::CLAUDE_DIR)
            .join("projects");

        let sessions = ClaudeProvider::discover_sessions_in_projects_dir(
            &missing_projects_dir,
            None,
            Some(30),
        )
        .unwrap();

        assert!(sessions.is_empty());
    }

    #[test]
    fn test_discover_sessions_applies_project_filter() {
        let projects_dir = tempfile::tempdir().unwrap();
        let matching_project = projects_dir.path().join("-Users-test-rtk");
        let other_project = projects_dir.path().join("-Users-test-other");
        std::fs::create_dir_all(&matching_project).unwrap();
        std::fs::create_dir_all(&other_project).unwrap();
        std::fs::write(matching_project.join("matching.jsonl"), "").unwrap();
        std::fs::write(other_project.join("other.jsonl"), "").unwrap();

        let sessions = ClaudeProvider::discover_sessions_in_projects_dir(
            projects_dir.path(),
            Some("rtk"),
            None,
        )
        .unwrap();

        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].file_name().and_then(|name| name.to_str()),
            Some("matching.jsonl")
        );
    }

    #[test]
    fn test_discover_sessions_project_filter_case_follows_platform() {
        // The default filter comes from `current_dir()`, whose drive-letter casing
        // can differ from the folder Claude Code created (#2919): the walk matches
        // case-insensitively on Windows and exactly elsewhere. Drives the
        // `cfg!(windows)` wrapper, which the `_impl` tests cannot reach.
        let projects_dir = tempfile::tempdir().unwrap();
        for name in ["E--PROJECT-app", "-Users-test-other"] {
            let dir = projects_dir.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("session.jsonl"), "").unwrap();
        }

        let sessions = ClaudeProvider::discover_sessions_in_projects_dir(
            projects_dir.path(),
            Some("e--project-app"),
            None,
        )
        .unwrap();

        let expected = if cfg!(windows) { 1 } else { 0 };
        assert_eq!(sessions.len(), expected);
    }

    #[test]
    fn test_discover_sessions_existing_non_directory_returns_error() {
        let projects_file = tempfile::NamedTempFile::new().unwrap();

        let err =
            ClaudeProvider::discover_sessions_in_projects_dir(projects_file.path(), None, None)
                .unwrap_err();

        assert!(err.to_string().contains("failed to read"));
    }

    #[test]
    fn test_extract_output_content() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_abc","name":"Bash","input":{"command":"git commit --ammend"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_abc","content":"error: unexpected argument '--ammend'","is_error":true}]}}"#,
        ]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command, "git commit --ammend");
        assert!(cmds[0].is_error);
        assert!(cmds[0].output_content.is_some());
        assert_eq!(
            cmds[0].output_content.as_ref().unwrap(),
            "error: unexpected argument '--ammend'"
        );
    }

    #[test]
    fn test_extract_is_error_flag() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}},{"type":"tool_use","id":"toolu_2","name":"Bash","input":{"command":"invalid_cmd"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"file1.txt","is_error":false},{"type":"tool_result","tool_use_id":"toolu_2","content":"command not found","is_error":true}]}}"#,
        ]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 2);
        assert!(!cmds[0].is_error);
        assert!(cmds[1].is_error);
    }

    #[test]
    fn test_extract_sequence_ordering() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"first"}},{"type":"tool_use","id":"toolu_2","name":"Bash","input":{"command":"second"}},{"type":"tool_use","id":"toolu_3","name":"Bash","input":{"command":"third"}}]}}"#,
        ]);

        let provider = ClaudeProvider;
        let cmds = provider.extract_commands(jsonl.path()).unwrap();
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0].sequence_index, 0);
        assert_eq!(cmds[1].sequence_index, 1);
        assert_eq!(cmds[2].sequence_index, 2);
        assert_eq!(cmds[0].command, "first");
        assert_eq!(cmds[1].command, "second");
        assert_eq!(cmds[2].command, "third");
    }

    fn usage_line(id: Option<&str>, input: u64, write: u64, read: u64, output: u64) -> String {
        let id = id.map_or(String::new(), |id| format!(r#""id":"{id}","#));
        format!(
            r#"{{"type":"assistant","message":{{{id}"role":"assistant","content":[{{"type":"text","text":"x"}}],"usage":{{"input_tokens":{input},"cache_creation_input_tokens":{write},"cache_read_input_tokens":{read},"output_tokens":{output}}}}}}}"#
        )
    }

    /// Claude Code writes one line per content block of a message, each with
    /// the message's usage: a message counts once, at its largest figures. A
    /// line with no id counts alone; user lines and unreadable lines count
    /// for nothing.
    #[test]
    fn test_token_usage_counts_each_message_once() {
        let jsonl = make_jsonl(&[
            &usage_line(Some("msg_1"), 3, 100, 1000, 2),
            &usage_line(Some("msg_1"), 3, 100, 1000, 40),
            &usage_line(Some("msg_2"), 1, 0, 1100, 7),
            &usage_line(None, 5, 0, 0, 1),
            &usage_line(None, 5, 0, 0, 1),
            r#"{"type":"user","message":{"role":"user","content":"hi","usage":{"input_tokens":999}}}"#,
            r#"{"type":"assistant","message":{"id":"msg_3","usage":{"input_tok"#,
        ]);

        let (usage, logs_read) = ClaudeProvider.token_usage(&[jsonl.path().to_path_buf()]);
        assert_eq!(logs_read, 1);
        assert_eq!(
            usage,
            TokenUsage {
                input: 14,
                cache_write: 100,
                cache_read: 2100,
                output: 49,
            }
        );
        assert_eq!(usage.total(), 2263);
    }

    /// A line that is not UTF-8, and an assistant line that mentions usage
    /// without carrying it, count for nothing; the lines after them count.
    #[test]
    fn test_token_usage_skips_lines_without_readable_usage() {
        let mut jsonl = make_jsonl(&[&usage_line(Some("msg_1"), 3, 0, 0, 2)]);
        jsonl
            .write_all(b"{\"type\":\"assistant\",\"usage\":\"\xE3\"}\n")
            .unwrap();
        writeln!(
            jsonl,
            r#"{{"type":"assistant","message":{{"id":"msg_2","content":"no usage here"}},"note":"usage"}}"#
        )
        .unwrap();
        writeln!(jsonl, "{}", usage_line(Some("msg_3"), 5, 0, 0, 7)).unwrap();
        jsonl.flush().unwrap();

        let (usage, logs_read) = ClaudeProvider.token_usage(&[jsonl.path().to_path_buf()]);
        assert_eq!(logs_read, 1);
        assert_eq!(
            usage,
            TokenUsage {
                input: 8,
                cache_write: 0,
                cache_read: 0,
                output: 9,
            }
        );
    }

    #[test]
    fn test_tool_output_bytes_counts_a_repeated_result_once() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"abc"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"abc"}]}}"#,
        ]);

        let output = ClaudeProvider.tool_output_bytes(jsonl.path()).unwrap();
        assert_eq!(
            output,
            ToolOutputBytes {
                bash: 3,
                all: 3,
                unparsed_lines: 0
            }
        );
    }

    #[test]
    fn test_tool_output_bytes_keeps_the_lines_around_invalid_bytes() {
        let mut jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"abc"}]}}"#,
        ]);
        jsonl.write_all(b"\xE3 not text\n").unwrap();
        let after = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"de"}]}}"#;
        writeln!(jsonl, "{after}").unwrap();
        jsonl.flush().unwrap();

        let output = ClaudeProvider.tool_output_bytes(jsonl.path()).unwrap();
        assert_eq!(
            output,
            ToolOutputBytes {
                bash: 3,
                all: 5,
                unparsed_lines: 1
            }
        );
    }

    #[test]
    fn test_tool_output_bytes_reports_a_torn_line() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"abc"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","conte"#,
        ]);

        let output = ClaudeProvider.tool_output_bytes(jsonl.path()).unwrap();
        assert_eq!(
            output,
            ToolOutputBytes {
                bash: 3,
                all: 3,
                unparsed_lines: 1
            }
        );
    }

    #[test]
    fn test_tool_results_reads_every_call_and_result() {
        let jsonl = make_jsonl(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}},{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"a"}}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reading"},{"type":"tool_use","id":"t3","name":"Bash","input":{}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"abc"},{"type":"tool_result","tool_use_id":"t2","content":"defg"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":[{"type":"text","text":"hi"}]}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t9","content":"zz"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","conte"#,
        ]);

        let log = ClaudeProvider::tool_results(jsonl.path()).unwrap();
        assert_eq!(log.unparsed_lines, 1);
        assert_eq!(log.names.len(), 3);
        assert_eq!(log.names["t2"], "Read");
        assert_eq!(
            log.bash_commands,
            HashMap::from([("t1".to_string(), "ls".to_string())])
        );
        assert_eq!(
            log.bytes,
            HashMap::from([
                ("t1".to_string(), 3),
                ("t2".to_string(), 4),
                ("t3".to_string(), 2),
                ("t9".to_string(), 2),
            ])
        );
    }

    #[test]
    fn test_tool_results_reports_a_missing_log() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ClaudeProvider::tool_results(&dir.path().join("missing.jsonl")).is_err());
    }
}

#[cfg(test)]
#[path = "provider_coverage_gen.rs"]
mod coverage_gen_src_discover_provider;
