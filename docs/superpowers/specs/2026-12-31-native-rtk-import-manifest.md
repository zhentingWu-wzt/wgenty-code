# Native RTK Source Import Manifest

Upstream repository: `rtk-ai/rtk`
Upstream baseline: `0.49.0`, commit `33b7d8bbf049665a2092c3b2817087635f9ebe6f`
Upstream license for imported files: Apache-2.0
Local license text: `licenses/RTK-APACHE-2.0.txt`
Porting strategy: logic porting with Wgenty adapters; no upstream process
creation, direct printing, telemetry, global RTK configuration, hooks, proxy,
CLI installer, or `engine/` code. No BUSL-1.1 source is included.

| Upstream path | Local destination | Status | Adaptations |
|---|---|---|---|
| `src/discover/lexer.rs` | `src/rtk/rewrite.rs` | adapted | Conservative `&&`-only segment lexer; rejects heredocs, substitutions, redirects, pipes, grouping, globbing, and unmatched quotes. No process launch. |
| `src/discover/rules.rs` | `src/rtk/rewrite.rs` | adapted | Typed `CommandKind` classification for the first Git/Cargo slice; no textual `rtk ...` rewrite target. |
| `src/cmds/git/git_cmd.rs` | `src/rtk/filters/git.rs` | adapted | Pure status/log/diff formatting helpers. Removed child-process creation, Git flag injection, printing, tee recovery, tracking, and global configuration. |
| `src/cmds/rust/cargo_cmd.rs` | `src/rtk/filters/cargo.rs` | adapted | Pure Cargo build/check/test/clippy formatting, JSON diagnostic extraction, and ANSI stripping. Removed runner, process creation, printing, tee recovery, and tracking. |
| `src/core/guard.rs` | `src/rtk/result.rs` | adapted | Smaller-than-raw selection guard in pure Rust; no tracking dependency. |
| `src/core/truncate.rs` | `src/rtk/filters/cargo.rs`, `src/rtk/filters/git.rs` | adapted | Bounded diagnostic/list output using local constants for the first slice. |
| `src/core/toml_filter.rs` | `src/rtk/toml.rs` | adapted | Embedded-rule compilation/matching and the declarative filtering operations; removed user-global/project rule discovery, trust files, and telemetry. |
| `src/filters/*.toml` (62 files) | `src/rtk/rules/*.toml` | copied | All Apache-2.0 declarative rule definitions and their inline tests, copied verbatim from the pinned upstream commit. |
| `src/cmds/js/{npm,tsc,vitest,prettier,pnpm}_cmd.rs` | `src/rtk/filters/lang.rs` | adapted | Pure output parsers for npm, tsc, vitest/jest, prettier, and pnpm install. Removed process creation and flag injection in this batch. |
| `src/cmds/python/{pytest,mypy,ruff,pip}_cmd.rs` | `src/rtk/filters/lang.rs` | adapted | Pure output parsers for pytest, mypy, ruff check/format, and pip list/outdated. Removed process creation, JSON flag injection in this batch, and tracking. |
| `src/cmds/go/go_cmd.rs` | `src/rtk/filters/lang.rs` | adapted | Pure build/vet/test output filters including NDJSON test-event parsing. Removed command execution and `-json` injection in this batch. |
| `src/cmds/system/{json_cmd,tree,wc_cmd,ls,search}.rs` | `src/rtk/filters/system.rs` | adapted | Pure JSON compaction/schema, tree summary, wc table, ls grouping, and search grouping filters. |
| `src/cmds/git/git_cmd.rs` (`show`, `branch`, `stash list`, `worktree list`) | `src/rtk/filters/git.rs` | adapted | Pure show/branch/stash/worktree formatting helpers; no extra Git process. |
| `src/cmds/{js/deno_cmd,js/next_cmd,js/ng_cmd,ruby/rspec_cmd,ruby/rubocop_cmd}.rs` | `src/rtk/filters/lang.rs` | adapted | Pure Deno, Next build, Angular build, RSpec, and RuboCop output filters. |
| `src/cmds/{dotnet/dotnet_cmd,jvm/mvn_cmd,jvm/gradle_cmd}.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure .NET build/test and Maven/Gradle output compaction; no binary-log or JSON flag injection in this batch. |
| `src/cmds/php/{phpunit,phpstan,pint,artisan,php}_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure PHPUnit/PHPStan/Pint/Artisan/PHP lint output filters. |
| `src/cmds/cloud/{psql_cmd,aws_cmd}.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure psql table compaction and AWS CLI JSON folding; no AWS flag injection. |
| `src/cmds/cloud/container.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure `docker ps` table parsing and `kubectl` JSON/table compaction; no re-execution of Docker/Kubectl. |
| `src/cmds/rust/cargo_cmd.rs` (`install`, `nextest`) | `src/rtk/filters/cargo.rs` | adapted | Pure install summary/error and nextest summary/failure filters. |
| `src/cmds/scala/sbt_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure `sbt test`/`sbt compile` summary, error, and timing filters. |
| `src/cmds/js/lint_cmd.rs` (ESLint JSON) | `src/rtk/filters/ecosystem.rs` | adapted | Pure ESLint JSON grouping by rule and file. |
| `src/cmds/git/gh_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure gh PR/issue/run list JSON formatters and status/run view text filters; no `--json` injection. |
| `src/cmds/git/glab_cmd.rs` (list output) | `src/rtk/filters/ecosystem.rs` | adapted | Pure glab JSON list formatting and bounded table output. |
| `src/cmds/js/bun_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure bun package progress filtering and `bun pm ls` JSON/tree parsing. |
| `src/cmds/cloud/curl_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Conservative curl output condensation: JSON and short bodies pass through, long non-JSON text is bounded. |
| `src/cmds/python/sqlfluff_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure `sqlfluff lint --format json` grouping by rule/file; no flag injection. |
| `src/cmds/js/prisma_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure Prisma generate/migrate/db-push output compaction; no flag injection. |
| `src/cmds/python/uv_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Bounded `uv run` output and traceback/error folding. |
| `src/cmds/cloud/wget_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure wget progress condensation and failure-line preservation. |
| `src/cmds/go/golangci_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure golangci-lint JSON grouping by linter/file; JSON injection is planned separately for GitHub CLI only. |
| `src/cmds/cloud/container.rs` (`kubectl`) | `src/rtk/plan.rs`, `src/rtk/rewrite.rs` | adapted | Attested `kubectl get ... -o json` injection when no output format is given; validated by `validate_plan`. |
| `src/cmds/cloud/container.rs` (compose/pods/services) | `src/rtk/filters/ecosystem.rs` | adapted | Pure compose ps/logs/build and kubectl pods/services JSON formatters. |
| `src/cmds/git/glab_cmd.rs` (list) | `src/rtk/plan.rs`, `src/rtk/rewrite.rs` | adapted | Attested `glab ... list -F json` injection when no output format is given. |
| `src/cmds/cloud/aws_cmd.rs` (output) | `src/rtk/plan.rs`, `src/rtk/rewrite.rs` | adapted | Attested `aws ... --output json` injection when no output format is given. |
| `src/cmds/js/playwright_cmd.rs` | `src/rtk/filters/ecosystem.rs` | adapted | Pure Playwright JSON reporter stats/failure formatting; no reporter flag injection. |
| `src/core/filter.rs` (JSON portion used by `file_read`) | `src/rtk/filters/system.rs`, `src/tools/filesystem/file_read.rs` | adapted | Full-file `.json` reads can use compact/recall behavior; ranged reads and non-JSON files stay unchanged. |
| `tests/fixtures/**` (implemented-module subset) | `tests/fixtures/rtk/` | copied | Real upstream command-output captures for the implemented filters, mapped to `CommandKind` in `FIXTURES.txt`; exercised by `tests/rtk_fixture_diff.rs`. `.gz` fixtures are decompressed at test time. |

The remaining Rust modules in `src/rtk/` (`config`, `plan`, `execute`, `recall`,
`result`, `rewrite`, and `toml`) are Wgenty-specific orchestration written for this
integration; they are not upstream copies. No BUSL-1.1 source or compiled
dependency has been imported.

This manifest covers all imported modules through the current implementation
batch. Later Apache-2.0 catalog batches must append their imported paths here
before merge.
