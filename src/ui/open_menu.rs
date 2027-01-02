use {
	super::Gooey,
	gpui::{
		Anchor, AnyElement, AnyView, App, Bounds, BoxShadow, Context, DismissEvent, Div, Element, ElementId, Empty, Entity,
		Focusable, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, InteractiveElement, Interactivity,
		IntoElement, LayoutId, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, RenderOnce, SharedString,
		Subscription, Window, anchored, black, deferred, div, point, prelude::*, px,
	},
	gpui_base::{POPUP_PRIORITY, layer_priority},
	gpui_component::{ActiveTheme, Selectable, button::Button, menu::PopupMenu, tooltip::Tooltip},
	std::{panic::Location, rc::Rc},
};

type Fill = Rc<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// a menu that is open, which gives the focus back to what had it
/// the component library opens menus as well, but with a flat shadow that no theme reaches, so each menu of the app
/// opens from here
pub struct OpenMenu {
	menu: Entity<PopupMenu>,
	/// where the pointer asked for it, and nothing for one below a button
	place: Option<Point<Pixels>>,
	_closed: Subscription,
}

impl OpenMenu {
	/// how far a menu stays away from the edges of the window
	const MARGIN: Pixels = px(8.);

	/// says whether there is anything in the menu
	fn open(
		open: &Entity<Option<Self>>,
		place: Option<Point<Pixels>>,
		fill: &Fill,
		window: &mut Window,
		cx: &mut App,
	) -> bool {
		let before = window.focused(cx);
		let menu = PopupMenu::build(window, cx, |menu, window, cx| {
			let menu = menu.when_some(before, PopupMenu::action_context);
			// the library scrolls one with many entries at half of the window, and this one can use all of it
			let menu = menu.when(place.is_some(), |menu| menu.max_h(window.viewport_size().height - Self::MARGIN * 2.));
			fill(menu, window, cx)
		});
		if menu.read(cx).is_empty() {
			return false;
		}
		let closing = open.downgrade();
		let closed = window.subscribe(&menu, cx, move |_, _: &DismissEvent, _, cx| {
			// the row can be gone by the time its menu closes
			let closed = closing.update(cx, |open, cx| {
				*open = None;
				cx.notify();
			});
			closed.ok();
		});
		menu.focus_handle(cx).focus(window, cx);
		open.write(cx, Some(Self { menu, place, _closed: closed }));
		true
	}

	/// the menu above everything in the window, with some depth: a shadow that is wide, soft and
	/// longest below it, and a thin edge, which is all that shows of it in the dark
	fn drawn(&self, anchor: Anchor, window: &Window, cx: &App) -> Div {
		let theme = cx.theme();
		let framed = div()
			.debug_selector(|| String::from("menu"))
			.rounded(theme.radius)
			.shadow(vec![
				BoxShadow::new(px(0.), px(10.), black().opacity(0.2)).blur_radius(px(16.)),
				BoxShadow::new(px(0.), px(0.), theme.foreground.opacity(0.25)).spread_radius(px(0.5)),
			])
			.child(self.menu.clone());
		let menu = anchored().anchor(anchor).snap_to_window_with_margin(Self::MARGIN).child(framed);
		let menu = match self.place {
			Some(place) => menu.position(place),
			None => menu,
		};
		// what is behind the menu does not scroll away from it, and a click on its button closes it
		let behind = div()
			.w(window.viewport_size().width)
			.h(window.viewport_size().height)
			.on_scroll(|_, _, cx| cx.stop_propagation())
			.when(self.place.is_none(), |behind| behind.occlude());
		let behind = anchored().position(point(px(0.), px(0.))).child(behind);
		let menu = deferred(div().child(behind).child(menu));
		// takes no room among what it belongs to
		div().absolute().child(menu.with_priority(layer_priority(POPUP_PRIORITY)))
	}

	/// as wide and as many lines as the smallest window has room for
	const HINT_WIDTH: Pixels = px(600.);
	const HINT_LINES: usize = 20;

	/// a hint beside the pointer, which would cover the menu while one is open
	pub fn hint(words: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
		let words = words.into();
		move |window, cx| {
			let mut focused = window.context_stack().into_iter();
			match focused.any(|context| context.contains("PopupMenu")) {
				true => cx.new(|_| Empty).into(),
				false => {
					let words = words.clone();
					let hint = Tooltip::element(move |_, _| {
						let selector = words.clone();
						div()
							.debug_selector(move || format!("hint {selector}"))
							.max_w(Self::HINT_WIDTH)
							.line_clamp(Self::HINT_LINES)
							.text_ellipsis()
							.child(words.clone())
					});
					Gooey::tooltip(hint, cx).build(window, cx)
				}
			}
		}
	}
}

/// what a button says under the pointer, which looks like every other hint of the app
/// the `tooltip` of the component library has the colors of a menu and no way to give it others
pub trait Hinted: Sized {
	/// says more about a button that has a name
	fn hinted(self, words: impl Into<SharedString>) -> Self;
	/// says what a button without words does, which is its name for who can't see it
	fn named(self, words: impl Into<SharedString>) -> Self;
}

/// a button of the component library takes a description for who can't see it only through the trait that it lacks
struct Described(Button);

impl InteractiveElement for Described {
	fn interactivity(&mut self) -> &mut Interactivity {
		self.0.interactivity()
	}
}

impl StatefulInteractiveElement for Described {}

impl Hinted for Button {
	fn hinted(mut self, words: impl Into<SharedString>) -> Self {
		let words = words.into();
		self.interactivity().tooltip(OpenMenu::hint(words.clone()));
		Described(self).aria_description(words).0
	}

	fn named(mut self, words: impl Into<SharedString>) -> Self {
		let words = words.into();
		self.interactivity().tooltip(OpenMenu::hint(words.clone()));
		self.accessibility_label(words)
	}
}

/// a menu for the right mouse button
pub trait ContextMenu: InteractiveElement + ParentElement + IntoElement + 'static {
	fn context_menu(
		mut self,
		fill: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
	) -> MenuRow<Self> {
		MenuRow { id: self.interactivity().element_id.clone(), row: self, fill: Rc::new(fill) }
	}
}

impl<Row: InteractiveElement + ParentElement + IntoElement + 'static> ContextMenu for Row {}

#[derive(IntoElement)]
pub struct MenuRow<Row: ParentElement + IntoElement + 'static> {
	id: Option<ElementId>,
	row: Row,
	fill: Fill,
}

impl<Row: ParentElement + IntoElement + 'static> RenderOnce for MenuRow<Row> {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let id = self.id.unwrap_or("menu".into());
		let open = window.use_keyed_state((id, "menu"), cx, |_, _| None::<OpenMenu>);
		let menu = open.read(cx).as_ref();
		let menu = menu.map(|open| open.drawn(Anchor::TopLeft, window, cx));
		RightClick { row: self.row.children(menu).into_any_element(), open, fill: self.fill }
	}
}

/// hears of the right button after everything in the row and the row itself, which can take the focus first
struct RightClick {
	row: AnyElement,
	open: Entity<Option<OpenMenu>>,
	fill: Fill,
}

impl Element for RightClick {
	type RequestLayoutState = ();
	type PrepaintState = Hitbox;

	fn id(&self) -> Option<ElementId> {
		None
	}

	fn source_location(&self) -> Option<&'static Location<'static>> {
		None
	}

	fn request_layout(
		&mut self,
		_: Option<&GlobalElementId>,
		_: Option<&InspectorElementId>,
		window: &mut Window,
		cx: &mut App,
	) -> (LayoutId, ()) {
		(self.row.request_layout(window, cx), ())
	}

	fn prepaint(
		&mut self,
		_: Option<&GlobalElementId>,
		_: Option<&InspectorElementId>,
		bounds: Bounds<Pixels>,
		(): &mut (),
		window: &mut Window,
		cx: &mut App,
	) -> Hitbox {
		self.row.prepaint(window, cx);
		window.insert_hitbox(bounds, HitboxBehavior::Normal)
	}

	fn paint(
		&mut self,
		_: Option<&GlobalElementId>,
		_: Option<&InspectorElementId>,
		_: Bounds<Pixels>,
		(): &mut (),
		hitbox: &mut Hitbox,
		window: &mut Window,
		cx: &mut App,
	) {
		let (open, fill, hitbox) = (self.open.clone(), Rc::clone(&self.fill), hitbox.clone());
		window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
			if phase.bubble()
				&& event.button == MouseButton::Right
				&& hitbox.is_hovered(window)
				&& OpenMenu::open(&open, Some(event.position), &fill, window, cx)
			{
				cx.stop_propagation();
			}
		});
		self.row.paint(window, cx);
	}
}

/// a menu that drops down from a button
pub trait DropdownMenu: Sized {
	fn dropdown_menu(
		self,
		fill: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
	) -> MenuButton {
		self.dropdown_menu_with_anchor(Anchor::TopLeft, fill)
	}

	fn dropdown_menu_with_anchor(
		self,
		anchor: Anchor,
		fill: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
	) -> MenuButton;
}

impl DropdownMenu for Button {
	fn dropdown_menu_with_anchor(
		self,
		anchor: Anchor,
		fill: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
	) -> MenuButton {
		MenuButton { button: self, anchor, fill: Rc::new(fill) }
	}
}

#[derive(IntoElement)]
pub struct MenuButton {
	button: Button,
	/// the corner of the menu that lies at the button
	anchor: Anchor,
	fill: Fill,
}

impl RenderOnce for MenuButton {
	fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let id = self.button.interactivity().element_id.clone();
		let id = id.unwrap_or("menu".into());
		let open = window.use_keyed_state((id, "menu"), cx, |_, _| None::<OpenMenu>);
		let menu = open.read(cx).as_ref();
		let menu = menu.map(|open| {
			let menu = open.drawn(self.anchor, window, cx).bottom(px(-4.));
			match self.anchor {
				Anchor::TopRight => menu.right_0(),
				_ => menu.left_0(),
			}
		});
		let button = self.button.open(menu.is_some());
		let (by_key, fill) = (open.clone(), Rc::clone(&self.fill));
		let button = button
			.on_click(move |_, window, cx| {
				OpenMenu::open(&open, None, &self.fill, window, cx);
			})
			// a menu opens as soon as the key goes down, and has the keyboard by the time that the key comes up
			.on_key_down(move |event, window, cx| {
				if matches!(event.keystroke.key.as_str(), "enter" | "space") {
					OpenMenu::open(&by_key, None, &fill, window, cx);
				}
			});
		div().relative().child(button).children(menu)
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{sandbox::Sandbox, ui::main_window::Shown},
		gpui::{Modifiers, TestAppContext, bounds, point, px, size},
		std::time::Duration,
	};

	#[test]
	fn hint_test_pointer_that_rests_on_a_row_shows_none_over_the_menu_that_is_opened_there() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hinted");
		let beside = sandbox.root().join("beside");
		let add = ["worktree", "add", "--quiet", "../beside", "other"];
		sandbox.git(&folder, &add);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let row = shown.place("Worktrees beside");
		let hint = format!("hint {}\nOn \u{201c}other\u{201d}", beside.display()).leak();
		shown.cx.simulate_mouse_move(row, None, Modifiers::none());
		shown.cx.executor().advance_clock(Duration::from_secs(1));
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds(hint).is_some(), "{hint}");
		// one that shows, and one that is on its way by the time the menu opens
		for waits in [false, true] {
			if waits {
				let away = point(px(700.), px(400.));
				shown.cx.simulate_mouse_move(away, None, Modifiers::none());
				shown.cx.executor().advance_clock(Duration::from_secs(1));
				shown.cx.simulate_mouse_move(row, None, Modifiers::none());
			}
			shown.open_menu("Worktrees beside");
			shown.cx.simulate_mouse_move(row + point(px(-3.), px(0.)), None, Modifiers::none());
			shown.cx.executor().advance_clock(Duration::from_secs(2));
			shown.cx.run_until_parked();
			assert!(shown.cx.debug_bounds("menu").is_some());
			assert_eq!(shown.cx.debug_bounds(hint), None, "{waits}");
			shown.cx.simulate_keystrokes("escape");
			assert_eq!(shown.cx.debug_bounds("menu"), None);
		}
	}

	#[test]
	fn open_test_menu_at_the_edge_of_the_smallest_window_is_wholly_in_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("edges");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let small = size(px(800.), px(500.));
		shown.cx.simulate_resize(small);
		let window = bounds(point(px(0.), px(0.)), small);
		shown.click("Workspace History", Modifiers::none());
		for row in ["commit 1", "Branches other", "heading Tags"] {
			shown.open_menu(row);
			let menu = shown.cx.debug_bounds("menu").expect("a menu");
			assert_eq!(menu.intersect(&window), menu, "{row}");
			shown.cx.simulate_keystrokes("escape");
		}
	}

	#[test]
	fn open_test_long_menu_uses_the_whole_window_before_it_scrolls() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let mut height = |window: f32| {
			shown.cx.simulate_resize(size(px(1200.), px(window)));
			shown.open_menu("commit 0");
			let menu = shown.cx.debug_bounds("menu").expect("a menu");
			shown.cx.simulate_keystrokes("escape");
			f32::from(menu.size.height)
		};
		let whole = height(3000.);
		assert!(whole > 300., "{whole}");
		assert_eq!(height(whole + 20.), whole);
		assert!(height(500.) <= 500. - 16.);
	}

	#[test]
	fn open_test_second_click_on_a_button_closes_its_menu_and_the_keys_go_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("dropped down");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		// the button moves down once git has said what is in the repository, and a click in that moment misses it
		shown.place("committer");
		shown.settle();
		shown.click("committer", Modifiers::none());
		let menu = shown.cx.debug_bounds("menu").expect("a menu");
		let button = shown.cx.debug_bounds("committer").expect("a button");
		assert_eq!(menu.left(), button.left());
		shown.click("committer", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("menu"), None);
		// opened and closed with the keys, which then reach the window again
		shown.click("committer", Modifiers::none());
		shown.cx.simulate_keystrokes("escape");
		assert_eq!(shown.cx.debug_bounds("menu"), None);
		shown.cx.simulate_keystrokes("cmd-2");
		shown.place("commit 0");
	}
}
