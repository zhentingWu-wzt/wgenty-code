//! Process file-descriptor limit management.
//!
//! macOS defaults to a 256-file-descriptor soft limit. Every spawned child
//! holds several pipe fds (stdin/stdout/stderr), and long agent sessions with
//! many `start_shell_session` calls plus MCP stdio servers exhaust the limit,
//! surfacing as `Too many open files (os error 24)` on the next spawn.
//! Raising the soft limit at startup keeps spawns healthy without requiring
//! users to change their shell `ulimit` configuration.

/// Raise the RLIMIT_NOFILE soft limit toward a comfortable working set.
///
/// Best-effort: failures are logged and ignored so a restricted environment
/// (e.g. a hardened daemon context) never blocks startup. The hard limit is
/// never lowered, and the target is capped to stay below typical kernel
/// per-process ceilings (macOS `kern.maxfilesperproc` rejects values above it
/// with EINVAL, so an uncapped hard limit of `unlimited` must not be used
/// directly).
pub fn raise_file_descriptor_limit() {
    #[cfg(unix)]
    {
        const TARGET_NOFILE: u64 = 16_384;

        let result = unsafe {
            let mut limits = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) != 0 {
                return;
            }

            let hard = if limits.rlim_max == libc::RLIM_INFINITY {
                TARGET_NOFILE
            } else {
                limits.rlim_max.min(TARGET_NOFILE)
            };
            if limits.rlim_cur >= hard {
                return;
            }

            limits.rlim_cur = hard;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limits)
        };

        if result != 0 {
            tracing::warn!(
                errno = std::io::Error::last_os_error().raw_os_error(),
                "failed to raise RLIMIT_NOFILE soft limit; keeping inherited limit"
            );
        }
    }
    #[cfg(not(unix))]
    {
        // Windows has no POSIX rlimit; the CRT default (2048 fds, extensible
        // per-process) is adequate for the spawn patterns here.
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn soft_limit_is_raised_or_already_high() {
        raise_file_descriptor_limit();

        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) };
        assert_eq!(rc, 0);
        assert!(
            limits.rlim_cur >= 1024,
            "soft limit should be comfortably above the 256 macOS default, got {}",
            limits.rlim_cur
        );
    }

    #[test]
    fn raising_twice_is_idempotent() {
        raise_file_descriptor_limit();
        raise_file_descriptor_limit();
    }
}
