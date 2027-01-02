//! Result envelope shared by the native RTK filter and execution layers.

use crate::rtk::filters::{
    cargo as cargo_filter, ecosystem as ecosystem_filter, git as git_filter, lang as lang_filter,
    system as system_filter,
};
use crate::rtk::plan::CommandKind;
use crate::rtk::toml::{self, CompiledFilter};
use serde::{Deserialize, Serialize};

/// Captured output from a command or a native tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

impl RawCommandOutput {
    pub fn new(stdout: impl Into<String>, stderr: impl Into<String>, exit_code: i32) -> Self {
        Self {
            stdout: stdout.into(),
            stderr: stderr.into(),
            exit_code,
        }
    }

    pub fn combined(&self) -> String {
        if self.stderr.trim().is_empty() {
            return self.stdout.clone();
        }
        if self.stdout.trim().is_empty() {
            return self.stderr.clone();
        }
        if self.stdout.ends_with('\n') {
            format!("{}{}", self.stdout, self.stderr)
        } else {
            format!("{}\n{}", self.stdout, self.stderr)
        }
    }
}

/// A candidate compact representation. `elided` is true when the candidate
/// omitted substantive content relative to the raw output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredOutput {
    pub content: String,
    pub filter: String,
    pub raw_bytes: usize,
    pub filtered_bytes: usize,
    pub elided: bool,
}

impl FilteredOutput {
    pub fn new(
        content: impl Into<String>,
        filter: impl Into<String>,
        raw_bytes: usize,
        elided: bool,
    ) -> Self {
        let content = content.into();
        Self {
            filtered_bytes: content.len(),
            content,
            filter: filter.into(),
            raw_bytes,
            elided,
        }
    }
}

/// Filter a captured command output for the given planned kind.
///
/// Pure function: no process launch, file I/O, or global state. Returning
/// `None` tells the caller to keep the original output.
pub fn filter(
    kind: CommandKind,
    plan_source: &str,
    raw: &RawCommandOutput,
) -> Option<FilteredOutput> {
    let input = raw.combined();
    if input.trim().is_empty() {
        return None;
    }
    if matches!(
        kind,
        CommandKind::GitStatus | CommandKind::GitLog | CommandKind::GitDiff
    ) && (raw.stdout.trim().is_empty() || !raw.stderr.trim().is_empty())
    {
        return None;
    }
    // Stdout-only parsers must not drop stderr diagnostics; fall back to the
    // original combined output when stderr carries anything.
    if matches!(
        kind,
        CommandKind::Find
            | CommandKind::Diff
            | CommandKind::Env
            | CommandKind::Log
            | CommandKind::AstGrep
            | CommandKind::NixSearch
    ) && !raw.stderr.trim().is_empty()
    {
        return None;
    }
    let filtered = match kind {
        CommandKind::GitStatus => {
            if raw.stdout.contains("##") || raw.stdout.contains("Changes to be committed") {
                git_filter::format_status_output(&raw.stdout)
            } else {
                git_filter::filter_status_with_args(&raw.stdout)
            }
        }
        CommandKind::GitLog => git_filter::filter_log_output(&raw.stdout, 10, false, false),
        CommandKind::GitDiff => git_filter::compact_diff(&raw.stdout, 200),
        CommandKind::CargoTest => cargo_filter::filter_cargo_test(&input),
        CommandKind::CargoBuild => cargo_filter::filter_cargo_build(&input, "build", raw.exit_code),
        CommandKind::CargoCheck => cargo_filter::filter_cargo_build(&input, "check", raw.exit_code),
        CommandKind::CargoClippy => cargo_filter::filter_cargo_clippy(&input, raw.exit_code),
        CommandKind::TomlRule => return None,
        CommandKind::Npm => lang_filter::filter_npm_output(&input),
        CommandKind::Tsc => lang_filter::filter_tsc_output(&input),
        CommandKind::Pytest => lang_filter::filter_pytest_output(&input),
        CommandKind::Mypy => lang_filter::filter_mypy_output(&input),
        CommandKind::Prettier => lang_filter::filter_prettier_output(&input),
        CommandKind::GoBuild => lang_filter::filter_go_build_output(&input),
        CommandKind::GoVet => lang_filter::filter_go_vet_output(&input),
        CommandKind::GoTest => lang_filter::filter_go_test_output(&input),
        CommandKind::RuffCheck => lang_filter::filter_ruff_check_output(&input),
        CommandKind::RuffFormat => lang_filter::filter_ruff_format_output(&input),
        CommandKind::PipList => {
            if raw.stdout.trim_start().starts_with('[') {
                lang_filter::filter_pip_list_json(&raw.stdout)
            } else {
                lang_filter::filter_pip_list_text(&input)
            }
        }
        CommandKind::PipOutdated => {
            if raw.stdout.trim_start().starts_with('[') {
                lang_filter::filter_pip_outdated_json(&raw.stdout)
            } else {
                lang_filter::filter_pip_list_text(&input)
            }
        }
        CommandKind::Vitest => lang_filter::filter_vitest_output(&input),
        CommandKind::PnpmInstall => {
            if raw.exit_code != 0 {
                lang_filter::filter_pnpm_failure_output(&input)
            } else {
                lang_filter::filter_pnpm_install_output(&input)
            }
        }
        CommandKind::Jq => system_filter::filter_jq_output(plan_source, &input),
        CommandKind::Tree => system_filter::filter_tree_output(&input),
        CommandKind::Wc => system_filter::filter_wc_output(plan_source, &input),
        CommandKind::Ls => system_filter::filter_ls_output(plan_source, &input),
        CommandKind::Search => system_filter::filter_search_output(&input, 100, 25),
        CommandKind::GitShow => {
            if !raw.stderr.trim().is_empty() || raw.stdout.trim().is_empty() {
                return None;
            }
            git_filter::filter_show_output(&raw.stdout, 200)
        }
        CommandKind::GitBranch | CommandKind::GitStashList | CommandKind::GitWorktreeList => {
            if !raw.stderr.trim().is_empty() || raw.stdout.trim().is_empty() {
                return None;
            }
            match kind {
                CommandKind::GitBranch => git_filter::filter_branch_output(&raw.stdout),
                CommandKind::GitStashList => git_filter::filter_stash_list_output(&raw.stdout),
                _ => git_filter::filter_worktree_list_output(&raw.stdout),
            }
        }
        CommandKind::Deno => lang_filter::filter_deno_output(&input),
        CommandKind::NextBuild => lang_filter::filter_next_build_output(&input),
        CommandKind::NgBuild => lang_filter::filter_ng_build_output(&input),
        CommandKind::Rspec => lang_filter::filter_rspec_output(&input),
        CommandKind::Rubocop => lang_filter::filter_rubocop_output(&input),
        CommandKind::DotnetBuild => ecosystem_filter::filter_dotnet_build_output(&input),
        CommandKind::DotnetTest => ecosystem_filter::filter_dotnet_test_output(&input),
        CommandKind::Mvn => ecosystem_filter::filter_mvn_output(&input),
        CommandKind::Gradle => ecosystem_filter::filter_gradle_output(&input),
        CommandKind::Phpunit => ecosystem_filter::filter_phpunit_output(&input),
        CommandKind::Phpstan => ecosystem_filter::filter_phpstan_output(&input),
        CommandKind::Pint => ecosystem_filter::filter_pint_output(&input),
        CommandKind::Artisan => ecosystem_filter::filter_artisan_output(&input),
        CommandKind::Psql => ecosystem_filter::filter_psql_output(&input),
        CommandKind::Aws => ecosystem_filter::filter_aws_json_output(&input),
        CommandKind::DockerPs => ecosystem_filter::filter_docker_ps_output(&input),
        CommandKind::Docker => ecosystem_filter::filter_docker_ps_output(&input),
        CommandKind::Kubectl => ecosystem_filter::filter_kubectl_output(&input),
        CommandKind::ComposePs => ecosystem_filter::filter_compose_ps(&input),
        CommandKind::ComposeLogs => ecosystem_filter::filter_compose_logs(&input),
        CommandKind::ComposeBuild => ecosystem_filter::filter_compose_build(&input),
        CommandKind::KubectlPods => ecosystem_filter::filter_kubectl_pods(&raw.stdout),
        CommandKind::KubectlServices => ecosystem_filter::filter_kubectl_services(&raw.stdout),
        CommandKind::CargoInstall => cargo_filter::filter_cargo_install(&input),
        CommandKind::CargoNextest => cargo_filter::filter_cargo_nextest(&input),
        CommandKind::SbtTest => ecosystem_filter::filter_sbt_test_output(&input),
        CommandKind::SbtCompile => ecosystem_filter::filter_sbt_compile_output(&input),
        CommandKind::Eslint => ecosystem_filter::filter_eslint_json(&input),
        CommandKind::GhPrList => ecosystem_filter::filter_gh_pr_list(&raw.stdout),
        CommandKind::GhIssueList => ecosystem_filter::filter_gh_issue_list(&raw.stdout),
        CommandKind::GhRunList => ecosystem_filter::filter_gh_run_list(&raw.stdout),
        CommandKind::GhStatus => ecosystem_filter::filter_gh_status_output(&input),
        CommandKind::Glab => ecosystem_filter::filter_glab_list_output(&input),
        CommandKind::BunPkg => ecosystem_filter::filter_bun_pkg(&input),
        CommandKind::BunPmLs => ecosystem_filter::filter_bun_pm_ls(&input),
        CommandKind::Curl => ecosystem_filter::filter_curl_output(&input),
        CommandKind::Sqlfluff => ecosystem_filter::filter_sqlfluff_lint_json(&input),
        CommandKind::PrismaGenerate => ecosystem_filter::filter_prisma_generate(&input),
        CommandKind::PrismaMigrateStatus => ecosystem_filter::filter_prisma_migrate_status(&input),
        CommandKind::PrismaMigrateDeploy => ecosystem_filter::filter_prisma_migrate_deploy(&input),
        CommandKind::PrismaDbPush => ecosystem_filter::filter_prisma_db_push(&input),
        CommandKind::UvRun => ecosystem_filter::filter_uv_run_output(&input, raw.exit_code),
        CommandKind::Wget => ecosystem_filter::filter_wget_output(&input),
        CommandKind::GolangciLint => ecosystem_filter::filter_golangci_json(&input),
        CommandKind::PlaywrightTest => ecosystem_filter::filter_playwright_json(&raw.stdout),
        CommandKind::Find => system_filter::filter_find_output(&raw.stdout, 50),
        CommandKind::Diff => system_filter::filter_diff_output(&input),
        CommandKind::Env => system_filter::filter_env_output(&raw.stdout),
        CommandKind::Log => system_filter::filter_log_output(&input),
        CommandKind::AstGrep => system_filter::filter_ast_grep_output(&raw.stdout, 5, 50),
        CommandKind::NixSearch => system_filter::filter_nix_search_output(&raw.stdout, 20),
        CommandKind::Ctest => ecosystem_filter::filter_ctest_output(&input),
        CommandKind::Pest | CommandKind::Paratest => {
            ecosystem_filter::filter_php_test_runner_output(&input)
        }
        CommandKind::Ecs => ecosystem_filter::filter_ecs_output(&input),
        CommandKind::PhpLint => ecosystem_filter::filter_php_lint_output(&input),
        CommandKind::Rake => ecosystem_filter::filter_rake_minitest_output(&input),
        CommandKind::GtLog => ecosystem_filter::filter_gt_log_output(&input),
        CommandKind::Oc => ecosystem_filter::filter_kubectl_output(&input),
        CommandKind::PnpmList => lang_filter::filter_pnpm_list_json(&input),
        CommandKind::Phpt => ecosystem_filter::filter_phpt_output(&input),
    };
    if filtered.trim().is_empty() {
        return None;
    }
    if filtered.len() >= input.len() {
        return None;
    }
    let elided = output_elides_information(kind, &input, &filtered);
    Some(FilteredOutput::new(
        filtered,
        kind.as_str(),
        input.len(),
        elided,
    ))
}

/// Decide whether the compact representation dropped information that a user
/// may need to recover. Whitespace/ANSI-only formatting and lossless
/// regrouping stay false; bounded/truncated or omitted diagnostics become true.
fn output_elides_information(kind: CommandKind, raw_input: &str, filtered: &str) -> bool {
    // A pure whitespace/ANSI normalization is lossless and needs no recall.
    // Anything else is conservatively treated as eliding information: even a
    // shorter summary may omit diagnostics or per-test lines.
    let normalized = raw_input
        .lines()
        .map(|line| git_filter::strip_ansi(line).trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let normalized = normalized.trim_matches('\n');
    if filtered.trim_end_matches('\n') == normalized {
        return false;
    }
    let lower = filtered.to_ascii_lowercase();
    if lower.contains("more")
        || lower.contains("truncated")
        || lower.contains("omitted")
        || filtered.contains('…')
        || filtered.contains("... +")
        || filtered.contains("... (")
        || filtered.contains("... +")
    {
        return true;
    }
    if matches!(
        kind,
        CommandKind::CargoTest | CommandKind::CargoBuild | CommandKind::CargoCheck
    ) && (raw_input.contains("FAILED") || raw_input.contains("error["))
        && filtered.len() < raw_input.len() / 2
    {
        return true;
    }
    true
}

/// Apply a matching embedded TOML rule to captured command output.
///
/// This path is independent of the hard-coded Git/Cargo command kinds and
/// accepts the full command segment source so `match_command` and
/// `exclude_command` are evaluated exactly as upstream declares them.
pub fn filter_with_toml(
    command: &str,
    raw: &RawCommandOutput,
) -> Option<(FilteredOutput, Option<&'static CompiledFilter>)> {
    let matched = toml::find_matching(command)?;
    let input = if matched.compiled.filter_stderr {
        raw.combined()
    } else {
        raw.stdout.clone()
    };
    if input.trim().is_empty() {
        return None;
    }
    let (filtered, lossy) = toml::apply_filter_with_loss(&matched.compiled, &input);
    if filtered.trim().is_empty() || filtered.len() >= input.len() {
        return None;
    }
    Some((
        FilteredOutput::new(
            filtered,
            format!("toml:{}", matched.name),
            input.len(),
            lossy,
        ),
        Some(&matched.compiled),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_or_bad_output_returns_none() {
        let raw = RawCommandOutput::new("not a cargo output", "", 0);
        assert!(filter(CommandKind::CargoTest, "cargo test", &raw).is_none());
    }

    #[test]
    fn smaller_cargo_test_filters() {
        let raw = RawCommandOutput::new(
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
            "",
            0,
        );
        let out = filter(CommandKind::CargoTest, "cargo test", &raw).expect("filtered");
        assert_eq!(out.filter, "cargo test");
        assert!(out.filtered_bytes < out.raw_bytes);
        assert!(out.elided);
    }

    #[test]
    fn larger_or_empty_output_returns_none() {
        let raw = RawCommandOutput::new("", "", 0);
        assert!(filter(CommandKind::GitStatus, "git status", &raw).is_none());
        let short = RawCommandOutput::new("git output", "", 1);
        assert!(filter(CommandKind::GitLog, "git log", &short).is_none());
    }

    #[test]
    fn stderr_only_git_failure_is_not_filtered() {
        let raw = RawCommandOutput::new("", "fatal: not a git repository\n", 128);
        assert!(filter(CommandKind::GitStatus, "git status", &raw).is_none());
    }

    #[test]
    fn git_status_with_stderr_is_not_filtered() {
        let raw = RawCommandOutput::new("## main\n M file\n", "warning: something\n", 0);
        assert!(filter(CommandKind::GitStatus, "git status", &raw).is_none());
    }
}
