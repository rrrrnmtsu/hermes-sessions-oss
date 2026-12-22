//! Offline Markdown-to-cells rendering. Never emit ANSI or fetch link targets.
use crate::sanitize::sanitize_for_display;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

pub fn render(input: &str) -> Vec<Line<'static>> {
    let clean = sanitize_for_display(input);
    let mut writer = Writer::default();
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(&clean, options) {
        match event {
            Event::Start(tag) => writer.start(tag),
            Event::End(tag) => writer.end(tag),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => writer.text(&text),
            Event::Code(code) => writer.styled(&code, Style::default().fg(Color::LightCyan)),
            Event::SoftBreak | Event::HardBreak => writer.newline(),
            Event::Rule => {
                writer.space();
                writer.styled("────────", Style::default().add_modifier(Modifier::DIM));
                writer.space();
            }
            Event::TaskListMarker(checked) => writer.styled(
                if checked { "[x] " } else { "[ ] " },
                Style::default().fg(Color::Green),
            ),
            Event::FootnoteReference(id) => writer.text(&format!("[{id}]")),
            Event::InlineMath(text) | Event::DisplayMath(text) => writer.text(&text),
        }
    }
    while writer
        .lines
        .last()
        .is_some_and(|line| line.spans.is_empty())
    {
        writer.lines.pop();
    }
    writer.lines
}

#[derive(Default)]
struct Writer {
    lines: Vec<Line<'static>>,
    styles: Vec<Style>,
    lists: Vec<Option<u64>>,
    links: Vec<String>,
    quote_depth: usize,
    code: bool,
}

impl Writer {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }
    fn push_style(&mut self, style: Style) {
        self.styles.push(self.style().patch(style));
    }
    fn line(&mut self) -> &mut Line<'static> {
        if self.lines.is_empty() {
            self.lines.push(Line::default());
        }
        self.lines.last_mut().expect("line was inserted")
    }
    fn newline(&mut self) {
        self.lines.push(Line::default());
    }
    fn space(&mut self) {
        if self.lines.is_empty() {
            return;
        }
        if self.lines.last().is_some_and(|line| !line.spans.is_empty()) {
            self.newline();
        }
        if self.lines.len() >= 2 && !self.lines[self.lines.len() - 2].spans.is_empty() {
            self.newline();
        }
    }
    fn styled(&mut self, text: &str, style: Style) {
        // Entity decoding can introduce controls after the input was sanitized.
        let clean = sanitize_for_display(text).replace('\t', "    ");
        for (index, part) in clean.split('\n').enumerate() {
            if index > 0 {
                self.newline();
            }
            if part.is_empty() {
                continue;
            }
            let prefix = "│ ".repeat(self.quote_depth.min(8) + usize::from(self.code));
            if self.line().spans.is_empty() && !prefix.is_empty() {
                self.line().spans.push(Span::styled(
                    prefix,
                    Style::default().add_modifier(Modifier::DIM),
                ));
            }
            let spans = &mut self.line().spans;
            // Parser events may split a base character from its combining mark.
            if let Some(last) = spans.last_mut().filter(|last| last.style == style) {
                last.content.to_mut().push_str(part);
            } else {
                spans.push(Span::styled(part.to_owned(), style));
            }
        }
    }
    fn text(&mut self, text: &str) {
        let style = if self.code {
            Style::default().fg(Color::Green)
        } else if self.quote_depth > 0 {
            self.style()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::ITALIC)
        } else {
            self.style()
        };
        self.styled(text, style);
    }
    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { .. } => {
                self.space();
                self.push_style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );
            }
            Tag::Strong => self.push_style(Style::default().add_modifier(Modifier::BOLD)),
            Tag::Emphasis => self.push_style(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::Strikethrough => {
                self.push_style(Style::default().add_modifier(Modifier::CROSSED_OUT))
            }
            Tag::CodeBlock(kind) => {
                self.space();
                let label = match kind {
                    CodeBlockKind::Fenced(lang) => {
                        format!("┌ {}", if lang.is_empty() { "code" } else { &lang })
                    }
                    CodeBlockKind::Indented => "┌ code".into(),
                };
                self.styled(&label, Style::default().add_modifier(Modifier::DIM));
                self.newline();
                self.code = true;
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.space();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                if !self.line().spans.is_empty() {
                    self.newline();
                }
                let indent = "  ".repeat(self.lists.len().saturating_sub(1).min(8));
                let bullet = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let s = format!("{n}. ");
                        *n = n.saturating_add(1);
                        s
                    }
                    _ => "• ".into(),
                };
                self.styled(&(indent + &bullet), Style::default().fg(Color::Cyan));
            }
            Tag::BlockQuote(_) => {
                self.space();
                self.quote_depth += 1;
            }
            Tag::Link { dest_url, .. } => {
                self.links.push(dest_url.into_string());
                self.push_style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::UNDERLINED),
                );
            }
            Tag::Image { dest_url, .. } => {
                self.links.push(dest_url.into_string());
                self.text("[image: ");
            }
            _ => {}
        }
    }
    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.space();
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Paragraph => self.space(),
            TagEnd::Item => {
                if !self.line().spans.is_empty() {
                    self.newline();
                }
            }
            TagEnd::List(_) => {
                self.lists.pop();
                if self.lists.is_empty() {
                    self.space();
                }
            }
            TagEnd::CodeBlock => {
                self.code = false;
                if !self.line().spans.is_empty() {
                    self.newline();
                }
                self.styled("└", Style::default().add_modifier(Modifier::DIM));
                self.space();
            }
            TagEnd::BlockQuote(_) => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.space();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some(url) = self.links.pop() {
                    self.styled(
                        &format!(" ({url})"),
                        Style::default().add_modifier(Modifier::DIM),
                    );
                }
            }
            TagEnd::Image => {
                if let Some(url) = self.links.pop() {
                    self.styled(
                        &format!("] ({url})"),
                        Style::default().add_modifier(Modifier::DIM),
                    );
                }
            }
            _ => {}
        }
    }
}
