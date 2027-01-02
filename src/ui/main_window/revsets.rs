use {
	super::{MainWindow, Open, Section, SidebarRow},
	crate::{
		jj::{self, Revset, Revsets},
		ui::{
			Gooey,
			history::RevsetWanted,
			open_menu::OpenMenu,
			revset_view::RevsetView,
			row_menu::{Outline, RowMenu},
			screen::{Screen, Topic},
			session::Session,
			sidebar::Mark,
		},
		vcs::Failure,
	},
	gpui::{AnyElement, App, Context, Entity, SharedString, WeakEntity, Window, div, prelude::*},
	gpui_component::menu::{PopupMenu, PopupMenuItem},
	gpui_kit_assets::IconName,
};

/// what can be done with the revsets below the history in the sidebar
impl MainWindow {
	const NEW: &'static str = "New Revset";
	/// how much of a revset a hint and a question show, because one can be as long as a page
	const IN_SIGHT: usize = 200;

	/// a revset, where a click shows what it finds
	pub(super) fn revset_row(&self, index: usize, revset: &Revset, open: &Open, cx: &Context<Self>) -> AnyElement {
		let session = open.session.read(cx);
		let revsets = session.revsets.as_ref();
		let is_default = revsets.is_some_and(|revsets| revsets.is_default(revset));
		let label = SharedString::from(revset.label().to_owned());
		let clicked = revset.clone();
		let drawn = SidebarRow {
			group: "Revsets",
			index,
			depth: Some(0),
			open: None,
			label: label.clone(),
			icon: IconName::List,
			marks: Vec::from_iter(is_default.then_some(Mark::Default)),
			sign: None,
			arrives: false,
			selected: self.is_revset_lit(revset, open, cx),
			on_click: Some(Box::new(cx.listener(move |this, _, window, cx| this.show_revset(&clicked, window, cx)))),
			drags: None,
			takes: None,
		};
		let drawn = div().id(index).tooltip(OpenMenu::hint(Self::in_sight(&revset.text))).child(drawn);
		let can_be_default = !is_default && revsets.is_some_and(|revsets| revsets.log_is_mine);
		let (main, revset) = (cx.weak_entity(), revset.clone());
		RowMenu::new(drawn, format!("Revsets/{label}"), Outline::Sidebar, move |menu, _, _| {
			Self::revset_menu(menu, &revset, is_default, can_be_default, &main)
		})
		.into_any_element()
	}

	/// what stands in a repository or comes from the system is not the app's to write, so it has no entry for that
	fn revset_menu(
		menu: PopupMenu,
		revset: &Revset,
		is_default: bool,
		can_be_default: bool,
		main: &WeakEntity<Self>,
	) -> PopupMenu {
		let entry = |label: &'static str, act: fn(&mut Self, &Revset, &mut Window, &mut Context<Self>)| {
			let (main, revset) = (main.clone(), revset.clone());
			PopupMenuItem::new(label).on_click(move |_, window, cx| {
				// the window may be closed by now
				main.update(cx, |this, cx| act(this, &revset, window, cx)).ok();
			})
		};
		let can_edit = revset.is_mine || revset.name.is_none();
		let can_remove = revset.is_mine && revset.name.is_some() && !is_default;
		menu
			.when(can_edit, |menu| {
				menu.item(entry("Edit\u{2026}", |this, revset, window, cx| this.write_revset(Some(revset.clone()), window, cx)))
			})
			.when(can_be_default, |menu| menu.item(entry("Make Default", Self::ask_for_default)))
			.when(can_remove, |menu| {
				let menu = if can_edit || can_be_default { menu.separator() } else { menu };
				menu.item(entry("Remove", Self::ask_to_remove_revset))
			})
	}

	/// the row below the revsets that leads to a new one
	pub(super) fn new_revset_row(&self, index: usize, open: &Open, cx: &Context<Self>) -> AnyElement {
		SidebarRow {
			group: "Revsets",
			index,
			depth: Some(0),
			open: None,
			label: Self::NEW.into(),
			icon: IconName::Plus,
			marks: Vec::new(),
			sign: None,
			arrives: false,
			selected: open.related.read(cx).picked.is_none()
				&& matches!(&open.screen, Some((Screen::Revset(view), _)) if view.read(cx).before().is_none()),
			on_click: Some(Box::new(cx.listener(|this, _, window, cx| this.write_revset(None, window, cx)))),
			drags: None,
			takes: None,
		}
		.into_any_element()
	}

	/// the row of what is edited or else of what the history shows
	fn is_revset_lit(&self, revset: &Revset, open: &Open, cx: &App) -> bool {
		if open.related.read(cx).picked.is_some() {
			return false;
		}
		if let Some((screen, _)) = &open.screen {
			let Screen::Revset(view) = screen else {
				return false;
			};
			return view.read(cx).before().is_some_and(|before| before.name == revset.name);
		}
		self.section == Section::History && open.history.read(cx).revset(cx) == Some(revset.name.as_deref())
	}

	/// whether the row of a revset is lit in place of the one of the history
	pub(super) fn is_any_revset_lit(&self, open: &Open, cx: &App) -> bool {
		let revsets = open.session.read(cx).revsets.as_ref();
		revsets.is_some_and(|revsets| revsets.all.iter().any(|revset| self.is_revset_lit(revset, open, cx)))
	}

	pub(super) fn show_revset(&mut self, revset: &Revset, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			open.history.update(cx, |history, cx| history.show_revset(revset, window, cx));
			self.bring(Section::History, window, cx);
		}
	}

	#[cfg(test)]
	pub fn revset_view(&self) -> Option<Entity<RevsetView>> {
		match self.screen()? {
			Screen::Revset(view) => Some(view),
			_ => None,
		}
	}

	/// shows the view for a new revset, or for one that is to be changed
	fn write_revset(&mut self, before: Option<Revset>, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let people = open.history.read(cx).authors();
			self.show_screen(Topic::Revset { before, people }, window, cx);
		}
	}

	/// the history shows an error of a revset, from where i can go and correct it
	pub(super) fn revset_wanted(
		&mut self,
		RevsetWanted(name): &RevsetWanted,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		let revsets = self.ready().and_then(|open| open.session.read(cx).revsets.as_ref());
		if let Some(revset) = revsets.and_then(|revsets| revsets.find(name.as_deref())).cloned() {
			self.write_revset(Some(revset), window, cx);
		}
	}

	fn in_sight(text: &str) -> SharedString {
		match text.char_indices().nth(Self::IN_SIGHT) {
			Some((end, _)) => format!("{}\u{2026}", &text[..end]).into(),
			None => String::from(text).into(),
		}
	}

	/// a log that i wrote into the settings myself has no name and would be lost, so that needs a question
	fn ask_for_default(&mut self, revset: &Revset, window: &mut Window, cx: &mut Context<Self>) {
		let Some(open) = self.ready() else {
			return;
		};
		let revsets = open.session.read(cx).revsets.as_ref();
		let replaced = revsets.and_then(Revsets::log_of_its_own).map(Self::in_sight);
		let (session, name) = (open.session.clone(), revset.name.clone());
		let make = move |cx: &mut App| {
			let name = name.clone();
			Self::write_settings(&session, cx, async move |jj| jj.make_default(name.as_deref()).await);
		};
		let Some(replaced) = replaced else {
			return make(cx);
		};
		let words = format!(
			"Your jj settings have a log of their own, which has no name: {replaced}\n\n{} takes its place, here and in \
			 Terminal. Gooey can't bring the old one back.",
			revset.label()
		);
		Gooey::ask_for_good("Replace Your Log", "Replace", words, false, window, cx, move |_, cx| make(cx));
	}

	fn ask_to_remove_revset(&mut self, revset: &Revset, window: &mut Window, cx: &mut Context<Self>) {
		let Some(open) = self.ready() else {
			return;
		};
		let label = revset.label();
		let users = open.session.read(cx).revsets.as_ref().map(|revsets| revsets.users_of(label)).unwrap_or_default();
		let broken = RevsetView::broken(label, &users).map(|broken| format!("\n\n{broken}")).unwrap_or_default();
		let words = format!(
			"{label} goes from your jj settings, so it's gone in Terminal and in your other repositories too. Your \
			 changes stay as they are.\n\nIt stands for: {}{broken}",
			Self::in_sight(&revset.text)
		);
		let (session, revset) = (open.session.clone(), revset.clone());
		Gooey::ask_for_good("Remove Revset", "Remove", words, false, window, cx, move |_, cx| {
			let revset = revset.clone();
			Self::write_settings(&session, cx, async move |jj| jj.remove_revset(&revset).await);
		});
	}

	/// writes the settings of jj in the background, where it also goes on when the window closes
	fn write_settings(
		session: &Entity<Session>,
		cx: &mut App,
		write: impl AsyncFnOnce(jj::Repository) -> Result<Revsets, Failure> + 'static,
	) {
		let Some(repository) = session.read(cx).repository.jj().cloned() else {
			return;
		};
		let session = session.clone();
		cx.spawn(async move |cx| {
			let written = write(repository).await;
			session.update(cx, |session, cx| match written {
				Ok(revsets) => session.take_revsets(revsets, cx),
				Err(failure) => session.report_failure(failure, cx),
			});
		})
		.detach();
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			sandbox::Sandbox,
			ui::{main_window::Shown, revset_view::RevsetView},
		},
		gpui::{Entity, Modifiers, TestAppContext},
		std::path::{Path, PathBuf},
	};

	impl Shown<'_> {
		fn click_on(&mut self, selector: &'static str) {
			self.click(selector, Modifiers::none());
		}

		fn revset_view(&mut self) -> Option<Entity<RevsetView>> {
			self.main.read_with(self.cx, |main, _| main.revset_view())
		}

		/// the revsets in the order of the sidebar, with a star in front of the default and a bar around the lit one
		fn revsets(&mut self) -> Vec<String> {
			self.cx.run_until_parked();
			self.main.read_with(self.cx, |main, cx| {
				let open = main.ready().expect("open");
				let revsets = open.session.read(cx).revsets.as_ref().expect("revsets");
				let rows = revsets.all.iter().map(|revset| {
					let star = if revsets.is_default(revset) { "*" } else { "" };
					let bar = if main.is_revset_lit(revset, open, cx) { "|" } else { "" };
					format!("{bar}{star}{}{bar}", revset.label())
				});
				rows.collect()
			})
		}

		/// the words of the changes in the history, and what it says instead
		fn history_says(&mut self) -> (Vec<String>, Option<String>) {
			self.main.read_with(self.cx, |main, cx| main.ready().expect("open").history.read(cx).told())
		}

		#[track_caller]
		fn until_history(&mut self, expected: &[&str]) {
			self.until("the history", |shown| (shown.history_says().0 == expected).then_some(()));
		}

		/// lets the pause after the last key go by and waits for what jj says
		fn checked(&mut self) -> Entity<RevsetView> {
			let view = self.revset_view().expect("the view");
			self.cx.executor().advance_clock(RevsetView::PAUSE);
			self.until("looked", |shown| view.read_with(shown.cx, |view, _| (!view.is_looking()).then_some(())));
			view
		}

		fn typed_revset(&mut self, view: &Entity<RevsetView>) -> String {
			view.read_with(self.cx, |view, cx| view.typed(cx))
		}
	}

	impl Sandbox {
		/// a change with a bookmark, one above it, and the empty one that is current
		fn with_revsets(&self) -> PathBuf {
			let folder = self.jj_repository("clone");
			self.jj_commit(&folder, "one");
			self.jj_commit(&folder, "two");
			self.jj(&folder, &["bookmark", "create", "topic", "--revision=@--"]);
			folder
		}

		fn revset(&self, folder: &Path, name: &str, text: &str) {
			let repository = self.open_jj(folder);
			smol::block_on(repository.save_revset(None, Some(name), text)).expect("saved");
		}
	}

	#[test]
	fn write_revset_test_new_one_is_typed_checked_and_shown() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.place("heading New Revset");
		shown.cx.simulate_input("my own");
		shown.cx.simulate_keystrokes("tab");
		shown.cx.simulate_input("topi");
		// nothing was asked yet, and the first name goes in with a key
		let view = shown.revset_view().expect("the view");
		view.read_with(shown.cx, |view, _| assert!(view.is_looking()));
		shown.place("suggestion topic");
		shown.cx.simulate_keystrokes("tab");
		assert_eq!(shown.typed_revset(&view), "topic");
		shown.checked();
		assert_eq!(view.read_with(shown.cx, |view, _| view.counted()), "Shows 1 change right now");
		shown.place("found 0");
		shown.click_on("save revset");
		shown.until("closed", |shown| shown.revset_view().is_none().then_some(()));
		assert_eq!(shown.revsets(), ["*Default Log", "|my-own|"]);
		shown.until_history(&["one"]);
		// the history itself leads back to everything
		shown.click_on("Workspace History");
		assert_eq!(shown.revsets(), ["|*Default Log|", "my-own"]);
		shown.until_history(&["(empty) (no description set)", "two", "one", "root()"]);
	}

	#[test]
	fn put_revset_aside_test_half_written_one_waits_until_it_is_saved_or_called_off() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.cx.simulate_keystrokes("tab");
		shown.cx.simulate_input("topic | ");
		shown.click_on("Workspace History");
		assert!(shown.revset_view().is_none());
		shown.click_on("Revsets New Revset");
		let view = shown.revset_view().expect("the view");
		assert_eq!(shown.typed_revset(&view), "topic |");
		shown.click_on("cancel revset");
		shown.until("closed", |shown| shown.revset_view().is_none().then_some(()));
		shown.click_on("Revsets New Revset");
		let view = shown.revset_view().expect("the view");
		assert_eq!(shown.typed_revset(&view), "");
	}

	#[test]
	fn restore_test_what_is_not_saved_outlasts_the_app_until_it_is_called_off() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		sandbox.revset(&folder, "team", "mine()");
		let revset = smol::block_on(sandbox.open_jj(&folder).revsets()).expect("revsets").find(Some("team")).cloned();
		let change = |shown: &mut Shown| {
			shown.main.update_in(shown.cx, |main, window, cx| main.write_revset(revset.clone(), window, cx));
			shown.cx.run_until_parked();
		};
		let drafted = |name| sandbox.drafted(&folder, name);
		{
			let mut app = TestAppContext::single();
			let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
			shown.click_on("Revsets New Revset");
			shown.cx.simulate_input("my own");
			shown.cx.simulate_keystrokes("tab");
			shown.cx.simulate_input("topic |");
			shown.pause();
			shown.until("kept", |_| (drafted("new-revset") == Sandbox::draft("my-own", "topic |")).then_some(()));
			change(&mut shown);
			shown.cx.simulate_keystrokes("end");
			shown.cx.simulate_input(" & x");
			shown.pause();
			shown.until("kept", |_| (drafted("revset-team") == Sandbox::draft("team", "mine() & x")).then_some(()));
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		for (name, text) in [("new-revset", "topic |"), ("revset-team", "mine() & x")] {
			for is_called_off in [false, true] {
				match name {
					"new-revset" => shown.click_on("Revsets New Revset"),
					_ => change(&mut shown),
				}
				let view = shown.checked();
				let expected = match (is_called_off, name) {
					(false, _) => text,
					(true, "new-revset") => "",
					(true, _) => "mine()",
				};
				shown.until(name, |shown| (shown.typed_revset(&view) == expected).then_some(()));
				shown.click_on("cancel revset");
				shown.until("called off", |_| (drafted(name) == Default::default()).then_some(()));
			}
		}
	}

	#[test]
	fn write_revset_test_refused_text_stays_and_cannot_be_saved_over_another_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		sandbox.revset(&folder, "taken", "@");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.place("heading New Revset");
		shown.cx.simulate_input("taken");
		shown.place("wrong name");
		shown.cx.simulate_input("2");
		shown.cx.simulate_keystrokes("tab");
		shown.cx.simulate_input("nosuch | @");
		let view = shown.checked();
		shown.place("jj refuses");
		shown.click_on("save revset");
		shown.until("refused", |shown| view.read_with(shown.cx, |view, _| (!view.is_saving()).then_some(())));
		assert_eq!(
			(shown.typed_revset(&view), shown.revsets()),
			(String::from("nosuch | @"), vec![String::from("*Default Log"), String::from("taken"),])
		);
		// a name that a bookmark has is allowed, with a word about what it does
		view.update_in(shown.cx, |view, window, cx| view.rename("topic", window, cx));
		shown.place("name warning");
		shown.click_on("cancel revset");
		assert!(shown.revset_view().is_none());
	}

	#[test]
	fn write_revset_test_only_the_last_text_counts_and_only_after_a_pause() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.place("heading New Revset");
		let view = shown.revset_view().expect("the view");
		view.update_in(shown.cx, |view, window, cx| view.rewrite("nosuch", window, cx));
		shown.cx.executor().advance_clock(RevsetView::PAUSE / 2);
		view.update_in(shown.cx, |view, window, cx| view.rewrite("all()", window, cx));
		shown.cx.executor().advance_clock(RevsetView::PAUSE / 2);
		shown.cx.run_until_parked();
		view.read_with(shown.cx, |view, _| assert!(view.is_looking()));
		shown.checked();
		assert_eq!(view.read_with(shown.cx, |view, _| view.counted()), "Shows 4 changes right now");
		// what the repository becomes is counted too
		sandbox.jj(&folder, &["new"]);
		shown.settle();
		shown.until("counted anew", |shown| {
			shown.cx.executor().advance_clock(RevsetView::PAUSE);
			view.read_with(shown.cx, |view, _| (view.counted() == "Shows 5 changes right now").then_some(()))
		});
	}

	#[test]
	fn revset_menu_test_default_moves_and_a_removed_one_is_asked_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		sandbox.revset(&folder, "single", "topic");
		sandbox.revset(&folder, "user", "single | @");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets single");
		shown.until_history(&["one"]);
		assert_eq!(shown.revsets(), ["*Default Log", "|single|", "user"]);
		// edit, make default and remove
		shown.open_menu("Revsets single");
		shown.cx.simulate_keystrokes("down down enter");
		shown.until("the default", |shown| (shown.revsets()[1] == "|*single|").then_some(()));
		shown.click_on("Workspace History");
		shown.until_history(&["one"]);
		assert_eq!(shown.revsets(), ["Default Log", "|*single|", "user"]);
		// the default one has no entry to remove it, so the last one is the one to edit it
		shown.open_menu("Revsets single");
		shown.cx.simulate_keystrokes("up enter");
		shown.place("heading Edit Revset");
		shown.click_on("cancel revset");
		shown.open_menu("Revsets Default Log");
		shown.cx.simulate_keystrokes("down down enter");
		shown.until("the default", |shown| (shown.revsets()[0] == "|*Default Log|").then_some(()));
		shown.open_menu("Revsets single");
		shown.cx.simulate_keystrokes("up enter");
		assert!(shown.asks());
		assert_eq!(shown.revsets().len(), 3);
		shown.place(
			"question single goes from your jj settings, so it's gone in Terminal and in your other repositories too. \
			 Your changes stay as they are.\n\nIt stands for: topic\n\nuser uses single and won't work without it.",
		);
		shown.click_on("clear-entries");
		shown.until("gone", |shown| (shown.revsets() == ["|*Default Log|", "user"]).then_some(()));
	}

	#[test]
	fn revset_wanted_test_one_whose_bookmark_is_gone_stays_with_its_error_and_can_be_corrected() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		sandbox.revset(&folder, "single", "topic");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets single");
		shown.until_history(&["one"]);
		sandbox.jj(&folder, &["bookmark", "delete", "topic"]);
		shown.settle();
		shown.place("edit revset");
		let failure = shown.history_says().1.expect("an error");
		assert!(failure.contains("`topic` doesn't exist"), "{failure}");
		assert_eq!(shown.revsets(), ["*Default Log", "|single|"]);
		shown.click_on("edit revset");
		shown.place("heading Edit Revset");
		let view = shown.checked();
		assert_eq!(shown.typed_revset(&view), "topic");
		view.update_in(shown.cx, |view, window, cx| view.rewrite("none()", window, cx));
		shown.checked();
		shown.click_on("save revset");
		shown.until("closed", |shown| shown.revset_view().is_none().then_some(()));
		shown.until("empty", |shown| (shown.history_says() == (Vec::new(), None)).then_some(()));
	}

	#[test]
	fn lines_test_what_another_window_or_the_terminal_changes_comes_in_with_a_refresh() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		sandbox.revset(&folder, "single", "topic");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets single");
		shown.until_history(&["one"]);
		sandbox.jj(&folder, &["config", "set", "--user", "revset-aliases.single", "topic+"]);
		sandbox.jj(&folder, &["config", "set", "--user", "revset-aliases.another", "@"]);
		shown.settle();
		shown.until_history(&["two"]);
		assert_eq!(shown.revsets(), ["*Default Log", "another", "|single|"]);
		sandbox.jj(&folder, &["config", "unset", "--user", "revset-aliases.single"]);
		shown.settle();
		assert_eq!(shown.revsets(), ["|*Default Log|", "another"]);
		// a log that has no name belongs to none of the rows, and another default asks before it replaces that
		sandbox.jj(&folder, &["config", "set", "--user", "revsets.log", "topic | @"]);
		shown.settle();
		shown.until_history(&["(empty) (no description set)", "one"]);
		assert_eq!(shown.revsets(), ["Default Log", "another"]);
		shown.open_menu("Revsets Default Log");
		shown.cx.simulate_keystrokes("down down enter");
		assert!(shown.asks());
		shown.click_on("clear-entries");
		shown.until("the default", |shown| (shown.revsets()[0] == "|*Default Log|").then_some(()));
	}
	#[test]
	fn insert_test_list_and_keys_write_where_the_cursor_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.click_on("write author");
		let view = shown.revset_view().expect("the view");
		assert_eq!(shown.typed_revset(&view), "author()");
		// the cursor is between the parentheses, where the names of the people fit
		shown.cx.simulate_input("Te");
		shown.place("suggestion Test Author");
		shown.cx.simulate_keystrokes("down enter");
		assert_eq!(shown.typed_revset(&view), "author(\"Test Author\")");
		// the key took the name and did not save
		assert!(shown.revset_view().is_some());
		// what comes next goes behind the function, which takes nothing else
		shown.cx.simulate_input(" & auth");
		shown.place("suggestion author()");
		shown.cx.simulate_keystrokes("tab");
		assert_eq!(shown.typed_revset(&view), "author(\"Test Author\") & author()");
		// what was offered before the field was left is not put in when i am back
		shown.cx.simulate_keystrokes("end");
		shown.cx.simulate_input(" | top");
		shown.place("suggestion topic");
		shown.cx.simulate_keystrokes("escape tab shift-tab tab");
		assert_eq!(shown.typed_revset(&view), "author(\"Test Author\") & author() | top");
	}

	#[test]
	fn follow_test_list_is_there_before_the_first_letter_and_again_inside_of_a_function() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let is_open = |shown: &mut Shown| {
			shown.cx.run_until_parked();
			shown.cx.debug_bounds("suggestions").is_some()
		};
		shown.click_on("Revsets New Revset");
		assert!(!is_open(&mut shown));
		// a field only tells that it has the keys in a window that is in front
		shown.cx.update(|window, _| window.activate_window());
		shown.cx.run_until_parked();
		shown.cx.simulate_keystrokes("tab");
		shown.place("suggestion @");
		// nothing was typed, so the key for the next field stays that until an arrow picks something
		let view = shown.revset_view().expect("the view");
		assert!(shown.cx.debug_bounds("tab takes 0").is_none());
		shown.cx.simulate_keystrokes("down down");
		shown.place("tab takes 1");
		assert!(shown.cx.debug_bounds("tab takes 0").is_none());
		shown.cx.simulate_keystrokes("up enter");
		assert_eq!(shown.typed_revset(&view), "@");
		assert!(!is_open(&mut shown));
		// a function says what goes into it, and the name that is put in ends that
		shown.cx.simulate_input(" | ancestors(");
		shown.place("expects x");
		shown.cx.simulate_input("topi");
		shown.click_on("suggestion topic");
		assert_eq!(shown.typed_revset(&view).trim_end_matches(')'), "@ | ancestors(topic");
		assert!(!is_open(&mut shown));
		// it is back with the cursor, and gone with escape, which does not call off the revset
		shown.cx.simulate_keystrokes("left");
		shown.place("expects x");
		shown.cx.simulate_keystrokes("escape");
		assert!(!is_open(&mut shown));
		assert!(shown.revset_view().is_some());
		shown.cx.simulate_keystrokes("home");
		assert!(!is_open(&mut shown));
	}

	#[test]
	fn writable_test_categories_open_and_close_and_a_search_has_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.click_on("write mine()");
		shown.click_on("category Common");
		assert!(shown.cx.debug_bounds("write mine()").is_none());
		shown.click_on("write x ~ y");
		let view = shown.revset_view().expect("the view");
		assert_eq!(view.read_with(shown.cx, |view, cx| view.text.read(cx).value()), "mine() ~ ");
		shown.place("category State of a Change");
		assert!(shown.cx.debug_bounds("write merges()").is_none());
		let search = view.read_with(shown.cx, |view, _| view.search.clone());
		search.update_in(shown.cx, |input, window, cx| input.replace_all("merge", window, cx));
		shown.place("write merges()");
		shown.place("docs merges()");
		assert!(shown.cx.debug_bounds("category Common").is_none());
	}

	#[test]
	fn said_test_function_without_what_it_needs_is_told_in_plain_words_below_the_error() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		let view = shown.revset_view().expect("the view");
		view.update_in(shown.cx, |view, window, cx| view.rewrite("trunk()..ancestors()", window, cx));
		shown.checked();
		shown.place("jj refuses");
		shown.place("missing");
		view.update_in(shown.cx, |view, window, cx| view.rewrite("nosuch", window, cx));
		shown.checked();
		shown.place("jj refuses");
		assert!(shown.cx.debug_bounds("missing").is_none());
	}

	#[test]
	fn save_test_while_another_repository_shows_is_over_when_i_come_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.cx.simulate_input("mine");
		shown.cx.simulate_keystrokes("tab");
		shown.cx.simulate_input("topic");
		let view = shown.checked();
		view.update_in(shown.cx, |view, window, cx| view.rewrite("topic", window, cx));
		shown.checked();
		shown.click_on("save revset");
		let was_saving = view.read_with(shown.cx, |view, _| view.is_saving());
		shown.open(&sandbox.root().join("beside"));
		shown.until("saved", |_| {
			let known = smol::block_on(sandbox.open_jj(&folder).revsets()).ok()?;
			known.find(Some("mine")).map(|_| ())
		});
		for _ in 0..40 {
			std::thread::sleep(std::time::Duration::from_millis(25));
			shown.cx.run_until_parked();
		}
		shown.open(&folder);
		shown.settle();
		shown.click_on("Revsets New Revset");
		let now = shown.revset_view().expect("the view");
		assert_eq!((was_saving, shown.typed_revset(&now)), (true, String::new()));
	}

	#[test]
	fn resume_test_revset_that_i_come_back_to_has_the_keyboard() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets New Revset");
		shown.cx.simulate_input("abc");
		shown.click_on("Workspace History");
		shown.click_on("Revsets New Revset");
		let has_input = shown.cx.update(gpui_component::WindowExt::has_focused_input);
		assert!(has_input, "no field has the keyboard");
	}

	#[test]
	fn save_test_command_return_makes_no_new_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let current = sandbox.jj_change(&folder, "@");
		shown.click_on("Revsets New Revset");
		shown.cx.simulate_input("abc");
		shown.cx.simulate_keystrokes("cmd-enter");
		shown.settle();
		shown.settle();
		assert_eq!(sandbox.jj_change(&folder, "@"), current);
	}

	#[test]
	fn save_test_revset_that_changed_in_a_terminal_while_i_wrote_can_still_be_saved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_revsets();
		sandbox.revset(&folder, "single", "topic");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click_on("Revsets single");
		shown.main.clone().update_in(shown.cx, |main, window, cx| {
			main.revset_wanted(&crate::ui::history::RevsetWanted(Some(String::from("single"))), window, cx)
		});
		let view = shown.checked();
		view.update_in(shown.cx, |view, window, cx| view.rewrite("topic | @", window, cx));
		sandbox.jj(&folder, &["config", "set", "--user", "revset-aliases.single", "topic+"]);
		shown.settle();
		shown.checked();
		let mut tries = Vec::new();
		for _ in 0..2 {
			shown.click_on("save revset");
			shown.until("saved", |shown| {
				(shown.revset_view().is_none() || view.read_with(shown.cx, |view, _| !view.is_saving())).then_some(())
			});
			shown.settle();
			tries.push(shown.revset_view().is_none());
		}
		// the first one says what happened, and the second one is meant
		assert_eq!(tries, [false, true]);
	}
}
