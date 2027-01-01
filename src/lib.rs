//! Wgenty Code Rust — harness-centric agent infrastructure.
//!
//! Module organization mirrors the harness component model:
// Note: historical rustdoc warnings (broken intra-doc links, bare URLs,
// unclosed HTML tags in comments) are allowed crate-wide pending a dedicated
// documentation-hygiene pass. New code must not introduce new doc warnings.
#![allow(rustdoc::broken_intra_doc_links)]
#![allow(rustdoc::private_intra_doc_links)]
#![allow(rustdoc::invalid_html_tags)]
#![allow(rustdoc::bare_urls)]
#![allow(rustdoc::redundant_explicit_links)]
//!   agent/       — core agent loop (s01+s02)
//!   tools/       — agent hands: filesystem, search, execution, meta
//!   knowledge/   — on-demand skill loading + magic docs (s05)
//!   context/     — memory, sessions, compression (s06+s07)
//!   tasks/       — task CRUD + dependency graph (s07+s08)
//!   teams/       — subagents, mailboxes, worktree isolation (s04,s09-s12)
//!   permissions/ — tool governance and sandboxing
//!   api/         — API client + types (thin transport layer)
//!   mcp/         — MCP protocol extensions
//!   cli/         — frontend: args, REPL, TUI, commands
//!   config/      — settings
//!   services/    — background daemons
//!   plugins/     — plugin system
//!   rtk/         — native RTK integration (disabled by default)
//!   sandbox/     — cross-platform OS-level process isolation
//!   state/       — shared application state

pub mod agent;
pub mod api;
pub mod cli;
pub mod config;
pub mod context;
pub mod exec_session;
pub mod knowledge;
pub mod mcp;
pub mod org_graph;
pub mod permissions;
pub mod plugins;
pub mod progress;
pub mod prompts;
pub mod rtk;
pub mod runtime;
pub mod sandbox;
pub mod services;
pub mod state;
pub mod tasks;
pub mod teams;
pub mod tool_metrics;
pub mod tools;
pub mod transcript;
pub mod tui;
pub mod usage;
pub mod utils;
pub mod voice;

// Feature-gated modules
#[cfg(feature = "daemon")]
pub mod daemon;
#[cfg(feature = "i18n")]
pub mod i18n;
#[cfg(feature = "wasm")]
pub mod wasm;

pub use api::{AnthropicClient, ApiClient, ChatMessage};
pub use cli::Cli;
pub use config::Settings;
pub use context::MemoryManager;
pub use knowledge::{
    Skill, SkillCategory, SkillContext, SkillError, SkillExecutor, SkillParams, SkillRegistry,
    SkillResult,
};
pub use mcp::McpManager;
pub use plugins::PluginManager;
pub use runtime::guardian::{Guardian, GuardianConfig, GuardianDecision, RiskLevel};
pub use state::AppState;
pub use tools::ToolRegistry;
pub use voice::VoiceService;

// Feature-gated re-exports
#[cfg(feature = "i18n")]
pub use i18n::Translator;
#[cfg(feature = "wasm")]
pub use wasm::WgentyCodeWasm;
