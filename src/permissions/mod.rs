//! Permissions Module - tool permission governance and sandboxing.
//!
//! Corresponds to the harness permission mechanism: sandboxing, approval
//! workflows, and trust boundaries between the agent and external systems.

pub mod mode_store;
pub mod policy;
pub mod propose;
pub mod shell_readonly;

pub use mode_store::{PermissionModeEntry, PermissionModeStore};
pub use policy::{PermissionRequest, PolicyDecision, ToolPermissionPolicy};
pub use propose::{
    cache_key as propose_cache_key, cache_key_scoped as propose_cache_key_scoped, is_propose_rule,
    propose_gate, propose_permission_request, propose_rule_matches, ProposeApprovalCache,
    ProposeDecision, ProposeScope, PROPOSE_RULE_PREFIX,
};
pub use shell_readonly::is_read_only_shell_command;
