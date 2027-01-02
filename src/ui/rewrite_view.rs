use {
	super::{
		Commit,
		changeset::Changeset,
		describe_area::DescribeArea,
		draft::Draft,
		message_editor::MessageEditor,
		off::Off,
		push_view::Closed,
		question::Choice,
		screen::Screen,
		session::{Finished, Loaded, Refreshed, Session},
	},
	crate::{
		jj::{self, Seen, Squashing, Target},
		vcs::{Details, DraftFile},
	},
	gpui::{
		App, AppContext, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, SharedString, Styled,
		Subscription, Task, Text, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, IndexPath, ResizableState, Sizable,
		button::{Button, ButtonVariants},
		h_flex, h_resizable, resizable_panel,
		searchable_list::{SearchableListItem, SearchableVec},
		select::{Select, SelectEvent, SelectState},
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::mem,
};

/// what becomes of the change
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
	/// it goes into another one
	Squash,
}

/// a text that was typed for a change elsewhere, with the file that has it
type Waiting = (DraftFile, (String, String));

/// a change before it is written anew, with the description that the result gets, in place of the other views until
/// that is done or called off
pub struct RewriteView {
	session: Entity<Session>,
	way: Way,
	change: Target,
	/// the one that it goes into, once i chose another one than its parent
	into: Option<Target>,
	/// the state of the repository that all of this was read in
	operation: Option<String>,
	/// the last answer stays until the next one is there, so that nothing flickers
	known: Loaded<Squashing>,
	/// whether it is of another choice than the one in the list
	is_looking: bool,
	others: Option<(Entity<SelectState<SearchableVec<Choice>>>, Subscription)>,
	editor: Entity<MessageEditor>,
	/// what the fields began with, and what they would begin with now
	filled: Option<String>,
	offered: String,
	/// the texts that are in there, which have done their work once jj has the message
	waiting: [Option<Waiting>; 2],
	/// those that went into the fields, which nobody needs anymore once it is done
	used: [Option<Waiting>; 2],
	changeset: Entity<Changeset>,
	sending: Option<u64>,
	/// whether something else is in its place, until i come back to it
	is_left: bool,
	split: Entity<ResizableState>,
	_reading: Option<Task<()>>,
	_hearing: [Subscription; 3],
}

impl EventEmitter<Closed> for RewriteView {}

impl RewriteView {
	/// how many changes a list has before it gets a field to search them
	const IN_SIGHT: usize = 8;

	pub fn new(session: Entity<Session>, way: Way, change: Target, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let repository = session.read(cx).repository.clone();
		let editor = cx.new(|cx| MessageEditor::new(repository, window, cx));
		let hearing = [
			cx.subscribe_in(&session, window, |this, session, _: &Refreshed, window, cx| {
				// most refreshes find nothing new, and one that i left looks again when i am back
				if !this.is_left && this.operation != session.read(cx).operation {
					this.look(window, cx);
				}
			}),
			cx.subscribe_in(&session, window, |this, _, finished: &Finished, window, cx| this.finished(finished, window, cx)),
			cx.observe(&editor, |_, _, cx| cx.notify()),
		];
		Self {
			changeset: cx.new(|_| Changeset::new(session.clone())),
			session,
			way,
			change,
			into: None,
			operation: None,
			known: Loaded::Loading,
			is_looking: true,
			others: None,
			editor,
			filled: None,
			offered: String::new(),
			waiting: [None, None],
			used: [None, None],
			sending: None,
			is_left: false,
			split: cx.new(|_| ResizableState::default()),
			_reading: None,
			_hearing: hearing,
		}
	}

	pub fn is_for(&self, way: Way, change: &Target, cx: &App) -> bool {
		let is_current = *change == Target::Current && self.session.read(cx).is_current(&self.change);
		self.way == way && (self.change == *change || is_current)
	}

	pub fn is_sending(&self) -> bool {
		self.sending.is_some()
	}

	pub fn is_typing(&self, window: &Window, cx: &App) -> bool {
		self.editor.read(cx).has_focus(window, cx)
	}

	/// begins, or goes on where i left it, where a text for the change can have been typed elsewhere since
	pub fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.is_left = false;
		self.editor.update(cx, |editor, cx| editor.focus(window, cx));
		self.look(window, cx);
	}

	pub fn leave(&mut self) {
		(self.is_left, self._reading) = (true, None);
	}

	/// asks jj about the change
	fn look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		let Some(repository) = session.repository.jj().cloned() else {
			return;
		};
		self.operation.clone_from(&session.operation);
		let (change, into) = (self.change.clone(), self.into.clone());
		self.is_looking = true;
		cx.notify();
		self._reading = Some(cx.spawn_in(window, async move |this, cx| {
			let known = repository.squashing(&change, into.as_ref()).await;
			let files = this.update(cx, |this, cx| {
				let changes = known.iter().map(|known| [known.into.as_ref(), Some(&known.change)]);
				changes.map(|changes| changes.map(|one| DescribeArea::file(this.session.read(cx), one?))).next()
			});
			let Ok(files) = files else {
				// the view was closed
				return;
			};
			let read = async move { files.unwrap_or_default().map(|file| file.map(|file| (file.clone(), file.read()))) };
			let kept = cx.background_spawn(read).await;
			this
				.update_in(cx, |this, window, cx| {
					this.is_looking = false;
					match known {
						Ok(known) => this.take_in(known, kept, window, cx),
						// what i wrote is still in the fields
						Err(failure) => this.known = Loaded::Failed(failure),
					}
					cx.notify();
				})
				.ok();
		}));
	}

	/// shows what jj said, where a text that was typed for one of the changes takes the place of what jj has
	fn take_in(&mut self, known: Squashing, kept: [Option<Waiting>; 2], window: &mut Window, cx: &mut Context<Self>) {
		// from here on it is this one, whichever is the current one
		if let Some(seen) = Seen::of(&known.change).filter(|_| self.change == Target::Current) {
			self.change = seen.target;
		}
		// a text for the change that it was to go into before still waits for that one
		let goes_into = |waiting: &Option<Waiting>| waiting.as_ref().map(|(file, _)| file.clone());
		if goes_into(&self.used[0]) != goes_into(&kept[0]) {
			self.used[0] = None;
		}
		let waiting = kept.map(|kept| {
			let (file, kept) = kept?;
			let text = DescribeArea::waiting(&file, kept, cx)?;
			Some((file, text))
		});
		let text = |details: Option<&Details>, waiting: &Option<Waiting>| match (waiting, details) {
			(Some((_, (subject, body))), _) => MessageEditor::message(subject, body),
			(None, Some(details)) => String::from_utf8_lossy(&details.message).into_owned(),
			(None, None) => String::new(),
		};
		let [into, from] = [(known.into.as_ref(), &waiting[0]), (Some(&known.change), &waiting[1])];
		self.offered = Self::joined(&text(into.0, into.1), &text(from.0, from.1));
		let is_edited = self.is_edited(cx);
		self.waiting = waiting;
		if !is_edited {
			self.fill(window, cx);
		}
		let (commit, revision) = (known.change.hash.clone(), known.change.revision.clone());
		self.changeset.update(cx, |changeset, cx| changeset.show_revision(Some(commit), revision, Vec::new(), cx));
		let is_same = self.known.ready().is_some_and(|was| was.others == known.others && was.into == known.into);
		if !is_same || self.others.is_none() {
			self.fill_others(&known, window, cx);
		}
		self.known = Loaded::Ready(known);
	}

	/// whether the fields hold words of mine, which a look at jj leaves alone
	fn is_edited(&self, cx: &App) -> bool {
		self.filled.as_ref().is_some_and(|filled| self.editor.read(cx).written(cx) != *filled)
	}

	/// puts the descriptions into the fields, behind what i typed before they were known
	fn fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let message = self.offered.clone();
		let typed = match self.filled {
			Some(_) => Default::default(),
			None => self.editor.read(cx).typed(cx),
		};
		let fields = Draft::joined(&typed, &MessageEditor::fields(&message));
		self.editor.update(cx, |editor, cx| editor.fill(&fields, Some(message.clone()), window, cx));
		self.filled = Some(message);
		self.used.clone_from(&self.waiting);
	}

	/// both descriptions in the order that jj would put them into an editor
	fn joined(into: &str, from: &str) -> String {
		match (into.trim(), from.trim()) {
			(_, "") => String::from(into),
			("", _) => String::from(from),
			_ => format!("{}\n\n{from}", into.trim_end()),
		}
	}

	fn fill_others(&mut self, known: &Squashing, window: &mut Window, cx: &mut Context<Self>) {
		let others = known.others.iter().filter_map(|other| {
			let change = &other.revision.as_ref()?.change;
			let choice = Choice::new(format!("{} {}", change.short(), other.words()));
			Some((other.hash.clone(), change.target(&other.hash), choice))
		});
		let others = others.collect::<Vec<_>>();
		let into = known.into.as_ref().map(|into| &into.hash);
		let place = others.iter().position(|(hash, ..)| Some(hash) == into).map(IndexPath::new);
		let choices = others.iter().map(|(.., choice)| choice.clone()).collect::<Vec<_>>();
		let is_long = choices.len() > Self::IN_SIGHT;
		let list = cx.new(|cx| SelectState::new(SearchableVec::new(choices), place, window, cx).searchable(is_long));
		let chosen = cx.subscribe_in(&list, window, move |this, _, chosen: &SelectEvent<_>, window, cx| {
			let SelectEvent::Confirm(Some(chosen)) = chosen else {
				return;
			};
			if let Some((_, target, _)) = others.iter().find(|(.., choice)| choice.value() == chosen) {
				this.into = Some(target.clone());
				this.look(window, cx);
			}
		});
		self.others = Some((list, chosen));
	}

	fn can_go(&self) -> bool {
		let has_all = self.known.ready().is_some_and(|known| known.into.is_some());
		has_all && self.sending.is_none() && !self.is_looking
	}

	fn go(&mut self, cx: &mut Context<Self>) {
		let Some(known) = self.known.ready().filter(|_| self.can_go()) else {
			return;
		};
		let (Some(from), Some(into)) = (Seen::of(&known.change), known.into.as_ref().and_then(Seen::of)) else {
			return;
		};
		let message = self.editor.read(cx).written(cx);
		let message = if message.trim().is_empty() { String::new() } else { message };
		let squash = jj::Action::Squash { from, into, message };
		self.sending = Some(self.session.update(cx, |session, cx| session.act(squash, cx)));
		cx.notify();
	}

	/// what was refused stays here with every word
	fn finished(&mut self, finished: &Finished, window: &mut Window, cx: &mut Context<Self>) {
		if self.sending.take_if(|ticket| *ticket == finished.ticket).is_none() {
			return;
		}
		cx.notify();
		if finished.result.is_ok() {
			for (file, text) in mem::take(&mut self.used).into_iter().flatten() {
				DescribeArea::forget(&self.session, file, text, window, cx);
			}
			cx.emit(Closed);
		}
	}

	/// what comes of it, in sentences
	fn words(&self, known: &Squashing, cx: &App) -> String {
		let short = |details: &Details| {
			let revision = details.revision.as_ref();
			revision.map(|revision| revision.change.short().to_string()).unwrap_or_default()
		};
		let Some(into) = &known.into else {
			return String::from(match known.others.is_empty() {
				true => "There's no change below or on top that it can go into.",
				false => "Choose the change that it goes into.",
			});
		};
		let session = self.session.read(cx);
		let branches = session.references.ready().into_iter().flat_map(|references| &references.branches);
		let bookmarks = branches.filter(|branch| branch.commit == known.change.hash);
		let bookmarks = bookmarks.map(|branch| branch.name.to_string_lossy()).collect::<Vec<_>>();
		let bookmarks = match &bookmarks[..] {
			[] => String::new(),
			[bookmark] => format!(" Its bookmark {bookmark} moves along."),
			bookmarks => format!(" Its bookmarks {} move along.", bookmarks.join(", ")),
		};
		let goes_on = if session.is_current(&self.change) { " You go on in a new, empty change." } else { "" };
		let on_top = match known.on_top {
			0 => String::new(),
			1 => String::from(" The change on top is rebased."),
			count => format!(" {} on top are rebased.", Changeset::counted(count, "change", "changes")),
		};
		format!("All of {} goes into {}.{bookmarks}{on_top}{goes_on}", short(&known.change), short(into))
	}

	fn form(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let is_sending = self.sending.is_some();
		let fields = self.editor.update(cx, |editor, cx| editor.form(true, cx));
		let theme = cx.theme();
		let quiet = || div().text_sm().text_color(theme.muted_foreground);
		let others = self.others.as_ref().filter(|_| self.known.ready().is_some_and(|known| !known.others.is_empty()));
		let others = others.map(|(list, _)| {
			let list = Select::new(list).accessibility_label("Into:").off(is_sending);
			h_flex().gap_2().child(div().flex_none().child("Into:")).child(div().flex_1().min_w_0().child(list))
		});
		let words = self.known.ready().map(|known| self.words(known, cx));
		let words = words.map(|words| {
			let name = words.clone();
			quiet().debug_selector(move || name).child(words)
		});
		// my words stay, and nothing that jj has gets lost behind them without a word
		let is_told = self.is_edited(cx) && self.filled.as_ref() != Some(&self.offered);
		let told = is_told.then(|| {
			let take = Button::new("take").debug_selector(|| String::from("take offered")).label("Start Over").xsmall();
			let take = take.on_click(cx.listener(|this, _, window, cx| {
				this.filled = Some(this.editor.read(cx).written(cx));
				this.fill(window, cx);
				this.look(window, cx);
			}));
			let words = quiet().min_w_0().child("The descriptions that belong here changed since you began to write.");
			h_flex().gap_2().child(words).child(take)
		});
		let failure = self.known.failure().map(|failure| {
			div().text_color(theme.danger).child(Text::new("failure".into(), SharedString::from(failure.to_string())))
		});
		let cancel = Button::new("cancel").debug_selector(|| String::from("cancel rewrite")).label("Cancel");
		let cancel = cancel.off(is_sending).on_click(cx.listener(|_, _, _, cx| cx.emit(Closed)));
		let go = Button::new("go").debug_selector(|| String::from("rewrite")).label("Squash").primary();
		let go = go.off(!self.can_go()).loading(is_sending).on_click(cx.listener(|this, _, _, cx| this.go(cx)));
		v_flex()
			.flex_none()
			.p_3()
			.gap_3()
			.on_action(cx.listener(|this, _: &Commit, _, cx| this.go(cx)))
			.children(others)
			.child(fields)
			.children(told)
			.children(words)
			.children(failure)
			.child(h_flex().justify_end().gap_2().child(cancel).child(go))
	}
}

impl Render for RewriteView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let change = self.known.ready().map(|known| &known.change);
		let heading = Screen::heading(IconName::Combine, "Squashing", change, cx);
		let left = v_flex().size_full().border_r_1().border_color(cx.theme().border).child(heading);
		let left = left.child(self.form(cx));
		h_resizable("rewrite")
			.with_state(&self.split)
			.child(resizable_panel().size(px(460.)).size_range(px(300.)..px(900.)).child(left))
			.child(resizable_panel().child(self.changeset.clone()))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::RewriteView,
		crate::{
			sandbox::Sandbox,
			ui::{main_window::Shown, screen::Screen},
		},
		gpui::{Entity, Modifiers, TestAppContext},
		std::{fs, path::PathBuf},
	};

	impl Shown<'_> {
		fn rewrite_view(&mut self) -> Option<Entity<RewriteView>> {
			self.main.read_with(self.cx, |main, _| match main.screen() {
				Some(Screen::Rewrite(view)) => Some(view),
				_ => None,
			})
		}

		/// clicks a button of the toolbar and waits until the view for it knows the change
		#[track_caller]
		fn rewrite(&mut self, button: &'static str) -> Entity<RewriteView> {
			self.click(button, Modifiers::none());
			let view = self.until("the view", Self::rewrite_view);
			self.known(&view);
			view
		}

		#[track_caller]
		fn known(&mut self, view: &Entity<RewriteView>) {
			self.settle();
			self.until("known", |shown| {
				view.read_with(shown.cx, |view, _| (!view.is_looking && view.known.ready().is_some()).then_some(()))
			});
			self.cx.run_until_parked();
		}

		fn typed(&mut self, view: &Entity<RewriteView>) -> (String, String) {
			view.read_with(self.cx, |view, cx| view.editor.read(cx).typed(cx))
		}

		/// puts words into the fields as if they were typed there
		fn write(&mut self, view: &Entity<RewriteView>, subject: &str, body: &str) {
			view.update_in(self.cx, |view, window, cx| {
				let before = view.filled.clone();
				let fields = Sandbox::draft(subject, body);
				view.editor.update(cx, |editor, cx| editor.fill(&fields, before, window, cx));
			});
			self.cx.run_until_parked();
		}
	}

	impl Sandbox {
		/// the changes one and two in a line, where i am on a third one with an edit in it
		fn jj_edited(&self) -> PathBuf {
			let folder = self.jj_repository("clone");
			for subject in ["one", "two"] {
				self.jj_commit(&folder, subject);
			}
			fs::write(folder.join("edit"), "1\n").expect("written");
			folder
		}
	}

	#[test]
	fn go_test_text_that_waits_for_the_change_goes_along_and_is_gone_afterward() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_edited();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-ctrl-c");
		shown.described(["", ""]);
		shown.cx.update(|window, cx| window.dispatch_action(Box::new(crate::ui::FocusCommit), cx));
		shown.cx.run_until_parked();
		shown.cx.simulate_input("mine");
		shown.described(["mine", ""]);
		let view = shown.rewrite("toolbar Squash");
		assert_eq!(shown.typed(&view), Sandbox::draft("two", "mine"));
		let words = view.read_with(shown.cx, |view, cx| view.words(view.known.ready().expect("known"), cx));
		assert!(words.ends_with(". You go on in a new, empty change."), "{words}");
		shown.write(&view, "both", "mine");
		shown.click("rewrite", Modifiers::none());
		shown.until("closed", |shown| shown.rewrite_view().is_none().then_some(()));
		assert_eq!(sandbox.jj_id(&folder, "@- & description(exact:\"both\\n\\nmine\\n\")").len(), 40);
		shown.described(["", ""]);
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("the file"), "1\n");
	}

	#[test]
	fn go_test_change_that_is_another_one_by_now_keeps_the_view_with_my_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_edited();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.rewrite("toolbar Squash");
		shown.write(&view, "my words", "");
		let before = sandbox.jj_id(&folder, "@-");
		view.update(shown.cx, |view, cx| {
			let crate::ui::session::Loaded::Ready(known) = &mut view.known else { panic!("known") };
			known.change.hash = "0".repeat(40);
			view.go(cx);
		});
		shown.until("refused", |shown| view.read_with(shown.cx, |view, _| !view.is_sending()).then_some(()));
		shown.place("report");
		assert_eq!((sandbox.jj_id(&folder, "@-"), shown.typed(&view)), (before, Sandbox::draft("my words", "")));
	}

	#[test]
	fn resume_test_view_that_i_left_has_my_words_when_i_come_back_and_says_what_is_new_in_jj() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_edited();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.rewrite("toolbar Squash");
		shown.write(&view, "my words", "");
		shown.click("Workspace Working Copy", Modifiers::none());
		shown.until("left", |shown| shown.rewrite_view().is_none().then_some(()));
		sandbox.jj(&folder, &["describe", "@-", "--message=other"]);
		assert_eq!(shown.rewrite("toolbar Squash"), view);
		assert_eq!(shown.typed(&view), Sandbox::draft("my words", ""));
		shown.click("take offered", Modifiers::none());
		shown.known(&view);
		assert_eq!(shown.typed(&view), Sandbox::draft("other", ""));
		// what i called off is gone for good
		shown.write(&view, "my words", "");
		shown.click("cancel rewrite", Modifiers::none());
		let again = shown.rewrite("toolbar Squash");
		assert!(again != view && shown.typed(&again) == Sandbox::draft("other", ""));
	}

	#[test]
	fn joined_test_nothing_is_added_where_one_of_them_has_no_words() {
		assert_eq!(RewriteView::joined("one\n", "two\n\nmore\n"), "one\n\ntwo\n\nmore\n");
		assert_eq!(RewriteView::joined("one\n", ""), "one\n");
		assert_eq!(RewriteView::joined("", "two\n"), "two\n");
		assert_eq!(RewriteView::joined("", ""), "");
	}
}
