/**
 * Syntax-highlighted code block for Markdown rendering.
 *
 * Uses shiki (the same TextMate engine as VS Code) via `shiki/core` with
 * per-language imports and the JavaScript regex engine — importing the full
 * `shiki` bundle instead would emit ~300 chunks (~10 MB) of unused grammars
 * and the Oniguruma WASM. The highlighter is created once at module load — an
 * async one-time cost — after which `codeToHtml` is fully synchronous, so the
 * streaming chat UX never stutters on token-by-token re-renders. Until the
 * highlighter finishes initializing, blocks fall back to plain <pre> text
 * (identical to the unregistered-language path).
 *
 * Inline code (no language / single line, no newline) is styled by the
 * Markdown wrapper's descendant-selector classes (see MARKDOWN_CLASSES in
 * ChatView.tsx) and does not enter this component.
 */
import { useEffect, useState } from "react";
import type { HighlighterCore } from "shiki/core";

import { getHighlighter, isRegisteredLang, resolveLanguage, THEME } from "./highlighter";

export interface CodeBlockProps {
  language: string | null;
  value: string;
}

export function CodeBlock({ language, value }: CodeBlockProps) {
  const [highlighter, setHighlighter] = useState<HighlighterCore | null>(null);

  useEffect(() => {
    let live = true;
    getHighlighter().then((h) => {
      if (live) setHighlighter(h);
    });
    return () => {
      live = false;
    };
  }, []);

  const resolved = language ? resolveLanguage(language) : "text";
  const isRegistered = language !== null && isRegisteredLang(language);

  // If the language isn't registered (or the highlighter is still loading),
  // render plain preformatted text rather than guessing — predictable output
  // beats surprising output.
  // Both branches rely on the Markdown wrapper's [&_pre]/[&_pre_code]
  // descendant classes (MARKDOWN_CLASSES in ChatView.tsx) for container
  // styling — including the important bg-background that overrides shiki's
  // inline background-color.
  if (!isRegistered || !highlighter) {
    return (
      <pre>
        <code>{value}</code>
      </pre>
    );
  }

  const html = highlighter.codeToHtml(value, { lang: resolved, theme: THEME });

  // shiki emits a complete <pre class="shiki"> element. The HTML is generated
  // by shiki from the code string itself — no user-controlled markup survives
  // tokenization.
  return <div dangerouslySetInnerHTML={{ __html: html }} />;
}
