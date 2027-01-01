pub mod background;
pub mod git_operations;
pub mod kill_session;
pub mod recall;
pub mod run_shell_command;
pub mod run_test;
pub mod sandbox_exec;
pub mod session_manager;
pub mod start_shell_session;
pub mod test_output;
pub mod write_stdin;

/// Default yield window before an interactive command tool returns partial
/// output (milliseconds). Shared by `start_shell_session` and `write_stdin`.
pub(crate) const DEFAULT_YIELD_TIME_MS: u64 = 1000;
/// Default output cap (characters) for interactive command tools.
pub(crate) const DEFAULT_MAX_OUTPUT_CHARS: usize = 4000;
/// Default wall-clock timeout (seconds) for `exec_background`.
pub(crate) const DEFAULT_BACKGROUND_TIMEOUT_SECS: u64 = 300;

pub use background::{BackgroundManager, BackgroundResult, BackgroundTool};
pub use git_operations::GitOperationsTool;
pub use kill_session::KillSessionTool;
pub use recall::RecallOutputTool;
pub use run_shell_command::RunShellCommandTool;
pub use session_manager::CommandSessionManager;
pub use start_shell_session::StartShellSessionTool;
pub use write_stdin::WriteStdinTool;

pub use run_test::RunTestTool;
