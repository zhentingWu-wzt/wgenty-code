//! Daemon-owned bang shell (`! <command>`): per-session state, process
//! spawn via [`CommandSessionManager`], streaming `shell_output` events,
//! cwd carry-over and cancel. Pure helpers (script wrapping, sentinel
//! parsing, cwd decision) live here too so they are unit-testable without
//! a process. HTTP handlers are at the bottom.

use crate::daemon::run_loop::{publish_session_event, SessionEventKind};
use crate::daemon::state::DaemonState;
use crate::sandbox::{EffectiveMode, SandboxManager};
use crate::tools::execution::session_manager::CommandSessionManager;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Poll cadence of the per-command reader loop.
const SHELL_READ_YIELD_MS: u64 = 150;

/// Per-session bang shell state. Created lazily on the first `!` and removed
/// by [`SessionShellManager::cleanup`]. Locks are std: every critical
/// section is a single map/path op and is never held across an `.await`.
struct ShellState {
    /// Working root the state was created for; a different root on the next
    /// `run_command` (session re-bound / reused after `/clear`) resets state.
    root: PathBuf,
    cwd: RwLock<PathBuf>,
    /// Monotonic per command; `fetch_add` returns the generation to use.
    generation: AtomicU64,
    /// generation → CommandSessionManager proc id.
    running: Mutex<HashMap<u64, u64>>,
}

/// Daemon-wide owner of per-session bang shell state. Holds no reference to
/// `DaemonState` (which owns this manager) to avoid an `Arc` cycle; callers
/// pass `&Arc<DaemonState>` per call and only the spawned reader keeps a
/// clone for its lifetime.
pub struct SessionShellManager {
    states: RwLock<HashMap<String, Arc<ShellState>>>,
    /// Mirrors `ToolRegistry::with_project_root` (`src/tools/mod.rs:223`):
    /// sandboxed so `!` honours the session's permission mode like the agent
    /// shell tools do. The policy's `workdir` is the spawn cwd.
    sessions: Arc<CommandSessionManager>,
    /// Generations for which `cancel` was requested; the reader marks the
    /// terminal event `cancelled: true` so clients render `^C`.
    cancelled: Mutex<HashSet<(String, u64)>>,
}

impl Default for SessionShellManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionShellManager {
    pub fn new() -> Self {
        Self {
            states: RwLock::new(HashMap::new()),
            sessions: Arc::new(
                CommandSessionManager::new().with_sandbox(Arc::new(SandboxManager::new())),
            ),
            cancelled: Mutex::new(HashSet::new()),
        }
    }

    /// Spawn `command` for `session_id` and return its generation. Streaming
    /// output is published as `shell_output` events from a detached reader
    /// task. Failures that happen before a process exists are published as a
    /// terminal event (`exit_code: -1`) so the user sees why, then returned
    /// as `Err` for the HTTP layer.
    pub async fn run_command(
        self: &Arc<Self>,
        state: &Arc<DaemonState>,
        session_id: &str,
        command: &str,
    ) -> Result<u64, String> {
        let root = state.effective_session_root(session_id).await;
        let shell_state = self.state_for(session_id, root.clone()).await;

        // Design §4: `$SHELL` problems are surfaced, never silently ignored.
        // The wrapper re-reads `$SHELL` inside `sh -c` (`exec "$SHELL"`), so
        // this pre-check only decides whether to refuse early with a clean
        // error; the value itself is not passed through.
        if let Err(message) = resolve_login_shell() {
            let generation = shell_state.generation.fetch_add(1, Ordering::Relaxed);
            publish_shell_output(
                state,
                session_id,
                generation,
                command,
                &format!("! shell unavailable: {message}"),
                Some(-1),
                false,
                None,
            );
            return Err(message);
        }

        let mode: EffectiveMode = state.effective_permission(session_id).await.effective_mode;
        let generation = shell_state.generation.fetch_add(1, Ordering::Relaxed);
        let cwd = shell_state.cwd.read().expect("shell cwd lock").clone();
        let wrapped = wrap_bang_command(command);

        // spawn 失败（典型：cwd 已被删除）→ 以工作根重试一次。
        let proc = match self.sessions.spawn(&wrapped, Some(cwd.clone()), mode).await {
            Ok(proc) => proc,
            Err(first_err) => {
                tracing::warn!(
                    session_id,
                    cwd = %cwd.display(),
                    error = %first_err.message,
                    "bang shell spawn failed at cwd; retrying at the session root"
                );
                match self
                    .sessions
                    .spawn(&wrapped, Some(root.clone()), mode)
                    .await
                {
                    Ok(proc) => {
                        *shell_state.cwd.write().expect("shell cwd lock") = root.clone();
                        proc
                    }
                    Err(second_err) => {
                        publish_shell_output(
                            state,
                            session_id,
                            generation,
                            command,
                            &format!("! failed to start: {}", second_err.message),
                            Some(-1),
                            false,
                            None,
                        );
                        return Err(second_err.message);
                    }
                }
            }
        };
        shell_state
            .running
            .lock()
            .expect("shell running lock")
            .insert(generation, proc);

        // 首事件 = 空 chunk 回执（发布先于 reader 启动，保证 seq 顺序）：
        // 客户端用事件携带的 command 字段立即建块，无需等子进程产出第一
        // 字节。daemon 不回显命令文本——客户端自己渲染 `$ command` 块头，
        // 回显会导致命令行双显（spec 4.5：块首行 `$ echo hi` 仅一次）。
        publish_shell_output(
            state, session_id, generation, command, "", None, false, None,
        );

        tokio::spawn(read_shell_output(
            self.clone(),
            state.clone(),
            session_id.to_string(),
            shell_state,
            generation,
            command.to_string(),
            proc,
        ));
        Ok(generation)
    }

    /// Get-or-create the session's state; lazily reset it when the session's
    /// effective root changed (session reuse after `/clear`, worktree
    /// re-bind), killing anything still running under the old root.
    ///
    /// 重置时 **generation 不归零**：事件载荷没有 run_id，客户端只靠
    /// `(session_id, generation)` 区分命令——旧根下被取消的命令与新根下的
    /// 新命令若共用 generation 会被混为一谈。新状态从旧计数器**继续**。
    async fn state_for(&self, session_id: &str, root: PathBuf) -> Arc<ShellState> {
        let existing = self
            .states
            .read()
            .expect("shell states lock")
            .get(session_id)
            .cloned();
        let mut next_generation = 1;
        if let Some(existing) = existing {
            if existing.root == root {
                return existing;
            }
            // Different root: tear the stale state down, then fall through
            // to create a fresh one below.
            self.kill_running(session_id, &existing).await;
            next_generation = existing.generation.load(Ordering::Relaxed);
            self.states
                .write()
                .expect("shell states lock")
                .remove(session_id);
        }
        let fresh = Arc::new(ShellState {
            root: root.clone(),
            cwd: RwLock::new(root),
            generation: AtomicU64::new(next_generation),
            running: Mutex::new(HashMap::new()),
        });
        let mut map = self.states.write().expect("shell states lock");
        map.entry(session_id.to_string())
            .or_insert_with(|| fresh.clone())
            .clone()
    }

    /// Interrupt one command (`None` = the newest running generation).
    /// Returns true when a kill was delivered; a proc that already finished
    /// and was reaped by `read_incremental` yields false (nothing to do).
    pub fn cancel(&self, session_id: &str, generation: Option<u64>) -> bool {
        let Some(shell_state) = self
            .states
            .read()
            .expect("shell states lock")
            .get(session_id)
            .cloned()
        else {
            return false;
        };
        let (generation, proc) = {
            let running = shell_state.running.lock().expect("shell running lock");
            let Some(generation) = generation.or_else(|| running.keys().copied().max()) else {
                return false;
            };
            match running.get(&generation) {
                Some(proc) => (generation, *proc),
                None => return false,
            }
        };
        self.cancelled
            .lock()
            .expect("cancelled lock")
            .insert((session_id.to_string(), generation));
        // `kill_session` is async; the kill is delivered from a detached
        // task so `cancel` stays synchronous for the HTTP/WS layer. The
        // `cancelled` flag inserted above is what the reader consults, so
        // the terminal event is correct even if the proc is reaped first.
        let sessions = Arc::clone(&self.sessions);
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            if let Err(e) = sessions.kill_session(proc).await {
                // session_not_found: read_incremental already reaped it.
                if e.code.as_deref() != Some("session_not_found") {
                    tracing::warn!(session_id, generation, proc, error = %e.message, "bang shell kill failed");
                }
            }
        });
        true
    }

    /// Running generations (ascending) — used by tests and debugging.
    pub fn running_generations(&self, session_id: &str) -> Vec<u64> {
        let Some(shell_state) = self
            .states
            .read()
            .expect("shell states lock")
            .get(session_id)
            .cloned()
        else {
            return Vec::new();
        };
        let mut gens: Vec<u64> = shell_state
            .running
            .lock()
            .expect("shell running lock")
            .keys()
            .copied()
            .collect();
        gens.sort_unstable();
        gens
    }

    /// Current carried-over cwd for diagnostics/tests.
    pub fn current_cwd(&self, session_id: &str) -> Option<PathBuf> {
        self.states
            .read()
            .expect("shell states lock")
            .get(session_id)
            .map(|s| s.cwd.read().expect("shell cwd lock").clone())
    }

    /// Session deleted / archived: kill every running command and drop state.
    pub async fn cleanup(&self, session_id: &str) {
        let existing = self
            .states
            .write()
            .expect("shell states lock")
            .remove(session_id);
        if let Some(existing) = existing {
            self.kill_running(session_id, &existing).await;
        }
    }

    async fn kill_running(&self, session_id: &str, shell_state: &ShellState) {
        let procs: Vec<(u64, u64)> = shell_state
            .running
            .lock()
            .expect("shell running lock")
            .iter()
            .map(|(g, p)| (*g, *p))
            .collect();
        {
            let mut cancelled = self.cancelled.lock().expect("cancelled lock");
            for (generation, _) in &procs {
                cancelled.insert((session_id.to_string(), *generation));
            }
        }
        for (_, proc) in procs {
            // Tolerate session_not_found: read_incremental may have reaped it.
            if let Err(e) = self.sessions.kill_session(proc).await {
                if e.code.as_deref() != Some("session_not_found") {
                    tracing::warn!(session_id, proc, error = %e.message, "bang shell cleanup kill failed");
                }
            }
        }
    }
}

/// Build and publish one `shell_output` event. `command` is repeated on
/// every event so a client that missed the first one can still build its
/// block. `exit_code` is `Some` only on the terminal event; `cancelled` is
/// set there when the user interrupted the command.
#[allow(clippy::too_many_arguments)]
fn publish_shell_output(
    state: &DaemonState,
    session_id: &str,
    generation: u64,
    command: &str,
    chunk: &str,
    exit_code: Option<i32>,
    cancelled: bool,
    cwd_reset: Option<&Path>,
) {
    publish_session_event(
        state,
        session_id,
        SessionEventKind::ShellOutput,
        serde_json::json!({
            "generation": generation,
            "command": command,
            "chunk": chunk,
            "exit_code": exit_code,
            "cancelled": cancelled,
            "cwd_reset": cwd_reset.map(|p| p.to_string_lossy().to_string()),
        }),
    );
}

/// Reader loop for one command. Streams stdout (minus any held-back
/// sentinel tail) and stderr as they arrive; on finish strips the sentinel,
/// applies the three cwd rules, and publishes the terminal event.
///
/// `read_incremental(…, max_output_chars = 0)`: a non-zero cap would inject
/// a "truncated" notice into the stream. The sentinel is parsed from
/// `chunk.stdout` only — `chunk.combined` joins stderr with `\n` and would
/// corrupt it.
///
/// 终态只走 [`finish_shell_command`] 一条路径：它同时负责 cwd 决策、从
/// `running` 摘除、以及发布带 `exit_code` / `cancelled` / `cwd_reset` 的
/// 终态事件。被 cancel 的命令 `exit_code` 固定为 null（spec：按「被中断」
/// 处理），不管子进程被 kill 后报告什么。
async fn read_shell_output(
    manager: Arc<SessionShellManager>,
    state: Arc<DaemonState>,
    session_id: String,
    shell_state: Arc<ShellState>,
    generation: u64,
    command: String,
    proc: u64,
) {
    let mut published_stdout_len: usize = 0;
    let mut stdout_acc = String::new();

    loop {
        let chunk = match manager
            .sessions
            .read_incremental(proc, SHELL_READ_YIELD_MS, 0)
            .await
        {
            Ok(chunk) => chunk,
            Err(e) => {
                // 进程从脚下消失：cancel / cleanup 先 `kill_session` 移除了
                // 句柄（此时本 generation 已在 cancelled 集合里），或被 reap。
                // 前者按「被中断」收尾；后者视为读取失败（exit_code -1），
                // 两种情况下客户端的块都必须闭合而不是悬挂。
                let cancelled = take_cancelled(&manager, &session_id, generation);
                if !cancelled {
                    tracing::warn!(session_id, generation, error = %e.message, "bang shell read failed");
                }
                finish_shell_command(
                    &state,
                    &session_id,
                    &shell_state,
                    generation,
                    &command,
                    "",
                    (!cancelled).then_some(-1),
                    cancelled,
                    None,
                );
                return;
            }
        };

        stdout_acc.push_str(&chunk.stdout);
        // 本轮可发布的 stdout 全文（不含任何 sentinel）：
        //   未结束 → 扣掉可能是未闭合 sentinel 的尾巴（holdback）；
        //   已结束 → 先剥离 sentinel 再发布，否则最后一轮会把闭合的
        //            sentinel 当普通输出推给客户端。
        let (publishable, end_cwd) = if chunk.finished {
            #[cfg(not(windows))]
            {
                split_cwd_sentinel(&stdout_acc)
            }
            #[cfg(windows)]
            {
                (stdout_acc.clone(), None)
            }
        } else {
            let hold = sentinel_holdback_len(&stdout_acc);
            (stdout_acc[..stdout_acc.len() - hold].to_string(), None)
        };
        let mut text: String = if publishable.len() > published_stdout_len {
            let s = publishable[published_stdout_len..].to_string();
            published_stdout_len = publishable.len();
            s
        } else {
            String::new()
        };
        if !chunk.stderr.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&chunk.stderr);
        }

        if chunk.finished {
            let cancelled = take_cancelled(&manager, &session_id, generation);
            finish_shell_command(
                &state,
                &session_id,
                &shell_state,
                generation,
                &command,
                &text,
                if cancelled { None } else { chunk.exit_code },
                cancelled,
                end_cwd,
            );
            return;
        }

        if !text.is_empty() {
            publish_shell_output(
                &state,
                &session_id,
                generation,
                &command,
                &text,
                None,
                false,
                None,
            );
        }
    }
}

/// 取出并清除本 generation 的 cancel 标记（reader 收尾时调用，恰一次）。
fn take_cancelled(manager: &SessionShellManager, session_id: &str, generation: u64) -> bool {
    manager
        .cancelled
        .lock()
        .expect("cancelled lock")
        .remove(&(session_id.to_string(), generation))
}

/// Publish the terminal event, apply the cwd decision and forget the proc.
/// `tail` is the not-yet-published stdout/stderr of the final poll (sentinel
/// already stripped). The cancel flag must already have been consumed by
/// [`take_cancelled`].
#[allow(clippy::too_many_arguments)]
fn finish_shell_command(
    state: &DaemonState,
    session_id: &str,
    shell_state: &ShellState,
    generation: u64,
    command: &str,
    tail: &str,
    exit_code: Option<i32>,
    cancelled: bool,
    end_cwd: Option<PathBuf>,
) {
    shell_state
        .running
        .lock()
        .expect("shell running lock")
        .remove(&generation);
    let cwd_reset = match decide_cwd(exit_code, cancelled, end_cwd, &shell_state.root) {
        CwdDecision::Keep => None,
        CwdDecision::Adopt(path) => {
            *shell_state.cwd.write().expect("shell cwd lock") = path;
            None
        }
        CwdDecision::Reset(root) => {
            *shell_state.cwd.write().expect("shell cwd lock") = root.clone();
            Some(root)
        }
    };
    publish_shell_output(
        state,
        session_id,
        generation,
        command,
        tail,
        exit_code,
        cancelled,
        cwd_reset.as_deref(),
    );
}

/// Sentinel printed by the wrapped script after the user command so the
/// daemon learns the shell's final `$PWD`. `\x01`/`\x03` are chosen because
/// they essentially never occur in terminal output. Leading `\n` separates
/// it from the command's own last line.
pub(crate) const CWD_SENTINEL_PREFIX: &str = "\n\x01CWD:";
pub(crate) const CWD_SENTINEL_SUFFIX: char = '\x03';

/// Body run by the shell: `{ cmd }` preserves multi-line input semantics,
/// `$?` is captured and re-raised via `exit` so the daemon reads the real
/// exit status from the process (never from text). POSIX only: the sentinel
/// is appended; Windows gets no sentinel (cwd is not carried over).
pub(crate) fn bang_inner_script(command: &str) -> String {
    #[cfg(not(windows))]
    {
        format!("{{ {command}\n}}\n__c=$?\nprintf '\\n\\x01CWD:%s\\x03\\n' \"$PWD\"\nexit $__c")
    }
    #[cfg(windows)]
    {
        format!("{{ {command}\n}}\nexit $?")
    }
}

/// POSIX single-quote `s` for safe embedding in `sh -c`.
pub(crate) fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Full command handed to `CommandSessionManager::spawn` (which runs it via
/// `sh -c`). POSIX: `exec` the user's login shell so aliases/rc semantics
/// match an interactive terminal; Windows: the inner script as-is.
pub(crate) fn wrap_bang_command(command: &str) -> String {
    #[cfg(not(windows))]
    {
        format!(
            "exec \"$SHELL\" -c {}",
            sh_single_quote(&bang_inner_script(command))
        )
    }
    #[cfg(windows)]
    {
        bang_inner_script(command)
    }
}

/// Resolve `$SHELL`. Design §4: a missing/unusable login shell is an error
/// that is surfaced to the user, never a silent fallback to `/bin/sh`.
pub(crate) fn resolve_login_shell() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        Ok(PathBuf::from("/bin/sh"))
    }
    #[cfg(not(windows))]
    {
        let raw = std::env::var("SHELL").unwrap_or_default();
        let shell = PathBuf::from(raw.trim());
        if shell.as_os_str().is_empty() {
            return Err("$SHELL is not set; set it to your login shell to use `!`".to_string());
        }
        if !shell.is_file() {
            return Err(format!(
                "$SHELL points to a missing file: {}",
                shell.display()
            ));
        }
        // The Global Constraints require "not executable -> Err" here, not a
        // deferred failure: a `chmod -x` shell would otherwise surface as an
        // opaque exit-126 only after spawn.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if !std::fs::metadata(&shell)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(true)
            {
                return Err(format!("$SHELL is not executable: {}", shell.display()));
            }
        }
        Ok(shell)
    }
}

/// Strip the **last** complete sentinel from `text`. Returns the body and
/// the parsed path. An incomplete sentinel (no closing `\x03`) is treated
/// as "no sentinel": the text is returned unchanged. Even if the command's
/// own output contains the sentinel literal, only the last occurrence is
/// removed — the worst case is a wrong cwd that the three-rule policy
/// then keeps or resets; completion and exit code never depend on it.
pub(crate) fn split_cwd_sentinel(text: &str) -> (String, Option<PathBuf>) {
    let Some(start) = text.rfind(CWD_SENTINEL_PREFIX) else {
        return (text.to_string(), None);
    };
    let after = &text[start + CWD_SENTINEL_PREFIX.len()..];
    let Some(end_rel) = after.find(CWD_SENTINEL_SUFFIX) else {
        return (text.to_string(), None);
    };
    let path = PathBuf::from(&after[..end_rel]);
    let mut body = String::with_capacity(text.len());
    body.push_str(&text[..start]);
    // Skip the sentinel's trailing "\n" (printf adds it) if present.
    let rest = &after[end_rel + CWD_SENTINEL_SUFFIX.len_utf8()..];
    body.push_str(rest.strip_prefix('\n').unwrap_or(rest));
    (body, Some(path))
}

/// Number of trailing **bytes** of `accumulated_stdout` that may belong to a
/// not-yet-complete sentinel and therefore must not be streamed to clients.
/// Zero once the sentinel is closed (it is removed from the body on finish
/// via [`split_cwd_sentinel`]).
pub(crate) fn sentinel_holdback_len(accumulated_stdout: &str) -> usize {
    if let Some(open) = accumulated_stdout.rfind(CWD_SENTINEL_PREFIX) {
        let tail = &accumulated_stdout[open..];
        if !tail.contains(CWD_SENTINEL_SUFFIX) {
            return tail.len();
        }
        return 0;
    }
    // Longest suffix of the text that is a proper prefix of the sentinel
    // marker (so a chunk boundary splitting "\n\x01CWD:" is still held).
    let marker = &CWD_SENTINEL_PREFIX[..CWD_SENTINEL_PREFIX.len() - 1]; // "\n\x01CWD" (prefix without ':')
    (1..=marker.len())
        .rev()
        .find(|&n| accumulated_stdout.ends_with(&marker[..n]))
        .unwrap_or(0)
}

/// Outcome of the three cwd rules (design §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CwdDecision {
    Keep,
    Adopt(PathBuf),
    Reset(PathBuf),
}

/// 0 exit + end cwd inside root → adopt; 0 exit + outside → reset to root;
/// anything else (non-zero, cancelled, signal, no sentinel) → keep.
pub(crate) fn decide_cwd(
    exit_code: Option<i32>,
    cancelled: bool,
    end_cwd: Option<PathBuf>,
    root: &Path,
) -> CwdDecision {
    if exit_code != Some(0) || cancelled {
        return CwdDecision::Keep;
    }
    let Some(end) = end_cwd else {
        return CwdDecision::Keep;
    };
    if is_within_root(&end, root) {
        CwdDecision::Adopt(end)
    } else {
        CwdDecision::Reset(root.to_path_buf())
    }
}

/// Canonicalize both sides (falling back to the raw path when canonicalize
/// fails, e.g. the dir vanished) and test `starts_with`.
pub(crate) fn is_within_root(path: &Path, root: &Path) -> bool {
    /// Canonicalize the longest existing ancestor and re-append the
    /// not-yet-existing tail. A plain `canonicalize().unwrap_or(raw)` is
    /// asymmetric: when `root` exists but `root/a/b` does not, one side
    /// resolves `/var` → `/private/var` (macOS) while the other keeps the raw
    /// form, and `starts_with` fails on identical prefixes. In production the
    /// `$PWD` reported by the sentinel always exists, so this only bit the
    /// tests — but correctness must not hinge on that coincidence.
    fn norm(p: &Path) -> PathBuf {
        if let Ok(c) = p.canonicalize() {
            return c;
        }
        let mut ancestor = p.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while let Some(name) = ancestor.file_name().map(ToOwned::to_owned) {
            tail.push(name);
            if !ancestor.pop() {
                break;
            }
            if let Ok(c) = ancestor.canonicalize() {
                let mut resolved = c;
                for seg in tail.iter().rev() {
                    resolved.push(seg);
                }
                return resolved;
            }
        }
        p.to_path_buf()
    }
    norm(path).starts_with(norm(root))
}

#[cfg(test)]
mod pure_tests {
    use super::*;

    #[test]
    fn inner_script_preserves_exit_status_and_multi_line_commands() {
        let s = bang_inner_script("cd /tmp\nfalse");
        assert!(s.starts_with("{ cd /tmp\nfalse\n}"), "got: {s:?}");
        #[cfg(not(windows))]
        {
            assert!(s.contains("__c=$?"));
            assert!(s.contains("exit $__c"));
            assert!(s.contains("printf '\\n\\x01CWD:%s\\x03\\n' \"$PWD\""));
        }
        #[cfg(windows)]
        assert!(s.contains("exit $?"));
    }

    #[cfg(not(windows))]
    #[test]
    fn wrap_executes_login_shell_with_single_quoted_inner() {
        let w = wrap_bang_command("echo 'it''s'");
        assert!(w.starts_with(r#"exec "$SHELL" -c '"#), "got: {w:?}");
        // 内层单引号被转义为 '\''
        assert!(w.contains(r"'\''"), "inner quotes must be escaped: {w:?}");
        assert!(w.ends_with('\''));
    }

    #[test]
    fn single_quote_escapes_embedded_quotes() {
        assert_eq!(sh_single_quote("a'b"), "'a'\\''b'");
        assert_eq!(sh_single_quote("plain"), "'plain'");
    }

    #[test]
    fn split_sentinel_strips_last_occurrence_and_returns_cwd() {
        // 真实形态：命令输出 "out1\n" + printf 自带的前导 "\n\x01CWD:…"。
        let (body, cwd) = split_cwd_sentinel("out1\n\n\x01CWD:/tmp\x03\n");
        assert_eq!(body, "out1\n");
        assert_eq!(cwd, Some(PathBuf::from("/tmp")));
    }

    /// 命令输出里含有 sentinel 字面量时，只取**最后一个**。
    #[test]
    fn split_sentinel_matches_only_the_last_occurrence() {
        // 真实形态：命令输出（含伪造 sentinel 字面量）+ printf 的前导 "\n"。
        let (body, cwd) =
            split_cwd_sentinel("fake \x01CWD:/etc\x03\nreal\n\n\x01CWD:/real/dir\x03\n");
        assert_eq!(body, "fake \x01CWD:/etc\x03\nreal\n");
        assert_eq!(cwd, Some(PathBuf::from("/real/dir")));
    }

    /// 截断的 sentinel（无闭合 \x03）视为无 sentinel，输出原样。
    #[test]
    fn split_sentinel_truncated_returns_text_unchanged() {
        let (body, cwd) = split_cwd_sentinel("partial\n\x01CWD:/tm");
        assert_eq!(body, "partial\n\x01CWD:/tm");
        assert_eq!(cwd, None);
    }

    #[test]
    fn split_sentinel_without_sentinel_returns_text_unchanged() {
        let (body, cwd) = split_cwd_sentinel("plain output\n");
        assert_eq!(body, "plain output\n");
        assert_eq!(cwd, None);
    }

    /// 跨 chunk：末尾若是未闭合 sentinel 或其前缀，必须被 hold back。
    /// 字节数按 brief Step 4 公式：`CWD_SENTINEL_PREFIX.len() + <path>.len()`。
    #[test]
    fn holdback_keeps_unclosed_sentinel_and_partial_prefix() {
        assert_eq!(
            sentinel_holdback_len("hello\n"),
            1,
            "trailing '\\n' may start a sentinel"
        );
        assert_eq!(sentinel_holdback_len("hello\n\x01CW"), 4);
        assert_eq!(sentinel_holdback_len("hello\n\x01CWD:/tmp"), 10);
        assert_eq!(
            sentinel_holdback_len("hello\n\x01CWD:/tmp\x03\n"),
            0,
            "closed sentinel needs no holdback"
        );
        assert_eq!(sentinel_holdback_len("hello"), 0);
    }

    /// 每个测试独占一个临时目录（Drop 时自动删除），避免跨运行/跨测试的固定路径污染。
    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().expect("create scratch dir")
    }

    #[test]
    fn decide_cwd_adopts_only_on_success_inside_root() {
        let dir = scratch();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(
            decide_cwd(Some(0), false, Some(root.join("sub")), &root),
            CwdDecision::Adopt(root.join("sub"))
        );
        // 非 0 退出：不变
        assert_eq!(
            decide_cwd(Some(1), false, Some(root.join("sub")), &root),
            CwdDecision::Keep
        );
        // 被中断：不变
        assert_eq!(
            decide_cwd(Some(0), true, Some(root.join("sub")), &root),
            CwdDecision::Keep
        );
        // 信号退出（None）：不变
        assert_eq!(
            decide_cwd(None, false, Some(root.join("sub")), &root),
            CwdDecision::Keep
        );
        // 无 sentinel：不变
        assert_eq!(decide_cwd(Some(0), false, None, &root), CwdDecision::Keep);
    }

    #[test]
    fn decide_cwd_resets_to_root_when_escaping_on_success() {
        let dir = scratch();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("elsewhere");
        assert_eq!(
            decide_cwd(Some(0), false, Some(outside), &root),
            CwdDecision::Reset(root.clone())
        );
        // `..` 越界：通过 canonicalize 判定。end_cwd 在生产中来自真实 `$PWD`
        //（必存在），故先建目录再判定（canonicalize 只对存在的路径生效）。
        let escaped = root.join("..").join("pbs-outside");
        std::fs::create_dir_all(&escaped).unwrap();
        assert_eq!(
            decide_cwd(Some(0), false, Some(escaped), &root),
            CwdDecision::Reset(root)
        );
    }

    #[test]
    fn is_within_root_rejects_sibling_prefix_and_dotdot() {
        let dir = scratch();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        assert!(is_within_root(&root.join("a/b"), &root));
        // 同前缀的兄弟目录：字符串 `starts_with` 会误判为在内，必须靠路径段比较。
        let sibling = root.with_file_name(format!(
            "{}-sibling",
            root.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&sibling).unwrap();
        assert!(
            !is_within_root(&sibling, &root),
            "sibling with same prefix is outside"
        );
        // `..` 需经 canonicalize 解析：先建目录（canonicalize 只对存在的路径生效）。
        assert!(!is_within_root(&root.join(".."), &root));
    }
}

#[cfg(test)]
mod manager_tests {
    use crate::agent::runtime::{EventSink, RuntimeEvent};
    use crate::daemon::run_loop::{DaemonEventSink, SessionEvent, SessionEventKind};
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use std::sync::Arc;
    use std::time::Duration;

    async fn test_state() -> (Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let app = AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        (Arc::new(DaemonState::new(app).await), temp)
    }

    /// 收集某个 session 的全部 shell_output 事件直到出现终态（exit_code 非空
    /// 或 cancelled），最多等 15s。返回 (事件列表, 终态事件)。
    ///
    /// 并行命令的终态事件可能以任意顺序到达：不匹配的事件放进 `stash`
    /// 留给后续 drain，而不是丢弃（brief 参考实现里 `continue` 会把先到的
    /// 另一条命令的终态吞掉，导致后续 drain 超时）。
    async fn drain_until_terminal(
        rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
        stash: &mut Vec<SessionEvent>,
        sid: &str,
        generation: u64,
    ) -> (Vec<SessionEvent>, SessionEvent) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut events = Vec::new();
        let is_terminal =
            |e: &SessionEvent| !e.data["exit_code"].is_null() || e.data["cancelled"] == true;
        loop {
            // 先看 stash 里有没有属于本 generation 的（可能是上次 drain 时
            // 先到的终态）。
            if let Some(pos) = stash
                .iter()
                .position(|e| e.data["generation"].as_u64() == Some(generation))
            {
                let ev = stash.remove(pos);
                events.push(ev.clone());
                if is_terminal(&ev) {
                    return (events, ev);
                }
                continue;
            }
            let ev = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("timed out waiting for terminal shell_output")
                .expect("hub open");
            if ev.session_id != sid {
                continue;
            }
            if ev.data["generation"].as_u64() != Some(generation) {
                stash.push(ev);
                continue;
            }
            let terminal = is_terminal(&ev);
            events.push(ev.clone());
            if terminal {
                return (events, ev);
            }
        }
    }

    fn joined_chunks(events: &[SessionEvent]) -> String {
        events
            .iter()
            .map(|e| e.data["chunk"].as_str().unwrap_or(""))
            .collect()
    }

    /// 起始 cwd = effective_session_root（= working_dir），成功后采纳子目录，
    /// 下一条命令在子目录里执行；`cd ..` 回到根。覆盖 2.3 / 2.4 / 2.7「起始 cwd」。
    #[tokio::test]
    #[serial_test::serial]
    async fn cwd_is_carried_over_between_successful_commands() {
        let (state, temp) = test_state().await;
        let sid = "sess-cwd-carry";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();

        let gen = state
            .shell
            .run_command(&state, sid, "mkdir -p sub && cd sub && pwd")
            .await
            .expect("spawn");
        let (evs, terminal) = drain_until_terminal(&mut rx, &mut stash, sid, gen).await;
        assert_eq!(terminal.data["exit_code"], 0);
        let out = joined_chunks(&evs);
        assert!(
            out.contains("sub"),
            "first command must run at the session root and print the subdir: {out:?}"
        );
        assert!(
            !out.contains('\u{1}'),
            "sentinel must never reach clients: {out:?}"
        );
        // 事件契约：每个事件都带 command；首事件是空 chunk 建块回执
        // （exit_code null）——客户端据此建块并自行渲染 `$ command` 头，
        // daemon 不回显命令文本以避免双显。
        assert!(
            evs.iter()
                .all(|e| e.data["command"] == "mkdir -p sub && cd sub && pwd"),
            "command must be repeated on every event"
        );
        assert_eq!(evs[0].data["chunk"], "");
        assert!(evs[0].data["exit_code"].is_null());
        assert_eq!(terminal.data["cancelled"], false);
        assert!(terminal.data["cwd_reset"].is_null());

        let gen2 = state
            .shell
            .run_command(&state, sid, "pwd")
            .await
            .expect("spawn 2");
        let (evs2, terminal2) = drain_until_terminal(&mut rx, &mut stash, sid, gen2).await;
        assert_eq!(terminal2.data["exit_code"], 0);
        assert!(
            joined_chunks(&evs2).contains("sub"),
            "second command inherits the subdir"
        );
        assert_eq!(state.shell.running_generations(sid), Vec::<u64>::new());

        let gen3 = state
            .shell
            .run_command(&state, sid, "cd .. && pwd")
            .await
            .expect("spawn 3");
        let (_, terminal3) = drain_until_terminal(&mut rx, &mut stash, sid, gen3).await;
        assert_eq!(terminal3.data["exit_code"], 0);
        let cwd = state.shell.current_cwd(sid).expect("state exists");
        assert_eq!(
            cwd.canonicalize().unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }

    /// 非 0 退出不采纳 cwd（即使命令 cd 到了子目录）。
    #[tokio::test]
    #[serial_test::serial]
    async fn non_zero_exit_keeps_previous_cwd() {
        let (state, temp) = test_state().await;
        let sid = "sess-cwd-nonzero";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        let gen = state
            .shell
            .run_command(&state, sid, "cd / && false")
            .await
            .expect("spawn");
        let (_, terminal) = drain_until_terminal(&mut rx, &mut stash, sid, gen).await;
        assert_eq!(terminal.data["exit_code"], 1);
        assert!(terminal.data["cwd_reset"].is_null());
        assert_eq!(
            state
                .shell
                .current_cwd(sid)
                .unwrap()
                .canonicalize()
                .unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }

    /// 0 退出但越出工作根 → cwd 重置为工作根，终态事件带 cwd_reset。
    #[tokio::test]
    #[serial_test::serial]
    async fn escaping_root_on_success_resets_cwd_with_notice() {
        let (state, temp) = test_state().await;
        let sid = "sess-cwd-escape";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        let gen = state
            .shell
            .run_command(&state, sid, "cd / && pwd")
            .await
            .expect("spawn");
        let (_, terminal) = drain_until_terminal(&mut rx, &mut stash, sid, gen).await;
        assert_eq!(terminal.data["exit_code"], 0);
        assert_eq!(
            terminal.data["cwd_reset"],
            temp.path()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(
            state
                .shell
                .current_cwd(sid)
                .unwrap()
                .canonicalize()
                .unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }

    /// 两个 session 的 cwd 互不影响。
    #[tokio::test]
    #[serial_test::serial]
    async fn sessions_are_isolated() {
        let (state, temp) = test_state().await;
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        let a = state
            .shell
            .run_command(&state, "iso-a", "mkdir -p a && cd a")
            .await
            .unwrap();
        drain_until_terminal(&mut rx, &mut stash, "iso-a", a).await;
        let b = state
            .shell
            .run_command(&state, "iso-b", "true")
            .await
            .unwrap();
        drain_until_terminal(&mut rx, &mut stash, "iso-b", b).await;
        assert_eq!(
            state
                .shell
                .current_cwd("iso-a")
                .unwrap()
                .canonicalize()
                .unwrap(),
            temp.path().join("a").canonicalize().unwrap()
        );
        assert_eq!(
            state
                .shell
                .current_cwd("iso-b")
                .unwrap()
                .canonicalize()
                .unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }

    /// cancel 精确终止一条命令，按「被中断」处理：终态事件 cancelled=true，
    /// exit_code 为 null，cwd 不变；另一条并行命令不受影响。覆盖 2.5。
    #[tokio::test]
    #[serial_test::serial]
    async fn cancel_marks_terminal_event_cancelled_and_keeps_cwd() {
        let (state, temp) = test_state().await;
        let sid = "sess-cancel";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        let long = state
            .shell
            .run_command(&state, sid, "cd / && sleep 30")
            .await
            .expect("spawn long");
        let quick = state
            .shell
            .run_command(&state, sid, "true")
            .await
            .expect("spawn quick");
        drain_until_terminal(&mut rx, &mut stash, sid, quick).await;

        assert!(
            state.shell.cancel(sid, Some(long)),
            "cancel must find the running proc"
        );
        let (_, terminal) = drain_until_terminal(&mut rx, &mut stash, sid, long).await;
        assert_eq!(terminal.data["cancelled"], true);
        assert!(terminal.data["exit_code"].is_null());
        assert_eq!(
            state
                .shell
                .current_cwd(sid)
                .unwrap()
                .canonicalize()
                .unwrap(),
            temp.path().canonicalize().unwrap()
        );
        // 已结束/不存在的 generation：容错返回 false，不 panic
        assert!(!state.shell.cancel(sid, Some(9999)));
        // 已结束的 generation 不再出现在 running 集合里
        assert_eq!(state.shell.running_generations(sid), Vec::<u64>::new());
    }

    /// cleanup 终止全部运行中命令并移除状态；对不存在的 session 是 no-op。覆盖 2.6。
    #[tokio::test]
    #[serial_test::serial]
    async fn cleanup_kills_running_commands_and_drops_state() {
        let (state, _temp) = test_state().await;
        let sid = "sess-cleanup";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        let g1 = state
            .shell
            .run_command(&state, sid, "sleep 30")
            .await
            .unwrap();
        let g2 = state
            .shell
            .run_command(&state, sid, "sleep 30")
            .await
            .unwrap();
        assert_eq!(state.shell.running_generations(sid).len(), 2);

        state.shell.cleanup(sid).await;
        assert!(state.shell.current_cwd(sid).is_none());
        assert!(state.shell.running_generations(sid).is_empty());
        let t1 = drain_until_terminal(&mut rx, &mut stash, sid, g1).await.1;
        let t2 = drain_until_terminal(&mut rx, &mut stash, sid, g2).await.1;
        assert_eq!(t1.data["cancelled"], true);
        assert_eq!(t2.data["cancelled"], true);
        state.shell.cleanup("never-seen").await; // no-op, no panic
    }

    /// 惰性清理（2.7 / 设计 §4）：同一 session id 被重新绑定到另一个工作根
    /// （`/clear` 后复用或 worktree 重绑）时，下次 `!` 重置 cwd 到新根并
    /// 终止旧根下仍在运行的命令。
    #[tokio::test]
    #[serial_test::serial]
    async fn rebinding_session_to_new_root_resets_state_lazily() {
        let (state, temp) = test_state().await;
        let sid = "sess-rebind";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        let stale = state
            .shell
            .run_command(&state, sid, "sleep 30")
            .await
            .unwrap();
        let g = state
            .shell
            .run_command(&state, sid, "mkdir -p a && cd a")
            .await
            .unwrap();
        drain_until_terminal(&mut rx, &mut stash, sid, g).await;

        let other = temp.path().join("other-root");
        std::fs::create_dir_all(&other).unwrap();
        state.bind_session_worktree(sid, other.clone());
        let g2 = state.shell.run_command(&state, sid, "pwd").await.unwrap();
        // 惰性重置不得复用旧 generation：同一 session 内 generation 必须单调，
        // 否则客户端无法区分旧根下被取消的命令与新根下的新命令。
        assert!(
            g2 > stale,
            "generation must stay monotonic across a root reset: {g2} > {stale}"
        );
        let (_, terminal) = drain_until_terminal(&mut rx, &mut stash, sid, g2).await;
        assert_eq!(terminal.data["exit_code"], 0);
        assert!(state
            .shell
            .current_cwd(sid)
            .unwrap()
            .canonicalize()
            .unwrap()
            .starts_with(other.canonicalize().unwrap()));
        // 旧根下运行中的命令被终止
        let stale_terminal = drain_until_terminal(&mut rx, &mut stash, sid, stale)
            .await
            .1;
        assert_eq!(stale_terminal.data["cancelled"], true);
    }

    /// 验收项：run 内 `DaemonEventSink` 发布的事件与 run 外 `publish_session_event`
    /// （经 manager）发布的事件在**同一 seq 空间**交错严格单调——客户端按 seq
    /// 排序时两条流不会互相覆盖。sink 构造方式同 `tests/integration/daemon_ws_push.rs`。
    #[tokio::test]
    #[serial_test::serial]
    async fn shell_output_events_interleave_monotonically_with_run_sink_events() {
        let (state, _temp) = test_state().await;
        let sid = "sess-interleave";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        let sink = DaemonEventSink::new(
            sid.to_string(),
            "run-1".to_string(),
            state.session_event_hub.clone(),
            state.session_seq_counter(sid),
            state.session_buffer(sid),
        );

        sink.emit(RuntimeEvent::ContentDelta("before".to_string()));
        let gen = state
            .shell
            .run_command(&state, sid, "echo mid")
            .await
            .expect("spawn");
        let (shell_events, terminal) = drain_until_terminal(&mut rx, &mut stash, sid, gen).await;
        sink.emit(RuntimeEvent::ContentDelta("after".to_string()));

        // 订阅者视角：shell 事件已被 drain 消费（并行的 run 内事件进了 stash），
        // 再从 hub 补收 drain 之后发布的 sink 事件；合并后按 seq 排序，模拟
        // 客户端的排序逻辑。
        let mut all: Vec<SessionEvent> = shell_events;
        all.append(&mut stash);
        while let Ok(ev) = rx.try_recv() {
            if ev.session_id == sid {
                all.push(ev);
            }
        }
        all.sort_by_key(|e| e.seq);
        let seqs: Vec<(u64, SessionEventKind, String)> = all
            .iter()
            .map(|e| (e.seq, e.kind, e.run_id.clone()))
            .collect();
        assert!(
            seqs.iter()
                .any(|(_, k, _)| *k == SessionEventKind::ContentDelta),
            "run-internal events must be present: {seqs:?}"
        );
        assert!(
            seqs.iter()
                .any(|(_, k, _)| *k == SessionEventKind::ShellOutput),
            "shell events must be present: {seqs:?}"
        );
        // run 内事件带 run_id，shell 事件 run_id 为空（run 外发布）。
        assert!(seqs
            .iter()
            .any(|(_, k, r)| *k == SessionEventKind::ContentDelta && r == "run-1"));
        assert!(seqs
            .iter()
            .any(|(_, k, r)| *k == SessionEventKind::ShellOutput && r.is_empty()));
        // 两条发布路径共用同一 seq 空间：按到达序（已按 seq 排序）严格递增，
        // 且**没有重复 seq**——重复意味着两条路径各自维护了计数器。
        for w in seqs.windows(2) {
            assert!(
                w[1].0 > w[0].0,
                "seq must be strictly increasing across both publishers: {seqs:?}"
            );
        }
        // 真正的交错：shell 终态事件的 seq 夹在两条 run 内事件的 seq 之间。
        let run_seqs: Vec<u64> = seqs
            .iter()
            .filter(|(_, k, _)| *k == SessionEventKind::ContentDelta)
            .map(|(s, _, _)| *s)
            .collect();
        assert_eq!(
            run_seqs.len(),
            2,
            "exactly two run-internal events: {seqs:?}"
        );
        assert!(
            run_seqs[0] < terminal.seq && terminal.seq < run_seqs[1],
            "shell terminal seq {} must sit between run events {:?}: {seqs:?}",
            terminal.seq,
            run_seqs
        );
    }

    /// `$SHELL` 不可用时：已发布 `exit_code: -1` 的终态事件并返回 Err（设计 §4）。
    #[tokio::test]
    #[serial_test::serial]
    async fn missing_shell_publishes_terminal_failure_and_returns_err() {
        let (state, temp) = test_state().await;
        let sid = "sess-noshell";
        let mut rx = state.session_event_hub.subscribe();
        let mut stash = Vec::new();
        // 唯一修改 env 的测试；`set_var` 在 Rust 2024 是 unsafe。
        let previous = std::env::var("SHELL").ok();
        unsafe { std::env::set_var("SHELL", temp.path().join("no-such-shell")) };
        let result = state.shell.run_command(&state, sid, "echo hi").await;
        match previous {
            Some(v) => unsafe { std::env::set_var("SHELL", v) },
            None => unsafe { std::env::remove_var("SHELL") },
        }
        assert!(result.is_err(), "missing $SHELL must be surfaced as Err");
        let (_, terminal) = drain_until_terminal(&mut rx, &mut stash, sid, 1).await;
        assert_eq!(terminal.data["exit_code"], -1);
        assert_eq!(terminal.data["command"], "echo hi");
        assert!(terminal.data["chunk"].as_str().unwrap().contains("$SHELL"));
        assert_eq!(state.shell.running_generations(sid), Vec::<u64>::new());
    }
}

// ── HTTP handlers ──────────────────────────────────────────────────────────

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(crate) struct ShellRunRequest {
    #[serde(default)]
    pub command: String,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct ShellRunResponse {
    pub generation: u64,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ShellCancelRequest {
    #[serde(default)]
    pub generation: Option<u64>,
}

/// `POST /api/v1/sessions/:id/shell` — run one `!` command. The session
/// need not exist yet (the TUI mints ids locally and the daemon learns them
/// on first save); an unknown session simply runs at the main working root.
pub(crate) async fn post_shell_command(
    State(state): State<Arc<DaemonState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<ShellRunRequest>,
) -> Response {
    let command = body.command.trim();
    if command.is_empty() {
        return (StatusCode::BAD_REQUEST, "command must not be empty").into_response();
    }
    match state.shell.run_command(&state, &id, command).await {
        Ok(generation) => Json(ShellRunResponse { generation }).into_response(),
        // The failure reason was already published as a terminal
        // `shell_output` so the user sees it in the chat; mirror it here.
        Err(message) => (StatusCode::INTERNAL_SERVER_ERROR, message).into_response(),
    }
}

/// `POST /api/v1/sessions/:id/shell/cancel` — interrupt one command (or the
/// newest when `generation` is omitted). Idempotent: 204 either way.
pub(crate) async fn post_shell_cancel(
    State(state): State<Arc<DaemonState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<Json<ShellCancelRequest>>,
) -> StatusCode {
    let generation = body.and_then(|Json(b)| b.generation);
    state.shell.cancel(&id, generation);
    StatusCode::NO_CONTENT
}
