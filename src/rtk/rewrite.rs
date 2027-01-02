//! Conservative shell planner adapted from the Apache-2.0 RTK `discover`
//! module (`src/discover/lexer.rs`, `src/discover/rules.rs`).
//!
//! The planner never launches a process and never emits a textual `rtk`
//! command; it returns typed metadata ([`crate::rtk::plan::ExecutionPlan`])
//! describing which segments of a shell command are supported Git/Cargo
//! invocations. Unsupported or ambiguous constructs yield `None` so the
//! caller can execute the original command unchanged.

pub use crate::rtk::plan::{CommandKind, ExecutionPlan, PlannedSegment};

/// Token shapes the conservative lexer recognizes. Adapted from the
/// Apache-2.0 RTK `discover::lexer` token kinds, reduced to what this slice
/// needs: words, the `&&` operator, pipes, and file redirects.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    /// A word boundary token: any contiguous run of unquoted, unescaped
    /// non-whitespace, non-operator characters. Quotes are kept verbatim in
    /// the value.
    Arg,
    /// A `&&` sequence occurring outside quotes.
    Operator,
    /// `|` or `|&` outside quotes — unsupported in this slice.
    Pipe,
    /// A file redirect such as `>`, `>>`, `2>`, `<`, `2>&1` — unsupported
    /// in this slice.
    Redirect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    kind: TokenKind,
    value: String,
}

/// Applies one character's effect on quote state, mirroring bash: only the
/// quote character that opened a span can close it. Adapted from RTK's
/// `discover::lexer::advance_quote_state`.
fn advance_quote_state(quote: Option<char>, c: char) -> Option<char> {
    match (quote, c) {
        (None, '\'' | '"') => Some(c),
        (Some(q), c) if c == q => None,
        (q, _) => q,
    }
}

/// Bash's default `$IFS` is exactly space/tab/newline — not Rust's
/// `char::is_whitespace()`. Mirrors RTK's
/// `discover::lexer::is_word_boundary_whitespace`.
fn is_word_boundary_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

/// Conservative single-pass tokenizer over the byte stream of `input`.
///
/// Returns `None` — vetoing the entire plan — the moment it sees any
/// construct this slice cannot attest: heredocs, command substitution
/// (`$(...)` or backticks), arithmetic expansion (`$((...))`), background
/// `&`, grouping or globbing shell characters, semicolon/`||` operators, or
/// unbalanced quotes. Pipes and file redirects are tokenized (so their
/// presence can veto planning) rather than silently passed through.
fn tokenize(input: &str) -> Option<Vec<Token>> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut i = 0;

    macro_rules! flush {
        () => {
            if !current.is_empty() {
                tokens.push(Token {
                    kind: TokenKind::Arg,
                    value: std::mem::take(&mut current),
                });
            }
        };
    }

    while i < bytes.len() {
        let b = bytes[i];
        // A backslash outside single quotes escapes the next byte; keep both
        // verbatim so the segment source round-trips.
        if b == b'\\' && quote != Some('\'') {
            if i + 1 >= bytes.len() {
                // Trailing backslash with nothing to escape: cannot attest.
                return None;
            }
            current.push('\\');
            current.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if quote.is_none() {
            match b {
                b if is_word_boundary_whitespace(b as char) => {
                    flush!();
                    i += 1;
                    continue;
                }
                b'&' => {
                    flush!();
                    if bytes.get(i + 1) == Some(&b'&') {
                        tokens.push(Token {
                            kind: TokenKind::Operator,
                            value: "&&".to_string(),
                        });
                        i += 2;
                    } else {
                        // Background `&` is unsupported in this slice.
                        return None;
                    }
                    continue;
                }
                b'|' => {
                    flush!();
                    let value = if bytes.get(i + 1) == Some(&b'|') {
                        "||"
                    } else if bytes.get(i + 1) == Some(&b'&') {
                        "|&"
                    } else {
                        "|"
                    };
                    tokens.push(Token {
                        kind: TokenKind::Pipe,
                        value: value.to_string(),
                    });
                    i += value.len();
                    continue;
                }
                b';' => {
                    // `;`, `;;`, `;&`, `;;&` terminators are unsupported in
                    // this slice.
                    return None;
                }
                b'>' => {
                    flush!();
                    let value = if bytes.get(i + 1) == Some(&b'>') {
                        ">>"
                    } else if bytes.get(i + 1) == Some(&b'&') {
                        ">&"
                    } else {
                        ">"
                    };
                    tokens.push(Token {
                        kind: TokenKind::Redirect,
                        value: value.to_string(),
                    });
                    i += value.len();
                    continue;
                }
                b'<' => {
                    // `<`, `<<`, `<<<`, and heredocs: all file/stdin
                    // redirects; veto outright (heredoc bodies span lines
                    // this lexer does not model).
                    return None;
                }
                b'$' => {
                    let next = bytes.get(i + 1);
                    if next == Some(&b'(') || next == Some(&b'{') || next == Some(&b'`') {
                        // Command substitution, arithmetic expansion, and
                        // parameter expansion cannot be attested here.
                        return None;
                    }
                }
                b'`' => {
                    // Backtick command substitution.
                    return None;
                }
                b'(' | b')' | b'{' | b'}' | b'*' | b'?' | b'[' | b']' => {
                    // Grouping, subshells, brace expansion, and globbing are
                    // shellisms this slice does not model.
                    return None;
                }
                _ => {}
            }
        }
        if b == b'\'' || b == b'"' {
            quote = advance_quote_state(quote, b as char);
        }
        current.push(b as char);
        i += 1;
    }
    flush!();
    if quote.is_some() {
        // Unbalanced quotes: cannot attest the intended word boundaries.
        return None;
    }
    Some(tokens)
}

/// Classifies one already-lexed segment into a [`CommandKind`], adapted from
/// the pattern rules of RTK's Apache-2.0 `discover::rules`. Plain and
/// path-qualified `git`/`cargo` invocations are recognized by basename;
/// global options and env-prefix assignments still veto.
fn classify(tokens: &[Token]) -> Option<CommandKind> {
    let mut args = tokens.iter();
    let first = args.next()?;
    if first.kind != TokenKind::Arg {
        return None;
    }
    let program = first.value.rsplit('/').next().unwrap_or(&first.value);
    let kind = match program {
        // Never plan a textual `rtk` command; the native planner emits typed
        // metadata only.
        "rtk" => return None,
        "git" => match args.next().map(|t| (t.kind.clone(), t.value.as_str()))? {
            (TokenKind::Arg, "status") => CommandKind::GitStatus,
            (TokenKind::Arg, "log") => CommandKind::GitLog,
            (TokenKind::Arg, "diff") => CommandKind::GitDiff,
            (TokenKind::Arg, "show") => CommandKind::GitShow,
            (TokenKind::Arg, "branch") => CommandKind::GitBranch,
            (TokenKind::Arg, "stash") => match args.next().map(|t| t.value.as_str()) {
                Some("list") => CommandKind::GitStashList,
                _ => return None,
            },
            (TokenKind::Arg, "worktree") => match args.next().map(|t| t.value.as_str()) {
                Some("list") => CommandKind::GitWorktreeList,
                _ => return None,
            },
            _ => return None,
        },
        "cargo" => match args.next().map(|t| (t.kind.clone(), t.value.as_str()))? {
            (TokenKind::Arg, "test") => CommandKind::CargoTest,
            (TokenKind::Arg, "build") => CommandKind::CargoBuild,
            (TokenKind::Arg, "check") => CommandKind::CargoCheck,
            (TokenKind::Arg, "clippy") => CommandKind::CargoClippy,
            (TokenKind::Arg, "install") => CommandKind::CargoInstall,
            (TokenKind::Arg, "nextest") => CommandKind::CargoNextest,
            _ => return None,
        },
        "npm" => CommandKind::Npm,
        "npx" => match args.next().map(|t| (t.kind.clone(), t.value.as_str())) {
            Some((TokenKind::Arg, "tsc")) => CommandKind::Tsc,
            Some((TokenKind::Arg, "pytest")) => CommandKind::Pytest,
            Some((TokenKind::Arg, "mypy")) => CommandKind::Mypy,
            Some((TokenKind::Arg, "prettier")) => CommandKind::Prettier,
            Some((TokenKind::Arg, "eslint" | "biome" | "lint")) => CommandKind::Eslint,
            _ => CommandKind::Npm,
        },
        // `npx`-style runners: classify by the tool they launch, else treat as
        // the package manager they belong to.
        "bunx" | "pnpx" => match args.next().map(|t| t.value.as_str()) {
            Some("tsc") => CommandKind::Tsc,
            Some("prettier") => CommandKind::Prettier,
            Some("pytest") => CommandKind::Pytest,
            Some("mypy") => CommandKind::Mypy,
            Some("eslint" | "biome" | "lint") => CommandKind::Eslint,
            _ => CommandKind::Npm,
        },
        // `biome check` / `biome lint` emit the linter JSON shape; `biome format`
        // and other subcommands do not, so only the check family is classified.
        "biome" => match args.next().map(|t| t.value.as_str()) {
            Some("check" | "lint") => CommandKind::Eslint,
            _ => return None,
        },
        // `lint <linter> ...` is RTK's generic linter entry point.
        "lint" => match args.next().map(|t| t.value.as_str()) {
            Some("eslint" | "biome" | "lint") => CommandKind::Eslint,
            _ => return None,
        },
        "tsc" => CommandKind::Tsc,
        "pytest" => CommandKind::Pytest,
        "mypy" => CommandKind::Mypy,
        "prettier" => CommandKind::Prettier,
        "go" => match args.next().map(|t| (t.kind.clone(), t.value.as_str()))? {
            (TokenKind::Arg, "build") => CommandKind::GoBuild,
            (TokenKind::Arg, "vet") => CommandKind::GoVet,
            (TokenKind::Arg, "test") => CommandKind::GoTest,
            _ => return None,
        },
        "ruff" => match args.next().map(|t| (t.kind.clone(), t.value.as_str())) {
            Some((TokenKind::Arg, "format")) => CommandKind::RuffFormat,
            Some((TokenKind::Arg, "check")) => CommandKind::RuffCheck,
            _ => CommandKind::RuffCheck,
        },
        "pip" | "pip3" | "uv" => {
            let program_for_pip_uv = program;
            let sub = args.next().map(|t| t.value.as_str()).unwrap_or("");
            match sub {
                "list" => {
                    if args.any(|t| t.value == "--outdated") {
                        CommandKind::PipOutdated
                    } else {
                        CommandKind::PipList
                    }
                }
                "run" if program_for_pip_uv == "uv" => CommandKind::UvRun,
                "pip" => {
                    let pip_sub = args.next().map(|t| t.value.as_str()).unwrap_or("");
                    if pip_sub == "list" {
                        if args.any(|t| t.value == "--outdated") {
                            CommandKind::PipOutdated
                        } else {
                            CommandKind::PipList
                        }
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        "vitest" | "jest" => CommandKind::Vitest,
        "pnpm" => match args.next().map(|t| t.value.as_str()) {
            Some("install") | Some("i") | None => CommandKind::PnpmInstall,
            Some("list" | "ls" | "outdated") => CommandKind::PnpmList,
            Some("exec" | "dlx") => match args.next().map(|t| t.value.as_str()) {
                Some("eslint" | "biome" | "lint") => CommandKind::Eslint,
                Some("tsc") => CommandKind::Tsc,
                Some("prettier") => CommandKind::Prettier,
                Some("pytest") => CommandKind::Pytest,
                Some("mypy") => CommandKind::Mypy,
                _ => return None,
            },
            _ => return None,
        },
        "jq" => CommandKind::Jq,
        "tree" => CommandKind::Tree,
        "wc" => CommandKind::Wc,
        "ls" => CommandKind::Ls,
        "grep" | "rg" | "ag" => CommandKind::Search,
        "deno" => CommandKind::Deno,
        "next" => match args.next().map(|t| t.value.as_str()) {
            Some("build") => CommandKind::NextBuild,
            _ => return None,
        },
        "ng" => match args.next().map(|t| t.value.as_str()) {
            Some("build") => CommandKind::NgBuild,
            _ => return None,
        },
        "rspec" => CommandKind::Rspec,
        "rubocop" => CommandKind::Rubocop,
        "dotnet" => match args.next().map(|t| t.value.as_str()) {
            Some("build") => CommandKind::DotnetBuild,
            Some("test") | Some("run") => CommandKind::DotnetTest,
            _ => return None,
        },
        "mvn" => CommandKind::Mvn,
        "mvnw" | "mvnd" => CommandKind::Mvn,
        "gradle" | "gradlew" => CommandKind::Gradle,
        "phpunit" => CommandKind::Phpunit,
        "pest" => CommandKind::Pest,
        "paratest" => CommandKind::Paratest,
        "ecs" => CommandKind::Ecs,
        "rake" => CommandKind::Rake,
        "phpstan" => CommandKind::Phpstan,
        "pint" => CommandKind::Pint,
        "artisan" => CommandKind::Artisan,
        "php" => {
            let rest: Vec<&str> = args.clone().map(|t| t.value.as_str()).collect();
            let first = rest.first().copied();
            if first == Some("artisan") {
                CommandKind::Artisan
            } else if first == Some("run-tests.php") {
                CommandKind::Phpt
            } else if first.is_none() {
                CommandKind::Phpstan
            } else if rest
                .iter()
                .any(|arg| *arg == "-l" || *arg == "--syntax-check")
            {
                CommandKind::PhpLint
            } else {
                return None;
            }
        }
        "psql" => CommandKind::Psql,
        "aws" => CommandKind::Aws,
        "docker" => match args.next().map(|t| t.value.as_str()) {
            Some("ps") => CommandKind::DockerPs,
            Some("compose") => match args.next().map(|t| t.value.as_str()) {
                Some("ps") => CommandKind::ComposePs,
                Some("logs") => CommandKind::ComposeLogs,
                Some("build") => CommandKind::ComposeBuild,
                _ => return None,
            },
            Some("images") | Some("build") | Some("logs") => CommandKind::Docker,
            None => return None,
            _ => return None,
        },
        "kubectl" | "oc" => match args.next().map(|t| t.value.as_str()) {
            Some("get") => match args.next().map(|t| t.value.as_str()) {
                Some("pods" | "pod" | "po") => CommandKind::KubectlPods,
                Some("services" | "service" | "svc") => CommandKind::KubectlServices,
                _ if program == "oc" => CommandKind::Oc,
                _ => CommandKind::Kubectl,
            },
            _ if program == "oc" => CommandKind::Oc,
            _ => CommandKind::Kubectl,
        },
        "find" => CommandKind::Find,
        "env" => CommandKind::Env,
        "diff" => CommandKind::Diff,
        "ast-grep" => match args.next().map(|t| t.value.as_str()) {
            Some("run") => CommandKind::AstGrep,
            _ => return None,
        },
        "nix" => match args.next().map(|t| t.value.as_str()) {
            Some("search") => CommandKind::NixSearch,
            _ => return None,
        },
        "ctest" => CommandKind::Ctest,
        "gt" => match args.next().map(|t| t.value.as_str()) {
            Some("log") => CommandKind::GtLog,
            _ => return None,
        },
        "rails" => CommandKind::Rake,
        "bundle" => match args.next().map(|t| t.value.as_str()) {
            Some("exec") => match args.next().map(|t| t.value.as_str()) {
                Some("rspec") => CommandKind::Rspec,
                Some("rubocop") => CommandKind::Rubocop,
                Some("rake" | "rails") => CommandKind::Rake,
                _ => return None,
            },
            _ => return None,
        },
        "python" | "python3" => match args.next().map(|t| t.value.as_str()) {
            Some("-m") => match args.next().map(|t| t.value.as_str()) {
                Some("pytest") => CommandKind::Pytest,
                Some("mypy") => CommandKind::Mypy,
                _ => return None,
            },
            _ => return None,
        },
        "sbt" => match args.next().map(|t| t.value.as_str()) {
            None => CommandKind::SbtTest,
            Some("compile") => CommandKind::SbtCompile,
            Some(task)
                if task == "test" || task.ends_with("/test") || task.contains("testOnly") =>
            {
                CommandKind::SbtTest
            }
            _ => return None,
        },
        "eslint" => CommandKind::Eslint,
        "gh" => {
            let group = args.next().map(|t| t.value.as_str()).unwrap_or("");
            let action = args.next().map(|t| t.value.as_str()).unwrap_or("");
            match (group, action) {
                ("pr", "list") => CommandKind::GhPrList,
                ("issue", "list") => CommandKind::GhIssueList,
                ("run", "list") => CommandKind::GhRunList,
                ("pr", "status") | ("pr", "checks") | ("run", "view") => CommandKind::GhStatus,
                ("pr", "view") => CommandKind::GhPrList,
                ("issue", "view") => CommandKind::GhIssueList,
                _ => return None,
            }
        }
        "glab" => CommandKind::Glab,
        "bun" => match args.next().map(|t| t.value.as_str()) {
            Some("pm") => match args.next().map(|t| t.value.as_str()) {
                Some("ls") => CommandKind::BunPmLs,
                _ => return None,
            },
            Some("install" | "add" | "remove") | None => CommandKind::BunPkg,
            _ => return None,
        },
        "curl" => CommandKind::Curl,
        "wget" => CommandKind::Wget,
        "golangci-lint" | "golangci" => CommandKind::GolangciLint,
        "playwright" => match args.next().map(|t| t.value.as_str()) {
            None => CommandKind::PlaywrightTest,
            Some("test") => CommandKind::PlaywrightTest,
            _ => return None,
        },
        "sqlfluff" => CommandKind::Sqlfluff,
        "prisma" => match args.next().map(|t| t.value.as_str()) {
            Some("generate") => CommandKind::PrismaGenerate,
            Some("migrate") => match args.next().map(|t| t.value.as_str()) {
                Some("status") => CommandKind::PrismaMigrateStatus,
                Some("deploy") => CommandKind::PrismaMigrateDeploy,
                _ => return None,
            },
            Some("db") => match args.next().map(|t| t.value.as_str()) {
                Some("push") => CommandKind::PrismaDbPush,
                _ => return None,
            },
            _ => return None,
        },

        _ => {
            let source = match tokens.first() {
                Some(first) if tokens.len() > 1 => {
                    let rest = tokens[1..]
                        .iter()
                        .map(|token| token.value.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let base = first.value.rsplit('/').next().unwrap_or(&first.value);
                    format!("{base} {rest}")
                }
                Some(first) => first
                    .value
                    .rsplit('/')
                    .next()
                    .unwrap_or(&first.value)
                    .to_string(),
                None => return None,
            };
            if crate::rtk::toml::find_matching(&source).is_some() {
                CommandKind::TomlRule
            } else {
                return None;
            }
        }
    };

    // Any remaining token that is not a plain word (pipe, redirect) vetoes.
    if args.any(|t| t.kind != TokenKind::Arg) {
        return None;
    }
    Some(kind)
}

/// Plans `command` per [`crate::rtk::plan::plan`].
pub(crate) fn plan(command: &str) -> Option<ExecutionPlan> {
    let original = command.to_string();
    let tokens = tokenize(command)?;

    // Split tokens into segments on `&&`; pipes, redirects, and any other
    // non-word token inside a segment veto it in `classify`. A leading,
    // trailing, or doubled operator produces an empty segment, which also
    // vetoes the plan.
    let mut segments: Vec<PlannedSegment> = Vec::new();
    let mut current: Vec<&Token> = Vec::new();
    let mut flush_segment = |current: &mut Vec<&Token>| -> Option<()> {
        if current.is_empty() {
            return None;
        }
        let kind = classify_slice(current)?;
        let args = build_execution_args(current, kind)?;
        let mut source = current
            .iter()
            .map(|t| t.value.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if kind == CommandKind::TomlRule {
            if let Some(first) = current.first() {
                let base = first.value.rsplit('/').next().unwrap_or(&first.value);
                source = source.replacen(&first.value, base, 1);
            }
        }
        let raw_exec_source = current
            .iter()
            .map(|token| token.value.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let exec_source = if args.adjusted {
            render_exec_source(&args)
        } else {
            raw_exec_source
        };
        segments.push(PlannedSegment {
            source,
            kind,
            exec_source,
            args,
        });
        current.clear();
        Some(())
    };

    for token in &tokens {
        match token.kind {
            TokenKind::Operator => flush_segment(&mut current)?,
            _ => current.push(token),
        }
    }
    flush_segment(&mut current)?;

    if segments.is_empty() {
        return None;
    }
    let adjusted = segments.iter().any(|segment| segment.args.adjusted);
    let final_command = if adjusted {
        segments
            .iter()
            .map(|segment| segment.exec_source.as_str())
            .collect::<Vec<_>>()
            .join(" && ")
    } else {
        original.clone()
    };
    Some(ExecutionPlan {
        original,
        segments,
        final_command,
        adjusted,
    })
}

fn classify_slice(tokens: &[&Token]) -> Option<CommandKind> {
    let owned: Vec<Token> = tokens.iter().map(|t| (*t).clone()).collect();
    classify(&owned)
}

/// Decode one shell word's quoting/escapes into an argv value.
///
/// The conservative lexer has already rejected substitutions and other
/// unattestable constructs, so only single/double quotes and backslash
/// escapes need to be removed here.
fn decode_word(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut quote: Option<char> = None;
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '\'' | '"') => quote = Some(ch),
            (Some(q), c) if c == q => quote = None,
            (None, '\\') => {
                out.push(chars.next()?);
            }
            (Some('\''), '\\') => {
                out.push('\\');
            }
            (_, c) => out.push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    Some(out)
}

fn build_execution_args(
    current: &[&Token],
    kind: CommandKind,
) -> Option<crate::rtk::plan::ExecutionArgs> {
    let first = current.first()?;
    let program = decode_word(&first.value)?;
    let mut argv = current
        .iter()
        .skip(1)
        .map(|token| decode_word(&token.value))
        .collect::<Option<Vec<_>>>()?;
    let mut adjusted = false;
    let mut adjustment_reason = None;

    // Structured Cargo diagnostics are the first attested argument-plan rule.
    // It is safe: it only asks Cargo for machine-readable diagnostics, and the
    // planner rejects invocations that already specify a conflicting
    // message-format.
    if matches!(kind, CommandKind::CargoBuild | CommandKind::CargoCheck) {
        let has_message_format = argv
            .iter()
            .any(|arg| arg == "--message-format" || arg.starts_with("--message-format="));
        if !has_message_format {
            // `cargo build --message-format=json` / `cargo check ...`; the
            // planner only accepts the subcommand as argv[0], so insert after
            // it rather than before the Cargo subcommand.
            let insert_at = 1.min(argv.len());
            argv.insert(insert_at, "--message-format=json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured cargo diagnostics".to_string());
        }
    }

    if matches!(
        kind,
        CommandKind::GhPrList | CommandKind::GhIssueList | CommandKind::GhRunList
    ) {
        let has_custom_output = argv.iter().any(|arg| {
            arg == "--json"
                || arg == "--jq"
                || arg == "--template"
                || arg == "--web"
                || arg.starts_with("--json=")
        });
        if !has_custom_output {
            let fields = match kind {
                CommandKind::GhPrList => "number,title,state,author",
                CommandKind::GhIssueList => "number,title,state",
                _ => "databaseId,name,status,conclusion",
            };
            argv.push("--json".to_string());
            argv.push(fields.to_string());
            adjusted = true;
            adjustment_reason = Some("structured gh list output".to_string());
        }
    }

    // kubectl get/output: add `-o json` only when no output format is already
    // requested and the verb is read-only (`get`).
    if matches!(
        kind,
        CommandKind::Kubectl | CommandKind::KubectlPods | CommandKind::KubectlServices
    ) {
        let has_output = argv
            .iter()
            .any(|arg| arg == "-o" || arg.starts_with("--output") || arg.starts_with("-o="));
        let is_read_only_get = matches!(
            kind,
            CommandKind::KubectlPods | CommandKind::KubectlServices
        ) || argv.first().map(String::as_str) == Some("get");
        if !has_output && is_read_only_get {
            argv.push("-o".to_string());
            argv.push("json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured kubectl output".to_string());
        }
    }

    // glab list commands: request JSON only when the user didn't specify a
    // format.
    if kind == CommandKind::Glab {
        let has_output = argv
            .iter()
            .any(|arg| arg == "-F" || arg == "--output" || arg.starts_with("--output="));
        let is_list = argv.iter().any(|arg| arg == "list");
        if !has_output && is_list {
            argv.push("-F".to_string());
            argv.push("json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured glab list output".to_string());
        }
    }

    // aws CLI: request JSON output by default unless user supplied --output.
    if kind == CommandKind::Aws {
        let has_output = argv
            .iter()
            .any(|arg| arg == "--output" || arg.starts_with("--output="));
        if !has_output {
            argv.push("--output".to_string());
            argv.push("json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured aws output".to_string());
        }
    }

    // `docker ps`: request JSON lines only when the user did not choose --format.
    if kind == CommandKind::DockerPs {
        let has_format = argv
            .iter()
            .any(|arg| arg == "--format" || arg.starts_with("--format="));
        if !has_format {
            argv.push("--format".to_string());
            argv.push("json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured docker ps output".to_string());
        }
    }

    // `playwright test`: request JSON reporter only when the user did not
    // pick a reporter and did not ask for a non-run mode.
    if kind == CommandKind::PlaywrightTest {
        let has_reporter = argv
            .iter()
            .any(|arg| arg == "--reporter" || arg.starts_with("--reporter="));
        let has_list = argv.iter().any(|arg| arg == "--list");
        if !has_reporter && !has_list {
            argv.push("--reporter=json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured playwright output".to_string());
        }
    }

    // `golangci-lint run`: request JSON output to stdout unless the user
    // already configured any output sink. Two spellings: 2.x uses
    // `--output.json.path stdouts`; 1.x uses `--out-format=json`.
    if kind == CommandKind::GolangciLint {
        let has_output = argv.iter().any(|arg| {
            arg == "--output.json.path"
                || arg.starts_with("--output.json.path=")
                || arg == "--out-format"
                || arg.starts_with("--out-format=")
                || arg.starts_with("--output.")
        });
        if !has_output {
            let insert_at = if argv.first().map(String::as_str) == Some("run") {
                1
            } else {
                0
            };
            argv.insert(insert_at, "--out-format=json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured golangci-lint output".to_string());
        }
    }

    // `pytest`: short tracebacks, quiet mode, and xfail/xpass summary unless
    // the user already chose those flags.
    if kind == CommandKind::Pytest {
        let has_flag = |short: &str, long: &str| {
            argv.iter().any(|arg| {
                arg == short
                    || arg == long
                    || arg.starts_with(&format!("{long}="))
                    || (short == "-r" && arg.starts_with("-r") && arg.len() > 2)
            })
        };
        let has_tb = argv
            .iter()
            .any(|arg| arg == "--tb" || arg.starts_with("--tb="));
        let mut injected = Vec::new();
        if !has_tb {
            injected.push("--tb=short".to_string());
        }
        if !has_flag("-q", "--quiet") {
            injected.push("-q".to_string());
        }
        if !has_flag("-r", "--report-chars") {
            injected.push("-rxX".to_string());
        }
        if !injected.is_empty() {
            argv.extend(injected);
            adjusted = true;
            adjustment_reason = Some("compact pytest output".to_string());
        }
    }

    // `ruff check`: request JSON output unless the user set a format.
    if kind == CommandKind::RuffCheck {
        let has_format = argv
            .iter()
            .any(|arg| arg == "--output-format" || arg.starts_with("--output-format="));
        if !has_format {
            argv.push("--output-format".to_string());
            argv.push("json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured ruff output".to_string());
        }
    }

    // `sqlfluff lint`: request JSON output unless the user set a format.
    if kind == CommandKind::Sqlfluff {
        let has_format = argv.iter().any(|arg| {
            arg == "--format"
                || arg == "-f"
                || arg.starts_with("--format=")
                || arg.starts_with("-f=")
        });
        let is_lint = argv.first().map(String::as_str) == Some("lint") || argv.is_empty();
        if is_lint && !has_format {
            let insert_at = if argv.first().map(String::as_str) == Some("lint") {
                1
            } else {
                0
            };
            argv.insert(insert_at, "--format".to_string());
            argv.insert(insert_at + 1, "json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured sqlfluff output".to_string());
        }
    }

    // `phpstan analyse`: request JSON error format unless the user chose one.
    if kind == CommandKind::Phpstan {
        let has_format = argv
            .iter()
            .any(|arg| arg == "--error-format" || arg.starts_with("--error-format="));
        let is_analyse = argv.iter().any(|arg| arg == "analyse" || arg == "analyze");
        if is_analyse && !has_format {
            argv.push("--error-format".to_string());
            argv.push("json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured phpstan output".to_string());
        }
    }

    // `pint`: request JSON report unless the user chose a format or is only
    // asking for help/version.
    if kind == CommandKind::Pint {
        let has_format = argv
            .iter()
            .any(|arg| arg == "--format" || arg.starts_with("--format="));
        let is_utility = argv
            .first()
            .is_some_and(|arg| matches!(arg.as_str(), "--version" | "-V" | "--help" | "-h"));
        if !has_format && !is_utility {
            argv.insert(0, "--format=json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured pint output".to_string());
        }
    }

    // `pnpm list` / `pnpm outdated`: request JSON output unless already asked.
    // `list` accepts `--json`; `outdated` uses `--format json`.
    if kind == CommandKind::PnpmList {
        let is_outdated = argv.first().map(String::as_str) == Some("outdated");
        let has_json = argv.iter().any(|arg| arg == "--json")
            || argv
                .windows(2)
                .any(|pair| pair[0] == "--format" && pair[1] == "json")
            || argv.iter().any(|arg| arg == "--format=json");
        if !has_json {
            if is_outdated {
                argv.push("--format".to_string());
                argv.push("json".to_string());
            } else {
                argv.push("--json".to_string());
            }
            adjusted = true;
            adjustment_reason = Some("structured pnpm output".to_string());
        }
    }

    // `go test`: request JSON event stream unless the user already asked for
    // `-json` (or a benchmark, whose output shape is unstable under `-json`).
    if kind == CommandKind::GoTest {
        let has_json = argv.iter().any(|arg| arg == "-json" || arg == "--json");
        let has_bench = argv
            .iter()
            .any(|arg| arg == "-bench" || arg.starts_with("-bench="));
        if !has_json && !has_bench {
            argv.push("-json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured go test events".to_string());
        }
    }

    // `php run-tests.php`: request failure diffs unless the user already asked
    // for them (`--show-diff`/`--show-all`).
    if kind == CommandKind::Phpt {
        let has_show_diff = argv
            .iter()
            .any(|arg| arg == "--show-diff" || arg == "--show-all");
        if !has_show_diff {
            argv.push("--show-diff".to_string());
            adjusted = true;
            adjustment_reason = Some("phpt failure diffs".to_string());
        }
    }

    // `dotnet build`: quiet MSBuild banner noise unless the user chose
    // verbosity/nologo.
    if kind == CommandKind::DotnetBuild {
        let has_verbosity = argv.iter().any(|arg| {
            arg == "-v"
                || arg == "--verbosity"
                || arg.starts_with("-v:")
                || arg.starts_with("-v=")
                || arg.starts_with("--verbosity")
                || arg.starts_with("/v:")
        });
        let has_nologo = argv
            .iter()
            .any(|arg| arg == "-nologo" || arg == "--nologo" || arg == "/nologo");
        if !has_verbosity {
            argv.push("-v:minimal".to_string());
        }
        if !has_nologo {
            argv.push("-nologo".to_string());
        }
        if !has_verbosity || !has_nologo {
            adjusted = true;
            adjustment_reason = Some("compact dotnet build output".to_string());
        }
    }

    // `pip list` / `uv pip list` (and `--outdated`): request JSON output unless
    // the user chose a `--format` already.
    if matches!(kind, CommandKind::PipList | CommandKind::PipOutdated) {
        let has_format = argv.iter().any(|arg| {
            arg == "--format"
                || arg.starts_with("--format=")
                || arg == "-f"
                || arg.starts_with("-f=")
        });
        if !has_format {
            argv.push("--format=json".to_string());
            adjusted = true;
            adjustment_reason = Some("structured pip inventory".to_string());
        }
    }

    Some(crate::rtk::plan::ExecutionArgs {
        program,
        argv,
        env: Vec::new(),
        adjusted,
        adjustment_reason,
    })
}

fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '_' | '-' | '.' | '/' | ':' | '+' | '=' | ',')
        })
    {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

fn render_exec_source(args: &crate::rtk::plan::ExecutionArgs) -> String {
    let mut parts = vec![shell_quote(&args.program)];
    parts.extend(args.argv.iter().map(|arg| shell_quote(arg)));
    parts.join(" ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn plan_of(command: &str) -> ExecutionPlan {
        plan(command).unwrap_or_else(|| panic!("expected a plan for: {command}"))
    }

    fn kinds(plan: &ExecutionPlan) -> Vec<CommandKind> {
        plan.segments.iter().map(|s| s.kind).collect()
    }

    #[test]
    fn plans_git_status() {
        let p = plan_of("git status");
        assert_eq!(p.original, "git status");
        assert_eq!(kinds(&p), [CommandKind::GitStatus]);
        assert_eq!(p.segments[0].source, "git status");
    }

    #[test]
    fn plans_git_status_with_flags() {
        let p = plan_of("git status --short --branch");
        assert_eq!(kinds(&p), [CommandKind::GitStatus]);
        assert_eq!(p.segments[0].source, "git status --short --branch");
    }

    #[test]
    fn plans_git_log_with_count() {
        let p = plan_of("git log -n 3");
        assert_eq!(kinds(&p), [CommandKind::GitLog]);
        assert_eq!(p.segments[0].source, "git log -n 3");
    }

    #[test]
    fn plans_git_diff_cached() {
        let p = plan_of("git diff --cached");
        assert_eq!(kinds(&p), [CommandKind::GitDiff]);
        assert_eq!(p.segments[0].source, "git diff --cached");
    }

    #[test]
    fn plans_cargo_test() {
        let p = plan_of("cargo test");
        assert_eq!(kinds(&p), [CommandKind::CargoTest]);
    }

    #[test]
    fn plans_cargo_build_release() {
        let p = plan_of("cargo build --release");
        assert_eq!(kinds(&p), [CommandKind::CargoBuild]);
        assert!(p.adjusted);
        assert_eq!(p.segments[0].args.argv[0], "build");
        assert!(p.segments[0]
            .args
            .argv
            .iter()
            .any(|arg| arg == "--message-format=json"));
        assert_eq!(
            p.final_command,
            "cargo build --message-format=json --release"
        );
    }

    #[test]
    fn plans_cargo_check() {
        let p = plan_of("cargo check");
        assert_eq!(kinds(&p), [CommandKind::CargoCheck]);
        assert_eq!(p.final_command, "cargo check --message-format=json");
    }

    #[test]
    fn does_not_duplicate_existing_message_format() {
        let p = plan_of("cargo build --message-format=short");
        assert!(!p.adjusted);
        assert_eq!(p.final_command, "cargo build --message-format=short");
    }

    #[test]
    fn validate_plan_rejects_rtk_program_and_risk_increase() {
        let p = plan_of("cargo build");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let mut forged = p.clone();
        forged.segments[0].args.program = "rtk".to_string();
        assert!(crate::rtk::plan::validate_plan(&forged).is_none());
        let mut risky = p.clone();
        risky.original = "git status".to_string();
        risky.final_command = "rm -rf /".to_string();
        assert!(crate::rtk::plan::validate_plan(&risky).is_none());
    }

    #[test]
    fn quoted_cargo_arguments_round_trip_into_exec_plan() {
        let p = plan_of("cargo build --features \"a b\"");
        assert_eq!(p.segments[0].args.argv[0], "build");
        assert!(p.segments[0].args.argv.contains(&"a b".to_string()));
        assert!(p.final_command.contains("--message-format=json"));
    }

    #[test]
    fn plans_cargo_clippy() {
        let p = plan_of("cargo clippy");
        assert_eq!(kinds(&p), [CommandKind::CargoClippy]);
    }

    #[test]
    fn plans_commands_backed_by_embedded_toml_rules() {
        let p = plan_of("make all");
        assert_eq!(kinds(&p), [CommandKind::TomlRule]);
        let p = plan_of("terraform plan");
        assert_eq!(kinds(&p), [CommandKind::TomlRule]);
        let p = plan_of("/usr/bin/make all");
        assert_eq!(kinds(&p), [CommandKind::TomlRule]);
        assert_eq!(p.segments[0].source, "make all");
    }

    #[test]
    fn plans_language_filters_and_rejects_unrelated_subcommands() {
        assert_eq!(kinds(&plan_of("npm run build")), [CommandKind::Npm]);
        assert_eq!(kinds(&plan_of("npx tsc --noEmit")), [CommandKind::Tsc]);
        assert_eq!(kinds(&plan_of("pytest -q")), [CommandKind::Pytest]);
        assert_eq!(kinds(&plan_of("mypy src")), [CommandKind::Mypy]);
        assert_eq!(
            kinds(&plan_of("prettier --check .")),
            [CommandKind::Prettier]
        );
        assert_eq!(kinds(&plan_of("go build ./...")), [CommandKind::GoBuild]);
        assert_eq!(kinds(&plan_of("go vet ./...")), [CommandKind::GoVet]);
        assert_eq!(kinds(&plan_of("go test ./...")), [CommandKind::GoTest]);
        assert_eq!(kinds(&plan_of("ruff check .")), [CommandKind::RuffCheck]);
        assert_eq!(kinds(&plan_of("ruff format .")), [CommandKind::RuffFormat]);
        assert_eq!(kinds(&plan_of("pip list")), [CommandKind::PipList]);
        assert_eq!(
            kinds(&plan_of("pip list --outdated")),
            [CommandKind::PipOutdated]
        );
        assert_eq!(kinds(&plan_of("vitest run")), [CommandKind::Vitest]);
        assert_eq!(kinds(&plan_of("pnpm install")), [CommandKind::PnpmInstall]);
        assert_eq!(kinds(&plan_of("jq . data.json")), [CommandKind::Jq]);
        assert_eq!(kinds(&plan_of("tree src")), [CommandKind::Tree]);
        assert_eq!(kinds(&plan_of("wc -l src/main.rs")), [CommandKind::Wc]);
        assert_eq!(kinds(&plan_of("ls -la src")), [CommandKind::Ls]);
        assert_eq!(kinds(&plan_of("rg foo src")), [CommandKind::Search]);
        assert_eq!(kinds(&plan_of("git show HEAD")), [CommandKind::GitShow]);
        assert_eq!(kinds(&plan_of("git branch -a")), [CommandKind::GitBranch]);
        assert_eq!(
            kinds(&plan_of("git stash list")),
            [CommandKind::GitStashList]
        );
        assert_eq!(
            kinds(&plan_of("git worktree list")),
            [CommandKind::GitWorktreeList]
        );
        assert_eq!(
            kinds(&plan_of("cargo install ripgrep")),
            [CommandKind::CargoInstall]
        );
        assert_eq!(
            kinds(&plan_of("cargo nextest run")),
            [CommandKind::CargoNextest]
        );
        assert_eq!(kinds(&plan_of("deno test")), [CommandKind::Deno]);
        assert_eq!(kinds(&plan_of("next build")), [CommandKind::NextBuild]);
        assert_eq!(kinds(&plan_of("ng build")), [CommandKind::NgBuild]);
        assert_eq!(kinds(&plan_of("rspec spec")), [CommandKind::Rspec]);
        assert_eq!(kinds(&plan_of("rubocop app")), [CommandKind::Rubocop]);
        assert_eq!(
            kinds(&plan_of("dotnet build app.csproj")),
            [CommandKind::DotnetBuild]
        );
        assert_eq!(kinds(&plan_of("dotnet test")), [CommandKind::DotnetTest]);
        assert_eq!(kinds(&plan_of("mvn test")), [CommandKind::Mvn]);
        assert_eq!(kinds(&plan_of("gradle build")), [CommandKind::Gradle]);
        assert_eq!(kinds(&plan_of("phpunit")), [CommandKind::Phpunit]);
        assert_eq!(kinds(&plan_of("phpstan analyse")), [CommandKind::Phpstan]);
        assert_eq!(kinds(&plan_of("pint")), [CommandKind::Pint]);
        assert_eq!(kinds(&plan_of("php artisan test")), [CommandKind::Artisan]);
        assert_eq!(kinds(&plan_of("psql -c 'select 1'")), [CommandKind::Psql]);
        assert_eq!(kinds(&plan_of("aws s3 ls")), [CommandKind::Aws]);
        assert_eq!(kinds(&plan_of("docker ps -a")), [CommandKind::DockerPs]);
        assert_eq!(kinds(&plan_of("docker images")), [CommandKind::Docker]);
        assert_eq!(
            kinds(&plan_of("kubectl get pods")),
            [CommandKind::KubectlPods]
        );
        assert_eq!(
            kinds(&plan_of("kubectl get services")),
            [CommandKind::KubectlServices]
        );
        assert_eq!(kinds(&plan_of("sbt test")), [CommandKind::SbtTest]);
        assert_eq!(kinds(&plan_of("sbt compile")), [CommandKind::SbtCompile]);
        assert_eq!(kinds(&plan_of("eslint src")), [CommandKind::Eslint]);
        assert_eq!(
            kinds(&plan_of("gh pr list --json number,title,state,author")),
            [CommandKind::GhPrList]
        );
        let injected = plan_of("gh pr list");
        assert!(injected.adjusted);
        assert_eq!(
            injected.final_command,
            "gh pr list --json number,title,state,author"
        );
        let custom = plan_of("gh pr list --json number,title");
        assert!(!custom.adjusted);
        assert_eq!(custom.final_command, "gh pr list --json number,title");
        let jq = plan_of("gh pr list --jq .title");
        assert!(!jq.adjusted);
        assert_eq!(
            kinds(&plan_of("gh issue list --json number,title,state")),
            [CommandKind::GhIssueList]
        );
        assert_eq!(
            kinds(&plan_of(
                "gh run list --json databaseId,name,status,conclusion"
            )),
            [CommandKind::GhRunList]
        );
        assert_eq!(kinds(&plan_of("gh pr status")), [CommandKind::GhStatus]);
        assert_eq!(kinds(&plan_of("glab mr list")), [CommandKind::Glab]);
        assert_eq!(kinds(&plan_of("bun install")), [CommandKind::BunPkg]);
        assert_eq!(kinds(&plan_of("bun pm ls")), [CommandKind::BunPmLs]);
        assert_eq!(
            kinds(&plan_of("curl https://example.com")),
            [CommandKind::Curl]
        );
        assert_eq!(kinds(&plan_of("sqlfluff lint")), [CommandKind::Sqlfluff]);
        assert_eq!(
            kinds(&plan_of("prisma generate")),
            [CommandKind::PrismaGenerate]
        );
        assert_eq!(
            kinds(&plan_of("prisma migrate status")),
            [CommandKind::PrismaMigrateStatus]
        );
        assert_eq!(
            kinds(&plan_of("prisma migrate deploy")),
            [CommandKind::PrismaMigrateDeploy]
        );
        assert_eq!(
            kinds(&plan_of("prisma db push")),
            [CommandKind::PrismaDbPush]
        );
        assert_eq!(kinds(&plan_of("uv run pytest")), [CommandKind::UvRun]);
        assert_eq!(
            kinds(&plan_of("wget https://example.com/f.zip")),
            [CommandKind::Wget]
        );
        assert_eq!(
            kinds(&plan_of("golangci-lint run")),
            [CommandKind::GolangciLint]
        );
        assert_eq!(
            kinds(&plan_of("playwright test")),
            [CommandKind::PlaywrightTest]
        );
        let playwright = plan_of("playwright test");
        assert!(playwright.adjusted);
        assert!(playwright.final_command.contains("--reporter=json"));
        let custom_reporter = plan_of("playwright test --reporter=line");
        assert!(!custom_reporter.adjusted);
        let kubectl = plan_of("kubectl get pods");
        assert!(kubectl.adjusted);
        assert_eq!(kubectl.final_command, "kubectl get pods -o json");
        let kubectl_custom = plan_of("kubectl get pods -o wide");
        assert!(!kubectl_custom.adjusted);
        let glab = plan_of("glab mr list");
        assert!(glab.adjusted);
        assert_eq!(glab.final_command, "glab mr list -F json");
        let aws = plan_of("aws s3 ls");
        assert!(aws.adjusted);
        assert_eq!(aws.final_command, "aws s3 ls --output json");
        let docker = plan_of("docker ps -a");
        assert!(docker.adjusted);
        assert_eq!(docker.final_command, "docker ps -a --format json");
        let docker_custom = plan_of("docker ps --format table");
        assert!(!docker_custom.adjusted);
        assert!(plan("go run .").is_none());
    }

    #[test]
    fn plans_independent_and_segments() {
        let p = plan_of("git status && cargo test");
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[0].kind, CommandKind::GitStatus);
        assert_eq!(p.segments[1].kind, CommandKind::CargoTest);
        assert_eq!(p.segments[0].source, "git status");
        assert_eq!(p.segments[1].source, "cargo test");
    }

    #[test]
    fn plans_many_segments() {
        let p = plan_of("cargo check && git diff --cached && cargo clippy");
        assert_eq!(
            kinds(&p),
            [
                CommandKind::CargoCheck,
                CommandKind::GitDiff,
                CommandKind::CargoClippy,
            ]
        );
    }

    #[test]
    fn plans_segments_around_quoted_operators() {
        let p = plan_of("cargo test --filter \"a && b\" && cargo check");
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[0].kind, CommandKind::CargoTest);
        assert_eq!(p.segments[1].kind, CommandKind::CargoCheck);
    }

    #[test]
    fn rejects_empty_and_blank_input() {
        assert!(plan("").is_none());
        assert!(plan("   \t  ").is_none());
    }

    #[test]
    fn rejects_rtk_prefixed_commands() {
        // The planner must never emit or accept textual `rtk` commands.
        assert!(plan("rtk git status").is_none());
        assert!(plan("rtk rewrite \"git status\"").is_none());
    }

    #[test]
    fn rejects_heredocs() {
        assert!(plan("cat <<EOF\ngit status\nEOF").is_none());
        assert!(plan("cargo test <<EOF").is_none());
    }

    #[test]
    fn rejects_command_substitution() {
        assert!(plan("git status $(printf hidden)").is_none());
        assert!(plan("echo `git status`").is_none());
    }

    #[test]
    fn rejects_arithmetic_expansion() {
        assert!(plan("git status && echo $((1 + 2))").is_none());
    }

    #[test]
    fn rejects_file_redirects() {
        assert!(plan("git status > out.txt").is_none());
        assert!(plan("cargo test 2>&1").is_none());
        assert!(plan("cargo build --release >> build.log").is_none());
    }

    #[test]
    fn rejects_unknown_commands() {
        assert!(plan("htop").is_none());
        assert!(plan("makefile-extra").is_none());
        assert!(plan("git push origin main").is_none());
    }

    #[test]
    fn rejects_pipelines_in_first_slice() {
        assert!(plan("cargo test 2>&1 | tail -20").is_none());
        assert!(plan("git log --oneline | head -5").is_none());
    }

    #[test]
    fn rejects_unsupported_operators() {
        assert!(plan("git status || cargo test").is_none());
        assert!(plan("git status; cargo test").is_none());
        assert!(plan("git status &").is_none());
        assert!(plan("(git status)").is_none());
    }

    #[test]
    fn rejects_unbalanced_quotes() {
        assert!(plan("git status \"unclosed").is_none());
        assert!(plan("git status 'unclosed").is_none());
    }

    #[test]
    fn rejects_mixed_known_and_unknown_segments() {
        // One unknown segment must veto the whole plan so nothing is
        // partially rewritten.
        assert!(plan("git status && echo done").is_none());
        assert!(plan("echo start && cargo test").is_none());
    }

    #[test]
    fn rejects_trailing_and_leading_operators() {
        assert!(plan("git status &&").is_none());
        assert!(plan("&& git status").is_none());
        assert!(plan("git status && && cargo test").is_none());
    }

    #[test]
    fn rejects_env_prefix_assignments() {
        assert!(plan("FOO=bar cargo test").is_none());
    }

    #[test]
    fn rejects_path_qualified_git() {
        // A path-qualified `git` still resolves to the same program and is
        // planned; arbitrary path-qualified programs remain rejected.
        assert!(plan("/usr/bin/git status").is_some());
        assert!(plan("/usr/bin/unknown status").is_none());
    }

    #[test]
    fn rejects_git_global_options() {
        // `git -C path status` changes semantics; defer in this slice.
        assert!(plan("git -C /tmp status").is_none());
    }

    #[test]
    fn plans_new_system_and_ecosystem_filters() {
        assert_eq!(kinds(&plan_of("find . -name '*.rs'")), [CommandKind::Find]);
        assert_eq!(kinds(&plan_of("env")), [CommandKind::Env]);
        assert_eq!(kinds(&plan_of("diff a b")), [CommandKind::Diff]);
        assert_eq!(
            kinds(&plan_of("ast-grep run -p foo src")),
            [CommandKind::AstGrep]
        );
        assert!(plan("ast-grep scan").is_none());
        assert_eq!(
            kinds(&plan_of("nix search nixpkgs hello")),
            [CommandKind::NixSearch]
        );
        assert_eq!(
            kinds(&plan_of("ctest --output-on-failure")),
            [CommandKind::Ctest]
        );
        assert_eq!(kinds(&plan_of("pest")), [CommandKind::Pest]);
        assert_eq!(kinds(&plan_of("paratest")), [CommandKind::Paratest]);
        assert_eq!(kinds(&plan_of("ecs check src")), [CommandKind::Ecs]);
        assert_eq!(
            kinds(&plan_of("php -l app/Foo.php")),
            [CommandKind::PhpLint]
        );
        assert_eq!(kinds(&plan_of("rake test")), [CommandKind::Rake]);
        assert_eq!(kinds(&plan_of("rails test")), [CommandKind::Rake]);
        assert_eq!(
            kinds(&plan_of("bundle exec rspec spec/")),
            [CommandKind::Rspec]
        );
        assert_eq!(
            kinds(&plan_of("bundle exec rubocop app/")),
            [CommandKind::Rubocop]
        );
        assert_eq!(kinds(&plan_of("gt log")), [CommandKind::GtLog]);
        assert!(plan("gt submit").is_none());
    }

    #[test]
    fn plans_prefixed_and_path_qualified_variants() {
        assert_eq!(kinds(&plan_of("./gradlew build")), [CommandKind::Gradle]);
        assert_eq!(kinds(&plan_of("./mvnw package")), [CommandKind::Mvn]);
        assert_eq!(kinds(&plan_of("mvnd test")), [CommandKind::Mvn]);
        assert_eq!(
            kinds(&plan_of("python3 -m pytest tests/")),
            [CommandKind::Pytest]
        );
        assert_eq!(kinds(&plan_of("python -m mypy pkg")), [CommandKind::Mypy]);
        assert_eq!(kinds(&plan_of("pip3 list")), [CommandKind::PipList]);
        assert_eq!(kinds(&plan_of("oc get pods")), [CommandKind::KubectlPods]);
        assert_eq!(kinds(&plan_of("oc logs pod/api")), [CommandKind::Oc]);
        assert_eq!(kinds(&plan_of("bunx eslint src")), [CommandKind::Eslint]);
        assert_eq!(kinds(&plan_of("pnpx tsc --noEmit")), [CommandKind::Tsc]);
        assert_eq!(kinds(&plan_of("biome check .")), [CommandKind::Eslint]);
        assert_eq!(kinds(&plan_of("lint eslint src")), [CommandKind::Eslint]);
        assert_eq!(
            kinds(&plan_of("pnpm exec eslint src")),
            [CommandKind::Eslint]
        );
        assert_eq!(kinds(&plan_of("npx biome check")), [CommandKind::Eslint]);
        assert_eq!(
            kinds(&plan_of("golangci run ./...")),
            [CommandKind::GolangciLint]
        );
    }

    #[test]
    fn injects_structured_flags_for_new_tools() {
        let p = plan_of("golangci-lint run ./...");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "golangci-lint run --out-format=json ./...");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        // Existing output configuration vetoes injection.
        let p = plan_of("golangci-lint run --out-format=json ./...");
        assert!(!p.adjusted);
        let p = plan_of("golangci-lint run --output.json.path stdout ./...");
        assert!(!p.adjusted);

        let p = plan_of("pytest tests/");
        assert!(p.adjusted);
        assert!(p.segments[0].args.argv.contains(&"--tb=short".to_string()));
        assert!(p.segments[0].args.argv.contains(&"-q".to_string()));
        assert!(p.segments[0].args.argv.contains(&"-rxX".to_string()));
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("pytest -q --tb=long tests/");
        // `-rxX` is still injected because the user did not pick a report flag.
        assert!(p.adjusted);
        assert!(!p.segments[0].args.argv.contains(&"--tb=short".to_string()));
        assert!(p.segments[0].args.argv.contains(&"-rxX".to_string()));
        let p = plan_of("pytest -q --tb=long -rxX tests/");
        assert!(!p.adjusted);

        let p = plan_of("ruff check .");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "ruff check . --output-format json");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("ruff check --output-format concise .");
        assert!(!p.adjusted);
        let p = plan_of("ruff format .");
        assert!(!p.adjusted);

        let p = plan_of("sqlfluff lint models/");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "sqlfluff lint --format json models/");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("sqlfluff lint --format human models/");
        assert!(!p.adjusted);
        let p = plan_of("sqlfluff fix models/");
        assert!(!p.adjusted);

        let p = plan_of("phpstan analyse src");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "phpstan analyse src --error-format json");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("phpstan analyse --error-format=table src");
        assert!(!p.adjusted);
        let p = plan_of("phpstan --version");
        assert_eq!(kinds(&p), [CommandKind::Phpstan]);
        assert!(!p.adjusted);

        let p = plan_of("pint app/");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "pint --format=json app/");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("pint --format=txt app/");
        assert!(!p.adjusted);
        let p = plan_of("pint --version");
        assert!(!p.adjusted);

        let p = plan_of("pnpm list");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "pnpm list --json");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("pnpm list --json");
        assert!(!p.adjusted);
        let p = plan_of("pnpm install");
        assert!(!p.adjusted);
    }

    #[test]
    fn injects_go_test_json_and_phpt_show_diff() {
        let p = plan_of("go test ./...");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "go test ./... -json");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("go test -json ./...");
        assert!(!p.adjusted);
        let p = plan_of("go test -bench=. ./...");
        assert!(!p.adjusted);

        let p = plan_of("php run-tests.php tests/");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "php run-tests.php tests/ --show-diff");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("php run-tests.php --show-diff");
        assert!(!p.adjusted);
        let p = plan_of("php run-tests.php --show-all");
        assert!(!p.adjusted);
    }

    #[test]
    fn injects_dotnet_build_quiet_flags() {
        let p = plan_of("dotnet build MyApp.sln");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "dotnet build MyApp.sln -v:minimal -nologo");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());

        // Existing verbosity / nologo flags veto the corresponding injection.
        let p = plan_of("dotnet build -v:detailed");
        assert!(p.adjusted);
        assert!(p.segments[0].args.argv.contains(&"-nologo".to_string()));
        assert!(!p.segments[0].args.argv.contains(&"-v:minimal".to_string()));
        let p = plan_of("dotnet build -v:detailed -nologo");
        assert!(!p.adjusted);

        // `dotnet test` plans are unchanged (no output-flag injection).
        let p = plan_of("dotnet test");
        assert!(!p.adjusted);
        assert_eq!(p.final_command, "dotnet test");
    }

    #[test]
    fn injects_pip_json_format() {
        let p = plan_of("pip list");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "pip list --format=json");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("pip list --outdated");
        assert!(p.adjusted);
        assert!(p.segments[0]
            .args
            .argv
            .contains(&"--format=json".to_string()));
        let p = plan_of("pip list --format=columns");
        assert!(!p.adjusted);
        let p = plan_of("uv pip list");
        assert!(p.adjusted);
        assert_eq!(p.final_command, "uv pip list --format=json");
        assert!(crate::rtk::plan::validate_plan(&p).is_some());
        let p = plan_of("pip3 list");
        assert!(p.adjusted);
    }
}
