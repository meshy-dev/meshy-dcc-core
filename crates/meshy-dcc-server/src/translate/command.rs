//! Quote-aware tokenization for directly spawned stdio commands.
//!
//! This is not a shell: comments, expansions and operators remain literal.

/// Parse a command into a program and arguments without shell interpretation.
///
/// Unquoted Unicode whitespace separates arguments, just as `split_whitespace`
/// did, and a command without quote characters splits exactly as it always
/// has: outside quotes, backslashes and `#` are literal, so Windows paths and
/// their trailing separators (`data\`, `C:\cache\`) stay intact.
///
/// Quotes group text, including empty arguments:
///
/// - Inside single quotes every character is literal.
/// - Inside double quotes backslashes are literal unless they come right
///   before a double quote. A quote followed by whitespace or the end of the
///   command closes the argument, and the backslashes before it follow the
///   Windows convention for a trailing separator: `"C:\dir\"` and
///   `"C:\dir\\"` both give `C:\dir\`. Anywhere else `\"` is a literal quote,
///   so `"say \"hi\""` gives `say "hi"`.
/// - Outside quotes, a backslash right before a quote makes that quote
///   literal (`it\'s`).
///
/// An unterminated quote is an error rather than a silently truncated spawn.
pub(super) fn parse_command(cmd: &str) -> anyhow::Result<(String, Vec<String>)> {
    let mut parts = Vec::new();
    let mut token = String::new();
    let mut started = false;
    let mut quote = None;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('"'), '\\') => {
                let mut run = 1;
                while chars.next_if_eq(&'\\').is_some() {
                    run += 1;
                }
                if chars.next_if_eq(&'"').is_none() {
                    token.extend(std::iter::repeat_n('\\', run));
                } else if chars.peek().is_none_or(|next| next.is_whitespace()) {
                    // The quote ends the argument: trailing separator(s).
                    token.extend(std::iter::repeat_n('\\', run.div_ceil(2)));
                    quote = None;
                } else {
                    // Pairs of backslashes collapse; an odd one escapes the
                    // quote, an even run leaves the quote to close the segment.
                    token.extend(std::iter::repeat_n('\\', run / 2));
                    if run % 2 == 1 {
                        token.push('"');
                    } else {
                        quote = None;
                    }
                }
            }
            (Some(_), _) => token.push(ch),
            (None, '\'' | '"') => {
                quote = Some(ch);
                started = true;
            }
            (None, '\\') if matches!(chars.peek(), Some('\'' | '"')) => {
                token.extend(chars.next());
                started = true;
            }
            (None, ch) if ch.is_whitespace() => {
                if started {
                    parts.push(std::mem::take(&mut token));
                    started = false;
                }
            }
            _ => {
                token.push(ch);
                started = true;
            }
        }
    }

    anyhow::ensure!(
        quote.is_none(),
        "could not split stdio command into program + args: unterminated quote"
    );
    if started {
        parts.push(token);
    }
    let mut parts = parts.into_iter();
    Ok((parts.next().unwrap_or_default(), parts.collect()))
}

/// Always quote generated test arguments, including non-ASCII whitespace.
#[cfg(test)]
pub(super) fn quote_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Split `cmd` the way the previous `parse_command` did, for comparison.
    ///
    /// Kept as a local oracle so the regression test below keeps asserting
    /// against the historic behaviour rather than against a snapshot of
    /// whatever the current implementation happens to return.
    fn legacy_split(cmd: &str) -> (String, Vec<String>) {
        let mut parts = cmd.split_whitespace();
        let program = parts.next().unwrap_or_default().to_string();
        let args = parts.map(String::from).collect();
        (program, args)
    }

    /// `parse_command` must keep producing the historical `split_whitespace()`
    /// result for plain inputs, including Windows paths and shell metacharacters.
    #[test]
    fn parse_command_matches_plain_whitespace_splitting() {
        let plain = [
            "uvx mcp-server-git",
            "npx @modelcontextprotocol/server-filesystem /tmp",
            "python -u /srv/bridge.py",
            "",
            "   ",
            "single",
            "a\tb\nc  d",
            "python\u{00a0}-u\u{2003}bridge.py\u{3000}tail",
            r"C:\Python311\python.exe -u C:\scripts\bridge.py",
            r"python \\server\share\bridge.py C:\cache\ tail",
            r"python C:\cache\",
            r"python --output=C:\cache\ next",
            r"python --output=\\server\share\ next",
            r"python .\cache\ ..\cache\ next",
            r"python .\ ..\ next",
            r"python C:\cache=old\ --output=C:\cache=old\ next",
            r"python \ next --output=\ next",
            "python #tag keep # another",
            "#executable arg",
            "python $HOME ~/*.py | tail ; echo",
            "cmd --flag=value --other -x",
            "/srv/bridge.py --port 0 --host 127.0.0.1",
        ];
        for cmd in plain {
            assert_eq!(
                parse_command(cmd).expect("plain command must split"),
                legacy_split(cmd),
                "plain command mismatch for {cmd:?}"
            );
        }
    }

    #[test]
    fn parse_command_splits_quoted_program_with_spaces() {
        let (program, args) = parse_command(r#""C:\Program Files\Python311\python.exe" -c foo"#)
            .expect("balanced double quotes must split");
        assert_eq!(program, r"C:\Program Files\Python311\python.exe");
        assert_eq!(args, vec!["-c".to_string(), "foo".to_string()]);
    }

    #[test]
    fn parse_command_splits_quoted_macos_application_path() {
        let (program, args) = parse_command(
            r#""/Applications/Blender.app/Contents/Resources/5.0/python/bin/python3.11" "/Users/me/My Tools/bridge.py" --port 0"#,
        )
        .expect("balanced double quotes must split");
        assert_eq!(
            program,
            "/Applications/Blender.app/Contents/Resources/5.0/python/bin/python3.11"
        );
        assert_eq!(
            args,
            vec![
                "/Users/me/My Tools/bridge.py".to_string(),
                "--port".to_string(),
                "0".to_string(),
            ]
        );
    }

    #[test]
    fn parse_command_keeps_single_quoted_paths_intact() {
        let (program, args) = parse_command(r"'/opt/my tools/python3' '/srv/a b/bridge.py'")
            .expect("balanced single quotes must split");
        assert_eq!(program, "/opt/my tools/python3");
        assert_eq!(args, vec!["/srv/a b/bridge.py".to_string()]);
    }

    /// An unquoted space still separates tokens: quoting is opt-in, and a
    /// command that leaves a path bare splits exactly as it always has.
    #[test]
    fn parse_command_still_splits_unquoted_spaces() {
        let (program, args) = parse_command(r"'/opt/my tools/python3' /srv/a b/bridge.py")
            .expect("balanced single quotes must split");
        assert_eq!(program, "/opt/my tools/python3");
        assert_eq!(args, vec!["/srv/a".to_string(), "b/bridge.py".to_string()]);
    }

    /// Outside quotes a backslash never escapes whitespace: it is a literal
    /// character, the way `split_whitespace` always treated it. Spaces in a
    /// path need quotes.
    #[test]
    fn parse_command_keeps_a_backslash_before_whitespace_literal() {
        let (program, args) = parse_command(r"/opt/my\ tools/python3 one\ two")
            .expect("a backslash before whitespace is literal");
        assert_eq!(program, r"/opt/my\");
        assert_eq!(args, [r"tools/python3", r"one\", "two"]);
    }

    /// A tiny deterministic generator, so the property test below needs no
    /// extra dependency and fails the same way every run.
    fn next_random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// Any command without quote characters splits exactly as the historic
    /// `split_whitespace` did, whatever backslashes, `#`, `=`, `%` or Unicode
    /// whitespace it contains.
    #[test]
    fn parse_command_matches_plain_splitting_for_every_unquoted_command() {
        const ALPHABET: &[char] = &[
            'a', 'b', 'C', 'x', '0', '1', '\\', '\\', '\\', '/', ':', '=', '.', '-', '#', '%', '$',
            '~', ' ', ' ', '\t', '\n', '\u{00a0}', '\u{2003}', '\u{3000}',
        ];
        let mut state = 0x5EED_0084_C0FF_EE01_u64;
        for _ in 0..30_000 {
            let len = (next_random(&mut state) % 24) as usize;
            let cmd: String = (0..len)
                .map(|_| ALPHABET[(next_random(&mut state) % ALPHABET.len() as u64) as usize])
                .collect();
            assert_eq!(
                parse_command(&cmd).expect("an unquoted command must split"),
                legacy_split(&cmd),
                "unquoted command mismatch for {cmd:?}"
            );
        }
    }

    #[test]
    fn parse_command_keeps_unquoted_trailing_backslashes() {
        for (cmd, args) in [
            (r"prog data\ next", vec![r"data\", "next"]),
            (r"prog sub\dir\ --flag", vec![r"sub\dir\", "--flag"]),
            (
                r"prog --root=data\sub\ next",
                vec![r"--root=data\sub\", "next"],
            ),
            (r"prog %TEMP%\ next", vec![r"%TEMP%\", "next"]),
            (
                r"prog foo=a=C:\cache\ next",
                vec![r"foo=a=C:\cache\", "next"],
            ),
            (
                r"prog C:\cache\ .\data\ --out=C:\cache\ next",
                vec![r"C:\cache\", r".\data\", r"--out=C:\cache\", "next"],
            ),
        ] {
            let (program, parsed) = parse_command(cmd).expect("unquoted paths must split");
            assert_eq!(program, "prog");
            assert_eq!(parsed, args, "command mismatch for {cmd:?}");
        }
    }

    /// A double-quoted argument ending in a separator keeps it, whether the
    /// separator is written once (`"dir\"`) or doubled (`"dir\\"`, the
    /// Windows convention), and the quote still closes the argument.
    #[test]
    fn parse_command_closes_quoted_paths_with_trailing_backslashes() {
        for (cmd, args) in [
            (r#"prog "my dir\" next"#, vec![r"my dir\", "next"]),
            (r#"prog "sub\dir\" next"#, vec![r"sub\dir\", "next"]),
            (r#"prog "a\\b" "a\\" next"#, vec![r"a\\b", r"a\", "next"]),
            (
                r#"prog "C:\Program Files\dir\" next"#,
                vec![r"C:\Program Files\dir\", "next"],
            ),
            (
                r#"prog "C:\Program Files\dir\\" next"#,
                vec![r"C:\Program Files\dir\", "next"],
            ),
            (r#"prog "C:\cache\""#, vec![r"C:\cache\"]),
            (r#"prog "\\server\share\""#, vec![r"\\server\share\"]),
        ] {
            let (program, parsed) = parse_command(cmd).expect("quoted paths must split");
            assert_eq!(program, "prog");
            assert_eq!(parsed, args, "command mismatch for {cmd:?}");
        }
    }

    /// `''` and `""` are preserved as empty arguments rather than dropped,
    /// matching how a shell forwards an explicitly empty argument.
    #[test]
    fn parse_command_preserves_empty_quoted_segments() {
        let (program, args) =
            parse_command("python '' \"\" tail").expect("empty quoted segments must split");
        assert_eq!(program, "python");
        assert_eq!(args, vec![String::new(), String::new(), "tail".to_string()]);
    }

    /// A command with an unterminated quote is an error instead of a silently
    /// truncated spawn.
    #[test]
    fn parse_command_rejects_unterminated_quote() {
        assert!(parse_command(r#""C:\Program Files\python.exe -c foo"#).is_err());
        assert!(parse_command("python 'unterminated").is_err());
    }

    #[test]
    fn parse_command_preserves_mixed_windows_paths_and_hash_arguments() {
        for (cmd, program, args) in [
            (
                r#""C:\Program Files\Python311\python.exe" -u C:\scripts\bridge.py #tag "two words""#,
                r"C:\Program Files\Python311\python.exe",
                vec!["-u", r"C:\scripts\bridge.py", "#tag", "two words"],
            ),
            (
                r#"C:\Python311\python.exe "C:\scene files\bridge.py" #tag tail"#,
                r"C:\Python311\python.exe",
                vec![r"C:\scene files\bridge.py", "#tag", "tail"],
            ),
            (
                r##""\\server\shared tools\python.exe" \\server\scripts\bridge.py "#tag" # keep"##,
                r"\\server\shared tools\python.exe",
                vec![r"\\server\scripts\bridge.py", "#tag", "#", "keep"],
            ),
        ] {
            assert_eq!(
                parse_command(cmd).expect("mixed paths must split"),
                (
                    program.to_string(),
                    args.into_iter().map(String::from).collect()
                ),
                "command mismatch for {cmd:?}"
            );
        }
    }

    #[test]
    fn parse_command_preserves_windows_trailing_directory_separators() {
        let (_, args) =
            parse_command(r#"python C:\cache\ "C:\cache folder\" \\server\share\ tail"#)
                .expect("trailing path separators must stay literal");
        assert_eq!(
            args,
            [
                r"C:\cache\",
                r"C:\cache folder\",
                r"\\server\share\",
                "tail"
            ]
        );
    }

    #[test]
    fn parse_command_handles_unicode_whitespace_with_quoted_and_escaped_text() {
        let (_, args) =
            parse_command("python\u{2003}\"one\u{2003}two\"\u{00a0}three\\\u{3000}four")
                .expect("Unicode whitespace must follow the same quoting rules");
        assert_eq!(args, ["one\u{2003}two", "three\\", "four"]);
    }

    #[test]
    fn parse_command_concatenates_segments_and_preserves_escaped_quotes() {
        let (_, args) =
            parse_command(r#"python pre" middle "'post' say\"hi\" 'it'\''s' "say \"hi\"""#)
                .expect("adjacent segments and escaped quotes must split");
        assert_eq!(args, ["pre middle post", "say\"hi\"", "it's", "say \"hi\""]);
    }

    #[test]
    fn parse_command_preserves_literal_backslashes_in_quoted_arguments() {
        let (_, args) = parse_command(
            r#"python "one\ two" 'one\ two' "--output=C:\cache folder\" "C:\cache=old\" "--output=C:\cache=old\" next"#,
        )
        .expect("quoted backslashes and option paths must split");
        assert_eq!(
            args,
            [
                r"one\ two",
                r"one\ two",
                r"--output=C:\cache folder\",
                r"C:\cache=old\",
                r"--output=C:\cache=old\",
                "next"
            ]
        );
    }

    #[test]
    fn parse_command_round_trips_generated_subprocess_paths() {
        // The correlation tests build command lines with quote_argument.
        // Include Windows apostrophes and trailing separators in that contract.
        let values = [
            "",
            "#tag",
            "one two",
            "it's",
            r"C:\Python311\python.exe",
            r"C:\Users\Artist's Files\",
            r"\\server\shared tools\python.exe",
            r#"a 'single' and "double" quote"#,
            "line\nnext",
            "one\u{2003}two",
        ];
        for value in values {
            let cmd = format!("python {}", quote_argument(value));
            let (_, args) = parse_command(&cmd).expect("quoted values must split");
            assert_eq!(args, [value], "round-trip mismatch for {cmd:?}");
        }
    }
}
