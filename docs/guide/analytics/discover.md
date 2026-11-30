---
title: Discover and Session
description: Find missed savings opportunities with rtk discover, and track RTK adoption with rtk session
sidebar:
  order: 2
---

# Discover and Session

## rtk discover — find missed savings

`rtk discover` analyzes your Claude Code command history to identify commands that ran without RTK filtering, and estimates how much bash output RTK would have removed from them.

```bash
rtk discover                    # analyze current project history
rtk discover --all              # all projects
rtk discover --all --since 7    # last 7 days, all projects
```

**Example output** of a plain `rtk discover` (illustrative values):

```
RTK Discover -- Savings Opportunities
====================================================
Scanned: 14 sessions (last 30 days), 1240 Bash commands
Already using RTK: 1102 commands (88.9%)

MISSED SAVINGS -- Commands RTK already handles
------------------------------------------------------------------------
Command                  Count    RTK Equivalent     Status        Est. Savings
cargo test                  12    rtk cargo          existing      ~48.0K tokens
git log                      8    rtk git            existing      ~12.0K tokens
pnpm list                    3    rtk pnpm           existing      ~6.0K tokens
------------------------------------------------------------------------
Total: 23 commands -> ~66.0K tokens saveable

TOP UNHANDLED COMMANDS -- open an issue?
----------------------------------------------------
Command                  Count    Example
bazel                        5    bazel build //app:server
----------------------------------------------------
-> github.com/yungSNAT/PascalsLetter/issues

~estimated from tool_result output sizes
```

'Already using RTK' counts explicit `rtk` commands and those the Claude Code hook recorded rewriting. For history from before the hook kept that record, coverage is estimated from the current hook and config, and the report adds a line saying how many commands were estimated.

The `~N tokens` figures are **estimated bash output bytes divided by 4**, not tokens billed by your provider. RTK ships no real tokenizer, and bash output is only one contributor to input tokens. Read them as an order of magnitude of the output volume RTK could have compressed. See [How RTK Savings Work](../resources/savings-explained.md).

If commands appear in the missed list after installing RTK, it usually means the hook isn't active for that agent. See [Troubleshooting](../resources/troubleshooting.md#ai-assistant-not-using-rtk) — "AI assistant not using RTK".

## rtk session — adoption tracking

`rtk session` summarises your 10 most recent Claude Code sessions: for each, how many shell commands it ran, how many of them RTK handles, and how much output they returned.

```bash
rtk session
```

**Example output** (illustrative values):

```
RTK Session Overview (last 10)
----------------------------------------------------------------------
Session      Date          Cmds   RTK  Adoption           Output
----------------------------------------------------------------------
3f9c2a1b     Today           40    38       95% @@@@@     520.4K
a71e04d2     Yesterday       52    40       77% @@@@.     610.0K
c05b9e33     3d ago          18    10       56% @@@..      69.6K
----------------------------------------------------------------------
Average adoption: 80%
Bash share of tool output: 40% (1.2M of 3.0M bytes, 3 of 3 sessions)
  Only Bash reaches RTK's default hook, so `rtk gain` leaves out the rest.
  Text in logged tool results, after any filtering. Images and subagent logs are not counted.
Where the tokens go (24.6M from API usage, 3 of 3 sessions):
  Cache reads      23.0M   93%
  Cache writes      1.2M    5%
  Fresh input        100    0%
  Output          410.2K    2%
  Token counts, not cost: each kind bills at its own rate. Tool results reach the model as input and, depending on caching, may count in the cache rows. Subagent logs are not counted.
Tool output by tool, last 30 days (41 of 41 sessions):
  Tool                          Calls   Tokens  Share
  Bash                           1210     1.9M    48%
  Read                            860     1.3M    33%
  Grep                            410   400.0K    10%
  mcp__docs__query-docs            40   360.0K     9%
Bash output by program:
  Program                       Calls   Tokens    Saved
  cargo                           300   900.0K     4.1M
  git                             520   500.0K     1.2M
  read                            250   300.0K     1.5M
  pytest                           90   198.0K   800.0K
  (none)                           50     2.0K        0
  Tokens are estimated as text bytes / 4, as RTK estimates them, from the text each call returned after any filtering. Images and subagent logs are not counted.
  Saved is RTK's own record of what it cut, estimated the same way, for commands run in the last 30 days, from every project and agent that ran RTK, so it need not come from these sessions.
Tip: Run `rtk discover` to find missed RTK opportunities
```

Adoption counts explicit `rtk` commands and every command RTK could rewrite, whether or not the hook rewrote it: Claude Code logs the command as typed. It cannot confirm the hook is active; `rtk discover` and `rtk gain --history` can. Low adoption means many of the session's commands are ones RTK does not handle, or ran through `rtk bypass`.

The Bash share line is the denominator `rtk gain` lacks. Only Bash reaches RTK's default hook, so `rtk gain` leaves out what Read, Grep, MCP servers and other tools return, unless a pipeline adds them. The figure covers the text in the tool results of the same 10 logs, including any session with no Bash. It is measured after filtering, so it falls as RTK cuts Bash output. Images and subagent logs are not counted, and the report says how many logs or lines it could not read.

'Where the tokens go' splits the same logs' billed tokens by kind, from the API usage Claude Code records on each assistant message: cache reads, cache writes, fresh input and output. These are measured counts, not estimates, and not cost: each kind bills at its own rate. Shares are rounded. A message Claude Code logs over several lines counts once. Tool results are part of the input and, depending on caching, may count in the cache rows.

The tool and program tables show which tools and commands put the most text into the agent's context, over every Claude Code log modified in the last 30 days rather than the last 10. What is measured: the calls and text bytes of each tool result in the logs, after any filtering, grouped by tool name, and for Bash by the first program of each call other than `cd`, across `&&`, `;`, pipes, lines and subshells, past `rtk` and `NAME=value` prefixes (`(none)` when there is none). A command substitution such as `$(pwd)`, a backtick or a process substitution is read as an argument, never as the program; a call whose program is itself a substitution, such as `$(which cargo) test`, counts as `(substitution)`. A command the hook rewrites, under its current `exclude_commands` and `transparent_prefixes` settings, has a part named as RTK records it where the whole rewrite holds that part's own rewrite at the same position (in `cat a | sort && cat ab` the first `cat` counts as typed), so its row and its savings share a name: `cat`, `head` and `tail` count as `read` (`rtk read`). The hook rewrites a whole command or leaves it as typed, so a command it leaves, such as `cat f | sort`, one with a heredoc or one with a substitution, counts as typed. Another first word, such as `sudo`, counts as itself, and a quoted shell wrapper such as `bash -c '...'` counts as the shell. RTK's own commands, such as `rtk gain`, count under their subcommand, except `rtk proxy`, `rtk err`, `rtk test` and `rtk lint`, which count as the program they run. What is estimated: the Tokens columns are those bytes divided by 4, the same estimate RTK uses for its savings, not a tokenizer count. Saved is read from RTK's tracking database, itself an estimate made the same way, as `rtk gain` counts it (each row's input capped at 7,500 tokens), for commands RTK ran in the last 30 days by each row's time, grouped by the same program name; a log modified in that window can hold older results. It covers every project and agent that ran RTK, not only these logs, so it does not join call for call with the Tokens column. A program RTK never filtered shows 0. `rtk session` creates RTK's tracking database when it is missing; if it can be neither created nor read, Saved is blank and the report says so. Results with no matching call in the log count under `(unnamed)`. Only the 10 largest rows of each table are shown, with a count of the rest.
