use {
	gpui::{div, prelude::*, rems},
	gpui_component::{
		Disableable, Icon, Sizable,
		button::Button,
		checkbox::Checkbox,
		h_flex,
		input::Input,
		menu::PopupMenuItem,
		radio::Radio,
		searchable_list::{SearchableListDelegate, SearchableListItem},
		select::Select,
	},
	gpui_kit_assets::IconName,
};

/// what cannot be used right now, which the mouse cursor over it says as well
/// the component library only makes it gray, so nothing in the app is disabled in another way
pub trait Off: Sized {
	fn off(self, is_off: bool) -> Self;
}

macro_rules! off {
	($($element:ty),+) => {
		$(impl Off for $element {
			fn off(self, is_off: bool) -> Self {
				self.disabled(is_off).when(is_off, Styled::cursor_not_allowed)
			}
		})+
	};
}

off!(Button, Checkbox, Radio, Input);

impl<List> Off for Select<List>
where
	List: SearchableListDelegate + 'static,
	<List::Item as SearchableListItem>::Value: PartialEq + Clone,
{
	fn off(self, is_off: bool) -> Self {
		self.disabled(is_off).when(is_off, Styled::cursor_not_allowed)
	}
}

/// an entry of a menu has no style of its own, so one that is off is drawn here, just as the library draws it
impl Off for PopupMenuItem {
	fn off(self, is_off: bool) -> Self {
		if !is_off {
			return self;
		}
		let (icon, label, checked, leads_on) = match self {
			Self::Item { icon, label, checked, .. } => (icon, label, checked, false),
			Self::Submenu { icon, label, .. } => (icon, label, false, true),
			other => return other.disabled(true),
		};
		// the row begins this far in front of the words, and further where they stand behind a tick or an icon
		let before = match icon.is_some() || checked {
			true => 1.5,
			false => 0.5,
		};
		let name = label.clone();
		let entry = Self::element(move |_, _| {
			let selector = label.clone();
			h_flex()
				.flex_1()
				.h(rems(1.625))
				// what the widest menu has room for, so that a long name is cut off in it
				.max_w(rems(30.25 - before))
				.gap_2()
				.justify_between()
				.child(div().min_w_0().truncate().child(label.clone()))
				.children(leads_on.then(|| Icon::new(IconName::ChevronRight).xsmall().flex_none()))
				.child(
					div()
						.debug_selector(move || format!("off {selector}"))
						.absolute()
						.top_0()
						.h_full()
						.left(rems(-before))
						.right(rems(-0.5))
						.cursor_not_allowed(),
				)
		});
		let entry = entry.accessibility_label(name).checked(checked).disabled(true);
		entry.when_some(icon, Self::icon)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Off,
		gpui::{
			AppContext, Context, CursorStyle, Entity, InteractiveElement, IntoElement, ParentElement, Render, Styled,
			TestAppContext, Window, div, px,
		},
		gpui_component::{
			button::Button,
			checkbox::Checkbox,
			input::{Input, InputState},
			menu::{PopupMenu, PopupMenuItem},
			radio::Radio,
		},
		std::{fs, path::PathBuf},
	};

	/// a menu on its own, and a field for the test to make an element of
	struct Shown {
		menu: Entity<PopupMenu>,
		field: Entity<InputState>,
	}

	impl Shown {
		fn new(ticked: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
			let menu = PopupMenu::build(window, cx, |menu, window, cx| {
				let inner = PopupMenu::build(window, cx, |menu, _, _| menu.item(PopupMenuItem::new("Inside")));
				menu
					.item(PopupMenuItem::new("The longest of them all"))
					.item(PopupMenuItem::new("Blame").checked(ticked).off(true))
					.item(PopupMenuItem::submenu("Ignore", inner).off(!ticked))
					.item(PopupMenuItem::new("n".repeat(200)).checked(ticked).off(true))
			});
			Self { menu, field: cx.new(|cx| InputState::new(window, cx)) }
		}
	}

	impl Render for Shown {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div().flex().items_start().child(div().debug_selector(|| String::from("menu")).child(self.menu.clone()))
		}
	}

	#[test]
	fn off_test_only_what_is_off_has_the_cursor_that_says_so() {
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (shown, cx) = app.add_window_view(|window, cx| Shown::new(false, window, cx));
		let field = cx.read(|cx| shown.read(cx).field.clone());
		for (is_off, cursor) in [(true, Some(CursorStyle::OperationNotAllowed)), (false, None)] {
			let cursors = [
				Button::new("button").off(is_off).style().mouse_cursor,
				Checkbox::new("box").off(is_off).style().mouse_cursor,
				Radio::new("radio").off(is_off).style().mouse_cursor,
				Input::new(&field).off(is_off).style().mouse_cursor,
			];
			assert_eq!(cursors, [cursor; 4], "{is_off}");
		}
	}

	#[test]
	fn off_test_cursor_lies_over_the_whole_row_of_a_menu_and_not_beside_it() {
		for ticked in [false, true] {
			let mut app = TestAppContext::single();
			app.update(gpui_component::init);
			let (_, cx) = app.add_window_view(|window, cx| Shown::new(ticked, window, cx));
			cx.run_until_parked();
			let menu = cx.debug_bounds("menu").expect("a menu");
			let long = format!("off {}", "n".repeat(200)).leak();
			let rows = match ticked {
				false => vec!["off Blame", "off Ignore", long],
				true => vec!["off Blame", long],
			};
			for row in rows {
				let place = cx.debug_bounds(row).expect("a row");
				let sides = [place.left() - menu.left(), menu.right() - place.right()];
				// the edge of the menu and the room inside it
				assert!(sides.iter().all(|side| (*side - px(5.)).abs() <= px(1.)), "{ticked} {row}: {sides:?}");
				assert!(place.size.height >= px(26.), "{ticked} {row}: {place:?}");
			}
		}
	}

	#[test]
	fn off_test_nothing_is_disabled_without_the_cursor_that_says_so() {
		let mut folders = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
		let mut offenders = Vec::new();
		while let Some(folder) = folders.pop() {
			for entry in fs::read_dir(&folder).expect("a source folder") {
				let path = entry.expect("an entry").path();
				if path.is_dir() {
					folders.push(path);
				} else if !path.ends_with("ui/off.rs")
					&& fs::read_to_string(&path).expect("a source file").contains(".disabled(")
				{
					offenders.push(path);
				}
			}
		}
		assert_eq!(offenders, Vec::<PathBuf>::new(), "use off, which also changes the cursor");
	}
}
