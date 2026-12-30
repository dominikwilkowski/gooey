use {
	gpui::{AnyElement, App, Entity, MouseButton, Window, div, prelude::*},
	gpui_base::{ScrollBounce, ScrollbarHandle},
};

/// a scrolled pane of text that gives way at its ends, and that a drag held at an edge scrolls and selects
#[derive(IntoElement)]
pub(super) struct TextPane<Handle: ScrollbarHandle + Clone> {
	scroll: Handle,
	text: AnyElement,
}

impl<Handle: ScrollbarHandle + Clone> TextPane<Handle> {
	pub fn new(scroll: &Handle, text: impl IntoElement) -> Self {
		Self { scroll: scroll.clone(), text: text.into_any_element() }
	}
}

impl<Handle: ScrollbarHandle + Clone> RenderOnce for TextPane<Handle> {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let is_held = window.use_keyed_state("held", cx, |_, _| false);
		let (pressed, released, released_outside) = (is_held.clone(), is_held.clone(), is_held.clone());
		let hold = |is_held: &Entity<bool>, now, cx: &mut App| {
			is_held.update(cx, |is_held, cx| {
				if *is_held != now {
					*is_held = now;
					cx.notify();
				}
			});
		};
		div()
			.size_full()
			.capture_any_mouse_down(move |event, _, cx| {
				hold(&pressed, event.button == MouseButton::Left, cx);
			})
			.capture_any_mouse_up(move |_, _, cx| hold(&released, false, cx))
			.on_mouse_up_out(MouseButton::Left, move |_, _, cx| {
				hold(&released_outside, false, cx);
			})
			.child(
				ScrollBounce::new("bounce", &self.scroll, self.text)
					// it keeps the wheel to itself, and a drag at the edge goes by the wheel, so that the selection
					// would never hear that the text moved below the pointer
					.scroll_wheel(!*is_held.read(cx)),
			)
	}
}
