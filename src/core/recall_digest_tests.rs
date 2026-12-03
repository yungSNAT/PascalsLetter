use super::*;

fn meta<'a>(
    hash: &'a str,
    command: &'a str,
    shown_upto: usize,
    truncated: bool,
    exit_code: Option<i32>,
    byte_size: usize,
) -> DigestMeta<'a> {
    DigestMeta {
        hash,
        command,
        shown_upto,
        truncated,
        exit_code,
        byte_size,
    }
}

#[test]
fn test_slice_last_lines() {
    let b = b"l1\nl2\nl3\n";
    assert_eq!(slice_last_lines(b, 0), b"");
    assert_eq!(slice_last_lines(b"", 2), b"");
    assert_eq!(slice_last_lines(b, 1), b"l3\n");
    assert_eq!(slice_last_lines(b, 2), b"l2\nl3\n");
    assert_eq!(slice_last_lines(b, 3), b);
    assert_eq!(slice_last_lines(b, 99), b);
    assert_eq!(slice_last_lines(b"l1\nl2\nl3", 1), b"l3");
    assert_eq!(slice_last_lines(b"l1\nl2\nl3", 2), b"l2\nl3");
    assert_eq!(slice_last_lines(b"a\n\n", 1), b"\n");
    assert_eq!(slice_last_lines(b"\n", 1), b"\n");
}

#[test]
fn test_select_range_to_and_start_lines() {
    let b = b"l1\nl2\nl3\nl4\nl5\n";
    let full = RecallArgs {
        full: true,
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b, 3, &full), (&b[..], 1));
    assert_eq!(
        select_range(b, 3, &RecallArgs::default()),
        (&b"l3\nl4\nl5\n"[..], 3)
    );
    let to2 = RecallArgs {
        to: Some(2),
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b, 3, &to2), (&b"l1\nl2\n"[..], 1));
    let r2_4 = RecallArgs {
        from: Some(2),
        to: Some(4),
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b, 3, &r2_4), (&b"l2\nl3\nl4\n"[..], 2));
    let r0_2 = RecallArgs {
        from: Some(0),
        to: Some(2),
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b, 3, &r0_2), (&b"l1\nl2\n"[..], 1));
    let inv = RecallArgs {
        from: Some(4),
        to: Some(2),
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b, 3, &inv), (&b""[..], 4));
}

#[test]
fn test_select_range_tail() {
    let b = b"l1\nl2\nl3\nl4\nl5\n";
    let t2 = RecallArgs {
        tail: Some(2),
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b, 3, &t2), (&b"l4\nl5\n"[..], 4));
    let t99 = RecallArgs {
        tail: Some(99),
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b, 3, &t99), (&b[..], 1));
    let t1 = RecallArgs {
        tail: Some(1),
        ..RecallArgs::default()
    };
    assert_eq!(select_range(b"a\nb\nc", 2, &t1), (&b"c"[..], 3));
}

#[test]
fn test_number_lines_preserves_bytes_and_crlf() {
    assert_eq!(number_lines(b"", 1), b"");
    assert_eq!(
        number_lines(b"one\r\ntwo\n\xff", 10),
        b"10:one\r\n11:two\n12:\xff"
    );
}

#[test]
fn test_grep_bytes_with_context_line_numbers_and_crlf() {
    let input = b"a\r\nmatch1\r\nc\nd\ne\nmatch2\nf\n";
    assert_eq!(
        grep_bytes_with(input, "match1$", 1, 0, false),
        b"match1\r\n"
    );
    assert_eq!(
        grep_bytes_with(input, "match", 10, 1, true),
        b"10-a\r\n11:match1\r\n12-c\n--\n14-e\n15:match2\n16-f\n"
    );
    let close = b"l1\nhit1\nmid\nhit2\nl5\n";
    assert_eq!(grep_bytes_with(close, "hit", 1, 1, false), close);
    assert_eq!(grep_bytes_with(close, "absent", 1, 2, true), b"");
}

#[test]
fn test_format_digest_short_clipped_and_binary() {
    let short_bytes = b"alpha\nbeta\ngamma\n";
    let short_meta = meta("1111111111111111", "ls", 1, false, None, short_bytes.len());
    let short_digest = String::from_utf8(format_digest(&short_meta, short_bytes)).unwrap();
    assert_eq!(
        short_digest,
        "[recall 1111111111111111 | ls | 3 lines | 17 B]\n1: alpha\n2: beta\n3: gamma\n"
    );

    let long_line = format!("{}\r\n", "é".repeat(205));
    let one_meta = meta(
        "2222222222222222",
        "cat",
        1,
        false,
        Some(0),
        long_line.len(),
    );
    let one_digest = String::from_utf8(format_digest(&one_meta, long_line.as_bytes())).unwrap();
    assert!(one_digest.starts_with("[recall 2222222222222222 | cat | 1 line | "));
    assert!(one_digest.contains(" | exit 0]\n"));
    assert!(one_digest.contains(&format!("1: {}…\n", "é".repeat(200))));
    assert!(one_digest.contains("[drill-down: rtk recall 2222222222222222 "));

    let bin = b"\x00\x01\xffbinary";
    let bin_meta = meta("6666666666666666", "cat", 1, false, None, bin.len());
    let bin_digest = String::from_utf8(format_digest(&bin_meta, bin)).unwrap();
    assert!(bin_digest.contains("| binary]\n"));
    assert!(bin_digest.contains("use `rtk recall 6666666666666666 --full`"));
}

#[test]
fn test_format_digest_long_quiet_and_single_signal() {
    let quiet: String = (1..=20).map(|i| format!("ok line {i}\n")).collect();
    let quiet_meta = meta("3333333333333333", "git-log", 11, false, None, quiet.len());
    let quiet_digest = String::from_utf8(format_digest(&quiet_meta, quiet.as_bytes())).unwrap();
    assert!(quiet_digest.contains("| hidden 11-20]\n"));
    assert!(quiet_digest.contains("... 10 lines omitted (lines 6-15)\n"));
    assert!(quiet_digest.contains(" 1: ok line 1\n"));
    assert!(quiet_digest.contains("20: ok line 20\n"));

    let one_sig: String = (1..=20)
        .map(|i| {
            if i == 10 {
                "TypeError: bad value\n".into()
            } else {
                format!("step {i}\n")
            }
        })
        .collect();
    let one_sig_meta = meta(
        "4444444444444444",
        "pytest",
        1,
        false,
        Some(1),
        one_sig.len(),
    );
    let one_sig_digest =
        String::from_utf8(format_digest(&one_sig_meta, one_sig.as_bytes())).unwrap();
    assert!(one_sig_digest.contains("... 10 lines omitted (lines 6-15); 1 diagnostic line:\n"));
    assert!(one_sig_digest.contains("10: TypeError: bad value\n"));
}

#[test]
fn test_format_digest_truncated_and_capped_signals() {
    let many_sigs: String = (1..=25)
        .map(|i| {
            if (6..=15).contains(&i) {
                format!("warning: issue {i}\n")
            } else {
                format!("ok {i}\n")
            }
        })
        .collect();
    let trunc_meta = meta("5555555555555555", "cargo", 3, true, Some(101), 99_999);
    let trunc_digest = String::from_utf8(format_digest(&trunc_meta, many_sigs.as_bytes())).unwrap();
    assert!(trunc_digest.contains("| exit 101 | truncated]\n"));
    assert!(!trunc_digest.contains("hidden"));
    assert!(
        trunc_digest.contains(
            "... 15 lines omitted (lines 6-20); 10 diagnostic lines (showing first 8):\n"
        )
    );
    assert!(trunc_digest.contains(" 6: warning: issue 6\n"));
    assert!(trunc_digest.contains("13: warning: issue 13\n"));
    assert!(!trunc_digest.contains("14: warning: issue 14\n"));
    assert!(trunc_digest.contains("... +2 more diagnostic lines (use --grep)\n"));
}

#[test]
fn test_digest_header_keeps_command_on_one_line() {
    let long = "x".repeat(300);
    let long_meta = meta("7777777777777777", &long, 1, false, None, 4);
    let long_digest = String::from_utf8(format_digest(&long_meta, b"ok\n")).unwrap();
    let first = long_digest.lines().next().unwrap();
    assert_eq!(
        first,
        format!(
            "[recall 7777777777777777 | {}… | 1 line | 4 B]",
            "x".repeat(200)
        )
    );

    let heredoc = "cat <<EOF\nbody\nEOF";
    let heredoc_meta = meta("8888888888888888", heredoc, 1, false, None, 4);
    let heredoc_digest = String::from_utf8(format_digest(&heredoc_meta, b"ok\n")).unwrap();
    assert_eq!(
        heredoc_digest.lines().next().unwrap(),
        "[recall 8888888888888888 | cat <<EOF… | 1 line | 4 B]"
    );
    assert_eq!(heredoc_digest.lines().count(), 2);
}

fn expand_context_reference(matched: &[bool], context: usize) -> Vec<bool> {
    let mut include = matched.to_vec();
    if context == 0 {
        return include;
    }
    let last = matched.len().saturating_sub(1);
    for (i, &is_match) in matched.iter().enumerate() {
        if is_match {
            let lo = i.saturating_sub(context);
            let hi = i.saturating_add(context).min(last);
            include[lo..=hi].fill(true);
        }
    }
    include
}

#[test]
fn test_expand_context_matches_reference_for_every_window_shape() {
    let shapes: [&[bool]; 7] = [
        &[],
        &[false, true, false, false, true, false],
        &[true, false, false, true, false, false, false, false, true],
        &[
            false, false, true, true, false, false, false, false, false, true, true,
        ],
        &[false, false, false, false, false, false],
        &[true, true, true],
        &[false, false, false, true],
    ];
    for matched in shapes {
        for context in [0, 1, 2, 3, 100, usize::MAX] {
            assert_eq!(
                expand_context(matched, context),
                expand_context_reference(matched, context),
                "matched {matched:?} context {context}"
            );
        }
    }
}

#[test]
fn test_digest_signal_counts_plurals_not_longer_words() {
    let body: String = (1..=20)
        .map(|i| match i {
            7 => "10 errors, 2 warnings\n".to_string(),
            8 => "errorsome behaviour\n".to_string(),
            9 => "3 failures\n".to_string(),
            10 => "warningsx and failuresome\n".to_string(),
            _ => format!("step {i}\n"),
        })
        .collect();
    let m = meta("9999999999999999", "make", 1, false, None, body.len());
    let digest = String::from_utf8(format_digest(&m, body.as_bytes())).unwrap();
    assert!(
        digest.contains("... 10 lines omitted (lines 6-15); 2 diagnostic lines:\n"),
        "{digest}"
    );
    assert!(digest.contains(" 7: 10 errors, 2 warnings\n"));
    assert!(digest.contains(" 9: 3 failures\n"));
    assert!(!digest.contains(" 8: errorsome"));
    assert!(!digest.contains("10: warningsx"));
}

/// Real output of Python 3.15.0 raising an `ExceptionGroup` (file path shortened): the
/// `(2 sub-exceptions)` line is a diagnostic, as are plural panics, tracebacks and assertions.
#[test]
fn test_digest_signal_counts_more_plurals() {
    let traceback = r#"  + Exception Group Traceback (most recent call last):
  |   File "eg.py", line 4, in <module>
  |     raise ExceptionGroup("batch", [ValueError("a"), KeyError("b")])
  | ExceptionGroup: batch (2 sub-exceptions)
  +-+---------------- 1 ----------------
    | ValueError: a
    +---------------- 2 ----------------
    | KeyError: 'b'
    +------------------------------------
"#;
    let mut body: String = (1..=5).map(|i| format!("step {i}\n")).collect();
    body.push_str(traceback);
    body.push_str("2 panics, 3 tracebacks, 4 assertions\n");
    body.extend((16..=20).map(|i| format!("step {i}\n")));
    let m = meta(
        "9999999999999999",
        "python eg.py",
        1,
        false,
        Some(1),
        body.len(),
    );
    let digest = String::from_utf8(format_digest(&m, body.as_bytes())).unwrap();
    assert!(
        digest.contains("... 10 lines omitted (lines 6-15); 6 diagnostic lines:\n"),
        "{digest}"
    );
    assert!(digest.contains(" 9:   | ExceptionGroup: batch (2 sub-exceptions)\n"));
    assert!(digest.contains("15: 2 panics, 3 tracebacks, 4 assertions\n"));
}

/// A command that starts with a newline still names its first line, and a 201-character
/// multi-byte command is clipped by characters, not bytes.
#[test]
fn test_digest_header_skips_leading_newline_and_clips_multibyte() {
    let m = meta("7777777777777777", "\ncargo test", 1, false, None, 4);
    let digest = String::from_utf8(format_digest(&m, b"ok\n")).unwrap();
    assert_eq!(
        digest.lines().next().unwrap(),
        "[recall 7777777777777777 | cargo test | 1 line | 4 B]"
    );

    let wide = "é".repeat(201);
    let m = meta("7777777777777777", &wide, 1, false, None, 4);
    let digest = String::from_utf8(format_digest(&m, b"ok\n")).unwrap();
    assert_eq!(
        digest.lines().next().unwrap(),
        format!(
            "[recall 7777777777777777 | {}… | 1 line | 4 B]",
            "é".repeat(200)
        )
    );
}

#[test]
fn test_digest_header_labels_original_size_when_truncated() {
    let m = meta("aaaaaaaaaaaaaaaa", "cargo", 1, true, None, 2_000_000);
    let digest = String::from_utf8(format_digest(&m, b"a\nb\n")).unwrap();
    assert_eq!(
        digest.lines().next().unwrap(),
        "[recall aaaaaaaaaaaaaaaa | cargo | 2 lines | 2.0M B original | truncated]"
    );
    let whole = meta("bbbbbbbbbbbbbbbb", "cargo", 1, false, None, 4);
    let digest = String::from_utf8(format_digest(&whole, b"a\nb\n")).unwrap();
    assert_eq!(
        digest.lines().next().unwrap(),
        "[recall bbbbbbbbbbbbbbbb | cargo | 2 lines | 4 B]"
    );
}
