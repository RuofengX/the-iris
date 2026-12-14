//! Markdown 转终端行。
//!
//! 解析与排版都交给 `tui-markdown`，这里只把借用形状换成自有字符串，
//! 方便界面把行留在状态里跨帧复用。

use ratatui::text::{Line, Span};

/// 把一段 Markdown 变成终端行。
pub fn render(text: &str) -> Vec<Line<'static>> {
    tui_markdown::from_str(text)
        .lines
        .into_iter()
        .map(|line| {
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|span| Span::styled(span.content.into_owned(), span.style))
                .collect();
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn 标题与段落() {
        let text = text_of(&render("# 标题\n\n正文一句。"));
        assert!(text.contains("标题"), "实际: {text}");
        assert!(text.contains("正文一句。"));
    }

    #[test]
    fn 列表与代码块() {
        let text = text_of(&render("- 一\n- 二\n\n```rust\nlet a = 1;\n```"));
        assert!(text.contains('一'), "实际: {text}");
        assert!(text.contains("let a = 1;"));
    }

    #[test]
    fn 行内代码保留内容() {
        let text = text_of(&render("看 `df -h` 一眼"));
        assert!(text.contains("df -h"), "实际: {text}");
    }
}
