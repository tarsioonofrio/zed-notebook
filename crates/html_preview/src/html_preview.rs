mod chromium;
mod html_preview_view;
mod source_location;

use gpui::{App, actions};
use workspace::Workspace;

pub use html_preview_view::HtmlPreviewView;

actions!(
    html,
    [
        /// Opens a preview of the HTML file, running its scripts.
        OpenPreview,
        /// Opens a preview of the HTML file in a split pane.
        OpenPreviewToTheSide,
        /// Reloads the page shown in the HTML preview.
        Reload,
        /// Goes to the previous page in the HTML preview.
        GoBack,
        /// Goes to the next page in the HTML preview.
        GoForward,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        HtmlPreviewView::register(workspace);
    })
    .detach();
}
