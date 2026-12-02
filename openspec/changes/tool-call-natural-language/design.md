# Design: tool-call-natural-language

## Context

See proposal.md – Why. Current rendering:

- **TUI** (`src/tui/components/chat.rs:361` `tool_verb`, `src/tui/util.rs:388` `tool_label`): verb stem + bare label, e.g. `• Read: src/tui/util.rs`. Both functions are hardcoded English, pure, and covered by no locale.
- **Web** (`web/src/features/chat/ToolCallCard.tsx:115` `argSummary`): tool name + first matching arg of `path/command/q/pattern/query/url`, hardcoded English.
- **i18n**: `src/i18n/` provides a Fluent-backed `Translator` with embedded `locales/*.ftl` (`en`, `zh` exist), behind default feature `i18n`. **The global translator is never initialized at runtime today** — `i18n::init`/`t_args` have no call sites; only unit tests construct a `Translator` directly. The loader normalizes Fluent placeholders `{ $x }` → `{x}` and `translate_with_args` does string replacement.
- The Web frontend has **no i18n infrastructure**; UI strings are hardcoded English.

## Goals / Non-Goals

Goals:
- One shared, deterministic mapping from `(tool_name, args, phase)` → localized sentence, per frontend.
- Bilingual (en/zh) from day one, English fallback for missing keys.
- Zero changes to tool execution, protocols, or persisted transcripts.

Non-Goals (beyond proposal's):
- Initializing the global `i18n` translator for the whole app (that's a separate cross-cutting change; we avoid coupling to it).
- Translating status labels (`ok`/`running…`) or other timeline chrome.

## Decisions

### D1: Sentence generation is a single pure function per frontend

Signature (conceptually identical on both sides):

```
describe_tool(name, args_json, phase: Running|Completed, lang) -> String
```

- Rust: `pub fn tool_description(name: &str, args: &serde_json::Value, running: bool) -> String` added to `src/tui/util.rs` (the file that already owns `tool_label`). `tool_label` stays as the argument extractor and is called internally, so the two mappings cannot drift.
- TS: `export function describeTool(name, args, running, lang)` in a new `web/src/features/chat/toolDescribe.ts`, reusing the existing arg-priority list from `argSummary` (which is then deleted in favor of the new function).

Rationale: keeps the change surgical; existing call sites (`chat.rs` collapsed-tool branch, `ToolCallCard`/`RunningToolCard`) swap one expression.

### D2: Templates are data, not code branches

Per tool key, a template with `{arg}` / `{n}` placeholders, in both languages, plus a progressive variant. Composition order: pick template → extract key arg (existing `tool_label` / arg-priority logic) → truncate → substitute.

- **TUI**: templates appended to `locales/en.ftl` / `zh.ftl` as `tool-desc-*` keys (Fluent, so future locales ride along). Loaded through a **dedicated lightweight resolver**, not the global `TRANSLATOR` (see D3).
- **Web**: a plain TS dictionary `{ en: {...}, zh: {...} }` co-located in `toolDescribe.ts`. Web has no Fluent runtime and adding one for ~30 strings is unjustified; the dictionary shape mirrors the ftl keys 1:1 so the two sides stay aligned by convention.

Alternatives considered:
- *Branch per tool in code with hardcoded strings* — rejected: doubles the mapping table per language, untestable as data.
- *Full Fluent bundle in Web* — rejected: dependency + runtime cost for one feature; revisit when Web localizes wholesale.

### D3: TUI language resolution is self-contained, defaulting to English

Because the global translator is never initialized (calling `i18n::translator()` would panic), `tool_description` must NOT go through `i18n::t_args`. Instead:

- Add `tool_desc_lang()` helper: reads `WGENTY_LANG` env var (`zh*`/`en*`), default `en`. (A config `Settings` field is deliberately out of scope — noted in Open Questions.)
- Load the two embedded `tool-desc-*` templates via the existing `LocaleLoader` path once (`OnceLock`), resolve by key with English fallback, do the same `{x}` replacement the translator does.

Rationale: works today regardless of the dormant i18n bootstrap; when the app later wires a language setting, this helper is the single seam to update. Alternative — *initialize the global translator in TUI main and use `t_args`* — was rejected for this change: it broadens blast radius to app startup and every future `t()` call, and the `i18n` feature can be compiled out, which would break the chat component's build.

### D4: Web language detection uses browser locale, overridable

`detectLang()`: `localStorage["wgenty-lang"]` if set → else `navigator.language.startsWith("zh") ? "zh" : "en"`. No settings UI in this change; power users can set the localStorage key. This matches the Web frontend's current no-i18n reality while making the feature testable in both languages.

### D5: Long arguments truncate at the sentence layer

- Truncation limit 60 chars (Unicode-aware `chars().take(60)` + `…`), applied to the extracted key arg *before* substitution, so sentences stay intact. (Current `tool_label` truncates at 80; keep `tool_label` as-is for other consumers, truncate to 60 inside `tool_description`.)
- `apply_patch`: count `*** Add File:`/`*** Update File:`/`*** Delete File:` markers in the patch text → `Edited {n} files` template; falls back to workdir or truncated patch when no markers parse.
- `task`: use `subagent_type`/`description` args → `Spawned {type} subagent: {desc}`.

### D6: Running vs completed is a template variant, not a string munge

Each mapped tool has `tool-desc-<tool>` (completed) and `tool-desc-<tool>-running` (progressive). Avoids locale-specific grammar hacks (Chinese progressive ≠ English `-ing`).

## Risks / Trade-offs

- [Two template sources (ftl + TS dict) can drift] → Mirror keys 1:1, same names; a Rust unit test asserts every `tool-desc-*` key exists in both `en.ftl` and `zh.ftl`; a Web vitest asserts en/zh dicts have identical key sets and cover the same tool list as Rust's mapping (tool list duplicated by convention; documented in both files).
- [New tools added without a template show generic text] → Acceptable by design (spec: graceful degradation); generic template still reads naturally.
- [Truncation mid-token (e.g. a path) may look odd] → Ellipsis suffix signals truncation; full args remain in expanded view (spec requirement).
- [Env-var language feels hidden] → Documented in the capability spec + `settings.json.template` comment; deliberate stopgap until a real language setting exists.

## Migration Plan

Purely additive display change; no persisted data or protocol change. Rollback = revert commits. Old saved sessions re-render through the new function identically (descriptions are computed from `tool_name`+`tool_args` at render time, never stored).

## Open Questions

- Where should the user-facing language setting live long-term (`Settings.ui_language`? config panel)? Tracked as a follow-up; this change's `WGENTY_LANG`/`localStorage` seams are compatible with any answer.
