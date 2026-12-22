# Verification Report — hermetic-test-isolation

Date: 2026-12-22
Branch: dev (direct build on dev, isolation=branch + direct_override recorded)
Range: 1963af54..674cff68 (10 code-bearing commits + docs)

## Commands & Results

| Gate | Command | Result |
|------|---------|--------|
| OpenSpec | `openspec validate hermetic-test-isolation --strict` | PASS — valid (re-checked after spec alignment) |
| Build | `cargo build` | PASS |
| Unit tests | `cargo test --lib` | PASS — **2333 passed, 0 failed**, 3 consecutive stable runs (40.4s/39.1s/41.3s) |
| Lint | `cargo clippy --all-targets -- -D warnings` | PASS — clean (incl. dead_code fix for test fixture) |
| Format | `cargo fmt -- --check` | PASS |
| **D0 byte-hash gate** | sha256(settings/projects/permission-modes.json) before → full suite → after | **3× all OK** — real config byte-identical across three full test runs |
| Production regression | `wgenty-code config set models.context_window 123456` → hash changed → restored to 1000000 | PASS — real-dir write works, no test-guard interference |

## Coverage Against tasks.md (all 17 ticked)

- 1.1–1.3 AppPaths injection: `AppPaths{config_dir}` in utils, `AppState.paths` + `with_paths`; construction chain (PermissionModeStore / ProjectRegistry::load + enable_no_project / MemoryManager via `with_settings_and_global`) derives from injected paths; production default byte-identical.
- 2.1–2.3 Test migration: handlers/tests 48 sites → `with_paths` (zero `AppState::new` remain); `global_event_test_state` post-construction ProjectRegistry swap deleted; run_loop(5)/global_events(1)/ws_push(1) migrated; completeness grep verified.
- 3.1–3.3 Config hardening: audit showed all 15 env/set/save-touching tests already serial (brief's 18/64 was stale counting); `WgentyHomeGuard` RAII implemented with `prev` capture + Drop restore; `seed_legacy_settings_home` returns guard; panic-safety test via `catch_unwind`.
- 4.1–4.3 D0 backstop: `#[cfg(test)]` guard at top of `Settings::save` (before create_dir_all) — reject = target == WGENTY_HOME-bypassing default path AND file exists → panic with path; allow = WGENTY_HOME-set targets (repeat saves included); production `#[cfg(not(test))]` has zero check code.
- 5.1–5.5 Acceptance: byte-hash triple-OK; 3× full-suite stable; clippy/fmt clean; prod `config set` regression PASS; read-only `config_dir()` consumers audited (logging/discovery/migration/daemon-token — read-only, out of scope, daemon-token is CLI/TUI client path).

## Final Review Finding (fixed in 674cff68)

`enable_no_project()` derived the No Project scratch root from `utils::config_dir()` (real home), best-effort-creating the real `~/.wgenty-code/no-project/` on every test construction. Fixed: `enable_no_project_at(injected config_dir/no-project)` — existing test seam; production parity preserved (from_env identical resolution). Scoped re-review: ADDRESSED, no new breakage.

## Divergences / Notes

- Built directly on dev (user-approved isolation=branch post-hoc + direct_override=true, consistent with prior change practice).
- Tool-registry skill/config paths (`ToolRegistry::with_settings`, state.rs:1298) noted by Task 2 as outside this change's surface — deferred; not a user-config corruption vector (no writes).
- mcp::sampling/usage env-race flake (pre-existing, surfaced in Task 1) defused by Tasks 3/5 migration; remaining env usage in tests is fake_home seeding intentionally kept for load_from_disk coverage (Task 5 guard-converted).

## Known Follow-ups (non-blocking)

- OpenSpec archive (`/comet-archive`) pending — merges delta spec into main specs.
- Optional future change: tool-registry path injection for full skill-dir hermeticity.
