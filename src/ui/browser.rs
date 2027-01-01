use {
	super::{
		CloseWindow, Find, Gooey, Refresh,
		blame::BlameView,
		file_tree::{FileTree, Picked, Unlisted},
		session::Session,
	},
	crate::vcs::{Commit, Tool},
	gpui::{
		App, AppContext, Bounds, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, SharedString, Styled,
		Subscription, TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px, size,
	},
	gpui_component::{ActiveTheme, ResizableState, h_resizable, resizable_panel},
	std::path::{Path, PathBuf},
};

/// a commit that a blame leads to, which the main window shows in the history
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitWanted(pub String);

impl EventEmitter<CommitWanted> for Session {}

/// the history of one file was asked for, which the main window shows
pub struct FileHistoryWanted(pub PathBuf);

impl EventEmitter<FileHistoryWanted> for Session {}

/// the files of a commit or of the working copy on the left, and the one that is picked on the right
pub struct Browser {
	commit: Option<String>,
	tree: Entity<FileTree>,
	blame: Entity<BlameView>,
	split: Entity<ResizableState>,
	_subscriptions: [Subscription; 2],
}

impl Browser {
	/// shows who changed the lines of a file
	pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let blame = cx.new(|cx| BlameView::new(session.clone(), window, cx));
		Self::beside(blame, session, window, cx)
	}

	/// shows what is in a file, whose menu leads to its blame
	pub fn of_content(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let content = cx.new(|cx| BlameView::of_content(session.clone(), window, cx));
		let browser = Self::beside(content, session, window, cx);
		browser.tree.update(cx, |tree, _| tree.has_menu = true);
		browser
	}

	fn beside(blame: Entity<BlameView>, session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let tree = cx.new(|cx| FileTree::new(session, window, cx));
		Self {
			_subscriptions: [
				cx.subscribe_in(&tree, window, |this, _, picked: &Picked, window, cx| {
					let (commit, name) = (this.commit.clone(), picked.name.clone());
					let (file, words) = (picked.file.clone(), picked.words.clone());
					this.blame.update(cx, |blame, cx| {
						blame.show(commit, name, file, cx);
						if let Some(words) = words {
							blame.find_words(words, window, cx);
						}
					});
				}),
				cx.subscribe(&tree, |this, _, _: &Unlisted, cx| this.blame.update(cx, |blame, cx| blame.clear(cx))),
			],
			commit: None,
			tree,
			blame,
			split: cx.new(|_| ResizableState::default()),
		}
	}

	/// shows a commit, or the working copy without one, with a file of it or with the file that was picked before
	pub fn show(&mut self, commit: Option<String>, file: Option<&Path>, cx: &mut Context<Self>) {
		self.commit = commit.clone();
		self.tree.update(cx, |tree, cx| tree.show(commit, file, cx));
	}

	pub fn focus(&self, window: &mut Window, cx: &mut App) {
		self.tree.update(cx, |tree, cx| tree.focus(window, cx));
	}
}

impl Render for Browser {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let panes = h_resizable("browser")
			.with_state(&self.split)
			.child(resizable_panel().size(px(220.)).size_range(px(120.)..px(600.)).child(self.tree.clone()))
			.child(resizable_panel().child(self.blame.clone()));
		div()
			.key_context("Browser")
			.size_full()
			.on_action(cx.listener(|this, _: &Find, window, cx| this.blame.update(cx, |blame, cx| blame.find(window, cx))))
			.child(panes)
	}
}

/// the window of its own that a blame opens in
pub struct BlameWindow {
	session: Entity<Session>,
	browser: Entity<Browser>,
}

impl BlameWindow {
	pub fn open(session: &Entity<Session>, commit: Option<String>, path: PathBuf, cx: &mut App) {
		let folder = session.read(cx).repository.folder();
		let repository = folder.file_name().unwrap_or_default().to_string_lossy();
		let tool = session.read(cx).repository.tool();
		let place = match &commit {
			Some(commit) => Commit::short(commit),
			None if tool == Tool::Jj => "Working Copy",
			None => "Working Tree",
		};
		let title = SharedString::from(format!("{repository} \u{2013} {} ({place})", tool.blame()));
		let options = WindowOptions {
			window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1100.), px(700.)), cx))),
			window_min_size: Some(size(px(600.), px(300.))),
			titlebar: Some(TitlebarOptions { title: Some(title), ..TitlebarOptions::default() }),
			..WindowOptions::default()
		};
		let session = session.clone();
		// if it can't open there is nothing to say it in, and nothing is lost
		Gooey::open_window(
			options,
			|blame: &Self, cx| blame.session.read(cx).repository.tool(),
			cx,
			move |window, cx| cx.new(|cx| Self::new(session, commit, &path, window, cx)),
		)
		.detach();
	}

	fn new(
		session: Entity<Session>,
		commit: Option<String>,
		path: &Path,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let is_working_copy = commit.is_none();
		let browser = cx.new(|cx| Browser::new(session.clone(), window, cx));
		browser.update(cx, |browser, cx| {
			browser.show(commit, Some(path), cx);
			browser.focus(window, cx);
		});
		// a commit never changes, and the files can have while i was in another window
		if is_working_copy {
			cx.observe_window_activation(window, |this, window, cx| {
				if window.is_window_active() {
					this.session.update(cx, Session::look_again);
				}
			})
			.detach();
		}
		Self { session, browser }
	}
}

impl Render for BlameWindow {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		div()
			.key_context("BlameWindow")
			.size_full()
			.bg(theme.background)
			.text_color(theme.foreground)
			.on_action(|_: &CloseWindow, window, _| window.remove_window())
			.on_action(cx.listener(|this, _: &Refresh, _, cx| this.session.update(cx, Session::refresh_as_asked)))
			.child(self.browser.clone())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{BlameWindow, Browser},
		crate::{
			sandbox::Sandbox,
			ui::{Gooey, file_tree::FileTree, session::Session},
		},
		gpui::{App, AppContext, Entity, Modifiers, TestAppContext, VisualTestContext, px, size},
		gpui_component::Root,
		std::{
			fs,
			path::Path,
			thread,
			time::{Duration, Instant},
		},
	};

	impl BlameWindow {
		pub fn is_blamed(&self, cx: &App) -> bool {
			self.browser.read(cx).blame.read(cx).is_blamed()
		}

		/// the commit that it shows a file of, and the name of that file
		pub fn shows(&self, cx: &App) -> (Option<String>, Option<String>) {
			let browser = self.browser.read(cx);
			let name = browser.blame.read(cx).name().map(String::from);
			(browser.commit.clone(), name)
		}
	}

	impl Browser {
		pub fn commit(&self) -> Option<&str> {
			self.commit.as_deref()
		}

		fn waits_until(view: &Entity<Self>, cx: &mut VisualTestContext, is_there: impl Fn(&Self, &App) -> bool) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if view.read_with(cx, |view, cx| is_there(view, cx)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "never there");
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[test]
	fn show_test_keys_go_from_the_search_field_to_the_file_and_into_its_text() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys", &[("one", b"1\n"), ("two", b"a b a\nb\na\n")]);
		fs::create_dir(folder.join("sub")).expect("a folder");
		sandbox.commit(&folder, "sub/three", "3\n");
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(|cx| {
			gpui_component::init(cx);
			cx.bind_keys(Gooey::keys());
		});
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let mut browser = None;
		let window = cx.open_window(size(px(900.), px(600.)), |window, cx| {
			let view = cx.new(|cx| Browser::new(session, window, cx));
			view.update(cx, |view, cx| {
				view.show(None, Some(Path::new("one")), cx);
				view.focus(window, cx);
			});
			browser = Some(view.clone());
			Root::new(view, window, cx)
		});
		let browser = browser.expect("a view");
		let cx = &mut VisualTestContext::from_window(window.into(), &cx);
		let name = |view: &Browser, cx: &App| view.blame.read(cx).name().map(String::from);
		Browser::waits_until(&browser, cx, |view, cx| name(view, cx).as_deref() == Some("one"));
		// down goes over the closed folder to the file after it
		cx.simulate_keystrokes("down down");
		Browser::waits_until(&browser, cx, |view, cx| name(view, cx).as_deref() == Some("two"));
		Browser::waits_until(&browser, cx, |view, cx| view.blame.read(cx).is_blamed());
		cx.simulate_keystrokes("cmd-f");
		cx.simulate_input("a");
		Browser::waits_until(&browser, cx, |view, cx| view.blame.read(cx).found() == (0, 3));
		// a return goes on and is no letter of the search
		cx.simulate_keystrokes("enter enter shift-enter");
		browser.read_with(cx, |view, cx| {
			assert_eq!(view.blame.read(cx).found(), (1, 3));
		});
	}

	#[test]
	fn show_test_file_found_by_what_it_holds_opens_at_the_first_place_with_the_words() {
		let sandbox = Sandbox::new();
		let long = |line: usize| [vec!["-\n"; line].concat(), String::from("a Wall_Clock\n")].concat();
		let folder = sandbox.committed("held", &[("one", b"1\n")]);
		for (name, line) in [("two", 300), ("three", 200)] {
			fs::write(folder.join(name), long(line)).expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "long");
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(|cx| {
			gpui_component::init(cx);
			cx.bind_keys(Gooey::keys());
		});
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let mut browser = None;
		let window = cx.open_window(size(px(900.), px(600.)), |window, cx| {
			let view = cx.new(|cx| Browser::new(session, window, cx));
			view.update(cx, |view, cx| view.show(None, Some(Path::new("one")), cx));
			browser = Some(view.clone());
			Root::new(view, window, cx)
		});
		let browser = browser.expect("a view");
		let cx = &mut VisualTestContext::from_window(window.into(), &cx);
		Browser::waits_until(&browser, cx, |view, cx| view.blame.read(cx).is_blamed());
		let tree = browser.read_with(cx, |view, _| view.tree.clone());
		tree.update_in(cx, |tree, window, cx| tree.look_for("wall_clock", window, cx));
		FileTree::is_drawn(&tree, cx, &["- In files", "three", "two"]);
		// the heading, then both files in the order of the tree, and back to the first one
		for (row, line) in [("tree 1", "text 200"), ("tree 2", "text 300"), ("tree 1", "text 200")] {
			let place = cx.debug_bounds(row).expect("a row").center();
			cx.simulate_click(place, Modifiers::none());
			Browser::waits_until(&browser, cx, |view, cx| {
				let blame = view.blame.read(cx);
				blame.is_blamed() && blame.goes_to() == line[5..].parse().ok()
			});
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			assert!(cx.debug_bounds(line).is_some(), "{line} is out of sight");
			assert_eq!(browser.read_with(cx, |view, cx| view.blame.read(cx).found()), (0, 1));
		}
	}

	#[test]
	fn show_test_commit_whose_files_can_not_be_read_does_not_show_a_file_of_another_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unreadable", &[("one", b"1\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let browser = cx.update(|window, cx| cx.new(|cx| Browser::new(session, window, cx)));
		browser.update(cx, |view, cx| view.show(Some(commit), Some(Path::new("one")), cx));
		Browser::waits_until(&browser, cx, |view, cx| view.blame.read(cx).is_blamed());
		// a commit whose tree is not here, as in a clone without the trees
		let missing = "1".repeat(40);
		browser.update(cx, |view, cx| view.show(Some(missing.clone()), None, cx));
		let is_refused = || {
			let mut entries = sandbox.entries().into_iter();
			entries.any(|entry| entry.command.contains(&missing) && entry.end.is_some())
		};
		let began = Instant::now();
		while !is_refused() {
			assert!(began.elapsed() < Duration::from_secs(20), "never refused");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		thread::sleep(Duration::from_millis(500));
		cx.run_until_parked();
		assert!(!browser.read_with(cx, |view, cx| view.blame.read(cx).is_blamed()));
	}
}
