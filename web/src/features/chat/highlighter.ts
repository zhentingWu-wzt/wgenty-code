import { createHighlighterCore, type HighlighterCore } from "shiki/core";
import { createJavaScriptRegexEngine } from "shiki/engine/javascript";

let highlighterPromise: Promise<HighlighterCore> | null = null;

/**
 * Returns the app-wide highlighter singleton. Also used by the file preview
 * panel (features/files/PreviewPanel.tsx) — never create a second core, the
 * grammar/theme imports are the expensive part.
 */
export function getHighlighter(): Promise<HighlighterCore> {
  if (!highlighterPromise) {
    highlighterPromise = createHighlighterCore({
      themes: [import("shiki/dist/themes/one-dark-pro.mjs")],
      // Register only the languages we expect from a coding agent. Additional
      // languages can be added here as needed; each one is a small additive
      // cost. (Unregistered languages fall back to plain text — no crash.)
      langs: [
        import("shiki/dist/langs/bash.mjs"),
        import("shiki/dist/langs/json.mjs"),
        import("shiki/dist/langs/rust.mjs"),
        import("shiki/dist/langs/typescript.mjs"),
        import("shiki/dist/langs/javascript.mjs"),
        import("shiki/dist/langs/python.mjs"),
        import("shiki/dist/langs/toml.mjs"),
        import("shiki/dist/langs/yaml.mjs"),
        import("shiki/dist/langs/markdown.mjs"),
        import("shiki/dist/langs/css.mjs"),
        import("shiki/dist/langs/html.mjs"),
      ],
      engine: createJavaScriptRegexEngine(),
    });
  }
  return highlighterPromise;
}

/** Highlight theme shared with the preview panel — keep the pair in sync. */
export const THEME = "one-dark-pro";

/** Languages registered in `getHighlighter` — keep the two lists in sync. */
const LANGS = [
  "bash",
  "json",
  "rust",
  "typescript",
  "javascript",
  "python",
  "toml",
  "yaml",
  "markdown",
  "css",
  "html",
] as const;

// Alias registry: common alternative fence labels -> registered language.
const ALIASES: Record<string, string> = {
  sh: "bash",
  shell: "bash",
  zsh: "bash",
  ts: "typescript",
  tsx: "typescript",
  js: "javascript",
  jsx: "javascript",
  py: "python",
  rs: "rust",
  yml: "yaml",
  md: "markdown",
};

// Kick off initialization immediately — by the time the first assistant
// message streams in, highlighting is almost always ready.
getHighlighter();

/** Whether `lang` is registered in the singleton — callers outside this file
 *  (the preview panel's extension mapping) guard against drift by checking
 *  before calling `codeToHtml`, which throws on unknown langs. Applies the
 *  same alias resolution as CodeBlock itself. */
export function isRegisteredLang(language: string): boolean {
  const resolved = ALIASES[language] ?? language;
  return (LANGS as readonly string[]).includes(resolved);
}

export function resolveLanguage(language: string): string {
  return ALIASES[language] ?? language;
}

