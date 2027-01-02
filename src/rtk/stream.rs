//! Stateless incremental denoising for running command sessions.
//!
//! While a shell session is still running, `start_shell_session` and
//! `write_stdin` read arbitrary byte windows. A full filter cannot run on those
//! windows, but noise that carries no information can still be dropped per
//! line: ANSI escapes, carriage-return progress redraws, and per-tool progress
//! lines whose removal never hides a diagnostic, failure, or test result.
//!
//! This module is deliberately conservative: each rule below matches only a
//! line shape that is pure progress/framing noise for the named command kind.
//! Anything else passes through unchanged. Completed chunks are still handled
//! by the full filters in [`crate::rtk::result`].

use crate::rtk::plan::CommandKind;

fn strip_ansi(input: &str) -> String {
    crate::rtk::filters::git::strip_ansi(input)
}

/// Return true when `line` is progress/framing noise for `kind` and can be
/// dropped from a running chunk without losing information.
fn is_noise_line(kind: CommandKind, line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    match kind {
        CommandKind::CargoBuild
        | CommandKind::CargoCheck
        | CommandKind::CargoTest
        | CommandKind::CargoClippy
        | CommandKind::CargoInstall
        | CommandKind::CargoNextest => {
            // Cargo progress: "Compiling x v1.0.0" / "   Compiling ..." /
            // "Downloaded x" / "Downloading x". Actual diagnostics and test
            // result lines always carry a severity or "test result:" prefix.
            trimmed.starts_with("Compiling ")
                || trimmed.starts_with("Downloading ")
                || trimmed.starts_with("Downloaded ")
                || trimmed.starts_with("Checking ")
                || trimmed.starts_with("Building ")
                || trimmed.starts_with("Fresh ")
                || trimmed.starts_with("Locking ")
                || trimmed.starts_with("Updating ")
                || trimmed.starts_with("Blocking ")
        }
        CommandKind::GoBuild | CommandKind::GoVet | CommandKind::GoTest => {
            // `go` writes package-level progress like "ok  pkg 0.1s" or
            // "?   pkg [no test files]" while tests run. Those are summaries,
            // not noise, so only drop the empty "=== RUN" framing lines is
            // unsafe mid-stream; keep everything.
            trimmed == "=== RUN" || trimmed.starts_with("=== PAUSE ")
        }
        CommandKind::Docker
        | CommandKind::DockerPs
        | CommandKind::ComposeBuild
        | CommandKind::ComposePs
        | CommandKind::ComposeLogs => {
            // BuildKit/compose progress lines look like " => [1/4] ..." or
            // "#1 [internal] ...". They carry no diagnostic content.
            trimmed.starts_with("#") && trimmed.contains('[')
                || trimmed.starts_with("=> ")
                || trimmed.starts_with("===> ")
        }
        CommandKind::Npm | CommandKind::PnpmInstall | CommandKind::PnpmList => {
            // "npm http fetch GET 200 ..." noise and spinner artifacts.
            trimmed.starts_with("npm http fetch ") || trimmed.starts_with("Progress: resolved ")
        }
        _ => false,
    }
}

/// Apply incremental, stateless denoising to a running chunk for `kind`.
///
/// ANSI escapes and carriage-return redraws are removed, then lines that are
/// pure progress noise for `kind` are dropped. Every other line is preserved
/// with only trailing whitespace trimmed.
pub fn denoise_for_stream(kind: Option<CommandKind>, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let stripped = strip_ansi(text);
    let mut out = String::with_capacity(stripped.len());
    for line in stripped.lines() {
        // A progress redraw line (`\r`-separated) only needs its final visible
        // state; trailing whitespace is visual noise.
        let visible = line.rsplit('\r').next().unwrap_or(line);
        let cleaned = visible.trim_end();
        if let Some(kind) = kind {
            if is_noise_line(kind, cleaned) {
                continue;
            }
        }
        out.push_str(cleaned);
        out.push('\n');
    }
    if !stripped.ends_with('\n') {
        while out.ends_with('\n') {
            out.pop();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_progress_redraws() {
        let raw = "\x1b[32mcompiling\x1b[0m\nstep 1\rstep 2\rstep 3   \n";
        assert_eq!(denoise_for_stream(None, raw), "compiling\nstep 3\n");
    }

    #[test]
    fn preserves_partial_line_without_trailing_newline() {
        assert_eq!(denoise_for_stream(None, "partial-chunk"), "partial-chunk");
    }

    #[test]
    fn drops_cargo_progress_lines_but_keeps_diagnostics() {
        let raw = "   Compiling serde v1.0.0\nerror[E0308]: mismatched types\n  Downloading foo\nwarning: unused\n";
        let cleaned = denoise_for_stream(Some(CommandKind::CargoBuild), raw);
        assert!(!cleaned.contains("Compiling serde"));
        assert!(!cleaned.contains("Downloading foo"));
        assert!(cleaned.contains("error[E0308]"));
        assert!(cleaned.contains("warning: unused"));
    }

    #[test]
    fn drops_docker_buildkit_progress_but_keeps_errors() {
        let raw =
            "#1 [internal] load build definition\n=> [1/2] FROM node:20\nerror: failed to solve\n";
        let cleaned = denoise_for_stream(Some(CommandKind::ComposeBuild), raw);
        assert!(!cleaned.contains("load build definition"));
        assert!(!cleaned.contains("FROM node"));
        assert!(cleaned.contains("error: failed to solve"));
    }

    #[test]
    fn unknown_kind_keeps_every_line() {
        let raw = "Compiling something\nreal output\n";
        assert_eq!(denoise_for_stream(None, raw), raw);
    }
}
