use {
	crate::{
		query::Query,
		repository::{Folder, Listed},
		ui::{Gooey, SelectNext, SelectPrevious, history::History},
	},
	gpui::{
		App, AppContext, Context, Entity, IntoElement, ParentElement, Render, ScrollStrategy, SharedString, Styled,
		Subscription, UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list, white,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable, WindowExt,
		dialog::Confirm,
		h_flex,
		input::{Input, InputEvent, InputState},
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{ops::Range, rc::Rc},
};

/// a small field over the window that finds a repository by some letters of its name
pub struct Quickly {
	/// every repository, the ones that were opened last first
	listed: Vec<Listed>,
	/// the ones that the letters fit to, the closest one first
	found: Vec<Listed>,
	selected: usize,
	letters: Entity<InputState>,
	scroll: UniformListScrollHandle,
	_typed: Subscription,
}

impl Quickly {
	const ROW: f32 = 40.;
	const ROWS_IN_SIGHT: usize = 8;

	pub fn ask(
		listed: Vec<Listed>,
		window: &mut Window,
		cx: &mut App,
		open: impl Fn(&Folder, &mut Window, &mut App) + 'static,
	) {
		let quickly = cx.new(|cx| Self::new(listed, window, cx));
		let open = Rc::new(open);
		let letters = quickly.read(cx).letters.clone();
		window.open_dialog(cx, move |dialog, _, cx| {
			let (asked, open) = (quickly.clone(), open.clone());
			dialog
				.bg(Gooey::sheet(cx))
				.close_button(false)
				.width(px(520.))
				.child(quickly.clone())
				// return stands for the row that is selected, and does nothing where no letters fit
				.on_ok(move |_, window, cx| {
					let quickly = asked.read(cx);
					let folder = quickly.found.get(quickly.selected);
					let folder = folder.map(|listed| listed.folder.clone());
					if let Some(folder) = &folder {
						open(folder, window, cx);
					}
					folder.is_some()
				})
		});
		// only now, because what has the keyboard when the field opens gets it back when it closes
		letters.update(cx, |letters, cx| letters.focus(window, cx));
	}

	fn new(listed: Vec<Listed>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let letters = cx.new(|cx| InputState::new(window, cx).placeholder("Open Quickly"));
		let _typed = cx.subscribe(&letters, |this, letters, event: &InputEvent, cx| {
			if let InputEvent::Change = event {
				let letters = letters.read(cx).value();
				let names = this.listed.iter().map(|listed| &listed.name[..]);
				let found = Query::new(&letters).closest(names).into_iter();
				this.found = found.map(|place| this.listed[place].clone()).collect();
				this.select(0, cx);
			}
		});
		Self { found: listed.clone(), listed, selected: 0, letters, scroll: UniformListScrollHandle::new(), _typed }
	}

	fn select(&mut self, index: usize, cx: &mut Context<Self>) {
		self.selected = index;
		self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
		cx.notify();
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		let next = History::neighbor(Some(self.selected), self.found.len(), forward);
		self.select(next.unwrap_or_default(), cx);
	}

	fn row(&self, index: usize, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
		let listed = self.found.get(index)?;
		let is_selected = index == self.selected;
		let quiet = match is_selected {
			true => white(),
			false => cx.theme().muted_foreground,
		};
		let folder = listed.folder.to_string();
		let names =
			v_flex().flex_1().min_w_0().child(div().truncate().child(SharedString::from(listed.name.clone()))).child(
				div()
					.text_xs()
					.text_color(quiet)
					.overflow_hidden()
					.whitespace_nowrap()
					.text_ellipsis_middle()
					.child(SharedString::from(folder)),
			);
		let row = h_flex()
			.id(index)
			.debug_selector(|| format!("quickly {}", listed.name))
			.h(px(Self::ROW))
			.w_full()
			.px_2()
			.gap_2()
			.rounded_md()
			.when(is_selected, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_selected, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.child(Icon::new(IconName::FolderGit2).small().text_color(quiet))
			.child(names);
		Some(row.on_click(cx.listener(move |this, _, window, cx| {
			this.select(index, cx);
			// the same way as with the key, so that the field closes too
			window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
		})))
	}
}

impl Render for Quickly {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _, cx| {
			let rows = range.map(|index| this.row(index, cx));
			rows.flatten().collect::<Vec<_>>()
		});
		let in_sight = self.found.len().clamp(1, Self::ROWS_IN_SIGHT);
		let list = match self.found.is_empty() {
			true => div().p_2().text_color(cx.theme().muted_foreground).child("No repositories found").into_any_element(),
			false => uniform_list("found", self.found.len(), rows).track_scroll(&self.scroll).size_full().into_any_element(),
		};
		v_flex()
			.key_context("OpenQuickly")
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.gap_2()
			.child(Input::new(&self.letters).prefix(Icon::new(IconName::Search).small()))
			.child(div().h(px(Self::ROW * in_sight as f32)).child(list))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Quickly,
		crate::{
			repository::{Folder, Repositories},
			ui::Gooey,
		},
		gpui::{
			AppContext, Context, FocusHandle, InteractiveElement, IntoElement, Modifiers, Render, TestAppContext,
			VisualTestContext, Window, div,
		},
		gpui_component::{Root, WindowExt},
		std::{cell::RefCell, rc::Rc},
	};

	/// what has the keyboard before the field opens
	struct Behind(FocusHandle);

	impl Render for Behind {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div().track_focus(&self.0)
		}
	}

	#[gpui::test]
	fn ask_test_keys_and_a_click_open_the_row_they_mean_and_no_match_opens_nothing(cx: &mut TestAppContext) {
		cx.update(|cx| {
			gpui_component::init(cx);
			cx.bind_keys(Gooey::keys());
		});
		let before = Rc::new(RefCell::new(None));
		let mut repositories = Repositories::default();
		for name in ["alpha", "beta", "gamma"] {
			repositories.add(Folder::of(format!("/code/{name}")));
		}
		let (_, cx) = cx.add_window_view(|window, cx| {
			let focus = cx.focus_handle();
			focus.focus(window, cx);
			before.replace(Some(focus.clone()));
			Root::new(cx.new(|_| Behind(focus)), window, cx)
		});
		let opened = Rc::new(RefCell::new(None));
		let ask = |cx: &mut VisualTestContext| {
			let (listed, heard) = (repositories.listed().to_vec(), Rc::clone(&opened));
			cx.update(|window, cx| {
				Quickly::ask(listed, window, cx, move |folder, _, _| {
					heard.replace(Some(folder.clone()));
				})
			});
			cx.run_until_parked();
		};
		let is_open = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
		ask(cx);
		cx.simulate_keystrokes("down down up enter");
		assert_eq!(opened.take(), Some(Folder::of("/code/beta")));
		assert!(!is_open(cx));
		ask(cx);
		cx.simulate_input("zz");
		cx.simulate_keystrokes("enter");
		assert_eq!(opened.take(), None);
		assert!(is_open(cx), "there is still something to type");
		cx.simulate_keystrokes("backspace backspace");
		cx.simulate_input("gm");
		cx.simulate_keystrokes("enter");
		assert_eq!(opened.take(), Some(Folder::of("/code/gamma")));
		ask(cx);
		let row = cx.debug_bounds("quickly alpha").expect("a row");
		cx.simulate_click(row.center(), Modifiers::none());
		assert_eq!(opened.take(), Some(Folder::of("/code/alpha")));
		assert!(!is_open(cx));
		ask(cx);
		cx.simulate_keystrokes("escape");
		assert_eq!(opened.take(), None);
		assert!(!is_open(cx));
		let is_back = cx.update(|window, _| {
			let before = before.borrow();
			before.as_ref().is_some_and(|before| before.is_focused(window))
		});
		assert!(is_back, "the keyboard goes back to where it was");
	}
}
