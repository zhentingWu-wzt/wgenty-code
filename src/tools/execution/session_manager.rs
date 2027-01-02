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
    command: String,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Child>,
    state: Arc<SessionState>,
    /// Wall-clock millis of the last read/write touching this session. Used
    /// by the idle sweep to reap abandoned long-running sessions whose owner
    /// (e.g. the model) never called `write_stdin` again — otherwise their
    /// stdin pipe fd and child process stay alive for the whole agent run.
    last_activity_ms: AtomicU64,
}

/// A running session untouched for this long is considered abandoned and is
/// killed + removed during the next spawn sweep. Generous enough that a model
/// reading output in a few round-trips is never cut off mid-work.
pub(crate) const IDLE_SESSION_TTL_SECS: u64 = 900;

fn monotonic_ms() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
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

/// Append the session status line (session_id / finished / exit_code) to the
/// model-visible tool result content.
///
/// The agent loop only forwards `ToolOutput.content` to the model
/// (`ChatMessage::tool`), not `metadata` — so without this line a model that
/// hits the yield window has no way to learn the session id and cannot
/// continue reading via `write_stdin`.
/// Combine denoised stdout/stderr back into the chunk's `combined` field.
pub fn combine_stream_parts(stdout: &str, stderr: &str) -> String {
    let mut combined = String::new();
    if !stdout.is_empty() {
        combined.push_str(stdout);
    }
    if !stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stderr);
    }
    combined
}

pub fn with_session_status(chunk: &SessionChunk) -> String {
    let exit = chunk
        .exit_code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "null".to_string());
    let base = chunk.combined.trim_end_matches('\n');
    let status = format!(
        "[session_id={} finished={} exit_code={}]",
        chunk.session_id, chunk.finished, exit
    );
    if base.is_empty() {
        format!("{status}\n(no output yet; the process is still running — use write_stdin with this session_id to read more)")
    } else if chunk.finished {
        format!("{base}\n{status}")
    } else {
        format!(
            "{base}\n{status}\n(process still running — use write_stdin with this session_id to read more output)"
        )
    }
}

impl CommandSessionManager {
    /// Original command text that started `session_id`, while the session is
    /// still registered (used by `write_stdin` to attribute a completed chunk).
    pub async fn session_command(&self, session_id: u64) -> Option<String> {
        self.sessions
            .read()
            .await
            .get(&session_id)
            .map(|handle| handle.command.clone())
    }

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
            command: command.to_string(),
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            state,
            last_activity_ms: AtomicU64::new(monotonic_ms()),
        });

        self.sessions.write().await.insert(session_id, handle);
        // Opportunistic sweep: drop sessions whose owner stopped polling them.
        self.reap_idle_sessions(IDLE_SESSION_TTL_SECS).await;
        Ok(session_id)
    }

    /// Kill and remove running sessions that have not been read or written for
    /// `ttl_secs`. Prevents abandoned `start_shell_session` sessions (where
    /// the model never followed up with `write_stdin`) from holding stdin pipe
    /// fds and child processes for the lifetime of the agent run.
    ///
    /// Returns the number of sessions reaped. Best-effort: a failed kill still
    /// drops the handle so the fd is released.
    pub async fn reap_idle_sessions(&self, ttl_secs: u64) -> usize {
        let ttl_ms = ttl_secs.saturating_mul(1000);
        let now = monotonic_ms();
        let idle: Vec<(u64, Arc<CommandSessionHandle>)> = {
            let sessions = self.sessions.read().await;
            sessions
                .iter()
                .filter(|(_, h)| {
                    now.saturating_sub(h.last_activity_ms.load(Ordering::Relaxed)) >= ttl_ms
                })
                .map(|(id, h)| (*id, Arc::clone(h)))
                .collect()
        };
        let mut reaped = 0;
        for (id, handle) in idle {
            let mut child = handle.child.lock().await;
            let _ = child.kill().await;
            drop(child);
            drop(handle.stdin.lock().await.take());
            let removed = {
                let mut sessions = self.sessions.write().await;
                sessions
                    .get(&id)
                    .is_some_and(|current| Arc::ptr_eq(current, &handle))
                    && sessions.remove(&id).is_some()
            };
            if removed {
                reaped += 1;
            }
        }
        reaped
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
        handle
            .last_activity_ms
            .store(monotonic_ms(), Ordering::Relaxed);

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
        let exit_code = *handle.state.exit_status.read().await;
        let finished = exit_code.is_some();
        let readers_done = handle.state.readers_done.load(Ordering::Acquire) >= 2;
        // Once the child exited and both pipe readers hit EOF, the byte buffers
        // are final: a trailing incomplete UTF-8 sequence can be lossily
        // decoded now instead of being kept back forever (which would stall
        // the offset and block the reap below).
        let stream_closed = finished && readers_done;

        let stdout = Self::slice_incremental(
            &stdout_bytes,
            &handle.state.stdout_offset,
            max_output_chars,
            stream_closed,
        )
        .await;
        let stderr = Self::slice_incremental(
            &stderr_bytes,
            &handle.state.stderr_offset,
            max_output_chars,
            stream_closed,
        )
        .await;
        // While a session is still running, chunks are arbitrary byte windows.
        // Never apply a stateful/lossy filter to them; only strip terminal
        // control noise so the model isn't charged for progress-bar redraws.
        // Full filtering happens once `finished` and the complete buffers are
        // available to `start_shell_session`/`write_stdin`.
        let (stdout, stderr) = if finished {
            (stdout, stderr)
        } else {
            (
                Self::denoise_incremental(&stdout),
                Self::denoise_incremental(&stderr),
            )
        };

        // Reap once the process has exited, both pipe readers hit EOF, AND
        // every buffered byte was handed to the caller. If output was capped
        // by `max_output_chars` the remainder stays buffered for a follow-up
        // `write_stdin`, so reaping now would lose it. Without this, finished
        // sessions — and their ChildStdin pipe write fd — stay in the map
        // forever; every start_shell_session call creates a new session, so
        // the leak grows linearly and eventually exhausts the process fd
        // limit ("Too many open files").
        let stdout_drained = *handle.state.stdout_offset.lock().await >= stdout_bytes.len();
        let stderr_drained = *handle.state.stderr_offset.lock().await >= stderr_bytes.len();
        if finished && stdout_drained && stderr_drained && readers_done {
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
        stream_closed: bool,
    ) -> String {
        let mut offset = offset_lock.lock().await;
        if *offset >= bytes.len() {
            return String::new();
        }

        let start = *offset;
        let available = &bytes[start..];
        // Consume at most `max_output_chars` chars (0 = unlimited), but bound
        // the result to bytes that decode cleanly: an incomplete trailing
        // multi-byte sequence stays buffered for the next call so it is not
        // mangled into U+FFFD. Once the stream is closed no further bytes can
        // arrive, so the tail is decoded lossily now. The offset advances by
        // exactly the bytes returned, so anything beyond the cap is never
        // dropped.
        let max_bytes = if stream_closed {
            available.len()
        } else {
            Self::complete_utf8_boundary(available)
        };
        let decodable = &available[..max_bytes];
        let text_all = String::from_utf8_lossy(decodable).to_string();
        let total_chars = text_all.chars().count();
        let cap_chars = if max_output_chars == 0 {
            total_chars
        } else {
            max_output_chars
        };
        let consumed = Self::take_prefix_bytes(decodable, cap_chars);
        *offset = start + consumed;

        if consumed < available.len() {
            let text = String::from_utf8_lossy(&decodable[..consumed]).to_string();
            let shown_chars = text.chars().count();
            return format!(
                "{}\n\n... (truncated: {} of {} chars shown; more output buffered — call write_stdin with this session_id to read the rest)",
                text, shown_chars, total_chars
            );
        }
        text_all
    }

    /// Remove ANSI escapes and carriage-return progress redraws from an
    /// intermediate chunk without altering offsets or buffered bytes.
    fn denoise_incremental(text: &str) -> String {
        let stripped = crate::rtk::filters::git::strip_ansi(text);
        let mut out = String::with_capacity(stripped.len());
        for line in stripped.lines() {
            // A progress redraw line (`\r`-separated) only needs its final
            // visible state; trailing whitespace is visual noise.
            let visible = line.rsplit('\r').next().unwrap_or(line);
            out.push_str(visible.trim_end());
            out.push('\n');
        }
        if !stripped.ends_with('\n') {
            while out.ends_with('\n') {
                out.pop();
            }
        }
        out
    }

    /// Byte length of the longest prefix of `bytes` that ends on a complete
    /// UTF-8 character boundary (an incomplete trailing multi-byte sequence is
    /// left out).
    fn complete_utf8_boundary(bytes: &[u8]) -> usize {
        match std::str::from_utf8(bytes) {
            Ok(_) => bytes.len(),
            // `valid_up_to` is a guaranteed char boundary; everything after it
            // is the incomplete/invalid tail.
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            // A genuinely invalid byte: consume through it (lossy-decoded to
            // U+FFFD) rather than stalling the stream forever.
            Err(_) => bytes.len(),
        }
    }

    /// Byte length of the longest prefix of `bytes` whose UTF-8 lossy decoding
    /// contains at most `max_chars` characters. `bytes` is expected to be on
    /// a clean char boundary (`complete_utf8_boundary`).
    fn take_prefix_bytes(bytes: &[u8], max_chars: usize) -> usize {
        if max_chars == 0 {
            return 0;
        }
        let text = String::from_utf8_lossy(bytes);
        text.char_indices()
            .nth(max_chars)
            .map(|(byte_idx, _)| byte_idx)
            .unwrap_or(bytes.len())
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
                message: format!(
                    "Session not found: {}. The session may have exited or been reaped; start a new one with start_shell_session instead of retrying the same id.",
                    session_id
                ),
                code: Some("session_not_found".to_string()),
                exit_code: None,
            })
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

    #[test]
    fn incremental_denoise_strips_ansi_and_progress_redraws() {
        let raw = "\x1b[32mcompiling\x1b[0m\nstep 1\rstep 2\rstep 3   \n";
        let cleaned = CommandSessionManager::denoise_incremental(raw);
        assert_eq!(cleaned, "compiling\nstep 3\n");
    }

    #[test]
    fn incremental_denoise_preserves_partial_line() {
        let cleaned = CommandSessionManager::denoise_incremental("partial-chunk");
        assert_eq!(cleaned, "partial-chunk");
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

    #[cfg(unix)] // `sleep`/`echo` are Unix shell builtins.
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

    fn chunk(stdout: &str, finished: bool, exit_code: Option<i32>) -> SessionChunk {
        SessionChunk {
            session_id: 7,
            stdout: stdout.to_string(),
            stderr: String::new(),
            combined: stdout.to_string(),
            exit_code,
            finished,
        }
    }

    #[test]
    fn status_line_marks_unfinished_session_as_running() {
        let out = with_session_status(&chunk("partial\n", false, None));
        assert!(out.contains("partial"));
        assert!(out.contains("[session_id=7 finished=false exit_code=null]"));
        assert!(
            out.contains("write_stdin"),
            "must tell the model how to continue reading: {out}"
        );
    }

    #[test]
    fn status_line_on_empty_output_still_exposes_session_id() {
        let out = with_session_status(&chunk("", false, None));
        assert!(out.contains("[session_id=7 finished=false exit_code=null]"));
        assert!(out.contains("write_stdin"));
    }

    #[test]
    fn status_line_on_finished_session_reports_exit_code_without_hint() {
        let out = with_session_status(&chunk("done\n", true, Some(0)));
        assert!(out.contains("[session_id=7 finished=true exit_code=0]"));
        assert!(
            !out.contains("write_stdin"),
            "finished output should not nag about continuing: {out}"
        );
    }

    #[tokio::test]
    async fn capped_output_is_buffered_not_dropped() {
        let mgr = CommandSessionManager::new();

        // 12 chars with a 5-char cap: the first read must return 5, and the
        // remainder must still be readable through subsequent calls.
        let session_id = mgr
            .spawn("printf 'abcdefghijkl'", None, yolo())
            .await
            .expect("spawn should succeed");

        let first = mgr
            .read_incremental(session_id, 5_000, 5)
            .await
            .expect("read should succeed");
        assert!(first.stdout.starts_with("abcde"), "got: {:?}", first.stdout);
        assert!(
            first.stdout.contains("more output buffered"),
            "truncation must point at write_stdin: {:?}",
            first.stdout
        );

        let second = mgr
            .read_incremental(session_id, 0, 5)
            .await
            .expect("second read should succeed");
        assert!(
            second.stdout.starts_with("fghij"),
            "got: {:?}",
            second.stdout
        );

        let third = mgr
            .read_incremental(session_id, 0, 5)
            .await
            .expect("third read should succeed");
        assert!(third.stdout.starts_with("kl"), "got: {:?}", third.stdout);
        assert!(third.finished, "all output drained, process exited");
    }

    #[tokio::test]
    async fn idle_sessions_are_reaped_after_ttl() {
        let mgr = CommandSessionManager::new();

        let session_id = mgr
            .spawn("sleep 30", None, yolo())
            .await
            .expect("spawn should succeed");
        assert_eq!(mgr.sessions.read().await.len(), 1);

        // ttl=0 sweeps everything whose last activity is in the past.
        let reaped = mgr.reap_idle_sessions(0).await;
        assert_eq!(reaped, 1);
        assert_eq!(mgr.sessions.read().await.len(), 0);
        let err = mgr.read_incremental(session_id, 0, 100).await.unwrap_err();
        assert_eq!(err.code.as_deref(), Some("session_not_found"));
    }

    #[tokio::test]
    async fn recent_activity_keeps_session_alive() {
        let mgr = CommandSessionManager::new();

        let session_id = mgr
            .spawn("sleep 30", None, yolo())
            .await
            .expect("spawn should succeed");

        // A generous TTL must not reap a session that was just touched.
        let reaped = mgr.reap_idle_sessions(IDLE_SESSION_TTL_SECS).await;
        assert_eq!(reaped, 0);
        let _ = mgr.kill_session(session_id).await;
    }

    #[cfg(unix)] // `printf`/`sleep` are Unix shell builtins.
    #[tokio::test]
    async fn multibyte_utf8_split_across_reads_is_not_mangled() {
        let mgr = CommandSessionManager::new();

        // "中" (e4 b8 ad) is written in two chunks with a pause in between so
        // the first read sees an incomplete trailing sequence.
        let session_id = mgr
            .spawn(
                "printf '\\344'; sleep 0.3; printf '\\270\\255'",
                None,
                yolo(),
            )
            .await
            .expect("spawn should succeed");

        let first = mgr
            .read_incremental(session_id, 50, 10_000)
            .await
            .expect("read should succeed");
        assert!(
            !first.stdout.contains('\u{FFFD}'),
            "incomplete UTF-8 tail must not be lossily decoded mid-stream: {:?}",
            first.stdout
        );

        let rest = mgr
            .read_incremental(session_id, 5_000, 10_000)
            .await
            .expect("second read should succeed");
        assert!(
            rest.stdout.contains('中'),
            "the reassembled character must arrive intact: {:?}",
            rest.stdout
        );
        assert!(rest.finished);
    }
}
