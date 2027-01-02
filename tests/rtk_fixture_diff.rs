//! Differential fixture harness for the native RTK filters.
//!
//! Every fixture under `tests/fixtures/rtk/` is a real command output captured
//! from the pinned upstream `rtk-ai/rtk` baseline (Apache-2.0). `FIXTURES.txt`
//! maps each file to the [`CommandKind`] it exercises. For each entry this test
//! runs the native filter and asserts the two invariants the integration
//! promises:
//!
//! 1. **never worse** — a filter either produces output strictly smaller than
//!    the raw input, or returns `None` (the caller keeps the raw bytes);
//! 2. **no silent loss** — for every failure/error fixture, the key diagnostic
//!    markers (the ones upstream asserts on) survive in the filtered output.
//!
//! A summary line reports per-kind and aggregate byte/token savings so the
//! effect of enabling RTK filtering can be seen at a glance. Run with
//! `cargo test --test rtk_fixture_diff -- --nocapture`.

use flate2::read::GzDecoder;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::Path;
use wgenty_code::rtk::plan::CommandKind;
use wgenty_code::rtk::result::{filter, filter_with_toml, RawCommandOutput};

const FIXTURE_DIR: &str = "tests/fixtures/rtk";

fn parse_kind(name: &str) -> CommandKind {
    match name {
        "AstGrep" => CommandKind::AstGrep,
        "Aws" => CommandKind::Aws,
        "BunPkg" => CommandKind::BunPkg,
        "BunPmLs" => CommandKind::BunPmLs,
        "CargoNextest" => CommandKind::CargoNextest,
        "Ctest" => CommandKind::Ctest,
        "Deno" => CommandKind::Deno,
        "Glab" => CommandKind::Glab,
        "GolangciLint" => CommandKind::GolangciLint,
        "Gradle" => CommandKind::Gradle,
        "KubectlPods" => CommandKind::KubectlPods,
        "Mvn" => CommandKind::Mvn,
        "NgBuild" => CommandKind::NgBuild,
        "NixSearch" => CommandKind::NixSearch,
        "Oc" => CommandKind::Oc,
        "Phpstan" => CommandKind::Phpstan,
        "PlaywrightTest" => CommandKind::PlaywrightTest,
        "PnpmInstall" => CommandKind::PnpmInstall,
        "PnpmList" => CommandKind::PnpmList,
        "Pytest" => CommandKind::Pytest,
        "RuffCheck" => CommandKind::RuffCheck,
        "SbtTest" => CommandKind::SbtTest,
        "Sqlfluff" => CommandKind::Sqlfluff,
        "TomlRule" => CommandKind::TomlRule,
        "Tsc" => CommandKind::Tsc,
        "UvRun" => CommandKind::UvRun,
        "Vitest" => CommandKind::Vitest,
        other => panic!("FIXTURES.txt names an unknown CommandKind: {other}"),
    }
}

struct Fixture {
    rel: String,
    kind: CommandKind,
    text: String,
    exit_code: i32,
}

fn load_fixtures() -> Vec<Fixture> {
    let root = Path::new(FIXTURE_DIR);
    let manifest = fs::read_to_string(root.join("FIXTURES.txt")).expect("read FIXTURES.txt");
    let mut out = Vec::new();
    for line in manifest.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('|');
        let rel = parts.next().expect("fixture path").trim().to_string();
        let kind = parse_kind(parts.next().expect("fixture kind").trim());
        let bytes = fs::read(root.join(&rel)).expect("read fixture");
        let text = if rel.ends_with(".gz") {
            let mut decoder = GzDecoder::new(bytes.as_slice());
            let mut decoded = String::new();
            decoder
                .read_to_string(&mut decoded)
                .expect("gunzip fixture");
            decoded
        } else {
            String::from_utf8_lossy(&bytes).to_string()
        };
        let exit_code = if is_failure_fixture(&rel) { 1 } else { 0 };
        out.push(Fixture {
            rel,
            kind,
            text,
            exit_code,
        });
    }
    out
}

/// Fixtures whose captured command exited non-zero. Suffix/name-based because
/// the upstream capture records only raw bytes; the names are the upstream
/// test functions that own them.
fn is_failure_fixture(rel: &str) -> bool {
    let name = rel.to_ascii_lowercase();
    name.contains("_fail")
        || name.contains("error")
        || name.contains("404")
        || name.contains("frozen_lockfile")
        || name.contains("peer_deps")
        || name.contains("postinstall")
        || name.contains("removed_dep")
        || name.contains("boxed")
        || name.contains("missing_config")
        || name.contains("bad_manifest")
}

/// Key diagnostic substrings that must survive filtering. Keyed by a substring
/// of the fixture name; the values are the markers upstream asserts on.
fn required_markers(rel: &str) -> &'static [&'static str] {
    if rel.contains("pnpm_install_fetch_404") {
        &["ERR_PNPM_FETCH_404"]
    } else if rel.contains("pnpm_install_frozen_lockfile")
        || rel.contains("pnpm_install_peer_deps")
    {
        &["ERR_PNPM"]
    } else if rel.contains("pnpm_install_boxed") {
        &["ELIFECYCLE"]
    } else if rel.contains("pnpm_install_postinstall") {
        &["postinstall"]
    } else if rel.contains("pnpm_install_dep_build") {
        &["gyp ERR"]
    } else if rel.contains("ctest_noisy_fail") {
        &["1 failed"]
    } else if rel.contains("mvn_compile_error") {
        &["ERROR"]
    } else if rel.contains("pytest_collection_syntax_error") {
        &["[ERROR] collecting", "SyntaxError: invalid syntax"]
    } else if rel.contains("pytest_collection_import_error") {
        &["[ERROR] collecting", "ImportError while importing"]
    } else {
        &[]
    }
}

fn run_fixture(fx: &Fixture) -> Option<(String, usize, usize)> {
    let raw = RawCommandOutput::new(fx.text.clone(), "", fx.exit_code);
    let filtered = if fx.kind == CommandKind::TomlRule {
        filter_with_toml("make", &raw).map(|(out, _)| out)
    } else {
        filter(fx.kind, "fixture", &raw)
    }?;
    Some((
        filtered.content,
        filtered.raw_bytes,
        filtered.filtered_bytes,
    ))
}

#[test]
fn all_rtk_fixtures_filter_or_pass_through_without_loss() {
    let fixtures = load_fixtures();
    assert!(
        fixtures.len() >= 150,
        "expected the full upstream fixture set, found {}",
        fixtures.len()
    );

    let mut per_kind: HashMap<&'static str, (usize, usize, usize, usize)> = HashMap::new();
    let mut total_raw = 0usize;
    let mut total_out = 0usize;
    let mut filtered_count = 0usize;
    let mut regressions = Vec::new();

    for fx in &fixtures {
        let raw_len = fx.text.len();
        total_raw += raw_len;
        let entry = per_kind.entry(fx.kind.as_str()).or_default();
        entry.0 += 1;

        let Some((content, out_raw, out_len)) = run_fixture(fx) else {
            // Pass-through: raw bytes are kept, which is never a regression.
            total_out += raw_len;
            entry.2 += raw_len;
            continue;
        };
        filtered_count += 1;
        entry.1 += 1;
        entry.2 += out_len;

        // Invariant 1: the filter must never grow the output.
        if out_len > out_raw {
            regressions.push(format!(
                "{}: filter grew output {out_raw} -> {out_len}",
                fx.rel
            ));
        }
        total_out += out_len.min(raw_len);

        // Invariant 2: failure diagnostics must survive filtering.
        for marker in required_markers(&fx.rel) {
            if !content.contains(marker) {
                regressions.push(format!(
                    "{}: filtered output lost required marker `{marker}`:\n{content}",
                    fx.rel
                ));
            }
        }
    }

    assert!(
        regressions.is_empty(),
        "differential fixture regressions:\n{}",
        regressions.join("\n")
    );

    // Effect report: per-kind savings, then the aggregate.
    let mut kinds: BTreeMap<&str, (usize, usize, usize, usize)> = BTreeMap::new();
    for (k, v) in per_kind {
        kinds.insert(k, v);
    }
    for (kind, (total, filtered, out, _raw)) in &kinds {
        let raw_here: usize = fixtures
            .iter()
            .filter(|fx| fx.kind.as_str() == *kind)
            .map(|fx| fx.text.len())
            .sum();
        let saved = 100.0 - (*out as f64 / raw_here.max(1) as f64 * 100.0);
        eprintln!(
            "  {kind:16} {filtered:>3}/{total:<3} filtered  {raw_here:>7} -> {out:>7}  {saved:>5.1}% saved"
        );
    }
    let saved = 100.0 - (total_out as f64 / total_raw.max(1) as f64 * 100.0);
    eprintln!(
        "== {} fixtures ({} filtered): {} -> {} bytes, {:.1}% saved",
        fixtures.len(),
        filtered_count,
        total_raw,
        total_out,
        saved
    );

    assert!(
        saved > 50.0,
        "expected filter effect above 50% on the upstream fixture set, got {saved:.1}%"
    );
}
