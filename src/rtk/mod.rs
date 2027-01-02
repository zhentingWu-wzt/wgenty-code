//! Native RTK integration.
//!
//! RTK's command rewriting and output-filtering capabilities are ported into
//! Wgenty Code as native Rust modules (no external `rtk` binary, no RTK
//! Proxy). The integration is disabled by default and gated behind
//! `integrations.rtk.enabled`; when disabled, no planning, filtering,
//! storage, or RTK-specific process launch occurs.
//!
//! The first implemented slice covers Git and Cargo command planning, pure
//! output filters, project-scoped recall storage, and `run_shell_command`
//! integration. Later batches extend the port to the complete Apache-2.0
//! filter catalog.

pub mod execute;
pub mod metrics;
pub mod plan;
pub mod recall;
pub mod result;
pub mod rewrite;
pub mod stream;
pub mod toml;

pub(crate) mod filters;

#[cfg(test)]
mod provenance_tests {
    use std::path::Path;

    #[test]
    fn import_manifest_and_apache_license_are_present() {
        let manifest = Path::new("docs/superpowers/specs/2026-12-31-native-rtk-import-manifest.md");
        let license = Path::new("licenses/RTK-APACHE-2.0.txt");
        assert!(manifest.exists(), "missing RTK source import manifest");
        assert!(license.exists(), "missing RTK Apache-2.0 license text");
        let manifest_text = std::fs::read_to_string(manifest).expect("read manifest");
        assert!(
            manifest_text.contains("33b7d8bbf049665a2092c3b2817087635f9ebe6f"),
            "manifest must pin the upstream commit"
        );
        assert!(manifest_text.contains("Apache-2.0"));
        assert!(manifest_text.to_ascii_lowercase().contains("no busl-1.1"));
    }
}
