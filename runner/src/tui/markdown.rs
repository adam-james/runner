//! Renders a reply's Markdown as styled lines for the conversation pane.
//!
//! Links show their URL in full after their text, so it can be selected
//! and copied. A line break in the source is kept as one, since replies
//! are written to be read as typed. Tables too wide for the pane become
//! one record per row, "Header: value" a line.

use pulldown_cmark::{Alignment, Event, LinkType, Options, Parser, Tag, TagEnd};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};

/// A reply laid out as lines.
pub struct Rendered {
    pub lines: Vec<Line<'static>>,
    /// Its code blocks that aren't empty, in order.
    pub code: Vec<Code>,
}

pub struct Code {
    /// The index in `lines` of its first line, and how far that's indented.
    pub line: usize,
    pub indent: usize,
    /// The code as written, without the line break that ends it: pasted into
    /// a shell, a command then waits for Enter.
    pub text: String,
}

/// `text`, laid out for a pane `width` columns wide.
pub fn render(text: &str, width: usize) -> Rendered {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut out = Renderer {
        width,
        ..Default::default()
    };
    for event in Parser::new_ext(text, options) {
        out.event(event);
    }
    out.flush(false);
    Rendered {
        lines: out.lines,
        code: out.blocks,
    }
}

/// What a line inside a quote or a list item starts with.
enum Container {
    Quote,
    /// A list item, or a code block, indented this many columns.
    Indent(usize),
}

struct Link {
    url: String,
    text: String,
    autolink: bool,
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    head: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    row: Vec<Vec<Span<'static>>>,
}

#[derive(Default)]
struct Renderer {
    width: usize,
    lines: Vec<Line<'static>>,
    /// The line being built, or in a table, the cell.
    current: Vec<Span<'static>>,
    styles: Vec<Style>,
    containers: Vec<Container>,
    /// A list item's marker, waiting to start its first line, and the item's
    /// index in `containers`.
    bullet: Option<(usize, String)>,
    /// Each open list's next number, or `None` if it's unordered.
    lists: Vec<Option<u64>>,
    links: Vec<Link>,
    table: Option<Table>,
    code: bool,
    blocks: Vec<Code>,
    /// A block ended, so the next one starts after a blank line.
    blank: bool,
}

impl Renderer {
    fn event(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) if self.code => {
                if let Some(block) = self.blocks.last_mut() {
                    block.text.push_str(&text);
                }
                for (index, line) in text.split('\n').enumerate() {
                    if index > 0 {
                        self.flush(true);
                    }
                    if !line.is_empty() {
                        self.push(line.to_string(), Style::new());
                    }
                }
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                self.push(text.to_string(), Style::new())
            }
            Event::Code(text) => self.push(text.to_string(), Style::new().yellow()),
            Event::SoftBreak | Event::HardBreak => self.flush(true),
            Event::Rule => {
                self.start_block();
                let rule = "─".repeat(self.width.saturating_sub(self.prefix_width()).min(40));
                self.push(rule, Style::new().dark_gray());
                self.end_block();
            }
            Event::TaskListMarker(done) => {
                self.push(if done { "[x] " } else { "[ ] " }.into(), Style::new())
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.start_block(),
            Tag::Heading { level, .. } => {
                self.start_block();
                let style = Style::new().bold();
                self.styles.push(match level {
                    pulldown_cmark::HeadingLevel::H1 => style.underlined(),
                    _ => style,
                });
            }
            Tag::BlockQuote(_) => {
                self.start_block();
                self.containers.push(Container::Quote);
            }
            Tag::CodeBlock(_) => {
                self.start_block();
                self.code = true;
                self.containers.push(Container::Indent(2));
                self.blocks.push(Code {
                    line: self.lines.len(),
                    indent: self.prefix_width(),
                    text: String::new(),
                });
                self.styles.push(Style::new().yellow());
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.start_block();
                } else {
                    self.flush(false);
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush(false);
                let depth = self.lists.len();
                let bullet = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ if depth.is_multiple_of(2) => "◦ ".to_string(),
                    _ => "• ".to_string(),
                };
                self.containers
                    .push(Container::Indent(bullet.chars().count()));
                self.bullet = Some((self.containers.len() - 1, bullet));
            }
            Tag::Emphasis => self.styles.push(Style::new().italic()),
            Tag::Strong => self.styles.push(Style::new().bold()),
            Tag::Strikethrough => self.styles.push(Style::new().crossed_out()),
            Tag::Link {
                link_type,
                dest_url,
                ..
            }
            | Tag::Image {
                link_type,
                dest_url,
                ..
            } => {
                let autolink = matches!(link_type, LinkType::Autolink | LinkType::Email);
                self.styles.push(if autolink {
                    Style::new().cyan()
                } else {
                    Style::new().underlined()
                });
                self.links.push(Link {
                    url: dest_url.to_string(),
                    text: String::new(),
                    autolink,
                });
            }
            Tag::Table(alignments) => {
                self.start_block();
                self.table = Some(Table {
                    alignments,
                    ..Default::default()
                });
            }
            Tag::TableHead | Tag::TableRow | Tag::TableCell => {}
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.end_block(),
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.end_block();
            }
            TagEnd::BlockQuote(_) => {
                self.flush(false);
                self.containers.pop();
                self.blank = true;
            }
            TagEnd::CodeBlock => {
                self.flush(false);
                self.code = false;
                if let Some(mut block) = self.blocks.pop() {
                    let text = block.text.replace("\r\n", "\n");
                    block.text = text.trim_end_matches('\n').to_string();
                    if !block.text.trim().is_empty() {
                        self.blocks.push(block);
                    }
                }
                self.containers.pop();
                self.styles.pop();
                self.blank = true;
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.blank = self.lists.is_empty();
            }
            TagEnd::Item => {
                self.flush(false);
                self.containers.pop();
                self.bullet = None;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link | TagEnd::Image => {
                self.styles.pop();
                if let Some(link) = self.links.pop() {
                    let url = link.url.strip_prefix("mailto:").unwrap_or(&link.url);
                    if !link.autolink && link.text.trim() != url && !url.is_empty() {
                        self.push(" ".into(), Style::new());
                        self.push(link.url.clone(), Style::new().cyan());
                    }
                }
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.current);
                if let Some(table) = &mut self.table {
                    table.row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.head = std::mem::take(&mut table.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.table(table);
                }
                self.blank = true;
            }
            _ => {}
        }
    }

    /// Adds `text` to the current line in `style`, over the open styles.
    fn push(&mut self, text: String, style: Style) {
        if let Some(link) = self.links.last_mut() {
            link.text.push_str(&text);
        }
        let style = self
            .styles
            .iter()
            .fold(Style::new(), |all, s| all.patch(*s))
            .patch(style);
        self.current.push(Span::styled(text, style));
    }

    /// A waiting list marker keeps waiting, for the block's first line.
    fn start_block(&mut self) {
        if !self.current.is_empty() {
            self.flush(false);
        }
        if self.blank && !self.lines.is_empty() {
            let prefix = self.prefix(false);
            self.push_line(prefix);
        }
        self.blank = false;
    }

    fn end_block(&mut self) {
        self.flush(false);
        self.blank = true;
    }

    /// Ends the current line, if it has anything on it or `always`.
    fn flush(&mut self, always: bool) {
        if self.current.is_empty() && self.bullet.is_none() && !always {
            return;
        }
        let mut spans = self.prefix(true);
        spans.append(&mut self.current);
        self.push_line(spans);
    }

    /// A line of only spaces is added empty: ratatui wraps one onto two rows.
    fn push_line(&mut self, spans: Vec<Span<'static>>) {
        let blank = spans.iter().all(|span| span.content.trim().is_empty());
        self.lines.push(if blank {
            Line::default()
        } else {
            Line::from(spans)
        });
    }

    /// What lines in the open containers start with; `bullet` takes the
    /// waiting list marker, if any.
    fn prefix(&mut self, bullet: bool) -> Vec<Span<'static>> {
        let bullet = if bullet { self.bullet.take() } else { None };
        let mut spans = Vec::new();
        for (index, container) in self.containers.iter().enumerate() {
            spans.push(match (container, &bullet) {
                (Container::Quote, _) => Span::from("│ ").dark_gray(),
                (Container::Indent(_), Some((item, marker))) if index == *item => {
                    Span::from(marker.clone()).dark_gray()
                }
                (Container::Indent(width), _) => Span::from(" ".repeat(*width)),
            });
        }
        spans
    }

    fn prefix_width(&self) -> usize {
        self.containers
            .iter()
            .map(|c| match c {
                Container::Quote => 2,
                Container::Indent(width) => *width,
            })
            .sum()
    }

    /// A grid if it fits the pane, or else a record per row.
    fn table(&mut self, table: Table) {
        let columns = table
            .rows
            .iter()
            .chain([&table.head])
            .map(Vec::len)
            .max()
            .unwrap_or(0);
        let cell_width = |cell: &Vec<Span>| cell.iter().map(Span::width).sum::<usize>();
        let widths: Vec<usize> = (0..columns)
            .map(|column| {
                table
                    .rows
                    .iter()
                    .chain([&table.head])
                    .filter_map(|row| row.get(column))
                    .map(cell_width)
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let total = widths.iter().sum::<usize>() + 3 * columns.saturating_sub(1);
        if total + self.prefix_width() <= self.width {
            let row_line = |this: &mut Self, row: &[Vec<Span<'static>>], bold: bool| {
                for (column, width) in widths.iter().enumerate() {
                    if column > 0 {
                        this.current.push(Span::from(" │ ").dark_gray());
                    }
                    let cell = row.get(column).cloned().unwrap_or_default();
                    let pad = " ".repeat(width - cell_width(&cell));
                    let right = table.alignments.get(column) == Some(&Alignment::Right);
                    if right {
                        this.current.push(Span::from(pad.clone()));
                    }
                    this.current.extend(
                        cell.into_iter()
                            .map(|span| if bold { span.bold() } else { span }),
                    );
                    if !right && column + 1 < columns {
                        this.current.push(Span::from(pad));
                    }
                }
                this.flush(true);
            };
            row_line(self, &table.head, true);
            let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
            self.current.push(Span::from(rule.join("─┼─")).dark_gray());
            self.flush(true);
            for row in &table.rows {
                row_line(self, row, false);
            }
        } else {
            for (index, row) in table.rows.iter().enumerate() {
                if index > 0 {
                    self.flush(true);
                }
                for (column, cell) in row.iter().enumerate() {
                    if cell.is_empty() {
                        continue;
                    }
                    match table.head.get(column) {
                        Some(head) if !head.is_empty() => {
                            self.current.extend(head.iter().cloned().map(Span::bold));
                            self.current.push(Span::from(": ").bold());
                        }
                        _ => {}
                    }
                    self.current.extend(cell.iter().cloned());
                    self.flush(true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str, width: usize) -> Vec<Line<'static>> {
        render(text, width).lines
    }

    fn plain(text: &str, width: usize) -> Vec<String> {
        lines(text, width)
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn styles_inline_markup_and_keeps_line_breaks() {
        assert_eq!(
            plain("# Jobs\n\n**Acme** is *hiring*\n`rust` now", 80),
            ["Jobs", "", "Acme is hiring", "rust now"]
        );
        let line = &lines("**Acme** `x`", 80)[0];
        assert_eq!(line.spans[0].style, Style::new().bold());
        assert_eq!(line.spans[2].style, Style::new().yellow());
    }

    #[test]
    fn links_show_their_url_after_their_text() {
        assert_eq!(
            plain("[Rust Engineer](https://jobs.example/1) at Acme", 80),
            ["Rust Engineer https://jobs.example/1 at Acme"]
        );
        assert_eq!(
            plain(
                "<https://jobs.example/1> and [https://a.example](https://a.example)",
                80
            ),
            ["https://jobs.example/1 and https://a.example"]
        );
    }

    #[test]
    fn lists_nest_and_number() {
        assert_eq!(
            plain(
                "Found:\n\n- one\n  - inner\n- two\n\n1. first\n2. second\n\nDone.",
                80
            ),
            [
                "Found:",
                "",
                "• one",
                "  ◦ inner",
                "• two",
                "",
                "1. first",
                "2. second",
                "",
                "Done."
            ]
        );
        assert_eq!(
            plain("- [Job](https://x.example)\n  Remote", 80),
            ["• Job https://x.example", "  Remote"]
        );
    }

    #[test]
    fn spaced_out_items_keep_their_markers_on_their_text() {
        let text = "1. **Acme** Engineer\n   https://a.example\n\n\
                    2. Globex\n\n   Hybrid\n\n3. Last";
        let expected = [
            "1. Acme Engineer",
            "   https://a.example",
            "",
            "2. Globex",
            "",
            "   Hybrid",
            "",
            "3. Last",
        ];
        assert_eq!(plain(text, 80), expected);
        // As drawn, too: a line of only spaces would take two rows.
        let drawn = ratatui::widgets::Paragraph::new(lines(text, 80))
            .wrap(ratatui::widgets::Wrap { trim: false });
        let area = ratatui::layout::Rect::new(0, 0, 80, expected.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(drawn, area, &mut buffer);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        let rows: Vec<&str> = rows.iter().map(|row| row.trim_end()).collect();
        assert_eq!(rows, expected);

        assert_eq!(plain("- > said\n  > this", 80), ["• │ said", "  │ this"]);
        assert_eq!(
            plain("1. ```\n   a\n   b\n   ```", 80),
            ["1.   a", "     b"]
        );
    }

    #[test]
    fn quotes_and_code_blocks_are_marked() {
        assert_eq!(plain("> said\n> this", 80), ["│ said", "│ this"]);
        assert_eq!(
            plain("```\nfn main() {}\n\nlet x;\n```\nafter", 80),
            ["  fn main() {}", "", "  let x;", "", "after"]
        );
    }

    #[test]
    fn code_blocks_keep_their_text_as_written() {
        let text = "Run `this`:\n\n1. Install:\n   ```bash\n   add x \\\n     --sha 1\n   ```\n\n\
                    ```\n```\n\n```\nreload\n```\n";
        let rendered = render(text, 10);
        let code: Vec<_> = rendered
            .code
            .iter()
            .map(|code| (code.indent, code.text.as_str()))
            .collect();
        assert_eq!(code, [(5, "add x \\\n  --sha 1"), (2, "reload")]);
        for (code, first) in rendered.code.iter().zip(["     add x \\", "  reload"]) {
            assert_eq!(rendered.lines[code.line].to_string(), first);
        }
    }

    #[test]
    fn tables_are_grids_when_they_fit_and_records_when_not() {
        let table = "| Company | Role |\n|---|---|\n| Acme | Rust Engineer |\n| B | Go |";
        assert_eq!(
            plain(table, 80),
            [
                "Company │ Role",
                "────────┼──────────────",
                "Acme    │ Rust Engineer",
                "B       │ Go"
            ]
        );
        assert_eq!(
            plain(table, 15),
            [
                "Company: Acme",
                "Role: Rust Engineer",
                "",
                "Company: B",
                "Role: Go"
            ]
        );
    }
}
