use {
	super::{
		Commit,
		draft::Draft,
		line_counts::WorkingLines,
		message_editor::{Edited, MessageEditor},
		off::Off,
		session::{Finished, Session},
	},
	crate::{
		jj::{self, Target},
		vcs::{Details, DraftFile, Person},
	},
	gpui::{
		App, AppContext, Context, Entity, EventEmitter, FocusHandle, Global, IntoElement, ParentElement, Render,
		SharedString, Styled, Subscription, Task, WeakEntity, Window, div, prelude::*,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::{Button, ButtonVariants},
		h_flex, v_flex,
	},
	gpui_kit_assets::IconName,
	std::collections::BTreeMap,
};

/// what was typed last for each description since the app started, because the fields of a change can come back before
/// the disk has what was in them
#[derive(Default)]
struct Typed(BTreeMap<DraftFile, (String, String)>);

impl Global for Typed {}

/// the description of this change is to be written, for the view that has the change
pub struct DescribeWanted(pub String);

impl EventEmitter<DescribeWanted> for Session {}

/// jj has the description or i called it off, for the view that showed the fields for it
pub struct Ended;

impl EventEmitter<Ended> for DescribeArea {}

/// the description of one change of jj in fields, which belong to that change for as long as they are there
pub struct DescribeArea {
	session: Entity<Session>,
	/// the letters of the change
	change: String,
	/// the version of it that is known
	commit: String,
	target: Target,
	/// whether the files on the disk belong to it, which has its fields for as long as that is so
	is_current: bool,
	/// how much is in it, which the details of any other change say already
	lines: Option<Entity<WorkingLines>>,
	author: Person,
	/// what jj has, which the fields began with
	described: String,
	/// what of it was on screen last, and nothing before that, because only what i saw is mine to write over
	seen: String,
	/// whether that came after what i typed, which stays in the fields, so that jj's has to be told beside them
	is_told: bool,
	editor: Entity<MessageEditor>,
	file: DraftFile,
	draft: Draft,
	/// what was last taken from the draft or put into it, which another window can have made use of since
	kept: (String, String),
	/// where the keyboard goes once the text has done its work
	afterwards: FocusHandle,
	/// the disk is asked for the draft of the last time
	restoring: Option<Task<()>>,
	/// which change of the session gives jj the description, and that description
	sending: Option<(u64, String)>,
	_subscriptions: [Subscription; 5],
}

impl DescribeArea {
	/// the fields for a change as jj has it, and nothing where that was no change of jj
	pub fn new(
		session: &Entity<Session>,
		details: &Details,
		is_current: bool,
		afterwards: FocusHandle,
		window: &mut Window,
		cx: &mut App,
	) -> Option<Entity<Self>> {
		let change = &details.revision.as_ref()?.change;
		let (letters, target) = (change.letters.clone(), change.target(&details.hash));
		let repository = session.read(cx).repository.clone();
		// the current one stays the current one while every edit gives it another hash
		let file = match is_current {
			true => repository.jj()?.draft(&letters),
			false => repository.jj()?.draft(Self::name(&target)),
		};
		let described = String::from_utf8_lossy(&details.message).into_owned();
		let (session, author) = (session.clone(), details.author.clone());
		Some(cx.new(|cx| {
			let editor = cx.new(|cx| {
				let mut editor = MessageEditor::new(repository, window, cx);
				editor.fill(&MessageEditor::fields(&described), Some(described.clone()), window, cx);
				editor
			});
			let (draft, restored) = Draft::new(file.clone(), cx);
			let typed = cx.try_global::<Typed>().and_then(|typed| typed.0.get(&file)).cloned();
			let restoring = cx.spawn_in(window, async move |this: WeakEntity<Self>, cx| {
				let Ok(kept) = restored.recv().await else {
					return;
				};
				let kept = typed.unwrap_or(kept);
				this.update_in(cx, |this, window, cx| this.restore(&kept, window, cx)).ok();
			});
			Self {
				_subscriptions: [
					cx.subscribe(&session, Self::finished),
					cx.observe(&editor, |_, _, cx| cx.notify()),
					cx.subscribe(&editor, |this, _, _: &Edited, cx| {
						// fields for the same change can take over at any moment
						this.remember(cx);
						this.draft.keep_soon(cx, |this, cx| this.keep(cx));
					}),
					// what was typed in the last moment is not written down yet
					cx.on_release(Self::released),
					cx.on_app_quit(|this, cx| {
						let last = this.keep_the_last(cx);
						async move {
							last.await;
						}
					}),
				],
				lines: is_current.then(|| WorkingLines::new(&session, cx)),
				session,
				change: letters,
				commit: details.hash.clone(),
				target,
				is_current,
				author,
				described,
				seen: String::new(),
				is_told: false,
				editor,
				file,
				draft,
				kept: Default::default(),
				afterwards,
				restoring: Some(restoring),
				sending: None,
			}
		}))
	}

	/// the letters of the change that the text is for
	pub fn change(&self) -> &str {
		&self.change
	}

	/// where a text waits that was typed for a change and that jj doesn't have yet
	pub fn file(session: &Session, details: &Details) -> Option<DraftFile> {
		let change = &details.revision.as_ref()?.change;
		let target = change.target(&details.hash);
		let name = if session.is_current(&target) { &change.letters } else { Self::name(&target) };
		Some(session.repository.jj()?.draft(name))
	}

	/// that text, where `kept` is what the disk has of it
	pub fn waiting(file: &DraftFile, kept: (String, String), cx: &App) -> Option<(String, String)> {
		let typed = cx.try_global::<Typed>().and_then(|typed| typed.0.get(file));
		Some(typed.cloned().unwrap_or(kept)).filter(|text| *text != Default::default())
	}

	/// lets go of it once it was made use of elsewhere, unless it is another one by now
	pub fn forget(session: &Entity<Session>, file: DraftFile, text: (String, String), window: &mut Window, cx: &mut App) {
		let area = session.read(cx).describing.as_ref().and_then(WeakEntity::upgrade);
		if let Some(area) = area.filter(|area| area.read(cx).file == file) {
			area.update(cx, |area, cx| {
				if area.unwritten(cx) == text {
					area.show_described(window, cx);
					area.keep(cx);
				}
			});
			return;
		}
		let typed = cx.default_global::<Typed>();
		if typed.0.get(&file).is_none_or(|typed| *typed == text) {
			typed.0.remove(&file);
			cx.background_spawn(async move { file.keep(&text, &Default::default()) }).detach();
		}
	}

	/// what a text for a change beside the current one is filed under
	pub fn name(target: &Target) -> &str {
		match target {
			Target::Current => "@",
			Target::Change(name) | Target::Commit(name) => name,
			// only a change itself has fields
			Target::Latest | Target::Bookmark(_) | Target::RemoteBookmark { .. } | Target::Tag(_) => "",
		}
	}

	/// whether these are the fields for exactly this version, also where the change came to have others since
	pub fn is_for(&self, target: &Target, commit: &str) -> bool {
		self.target == *target || self.commit == commit
	}

	/// whether a text waits for its fields, where `kept` is what the disk has of it
	pub fn has_text(file: &DraftFile, kept: bool, cx: &App) -> bool {
		let typed = cx.try_global::<Typed>().and_then(|typed| typed.0.get(file));
		typed.map_or(kept, |typed| *typed != Default::default())
	}

	/// the description that the fields stand for, which is the one of jj to the letter where nothing was typed
	fn text(&self, cx: &App) -> String {
		let written = self.editor.read(cx).written(cx);
		match written == self.described {
			true => written,
			// without a first line there is no empty one after it
			false => String::from(written.trim_start_matches('\n')),
		}
	}

	pub fn is_edited(&self, cx: &App) -> bool {
		self.text(cx) != self.described
	}

	/// what is to outlive the fields, which is nothing where jj has it
	fn unwritten(&self, cx: &App) -> (String, String) {
		match self.is_edited(cx) {
			true => self.editor.read(cx).typed(cx),
			false => Default::default(),
		}
	}

	/// has the text at hand for fields of the same change, unless it is what these took from there, and gives it back
	fn remember(&mut self, cx: &mut App) -> (String, String) {
		let now = self.unwritten(cx);
		if self.draft.is_restored && now != self.kept {
			self.kept.clone_from(&now);
			cx.default_global::<Typed>().0.insert(self.file.clone(), now.clone());
		}
		now
	}

	fn keep(&mut self, cx: &mut Context<Self>) {
		let now = self.remember(cx);
		self.draft.keep(now, cx);
	}

	fn keep_the_last(&mut self, cx: &mut App) -> Task<(String, String)> {
		let now = self.remember(cx);
		// where the file is gone another window has made use of the text
		self.draft.keep_the_last(now, self.draft.is_restored, cx)
	}

	/// writes down what was typed in the last moment, which a change that goes on without the window takes off the
	/// disk again
	fn released(&mut self, cx: &mut App) {
		let last = self.keep_the_last(cx);
		let Some((ticket, message)) = self.sending.take().filter(|(_, message)| *message == self.text(cx)) else {
			return last.detach();
		};
		let (file, text) = (self.file.clone(), MessageEditor::fields(&message));
		let is_used = move |_: &Entity<Session>, finished: &Finished, cx: &mut App| {
			let is_used = finished.result.is_ok();
			let typed = cx.default_global::<Typed>();
			if is_used && typed.0.get(&file) == Some(&text) {
				typed.0.remove(&file);
			}
			is_used
		};
		Draft::forget_after(self.file.clone(), last, ticket, &self.session, is_used, cx);
	}

	/// puts the text of the last time into the fields, behind what i typed before the disk had it ready
	fn restore(&mut self, kept: &(String, String), window: &mut Window, cx: &mut Context<Self>) {
		(self.restoring, self.draft.is_restored) = (None, true);
		self.kept.clone_from(kept);
		// jj can have it since, where the app ended between the two
		if *kept == Default::default() || *kept == MessageEditor::fields(&self.described) {
			return self.keep(cx);
		}
		let draft = Draft::joined(&self.unwritten(cx), kept);
		self.editor.update(cx, |editor, cx| editor.fill_up(&draft, window, cx));
		self.is_told = !self.described.is_empty();
		cx.notify();
	}

	/// takes in what jj says about the change now, whose description gets into the fields where nothing was typed
	pub fn take_in(&mut self, details: &Details, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(revision) = &details.revision {
			self.target = revision.change.target(&details.hash);
		}
		if self.commit == details.hash {
			return;
		}
		self.commit.clone_from(&details.hash);
		self.author = details.author.clone();
		let described = String::from_utf8_lossy(&details.message).into_owned();
		if described != self.described {
			let is_edited = self.is_edited(cx);
			self.described = described;
			match is_edited {
				true => {
					let described = self.described.clone();
					self.editor.update(cx, |editor, _| editor.replaces(described));
					self.is_told = self.is_edited(cx);
				}
				false => self.show_described(window, cx),
			}
			self.keep(cx);
		}
		cx.notify();
	}

	/// puts the description of jj into the fields
	fn show_described(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.is_told = false;
		let described = self.described.clone();
		let fields = MessageEditor::fields(&described);
		self.editor.update(cx, |editor, cx| editor.fill(&fields, Some(described), window, cx));
	}

	/// what jj has once everything is done that was asked for, with the words that are mine to write over
	fn before(&self) -> (&str, &str) {
		match &self.sending {
			Some((_, sent)) => (sent, sent),
			None => (&self.described, &self.seen),
		}
	}

	/// gives the change the description in the fields
	pub fn describe(&mut self, cx: &mut Context<Self>) {
		if self.sending.is_some() || !self.is_edited(cx) {
			return;
		}
		let (target, was, message) = (self.target.clone(), self.seen.clone(), self.text(cx));
		self.send(jj::Action::Describe { target, was, message: message.clone() }, message, cx);
	}

	/// begins a new change on top of this one, and what was typed for it goes along in the same step
	pub fn new_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let new = jj::Action::New(self.target.clone());
		self.take_along(new, window, cx);
	}

	/// the same for an action that only begins the change
	pub fn take_along(&mut self, new: jj::Action, window: &mut Window, cx: &mut Context<Self>) {
		// what i type from now on is for no change that is there yet
		self.leave(window, cx);
		let message = self.text(cx);
		let (described, was) = self.before();
		if message == described {
			self.session.update(cx, |session, cx| session.act(new, cx));
			return;
		}
		let (change, was) = (self.change.clone(), String::from(was));
		self.send(jj::Action::Commit { change, was, message: message.clone() }, message, cx);
	}

	/// lets the keyboard go where it belongs without these fields
	pub fn leave(&self, window: &mut Window, cx: &mut App) {
		if self.has_focus(window, cx) {
			self.afterwards.focus(window, cx);
		}
	}

	/// leaves the description as it is, and nothing of what was typed comes back
	fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.show_described(window, cx);
		self.keep(cx);
		cx.emit(Ended);
	}

	fn send(&mut self, action: jj::Action, message: String, cx: &mut Context<Self>) {
		let ticket = self.session.update(cx, |session, cx| session.act(action, cx));
		self.sending = Some((ticket, message));
		cx.notify();
	}

	fn finished(&mut self, _: Entity<Session>, finished: &Finished, cx: &mut Context<Self>) {
		let Some((_, message)) = self.sending.take_if(|(ticket, _)| *ticket == finished.ticket) else {
			return;
		};
		// a text that jj didn't take stays as a draft
		if finished.result.is_ok() {
			self.described.clone_from(&message);
			self.seen.clone_from(&message);
			self.is_told = false;
			self.editor.update(cx, |editor, cx| {
				editor.replaces(message);
				editor.end_preview(cx);
			});
			// at once, so that a description that jj has never comes back as a draft
			self.keep(cx);
			// what i went on typing meanwhile keeps its fields
			if !self.is_current && !self.is_edited(cx) {
				cx.emit(Ended);
			}
		}
		cx.notify();
	}

	#[cfg(test)]
	pub fn typed_for_test(&self, cx: &App) -> (String, String) {
		self.editor.read(cx).typed(cx)
	}

	/// whether the keyboard is in here, where an undo means what was typed
	pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
		self.editor.read(cx).has_focus(window, cx)
	}

	pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.editor.update(cx, |editor, cx| editor.focus(window, cx));
	}
}

impl Render for DescribeArea {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let is_open = !self.is_current || self.editor.read(cx).is_open(window, cx);
		let fields = self.editor.update(cx, |editor, cx| editor.form(is_open, cx));
		let (is_edited, is_sending) = (self.is_edited(cx), self.sending.is_some());
		let describe = Button::new("describe")
			.debug_selector(|| String::from("describe"))
			.label("Describe")
			.off(!is_edited || is_sending)
			.on_click(cx.listener(|this, _, _, cx| this.describe(cx)));
		let buttons = h_flex().justify_end().gap_2();
		let buttons = match self.is_current {
			true => {
				let new = Button::new("new-on-top").debug_selector(|| String::from("new change")).label("New Change");
				let new = new.primary().off(is_sending);
				buttons.child(describe).child(new.on_click(cx.listener(|this, _, window, cx| this.new_change(window, cx))))
			}
			false => {
				let cancel = Button::new("cancel").debug_selector(|| String::from("cancel describe")).label("Cancel");
				let cancel = cancel.off(is_sending).on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx)));
				buttons.child(cancel).child(describe.primary())
			}
		};
		self.seen.clone_from(&self.described);
		let theme = cx.theme();
		let told = (self.is_told && is_edited).then(|| {
			let first = self.described.lines().next().unwrap_or("(no description set)");
			let is_same = first == self.editor.read(cx).typed(cx).0;
			let below = if is_same { " with other lines below" } else { "" };
			let take = Button::new("take-described").debug_selector(|| String::from("take described")).label("Use That");
			h_flex()
				.gap_2()
				.text_xs()
				.text_color(theme.muted_foreground)
				.child(div().min_w_0().truncate().child(format!("jj has \u{201c}{first}\u{201d}{below}")))
				.child(take.xsmall().on_click(cx.listener(|this, _, window, cx| this.show_described(window, cx))))
		});
		// the details of any other change say it already
		let author = self.is_current.then(|| {
			let (name, email) = (self.author.name.to_string_lossy(), self.author.email.to_string_lossy());
			h_flex()
				.gap_1p5()
				.child(Icon::new(IconName::CircleUser).small())
				.child(div().min_w_0().truncate().child(SharedString::from(format!("{name} <{email}>"))))
		});
		v_flex()
			.debug_selector(|| String::from("description"))
			.when(!self.is_current, |area| area.on_action(cx.listener(|this, _: &Commit, _, cx| this.describe(cx))))
			.flex_none()
			.p_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(fields)
			.children(told)
			.children(author)
			.child(buttons)
			.children(self.lines.clone())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{DescribeArea, Session, Typed},
		crate::{
			command::{Effect, Invocation},
			jj::{self, Target},
			sandbox::Sandbox,
			ui::{draft::Draft, main_window::Shown},
			vcs::Failure,
		},
		gpui::{Entity, Modifiers, TestAppContext},
		std::{
			fs,
			path::Path,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Shown<'_> {
		fn area(&mut self) -> Entity<DescribeArea> {
			let working_copy = self.working_copy();
			self.until("the fields", |shown| working_copy.read_with(shown.cx, |view, cx| view.describe_area(cx)))
		}

		/// waits until the fields hold these two texts
		#[track_caller]
		pub fn described(&mut self, [first, rest]: [&str; 2]) {
			let expected = (String::from(first), String::from(rest));
			self.until(&format!("described as {expected:?}"), |shown| {
				let area = shown.working_copy().read_with(shown.cx, |view, cx| view.describe_area(cx))?;
				let typed = area.read_with(shown.cx, |area, cx| area.editor.read(cx).typed(cx));
				(typed == expected).then_some(())
			});
		}

		/// types into the fields of the current change, with the cursor in the first line at the start
		fn type_into(&mut self, text: &str) {
			self.cx.simulate_keystrokes("cmd-shift-c");
			self.cx.simulate_input(text);
			self.cx.run_until_parked();
		}

		/// lets everything that waits for a pause in the typing go on
		pub(in crate::ui) fn pause(&mut self) {
			self.cx.executor().advance_clock(Draft::TYPED);
			self.cx.run_until_parked();
		}
	}

	impl Sandbox {
		fn described(&self, folder: &Path, revset: &str) -> String {
			let asked = ["log", "--no-graph", "--template=description"];
			let asked = Invocation::jj(Effect::Reads, folder, &asked);
			String::from_utf8(self.run(asked.option("--revisions", revset)).output).expect("a text")
		}

		/// what the disk has for the fields of a change
		pub(in crate::ui) fn drafted(&self, folder: &Path, letters: &str) -> (String, String) {
			self.open_jj(folder).draft(letters).read()
		}
	}

	#[test]
	fn describe_test_message_that_was_not_edited_keeps_every_word() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		// each of these would come out changed if the fields put it together again
		sandbox.jj(&folder, &["describe", "--message=one\ntwo\n\n\n\nthree"]);
		let before = sandbox.jj_id(&folder, "@");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.described(["one", "two\n\n\n\nthree"]);
		let area = shown.area();
		area.update(shown.cx, |area, cx| {
			assert!(!area.is_edited(cx));
			area.describe(cx);
			assert!(area.sending.is_none());
		});
		// an edit that is taken back is none
		shown.type_into("x");
		area.read_with(shown.cx, |area, cx| assert!(area.is_edited(cx)));
		shown.cx.simulate_keystrokes("backspace");
		area.read_with(shown.cx, |area, cx| assert!(!area.is_edited(cx)));
		// and then the blue button only begins a new change
		shown.cx.simulate_keystrokes("cmd-enter");
		shown.described(["", ""]);
		assert_eq!(sandbox.jj_id(&folder, "@-"), before);
	}

	#[test]
	fn describe_test_button_gives_jj_the_text_and_is_off_from_then_on() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let (change, parent) = (sandbox.jj_change(&folder, "@"), sandbox.jj_change(&folder, "@-"));
		shown.type_into("First");
		shown.cx.simulate_keystrokes("tab");
		shown.cx.simulate_input("rest");
		shown.click("describe", Modifiers::none());
		shown.until("described", |_| (sandbox.described(&folder, "@") == "First\n\nrest\n").then_some(()));
		shown.settle();
		let area = shown.area();
		area.read_with(shown.cx, |area, cx| assert!(!area.is_edited(cx) && area.sending.is_none() && !area.is_told));
		assert_eq!((sandbox.jj_change(&folder, "@"), sandbox.jj_change(&folder, "@-")), (change.clone(), parent));
		shown.pause();
		assert_eq!(sandbox.drafted(&folder, &change), Default::default());
		// all of it gone is a description too
		area.update_in(shown.cx, |area, window, cx| {
			area.editor.update(cx, |editor, cx| editor.fill(&Default::default(), Some(area.described.clone()), window, cx));
			assert!(area.is_edited(cx));
			area.describe(cx);
		});
		shown.until("empty", |_| sandbox.described(&folder, "@").is_empty().then_some(()));
	}

	#[test]
	fn new_change_test_unsaved_text_goes_along_in_one_operation() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		// wherever a new change on top of the current one is asked for
		for (words, press) in [("one", "button"), ("two", "toolbar"), ("three", "key"), ("four", "menu")] {
			shown.described(["", ""]);
			let change = sandbox.jj_change(&folder, "@");
			shown.type_into(words);
			let states = sandbox.jj_states(&folder);
			match press {
				"button" => shown.click("new change", Modifiers::none()),
				"toolbar" => shown.click("toolbar New", Modifiers::none()),
				"key" => shown.cx.simulate_keystrokes("cmd-enter"),
				_ => {
					let on_top = jj::Action::New(Target::Change(change.clone()));
					shown.main.clone().update_in(shown.cx, |main, window, cx| {
						let session = main.session().expect("open").downgrade();
						Session::begin(&session, on_top, window, cx);
					});
				}
			}
			shown.until(words, |_| (sandbox.jj_change(&folder, "@-") == change).then_some(()));
			assert_eq!(sandbox.described(&folder, "@-"), format!("{words}\n"), "{press}");
			assert_eq!(sandbox.jj_states(&folder), states + 1, "{press}");
			shown.settle();
			shown.pause();
			assert_eq!(sandbox.drafted(&folder, &change), Default::default());
		}
		// the keyboard is where the files are again
		let area = shown.area();
		shown.cx.update(|window, cx| assert!(!area.read(cx).has_focus(window, cx)));
	}

	#[test]
	fn new_change_test_failure_keeps_the_text() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.type_into("mine");
		sandbox.jj(&folder, &["describe", "--message=from terminal"]);
		let states = sandbox.jj_states(&folder);
		shown.cx.simulate_keystrokes("cmd-enter");
		let area = shown.area();
		shown.until("refused", |shown| area.read_with(shown.cx, |area, _| area.sending.is_none()).then_some(()));
		let refused = shown.session(|session| matches!(session.report, Some(Err(Failure::DescribedSince))));
		assert!(refused);
		assert_eq!(sandbox.jj_states(&folder), states);
		// what jj has now is told, and the next press writes over it
		shown.settle();
		shown.described(["mine", ""]);
		shown.place("take described");
		shown.cx.simulate_keystrokes("cmd-enter");
		shown.until("mine", |_| (sandbox.described(&folder, "@-") == "mine\n").then_some(()));
	}

	#[test]
	fn take_in_test_description_of_terminal_gets_into_the_fields_only_where_nothing_was_typed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		sandbox.jj(&folder, &["describe", "--message=one"]);
		shown.settle();
		shown.described(["one", ""]);
		shown.cx.simulate_keystrokes("cmd-shift-c end");
		shown.cx.simulate_input(" more");
		sandbox.jj(&folder, &["describe", "--message=two"]);
		shown.settle();
		shown.place("take described");
		shown.described(["one more", ""]);
		shown.click("take described", Modifiers::none());
		shown.described(["two", ""]);
		assert!(shown.cx.debug_bounds("take described").is_none());
		// typed the same as jj has by now is nothing that waits
		shown.cx.simulate_keystrokes("cmd-shift-c end");
		shown.cx.simulate_input("!");
		sandbox.jj(&folder, &["describe", "--message=two!"]);
		shown.settle();
		let area = shown.area();
		shown.until("the same", |shown| area.read_with(shown.cx, |area, cx| !area.is_edited(cx)).then_some(()));
		assert!(shown.cx.debug_bounds("take described").is_none());
	}

	#[test]
	fn follow_test_text_stays_with_its_change_when_another_one_is_current() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let first = sandbox.jj_change(&folder, "@");
		shown.type_into("half a th");
		sandbox.jj(&folder, &["new", "--message=other"]);
		shown.settle();
		shown.described(["other", ""]);
		// what is typed now doesn't go into the other one
		shown.cx.simulate_input("lost");
		shown.described(["other", ""]);
		shown.until("kept", |_| (sandbox.drafted(&folder, &first).0 == "half a th").then_some(()));
		shown.type_into(" one");
		sandbox.jj(&folder, &["prev", "--edit"]);
		shown.settle();
		shown.described(["half a th", ""]);
		sandbox.jj(&folder, &["next", "--edit"]);
		shown.settle();
		shown.described(["other one", ""]);
		// another start of the app only has the disk
		shown.pause();
		shown.cx.update(|_, cx| cx.default_global::<Typed>().0.clear());
		sandbox.jj(&folder, &["edit", "@-"]);
		shown.settle();
		shown.described(["half a th", ""]);
	}

	#[test]
	fn restore_test_text_that_jj_has_by_now_is_no_draft_anymore() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let change = sandbox.jj_change(&folder, "@");
		let draft = (String::from("words"), String::from("more"));
		sandbox.open_jj(&folder).draft(&change).keep(&Default::default(), &draft).expect("kept");
		sandbox.jj(&folder, &["describe", "--message=words\n\nmore"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.described(["words", "more"]);
		let area = shown.area();
		shown.until("restored", |shown| area.read_with(shown.cx, |area, _| area.restoring.is_none()).then_some(()));
		area.read_with(shown.cx, |area, cx| assert!(!area.is_edited(cx) && !area.is_told));
	}

	#[test]
	fn set_undo_test_typing_in_a_description_is_what_the_menu_takes_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		fs::write(folder.join("file"), "1").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.settle();
		shown.type_into("words");
		let states = sandbox.jj_states(&folder);
		shown.cx.simulate_keystrokes("cmd-z");
		shown.cx.run_until_parked();
		shown.described(["", ""]);
		assert!(folder.join("file").exists());
		assert_eq!(sandbox.jj_states(&folder), states);
	}

	impl Shown<'_> {
		/// the fields beside the history, where they show
		fn beside(&mut self) -> Option<Entity<DescribeArea>> {
			let history = self.main.read_with(self.cx, |main, cx| main.history(cx));
			history.read_with(self.cx, |history, cx| history.describe_area(cx))
		}

		/// shows a change in the history, where it stands in a row by the words of its description
		fn show_change(&mut self, sandbox: &Sandbox, folder: &Path, revset: &str) {
			let hash = sandbox.jj_id(folder, revset);
			let history = self.main.read_with(self.cx, |main, cx| main.history(cx));
			history.update_in(self.cx, |history, window, cx| history.show_commit(&hash, window, cx));
			self.until("read", |shown| shown.cx.debug_bounds("details Describe").map(drop));
			self.cx.run_until_parked();
		}

		/// another look at a repository that something else has written to
		fn in_history(&mut self) {
			self.cx.simulate_keystrokes("cmd-1");
			self.settle();
		}
	}

	#[test]
	fn describe_test_change_below_the_current_one_gets_its_text_and_keeps_its_place() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		let places = || ["@", "@-", "@--"].map(|revset| sandbox.jj_change(&folder, revset));
		let before = places();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.in_history();
		shown.show_change(&sandbox, &folder, "@--");
		assert!(shown.beside().is_none());
		shown.click("details Describe", Modifiers::none());
		shown.until("fields", |shown| shown.beside().map(drop));
		// the cursor is in them, and an undo of the menu means the text
		shown.cx.simulate_input(" and more");
		shown.cx.simulate_keystrokes("cmd-z");
		shown.cx.simulate_input("!");
		assert_eq!(places(), before);
		shown.cx.simulate_keystrokes("cmd-enter");
		shown.until("described", |_| (sandbox.described(&folder, "@--") == "one!\n").then_some(()));
		shown.until("gone", |shown| shown.beside().is_none().then_some(()));
		assert_eq!(places(), before);
		shown.settle();
		shown.pause();
		assert_eq!(sandbox.drafted(&folder, &before[2]), Default::default());
		// the list has the keyboard again
		let history = shown.main.read_with(shown.cx, |main, cx| main.history(cx));
		let selected = history.read_with(shown.cx, |history, _| history.selected().map(String::from));
		shown.cx.simulate_keystrokes("up");
		assert_ne!(history.read_with(shown.cx, |history, _| history.selected().map(String::from)), selected);
	}

	#[test]
	fn cancel_test_text_is_gone_and_leaving_keeps_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		let one = sandbox.jj_change(&folder, "@--");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.in_history();
		shown.show_change(&sandbox, &folder, "@--");
		shown.click("details Describe", Modifiers::none());
		shown.until("fields", |shown| shown.beside().map(drop));
		shown.cx.simulate_input("?");
		// another one has none, and the text is there again with its change, also after a start of the app
		shown.show_change(&sandbox, &folder, "@-");
		shown.until("other", |shown| shown.beside().is_none().then_some(()));
		for starts_anew in [false, true] {
			if starts_anew {
				shown.until("kept", |_| (sandbox.drafted(&folder, &one).0 == "one?").then_some(()));
				shown.cx.update(|_, cx| cx.default_global::<Typed>().0.clear());
			}
			shown.show_change(&sandbox, &folder, "@--");
			let found = |shown: &mut Shown| {
				let area = shown.beside()?;
				let typed = area.read_with(shown.cx, |area, cx| area.editor.read(cx).typed(cx));
				(typed.0 == "one?").then_some(())
			};
			shown.until("the text", found);
			shown.show_change(&sandbox, &folder, "@-");
		}
		shown.show_change(&sandbox, &folder, "@--");
		shown.click("cancel describe", Modifiers::none());
		shown.until("gone", |shown| shown.beside().is_none().then_some(()));
		shown.until("removed", |_| (sandbox.drafted(&folder, &one) == Default::default()).then_some(()));
		shown.show_change(&sandbox, &folder, "@-");
		shown.show_change(&sandbox, &folder, "@--");
		shown.settle();
		assert!(shown.beside().is_none());
		assert_eq!(sandbox.described(&folder, "@--"), "one\n");
	}

	#[test]
	fn describe_test_current_change_leads_to_the_working_copy() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let one = sandbox.jj_change(&folder, "@-");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.in_history();
		shown.show_change(&sandbox, &folder, "@");
		shown.click("details Describe", Modifiers::none());
		shown.place("new change");
		shown.cx.simulate_input("here");
		shown.described(["here", ""]);
		// fields that are open beside a change go to the working copy with it
		shown.in_history();
		shown.show_change(&sandbox, &folder, "@-");
		shown.click("details Describe", Modifiers::none());
		shown.until("fields", |shown| shown.beside().map(drop));
		shown.cx.simulate_input(" way");
		sandbox.jj(&folder, &["edit", "@-"]);
		shown.settle();
		shown.until("gone", |shown| shown.beside().is_none().then_some(()));
		shown.cx.simulate_keystrokes("cmd-2");
		shown.described(["one way", ""]);
		assert_eq!(sandbox.jj_change(&folder, "@"), one);
	}

	#[test]
	fn describe_test_immutable_change_has_no_button() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.in_history();
		shown.show_change(&sandbox, &folder, "trunk()");
		shown.click("details Describe", Modifiers::none());
		// not even for a text that was typed before it was locked
		let trunk = sandbox.jj_change(&folder, "trunk()");
		let draft = (String::from("mine"), String::new());
		sandbox.open_jj(&folder).draft(&trunk).keep(&Default::default(), &draft).expect("kept");
		shown.show_change(&sandbox, &folder, "@");
		shown.show_change(&sandbox, &folder, "trunk()");
		shown.settle();
		assert!(shown.beside().is_none());
	}

	#[test]
	fn new_change_test_words_of_terminal_that_were_never_on_screen_are_not_written_over() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let change = sandbox.jj_change(&folder, "@");
		let draft = (String::from("half a th"), String::new());
		sandbox.open_jj(&folder).draft(&change).keep(&Default::default(), &draft).expect("kept");
		sandbox.jj(&folder, &["describe", "--message=real words"]);
		let mut app = TestAppContext::single();
		// the history is what shows first
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.described(["half a th", ""]);
		let refuses = |shown: &mut Shown| {
			shown.main.clone().update_in(shown.cx, |main, window, cx| {
				let session = main.session().expect("open").downgrade();
				Session::begin(&session, jj::Action::New(Target::Current), window, cx);
			});
			shown.settle();
			assert!(shown.session(|session| matches!(session.report, Some(Err(Failure::DescribedSince)))));
			assert_eq!(sandbox.described(&folder, "@"), "real words\n");
		};
		refuses(&mut shown);
		// neither are those that came while another view showed
		shown.cx.simulate_keystrokes("cmd-2");
		shown.place("take described");
		shown.cx.simulate_keystrokes("cmd-1");
		sandbox.jj(&folder, &["describe", "--message=real words", "--message=with more"]);
		sandbox.jj(&folder, &["describe", "--message=real words"]);
		sandbox.jj(&folder, &["describe", "--message=half a th\n\nbody"]);
		shown.settle();
		shown.main.clone().update_in(shown.cx, |main, window, cx| {
			let session = main.session().expect("open").downgrade();
			Session::begin(&session, jj::Action::New(Target::Current), window, cx);
		});
		shown.settle();
		assert_eq!(sandbox.described(&folder, "@"), "half a th\n\nbody\n");
		// once they were there, they are mine to replace
		shown.cx.simulate_keystrokes("cmd-2");
		shown.place("take described");
		shown.click("new change", Modifiers::none());
		shown.until("replaced", |_| (sandbox.described(&folder, "@-") == "half a th\n").then_some(()));
	}

	#[test]
	fn take_along_test_new_change_lands_on_the_one_that_was_clicked() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		// jj abandons an empty one without a description as soon as another one is edited
		sandbox.jj(&folder, &["describe", "--message=two"]);
		let (one, current) = (sandbox.jj_change(&folder, "@-"), sandbox.jj_change(&folder, "@"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.described(["two", ""]);
		// the window still shows the other one as the current one while the first of the two runs
		shown.main.clone().update_in(shown.cx, |main, window, cx| {
			let session = main.session().expect("open").downgrade();
			Session::begin(&session, jj::Action::Edit(Target::Change(one.clone())), window, cx);
			Session::begin(&session, jj::Action::New(Target::Change(current.clone())), window, cx);
		});
		shown.settle();
		assert_eq!(sandbox.jj_change(&folder, "@-"), current);
	}

	#[test]
	fn take_along_test_new_change_waits_for_the_description_that_is_on_its_way() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		for (typed, later) in [("one", ""), ("two", " more")] {
			shown.described(["", ""]);
			let change = sandbox.jj_change(&folder, "@");
			shown.type_into(typed);
			let area = shown.area();
			area.update(shown.cx, |area, cx| area.describe(cx));
			shown.cx.simulate_input(later);
			shown.cx.simulate_keystrokes("cmd-enter");
			shown.settle();
			assert_eq!(sandbox.jj_change(&folder, "@-"), change);
			assert_eq!(sandbox.described(&folder, "@-"), format!("{typed}{later}\n"));
		}
	}

	#[test]
	fn released_test_text_that_another_window_has_used_does_not_come_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let change = sandbox.jj_change(&folder, "@");
		let draft = (String::from("one"), String::new());
		sandbox.open_jj(&folder).draft(&change).keep(&Default::default(), &draft).expect("kept");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.described(["one", ""]);
		shown.pause();
		// what the other window does when jj has taken the text
		sandbox.open_jj(&folder).draft(&change).keep(&draft, &Default::default()).expect("gone");
		sandbox.jj(&folder, &["commit", "--message=one better"]);
		shown.settle();
		shown.described(["", ""]);
		shown.pause();
		assert_eq!(sandbox.drafted(&folder, &change), Default::default());
		sandbox.jj(&folder, &["edit", "@-"]);
		shown.settle();
		shown.described(["one better", ""]);
	}

	#[test]
	fn released_test_window_that_closes_while_jj_works_leaves_no_draft_of_what_jj_has() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let change = sandbox.jj_change(&folder, "@");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let area = shown.area();
		let session = area.read_with(shown.cx, |area, _| area.session.clone());
		shown.type_into("one");
		shown.pause();
		shown.until("kept", |_| (sandbox.drafted(&folder, &change).0 == "one").then_some(()));
		area.update_in(shown.cx, |area, window, cx| area.new_change(window, cx));
		// the last words of it
		drop(area);
		shown.cx.update(|window, _| window.remove_window());
		shown.until("gone", |_| (sandbox.drafted(&folder, &change) == Default::default()).then_some(()));
		assert_eq!(sandbox.described(&folder, "@-"), "one\n");
		drop(session);
	}

	#[test]
	fn describe_test_version_of_a_divergent_change_has_a_text_of_its_own() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_divergent(&folder);
		sandbox.jj(&folder, &["new", "trunk()"]);
		let (here, there) = ("description(glob:\"here*\")", "description(substring:there)");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.in_history();
		shown.show_change(&sandbox, &folder, here);
		shown.click("details Describe", Modifiers::none());
		shown.until("fields", |shown| shown.beside().map(drop));
		shown.cx.simulate_input(" and more");
		shown.show_change(&sandbox, &folder, there);
		shown.until("none", |shown| shown.beside().is_none().then_some(()));
		shown.click("details Describe", Modifiers::none());
		shown.until("fields", |shown| shown.beside().map(drop));
		shown.click("cancel describe", Modifiers::none());
		shown.show_change(&sandbox, &folder, here);
		shown.until("the text", |shown| {
			let area = shown.beside()?;
			let typed = area.read_with(shown.cx, |area, cx| area.editor.read(cx).typed(cx));
			(typed.0 == "here and more").then_some(())
		});
	}

	#[test]
	fn take_in_test_key_while_the_change_is_read_anew_is_not_lost() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		sandbox.jj(&folder, &["edit", "@--"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.in_history();
		let two = sandbox.jj_change(&folder, "description(substring:two)");
		shown.show_change(&sandbox, &folder, "description(substring:two)");
		shown.click("details Describe", Modifiers::none());
		shown.until("fields", |shown| shown.beside().map(drop));
		let before = sandbox.jj_id(&folder, "description(substring:two)");
		// the save takes this into the change below, which writes this one anew
		fs::write(folder.join("edit"), "1").expect("a file");
		shown.main.update(shown.cx, |main, cx| main.session().expect("open").update(cx, Session::refresh));
		let began = Instant::now();
		let mut typed = String::from("two");
		while shown.beside().expect("the fields").read_with(shown.cx, |area, _| area.commit == before) {
			assert!(began.elapsed() < Duration::from_secs(60), "never read anew");
			shown.cx.simulate_input("x");
			typed.push('x');
			thread::sleep(Duration::from_millis(2));
		}
		shown.cx.simulate_input("!");
		let area = shown.beside().expect("the fields");
		assert_eq!(area.read_with(shown.cx, |area, cx| area.editor.read(cx).typed(cx)).0, typed + "!");
		assert_eq!(area.read_with(shown.cx, |area, _| area.change.clone()), two);
	}

	#[test]
	fn settle_area_test_change_that_was_pushed_since_cannot_be_described_anymore() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.in_history();
		shown.show_change(&sandbox, &folder, "@-");
		shown.click("details Describe", Modifiers::none());
		shown.until("fields", |shown| shown.beside().map(drop));
		sandbox.jj(&folder, &["bookmark", "move", "main", "--to=@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=main"]);
		shown.settle();
		shown.until("gone", |shown| shown.beside().is_none().then_some(()));
	}
}
