use std::{any::TypeId, ops::Range, rc::Rc};

use anyhow::Result;
use collections::HashMap;
use gpui::{AnyView, App, Entity, Global, Task, Window};
use language::{Anchor, Buffer};

/// Ranges of source buffers that a rendered view's selection was produced from.
pub type SourceRanges = Vec<(Entity<Buffer>, Range<Anchor>)>;

type Provider = Rc<dyn Fn(AnyView, &mut Window, &mut App) -> Option<Task<Result<SourceRanges>>>>;

/// Lets views that render a source file (such as a Markdown preview or a PDF
/// built from LaTeX) map their selection back to the source text. This lives in
/// `workspace` so that consumers like the agent panel can resolve the selection
/// without depending on every crate that renders sources.
#[derive(Default)]
struct SourceSelectionRegistry {
    providers: HashMap<TypeId, Provider>,
}

impl Global for SourceSelectionRegistry {}

/// Registers how to resolve the selection of views of type `V` to source ranges.
/// The provider returns `None` when the view has no selection.
pub fn register<V: 'static>(
    cx: &mut App,
    provider: impl Fn(Entity<V>, &mut Window, &mut App) -> Option<Task<Result<SourceRanges>>> + 'static,
) {
    let provider: Provider = Rc::new(move |view, window, cx| {
        let view = view.downcast::<V>().ok()?;
        provider(view, window, cx)
    });
    cx.default_global::<SourceSelectionRegistry>()
        .providers
        .insert(TypeId::of::<V>(), provider);
}

pub fn is_registered(view: &AnyView, cx: &App) -> bool {
    cx.try_global::<SourceSelectionRegistry>()
        .is_some_and(|registry| registry.providers.contains_key(&view.entity_type()))
}

/// Resolves the selection of `view` to source ranges, or `None` when the view
/// type is not registered or it has no selection.
pub fn source_selection(
    view: AnyView,
    window: &mut Window,
    cx: &mut App,
) -> Option<Task<Result<SourceRanges>>> {
    // The provider is cloned out of the global so it can borrow `cx` mutably.
    let provider = cx
        .try_global::<SourceSelectionRegistry>()?
        .providers
        .get(&view.entity_type())?
        .clone();
    provider(view, window, cx)
}
