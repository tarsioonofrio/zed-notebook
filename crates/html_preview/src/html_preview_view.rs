use std::path::Path;
use std::sync::Arc;

use file_icons::FileIcons;
use futures::StreamExt as _;
use gpui::{
    App, Bounds, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, ImageSource,
    IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, RenderImage, ScrollEvent,
    Styled, Subscription, Task, Window, canvas, div, img,
};
use language::{Buffer, BufferEvent};
use multi_buffer::MultiBuffer;
use serde_json::{Value, json};
use ui::prelude::*;
use util::ResultExt as _;
use workspace::item::Item;
use workspace::{Pane, Workspace};

use crate::chromium::{self, Browser, BrowserEvent, Viewport};
use crate::{GoBack, GoForward, OpenPreview, OpenPreviewToTheSide, Reload};

pub struct HtmlPreviewView {
    focus_handle: FocusHandle,
    buffer: Entity<Buffer>,
    /// Where the page was last painted, used to translate mouse positions.
    bounds: Bounds<Pixels>,
    viewport: Option<Viewport>,
    browser: Option<Browser>,
    frame: Option<Arc<RenderImage>>,
    error: Option<SharedString>,
    session: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl HtmlPreviewView {
    fn new(buffer: Entity<Buffer>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let buffer_subscription =
            cx.subscribe(&buffer, |this, _, event: &BufferEvent, _| match event {
                BufferEvent::Saved | BufferEvent::Reloaded => this.reload(),
                _ => {}
            });
        let release_subscription = cx.on_release_in(window, |this, window, _| {
            if let Some(frame) = this.frame.take() {
                window.drop_image(frame).log_err();
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            buffer,
            bounds: Bounds::default(),
            viewport: None,
            browser: None,
            frame: None,
            error: None,
            session: None,
            _subscriptions: [buffer_subscription, release_subscription],
        }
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
        let url = self
            .buffer
            .read(cx)
            .file()
            .and_then(|file| file.as_local())
            .and_then(|file| url::Url::from_file_path(file.abs_path(cx)).ok());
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
                    BrowserEvent::Selection(text) => {
                        if !text.is_empty() {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        }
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
        self.mouse_event(
            "mousePressed",
            event.position,
            Some(event.button),
            event.modifiers,
            event.click_count,
        );
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.mouse_event(
            "mouseReleased",
            event.position,
            Some(event.button),
            event.modifiers,
            event.click_count,
        );
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        self.mouse_event(
            "mouseMoved",
            event.position,
            event.pressed_button,
            event.modifiers,
            0,
        );
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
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

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(browser) = &self.browser else {
            return;
        };
        let keystroke = &event.keystroke;
        let shortcut = keystroke.modifiers.secondary(cx);
        if shortcut && keystroke.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                browser.insert_text(&text);
            }
        } else {
            if shortcut && matches!(keystroke.key.as_str(), "c" | "x") {
                browser.request_selection();
            }
            browser.dispatch_key(key_event("keyDown", keystroke, shortcut));
        }
        cx.stop_propagation();
    }

    fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(browser) = &self.browser {
            browser.dispatch_key(key_event("keyUp", &event.keystroke, false));
            cx.stop_propagation();
        }
    }

    fn find_in_pane(pane: &Pane, buffer: &Entity<Buffer>, cx: &App) -> Option<usize> {
        pane.items_of_type::<Self>()
            .find(|view| view.read(cx).buffer == *buffer)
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
            .size_full()
            .overflow_hidden()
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
        self.buffer
            .read(cx)
            .file()
            .and_then(|file| FileIcons::get_icon(file.path().as_std_path(), cx))
            .map(Icon::from_path)
            .or_else(|| Some(Icon::new(IconName::Eye)))
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.buffer.read(cx).file().map_or_else(
            || "HTML Preview".into(),
            |file| format!("Preview {}", file.file_name(cx)).into(),
        )
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("html preview: open")
    }

    fn to_item_events(_: &Self::Event, _: &mut dyn FnMut(workspace::item::ItemEvent)) {}
}
