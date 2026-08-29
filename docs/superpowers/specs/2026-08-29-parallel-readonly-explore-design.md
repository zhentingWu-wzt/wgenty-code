# Parallel Read-Only Explore Design

## Goal

Reduce coding-agent wall-clock time by running independent exploration tasks in
parallel without introducing concurrent workspace mutation, language-specific
build assumptions, worktrees, or a general-purpose DAG executor.

The first release adds a bounded Work-Graph fan-out/fan-in stage for Explore
agents. Every parallel child is runtime-enforced read-only. All implementation,
Git operations, dependency changes, builds, tests, and final verification remain
serial.

## Non-negotiable invariants

- Rust code owns the graph topology, concurrency limit, budget allocation,
  routing, recovery, and terminal status.
- A model may propose exploration questions but cannot create arbitrary graph
  edges, choose trusted child identities, or approve a batch outcome.
- Parallel Explore is always read-only, even when the normal
  `explore_readonly` setting is `false`.
- A tool is available to a parallel Explore child only when its registered tool
  metadata explicitly declares it read-only. Missing or ambiguous metadata is
  treated as mutating and rejected.
- `exec_command`, background processes, Git mutation, file mutation, lifecycle
  tools, build commands, tests, and verification never run inside a parallel
  Explore child.
- Explore and implementation never overlap. The fan-in must reach a terminal
  state before the serial implementation stage may begin.
- Parallelism changes wall-clock scheduling only. It does not increase the
  coordinator-owned total token or round budget.
- Existing compile, test, boundary, human-review, and VerifyGate semantics remain
  the only authority for successful completion.

## Scope

### Included

- One code-owned Explore fan-out/fan-in stage per selected Work-Graph pass.
- Between one and four independent Explore units.
- Configurable concurrency with a default of two and a hard maximum of four.
- Atomic batch creation, trusted child binding, structured report submission,
  deterministic joining, partial-result handling, cancellation, checkpointing,
  and restart recovery.
- Graph audit events for every lifecycle transition.
- Compatibility mode with concurrency set to one.

### Excluded

- Concurrent file modification.
- Worktree, container, or filesystem-overlay isolation.
- Language or build-system execution profiles.
- File read/write-set inference and leases.
- Parallel build, test, formatting, dependency installation, or Git operations.
- Dynamic model-owned topology and a reusable general DAG scheduler.
- Dynamic borrowing of unused child budget in the first release.

## Alternatives considered

### 1. Work-Graph-native Explore fan-out/fan-in — selected

The selected Work-Graph persists the batch as first-class typed state and the
ExecutionSession runtime owns dispatch and join. This reuses the repository's
existing role contracts, checkpoints, trusted session binding, budget accounting,
and graph audit trail.

This requires more explicit state than a one-off `join_all`, but it preserves the
project's recovery and audit guarantees.

### 2. Batch the existing `task` tool

The root agent could issue several task calls concurrently. This is smaller in
code size, but the parallel relationship, join result, and recovery state would
sit outside the Work-Graph. Auditing would not be able to explain the batch as a
single graph decision, and restart recovery would be fragmented.

### 3. Introduce a generic DAG executor

A generic executor could later support parallel implementation, arbitrary joins,
and distributed workers. It is unnecessary for read-only exploration and would
duplicate coordinator and ExecutionSession responsibilities before the product
has evidence that broader parallelism is required.

## Graph structure

The composed plan may include the following bounded fragment:

```text
Begin
  |
ExploreFanOut
  |-- Explore A --|
  |-- Explore B --|--> ExploreJoin --> Implement --> Compile --> Test --> Verify
  `-- Explore C --|
```

`ExploreFanOut` and `ExploreJoin` are coordinator-owned control transitions, not
LLM agents. The top-level plan contains one Explore batch node; its one-to-four
units are a bounded nested execution subtree persisted in `WorkState`, not
additional top-level `WorkGraphPlanNode` values. Every child role is
`NodeType::Explore`. Validation enforces:

- fan-out has one to four declared units;
- each Explore unit has exactly one incoming fan-out relation and one outgoing
  join relation;
- no Explore unit connects directly to Implement, Complete, or another Explore;
- Join is the only path from the batch to the existing serial graph;
- the single batch node remains within the existing top-level graph-size bound;
- the nested subtree independently enforces its hard width of four and is
  included in recursive blast-radius accounting.

Renderers expand the nested units visually so the observable diagram retains the
fan-out/fan-in shape even though the persisted top-level plan has one batch node.

## Data model

The persisted state introduces the following conceptual types. Exact Rust field
names may follow established module conventions.

```rust
struct ExploreBatch {
    batch_id: String,
    status: ExploreBatchStatus,
    max_concurrency: u8,
    total_budget: ExploreBudget,
    units: Vec<ExploreUnit>,
}

struct ExploreUnit {
    unit_id: String,
    question: String,
    status: ExploreUnitStatus,
    child_agent_id: Option<String>,
    budget: ExploreBudget,
    report: Option<ExploreReport>,
    failure: Option<ExploreFailure>,
}
```

Unit states are:

```text
Pending -> Running -> Completed
                  |-> Failed
                  |-> TimedOut
                  `-> Cancelled
```

Batch states are:

```text
Pending -> Running -> Joining -> Completed
                           |-> Partial
                           `-> Failed
```

All terminal unit states are immutable except through an explicit recovered
dispatch transition for a unit that was persisted as Running but whose process no
longer exists. A repeated report for the same completed `(batch_id, unit_id,
child_agent_id)` is idempotent. A different child identity cannot overwrite it.

The joined result retains the declaration order of units, independent of child
completion order. It contains each successful structured report and an explicit
failure record for every unsuccessful unit.

## Tool surface and trusted identity

### `decompose_exploration`

The trusted root context submits one to four exploration questions. The tool may
accept a requested concurrency not exceeding the configured and hard limits; the
coordinator selects the effective value. The complete proposal is validated
before any batch state or child reservation is persisted.

The model cannot submit child IDs, producer roles, terminal status, graph edges,
or budget values outside the closed coordinator policy.

### `submit_explore_report`

Only a live child pre-bound as `NodeType::Explore` for the active
`(session, node, batch, unit, attempt)` may submit a report. Identity comes from
trusted `ToolContext`, never tool input. The runtime rejects cross-unit, stale,
duplicate-conflicting, and root-agent submissions.

The report is structured and distinguishes evidence, file/symbol references,
findings, and unresolved questions. It cannot declare verification success or
select the next graph edge.

## Read-only enforcement

Parallel Explore uses a dedicated effective permission profile derived from the
Org-Graph contract but narrowed at dispatch time:

```text
can_spawn    = false
can_mutate_fs = false
can_exec     = false
```

This narrowing is unconditional and cannot be relaxed by `explore_readonly`.
The executor filters tools using their registered `is_read_only()` declaration.
An empty capability allow-list must not restore wildcard access after the
parallel profile is applied.

The dispatch path excludes at least:

- file create, edit, write, delete, move, and patch tools;
- `exec_command`, scripts, test runners, and background execution;
- Git mutation and commit helpers;
- approval, node lifecycle, decomposition, and task-spawn tools;
- external tools whose state behavior is unknown.

A forbidden call produces a typed boundary violation, terminates that unit, and
is persisted in the graph audit. Other units may finish, but the violation is
never converted into a normal report.

## Scheduling and budget

The ExecutionSession scheduler owns a bounded queue. It starts at most
`effective_max_concurrency` children and starts the next pending child when a slot
becomes available. Child identity is reserved and checkpointed before its future
may execute.

Budget is hierarchical:

- the parent allocates a fixed total batch budget;
- the coordinator assigns each unit a bounded child budget;
- concurrency does not multiply the total allocation;
- unused unit budget returns to the parent when the batch joins;
- units cannot borrow from siblings in the first release.

The scheduler may use Tokio concurrency primitives, but no lock may be held while
awaiting a child future or model/tool execution. State transitions are applied in
short write-lock sections and checkpointed before externally visible dispatch or
completion is acknowledged.

## Join and failure semantics

- A successful batch has every unit Completed.
- A partial batch has at least one Completed unit and at least one Failed,
  TimedOut, Cancelled, or boundary-violating unit.
- A failed batch has no successful reports.
- No ordinary unit failure is automatically retried in the first release.
- Partial results are returned to the root agent with explicit failure metadata.
  The root may continue using those results or request a later serial exploration
  for missing evidence.
- A failed batch cannot automatically enter Implement. The root must make a new
  explicit serial recovery decision within existing Work-Graph policy.
- A partial batch may enter Implement only after the root receives the joined
  result; the audit records that implementation proceeded with incomplete
  exploration.
- Root cancellation cancels pending and live children and checkpoints the batch
  terminal state.
- A panic or join error is converted to a typed unit failure and cannot leave the
  batch permanently Running.

## Recovery

On daemon restart, the runtime loads the checkpointed batch with its active
WorkState:

- Completed reports are retained and never rerun.
- Pending units return to the bounded queue.
- Running units whose child process no longer exists receive a new child identity
  and a new dispatch audit event; the stale identity remains in history.
- Joining is recomputed from persisted terminal unit states and is idempotent.
- Completed, Partial, and Failed batches do not dispatch children.
- Recovery never reruns compile, test, or VerifyGate anchors.

## Audit and rendering

The graph audit adds typed events equivalent to:

```text
ExploreBatchCreated
ExploreUnitReserved
ExploreUnitDispatched
ExploreUnitCompleted
ExploreUnitFailed
ExploreUnitTimedOut
ExploreUnitCancelled
ExploreBoundaryViolation
ExploreBatchJoined
ExploreBatchRecovered
```

Events include trusted session/node/batch/unit identity, attempt, effective
concurrency, budget charges, structured failure category, and timestamps. They do
not persist unrestricted hidden model reasoning.

Table, JSON, DOT, and Mermaid rendering show the fan-out width, join status,
successful/failed counts, and declaration-order child labels. Rendering is
deterministic regardless of completion order.

## Component changes

- `src/org_graph/work_graph_plan.rs`: declare and validate the bounded parallel
  Explore fragment.
- `src/org_graph/work_state.rs`: persist batch, unit, report, failure, and audit
  state with field-level permissions.
- `src/exec_session/explore_batch.rs`: own atomic creation, bounded dispatch,
  join, cancellation, and recovery.
- `src/exec_session/runtime_store.rs`: restore active batches in the trusted
  per-session runtime.
- `src/tools/meta/task/`: reuse child-agent execution after applying the narrowed
  parallel Explore contract.
- `src/permissions/` and the tool executor: enforce fail-closed read-only tool
  filtering independently of the normal Explore setting.
- contextual tool registration: expose `decompose_exploration` to the trusted
  root and `submit_explore_report` only to a bound Explore child.
- `src/org_graph/render.rs` and CLI audit output: expose batch topology and
  outcomes.

The new scheduler remains in `exec_session`; `org_graph` stays pure and does not
gain async or I/O dependencies. `tools/` does not depend on `agent/`.

## Testing

### Pure state and validation

- Reject zero or more than four units with zero persistence.
- Reject malformed graph edges and graph-size overflow.
- Cover every legal unit and batch transition.
- Prove terminal report idempotency and cross-unit identity rejection.
- Prove joined output order is declaration order.
- Cover Completed, Partial, and Failed joins.

### Permission enforcement

- With `explore_readonly = false`, parallel Explore still cannot mutate files.
- Reject command execution, Git mutation, background processes, lifecycle tools,
  and nested spawning.
- Accept explicitly registered read-only search and file-inspection tools.
- Treat absent or ambiguous `is_read_only()` metadata as mutating.
- Preserve existing serial Explore configuration behavior.

### Concurrency and budget

- Observe no more than the effective concurrency limit running at once.
- Complete children out of order and verify deterministic joining.
- Concurrent reports do not lose state or double-charge budget.
- Cancellation and timeout leave no live registered children.
- Concurrency one matches serial scheduling behavior.
- Total token and round allocation is unchanged by fan-out width.

### Recovery

- Crash before dispatch, after reservation, while children run, after partial
  completion, and during join.
- Completed reports do not rerun.
- Lost Running children receive new identities without accepting stale reports.
- Join recovery is idempotent.
- No recovery path repeats compile/test/verify anchors.

### End-to-end performance

Run a real daemon scenario with three independent read-only Explore children that
each block for approximately two seconds in a controlled test adapter. With
concurrency two, wall-clock duration must be materially below the approximately
six-second serial baseline and the trace must prove overlap. Exact timing margins
must be generous enough for CI variance; concurrency event assertions are the
primary correctness oracle.

The E2E flow also proves that Implement cannot start before Join, no workspace
file changes during Explore, and final completion still requires the existing
serial compile/test/verify gates.

## Rollout

1. Land typed state and pure validation without exposing tools.
2. Land read-only contract narrowing and permission tests.
3. Add bounded dispatch, join, audit, and recovery behind a disabled feature
   setting.
4. Add contextual tools and enable concurrency one for compatibility testing.
5. Enable default concurrency two after E2E recovery and permission suites pass.
6. Measure exploration wall-clock share, failure rate, token use, and boundary
   violations before considering parallel verification or isolated parallel
   implementation.

## Success criteria

- Independent Explore children demonstrably overlap in production runtime.
- Parallel Explore produces zero workspace mutations, including when ordinary
  Explore is configured writable.
- No more than four children exist in a batch and no more than the effective
  concurrency limit run simultaneously.
- Partial failure, cancellation, and daemon restart converge to a durable
  terminal or recoverable state without duplicated reports or anchors.
- Existing serial implementation and verification semantics remain unchanged.
- The feature makes no assumptions about repository language, build system, or
  artifact cache layout.
