//! Declarative TOML output filters ported from Apache-2.0 RTK.
//!
//! All 62 upstream rule files are embedded at compile time from `rules/*.toml`.
//! The engine is pure: it matches a command line against compiled regexes and
//! transforms captured text; it never spawns commands or reads user config.

use regex::{Regex, RegexSet};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::LazyLock;

fn default_schema_version() -> u32 {
    1
}

macro_rules! embedded_rules {
    ($($name:literal),+ $(,)?) => {
        &[$( ($name, include_str!(concat!("rules/", $name))) ),+]
    };
}

const BUILTIN_RULES: &[(&str, &str)] = embedded_rules!(
    "ansible-playbook.toml",
    "basedpyright.toml",
    "biome.toml",
    "brew-install.toml",
    "bundle-install.toml",
    "composer-install.toml",
    "df.toml",
    "dotnet-build.toml",
    "du.toml",
    "fail2ban-client.toml",
    "gcc.toml",
    "gcloud.toml",
    "hadolint.toml",
    "helm.toml",
    "iptables.toml",
    "jira.toml",
    "jj.toml",
    "jq.toml",
    "just.toml",
    "liquibase.toml",
    "make.toml",
    "markdownlint.toml",
    "mise.toml",
    "mix-compile.toml",
    "mix-format.toml",
    "nx.toml",
    "ollama.toml",
    "oxlint.toml",
    "ping.toml",
    "pio-run.toml",
    "poetry-install.toml",
    "pre-commit.toml",
    "ps.toml",
    "pulumi-destroy.toml",
    "pulumi-preview.toml",
    "pulumi-refresh.toml",
    "pulumi-stack.toml",
    "pulumi-up.toml",
    "quarto-render.toml",
    "rsync.toml",
    "shellcheck.toml",
    "shopify-theme.toml",
    "skopeo.toml",
    "sops.toml",
    "spring-boot.toml",
    "ssh.toml",
    "stat.toml",
    "swift-build.toml",
    "systemctl-status.toml",
    "task.toml",
    "terraform-plan.toml",
    "tofu-fmt.toml",
    "tofu-init.toml",
    "tofu-plan.toml",
    "tofu-validate.toml",
    "trunk-build.toml",
    "turbo.toml",
    "ty.toml",
    "uv-sync.toml",
    "xcodebuild.toml",
    "yadm.toml",
    "yamllint.toml",
);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchOutputRule {
    pattern: String,
    message: String,
    #[serde(default)]
    unless: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceRule {
    pattern: String,
    replacement: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlFilterDef {
    #[allow(dead_code)]
    description: Option<String>,
    match_command: String,
    #[serde(default)]
    exclude_command: Option<String>,
    #[serde(default)]
    strip_ansi: bool,
    #[serde(default)]
    replace: Vec<ReplaceRule>,
    #[serde(default)]
    match_output: Vec<MatchOutputRule>,
    #[serde(default)]
    strip_lines_matching: Vec<String>,
    #[serde(default)]
    keep_lines_matching: Vec<String>,
    truncate_lines_at: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
    max_lines: Option<usize>,
    on_empty: Option<String>,
    #[serde(default)]
    filter_stderr: bool,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
struct TomlFilterTestDef {
    name: String,
    input: String,
    expected: String,
}

#[derive(Debug, Deserialize)]
struct TomlFilterFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    filters: BTreeMap<String, TomlFilterDef>,
    #[cfg(test)]
    #[serde(default)]
    tests: BTreeMap<String, Vec<TomlFilterTestDef>>,
}

#[derive(Debug)]
struct CompiledMatchOutput {
    pattern: Regex,
    message: String,
    unless: Option<Regex>,
}

#[derive(Debug)]
struct CompiledReplace {
    pattern: Regex,
    replacement: String,
}

#[derive(Debug)]
enum LineFilter {
    None,
    Strip(RegexSet),
    Keep(RegexSet),
}

/// A compiled declarative filter rule.
#[derive(Debug)]
pub struct CompiledFilter {
    pub name: String,
    match_regex: Regex,
    exclude_regex: Option<Regex>,
    strip_ansi: bool,
    replace: Vec<CompiledReplace>,
    match_output: Vec<CompiledMatchOutput>,
    line_filter: LineFilter,
    truncate_lines_at: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
    max_lines: Option<usize>,
    on_empty: Option<String>,
    pub filter_stderr: bool,
}

impl CompiledFilter {
    pub fn matches(&self, command: &str) -> bool {
        self.match_regex.is_match(command)
            && !self
                .exclude_regex
                .as_ref()
                .is_some_and(|regex| regex.is_match(command))
    }
}

/// A built-in TOML rule matched against a command line.
#[derive(Debug)]
pub struct BuiltinFilter {
    pub name: String,
    pub rule_file: &'static str,
    pub compiled: CompiledFilter,
}

static BUILTINS: LazyLock<Vec<BuiltinFilter>> = LazyLock::new(compile_builtins);

fn compile_builtins() -> Vec<BuiltinFilter> {
    let mut out = Vec::new();
    for (file, content) in BUILTIN_RULES {
        let parsed: TomlFilterFile = match toml::from_str(content) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(rule = file, %error, "invalid embedded RTK TOML rule");
                continue;
            }
        };
        if parsed.schema_version != 1 {
            tracing::warn!(rule = file, "unsupported RTK TOML rule schema");
            continue;
        }
        for (name, def) in parsed.filters {
            match compile_filter(name.clone(), def) {
                Ok(compiled) => out.push(BuiltinFilter {
                    name,
                    rule_file: file,
                    compiled,
                }),
                Err(error) => {
                    tracing::warn!(rule = file, filter = %name, %error, "invalid RTK TOML rule");
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.rule_file.cmp(b.rule_file)));
    out
}

fn compile_filter(name: String, def: TomlFilterDef) -> Result<CompiledFilter, String> {
    if !def.strip_lines_matching.is_empty() && !def.keep_lines_matching.is_empty() {
        return Err("strip_lines_matching and keep_lines_matching are mutually exclusive".into());
    }
    let match_regex =
        Regex::new(&def.match_command).map_err(|e| format!("invalid match_command: {e}"))?;
    let exclude_regex = def
        .exclude_command
        .as_deref()
        .map(|pattern| Regex::new(pattern).map_err(|e| format!("invalid exclude_command: {e}")))
        .transpose()?;
    let replace = def
        .replace
        .into_iter()
        .map(|rule| {
            Regex::new(&rule.pattern)
                .map(|pattern| CompiledReplace {
                    pattern,
                    replacement: rule.replacement,
                })
                .map_err(|e| format!("invalid replace pattern: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let match_output = def
        .match_output
        .into_iter()
        .map(|rule| -> Result<CompiledMatchOutput, String> {
            let pattern =
                Regex::new(&rule.pattern).map_err(|e| format!("invalid match_output: {e}"))?;
            let unless = rule
                .unless
                .as_deref()
                .map(|pattern| {
                    Regex::new(pattern).map_err(|e| format!("invalid match_output unless: {e}"))
                })
                .transpose()?;
            Ok(CompiledMatchOutput {
                pattern,
                message: rule.message,
                unless,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let line_filter = if !def.strip_lines_matching.is_empty() {
        LineFilter::Strip(
            RegexSet::new(&def.strip_lines_matching)
                .map_err(|e| format!("invalid strip_lines_matching: {e}"))?,
        )
    } else if !def.keep_lines_matching.is_empty() {
        LineFilter::Keep(
            RegexSet::new(&def.keep_lines_matching)
                .map_err(|e| format!("invalid keep_lines_matching: {e}"))?,
        )
    } else {
        LineFilter::None
    };

    Ok(CompiledFilter {
        name,
        match_regex,
        exclude_regex,
        strip_ansi: def.strip_ansi,
        replace,
        match_output,
        line_filter,
        truncate_lines_at: def.truncate_lines_at,
        head_lines: def.head_lines,
        tail_lines: def.tail_lines,
        max_lines: def.max_lines,
        on_empty: def.on_empty,
        filter_stderr: def.filter_stderr,
    })
}

/// All built-in compiled TOML rules in deterministic order.
pub fn builtins() -> &'static [BuiltinFilter] {
    &BUILTINS
}

/// Find a built-in rule by its declared filter name.
pub fn find_by_name(name: &str) -> Option<&'static BuiltinFilter> {
    BUILTINS.iter().find(|filter| filter.name == name)
}

/// Find the first built-in rule matching `command`.
pub fn find_matching(command: &str) -> Option<&'static BuiltinFilter> {
    BUILTINS
        .iter()
        .find(|filter| filter.compiled.matches(command))
}

/// Apply a filter's declared line transformations to captured text.
pub fn apply_filter(filter: &CompiledFilter, input: &str) -> String {
    apply_filter_with_loss(filter, input).0
}

/// Apply a filter and report whether output was intentionally dropped.
pub fn apply_filter_with_loss(filter: &CompiledFilter, input: &str) -> (String, bool) {
    let mut lines: Vec<String> = input.lines().map(str::to_string).collect();
    let mut lossy = false;

    if filter.strip_ansi {
        lines = lines
            .into_iter()
            .map(|line| crate::rtk::filters::git::strip_ansi(&line))
            .collect();
    }
    if !filter.replace.is_empty() {
        lines = lines
            .into_iter()
            .map(|mut line| {
                for rule in &filter.replace {
                    line = rule
                        .pattern
                        .replace_all(&line, rule.replacement.as_str())
                        .into_owned();
                }
                line
            })
            .collect();
    }
    if !filter.match_output.is_empty() {
        let blob = lines.join("\n");
        for rule in &filter.match_output {
            if rule.pattern.is_match(&blob)
                && !rule
                    .unless
                    .as_ref()
                    .is_some_and(|unless| unless.is_match(&blob))
            {
                return (rule.message.clone(), true);
            }
        }
    }
    match &filter.line_filter {
        LineFilter::Strip(set) => {
            let before = lines.len();
            lines.retain(|line| !set.is_match(line));
            lossy |= lines.len() != before;
        }
        LineFilter::Keep(set) => {
            let before = lines.len();
            lines.retain(|line| set.is_match(line));
            lossy |= lines.len() != before;
        }
        LineFilter::None => {}
    }
    if let Some(width) = filter.truncate_lines_at {
        lines = lines
            .into_iter()
            .map(|line| {
                if line.chars().count() > width {
                    lossy = true;
                    line.chars().take(width).collect()
                } else {
                    line
                }
            })
            .collect();
    }
    if let (Some(head), Some(tail)) = (filter.head_lines, filter.tail_lines) {
        if lines.len() > head + tail {
            let omitted = lines.len() - head - tail;
            let mut result = lines[..head].to_vec();
            result.push(format!("... ({omitted} lines omitted)"));
            result.extend_from_slice(&lines[lines.len() - tail..]);
            lines = result;
            lossy = true;
        }
    } else if let Some(head) = filter.head_lines {
        if lines.len() > head {
            let omitted = lines.len() - head;
            lines.truncate(head);
            lines.push(format!("... ({omitted} lines omitted)"));
            lossy = true;
        }
    } else if let Some(tail) = filter.tail_lines {
        if lines.len() > tail {
            let omitted = lines.len() - tail;
            lines = lines[omitted..].to_vec();
            lines.insert(0, format!("... ({omitted} lines omitted)"));
            lossy = true;
        }
    }
    if let Some(max) = filter.max_lines {
        if lines.len() > max {
            let dropped = lines.len() - max;
            lines.truncate(max);
            lines.push(format!("... ({dropped} lines truncated)"));
            lossy = true;
        }
    }
    let result = lines.join("\n");
    if result.trim().is_empty() {
        if let Some(message) = &filter.on_empty {
            return (message.clone(), lossy);
        }
    }
    (result, lossy)
}

/// Apply the first matching built-in TOML rule to `command`/`input`.
pub fn apply_matching(command: &str, input: &str) -> Option<(String, String, bool)> {
    let matched = find_matching(command)?;
    let (filtered, lossy) = apply_filter_with_loss(&matched.compiled, input);
    Some((matched.name.clone(), filtered, lossy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_all_upstream_rules() {
        assert_eq!(BUILTIN_RULES.len(), 62);
        assert_eq!(builtins().len(), 62);
    }

    #[test]
    fn matches_and_applies_make_rule() {
        let matched = find_matching("make all").expect("make rule");
        assert_eq!(matched.name, "make");
        let (output, lossy) = apply_filter_with_loss(
            &matched.compiled,
            "make[1]: Entering directory '/x'\ngcc -O2 a.c\nmake[1]: Leaving directory '/x'\n",
        );
        assert!(lossy);
        assert_eq!(output, "gcc -O2 a.c");
    }

    #[test]
    fn excluded_command_does_not_match() {
        assert!(find_matching("jj log --patch").is_none());
        assert!(find_matching("jj log").is_some());
    }

    #[test]
    fn terraform_rule_strips_noise() {
        let matched = find_matching("terraform plan").expect("terraform rule");
        let input =
            "Refreshing state... [id=vpc]\n\nTerraform will perform the following actions:\n  # x\nPlan: 1 to add";
        let (output, lossy) = apply_filter_with_loss(&matched.compiled, input);
        assert!(lossy);
        assert_eq!(
            output,
            "Terraform will perform the following actions:\n  # x\nPlan: 1 to add"
        );
    }

    #[test]
    fn all_inline_rule_tests_are_embedded_and_pass() {
        let mut total = 0usize;
        for (file, content) in BUILTIN_RULES {
            let parsed: TomlFilterFile = toml::from_str(content)
                .unwrap_or_else(|error| panic!("parse embedded rule {file}: {error}"));
            let mut compiled = BTreeMap::new();
            for (name, def) in parsed.filters {
                let filter = compile_filter(name.clone(), def)
                    .unwrap_or_else(|error| panic!("compile {file}::{name}: {error}"));
                compiled.insert(name, filter);
            }
            for (name, tests) in parsed.tests {
                let filter = compiled
                    .get(&name)
                    .unwrap_or_else(|| panic!("{file} tests unknown filter {name}"));
                for test in tests {
                    total += 1;
                    let actual = apply_filter(filter, &test.input);
                    assert_eq!(
                        actual.trim_end_matches('\n'),
                        test.expected.trim_end_matches('\n'),
                        "{file}::{name} test `{}` failed",
                        test.name
                    );
                }
            }
        }
        assert!(
            total >= 100,
            "expected broad inline fixture coverage, got {total}"
        );
    }
}
