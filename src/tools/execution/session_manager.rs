use crate::tools::{ToolError, ToolOutput};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Mutex, RwLock};

use crate::sandbox::{shell_command_captured, EffectiveMode, SandboxManager, SandboxProfile};
use crate::tools::execution::sandbox_exec::{
    resolve_for_context, sandbox_infra_tool_error, should_degrade_to_direct,
};

pub struct CommandSessionManager {
    sandbox: Option<Arc<SandboxManager>>,
    sandbox_profile: Option<SandboxProfile>,
    sessions: RwLock<HashMap<u64, Arc<CommandSessionHandle>>>,
    next_id: AtomicU64,
}

struct CommandSessionHandle {
    cwd: PathBuf,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Child>,
    state: Arc<SessionState>,
}

struct SessionState {
    stdout: Mutex<Vec<u8>>,
    stderr: Mutex<Vec<u8>>,
    stdout_offset: Mutex<usize>,
    stderr_offset: Mutex<usize>,
    exit_status: RwLock<Option<i32>>,
    /// Number of pipe readers (stdout/stderr) that reached EOF. When this
    /// hits 2, all pipe output is guaranteed to be in the buffers above.
    readers_done: AtomicU8,
}

#[derive(Debug)]
pub struct SessionChunk {
    pub session_id: u64,
    pub stdout: String,
    pub stderr: String,
    pub combined: String,
    pub exit_code: Option<i32>,
    pub finished: bool,
}

impl CommandSessionManager {
    pub fn new() -> Self {
        Self {
            sandbox: None,
            sandbox_profile: None,
            sessions: RwLock::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Close a finished session's stdin pipe and drop it from the session map.
    ///
    /// The remaining buffers were already drained by the caller, so dropping
    /// the handle releases the stdin pipe write fd and the tokio::process
    /// reaper resources. Readers hit EOF when the child exits and stop on
    /// their own.
    async fn reap_session(&self, session_id: u64, handle: &Arc<CommandSessionHandle>) {
        // Close stdin first so the pipe write fd is released even if another
        // task still holds an Arc to this handle.
        drop(handle.stdin.lock().await.take());

        let mut sessions = self.sessions.write().await;
        // Only remove if we are still the registered handle (a new session
        // could never reuse this id, but the guard keeps the intent explicit).
        if sessions
            .get(&session_id)
            .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            sessions.remove(&session_id);
        }
    }

    /// Attach a sandbox manager. All future spawns will run inside the sandbox.
    pub fn with_sandbox(mut self, sandbox: Arc<SandboxManager>) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    /// Set the sandbox profile for future spawns.
    pub fn with_sandbox_profile(mut self, profile: SandboxProfile) -> Self {
        self.sandbox_profile = Some(profile);
        self
    }

    /// Backend status for tool metadata (or a synthetic "none" when unattached).
    pub fn sandbox_status(&self) -> crate::sandbox::SandboxStatus {
        self.sandbox
            .as_ref()
            .map(|sb| sb.status())
            .unwrap_or_else(|| crate::sandbox::SandboxStatus {
                backend_name: "none".to_string(),
                is_hardware_enforced: false,
                capabilities: vec![],
                diagnostics: vec![],
            })
    }

    pub async fn spawn(
        &self,
        command: &str,
        workdir: Option<PathBuf>,
        mode: EffectiveMode,
    ) -> Result<u64, ToolError> {
        let session_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cwd = workdir.unwrap_or_else(|| PathBuf::from("."));
        let policy = resolve_for_context(mode, Some(cwd.as_path()), None);

        // Prefer sandbox spawn when enabled. HardFail never direct-spawns.
        // DegradeWithMark / disabled → direct with captured stdio.
        let mut child = if policy.enabled {
            if let Some(ref sb) = self.sandbox {
                let profile = self
                    .sandbox_profile
                    .clone()
                    .unwrap_or_else(|| policy.profile.clone());

                match sb.spawn(command, &profile) {
                    Ok(sandboxed) => sandboxed.child,
                    Err(e) => {
                        if !should_degrade_to_direct(policy.fail_mode) {
                            return Err(sandbox_infra_tool_error(&sb.status().backend_name, e));
                        }
                        tracing::warn!(
                            command = %command,
                            backend = %sb.status().backend_name,
                            error = %e,
                            "Sandbox spawn failed; degrading to direct (captured stdio)"
                        );
                        self.spawn_direct(command, &cwd)?
                    }
                }
            } else if should_degrade_to_direct(policy.fail_mode) {
                self.spawn_direct(command, &cwd)?
            } else {
                return Err(sandbox_infra_tool_error(
                    "none",
                    "sandbox manager not attached",
                ));
            }
        } else {
            self.spawn_direct(command, &cwd)?
        };

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| ToolError {
            message: "Failed to capture stdout".to_string(),
            code: Some("stdout_unavailable".to_string()),
            exit_code: None,
        })?;
        let stderr = child.stderr.take().ok_or_else(|| ToolError {
            message: "Failed to capture stderr".to_string(),
            code: Some("stderr_unavailable".to_string()),
            exit_code: None,
        })?;

        let state = Arc::new(SessionState {
            stdout: Mutex::new(Vec::new()),
            stderr: Mutex::new(Vec::new()),
            stdout_offset: Mutex::new(0),
            stderr_offset: Mutex::new(0),
            exit_status: RwLock::new(None),
            readers_done: AtomicU8::new(0),
        });

        Self::spawn_reader(stdout, state.clone(), true);
        Self::spawn_reader(stderr, state.clone(), false);

        let handle = Arc::new(CommandSessionHandle {
            cwd,
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            state,
        });

        self.sessions.write().await.insert(session_id, handle);
        Ok(session_id)
    }

    /// Direct spawn without sandbox (fallback / no-sandbox mode).
    ///
    /// Always uses the shared platform shell helper with captured stdio so
    /// Windows console apps cannot write into the parent TUI.
    fn spawn_direct(
        &self,
        command: &str,
        cwd: &PathBuf,
    ) -> Result<tokio::process::Child, ToolError> {
        let mut cmd = shell_command_captured(command);
        cmd.current_dir(cwd);

        cmd.spawn().map_err(|e| ToolError {
            message: format!("Failed to spawn command: {}", e),
            code: Some("spawn_error".to_string()),
            exit_code: None,
        })
    }

    fn spawn_reader<R>(mut reader: R, state: Arc<SessionState>, is_stdout: bool)
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buf[..n];
                        if is_stdout {
                            state.stdout.lock().await.extend_from_slice(chunk);
                        } else {
                            state.stderr.lock().await.extend_from_slice(chunk);
                        }
                    }
                    Err(_) => break,
                }
            }
            state.readers_done.fetch_add(1, Ordering::Release);
        });
    }

    pub async fn write_stdin(
        &self,
        session_id: u64,
        chars: &str,
        yield_time_ms: u64,
        max_output_chars: usize,
    ) -> Result<SessionChunk, ToolError> {
        let handle = self.get_session(session_id).await?;

        {
            let mut stdin = handle.stdin.lock().await;
            let Some(stdin) = stdin.as_mut() else {
                return Err(ToolError {
                    message: format!("Session {} is not writable", session_id),
                    code: Some("stdin_closed".to_string()),
                    exit_code: None,
                });
            };

            stdin
                .write_all(chars.as_bytes())
                .await
                .map_err(|e| ToolError {
                    message: format!("Failed to write stdin: {}", e),
                    code: Some("stdin_write_error".to_string()),
                    exit_code: None,
                })?;
            stdin.flush().await.map_err(|e| ToolError {
                message: format!("Failed to flush stdin: {}", e),
                code: Some("stdin_flush_error".to_string()),
                exit_code: None,
            })?;
        }

        self.read_incremental(session_id, yield_time_ms, max_output_chars)
            .await
    }

    pub async fn kill_session(&self, session_id: u64) -> Result<ToolOutput, ToolError> {
        let handle = {
            let mut sessions = self.sessions.write().await;
            sessions.remove(&session_id).ok_or_else(|| ToolError {
                message: format!("Session not found: {}", session_id),
                code: Some("session_not_found".to_string()),
                exit_code: None,
            })?
        };

        let mut child = handle.child.lock().await;
        child.kill().await.map_err(|e| ToolError {
            message: format!("Failed to kill session {}: {}", session_id, e),
            code: Some("kill_error".to_string()),
            exit_code: None,
        })?;

        Ok(ToolOutput {
            output_type: "text".to_string(),
            content: format!("Killed session {}", session_id),
            metadata: std::collections::HashMap::from([
                ("session_id".to_string(), serde_json::json!(session_id)),
                ("cwd".to_string(), serde_json::json!(handle.cwd)),
            ]),
        })
    }

    pub async fn read_incremental(
        &self,
        session_id: u64,
        yield_time_ms: u64,
        max_output_chars: usize,
    ) -> Result<SessionChunk, ToolError> {
        let handle = self.get_session(session_id).await?;

        if yield_time_ms > 0 {
            // Poll until the command finishes or yield_time_ms elapses
            // (whichever comes first), instead of sleeping the full yield
            // unconditionally. Short commands return as soon as they exit;
            // long ones still yield after yield_time_ms with finished=false.
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_millis(yield_time_ms);
            loop {
                self.refresh_exit_status(&handle).await;
                if handle.state.exit_status.read().await.is_some()
                    && handle.state.readers_done.load(Ordering::Acquire) >= 2
                    || std::time::Instant::now() >= deadline
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        } else {
            self.refresh_exit_status(&handle).await;
        }

        let stdout_bytes = handle.state.stdout.lock().await.clone();
        let stderr_bytes = handle.state.stderr.lock().await.clone();

        let stdout =
            Self::slice_incremental(&stdout_bytes, &handle.state.stdout_offset, max_output_chars)
                .await;
        let stderr =
            Self::slice_incremental(&stderr_bytes, &handle.state.stderr_offset, max_output_chars)
                .await;
        let exit_code = *handle.state.exit_status.read().await;
        let finished = exit_code.is_some();

        // Reap once the process has exited and both pipe readers hit EOF (all
        // output is in the buffers and has just been sliced out). Without
        // this, finished sessions — and their ChildStdin pipe write fd — stay
        // in the map forever; every start_shell_session call creates a new session,
        // so the leak grows linearly and eventually exhausts the process fd
        // limit ("Too many open files").
        if finished && handle.state.readers_done.load(Ordering::Acquire) >= 2 {
            self.reap_session(session_id, &handle).await;
        }

        let mut combined = String::new();
        if !stdout.is_empty() {
            combined.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&stderr);
        }

        Ok(SessionChunk {
            session_id,
            stdout,
            stderr,
            combined,
            exit_code,
            finished,
        })
    }

    async fn slice_incremental(
        bytes: &[u8],
        offset_lock: &Mutex<usize>,
        max_output_chars: usize,
    ) -> String {
        let mut offset = offset_lock.lock().await;
        if *offset >= bytes.len() {
            return String::new();
        }

        let start = *offset;
        let end = bytes.len();
        *offset = end;

        let text = String::from_utf8_lossy(&bytes[start..end]).to_string();
        Self::truncate_chars(text, max_output_chars)
    }

    async fn refresh_exit_status(&self, handle: &Arc<CommandSessionHandle>) {
        let mut child = handle.child.lock().await;
        if handle.state.exit_status.read().await.is_some() {
            return;
        }

        if let Ok(Some(status)) = child.try_wait() {
            let code = status.code().unwrap_or(-1);
            *handle.state.exit_status.write().await = Some(code);
        }
    }

    async fn get_session(&self, session_id: u64) -> Result<Arc<CommandSessionHandle>, ToolError> {
        self.sessions
            .read()
            .await
            .get(&session_id)
            .cloned()
            .ok_or_else(|| ToolError {
                message: format!("Session not found: {}", session_id),
                code: Some("session_not_found".to_string()),
                exit_code: None,
            })
    }

    fn truncate_chars(input: String, max_output_chars: usize) -> String {
        if max_output_chars == 0 || input.len() <= max_output_chars {
            return input;
        }
        // Find the nearest char boundary at or before max_output_chars
        // to avoid panicking on multi-byte UTF-8 characters.
        let safe_end = input
            .char_indices()
            .take_while(|(i, _)| *i < max_output_chars)
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);

        if safe_end >= input.len() {
            return input;
        }

        let truncated = &input[..safe_end];
        let total_chars = input.chars().count();
        let shown_chars = truncated.chars().count();
        format!(
            "{}\n\n... (truncated: {} of {} chars shown, {} chars omitted)",
            truncated,
            shown_chars,
            total_chars,
            total_chars - shown_chars
        )
    }
}

impl Default for CommandSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sandbox settings are loaded from the user's real config file, so tests
    /// must force a mode that never wraps commands in the OS sandbox
    /// (`EffectiveMode::Yolo` short-circuits to direct spawn) and stays
    /// independent of the host configuration.
    fn yolo() -> EffectiveMode {
        EffectiveMode::Yolo
    }

    #[tokio::test]
    async fn finished_session_is_reaped_after_output_drain() {
        let mgr = CommandSessionManager::new();

        let session_id = mgr
            .spawn("echo drained", None, yolo())
            .await
            .expect("spawn should succeed");

        // Poll until the child exits and both pipe readers hit EOF, then take
        // the output. This read reaps the session before returning its chunk.
        let chunk = mgr
            .read_incremental(session_id, 5_000, 10_000)
            .await
            .expect("read should succeed");
        assert!(chunk.finished, "echo should exit within the yield window");
        assert_eq!(chunk.stdout.trim(), "drained");

        // The session must be gone on the NEXT access: the stdin pipe fd is
        // released instead of leaking one ChildStdin write fd per
        // start_shell_session call.
        let err = mgr.read_incremental(session_id, 0, 100).await.unwrap_err();
        assert_eq!(err.code.as_deref(), Some("session_not_found"));
    }

    #[tokio::test]
    async fn running_session_is_not_reaped_early() {
        let mgr = CommandSessionManager::new();

        let session_id = mgr
            .spawn("sleep 30", None, yolo())
            .await
            .expect("spawn should succeed");

        // While the process is still running, reads must keep the session.
        let chunk = mgr
            .read_incremental(session_id, 200, 1_000)
            .await
            .expect("read should succeed");
        assert!(!chunk.finished);
        let _ = mgr.kill_session(session_id).await;
    }

    #[tokio::test]
    async fn output_arriving_late_is_not_lost_to_early_reap() {
        let mgr = CommandSessionManager::new();

        // A command that prints after a delay: exit status becomes available
        // quickly is NOT the case here (sleep runs first), but this guards the
        // reap condition against being loosened to exit-status-only in the
        // future — the readers_done gate must hold.
        let session_id = mgr
            .spawn("sleep 1; echo late-output", None, yolo())
            .await
            .expect("spawn should succeed");

        let chunk = mgr
            .read_incremental(session_id, 5_000, 10_000)
            .await
            .expect("read should succeed");
        assert!(chunk.finished);
        assert_eq!(
            chunk.stdout.trim(),
            "late-output",
            "output must survive until readers hit EOF"
        );
    }

    #[tokio::test]
    async fn many_sequential_sessions_do_not_accumulate() {
        let mgr = CommandSessionManager::new();

        for i in 0..50 {
            let command = format!("echo iteration-{}", i);
            let session_id = mgr
                .spawn(&command, None, yolo())
                .await
                .expect("spawn should succeed");
            let chunk = mgr
                .read_incremental(session_id, 5_000, 10_000)
                .await
                .expect("read should succeed");
            assert!(chunk.finished, "echo {} should exit promptly", i);
            assert_eq!(chunk.stdout.trim(), format!("iteration-{}", i));

            let remaining = mgr.sessions.read().await.len();
            assert_eq!(
                remaining, 0,
                "finished session {} must be reaped, not accumulated",
                session_id
            );
        }
    }
}
