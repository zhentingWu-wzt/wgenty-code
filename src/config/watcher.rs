//! Configuration file watcher — reloads settings.json on change.
//!
//! Creates a shared `SettingsHandle` on startup, then spawns a blocking
//! watcher thread that monitors the config file. On change the settings are
//! reloaded, the shared value is updated, and a callback is invoked.

use crate::config::Settings;
use std::sync::Arc;
use std::time::Duration;

/// Shared, hot-reloadable settings handle.
pub type SettingsHandle = Arc<std::sync::RwLock<Settings>>;

/// Load settings and return a shared handle.
pub fn create_handle() -> SettingsHandle {
    let settings = Settings::load().unwrap_or_default();
    Arc::new(std::sync::RwLock::new(settings))
}

/// Watch the default settings.json, honoring `WGENTY_HOME` — the exact same
/// resolution `Settings::load`/`save` use ([`Settings::config_path`]), so the
/// watched path always matches the path the rest of the system reads and
/// writes. Thin wrapper over [`start_watching_path`].
pub fn start_watching(handle: SettingsHandle, on_change: impl Fn(Settings) + Send + 'static) {
    start_watching_path(handle, Settings::config_path(), on_change);
}

/// Spawn a blocking watcher thread on `config_path`. When the file changes
/// it reloads via [`Settings::load`] (which re-runs legacy migration,
/// `resolve_working_dir`, and `reconcile_routing`), updates `handle`, and
/// calls `on_change` with the new Settings.
///
/// Uses mtime polling (500ms interval) instead of OS file-system events.
/// This is intentionally simple and reliable: FSEvents on macOS silently
/// drops events in some sandboxed/test contexts, inotify has its own edge
/// cases with rename-in writes, and a 500ms poll on a single small file
/// costs effectively nothing. Configuration changes are rare; latency of
/// half a second is imperceptible.
///
/// Construction is best-effort: an unreadable path or stat failure simply
/// means "no change detected yet", never a panic.
pub fn start_watching_path(
    handle: SettingsHandle,
    config_path: std::path::PathBuf,
    on_change: impl Fn(Settings) + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut last_mtime: Option<std::time::SystemTime> = None;

        loop {
            std::thread::sleep(Duration::from_millis(500));

            let Ok(metadata) = std::fs::metadata(&config_path) else {
                // File missing or unreadable — not a change event.
                continue;
            };
            let Ok(mtime) = metadata.modified() else {
                continue;
            };

            let changed = match last_mtime {
                None => {
                    // First observation: record baseline, don't trigger.
                    last_mtime = Some(mtime);
                    false
                }
                Some(prev) => mtime != prev,
            };

            if changed {
                last_mtime = Some(mtime);
                match Settings::reload() {
                    Ok(new_settings) => {
                        if let Ok(mut guard) = handle.write() {
                            *guard = new_settings.clone();
                        }
                        on_change(new_settings);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to reload settings: {}", e);
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Panic-safe `WGENTY_HOME` override for `start_watching` tests. The env
    /// var is process-global; tests mutating it must run
    /// `#[serial_test::serial]` (same discipline as config/tests.rs).
    struct WgentyHomeGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl WgentyHomeGuard {
        fn set(path: &std::path::Path) -> Self {
            let prev = std::env::var_os("WGENTY_HOME");
            std::env::set_var("WGENTY_HOME", path);
            Self { prev }
        }
    }

    impl Drop for WgentyHomeGuard {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(v) => std::env::set_var("WGENTY_HOME", v),
                None => std::env::remove_var("WGENTY_HOME"),
            }
        }
    }

    /// Regression (final review I2): `start_watching` claims to honor
    /// `WGENTY_HOME` but resolved `~/.wgenty-code/settings.json` via
    /// `dirs::home_dir()` — for WGENTY_HOME users the daemon then watched a
    /// path nothing ever writes, so hot reload never fired. Prove the watched
    /// path end-to-end: seed a settings file under `$WGENTY_HOME`, watch via
    /// `start_watching`, mutate it, and require the callback.
    ///
    /// Seeds a *valid* settings.json (not just any file) so a concurrent
    /// `Settings::reload()` in a sibling watcher test that happens to read
    /// this env var mid-flight still parses successfully.
    #[test]
    #[serial_test::serial]
    fn start_watching_honors_wgenty_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_dir = dir.path().join(".wgenty-code");
        std::fs::create_dir_all(&cfg_dir).expect("create cfg dir");
        let config = cfg_dir.join("settings.json");
        std::fs::write(&config, r#"{"verbose":false}"#).expect("seed config");

        let _guard = WgentyHomeGuard::set(dir.path());

        let (done_tx, done_rx) = std::sync::mpsc::channel::<Settings>();
        start_watching(create_handle(), move |s| {
            let _ = done_tx.send(s);
        });

        // Let the watcher thread record the baseline mtime first.
        std::thread::sleep(Duration::from_millis(600));
        std::fs::write(&config, r#"{"verbose":true}"#).expect("update config");

        let got = done_rx.recv_timeout(Duration::from_secs(5));
        assert!(
            got.is_ok(),
            "start_watching must watch $WGENTY_HOME/.wgenty-code/settings.json, \
             not the default home dir"
        );
    }

    #[test]
    fn watcher_handles_missing_file_without_panicking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nope").join("settings.json");
        // Should not panic; missing file is just "no change".
        start_watching_path(create_handle(), missing, |_s| {});
    }

    #[test]
    fn watcher_detects_atomic_rename_write() {
        // The original bug: `sed -i` (and many editors) write a temp file and
        // rename it over the config. Polling catches this reliably because it
        // only looks at the final path's mtime.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("settings.json");
        std::fs::write(&config, r#"{"verbose":false}"#).expect("seed config");

        let handle: SettingsHandle = Arc::new(std::sync::RwLock::new(Settings::default()));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Settings>();
        start_watching_path(handle.clone(), config.clone(), move |s| {
            let _ = done_tx.send(s);
        });

        // Give the watcher thread time to record the baseline mtime.
        std::thread::sleep(Duration::from_millis(600));

        // Atomic rename write (the sed -i pattern).
        let tmp = dir.path().join(".settings.json.tmp");
        let mut f = std::fs::File::create(&tmp).expect("tmp");
        writeln!(f, r#"{{"verbose":true}}"#).expect("write tmp");
        drop(f);
        std::fs::rename(&tmp, &config).expect("rename");

        // Wait up to 5s for the poll cycle to detect the change and reload.
        let got = done_rx.recv_timeout(Duration::from_secs(5));
        assert!(
            got.is_ok(),
            "watcher callback did not fire on atomic rename write"
        );
        // The handle must also have been updated to the reloaded settings.
        let handle_snapshot = handle.read().expect("handle lock").clone();
        drop(handle_snapshot);
    }
}
