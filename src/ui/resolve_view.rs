use {
	super::{
		Gooey, SelectNext, SelectPrevious,
		changeset::Changeset,
		file_row::FileRow,
		preferences::Preferences,
		push_view::Closed,
		resolving::Resolving,
		session::{Loaded, Refreshed, Session},
	},
	crate::{
		jj::{Conflicts, InConflict, Target},
		vcs::Failure,
	},
	gpui::{
		App, AppContext, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight, IntoElement, ParentElement, Pixels,
		Render, Role, ScrollStrategy, Styled, StyledText, Subscription, Task, Text, UniformListScrollHandle, Window, div,
		prelude::*, px, rgb, uniform_list, white,
	},
	gpui_component::{
		ActiveTheme, Icon, ResizableState, Sizable, button::Button, h_flex, h_resizable, resizable_panel,
		scroll::ScrollableElement, v_flex,
	},
	gpui_kit_assets::IconName,
	std::{ops::Range, path::PathBuf},
};

/// the files that a change has in conflict are to come on screen, one of them right away where it is named
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolveWanted {
	pub target: Target,
	pub path: Option<PathBuf>,
}

impl EventEmitter<Closed> for ResolveView {}

/// the files that one change has in conflict, in place of the other views until none is left
pub struct ResolveView {
	session: Entity<Session>,
	target: Target,
	/// the state of the repository that the files are from
	operation: Option<String>,
	/// the last answer stays until the next one is there, so that nothing flickers
	conflicts: Loaded<Conflicts>,
	path: Option<PathBuf>,
	resolving: Entity<Resolving>,
	focus: FocusHandle,
	scroll: UniformListScrollHandle,
	split: Entity<ResizableState>,
	_reading: Option<Task<()>>,
	_hearing: [Subscription; 2],
}

impl ResolveView {
	const ROW: f32 = 28.;

	pub fn new(session: Entity<Session>, wanted: ResolveWanted, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let ResolveWanted { target, path } = wanted;
		let resolving = cx.new(|cx| Resolving::in_change(session.clone(), target.clone(), cx));
		let hearing = [
			cx.subscribe(&session, |this, _, _: &Refreshed, cx| this.read(cx)),
			// the card over the bottom edge has to know when the file has one
			cx.observe(&resolving, |_, _, cx| cx.notify()),
		];
		let focus = cx.focus_handle();
		focus.focus(window, cx);
		let mut view = Self {
			session,
			target,
			operation: None,
			conflicts: Loaded::Loading,
			path,
			resolving,
			focus,
			scroll: UniformListScrollHandle::new(),
			split: cx.new(|_| ResizableState::default()),
			_reading: None,
			_hearing: hearing,
		};
		view.read(cx);
		view
	}

	pub fn is_about(&self, target: &Target) -> bool {
		self.target == *target
	}

	pub fn has_picks(&self, cx: &App) -> bool {
		self.resolving.read(cx).has_picks(cx)
	}

	/// goes on where i left it, with the file that was asked for this time
	pub fn resume(&mut self, path: Option<&PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
		self.focus.focus(window, cx);
		if let Some(place) = path.and_then(|path| self.files().iter().position(|file| file.path == *path)) {
			self.pick(place, cx);
		}
	}

	/// asks jj what is in conflict, where that can be something else than before
	fn read(&mut self, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		if self.operation.is_some() && self.operation == session.operation {
			return;
		}
		let Some(repository) = session.repository.jj().cloned() else {
			return;
		};
		self.operation.clone_from(&session.operation);
		let target = self.target.clone();
		let read = cx.background_spawn(async move { repository.conflicts_of(&target).await });
		self._reading = Some(cx.spawn(async move |this, cx| {
			let conflicts = read.await;
			// the view may be closed by now
			this.update(cx, |this, cx| this.take_in(conflicts, cx)).ok();
		}));
	}

	/// shows what is left, where a file that is solved makes room for the one that took its place in the list
	fn take_in(&mut self, conflicts: Result<Conflicts, Failure>, cx: &mut Context<Self>) {
		cx.notify();
		// one of several versions of a change has another commit once a file of it is solved, which nothing leads to
		if conflicts == Err(Failure::RewrittenSince) && matches!(self.target, Target::Commit(_)) {
			cx.emit(Closed);
			return;
		}
		let place = self.place();
		self.conflicts = Loaded::from(conflicts);
		let files = self.files();
		if self.conflicts.ready().is_some() && files.is_empty() {
			cx.emit(Closed);
			return;
		}
		let paths = files.iter().map(|file| file.path.clone()).collect::<Vec<_>>();
		let is_listed = self.path.as_ref().is_some_and(|path| paths.contains(path));
		if !is_listed && !paths.is_empty() {
			self.path = paths.get(place.unwrap_or(0).min(paths.len() - 1)).cloned();
		}
		// nothing is known of the files where jj couldn't be asked, so what is picked stays for the next time
		if self.conflicts.ready().is_some() {
			self.resolving.update(cx, |resolving, cx| {
				resolving.keep(&paths, cx);
				resolving.show(self.path.clone(), cx);
			});
		}
	}

	fn files(&self) -> &[InConflict] {
		self.conflicts.ready().map(|conflicts| &conflicts.files[..]).unwrap_or_default()
	}

	fn place(&self) -> Option<usize> {
		self.files().iter().position(|file| Some(&file.path) == self.path.as_ref())
	}

	fn pick(&mut self, place: usize, cx: &mut Context<Self>) {
		let Some(path) = self.files().get(place).map(|file| file.path.clone()) else {
			return;
		};
		self.path = Some(path.clone());
		self.scroll.scroll_to_item(place, ScrollStrategy::Nearest);
		self.resolving.update(cx, |resolving, cx| resolving.show(Some(path), cx));
		cx.notify();
	}

	fn pick_neighbor(&mut self, is_next: bool, cx: &mut Context<Self>) {
		let place = self.place();
		let place = place.map_or(Some(0), |place| if is_next { place.checked_add(1) } else { place.checked_sub(1) });
		if let Some(place) = place {
			self.pick(place, cx);
		}
	}

	/// how much of the bottom edge has to stay in sight
	pub fn foot(&self, cx: &App) -> Pixels {
		self.resolving.read(cx).foot()
	}

	/// return does nothing here, because a file is only resolved by its own button
	fn press(&mut self, _: &mut Context<Self>) {}

	fn close(&mut self, cx: &mut Context<Self>) {
		cx.emit(Closed);
	}

	/// which change it is, and the way back
	fn heading(&self, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let change = self.conflicts.ready().map(|conflicts| &conflicts.change);
		let id = change.and_then(|change| change.revision.as_ref()).map(|revision| {
			let id = revision.change.short();
			let looks = id.looks(theme.blue);
			StyledText::new(id.to_string()).with_highlights(looks)
		});
		let id = id.map(|id| {
			div()
				.flex_none()
				.font_family(theme.mono_font_family.clone())
				.text_xs()
				.text_color(theme.muted_foreground)
				.child(id)
		});
		let words = change.map_or_else(|| String::from("Resolve Conflicts"), |change| change.words());
		let back = Button::new("back").debug_selector(|| String::from("close resolving")).label("Back").small();
		h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(Icon::new(IconName::GitCommitHorizontal).small())
			.children(id)
			.child(div().flex_1().truncate().font_weight(FontWeight::MEDIUM).child(Text::new("change".into(), words.into())))
			.child(back.on_click(cx.listener(|this, _, _, cx| this.close(cx))))
	}

	/// how many files are left, and where the result goes
	fn summary(&self, cx: &App) -> Option<Div> {
		let (conflicts, theme) = (self.conflicts.ready()?, cx.theme());
		let count = Changeset::counted(conflicts.files.len(), "File in Conflict", "Files in Conflict");
		let words = match conflicts.above.is_empty() {
			true => "The result is saved in this change.",
			false => "The result is saved in this change, and the changes on top get it too.",
		};
		Some(
			h_flex()
				.flex_none()
				.items_start()
				.p_3()
				.gap_2()
				.border_b_1()
				.border_color(theme.border)
				.child(Icon::new(IconName::TriangleAlert).small().flex_none().mt_0p5().text_color(theme.warning))
				.child(
					v_flex()
						.flex_1()
						.min_w_0()
						.child(div().font_weight(FontWeight::MEDIUM).child(Text::new("count".into(), count.into())))
						.child(div().text_sm().text_color(theme.muted_foreground).child(Text::new("where".into(), words.into()))),
				),
		)
	}

	/// a file in conflict with how many sides it has, which the details of a change list in the same way
	pub fn row(file: &InConflict, more: String, place: usize, is_picked: bool, cx: &App) -> gpui::Stateful<Div> {
		let theme = cx.theme();
		let (strong, quiet) = match is_picked {
			true => (white(), white()),
			false => (theme.danger, theme.muted_foreground),
		};
		let name = FileRow::one_line(&file.path.to_string_lossy());
		h_flex()
			.id(place)
			.debug_selector(|| format!("in conflict {place}"))
			.role(Role::ListItem)
			.aria_label(name.clone())
			.h(px(Self::ROW))
			.w_full()
			.px_3()
			.gap_2()
			.map(|row| match is_picked {
				true => row.bg(rgb(Gooey::SELECTED)).text_color(white()),
				false => row.bg(theme.danger.opacity(0.15)),
			})
			.child(Icon::new(IconName::TriangleAlert).xsmall().flex_none().text_color(strong))
			.child(div().flex_1().truncate().child(name))
			.child(div().flex_none().text_xs().text_color(quiet).child(more))
	}

	fn list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let count = Gooey::with_room(self.files().len(), Self::ROW);
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			let files = this.files().iter().enumerate().skip(range.start).take(range.len());
			let rows = files.map(|(place, file)| {
				let is_picked = Some(&file.path) == this.path.as_ref();
				let sides = Changeset::counted(file.sides, "side", "sides");
				Self::row(file, sides, place, is_picked, cx).on_click(cx.listener(move |this, _, window, cx| {
					this.focus.focus(window, cx);
					this.pick(place, cx);
				}))
			});
			rows.collect::<Vec<_>>()
		});
		div()
			.id("files-in-conflict")
			.relative()
			.flex_1()
			.min_h_0()
			.child(uniform_list("files-left", count, rows).track_scroll(&self.scroll).size_full())
			.vertical_scrollbar(&self.scroll)
	}
}

impl Render for ResolveView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let failure = self.conflicts.failure().map(|failure| {
			let words = Text::new("failure".into(), failure.to_string().into());
			div().p_3().text_color(theme.danger).child(words)
		});
		let left = v_flex().size_full().border_r_1().border_color(theme.border).child(self.heading(cx));
		let left = left.children(self.summary(cx)).children(failure).child(self.list(cx));
		// without a change there is nothing to resolve in it
		let right = self.conflicts.ready().map(|_| self.resolving.clone());
		let split = h_resizable("resolve")
			.with_state(&self.split)
			.child(resizable_panel().size(px(360.)).size_range(px(240.)..px(700.)).child(left))
			.child(resizable_panel().child(div().size_full().children(right)));
		Preferences::form(Self::press, Self::close, cx).size_full().child(
			div()
				.id("resolve-keys")
				.size_full()
				// the arrows do here what they do in the history
				.key_context("History")
				.track_focus(&self.focus)
				.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.pick_neighbor(true, cx)))
				.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.pick_neighbor(false, cx)))
				.child(split),
		)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::ResolveView,
		crate::{
			command::{Effect, Invocation},
			sandbox::Sandbox,
			ui::{main_window::Shown, screen::Screen},
		},
		gpui::{Entity, Modifiers, TestAppContext},
		std::{fs, path::Path},
	};

	impl Shown<'_> {
		fn resolve_view(&mut self) -> Option<Entity<ResolveView>> {
			self.main.read_with(self.cx, |main, _| match main.screen() {
				Some(Screen::Resolve(view)) => Some(view),
				_ => None,
			})
		}

		/// clicks the change at a place in the history, and then the button in its details
		fn resolve_in_history(&mut self, change: &'static str) {
			self.cx.simulate_keystrokes("cmd-1");
			self.click(change, Modifiers::none());
			self.click("details Resolve", Modifiers::none());
			assert!(self.resolve_view().is_some());
		}

		fn is_closed(&mut self) {
			self.until("closed", |shown| shown.resolve_view().is_none().then_some(()));
			self.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		}
	}

	impl Sandbox {
		fn two_conflicts(side: &str) -> Vec<u8> {
			format!("{side}\nk\nl\nm\nn\no\n{side}\n").into_bytes()
		}
	}

	#[test]
	fn resolve_test_older_change_is_solved_from_its_details_and_undo_brings_the_conflict_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let [base, one, two, three] = ["0", "1", "2", "3"].map(Sandbox::two_conflicts);
		sandbox.jj_sides(&folder, "file", Some(&base), &[Some(&one), Some(&two), Some(&three)]);
		let (merge, current) = (sandbox.jj_id(&folder, "@-"), sandbox.jj_change(&folder, "@"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-1");
		shown.place("changes in conflict");
		shown.resolve_in_history("commit 1");
		shown.click("side 3 0", Modifiers::none());
		shown.click("left 1", Modifiers::none());
		shown.click("resolve", Modifiers::none());
		shown.is_closed();
		assert_eq!(fs::read_to_string(folder.join("file")).expect("there"), "3\nk\nl\nm\nn\no\n1\n");
		assert_eq!(sandbox.jj_change(&folder, "@"), current);
		shown.click("undo reported", Modifiers::none());
		shown.until("back", |_| (sandbox.jj_id(&folder, "@-") == merge).then_some(()));
	}

	#[test]
	fn take_in_test_next_file_comes_up_and_picks_of_the_others_stay() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_files_in_conflict(&folder, &["a", "b", "c"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.resolve_in_history("commit 1");
		shown.click("in conflict 2", Modifiers::none());
		shown.click("left 0", Modifiers::none());
		shown.click("in conflict 1", Modifiers::none());
		shown.click("right 0", Modifiers::none());
		shown.click("resolve", Modifiers::none());
		let view = shown.resolve_view().expect("the view");
		// what was below the solved one takes its place, with the pick that it had
		shown.until("next", |shown| {
			view
				.read_with(shown.cx, |view, _| view.files().len() == 2 && view.path.as_deref() == Some(Path::new("c")))
				.then_some(())
		});
		shown.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		shown.place("change 0");
		shown.click("resolve", Modifiers::none());
		shown.until("one left", |shown| view.read_with(shown.cx, |view, _| view.files().len() == 1).then_some(()));
		let read = |name: &str| fs::read_to_string(folder.join(name)).expect("there");
		assert_eq!((read("b"), read("c")), (String::from("2\n"), String::from("1\n")));
		assert!(read("a").contains("<<<<<<<"));
		shown.cx.simulate_keystrokes("escape");
		shown.is_closed();
	}

	#[test]
	fn screen_closed_test_picks_that_i_did_not_use_are_there_when_i_come_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_files_in_conflict(&folder, &["a", "b"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.resolve_in_history("commit 1");
		shown.click("right 0", Modifiers::none());
		shown.cx.simulate_keystrokes("escape");
		shown.is_closed();
		shown.resolve_in_history("commit 1");
		shown.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		shown.click("resolve", Modifiers::none());
		shown
			.until("solved", |_| (!fs::read_to_string(folder.join("a")).expect("there").contains("<<<<<<<")).then_some(()));
	}

	#[test]
	fn resolve_test_edit_on_the_disk_since_drops_the_pick_and_stays() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_sides(&folder, "file", Some(b"0\nend\n"), &[Some(b"1\nend\n"), Some(b"2\nend\n")]);
		sandbox.jj(&folder, &["edit", "subject(merge)"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click("file file", Modifiers::none());
		shown.click("resolve in change", Modifiers::none());
		shown.click("left 0", Modifiers::none());
		shown.place("change 0");
		let file = folder.join("file");
		let edited = fs::read_to_string(&file).expect("there").replace("end\n", "my end\n");
		fs::write(&file, &edited).expect("written");
		shown.click("resolve", Modifiers::none());
		shown.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		// either the look before the click or the one of the action found it
		shown.place("left 0");
		assert_eq!(fs::read_to_string(&file).expect("there"), edited);
		assert!(shown.resolve_view().is_some());
	}

	#[test]
	fn show_screen_test_menu_of_a_change_in_conflict_and_the_sidebar_lead_there_and_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_sides(&folder, "file", Some(b"0\n"), &[Some(b"1\n"), None]);
		let states = sandbox.jj_states(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-1");
		shown.open_menu("commit 1");
		shown.cx.simulate_keystrokes("down down down down down down enter");
		shown.until("open", |shown| shown.resolve_view().map(drop));
		// one side deleted the file
		shown.place("whole 1");
		shown.click("Workspace Working Copy", Modifiers::none());
		shown.is_closed();
		assert_eq!(sandbox.jj_states(&folder), states);
	}

	#[test]
	fn resolve_test_pick_stays_where_jj_may_not_write_because_git_is_halfway() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_files_in_conflict(&folder, &["a", "b"]);
		// a file that only git has in conflict
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}:a"]);
		let sides = (1..=3).map(|side| format!("100644 {blob} {side}\tother\n")).collect::<String>();
		let write = Invocation::git(Effect::Writes, &folder, &["update-index", "--index-info"]);
		assert!(sandbox.run(write.input(sides.into_bytes())).succeeded());
		let states = sandbox.jj_states(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.resolve_in_history("commit 1");
		shown.click("right 0", Modifiers::none());
		shown.click("resolve", Modifiers::none());
		shown.until("refused", |shown| shown.session(|session| matches!(session.report, Some(Err(_))).then_some(())));
		shown.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		shown.place("change 0");
		assert_eq!(sandbox.jj_states(&folder), states);
	}
}
