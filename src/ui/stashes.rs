use {
	super::{
		DeleteStash, Gooey, SelectNext, SelectPrevious,
		changeset::Changeset,
		dragged::{DropPlace, Held, HeldLabel, Target},
		history::{History, When},
		question::Question,
		row_menu::{Outline, RowMenu},
		session::{Loaded, Refreshed, Session},
	},
	crate::{
		git::{Repository, Stash, StashedFile},
		query::Query,
		vcs::{FileState, FileStatus},
	},
	gpui::{
		App, AppContext, Context, Entity, FocusHandle, FontWeight, IntoElement, ParentElement, Pixels, Point, Render, Role,
		ScrollStrategy, SharedString, Styled, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, div,
		prelude::*, px, rgb, uniform_list, white,
	},
	gpui_base::ScrollBounce,
	gpui_component::{
		ActiveTheme, Icon, ResizableState, Sizable, h_flex, h_resizable,
		input::{Input, InputEvent, InputState},
		menu::PopupMenuItem,
		resizable_panel,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::tz::TimeZone,
	std::ops::Range,
};

/// a stash as a row of the list
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Listed {
	commit: String,
	/// what was checked out when it was put aside, as far as git's words for the stash say it
	based_on: SharedString,
	pub message: SharedString,
	/// that branch, where the message is mine and doesn't name it itself
	pub branch: Option<SharedString>,
	when: Option<i64>,
}

impl From<Stash> for Listed {
	/// git writes `On main: my words`, or `WIP on main: 1a2b3c4 the last commit` for a stash without any, and by
	/// hand a stash can be stored under anything
	fn from(stash: Stash) -> Self {
		let words = stash.message.to_string_lossy();
		let mine = words.strip_prefix("On ");
		let on = mine.or_else(|| words.strip_prefix("WIP on "));
		let (branch, based_on, message) = match on.and_then(|on| on.split_once(": ")) {
			Some(("(no branch)", message)) => (None, String::from("Based on no branch"), message),
			// no branch has a space in its name, so these are words of another kind
			Some((branch, message)) if !branch.contains(' ') => (Some(branch), format!("Based on {branch}"), message),
			_ => (None, String::new(), &words[..]),
		};
		// the last commit alone would read like words about the stash
		let message = match mine {
			Some(_) => message,
			None => &words,
		};
		Self {
			commit: stash.commit,
			based_on: SharedString::from(based_on),
			message: SharedString::from(String::from(message)),
			branch: branch.filter(|_| mine.is_some()).map(|branch| SharedString::from(String::from(branch))),
			when: stash.when,
		}
	}
}

/// a stash on its way to the working copy, which is also what hangs at the pointer
#[derive(Clone)]
pub struct DraggedStash {
	pub commit: String,
	/// the one file of it that is held, and nothing for all of it
	pub file: Option<StashedFile>,
	/// the message of the stash, or the name of the file
	pub words: SharedString,
	/// where the pointer took hold of the row
	pub place: Point<Pixels>,
}

impl DraggedStash {
	/// what is drawn under the pointer, which took hold of its row at this place
	pub fn held_at(&self, place: Point<Pixels>, window: &Window, cx: &mut App) -> Entity<Self> {
		DropPlace::begin(window, cx);
		cx.new(|_| Self { place, ..self.clone() })
	}

	/// asks about what was dropped on the working copy
	pub fn drop_on(&self, session: &WeakEntity<Session>, window: &mut Window, cx: &mut App) {
		let commit = self.commit.clone();
		match self.file.clone() {
			None => Stashes::ask_to_apply(session, Some(commit), window, cx),
			Some(file) => {
				let question = Question::apply_stashed_file(commit, file);
				Session::ask(session, question, window, cx)
			}
		}
	}
}

impl Render for DraggedStash {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		if !DropPlace::is_drag_of(window, cx) {
			return div();
		}
		let over = DropPlace::take_over(cx).filter(|over| over.target == Target::WorkingCopy);
		DropPlace::light(over, window, cx);
		let icon = match self.file {
			Some(_) => IconName::File,
			None => IconName::Archive,
		};
		let label = HeldLabel { icon, does: None, name: self.words.clone(), hint: None };
		Held::beside_pointer(label, self.place, cx)
	}
}

/// the list of stashes on the left, and the stash that is selected in it on the right
pub struct Stashes {
	session: Entity<Session>,
	changeset: Entity<Changeset>,
	stashes: Loaded<Vec<Listed>>,
	/// the places of the stashes that the search field leaves in the list
	found: Vec<usize>,
	/// what the heading says where no message has the words, and the list has what comes near them
	similar: Option<SharedString>,
	/// the place of the selected stash, because a terminal can store the same commit twice
	selected: Option<usize>,
	words: Entity<InputState>,
	scroll: UniformListScrollHandle,
	split: Entity<ResizableState>,
	focus: FocusHandle,
	/// whether the stashes are on screen, because nothing is read for a list that nobody looks at
	visible: bool,
	reading: Option<Task<()>>,
	_subscriptions: [Subscription; 2],
}

impl Stashes {
	/// two lines of text, as in the history
	const ROW: f32 = 44.;

	pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let words = cx.new(|cx| InputState::new(window, cx).placeholder("Search Stashes"));
		Self {
			_subscriptions: [
				cx.subscribe(&session, |this, _, _: &Refreshed, cx| {
					if this.visible {
						this.read(cx);
					}
				}),
				cx.subscribe(&words, |this, _, event, cx| {
					if matches!(event, InputEvent::Change) {
						this.sift(0, cx);
					}
				}),
			],
			changeset: cx.new(|_| Changeset::of_stashes(session.clone())),
			session,
			stashes: Loaded::Loading,
			found: Vec::new(),
			similar: None,
			selected: None,
			words,
			scroll: UniformListScrollHandle::new(),
			split: cx.new(|_| ResizableState::default()),
			focus: cx.focus_handle(),
			visible: false,
			reading: None,
		}
	}

	/// whether there is anything to put aside, which git refuses while a file is in conflict
	pub fn can_save(session: &Session) -> bool {
		let files = session.files();
		let is_in_conflict = |file: &FileStatus| matches!(file.state, FileState::Conflicted(_));
		!files.is_empty() && !files.iter().any(is_in_conflict)
	}

	pub fn can_apply(session: &Session) -> bool {
		let status = session.status.ready();
		status.is_some_and(|status| status.stashes > 0)
	}

	/// asks which stash is brought back, starting with one that was picked or else with the newest one
	pub fn ask_to_apply(session: &WeakEntity<Session>, picked: Option<String>, window: &mut Window, cx: &mut App) {
		let acting = session.clone();
		let look = |repository: Repository| async move { repository.stashes().await };
		Session::look(session, "Apply Stash", window, cx, look, move |stashes, window, cx| {
			Session::ask(&acting, Question::apply_stash(stashes, picked), window, cx)
		});
	}

	/// the stashes come on screen or leave it, and on screen the list takes the keyboard
	pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
		self.visible = visible;
		if visible {
			self.focus.focus(window, cx);
			self.read(cx);
		} else {
			self.changeset.update(cx, |changeset, cx| changeset.leave_sight(cx));
		}
	}

	/// reads the list again, while the old one stays on screen
	fn read(&mut self, cx: &mut Context<Self>) {
		let Some(repository) = self.session.read(cx).repository.git().cloned() else {
			return;
		};
		self.reading = Some(cx.spawn(async move |this, cx| {
			let read = async move { repository.stashes().await };
			let stashes = cx.background_spawn(read).await;
			// the window may have closed while git was reading
			this
				.update(cx, |this, cx| {
					let row = this.selected_row();
					let selected = this.selected().map(String::from);
					let stashes = stashes.map(|stashes| Vec::from_iter(stashes.into_iter().map(Listed::from)));
					this.stashes = stashes.into();
					// the selected stash stays selected while its place in the list moves
					if this.selected().map(String::from) != selected {
						let mut stashes = this.stashes.ready().into_iter().flatten();
						this.selected = stashes.position(|stash| Some(&stash.commit) == selected.as_ref());
					}
					// the stash after one that is gone takes its place
					this.sift(row.unwrap_or_default(), cx);
				})
				.ok();
		}));
	}

	/// leaves the stashes in the list whose message has every word of the field, and has one of them selected,
	/// where the one in this row stands in for one that is gone
	fn sift(&mut self, row: usize, cx: &mut Context<Self>) {
		let query = Query::new(&self.words.read(cx).value());
		let stashes = self.stashes.ready().into_iter().flatten().enumerate();
		let message = |(_, stash): (usize, &Listed)| String::from(&*stash.message);
		let (found, is_similar) = query.among(stashes, |_| "", message);
		self.found = found.into_iter().map(|(place, _)| place).collect();
		self.similar = is_similar.then(|| query.similar().into());
		if self.selected_row().is_none() {
			let row = row.min(self.found.len().saturating_sub(1));
			self.selected = self.found.get(row).copied();
		}
		self.show_selected(cx);
	}

	/// the stash in a row, and nothing where the list is shorter than when the row was drawn
	fn at(&self, row: usize) -> Option<&Listed> {
		self.stashes.ready()?.get(*self.found.get(row)?)
	}

	/// the commit of the selected stash
	pub fn selected(&self) -> Option<&str> {
		let stash = self.stashes.ready()?.get(self.selected?)?;
		Some(&stash.commit)
	}

	fn selected_row(&self) -> Option<usize> {
		let mut found = self.found.iter();
		found.position(|place| Some(*place) == self.selected)
	}

	fn select(&mut self, row: usize, cx: &mut Context<Self>) {
		if let Some(place) = self.found.get(row) {
			self.selected = Some(*place);
			self.show_selected(cx);
		}
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		if let Some(next) = History::neighbor(self.selected_row(), self.found.len(), forward) {
			self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
			self.select(next, cx);
		}
	}

	fn show_selected(&mut self, cx: &mut Context<Self>) {
		let selected = self.selected().map(String::from);
		self.changeset.update(cx, |changeset, cx| changeset.show(selected, Vec::new(), cx));
		cx.notify();
	}

	fn delete_selected(&mut self, _: &DeleteStash, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(stash) = self.selected_row().and_then(|row| self.at(row)) {
			let question = Question::delete_stash(&stash.commit, &stash.message);
			Session::ask(&self.session.downgrade(), question, window, cx);
		}
	}

	/// the search field for the toolbar, which leaves out what does not match with every letter that is typed
	pub fn search_field(&self) -> Input {
		Input::new(&self.words).small().prefix(Icon::new(IconName::Search).xsmall()).cleanable(true)
	}

	fn row(&self, row: usize, stash: &Listed, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let selected = self.found.get(row) == self.selected.as_ref();
		let quiet = match selected {
			true => white(),
			false => theme.muted_foreground,
		};
		let dragged =
			DraggedStash { commit: stash.commit.clone(), file: None, words: stash.message.clone(), place: Point::default() };
		let made = h_flex()
			.gap_2()
			.text_color(quiet)
			.child(div().flex_1().truncate().child(stash.based_on.clone()))
			.child(div().flex_none().text_xs().child(When::day(stash.when, &TimeZone::system())));
		let (in_menu, session) = (stash.clone(), self.session.downgrade());
		h_flex()
			.id(row)
			.debug_selector(|| format!("stash {row}"))
			.role(Role::ListItem)
			.aria_label(stash.message.clone())
			.h(px(Self::ROW))
			.w_full()
			.px_3()
			.border_b_1()
			.when(selected, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!selected, |row| row.border_color(theme.border).hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.focus.focus(window, cx);
				this.select(row, cx);
			}))
			.on_drag(dragged, |dragged, place, window, cx| dragged.held_at(place, window, cx))
			.child(v_flex().flex_1().min_w_0().gap_0p5().child(made).child(div().truncate().child(stash.message.clone())))
			.map(|row| {
				RowMenu::new(row, in_menu.commit.clone(), Outline::Square, move |menu, _, _| {
					let (applied, applying) = (in_menu.commit.clone(), session.clone());
					let (deleted, deleting) = (in_menu.clone(), session.clone());
					let apply = PopupMenuItem::new("Apply Stash\u{2026}");
					let delete = PopupMenuItem::new("Drop Stash\u{2026}");
					menu
						.item(apply.on_click(move |_, window, cx| Self::ask_to_apply(&applying, Some(applied.clone()), window, cx)))
						.separator()
						.item(delete.on_click(move |_, window, cx| {
							let question = Question::delete_stash(&deleted.commit, &deleted.message);
							Session::ask(&deleting, question, window, cx)
						}))
				})
			})
	}

	fn list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let title = self.similar.clone().unwrap_or("Stashes".into());
		let heading = h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(Icon::new(IconName::Archive).small())
			.child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(title));
		let failure = match &self.stashes {
			Loaded::Failed(error) => Some(error.to_string()),
			Loaded::Loading | Loaded::Ready(_) => None,
		};
		let failure = failure.map(|failure| div().p_3().text_color(theme.danger).child(failure));
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			let rows = range.filter_map(|row| Some(this.row(row, this.at(row)?, cx)));
			rows.collect::<Vec<_>>()
		});
		let count = Gooey::with_room(self.found.len(), Self::ROW);
		let rows = uniform_list("stashes", count, rows).track_scroll(&self.scroll).size_full();
		let list = div()
			.id("stash-list")
			.key_context("Stashes")
			.track_focus(&self.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.on_action(cx.listener(Self::delete_selected))
			.relative()
			.flex_1()
			.min_h_0()
			.child(ScrollBounce::new("bounce", &self.scroll, rows))
			.vertical_scrollbar(&self.scroll);
		v_flex().size_full().border_r_1().border_color(theme.border).child(heading).children(failure).child(list)
	}

	/// the selected stash, and without one a line that says so once the list is read
	fn details(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		if self.selected.is_some() {
			return self.changeset.clone().into_any_element();
		}
		let is_read = !matches!(self.stashes, Loaded::Loading);
		v_flex()
			.size_full()
			.items_center()
			.justify_center()
			.gap_2()
			.text_color(cx.theme().muted_foreground)
			.when(is_read, |pane| pane.child(Icon::new(IconName::Archive).large()).child("No stash selected"))
			.into_any_element()
	}
}

impl Render for Stashes {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		h_resizable("stashes")
			.with_state(&self.split)
			.child(resizable_panel().size(px(320.)).size_range(px(220.)..px(900.)).child(self.list(cx)))
			.child(resizable_panel().size_range(Gooey::DETAILS).child(self.details(cx)))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Changeset, Listed, Stashes},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, Stash},
			sandbox::Sandbox,
			ui::{Gooey, session::Session},
		},
		gpui::{
			AppContext, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, VisualTestContext,
			Window,
		},
		gpui_component::{Root, v_flex},
		std::{
			ffi::OsString,
			fs,
			path::{Path, PathBuf},
			thread,
			time::{Duration, Instant},
		},
	};

	/// the stashes with their search field, which has its place in the toolbar
	struct Pane(Entity<Stashes>);

	impl Render for Pane {
		fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
			let field = self.0.read(cx).search_field();
			v_flex().size_full().child(field).child(self.0.clone())
		}
	}

	impl Stashes {
		fn read_in(sandbox: &Sandbox, folder: &Path) -> Vec<Stash> {
			smol::block_on(sandbox.open(folder).stashes()).expect("a list")
		}

		/// puts a change of the file aside under these words
		fn put_aside(sandbox: &Sandbox, folder: &Path, words: &'static str) {
			fs::write(folder.join("file"), format!("{words}\n")).expect("written");
			sandbox.git(folder, &["stash", "push", "--quiet", words]);
		}

		/// a repository with three stashes and the view that shows them, in a window that answers the keys as the
		/// app does
		fn shown(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<Self>, PathBuf, VisualTestContext) {
			let folder = sandbox.committed("shown", &[("file", b"1\n")]);
			for words in ["--message=Oldest", "--message=in between", "--message=newest"] {
				Self::put_aside(sandbox, &folder, words);
			}
			let (stashes, mut cx) = Self::in_window(sandbox, &folder, app);
			Self::until(&stashes, &mut cx, |stashes| stashes.found.len() == 3);
			(stashes, folder, cx)
		}

		pub fn in_window(sandbox: &Sandbox, folder: &Path, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			app.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			let repository = sandbox.open(folder);
			let mut stashes = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let session = cx.new(|cx| Session::new(repository, cx));
				let shown = cx.new(|cx| Self::new(session, window, cx));
				shown.update(cx, |shown, cx| shown.set_visible(true, window, cx));
				stashes = Some(shown.clone());
				Root::new(cx.new(|_| Pane(shown)), window, cx)
			});
			(stashes.expect("the view is made with the window"), cx.clone())
		}

		pub fn changeset(&self) -> &Entity<Changeset> {
			&self.changeset
		}

		/// lets the app work until something is so, as git runs outside of the clock of the test
		fn until(stashes: &Entity<Self>, cx: &mut VisualTestContext, is_so: impl Fn(&Self) -> bool) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if stashes.read_with(cx, |stashes, _| is_so(stashes)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "it never was");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// whether every refresh reads the list again
		pub fn are_read(&self) -> bool {
			self.visible
		}

		/// the messages in the list, with a mark at the selected one
		pub fn rows(&self) -> Vec<String> {
			let rows = (0..self.found.len()).filter_map(|row| Some((row, self.at(row)?)));
			let rows = rows.map(|(row, stash)| match self.selected_row() == Some(row) {
				true => format!("> {}", stash.message),
				false => stash.message.to_string(),
			});
			rows.collect()
		}
	}

	#[test]
	fn from_test_words_of_git_are_taken_apart_and_any_other_words_stay_whole() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("words", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "feature/On"]);
		Stashes::put_aside(&sandbox, &folder, "--message=fix: the thing: again");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		Stashes::put_aside(&sandbox, &folder, "--message=nowhere");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Stashes::put_aside(&sandbox, &folder, "--quiet");
		let commit = sandbox.text(&folder, &["rev-parse", "--short", "HEAD"]);
		let listed = Stashes::read_in(&sandbox, &folder).into_iter();
		let listed = listed.map(|stash| {
			let listed = Listed::from(stash);
			let branch = listed.branch.map(String::from);
			let told = (listed.based_on.to_string(), listed.message.to_string());
			(told, branch)
		});
		let expected = [
			("Based on main", format!("WIP on main: {commit} start"), None),
			("Based on no branch", String::from("nowhere"), None),
			("Based on feature/On", String::from("fix: the thing: again"), Some("feature/On")),
		];
		let expected =
			expected.map(|(based_on, message, branch)| ((String::from(based_on), message), branch.map(String::from)));
		assert_eq!(listed.collect::<Vec<_>>(), expected);
		// what somebody stored by hand
		for words in ["", "On", "On main", "On the way: home", "WIP", "mine: On main: no"] {
			let listed = Listed::from(Stash { message: OsString::from(words), ..Stash::default() });
			assert_eq!((&listed.based_on[..], &listed.message[..]), ("", words));
			assert_eq!(listed.branch, None);
		}
	}

	#[test]
	fn can_save_test_nothing_to_do_and_a_conflict_leave_the_buttons_off() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("buttons", &[("file", b"1\n")]);
		let mut cx = TestAppContext::single();
		let mut buttons = || {
			let repository = sandbox.open(&folder);
			let session = cx.new(|cx| Session::new(repository, cx));
			let on = |session: &Session| (Stashes::can_save(session), Stashes::can_apply(session));
			// nothing is known yet
			assert_eq!(session.read_with(&cx, |session, _| on(session)), (false, false));
			let began = Instant::now();
			while session.read_with(&cx, |session, _| session.status.ready().is_none()) {
				assert!(began.elapsed() < Duration::from_secs(20), "git never answered");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			session.read_with(&cx, |session, _| on(session))
		};
		assert_eq!(buttons(), (false, false));
		fs::write(folder.join("new"), "untracked\n").expect("written");
		assert_eq!(buttons(), (true, false));
		fs::remove_file(folder.join("new")).expect("removed");
		Stashes::put_aside(&sandbox, &folder, "--message=mine");
		assert_eq!(buttons(), (false, true));
		sandbox.commit(&folder, "file", "theirs\n");
		let stash = Stashes::read_in(&sandbox, &folder).remove(0).commit;
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })));
		assert_eq!(buttons(), (false, true));
	}

	#[test]
	fn sift_test_words_leave_out_what_does_not_match_and_one_stash_is_always_selected() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (stashes, _, mut cx) = Stashes::shown(&sandbox, &mut app);
		let cx = &mut cx;
		let rows = |cx: &mut VisualTestContext| stashes.read_with(cx, |stashes, _| stashes.rows());
		assert_eq!(rows(cx), ["> newest", "in between", "Oldest"]);
		let look_for = |words: &'static str, cx: &mut VisualTestContext| {
			stashes.update_in(cx, |stashes, window, cx| {
				stashes.words.update(cx, |field, cx| {
					field.focus(window, cx);
					field.select_all(window, cx);
				})
			});
			match words {
				"" => cx.simulate_keystrokes("backspace"),
				words => cx.simulate_input(words),
			}
			cx.run_until_parked();
			rows(cx)
		};
		// capitals make no difference, and only the message counts, not the branch
		assert_eq!(look_for("OLD", cx), ["> Oldest"]);
		assert_eq!(look_for("est", cx), ["newest", "> Oldest"]);
		assert_eq!(look_for("main", cx), [""; 0]);
		assert_eq!(look_for("BETWEEN in", cx), ["> in between"]);
		// a typo is looked past where nothing has the words, and the heading says so
		assert_eq!(look_for("betwene", cx), ["> in between"]);
		let title = |cx: &mut VisualTestContext| stashes.read_with(cx, |stashes, _| stashes.similar.clone());
		let similar = "Nothing for \u{201c}betwene\u{201d}, showing similar";
		assert_eq!(title(cx).as_deref(), Some(similar));
		assert_eq!(look_for("", cx), ["newest", "> in between", "Oldest"]);
		assert_eq!(title(cx), None);
	}

	#[test]
	fn select_neighbor_test_commit_that_is_in_the_list_twice_holds_up_no_key() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (stashes, folder, mut cx) = Stashes::shown(&sandbox, &mut app);
		let cx = &mut cx;
		let between = Stashes::read_in(&sandbox, &folder).remove(1).commit;
		let store = ["stash", "store", "--quiet", "--message=again"];
		let store = Invocation::git(Effect::Writes, &folder, &store).hash(&between);
		assert!(sandbox.run(store.expect("a hash")).succeeded());
		let mut read_again = |length: usize| {
			let session = stashes.read_with(cx, |stashes, _| stashes.session.clone());
			session.update(cx, |session, cx| session.refresh(cx));
			Stashes::until(&stashes, cx, |stashes| stashes.found.len() == length);
			stashes.read_with(cx, |stashes, _| stashes.rows())
		};
		// the stash that was selected stays selected below the new one
		assert_eq!(read_again(4), ["again", "> newest", "in between", "Oldest"]);
		for (key, expected) in [
			("up", ["> again", "newest", "in between", "Oldest"]),
			("down", ["again", "> newest", "in between", "Oldest"]),
			("down", ["again", "newest", "> in between", "Oldest"]),
			("down", ["again", "newest", "in between", "> Oldest"]),
			("up", ["again", "newest", "> in between", "Oldest"]),
		] {
			cx.simulate_keystrokes(key);
			let rows = stashes.read_with(cx, |stashes, _| stashes.rows());
			assert_eq!(rows, expected);
		}
	}

	#[test]
	fn delete_selected_test_only_a_yes_deletes_and_the_next_stash_is_selected() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (stashes, folder, mut cx) = Stashes::shown(&sandbox, &mut app);
		let cx = &mut cx;
		let rows = |cx: &mut VisualTestContext| stashes.read_with(cx, |stashes, _| stashes.rows());
		let before = Stashes::read_in(&sandbox, &folder);
		cx.simulate_keystrokes("down backspace");
		cx.run_until_parked();
		cx.simulate_keystrokes("escape");
		cx.run_until_parked();
		assert_eq!(Stashes::read_in(&sandbox, &folder), before);
		assert_eq!(rows(cx), ["newest", "> in between", "Oldest"]);
		for left in [&["newest", "> Oldest"][..], &["> newest"], &[]] {
			// the dialog before this one leaves the screen, and the list has the keys again
			cx.executor().advance_clock(Duration::from_secs(1));
			cx.run_until_parked();
			cx.simulate_keystrokes("backspace");
			cx.run_until_parked();
			cx.simulate_keystrokes("enter");
			Stashes::until(&stashes, cx, |stashes| stashes.found.len() == left.len());
			assert_eq!(rows(cx), left);
			assert_eq!(Stashes::read_in(&sandbox, &folder).len(), left.len());
		}
		// with nothing left there is nothing to ask about
		cx.simulate_keystrokes("backspace enter");
		cx.run_until_parked();
		assert_eq!(rows(cx), [""; 0]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Drop stash"))));
		assert_eq!(Stashes::read_in(&sandbox, &folder)[0].message, "On main: newest");
	}
}
