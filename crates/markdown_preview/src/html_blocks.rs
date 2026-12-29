//! `html` code blocks in rich comments, which run in a browser once the user asks for it.

use std::path::{Path, PathBuf};

use editor::Editor;
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, Global, IntoElement, Render,
    SharedString, WeakEntity, Window,
};
use html_preview::HtmlPreviewView;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use ui::prelude::*;

#[derive(Debug, PartialEq)]
pub enum Segment {
    Markdown(String),
    /// The contents of an `html` code block.
    Html(String),
    /// A `.md` or `.html` file to show in place of the line.
    Include {
        title: String,
        destination: String,
    },
}

/// The fence that opens or closes a code block on this line, and what follows it.
fn fence(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    let marker = line.chars().next().filter(|first| "`~".contains(*first))?;
    let length = line.len() - line.trim_start_matches(marker).len();
    if length < 3 {
        return None;
    }
    Some((line.get(..length)?, line.get(length..)?.trim()))
}

/// A line holding only `![title](file)`, where the file is Markdown or HTML, shows that file.
fn include(line: &str) -> Option<(&str, &str)> {
    let rest = line.trim().strip_prefix("![")?;
    let (title, rest) = rest.split_once("](")?;
    let destination = rest.strip_suffix(')')?;
    if destination.contains(char::is_whitespace)
        || destination.contains("://")
        || destination.starts_with("data:")
    {
        return None;
    }
    let path = Path::new(destination.split('#').next()?);
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    ["md", "markdown", "html", "htm"]
        .contains(&extension.as_str())
        .then_some((title, destination))
}

fn push_markdown(segments: &mut Vec<Segment>, text: &mut Vec<&str>) {
    let markdown = text.join("\n");
    if !markdown.trim().is_empty() {
        segments.push(Segment::Markdown(markdown));
    }
    text.clear();
}

/// Splits a comment around its `html` code blocks and the lines that include a document. A block
/// that is never closed stays in the Markdown, so nothing can be run while it is still being
/// written.
pub fn split_html_blocks(markdown: &str) -> Vec<Segment> {
    let lines = markdown.lines().collect::<Vec<_>>();
    let mut segments = Vec::new();
    let mut text = Vec::new();
    let mut row = 0;
    while let Some(line) = lines.get(row) {
        let Some((opening, info)) = fence(line) else {
            if let Some((title, destination)) = include(line) {
                push_markdown(&mut segments, &mut text);
                segments.push(Segment::Include {
                    title: title.to_string(),
                    destination: destination.to_string(),
                });
            } else {
                text.push(*line);
            }
            row += 1;
            continue;
        };
        let closing = lines.iter().skip(row + 1).position(|line| {
            fence(line)
                .is_some_and(|(closing, rest)| rest.is_empty() && closing.starts_with(opening))
        });
        // Other code blocks are skipped whole, as they may quote an `html` one.
        let end = closing.map_or(lines.len(), |offset| row + 1 + offset + 1);
        let is_html = info
            .split_whitespace()
            .next()
            .is_some_and(|language| language.eq_ignore_ascii_case("html"));
        if is_html && closing.is_some() {
            push_markdown(&mut segments, &mut text);
            if let Some(contents) = lines.get(row + 1..end - 1) {
                segments.push(Segment::Html(contents.join("\n")));
            }
        } else if let Some(block) = lines.get(row..end) {
            text.extend_from_slice(block);
        }
        row = end;
    }
    push_markdown(&mut segments, &mut text);
    segments
}

/// Only one block runs at a time, so that comments cannot pile up browsers.
#[derive(Default)]
struct RunningBlock(Option<WeakEntity<HtmlBlock>>);

impl Global for RunningBlock {}

pub struct HtmlBlock {
    source: String,
    /// Where relative paths in the block start from.
    base_directory: Option<PathBuf>,
    editor: WeakEntity<Editor>,
    code: Entity<Markdown>,
    show_code: bool,
    view: Option<Entity<HtmlPreviewView>>,
    error: Option<SharedString>,
}

impl HtmlBlock {
    pub fn new(
        source: String,
        base_directory: Option<PathBuf>,
        editor: WeakEntity<Editor>,
        code: Entity<Markdown>,
    ) -> Self {
        Self {
            source,
            base_directory,
            editor,
            code,
            show_code: false,
            view: None,
            error: None,
        }
    }

    /// Takes new contents from the file the block comes from. A running page is stopped rather
    /// than reloaded, as the user only asked for the old code to run.
    pub fn set_source(&mut self, source: String, code: Entity<Markdown>, cx: &mut Context<Self>) {
        if self.source == source {
            return;
        }
        self.source = source;
        self.code = code;
        self.view = None;
        self.error = None;
        cx.notify();
    }

    fn is_running(&self, cx: &App) -> bool {
        self.view
            .as_ref()
            .is_some_and(|view| !view.read(cx).is_stopped())
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let this = cx.weak_entity();
        let running = std::mem::replace(&mut cx.default_global::<RunningBlock>().0, Some(this));
        if let Some(running) = running.and_then(|running| running.upgrade())
            && running.entity_id() != cx.entity_id()
        {
            running.update(cx, |block, cx| block.stop(cx));
        }

        let return_focus = editor.focus_handle(cx);
        let view = cx.new(|cx| {
            HtmlPreviewView::snippet(
                &self.source,
                self.base_directory.as_deref(),
                return_focus,
                window,
                cx,
            )
        });
        self.error = view.read(cx).error();
        self.view = Some(view);
        self.show_code = false;
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &self.view {
            view.update(cx, |view, cx| view.stop(cx));
        }
        cx.notify();
    }
}

impl Render for HtmlBlock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.is_running(cx);
        let header = h_flex()
            .gap_1()
            .child(
                Button::new("run", if running { "Stop" } else { "Run" }).on_click(cx.listener(
                    move |this, _, window, cx| {
                        if running {
                            this.stop(cx);
                        } else {
                            this.run(window, cx);
                        }
                    },
                )),
            )
            .child(
                Button::new("code", if self.show_code { "Preview" } else { "Code" }).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.show_code = !this.show_code;
                        cx.notify();
                    }),
                ),
            );

        v_flex()
            .w_full()
            .my_1()
            .border_1()
            .border_color(cx.theme().colors().border)
            .rounded_md()
            .overflow_hidden()
            .child(header.p_1())
            .map(|this| {
                if self.show_code {
                    let style = MarkdownStyle::themed(MarkdownFont::Editor, window, cx);
                    this.child(
                        div()
                            .px_2()
                            .child(MarkdownElement::new(self.code.clone(), style)),
                    )
                } else if let Some(error) = &self.error {
                    this.child(div().p_2().child(error.clone()))
                } else if let Some(view) = &self.view {
                    this.child(view.clone())
                } else {
                    this.child(
                        div()
                            .p_2()
                            .text_color(cx.theme().colors().text_muted)
                            .child("This HTML runs, with its scripts, only when you press Run."),
                    )
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_around_html_blocks() {
        assert_eq!(
            split_html_blocks("Title\n```html\n<b>x</b>\n```\nafter"),
            vec![
                Segment::Markdown("Title".into()),
                Segment::Html("<b>x</b>".into()),
                Segment::Markdown("after".into()),
            ]
        );
        assert_eq!(
            split_html_blocks("~~~~ HTML\n~~~\n~~~~"),
            vec![Segment::Html("~~~".into())]
        );
    }

    #[test]
    fn splits_around_included_documents() {
        assert_eq!(
            split_html_blocks("before\n![Counter](docs/counter.md#use)\n![](page.HTML)"),
            vec![
                Segment::Markdown("before".into()),
                Segment::Include {
                    title: "Counter".into(),
                    destination: "docs/counter.md#use".into(),
                },
                Segment::Include {
                    title: String::new(),
                    destination: "page.HTML".into(),
                },
            ]
        );
    }

    #[test]
    fn leaves_other_and_unfinished_blocks_alone() {
        for markdown in [
            "```html\n<script></script>",
            "````md\n```html\nx\n```\n````",
            "```rust\nlet a = 1;\n```",
            "plain",
            "![photo](photo.png)",
            "![remote](https://example.com/a.md)",
            "see ![inline](a.md)",
            "![a](a.md) ![b](b.md)",
            "```\n![quoted](a.md)\n```",
        ] {
            assert_eq!(
                split_html_blocks(markdown),
                vec![Segment::Markdown(markdown.into())]
            );
        }
    }
}
