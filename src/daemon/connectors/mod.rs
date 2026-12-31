//! IM connector framework — pluggable connectors that bridge external chat
//! platforms into the daemon's session/run pipeline.
//!
//! Task 1.2 scope: only the admission/persistence sub-modules. The runtime
//! (`ConnectorManager`, `ImConnector`, `ConnectorContext`) arrives in Task 1.3.

pub mod audit;
pub mod context;
pub mod identity;
pub mod session_map;
