use std::path::Path;
use std::sync::Arc;

use editor::ClipboardSelection;
use file_icons::FileIcons;
use futures::StreamExt as _;
use gpui::{
    Anchor, App, Bounds, ClipboardItem, Context, CursorStyle, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, ImageSource, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke,
    KeystrokeEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, Render, RenderImage, ScrollEvent, Styled, Subscription, Task,
    WeakEntity, Window, anchored, canvas, deferred, div, img,
};
use language::{Buffer, BufferEvent};
use multi_buffer::MultiBuffer;
use serde_json::{Value, json};
use tempfile::TempDir;
use ui::{ContextMenu, prelude::*};
use util::ResultExt as _;
use workspace::item::Item;
use workspace::{Pane, Workspace};

use crate::chromium::{self, Browser, BrowserEvent, SelectOption, Selection, Viewport};
use crate::source_location;
use crate::{GoBack, GoForward, OpenPreview, OpenPreviewToTheSide, Reload};

/// The page's height until it reports its own, and the limits on what it may report.
const SNIPPET_HEIGHT: f32 = 160.;
const SNIPPET_HEIGHTS: std::ops::RangeInclusive<f32> = 32.0..=600.;
const SNIPPET_FILE: &str = "snippet.html";

/// What the preview shows.
enum Source {
    /// A file of the project, in a pane of its own.
    File(Entity<Buffer>),
    /// A piece of HTML embedded in another view, written to a temporary file.
    Snippet {
        /// `None` if the file could not be written.
        directory: Option<TempDir>,
        return_focus: FocusHandle,
    },
}

pub struct HtmlPreviewView {
    focus_handle: FocusHandle,
    source: Source,
    content_height: f32,
    stopped: bool,
    /// Where the page was last painted, used to translate mouse positions.
    bounds: Bounds<Pixels>,
    viewport: Option<Viewport>,
    browser: Option<Browser>,
    frame: Option<Arc<RenderImage>>,
    error: Option<SharedString>,
    session: Option<Task<()>>,
    cursor: CursorStyle,
    /// The last known mouse position, where menus the page asks for are opened.
    pointer: Point<Pixels>,
    /// Whether the page saw the left button go down, and so is owed its release.
    left_pressed: bool,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl HtmlPreviewView {
    fn new(buffer: Entity<Buffer>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let buffer_subscription =
            cx.subscribe(&buffer, |this, _, event: &BufferEvent, _| match event {
                BufferEvent::Saved | BufferEvent::Reloaded => this.reload(),
                _ => {}
            });
        let mut this = Self::with_source(Source::File(buffer), window, cx);
        this._subscriptions.push(buffer_subscription);
        this
    }

    /// A view of `html` to embed in another one. Relative paths in it start at
    /// `base_directory`, and pressing escape in it focuses `return_focus`.
    pub fn snippet(
        html: &str,
        base_directory: Option<&Path>,
        return_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (directory, error) = match write_snippet(html, base_directory) {
            Ok(directory) => (Some(directory), None),
            Err(error) => (None, Some(SharedString::from(format!("{error:#}")))),
        };
        let source = Source::Snippet {
            directory,
            return_focus,
        };
        let mut this = Self::with_source(source, window, cx);
        this.error = error;
        // Keys are taken before the keymap sees them, as the view around this one would
        // otherwise act on them: an editor would delete text on backspace.
        let listener = cx.listener(Self::intercept_keystroke);
        this._subscriptions.push(cx.intercept_keystrokes(listener));
        this
    }

    fn with_source(source: Source, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let release_subscription = cx.on_release_in(window, |this, window, _| {
            if let Some(frame) = this.frame.take() {
                window.drop_image(frame).log_err();
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            source,
            content_height: SNIPPET_HEIGHT,
            stopped: false,
            bounds: Bounds::default(),
            viewport: None,
            browser: None,
            frame: None,
            error: None,
            session: None,
            cursor: CursorStyle::Arrow,
            pointer: Point::default(),
            left_pressed: false,
            context_menu: None,
            _subscriptions: vec![release_subscription],
        }
    }

    pub fn error(&self) -> Option<SharedString> {
        self.error.clone()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Closes the browser and keeps showing the last thing it painted.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.stopped = true;
        self.session = None;
        self.browser = None;
        self.context_menu = None;
        self.cursor = CursorStyle::Arrow;
        cx.notify();
    }

    fn buffer(&self) -> Option<&Entity<Buffer>> {
        match &self.source {
            Source::File(buffer) => Some(buffer),
            Source::Snippet { .. } => None,
        }
    }

    fn intercept_keystroke(
        &mut self,
        event: &KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Source::Snippet { return_focus, .. } = &self.source else {
            return;
        };
        if self.browser.is_none() || !self.focus_handle.is_focused(window) {
            return;
        }
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            window.focus(return_focus, cx);
        } else {
            self.send_key(keystroke, cx);
        }
        cx.stop_propagation();
    }

    fn send_key(&self, keystroke: &Keystroke, cx: &App) {
        let Some(browser) = &self.browser else {
            return;
        };
        let shortcut = keystroke.modifiers.secondary(cx);
        if shortcut && keystroke.key == "v" {
            self.paste(cx);
            return;
        }
        if shortcut && matches!(keystroke.key.as_str(), "c" | "x") {
            browser.request_selection(None);
        }
        browser.dispatch_key(key_event("keyDown", keystroke, shortcut));
    }

    pub fn is_html_buffer(buffer: &Entity<MultiBuffer>, cx: &App) -> bool {
        buffer
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| {
                Path::new(file.file_name(cx))
                    .extension()
                    .is_some_and(|extension| {
                        ["html", "htm", "xhtml"]
                            .iter()
                            .any(|html| extension.eq_ignore_ascii_case(html))
                    })
            })
    }

    fn reload(&mut self) {
        if let Some(browser) = &self.browser {
            browser.reload();
        }
    }

    fn set_bounds(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.bounds = bounds;
        if self.stopped {
            return;
        }
        let viewport = Viewport {
            width: f32::from(bounds.size.width).floor() as u32,
            height: f32::from(bounds.size.height).floor() as u32,
            // The browser keeps the scale it was launched with.
            scale: self
                .viewport
                .map_or_else(|| window.scale_factor(), |viewport| viewport.scale),
        };
        if viewport.width == 0 || viewport.height == 0 || self.viewport == Some(viewport) {
            return;
        }
        self.viewport = Some(viewport);
        if let Some(browser) = &self.browser {
            browser.resize(viewport);
        } else if self.session.is_none() {
            self.start(viewport, window, cx);
        }
    }

    fn start(&mut self, viewport: Viewport, window: &mut Window, cx: &mut Context<Self>) {
        let path = match &self.source {
            Source::File(buffer) => buffer
                .read(cx)
                .file()
                .and_then(|file| file.as_local())
                .map(|file| file.abs_path(cx)),
            Source::Snippet { directory, .. } => directory
                .as_ref()
                .map(|directory| directory.path().join(SNIPPET_FILE)),
        };
        let url = path.and_then(|path| url::Url::from_file_path(path).ok());
        let Some(url) = url else {
            self.error = Some("Only local files can be previewed.".into());
            cx.notify();
            return;
        };

        self.session = Some(cx.spawn_in(window, async move |this, cx| {
            let launched = cx
                .background_spawn(async move { chromium::launch(url.into(), viewport) })
                .await;
            let (browser, mut events) = match launched {
                Ok(launched) => launched,
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.error = Some(format!("{error:#}").into());
                        cx.notify();
                    })
                    .log_err();
                    return;
                }
            };
            this.update(cx, |this, _| {
                // The pane may have been resized while the browser was starting.
                if let Some(current) = this.viewport
                    && current != viewport
                {
                    browser.resize(current);
                }
                this.browser = Some(browser);
            })
            .log_err();

            while let Some(event) = events.next().await {
                let updated = this.update_in(cx, |this, window, cx| match event {
                    BrowserEvent::Frame(frame) => {
                        if let Some(previous) = this.frame.replace(frame) {
                            window.drop_image(previous).log_err();
                        }
                        cx.notify();
                    }
                    BrowserEvent::Selection(selection) => this.copy(selection, cx),
                    BrowserEvent::Height(height) => {
                        let height = height.clamp(*SNIPPET_HEIGHTS.start(), *SNIPPET_HEIGHTS.end());
                        // Small changes are ignored, so a page cannot keep resizing itself.
                        if (height - this.content_height).abs() > 2. {
                            this.content_height = height;
                            cx.notify();
                        }
                    }
                    BrowserEvent::Cursor(name) => {
                        this.cursor = cursor_style(&name);
                        cx.notify();
                    }
                    BrowserEvent::ContextMenu {
                        context,
                        editable,
                        selected,
                    } => this.show_context_menu(context, editable, selected, window, cx),
                    BrowserEvent::Select { context, options } => {
                        this.show_options(context, options, window, cx)
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.browser = None;
                this.error = Some("Chromium stopped. Close and reopen the preview.".into());
                cx.notify();
            })
            .log_err();
        }));
    }

    /// Copies the selection and then, once it is found in the file, says where it came from,
    /// so pasting into the agent panel references those lines.
    fn copy(&mut self, selection: Selection, cx: &mut Context<Self>) {
        let Selection {
            text,
            before,
            url,
            editable,
        } = selection;
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        // What the user typed into the page is not in the file, and neither is a snippet.
        let Some(buffer) = self.buffer().filter(|_| !editable) else {
            return;
        };
        let Some(path) = url::Url::parse(&url)
            .ok()
            .filter(|url| url.scheme() == "file")
            .and_then(|url| url.to_file_path().ok())
        else {
            return;
        };
        // The previewed file may have edits that are not saved; other pages the preview
        // navigated to are read from disk.
        let buffer = buffer.read(cx);
        let buffer_text = buffer
            .file()
            .and_then(|file| file.as_local())
            .filter(|file| file.abs_path(cx) == path)
            .map(|_| buffer.text());
        cx.spawn(async move |_, cx| {
            let (text, path, line_range) = cx
                .background_spawn(async move {
                    let source = match buffer_text {
                        Some(source) => source,
                        None => std::fs::read_to_string(&path)?,
                    };
                    let line_range = source_location::locate(&source, &before, &text);
                    anyhow::Ok((text, path, line_range))
                })
                .await?;
            let Some(line_range) = line_range else {
                return Ok(());
            };
            cx.update(|cx| {
                // Something else may have been copied in the meantime.
                let still_copied = cx
                    .read_from_clipboard()
                    .and_then(|clipboard| clipboard.text())
                    .is_some_and(|copied| copied == text);
                if still_copied {
                    cx.write_to_clipboard(ClipboardSelection::clipboard_item_for_rendered_lines(
                        text, path, line_range,
                    ));
                }
            });
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn paste(&self, cx: &App) {
        if let Some(browser) = &self.browser
            && let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
        {
            browser.insert_text(&text);
        }
    }

    fn show_menu(
        &mut self,
        menu: Entity<ContextMenu>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, menu, _: &DismissEvent, window, cx| {
                if menu.focus_handle(cx).contains_focused(window, cx) {
                    window.focus(&this.focus_handle, cx);
                }
                this.context_menu = None;
                cx.notify();
            });
        self.context_menu = Some((menu, self.pointer, subscription));
        cx.notify();
    }

    fn show_context_menu(
        &mut self,
        context: i64,
        editable: bool,
        selected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.weak_entity();
        let focus_handle = self.focus_handle.clone();
        let menu = ContextMenu::build(window, cx, |menu, _, _| {
            menu.context(focus_handle)
                .entry(
                    "Back",
                    Some(Box::new(GoBack)),
                    on_browser(&view, |browser, _| browser.go_back()),
                )
                .entry(
                    "Forward",
                    Some(Box::new(GoForward)),
                    on_browser(&view, |browser, _| browser.go_forward()),
                )
                .entry(
                    "Reload",
                    Some(Box::new(Reload)),
                    on_browser(&view, |browser, _| browser.reload()),
                )
                .separator()
                .when(editable && selected, |menu| {
                    menu.entry(
                        "Cut",
                        None,
                        on_browser(&view, move |browser, _| {
                            browser.request_selection(Some(context));
                            browser.evaluate_in(context, "document.execCommand('delete')");
                        }),
                    )
                })
                .when(selected, |menu| {
                    menu.entry(
                        "Copy",
                        None,
                        on_browser(&view, move |browser, _| {
                            browser.request_selection(Some(context));
                        }),
                    )
                })
                .when(editable, |menu| {
                    let view = view.clone();
                    menu.entry("Paste", None, move |_, cx| {
                        view.update(cx, |view, cx| view.paste(cx)).log_err();
                    })
                })
                .entry(
                    "Select All",
                    None,
                    on_browser(&view, move |browser, _| {
                        browser.evaluate_in(context, "document.execCommand('selectAll')");
                    }),
                )
        });
        self.show_menu(menu, window, cx);
    }

    fn show_options(
        &mut self,
        context: i64,
        options: Vec<SelectOption>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            let mut current_group = None;
            for (index, option) in options.into_iter().enumerate() {
                if option.group != current_group {
                    if let Some(group) = &option.group {
                        menu = menu.header(group.clone());
                    }
                    current_group = option.group;
                }
                menu = menu.toggleable_entry_disabled_when(
                    option.label,
                    option.selected,
                    option.disabled,
                    IconPosition::Start,
                    None,
                    on_browser(&view, move |browser, _| {
                        browser.evaluate_in(context, &format!("zedChooseOption({index})"));
                    }),
                );
            }
            menu
        });
        self.show_menu(menu, window, cx);
    }

    fn mouse_event(
        &self,
        kind: &str,
        position: Point<Pixels>,
        button: Option<MouseButton>,
        modifiers: Modifiers,
        click_count: usize,
    ) {
        let Some(browser) = &self.browser else {
            return;
        };
        let position = position - self.bounds.origin;
        let (name, mask) = match button {
            Some(MouseButton::Left) => ("left", 1),
            Some(MouseButton::Right) => ("right", 2),
            Some(MouseButton::Middle) => ("middle", 4),
            _ => ("none", 0),
        };
        browser.dispatch_mouse(json!({
            "type": kind,
            "x": f32::from(position.x),
            "y": f32::from(position.y),
            "button": name,
            "buttons": if kind == "mouseReleased" { 0 } else { mask },
            "clickCount": click_count,
            "modifiers": modifier_mask(modifiers),
        }));
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.pointer = event.position;
        self.left_pressed |= event.button == MouseButton::Left;
        self.mouse_event(
            "mousePressed",
            event.position,
            Some(event.button),
            event.modifiers,
            event.click_count,
        );
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        // A click on one of our menus also counts as a release outside of the page.
        if event.button == MouseButton::Left && !std::mem::take(&mut self.left_pressed) {
            return;
        }
        self.mouse_event(
            "mouseReleased",
            event.position,
            Some(event.button),
            event.modifiers,
            event.click_count,
        );
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        self.pointer = event.position;
        self.mouse_event(
            "mouseMoved",
            event.position,
            event.pressed_button,
            event.modifiers,
            0,
        );
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        // An embedded page lets the view around it scroll until it is focused.
        if matches!(self.source, Source::Snippet { .. }) && !self.focus_handle.is_focused(window) {
            return;
        }
        let Some(browser) = &self.browser else {
            return;
        };
        let position = event.position - self.bounds.origin;
        let delta = event.delta.pixel_delta(window.line_height());
        browser.dispatch_mouse(json!({
            "type": "mouseWheel",
            "x": f32::from(position.x),
            "y": f32::from(position.y),
            "deltaX": -f32::from(delta.x),
            "deltaY": -f32::from(delta.y),
            "modifiers": modifier_mask(event.modifiers),
        }));
        cx.stop_propagation();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed into an open menu bubble through here.
        if !self.focus_handle.is_focused(window) || self.browser.is_none() {
            return;
        }
        self.send_key(&event.keystroke, cx);
        cx.stop_propagation();
    }

    fn key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_handle.is_focused(window)
            && let Some(browser) = &self.browser
        {
            browser.dispatch_key(key_event("keyUp", &event.keystroke, false));
            cx.stop_propagation();
        }
    }

    fn find_in_pane(pane: &Pane, buffer: &Entity<Buffer>, cx: &App) -> Option<usize> {
        pane.items_of_type::<Self>()
            .find(|view| view.read(cx).buffer() == Some(buffer))
            .and_then(|view| pane.index_for_item(&view))
    }

    fn activate_or_add(
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(buffer) = buffer.read(cx).as_singleton() else {
            return;
        };
        if let Some(index) = Self::find_in_pane(pane.read(cx), &buffer, cx) {
            pane.update(cx, |pane, cx| {
                pane.activate_item(index, focus, focus, window, cx);
            });
        } else {
            let view = cx.new(|cx| Self::new(buffer, window, cx));
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view), focus, focus, None, window, cx)
            });
        }
        cx.notify();
    }

    pub fn open_preview_in_pane(
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        Self::activate_or_add(buffer, pane, true, window, cx);
    }

    pub fn open_preview_to_the_side_of_pane(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        origin_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let target_pane = workspace.adjacent_pane_of(&origin_pane, window, cx);
        Self::activate_or_add(buffer, target_pane, false, window, cx);
    }

    fn active_html_buffer(
        workspace: &Workspace,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<MultiBuffer>> {
        workspace
            .active_item(cx)?
            .act_as::<MultiBuffer>(cx)
            .filter(|buffer| Self::is_html_buffer(buffer, cx))
    }

    pub(crate) fn register(workspace: &mut Workspace) {
        workspace.register_action(|workspace, _: &OpenPreview, window, cx| {
            if let Some(buffer) = Self::active_html_buffer(workspace, cx) {
                let pane = workspace.active_pane().clone();
                Self::open_preview_in_pane(buffer, pane, window, cx);
            }
        });
        workspace.register_action(|workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(buffer) = Self::active_html_buffer(workspace, cx) {
                let pane = workspace.active_pane().clone();
                Self::open_preview_to_the_side_of_pane(workspace, buffer, pane, window, cx);
            }
        });
    }
}

/// A menu entry handler that does something with the preview's browser.
fn on_browser(
    view: &WeakEntity<HtmlPreviewView>,
    action: impl Fn(&Browser, &mut App) + 'static,
) -> impl Fn(&mut Window, &mut App) + 'static {
    let view = view.clone();
    move |_, cx| {
        view.update(cx, |view, cx| {
            if let Some(browser) = &view.browser {
                action(browser, cx);
            }
        })
        .log_err();
    }
}

fn write_snippet(html: &str, base_directory: Option<&Path>) -> anyhow::Result<TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("zed-html-snippet-")
        .tempdir()?;
    let base = base_directory
        .and_then(|base| url::Url::from_directory_path(base).ok())
        .map(|base| format!("<base href=\"{base}\">\n"))
        .unwrap_or_default();
    let document = format!(
        "<!doctype html>\n<meta charset=\"utf-8\">\n{base}<style>body {{ margin: 8px; \
         font-family: sans-serif; background: white; color: black }}</style>\n{html}"
    );
    std::fs::write(directory.path().join(SNIPPET_FILE), document)?;
    Ok(directory)
}

fn cursor_style(css: &str) -> CursorStyle {
    match css {
        "pointer" => CursorStyle::PointingHand,
        "text" => CursorStyle::IBeam,
        "vertical-text" => CursorStyle::IBeamCursorForVerticalLayout,
        "crosshair" => CursorStyle::Crosshair,
        "grab" => CursorStyle::OpenHand,
        "grabbing" => CursorStyle::ClosedHand,
        "not-allowed" | "no-drop" => CursorStyle::OperationNotAllowed,
        "alias" => CursorStyle::DragLink,
        "copy" => CursorStyle::DragCopy,
        "context-menu" => CursorStyle::ContextualMenu,
        "col-resize" => CursorStyle::ResizeColumn,
        "row-resize" => CursorStyle::ResizeRow,
        "e-resize" => CursorStyle::ResizeRight,
        "w-resize" => CursorStyle::ResizeLeft,
        "n-resize" => CursorStyle::ResizeUp,
        "s-resize" => CursorStyle::ResizeDown,
        "ew-resize" => CursorStyle::ResizeLeftRight,
        "ns-resize" => CursorStyle::ResizeUpDown,
        "nwse-resize" | "nw-resize" | "se-resize" => CursorStyle::ResizeUpLeftDownRight,
        "nesw-resize" | "ne-resize" | "sw-resize" => CursorStyle::ResizeUpRightDownLeft,
        _ => CursorStyle::Arrow,
    }
}

/// The bit mask of the DevTools protocol's `modifiers` field.
fn modifier_mask(modifiers: Modifiers) -> u8 {
    u8::from(modifiers.alt)
        | u8::from(modifiers.control) << 1
        | u8::from(modifiers.platform) << 2
        | u8::from(modifiers.shift) << 3
}

fn key_event(kind: &str, keystroke: &Keystroke, shortcut: bool) -> Value {
    let named = match keystroke.key.as_str() {
        "enter" => Some(("Enter", 13, Some("\r"))),
        "tab" => Some(("Tab", 9, None)),
        "backspace" => Some(("Backspace", 8, None)),
        "escape" => Some(("Escape", 27, None)),
        "space" => Some((" ", 32, Some(" "))),
        "left" => Some(("ArrowLeft", 37, None)),
        "up" => Some(("ArrowUp", 38, None)),
        "right" => Some(("ArrowRight", 39, None)),
        "down" => Some(("ArrowDown", 40, None)),
        "home" => Some(("Home", 36, None)),
        "end" => Some(("End", 35, None)),
        "pageup" => Some(("PageUp", 33, None)),
        "pagedown" => Some(("PageDown", 34, None)),
        "delete" => Some(("Delete", 46, None)),
        "insert" => Some(("Insert", 45, None)),
        _ => None,
    };
    let modifiers = keystroke.modifiers;
    let typing = !modifiers.control && !modifiers.alt && !modifiers.platform;
    let (key, key_code, text) = match named {
        Some((key, key_code, text)) => (key.to_string(), key_code, text.map(str::to_string)),
        None => {
            let key_code = match keystroke.key.as_bytes() {
                [byte] if byte.is_ascii_alphanumeric() => u32::from(byte.to_ascii_uppercase()),
                _ => 0,
            };
            let text = keystroke.key_char.clone().filter(|_| typing);
            let key = text.clone().unwrap_or_else(|| keystroke.key.clone());
            (key, key_code, text)
        }
    };

    let mut event = json!({
        "type": kind,
        "key": key,
        "windowsVirtualKeyCode": key_code,
        "modifiers": modifier_mask(modifiers),
    });
    if kind == "keyDown" {
        if let Some(text) = text {
            event["text"] = json!(text);
        }
        // Headless Chromium has no editing shortcuts of its own, so name the command.
        if shortcut {
            let command = match keystroke.key.as_str() {
                "a" => Some("selectAll"),
                "x" => Some("cut"),
                "z" if modifiers.shift => Some("redo"),
                "z" => Some("undo"),
                _ => None,
            };
            if let Some(command) = command {
                event["commands"] = json!([command]);
            }
        }
    }
    event
}

impl Render for HtmlPreviewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        div()
            .id("HtmlPreview")
            .key_context("HtmlPreview")
            .track_focus(&self.focus_handle)
            .relative()
            .map(|this| match self.source {
                Source::File(_) => this.size_full(),
                Source::Snippet { .. } => this.w_full().h(px(self.content_height)),
            })
            .overflow_hidden()
            .cursor(self.cursor)
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &Reload, _, _| this.reload()))
            .on_action(cx.listener(|this, _: &GoBack, _, _| {
                if let Some(browser) = &this.browser {
                    browser.go_back();
                }
            }))
            .on_action(cx.listener(|this, _: &GoForward, _, _| {
                if let Some(browser) = &this.browser {
                    browser.go_forward();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_scroll(cx.listener(Self::scroll))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        view.update(cx, |view, cx| view.set_bounds(bounds, window, cx))
                            .log_err();
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .map(|this| match (&self.error, &self.frame) {
                (Some(error), _) => this.child(div().p_4().child(error.clone())),
                (None, Some(frame)) => {
                    this.child(img(ImageSource::Render(frame.clone())).size_full())
                }
                (None, None) => this.child(div().p_4().child("Loading page…")),
            })
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Focusable for HtmlPreviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for HtmlPreviewView {}

impl Item for HtmlPreviewView {
    type Event = ();

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        self.buffer()?
            .read(cx)
            .file()
            .and_then(|file| FileIcons::get_icon(file.path().as_std_path(), cx))
            .map(Icon::from_path)
            .or_else(|| Some(Icon::new(IconName::Eye)))
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.buffer()
            .and_then(|buffer| buffer.read(cx).file())
            .map_or_else(
                || "HTML Preview".into(),
                |file| format!("Preview {}", file.file_name(cx)).into(),
            )
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("html preview: open")
    }

    fn to_item_events(_: &Self::Event, _: &mut dyn FnMut(workspace::item::ItemEvent)) {}
}
