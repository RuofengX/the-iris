//! Markdown 转终端行。
//!
//! 只覆盖对话里常见的元素：标题、段落、列表、引用、代码块、行内代码、
//! 粗体、斜体、分隔线。表格与图片按普通文本处理。

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// 把一段 Markdown 变成终端行。
pub fn render(text: &str) -> Vec<Line<'static>> {
    let mut builder = Builder::default();
    for event in Parser::new_ext(text, Options::empty()) {
        builder.apply(event);
    }
    builder.finish()
}

/// 当前打开的块。
#[derive(Default)]
enum Block {
    #[default]
    None,
    Code,
}

#[derive(Default)]
struct Builder {
    lines: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    /// 修饰栈：粗体、斜体各算一层。
    bold: usize,
    italic: usize,
    /// 列表缩进层数。
    indent: usize,
    /// 列表项的符号，段落开始时补。
    marker: Option<&'static str>,
    /// 段落第一行的前缀，例如标题的竖条。
    prefix: Option<&'static str>,
    prefix_color: Color,
    block: Block,
}

impl Builder {
    fn apply(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.push_text(&text),
            Event::Code(code) => {
                let style = Style::default().fg(Color::Yellow);
                self.spans.push(Span::styled(code.to_string(), style));
            }
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.break_line(),
            Event::Rule => {
                self.break_line();
                self.lines.push(Line::styled(
                    "─".repeat(40),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.break_line();
                self.prefix = Some("▎ ");
                self.prefix_color = heading_color(level as usize);
                self.bold += 1;
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::CodeBlock(kind) => {
                self.break_line();
                self.block = Block::Code;
                if let CodeBlockKind::Fenced(language) = kind
                    && !language.is_empty()
                {
                    self.lines.push(Line::styled(
                        format!("  {language}"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }
            Tag::List(_) => self.indent += 1,
            Tag::Item => {
                self.break_line();
                self.marker = Some("• ");
            }
            Tag::BlockQuote(_) => {
                self.break_line();
                self.prefix = Some("▏ ");
                self.prefix_color = Color::DarkGray;
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Item => self.break_line(),
            TagEnd::BlockQuote(_) => {
                self.break_line();
                self.prefix = None;
            }
            TagEnd::Heading(_) => {
                // 先收行，前缀才用得上。
                self.break_line();
                self.bold = self.bold.saturating_sub(1);
                self.prefix = None;
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::CodeBlock => {
                self.block = Block::None;
                self.break_line();
            }
            TagEnd::List(_) => {
                self.indent = self.indent.saturating_sub(1);
                self.break_line();
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if matches!(self.block, Block::Code) {
            for (index, part) in text.split('\n').enumerate() {
                if index > 0 {
                    self.break_line();
                }
                if !part.is_empty() {
                    self.spans.push(Span::styled(
                        format!("  {part}"),
                        Style::default().fg(Color::Green),
                    ));
                }
            }
            return;
        }

        let mut style = Style::default();
        if self.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        self.spans.push(Span::styled(text.to_string(), style));
    }

    /// 结束当前行，补上前缀与缩进。
    fn break_line(&mut self) {
        if self.spans.is_empty() && self.marker.is_none() {
            return;
        }
        let mut spans = Vec::new();
        if let Some(prefix) = self.prefix {
            spans.push(Span::styled(prefix, Style::default().fg(self.prefix_color)));
        }
        if let Some(marker) = self.marker.take() {
            spans.push(Span::raw("  ".repeat(self.indent.saturating_sub(1))));
            spans.push(Span::styled(marker, Style::default().fg(Color::Cyan)));
        } else if self.prefix.is_none() && self.indent > 0 {
            spans.push(Span::raw("  ".repeat(self.indent)));
        }
        spans.append(&mut self.spans);
        self.lines.push(Line::from(spans));
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.break_line();
        self.lines
    }
}

fn heading_color(level: usize) -> Color {
    match level {
        1 => Color::Cyan,
        2 => Color::Blue,
        _ => Color::Magenta,
    }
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
        let lines = render("# 标题\n\n正文一句。");
        let text = text_of(&lines);
        assert!(text.contains("▎ 标题"), "实际: {text}");
        assert!(text.contains("正文一句。"));
    }

    #[test]
    fn 列表带符号与缩进() {
        let text = text_of(&render("- 一\n- 二"));
        assert!(text.contains("• 一"), "实际: {text}");
        assert!(text.contains("• 二"));
    }

    #[test]
    fn 代码块原样保留() {
        let text = text_of(&render("```rust\nlet a = 1;\n```"));
        assert!(text.contains("  let a = 1;"));
        assert!(text.contains("rust"));
    }

    #[test]
    fn 行内代码与粗体() {
        let lines = render("看 `df -h` 与 **重点**");
        let spans = &lines[0].spans;
        assert!(spans.iter().any(|span| span.content.contains("df -h")));
        assert!(spans.iter().any(|span| span.content.contains("重点")
            && span.style.add_modifier.contains(Modifier::BOLD)));
    }
}
