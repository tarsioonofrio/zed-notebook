use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use editor::display_map::{
    BlockContext, BlockId, BlockPlacement, BlockProperties, BlockStyle, CustomBlockId,
};
use editor::{Addon, Editor, EditorEvent};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, Global, Hsla, InteractiveElement as _,
    IntoElement as _, ParentElement as _, SharedString, Styled as _, Subscription, Task,
    WeakEntity, Window, div, px,
};
use language::Point;
use language::language_settings::SoftWrap;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownOptions, MarkdownStyle};
use project::{Project, ProjectPath};
use settings::Settings as _;
use theme::ActiveTheme as _;
use util::ResultExt as _;
use util::markdown::split_local_url_fragment;
use util::paths::PathStyle;
use workspace::Workspace;

use crate::ToggleRichComments;
use crate::html_blocks::{HtmlBlock, Segment, split_html_blocks};
use crate::markdown_preview_settings::MarkdownPreviewSettings;
use crate::markdown_preview_view::{open_preview_url, resolve_preview_image};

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
    previous_soft_wrap: Option<SoftWrap>,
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
    /// Kept apart from the blocks that show them, so that a page keeps running while its
    /// comment is being edited elsewhere or has the cursor. The number tells equal ones apart.
    html_blocks: HashMap<(String, usize), Entity<HtmlBlock>>,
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
            html_blocks: HashMap::new(),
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
        self.html_blocks.clear();
        self.editor
            .update(cx, |editor, cx| editor.remove_blocks(ids, None, cx))
            .log_err();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let mut previous = std::mem::take(&mut self.rendered);
        let mut rendered = Vec::new();
        let mut html_blocks = std::mem::take(&mut self.html_blocks);

        editor.update(cx, |editor, cx| {
            // Unfolding from the gutter removes a block without telling us, so forget those
            // to have their comments rendered again.
            let display_snapshot = editor.display_snapshot(cx);
            previous.retain(|existing| {
                display_snapshot
                    .block_for_id(BlockId::Custom(existing.block_id))
                    .is_some()
            });
            let (groups, selected_rows) = Self::comment_groups(editor, cx);

            // How many times each `html` block appears before each group.
            let mut occurrences = HashMap::<String, usize>::new();
            let mut wanted = Vec::new();
            for group in groups {
                let previous_occurrences = occurrences.clone();
                for segment in split_html_blocks(&group.markdown) {
                    if let Segment::Html(source) = segment {
                        *occurrences.entry(source).or_default() += 1;
                    }
                }
                let is_selected = selected_rows
                    .iter()
                    .any(|rows| rows.start <= group.end_row && rows.end >= group.start_row);
                if !is_selected {
                    wanted.push((group, previous_occurrences));
                }
            }
            html_blocks.retain(|(source, number), _| {
                occurrences.get(source).is_some_and(|count| number < count)
            });

            let mut to_insert = Vec::new();
            for (group, occurrences) in wanted {
                match previous.iter().position(|existing| existing.group == group) {
                    Some(position) => rendered.push(previous.swap_remove(position)),
                    None => to_insert.push((group, occurrences)),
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
            let context = BlockRenderContext::new(editor, cx);

            let properties = to_insert
                .iter()
                .map(|(group, occurrences)| {
                    let mut occurrences = occurrences.clone();
                    let new_markdown = |text: String, cx: &mut Context<Editor>| {
                        cx.new(|cx| {
                            Markdown::new_with_options(
                                text.into(),
                                language_registry.clone(),
                                None,
                                MarkdownOptions {
                                    parse_html: true,
                                    render_math: true,
                                    render_mermaid_diagrams: true,
                                    ..Default::default()
                                },
                                cx,
                            )
                        })
                    };
                    let segments = split_html_blocks(&group.markdown)
                        .into_iter()
                        .map(|segment| match segment {
                            Segment::Markdown(text) => {
                                RenderedSegment::Markdown(new_markdown(text, cx))
                            }
                            Segment::Html(source) => {
                                let number = occurrences.entry(source.clone()).or_default();
                                let key = (source.clone(), *number);
                                *number += 1;
                                let block = html_blocks.entry(key).or_insert_with(|| {
                                    let code =
                                        new_markdown(format!("````html\n{source}\n````"), cx);
                                    cx.new(|_| {
                                        HtmlBlock::new(
                                            source,
                                            context.file_directory.clone(),
                                            context.editor.clone(),
                                            code,
                                        )
                                    })
                                });
                                RenderedSegment::Html(block.clone())
                            }
                        })
                        .collect::<Vec<_>>();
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
                            segments,
                            context.clone(),
                            Point::new(group.start_row, 0),
                        ),
                        priority: 0,
                    }
                })
                .collect::<Vec<_>>();

            let ids = editor.insert_blocks(properties, None, cx);
            for ((group, _), block_id) in to_insert.into_iter().zip(ids) {
                rendered.push(RenderedGroup { group, block_id });
            }
        });
        self.rendered = rendered;
        self.html_blocks = html_blocks;
    }

    /// The file's comments, and the rows of the cursors and selections, which keep the
    /// comments they touch from being rendered.
    fn comment_groups(
        editor: &mut Editor,
        cx: &mut Context<Editor>,
    ) -> (Vec<CommentGroup>, Vec<Range<u32>>) {
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return Default::default();
        };
        let snapshot = buffer.read(cx).snapshot();
        if snapshot.max_point().row as usize > MAX_RICH_COMMENT_LINES {
            return Default::default();
        }
        let Some(scope) = snapshot.language_scope_at(0usize) else {
            return Default::default();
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

        (groups, selected_rows)
    }
}

/// What rendered comments need to resolve the links and images written in them.
#[derive(Clone)]
struct BlockRenderContext {
    editor: WeakEntity<Editor>,
    project: Option<Entity<Project>>,
    project_path: Option<ProjectPath>,
    file_directory: Option<PathBuf>,
    worktree_directory: Option<PathBuf>,
}

impl BlockRenderContext {
    fn new(editor: &Editor, cx: &mut Context<Editor>) -> Self {
        let project = editor.project().cloned();
        let project_path = file_project_path(editor, cx);
        let mut file_directory = None;
        let mut worktree_directory = None;
        if let (Some(project), Some(project_path)) = (&project, &project_path) {
            let project = project.read(cx);
            file_directory = project
                .absolute_path(project_path, cx)
                .and_then(|path| path.parent().map(PathBuf::from));
            worktree_directory = project
                .worktree_for_id(project_path.worktree_id, cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf());
        }
        Self {
            editor: cx.entity().downgrade(),
            project,
            project_path,
            file_directory,
            worktree_directory,
        }
    }

    fn open_url(&self, url: SharedString, window: &mut Window, cx: &mut App) {
        let (path, fragment) = split_local_url_fragment(url.as_ref());
        if path.is_empty() {
            return;
        }
        let path = SharedString::from(path);
        let fragment = fragment.map(SharedString::from);
        let Some(workspace) = self
            .editor
            .upgrade()
            .and_then(|editor| editor.read(cx).workspace())
        else {
            return;
        };
        let trusted = match &self.project_path {
            Some(project_path) => workspace.update(cx, |workspace, cx| {
                workspace.request_link_source_trust(project_path.worktree_id, window, cx)
            }),
            None => Task::ready(true),
        };
        let file_directory = self.file_directory.clone();
        let workspace = workspace.downgrade();
        window
            .spawn(cx, async move |cx| {
                if trusted.await {
                    cx.update(|window, cx| {
                        open_preview_url(
                            path,
                            fragment,
                            file_directory,
                            None,
                            &workspace,
                            window,
                            cx,
                        );
                    })
                    .log_err();
                }
            })
            .detach();
    }
}

fn file_project_path(editor: &Editor, cx: &App) -> Option<ProjectPath> {
    let buffer = editor.buffer().read(cx).as_singleton()?;
    let file = buffer.read(cx).file()?;
    Some(ProjectPath::from_file(file.as_ref(), cx))
}

#[derive(Clone)]
enum RenderedSegment {
    Markdown(Entity<Markdown>),
    Html(Entity<HtmlBlock>),
}

fn render_group(
    segments: Vec<RenderedSegment>,
    context: BlockRenderContext,
    reveal_point: Point,
) -> Arc<dyn Send + Sync + Fn(&mut BlockContext) -> gpui::AnyElement> {
    Arc::new(move |block_context| {
        let style = MarkdownStyle::themed(
            MarkdownFont::Editor,
            block_context.window,
            block_context.app,
        );
        let markdown_element = |markdown: Entity<Markdown>| {
            MarkdownElement::new(markdown, style.clone())
                // Not called for clicks on links, which keeps the block rendered while following one.
                .on_source_click({
                    let editor = context.editor.clone();
                    move |_, _, window, cx| {
                        editor
                            .update(cx, |editor, cx| {
                                window.focus(&editor.focus_handle(cx), cx);
                                editor.go_to_singleton_buffer_point_silently(
                                    reveal_point,
                                    window,
                                    cx,
                                );
                            })
                            .log_err();
                        true
                    }
                })
                .on_url_click({
                    let context = context.clone();
                    move |url, window, cx| context.open_url(url, window, cx)
                })
                .image_resolver({
                    let context = context.clone();
                    move |destination, cx| {
                        resolve_preview_image(
                            destination,
                            context.file_directory.as_deref(),
                            context.worktree_directory.as_deref(),
                            context.project.as_ref(),
                            context.project_path.as_ref(),
                            PathStyle::local(),
                            cx,
                        )
                    }
                })
        };
        let elements = segments
            .iter()
            .map(|segment| match segment {
                RenderedSegment::Markdown(markdown) => {
                    markdown_element(markdown.clone()).into_any_element()
                }
                // The editor must not take the clicks meant for the page, which would move
                // the cursor into the comment. It still gets the scrolling.
                RenderedSegment::Html(block) => div()
                    .w_full()
                    .block_mouse_except_scroll()
                    .child(block.clone())
                    .into_any_element(),
            })
            .collect::<Vec<_>>();
        let has_html = segments
            .iter()
            .any(|segment| matches!(segment, RenderedSegment::Html(_)));
        let width = block_context.max_width - block_context.anchor_x;
        let background = MarkdownPreviewSettings::get_global(block_context.app)
            .rich_comment_background
            .map_or_else(
                || block_context.app.theme().colors().surface_background,
                Hsla::from,
            );
        div()
            .pl(block_context.anchor_x)
            .max_w(block_context.max_width)
            .child(
                // The negative margin keeps the text aligned with the code around the tint.
                div()
                    .ml(px(-8.))
                    .px_2()
                    .rounded_md()
                    .bg(background)
                    .when(has_html, |this| this.w(width))
                    .children(elements),
            )
            .into_any_element()
    })
}

/// Files whose comments are shown rendered, so the mode survives closing and reopening them.
#[derive(Default)]
struct RichCommentFiles(HashSet<ProjectPath>);

impl Global for RichCommentFiles {}

pub fn init(cx: &mut App) {
    cx.observe_new::<Editor>(|editor, _, cx| {
        let Some(project_path) = file_project_path(editor, cx) else {
            return;
        };
        let remembered = cx
            .try_global::<RichCommentFiles>()
            .is_some_and(|files| files.0.contains(&project_path));
        if remembered {
            let editor = cx.entity();
            cx.defer(move |cx| enable(&editor, cx));
        }
    })
    .detach();
}

pub fn register(workspace: &mut Workspace) {
    workspace.register_action(toggle);
}

fn enable(editor: &Entity<Editor>, cx: &mut App) {
    if editor.read(cx).addon::<RichCommentsAddon>().is_some() {
        return;
    }
    let controller = cx.new(|cx| RichComments::new(editor, cx));
    editor.update(cx, |editor, cx| {
        // Rendered text wraps at the editor's scroll width, so long lines must not widen it.
        let previous_soft_wrap = editor.replace_soft_wrap_override(Some(SoftWrap::EditorWidth), cx);
        editor.register_addon(RichCommentsAddon {
            controller,
            previous_soft_wrap,
        });
        cx.notify();
    });
}

fn toggle(
    workspace: &mut Workspace,
    _: &ToggleRichComments,
    _window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(editor) = workspace.active_item_as::<Editor>(cx) {
        toggle_editor(&editor, cx);
    }
}

/// Whether the editor holds a single file in a language with comments to render.
pub fn is_available(editor: &Editor, cx: &App) -> bool {
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        return false;
    };
    buffer
        .read(cx)
        .snapshot()
        .language_scope_at(0usize)
        .is_some_and(|scope| {
            !scope.line_comment_prefixes().is_empty() || scope.block_comment().is_some()
        })
}

pub fn is_enabled(editor: &Editor) -> bool {
    editor.addon::<RichCommentsAddon>().is_some()
}

pub fn toggle_editor(editor: &Entity<Editor>, cx: &mut App) {
    let project_path = file_project_path(editor.read(cx), cx);
    let enabled = editor
        .read(cx)
        .addon::<RichCommentsAddon>()
        .map(|addon| (addon.controller.clone(), addon.previous_soft_wrap));
    match enabled {
        Some((controller, previous_soft_wrap)) => {
            controller.update(cx, |controller, cx| controller.clear(cx));
            editor.update(cx, |editor, cx| {
                editor.unregister_addon::<RichCommentsAddon>();
                editor.replace_soft_wrap_override(previous_soft_wrap, cx);
                cx.notify();
            });
            if let Some(project_path) = project_path {
                cx.default_global::<RichCommentFiles>()
                    .0
                    .remove(&project_path);
            }
        }
        None => {
            enable(editor, cx);
            if let Some(project_path) = project_path {
                cx.default_global::<RichCommentFiles>()
                    .0
                    .insert(project_path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use language::Buffer;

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

    #[gpui::test]
    async fn comment_renders_again_after_its_block_is_unfolded(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            workspace::AppState::test(cx);
            editor::init(cx);
        });
        let buffer = cx.new(|cx| {
            Buffer::local("// # Title\nfn main() {}\n", cx).with_language(language::rust_lang(), cx)
        });
        let window = cx.add_window(|window, cx| Editor::for_buffer(buffer, None, window, cx));
        let editor = window.root(cx).unwrap();
        let move_cursor = |column, cx: &mut TestAppContext| {
            window
                .update(cx, |editor, window, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([Point::new(1, column)..Point::new(1, column)])
                    });
                })
                .unwrap();
            cx.run_until_parked();
        };
        let is_rendered = |cx: &mut TestAppContext| {
            let block_ids = editor.read_with(cx, |editor, cx| {
                editor.addon::<RichCommentsAddon>().map(|addon| {
                    let rendered = &addon.controller.read(cx).rendered;
                    rendered
                        .iter()
                        .map(|group| group.block_id)
                        .collect::<Vec<_>>()
                })
            });
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                block_ids
                    .into_iter()
                    .flatten()
                    .any(|id| snapshot.block_for_id(BlockId::Custom(id)).is_some())
            })
        };

        move_cursor(0, cx);
        cx.update(|cx| enable(&editor, cx));
        cx.run_until_parked();
        assert!(is_rendered(cx));

        window
            .update(cx, |editor, window, cx| {
                editor.unfold_all(&Default::default(), window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!is_rendered(cx));

        move_cursor(3, cx);
        assert!(is_rendered(cx));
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
