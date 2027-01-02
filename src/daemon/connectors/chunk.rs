//! 回复分块：把一条回复切成每块 ≤ `max_chars` 个字符的若干块。
//!
//! 飞书单条消息正文有长度上限，超长回复必须拆成多条按序发送（见
//! [`crate::daemon::connectors::feishu`] 的 reply sink）。切分按**字符数**
//! （`chars().count()`）而不是字节数——中文回复按字节切会切碎多字节字符。
//!
//! 围栏代码块（```` ``` ````）尽量整段不切：跨块被截断的代码块在飞书里渲染不出
//! 代码样式。只有单个代码块自身就超过 `max_chars` 时才硬切，并在每块开头重写
//! fence 头、结尾补 fence 尾，保证每块渲染正确。

/// 一对围栏代码块的边界之外的最小可用预算（open 头 + 换行 + close 尾）。
fn is_fence_line(line: &str) -> bool {
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    indent <= 3 && line[indent..].starts_with("```")
}

/// 文本的组成块：普通文本（原文精确子串）或一个围栏代码块。
enum Block {
    Plain(String),
    Fence {
        /// 开 fence 的那一行（含换行符，按原文）。
        open: String,
        /// fence 之间的行（按原文）。
        body: String,
        /// 关 fence 的那一行（含换行符，按原文）。
        close: String,
    },
}

/// 一个「原子」片段：分块时不切开的最小单位，拼接顺序与原文一致。
struct Atom {
    text: String,
    chars: usize,
}

impl Atom {
    fn new(text: String) -> Self {
        let chars = text.chars().count();
        Self { text, chars }
    }
}

/// 把 `text` 切成每块不超过 `max_chars` 个字符的若干块，按原顺序返回。
///
/// 契约：
/// - **非硬切场景**（所有围栏代码块都放得下）：`chunks.concat() == text`
///   —— 分块是原文的精确切分，不丢字符、不改顺序、不静默截断，也不 `trim`
///   掉块内的换行（否则拼接就不再等于原文）。
/// - **硬切场景**（单个围栏代码块自身超过 `max_chars`）：为渲染正确，每块重新
///   打开并关闭 fence，因此拼接后**会多出重复的 fence 行**，
///   `chunks.concat() != text`。这是有意为之（渲染正确性优先）——不要为了凑
///   「拼接等于原文」改成静默截断或丢掉 fence。
/// - 空文本（或切完只剩空白）→ `vec![]`：空回复不产生任何消息。
pub fn chunk_markdown(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars.max(1);
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;

    for atom in atoms(text, max_chars) {
        if atom.chars > max_chars {
            // 兜底：`atoms` 已保证每个原子 ≤ max_chars，这里只防退化输入。
            flush(&mut cur, &mut cur_chars, &mut chunks);
            for piece in hard_split_chars(&atom.text, max_chars) {
                if !piece.trim_end().is_empty() {
                    chunks.push(piece);
                }
            }
            continue;
        }
        if cur_chars + atom.chars > max_chars {
            flush(&mut cur, &mut cur_chars, &mut chunks);
        }
        cur.push_str(&atom.text);
        cur_chars += atom.chars;
    }
    flush(&mut cur, &mut cur_chars, &mut chunks);
    chunks
}

/// 收尾当前块：只剩空白（`trim_end()` 后为空）就不 push，避免发一条空消息。
fn flush(cur: &mut String, cur_chars: &mut usize, chunks: &mut Vec<String>) {
    if !cur.trim_end().is_empty() {
        chunks.push(std::mem::take(cur));
    } else {
        cur.clear();
    }
    *cur_chars = 0;
}

/// 把全文切成原子序列（顺序与原文一致、非硬切时无损）。
fn atoms(text: &str, max_chars: usize) -> Vec<Atom> {
    let mut out = Vec::new();
    for block in tokenize(text) {
        match block {
            Block::Plain(plain) => plain_atoms(&plain, max_chars, &mut out),
            Block::Fence { open, body, close } => {
                fence_atoms(&open, &body, &close, max_chars, &mut out)
            }
        }
    }
    out
}

/// 逐行扫描：以 ```` ``` ```` 开头（允许 ≤3 个前导空格）的行作为 fence 起/止。
///
/// 未闭合的 fence 视为普通文本（不臆造一个关闭 fence 出来）。
fn tokenize(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut blocks = Vec::new();
    let mut plain = String::new();
    let mut i = 0;
    while i < lines.len() {
        if is_fence_line(lines[i]) {
            if let Some(j) = (i + 1..lines.len()).find(|&j| is_fence_line(lines[j])) {
                if !plain.is_empty() {
                    blocks.push(Block::Plain(std::mem::take(&mut plain)));
                }
                blocks.push(Block::Fence {
                    open: lines[i].to_string(),
                    body: lines[i + 1..j].concat(),
                    close: lines[j].to_string(),
                });
                i = j + 1;
                continue;
            }
        }
        plain.push_str(lines[i]);
        i += 1;
    }
    if !plain.is_empty() {
        blocks.push(Block::Plain(plain));
    }
    blocks
}

/// 普通文本：按 `\n\n` 切段 → 按 `\n` 切行 → 单行超预算才按字符硬切。
fn plain_atoms(plain: &str, max_chars: usize, out: &mut Vec<Atom>) {
    for para in split_keeping(plain, "\n\n") {
        for line in split_keeping(&para, "\n") {
            if line.chars().count() > max_chars {
                for piece in hard_split_chars(&line, max_chars) {
                    out.push(Atom::new(piece));
                }
            } else {
                out.push(Atom::new(line));
            }
        }
    }
}

/// 围栏代码块：整段放得下就整段不切；否则按行装箱，每箱重写 fence 头尾。
fn fence_atoms(open: &str, body: &str, close: &str, max_chars: usize, out: &mut Vec<Atom>) {
    let whole = format!("{open}{body}{close}");
    if whole.chars().count() <= max_chars {
        out.push(Atom::new(whole));
        return;
    }
    // 硬切：拼接不再等于原文（重复 fence 行），见 `chunk_markdown` 的文档。
    let head = open.trim_end().to_string();
    let tail = close.trim_end().to_string();
    let overhead = head.chars().count() + 1 + tail.chars().count();
    if overhead >= max_chars {
        // 预算小到装不下 fence 头尾（退化输入）：直接按字符硬切原文。
        for piece in hard_split_chars(&whole, max_chars) {
            out.push(Atom::new(piece));
        }
        return;
    }
    let budget = max_chars - overhead;
    let mut piece_body = String::new();
    let mut piece_chars = 0usize;
    for line in split_keeping(body, "\n") {
        let line_chars = line.chars().count();
        if line_chars > budget {
            flush_fence(&head, &tail, &mut piece_body, &mut piece_chars, out);
            // 单行超预算：按字符硬切，每片末尾补 \n，避免 ``` 粘到代码行上。
            let sub_budget = budget.saturating_sub(1).max(1);
            for sub in hard_split_chars(line.trim_end_matches('\n'), sub_budget) {
                out.push(Atom::new(format!("{head}\n{sub}\n{tail}")));
            }
            continue;
        }
        if piece_chars + line_chars > budget {
            flush_fence(&head, &tail, &mut piece_body, &mut piece_chars, out);
        }
        piece_body.push_str(&line);
        piece_chars += line_chars;
    }
    flush_fence(&head, &tail, &mut piece_body, &mut piece_chars, out);
}

fn flush_fence(
    head: &str,
    tail: &str,
    piece_body: &mut String,
    piece_chars: &mut usize,
    out: &mut Vec<Atom>,
) {
    if !piece_body.is_empty() {
        out.push(Atom::new(format!("{head}\n{piece_body}{tail}")));
    }
    piece_body.clear();
    *piece_chars = 0;
}

/// 按 `sep` 切分但**保留**分隔符（附在每片末尾），因此各片拼接等于原串。
fn split_keeping(text: &str, sep: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find(sep) {
        let end = idx + sep.len();
        out.push(rest[..end].to_string());
        rest = &rest[end..];
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

/// 按字符数硬切（`chars()`，不是字节切片）。
fn hard_split_chars(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(max_chars)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nine_thousand_chars_becomes_three_chunks_without_loss() {
        let text = "a".repeat(9000);
        let chunks = chunk_markdown(&text, 4000);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 4000));
        assert_eq!(chunks.concat(), text); // 拼接后与原文一致
    }

    #[test]
    fn short_text_is_a_single_chunk() {
        assert_eq!(chunk_markdown("hello", 4000), vec!["hello".to_string()]);
        assert!(
            chunk_markdown("", 4000).is_empty(),
            "empty text produces no message"
        );
    }

    #[test]
    fn fenced_code_block_is_never_split_across_chunks() {
        let code = format!("```rust\n{}\n```", "let x = 1;\n".repeat(100)); // ~1100 chars
        let text = format!(
            "{}\n\n{}\n\n{}",
            "lead ".repeat(400),
            code,
            "tail ".repeat(400)
        );
        let chunks = chunk_markdown(&text, 4000);
        assert!(chunks.len() >= 2);
        // 代码块完整落在某一个块里
        assert!(
            chunks.iter().any(|c| c.contains(&code)),
            "code block kept whole"
        );
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn oversized_fence_is_hard_split_by_lines_and_reopens_fence() {
        let code = format!("```text\n{}\n```", "0123456789\n".repeat(600)); // ~7200 chars > 4000
        let chunks = chunk_markdown(&code, 4000);
        assert!(chunks.len() >= 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= 4000));
        // 每块都以 ```text 打开并以 ``` 关闭，保证渲染正确
        for c in &chunks {
            assert!(
                c.starts_with("```text"),
                "chunk starts with reopened fence: {c:.20}"
            );
            assert!(c.trim_end().ends_with("```"));
        }
    }

    // ── 补强用例（自审阶段加的边界）───────────────────────────────────────

    /// 中文按**字符**计数（不是字节）：9000 个汉字切成 3 块，每块 ≤4000 字符。
    #[test]
    fn cjk_text_is_chunked_by_characters_not_bytes() {
        let text = "中".repeat(9000);
        assert_eq!(text.len(), 27000, "sanity: 3 bytes per char");
        let chunks = chunk_markdown(&text, 4000);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 4000));
        assert_eq!(chunks.concat(), text);
    }

    /// 纯空白文本不产生任何消息（否则会发一条空卡片出去）。
    #[test]
    fn whitespace_only_text_produces_no_chunks() {
        assert!(chunk_markdown("   \n\n  \t\n", 4000).is_empty());
    }

    /// 尾部纯空白会被丢弃（宁可少一个空块，也不发空消息），因此此时
    /// `concat()` 少了末尾空白——这是有意的，不是静默截断正文。
    #[test]
    fn trailing_blank_tail_is_dropped_rather_than_sent_as_an_empty_chunk() {
        let text = format!("{}\n\n", "a".repeat(4000));
        let chunks = chunk_markdown(&text, 4000);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], "a".repeat(4000));
    }

    /// 单个 fence 内的一行就超过预算：按字符硬切并保持每块 fence 闭合。
    #[test]
    fn a_single_oversized_line_inside_a_fence_stays_closed() {
        let code = format!("```text\n{}\n```", "x".repeat(5000));
        let chunks = chunk_markdown(&code, 4000);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= 4000));
        for c in &chunks {
            assert!(c.starts_with("```text\n"));
            assert!(c.trim_end().ends_with("```"));
        }
        // 正文没丢：把 fence 行去掉、忽略换行后拼回来等于原字符数
        let body_chars: usize = chunks
            .iter()
            .map(|c| {
                c.trim_start_matches("```text\n")
                    .trim_end()
                    .trim_end_matches("```")
                    .chars()
                    .filter(|c| *c != '\n')
                    .count()
            })
            .sum();
        assert_eq!(body_chars, 5000);
    }

    /// 两个都放得下的 fence 各保持完整，且整体顺序与原文一致。
    #[test]
    fn two_whole_fences_keep_order_and_stay_intact() {
        let a = format!("```rust\n{}\n```", "let a = 1;\n".repeat(20));
        let b = format!("```go\n{}\n```", "var b = 2\n".repeat(20));
        let text = format!("intro\n\n{a}\n\nmid\n\n{b}\n\noutro");
        let chunks = chunk_markdown(&text, 4000);
        // 原文只有 ~600 字符 → 单块，两个 fence 都在里面且顺序正确
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks.concat(), text);
        let ia = chunks[0].find(&a).expect("fence a present");
        let ib = chunks[0].find(&b).expect("fence b present");
        assert!(ia < ib, "fence order preserved");
    }
}
