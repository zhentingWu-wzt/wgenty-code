---
comet_change: im-connector-framework-feishu
role: technical-design
canonical_spec: openspec
status: draft
---

# Parameter-level read-only shell classification for Propose mode

> Companion to `2026-01-01-im-connector-approval-ux-proposal.md` (问题 2 / P2a).
> Design doc required by the proposal because this changes the Propose gate's
> security boundary from tool-level to call-level classification.

## 1. Problem

In Propose mode `propose_gate` asks a human for **every** `run_shell_command`
call, including pure inspections such as `git status`, `ls`, `rg pattern`, or
`cat README.md`. The classifier is `Tool::is_read_only()` — a tool-level
boolean. `run_shell_command` has to return `false` because the *same* tool can
run `rm -rf`, and design Non-Goals of the Propose change explicitly excluded
parameter-level rules ("`is_read_only()` is the only classifier") to keep
`git status; rm -rf /` from slipping through.

The practical effect is noise: an unattended run that inspects the workspace
fires one approval card per `ls`, drowning the real asks.

## 2. Goal / Non-goals

**Goal.** In Propose mode, a shell call whose command text is provably a
single read-only inspection bypasses the gate (the normal policy pipeline
still runs afterwards). Everything else keeps asking — with zero reduction in
safety for ambiguous input.

**Non-goals**

- No user-configurable allow/deny list. Configuration errors must not be able
  to escalate privileges.
- No change to other tools' `is_read_only()` semantics, no change to
  `ConditionalBypass` for `run_test`.
- No change to the approval cache key, Propose reasons, or resolve semantics.

## 3. Design

### 3.1 Trait surface

Add a parameter-aware method to `Tool` with a conservative default:

```rust
/// Whether *this call* is read-only. Defaults to the tool-level
/// classification; only tools with an internal classifier override it.
fn is_read_only_call(&self, _args: &serde_json::Value) -> bool {
    self.is_read_only()
}
```

`propose_gate` calls `tool.is_read_only_call(args)` instead of
`tool.is_read_only()`. Because the default delegates to `is_read_only()`,
every other tool is unchanged.

Only `RunShellCommandTool` overrides the method. `start_shell_session`,
`background`, `write_stdin` and `run_test` keep asking: the first three can
inject further commands after the fact (an interactive shell or a background
job outlives the approval), and `run_test` is a build/test execution, not an
inspection.

### 3.2 Shell classifier (`permissions::shell_readonly`)

The classifier is a pure function over the command string, returning `true`
only when **all** of these hold:

1. No control flow that hides a second command:
   `;`, `&&`, `||`, `|`, `&`, `\n`, subshell `$(...)` / backticks,
   process substitution `<(...)` / `>(...)`, or shell keywords
   (`if`, `while`, `for`, ...).
2. No file-writing redirection (`>`, `>>`, `&>`); `/dev/null` sinks and
   fd duplication (`2>&1`) are rejected too — keep the rule simple.
3. The command parses as a single simple command with a base name in the
   allowlist.
4. The base command's arguments contain no flag/subcommand that mutates:
   the rule is **allowlist the leading subcommand/operation** for commands
   that have mutating modes, and reject `-` flags known to write.

Allowlist (conservative):

| command | allowed forms |
|---|---|
| `ls`, `pwd`, `which`, `wc`, `head`, `tail`, `cat` | any args except write-ish flags (`-o`, `--output`, `-in-place`, ...) |
| `rg`, `grep`, `find` | **rejected**: `find -delete`, `find -exec`, `rg --pre`; otherwise allowed without `-e`-free redirection (already rule 2). `find` only allowed when no `-delete`/`-exec`/`-execdir`/`-ok` present |
| `git` | only `status`, `log`, `diff`, `show`, `remote` (with no extra subcommand), `branch` (no `-d`/`-D`/`-m`/`-M`/`-c`/`-C`/`--delete`/`--move`), `rev-parse` |
| `echo`, `printf`, `true`, `false`, `date` | allowed |
| `sed` | only with `-n` and no `-i`/`--in-place` (`sed -n '1,5p'`) |

Everything not on the list → `false`. Anything the classifier cannot parse
with certainty → `false` (fail closed). This includes empty strings, quotes
that never close, backslashes, globs in the command position, and `env
VAR=... cmd` prefixes.

Implementation notes:

- Do **not** reuse `policy::split_shell_commands` / `classify_command_risk`:
  those are written to *find risk* and deliberately tolerate constructs
  (`$(...)`, keywords, multiple segments) by splitting/expanding them. The
  read-only classifier needs the opposite bias: reject any construct it does
  not fully understand. A tiny standalone scanner keeps the two concerns from
  drifting together.
- Tokenise with a small quote-aware splitter (single/double quotes, backslash
  escapes, no expansion). Reject unterminated quotes and any `$`, `` ` ``,
  `(`, `)`, `<`, `>`, `&`, `|`, `;` outside quotes.
- Base name is the first token with a path prefix stripped
  (`/usr/bin/ls` → `ls`). Reject if the token starts with a quote or contains
  `=` (env assignment).
- For `git`, the first non-flag token is the subcommand; reject if any
  position contains a second subcommand token after a read-only one.

### 3.3 Gate wiring

`propose_gate(mode, tool, args, cache_hit)` gains the `args` parameter; its
three production call sites (`run_loop.rs`, `guarding_tool_port.rs`,
`cli/headless_runtime.rs`, `daemon/handlers/tools.rs`) already hold the
arguments and pass them through. Order stays mode → read-only → cache.

The classifier only bypasses the *gate*. The normal pipeline then runs
`validate_tool_call_shared`, which for `run_shell_command` still checks
`classify_command_risk` and workspace bounds. A command that the classifier
accepts but that policy flags (e.g. `cat /etc/passwd` outside the workspace)
still reaches the policy path — the gate bypass never *allows* an out-of-
workspace read, it only stops the blanket "everything shells asks" behaviour.

## 4. Security analysis

- **Bypass surface**: only a single, fully-quoted, operator-free command whose
  base name is on the allowlist *and* whose mutating subcommand/flags are
  absent. Any parser uncertainty rejects.
- **Chaining**: `;`, `&&`, `||`, `|`, newline, substitution, background are
  rejected outright, so `ls; rm -rf /` and `ls $(rm x)` cannot pass.
- **Persistent effects via allowlisted tools**: `git status` is read-only;
  `git branch` without `-d/-m/-c` is read-only; `git log/diff/show/remote/
  rev-parse` are read-only. `sed` only under `-n` without `-i`. `find` excludes
  `-delete/-exec/-execdir/-ok`. `cat`/`head`/`tail`/`wc`/`ls` write nothing.
  `echo/printf` write only to stdout (redirection is rejected).
- **Approval cache unchanged**: a bypassed call never writes a cache entry;
  the cache is only consulted for non-bypassed asks.
- **Mode unchanged**: in `Normal`/`AcceptEdits`/`Yolo`/`Plan` the gate still
  returns `Bypass` before reading the classifier, so this changes nothing
  outside Propose.

## 5. Testing

- Unit tests for the classifier: each allowlisted command accepted; every
  rejected form (`;`, `&&`, `|`, `$(...)`, backticks, redirect, newline,
  unterminated quote, `env`, `git branch -D`, `git push`, `find -delete`,
  `sed -i`, `rm`, `cat` with `>` etc.) rejected.
- `propose_gate` tests: `run_shell_command` with `ls` → Bypass; with `rm x` →
  ForceAsk; cache hit still Bypass; `start_shell_session`/`background`/
  `write_stdin`/`run_test` still ForceAsk; non-Propose modes unchanged.
- `run_loop.rs` integration: Propose + `run_shell_command {command: "git
  status"}` executes without a bridge ask; `run_shell_command {command:
  "rm -rf x"}` still waits on the bridge.
- Existing Propose tests must keep passing (they use `run_shell_command`
  with `ls -la`, which stays accepted by the classifier — the `propose_*`
  display tests that expect an ask use non-read-only commands; check and
  adjust only if a test deliberately used a read-only command to assert the
  ask path, in which case use `rm`).

## 6. Files

- `src/tools/mod.rs` — `Tool::is_read_only_call` default.
- `src/permissions/shell_readonly.rs` (new) — classifier + tests.
- `src/tools/execution/run_shell_command.rs` — override `is_read_only_call`.
- `src/permissions/propose.rs` — `propose_gate` signature + call
  `is_read_only_call`.
- `src/daemon/run_loop.rs`, `src/teams/guarding_tool_port.rs`,
  `src/cli/headless_runtime.rs`, `src/daemon/handlers/tools.rs` — pass `args`.

## 7. Rollout

Behavior-only change inside Propose mode; no config, no migration. Ship with
the P2a commit and update the Propose design doc's Non-Goals (parameter-level
classification is now permitted for *read-only* shell calls only).
