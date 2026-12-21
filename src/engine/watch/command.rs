//! RealTimeSync/tray_menu.cpp expands macros immediately before each call.
//! Leave event values in the child environment: inserting filenames into a
//! shell script would reinterpret quotes, substitutions and metacharacters.
use super::*;

#[cfg(unix)]
fn event_variables(script: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Subshell {
        DollarParen,
        Backtick,
    }
    let mut out = String::with_capacity(script.len());
    let mut quote = None;
    let mut paren_depth: usize = 0;
    let mut case_depth: usize = 0;
    let mut stack: Vec<(Subshell, Option<char>, usize, usize, bool)> = Vec::new();
    let mut in_comment = false;
    let mut word_start = true;
    let mut cmd_start = true;
    let mut chars = script.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if in_comment {
            out.push(c);
            if c == '\n' {
                in_comment = false;
                word_start = true;
                cmd_start = true;
            }
            continue;
        }
        if quote.is_none() && word_start && c == '#' {
            in_comment = true;
            out.push(c);
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            word_start = false;
            cmd_start = false;
            out.push(c);
            if let Some((_, next)) = chars.next() {
                out.push(next);
                let in_dq_backtick = stack
                    .last()
                    .is_some_and(|s| s.0 == Subshell::Backtick && s.1 == Some('"'));
                if in_dq_backtick && next == '"' {
                    if quote == Some('"') {
                        quote = None;
                    } else if quote.is_none() {
                        quote = Some('"');
                    }
                }
            }
            continue;
        }
        // `$(...)` opens a fresh quoting context even inside double quotes.
        if c == '$' && quote != Some('\'') && chars.peek().is_some_and(|&(_, next)| next == '(') {
            chars.next();
            out.push_str("$(");
            stack.push((
                Subshell::DollarParen,
                quote,
                paren_depth,
                case_depth,
                cmd_start,
            ));
            quote = None;
            paren_depth = 0;
            case_depth = 0;
            word_start = true;
            cmd_start = true;
            continue;
        }
        // Backticks `` `...` `` also open a fresh quoting context inside double quotes.
        if c == '`' && quote != Some('\'') {
            out.push(c);
            if quote.is_none() && stack.last().is_some_and(|s| s.0 == Subshell::Backtick) {
                let (_, outer_quote, outer_depth, outer_case, outer_cmd) = stack.pop().unwrap();
                quote = outer_quote;
                paren_depth = outer_depth;
                case_depth = outer_case;
                word_start = false;
                cmd_start = outer_cmd;
            } else {
                stack.push((
                    Subshell::Backtick,
                    quote,
                    paren_depth,
                    case_depth,
                    cmd_start,
                ));
                quote = None;
                paren_depth = 0;
                case_depth = 0;
                word_start = true;
                cmd_start = true;
            }
            continue;
        }
        // Track `case ... esac` ONLY in shell command-keyword position so an
        // ordinary argument like `grep case foo` never increments `case_depth`.
        if quote.is_none() && cmd_start && !c.is_whitespace() {
            let rest = &script[at..];
            let boundary = |len: usize| {
                rest.as_bytes().get(len).is_none_or(|b| {
                    b.is_ascii_whitespace() || matches!(b, b';' | b'&' | b'|' | b')' | b'(')
                })
            };
            if rest.starts_with("case") && boundary(4) {
                case_depth += 1;
                cmd_start = false;
                word_start = false;
                out.push_str("case");
                for _ in 0..3 {
                    chars.next();
                }
                continue;
            } else if rest.starts_with("esac") && boundary(4) {
                case_depth = case_depth.saturating_sub(1);
                cmd_start = false;
                word_start = false;
                out.push_str("esac");
                for _ in 0..3 {
                    chars.next();
                }
                continue;
            } else if let Some(kw) = ["then", "else", "elif", "do"]
                .into_iter()
                .find(|kw| rest.starts_with(kw) && boundary(kw.len()))
            {
                // Advance past the whole control-flow prefix keyword so
                // `cmd_start` remains true for the immediately following command.
                out.push_str(kw);
                for _ in 1..kw.len() {
                    chars.next();
                }
                word_start = false;
                continue;
            } else if !matches!(c, ';' | '&' | '|' | '(' | '{' | ')') {
                cmd_start = false;
            }
        }
        if quote.is_none() && stack.last().is_some_and(|s| s.0 == Subshell::DollarParen) {
            if c == '(' {
                paren_depth += 1;
            } else if c == ')' {
                if paren_depth > 0 {
                    paren_depth -= 1;
                } else if case_depth == 0 {
                    let (_, outer_quote, outer_depth, outer_case, outer_cmd) = stack.pop().unwrap();
                    quote = outer_quote;
                    paren_depth = outer_depth;
                    case_depth = outer_case;
                    word_start = false;
                    cmd_start = outer_cmd;
                    out.push(c);
                    continue;
                }
            }
        }
        if matches!(c, '\'' | '"') {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(c);
            }
        }
        if c == '%' {
            let rest = &script[at + 1..];
            if let Some((name, _)) = rest.split_once('%')
                && let Some(var) = if name.eq_ignore_ascii_case("change_path") {
                    Some("change_path")
                } else if name.eq_ignore_ascii_case("change_action") {
                    Some("change_action")
                } else {
                    None
                }
            {
                // Expand inside double quotes, even if the RTS placeholder
                // itself occurs in an unquoted or single-quoted argument.
                let (open, close) = match quote {
                    Some('"') => ("", ""),
                    Some('\'') => ("'\"", "\"'"),
                    _ => ("\"", "\""),
                };
                out.push_str(open);
                out.push_str("${");
                out.push_str(var);
                out.push('}');
                out.push_str(close);
                chars.nth(name.len());
                word_start = false;
                cmd_start = false;
                continue;
            }
        }
        if quote.is_none() {
            if matches!(c, ';' | '&' | '|' | '(' | '{' | '\n') || (c == ')' && case_depth > 0) {
                cmd_start = true;
            } else if !c.is_whitespace() && !word_start {
                cmd_start = false;
            }
        }
        word_start = quote.is_none() && (c.is_whitespace() || matches!(c, ';' | '&' | '|' | '('));
        out.push(c);
    }
    out
}

#[cfg(windows)]
fn event_variables(script: &str) -> String {
    // cmd expands %change_path% before parsing metacharacters. Surround
    // unquoted paths so e.g. an ampersand in a filename stays in one arg.
    let mut quoted = false;
    let mut chars = script.char_indices();
    let mut out = String::with_capacity(script.len());
    while let Some((at, c)) = chars.next() {
        if c == '^' && !quoted {
            out.push(c);
            if let Some((_, next)) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if c == '"' {
            quoted = !quoted;
        }
        const PATH: &str = "%change_path%";
        const ACTION: &str = "%change_action%";
        if !quoted
            && script[at..]
                .get(..PATH.len())
                .is_some_and(|v| v.eq_ignore_ascii_case(PATH))
        {
            out.push_str(r#""%change_path%""#);
            chars.nth(PATH.len() - 2);
        } else if !quoted
            && script[at..]
                .get(..ACTION.len())
                .is_some_and(|v| v.eq_ignore_ascii_case(ACTION))
        {
            out.push_str("%change_action%");
            chars.nth(ACTION.len() - 2);
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(windows)]
#[test]
fn cmd_preserves_existing_quotes_and_wraps_unquoted_event_paths() {
    assert_eq!(
        event_variables(r#"tool %change_path% "%change_path%" %change_action%"#),
        r#"tool "%change_path%" "%change_path%" %change_action%"#
    );
}

fn prepare(line: &str) -> Result<std::process::Command> {
    let line = crate::paths::expand_macros(line, chrono::Local::now(), false)?;
    #[cfg(unix)]
    let mut command = {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(event_variables(&line));
        cmd
    };
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .args(["/D", "/V:OFF", "/S", "/C"])
            .raw_arg(format!("\"{}\"", event_variables(&line)));
        cmd
    };
    crate::safety::scrub_sfs_env(&mut command);
    command.stdin(std::process::Stdio::null());
    Ok(command)
}

pub(super) fn execute(line: &str, path: &Path, action: &str, p: &Progress) -> Result<()> {
    let mut child = prepare(line)?
        .env("change_path", path)
        .env("change_action", action)
        .spawn()
        .context("无法启动监视命令")?;
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "监视命令返回 {status}");
            p.done.fetch_add(1, Relaxed);
            return Ok(());
        }
        if let Err(e) = p.check() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

#[cfg(unix)]
#[test]
fn event_names_are_opaque_across_shell_quoting_styles() {
    let path = "资料 $HOME & 'single' \"double\" `date`";
    let output = prepare(
        r#"printf '%s\n' "%change_path%" '%change_path%' %change_path% %change_action% %year%"#,
    )
    .unwrap()
    .env("change_path", path)
    .env("change_action", "Update")
    .output()
    .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = text.lines().collect();
    assert_eq!(&rows[..4], [path, path, path, "Update"]);
    assert!(rows[4].parse::<u16>().is_ok());
}

#[cfg(unix)]
#[test]
fn command_substitution_inside_double_quotes_quotes_event_variables() {
    assert_eq!(
        event_variables(
            r#"printf '%s\n' "$(basename %change_path%)" "$(basename "%change_path%")" "$(basename %change_path%) %change_action%""#
        ),
        r#"printf '%s\n' "$(basename "${change_path}")" "$(basename "${change_path}")" "$(basename "${change_path}") ${change_action}""#
    );
    let path = "/tmp/my dir/file * with $HOME spaces.txt";
    let output = prepare(r#"printf '%s\n' "$(basename %change_path%)" "$(printf '%s' "$(basename %change_path%)") %change_action%""#)
        .unwrap()
        .env("change_path", path)
        .env("change_action", "Create")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = text.lines().collect();
    assert_eq!(
        rows,
        [
            "file * with $HOME spaces.txt",
            "file * with $HOME spaces.txt Create",
        ]
    );
    // Backticks and `case ... in a)` inside `$(...)` must keep `%change_path%` quoted.
    assert_eq!(
        event_variables(r#"printf '%s\n' "`basename %change_path%`""#),
        r#"printf '%s\n' "`basename "${change_path}"`""#
    );
    assert_eq!(
        event_variables(r#"echo "$(case x in a) printf '%s' %change_path% ;; esac)""#),
        r#"echo "$(case x in a) printf '%s' "${change_path}" ;; esac)""#
    );
    // Non-keyword argument named `case` inside `$(...)` must NOT swallow the closing `)`.
    assert_eq!(
        event_variables(r#"echo "$(grep case foo) %change_path%""#),
        r#"echo "$(grep case foo) ${change_path}""#
    );
    // Compound keyword (`then`) preceding `case` inside `$(...)` must preserve `cmd_start`.
    assert_eq!(
        event_variables(r#"echo "$(if true; then case x in a) echo %change_path% ;; esac; fi)""#),
        r#"echo "$(if true; then case x in a) echo "${change_path}" ;; esac; fi)""#
    );
    // Escaped quotes inside double-quoted backticks must keep `%change_path%` quoted.
    assert_eq!(
        event_variables(r#"printf '%s\n' "`basename \"%change_path%\"`""#),
        r#"printf '%s\n' "`basename \"${change_path}\"`""#
    );
    let out_bt = prepare(r#"printf '%s\n' "`basename \"%change_path%\"`""#)
        .unwrap()
        .env("change_path", path)
        .output()
        .unwrap();
    assert_eq!(
        event_variables(r#"tool %CHANGE_PATH% %CHANGE_ACTION%"#),
        r#"tool "${change_path}" "${change_action}""#
    );
    assert!(out_bt.status.success());
    assert_eq!(
        String::from_utf8(out_bt.stdout).unwrap().trim_end(),
        "file * with $HOME spaces.txt"
    );
}
