/**
 * `! <command>` detection — identical to the TUI rule (`is_bang_input` /
 * `parse_bang_command` in src/tui/app/input.rs):
 *  - only the FIRST line (after trim) decides;
 *  - `!ls` and `! ls` are equivalent (strip `!`, then left-trim);
 *  - a bare `!` yields "" so the caller shows the usage hint;
 *  - anything else (including `!` on a later line) is a normal message.
 */
export function parseBangCommand(text: string): string | null {
  const firstLine = text.split("\n")[0] ?? "";
  const trimmedStart = firstLine.trimStart();
  if (!trimmedStart.startsWith("!")) return null;
  const command = trimmedStart.slice(1).trimStart();
  if (command === "") return "";
  // 多行输入：首行 `!` 后的内容 + 其余行整体作为命令交给 daemon。
  const restLines = text.split("\n").slice(1);
  return [command, ...restLines].join("\n");
}
