//! Unified integration test binary.
//!
//! Previously each file in `tests/` compiled as a separate test binary (13
//! binaries), each linking against the full library. Consolidating them into
//! a single binary with modules eliminates 12 redundant link passes, cutting
//! `cargo test` and `cargo clippy --all-targets` compilation time
//! significantly.
//!
//! Test names are namespaced by module, e.g. `integration::tools_test::foo`.
//! `cargo test <name>` still matches by substring.

mod automations_scheduler;
mod codegraph_mcp_e2e;
mod comet_integration_test;
mod connectors;
mod daemon_background_continuation;
mod daemon_conflicts;
mod daemon_events_replay;
mod daemon_global_events;
mod daemon_harness;
mod daemon_subagent_scope;
mod daemon_web_ui;
mod daemon_ws_push;
mod exec_session_e2e;
mod exec_session_node_lifecycle;
mod integration_test;
mod multiagent_collab;
mod needs_you;
mod package_json_test;
mod plugin_loading_test;
mod refactor_e2e_test;
mod skills_test;
mod strict_subagent_isolation;
mod subagent_cli_test;
mod subagent_evaluation;
mod subagent_fallback_test;
mod system_reminder;
mod tool_metrics_e2e;
mod tools_test;
mod unified_subagent_lifecycle;
mod workflow_comet_test;
mod workspace_files_test;
