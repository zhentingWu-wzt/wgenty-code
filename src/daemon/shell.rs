//! Daemon-owned bang shell (`! <command>`): per-session state, process
//! spawn via [`CommandSessionManager`], streaming `shell_output` events,
//! cwd carry-over and cancel. Pure helpers (script wrapping, sentinel
//! parsing, cwd decision) live here too so they are unit-testable without
//! a process. HTTP handlers are at the bottom.

use std::path::{Path, PathBuf};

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
        format!(
            "{{ {command}\n}}\n__c=$?\nprintf '\\n\\x01CWD:%s\\x03\\n' \"$PWD\"\nexit $__c"
        )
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
        format!("exec \"$SHELL\" -c {}", sh_single_quote(&bang_inner_script(command)))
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
            return Err(format!("$SHELL points to a missing file: {}", shell.display()));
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
        assert_eq!(sentinel_holdback_len("hello\n"), 1, "trailing '\\n' may start a sentinel");
        assert_eq!(sentinel_holdback_len("hello\n\x01CW"), 4);
        assert_eq!(sentinel_holdback_len("hello\n\x01CWD:/tmp"), 10);
        assert_eq!(sentinel_holdback_len("hello\n\x01CWD:/tmp\x03\n"), 0, "closed sentinel needs no holdback");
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
        assert!(!is_within_root(&sibling, &root), "sibling with same prefix is outside");
        // `..` 需经 canonicalize 解析：先建目录（canonicalize 只对存在的路径生效）。
        assert!(!is_within_root(&root.join(".."), &root));
    }
}
