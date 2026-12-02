//! Anti-drift test: ensure tool-desc-* keys are identical between en.ftl and zh.ftl.

use std::collections::BTreeSet;

use super::loader::LocaleLoader;
use super::Language;

fn tool_desc_keys(language: Language) -> BTreeSet<String> {
    let locale = LocaleLoader::load(language).expect("locale must load");
    locale
        .messages
        .keys()
        // Normalize dot-notation alias keys back to native FTL style so
        // `tool-desc-read` and its alias `tool.desc.read` collapse into one entry.
        .map(|key| key.replace('.', "-"))
        .filter(|key| key.starts_with("tool-desc-"))
        .collect()
}

#[test]
fn tool_desc_keys_match_between_en_and_zh() {
    let en_keys = tool_desc_keys(Language::English);
    let zh_keys = tool_desc_keys(Language::Chinese);

    // The templates must exist (the mapping table defines them).
    assert!(
        !en_keys.is_empty(),
        "en.ftl should define tool-desc-* templates"
    );
    assert!(
        en_keys.contains("tool-desc-read"),
        "en.ftl should define tool-desc-read"
    );

    // En and Zh must define exactly the same set of tool-desc-* keys.
    let missing_in_zh: Vec<_> = en_keys.difference(&zh_keys).cloned().collect();
    let missing_in_en: Vec<_> = zh_keys.difference(&en_keys).cloned().collect();
    assert!(
        missing_in_zh.is_empty() && missing_in_en.is_empty(),
        "tool-desc-* key drift:\nmissing in zh.ftl: {:?}\nmissing in en.ftl: {:?}",
        missing_in_zh,
        missing_in_en
    );
}
