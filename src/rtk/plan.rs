//! Typed execution plan produced by the conservative shell planner.
//!
//! An [`ExecutionPlan`] is pure metadata: it records the original
//! model-supplied command and, for each `&&`-separated segment, which
//! supported Git/Cargo invocation it corresponds to. Planning never launches
//! a process and never rewrites the command into a textual `rtk` form.

use crate::rtk::rewrite;

/// The subset of Git/Cargo commands this slice of the RTK integration can
/// plan and later filter. Anything outside this set yields no plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandKind {
    /// `git status` (any flags).
    GitStatus,
    /// `git log` (any flags).
    GitLog,
    /// `git diff` (any flags).
    GitDiff,
    /// `cargo test` (any flags).
    CargoTest,
    /// `cargo build` (any flags).
    CargoBuild,
    /// `cargo check` (any flags).
    CargoCheck,
    /// `cargo clippy` (any flags).
    CargoClippy,
    /// A command matching an embedded declarative TOML rule.
    TomlRule,
    /// `npm` / `npx` command output.
    Npm,
    /// `tsc` / `npx tsc` diagnostics.
    Tsc,
    /// `pytest` results.
    Pytest,
    /// `mypy` diagnostics.
    Mypy,
    /// `prettier` output.
    Prettier,
    /// `go build` output.
    GoBuild,
    /// `go vet` output.
    GoVet,
    /// `go test` output.
    GoTest,
    /// `ruff check` output.
    RuffCheck,
    /// `ruff format` output.
    RuffFormat,
    /// `pip list` output.
    PipList,
    /// `pip list --outdated` output.
    PipOutdated,
    /// `vitest` / `jest` output.
    Vitest,
    /// `pnpm install` output.
    PnpmInstall,
    /// `jq` JSON output.
    Jq,
    /// `tree` output.
    Tree,
    /// `wc` output.
    Wc,
    /// `ls` output.
    Ls,
    /// `grep` / `rg` / `ag` search output.
    Search,
    /// `git show` output.
    GitShow,
    /// `git branch` output.
    GitBranch,
    /// `git stash list` output.
    GitStashList,
    /// `git worktree list` output.
    GitWorktreeList,
    /// `deno` output.
    Deno,
    /// `next build` output.
    NextBuild,
    /// `ng build` output.
    NgBuild,
    /// `rspec` output.
    Rspec,
    /// `rubocop` output.
    Rubocop,
    /// `dotnet build` output.
    DotnetBuild,
    /// `dotnet test` output.
    DotnetTest,
    /// `mvn` output.
    Mvn,
    /// `gradle` output.
    Gradle,
    /// `phpunit` output.
    Phpunit,
    /// `phpstan` output.
    Phpstan,
    /// `pint` output.
    Pint,
    /// `artisan` output.
    Artisan,
    /// `psql` output.
    Psql,
    /// `aws` output.
    Aws,
    /// `docker ps` output.
    DockerPs,
    /// `docker images` / compose output.
    Docker,
    /// `kubectl` output.
    Kubectl,
    /// `cargo install` output.
    CargoInstall,
    /// `cargo nextest` output.
    CargoNextest,
    /// `sbt test` output.
    SbtTest,
    /// `sbt compile` output.
    SbtCompile,
    /// `eslint` output.
    Eslint,
    /// `gh pr list` output.
    GhPrList,
    /// `gh issue list` output.
    GhIssueList,
    /// `gh run list` output.
    GhRunList,
    /// `gh pr status` output.
    GhStatus,
    /// `glab` output.
    Glab,
    /// `bun install` output.
    BunPkg,
    /// `bun pm ls` output.
    BunPmLs,
    /// `curl` output.
    Curl,
    /// `sqlfluff` output.
    Sqlfluff,
    /// `prisma generate` output.
    PrismaGenerate,
    /// `prisma migrate status` output.
    PrismaMigrateStatus,
    /// `prisma migrate deploy` output.
    PrismaMigrateDeploy,
    /// `prisma db push` output.
    PrismaDbPush,
    /// `uv run` output.
    UvRun,
    /// `wget` output.
    Wget,
    /// `golangci-lint` output.
    GolangciLint,
    /// `playwright test` output.
    PlaywrightTest,
    /// `docker compose ps` output.
    ComposePs,
    /// `docker compose logs` output.
    ComposeLogs,
    /// `docker compose build` output.
    ComposeBuild,
    /// `kubectl get pods` output.
    KubectlPods,
    /// `kubectl get services` output.
    KubectlServices,
    /// `find` output grouped by directory.
    Find,
    /// `diff` output.
    Diff,
    /// `env` output grouped by variable category.
    Env,
    /// `log` file/stdin summary.
    Log,
    /// `ast-grep run` plain output.
    AstGrep,
    /// `nix search` output.
    NixSearch,
    /// `ctest` output.
    Ctest,
    /// `pest` output.
    Pest,
    /// `paratest` output.
    Paratest,
    /// `ecs` (EasyCodingStandard) output.
    Ecs,
    /// `php -l` / `php --syntax-check` output.
    PhpLint,
    /// `rake test` / `rails test` Minitest output.
    Rake,
    /// `gt log` output.
    GtLog,
    /// `oc` (OpenShift CLI) output, sharing the kubectl formatter.
    Oc,
    /// `pnpm list` / `pnpm outdated` JSON output.
    PnpmList,
    /// `php run-tests.php` (.phpt) output.
    Phpt,
}

impl CommandKind {
    /// Stable identifier used in output metadata and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            CommandKind::GitStatus => "git status",
            CommandKind::GitLog => "git log",
            CommandKind::GitDiff => "git diff",
            CommandKind::CargoTest => "cargo test",
            CommandKind::CargoBuild => "cargo build",
            CommandKind::CargoCheck => "cargo check",
            CommandKind::CargoClippy => "cargo clippy",
            CommandKind::TomlRule => "toml rule",
            CommandKind::Npm => "npm",
            CommandKind::Tsc => "tsc",
            CommandKind::Pytest => "pytest",
            CommandKind::Mypy => "mypy",
            CommandKind::Prettier => "prettier",
            CommandKind::GoBuild => "go build",
            CommandKind::GoVet => "go vet",
            CommandKind::GoTest => "go test",
            CommandKind::RuffCheck => "ruff check",
            CommandKind::RuffFormat => "ruff format",
            CommandKind::PipList => "pip list",
            CommandKind::PipOutdated => "pip outdated",
            CommandKind::Vitest => "vitest",
            CommandKind::PnpmInstall => "pnpm install",
            CommandKind::Jq => "jq",
            CommandKind::Tree => "tree",
            CommandKind::Wc => "wc",
            CommandKind::Ls => "ls",
            CommandKind::Search => "search",
            CommandKind::GitShow => "git show",
            CommandKind::GitBranch => "git branch",
            CommandKind::GitStashList => "git stash list",
            CommandKind::GitWorktreeList => "git worktree list",
            CommandKind::Deno => "deno",
            CommandKind::NextBuild => "next build",
            CommandKind::NgBuild => "ng build",
            CommandKind::Rspec => "rspec",
            CommandKind::Rubocop => "rubocop",
            CommandKind::DotnetBuild => "dotnet build",
            CommandKind::DotnetTest => "dotnet test",
            CommandKind::Mvn => "mvn",
            CommandKind::Gradle => "gradle",
            CommandKind::Phpunit => "phpunit",
            CommandKind::Phpstan => "phpstan",
            CommandKind::Pint => "pint",
            CommandKind::Artisan => "artisan",
            CommandKind::Psql => "psql",
            CommandKind::Aws => "aws",
            CommandKind::DockerPs => "docker ps",
            CommandKind::Docker => "docker",
            CommandKind::Kubectl => "kubectl",
            CommandKind::CargoInstall => "cargo install",
            CommandKind::CargoNextest => "cargo nextest",
            CommandKind::SbtTest => "sbt test",
            CommandKind::SbtCompile => "sbt compile",
            CommandKind::Eslint => "eslint",
            CommandKind::GhPrList => "gh pr list",
            CommandKind::GhIssueList => "gh issue list",
            CommandKind::GhRunList => "gh run list",
            CommandKind::GhStatus => "gh status",
            CommandKind::Glab => "glab",
            CommandKind::BunPkg => "bun install",
            CommandKind::BunPmLs => "bun pm ls",
            CommandKind::Curl => "curl",
            CommandKind::Sqlfluff => "sqlfluff",
            CommandKind::PrismaGenerate => "prisma generate",
            CommandKind::PrismaMigrateStatus => "prisma migrate status",
            CommandKind::PrismaMigrateDeploy => "prisma migrate deploy",
            CommandKind::PrismaDbPush => "prisma db push",
            CommandKind::UvRun => "uv run",
            CommandKind::Wget => "wget",
            CommandKind::GolangciLint => "golangci-lint",
            CommandKind::PlaywrightTest => "playwright test",
            CommandKind::ComposePs => "docker compose ps",
            CommandKind::ComposeLogs => "docker compose logs",
            CommandKind::ComposeBuild => "docker compose build",
            CommandKind::KubectlPods => "kubectl pods",
            CommandKind::KubectlServices => "kubectl services",
            CommandKind::Find => "find",
            CommandKind::Diff => "diff",
            CommandKind::Env => "env",
            CommandKind::Log => "log",
            CommandKind::AstGrep => "ast-grep",
            CommandKind::NixSearch => "nix search",
            CommandKind::Ctest => "ctest",
            CommandKind::Pest => "pest",
            CommandKind::Paratest => "paratest",
            CommandKind::Ecs => "ecs",
            CommandKind::PhpLint => "php -l",
            CommandKind::Rake => "rake",
            CommandKind::GtLog => "gt log",
            CommandKind::Oc => "oc",
            CommandKind::PnpmList => "pnpm list",
            CommandKind::Phpt => "phpt",
        }
    }
}

/// One `&&`-separated segment of the original command that was classified
/// into a supported [`CommandKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSegment {
    /// The segment source text, trimmed of surrounding whitespace, with
    /// quotes and escapes preserved exactly as the model supplied them.
    pub source: String,
    /// The classified command identity used to select a filter later.
    pub kind: CommandKind,
    /// The original segment with quotes/escapes preserved for execution.
    pub exec_source: String,
    /// Decoded argv/env for the target program; `adjusted` records only
    /// planner-owned, grammar-checked changes to the original invocation.
    pub args: ExecutionArgs,
}

/// Decoded, pure data describing how one target program will be executed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecutionArgs {
    /// The resolved target program path/name (never an `rtk` executable).
    pub program: String,
    /// Arguments after the program, already decoded from shell quoting.
    pub argv: Vec<String>,
    /// Environment overrides applied to the target process.
    pub env: Vec<(String, String)>,
    /// True when the planner made an attested argv/env adjustment.
    pub adjusted: bool,
    /// Human-readable reason for the adjustment, useful in metadata/tests.
    pub adjustment_reason: Option<String>,
}

/// A fully classified command. `segments` is never empty and covers every
/// `&&`-separated segment of `original` — a single unsupported or ambiguous
/// segment vetoes the whole plan (`None` is returned instead).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPlan {
    /// The original model-supplied command, unchanged.
    pub original: String,
    /// One entry per `&&`-separated segment, in order.
    pub segments: Vec<PlannedSegment>,
    /// The command string that will actually be executed. Equal to `original`
    /// unless an attested per-segment adjustment was applied.
    pub final_command: String,
    /// True when any segment carries an attested argv/env adjustment.
    pub adjusted: bool,
}

/// Re-validate a plan before execution. This is the final safety gate:
/// - no segment may execute an `rtk` binary;
/// - every adjustment must be one of the planner's attested, grammar-checked
///   changes (currently Cargo structured diagnostics);
/// - the final command must not increase Guardian risk over the original.
pub fn validate_plan(plan: &ExecutionPlan) -> Option<ExecutionPlan> {
    if plan.original.trim().is_empty() || plan.final_command.trim().is_empty() {
        return None;
    }
    for segment in &plan.segments {
        let program_base = segment
            .args
            .program
            .rsplit('/')
            .next()
            .unwrap_or(segment.args.program.as_str());
        if program_base == "rtk" {
            return None;
        }
        if segment.args.adjusted
            && !matches!(
                segment.kind,
                CommandKind::CargoBuild
                    | CommandKind::CargoCheck
                    | CommandKind::GhPrList
                    | CommandKind::GhIssueList
                    | CommandKind::GhRunList
                    | CommandKind::Kubectl
                    | CommandKind::KubectlPods
                    | CommandKind::KubectlServices
                    | CommandKind::Glab
                    | CommandKind::Aws
                    | CommandKind::DockerPs
                    | CommandKind::PlaywrightTest
                    | CommandKind::GolangciLint
                    | CommandKind::Pytest
                    | CommandKind::RuffCheck
                    | CommandKind::Sqlfluff
                    | CommandKind::Phpstan
                    | CommandKind::Pint
                    | CommandKind::PnpmList
                    | CommandKind::GoTest
                    | CommandKind::Phpt
                    | CommandKind::DotnetBuild
                    | CommandKind::PipList
                    | CommandKind::PipOutdated
            )
        {
            return None;
        }
        if segment.args.adjusted {
            let has_json = if matches!(
                segment.kind,
                CommandKind::GhPrList | CommandKind::GhIssueList | CommandKind::GhRunList
            ) {
                segment.args.argv.iter().any(|arg| arg == "--json")
            } else if matches!(
                segment.kind,
                CommandKind::Kubectl | CommandKind::KubectlPods | CommandKind::KubectlServices
            ) {
                segment
                    .args
                    .argv
                    .windows(2)
                    .any(|pair| pair[0] == "-o" && pair[1] == "json")
                    || segment
                        .args
                        .argv
                        .iter()
                        .any(|arg| arg == "-o=json" || arg == "--output=json")
            } else if segment.kind == CommandKind::Glab {
                segment
                    .args
                    .argv
                    .iter()
                    .any(|arg| arg == "-F" || arg == "--output")
            } else if segment.kind == CommandKind::DockerPs {
                segment
                    .args
                    .argv
                    .iter()
                    .any(|arg| arg == "--format" || arg.starts_with("--format="))
            } else if segment.kind == CommandKind::PlaywrightTest {
                segment
                    .args
                    .argv
                    .iter()
                    .any(|arg| arg == "--reporter" || arg.starts_with("--reporter="))
            } else if segment.kind == CommandKind::GolangciLint {
                let argv = &segment.args.argv;
                argv.iter().any(|arg| arg == "--out-format=json")
                    || argv
                        .windows(2)
                        .any(|pair| pair[0] == "--out-format" && pair[1] == "json")
                    || argv.iter().any(|arg| arg.starts_with("--output.json.path"))
            } else if segment.kind == CommandKind::Pytest {
                segment
                    .args
                    .argv
                    .iter()
                    .any(|arg| arg == "--tb=short" || arg == "-q")
            } else if segment.kind == CommandKind::RuffCheck {
                segment
                    .args
                    .argv
                    .windows(2)
                    .any(|pair| pair[0] == "--output-format" && pair[1] == "json")
                    || segment
                        .args
                        .argv
                        .iter()
                        .any(|arg| arg == "--output-format=json")
            } else if segment.kind == CommandKind::Sqlfluff {
                segment
                    .args
                    .argv
                    .windows(2)
                    .any(|pair| pair[0] == "--format" && pair[1] == "json")
                    || segment.args.argv.iter().any(|arg| arg == "--format=json")
            } else if segment.kind == CommandKind::Phpstan {
                segment
                    .args
                    .argv
                    .windows(2)
                    .any(|pair| pair[0] == "--error-format" && pair[1] == "json")
                    || segment
                        .args
                        .argv
                        .iter()
                        .any(|arg| arg == "--error-format=json")
            } else if segment.kind == CommandKind::Pint {
                segment.args.argv.iter().any(|arg| arg == "--format=json")
            } else if segment.kind == CommandKind::PnpmList {
                let argv = &segment.args.argv;
                argv.iter().any(|arg| arg == "--json")
                    || argv
                        .windows(2)
                        .any(|pair| pair[0] == "--format" && pair[1] == "json")
                    || argv.iter().any(|arg| arg == "--format=json")
            } else if segment.kind == CommandKind::GoTest {
                segment
                    .args
                    .argv
                    .iter()
                    .any(|arg| arg == "-json" || arg == "--json")
            } else if segment.kind == CommandKind::Phpt {
                segment
                    .args
                    .argv
                    .iter()
                    .any(|arg| arg == "--show-diff" || arg == "--show-all")
            } else if segment.kind == CommandKind::DotnetBuild {
                let argv = &segment.args.argv;
                argv.iter()
                    .any(|arg| arg == "-v:minimal" || arg == "-nologo")
            } else if matches!(
                segment.kind,
                CommandKind::PipList | CommandKind::PipOutdated
            ) {
                let argv = &segment.args.argv;
                argv.iter().any(|arg| {
                    arg == "--format=json"
                        || argv
                            .windows(2)
                            .any(|pair| pair[0] == "--format" && pair[1] == "json")
                })
            } else {
                if segment.kind == CommandKind::Aws {
                    segment
                        .args
                        .argv
                        .iter()
                        .any(|arg| arg == "--output" || arg.starts_with("--output="))
                } else {
                    segment
                        .args
                        .argv
                        .iter()
                        .any(|arg| arg == "--message-format=json")
                }
            };
            if !has_json {
                return None;
            }
        }
    }
    let original_risk = crate::runtime::guardian::classify_risk(&plan.original);
    let final_risk = crate::runtime::guardian::classify_risk(&plan.final_command);
    if final_risk > original_risk {
        return None;
    }
    Some(plan.clone())
}

/// Plans `command`, returning `Some` only when every segment is a supported
/// Git/Cargo invocation joined by `&&` with no unsupported shell constructs.
/// Returns `None` for anything the conservative lexer cannot attest — the
/// caller must then execute the original command unchanged.
pub fn plan(command: &str) -> Option<ExecutionPlan> {
    rewrite::plan(command)
}
