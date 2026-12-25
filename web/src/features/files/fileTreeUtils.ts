import type { GitChangeKind } from "../../api/types";

/** Daemon-side listing cap (src/daemon/workspace_files.rs). */
export const LIST_LIMIT = 2000;

/** Generated dirs that are usually build output / deps: greyed out and stay
 *  collapsed by default (expanding is still allowed). */
const MUTED_DIR_NAMES = new Set(["target", "node_modules", "dist"]);

export function isMutedDir(name: string): boolean {
  return MUTED_DIR_NAMES.has(name);
}

/** Tailwind text color per change kind — the single source of tree coloring. */
export const STATUS_COLOR: Record<GitChangeKind, string> = {
  added: "text-success",
  modified: "text-warning",
  deleted: "text-danger",
};

/** Extensions treated as text for the tab's first-guess `kind`. The preview
 *  panel re-checks against the actual fetchFile response, so this only picks
 *  the initial icon/fallback — unknown or non-text extensions guess "binary". */
const TEXT_EXTENSIONS = new Set([
  // systems languages
  "rs",
  "go",
  "zig",
  "py",
  "rb",
  "java",
  "kt",
  "swift",
  "scala",
  "dart",
  "c",
  "h",
  "cpp",
  "hpp",
  "cc",
  "hh",
  "cs",
  "m",
  "mm",
  "php",
  "lua",
  "pl",
  "r",
  // shell
  "sh",
  "bash",
  "zsh",
  "fish",
  "ps1",
  "bat",
  "cmd",
  // web / frontend
  "ts",
  "tsx",
  "js",
  "jsx",
  "mjs",
  "cjs",
  "vue",
  "svelte",
  "html",
  "htm",
  "css",
  "scss",
  "sass",
  "less",
  // data & config
  "json",
  "jsonc",
  "json5",
  "toml",
  "yaml",
  "yml",
  "xml",
  "ini",
  "cfg",
  "conf",
  "env",
  "properties",
  "lock",
  "sql",
  "csv",
  "tsv",
  // docs & text
  "md",
  "mdx",
  "txt",
  "rst",
  "adoc",
  "log",
  "diff",
  "patch",
]);

/** Common extensionless files that are text (matched lowercased). */
const TEXT_FILENAMES = new Set([
  "makefile",
  "dockerfile",
  "license",
  "licence",
  "readme",
  "changelog",
  "notice",
  "authors",
  "contributors",
  "codeowners",
  ".gitignore",
  ".gitattributes",
  ".gitmodules",
  ".dockerignore",
  ".editorconfig",
  ".env",
  ".npmrc",
  ".nvmrc",
  ".tool-versions",
]);

/** First-guess preview kind by file name; the panel re-checks on fetch. */
export function guessFileKind(name: string): "text" | "binary" {
  const lower = name.toLowerCase();
  const dot = lower.lastIndexOf(".");
  if (dot > 0) return TEXT_EXTENSIONS.has(lower.slice(dot + 1)) ? "text" : "binary";
  return TEXT_FILENAMES.has(lower) ? "text" : "binary";
}

/** `dir + "/" + name` without doubling the slash at filesystem roots. */
export function joinPath(dir: string, name: string): string {
  return dir.endsWith("/") ? `${dir}${name}` : `${dir}/${name}`;
}

/** Parent directory of a `/`-joined rel path ("" at the root). */
export function parentOfRel(rel: string): string {
  const idx = rel.lastIndexOf("/");
  return idx === -1 ? "" : rel.slice(0, idx);
}

/** Path of `abs` relative to workspace `root` ("" at the root itself).
 *  Falls back to `abs` unchanged if it is somehow not under the root. */
export function relativeTo(root: string, abs: string): string {
  if (root === "/") return abs.startsWith("/") ? abs.slice(1) : abs;
  const trimmed = root.endsWith("/") ? root.slice(0, -1) : root;
  if (abs === trimmed) return "";
  if (abs.startsWith(`${trimmed}/`)) return abs.slice(trimmed.length + 1);
  return abs;
}

/** Aggregate change kinds up the directory chain, keeping the strongest:
 *  deleted > modified > added (see `KIND_RANK`). */
export function aggregateDirStatus(
  statusByRel: Record<string, GitChangeKind>,
): Map<string, GitChangeKind> {
  const rank: Record<GitChangeKind, number> = { added: 1, modified: 2, deleted: 3 };
  const out = new Map<string, GitChangeKind>();
  for (const [rel, kind] of Object.entries(statusByRel)) {
    let dir = parentOfRel(rel);
    while (dir) {
      const prev = out.get(dir);
      if (!prev || rank[kind] > rank[prev]) out.set(dir, kind);
      dir = parentOfRel(dir);
    }
  }
  return out;
}

