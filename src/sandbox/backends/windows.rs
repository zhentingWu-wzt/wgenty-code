//! Windows sandbox backend.
//!
//! Uses Win32 Job Objects for:
//!   - Active process limit (`max_processes`)
//!   - Memory limit (`max_memory_bytes`)
//!   - Kill-on-job-close (process tree dies when the job handle is closed)
//!
//! Processes are created with `CREATE_SUSPENDED`, assigned to the job, then
//! resumed — closing the spawn→assign race where grandchildren could escape
//! the job before assignment completed.
//!
//! Restricted Tokens (filesystem deny-only SIDs) are a planned follow-up;
//! this backend still enforces resource limits and process-tree kill when
//! Job Objects are available.
//!
//! On non-Windows targets this module still compiles as a thin stub so the
//! crate builds cross-platform; `is_available()` is always false off-Windows.

use std::path::Path;

#[cfg(windows)]
use crate::sandbox::{CleanupType, SandboxCleanup};
use crate::sandbox::{SandboxBackend, SandboxError, SandboxProfile, SandboxedChild};

pub struct WindowsBackend;

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsBackend {
    pub fn new() -> Self {
        Self
    }

    fn apply_env(profile: &SandboxProfile, cmd: &mut tokio::process::Command) {
        if !profile.env_allowlist.is_empty() && !profile.env_allowlist.iter().any(|v| v == "*") {
            cmd.env_clear();
            for var in &profile.env_allowlist {
                if let Ok(val) = std::env::var(var) {
                    cmd.env(var, val);
                }
            }
        }
        // Always force non-interactive after allowlist (may have cleared prior env).
        super::apply_noninteractive_env(cmd);
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_TIME,
    };

    /// 100-nanosecond intervals per second (FILETIME unit).
    const HUNDRED_NS_PER_SEC: i64 = 10_000_000;

    pub(super) struct JobHandle(OwnedHandle);

    impl JobHandle {
        pub fn as_raw(&self) -> HANDLE {
            self.0.as_raw_handle() as HANDLE
        }

        /// Encode the raw handle as a decimal string for `SandboxCleanup`.
        pub fn to_cleanup_token(self) -> String {
            let raw = self.0.as_raw_handle() as usize;
            // Leak into cleanup path — CloseHandle runs in perform_cleanup.
            std::mem::forget(self.0);
            raw.to_string()
        }
    }

    pub(super) fn create_job(profile: &SandboxProfile) -> Result<JobHandle, SandboxError> {
        // SAFETY: null security/name → new anonymous job, or INVALID_HANDLE_VALUE.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(SandboxError::ProfileBuild {
                reason: format!(
                    "CreateJobObjectW failed (GetLastError={})",
                    std::io::Error::last_os_error()
                ),
            });
        }
        let owned = unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) };
        let job = JobHandle(owned);

        // SAFETY: zeroed extended limit info is valid for SetInformationJobObject.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        let basic: &mut JOBOBJECT_BASIC_LIMIT_INFORMATION = &mut info.BasicLimitInformation;

        basic.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_JOB_MEMORY;

        basic.ActiveProcessLimit = profile.resources.max_processes.max(1);

        if profile.resources.max_cpu_seconds > 0 {
            basic.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
            basic.PerProcessUserTimeLimit =
                (profile.resources.max_cpu_seconds as i64).saturating_mul(HUNDRED_NS_PER_SEC);
        }

        info.JobMemoryLimit = profile.resources.max_memory_bytes as usize;

        let ok = unsafe {
            SetInformationJobObject(
                job.as_raw(),
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(SandboxError::ProfileBuild {
                reason: format!(
                    "SetInformationJobObject failed (GetLastError={})",
                    std::io::Error::last_os_error()
                ),
            });
        }

        Ok(job)
    }

    pub(super) fn assign_pid_to_job(job: HANDLE, pid: u32) -> Result<(), SandboxError> {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if process.is_null() || process == INVALID_HANDLE_VALUE {
            return Err(SandboxError::ProfileBuild {
                reason: format!(
                    "OpenProcess({pid}) failed (GetLastError={})",
                    std::io::Error::last_os_error()
                ),
            });
        }

        let ok = unsafe { AssignProcessToJobObject(job, process) };
        unsafe {
            CloseHandle(process);
        }
        if ok == 0 {
            return Err(SandboxError::ProfileBuild {
                reason: format!(
                    "AssignProcessToJobObject failed (GetLastError={})",
                    std::io::Error::last_os_error()
                ),
            });
        }
        Ok(())
    }

    /// Resume every thread in `pid` after a `CREATE_SUSPENDED` spawn.
    ///
    /// tokio does not expose the primary thread handle from `Command::spawn`,
    /// so we snapshot threads and call `ResumeThread` on each owned by `pid`.
    pub(super) fn resume_process_threads(pid: u32) -> Result<(), SandboxError> {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        };
        use windows_sys::Win32::System::Threading::{
            OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
        };

        // SAFETY: TH32CS_SNAPTHREAD with process id 0 snapshots all threads.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return Err(SandboxError::Spawn {
                io_error: format!(
                    "CreateToolhelp32Snapshot failed (GetLastError={})",
                    std::io::Error::last_os_error()
                ),
            });
        }

        let mut entry: THREADENTRY32 = unsafe { zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;

        let mut resumed = 0u32;
        let mut ok = unsafe { Thread32First(snap, &mut entry) };
        while ok != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if !thread.is_null() && thread != INVALID_HANDLE_VALUE {
                    // ResumeThread returns previous suspend count, or u32::MAX on error.
                    let prev = unsafe { ResumeThread(thread) };
                    unsafe {
                        CloseHandle(thread);
                    }
                    if prev == u32::MAX {
                        unsafe {
                            CloseHandle(snap);
                        }
                        return Err(SandboxError::Spawn {
                            io_error: format!(
                                "ResumeThread({}) failed (GetLastError={})",
                                entry.th32ThreadID,
                                std::io::Error::last_os_error()
                            ),
                        });
                    }
                    resumed += 1;
                }
            }
            ok = unsafe { Thread32Next(snap, &mut entry) };
        }

        unsafe {
            CloseHandle(snap);
        }

        if resumed == 0 {
            return Err(SandboxError::Spawn {
                io_error: format!(
                    "no threads found to resume for pid {pid} after CREATE_SUSPENDED spawn"
                ),
            });
        }
        Ok(())
    }

    pub(super) fn close_job_token(token: &str) {
        if let Ok(raw) = token.parse::<usize>() {
            if raw != 0 {
                unsafe {
                    CloseHandle(raw as HANDLE);
                }
            }
        }
    }
}

/// Run availability checks and return diagnostic results.
pub fn diagnostic_checks() -> Vec<crate::sandbox::DiagnosticIssue> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::CreateJobObjectW;
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        let job_ok = !handle.is_null() && handle != INVALID_HANDLE_VALUE;
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(handle) };
        }

        vec![crate::sandbox::DiagnosticIssue {
            check: "CreateJobObjectW".into(),
            passed: job_ok,
            detail: if job_ok {
                "Windows Job Objects API is available".into()
            } else {
                "CreateJobObjectW failed — Job Objects unavailable on this system".into()
            },
            fix_suggestion: if !job_ok {
                Some("Job Objects require Windows 8+/Server 2012+. \
                         Not available on restricted Server Core or certain container configurations."
                        .into())
            } else {
                None
            },
        }]
    }
    #[cfg(not(windows))]
    {
        vec![crate::sandbox::DiagnosticIssue {
            check: "platform".into(),
            passed: false,
            detail: "Not running on Windows".into(),
            fix_suggestion: None,
        }]
    }
}

impl SandboxBackend for WindowsBackend {
    fn name(&self) -> &str {
        if cfg!(windows) {
            "job-object"
        } else {
            "windows-stub"
        }
    }

    fn is_available() -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
            use windows_sys::Win32::System::JobObjects::CreateJobObjectW;
            // Probe: can we actually create a Job Object? On restricted Windows
            // configurations (Server Core, some containers) this may fail; fall
            // back to NoneBackend instead of having every spawn fail under
            // HardFail. Mirrors the macOS seatbelt probe pattern.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return false;
            }
            unsafe { CloseHandle(handle) };
            true
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn is_hardware_enforced(&self) -> bool {
        // Job Objects provide kernel-enforced resource limits + kill-on-close.
        // Restricted Token FS isolation is not yet wired.
        cfg!(windows)
    }

    fn capabilities(&self) -> Vec<&str> {
        if cfg!(windows) {
            vec![
                "memory-limit",
                "cpu-limit",
                "process-limit",
                "kill-on-close",
                "env-filter",
            ]
        } else {
            vec!["env-filter"]
        }
    }

    fn spawn(
        &self,
        profile: &SandboxProfile,
        command: &str,
        workdir: Option<&Path>,
    ) -> Result<SandboxedChild, SandboxError> {
        #[cfg(windows)]
        {
            self.spawn_windows(profile, command, workdir)
        }
        #[cfg(not(windows))]
        {
            let mut cmd = super::shell_command_captured(command);
            Self::apply_env(profile, &mut cmd);
            if let Some(dir) = workdir.or(profile.workdir.as_deref()) {
                cmd.current_dir(dir);
            }
            // 独立进程组：Unix 上 background 任务取消时按 PGID 杀整棵进程树。
            // （`#[cfg(windows)]` 的真实路径走 Job Object，见 `spawn_windows`；
            // 直连路径在 Windows 上无 Job 可用，只 kill 直接子进程 —— 已知限制。）
            #[cfg(unix)]
            cmd.process_group(0);
            let child = cmd.spawn().map_err(|e| SandboxError::Spawn {
                io_error: format!("{}", e),
            })?;
            Ok(SandboxedChild {
                child,
                backend_name: "windows-stub".into(),
                cleanup: None,
            })
        }
    }
}

#[cfg(windows)]
impl WindowsBackend {
    fn spawn_windows(
        &self,
        profile: &SandboxProfile,
        command: &str,
        workdir: Option<&Path>,
    ) -> Result<SandboxedChild, SandboxError> {
        let job = win::create_job(profile)?;

        // Platform shell + piped stdio / CREATE_NO_WINDOW.
        use std::os::windows::process::CommandExt;
        let mut cmd = super::shell_command_captured(command);
        // creation_flags replaces the whole mask (not OR), so re-set every flag
        // the helper already applied plus the Job Object spawn requirements:
        // - CREATE_SUSPENDED: assign to job before any user code runs
        // - CREATE_NO_WINDOW: keep console apps off the parent TUI surface
        // - CREATE_BREAKAWAY_FROM_JOB: GHA/CI (and some shells) already run the
        //   parent inside a Job Object that forbids nesting; without breakaway,
        //   AssignProcessToJobObject fails with ERROR_ACCESS_DENIED and every
        //   Windows sandbox spawn/test dies. No-op when the parent is not in a
        //   job (or the parent job allows breakaway).
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);

        Self::apply_env(profile, &mut cmd);

        if let Some(dir) = workdir.or(profile.workdir.as_deref()) {
            cmd.current_dir(dir);
        }

        // CreateProcess failures (including ERROR_ACCESS_DENIED when the parent
        // job forbids breakaway on some CI runners) surface as SandboxError so
        // the caller's FailMode logic decides whether to degrade - never
        // silently run unsandboxed under a "sandboxed" label. Under
        // DegradeWithMark the caller retries as a direct captured spawn with
        // `sandbox_bypassed=true`; under HardFail this becomes a tool error.
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let token = job.to_cleanup_token();
                win::close_job_token(&token);
                return Err(SandboxError::Spawn {
                    io_error: format!("{}", e),
                });
            }
        };

        let Some(pid) = child.id() else {
            // Suspended child with no pid cannot be assigned or resumed safely.
            drop(child); // kill_on_drop
            return Err(SandboxError::Spawn {
                io_error: "child has no pid after CREATE_SUSPENDED spawn".into(),
            });
        };

        // Assign to the job before resuming any user code. If assignment fails
        // (parent already in a non-breakaway job on some CI runners), return
        // the error so the caller's FailMode logic decides whether to degrade.
        // Never resume the child without job limits under a "sandboxed" label.
        let cleanup = match win::assign_pid_to_job(job.as_raw(), pid) {
            Ok(()) => {
                let token = job.to_cleanup_token();
                Some(SandboxCleanup {
                    cleanup_type: CleanupType::CloseJobObject,
                    resource_handle: Some(token),
                })
            }
            Err(e) => {
                // Terminate the suspended child (kill_on_drop on `child`) and
                // surface the error. The caller's FailMode handles degradation.
                tracing::error!(
                    error = %e,
                    pid,
                    "AssignProcessToJobObject failed; returning error (caller applies FailMode)"
                );
                drop(child); // kill_on_drop terminates the suspended child
                return Err(e);
            }
        };

        if let Err(e) = win::resume_process_threads(pid) {
            tracing::error!(
                error = %e,
                pid,
                "failed to resume process after CREATE_SUSPENDED spawn; terminating child"
            );
            drop(child); // kill_on_drop
            return Err(e);
        }

        Ok(SandboxedChild {
            child,
            backend_name: "job-object".into(),
            cleanup,
        })
    }
}

/// Close a job handle from a cleanup token (called by `SandboxedChild::perform_cleanup`).
#[cfg(windows)]
pub fn close_job_handle_token(token: &str) {
    win::close_job_token(token);
}

#[cfg(not(windows))]
pub fn close_job_handle_token(_token: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_name_is_stable() {
        let b = WindowsBackend::new();
        assert!(!b.name().is_empty());
    }

    #[test]
    fn is_available_matches_target_os() {
        assert_eq!(WindowsBackend::is_available(), cfg!(target_os = "windows"));
    }

    #[test]
    fn capabilities_include_env_filter() {
        let b = WindowsBackend::new();
        assert!(b.capabilities().contains(&"env-filter"));
    }

    #[cfg(windows)]
    #[test]
    fn create_job_succeeds_with_default_profile() {
        let profile = SandboxProfile::default_for_workspace(Path::new("."));
        let job = win::create_job(&profile).expect("CreateJobObject should succeed");
        let token = job.to_cleanup_token();
        win::close_job_token(&token);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn spawn_echo_under_job_object() {
        let backend = WindowsBackend::new();
        let profile = SandboxProfile::default_for_workspace(Path::new("."));
        let child = match backend.spawn(&profile, "echo hello-sandbox", None) {
            Ok(child) => child,
            Err(SandboxError::Spawn { io_error }) if is_access_denied_on_ci(&io_error) => {
                // GitHub Actions runners run the parent inside a Job Object
                // that forbids breakaway, so CREATE_BREAKAWAY_FROM_JOB cannot
                // escape it. Job Object isolation is unavailable there; skip
                // rather than fail (the backend itself degrades at runtime via
                // the caller's FailMode).
                eprintln!("skipping: parent job forbids breakaway on this runner ({io_error})");
                return;
            }
            Err(e) => panic!("spawn should succeed: {e}"),
        };
        // Job Object assignment now either succeeds ("job-object") or the spawn
        // returns an error that the caller's FailMode handles. There is no
        // silent "job-object-degraded" path anymore.
        assert_eq!(
            child.backend_name, "job-object",
            "unexpected backend_name {}",
            child.backend_name
        );
        // stdout must be piped/captured — empty stdout previously passed because
        // the assertion allowed exit_code == 0 while output leaked to the console.
        let out = child.wait_with_output().await.expect("wait");
        assert_eq!(out.exit_code, 0, "stderr={}", out.stderr);
        assert!(
            out.stdout.contains("hello-sandbox"),
            "stdout must be captured (not inherited by parent console): stdout={:?} stderr={:?}",
            out.stdout,
            out.stderr
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn spawn_captures_stdout_not_empty_for_console_app() {
        let backend = WindowsBackend::new();
        let profile = SandboxProfile::default_for_workspace(Path::new("."));
        // cmd's built-in echo is a classic console writer; CREATE_NO_WINDOW +
        // pipes must still deliver the bytes to wait_with_output.
        let child = match backend.spawn(&profile, "echo capture-check", None) {
            Ok(child) => child,
            Err(SandboxError::Spawn { io_error }) if is_access_denied_on_ci(&io_error) => {
                eprintln!("skipping: parent job forbids breakaway on this runner ({io_error})");
                return;
            }
            Err(e) => panic!("spawn should succeed: {e}"),
        };
        let out = child.wait_with_output().await.expect("wait");
        assert!(
            out.stdout.to_ascii_lowercase().contains("capture-check"),
            "expected captured stdout, got {:?}",
            out.stdout
        );
    }

    /// Distinguish "the environment cannot host Job Object isolation" (parent
    /// job forbids breakaway, e.g. GitHub Actions runners) from genuine spawn
    /// failures. CreateProcess surfaces this as ERROR_ACCESS_DENIED (os error
    /// 5) on Windows; matching on the io error string keeps the helper small
    /// and avoids probing Win32 APIs from the test.
    #[cfg(windows)]
    fn is_access_denied_on_ci(io_error: &str) -> bool {
        io_error.contains("os error 5") || io_error.contains("Access is denied")
    }
}
