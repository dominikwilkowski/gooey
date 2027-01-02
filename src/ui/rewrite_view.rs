use {
	super::{
		Commit, Gooey,
		changeset::Changeset,
		describe_area::DescribeArea,
		draft::{Draft, Typing},
		message_editor::{Edited, MessageEditor},
		off::Off,
		parts_picker::PartsPicker,
		push_view::Closed,
		question::Choice,
		screen::Screen,
		session::{Finished, Loaded, Refreshed, Session},
	},
	crate::{
		jj::{self, Rewriting, Seen, Target},
		vcs::{Details, DraftFile},
	},
	gpui::{
		App, AppContext, Context, Entity, EventEmitter, FontWeight, IntoElement, ParentElement, Render, SharedString,
		Styled, Subscription, Task, Text, Window, div, prelude::*, px,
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
	smol::channel::Receiver,
	std::mem,
};

/// what becomes of the change
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
	/// it goes into another one
	Squash,
	/// some of it gets a change of its own
	Split,
}

/// a text that was typed for a change elsewhere, with the file that has it
type Waiting = (DraftFile, (String, String));

/// a change before it is written anew, with the description that the result gets, in place of the other views until
/// that is done or called off
pub struct RewriteView {
	pub(super) session: Entity<Session>,
	way: Way,
	change: Target,
	/// the one that it goes into, once i chose another one than its parent
	into: Option<Target>,
	/// the state of the repository that all of this was read in
	operation: Option<String>,
	/// the last answer stays until the next one is there, so that nothing flickers
	known: Loaded<Rewriting>,
	/// whether it is of another choice than the one in the list
	is_looking: bool,
	others: Option<(Entity<SelectState<SearchableVec<Choice>>>, Subscription)>,
	editor: Entity<MessageEditor>,
	/// what the fields began with, and what they would begin with now
	filled: Option<String>,
	offered: String,
	/// the descriptions of the change that it goes into and of the change itself, with what was typed for them
	texts: [String; 2],
	/// the texts that are in there, which have done their work once jj has the message
	waiting: [Option<Waiting>; 2],
	/// those that went into the fields, which nobody needs anymore once it is done
	used: [Option<Waiting>; 2],
	pub(super) picker: PartsPicker,
	/// what i wrote myself, under the name of the change
	draft: Option<Draft>,
	sending: Option<u64>,
	/// whether something else is in its place, until i come back to it
	is_left: bool,
	split: Entity<ResizableState>,
	_reading: Option<Task<()>>,
	_hearing: [Subscription; 4],
	_outliving: [Subscription; 3],
}

impl EventEmitter<Closed> for RewriteView {}

impl Typing for RewriteView {
	fn draft(&mut self) -> &mut Option<Draft> {
		&mut self.draft
	}

	fn unwritten(&self, cx: &App) -> (String, String) {
		if self.is_edited(cx) { self.editor.read(cx).typed(cx) } else { Default::default() }
	}

	fn sending(&self) -> Option<(u64, Entity<Session>)> {
		Some((self.sending?, self.session.clone()))
	}
}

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
			cx.subscribe(&editor, |this, _, _: &Edited, cx| this.keep_soon(cx)),
		];
		Self {
			picker: PartsPicker::new(cx),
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
			texts: Default::default(),
			waiting: [None, None],
			used: [None, None],
			draft: None,
			sending: None,
			is_left: false,
			split: cx.new(|_| ResizableState::default()),
			_reading: None,
			_hearing: hearing,
			_outliving: Self::outlive(cx),
		}
	}

	pub fn is_for(&self, way: Way, change: &Target, cx: &App) -> bool {
		let is_current = *change == Target::Current && self.session.read(cx).is_current(&self.change);
		self.way == way && (self.change == *change || is_current)
	}

	pub(super) fn is_known(&self) -> bool {
		self.known.ready().is_some()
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
		let (way, change, into) = (self.way, self.change.clone(), self.into.clone());
		self.is_looking = true;
		cx.notify();
		self._reading = Some(cx.spawn_in(window, async move |this, cx| {
			let mut known = match way {
				Way::Squash => repository.squashing(&change, into.as_ref()).await,
				Way::Split => repository.splitting(&change).await,
			};
			let files = this.update(cx, |this, cx| {
				let mine = known.as_ref().ok().and_then(|known| this.begin_draft(&known.change, cx));
				let changes = known.iter().map(|known| [known.into.as_ref(), Some(&known.change)]);
				let files = changes.map(|changes| changes.map(|one| DescribeArea::file(this.session.read(cx), one?))).next();
				(files, mine)
			});
			let Ok((files, mine)) = files else {
				// the view was closed
				return;
			};
			let diffs = known.as_mut().map(|known| mem::take(&mut known.files)).unwrap_or_default();
			let read = async move {
				let kept = files.unwrap_or_default().map(|file| file.map(|file| (file.clone(), file.read())));
				let mine = match mine {
					Some(mine) => mine.recv().await.ok(),
					None => None,
				};
				(kept, mine, PartsPicker::drawn(&diffs), diffs)
			};
			let (kept, mine, drawn, diffs) = cx.background_spawn(read).await;
			this
				.update_in(cx, |this, window, cx| {
					this.is_looking = false;
					match known {
						Ok(known) => {
							this.take_files(diffs, drawn, this.way == Way::Squash, cx);
							this.take_in(known, kept, window, cx);
							if let Some(mine) = mine {
								this.restore(&mine, window, cx);
							}
						}
						// what i wrote is still in the fields
						Err(failure) => this.known = Loaded::Failed(failure),
					}
					cx.notify();
				})
				.ok();
		}));
	}

	/// asks the disk for what i wrote here the last time, as soon as it is known for which change
	fn begin_draft(&mut self, change: &Details, cx: &App) -> Option<Receiver<(String, String)>> {
		// one that was asked for and never got here is asked for again
		if self.draft.as_ref().is_some_and(|draft| draft.is_restored) {
			return None;
		}
		let (name, target) = (self.label().to_lowercase(), Seen::of(change)?.target);
		let file = self.session.read(cx).repository.jj()?.draft(&format!("{name}-{}", DescribeArea::name(&target)));
		let (draft, restored) = Draft::new(file, cx);
		self.draft = Some(draft);
		Some(restored)
	}

	/// puts what i wrote the last time into the fields, behind what i typed before the disk had it ready
	fn restore(&mut self, mine: &(String, String), window: &mut Window, cx: &mut Context<Self>) {
		let Some(draft) = &mut self.draft else {
			return;
		};
		draft.is_restored = true;
		if *mine != Default::default() {
			let typed = Draft::joined(&self.unwritten(cx), mine);
			self.editor.update(cx, |editor, cx| editor.fill_up(&typed, window, cx));
		}
	}

	/// shows what jj said, where a text that was typed for one of the changes takes the place of what jj has
	fn take_in(&mut self, known: Rewriting, kept: [Option<Waiting>; 2], window: &mut Window, cx: &mut Context<Self>) {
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
		// what gets a change of its own begins without words, while the rest keeps those that jj has
		let change = (self.way == Way::Squash).then_some(&known.change);
		let text = |details: Option<&Details>, waiting: &Option<Waiting>| match (waiting, details) {
			(Some((_, (subject, body))), _) => MessageEditor::message(subject, body),
			(None, Some(details)) => String::from_utf8_lossy(&details.message).into_owned(),
			(None, None) => String::new(),
		};
		let [into, from] = [(known.into.as_ref(), &waiting[0]), (change, &waiting[1])];
		self.texts = [text(into.0, into.1), text(from.0, from.1)];
		self.waiting = waiting;
		self.offer(window, cx);
		let is_same = self.known.ready().is_some_and(|was| was.others == known.others && was.into == known.into);
		if !is_same || self.others.is_none() {
			self.fill_others(&known, window, cx);
		}
		self.known = Loaded::Ready(known);
	}

	/// whether all of the change goes, which is what becomes of one without any file too
	fn is_whole(&self) -> bool {
		self.way == Way::Squash && self.picker.picks.is_all()
	}

	/// puts the words into the fields that fit what is picked, as long as i didn't write there
	/// a change that only gives some of its files away keeps its own description
	pub(super) fn offer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let [into, from] = &self.texts;
		self.offered = match (self.way, self.is_whole()) {
			(Way::Squash, false) => into.clone(),
			(Way::Squash, true) | (Way::Split, _) => Self::joined(into, from),
		};
		if !self.is_edited(cx) && self.filled.as_ref() != Some(&self.offered) {
			self.fill(window, cx);
		}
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
		if self.way == Way::Squash && !self.is_whole() {
			self.used[1] = None;
		}
	}

	/// both descriptions in the order that jj would put them into an editor
	fn joined(into: &str, from: &str) -> String {
		match (into.trim(), from.trim()) {
			(_, "") => String::from(into),
			("", _) => String::from(from),
			_ => format!("{}\n\n{from}", into.trim_end()),
		}
	}

	fn fill_others(&mut self, known: &Rewriting, window: &mut Window, cx: &mut Context<Self>) {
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

	fn label(&self) -> &'static str {
		match self.way {
			Way::Squash => "Squash",
			Way::Split => "Split",
		}
	}

	fn can_go(&self) -> bool {
		let has_all = self.known.ready().is_some_and(|known| match self.way {
			Way::Squash => known.into.is_some() && (self.is_whole() || !self.picker.picks.is_empty()),
			// a half with nothing in it is what a new change is for
			Way::Split => !self.picker.picks.is_empty() && !self.picker.picks.is_all(),
		});
		has_all && self.sending.is_none() && !self.is_looking
	}

	fn go(&mut self, cx: &mut Context<Self>) {
		let Some(known) = self.known.ready().filter(|_| self.can_go()) else {
			return;
		};
		let Some(change) = Seen::of(&known.change) else {
			return;
		};
		let message = self.editor.read(cx).written(cx);
		let message = if message.trim().is_empty() { String::new() } else { message };
		let action = match (self.way, known.into.as_ref().and_then(Seen::of)) {
			(Way::Squash, None) => return,
			(Way::Squash, Some(into)) => {
				let parts = (!self.is_whole()).then(|| self.picker.picks.parts());
				jj::Action::Squash { from: change, into, parts, message }
			}
			(Way::Split, _) => jj::Action::Split { change, parts: self.picker.picks.parts(), message },
		};
		// what i wrote for a change that stays isn't used up, whatever stood in the fields before
		if self.way == Way::Squash && !self.is_whole() {
			self.used[1] = None;
		}
		self.sending = Some(self.session.update(cx, |session, cx| session.act(action, cx)));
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
	fn words(&self, known: &Rewriting, cx: &App) -> String {
		let short = |details: &Details| {
			let revision = details.revision.as_ref();
			revision.map(|revision| revision.change.short().to_string()).unwrap_or_default()
		};
		let bookmarks = |goes: [&str; 2]| match &self.bookmarks(known, cx)[..] {
			[] => String::new(),
			[bookmark] => format!(" Its bookmark {bookmark} {}.", goes[0]),
			bookmarks => format!(" Its bookmarks {} {}.", bookmarks.join(", "), goes[1]),
		};
		let on_top = match known.on_top {
			0 => String::new(),
			1 => String::from(" The change on top is rebased."),
			count => format!(" {} on top are rebased.", Changeset::counted(count, "change", "changes")),
		};
		match (self.way, &known.into) {
			(Way::Squash, None) => String::from(match known.others.is_empty() {
				true => "There's no change below or on top that it can go into.",
				false => "Choose the change that it goes into.",
			}),
			(Way::Squash, Some(_)) if !self.is_whole() && self.picker.picks.is_empty() => {
				String::from("Select what goes into the other change.")
			}
			(Way::Squash, Some(into)) if !self.is_whole() => {
				let (counted, goes) = (self.picker.picks.counted(), if self.picker.picks.is_one() { "goes" } else { "go" });
				let (from, into) = (short(&known.change), short(into));
				format!("{counted} {goes} into {into}. The rest stays in {from}, with its own description.{on_top}")
			}
			(Way::Squash, Some(into)) => {
				let bookmarks = bookmarks(["moves along", "move along"]);
				let goes_on = match self.session.read(cx).is_current(&self.change) {
					true => " You go on in a new, empty change.",
					false => "",
				};
				format!("All of {} goes into {}.{bookmarks}{on_top}{goes_on}", short(&known.change), short(into))
			}
			(Way::Split, _) => {
				let message = String::from_utf8_lossy(&known.change.message);
				let keeps = match message.lines().next().filter(|first| !first.is_empty()) {
					Some(first) => format!(" and keeps the description \u{201c}{first}\u{201d}"),
					None => String::new(),
				};
				let bookmarks = bookmarks(["stays with the rest", "stay with the rest"]);
				format!("The rest goes into a new change on top{keeps}.{bookmarks}{on_top}")
			}
		}
	}

	fn bookmarks(&self, known: &Rewriting, cx: &App) -> Vec<String> {
		let references = self.session.read(cx).references.ready();
		let branches = references.into_iter().flat_map(|references| &references.branches);
		let here = branches.filter(|branch| branch.commit == known.change.hash);
		here.map(|branch| branch.name.to_string_lossy().into_owned()).collect()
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
		let picked = (self.way == Way::Split).then(|| {
			let words = format!("Selected: {}", self.picker.picks.counted());
			div().debug_selector(|| words.clone()).font_weight(FontWeight::MEDIUM).child(words)
		});
		let lost = self
			.picker
			.has_lost
			.then(|| quiet().child("Some files changed since you picked lines of them, so those aren't selected anymore."));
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
		let go = Button::new("go").debug_selector(|| String::from("rewrite")).label(self.label()).primary();
		let go = go.off(!self.can_go()).loading(is_sending).on_click(cx.listener(|this, _, _, cx| this.go(cx)));
		v_flex()
			.flex_none()
			.p_3()
			.gap_3()
			.children(others)
			.children(picked)
			.children(lost)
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
		let (icon, title) = match self.way {
			Way::Squash => (IconName::Combine, "Squashing"),
			Way::Split => (IconName::Scissors, "Splitting"),
		};
		let heading = Screen::heading(icon, title, change, cx);
		let left = v_flex().size_full().border_r_1().border_color(cx.theme().border).child(heading);
		let left = left.child(self.form(cx)).child(self.part_list(cx));
		let halves = h_resizable("rewrite")
			.with_state(&self.split)
			.child(resizable_panel().size(px(460.)).size_range(Gooey::LIST).child(left))
			.child(resizable_panel().size_range(Gooey::DETAILS).child(self.part_lines(cx)));
		// also with the keyboard in the list of files
		div().size_full().on_action(cx.listener(|this, _: &Commit, _, cx| this.go(cx))).child(halves)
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
	fn restore_test_words_outlast_the_app_until_they_are_used_or_called_off() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_edited();
		let change = sandbox.jj_change(&folder, "@");
		let drafted = |way: &str| sandbox.drafted(&folder, &format!("{way}-{change}"));
		{
			let mut app = TestAppContext::single();
			let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
			for (button, way) in [("toolbar Squash", "squash"), ("toolbar Split", "split")] {
				let view = shown.rewrite(button);
				shown.pause();
				assert_eq!(drafted(way), Default::default(), "{way}");
				shown.write(&view, way, "my words");
				shown.pause();
				shown.until("kept", |_| (drafted(way) == Sandbox::draft(way, "my words")).then_some(()));
			}
			// a jj that still runs would keep the one of the next app waiting, as both are in this process
			shown.settle();
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.rewrite("toolbar Split");
		assert_eq!(shown.typed(&view), Sandbox::draft("split", "my words"));
		shown.click("cancel rewrite", Modifiers::none());
		shown.until("called off", |_| (drafted("split") == Default::default()).then_some(()));
		let view = shown.rewrite("toolbar Squash");
		assert_eq!(shown.typed(&view), Sandbox::draft("squash", "my words"));
		shown.click("rewrite", Modifiers::none());
		shown.until("used", |_| (drafted("squash") == Default::default()).then_some(()));
		assert_eq!(sandbox.jj_id(&folder, "@- & description(exact:\"squash\\n\\nmy words\\n\")").len(), 40);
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
	fn go_test_lines_that_i_picked_get_a_change_of_their_own_and_picks_outlast_an_edit_elsewhere() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("clone");
		for name in ["a", "b", "c"] {
			fs::write(folder.join(name), "1\n2\n3\n").expect("written");
		}
		sandbox.jj(&folder, &["commit", "--message=before"]);
		for name in ["a", "b"] {
			fs::write(folder.join(name), "one\n2\nthree\n").expect("written");
		}
		sandbox.jj(&folder, &["describe", "--message=all of it"]);
		let change = sandbox.jj_change(&folder, "@");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.rewrite("toolbar Split");
		let can_go = |shown: &mut Shown| view.read_with(shown.cx, |view, _| view.can_go());
		assert!(!can_go(&mut shown));
		// the heading of the hunk, the line that is gone and the one in its place
		shown.click("line 1", Modifiers::none());
		shown.click("line 2", Modifiers::none());
		shown.click("pick b", Modifiers::none());
		shown.place("Selected: 1 file and 2 lines");
		fs::write(folder.join("c"), "1\n").expect("written");
		shown.known(&view);
		shown.until("the edit", |shown| {
			view.read_with(shown.cx, |view, _| (view.picker.picks.files().len() == 3).then_some(()))
		});
		shown.place("Selected: 1 file and 2 lines");
		shown.write(&view, "picked", "");
		shown.click("rewrite", Modifiers::none());
		shown.until("closed", |shown| shown.rewrite_view().is_none().then_some(()));
		assert_eq!(sandbox.jj_change(&folder, "@- & subject(picked)"), change);
		let show = |name| sandbox.jj(&folder, &["file", "show", "--revision=@-", name]).output;
		assert_eq!(["a", "b", "c"].map(show), [&b"one\n2\n3\n"[..], b"one\n2\nthree\n", b"1\n2\n3\n"]);
		assert_eq!(sandbox.jj_id(&folder, "@ & subject(\"all of it\")").len(), 40);
		assert_eq!(fs::read_to_string(folder.join("a")).expect("the file"), "one\n2\nthree\n");
		// everything is no split
		let view = shown.rewrite("toolbar Split");
		for name in ["pick a", "pick c"] {
			assert!(name == "pick a" || view.read_with(shown.cx, |view, _| view.can_go()));
			shown.click(name, Modifiers::none());
		}
		view.read_with(shown.cx, |view, _| assert!(view.picker.picks.is_all() && !view.can_go()));
	}

	#[test]
	fn go_test_some_lines_go_into_the_change_below_which_keeps_its_own_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("clone");
		fs::write(folder.join("a"), "1\n2\n3\n").expect("written");
		sandbox.jj(&folder, &["commit", "--message=below"]);
		fs::write(folder.join("a"), "one\n2\nthree\n").expect("written");
		sandbox.jj(&folder, &["describe", "--message=above"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.rewrite("toolbar Squash");
		let words = |shown: &mut Shown| {
			view.read_with(shown.cx, |view, cx| String::from(view.editor.read(cx).written(cx).trim_end()))
		};
		assert_eq!(words(&mut shown), "below\n\nabove");
		// the first edit stays behind, so the words of this change do as well
		shown.click("line 1", Modifiers::none());
		shown.click("line 2", Modifiers::none());
		assert_eq!(words(&mut shown), "below");
		shown.click("pick a", Modifiers::none());
		assert_eq!(words(&mut shown), "below\n\nabove");
		shown.click("line 1", Modifiers::none());
		shown.click("line 2", Modifiers::none());
		shown.click("rewrite", Modifiers::none());
		shown.until("closed", |shown| shown.rewrite_view().is_none().then_some(()));
		let show = |revset| sandbox.jj(&folder, &["file", "show", "--revision", revset, "a"]).output;
		assert_eq!(show("@- & subject(below)"), b"1\n2\nthree\n");
		assert_eq!(show("@ & subject(above)"), b"one\n2\nthree\n");
	}

	#[test]
	fn joined_test_nothing_is_added_where_one_of_them_has_no_words() {
		assert_eq!(RewriteView::joined("one\n", "two\n\nmore\n"), "one\n\ntwo\n\nmore\n");
		assert_eq!(RewriteView::joined("one\n", ""), "one\n");
		assert_eq!(RewriteView::joined("", "two\n"), "two\n");
		assert_eq!(RewriteView::joined("", ""), "");
	}

	// hostile tests of what lies between the screens

	#[test]
	fn go_test_command_return_in_the_file_list_makes_no_new_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_edited();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let current = sandbox.jj_change(&folder, "@");
		let _view = shown.rewrite("toolbar Squash");
		shown.click("part edit", Modifiers::none());
		shown.cx.simulate_keystrokes("cmd-enter");
		shown.settle();
		shown.settle();
		let log =
			sandbox.jj(&folder, &["log", "--no-graph", "--template=description.first_line() ++ \"|\" ++ empty ++ \"\\n\""]);
		let log = String::from_utf8_lossy(&log.output).into_owned();
		let is_open = shown.rewrite_view().is_some();
		let now = sandbox.jj_change(&folder, "@");
		assert!(now == current || !is_open, "screen open: {is_open}, a new change began behind it:\n{log}");
	}

	#[test]
	fn pick_all_test_keys_in_the_file_list_reach_no_hidden_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_edited();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.rewrite("toolbar Squash");
		shown.click("part edit", Modifiers::none());
		shown.cx.simulate_keystrokes("cmd-a");
		let has_focus = view.update_in(shown.cx, |view, window, _| view.picker.focus.is_focused(window));
		shown.cx.simulate_keystrokes("cmd-shift-backspace");
		shown.cx.run_until_parked();
		let asks = shown.asks();
		assert!(has_focus && !asks, "focus stays: {has_focus}, asks about hidden files: {asks}");
	}

	/// two files in the change so that one can go
	fn two_files(sandbox: &Sandbox) -> PathBuf {
		let folder = sandbox.jj_edited();
		fs::write(folder.join("other"), "1\n").expect("written");
		folder
	}

	#[test]
	fn finished_test_squash_that_ends_while_another_repository_shows_is_over_when_i_come_back() {
		let sandbox = Sandbox::new();
		let folder = two_files(&sandbox);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.rewrite("toolbar Squash");
		shown.click("pick edit", Modifiers::none());
		shown.write(&view, "two with the other", "");
		let held = shown.holds_up(crate::jj::Action::Describe {
			target: crate::jj::Target::Change(sandbox.jj_change(&folder, "@--")),
			was: String::from("one\n"),
			message: String::from("one\n"),
		});
		shown.click("rewrite", Modifiers::none());
		assert!(view.read_with(shown.cx, |view, _| view.is_sending()));
		shown.open(&sandbox.root().join("beside"));
		held.try_send(Ok(())).expect("held");
		shown.until("squashed", |_| {
			let found = sandbox.jj(&folder, &["log", "--no-graph", "--revisions=@-", "--template=description"]);
			(found.output == b"two with the other\n").then_some(())
		});
		shown.until("heard", |shown| view.read_with(shown.cx, |view, _| !view.is_sending()).then_some(()));
		shown.open(&folder);
		shown.settle();
		let again = shown.rewrite("toolbar Squash");
		let typed = shown.typed(&again);
		assert!(again != view && typed == Sandbox::draft("two with the other", ""), "same: {}, {typed:?}", again == view);
	}

	#[test]
	fn finished_test_screen_that_closes_leaves_the_keyboard_in_a_dialog() {
		let sandbox = Sandbox::new();
		let folder = two_files(&sandbox);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let _view = shown.rewrite("toolbar Squash");
		let held = shown.holds_up(crate::jj::Action::Describe {
			target: crate::jj::Target::Change(sandbox.jj_change(&folder, "@--")),
			was: String::from("one\n"),
			message: String::from("one\n"),
		});
		shown.click("rewrite", Modifiers::none());
		shown.cx.simulate_keystrokes("cmd-b");
		shown.cx.run_until_parked();
		assert!(shown.asks());
		shown.cx.simulate_input("na");
		let before = shown.cx.update(gpui_component::WindowExt::has_focused_input);
		assert!(before, "the field of the dialog has the keyboard at first");
		held.try_send(Ok(())).expect("held");
		shown.until("closed", |shown| shown.rewrite_view().is_none().then_some(()));
		shown.cx.run_until_parked();
		let after = shown.cx.update(gpui_component::WindowExt::has_focused_input);
		assert!(shown.asks() && after, "the dialog is open and lost the keyboard");
	}

	#[test]
	fn finished_test_words_in_the_history_go_along_only_where_they_belong() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_edited();
		let two = sandbox.jj_id(&folder, "subject(two)");
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-1");
		shown.settle();
		let two_row = shown.row_of(&two);
		shown.click(two_row, Modifiers::none());
		shown.click("details Describe", Modifiers::none());
		shown.place("cancel describe");
		shown.cx.simulate_input("X");
		shown.cx.run_until_parked();
		// the current change goes into the one whose words are half written
		shown.cx.simulate_keystrokes("cmd-2");
		let view = shown.rewrite("toolbar Squash");
		let typed = shown.typed(&view);
		assert!(typed.0.contains('X'), "{typed:?}");
		shown.click("rewrite", Modifiers::none());
		shown.until("closed", |shown| shown.rewrite_view().is_none().then_some(()));
		shown.settle();
		shown.cx.simulate_keystrokes("cmd-1");
		shown.settle();
		let now = sandbox.jj_id(&folder, "@-");
		let row = shown.row_of(&now);
		shown.click(row, Modifiers::none());
		shown.place("details Describe");
		shown.cx.executor().advance_clock(std::time::Duration::from_secs(1));
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("cancel describe").is_none(), "fields with words that were used are there again");
	}

	#[test]
	fn render_test_search_field_is_not_there_beside_a_screen() {
		let sandbox = Sandbox::new();
		let folder = two_files(&sandbox);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-1");
		shown.settle();
		shown.place("search field");
		shown.rewrite("toolbar Squash");
		assert!(shown.cx.debug_bounds("search field").is_none());
	}

	#[test]
	fn go_test_words_for_the_change_that_stays_outlast_a_squash_of_some_files() {
		let sandbox = Sandbox::new();
		let folder = two_files(&sandbox);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let change = sandbox.jj_change(&folder, "@");
		shown.cx.simulate_keystrokes("cmd-shift-c");
		shown.cx.simulate_input("about the rest");
		shown.cx.run_until_parked();
		let view = shown.rewrite("toolbar Squash");
		assert_eq!(shown.typed(&view), Sandbox::draft("two", "about the rest"));
		// the words come first, and only then the files
		shown.write(&view, "two with the other", "");
		shown.click("pick edit", Modifiers::none());
		shown.click("rewrite", Modifiers::none());
		shown.until("closed", |shown| shown.rewrite_view().is_none().then_some(()));
		shown.settle();
		assert_eq!(sandbox.jj_change(&folder, "@"), change);
		let area = shown.working_copy();
		let typed = area.read_with(shown.cx, |view, cx| {
			let area = view.describe_area(cx).expect("fields");
			area.read(cx).typed_for_test(cx)
		});
		let all = sandbox.jj(&folder, &["log", "--no-graph", "--template=description ++ \"|\""]);
		assert_eq!(typed, Sandbox::draft("about the rest", ""), "{}", String::from_utf8_lossy(&all.output));
	}

	#[test]
	fn new_test_double_click_begins_one_change() {
		let sandbox = Sandbox::new();
		let folder = two_files(&sandbox);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let mut counts = Vec::new();
		for button in ["toolbar New", "new change"] {
			let count = |sandbox: &Sandbox| sandbox.jj(&folder, &["log", "--no-graph", "--template=\".\""]).output.len();
			let before = count(&sandbox);
			let place = shown.place(button);
			shown.click_twice(place, Modifiers::none());
			shown.settle();
			counts.push(count(&sandbox) - before);
		}
		assert_eq!(counts, [1, 1]);
	}

	#[test]
	fn close_test_button_of_the_evolution_log_is_in_sight_beside_a_long_description() {
		let sandbox = Sandbox::new();
		let folder = two_files(&sandbox);
		let words = String::leak("words and ".repeat(60));
		sandbox.jj(&folder, &["describe", "--message", words]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned()).expect("a session");
		let topic = crate::ui::screen::Topic::Evolution(crate::jj::Target::Current);
		session.update(shown.cx, |_, cx| cx.emit(crate::ui::screen::ScreenWanted(topic)));
		shown.place("version 0");
		let place = shown.place("close evolution");
		assert!(place.x < gpui::px(680.), "{place:?}");
		let current = sandbox.jj_change(&folder, "@");
		shown.cx.simulate_keystrokes("cmd-enter");
		shown.settle();
		shown.settle();
		assert_eq!(sandbox.jj_change(&folder, "@"), current, "a new change behind the evolution log");
	}
}
