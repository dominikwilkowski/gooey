use {
	super::{Gooey, open_menu::ContextMenu},
	gpui::{
		App, Context, DismissEvent, Div, ElementId, EntityId, InteractiveElement, IntoElement, ParentElement, RenderOnce,
		Stateful, Window, div, prelude::*, px, rgb,
	},
	gpui_component::menu::PopupMenu,
};

/// where the line runs that shows which row a menu belongs to
#[derive(Clone, Copy, PartialEq)]
pub enum Outline {
	/// along the edge of a row that is as wide as its list
	Square,
	/// along the edge of a row that has round corners itself
	Round,
	/// around a row of the sidebar, which has room at its sides that is not a part of it
	Sidebar,
	/// around the words of a heading in the sidebar, which have more room above them than below
	Heading,
}

impl Outline {
	pub fn line(self) -> Div {
		let line = div()
			.debug_selector(|| String::from("menu outline"))
			.absolute()
			.inset_0()
			.border_2()
			.border_color(rgb(Gooey::SELECTED));
		match self {
			Self::Square => line,
			Self::Round => line.rounded_md(),
			Self::Sidebar => line.mx_2().rounded_md(),
			Self::Heading => line.mx_2().mt(px(7.)).rounded_md(),
		}
	}
}

type Fill = Box<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// a row with a menu for the right mouse button, which has a blue line around it for as long as the menu is open and
/// is not selected by it
#[derive(IntoElement)]
pub struct RowMenu {
	row: Stateful<Div>,
	about: ElementId,
	outline: Outline,
	fill: Fill,
}

impl RowMenu {
	/// the row itself is named by its place in the list, where the menu stays while the list changes below it, and
	/// the line goes along with what the menu is about
	pub fn new(
		row: Stateful<Div>,
		about: impl Into<ElementId>,
		outline: Outline,
		fill: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
	) -> Self {
		Self { row, about: about.into(), outline, fill: Box::new(fill) }
	}
}

impl RenderOnce for RowMenu {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let open = window.use_keyed_state(self.about, cx, |_, _| None::<EntityId>);
		let line = open.read(cx).map(|_| self.outline.line());
		self.row.relative().children(line).context_menu(move |menu, window, cx| {
			let menu = (self.fill)(menu, window, cx);
			// one without an entry is never shown, and so never closed
			let this = cx.entity_id();
			open.write(cx, (!menu.is_empty()).then_some(this));
			let open = open.clone();
			let close = move |cx: &mut App| {
				// another one can be open at the row by the time this one is gone
				if *open.read(cx) == Some(this) {
					open.write(cx, None);
				}
			};
			let closed = close.clone();
			cx.subscribe_self(move |_, _: &DismissEvent, cx| closed(cx)).detach();
			// one whose place is gone from the list goes without a word
			cx.on_release(move |_, cx| close(cx)).detach();
			menu
		})
	}
}
