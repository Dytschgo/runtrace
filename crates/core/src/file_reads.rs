//! Estimates how many files a shell command showed to an agent. Some agents, Codex above all, have no read tool and
//! open files with `cat`, `sed -n` or `Get-Content`, so their reads can only be counted from the command text.

/// Tools whose every call reads a file.
pub(crate) fn is_read_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "read" | "read_file" | "view_file" | "read_text_file"
    )
}

/// Files named to a command that prints them. A loop counts once, and output sent to a file is not a read.
pub(crate) fn in_command(command: &str) -> u64 {
    count(command, 0)
}

fn count(command: &str, depth: u8) -> u64 {
    simple_commands(command)
        .iter()
        .map(|words| in_simple(words, depth))
        .sum()
}

fn in_simple(words: &[String], depth: u8) -> u64 {
    let start = words.iter().position(|word| {
        let assignment = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        !assignment
            && !matches!(
                word.as_str(),
                "do" | "then" | "else" | "if" | "while" | "!" | "{" | "sudo" | "command" | "time"
            )
    });
    let Some(start) = start else { return 0 };
    let name = words[start]
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let args = &words[start + 1..];
    let operands = |valued: &[&str]| {
        let mut files = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if valued.contains(&arg.to_ascii_lowercase().as_str()) {
                args.next();
            } else if !arg.starts_with('-') {
                files.push(arg);
            }
        }
        files.len() as u64
    };
    match name.trim_end_matches(".exe") {
        "bash" | "sh" | "zsh" | "dash" if depth < 3 => args
            .iter()
            .position(|a| a.starts_with('-') && !a.starts_with("--") && a.ends_with('c'))
            .and_then(|flag| args.get(flag + 1))
            .map_or(0, |script| count(script, depth + 1)),
        "pwsh" | "powershell" if depth < 3 => args
            .iter()
            .position(|a| matches!(a.to_ascii_lowercase().as_str(), "-command" | "-c"))
            .map_or(0, |flag| count(&args[flag + 1..].join(" "), depth + 1)),
        "cat" | "bat" | "nl" | "less" | "more" | "tac" | "type" => operands(&[]),
        "head" | "tail" => operands(&["-n", "-c", "--lines", "--bytes"]),
        "get-content" | "gc" => operands(&[
            "-totalcount",
            "-head",
            "-first",
            "-tail",
            "-last",
            "-encoding",
            "-readcount",
            "-delimiter",
            "-erroraction",
            "-ea",
        ]),
        "sed"
            if args
                .iter()
                .any(|a| a.starts_with("-i") || a.starts_with("--in-place")) =>
        {
            0
        }
        "sed" if args.iter().any(|a| a == "-e" || a == "-f") => operands(&["-e", "-f"]),
        "sed" => operands(&[]).saturating_sub(1),
        "awk" => operands(&["-f", "-v"]).saturating_sub(1),
        _ => 0,
    }
}

/// Splits shell text into the words of each simple command, leaving out commands whose output goes to a file, comments
/// and here-documents. It understands quotes, but not every shell's full grammar.
fn simple_commands(text: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut to_file = false;
    // What the next word is, when it follows a redirection: a file, or the end marker of a here-document.
    let mut target: Option<Target> = None;
    let mut markers: Vec<String> = Vec::new();
    let mut chars = text.chars().peekable();
    macro_rules! end_word {
        () => {
            if let Some(done) = word.take() {
                match target.take() {
                    None => words.push(done),
                    Some(Target::Output) => {
                        to_file |= !matches!(
                            done.to_ascii_lowercase().as_str(),
                            "/dev/null" | "$null" | "/dev/stdout" | "/dev/stderr"
                        )
                    }
                    Some(Target::Ignored) => {}
                    Some(Target::HereDocument) => markers.push(done),
                }
            }
        };
    }
    macro_rules! end_command {
        () => {
            end_word!();
            target = None;
            let done = std::mem::take(&mut words);
            if !done.is_empty() && !std::mem::take(&mut to_file) {
                commands.push(done);
            }
            to_file = false;
        };
    }
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                let open = word.get_or_insert_default();
                while let Some(next) = chars.next() {
                    if next == c {
                        break;
                    }
                    if c == '"' && next == '\\' && matches!(chars.peek(), Some('"' | '\\' | '$')) {
                        open.extend(chars.next());
                    } else {
                        open.push(next);
                    }
                }
            }
            // A backslash is kept unless it escapes something, because Windows paths are full of them.
            '\\' if chars.peek() == Some(&'\n') => {
                chars.next();
            }
            '\\' if matches!(chars.peek(), Some(' ' | '"' | '\'')) => {
                word.get_or_insert_default().extend(chars.next());
            }
            '\n' => {
                end_command!();
                for marker in markers.drain(..) {
                    loop {
                        let line: String = chars.by_ref().take_while(|c| *c != '\n').collect();
                        if line.trim() == marker || chars.peek().is_none() {
                            break;
                        }
                    }
                }
            }
            ';' | '|' | '(' | ')' => {
                end_command!();
            }
            // `2>&1` and `&>` are redirections; any other ampersand separates commands.
            '&' if target.is_some() => word = Some("/dev/stdout".into()),
            '&' if chars.peek() == Some(&'>') => {}
            '&' => {
                end_command!();
            }
            '#' if word.is_none() => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
            }
            '>' => {
                let errors = word.as_deref() == Some("2");
                if word.as_deref().is_some_and(|w| w.parse::<u8>().is_ok()) {
                    word = None;
                }
                end_word!();
                while chars.peek() == Some(&'>') {
                    chars.next();
                }
                target = Some(if errors {
                    Target::Ignored
                } else {
                    Target::Output
                });
            }
            '<' => {
                end_word!();
                let mut arrows = 1;
                while chars.peek() == Some(&'<') {
                    chars.next();
                    arrows += 1;
                }
                if arrows == 2 && chars.peek() == Some(&'-') {
                    chars.next();
                }
                target = Some(if arrows == 2 {
                    Target::HereDocument
                } else {
                    Target::Ignored
                });
            }
            c if c.is_whitespace() => {
                end_word!();
            }
            c => word.get_or_insert_default().push(c),
        }
    }
    end_command!();
    let _ = (target, to_file);
    commands
}

enum Target {
    Output,
    HereDocument,
    Ignored,
}

#[cfg(test)]
mod tests {
    use super::in_command;

    #[test]
    fn counts_files_a_command_prints() {
        for (reads, command) in [
            (1, "cat src/main.rs"),
            (2, "cat a.txt 'b c.txt'"),
            (1, "sed -n '1,200p' src/lib.rs"),
            (1, "sed -n -e 1p -e 5p src/lib.rs"),
            (1, "head -n 40 README.md 2>/dev/null"),
            (1, "nl -ba file.rs | sed -n '10,20p'"),
            (3, "cd app && cat a; tail -5 b || cat c"),
            (1, r#"/bin/bash -lc "sed -n '1,80p' app.py""#),
            (
                1,
                r#""C:\Program Files\PowerShell\7\pwsh.exe" -Command "Get-Content -Path .\a.txt -TotalCount 20""#,
            ),
            (
                1,
                r#""[REDACTED:path] Files\PowerShell\7\pwsh.exe" -Command 'gc [REDACTED:path]'"#,
            ),
            (
                1,
                "Get-Content 'a.log' -Tail 2 -ErrorAction SilentlyContinue",
            ),
            (1, "cat [REDACTED:path]"),
            (1, "for f in a b; do cat $f; done"),
            (1, "LANG=C cat a 2>&1"),
            (1, "awk 'NR<9' notes.md"),
        ] {
            assert_eq!(in_command(command), reads, "{command}");
        }
    }

    #[test]
    fn ignores_commands_that_show_no_file() {
        for command in [
            "",
            "git status && cargo test",
            "rg -n needle src",
            "cargo test | tail -20",
            "sed -i 's/a/b/' file.rs",
            "cat > new.txt <<'EOF'\ncat inside.txt\nEOF",
            "python - <<EOF\ncat inside.txt\nEOF\necho done",
            "cat a.txt > b.txt",
            "echo 'cat a.txt' # cat b.txt",
            "bash script.sh",
            "echo \"unclosed cat a",
        ] {
            assert_eq!(in_command(command), 0, "{command}");
        }
        assert_eq!(in_command("cat <<EOF\ntext\nEOF\ncat a.txt"), 1);
    }
}
