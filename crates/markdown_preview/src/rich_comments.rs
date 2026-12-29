use std::ops::Range;
use std::sync::Arc;

use editor::display_map::{
    BlockContext, BlockPlacement, BlockProperties, BlockStyle, CustomBlockId,
};
use editor::{Addon, Editor, EditorEvent};
use gpui::{
    AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement as _,
    MouseButton, ParentElement as _, Styled as _, Subscription, WeakEntity, Window, div,
};
use language::Point;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownOptions, MarkdownStyle};
use workspace::Workspace;

use crate::ToggleRichComments;

/// Files longer than this are left alone, since the comments are re-scanned on every edit.
const MAX_RICH_COMMENT_LINES: usize = 20_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentGroup {
    pub start_row: u32,
    pub end_row: u32,
    pub markdown: String,
}

pub struct CommentSyntax {
    /// Line comment prefixes without surrounding whitespace, such as `//` or `#`.
    pub line_prefixes: Vec<String>,
    /// Block comment start, end and continuation prefix, such as `/*`, `*/` and `*`.
    pub block: Option<(String, String, String)>,
}

/// Finds comments that occupy whole lines and converts their text to Markdown.
/// Comments that trail code are left out so the code stays visible.
pub fn find_comment_groups(lines: &[&str], syntax: &CommentSyntax) -> Vec<CommentGroup> {
    let mut groups = Vec::new();
    let mut row = 0;
    while row < lines.len() {
        let trimmed = lines[row].trim_start();

        if let Some((start, end, prefix)) = &syntax.block
            && trimmed.starts_with(start.as_str())
            && let Some((end_row, markdown)) =
                block_comment_markdown(lines, row, start, end, prefix)
        {
            if !markdown.trim().is_empty() {
                groups.push(CommentGroup {
                    start_row: row as u32,
                    end_row: end_row as u32,
                    markdown,
                });
            }
            row = end_row + 1;
            continue;
        }

        if line_comment_text(trimmed, &syntax.line_prefixes).is_some() {
            let start_row = row;
            let mut texts = Vec::new();
            while row < lines.len() {
                let Some(text) = line_comment_text(lines[row].trim_start(), &syntax.line_prefixes)
                else {
                    break;
                };
                texts.push(text);
                row += 1;
            }
            let markdown = texts.join("\n");
            if !markdown.trim().is_empty() {
                groups.push(CommentGroup {
                    start_row: start_row as u32,
                    end_row: (row - 1) as u32,
                    markdown,
                });
            }
            continue;
        }

        row += 1;
    }
    groups
}

fn line_comment_text(trimmed_line: &str, prefixes: &[String]) -> Option<String> {
    let prefix = prefixes
        .iter()
        .filter(|prefix| trimmed_line.starts_with(prefix.as_str()))
        .max_by_key(|prefix| prefix.len())?;
    let mut rest = &trimmed_line[prefix.len()..];
    // Doc comments such as `///` and `//!` keep their marker after the prefix.
    if let Some(stripped) = rest.strip_prefix(['/', '!']) {
        rest = stripped;
    }
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    Some(strip_decoration(rest))
}

/// Banner lines such as `//////` or `// ======` are decoration, not Markdown.
fn strip_decoration(text: &str) -> String {
    let trimmed = text.trim();
    let is_banner = trimmed.chars().count() >= 3
        && trimmed
            .chars()
            .all(|character| "/-=*#_~+".contains(character));
    if is_banner {
        String::new()
    } else {
        text.trim_end().to_string()
    }
}

fn block_comment_markdown(
    lines: &[&str],
    start_row: usize,
    start: &str,
    end: &str,
    prefix: &str,
) -> Option<(usize, String)> {
    let first_trimmed = lines[start_row].trim_start();
    let after_start = &first_trimmed[start.len()..];

    let mut texts = Vec::new();
    let mut end_row = None;
    for (row, line) in lines.iter().enumerate().skip(start_row) {
        let content = if row == start_row {
            after_start
        } else {
            line.trim_start()
        };
        if let Some(position) = content.find(end) {
            if !content[position + end.len()..].trim().is_empty() {
                return None;
            }
            texts.push(block_line_text(
                &content[..position],
                prefix,
                row == start_row,
            ));
            end_row = Some(row);
            break;
        }
        texts.push(block_line_text(content, prefix, row == start_row));
    }
    let end_row = end_row?;
    let markdown = texts.join("\n").trim_matches('\n').to_string();
    Some((end_row, markdown))
}

fn block_line_text(content: &str, prefix: &str, is_first_line: bool) -> String {
    let mut text = content;
    if is_first_line {
        // `/**` and `/*!` doc comments.
        if let Some(stripped) = text.strip_prefix(['*', '!']) {
            text = stripped;
        }
    } else if !prefix.is_empty()
        && let Some(stripped) = text.strip_prefix(prefix)
    {
        text = stripped;
    }
    let text = text.strip_prefix(' ').unwrap_or(text);
    strip_decoration(text)
}

pub struct RichCommentsAddon {
    controller: Entity<RichComments>,
}

impl Addon for RichCommentsAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct RenderedGroup {
    group: CommentGroup,
    block_id: CustomBlockId,
}

/// Renders whole-line comments of an editor as Markdown blocks. The comment under the
/// cursor is shown as plain text so it can be edited in place.
struct RichComments {
    editor: WeakEntity<Editor>,
    rendered: Vec<RenderedGroup>,
    _subscription: Subscription,
}

impl RichComments {
    fn new(editor: &Entity<Editor>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(editor, |this, _, event: &EditorEvent, cx| match event {
            EditorEvent::BufferEdited
            | EditorEvent::SelectionsChanged { .. }
            | EditorEvent::Reparsed(_) => this.refresh(cx),
            _ => {}
        });
        let mut this = Self {
            editor: editor.downgrade(),
            rendered: Vec::new(),
            _subscription: subscription,
        };
        this.refresh(cx);
        this
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        let ids = self
            .rendered
            .drain(..)
            .map(|rendered| rendered.block_id)
            .collect();
        self.editor
            .update(cx, |editor, cx| editor.remove_blocks(ids, None, cx))
            .ok();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let mut previous = std::mem::take(&mut self.rendered);
        let mut rendered = Vec::new();

        editor.update(cx, |editor, cx| {
            let wanted = Self::wanted_groups(editor, cx);

            let mut to_insert = Vec::new();
            for group in wanted {
                match previous.iter().position(|existing| existing.group == group) {
                    Some(position) => rendered.push(previous.swap_remove(position)),
                    None => to_insert.push(group),
                }
            }
            if !previous.is_empty() {
                let ids = previous
                    .drain(..)
                    .map(|existing| existing.block_id)
                    .collect();
                editor.remove_blocks(ids, None, cx);
            }
            if to_insert.is_empty() {
                return;
            }

            let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                return;
            };
            let language_registry = buffer.read(cx).language_registry();
            let buffer_snapshot = buffer.read(cx).snapshot();
            let multi_buffer_snapshot = editor.buffer().read(cx).snapshot(cx);
            let editor_handle = cx.entity().downgrade();

            let properties = to_insert
                .iter()
                .map(|group| {
                    let markdown = cx.new(|cx| {
                        Markdown::new_with_options(
                            group.markdown.clone().into(),
                            language_registry.clone(),
                            None,
                            MarkdownOptions {
                                parse_html: true,
                                render_math: true,
                                ..Default::default()
                            },
                            cx,
                        )
                    });
                    let start = multi_buffer_snapshot.anchor_before(Point::new(group.start_row, 0));
                    let end = multi_buffer_snapshot.anchor_after(Point::new(
                        group.end_row,
                        buffer_snapshot.line_len(group.end_row),
                    ));
                    let height = group.end_row - group.start_row + 1;
                    BlockProperties {
                        placement: BlockPlacement::Replace(start..=end),
                        height: Some(height),
                        style: BlockStyle::Flex,
                        render: render_group(
                            markdown,
                            editor_handle.clone(),
                            Point::new(group.start_row, 0),
                        ),
                        priority: 0,
                    }
                })
                .collect::<Vec<_>>();

            let ids = editor.insert_blocks(properties, None, cx);
            for (group, block_id) in to_insert.into_iter().zip(ids) {
                rendered.push(RenderedGroup { group, block_id });
            }
        });
        self.rendered = rendered;
    }

    /// Comments to render, leaving out those the cursor or a selection touches.
    fn wanted_groups(editor: &mut Editor, cx: &mut Context<Editor>) -> Vec<CommentGroup> {
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return Vec::new();
        };
        let snapshot = buffer.read(cx).snapshot();
        if snapshot.max_point().row as usize > MAX_RICH_COMMENT_LINES {
            return Vec::new();
        }
        let Some(scope) = snapshot.language_scope_at(0usize) else {
            return Vec::new();
        };
        let syntax = CommentSyntax {
            line_prefixes: scope
                .line_comment_prefixes()
                .iter()
                .map(|prefix| prefix.trim().to_string())
                .filter(|prefix| !prefix.is_empty())
                .collect(),
            block: scope.block_comment().map(|block| {
                (
                    block.start.trim().to_string(),
                    block.end.trim().to_string(),
                    block.prefix.trim().to_string(),
                )
            }),
        };

        let text = snapshot.text();
        let lines = text.lines().collect::<Vec<_>>();
        let groups = find_comment_groups(&lines, &syntax);

        let display_snapshot = editor.display_snapshot(cx);
        let selected_rows = editor
            .selections
            .all::<Point>(&display_snapshot)
            .into_iter()
            .map(|selection| Range {
                start: selection.start.row,
                end: selection.end.row,
            })
            .collect::<Vec<_>>();

        groups
            .into_iter()
            .filter(|group| {
                !selected_rows
                    .iter()
                    .any(|rows| rows.start <= group.end_row && rows.end >= group.start_row)
            })
            .collect()
    }
}

fn render_group(
    markdown: Entity<Markdown>,
    editor: WeakEntity<Editor>,
    reveal_point: Point,
) -> Arc<dyn Send + Sync + Fn(&mut BlockContext) -> gpui::AnyElement> {
    Arc::new(move |block_context| {
        let style = MarkdownStyle::themed(
            MarkdownFont::Editor,
            block_context.window,
            block_context.app,
        );
        let editor = editor.clone();
        div()
            .id(("rich-comment", reveal_point.row as usize))
            .pl(block_context.anchor_x)
            .max_w(block_context.max_width)
            .h(block_context.line_height * block_context.height as f32)
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                editor
                    .update(cx, |editor, cx| {
                        window.focus(&editor.focus_handle(cx), cx);
                        editor.go_to_singleton_buffer_point_silently(reveal_point, window, cx);
                    })
                    .ok();
            })
            .child(MarkdownElement::new(markdown.clone(), style))
            .into_any_element()
    })
}

pub fn register(workspace: &mut Workspace) {
    workspace.register_action(toggle);
}

fn toggle(
    workspace: &mut Workspace,
    _: &ToggleRichComments,
    _window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace.active_item_as::<Editor>(cx) else {
        return;
    };
    let controller = editor
        .read(cx)
        .addon::<RichCommentsAddon>()
        .map(|addon| addon.controller.clone());
    match controller {
        Some(controller) => {
            controller.update(cx, |controller, cx| controller.clear(cx));
            editor.update(cx, |editor, _| {
                editor.unregister_addon::<RichCommentsAddon>()
            });
        }
        None => {
            let controller = cx.new(|cx| RichComments::new(&editor, cx));
            editor.update(cx, |editor, _| {
                editor.register_addon(RichCommentsAddon { controller });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verilog_syntax() -> CommentSyntax {
        CommentSyntax {
            line_prefixes: vec!["//".to_string()],
            block: Some(("/*".to_string(), "*/".to_string(), "*".to_string())),
        }
    }

    #[test]
    fn groups_consecutive_line_comments() {
        let lines = [
            "module top;",
            "  // # Title",
            "  // some **bold** text",
            "  wire a;",
            "  wire b; // trailing",
            "endmodule",
        ];
        let groups = find_comment_groups(&lines, &verilog_syntax());
        assert_eq!(
            groups,
            vec![CommentGroup {
                start_row: 1,
                end_row: 2,
                markdown: "# Title\nsome **bold** text".to_string(),
            }]
        );
    }

    #[test]
    fn converts_block_comments() {
        let lines = [
            "/*",
            " * First line",
            " * - item",
            " */",
            "wire a;",
            "/* one liner */",
        ];
        let groups = find_comment_groups(&lines, &verilog_syntax());
        assert_eq!(
            groups,
            vec![
                CommentGroup {
                    start_row: 0,
                    end_row: 3,
                    markdown: "First line\n- item".to_string(),
                },
                CommentGroup {
                    start_row: 5,
                    end_row: 5,
                    markdown: "one liner".to_string(),
                },
            ]
        );
    }

    #[test]
    fn block_comment_followed_by_code_is_not_rendered() {
        let lines = ["/* note */ wire a;", "wire b;"];
        assert!(find_comment_groups(&lines, &verilog_syntax()).is_empty());
    }

    #[test]
    fn banners_and_doc_markers_are_cleaned() {
        let lines = ["//////////", "/// Documented", "// ==========", "wire a;"];
        let groups = find_comment_groups(&lines, &verilog_syntax());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].markdown, "\nDocumented\n");
        assert_eq!((groups[0].start_row, groups[0].end_row), (0, 2));
    }

    #[test]
    fn hash_comments_work_for_other_languages() {
        let syntax = CommentSyntax {
            line_prefixes: vec!["#".to_string()],
            block: None,
        };
        let lines = ["# Notes", "x = 1  # trailing", "# more"];
        let groups = find_comment_groups(&lines, &syntax);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].markdown, "Notes");
        assert_eq!(groups[1].markdown, "more");
    }
}
