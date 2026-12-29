# Verification Report: unattended-permission-profile

- **Change:** unattended-permission-profile (Propose permission mode)
- **Phase:** comet-verify, verify_mode=full
- **Date:** 2026-12-29
- **Branch:** feature/20261228/unattended-permission-profile
- **Range:** 82b18a2f (design complete) → 22dba76b (final fix)

## Summary

| Dimension | Status |
|-----------|--------|
| Completeness | 23/23 tasks `[x]`; 6 Requirements implemented; 23 Scenarios covered (directly or via the 4.2 e2e scenario) |
| Correctness | 4 CRITICAL found by full verification → all fixed (T17/T18) |
| Coherence | D1–D6 + F1–F5 followed; 11 divergences documented in Design Doc Appendix A |

## What was built

A fifth permission mode `Propose` for unattended runs: read-only tools execute directly; every non-read-only tool call escalates to a human decision, ignoring session approval rules, project rules, and `auto_approves`. A human approval applies to that call and to a byte-identical retry within the same root session + session root (in-memory, process-local, never persisted as a rule, never surviving a restart). TUI (Shift+Tab cycle) and Web (mode chips) expose it; both hide "Always" for Propose asks.

Scope expansion after the final whole-branch review (round 1 BLOCK) added: headless-subagent permission inheritance (RLM/RunScript/model-fallback), RunScript bare-exec fail-closed, the `approve-propose` reactive endpoint for the legacy client-side loop, CLI-headless gating, and session-scoped cache keys. Round 2 confirmed all round-1 findings closed and caught one more Important (approve-propose forgery), fixed in T16 (bind to a registered, one-shot execute ask + exact-16-hex digest).

## Verification evidence (controller-run, fresh)

- `cargo fmt --all -- --check` — clean
- `cargo clippy -p wgenty_code --all-targets -- -D warnings` — clean
- `cargo test -p wgenty_code --lib -- --test-threads=1` — **2761 passed, 0 failed, 1 ignored** (pre-existing tool-metrics flake `execute_with_context_records_only_the_command_head` fails only under parallel execution, also on the base commit — not introduced here)
- `cd web && npm test` — **68 files / 616 tests passed**
- `openspec validate unattended-permission-profile --strict` — valid
- End-to-end Propose scenario (openspec 4.2, commit 56dcdc95): 7 steps all pass — mode set → file_read direct → file_write raises propose ask with Needs You `kind==permission` → approve with always:true (file written, no rule learned, checkpoint captured) → identical retry without ask → changed args re-ask → Normal ignores the propose cache.

## CRITICAL findings (all fixed)

1. **TUI Yolo/AcceptEdits auto-approved Propose asks** (event.rs local-mode auto-answer). Fixed in T17: both branches now skip `propose:` rules and always show the panel. Controller-verified by source inspection.
2. **Fallback scope drift** — model/Task fallback substituted the daemon global cwd for the session root. Fixed in T18 (commit 22dba76b): `SubagentPermissionSeed.session_root` + `seed_or_workdir` restore the original root.
3. **resolve-permission trusted the client-supplied `session_rule`** for Propose classification. Fixed in T17: classification, cache insert, and `approve_rule` now derive from the server-side pending approval (by request_id), never the request body.
4. **`agent.subagent.permission_mode` override was unimplemented.** Fixed in T18: shared `resolve_subagent_mode_override` applied bidirectionally in TaskTool/RLM/RunScript; invalid values follow the root session.

## WARNING items — adjudicated

- **First-vs-retry policy path** (ForceAsk skips policy; retry goes through policy): documented as Design Doc Appendix A3. Behavioural guarantee (every first-time non-read-only call needs approval) preserved; guardian/hooks/checkpoint identical on both paths.
- **Subagent cache owner = child id, `retain_session(root)` doesn't prune it**: accepted (Appendix A10) — bounded (FIFO 4096), in-memory, fail-safe.
- **`/mode` command vs Shift+Tab**: task wording corrected to the actual Shift+Tab affordance (Appendix A9); no slash command exists in this codebase.
- **`/tools/execute` Propose asks skip Needs You**: documented (Appendix A7) — the bridge/ToolPort path covers the Needs You scenario; the legacy endpoint is deprecated compat.
- **`pending_execute_asks` has no cap/expiry**: accepted — in-memory, cleared on restart, one-shot consumption bounds growth per rule.

## Spec drift — documented

All 11 divergences recorded in `docs/superpowers/specs/2026-12-28-unattended-permission-profile-design.md` Appendix A (verify Step 2b option A). None is a silent contradiction; each is a deliberate, adjudicated design decision (cache scoping, reactive approval protocol, mode-gated short-circuit, fail-closed headless, Shift+Tab entry, etc.).

## Final assessment

**Ready for archive.** All 23 tasks complete, all 4 CRITICAL fixed and re-verified, all tests green (controller-run), and every divergence is documented. Remaining items are accepted, bounded, in-memory minor concerns recorded in Appendix A.
