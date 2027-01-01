# Native RTK Foundation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the disabled-by-default, in-process RTK foundation and one
vertical Git/Cargo output-filtering slice without launching an external RTK
process. The first slice establishes the plan/filter/recall contracts used by
the complete Apache-2.0 port; it does not claim that complete coverage.

**Architecture:** `src/rtk` owns pure planning and filtering. A typed
ExecutionPlan describes any attested argv/env changes to the original target.
Existing `RunShellCommandTool` and `SandboxManager` retain execution, policy,
timeout, and exit-code behavior. Wgenty's own recall store retains original
output whenever the first slice omits substantive content.

**Tech Stack:** Rust 2021, Tokio, serde/serde_json, regex, existing sandbox and tool traits.

## Global Constraints

- Follow `docs/superpowers/specs/2026-12-31-native-rtk-integration-design.md`.
- `integrations.rtk.enabled` defaults to `false`; disabled output and metadata remain unchanged.
- Never invoke an external `rtk` binary and never import BUSL-licensed `engine/` or `proxy/` code.
- Validate both the original model-supplied request and final execution plan
  through permission, approval-cache, and Guardian checks.
- Preserve original command identity for session-rule classification; never
  introduce an `rtk` executable token.
- Do not change interactive sessions, `run_test`, or `git_operations` in this
  plan.
- Do not create commits unless the user explicitly asks; suggested commit steps are intentionally omitted.
- Run new tests before production code and observe expected RED failures.

---

### Task 1: Disabled-By-Default Configuration (implemented)

**Files:**
- Modify: `src/config/services.rs`
- Modify: `src/config/tests.rs`
- Create: `src/rtk/mod.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Produces `RtkSettings { pub enabled: bool }` with `Default` returning `false`.
- Produces `IntegrationsConfig.rtk: RtkSettings` with `#[serde(default)]`.

- [x] **Step 1: Write failing configuration tests**

Add tests asserting that `Settings::default().integrations.rtk.enabled` is false and that this JSON deserializes with RTK enabled:

```rust
let settings: Settings = serde_json::from_value(serde_json::json!({
    "integrations": {"rtk": {"enabled": true}}
})).expect("deserialize RTK settings");
assert!(settings.integrations.rtk.enabled);
```

Also serialize default settings and assert that `integrations.rtk.enabled` remains false, so the schema is visible to configuration tooling.

- [x] **Step 2: Verify RED**

Run: `cargo test config::tests::rtk_ -- --nocapture`
Expected: compilation failure because `IntegrationsConfig` has no `rtk` field.

- [x] **Step 3: Implement minimal settings and module registration**

Add the serde-defaulted settings type, the `rtk` field, `pub mod rtk;` in `src/lib.rs`, and an initially empty `src/rtk/mod.rs`. Do not read global environment variables or spawn any process.

- [x] **Step 4: Verify GREEN**

Run: `cargo test config::tests::rtk_ -- --nocapture`
Expected: all RTK configuration tests pass.

### Task 2: Typed Plan And Conservative Shell Planner (implemented)

**Files:**
- Create: `src/rtk/plan.rs`
- Create: `src/rtk/rewrite.rs`
- Modify: `src/rtk/mod.rs`

**Interfaces:**
- `CommandKind`: `GitStatus`, `GitLog`, `GitDiff`, `CargoTest`, `CargoBuild`, `CargoCheck`, `CargoClippy`.
- `ExecutionPlan { pub original: String, pub segments: Vec<PlannedSegment> }`.
- `PlannedSegment { pub source: String, pub kind: CommandKind }`.
- `pub fn plan(command: &str) -> Option<ExecutionPlan>`.

- [x] **Step 1: Write planner tests**

Cover exact classification of `git status`, `git log -n 3`, `git diff --cached`, `cargo test`, `cargo build --release`, `cargo check`, and `cargo clippy`. Cover independent `&&` segments and quotes containing `&&`. Assert no plan for empty input, `rtk git status`, heredocs, command substitution, arithmetic expansion, file redirects, unknown commands, and pipelines in this first slice.

Example contract:

```rust
let plan = plan("git status && cargo test").expect("supported plan");
assert_eq!(plan.segments.len(), 2);
assert_eq!(plan.segments[0].kind, CommandKind::GitStatus);
assert_eq!(plan.segments[1].kind, CommandKind::CargoTest);
assert!(plan("git status $(printf hidden)").is_none());
```

- [x] **Step 2: Verify RED**

Run: `cargo test rtk::rewrite::tests -- --nocapture`
Expected: unresolved `rtk::plan` / `rtk::rewrite` failure.

- [x] **Step 3: Port and adapt the minimal lexer/rules**

Use the pinned Apache-2.0 RTK `discover/lexer.rs`, `registry.rs`, and `rules.rs` as references. Implement only the typed slice above. Preserve source attribution in the import manifest added in Task 6. The planner returns command metadata, not an `rtk ...` string.

- [x] **Step 4: Verify GREEN**

Run: `cargo test rtk::rewrite::tests -- --nocapture`
Expected: all planner and conservative-fallback tests pass.

### Task 3: Pure Git And Cargo Filters (implemented)

**Files:**
- Create: `src/rtk/result.rs`
- Create: `src/rtk/filters/mod.rs`
- Create: `src/rtk/filters/git.rs`
- Create: `src/rtk/filters/cargo.rs`
- Modify: `src/rtk/mod.rs`

**Interfaces:**
- `RawCommandOutput { pub stdout: String, pub stderr: String, pub exit_code: i32 }`.
- `FilteredOutput { pub content: String, pub filter: &'static str, pub raw_bytes: usize, pub filtered_bytes: usize, pub elided: bool }`.
- `pub fn filter(kind: CommandKind, raw: &RawCommandOutput) -> Option<FilteredOutput>`; `None` means use raw output.

- [x] **Step 1: Port upstream-derived failing fixtures**

Create tests for Git status grouping, compact Git log, Git diff, Cargo test
failure preservation, successful Cargo build summary, and Cargo warning/error
blocks. Include exit-code-sensitive cases. Assert that no fixture contains ANSI
noise after filtering and that failure diagnostics are retained. Add a lossy
fixture asserting that filtering is available only when the original output can
be saved to the recall store.

- [x] **Step 2: Verify RED**

Run: `cargo test rtk::filters -- --nocapture`
Expected: unresolved filter functions or missing filter modules.

- [x] **Step 3: Port pure filters**

Adapt the relevant pure parsing and formatting code from upstream
`src/cmds/git/` and `src/cmds/rust/cargo_cmd.rs`. Remove printing, process
creation, telemetry, user configuration, and SQLite calls. Return `None` for
unrecognized formats. Keep argv/env adjustments in the typed plan rather than
modifying strings after validation. Use existing project dependencies.

- [x] **Step 4: Verify GREEN**

Run: `cargo test rtk::filters -- --nocapture`
Expected: all imported fixtures and local exit-code cases pass.

### Task 4: Fail-Safe Output Selection (implemented)

**Files:**
- Create: `src/rtk/execute.rs`
- Create: `src/rtk/recall.rs` (lossy Git/Cargo filtering must not ship before
  original-output recovery is available)
- Modify: `src/rtk/mod.rs`

**Interfaces:**
- `pub fn compact_output(plan: &ExecutionPlan, raw: RawCommandOutput) -> RawCommandOutput`.
- `RawCommandOutput` gains optional native RTK metadata only through the surrounding tool result; raw stdout/stderr remain available to this function.
- `RecallStore::save(...) -> Result<RecallId, RecallError>` stores original
  bytes scoped to project, session, and invocation with bounded retention.

The lossy-output behavior in this task also covers a failed or unavailable
recall store: return the raw output rather than a filter result containing an
unusable recall reference. Preserve original output when no filter recognizes
the format, content is non-UTF-8, or the candidate is larger than the raw text.

- [x] **Step 1: Write failing selection tests**

Assert that compact output selects a smaller recognized representation, preserves original stdout/stderr when no filter recognizes the content, preserves raw output when the candidate is larger, and never changes `exit_code`. Include a successful command with empty output and a failing command whose stderr carries the diagnostic.

- [x] **Step 2: Verify RED**

Run: `cargo test rtk::execute::tests -- --nocapture`
Expected: unresolved `compact_output`.

- [x] **Step 3: Implement selection and metadata**

Select per planned segment without attempting to concatenate outputs from different commands. For a compound plan where stdout/stderr cannot be attributed safely, decline filtering and return raw output. Return structured filter metrics for the single-command vertical slice.

For a lossy result, persist the complete original stdout/stderr and scope it
to the trusted project, session, and invocation before returning filtered
content. Do not embed an unavailable recall ID or expose raw bytes in metadata.

- [x] **Step 4: Verify GREEN**

Run: `cargo test rtk::execute::tests -- --nocapture`
Expected: all fallback, size-guard, empty-output, and exit-code tests pass.

### Task 5: Native Shell Tool Integration (implemented)

Apply filtering only after the final execution plan has passed the same
permission, approval-cache, and Guardian checks used for execution. Keep the
original request and final plan bound to their session-rule identity. Do not
execute a command whose outbound arguments changed after validation.

**Files:**
- Modify: `src/tools/execution/run_shell_command.rs`
- Modify: `src/tools/mod.rs`
- Modify: `src/tools/execution/mod.rs`

**Interfaces:**
- `RunShellCommandTool::with_rtk(mut self, settings: RtkSettings) -> Self`.
- RTK filtering runs after sandbox/direct execution has produced stdout, stderr, and exit code, and before `ToolOutput` or `ToolError` is constructed.
- Metadata keys: `rtk_filtered: bool`, `rtk_filter: String`, `rtk_raw_bytes: u64`, `rtk_output_bytes: u64`, `rtk_elided: bool`. No raw output is placed in metadata.

- [x] **Step 1: Write failing native integration tests**

Use the existing direct-degrade test context and temporary scripts/fixtures, without external RTK. Test disabled byte-for-byte behavior, enabled recognized-command compression, enabled unknown-command passthrough, preserved nonzero error code, original stderr diagnostics, and unchanged original command passed to permission/Guardian tests.

- [x] **Step 2: Verify RED**

Run: `cargo test tools::execution::run_shell_command::tests::rtk_ -- --nocapture`
Expected: `with_rtk` or `rtk_filtered` assertions fail.

- [x] **Step 3: Wire configuration through the registry**

Store a disabled `RtkSettings` value in the tool. In `ToolRegistry::with_settings`, replace the shell registration with `RunShellCommandTool::with_sandbox(sandbox).with_rtk(settings.integrations.rtk.clone())`. Ensure every production registry that calls `with_settings` receives the same behavior. Apply filtering in both successful and nonzero result construction without swallowing errors.

- [x] **Step 4: Verify GREEN**

Run: `cargo test tools::execution::run_shell_command::tests::rtk_ -- --nocapture`
Expected: all native shell RTK tests pass and no subprocess invokes `rtk`.

When a planned argv/env adjustment is present, validate its final form as well
as the original request before handing it to the sandbox. A plan that cannot be
attested executes the original command unchanged. No process named `rtk` is
launched.

- [x] **Step 5: Run neighboring regressions**

Run: `cargo test tools::execution::run_shell_command permissions::policy runtime::guardian -- --nocapture`
If Cargo rejects multiple filters, run each filter separately. Expected: existing timeout, sandbox, permission, and Guardian contracts pass.

### Task 6: Provenance And First-Slice Verification (implemented)

**Files:**
- Create: `docs/superpowers/specs/2026-12-31-native-rtk-import-manifest.md`
- Create: `licenses/RTK-APACHE-2.0.txt`
- Modify: `README.md`

- [x] **Step 1: Write a provenance test**

Assert that the manifest names upstream commit `33b7d8bbf049665a2092c3b2817087635f9ebe6f`, that every listed upstream path is Apache-2.0, and that `licenses/RTK-APACHE-2.0.txt` exists. Include a source-destination table for every imported file.

- [x] **Step 2: Verify RED**

Run the provenance test with the manifest absent. Expected: failure identifying the missing manifest/license.

- [x] **Step 3: Add provenance and user configuration documentation**

Copy the upstream Apache-2.0 license, document exact imported paths and local adaptations, and show how to enable `integrations.rtk.enabled`. State the supported first-slice commands and that all others pass through unchanged.

- [x] **Step 4: Verify documentation and quality**

Run: `cargo fmt --all -- --check`
Run: `cargo clippy --all-targets -- -D warnings`
Run: `cargo test --all`
Run: `git diff --check`
Expected: all checks pass with zero warnings.

- [x] **Step 5: Measure the baseline impact**

Run `cargo build --release`, then compare `wgenty-code --version` startup and binary size against the pre-change release. Report measured values and any budget exception explicitly; do not claim full Apache catalog coverage from this first plan.

## Subsequent Plans

The complete Apache-2.0 catalog is the final acceptance target. Each batch
below gets its own implementation plan and test-first acceptance criteria:

- [x] Port the TOML DSL and all 62 shipped Apache filter definitions with a
  generated coverage audit (embedded in `src/rtk/rules/` and `src/rtk/toml.rs`).
- Port language and test filters (JavaScript, Python, Go, JVM, PHP, Ruby,
  Scala, .NET), including explicit argv/env plans for structured output.
- Port native file/search/JSON adapters and system/cloud/container filters
  where output ownership or safe compound-command planning can be proven.
- Extend project-scoped recall and Wgenty-native metrics to all lossy filters.
- Add completed-output filtering for `background`; add interactive streaming
  only after dedicated cancellation, `write_stdin`, and output-ownership tests.
