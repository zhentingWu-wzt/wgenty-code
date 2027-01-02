//! Selection and recall orchestration for native RTK filtering.
//!
//! Filtering is deliberately fail-safe: a filter candidate is used only when
//! it is recognized, smaller than the raw representation, and—when lossy—its
//! complete original output has been stored successfully.

use crate::rtk::metrics::{FilterMetrics, FilterMetricsSample};
use crate::rtk::plan::ExecutionPlan;
use crate::rtk::recall::{RecallId, RecallStore};
use crate::rtk::result::{filter, filter_with_toml, FilteredOutput, RawCommandOutput};
use std::collections::HashMap;
use std::time::Instant;

/// Result of selecting a compact representation for one tool call.
#[derive(Debug, Clone)]
pub struct CompactOutcome {
    pub raw: RawCommandOutput,
    pub filtered: Option<FilteredOutput>,
    pub recall_id: Option<RecallId>,
}

impl CompactOutcome {
    pub fn content(&self) -> String {
        match &self.filtered {
            Some(filtered) => filtered.content.clone(),
            None => self.raw.combined(),
        }
    }

    pub fn filtered(&self) -> bool {
        self.filtered.is_some()
    }

    pub fn metadata(&self) -> HashMap<String, serde_json::Value> {
        let mut metadata = HashMap::new();
        if let Some(filtered) = &self.filtered {
            metadata.insert("rtk_filtered".to_string(), serde_json::json!(true));
            metadata.insert("rtk_filter".to_string(), serde_json::json!(filtered.filter));
            metadata.insert(
                "rtk_raw_bytes".to_string(),
                serde_json::json!(filtered.raw_bytes),
            );
            metadata.insert(
                "rtk_output_bytes".to_string(),
                serde_json::json!(filtered.filtered_bytes),
            );
            metadata.insert("rtk_elided".to_string(), serde_json::json!(filtered.elided));
            if let Some(recall_id) = &self.recall_id {
                metadata.insert(
                    "rtk_recall_id".to_string(),
                    serde_json::json!(recall_id.as_str()),
                );
            }
        }
        metadata
    }

    pub fn recall_hint(&self) -> Option<String> {
        self.recall_id
            .as_ref()
            .map(|id| format!("[original output saved: rtk_recall_id={}]", id.as_str()))
    }
}

/// Select a compact representation without touching disk.
///
/// Compound plans are not filtered unless they contain exactly one segment:
/// stdout/stderr from multiple commands cannot be attributed to one filter.
/// A compound plan with a single segment is still safe to filter.
pub fn compact_output(
    plan: &ExecutionPlan,
    raw: RawCommandOutput,
    recall: Option<&RecallStore>,
    session_id: &str,
    invocation_id: &str,
) -> CompactOutcome {
    compact_output_with_metrics(plan, raw, recall, session_id, invocation_id, None)
}

/// Same as [`compact_output`] but records the filtering measurement into
/// `metrics` (typically [`crate::rtk::metrics::global_metrics`]).
pub fn compact_output_with_metrics(
    plan: &ExecutionPlan,
    raw: RawCommandOutput,
    recall: Option<&RecallStore>,
    session_id: &str,
    invocation_id: &str,
    metrics: Option<&FilterMetrics>,
) -> CompactOutcome {
    if plan.segments.len() != 1 {
        return CompactOutcome {
            raw,
            filtered: None,
            recall_id: None,
        };
    }

    let segment = &plan.segments[0];
    let started = Instant::now();
    let filtered = filter(segment.kind, &segment.source, &raw)
        .or_else(|| filter_with_toml(&segment.source, &raw).map(|(filtered, _)| filtered));
    let elapsed = started.elapsed();
    let Some(filtered) = filtered else {
        return CompactOutcome {
            raw,
            filtered: None,
            recall_id: None,
        };
    };

    // Only a result that actually elides content needs durable original-output
    // recovery. Lossless formatting/regrouping is returned directly and does
    // not write recall files.
    let recall_id = if filtered.elided {
        match recall {
            Some(store) => match store.save(
                session_id,
                invocation_id,
                &plan.original,
                &raw.stdout,
                &raw.stderr,
                raw.exit_code,
            ) {
                Ok(id) => Some(id),
                Err(error) => {
                    tracing::debug!(
                        %error,
                        "native RTK filter fallback: original output could not be stored"
                    );
                    return CompactOutcome {
                        raw,
                        filtered: None,
                        recall_id: None,
                    };
                }
            },
            None => {
                return CompactOutcome {
                    raw,
                    filtered: None,
                    recall_id: None,
                };
            }
        }
    } else {
        None
    };

    if let Some(metrics) = metrics {
        metrics.record_duration(
            segment.kind,
            FilterMetricsSample {
                raw_bytes: filtered.raw_bytes as u64,
                filtered_bytes: filtered.filtered_bytes as u64,
                elided: filtered.elided,
                ..Default::default()
            },
            elapsed,
        );
    }
    CompactOutcome {
        raw,
        filtered: Some(filtered),
        recall_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtk::recall::RecallConfig;
    use crate::rtk::result::RawCommandOutput;

    fn plan(command: &str) -> ExecutionPlan {
        crate::rtk::plan::plan(command).expect("plan")
    }

    #[test]
    fn filtered_output_requires_recall_and_is_smaller() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = RecallStore::new(temp.path(), RecallConfig::default());
        let raw = RawCommandOutput::new(
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "",
            0,
        );
        let outcome = compact_output(&plan("cargo test"), raw, Some(&store), "session-1", "inv-1");
        assert!(outcome.filtered());
        let recall_id = outcome.recall_id.as_ref().expect("recall id");
        let saved = store
            .get("session-1", recall_id.as_str())
            .expect("lookup")
            .expect("record");
        assert!(saved.stdout.contains("test result:"));
        assert_eq!(
            outcome
                .metadata()
                .get("rtk_filter")
                .and_then(|v| v.as_str()),
            Some("cargo test")
        );
    }

    #[test]
    fn unavailable_recall_falls_back_to_raw() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = RecallStore::new(
            temp.path(),
            RecallConfig {
                enabled: false,
                ..RecallConfig::default()
            },
        );
        let raw = RawCommandOutput::new(
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "",
            0,
        );
        let outcome = compact_output(&plan("cargo test"), raw, Some(&store), "s", "i");
        assert!(!outcome.filtered());
        assert!(outcome.recall_id.is_none());
        assert!(outcome.content().contains("test result:"));
    }

    #[test]
    fn compound_plan_is_not_filtered() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = RecallStore::with_defaults(temp.path());
        let raw = RawCommandOutput::new("## main\n M a.rs\n", "", 0);
        let outcome = compact_output(
            &plan("git status && cargo test"),
            raw,
            Some(&store),
            "s",
            "i",
        );
        assert!(!outcome.filtered());
    }

    #[test]
    fn unknown_output_is_not_filtered() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = RecallStore::with_defaults(temp.path());
        let raw = RawCommandOutput::new("short", "", 0);
        let outcome = compact_output(&plan("git log"), raw, Some(&store), "s", "i");
        assert!(!outcome.filtered());
    }

    #[test]
    fn metrics_capture_bytes_elision_and_latency() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = RecallStore::with_defaults(temp.path());
        let metrics = crate::rtk::metrics::FilterMetrics::new();
        let raw = RawCommandOutput::new(
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "",
            0,
        );
        let raw_bytes = raw.combined().len() as u64;
        let outcome = compact_output_with_metrics(
            &plan("cargo test"),
            raw,
            Some(&store),
            "s",
            "i",
            Some(&metrics),
        );
        assert!(outcome.filtered());
        let entry = metrics.entry("cargo test").expect("metrics entry");
        assert_eq!(entry.applications, 1);
        assert_eq!(entry.raw_bytes, raw_bytes);
        assert!(entry.filtered_bytes < raw_bytes);
        assert_eq!(entry.elided, 1);
        assert!(entry.saved_tokens() > 0);
    }

    #[test]
    fn metrics_are_not_recorded_when_no_filter_applies() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = RecallStore::with_defaults(temp.path());
        let metrics = crate::rtk::metrics::FilterMetrics::new();
        let raw = RawCommandOutput::new("short", "", 0);
        let outcome = compact_output_with_metrics(
            &plan("git log"),
            raw,
            Some(&store),
            "s",
            "i",
            Some(&metrics),
        );
        assert!(!outcome.filtered());
        assert_eq!(metrics.total_applications(), 0);
    }
}
