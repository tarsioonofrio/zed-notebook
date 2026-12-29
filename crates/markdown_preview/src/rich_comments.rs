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
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, Global, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Task, WeakEntity, Window, div, px,
};
use language::language_settings::SoftWrap;
use language::{Buffer, BufferEvent, DiskState, LanguageRegistry, Point};
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownOptions, MarkdownStyle};
use project::{Project, ProjectPath};
use settings::Settings as _;
use theme::ActiveTheme as _;
use ui::{Button, Clickable as _};
use util::ResultExt as _;
use util::markdown::split_local_url_fragment;
use util::paths::PathStyle;
use workspace::Workspace;

use crate::ToggleRichComments;
use crate::html_blocks::{HtmlBlock, Segment, split_html_blocks};
use crate::markdown_preview_settings::MarkdownPreviewSettings;
use crate::markdown_preview_view::{
    open_preview_url, resolve_preview_image, resolve_project_path_for_preview_image,
};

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
    /// Included files, kept for the same reason and keyed by where the comment says they are.
    documents: HashMap<(String, usize), Entity<IncludedDocument>>,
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
            documents: HashMap::new(),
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
        self.documents.clear();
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
        let mut documents = std::mem::take(&mut self.documents);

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

            // How many times each `html` block and included file appear before each group.
            let mut occurrences = Occurrences::default();
            let mut wanted = Vec::new();
            for group in groups {
                let previous_occurrences = occurrences.clone();
                for segment in split_html_blocks(&group.markdown) {
                    match segment {
                        Segment::Html(source) => {
                            occurrences.take_html(&source);
                        }
                        Segment::Include { destination, .. } => {
                            occurrences.take_document(&destination);
                        }
                        Segment::Markdown(_) => {}
                    }
                }
                let is_selected = selected_rows
                    .iter()
                    .any(|rows| rows.start <= group.end_row && rows.end >= group.start_row);
                if !is_selected {
                    wanted.push((group, previous_occurrences));
                }
            }
            html_blocks.retain(|key, _| Occurrences::contains(&occurrences.html, key));
            documents.retain(|key, _| Occurrences::contains(&occurrences.documents, key));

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
                    let reveal_point = Point::new(group.start_row, 0);
                    let segments = split_html_blocks(&group.markdown)
                        .into_iter()
                        .map(|segment| match segment {
                            Segment::Markdown(text) => RenderedSegment::Markdown(new_markdown(
                                text,
                                language_registry.clone(),
                                cx,
                            )),
                            Segment::Html(source) => {
                                let key = occurrences.take_html(&source);
                                let block = html_blocks.entry(key).or_insert_with(|| {
                                    new_html_block(source, &context, language_registry.clone(), cx)
                                });
                                RenderedSegment::Html(block.clone())
                            }
                            Segment::Include { destination, .. } => {
                                let key = occurrences.take_document(&destination);
                                let document = documents.entry(key).or_insert_with(|| {
                                    cx.new(|cx| {
                                        IncludedDocument::new(
                                            destination,
                                            context.clone(),
                                            language_registry.clone(),
                                            reveal_point,
                                            cx,
                                        )
                                    })
                                });
                                // The comment may have moved since the file was first shown.
                                document
                                    .update(cx, |document, _| document.reveal_point = reveal_point);
                                RenderedSegment::Include(document.clone())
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
                        render: render_group(segments, context.clone(), reveal_point),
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
        self.documents = documents;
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
        Self::for_file(cx.entity().downgrade(), project, project_path, cx)
    }

    fn for_file(
        editor: WeakEntity<Editor>,
        project: Option<Entity<Project>>,
        project_path: Option<ProjectPath>,
        cx: &App,
    ) -> Self {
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
            editor,
            project,
            project_path,
            file_directory,
            worktree_directory,
        }
    }

    /// Opens a file named the way links and images name them, relative to this context's file.
    fn open_buffer(
        &self,
        path: &str,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Entity<Buffer>>>> {
        let project = self.project.clone()?;
        let decoded = urlencoding::decode(path)
            .map(|decoded| decoded.into_owned())
            .unwrap_or_else(|_| path.to_string());
        let workspace_relative = ['/', '\\']
            .iter()
            .find_map(|prefix| decoded.strip_prefix(*prefix));
        let project_path = self.project_path.as_ref().and_then(|source| {
            resolve_project_path_for_preview_image(
                &decoded,
                workspace_relative,
                source,
                &project,
                cx,
            )
        });
        if let Some(project_path) = project_path {
            return Some(project.update(cx, |project, cx| project.open_buffer(project_path, cx)));
        }
        // Outside the worktree, which only a local project can reach.
        let directory = self.file_directory.as_ref()?;
        if project.read(cx).is_remote() {
            return None;
        }
        let absolute_path = directory.join(&decoded);
        Some(project.update(cx, |project, cx| {
            project.open_local_buffer(absolute_path, cx)
        }))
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

/// Counts repeated `html` blocks and includes, so that each keeps its own state.
#[derive(Clone, Default)]
struct Occurrences {
    html: HashMap<String, usize>,
    documents: HashMap<String, usize>,
}

impl Occurrences {
    fn take_html(&mut self, source: &str) -> (String, usize) {
        Self::take(&mut self.html, source)
    }

    fn take_document(&mut self, destination: &str) -> (String, usize) {
        Self::take(&mut self.documents, destination)
    }

    fn take(counts: &mut HashMap<String, usize>, name: &str) -> (String, usize) {
        let count = counts.entry(name.to_string()).or_default();
        let key = (name.to_string(), *count);
        *count += 1;
        key
    }

    fn contains(counts: &HashMap<String, usize>, (name, number): &(String, usize)) -> bool {
        counts.get(name).is_some_and(|count| number < count)
    }
}

fn new_markdown(
    text: String,
    language_registry: Option<Arc<LanguageRegistry>>,
    cx: &mut App,
) -> Entity<Markdown> {
    cx.new(|cx| {
        Markdown::new_with_options(
            text.into(),
            language_registry,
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
}

/// The Markdown that shows the code of an `html` block.
fn html_code(source: &str) -> String {
    format!("````html\n{source}\n````")
}

fn new_html_block(
    source: String,
    context: &BlockRenderContext,
    language_registry: Option<Arc<LanguageRegistry>>,
    cx: &mut App,
) -> Entity<HtmlBlock> {
    let code = new_markdown(html_code(&source), language_registry, cx);
    cx.new(|_| {
        HtmlBlock::new(
            source,
            context.file_directory.clone(),
            context.editor.clone(),
            code,
        )
    })
}

/// A `.md` or `.html` file shown where a comment includes it.
struct IncludedDocument {
    destination: SharedString,
    /// Resolves what the comment refers to, such as the link to the file itself.
    source_context: BlockRenderContext,
    /// Resolves what the included file refers to.
    context: BlockRenderContext,
    language_registry: Option<Arc<LanguageRegistry>>,
    reveal_point: Point,
    is_html: bool,
    /// Held so that the file stays open and keeps reporting its changes.
    buffer: Option<Entity<Buffer>>,
    segments: Vec<RenderedSegment>,
    html_blocks: HashMap<(String, usize), Entity<HtmlBlock>>,
    message: Option<SharedString>,
    _buffer_subscription: Option<Subscription>,
    _load: Task<()>,
}

impl IncludedDocument {
    fn new(
        destination: String,
        source_context: BlockRenderContext,
        language_registry: Option<Arc<LanguageRegistry>>,
        reveal_point: Point,
        cx: &mut Context<Self>,
    ) -> Self {
        let (path, _) = split_local_url_fragment(&destination);
        let is_html = [".html", ".htm"]
            .iter()
            .any(|extension| path.to_ascii_lowercase().ends_with(extension));
        let open = source_context.open_buffer(path, cx);
        let load = cx.spawn(async move |this, cx| {
            let buffer = match open {
                Some(open) => open.await,
                None => Err(anyhow::anyhow!("the commented file is not in a project")),
            };
            this.update(cx, |this, cx| match buffer {
                Ok(buffer) => this.show(buffer, cx),
                Err(error) => {
                    this.message = Some(format!("Could not open the file: {error:#}").into());
                    cx.notify();
                }
            })
            .log_err();
        });
        Self {
            destination: destination.into(),
            context: source_context.clone(),
            source_context,
            language_registry,
            reveal_point,
            is_html,
            buffer: None,
            segments: Vec::new(),
            html_blocks: HashMap::new(),
            message: Some("Loading…".into()),
            _buffer_subscription: None,
            _load: load,
        }
    }

    fn show(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        self._buffer_subscription = Some(cx.subscribe(&buffer, |this, buffer, event, cx| {
            if matches!(
                event,
                BufferEvent::Edited { .. } | BufferEvent::Reloaded | BufferEvent::FileHandleChanged
            ) {
                this.update_content(&buffer, cx);
            }
        }));
        if let Some(project) = self.source_context.project.clone()
            && let Some(file) = buffer.read(cx).file()
        {
            let project_path = ProjectPath::from_file(file.as_ref(), cx);
            self.context = BlockRenderContext::for_file(
                self.source_context.editor.clone(),
                Some(project),
                Some(project_path),
                cx,
            );
        }
        self.update_content(&buffer, cx);
        self.buffer = Some(buffer);
    }

    fn update_content(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) {
        let buffer = buffer.read(cx);
        let is_missing = buffer.file().is_some_and(|file| match file.disk_state() {
            DiskState::Deleted => true,
            // Opening a path where there is no file makes an empty buffer.
            DiskState::New => buffer.is_empty(),
            _ => false,
        });
        let message = if is_missing {
            Some("File not found.")
        } else if buffer.max_point().row as usize > MAX_RICH_COMMENT_LINES {
            Some("The file is too long to show here.")
        } else {
            None
        };
        if let Some(message) = message {
            self.message = Some(message.into());
            self.segments.clear();
            self.html_blocks.clear();
            cx.notify();
            return;
        }
        let text = buffer.text();
        self.message = None;

        let segments = if self.is_html {
            vec![Segment::Html(text)]
        } else {
            split_html_blocks(&text)
        };
        let mut previous_markdown =
            std::mem::take(&mut self.segments)
                .into_iter()
                .filter_map(|segment| match segment {
                    RenderedSegment::Markdown(markdown) => Some(markdown),
                    _ => None,
                });
        let mut previous_blocks = std::mem::take(&mut self.html_blocks);
        let mut occurrences = Occurrences::default();
        for segment in segments {
            let text = match segment {
                Segment::Markdown(text) => text,
                // Included files do not include others, which could go round in circles.
                Segment::Include { title, destination } => format!("[{title}]({destination})"),
                Segment::Html(source) => {
                    let key = if self.is_html {
                        // The one page of an HTML file stays the same block as it is edited.
                        (String::new(), 0)
                    } else {
                        occurrences.take_html(&source)
                    };
                    let block = match previous_blocks.remove(&key) {
                        Some(block) => {
                            let code = new_markdown(
                                html_code(&source),
                                self.language_registry.clone(),
                                cx,
                            );
                            block.update(cx, |block, cx| block.set_source(source, code, cx));
                            block
                        }
                        None => new_html_block(
                            source,
                            &self.context,
                            self.language_registry.clone(),
                            cx,
                        ),
                    };
                    self.html_blocks.insert(key, block.clone());
                    self.segments.push(RenderedSegment::Html(block));
                    continue;
                }
            };
            let markdown = match previous_markdown.next() {
                Some(markdown) => {
                    markdown.update(cx, |markdown, cx| markdown.reset(text.into(), cx));
                    markdown
                }
                None => new_markdown(text, self.language_registry.clone(), cx),
            };
            self.segments.push(RenderedSegment::Markdown(markdown));
        }
        cx.notify();
    }
}

impl Render for IncludedDocument {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let style = MarkdownStyle::themed(MarkdownFont::Editor, window, cx);
        let destination = self.destination.clone();
        let open = Button::new("open-included", destination.clone()).on_click({
            let context = self.source_context.clone();
            move |_, window, cx| context.open_url(destination.clone(), window, cx)
        });
        let message = self
            .message
            .clone()
            .map(|message| div().px_2().child(message));
        div()
            .w_full()
            // The editor would otherwise take the click and show the comment's text instead.
            .child(div().flex().block_mouse_except_scroll().child(open))
            .children(message)
            .children(render_segments(
                &self.segments,
                &self.context,
                self.reveal_point,
                &style,
            ))
    }
}

#[derive(Clone)]
enum RenderedSegment {
    Markdown(Entity<Markdown>),
    Html(Entity<HtmlBlock>),
    Include(Entity<IncludedDocument>),
}

fn render_segments(
    segments: &[RenderedSegment],
    context: &BlockRenderContext,
    reveal_point: Point,
    style: &MarkdownStyle,
) -> Vec<AnyElement> {
    let markdown_element = |markdown: Entity<Markdown>| {
        MarkdownElement::new(markdown, style.clone())
            // Not called for clicks on links, which keeps the block rendered while following one.
            .on_source_click({
                let editor = context.editor.clone();
                move |_, _, window, cx| {
                    editor
                        .update(cx, |editor, cx| {
                            window.focus(&editor.focus_handle(cx), cx);
                            editor.go_to_singleton_buffer_point_silently(reveal_point, window, cx);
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
    segments
        .iter()
        .map(|segment| match segment {
            RenderedSegment::Markdown(markdown) => {
                markdown_element(markdown.clone()).into_any_element()
            }
            // The editor must not take the clicks meant for the page, which would move the
            // cursor into the comment. It still gets the scrolling.
            RenderedSegment::Html(block) => div()
                .w_full()
                .block_mouse_except_scroll()
                .child(block.clone())
                .into_any_element(),
            RenderedSegment::Include(document) => {
                div().w_full().child(document.clone()).into_any_element()
            }
        })
        .collect()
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
        let elements = render_segments(&segments, &context, reveal_point, &style);
        let is_wide = segments
            .iter()
            .any(|segment| !matches!(segment, RenderedSegment::Markdown(_)));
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
                    .when(is_wide, |this| this.w(width))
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
    use project::FakeFs;
    use util::path;

    #[gpui::test]
    async fn included_documents_follow_their_files(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({ "top.sv": "", "notes.md": "first" }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let context = cx.update(|cx| {
            let worktree_id = project
                .read(cx)
                .worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).id());
            let project_path = worktree_id.map(|worktree_id| ProjectPath {
                worktree_id,
                path: util::rel_path::rel_path("top.sv").into(),
            });
            BlockRenderContext::for_file(
                WeakEntity::new_invalid(),
                Some(project.clone()),
                project_path,
                cx,
            )
        });
        let mut include = |destination: &str| {
            let context = context.clone();
            cx.new(|cx| IncludedDocument::new(destination.into(), context, None, Point::zero(), cx))
        };
        let existing = include("notes.md");
        let missing = include("later.md");
        let text = |document: &Entity<IncludedDocument>, cx: &mut TestAppContext| {
            document.read_with(cx, |document, cx| match document.segments.first() {
                Some(RenderedSegment::Markdown(markdown)) => markdown.read(cx).source().to_string(),
                _ => document.message.clone().unwrap_or_default().to_string(),
            })
        };

        cx.run_until_parked();
        assert_eq!(text(&existing, cx), "first");
        assert_eq!(text(&missing, cx), "File not found.");

        fs.insert_file(path!("/project/notes.md"), b"second".to_vec())
            .await;
        fs.insert_file(path!("/project/later.md"), b"created".to_vec())
            .await;
        cx.run_until_parked();
        assert_eq!(text(&existing, cx), "second");
        assert_eq!(text(&missing, cx), "created");
    }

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
