use {
	super::file_row::FileRow,
	gpui::{
		App, AppContext, Div, Entity, InteractiveElement, IntoElement, ParentElement, SharedString, Styled, Window, div,
		point, px,
	},
	gpui_component::{
		button::Button,
		h_flex,
		input::{Input, InputState},
	},
};

/// a folder with the button beside it that chooses another one
/// a path that does not fit shows its end, because that is where one folder differs from the next
pub struct FolderField;

impl FolderField {
	/// further than any path is long, which a field cuts down to where its text ends
	const END: f32 = -1_000_000.;

	/// a folder that is chosen and never typed, in a field that takes no typing, so that the path can be selected
	/// and copied whole where only its end shows
	/// the field lives for as long as it is drawn, under a name that no other one in its view has
	pub fn shown(
		id: &'static str,
		folder: Option<SharedString>,
		none: &'static str,
		window: &mut Window,
		cx: &mut App,
	) -> Input {
		let kept = window.use_keyed_state(id, cx, |window, cx| {
			let field = cx.new(|cx| InputState::new(window, cx).placeholder(none));
			(field, None::<SharedString>)
		});
		let (field, shown) = kept.read(cx).clone();
		// only a new folder is written, because the field forgets what is selected in it with every writing
		if shown != folder {
			// a field of one line drops a line feed, a tab and a carriage return without a sign, and the path would
			// name another folder
			let path = folder.as_deref().map(FileRow::one_line).unwrap_or_default();
			let path = path.replace('\t', "\u{21e5}").replace('\r', "\u{240d}");
			Self::fill(&field, path, window, cx);
			kept.update(cx, |kept, _| kept.1 = folder);
		}
		Input::new(&field).readonly(true)
	}

	/// writes a path into a field that is typed in, which would show the start of one that does not fit
	/// once the field is typed in, it follows the caret as every field does
	pub fn fill(field: &Entity<InputState>, path: String, window: &mut Window, cx: &mut App) {
		field.update(cx, |field, cx| {
			field.set_value(path, window, cx);
			field.set_scroll_offset(point(px(Self::END), px(0.)), cx);
		});
	}

	pub fn choose(id: &'static str) -> Button {
		Button::new(id).debug_selector(move || String::from(id)).label("Choose\u{2026}")
	}

	/// the field with its button, which are of one height
	pub fn row(field: impl IntoElement, choose: Button) -> Div {
		let field = div().debug_selector(|| String::from("folder field")).flex_1().min_w_0().child(field);
		h_flex().gap_2().child(field).child(choose)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::FolderField,
		gpui::{
			AppContext, ClipboardItem, Context, Entity, IntoElement, Modifiers, MouseButton, ParentElement, Pixels, Render,
			Styled, TestAppContext, VisualTestContext, Window, div, point, px,
		},
		gpui_component::{
			Root,
			input::{Input, InputState},
		},
	};

	/// a field that is typed in and its button, with less room than a path needs
	struct Narrow {
		field: Entity<InputState>,
	}

	impl Render for Narrow {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let row = FolderField::row(Input::new(&self.field), FolderField::choose("choose"));
			div().w(px(300.)).child(row)
		}
	}

	impl Narrow {
		/// how far the text of the field is moved to the left, once it is drawn
		fn moved(field: &Entity<InputState>, cx: &mut VisualTestContext) -> Pixels {
			cx.run_until_parked();
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			field.read_with(cx, |field, _| field.scroll_offset().x)
		}
	}

	/// a folder that was chosen, with less room than a long path needs
	struct Chosen(&'static str);

	impl Render for Chosen {
		fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
			let shown = FolderField::shown("folder", Some(self.0.into()), "None", window, cx);
			div().w(px(300.)).child(FolderField::row(shown, FolderField::choose("choose")))
		}
	}

	impl Chosen {
		fn in_window(path: &'static str, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			app.update(gpui_component::init);
			let mut chosen = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let view = chosen.insert(cx.new(|_| Self(path))).clone();
				Root::new(view, window, cx)
			});
			cx.run_until_parked();
			(chosen.expect("a view"), cx.clone())
		}

		/// what command-c puts on the clipboard now, and these words where it copies nothing
		fn copied(cx: &mut VisualTestContext) -> Option<String> {
			cx.write_to_clipboard(ClipboardItem::new_string(String::from("nothing")));
			cx.simulate_keystrokes("cmd-c");
			cx.read_from_clipboard().and_then(|copied| copied.text())
		}
	}

	#[test]
	fn shown_test_line_breaks_in_the_name_of_a_folder_do_not_make_the_words_higher_than_their_box() {
		let tall = |path: &'static str| {
			let mut app = TestAppContext::single();
			let (_, mut cx) = Chosen::in_window(path, &mut app);
			cx.debug_bounds("folder field").expect("drawn").size.height
		};
		let plain = tall("/Users/somebody/one two");
		assert!(plain <= px(32.), "{plain:?}");
		assert_eq!(tall("/Users/somebody/\u{5d0}\u{5d1}\u{5d2}/x"), plain);
		assert_eq!(tall("/Users/somebody/one\ntwo\nthree"), plain);
	}

	#[test]
	fn shown_test_path_is_selected_and_copied_whole_where_only_its_end_shows_and_typing_changes_nothing() {
		let long = "/Users/somebody/Sites/project/target/demo/throwaway-feature-with-a-long-name";
		let mut app = TestAppContext::single();
		let (chosen, mut cx) = Chosen::in_window(long, &mut app);
		let cx = &mut cx;
		let field = cx.debug_bounds("folder field").expect("drawn");
		// nothing is selected before a click, and nothing is copied
		assert_eq!(Chosen::copied(cx).as_deref(), Some("nothing"));
		cx.simulate_click(field.center(), Modifiers::none());
		cx.simulate_keystrokes("cmd-a");
		assert_eq!(Chosen::copied(cx).as_deref(), Some(long));
		// the mouse selects what is in sight, which is the end of the path
		let (left, right) =
			(point(field.left() + px(12.), field.center().y), point(field.right() - px(12.), field.center().y));
		cx.simulate_mouse_down(left, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(right, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_up(right, MouseButton::Left, Modifiers::none());
		let dragged = Chosen::copied(cx).expect("text");
		assert!(dragged.len() > 5 && long.ends_with(&dragged), "{dragged:?}");
		assert!(!long.starts_with(&dragged), "{dragged:?}");
		// it is no field to type in, to cut from or to paste into
		cx.simulate_keystrokes("cmd-a");
		cx.simulate_input("typed");
		cx.simulate_keystrokes("backspace cmd-x cmd-v cmd-a");
		assert_eq!(Chosen::copied(cx).as_deref(), Some(long));
		// another folder takes the place of the old one
		chosen.update(cx, |chosen, cx| {
			chosen.0 = "/somewhere/else";
			cx.notify();
		});
		cx.run_until_parked();
		cx.simulate_keystrokes("cmd-a");
		assert_eq!(Chosen::copied(cx).as_deref(), Some("/somewhere/else"));
	}

	#[test]
	fn shown_test_line_feed_in_the_name_of_a_folder_is_never_dropped_without_a_sign() {
		let mut app = TestAppContext::single();
		let (_, mut cx) = Chosen::in_window("/Users/somebody/one\ntwo", &mut app);
		let field = cx.debug_bounds("folder field").expect("drawn");
		cx.simulate_click(field.center(), Modifiers::none());
		cx.simulate_keystrokes("cmd-a");
		// without the sign the copy would name another folder, one that may be there
		assert_eq!(Chosen::copied(&mut cx).as_deref(), Some("/Users/somebody/one\u{21b5}two"));
	}

	#[test]
	fn fill_test_path_that_does_not_fit_shows_its_end_and_a_field_that_is_typed_in_follows_the_caret() {
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let mut field = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let field = field.insert(cx.new(|cx| InputState::new(window, cx)));
			let view = cx.new(|_| Narrow { field: field.clone() });
			Root::new(view, window, cx)
		});
		let field = field.expect("a field");
		let fill = |path: &str, cx: &mut VisualTestContext| {
			cx.update(|window, cx| FolderField::fill(&field, String::from(path), window, cx));
			Narrow::moved(&field, cx)
		};
		assert_eq!(fill("/short", cx), px(0.));
		let long = "/Users/somebody/Sites/project/target/demo/throwaway-feature-with-a-long-name";
		let end = fill(long, cx);
		assert!(end < px(0.), "{end:?}");
		// with the caret at the start the start is in sight, and back at the end it is the same end again
		field.update_in(cx, |field, window, cx| field.focus(window, cx));
		cx.simulate_keystrokes("cmd-left");
		assert_eq!(Narrow::moved(&field, cx), px(0.));
		cx.simulate_keystrokes("cmd-right");
		assert_eq!(Narrow::moved(&field, cx), end);
		// the button is as tall as the field
		let [folder, button] = ["folder field", "choose"].map(|selector| cx.debug_bounds(selector).expect("drawn"));
		assert_eq!((button.top(), button.size.height), (folder.top(), folder.size.height));
	}

	#[test]
	fn shown_test_tab_or_carriage_return_in_the_name_of_a_folder_is_never_dropped_from_the_copy() {
		for path in ["/Users/somebody/one\ttwo", "/Users/somebody/one\rtwo"] {
			let mut app = TestAppContext::single();
			let (_, mut cx) = Chosen::in_window(path, &mut app);
			let field = cx.debug_bounds("folder field").expect("drawn");
			cx.simulate_click(field.center(), Modifiers::none());
			cx.simulate_keystrokes("cmd-a");
			let copied = Chosen::copied(&mut cx);
			// this is another folder, one that may be there
			assert_ne!(copied.as_deref(), Some("/Users/somebody/onetwo"), "{path:?}");
		}
	}
}
