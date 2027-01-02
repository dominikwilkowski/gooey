use {
	super::{
		Gooey,
		draft::{Draft, Typing},
		off::Off,
		preferences::Preferences,
		push_view::Closed,
		question::Choice,
		revset_names::{Names, Suggestions},
		session::{Loaded, Refreshed, Session},
	},
	crate::{
		jj::{self, Revset, Revsets},
		query::Query,
		vcs::{Commit, Failure},
	},
	gpui::{
		App, AppContext, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, IntoElement,
		ParentElement, Render, Role, SharedString, Styled, StyledText, Subscription, Task, Text, UniformListScrollHandle,
		Window, div, prelude::*, px, uniform_list,
	},
	gpui_component::{
		ActiveTheme, Icon, ResizableState, Sizable,
		button::{Button, ButtonVariants},
		h_flex, h_resizable,
		input::{IndentInline, Input, InputEvent, InputState},
		list::ListState,
		resizable_panel,
		scroll::ScrollableElement,
		searchable_list::SearchableVec,
		select::{Select, SelectEvent, SelectState},
		v_flex,
	},
	gpui_kit_assets::IconName,
	jj_revset_table::Table,
	std::{collections::BTreeSet, ops::Range, path::PathBuf, sync::Arc, time::Duration},
};

type Presets = SelectState<SearchableVec<Choice>>;

impl EventEmitter<Closed> for RevsetView {}

impl Typing for RevsetView {
	fn draft(&mut self) -> &mut Option<Draft> {
		&mut self.draft
	}

	fn unwritten(&self, cx: &App) -> (String, String) {
		match self.is_unsaved(cx) {
			true => (self.named(cx).unwrap_or_default(), self.typed(cx)),
			false => Default::default(),
		}
	}

	fn sending(&self) -> Option<(u64, Entity<Session>)> {
		None
	}
}

/// a new revset or one that is changed, in place of the other views until it is saved or called off
pub struct RevsetView {
	session: Entity<Session>,
	/// the one that is changed, and nothing for a new one
	before: Option<Revset>,
	presets: Option<Entity<Presets>>,
	name: Entity<InputState>,
	text: Entity<InputState>,
	suggestions: Entity<ListState<Suggestions>>,
	/// looks for a function on the right
	search: Entity<InputState>,
	/// the jj that is installed, by its version
	version: Option<String>,
	table: Option<&'static Table>,
	people: BTreeSet<String>,
	files: Arc<Vec<String>>,
	/// what jj says about the text, which is what it warns about where it takes it
	said: Option<Result<String, Failure>>,
	/// what the text finds right now, and how many there are
	/// the last answer stays until the next one is there, so that nothing flickers
	found: Loaded<(Vec<Commit>, usize)>,
	/// the state of the repository that the answer is from
	operation: Option<String>,
	is_looking: bool,
	is_saving: bool,
	/// what isn't saved yet, under the name of the revset
	draft: Option<Draft>,
	/// the name that it was saved under, where the default log has none
	saved: Option<Option<String>>,
	focus: FocusHandle,
	scroll: UniformListScrollHandle,
	split: Entity<ResizableState>,
	_asking: Task<()>,
	_checking: Option<Task<()>>,
	_restoring: Option<Task<()>>,
	_hearing: Vec<Subscription>,
}

impl RevsetView {
	const LABEL: f32 = 64.;
	/// the height of a change, which every row of the list needs to have
	const ROW: f32 = 32.;
	/// how long the keys have to rest before jj is asked
	pub const PAUSE: Duration = Duration::from_millis(300);
	/// what many want, with what it is for
	const PRESETS: [(&'static str, &'static str, &'static str); 2] = [
		(
			"team",
			"trunk()..remote_bookmarks()",
			"Everything that's pushed and isn't in your main bookmark yet, also from others",
		),
		("everything", "all()", "Every change, back to the very first one"),
	];
	/// what is written most, with what goes in front of the cursor, what behind it, and what it finds
	const COMMON: [(&'static str, &'static str, &'static str); 7] = [
		("mine()", "", "Changes you made"),
		("trunk()..", "", "Everything that isn't in your main bookmark yet"),
		("bookmarks(", ")", "Changes with a bookmark"),
		("remote_bookmarks(", ")", "Changes with a bookmark on a remote"),
		("conflicts()", "", "Changes with a conflict"),
		("files(", ")", "Changes to a file or a folder"),
		("author(", ")", "Changes somebody made"),
	];

	pub fn new(
		session: Entity<Session>,
		before: Option<Revset>,
		people: BTreeSet<String>,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let holds = Self::in_one_line(before.as_ref());
		let named = before.as_ref().and_then(|before| before.name.clone()).unwrap_or_default();
		let name = cx.new(|cx| InputState::new(window, cx).default_value(named));
		let text = cx.new(|cx| InputState::new(window, cx).default_value(holds).placeholder("mine() & trunk().."));
		let suggestions = cx.new(|cx| ListState::new(Suggestions::new(text.clone()), window, cx));
		let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
		let presets = before.is_none().then(|| {
			let presets = Self::PRESETS.iter().map(|(name, ..)| Choice::new(*name)).collect::<Vec<_>>();
			cx.new(|cx| SelectState::new(SearchableVec::new(presets), None, window, cx))
		});
		let mut hearing = vec![
			cx.subscribe_in(&session, window, |this, _, _: &Refreshed, _, cx| this.refreshed(cx)),
			cx.subscribe_in(&name, window, Self::name_changed),
			cx.subscribe(&text, |this, _, event: &InputEvent, cx| match event {
				InputEvent::Change => {
					this.keep_soon(cx);
					this.look(cx);
				}
				InputEvent::Blur | InputEvent::PressEnter { .. } => {
					this.suggestions.update(cx, |list, _| list.delegate_mut().close());
				}
				InputEvent::Focus => {}
			}),
			cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify()),
		];
		if let Some(presets) = &presets {
			hearing.push(cx.subscribe_in(presets, window, |this, _, chosen: &SelectEvent<_>, window, cx| {
				let SelectEvent::Confirm(Some(chosen)) = chosen else {
					return;
				};
				let chosen: &SharedString = chosen;
				if let Some((name, text, _)) = Self::PRESETS.iter().find(|(name, ..)| *name == &**chosen) {
					// the fields take back what was typed before with their own undo
					this.name.update(cx, |input, cx| input.replace_all(*name, window, cx));
					this.text.update(cx, |input, cx| input.replace_all(*text, window, cx));
				}
			}));
		}
		hearing.extend(Self::outlive(cx));
		// the name of a new one comes first, and of one that is there the text is what changes
		let first = if before.is_some() { &text } else { &name };
		first.update(cx, |input, cx| input.focus(window, cx));
		let mut view = Self {
			_asking: Self::ask(&session, cx),
			session,
			before,
			presets,
			name,
			text,
			suggestions,
			search,
			version: None,
			table: None,
			people,
			files: Arc::default(),
			said: None,
			found: Loaded::Loading,
			operation: None,
			is_looking: false,
			is_saving: false,
			draft: None,
			saved: None,
			focus: cx.focus_handle(),
			scroll: UniformListScrollHandle::new(),
			split: cx.new(|_| ResizableState::default()),
			_checking: None,
			_restoring: None,
			_hearing: hearing,
		};
		view.begin_draft(window, cx);
		view.refreshed(cx);
		view.look(cx);
		view
	}

	/// asks the disk for what wasn't saved the last time, which has to be typed over where nothing was typed since
	fn begin_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let name = match &self.before {
			None => String::from("new-revset"),
			Some(Revset { name: None, .. }) => String::from("default-log"),
			Some(Revset { name: Some(name), .. }) if Revsets::is_name(name) => format!("revset-{name}"),
			// the settings can hold names that are no names of files
			Some(_) => return,
		};
		let Some(file) = self.session.read(cx).repository.jj().map(|repository| repository.draft(&name)) else {
			return;
		};
		let (draft, restored) = Draft::new(file, cx);
		self.draft = Some(draft);
		self._restoring = Some(cx.spawn_in(window, async move |this, cx| {
			let Ok((name, text)) = restored.recv().await else {
				return;
			};
			// the view may be closed by now
			this
				.update_in(cx, |this, window, cx| {
					let Some(draft) = &mut this.draft else {
						return;
					};
					draft.is_restored = true;
					if (name.is_empty() && text.is_empty()) || this.is_unsaved(cx) {
						return;
					}
					// the fields go back to what is saved with their own undo
					if !this.is_default_log() {
						this.name.update(cx, |input, cx| input.replace_all(name, window, cx));
					}
					this.text.update(cx, |input, cx| input.replace_all(text, window, cx));
				})
				.ok();
		}));
	}

	/// a field has one line, and a revset in the settings can have several, where a line feed is a space
	fn in_one_line(before: Option<&Revset>) -> String {
		before.map(|before| before.text.replace(['\n', '\r'], " ")).unwrap_or_default()
	}

	/// whether something was typed that isn't saved
	pub fn is_unsaved(&self, cx: &App) -> bool {
		let before = self.before.as_ref();
		let is_named = self.named(cx).is_some_and(|name| Some(&name) != before.and_then(|before| before.name.as_ref()));
		let is_new_name = is_named && (before.is_some() || self.named(cx).is_some_and(|name| !name.is_empty()));
		is_new_name || self.typed(cx) != Self::in_one_line(before).trim()
	}

	/// the revset as it was saved, once it was
	pub fn written(&self, cx: &App) -> Option<Revset> {
		self.session.read(cx).revsets.as_ref()?.find(self.saved.as_ref()?.as_deref()).cloned()
	}

	#[cfg(test)]
	pub fn is_saving(&self) -> bool {
		self.is_saving
	}

	/// the revset that is changed, and nothing for a new one
	pub fn before(&self) -> Option<&Revset> {
		self.before.as_ref()
	}

	/// what stays the same while the view is there: which jj it is, what that can do, and the files
	fn ask(session: &Entity<Session>, cx: &mut Context<Self>) -> Task<()> {
		let repository = session.read(cx).repository.jj().cloned();
		cx.spawn(async move |this, cx| {
			let Some(repository) = repository else {
				return;
			};
			let version = repository.version().await.ok();
			// the view may be closed by now
			this
				.update(cx, |this, cx| {
					this.table = version.as_deref().and_then(Table::for_jj).map(|found| found.table);
					this.version = version;
					this.name_all(cx);
				})
				.ok();
			let files = cx.background_spawn(async move {
				let files = repository.files_of(None).await.unwrap_or_default();
				// a name that is no text can't be written into a revset
				files.into_iter().filter_map(|file: PathBuf| file.into_os_string().into_string().ok()).collect::<Vec<_>>()
			});
			let files = files.await;
			this
				.update(cx, |this, cx| {
					this.files = Arc::new(files);
					this.name_all(cx);
				})
				.ok();
		})
	}

	/// hands everything that has a name by now to the list below the field
	fn name_all(&mut self, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		let (revsets, references) = (session.revsets.as_ref(), session.references.ready());
		let names = Arc::new(Names::new(self.table, revsets, references, &self.people, &self.files));
		self.suggestions.update(cx, |list, _| list.delegate_mut().names = names);
		cx.notify();
	}

	/// the repository was read again, in which the same text can find something else by now
	fn refreshed(&mut self, cx: &mut Context<Self>) {
		let operation = self.session.read(cx).operation.clone();
		if self.operation != operation {
			let is_first = self.operation.is_none();
			self.operation = operation;
			if !is_first {
				self.look(cx);
			}
		}
		self.name_all(cx);
	}

	/// a name has no spaces, so that a dash comes where one was typed
	fn name_changed(
		&mut self,
		name: &Entity<InputState>,
		event: &InputEvent,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		if !matches!(event, InputEvent::Change) {
			return;
		}
		let typed = name.read(cx).value();
		if typed.contains(char::is_whitespace) {
			name.update(cx, |input, cx| {
				let cursor = input.cursor();
				// some spaces of other languages take more bytes than a dash
				let before = typed[..cursor].chars().map(|sign| if sign.is_whitespace() { 1 } else { sign.len_utf8() });
				let cursor = before.sum::<usize>();
				input.set_value(typed.replace(char::is_whitespace, "-"), window, cx);
				input.set_selected_range(cursor..cursor, cx);
			});
		}
		self.keep_soon(cx);
		// a text that names itself is only wrong under that name
		self.look(cx);
	}

	/// the name as jj gets it, and none for the default log
	fn named(&self, cx: &App) -> Option<String> {
		(!self.is_default_log()).then(|| String::from(self.name.read(cx).value().trim()))
	}

	fn is_default_log(&self) -> bool {
		self.before.as_ref().is_some_and(|before| before.name.is_none())
	}

	pub fn typed(&self, cx: &App) -> String {
		String::from(self.text.read(cx).value().trim())
	}

	/// asks jj about the text once the keys rest, where the next key calls off what is asked until then, however long
	/// that would have taken
	fn look(&mut self, cx: &mut Context<Self>) {
		cx.notify();
		let text = self.typed(cx);
		let repository = self.session.read(cx).repository.jj().cloned();
		let Some(repository) = repository.filter(|_| !text.is_empty()) else {
			(self._checking, self.said, self.found, self.is_looking) = (None, None, Loaded::Loading, false);
			return;
		};
		let name = self.named(cx).filter(|name| Revsets::is_name(name));
		let is_default_log = self.is_default_log();
		self.is_looking = true;
		self._checking = Some(cx.spawn(async move |this, cx| {
			cx.background_executor().timer(Self::PAUSE).await;
			// without a name yet any one does that nobody else has
			let name = if is_default_log { None } else { Some(name.as_deref().unwrap_or("gooey-new-revset")) };
			let said = repository.check_revset(name, &text).await;
			let is_taken = said.is_ok();
			// the view may be closed by now
			this
				.update(cx, |this, cx| {
					this.said = Some(said);
					if !is_taken {
						(this.found, this.is_looking) = (Loaded::Loading, false);
					}
					cx.notify();
				})
				.ok();
			if is_taken {
				let found = repository.found_by(&text).await;
				this
					.update(cx, |this, cx| {
						(this.found, this.is_looking) = (found.into(), false);
						cx.notify();
					})
					.ok();
			}
		}));
	}

	/// what keeps the name from being one
	fn wrong_name(&self, cx: &App) -> Option<String> {
		let name = self.named(cx).filter(|name| !name.is_empty())?;
		if !Revsets::is_name(&name) {
			return Some(String::from("A name has letters from a to z, digits and _, with a dash or a dot in between."));
		}
		let is_old = self.before.as_ref().is_some_and(|before| before.name.as_ref() == Some(&name));
		let revsets = self.session.read(cx).revsets.as_ref()?;
		(!is_old && revsets.find(Some(&name)).is_some()).then(|| format!("There's a revset called {name} already."))
	}

	/// what the name does to others, which is allowed
	fn warning(&self, cx: &App) -> Option<String> {
		let name = self.named(cx).filter(|name| !name.is_empty())?;
		let session = self.session.read(cx);
		let references = session.references.ready();
		let is_bookmark = references.is_some_and(|known| known.branches.iter().any(|branch| *branch.name == *name));
		let is_tag = references.is_some_and(|known| known.tags.iter().any(|tag| *tag.name == *name));
		let what = is_bookmark.then_some("bookmark").or(is_tag.then_some("tag"));
		let hidden = what.map(|what| {
			format!("There's a {what} called {name} too. In jj {name} is this revset then, and \"{name}\" the {what}.")
		});
		let old = self.before.as_ref().and_then(|before| before.name.as_ref()).filter(|old| **old != name);
		let broken = old.zip(session.revsets.as_ref()).and_then(|(old, revsets)| {
			Self::broken(old, &revsets.users_of(old)).map(|broken| format!("{broken} Change that too."))
		});
		// what is about the bookmark now is about this from then on, which can be what can't be changed
		let taken = what.zip(session.revsets.as_ref()).and_then(|(what, revsets)| {
			let users = revsets.users_of(&name).join(" and ");
			(!users.is_empty()).then(|| format!("So {users} won't mean the {what} anymore."))
		});
		let warnings = hidden.into_iter().chain(taken).chain(broken).collect::<Vec<_>>();
		(!warnings.is_empty()).then(|| warnings.join(" "))
	}

	/// what stops working without a name
	pub fn broken(name: &str, users: &[&str]) -> Option<String> {
		let users = match users {
			[] => return None,
			[one] => format!("{one} uses"),
			[others @ .., last] => format!("{} and {last} use", others.join(", ")),
		};
		Some(format!("{users} {name} and won't work without it."))
	}

	fn can_save(&self, cx: &App) -> bool {
		let has_name = self.named(cx).is_none_or(|name| !name.is_empty());
		has_name && !self.typed(cx).is_empty() && self.wrong_name(cx).is_none() && !self.is_saving
	}

	/// jj has the last word, so that what it refuses stays here with its reason
	fn save(&mut self, cx: &mut Context<Self>) {
		if !self.can_save(cx) {
			return;
		}
		let (before, name, text) = (self.before.clone(), self.named(cx), self.typed(cx));
		let saved = name.clone();
		self
			.write(saved, cx, async move |repository| repository.save_revset(before.as_ref(), name.as_deref(), &text).await);
	}

	/// takes back what i made of the default log
	fn reset(&mut self, cx: &mut Context<Self>) {
		if let Some(before) = self.before.clone().filter(|before| before.is_mine && !self.is_saving) {
			self.write(None, cx, async move |repository| repository.remove_revset(&before).await);
		}
	}

	/// writes into the settings of jj, which goes on where the view is left meanwhile, because half of it could be
	/// done by then
	fn write(
		&mut self,
		name: Option<String>,
		cx: &mut Context<Self>,
		write: impl AsyncFnOnce(jj::Repository) -> Result<Revsets, Failure> + 'static,
	) {
		let Some(repository) = self.session.read(cx).repository.jj().cloned() else {
			return;
		};
		self.is_saving = true;
		cx.notify();
		let session = self.session.clone();
		let look = repository.clone();
		cx.spawn(async move |this, cx| match write(repository).await {
			Ok(revsets) => {
				session.update(cx, |session, cx| session.take_revsets(revsets, cx));
				this
					.update(cx, |this, cx| {
						this.saved = Some(name);
						cx.emit(Closed);
					})
					.ok();
			}
			Err(failure) => {
				let refused = failure.clone();
				// what is there by now is what the next try replaces, and where it is gone that one makes it anew
				let known = match failure {
					Failure::RevsetChangedSince => look.revsets().await.ok(),
					_ => None,
				};
				let shown = this.update(cx, |this, cx| {
					if let (Some(known), Some(before)) = (&known, &this.before) {
						this.before = known.find(before.name.as_deref()).cloned();
					}
					(this.is_saving, this.is_looking, this._checking) = (false, false, None);
					this.said = Some(Err(refused));
					this.found = Loaded::Loading;
					cx.notify();
				});
				if shown.is_err() {
					session.update(cx, |session, cx| session.report_failure(failure, cx));
				}
			}
		})
		.detach();
	}

	/// goes on writing where i left it
	pub fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let is_here = [&self.name, &self.text].into_iter().any(|input| input.focus_handle(cx).is_focused(window));
		if !is_here {
			self.text.update(cx, |input, cx| input.focus(window, cx));
		}
	}

	fn close(&mut self, cx: &mut Context<Self>) {
		cx.emit(Closed);
	}

	/// writes something where the cursor is, which then stands in front of the last part
	fn insert(&mut self, before: &str, behind: &str, window: &mut Window, cx: &mut Context<Self>) {
		self.text.update(cx, |input, cx| {
			input.replace(format!("{before}{behind}"), window, cx);
			let cursor = input.cursor() - behind.len();
			input.set_selected_range(cursor..cursor, cx);
			input.focus(window, cx);
		});
	}

	fn field(label: &'static str, content: impl IntoElement) -> Div {
		let label = div().flex_none().w(px(Self::LABEL)).text_right().child(label);
		h_flex().gap_2().child(label).child(div().flex_1().min_w_0().child(content))
	}

	/// what belongs to a field and stands below it
	fn below(words: impl Into<SharedString>, cx: &App) -> Div {
		div().pl(px(Self::LABEL + 8.)).text_sm().text_color(cx.theme().muted_foreground).child(words.into())
	}

	fn heading(&self, cx: &App) -> Div {
		let revsets = self.session.read(cx).revsets.as_ref();
		let is_log = |before: &Revset| revsets.is_some_and(|revsets| revsets.is_default(before));
		let (icon, title, about) = match &self.before {
			None => (IconName::Plus, "New Revset", "It shows up under History"),
			Some(before @ Revset { name: None, .. }) if is_log(before) => {
				(IconName::Pencil, "Edit Default Log", "The one jj log uses, built into jj")
			}
			Some(Revset { name: None, .. }) => (IconName::Pencil, "Edit Default Log", "Built into jj"),
			Some(_) => (IconName::Pencil, "Edit Revset", "Also changes in Terminal"),
		};
		h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(cx.theme().border)
			.child(Icon::new(icon).small())
			.child(
				div()
					.debug_selector(|| format!("heading {title}"))
					.flex_1()
					.truncate()
					.font_weight(FontWeight::MEDIUM)
					.child(title),
			)
			.child(div().flex_none().text_xs().text_color(cx.theme().muted_foreground).child(about))
	}

	/// what jj says about the text, in its own words and with its marks below the place that it means
	fn said(&self, cx: &App) -> Option<impl IntoElement + use<>> {
		let (words, is_refused) = match self.said.as_ref()? {
			Ok(words) if words.is_empty() => return None,
			Ok(words) => (words.clone(), false),
			Err(failure) => (failure.to_string(), true),
		};
		let theme = cx.theme();
		let is_from_jj = self.said.as_ref().is_some_and(|said| said.as_ref().err().is_none_or(Failure::is_from_tool));
		let title = is_from_jj.then(|| match &self.version {
			Some(version) => format!("Your installed jj, version {version}, says:"),
			None => String::from("Your installed jj says:"),
		});
		let color = if is_refused { theme.danger } else { theme.warning };
		Some(
			v_flex()
				.debug_selector(move || String::from(if is_refused { "jj refuses" } else { "jj warns" }))
				.gap_1()
				.p_3()
				.rounded_md()
				.border_1()
				.border_color(color.opacity(0.4))
				.bg(theme.muted)
				.children(title.map(|title| div().text_sm().text_color(theme.muted_foreground).child(title)))
				.child(div().id("said").max_h(px(180.)).overflow_scroll().child(
					div().font_family(theme.mono_font_family.clone()).text_sm().child(Text::new("words".into(), words.into())),
				)),
		)
	}

	fn form(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let presets = self.presets.as_ref().map(|presets| {
			let chosen = presets.read(cx).selected_value().cloned();
			let about = chosen.and_then(|chosen| Self::PRESETS.iter().find(|(name, ..)| *name == &*chosen));
			let select = Select::new(presets).accessibility_label("Preset").placeholder("None").off(self.is_saving);
			let select = div().debug_selector(|| String::from("preset")).child(select);
			v_flex()
				.gap_1()
				.child(Self::field("Preset:", select))
				.children(about.map(|(_, _, about)| Self::below(*about, cx)))
		});
		let name = match self.is_default_log() {
			true => Self::field("Name:", Revset::DEFAULT_LOG),
			false => {
				let input = Input::new(&self.name).aria_label("Name").off(self.is_saving);
				let wrong = self
					.wrong_name(cx)
					.map(|wrong| Self::below(wrong, cx).debug_selector(|| String::from("wrong name")).text_color(theme.danger));
				let warning = self.warning(cx).filter(|_| wrong.is_none());
				let warning = warning.map(|warning| Self::below(warning, cx).debug_selector(|| String::from("name warning")));
				v_flex().gap_1().child(Self::field("Name:", input)).children(wrong).children(warning)
			}
		};
		let text = Input::new(&self.text).list(&self.suggestions).aria_label("Revset").off(self.is_saving);
		let text = div()
			.font_family(theme.mono_font_family.clone())
			// before the field hears of it, and where nothing is offered the key goes on to the next field
			.capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
				if this.suggestions.update(cx, |list, cx| list.delegate_mut().take(window, cx)) {
					cx.stop_propagation();
				}
			}))
			.child(text);
		let is_new = self.before.is_none();
		let save = Button::new("save").debug_selector(|| String::from("save revset")).primary();
		let save = save.label(if is_new { "Add Revset" } else { "Save" }).off(!self.can_save(cx)).loading(self.is_saving);
		let save = save.on_click(cx.listener(|this, _, _, cx| this.save(cx)));
		let cancel = Button::new("cancel").debug_selector(|| String::from("cancel revset")).label("Cancel");
		let cancel = cancel.on_click(cx.listener(|this, _, _, cx| this.close(cx)));
		let reset = self.before.as_ref().filter(|before| before.name.is_none()).map(|before| {
			let reset = Button::new("reset").debug_selector(|| String::from("reset log")).label("Reset to Default");
			let reset = reset.off(!before.is_mine || self.is_saving);
			reset.mr_auto().on_click(cx.listener(|this, _, _, cx| this.reset(cx)))
		});
		Preferences::form(Self::save, Self::close, cx)
			.track_focus(&self.focus)
			.flex_none()
			.p_3()
			.gap_3()
			.border_b_1()
			.border_color(theme.border)
			.children(presets)
			.child(name)
			.child(Self::field("Revset:", text))
			.child(h_flex().justify_end().gap_2().children(reset).child(cancel).child(save))
			// it comes and goes while i type, and below the buttons it moves none of them
			.children(self.said(cx))
	}

	/// how many changes there are, in words
	pub fn counted(&self) -> String {
		match &self.found {
			_ if self.is_looking => String::from("Looking\u{2026}"),
			Loaded::Loading => String::from("No changes to show yet"),
			Loaded::Failed(failure) => failure.to_string(),
			Loaded::Ready((_, 0)) => String::from("Finds no changes right now"),
			Loaded::Ready((_, 1)) => String::from("Shows 1 change right now"),
			Loaded::Ready((changes, count)) if *count > changes.len() => {
				format!("Shows {count} changes right now, and these are the first {}", changes.len())
			}
			Loaded::Ready((_, count)) => format!("Shows {count} changes right now"),
		}
	}

	fn changes(&self) -> &[Commit] {
		self.found.ready().map(|(changes, _)| &changes[..]).unwrap_or_default()
	}

	fn row(place: usize, change: &Commit, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let id = change.revision.as_ref().map(|revision| {
			let id = revision.change.short();
			let looks = id.looks(theme.blue);
			StyledText::new(id.to_string()).with_highlights(looks)
		});
		let quiet = || div().flex_none().text_xs().text_color(theme.muted_foreground);
		h_flex()
			.id(place)
			.debug_selector(|| format!("found {place}"))
			.role(Role::ListItem)
			.aria_label(SharedString::from(change.words()))
			.h(px(Self::ROW))
			.w_full()
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(quiet().font_family(theme.mono_font_family.clone()).children(id))
			.child(div().flex_1().truncate().child(change.words()))
			.child(quiet().max_w(px(140.)).truncate().child(change.author.to_string_lossy().into_owned()))
	}

	fn list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let count = Gooey::with_room(self.changes().len(), Self::ROW);
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			let changes = this.changes().iter().enumerate().skip(range.start).take(range.len());
			changes.map(|(place, change)| Self::row(place, change, cx)).collect::<Vec<_>>()
		});
		div()
			.relative()
			.flex_1()
			.min_h_0()
			.child(uniform_list("found", count, rows).track_scroll(&self.scroll).size_full())
			.vertical_scrollbar(&self.scroll)
	}

	/// one thing that can be written, which a click puts where the cursor is
	fn entry(
		(name, before, behind): (&'static str, &'static str, &'static str),
		about: String,
		cx: &Context<Self>,
	) -> impl IntoElement + use<> {
		let theme = cx.theme();
		v_flex()
			.id(name)
			.debug_selector(|| format!("write {name}"))
			.px_2()
			.py_1()
			.rounded_md()
			.hover(|row| row.bg(Gooey::hovered(cx)))
			.on_click(cx.listener(move |this, _, window, cx| this.insert(before, behind, window, cx)))
			.child(div().font_family(theme.mono_font_family.clone()).text_sm().child(
				match behind.is_empty() || name.contains('(') {
					true => SharedString::from(name),
					false => format!("{name}()").into(),
				},
			))
			.child(div().text_xs().text_color(theme.muted_foreground).child(about))
	}

	/// what can be written, the most common first and then everything that this jj knows
	fn writable(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let quiet = theme.muted_foreground;
		let query = Query::new(&self.search.read(cx).value());
		let title = |title: &'static str, count: Option<usize>| {
			h_flex()
				.pt_3()
				.px_2()
				.justify_between()
				.text_xs()
				.font_weight(FontWeight::SEMIBOLD)
				.text_color(quiet)
				.child(title)
				.children(count.map(|count| count.to_string()))
		};
		let functions =
			self.table.into_iter().flat_map(|table| &table.functions).filter(|function| {
				query.is_empty() || query.is_in(&format!("{} {}", function.signature, function.description))
			});
		let functions = functions.map(|function| {
			let start = function.signature.find('(').map_or(function.signature, |end| &function.signature[..=end]);
			let (before, behind) = match function.arguments.is_empty() {
				true => (function.signature, ""),
				false => (start, ")"),
			};
			Self::entry((function.signature, before, behind), function.description.replace('`', ""), cx)
		});
		let functions = functions.collect::<Vec<_>>();
		let common = query.is_empty().then(|| {
			let common = Self::COMMON.into_iter().enumerate();
			let common = common.map(|(place, (before, behind, about))| {
				let name = match behind {
					"" => before,
					_ => before.trim_end_matches('('),
				};
				// the names of both sections are alike
				div().id(("common", place)).child(Self::entry((name, before, behind), String::from(about), cx))
			});
			v_flex().child(title("Common", None)).children(common)
		});
		v_flex()
			.size_full()
			.child(
				h_flex()
					.flex_none()
					.h(px(32.))
					.px_3()
					.border_b_1()
					.border_color(theme.border)
					.font_weight(FontWeight::MEDIUM)
					.child("What You Can Write"),
			)
			.child(
				v_flex()
					.flex_none()
					.p_3()
					.pb_0()
					.gap_2()
					.child(Input::new(&self.search).small().aria_label("Search").cleanable(true))
					.child(
						div()
							.text_sm()
							.text_color(quiet)
							.child("Click one to insert it. Combine them with & (and), | (or) and ~ (not)."),
					),
			)
			.child(
				v_flex()
					.id("writable")
					.flex_1()
					.min_h_0()
					.overflow_y_scroll()
					.px_1()
					.pb_3()
					.children(common)
					.child(title("All", Some(functions.len())))
					.children(functions),
			)
	}
}

#[cfg(test)]
impl RevsetView {
	pub fn is_looking(&self) -> bool {
		self.is_looking
	}

	pub fn rename(&mut self, name: &'static str, window: &mut Window, cx: &mut Context<Self>) {
		self.name.update(cx, |input, cx| input.replace_all(name, window, cx));
	}

	pub fn rewrite(&mut self, text: &'static str, window: &mut Window, cx: &mut Context<Self>) {
		self.text.update(cx, |input, cx| input.replace_all(text, window, cx));
	}
}

impl Focusable for RevsetView {
	fn focus_handle(&self, _: &App) -> FocusHandle {
		self.focus.clone()
	}
}

impl Render for RevsetView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let counted = h_flex()
			.flex_none()
			.h(px(28.))
			.px_3()
			.bg(theme.muted)
			.border_b_1()
			.border_color(theme.border)
			.text_sm()
			.text_color(theme.muted_foreground)
			.child(div().truncate().child(self.counted()));
		let left = v_flex().size_full().border_r_1().border_color(theme.border).child(self.heading(cx));
		let left = left.child(self.form(cx)).child(counted).child(self.list(cx));
		h_resizable("revset")
			.with_state(&self.split)
			.child(resizable_panel().child(left))
			.child(resizable_panel().size(px(300.)).size_range(px(220.)..px(600.)).child(self.writable(cx)))
	}
}
