# Native RTK Integration Design

Date: 2026-12-31
Status: Approved; implemented through TOML rules, language/system filters, background and search slices
Upstream baseline: rtk-ai/rtk 0.49.0, commit 33b7d8bbf049665a2092c3b2817087635f9ebe6f

## Goal

Integrate RTK's complete Apache-2.0 command rewriting, output-filtering, and
text-processing capabilities into Wgenty Code as native Rust modules. Where a
filter needs a structured representation, Wgenty may apply an attested change
to the original tool's arguments. The integration must not launch an `rtk` CLI
process, must not introduce RTK Proxy, and must remain disabled by default.

## Scope

Include the complete Apache-2.0 command-filter catalog, shell-aware rewrite
logic, declarative TOML filters, file/search/JSON text processing,
original-output recall, and savings metrics. Map these capabilities onto
Wgenty's native tools rather than reproducing RTK's CLI interface.

Exclude `engine/`, `proxy/`, BUSL-1.1 pipelines, API proxying, RTK Pro, RTK's
CLI installer, host-specific agent setup, telemetry, and a standalone `rtk`
executable. Do not route `run_test` or `git_operations` through this layer
merely for coverage. Interactive shell sessions remain unfiltered until
streaming, cancellation, and `write_stdin` behavior have dedicated tests.

## Architecture

```text
Model tool call
  -> native RTK planner (when integrations.rtk.enabled = true)
  -> typed ExecutionPlan: original request, final argv/env, filter, output ownership
  -> Wgenty policy and Guardian validation of the original request and final plan
  -> existing SandboxManager executes the original target program with final argv/env
  -> native RTK filter consumes captured stdout/stderr or native-tool text
  -> compact model-visible ToolOutput.content
  -> original bytes retained by the recall store when needed
```

There is no `Wgenty -> rtk -> target` process chain. The target command remains
a child of Wgenty's existing sandbox execution boundary. A native execution
plan replaces the textual `rtk <command>` intermediate representation.

The porting strategy is logic porting with Wgenty adapters. Keep upstream
parsing and formatting algorithms, rule data, and tests; replace process
creation, direct printing, global configuration, telemetry, and RTK storage
with Wgenty abstractions. Do not vendor whole upstream directories and do not
rewrite every upstream algorithm from scratch.

## Components

- `src/rtk/plan.rs`: typed command identity, original request, final argv/env,
  selected filter, compound-command segments, and output ownership. Planning
  never executes code.
- `src/rtk/rewrite.rs`: conservative shell and argument parsing/planning logic
  adapted from RTK's `discover` module. Unsupported or ambiguous syntax
  produces no plan.
- `src/rtk/execute.rs`: converts captured stdout/stderr, exit status, and
  native-tool text into filtered output. It never spawns bare child processes.
- `src/rtk/filters/`: deterministic filters grouped by ecosystem, following
  upstream `src/cmds`. A filter receives data and returns text; it does not
  start processes, print directly, call host permissions, or write RTK
  telemetry/databases.
- `src/rtk/toml.rs`: declarative TOML rule engine and all shipped Apache rules,
  retaining upstream inline tests and validating compatibility with Wgenty's
  existing `toml` dependency.
- `src/rtk/recall.rs`: project-scoped original-output storage and lookup keyed
  by project, session, and tool invocation. It returns a Wgenty recall ID and
  does not depend on `rtk recall` or RTK databases.
- `src/rtk/metrics.rs`: raw/filtered bytes, filtering latency, and model-token
  accounting supplied by Wgenty rather than RTK's global analytics database.
- Tool adapters orchestrate planning, validation, sandbox execution, filtering,
  recall, and metrics. Filters do not own permission decisions.
- `RunShellCommandTool`: executes a final attested plan through the existing
  sandbox and exposes the complete captured output to the filter boundary.
- `background`: applies the same completed-output filtering boundary before a
  result reaches the model in a later batch.
- `file_read`, `grep`, `search`, and `glob`: map applicable Apache
  read/search/JSON behavior onto native Wgenty tools without altering files.

## Configuration

```json
{
  "integrations": {
    "rtk": {
      "enabled": false,
      "recall": {
        "enabled": true,
        "max_entries": 200,
        "retention_days": 30
      }
    }
  }
}
```

`enabled = false` is the default and must preserve existing behavior. A disabled
integration performs no planning, filtering, storage, or RTK-specific process
launch. There is no runtime dependency on an external `rtk` binary. The
integration is available in normal builds; it is a runtime feature, not a
compile-time-only feature.

## Safety And Semantics

- Permission prompts, approval rules, and Guardian inspect both the original
  model-supplied request and the final execution plan. Neither a risk-reducing
  rewrite nor a planner result may silently erase a risk raised by the other.
- Approval cache entries and session rules bind the original request and final
  plan so an approval for one command cannot authorize a different rewrite.
- Native planning never introduces an `rtk` executable token. Command
  classification follows the original and final target programs.
- Parameter adjustments are argv/env-level changes supported by a grammar or
  explicit rule. They must preserve the target program and intended operation,
  and never require command-string interpolation or an unattested shell edit.
- Do not rerun a command solely to obtain filterable output. If a filter needs
  an additional read-only probe, it must run in the same sandbox and workdir and
  must not reorder compound-command segments.
- All target execution uses the existing sandbox profile, workdir, network
  policy, resource limits, process group, and cancellation behavior.
- Filtering changes only model-visible output; command side effects and exit
  status remain unchanged.
- A non-zero target exit remains a tool failure under the current tool contract.
  Filtered failure text may be used, but cannot turn failure into success.
- Unsupported commands, unparseable output, non-UTF-8 content, filter errors,
  ambiguous shell constructs, or a candidate that is larger than the raw
  representation return the original output unchanged.
- Compound plans whose stdout/stderr cannot be attributed to individual filters
  return the original output unchanged.
- A filter may omit substantive errors, test failures, or truncated items only
  after the full original output has been saved for recovery. Retrieval through
  the Wgenty recall interface must be available in the returned result.
- Text processing for native file tools changes only model-visible content.
  Disk files, exhaustive result sets, ranged reads, binary data, and exact
  content needed by editing remain unchanged or lossless.
- Interactive sessions remain unfiltered until streaming state machines,
  cancellation, and `write_stdin` behavior have dedicated tests.

## Recall And Storage

Store recall data below the project-local `.wgenty-code/rtk/` directory with
private permissions, bounded entries, and time-based retention. Records
associate original bytes with project, session, invocation, command identity,
and creation time.

Return recovery information only after the record is durably available to the
current session. If persistence is disabled, fails, or the entry would exceed a
configured bound, return raw output instead of an unrecoverable filtered
result. Store failures must not fail an otherwise successful command.

Do not send telemetry or command contents to an external service. Do not reuse
RTK's user-global SQLite database.

## Source Porting And Licensing

Use the developer's local RTK checkout at the pinned baseline above as the
source reference. Import only Apache-2.0 files. Preserve upstream copyright and
license notices where required, add an import manifest with upstream path,
commit, local destination, and adaptations, and retain the Apache-2.0 license
text in the repository.

Prefer pure filter functions and their upstream unit tests. Replace process
creation, global configuration, direct printing, telemetry, host permissions,
and global storage with Wgenty interfaces. Convert Rust 2024-only syntax as
needed; keep Wgenty's Rust 2021 edition and do not raise its MSRV for this work.

## Delivery Batches

1. Foundation: configuration, typed plans, conservative shell planner, filter
   result envelope, disabled/default tests, and provenance/license manifest.
2. Core shell slice: Git and Cargo filters, validated original/final plans,
   native sandbox execution integration, failure fidelity, and recall storage
   for every lossy result in this slice.
3. Language and test filters: JavaScript, Python, Go, JVM, PHP, Ruby, Scala,
   and .NET, including their argument-adjustment plans and upstream fixtures.
4. Native file and search adapters: `read`, `search`, `json`, and related system
   filters, preserving disk and edit fidelity. Add cloud/container filters and
   safe compound/pipeline behavior only where output ownership or execution plans
   can be proven.
5. Declarative TOML DSL and all shipped Apache-licensed filter definitions, with
   compatibility tests for Wgenty's TOML version.
6. Background completed-output filtering, recovery interface and metrics
   integration, then interactive streaming only after dedicated protocol tests.
7. Complete Apache coverage audit, release performance measurements,
   documentation, and full regression verification.

Each batch must be independently testable and reviewable. The full catalog is
the final target, not permission to import unreviewed code in one change.

## Verification

- Test-first for every new behavior; observe each new test fail before
  implementation.
- Run upstream-derived pure-filter fixtures against native filters.
- Test simple, compound, quoted, redirected, and piped commands, including
  unsupported-syntax fallback and output-ownership vetoes.
- Test that permission prompts, session rules, approval caches, and Guardian
  account for both the original request and the final execution plan.
- Test argv/env adjustments for argument boundaries, quoting, `--` terminators,
  option clusters, environment prefixes, and equivalence vetoes.
- Test sandbox and direct-degrade execution paths, exit codes, cancellation,
  and workdir handling.
- Test disabled mode byte-for-byte against existing tool output.
- Test recall isolation, bounds, expiration, durability-before-recovery, and
  fallback to raw output when persistence is unavailable.
- Test that native file/search processing never modifies files, removes
  exhaustive search results silently, or corrupts binary/range/edit content.
- Run `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, and
  `cargo test --all`.
- Measure release startup time, memory, binary size, and filtering overhead
  against the `AGENTS.md` budgets.

## Acceptance Criteria

- No external RTK process or Proxy is started by native integration.
- Disabled mode is behaviorally unchanged.
- Every Apache-licensed command filter, native file/search/JSON behavior, and
  shipped TOML definition is ported with tests or explicitly identified in a
  coverage report; final acceptance requires no unexplained omissions.
- No BUSL-licensed source or compiled dependency is introduced.
- Existing permissions, sandbox, timeout, cancellation, and exit-code contracts
  hold.
- Argument adjustments are attested argv/env changes to the original target; no
  plan contains an `rtk` executable, and unprovable transformations fall back
  to the original request.
- Original output remains recoverable from Wgenty's private store before any
  filter hides substantive errors, failures, or truncated items.
- All tests and required quality checks pass, with measured performance within
  project budgets or an explicitly reviewed exception.
