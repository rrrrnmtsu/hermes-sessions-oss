use hermes_sessions::app::{App, Focus, PreviewState};
use hermes_sessions::layout::compute_body_geometry;
use hermes_sessions::model::{PreviewMessage, SessionRow};
use ratatui::{Terminal, backend::TestBackend, style::Modifier};

fn fixture(content: &str) -> App {
    let mut app = App::new();
    app.set_viewport(151, 36);
    let row = SessionRow {
        connection_id: "fixture".into(),
        profile: "default".into(),
        id: "markdown".into(),
        title: "DEMO".into(),
        cwd: "/demo".into(),
        ..Default::default()
    };
    app.preview = Some(PreviewState {
        owner: row.owner_key(),
        messages: vec![PreviewMessage {
            role: "assistant".into(),
            content: content.into(),
            timestamp: 0.0,
        }],
        truncated: false,
        cache: Default::default(),
    });
    app.sessions = vec![row];
    app.focus = Focus::Preview;
    app
}

#[test]
fn preview_renders_markdown_as_styled_text_instead_of_literal_delimiters() {
    let app = fixture(
        "## 概要\n\n**重要な要点**を確認。\n\n- 項目A\n- 項目B\n\n```rust\nlet ok = true;\n```",
    );
    let mut terminal = Terminal::new(TestBackend::new(151, 36)).unwrap();
    terminal
        .draw(|f| hermes_sessions::ui::draw(f, &app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let g = compute_body_geometry(151, &app.layout);
    let x0 = g.sources_width + g.sessions_width + 1;
    let text = (3..34)
        .map(|y| {
            let mut line = String::new();
            let mut x = x0;
            while x < 150 {
                let symbol = buffer[(x, y)].symbol();
                line.push_str(symbol);
                x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n");
    for expected in ["概要", "重要な要点", "項目A", "項目B", "let ok = true;"] {
        assert!(text.contains(expected), "{text}");
    }
    for raw in ["## 概要", "**重要な要点**", "```rust"] {
        assert!(
            !text.contains(raw),
            "Markdown delimiter remained: {raw}\n{text}"
        );
    }
    let heading = (3..34)
        .flat_map(|y| (x0..150).map(move |x| (x, y)))
        .find(|&p| buffer[p].symbol() == "概")
        .unwrap();
    assert!(buffer[heading].modifier.contains(Modifier::BOLD));
    let footer = (0..151)
        .map(|x| buffer[(x, 35)].symbol())
        .collect::<String>();
    assert!(
        footer.contains("m raw"),
        "Markdown toggle must be discoverable: {footer}"
    );
}

fn plain(app: &App) -> String {
    app.preview_text()
        .lines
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
fn raw_toggle_preserves_original_markdown_and_resets_scroll() {
    use crossterm::event::KeyCode;
    let mut app = fixture("## Heading\n\n**Original bold**");
    assert!(!plain(&app).contains("**Original bold**"));
    app.preview_scroll = 99;
    app.handle_key(KeyCode::Char('m'));
    assert!(plain(&app).contains("## Heading"));
    assert!(plain(&app).contains("**Original bold**"));
    assert_eq!(app.preview_scroll, 0);
    app.handle_key(KeyCode::Char('m'));
    assert!(!plain(&app).contains("**Original bold**"));
}

#[test]
fn resizing_a_scrolled_markdown_preview_clamps_to_the_new_last_page() {
    use crossterm::event::KeyCode;
    use ratatui::widgets::{Paragraph, Wrap};
    let body = (0..80)
        .map(|i| format!("**line-{i:03}** {}", "長".repeat(70)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut app = fixture(&body);
    app.handle_key(KeyCode::End);
    let before = app.preview_scroll;
    app.set_viewport(300, 80);
    let width = compute_body_geometry(300, &app.layout).preview_width - 2;
    let expected_max = Paragraph::new(app.preview_text())
        .wrap(Wrap { trim: false })
        .line_count(width)
        .saturating_sub(75);
    assert!(before as usize > expected_max);
    assert!(
        app.preview_scroll as usize <= expected_max,
        "Scroll {} overshot new page limit {expected_max}",
        app.preview_scroll
    );
}

#[test]
fn markdown_entity_decoding_cannot_reintroduce_terminal_controls() {
    let app = fixture(
        "**safe&#27;]52;c;ZXZpbA==&#7; end**\n\n[link](https://example.test/&#27;bad)\n\n\u{1b}[2Jtext",
    );
    for line in app.preview_text().lines {
        for span in line.spans {
            assert!(
                !span.content.chars().any(char::is_control),
                "Unsafe decoded cell: {:?}",
                span.content
            );
        }
    }
    assert!(plain(&app).contains("safe"));
    assert!(plain(&app).contains("text"));
}

#[test]
fn fenced_code_preserves_literal_markdown_and_indentation() {
    let app = fixture("```python\n    print(\"**literal**\")\n# not a heading\n```");
    let text = plain(&app);
    assert!(text.contains("    print(\"**literal**\")"), "{text}");
    assert!(text.contains("# not a heading"));
    assert!(!text.contains("```"));
}

#[test]
fn styled_preview_never_reuses_same_id_from_another_profile() {
    let mut app = fixture("**OWNER_A_BODY**");
    app.sessions[0].profile = "another-profile".into();
    assert!(app.preview_text().lines.is_empty());
}

#[test]
fn lists_quotes_and_visible_link_destinations_preserve_content() {
    let app =
        fixture("- [x] Done\n- Parent\n  - Child\n\n> Quoted\n\n[Docs](https://example.test/docs)");
    let text = plain(&app);
    for expected in [
        "[x] Done",
        "Parent",
        "Child",
        "Quoted",
        "Docs",
        "https://example.test/docs",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(text.contains('•'));
    assert!(text.contains('│'));
}

#[test]
fn end_uses_formatted_rows_not_the_markdown_source_length() {
    use crossterm::event::KeyCode;
    use ratatui::widgets::{Paragraph, Wrap};
    let body = (0..60)
        .map(|i| format!("## Section {i}\n\n**text-{i}**\n"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\nTAIL_MD_VISIBLE";
    let mut app = fixture(&body);
    app.handle_key(KeyCode::End);
    let width = compute_body_geometry(151, &app.layout).preview_width - 2;
    let last = Paragraph::new(app.preview_text())
        .wrap(Wrap { trim: false })
        .line_count(width)
        .saturating_sub(31);
    assert_eq!(app.preview_scroll as usize, last);
}

#[test]
fn loose_list_paragraphs_do_not_merge_words() {
    let text = plain(&fixture("- first paragraph\n\n  second paragraph\n"));
    assert!(!text.contains("first paragraphsecond paragraph"), "{text}");
    assert!(text.contains("first paragraph\n"), "{text}");
    assert!(text.contains("second paragraph"));
}

#[test]
fn decoded_combining_characters_remain_in_rendered_graphemes() {
    let app = fixture("e&#x301;\nか&#x3099;");
    let mut terminal = Terminal::new(TestBackend::new(151, 36)).unwrap();
    terminal
        .draw(|f| hermes_sessions::ui::draw(f, &app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    for grapheme in ["e\u{301}", "か\u{3099}"] {
        assert!(
            (3..34).any(|y| (77..150).any(|x| buffer[(x, y)].symbol() == grapheme)),
            "Dropped combining grapheme {grapheme:?}"
        );
    }
}

#[test]
fn wrapped_quote_continuations_retain_a_distinct_visual_style() {
    use ratatui::{
        style::Color,
        text::Text,
        widgets::{Paragraph, Wrap},
    };
    let mut terminal = Terminal::new(TestBackend::new(12, 10)).unwrap();
    terminal
        .draw(|f| {
            f.render_widget(
                Paragraph::new(Text::from(hermes_sessions::markdown::render(
                    "> one two three four five six",
                )))
                .wrap(Wrap { trim: false }),
                f.area(),
            )
        })
        .unwrap();
    let continuation = &terminal.backend().buffer()[(0, 1)];
    assert_eq!(continuation.symbol(), "t");
    assert!(continuation.modifier.contains(Modifier::ITALIC));
    assert_eq!(continuation.fg, Color::LightBlue);
}
