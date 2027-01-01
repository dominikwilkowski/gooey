use {
	super::{
		Gooey, Undo,
		announcement::Announcement,
		committer_menu::CommitterMenu,
		message_highlight::MessageHighlight,
		message_images::MessageImages,
		message_view::MessageView,
		off::Off,
		question::Question,
		session::{Finished, Refreshed, Session},
	},
	crate::{
		git::{Action, Hooks, LastCommit, Operation, Repository, SignOff},
		settings::{Hooked, SettingsFile},
		vcs::{self, Failure, Head},
	},
	gpui::{
		App, AppContext, Context, Entity, FocusHandle, Focusable, Global, IntoElement, ParentElement, Pixels, Render,
		SharedString, Styled, Subscription, Task, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, Selectable, Sizable, WindowExt,
		button::{Button, ButtonVariants},
		checkbox::Checkbox,
		h_flex,
		input::{self, Input, InputState, Textarea, TextareaState},
		scroll::ScrollableElement,
		v_flex,
	},
	smol::channel,
	std::{collections::BTreeSet, mem, path::PathBuf, time::Duration},
};

/// the messages that were committed since the app started, each with the folder of its repository, because another
/// window can still show one, and must not keep it as a draft when it closes
#[derive(Default)]
struct Committed(BTreeSet<(PathBuf, (String, String))>);

impl Global for Committed {}

impl Committed {
	/// takes in the end of a commit and says whether it was made, which one that only has no undo was
	fn hear(sent: &Committing, session: &Entity<Session>, finished: &Finished, cx: &mut App) -> bool {
		let is_made = matches!(&finished.result, Ok(_) | Err(Failure::NotRecorded(_)));
		if is_made {
			let folder = session.read(cx).repository.folder().to_path_buf();
			let made = (folder, sent.message.clone());
			cx.default_global::<Self>().0.insert(made);
		}
		is_made
	}
}

/// a commit that git is working on: which change of the session it is, and the subject and the description that
/// the fields held when the button was pressed
struct Committing {
	ticket: u64,
	message: (String, String),
}

/// whether the last commit is replaced instead of a new one being made, and how far that has come
#[derive(Clone, Debug, PartialEq, Eq)]
enum Amend {
	Off,
	/// ticked, while git has not said yet which commit is the last one, so the fields still hold the draft
	Asked,
	/// the message of the last commit stands in the fields
	Shown {
		last: LastCommit,
		/// the subject and the description that the fields held when the message took their place, which come
		/// back when the amend is done or called off
		draft: (String, String),
	},
}

impl Amend {
	/// what a commit is made of: something staged, or the commit that an amend replaces, of which git has said
	/// what it is
	fn has_content(&self, has_staged: bool) -> bool {
		match self {
			Self::Off => has_staged,
			Self::Asked => false,
			Self::Shown { .. } => true,
		}
	}

	/// takes in what git said about the last commit, and gives back what the fields are to show from then on
	/// where that is something else than they hold
	/// nothing that i typed is ever replaced: a message that i changed stays with the commit it was the message
	/// of, and the amend is refused once another commit is the last one
	fn take_in(
		&mut self,
		last: Result<Option<LastCommit>, Failure>,
		typed: (String, String),
	) -> Option<(String, String)> {
		match (mem::replace(self, Self::Off), last) {
			// without a commit to replace there is no amend, and the fields hold the draft as it is
			(Self::Off, _) | (Self::Asked, Ok(None) | Err(_)) => None,
			(Self::Asked, Ok(Some(last))) => {
				let message = CommitArea::fields(&last.message);
				// the draft is what the fields hold now, which can be more than when the box was ticked
				*self = Self::Shown { last, draft: typed };
				Some(message)
			}
			(Self::Shown { last: before, draft }, last) => {
				let untouched = CommitArea::fields(&before.message) == typed;
				let (last, message) = match last {
					Ok(None) if untouched => return Some(draft),
					Ok(Some(last)) if last.hash == before.hash => (last, None),
					Ok(Some(last)) if untouched => {
						let message = CommitArea::fields(&last.message);
						(last, Some(message))
					}
					// one read that failed says nothing about the commit, which is asked about again before
					// it is replaced
					Ok(_) | Err(_) => (before, None),
				};
				*self = Self::Shown { last, draft };
				message
			}
		}
	}

	/// ends the amend, and gives back the draft where the message of the commit took its place in the fields
	fn end(&mut self) -> Option<(String, String)> {
		match mem::replace(self, Self::Off) {
			Self::Shown { draft, .. } => Some(draft),
			Self::Off | Self::Asked => None,
		}
	}

	/// what the fields show once the commit or the amend that was sent is made: nothing after a commit, and the
	/// draft again after an amend
	/// they are left alone where they no longer hold the message that was sent, because what was typed or came
	/// back since is the draft of the next commit
	fn after(&mut self, sent: &(String, String), typed: &(String, String)) -> Option<(String, String)> {
		// what was sent is in a commit now, and is no draft anymore where it was taken for one, as it is when the
		// box is ticked while git still makes the commit
		if let Self::Shown { draft, .. } = self
			&& draft == sent
		{
			*draft = Default::default();
		}
		(sent == typed).then(|| self.end().unwrap_or_default())
	}
}

/// everything in the area that is in no commit yet, for the area that takes over when a repository is opened anew
pub struct Unsent {
	typed: (String, String),
	/// goes along because it holds the draft that the message of the last commit took the place of
	amend: Amend,
	sign_off: SignOff,
	is_restored: bool,
}

/// what stands below the subject
enum Tab {
	/// the field of the description
	Write,
	/// the message as the history will draw it, with the images that were loaded for it
	Preview(Entity<MessageImages>),
}

/// the message of the next commit with the buttons that belong to it, which opens up when it is clicked
pub struct CommitArea {
	session: Entity<Session>,
	/// the one of the session
	repository: Repository,
	subject: Entity<InputState>,
	description: Entity<TextareaState>,
	highlight: Entity<MessageHighlight>,
	tab: Tab,
	amend: Amend,
	/// git is asked for the last commit, whose message an amend shows
	reading: Option<Task<()>>,
	sign_off: SignOff,
	/// the message that git prepared for the commit that ends what waits, as it was put into the fields
	prepared: Option<String>,
	/// waits until i stop typing to write the draft down
	keeping: Option<Task<()>>,
	/// the read or the last write of the draft, which the next write waits for, with the draft that this area last
	/// read from the disk or wrote there, which a write that failed leaves as it was
	writing: Task<(String, String)>,
	/// the disk is asked for the draft of the last time
	restoring: Option<Task<()>>,
	/// whether the fields have taken in what the disk had
	is_restored: bool,
	committing: Option<Committing>,
	/// git is asked once more what the last commit is, before an amend is sent or asked about
	checking: Option<Task<Result<(), Failure>>>,
	/// the fields and the tick boxes, which stay in sight while the keyboard is in any of them
	focus: FocusHandle,
	/// where the keyboard goes once the message has done its work
	afterwards: FocusHandle,
	/// whether the button takes everything out again
	unstages: bool,
	_subscriptions: [Subscription; 9],
}

impl CommitArea {
	/// the preview is as tall as the six lines of the description, so that nothing moves between the two
	const HEIGHT: Pixels = px(114.);
	/// for how long nothing is typed before the draft is written down
	const TYPED: Duration = Duration::from_millis(500);

	pub fn new(
		session: Entity<Session>,
		repository: Repository,
		afterwards: FocusHandle,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let subject = cx.new(|cx| InputState::new(window, cx).placeholder("Commit Subject"));
		let description = cx.new(|cx| TextareaState::new(window, cx).rows(6).placeholder("Commit Body"));
		let (title, body) = (subject.clone(), description.clone());
		let highlight = cx.new(|cx| MessageHighlight::new(title, body, cx));
		let focus = cx.focus_handle();
		let (found, restored) = channel::bounded(1);
		let (from, asked) = (repository.clone(), repository.clone());
		let writing = cx.background_spawn(async move {
			let draft = from.draft();
			found.try_send(draft.clone()).ok();
			draft
		});
		let restoring = cx.spawn_in(window, async move |this, cx| {
			let Ok(draft) = restored.recv().await else {
				return;
			};
			// the window may have closed meanwhile, and the draft stays on the disk
			let Ok(typed) = this.update_in(cx, |this, window, cx| this.restore(&draft, window, cx)) else {
				return;
			};
			// the app can have died between a commit and the end of its draft
			let is_made = draft != Default::default() && {
				let last = async move { asked.last_commit().await };
				let last = cx.background_spawn(last).await;
				matches!(last, Ok(Some(last)) if Self::fields(&last.message) == draft)
			};
			let shown = Self::joined(&typed, &draft);
			this
				.update_in(cx, |this, window, cx| {
					if is_made && this.amend == Amend::Off && this.typed(cx) == shown {
						this.fill(&typed, window, cx);
					}
					this.restoring = None;
				})
				.ok();
		});
		Self {
			_subscriptions: [
				cx.subscribe_in(&session, window, Self::finished),
				// the commit that an amend replaces can be another one after every change
				cx.subscribe_in(&session, window, |this, _, _: &Refreshed, window, cx| {
					this.prepare(window, cx);
					if this.amend != Amend::Off {
						this.reading = Some(this.read_last(window, cx));
					}
				}),
				// the commit button depends on whether something is staged
				cx.observe(&session, |_, _, cx| cx.notify()),
				// and on what is typed, as the size of the area depends on where the cursor is
				cx.subscribe(&subject, |this, _, event, cx| this.edited(event, cx)),
				cx.subscribe(&description, |this, _, event, cx| this.edited(event, cx)),
				cx.on_focus_out(&focus, window, |_, _, _, cx| cx.notify()),
				// the box that leaves the hooks out is ticked in every window at once
				cx.observe_global::<SettingsFile>(|_, cx| cx.notify()),
				// what was typed in the last moment is not written down yet
				cx.on_release(Self::released),
				cx.on_app_quit(|this, cx| {
					let last = this.keep_the_last(cx);
					async move {
						last.await;
					}
				}),
			],
			session,
			repository,
			subject,
			description,
			highlight,
			tab: Tab::Write,
			amend: Amend::Off,
			reading: None,
			sign_off: SignOff::No,
			prepared: None,
			keeping: None,
			writing,
			restoring: Some(restoring),
			is_restored: false,
			committing: None,
			checking: None,
			focus,
			afterwards,
			unstages: false,
		}
	}

	/// the message as git gets it: the subject, and the description after an empty line when there is one
	fn message(subject: &str, description: &str) -> String {
		// empty lines before the description would only widen the gap, while the indentation of its first line is kept
		let lines = description.trim_end().lines().skip_while(|line| line.trim().is_empty());
		match lines.collect::<Vec<_>>().join("\n") {
			description if description.is_empty() => format!("{subject}\n"),
			description => format!("{subject}\n\n{description}\n"),
		}
	}

	/// the subject and the description that the fields show for the message of a commit
	fn fields(message: &str) -> (String, String) {
		let (subject, rest) = message.split_once('\n').unwrap_or((message, ""));
		let description = rest.trim_start_matches('\n').trim_end();
		// a field of one line holds no tab and no line end, and drops them from what it is given, so a subject
		// that kept them would never be what the field shows, and would count as edited from the start
		(subject.replace(['\r', '\t'], ""), String::from(description))
	}

	/// the message of an amend: the one the commit has for as long as the fields show it, so that an amend which
	/// only adds what is staged keeps every word of it, and otherwise what the fields hold
	fn amended(last: &str, subject: &str, description: &str) -> String {
		let (shown_subject, shown_description) = Self::fields(last);
		match shown_subject == subject && shown_description == description {
			true => String::from(last),
			false => Self::message(subject, description),
		}
	}

	/// whether a press on the commit button is sent on: with a subject, with something to commit, and one at a
	/// time
	fn is_ready(subject: &str, has_content: bool, is_busy: bool) -> bool {
		!subject.trim().is_empty() && has_content && !is_busy
	}

	/// what stands between a press on the button and an amend, once git has said anew which commit is the last:
	/// nothing for a commit that is mine alone, a question for one that others may have, and a refusal when the
	/// commit whose message the fields show is not the last one anymore
	/// the amend names the commit as git described it just now, which is what the question is about, and git is
	/// asked once more when its turn comes
	fn before_amend(
		message: String,
		sign_off: SignOff,
		hooks: Hooks,
		shown: &str,
		last: Result<Option<LastCommit>, Failure>,
	) -> Result<(Action, Option<Question>), Failure> {
		match last? {
			Some(last) if last.hash == shown => {
				let rewrite = last.rewrite.clone();
				let amend = Action::Amend(message, sign_off, hooks, last);
				Ok((amend.clone(), Question::amend(&rewrite, amend)))
			}
			_ => Err(Failure::AmendsAnother),
		}
	}

	/// the subject and the description as they stand in the fields
	pub fn typed(&self, cx: &App) -> (String, String) {
		(String::from(self.subject.read(cx).value()), String::from(self.description.read(cx).value()))
	}

	pub fn unsent(&self, cx: &App) -> Unsent {
		Unsent { typed: self.typed(cx), amend: self.amend.clone(), sign_off: self.sign_off, is_restored: self.is_restored }
	}

	/// goes on where another area stopped, and the next refresh asks git whether an amend is still about the last
	/// commit
	pub fn take_over(&mut self, unsent: Unsent, window: &mut Window, cx: &mut Context<Self>) {
		// the disk only has what that area held, or less, unless that area never heard from it
		if unsent.is_restored {
			(self.restoring, self.is_restored) = (None, true);
		}
		(self.amend, self.sign_off) = (unsent.amend, unsent.sign_off);
		self.fill(&unsent.typed, window, cx);
	}

	/// the draft of the last time behind what i typed before the disk had it ready, so that neither is lost
	/// joining them once more changes nothing
	fn joined(typed: &(String, String), kept: &(String, String)) -> (String, String) {
		let is_begun = typed.0 == kept.0 && kept.1.starts_with(&typed.1);
		if is_begun || *typed == Default::default() {
			return kept.clone();
		}
		let parts = [&typed.1, &kept.0, &kept.1].map(String::as_str);
		let parts = parts.into_iter().filter(|part| !part.is_empty());
		(typed.0.clone(), parts.collect::<Vec<_>>().join("\n\n"))
	}

	/// puts the draft of the last time into the fields, and gives back what i had typed by then
	/// a message that git prepared gives way to it, because git still has that one and i typed this one
	fn restore(&mut self, kept: &(String, String), window: &mut Window, cx: &mut Context<Self>) -> (String, String) {
		self.is_restored = true;
		let typed = self.draft(cx);
		let draft = Self::joined(&typed, kept);
		if draft == typed {
			return typed;
		}
		match &mut self.amend {
			Amend::Shown { draft: before, .. } => *before = draft,
			Amend::Off | Amend::Asked => {
				// the cursor stays where i type
				let cursor = self.description.read(cx).selected_range();
				self.fill(&draft, window, cx);
				self.description.update(cx, |field, cx| field.set_selected_range(cursor, cx));
			}
		}
		typed
	}

	/// what is to outlive the app: what i typed for the next commit, and neither the message of an amend, which
	/// is in a commit already, nor one of git's own that i left as it is
	fn draft(&self, cx: &App) -> (String, String) {
		let draft = match &self.amend {
			Amend::Shown { draft, .. } => draft.clone(),
			Amend::Off | Amend::Asked => self.typed(cx),
		};
		let prepared = self.prepared.as_deref().map(Self::fields);
		match prepared.is_some_and(|prepared| prepared == draft) {
			true => Default::default(),
			false => draft,
		}
	}

	/// writes the draft down where it is another one than the disk has, away from the window
	/// a disk that refuses it changes nothing for the fields, which still hold it, and the next write tries again
	fn keep(&mut self, cx: &App) {
		let (now, is_restored) = (self.draft(cx), self.is_restored);
		let repository = self.repository.clone();
		let before = mem::replace(&mut self.writing, Task::ready(Default::default()));
		self.writing = cx.background_spawn(async move {
			// in turn, or a message that is in a commit by now could be written after it was removed
			let was = before.await;
			// a window can close before its fields have what the disk had
			let now = match is_restored {
				true => now,
				false => Self::joined(&now, &repository.draft()),
			};
			match was == now || repository.keep_draft(&was, &now).is_ok() {
				true => now,
				false => was,
			}
		});
	}

	/// writes the draft down for the last time, and gives back what is still being written
	fn keep_the_last(&mut self, cx: &App) -> Task<(String, String)> {
		self.keep(cx);
		let last = mem::replace(&mut self.writing, Task::ready(Default::default()));
		let repository = self.repository.clone();
		let mine = (repository.folder().to_path_buf(), self.draft(cx));
		let committed = cx.try_global::<Committed>();
		if committed.is_some_and(|committed| committed.0.contains(&mine)) {
			return last;
		}
		cx.background_spawn(async move {
			let (kept, (_, mine), nothing) = (last.await, mine, Default::default());
			// a commit in another window can have taken the file away, which held the message of that window by then
			let is_gone = mine != nothing && repository.draft() == nothing;
			match is_gone && repository.keep_draft(&nothing, &mine).is_ok() {
				true => mine,
				false => kept,
			}
		})
	}

	/// what was typed in the last moment is not written down yet when the window closes, and a commit that goes on
	/// without the window still takes its message off the disk
	fn released(&mut self, cx: &mut App) {
		// an amend that git was asked something for goes away with this, and nothing else would say so
		if self.checking.is_some() {
			let repository = self.session.read(cx).repository.clone();
			Announcement::failed(repository.folder(), &Failure::NotAsked("Amend"), cx);
		}
		let last = self.keep_the_last(cx);
		let Some(sent) = self.committing.take() else {
			return last.detach();
		};
		let is_draft = sent.message == self.draft(cx);
		let (mut last, repository) = (Some(last), self.repository.clone());
		let hear = move |session: Entity<Session>, finished: &Finished, cx: &mut App| {
			let ends = finished.ticket == sent.ticket;
			let Some(last) = last.take_if(|_| ends) else {
				return;
			};
			let is_over = Committed::hear(&sent, &session, finished, cx) && is_draft;
			let repository = repository.clone();
			let write = async move {
				let kept = last.await;
				if is_over {
					repository.keep_draft(&kept, &Default::default()).ok();
				}
			};
			cx.background_spawn(write).detach();
		};
		cx.subscribe(&self.session, hear).detach();
	}

	/// writes the draft down once nothing was typed for a moment
	fn keep_soon(&mut self, cx: &mut Context<Self>) {
		self.keeping = Some(cx.spawn(async move |this, cx| {
			cx.background_executor().timer(Self::TYPED).await;
			// a write that has begun is not called off by the next key
			this.update(cx, |this, cx| this.keep(cx)).ok();
		}));
	}

	/// how i left the box for the commits of this repository
	fn hooks(&self, cx: &App) -> Hooks {
		let folder = self.session.read(cx).repository.folder();
		match SettingsFile::skips_hooks(folder, Hooked::Commit, cx) {
			true => Hooks::Skipped,
			false => Hooks::Run,
		}
	}

	/// the message that a press on the button sends
	fn written(&self, cx: &Context<Self>) -> String {
		let (subject, description) = self.typed(cx);
		match &self.amend {
			Amend::Off | Amend::Asked => Self::message(&subject, &description),
			Amend::Shown { last, .. } => Self::amended(&last.message, &subject, &description),
		}
	}

	fn edited(&mut self, event: &input::InputEvent, cx: &mut Context<Self>) {
		if let input::InputEvent::Change = event {
			self.read(cx);
		}
		cx.notify();
	}

	/// takes in what the fields hold now
	fn read(&mut self, cx: &mut Context<Self>) {
		self.keep_soon(cx);
		let message = self.written(cx);
		self.highlight.update(cx, |highlight, cx| highlight.read(&message, cx));
		// nobody asked for the images of another text yet
		if let Tab::Preview(_) = self.tab {
			self.tab = self.preview(cx);
		}
	}

	fn preview(&self, cx: &mut Context<Self>) -> Tab {
		let repository = self.session.read(cx).repository.clone();
		Tab::Preview(cx.new(|_| MessageImages::new(repository)))
	}

	fn previewed(message: SharedString, images: &Entity<MessageImages>, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let content = match message.is_empty() {
			true => div().text_color(theme.muted_foreground).child("Nothing to preview").into_any_element(),
			// a name of its own for each message, because a long one shows what had the name before until it is read
			false => {
				let name = format!("preview-{}", images.entity_id());
				MessageView::of(&name, message, images).into_any_element()
			}
		};
		div()
			.id("preview")
			.h(Self::HEIGHT)
			.p_2()
			.border_1()
			.border_color(theme.input)
			.rounded(theme.radius)
			.overflow_y_scrollbar()
			.child(content)
	}

	fn show_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		// a second click must not take away the images that were loaded
		if let Tab::Write = self.tab {
			self.tab = self.preview(cx);
		}
		// the field goes out of sight, and the keyboard must not go with it
		if self.description.focus_handle(cx).is_focused(window) {
			self.focus.focus(window, cx);
		}
		cx.notify();
	}

	fn show_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.tab = Tab::Write;
		// the subject is in sight all the time, so a cursor in it never went away
		if !self.subject.focus_handle(cx).is_focused(window) {
			self.description.update(cx, |field, cx| field.focus(window, cx));
		}
		cx.notify();
	}

	pub fn fill(&mut self, (subject, description): &(String, String), window: &mut Window, cx: &mut Context<Self>) {
		self.subject.update(cx, |field, cx| field.set_value(subject.clone(), window, cx));
		self.description.update(cx, |field, cx| field.set_value(description.clone(), window, cx));
		self.read(cx);
	}

	/// puts the message that git prepared for a merge or a pick into the fields, and takes it out again once that is
	/// over, where the fields are empty or still hold it, so that nothing that i typed is ever replaced
	fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let prepared = self.session.read(cx).prepared.clone();
		if prepared == self.prepared || self.amend != Amend::Off {
			return;
		}
		let fields = |message: &Option<String>| Self::fields(message.as_deref().unwrap_or_default());
		let typed = self.typed(cx);
		if typed == Default::default() || typed == fields(&self.prepared) {
			self.fill(&fields(&prepared), window, cx);
		}
		self.prepared = prepared;
	}

	fn can_commit(&self, cx: &Context<Self>) -> bool {
		let has_staged = self.session.read(cx).files().iter().any(|file| file.state.has_staged());
		// a merge can be solved to what is here already, and its commit still joins the two lines
		let ends_a_merge = self
			.session
			.read(cx)
			.waits()
			.is_some_and(|waits| waits.files.is_empty() && matches!(waits.operation, Operation::Merge(_)));
		let has_content = self.amend.has_content(has_staged || ends_a_merge);
		// one commit at a time, so that the report of the first is not replaced by the failure of a second
		let is_busy = self.committing.is_some() || self.checking.is_some();
		Self::is_ready(&self.subject.read(cx).value(), has_content, is_busy)
	}

	pub fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		if !self.can_commit(cx) {
			return;
		}
		// read here and nowhere after, because what is typed once the button is pressed belongs to the next commit
		let typed = self.typed(cx);
		let message = self.written(cx);
		let (sign_off, hooks) = (self.sign_off, self.hooks(cx));
		let last = match &self.amend {
			Amend::Off => {
				let commit = Action::Commit(message, sign_off, hooks);
				let status = self.session.read(cx).status.ready();
				let question = status.and_then(|status| Question::commit(&status.head, commit.clone()));
				return self.ask_or_send(commit, question, typed, window, cx);
			}
			Amend::Asked => return,
			Amend::Shown { last, .. } => last,
		};
		let (shown, this) = (last.hash.clone(), cx.weak_entity());
		// a refusal is an answer like the others here
		let look = |repository: Repository| async move { Ok(repository.last_commit().await) };
		// what the window knows about the last commit can be old, so git is asked before the question is chosen
		let session = self.session.downgrade();
		let then = move |last, window: &mut Window, cx: &mut App| {
			let amend = |this: &mut Self, cx: &mut Context<Self>| {
				this.checking = None;
				match Self::before_amend(message, sign_off, hooks, &shown, last) {
					Ok((amend, question)) => this.ask_or_send(amend, question, typed, window, cx),
					Err(error) => this.session.update(cx, |session, cx| session.give_up(error, cx)),
				}
				cx.notify();
			};
			this.update(cx, amend).ok();
		};
		self.checking = Some(Session::looking(&session, "Amend", window, cx, look, then));
		cx.notify();
	}

	/// sends a commit or an amend, and only after a yes where there is a question about it
	fn ask_or_send(
		&mut self,
		action: Action,
		question: Option<Question>,
		message: (String, String),
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		let Some(question) = question else {
			return self.send(action, message, cx);
		};
		let this = cx.weak_entity();
		question.ask(&self.session.downgrade(), window, cx, move |answer, _, cx| {
			// the repository can have been closed behind the question, and then nothing is left to commit to
			this.update(cx, |this, cx| this.send(answer.action, message.clone(), cx)).ok();
		});
	}

	/// hands a commit or an amend to the session, and remembers the message that the fields held for it
	fn send(&mut self, action: impl Into<vcs::Action>, message: (String, String), cx: &mut Context<Self>) {
		let ticket = self.session.update(cx, |session, cx| session.act(action, cx));
		self.committing = Some(Committing { ticket, message });
		cx.notify();
	}

	/// whether the keyboard is in here, where an undo means what was typed
	pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
		self.focus.contains_focused(window, cx)
	}

	pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.subject.update(cx, |subject, cx| subject.focus(window, cx));
	}

	/// ticked, the message of the last commit takes the place of the draft, which comes back when it is unticked
	fn set_amend(&mut self, ticked: bool, window: &mut Window, cx: &mut Context<Self>) {
		match (ticked, &self.amend) {
			(true, Amend::Off) => {
				self.amend = Amend::Asked;
				self.reading = Some(self.read_last(window, cx));
			}
			(true, _) => {}
			(false, _) => {
				// a press on the button that still waits for git's answer amends nothing anymore
				self.checking = None;
				if let Some(draft) = self.amend.end() {
					self.fill(&draft, window, cx);
				}
			}
		}
		cx.notify();
	}

	/// asks git for the last commit, away from the window
	fn read_last(&self, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
		let repository = self.repository.clone();
		cx.spawn_in(window, async move |this, cx| {
			let read = async move { repository.last_commit().await };
			let last = cx.background_spawn(read).await;
			// the window may have closed while git was asked, and then nobody needs the commit
			this.update_in(cx, |this, window, cx| this.loaded(last, window, cx)).ok();
		})
	}

	/// takes in what git said about the last commit, and says so where it could not be read
	fn loaded(&mut self, last: Result<Option<LastCommit>, Failure>, window: &mut Window, cx: &mut Context<Self>) {
		// an answer that comes after the amend is over is about nothing
		if self.amend == Amend::Off {
			return;
		}
		let failure = last.as_ref().err().cloned();
		let typed = self.typed(cx);
		if let Some(message) = self.amend.take_in(last, typed) {
			self.fill(&message, window, cx);
		}
		if let Some(error) = failure {
			self.session.update(cx, |session, cx| session.give_up(error, cx));
		}
		cx.notify();
	}

	fn finished(&mut self, session: &Entity<Session>, finished: &Finished, window: &mut Window, cx: &mut Context<Self>) {
		let Some(committing) = self.committing.take_if(|committing| committing.ticket == finished.ticket) else {
			return;
		};
		// a message that could not be committed stays as a draft
		if Committed::hear(&committing, session, finished, cx) {
			self.tab = Tab::Write;
			let typed = self.typed(cx);
			if let Some(draft) = self.amend.after(&committing.message, &typed) {
				self.fill(&draft, window, cx);
				// a hook can take long, and by now i may write in a sheet or anywhere else
				if self.has_focus(window, cx) {
					self.afterwards.focus(window, cx);
				}
			}
			// at once, so that a message that is in a commit never comes back as a draft
			self.keep(cx);
		}
		cx.notify();
	}
}

impl Render for CommitArea {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		// with option held or once every file is staged the button takes everything out again
		// a key that is let go in another app or over a sheet is never heard of here, so it counts for nothing while
		// the window is in the background or covered
		// while something is dragged the key belongs to that, and other words here would only distract
		if !cx.has_active_drag() {
			let holds_option = window.modifiers().alt && window.is_window_active() && !window.has_active_dialog(cx);
			let files = self.session.read(cx).files();
			let is_all_staged = !files.is_empty() && files.iter().all(|file| file.state.is_staged_whole());
			self.unstages = holds_option || is_all_staged;
		}
		let theme = cx.theme();
		let is_preview = matches!(self.tab, Tab::Preview(_));
		let skips = self.hooks(cx) == Hooks::Skipped;
		// a ticked box is never out of sight
		let open = self.has_focus(window, cx)
			|| !self.description.read(cx).value().is_empty()
			|| self.amend != Amend::Off
			|| self.sign_off == SignOff::Yes
			|| is_preview;
		let session = self.session.clone();
		let all = if self.unstages {
			Button::new("unstage-all").label("Unstage All").debug_selector(|| String::from("unstage all")).on_click(
				move |_, _, cx| {
					session.update(cx, |session, cx| {
						session.act(Action::UnstageAll, cx);
					});
				},
			)
		} else {
			Button::new("stage-all").label("Stage All").debug_selector(|| String::from("stage all")).on_click(
				move |_, _, cx| {
					session.update(cx, |session, cx| {
						session.act(Action::StageAll, cx);
					});
				},
			)
		};
		let commit = Button::new("commit")
			.label("Commit")
			.primary()
			.off(!self.can_commit(cx))
			.on_click(cx.listener(|this, _, window, cx| this.commit(window, cx)));
		// before the first commit there is none to replace, and a box that is ticked can always be unticked
		let status = self.session.read(cx).status.ready();
		let has_commit = status.is_some_and(|status| !matches!(status.head, Head::Unborn { .. }));
		let amend = Checkbox::new("amend")
			.label("Amend")
			.checked(self.amend != Amend::Off)
			.off(!has_commit && self.amend == Amend::Off)
			.on_click(cx.listener(|this, ticked: &bool, window, cx| this.set_amend(*ticked, window, cx)));
		let sign_off = Checkbox::new("sign-off").label("Sign Off").checked(self.sign_off == SignOff::Yes).on_click(
			cx.listener(|this, ticked: &bool, _, cx| {
				this.sign_off = match ticked {
					true => SignOff::Yes,
					false => SignOff::No,
				};
				cx.notify();
			}),
		);
		let skip_hooks = Checkbox::new("skip-hooks").label("No Verify").checked(skips).on_click(cx.listener(
			|this, ticked: &bool, _, cx| {
				let folder = this.session.read(cx).repository.folder().to_path_buf();
				SettingsFile::skip_hooks(&folder, Hooked::Commit, *ticked, cx);
			},
		));
		let tab = |label: &'static str, selected: bool| {
			// the tab key goes from the subject to the description
			Button::new(label).label(label).custom(Gooey::quiet(cx)).xsmall().selected(selected).tab_stop(false)
		};
		let write = tab("Write", !is_preview).on_click(cx.listener(|this, _, window, cx| this.show_field(window, cx)));
		let preview = tab("Preview", is_preview).on_click(cx.listener(|this, _, window, cx| this.show_preview(window, cx)));
		let tabs = h_flex().justify_between().child(h_flex().gap_1().child(write).child(preview));
		let (tabs, description) = match &self.tab {
			Tab::Write => (tabs, Textarea::new(&self.description).into_any_element()),
			Tab::Preview(images) => {
				let message = self.highlight.read(cx).message().clone();
				let preview = Self::previewed(message, images, cx).into_any_element();
				(tabs.child(images.clone()), preview)
			}
		};
		let fields = v_flex()
			.gap_2()
			// a click on a tick box must not close the area before it arrives
			.track_focus(&self.focus)
			// undo from the menu means the text while the cursor is in it, as the key does
			.on_action(|_: &Undo, window, cx| window.dispatch_action(Box::new(input::Undo), cx))
			.child(self.highlight.clone())
			.child(Input::new(&self.subject))
			.when(open, |fields| fields.child(tabs).child(description).child(amend).child(sign_off))
			// ticked for good, it stays in sight above the button and doesn't hold the whole area open
			.when(open || skips, |fields| {
				let skip_hooks = div().child(skip_hooks);
				fields.child(skip_hooks.debug_selector(|| String::from("skip hooks")))
			});
		v_flex()
			.flex_none()
			.p_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(fields)
			.child(h_flex().child(CommitterMenu::new(&self.session)))
			.child(h_flex().justify_between().child(all).child(commit))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Amend, CommitArea, Tab},
		crate::{
			git::{Action, Done, Hooks, LastCommit, Repository, Rewrite, SignOff},
			sandbox::Sandbox,
			settings::{Hooked, SettingsFile},
			ui::{
				Commit, Gooey, Undo, announcement::Announcement, main_window::MainWindow, message_view::MessageView,
				question::Question, session::Session,
			},
			vcs::{self, Failure, Unreadable},
		},
		gpui::{
			AppContext, Context, Entity, EntityId, Focusable, InteractiveElement, IntoElement, KeyBinding, Modifiers,
			ParentElement, Pixels, Render, Styled, TestAppContext, VisualTestContext, Window, div, point, px,
		},
		gpui_component::{Root, Theme, WindowExt},
		std::{
			fs,
			os::unix::fs::PermissionsExt,
			path::{Path, PathBuf},
			thread,
			time::{Duration, Instant},
		},
	};

	/// the commit area in a window that answers the keys as the app does
	struct Pane(Entity<CommitArea>);

	impl Render for Pane {
		fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
			let commit = cx.listener(|this, _: &Commit, window, cx| {
				this.0.update(cx, |area, cx| area.commit(window, cx));
			});
			let area = div().debug_selector(|| String::from("area")).child(self.0.clone());
			div().size_full().on_action(commit).child(area)
		}
	}

	impl Pane {
		/// a repository with one commit and a staged file, shown until git has said what is staged
		fn shown(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<CommitArea>, PathBuf, VisualTestContext) {
			let folder = sandbox.repository("message");
			sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=**First**\n\nwith `code`"]);
			fs::write(folder.join("file"), "content").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			let settings = SettingsFile::open(sandbox.root().join("settings.json"));
			app.update(|cx| {
				gpui_component::init(cx);
				cx.set_app_identity("test", "Gooey");
				cx.set_global(settings.expect("settings"));
				// the text size of the app, as the places of the clicks depend on it
				Theme::update(cx, |theme| theme.font_size = px(Gooey::FONT_SIZE));
				cx.bind_keys([KeyBinding::new("cmd-enter", Commit, None), KeyBinding::new("cmd-z", Undo, Some("!Input"))]);
			});
			let repository = sandbox.open(&folder);
			let mut area = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let session = cx.new(|cx| Session::new(repository.clone(), cx));
				let afterwards = cx.focus_handle();
				let shown = cx.new(|cx| CommitArea::new(session, repository, afterwards, window, cx));
				area = Some(shown.clone());
				// which is what leads the tab key through the window
				Root::new(cx.new(|_| Self(shown)), window, cx)
			});
			let area = area.expect("the area is made with the window");
			let mut cx = cx.clone();
			Self::until(&area, &mut cx, |area, cx| area.session.read(cx).status.ready().is_some());
			area.update_in(&mut cx, |area, window, cx| area.focus(window, cx));
			cx.run_until_parked();
			(area, folder, cx)
		}

		/// the same with a last commit that a remote has too, and its message in the fields
		fn shared(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<CommitArea>, PathBuf, VisualTestContext) {
			let (area, folder, mut cx) = Self::shown(sandbox, app);
			sandbox.git(&folder, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
			area.update_in(&mut cx, |area, window, cx| area.set_amend(true, window, cx));
			Self::until(&area, &mut cx, |area, _| matches!(area.amend, Amend::Shown { .. }));
			(area, folder, cx)
		}

		/// lets the app work until something is so, as git runs outside of the clock of the test
		fn until(
			area: &Entity<CommitArea>,
			cx: &mut VisualTestContext,
			is_so: impl Fn(&CommitArea, &Context<CommitArea>) -> bool,
		) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if area.update(cx, |area, cx| is_so(area, cx)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "it never was");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// the area of the same or another repository, as a restart of the app shows it
		fn another(repository: Repository, cx: &mut VisualTestContext) -> Entity<CommitArea> {
			let area = cx.update(|window, cx| {
				let session = cx.new(|cx| Session::new(repository.clone(), cx));
				let afterwards = cx.focus_handle();
				cx.new(|cx| CommitArea::new(session, repository, afterwards, window, cx))
			});
			Self::settled(&area, cx);
			area
		}

		/// lets the area read the draft of the last time
		fn settled(area: &Entity<CommitArea>, cx: &mut VisualTestContext) {
			Self::until(area, cx, |area, _| area.restoring.is_none());
		}

		/// leaves the box as a click on it does
		fn tick_skip_hooks(ticks: bool, area: &Entity<CommitArea>, cx: &mut VisualTestContext) {
			area.update(cx, |area, cx| {
				let folder = area.session.read(cx).repository.folder().to_path_buf();
				SettingsFile::skip_hooks(&folder, Hooked::Commit, ticks, cx);
			});
		}

		/// a click on one of the two tabs below the subject
		fn click(tab: &str, cx: &mut VisualTestContext) {
			let left = match tab {
				"Write" => px(20.),
				_ => px(65.),
			};
			cx.simulate_click(point(left, px(54.)), Modifiers::none());
			cx.run_until_parked();
		}

		fn height(cx: &mut VisualTestContext) -> Pixels {
			cx.debug_bounds("area").expect("the area").size.height
		}

		/// the last commit as git has it, to the byte
		fn committed(sandbox: &Sandbox, folder: &Path) -> String {
			let commit = sandbox.git(folder, &["cat-file", "commit", "HEAD"]).output;
			let commit = String::from_utf8(commit).expect("text");
			let (_, message) = commit.split_once("\n\n").expect("a message");
			String::from(message)
		}
	}

	impl CommitArea {
		/// the images of the preview, where it shows
		fn images(&self) -> Option<EntityId> {
			match &self.tab {
				Tab::Write => None,
				Tab::Preview(images) => Some(images.entity_id()),
			}
		}

		/// the pieces of both fields that do not look like plain text
		fn marked(&self, cx: &Context<Self>) -> Vec<String> {
			let (subject, description) = (self.subject.read(cx), self.description.read(cx));
			let (title, body) = (subject.value(), description.value());
			let title = subject.decorations().iter().map(|piece| &title[piece.range.clone()]);
			let body = description.decorations().iter().map(|piece| &body[piece.range.clone()]);
			title.chain(body).map(String::from).collect()
		}
	}

	impl CommitArea {
		fn last(hash: &str, rewrite: Rewrite) -> Result<Option<LastCommit>, Failure> {
			Ok(Some(LastCommit { hash: String::from(hash), message: String::from("message\n"), rewrite }))
		}
	}

	impl Amend {
		fn text(subject: &str, description: &str) -> (String, String) {
			(String::from(subject), String::from(description))
		}

		fn commit(hash: &str, message: &str) -> LastCommit {
			LastCommit { hash: String::from(hash), message: String::from(message), rewrite: Rewrite::Local }
		}

		/// the commit `abc` with a subject and a body in the fields, in the place of a draft
		fn shown() -> Self {
			Self::Shown { last: Self::commit("abc", "Subject\n\nBody\n"), draft: Self::text("draft", "of the next commit") }
		}
	}

	#[test]
	fn message_test_subject_and_description_are_separated_and_kept_as_typed() {
		let cases = [
			(("Subject", ""), "Subject\n"),
			(("Subject", " \n\t\n"), "Subject\n"),
			(("Subject", "Body"), "Subject\n\nBody\n"),
			// what the description is indented with stays, what is empty around it goes
			(
				("Subject", "\n \n\tindented first line\n\nsecond paragraph  \n\n"),
				"Subject\n\n\tindented first line\n\nsecond paragraph\n",
			),
			(("# not a comment", "# neither"), "# not a comment\n\n# neither\n"),
		];
		for ((subject, description), expected) in cases {
			assert_eq!(CommitArea::message(subject, description), expected, "{subject:?} {description:?}");
		}
	}

	#[test]
	fn fields_test_message_of_a_commit_is_split_where_the_fields_would_put_it_together_again() {
		let cases = [
			("", ("", "")),
			("Subject", ("Subject", "")),
			("Subject\n", ("Subject", "")),
			("Subject\n\nBody\n", ("Subject", "Body")),
			("Subject\n\n\tindented\n\nsecond  \n\n", ("Subject", "\tindented\n\nsecond")),
			// a first paragraph of two lines has no place in a field of one line, so its rest goes below
			("one\ntwo\n\nthree\n", ("one", "two\n\nthree")),
			("# hash\n\n# hash\n", ("# hash", "# hash")),
		];
		for (message, (subject, description)) in cases {
			assert_eq!(CommitArea::fields(message), (String::from(subject), String::from(description)), "{message:?}");
		}
	}

	#[test]
	fn amended_test_message_that_was_not_edited_stays_as_the_commit_has_it_to_the_letter() {
		// each of these would come out changed if the fields put it together again
		for last in ["one\ntwo\n\nthree\n", "Subject\n\n\n\nBody\n", "Subject\nBody", "Subject  \n\nBody\n\n\n"] {
			let (subject, description) = CommitArea::fields(last);
			assert_eq!(CommitArea::amended(last, &subject, &description), last, "{last:?}");
			assert_ne!(CommitArea::message(&subject, &description), last, "{last:?}");
		}
		// an edit in either field is what the commit gets, put together as for any commit
		assert_eq!(CommitArea::amended("one\ntwo\n\nthree\n", "one!", "two\n\nthree"), "one!\n\ntwo\n\nthree\n");
		assert_eq!(CommitArea::amended("Subject\n\nBody\n", "Subject", ""), "Subject\n");
	}

	#[test]
	fn is_ready_test_commit_needs_something_staged_and_an_amend_the_commit_it_replaces() {
		let (commit, asked, amend) = (Amend::Off, Amend::Asked, Amend::shown());
		// a commit: a subject and something staged
		assert!(CommitArea::is_ready("Subject", commit.has_content(true), false));
		assert!(!CommitArea::is_ready("Subject", commit.has_content(false), false));
		assert!(!CommitArea::is_ready(" \t", commit.has_content(true), false));
		// an amend of the message alone needs nothing staged, but git must have said which commit it replaces
		assert!(CommitArea::is_ready("Subject", amend.has_content(false), false));
		assert!(!CommitArea::is_ready("Subject", asked.has_content(true), false));
		assert!(!CommitArea::is_ready("", amend.has_content(false), false));
		// and never two at a time
		assert!(!CommitArea::is_ready("Subject", commit.has_content(true), true));
		assert!(!CommitArea::is_ready("Subject", amend.has_content(true), true));
	}

	#[test]
	fn take_in_test_text_typed_before_gits_first_answer_is_the_draft_that_comes_back() {
		let typed = Amend::text("typed while git was asked", "and more of it");
		let mut amend = Amend::Asked;
		let last = Amend::commit("abc", "Subject\n\nBody\n");
		assert_eq!(amend.take_in(Ok(Some(last)), typed.clone()), Some(Amend::text("Subject", "Body")));
		// unticked again, the fields get back what they held and not what they held when the box was ticked
		assert_eq!(amend.end(), Some(typed.clone()));
		assert_eq!(amend, Amend::Off);
		// without a commit to show, the fields are never written, so what was typed stays where it is
		let unreadable = Failure::Unreadable(Unreadable::Commit);
		for answer in [Ok(None), Err(unreadable)] {
			let mut amend = Amend::Asked;
			assert_eq!(amend.take_in(answer, typed.clone()), None);
			assert_eq!(amend, Amend::Off);
			assert_eq!(amend.end(), None);
		}
	}

	#[test]
	fn take_in_test_failed_read_leaves_the_message_in_the_fields_and_the_box_ticked() {
		let unreadable = Failure::Unreadable(Unreadable::Commit);
		// the message as the commit has it, and one that i am editing, which is nowhere else
		for typed in [Amend::text("Subject", "Body"), Amend::text("Subject, edited", "Body\n\nwith a new paragraph")] {
			let mut amend = Amend::shown();
			assert_eq!(amend.take_in(Err(unreadable.clone()), typed), None);
			assert_eq!(amend, Amend::shown());
		}
	}

	#[test]
	fn take_in_test_another_last_commit_replaces_only_a_message_that_i_did_not_change() {
		let untouched = || Amend::text("Subject", "Body");
		let edited = || Amend::text("Subject", "Body, edited");
		let other = || Amend::commit("abd", "Other\n");
		// the fields follow the commit that is the last one now
		let mut amend = Amend::shown();
		assert_eq!(amend.take_in(Ok(Some(other())), untouched()), Some(Amend::text("Other", "")));
		let followed = Amend::Shown { last: other(), draft: Amend::text("draft", "of the next commit") };
		assert_eq!(amend, followed);
		// an edited message stays with the commit it was the message of, which is no longer the last one
		let mut amend = Amend::shown();
		assert_eq!(amend.take_in(Ok(Some(other())), edited()), None);
		assert_eq!(amend, Amend::shown());
		// the same commit, of which a remote branch holds a copy by now, is taken in without a letter changing
		let pushed = LastCommit {
			rewrite: Rewrite::Shared(vec![String::from("origin/topic")]),
			..Amend::commit("abc", "Subject\n\nBody\n")
		};
		for typed in [untouched(), edited()] {
			let mut amend = Amend::shown();
			assert_eq!(amend.take_in(Ok(Some(pushed.clone())), typed), None);
			let Amend::Shown { last, draft } = amend else { panic!("the box is unticked") };
			assert_eq!((last, draft.0.as_str()), (pushed.clone(), "draft"));
		}
		// no commit is left: the draft comes back, unless that would cost what i typed
		let mut amend = Amend::shown();
		assert_eq!(amend.take_in(Ok(None), untouched()), Some(Amend::text("draft", "of the next commit")));
		assert_eq!(amend, Amend::Off);
		let mut amend = Amend::shown();
		assert_eq!(amend.take_in(Ok(None), edited()), None);
		assert_eq!(amend, Amend::shown());
		// an answer that comes after the box was unticked writes nothing
		let mut amend = Amend::Off;
		assert_eq!(amend.take_in(Ok(Some(other())), untouched()), None);
		assert_eq!(amend, Amend::Off);
	}

	#[test]
	fn after_test_fields_are_cleared_only_while_they_hold_the_message_that_was_sent() {
		let sent = Amend::text("Subject", "Body");
		// a commit went through: the fields are empty
		let mut amend = Amend::Off;
		assert_eq!(amend.after(&sent, &sent), Some(Amend::text("", "")));
		// more was typed while git was at work: that is not in the commit, and stays
		let typed = Amend::text("Subject", "Body\n\ntyped while git was asked");
		assert_eq!(amend.after(&sent, &typed), None);
		// an amend went through: the draft of the next commit is back, and the box is unticked
		let mut amend = Amend::shown();
		let draft = Amend::text("draft", "of the next commit");
		assert_eq!(amend.after(&sent, &sent), Some(draft.clone()));
		assert_eq!(amend, Amend::Off);
		// the box was unticked while the amend was under way: the draft came back then, and stays
		let mut amend = Amend::shown();
		assert_eq!(amend.end(), Some(draft.clone()));
		assert_eq!(amend.after(&sent, &draft), None);
		assert_eq!(amend, Amend::Off);
		// and an amend whose message i went on editing leaves the fields and the box as they are
		let mut amend = Amend::shown();
		assert_eq!(amend.after(&sent, &typed), None);
		assert_eq!(amend, Amend::shown());
	}

	#[test]
	fn before_amend_test_only_a_commit_that_is_mine_alone_and_still_the_last_is_replaced_unasked() {
		let before =
			|shown: &str, last| CommitArea::before_amend(String::from("better\n"), SignOff::No, Hooks::Skipped, shown, last);
		let asked = |rewrite: Rewrite| {
			let question = before("abc", CommitArea::last("abc", rewrite));
			question.map(|(_, question)| question.map(|question| question.title))
		};
		assert_eq!(asked(Rewrite::Local), Ok(None));
		assert_eq!(asked(Rewrite::Shared(vec![String::from("origin/topic")])), Ok(Some("Amend a Pushed Commit?")));
		assert_eq!(
			asked(Rewrite::Main(vec![String::from("origin/main")])),
			Ok(Some("Rewrite the History of a Main Branch?"))
		);
		// with or without a question, the amend that starts is the one that was asked for, of the commit as git
		// described it just now and not as the window knew it, so that git can refuse it once that is old
		for rewrite in [
			Rewrite::Local,
			Rewrite::Shared(vec![String::from("origin/topic")]),
			Rewrite::Main(vec![String::from("origin/main")]),
		] {
			let last = CommitArea::last("abc", rewrite.clone());
			let described = last.clone().expect("an answer").expect("a commit");
			let (sent, question) = before("abc", last).expect("an answer");
			let asked = question.map(|question| question.action);
			assert_eq!(asked.is_some(), rewrite != Rewrite::Local, "{rewrite:?}");
			for action in [Some(sent.into()), asked].into_iter().flatten() {
				assert!(
					matches!(
						&action,
						vcs::Action::Git(Action::Amend(message, SignOff::No, Hooks::Skipped, last))
							if message == "better\n" && *last == described
					),
					"{action:?}"
				);
			}
		}
		// another commit is the last one by now, or none is, or git could not say: nothing is amended
		let refused = [
			before("abc", CommitArea::last("abd", Rewrite::Local)),
			before("abc", CommitArea::last("ABC", Rewrite::Local)),
			before("", CommitArea::last("abc", Rewrite::Local)),
			before("abc", Ok(None)),
		];
		for refused in refused {
			assert_eq!(refused.map(|_| ()), Err(Failure::AmendsAnother));
		}
		let unreadable = Failure::Unreadable(Unreadable::Commit);
		assert_eq!(before("abc", Err(unreadable.clone())).map(|_| ()), Err(unreadable));
	}

	#[test]
	fn set_amend_test_box_unticked_while_git_is_asked_amends_nothing_and_says_nothing() {
		// a commit that others still have has a question
		for is_shared in [false, true] {
			let sandbox = Sandbox::with_program(&format!(
				"if [ -e ../armed ]; then case \"$*\" in *--contains*) {};; esac; fi\nexec git \"$@\"",
				Sandbox::waits_for(Path::new("../goes on"))
			));
			let mut app = TestAppContext::single();
			let (area, folder, mut cx) = Pane::shared(&sandbox, &mut app);
			let cx = &mut cx;
			let commit = || sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let before = commit();
			if !is_shared {
				sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/main"]);
			}
			fs::write(sandbox.root().join("armed"), "").expect("written");
			area.update_in(cx, |area, window, cx| {
				area.commit(window, cx);
				area.session.update(cx, |session, _| session.leave());
				assert!(!area.can_commit(cx));
			});
			cx.run_until_parked();
			area.update_in(cx, |area, window, cx| {
				area.set_amend(false, window, cx);
			});
			fs::write(sandbox.root().join("goes on"), "").expect("written");
			MainWindow::waits_a_moment(cx);
			area.read_with(cx, |area, cx| {
				assert!(area.committing.is_none());
				assert_eq!(area.session.read(cx).report, None);
			});
			assert_eq!(Announcement::told(cx), [""; 0]);
			assert_eq!(commit(), before, "{is_shared}");
		}
	}

	#[test]
	fn commit_test_amend_whose_question_lost_its_place_is_dropped_and_said_and_can_be_asked_for_again() {
		for (leaves, told) in [(true, vec![format!("message: {}", Failure::NotAsked("Amend"))]), (false, Vec::new())] {
			let sandbox = Sandbox::new();
			let mut app = TestAppContext::single();
			let (area, folder, mut cx) = Pane::shared(&sandbox, &mut app);
			let cx = &mut cx;
			let before = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let is_asked = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
			area.update_in(cx, |area, window, cx| {
				area.commit(window, cx);
				let session = area.session.clone();
				match leaves {
					true => session.update(cx, |session, _| session.leave()),
					false => Session::ask(&session.downgrade(), Question::fetch(), window, cx),
				}
			});
			Pane::until(&area, cx, |area, cx| area.session.read(cx).report.is_some());
			let report = area.read_with(cx, |area, cx| area.session.read(cx).report.clone());
			assert_eq!(report, Some(Err(Failure::NotAsked("Amend"))));
			assert_eq!(Announcement::told(cx), told);
			if !leaves {
				cx.simulate_keystrokes("escape");
			}
			area.update(cx, |area, cx| area.session.update(cx, Session::come_back));
			MainWindow::waits_a_moment(cx);
			assert!(!is_asked(cx));
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), before);
			area.update_in(cx, |area, window, cx| area.commit(window, cx));
			Pane::until(&area, cx, |area, _| area.checking.is_none());
			assert!(is_asked(cx));
		}
	}

	#[test]
	fn released_test_amend_whose_window_closed_while_git_was_asked_is_said_once() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shared(&sandbox, &mut app);
		let before = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		area.update_in(&mut cx, |area, window, cx| {
			area.commit(window, cx);
			window.remove_window();
		});
		drop(area);
		MainWindow::waits_a_moment(&mut cx);
		assert_eq!(
			Announcement::told(&cx),
			["message: Gooey had a question about \u{201c}Amend\u{201d}, but you'd moved on, so nothing was done"]
		);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), before);
	}

	#[test]
	fn amended_test_subject_with_a_tab_that_the_field_can_not_hold_stays_as_the_commit_has_it() {
		// a field of one line drops line breaks and tabs from whatever it is filled with, as `normalize_input` of
		// gpui-base does, so it never gives back what it was given here
		let held = |subject: &str| subject.replace(['\n', '\r', '\t'], "");
		for last in ["Fix\tthe table\n\nBody\n", "Subject\r\n\r\nBody\r\n"] {
			let (subject, description) = CommitArea::fields(last);
			assert_eq!(CommitArea::amended(last, &held(&subject), &description), last, "{last:?}");
		}
	}

	#[test]
	fn after_test_message_that_was_committed_does_not_come_back_as_the_draft() {
		let sent = Amend::text("Subject", "Body");
		// the box is ticked while git still makes the commit, so what was sent is taken for the draft
		let mut amend = Amend::Asked;
		let before = Amend::commit("abc", "Before\n");
		let shown = amend.take_in(Ok(Some(before)), sent.clone());
		let shown = shown.expect("the message of the commit before");
		// the commit is made, and git is asked anew what the last one is
		amend.after(&sent, &shown);
		amend.take_in(Ok(Some(Amend::commit("abd", "Subject\n\nBody\n"))), shown);
		// unticked, the fields must not offer the message that is in a commit already
		assert_ne!(amend.end(), Some(sent));
	}

	#[test]
	fn fields_test_subject_is_what_a_field_of_one_line_holds_of_it() {
		let cases = [
			("Fix\tthe table\n\nBody\n", ("Fixthe table", "Body")),
			("\tSubject\t\n", ("Subject", "")),
			// the line ends of windows stay in the description, which holds any sign
			("Subject\r\n\r\nBody\twith a tab\r\nmore\r\n", ("Subject", "\r\nBody\twith a tab\r\nmore")),
		];
		for (message, (subject, description)) in cases {
			assert_eq!(CommitArea::fields(message), (String::from(subject), String::from(description)), "{message:?}");
		}
	}

	#[test]
	fn take_in_test_message_with_a_tab_in_its_subject_counts_as_one_that_i_did_not_change() {
		let draft = Amend::text("draft", "of the next commit");
		let mut amend = Amend::Asked;
		let last = Amend::commit("abc", "Fix\tthe table\n\nBody\n");
		let shown = amend.take_in(Ok(Some(last)), draft.clone());
		let shown = shown.expect("the message of the commit");
		assert_eq!(shown, Amend::text("Fixthe table", "Body"));
		// the fields hold what they were given, so they follow the commit that is the last one now
		let other = Amend::commit("abd", "Other\n");
		assert_eq!(amend.take_in(Ok(Some(other)), shown), Some(Amend::text("Other", "")));
		assert_eq!(amend.end(), Some(draft));
	}

	#[test]
	fn show_preview_test_area_stays_as_it_is_and_the_cursor_comes_back_to_its_place() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, _, mut cx) = Pane::shown(&sandbox, &mut app);
		cx.simulate_input("Subject");
		// the tab key leads from the subject to the description and not to the tabs between them
		cx.simulate_keystrokes("tab");
		cx.simulate_input("a **bold** end");
		cx.simulate_keystrokes("left left left");
		let height = Pane::height(&mut cx);
		Pane::click("Preview", &mut cx);
		let images = area.read_with(&cx, |area, _| area.images());
		assert!(images.is_some());
		assert_eq!(Pane::height(&mut cx), height);
		// nothing that is typed now gets into a field that is out of sight, and undo changes nothing in it
		cx.simulate_input("lost");
		cx.simulate_keystrokes("cmd-z");
		Pane::click("Preview", &mut cx);
		assert_eq!(area.read_with(&cx, |area, _| area.images()), images);
		Pane::click("Write", &mut cx);
		assert_eq!(area.read_with(&cx, |area, _| area.images()), None);
		assert_eq!(Pane::height(&mut cx), height);
		cx.simulate_input("X");
		let typed = |area: &CommitArea, cx: &Context<CommitArea>| area.typed(cx);
		assert_eq!(area.update(&mut cx, |area, cx| typed(area, cx)), Amend::text("Subject", "a **bold** Xend"));
		cx.simulate_keystrokes("cmd-z");
		assert_eq!(
			area.update(&mut cx, |area, cx| (typed(area, cx), area.marked(cx))),
			(Amend::text("Subject", "a **bold** end"), vec![String::from("**bold**")])
		);
	}

	#[test]
	fn show_preview_test_empty_area_stays_open_and_a_cursor_in_the_subject_stays_there() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, _, mut cx) = Pane::shown(&sandbox, &mut app);
		let open = Pane::height(&mut cx);
		Pane::click("Preview", &mut cx);
		// the keyboard goes somewhere else, which closes an empty area only while the field shows
		area.update_in(&mut cx, |area, window, cx| area.afterwards.clone().focus(window, cx));
		cx.run_until_parked();
		assert_eq!(Pane::height(&mut cx), open);
		area.update_in(&mut cx, |area, window, cx| area.focus(window, cx));
		cx.simulate_input("**a**");
		cx.run_until_parked();
		assert_eq!(Pane::height(&mut cx), open);
		let message = area.read_with(&cx, |area, cx| area.highlight.read(cx).message().clone());
		assert_eq!(message, "**a**  \n");
		Pane::click("Write", &mut cx);
		area.update_in(&mut cx, |area, window, cx| {
			assert!(area.subject.focus_handle(cx).is_focused(window));
			assert_eq!(area.marked(cx), ["**a**"]);
		});
	}

	#[test]
	fn commit_test_key_works_in_both_tabs_and_the_commit_has_every_byte_that_was_typed() {
		let description = "** a ** <b>**b**</b> ~~c~~\n\n    `code`\n# d\n> e \\* &amp; 🎉\n![f](g)";
		for tab in ["Write", "Preview"] {
			let sandbox = Sandbox::new();
			let mut app = TestAppContext::single();
			let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
			cx.simulate_input("*Subject* `x`");
			cx.simulate_keystrokes("tab");
			cx.simulate_input(description);
			Pane::click(tab, &mut cx);
			cx.simulate_keystrokes("cmd-enter");
			assert!(area.read_with(&cx, |area, _| area.committing.is_some()), "{tab}");
			Pane::until(&area, &mut cx, |area, _| area.committing.is_none());
			assert_eq!(Pane::committed(&sandbox, &folder), format!("*Subject* `x`\n\n{description}\n"), "{tab}");
			// the next message starts in empty fields
			area.update(&mut cx, |area, cx| {
				assert_eq!(area.images(), None);
				assert_eq!(area.typed(cx), Amend::text("", ""));
				assert_eq!(area.marked(cx), [""; 0]);
				assert_eq!(area.highlight.read(cx).message(), "");
			});
		}
	}

	#[test]
	fn commit_test_hooks_are_left_out_until_the_box_is_unticked_and_only_in_that_repository() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Sandbox::with_hook(&folder, "pre-commit", "exit 1");
		let commits = || sandbox.text(&folder, &["rev-list", "--count", "HEAD"]);
		let unverified = || {
			let commands = sandbox.entries().into_iter().map(|entry| entry.command);
			let commands = commands.filter(|command| command.contains("--cleanup=verbatim"));
			let unverified = commands.map(|command| command.contains("--no-verify"));
			unverified.collect::<Vec<_>>()
		};
		let mut commit = |subject: &str, ticks: Option<bool>| {
			if let Some(ticks) = ticks {
				Pane::tick_skip_hooks(ticks, &area, &mut cx);
			}
			area.update_in(&mut cx, |area, window, cx| {
				area.fill(&Amend::text(subject, ""), window, cx);
				area.commit(window, cx);
				assert!(area.committing.is_some(), "{subject}");
			});
			Pane::until(&area, &mut cx, |area, _| area.committing.is_none());
			// the next one is about what is staged then
			fs::write(folder.join("file"), subject).expect("written");
			sandbox.git(&folder, &["add", "file"]);
			area.update(&mut cx, |area, cx| {
				area.session.update(cx, Session::refresh);
				area.hooks(cx)
			})
		};
		// the box starts out unticked, and stays as i left it whatever became of a commit
		assert_eq!(commit("refused", None), Hooks::Run);
		assert_eq!((commits(), unverified()), (String::from("1"), vec![false]));
		assert_eq!(commit("before", Some(true)), Hooks::Skipped);
		assert_eq!(commit("past the hook", None), Hooks::Skipped);
		assert_eq!((commits(), unverified()), (String::from("3"), vec![false, true, true]));
		assert_eq!(commit("refused again", Some(false)), Hooks::Run);
		assert_eq!((commits(), unverified()), (String::from("3"), vec![false, true, true, false]));
		// the undo of the one that went through is the undo of a commit
		let session = area.read_with(&cx, |area, _| area.session.clone());
		let undo = session.update(&mut cx, |session, cx| session.act(Action::Undo(None), cx));
		Pane::until(&area, &mut cx, |area, cx| {
			let mut activity = area.session.read(cx).activity.iter();
			activity.any(|activity| {
				let title = String::from("Commit \u{201c}past the hook\u{201d}");
				activity.ticket == undo && activity.result == Some(Ok(Done::Undone(title)))
			})
		});
		assert_eq!(commits(), "2");
		// opened anew the repository has the tick, and another one doesn't, also after a restart of the app
		Pane::tick_skip_hooks(true, &area, &mut cx);
		cx.run_until_parked();
		let other = sandbox.open(&sandbox.committed("other", &[("file", b"1\n")]));
		let settings = SettingsFile::open(sandbox.root().join("settings.json"));
		cx.update(|_, cx| cx.set_global(settings.expect("settings")));
		let again = sandbox.open(&folder);
		let hooks = [again, other].map(|repository| {
			let area = Pane::another(repository, &mut cx);
			area.read_with(&cx, |area, cx| area.hooks(cx))
		});
		assert_eq!(hooks, [Hooks::Skipped, Hooks::Run]);
	}

	#[test]
	fn render_test_box_that_leaves_the_hooks_out_stays_in_sight_and_the_area_closes_around_it() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, _, mut cx) = Pane::shown(&sandbox, &mut app);
		cx.update(|window, cx| window.blur(cx));
		cx.run_until_parked();
		let closed = Pane::height(&mut cx);
		assert!(cx.debug_bounds("skip hooks").is_none());
		Pane::tick_skip_hooks(true, &area, &mut cx);
		cx.update(|window, cx| window.blur(cx));
		cx.run_until_parked();
		let on_it = cx.debug_bounds("skip hooks").expect("in sight").center();
		let height = Pane::height(&mut cx);
		assert!(height > closed && height < closed + px(40.), "{closed:?} {height:?}");
		// and a click on it takes the tick away
		cx.simulate_click(on_it, Modifiers::none());
		cx.run_until_parked();
		let hooks = area.read_with(&cx, |area, cx| area.hooks(cx));
		assert_eq!(hooks, Hooks::Run);
	}

	#[test]
	fn restore_test_message_that_was_typed_is_there_again_until_its_commit_is_made() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		cx.simulate_input("half an idea");
		cx.run_until_parked();
		let on_disk = || sandbox.open(&folder).draft();
		// not with every key
		assert_eq!(on_disk(), Amend::text("", ""));
		cx.executor().advance_clock(CommitArea::TYPED);
		cx.run_until_parked();
		assert_eq!(on_disk(), Amend::text("half an idea", ""));
		// a crash later the message stands there again
		let again = Pane::another(sandbox.open(&folder), &mut cx);
		let typed = again.read_with(&cx, |area, cx| area.typed(cx));
		assert_eq!(typed, Amend::text("half an idea", ""));
		// the message of the last commit takes its place in the fields and not on the disk
		area.update_in(&mut cx, |area, window, cx| area.set_amend(true, window, cx));
		Pane::until(&area, &mut cx, |area, _| matches!(area.amend, Amend::Shown { .. }));
		cx.executor().advance_clock(CommitArea::TYPED);
		cx.run_until_parked();
		assert_eq!(on_disk(), Amend::text("half an idea", ""));
		area.update_in(&mut cx, |area, window, cx| {
			area.set_amend(false, window, cx);
			area.commit(window, cx);
			assert!(area.committing.is_some());
		});
		Pane::until(&area, &mut cx, |area, _| area.committing.is_none());
		cx.run_until_parked();
		assert_eq!(on_disk(), Amend::text("", ""));
		assert_eq!(Pane::committed(&sandbox, &folder), "half an idea\n");
	}

	#[test]
	fn keep_test_message_that_was_committed_never_comes_after_its_own_removal() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		// the test runs what waits in any order, so one round could come out right by luck
		for round in 0..20 {
			area.update_in(&mut cx, |area, window, cx| {
				area.fill(&Amend::text("committed", ""), window, cx);
				area.keep(cx);
				area.fill(&Amend::text("", ""), window, cx);
				area.keep(cx);
			});
			cx.run_until_parked();
			let kept = sandbox.open(&folder).draft();
			assert_eq!(kept, Amend::text("", ""), "round {round}");
		}
	}

	#[test]
	fn restore_test_what_i_typed_before_the_disk_answered_leaves_the_older_draft_behind_it() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		let repository = sandbox.open(&folder);
		let nothing = Amend::text("", "");
		let mut was = nothing.clone();
		for (older, typed, both) in [
			(("a long text", "of mine"), ("x", ""), ("x", "a long text\n\nof mine")),
			(("a long text", ""), ("", "x"), ("", "x\n\na long text")),
			(("", "only words"), ("x", "y"), ("x", "y\n\nonly words")),
			// begun with the very words that are there
			(("a long text", "of mine"), ("a long text", ""), ("a long text", "of mine")),
			(("a long text", "of mine"), ("", ""), ("a long text", "of mine")),
			(("", ""), ("x", "y"), ("x", "y")),
			// of a commit that was made before the app died, which is no draft anymore
			(("**First**", "with `code`"), ("x", ""), ("x", "")),
		] {
			let [older, typed, both] = [older, typed, both].map(|(subject, description)| Amend::text(subject, description));
			for closes in [false, true] {
				repository.keep_draft(&was, &older).expect("written");
				let next = cx.update(|window, cx| {
					let session = cx.new(|cx| Session::new(repository.clone(), cx));
					let afterwards = cx.focus_handle();
					let next = cx.new(|cx| CommitArea::new(session, repository.clone(), afterwards, window, cx));
					next.update(cx, |next, cx| next.fill(&typed, window, cx));
					next
				});
				if !closes {
					Pane::settled(&next, &mut cx);
					assert_eq!(next.read_with(&cx, |next, cx| next.typed(cx)), both);
					cx.executor().advance_clock(CommitArea::TYPED);
					cx.run_until_parked();
					assert_eq!(repository.draft(), both);
				}
				drop(next);
				cx.update(|_, _| {});
				cx.run_until_parked();
				was = repository.draft();
				// where the window closes first, nobody has asked git about the commit yet
				if older != Amend::text("**First**", "with `code`") {
					assert_eq!(was, both, "closes: {closes}");
				}
			}
		}
	}

	#[test]
	fn take_over_test_area_that_was_replaced_before_the_disk_answered_hands_over_no_empty_fields() {
		for typed in ["", "x"] {
			let sandbox = Sandbox::new();
			let mut app = TestAppContext::single();
			let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
			Pane::settled(&area, &mut cx);
			let repository = sandbox.open(&folder);
			let [nothing, older] = ["", "a long text"].map(|subject| Amend::text(subject, ""));
			repository.keep_draft(&nothing, &older).expect("written");
			let next = cx.update(|window, cx| {
				let [first, next] = [(); 2].map(|()| {
					let session = cx.new(|cx| Session::new(repository.clone(), cx));
					let afterwards = cx.focus_handle();
					cx.new(|cx| CommitArea::new(session, repository.clone(), afterwards, window, cx))
				});
				first.update(cx, |first, cx| first.fill(&Amend::text(typed, ""), window, cx));
				let unsent = first.read(cx).unsent(cx);
				next.update(cx, |next, cx| next.take_over(unsent, window, cx));
				next
			});
			Pane::settled(&next, &mut cx);
			let both = match typed {
				"" => older,
				typed => Amend::text(typed, "a long text"),
			};
			assert_eq!(next.read_with(&cx, |next, cx| next.typed(cx)), both);
		}
	}

	#[test]
	fn restore_test_window_that_closes_right_after_the_last_key_loses_no_word() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		cx.simulate_input("the last word");
		drop(area);
		cx.update(|window, _| window.remove_window());
		cx.run_until_parked();
		let kept = sandbox.open(&folder).draft();
		assert_eq!(kept, Amend::text("the last word", ""));
	}

	#[test]
	fn restore_test_what_i_typed_wins_over_the_message_that_git_prepared_which_is_no_draft() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		let prepares = |area: &Entity<CommitArea>, cx: &mut VisualTestContext| {
			area.update_in(cx, |area, window, cx| {
				let prepared = Some(String::from("Merge branch 'other'\n"));
				area.session.update(cx, |session, _| session.prepared = prepared);
				area.prepare(window, cx);
			});
			cx.executor().advance_clock(CommitArea::TYPED);
			cx.run_until_parked();
			area.read_with(cx, |area, cx| area.typed(cx))
		};
		// git has its own message in a file of its own, and writes it anew for the next merge
		assert_eq!(prepares(&area, &mut cx), Amend::text("Merge branch 'other'", ""));
		let repository = sandbox.open(&folder);
		let nothing = Amend::text("", "");
		assert_eq!(repository.draft(), nothing);
		let mine = Amend::text("mine", "and more");
		repository.keep_draft(&nothing, &mine).expect("written");
		let again = Pane::another(repository, &mut cx);
		assert_eq!(prepares(&again, &mut cx), mine);
	}

	#[test]
	fn finished_test_commit_that_is_called_off_while_it_waits_can_be_made_again() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let session = area.read_with(&cx, |area, _| area.session.clone());
		session.update(&mut cx, |session, cx| {
			let first = Action::Commit(String::from("first"), SignOff::No, Hooks::Run);
			session.act(first, cx);
		});
		cx.simulate_input("Subject");
		cx.simulate_keystrokes("cmd-enter");
		let ticket = area.read_with(&cx, |area, _| area.committing.as_ref().map(|commit| commit.ticket));
		let ticket = ticket.expect("a commit that waits");
		session.update(&mut cx, |session, cx| session.cancel_activity(ticket, cx));
		cx.run_until_parked();
		area.update(&mut cx, |area, cx| {
			assert!(area.can_commit(cx));
			assert_eq!(area.typed(cx), Amend::text("Subject", ""));
		});
		fs::write(goes_on, "").expect("written");
		Pane::until(&area, &mut cx, |area, cx| !area.session.read(cx).is_busy());
	}

	#[test]
	fn finished_test_commit_that_failed_stays_in_the_preview_with_its_message() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		cx.simulate_input("Subject");
		Pane::click("Preview", &mut cx);
		fs::write(folder.join(".git/index.lock"), "").expect("written");
		cx.simulate_keystrokes("cmd-enter");
		Pane::until(&area, &mut cx, |area, _| area.committing.is_none());
		area.update(&mut cx, |area, cx| {
			assert!(area.images().is_some());
			assert_eq!(area.typed(cx), Amend::text("Subject", ""));
		});
	}

	#[test]
	fn set_amend_test_message_of_the_commit_is_marked_and_previewed_and_the_draft_comes_back() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		cx.simulate_input("a *draft*");
		Pane::click("Preview", &mut cx);
		let images = area.read_with(&cx, |area, _| area.images());
		area.update_in(&mut cx, |area, window, cx| area.set_amend(true, window, cx));
		Pane::until(&area, &mut cx, |area, _| matches!(area.amend, Amend::Shown { .. }));
		area.update(&mut cx, |area, cx| {
			assert_eq!(area.marked(cx), ["**First**", "`code`"]);
			let message = area.highlight.read(cx).message();
			assert_eq!(message, "**First**  \n  \nwith `code`  \n");
			// the images of the draft are not the ones of this message
			assert!(area.images().is_some());
			assert_ne!(area.images(), images);
		});
		area.update_in(&mut cx, |area, window, cx| area.set_amend(false, window, cx));
		area.update(&mut cx, |area, cx| {
			assert_eq!(area.typed(cx), Amend::text("a *draft*", ""));
			assert_eq!(area.marked(cx), ["*draft*"]);
		});
		// and an amend out of the preview ends in the field, with the draft in it
		area.update_in(&mut cx, |area, window, cx| area.set_amend(true, window, cx));
		Pane::until(&area, &mut cx, |area, _| matches!(area.amend, Amend::Shown { .. }));
		cx.simulate_keystrokes("cmd-enter");
		Pane::until(&area, &mut cx, |area, _| area.amend == Amend::Off);
		assert_eq!(Pane::committed(&sandbox, &folder), "**First**\n\nwith `code`\n");
		area.update(&mut cx, |area, cx| {
			assert_eq!(area.images(), None);
			assert_eq!(area.typed(cx), Amend::text("a *draft*", ""));
			assert_eq!(area.marked(cx), ["*draft*"]);
		});
	}

	#[test]
	fn take_over_test_amend_goes_along_with_its_edited_message_and_the_draft_behind_it() {
		for edited in [false, true] {
			let sandbox = Sandbox::new();
			let mut app = TestAppContext::single();
			let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
			let draft = Amend::text("Next commit", "Long text");
			area.update_in(&mut cx, |area, window, cx| {
				area.fill(&draft, window, cx);
				area.sign_off = SignOff::Yes;
				area.set_amend(true, window, cx);
			});
			Pane::until(&area, &mut cx, |area, _| matches!(area.amend, Amend::Shown { .. }));
			let message = match edited {
				true => Amend::text("**First**, corrected", "with `code`"),
				false => Amend::text("**First**", "with `code`"),
			};
			area.update_in(&mut cx, |area, window, cx| area.fill(&message, window, cx));
			let moved = folder.with_file_name("moved");
			fs::rename(&folder, &moved).expect("moved");
			let repository = sandbox.open(&moved);
			let next = cx.update(|window, cx| {
				let unsent = area.read(cx).unsent(cx);
				let session = cx.new(|cx| Session::new(repository.clone(), cx));
				let afterwards = cx.focus_handle();
				let next = cx.new(|cx| CommitArea::new(session, repository, afterwards, window, cx));
				next.update(cx, |next, cx| next.take_over(unsent, window, cx));
				next
			});
			// the refresh has asked git about the last commit, and that changes nothing
			Pane::until(&next, &mut cx, |next, _| next.reading.is_some());
			Pane::until(&next, &mut cx, |next, cx| next.session.read(cx).status.ready().is_some());
			next.update_in(&mut cx, |next, window, cx| {
				assert_eq!(next.typed(cx), message);
				assert!(next.sign_off == SignOff::Yes);
				next.set_amend(false, window, cx);
				assert_eq!(next.typed(cx), draft);
			});
		}
	}

	#[test]
	fn previewed_test_images_are_found_as_in_the_history_and_none_is_fetched() {
		let sandbox = Sandbox::new();
		sandbox.set_curl("exit 1");
		let mut app = TestAppContext::single();
		let (area, _, mut cx) = Pane::shown(&sandbox, &mut app);
		cx.simulate_input("Subject");
		cx.simulate_keystrokes("tab");
		cx.simulate_input("![a](https://a.example/a.png) `![b](https://a.example/b)`");
		Pane::click("Preview", &mut cx);
		let state = area.read_with(&cx, |area, cx| match &area.tab {
			Tab::Write => None,
			Tab::Preview(images) => Some(images.read(cx).state()),
		});
		assert_eq!(state, Some((1, 0, false)));
		let entries = sandbox.entries().into_iter();
		let fetches = entries.filter(|entry| entry.command.contains("a.example"));
		assert_eq!(fetches.count(), 0);
	}

	#[test]
	fn set_amend_test_images_of_a_long_draft_are_never_offered_for_the_commit_that_took_its_place() {
		let sandbox = Sandbox::new();
		sandbox.set_curl("exit 1");
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		// longer than what is parsed in the moment it is drawn, and without any image
		let last = format!("Last\n\n{}", "word ".repeat(1000));
		fs::write(folder.join("message"), last).expect("written");
		let commit = ["commit", "--quiet", "--allow-empty", "--file=message"];
		sandbox.git(&folder, &commit);
		cx.simulate_input("Draft");
		area.update_in(&mut cx, |area, window, cx| {
			let draft = "![a](https://a.example/draft.png)";
			let fields = (String::from("Draft"), String::from(draft));
			area.fill(&fields, window, cx);
		});
		Pane::click("Preview", &mut cx);
		let state = |area: &CommitArea, cx: &Context<CommitArea>| match &area.tab {
			Tab::Write => None,
			Tab::Preview(images) => Some(images.read(cx).state()),
		};
		assert_eq!(area.update(&mut cx, |area, cx| state(area, cx)), Some((1, 0, false)));
		area.update_in(&mut cx, |area, window, cx| area.set_amend(true, window, cx));
		Pane::until(&area, &mut cx, |area, _| matches!(area.amend, Amend::Shown { .. }));
		cx.run_until_parked();
		assert!(area.update(&mut cx, |area, cx| area.typed(cx).0 == "Last"));
		// the message in the preview holds no image, so there is no button and nothing to fetch
		assert_eq!(area.update(&mut cx, |area, cx| state(area, cx)), Some((0, 0, false)));
	}

	#[test]
	fn commit_test_empty_lines_in_a_block_of_code_are_committed_as_typed_and_as_previewed() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		let description = "```\none\n\n\ntwo\n```";
		cx.simulate_input("Subject");
		cx.simulate_keystrokes("tab");
		cx.simulate_input(description);
		Pane::click("Preview", &mut cx);
		let previewed = area.read_with(&cx, |area, cx| area.highlight.read(cx).message().clone());
		cx.simulate_keystrokes("cmd-enter");
		Pane::until(&area, &mut cx, |area, _| area.committing.is_none());
		let committed = Pane::committed(&sandbox, &folder);
		assert_eq!(committed, format!("Subject\n\n{description}\n"));
		// which is how the history draws it
		let in_history = MessageView::with_its_lines(committed.trim_end());
		assert_eq!(previewed, in_history);
	}

	#[test]
	fn finished_test_message_goes_after_a_commit_that_was_made_and_only_has_no_undo() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		// nothing can be written where the undo information goes once the commit is made
		Sandbox::with_hook(&folder, "post-commit", "/bin/chmod 500 .git/gooey/undo");
		area.update_in(&mut cx, |area, window, cx| {
			area.fill(&Amend::text("made", ""), window, cx);
			area.commit(window, cx);
		});
		Pane::until(&area, &mut cx, |area, _| area.committing.is_none());
		let undo = folder.join(".git/gooey/undo");
		fs::set_permissions(&undo, fs::Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "made");
		let typed = area.read_with(&cx, |area, cx| area.typed(cx));
		assert_eq!(typed, Amend::text("", ""));
	}

	#[test]
	fn keep_test_draft_that_a_full_disk_kept_from_being_replaced_does_not_come_back_after_the_commit() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		let kept = folder.join(".git/gooey");
		let writable = |mode| {
			fs::set_permissions(&kept, fs::Permissions::from_mode(mode)).expect("a folder");
		};
		let types = |subject: &str, cx: &mut VisualTestContext| {
			area.update_in(cx, |area, window, cx| {
				area.fill(&Amend::text(subject, ""), window, cx);
			});
			cx.executor().advance_clock(CommitArea::TYPED);
			cx.run_until_parked();
		};
		types("half an idea", &mut cx);
		writable(0o500);
		types("the whole idea", &mut cx);
		writable(0o700);
		area.update_in(&mut cx, |area, window, cx| {
			area.commit(window, cx);
			assert!(area.committing.is_some());
		});
		Pane::until(&area, &mut cx, |area, _| area.committing.is_none());
		cx.run_until_parked();
		assert_eq!(Pane::committed(&sandbox, &folder), "the whole idea\n");
		assert_eq!(sandbox.open(&folder).draft(), Amend::text("", ""));
	}

	#[test]
	fn keep_the_last_test_draft_that_a_full_disk_refused_is_written_once_there_is_room_again() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		let kept = folder.join(".git/gooey");
		fs::create_dir_all(&kept).expect("a folder");
		fs::set_permissions(&kept, fs::Permissions::from_mode(0o500)).expect("closed");
		cx.simulate_input("my words");
		cx.executor().advance_clock(CommitArea::TYPED);
		cx.run_until_parked();
		fs::set_permissions(&kept, fs::Permissions::from_mode(0o700)).expect("open");
		drop(area);
		cx.update(|window, _| window.remove_window());
		cx.run_until_parked();
		let kept = sandbox.open(&folder).draft();
		assert_eq!(kept, Amend::text("my words", ""));
	}

	#[test]
	fn keep_the_last_test_commit_in_a_second_window_takes_no_words_of_the_first_one_away() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (first, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&first, &mut cx);
		let second = Pane::another(sandbox.open(&folder), &mut cx);
		Pane::until(&second, &mut cx, |area, cx| area.session.read(cx).status.ready().is_some());
		for (area, subject) in [(&first, "a long text"), (&second, "a quick fix")] {
			area.update_in(&mut cx, |area, window, cx| {
				area.fill(&Amend::text(subject, ""), window, cx);
			});
			cx.executor().advance_clock(CommitArea::TYPED);
			cx.run_until_parked();
		}
		second.update_in(&mut cx, |area, window, cx| {
			area.commit(window, cx);
			assert!(area.committing.is_some());
		});
		Pane::until(&second, &mut cx, |area, _| area.committing.is_none());
		cx.run_until_parked();
		assert_eq!(Pane::committed(&sandbox, &folder), "a quick fix\n");
		let typed = first.read_with(&cx, |area, cx| area.typed(cx));
		assert_eq!(typed, Amend::text("a long text", ""));
		drop(first);
		cx.update(|window, _| window.remove_window());
		cx.run_until_parked();
		let kept = sandbox.open(&folder).draft();
		assert_eq!(kept, Amend::text("a long text", ""));
	}

	#[test]
	fn finished_test_window_that_closes_while_a_hook_runs_leaves_no_draft_of_the_commit_that_was_made() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		let goes_on = sandbox.root().join("goes on");
		Sandbox::with_hook(&folder, "pre-commit", &Sandbox::waits_for(&goes_on));
		let session = area.read_with(&cx, |area, _| area.session.clone());
		area.update_in(&mut cx, |area, window, cx| {
			area.fill(&Amend::text("made", ""), window, cx);
		});
		cx.executor().advance_clock(CommitArea::TYPED);
		cx.run_until_parked();
		area.update_in(&mut cx, |area, window, cx| {
			area.commit(window, cx);
			assert!(area.committing.is_some());
		});
		drop(area);
		cx.update(|window, _| window.remove_window());
		cx.run_until_parked();
		fs::write(&goes_on, "").expect("written");
		let began = Instant::now();
		while {
			app.run_until_parked();
			session.read_with(&app, |session, _| session.unfinished().next().is_some())
		} {
			assert!(began.elapsed() < Duration::from_secs(20), "it never was");
			thread::sleep(Duration::from_millis(5));
		}
		drop(session);
		app.update(|_| {});
		app.run_until_parked();
		assert_eq!(Pane::committed(&sandbox, &folder), "made\n");
		assert_eq!(sandbox.open(&folder).draft(), Amend::text("", ""));
	}

	#[test]
	fn keep_the_last_test_window_that_only_shows_a_message_committed_elsewhere_brings_no_draft_back() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (first, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&first, &mut cx);
		first.update_in(&mut cx, |area, window, cx| {
			area.fill(&Amend::text("made", ""), window, cx);
		});
		cx.executor().advance_clock(CommitArea::TYPED);
		cx.run_until_parked();
		let second = Pane::another(sandbox.open(&folder), &mut cx);
		let typed = second.read_with(&cx, |area, cx| area.typed(cx));
		assert_eq!(typed, Amend::text("made", ""));
		first.update_in(&mut cx, |area, window, cx| {
			area.commit(window, cx);
			assert!(area.committing.is_some());
		});
		Pane::until(&first, &mut cx, |area, _| area.committing.is_none());
		// the last commit is another one by the time the window closes
		sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "-m", "later"]);
		drop(second);
		cx.update(|_, _| {});
		cx.run_until_parked();
		assert_eq!(sandbox.open(&folder).draft(), Amend::text("", ""));
	}

	#[test]
	fn restore_test_draft_that_a_crash_left_of_a_commit_that_was_made_goes_at_the_next_start() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (area, folder, mut cx) = Pane::shown(&sandbox, &mut app);
		Pane::settled(&area, &mut cx);
		let nothing = Amend::text("", "");
		let repository = sandbox.open(&folder);
		let first = Amend::text("**First**", "with `code`");
		repository.keep_draft(&nothing, &first).expect("written");
		let again = Pane::another(sandbox.open(&folder), &mut cx);
		cx.executor().advance_clock(CommitArea::TYPED);
		cx.run_until_parked();
		let typed = again.read_with(&cx, |area, cx| area.typed(cx));
		assert_eq!((typed, repository.draft()), (nothing.clone(), nothing));
	}
}
