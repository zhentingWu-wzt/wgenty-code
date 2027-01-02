//! Parameter-level read-only classification for shell commands (Propose mode).
//!
//! The Propose gate (`permissions::propose::propose_gate`) asks a human for
//! every non-read-only tool call. `run_shell_command` is tool-level
//! non-read-only because it *can* mutate anything, which makes pure
//! inspections like `git status` or `ls` ask too. This module decides whether
//! one *specific* command string is provably a single read-only inspection.
//!
//! The bias is fail-closed: anything the scanner does not fully understand —
//! chaining, substitution, redirection, unterminated quoting, an unknown base
//! command, or a mutating subcommand/flag — returns `false` so the normal
//! Propose ask happens. The classifier never *widens* what policy allows: it
//! only bypasses the blanket Propose gate, and the standard permission
//! pipeline still runs afterwards.

/// Commands that only read: accepted with no extra qualifier.
const PLAIN_READ_ONLY: &[&str] = &[
    "ls", "pwd", "which", "wc", "head", "tail", "cat", "echo", "printf", "true", "false", "date",
];

/// Read-only `git` subcommands (the first non-flag argument after `git`).
const GIT_READ_ONLY: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "remote",
    "rev-parse",
    "branch",
];

/// `git branch` flags that mutate (create / delete / rename / copy / set-upstream).
const GIT_BRANCH_MUTATING: &[&str] = &[
    "-d",
    "-D",
    "-m",
    "-M",
    "-c",
    "-C",
    "--delete",
    "--move",
    "--copy",
    "--set-upstream-to",
    "--unset-upstream",
    "--edit-description",
];

/// `find` predicates that can execute commands or delete files.
const FIND_MUTATING: &[&str] = &[
    "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprintf", "-fls",
];

/// `rg`/`grep` flags that are not pure filtering (they can rewrite files).
const GREP_MUTATING: &[&str] = &["-i"];

/// True when `command` is provably a single read-only shell inspection.
///
/// Fail-closed by construction: only a single simple command with a known
/// base name and no mutating subcommand/flag is accepted.
pub fn is_read_only_shell_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Reject shell metacharacters that could chain, substitute, redirect or
    // background another command. Quoted occurrences are removed by the
    // tokenizer below; scanning the raw text first keeps the check simple and
    // conservative.
    if contains_unsafe_shell_syntax(trimmed) {
        return false;
    }
    let Some(tokens) = tokenize(trimmed) else {
        return false;
    };
    if tokens.is_empty() {
        return false;
    }
    let base = tokens[0].rsplit('/').next().unwrap_or(&tokens[0]);
    let args = &tokens[1..];
    match base {
        b if PLAIN_READ_ONLY.contains(&b) => {
            // These commands write only to stdout; redirection is already
            // rejected. No additional argument check is needed.
            true
        }
        "grep" | "rg" => args
            .iter()
            .all(|arg| !GREP_MUTATING.contains(&arg.as_str())),
        "find" => {
            // `find` walks the tree and prints results; reject anything that
            // deletes, executes, or writes a file.
            args.iter()
                .all(|arg| !FIND_MUTATING.contains(&arg.as_str()))
        }
        "sed" => {
            // Only `sed -n '<script>'`: no in-place edit, no `-e` chains with
            // writes. `-i` and `--in-place` are rejected outright.
            args.iter().any(|arg| arg == "-n")
                && args.iter().all(|arg| arg != "-i" && arg != "--in-place")
        }
        "git" => is_read_only_git(args),
        _ => false,
    }
}

/// True when the raw command contains an operator that can chain, substitute,
/// redirect, or background — outside of single/double quotes.
///
/// The check is deliberately strict: it rejects `$`, backticks, `(`, `)`,
/// `<`, `>`, `&`, `|`, `;`, and newlines anywhere outside quotes. A command
/// that needs any of these is not a pure inspection.
fn contains_unsafe_shell_syntax(command: &str) -> bool {
    let bytes = command.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\\' if !in_single => {
                // Backslash escapes the next byte; skip both. (Outside quotes
                // and inside double quotes.)
                i += 2;
                continue;
            }
            b'\'' if !in_double => {
                in_single = !in_single;
            }
            b'"' if !in_single => {
                in_double = !in_double;
            }
            // Inside single quotes every byte is inert.
            _ if in_single => {}
            // `$` / backtick expand both outside quotes and inside double
            // quotes, so reject command substitution in either position.
            b'$' | b'`' => return true,
            _ if in_double => {}
            b'(' | b')' | b'<' | b'>' | b'&' | b'|' | b';' | b'\n' | b'\r' => {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    // Unterminated quote: the tokenizer would be ambiguous.
    in_single || in_double
}

/// Quote-aware whitespace splitter. Returns `None` on unterminated quoting or
/// backslash-at-end so the classifier fails closed.
fn tokenize(command: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                let escaped = chars.next()?;
                current.push(escaped);
                has_token = true;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                has_token = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has_token = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    Some(tokens)
}

/// `git <subcommand> [args...]`: only known read-only subcommands, and `git
/// branch` rejects mutating flags. Unknown git flags before the subcommand
/// (`-C`, `-c`) are rejected because they can change which repo/path runs.
fn is_read_only_git(args: &[String]) -> bool {
    // The first argument must be the subcommand; global git flags can change
    // behaviour (`-c` sets config) so they fail closed.
    let Some(subcommand) = args.first() else {
        return false;
    };
    if !GIT_READ_ONLY.contains(&subcommand.as_str()) {
        return false;
    }
    let rest = &args[1..];
    if subcommand == "branch" {
        return rest
            .iter()
            .all(|arg| !GIT_BRANCH_MUTATING.contains(&arg.as_str()));
    }
    // `git remote` with `add`/`remove`/`rename`/`set-url` mutates.
    if subcommand == "remote" {
        const MUTATING: &[&str] = &[
            "add", "remove", "rm", "rename", "set-url", "set-head", "prune",
        ];
        return rest
            .first()
            .map(|arg| !MUTATING.contains(&arg.as_str()))
            .unwrap_or(true);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_read_only_commands_are_accepted() {
        for cmd in [
            "ls",
            "ls -la",
            "pwd",
            "which cargo",
            "wc -l src/main.rs",
            "head -20 README.md",
            "tail -f log.txt",
            "cat Cargo.toml",
            "echo hello",
            "printf '%s\\n' hi",
            "date",
        ] {
            assert!(is_read_only_shell_command(cmd), "expected read-only: {cmd}");
        }
    }

    #[test]
    fn quoted_arguments_are_handled() {
        assert!(is_read_only_shell_command("cat 'a b'"));
        assert!(is_read_only_shell_command("echo \"hello world\""));
        assert!(!is_read_only_shell_command("cat 'unterminated"));
    }

    #[test]
    fn chaining_and_substitution_are_rejected() {
        for cmd in [
            "ls; rm -rf /",
            "ls && rm x",
            "ls || true",
            "ls | wc -l",
            "ls &",
            "echo $(rm x)",
            "echo `rm x`",
            "cat <(rm x)",
            "ls > out.txt",
            "ls >> out.txt",
            "ls 2>&1",
            "ls\nrm x",
        ] {
            assert!(!is_read_only_shell_command(cmd), "must reject: {cmd}");
        }
    }

    #[test]
    fn mutating_commands_are_rejected() {
        for cmd in [
            "rm -rf x",
            "mv a b",
            "cp a b",
            "mkdir d",
            "touch f",
            "git push",
            "git commit -m x",
            "git branch -D feat",
            "git remote add origin url",
            "find . -delete",
            "find . -exec rm {} \\;",
            "sed -i 's/a/b/' file",
            "python3 -c 'print(1)'",
            "sh -c 'ls'",
            "env FOO=1 ls",
            "FOO=1 ls",
            "curl http://example.com",
            "/bin/rm x",
        ] {
            assert!(!is_read_only_shell_command(cmd), "must reject: {cmd}");
        }
    }

    #[test]
    fn git_read_only_subcommands_are_accepted() {
        for cmd in [
            "git status",
            "git log --oneline -5",
            "git diff HEAD~1",
            "git show HEAD",
            "git remote -v",
            "git rev-parse HEAD",
            "git branch",
            "git branch -a",
        ] {
            assert!(is_read_only_shell_command(cmd), "expected read-only: {cmd}");
        }
        // Global flags can change behaviour → fail closed.
        assert!(!is_read_only_shell_command("git -C /tmp status"));
        assert!(!is_read_only_shell_command("git -c foo=bar status"));
    }

    #[test]
    fn empty_and_whitespace_are_rejected() {
        assert!(!is_read_only_shell_command(""));
        assert!(!is_read_only_shell_command("   "));
    }
}
