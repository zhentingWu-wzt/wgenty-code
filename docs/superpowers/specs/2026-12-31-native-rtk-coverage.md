# Native RTK Coverage Audit

Upstream baseline: `rtk-ai/rtk` `0.49.0`, commit
`33b7d8bbf049665a2092c3b2817087635f9ebe6f`.

This audit distinguishes implemented native behavior from remaining
Apache-2.0 catalog work. Implemented means pure in-process filtering or
attested planning exists in Wgenty with tests; no external `rtk` binary or
BUSL-1.1 engine is used.

## Implemented

- Command planning: typed `ExecutionPlan` with original/final command,
  decoded argv/env, `validate_plan` safety gate, and attested Cargo
  `--message-format=json` injection.
- Git: `status`, `log`, `diff`, `show`, `branch`, `stash list`,
  `worktree list`.
- Cargo: `build`, `check`, `test`, `clippy`, `install`, `nextest`.
- Declarative TOML engine with all 62 Apache-2.0 rule files and inline
  tests embedded under `src/rtk/rules/`.
- JavaScript/TypeScript: `npm`/`npx`, `tsc`, `vitest`/`jest`, `prettier`,
  `pnpm install`, `next build`, `ng build`, `deno`.
- Python/Go: `pytest`, `mypy`, `ruff check`/`ruff format`,
  `pip list`/`pip list --outdated`, `go build`/`go vet`/`go test`.
- Ruby: `rspec`, `rubocop`.
- .NET/JVM/PHP: `dotnet build`, `dotnet test`, Maven/Gradle build output,
  `phpunit`, `phpstan`, `pint`, `artisan`, `php -l`.
- Scala/JS lint: `sbt test`, `sbt compile`, ESLint JSON output.
- GitHub/GitLab CLI: `gh pr list`/`gh issue list`/`gh run list` JSON
  formatting, `gh pr status`/`gh run view` text filtering, and `glab`
  JSON/table compaction.
- JS/Python extras: `bun install`/`bun pm ls`, `curl` safety-preserving
  output condensation, and `sqlfluff` JSON grouping.
- Prisma/uv: `prisma generate`/`migrate status`/`migrate deploy`/`db push`
  and `uv run` output folding.
- Wget/golangci-lint: `wget` progress condensation and `golangci-lint`
  JSON issue grouping.
- Parameter plan: `gh pr list`/`gh issue list`/`gh run list` JSON field
  injection when the user did not request custom output; `--jq`, `--json`,
  `--template`, and `--web` stay untouched.
- Parameter plan (continued): `kubectl get -o json`, `glab <...> list -F json`,
  and `aws ... --output json` are injected only when no output format is
  requested; all are validated by `validate_plan`.
- Interactive sessions: intermediate `start_shell_session` chunks strip ANSI
  and carriage-return progress redraws only, without touching buffered bytes
  or offsets; completed chunks use the full native filter.
- Playwright: `playwright test` gets an attested `--reporter=json` injection
  when the user did not choose a reporter and did not pass `--list`; both JSON
  reporter output and the line-reporter text fallback are formatted.
- Docker `ps`: `--format json` is planned only when the user did not choose
  `--format`; NDJSON output is parsed and compacted.
- Docker Compose: `compose ps` (tab table), `compose logs` (dedup + bounded),
  and `compose build` (summary/services/steps) are pure output filters.
- AWS: dedicated compact formatters for ECS services, RDS instances,
  CloudFormation stacks, CloudWatch log events, and EC2 instances, with
  generic JSON folding as fallback.
- Prettier: check mode lists files needing formatting; write mode reports
  formatted files when `(modified)`/`(formatted)` lines are present.
- Kubernetes: `kubectl get pods`/`services` use dedicated JSON formatters
  (status aggregation, port mapping) with `-o json` injection when unset.
- Native glob/list_files/view tools remain unchanged because they already
  enforce their own result bounds and pagination semantics.
- Data/cloud: `psql` table compaction and AWS CLI JSON output.
- Containers: `docker ps`/`docker images` table compaction and `kubectl`
  JSON/table compaction.
- System/JSON/search: `jq`, `tree`, `wc`, `ls`, `grep`/`rg`/`ag`, compact
  and schema JSON rendering, and `file_read` compact full-file JSON.
- System tools (batch 16): `find` (directory grouping, extension stats,
  caps), standalone `diff` (changed lines only), `env` (category buckets),
  `log` (dedup + severity summary), `ast-grep run` (grouped matches, capped),
  and `nix search` (one line per result).
- Test/tool runners (batch 16): `ctest` (pass summary, slowest tests,
  failure blocks), `pest`/`paratest` (PHP runner banner/progress stripping),
  `ecs` (EasyCodingStandard), `php -l` syntax check, `rake test`/`rails test`
  Minitest summary, and `gt log` entry capping.
- Command variants (batch 16): `./gradlew`, `./mvnw`, `mvnd`, `python -m
  pytest/mypy`, `pip3`, `bundle exec rspec/rubocop/rake/rails`, and `oc`
  (OpenShift CLI, sharing the kubectl formatters) are classified by the
  native planner.
- Argument plans (batch 17): attested argv injection for `golangci-lint run`
  (`--out-format=json`), `pytest` (`--tb=short`, `-q`, `-rxX`), `ruff check`
  (`--output-format json`), `sqlfluff lint` (`--format json`), `phpstan
  analyse` (`--error-format json`), `pint` (`--format=json`), and `pnpm
  list`/`outdated` (`--json`/`--format json`), each gated on the user not
  having supplied a conflicting flag and re-validated by `validate_plan`.
- `phpstan`/`pint`/`pnpm list`/`pnpm outdated` now also have JSON-output
  formatters matching the injected structured output.
- Metrics (batch 18): `src/rtk/metrics.rs` keeps process-local per-filter
  counters (raw/filtered bytes, elision, latency, coarse token estimate) with
  no disk storage, telemetry, or command contents; `run_shell_command`,
  background results, completed session chunks, and `write_stdin` record into
  the global registry when filtering applies.
- Argument plans and phpt (batch 19): `go test` gets an attested `-json`
  injection unless `-json`/`--json` or `-bench` is already present, and
  `php run-tests.php` gets `--show-diff` unless `--show-diff`/`--show-all` is
  present. `phpt` output is summarized (pass/fail/skip counts, env header,
  bounded failure diffs) and passed through untouched when it does not look
  like a run-tests.php run.
- Argument plans (batch 20): `dotnet build` gets `-v:minimal` and `-nologo`
  unless already supplied (output-only flags; no build-result change).
  `dotnet test` intentionally gets no `--logger trx` injection because that
  writes result files (a new side effect), and `dotnet format` gets no
  `--verify-no-changes` injection because it changes write semantics.
- Streaming denoise (batch 21): `src/rtk/stream.rs` drops only ANSI escapes,
  carriage-return redraws, and provably noise-only progress lines for known
  command kinds (Cargo build/check/test/clippy/install/nextest, Docker/
  Compose BuildKit progress, npm/pnpm fetch/progress). Running
  `start_shell_session`/`write_stdin` chunks use it; completed chunks still use
  the full lossless/lossy filters with recall.
- .NET TRX (batch 22): a pure string scanner parses `UnitTestResult`,
  `Counters`, and `Times` from a `.trx` file into total/passed/failed/skipped
  counts plus bounded failure names/messages/stack lines. Full-file `.trx`
  reads through `file_read` use it with recall recovery; ranged reads and
  non-TRX files stay unchanged. Added without a new XML dependency.
- Argument plans (batch 23): `pip list` / `pip list --outdated` / `pip3 list`
  / `uv pip list` get `--format=json` unless a `--format`/`-f` is already
  present, matching the existing JSON inventory filters.
- Full differential fixtures (batch 24): all upstream Apache-2.0 fixture
  captures whose commands are implemented are vendored under
  `tests/fixtures/rtk/` (162 files, manifest in `FIXTURES.txt`) and exercised
  by `tests/rtk_fixture_diff.rs` (`cargo test --test rtk_fixture_diff --
  --nocapture`). The harness asserts never-worse output and required
  failure-diagnostic markers, and prints per-kind savings: 162 fixtures,
  151 filtered, 390171 -> 86913 bytes (**77.7% saved**).
- Differential findings fixed: `pnpm install` failures now use a
  failure-preserving filter path keyed on non-zero exit (keeps `ELIFECYCLE`,
  `ERR_PNPM_*`, `%2F` scoped 404s, postinstall/build logs, peer-dep trees)
  instead of the green-install summary; `pytest` collection failures now keep
  the failing frame and `E` lines (ImportError/SyntaxError diagnostics) using
  the upstream error-block algorithm.
- Differential findings fixed (batch 25): `uv run` now branches on exit code —
  success passes the program's output through, failure extracts only the
  traceback/error blocks (fixture 0.1% -> 75.7%, meeting the upstream >=70%
  assertion). `bun pm ls` was verified byte-identical to upstream on the shared
  tree fixture (1174 bytes / 68 deps) and has no upstream savings assertion.
- Integration: `run_shell_command`, completed `background` results,
  detailed `grep`/search results, completed `start_shell_session` reads,
  project-scoped recall store, and `recall_output`.
- Generated coverage audit (batch 26): `tests/rtk_coverage_audit.rs` reads the
  vendored upstream module list (`tests/fixtures/rtk/UPSTREAM_MODULES.txt`,
  83 modules) and fails if any module is neither implemented nor explicitly
  excluded with a recorded reason; it also validates `FIXTURES.txt` kinds.
  Low-cost classification gaps closed in the same batch: `bunx`/`pnpx`
  dispatch to the launched tool, `biome check`/`biome lint` and `lint
  <linter>` map to the ESLint JSON filter, `pnpm exec`/`dlx <tool>` and
  `npx eslint|biome|lint` are recognized, and `golangci` (1.x alias) is
  classified with `golangci-lint`.
- nix search parse fix (batch 27): aligned the state machine with upstream
  (dropped the stray leading-space-continuation flag) so CR/blank descriptions
  and names containing newline/CR parse into the expected `Nix: N results`
  form; covered by unit tests over the shared fixture files. These two small
  fixtures still pass through the public `filter()` because the compacted form
  is larger than the 130-141 byte input under the never-worse rule.

## Remaining

- Remaining Git/Cargo advanced subcommands and argument-injection plans
  (broader Cargo diagnostic flags beyond the current attested
  `--message-format=json`).
- Remaining language ecosystems: broader .NET/JVM/Gradle/phpstan
  argument-injection plans, remaining JavaScript package-manager commands,
  and remaining Python tools.
- Cloud/container argument-injection plans (JSON flags) for richer `aws`
  subcommands and remaining `docker`/`kubectl` verbs.
- Upstream `dotnet` MSBuild `binlog` reader and `dotnet format` JSON report
  path remain unimplemented because they require a binary-log dependency or a
  report-file side effect.
- Additional native file/search tool adapters and broader coverage fixtures
  for the remaining unimplemented `src/cmds` catalog (the implemented modules
  are now fixture-covered by `tests/rtk_fixture_diff.rs` and every upstream
  module is classified by `tests/rtk_coverage_audit.rs`).