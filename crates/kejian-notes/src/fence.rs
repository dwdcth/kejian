//! 围栏代码块感知的 Markdown 行遍历器（D13 与 wiki 链接扫描共用）。
//!
//! CommonMark 围栏语义的宽松子集，覆盖笔记场景需要的全部形态：
//! - ```` ``` ```` 与 `~~~` 两种围栏字符，任意缩进（含列表项内缩进 >3 空格的围栏）；
//! - 开启围栏可带 info string（```` ```rust ````），关闭行必须整行只有围栏字符；
//! - 长四反引号围栏内出现的三反引号行不关闭它（不小于开启长度才关闭）；
//! - 不同字符的 fence 行在围栏内只是内容（围栏不嵌套）；
//! - 未闭合围栏直到文件末尾都算代码。

/// 一段开启中的围栏：字符与长度。
#[derive(Clone, Copy)]
struct Fence {
    ch: char,
    len: usize,
}

/// 行首的围栏标记（>= 3 个连续 `` ` `` 或 `~`）：返回（字符, 数量）。
/// `` ` `` 与 `~` 均为 ASCII 单字节，字符数与字节数一致。
fn fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.as_bytes().first().copied()? as char;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b as char == ch).count();
    (len >= 3).then_some((ch, len))
}

/// `trimmed` 整行是否都是 `ch`（关闭围栏的形态：无 info string）。
fn all_fence_chars(trimmed: &str, ch: char) -> bool {
    !trimmed.is_empty() && trimmed.bytes().all(|b| b as char == ch)
}

/// 遍历 `md` 的每一行，产出围栏代码块**之外**的 `(0-based 行号, 行文本)`。
///
/// 行号以 `md.split('\n')` 为准（与 `directives` 的行改写共用同一坐标系）；
/// 围栏开/关行本身与围栏内的所有行都不产出。
pub fn lines_outside_fences(md: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut fence: Option<Fence> = None;
    for (i, line) in md.split('\n').enumerate() {
        let trimmed = line.trim();
        match fence {
            None => {
                if let Some((ch, len)) = fence_marker(trimmed) {
                    fence = Some(Fence { ch, len });
                } else {
                    out.push((i, line));
                }
            }
            Some(f) => {
                let closes = fence_marker(trimmed)
                    .is_some_and(|(ch, len)| ch == f.ch && len >= f.len && all_fence_chars(trimmed, ch));
                if closes {
                    fence = None;
                }
                // 围栏内（含未匹配的“关闭”尝试）：严格跳过。
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(md: &str) -> Vec<usize> {
        lines_outside_fences(md).into_iter().map(|(i, _)| i).collect()
    }

    #[test]
    fn plain_lines_all_pass() {
        assert_eq!(idx("a\nb\nc"), vec![0, 1, 2]);
        assert_eq!(idx(""), vec![0]); // 空串也是一行
    }

    #[test]
    fn basic_backtick_fence() {
        let md = "前\n```rust\ncode\n```\n后";
        assert_eq!(idx(md), vec![0, 4]);
    }

    #[test]
    fn tilde_fence_and_info() {
        let md = "~~~py\nx = 1\n~~~\n尾";
        assert_eq!(idx(md), vec![3]);
    }

    #[test]
    fn longer_fence_wins_over_shorter_inside() {
        // 四反引号围栏内的三反引号行只是内容。
        let md = "````\n```\ninner\n```\n````\nout";
        assert_eq!(idx(md), vec![5]);
    }

    #[test]
    fn different_fence_char_does_not_nest() {
        // ``` 内的 ~~~ 行不开启新围栏，``` 仍由 ``` 关闭。
        let md = "```\n~~~\n```\nz";
        assert_eq!(idx(md), vec![3]);
    }

    #[test]
    fn indented_fence_counts() {
        let md = "- 项\n  ```\n  code\n  ```\n- 项2";
        assert_eq!(idx(md), vec![0, 4]);
    }

    #[test]
    fn unclosed_fence_runs_to_end() {
        let md = "a\n```\n永远代码";
        assert_eq!(idx(md), vec![0]);
    }

    #[test]
    fn close_line_with_content_is_not_close() {
        // 关闭行带尾随内容 → 只是代码内容。
        let md = "```\n``` x\ny\n```\nz";
        // 行 1 带尾随内容不关闭；行 2 仍在围栏内；行 3 才是关闭行（不产出）；
        // 只有行 4 `z` 在围栏外。
        assert_eq!(idx(md), vec![4]);
    }
}
