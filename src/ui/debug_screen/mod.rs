mod changes;
mod events;
mod gallery;
mod home;
mod notices;
mod practice;
mod questions;
pub mod samples;

pub use home::Home;

use {
	super::{CloseWindow, Gooey, gh_warning::GhWarning, main_window::MainWindow, session::Session},
	crate::vcs::Tool,
	changes::ChangesPage,
	events::Events,
	gallery::{Controls, Drawings, Fields, Lists, Looks, Parts},
	gpui::{
		AnyView, App, AppContext, Bounds, Context, Div, Entity, FocusHandle, FontWeight, Global, IntoElement,
		ParentElement, Render, SharedString, Styled, TitlebarOptions, Window, WindowBounds, WindowOptions, actions, div,
		point, prelude::*, px, size,
	},
	gpui_base::{ReduceMotionPreference, set_reduce_motion_preference},
	gpui_component::{
		ActiveTheme, Icon, IndexPath, Selectable, Sizable, StyledExt, Theme, ThemeMode,
		button::{Button, ButtonVariants},
		checkbox::Checkbox,
		h_flex,
		scroll::ScrollableElement,
		searchable_list::{SearchableListItem, SearchableVec},
		select::SelectState,
		v_flex,
	},
	gpui_kit_assets::IconName,
	notices::Notices,
	practice::Practice,
	questions::Questions,
	std::{env, time::Duration},
};

actions!(gooey, [ShowDebugScreen]);

/// one page of the window, whose view is made anew each time it is shown
struct Page {
	group: &'static str,
	label: &'static str,
	icon: IconName,
	/// whether it looks another way in a repository of jj
	differs: bool,
	open: fn(&Gooey, &mut Window, &mut App) -> AnyView,
}

/// a page that keeps nothing itself, because its parts do
struct Plain {
	gooey: Gooey,
	draw: fn(&Gooey, &mut Window, &mut App) -> Div,
}

impl Plain {
	fn open(gooey: &Gooey, draw: fn(&Gooey, &mut Window, &mut App) -> Div, cx: &mut App) -> AnyView {
		let gooey = gooey.clone();
		cx.new(|_| Self { gooey, draw }).into()
	}
}

impl Render for Plain {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		(self.draw)(&self.gooey, window, cx)
	}
}

/// one of many samples to choose from, by its place among them
#[derive(Clone)]
struct Choice {
	title: SharedString,
	place: usize,
}

impl SearchableListItem for Choice {
	type Value = usize;

	fn title(&self) -> SharedString {
		self.title.clone()
	}

	fn value(&self) -> &usize {
		&self.place
	}
}

type Picker = Entity<SelectState<SearchableVec<Choice>>>;

/// what the last click here came to, which stands at the foot of the window
struct Said(SharedString);

impl Global for Said {}

/// the look that i picked here, and nothing while the system decides
#[derive(Clone, Copy, PartialEq, Eq)]
struct Look(Option<ThemeMode>);

impl Global for Look {}

/// the tool whose repositories the gallery looks as if it were in
struct Like(Tool);

impl Global for Like {}

/// a second window that makes up whatever can happen in the app, and shows every part of the interface to play with
pub struct DebugWindow {
	gooey: Gooey,
	shown: usize,
	content: AnyView,
	focus: FocusHandle,
}

impl DebugWindow {
	const EVENTS: &'static str = "Events";
	const GALLERY: &'static str = "Gallery";
	const SIZE: [f32; 2] = [860., 760.];

	/// a new page needs its line here and a file with its view
	const PAGES: &'static [Page] = &[
		Page {
			group: Self::EVENTS,
			label: "Practice Repositories",
			icon: IconName::FolderGit2,
			differs: false,
			open: |gooey, _, cx| Plain::open(gooey, Practice::page, cx),
		},
		Page {
			group: Self::EVENTS,
			label: "Git Actions",
			icon: IconName::GitCommitHorizontal,
			differs: false,
			open: |_, window, cx| cx.new(|cx| ChangesPage::new(window, cx)).into(),
		},
		Page {
			group: Self::EVENTS,
			label: "Questions",
			icon: IconName::Info,
			differs: false,
			open: |gooey, _, cx| Plain::open(gooey, Questions::page, cx),
		},
		Page {
			group: Self::EVENTS,
			label: "Activities",
			icon: IconName::ScrollText,
			differs: false,
			open: |gooey, _, cx| Plain::open(gooey, Events::activities, cx),
		},
		Page {
			group: Self::EVENTS,
			label: "Notifications",
			icon: IconName::Bell,
			differs: false,
			open: |gooey, _, cx| Plain::open(gooey, Notices::page, cx),
		},
		Page {
			group: Self::EVENTS,
			label: "Updates and gh",
			icon: IconName::CloudDownload,
			differs: false,
			open: |gooey, _, cx| Plain::open(gooey, Events::updates, cx),
		},
		Page {
			group: Self::EVENTS,
			label: "App States",
			icon: IconName::TriangleAlert,
			differs: false,
			open: |gooey, _, cx| Plain::open(gooey, Events::states, cx),
		},
		Page {
			group: Self::GALLERY,
			label: "Buttons and Ticks",
			icon: IconName::CircleCheck,
			differs: true,
			open: |gooey, _, cx| Plain::open(gooey, Controls::page, cx),
		},
		Page {
			group: Self::GALLERY,
			label: "Fields",
			icon: IconName::Pencil,
			differs: false,
			open: |_, window, cx| cx.new(|cx| Fields::new(window, cx)).into(),
		},
		Page {
			group: Self::GALLERY,
			label: "Rows and Menus",
			icon: IconName::Menu,
			differs: true,
			open: |_, _, cx| cx.new(|_| Lists::default()).into(),
		},
		Page {
			group: Self::GALLERY,
			label: "Diff, Graph, Conflict",
			icon: IconName::GitMerge,
			differs: true,
			open: |_, _, cx| cx.new(Drawings::new).into(),
		},
		Page {
			group: Self::GALLERY,
			label: "Cards, Copy, Progress",
			icon: IconName::Copy,
			differs: false,
			open: |gooey, _, cx| Plain::open(gooey, Parts::page, cx),
		},
		Page {
			group: Self::GALLERY,
			label: "Icons and Colors",
			icon: IconName::Image,
			differs: true,
			open: |gooey, _, cx| Plain::open(gooey, Looks::page, cx),
		},
	];

	/// opens the window when the app starts, with something to try things out in where no folder was named
	pub fn begin(gooey: &Gooey, cx: &mut App) {
		// the home of the debug screen never has a login, which nobody needs to hear on every start
		cx.set_global(GhWarning::Quiet);
		cx.set_global(Look(None));
		let asked = gooey.clone();
		cx.on_action(move |_: &ShowDebugScreen, cx| {
			let gooey = asked.clone();
			cx.defer(move |cx| Self::open(&gooey, cx));
		});
		Self::open(gooey, cx);
		if env::args_os().nth(1).is_none() {
			Practice::ManyChanges.open(gooey, cx);
		}
	}

	/// opens the window, or brings the one that is already open to the front
	fn open(gooey: &Gooey, cx: &mut App) {
		if Gooey::bring_to_front::<Self>(cx) {
			return;
		}
		let size = size(px(Self::SIZE[0]), px(Self::SIZE[1]));
		// at the right edge, so that what happens in the window to work in stays in sight
		let place = match cx.primary_display() {
			Some(display) => {
				let screen = display.bounds();
				Bounds { origin: point(screen.right() - size.width - px(20.), screen.top() + px(60.)), size }
			}
			None => Bounds::centered(None, size, cx),
		};
		let options = WindowOptions {
			window_bounds: Some(WindowBounds::Windowed(place)),
			window_min_size: Some(gpui::size(px(640.), px(400.))),
			titlebar: Some(TitlebarOptions { title: Some("Debug Screen".into()), ..TitlebarOptions::default() }),
			..WindowOptions::default()
		};
		let gooey = gooey.clone();
		Gooey::open_window(options, Self::color, cx, move |window, cx| cx.new(|cx| Self::new(gooey, window, cx))).detach();
	}

	/// the tool that the gallery shows itself in
	fn tool(cx: &App) -> Tool {
		cx.try_global::<Like>().map_or_else(Tool::default, |like| like.0)
	}

	/// the tool whose color this window has, where a page without a choice is as the app is without a repository
	fn color(&self, cx: &App) -> Tool {
		if Self::PAGES[self.shown].differs { Self::tool(cx) } else { Tool::default() }
	}

	fn new(gooey: Gooey, window: &mut Window, cx: &mut Context<Self>) -> Self {
		// a page that goes away takes the focus with it, and without any focus no shortcut arrives here
		cx.on_focus_lost(window, |this, window, cx| this.focus.focus(window, cx)).detach();
		let focus = cx.focus_handle();
		focus.focus(window, cx);
		let content = (Self::PAGES[0].open)(&gooey, window, cx);
		Self { gooey, shown: 0, content, focus }
	}

	fn show(&mut self, place: usize, window: &mut Window, cx: &mut Context<Self>) {
		if self.shown != place {
			self.content = (Self::PAGES[place].open)(&self.gooey, window, cx);
			self.shown = place;
			cx.notify();
		}
	}

	/// says at the foot of the window what a click came to
	fn say(words: impl Into<SharedString>, cx: &mut App) {
		cx.set_global(Said(words.into()));
		cx.refresh_windows();
	}

	/// does something in the window to work in, which stays where it is, and says so where there is none
	fn in_main_window(cx: &mut App, then: impl FnOnce(&mut MainWindow, &mut Window, &mut Context<MainWindow>)) {
		let done = Gooey::front::<MainWindow>(cx).is_some_and(|(window, main)| {
			window.update(cx, |_, window, cx| main.update(cx, |main, cx| then(main, window, cx))).is_ok()
		});
		if !done {
			Self::say("Open a main window first: click Gooey in the Dock", cx);
		}
	}

	/// the same for the repository that is open there
	fn in_repository(cx: &mut App, then: impl FnOnce(&Entity<Session>, &mut Window, &mut App)) {
		let front = Gooey::front::<MainWindow>(cx);
		let open = front.and_then(|(window, main)| Some((window, main.read(cx).session()?.clone())));
		let done =
			open.is_some_and(|(window, session)| window.update(cx, |_, window, cx| then(&session, window, cx)).is_ok());
		if !done {
			Self::say("Open a repository first, such as one of the practice repositories", cx);
		}
	}

	/// a list of samples to choose from, where the first one is chosen at first
	fn picker(titles: impl IntoIterator<Item = String>, window: &mut Window, cx: &mut App) -> Picker {
		let choices = titles.into_iter().enumerate();
		let choices = choices.map(|(place, title)| Choice { title: title.into(), place }).collect::<Vec<_>>();
		cx.new(|cx| SelectState::new(SearchableVec::new(choices), Some(IndexPath::new(0)), window, cx).searchable(true))
	}

	fn picked(picker: &Picker, cx: &App) -> usize {
		picker.read(cx).selected_value().copied().unwrap_or_default()
	}

	/// a part of a page under its heading, whose buttons are told from those of the others by it
	fn section(title: &'static str, about: &'static str, cx: &App) -> gpui::Stateful<Div> {
		let about = (!about.is_empty()).then(|| div().text_xs().text_color(cx.theme().muted_foreground).child(about));
		let heading = v_flex().gap_0p5().child(div().font_semibold().child(title)).children(about);
		v_flex().id(title).w_full().gap_2().pb_6().child(heading)
	}

	/// a button with what it does beside it
	fn line(button: impl IntoElement, about: impl IntoElement, cx: &App) -> Div {
		let about = div().flex_1().min_w_0().text_xs().text_color(cx.theme().muted_foreground).child(about);
		h_flex().gap_3().child(div().flex_none().w(px(200.)).child(button)).child(about)
	}

	/// things beside each other that go on in the next line where there is no more room
	fn wrapped() -> Div {
		h_flex().flex_wrap().gap_2()
	}

	fn button(label: impl Into<SharedString>, click: impl Fn(&mut Window, &mut App) + 'static) -> Button {
		let label = label.into();
		Button::new(label.clone()).label(label).small().on_click(move |_, window, cx| click(window, cx))
	}

	fn pages(&self, cx: &Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let mut group = "";
		let rows = Self::PAGES.iter().enumerate().flat_map(|(place, page)| {
			let heading = (page.group != group).then(|| {
				let heading = div().px_2().pt_3().pb_1().text_xs().font_weight(FontWeight::SEMIBOLD);
				heading.text_color(theme.muted_foreground).child(page.group).into_any_element()
			});
			group = page.group;
			let words = h_flex().w_full().gap_2().child(Icon::new(page.icon).small()).child(page.label);
			let row = Button::new(page.label)
				.accessibility_label(page.label)
				.custom(Gooey::quiet(cx))
				.small()
				.w_full()
				.selected(place == self.shown)
				.child(words)
				.on_click(cx.listener(move |this, _, window, cx| this.show(place, window, cx)));
			heading.into_iter().chain([row.into_any_element()])
		});
		v_flex()
			.flex_none()
			.w(px(200.))
			.h_full()
			.px_2()
			.gap_0p5()
			.bg(theme.sidebar)
			.text_color(theme.sidebar_foreground)
			.border_r_1()
			.border_color(theme.sidebar_border)
			.children(rows)
	}

	/// how the whole app looks, which is the first thing to check about every part of it
	fn looks(&self, cx: &Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let picked = cx.try_global::<Look>().and_then(|look| look.0);
		let looks = [("System", None), ("Light", Some(ThemeMode::Light)), ("Dark", Some(ThemeMode::Dark))];
		let looks = looks.map(|(label, mode)| {
			Button::new(label).label(label).custom(Gooey::quiet(cx)).xsmall().selected(picked == mode).on_click(
				move |_, _, cx| {
					cx.set_global(Look(mode));
					match mode {
						Some(mode) => Theme::change(mode, None, cx),
						None => Theme::sync_system_appearance(None, cx),
					}
					cx.refresh_windows();
				},
			)
		});
		let tools = Self::PAGES[self.shown].differs.then(|| {
			let tools = [("Git", Tool::Git), ("Jujutsu", Tool::Jj)].map(|(label, tool)| {
				Button::new(label)
					.debug_selector(move || format!("like {label}"))
					.label(label)
					.custom(Gooey::quiet(cx))
					.xsmall()
					.selected(Self::tool(cx) == tool)
					.on_click(cx.listener(move |_, _, _, cx| {
						cx.set_global(Like(tool));
						// the color comes with the window being told, and the page is a view of its own
						cx.notify();
						cx.refresh_windows();
					}))
			});
			h_flex().gap_1().ml_2().pl_3().border_l_1().border_color(theme.border).children(tools)
		});
		let still = Checkbox::new("reduce-motion").label("Reduce motion").small().checked(cx.reduce_motion()).on_click(
			|is_still: &bool, _, cx| {
				let wish = if *is_still { ReduceMotionPreference::Reduce } else { ReduceMotionPreference::Allow };
				set_reduce_motion_preference(wish, cx);
				cx.refresh_windows();
			},
		);
		h_flex()
			.flex_none()
			.gap_1()
			.px_4()
			.py_2()
			.border_b_1()
			.border_color(theme.border)
			.children(looks)
			.children(tools)
			.child(div().flex_1())
			.child(still)
	}
}

impl Render for DebugWindow {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let said = cx.try_global::<Said>().map(|said| said.0.clone());
		let foot = said.map(|said| {
			div()
				.id("said")
				.flex_none()
				.max_h(px(90.))
				.overflow_y_scroll()
				.px_4()
				.py_2()
				.border_t_1()
				.border_color(theme.border)
				.text_xs()
				.child(said)
		});
		let content = v_flex().size_full().overflow_y_scrollbar().child(div().p_4().child(self.content.clone()));
		let right = v_flex()
			.flex_1()
			.min_w_0()
			.h_full()
			.child(self.looks(cx))
			// a page of its own for each, so that one doesn't open as far down as the one before
			.child(div().id(self.shown).flex_1().min_h_0().child(content))
			.children(foot);
		h_flex()
			.key_context("DebugWindow")
			.track_focus(&self.focus)
			.on_action(|_: &CloseWindow, window, _| window.remove_window())
			.size_full()
			.items_start()
			.bg(theme.background)
			.text_color(theme.foreground)
			.child(self.pages(cx))
			.child(right)
	}
}

impl DebugWindow {
	/// long enough to see it, and to click its stop button
	const MOMENT: Duration = Duration::from_secs(3);
}

#[cfg(test)]
mod tests {
	use {
		super::{ChangesPage, DebugWindow},
		crate::{
			sandbox::Sandbox,
			ui::{Gooey, main_window::MainWindow, preferences::Preferences},
			vcs::Tool,
		},
		gpui::{AppContext, Entity, Modifiers, TestAppContext, VisualTestContext, px, size},
		gpui_component::{ActiveTheme, Root, Theme, ThemeMode},
		std::path::Path,
	};

	impl DebugWindow {
		/// a window to work in with a repository in it, which is there for what the pages do
		pub fn beside_main<'cx>(
			sandbox: &Sandbox,
			folder: &Path,
			app: &'cx mut TestAppContext,
		) -> (Gooey, Entity<MainWindow>, &'cx mut VisualTestContext) {
			app.executor().allow_parking();
			let gooey = Gooey::sandboxed(sandbox);
			app.update(|cx| {
				gpui_component::init(cx);
				Gooey::apply_theme(cx);
				cx.bind_keys(Gooey::keys());
			});
			let (runner, settings) = (gooey.runner.clone(), gooey.settings_file.clone());
			let (folder, mut opened) = (folder.to_path_buf(), None);
			let (_, cx) = app.add_window_view(|window, cx| {
				let main = cx.new(|cx| MainWindow::new(runner, settings, Some(folder), window, cx));
				opened = Some(main.clone());
				Root::new(main, window, cx)
			});
			let main = opened.expect("the view is made with the window");
			Preferences::until(cx, |cx| {
				let session = main.read_with(cx, |main, _| main.session().cloned());
				session.is_some_and(|session| session.read_with(cx, |session, _| session.status.ready().is_some()))
			});
			(gooey, main, cx)
		}
	}

	#[test]
	fn show_test_every_page_is_drawn_in_both_looks() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
		});
		let gooey = Gooey::sandboxed(&sandbox);
		let mut opened = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let debug = cx.new(|cx| DebugWindow::new(gooey, window, cx));
			opened = Some(debug.clone());
			Root::new(debug, window, cx)
		});
		let debug = opened.expect("the view is made with the window");
		// so high that nothing is left out of the drawing
		cx.simulate_resize(size(px(860.), px(9000.)));
		let looks = [ThemeMode::Light, ThemeMode::Dark].map(|mode| [(mode, Tool::Git), (mode, Tool::Jj)]);
		for (mode, tool) in looks.into_iter().flatten() {
			cx.update(|_, cx| {
				Theme::change(mode, None, cx);
				cx.set_global(super::Like(tool));
			});
			for place in 0..DebugWindow::PAGES.len() {
				cx.update(|window, cx| debug.update(cx, |debug, cx| debug.show(place, window, cx)));
				cx.run_until_parked();
				assert_eq!(debug.read_with(cx, |debug, _| debug.shown), place);
			}
		}
	}

	#[test]
	fn color_test_only_pages_that_differ_have_the_choice_and_its_color() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
		});
		let gooey = Gooey::sandboxed(&sandbox);
		app.update(|cx| DebugWindow::open(&gooey, cx));
		app.run_until_parked();
		let (window, debug) = app.update(|cx| Gooey::front::<DebugWindow>(cx)).expect("the window");
		window.update(&mut app, |_, window, _| window.activate_window()).expect("it is open");
		let cx = &mut VisualTestContext::from_window(window, &app);
		let shows = |label: &str, cx: &mut VisualTestContext| {
			let place = DebugWindow::PAGES.iter().position(|page| page.label == label).expect("a page");
			cx.update(|window, cx| debug.update(cx, |debug, cx| debug.show(place, window, cx)));
			cx.run_until_parked();
			cx.update(|_, cx| cx.theme().primary)
		};
		let pink = shows("Buttons and Ticks", cx);
		let jj = cx.debug_bounds("like Jujutsu").expect("the choice");
		cx.simulate_click(jj.center(), Modifiers::none());
		let blue = shows("Buttons and Ticks", cx);
		assert_ne!(blue, pink);
		// the choice stays for the next page that has one
		assert_eq!(shows("Fields", cx), pink);
		assert!(cx.debug_bounds("like Jujutsu").is_none());
		assert_eq!(shows("Icons and Colors", cx), blue);
		let git = cx.debug_bounds("like Git").expect("the choice");
		cx.simulate_click(git.center(), Modifiers::none());
		assert_eq!(shows("Icons and Colors", cx), pink);
	}

	#[test]
	fn in_repository_test_a_page_says_so_where_no_repository_is_open() {
		let app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			DebugWindow::in_repository(cx, |_, _, _| panic!("there is none"));
			assert!(cx.global::<super::Said>().0.contains("Open a repository first"));
		});
	}

	#[test]
	fn end_test_first_choice_never_ends_and_every_other_one_does() {
		let mut place = 0;
		assert!(ChangesPage::end(place).is_none());
		while ChangesPage::end(place + 1).is_some() {
			place += 1;
		}
		assert_eq!(place, super::samples::Samples::done().len() + super::samples::Samples::errors().len());
	}
}
