use {
	super::{
		Gooey, SelectNext, SelectPrevious,
		changeset::Changeset,
		commit_menu::CommitMenu,
		describe_area::DescribeArea,
		draft::{Draft, Typing},
		off::Off,
		open_menu::OpenMenu,
		preferences::Preferences,
		question::Choice,
		session::{Finished, Loaded, Refreshed, Session},
	},
	crate::{
		jj::{self, How, Offer, Outgoing, Push, Target},
		vcs::{Commit, Failure},
	},
	gpui::{
		App, AppContext, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight, IntoElement, ParentElement, Render,
		Role, ScrollStrategy, SharedString, Styled, StyledText, Subscription, Task, Text, UniformListScrollHandle, Window,
		div, prelude::*, px, rgb, uniform_list, white,
	},
	gpui_component::{
		ActiveTheme, Icon, IndexPath, ResizableState, Sizable,
		button::{Button, ButtonVariants},
		h_flex, h_resizable,
		input::{Input, InputEvent, InputState},
		radio::{Radio, RadioGroup},
		resizable_panel,
		scroll::ScrollableElement,
		searchable_list::SearchableVec,
		select::{Select, SelectEvent, SelectState},
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{
		ffi::{OsStr, OsString},
		ops::Range,
	},
};

type Names = SelectState<SearchableVec<Choice>>;

/// what was picked in a menu to be pushed
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushWanted {
	pub change: Target,
	/// the bookmark that stands there and the remote that it most likely goes to, where it was a bookmark
	pub picked: Option<(OsString, OsString)>,
}

/// one of the ways to push the bookmark that is chosen
struct Way {
	how: How,
	brings: Outgoing,
	/// whether the remote has the bookmark somewhere else, or not at all
	is_news: bool,
}

/// the push is over or was called off, for the window that shows something else in its place
pub struct Closed;

impl EventEmitter<Closed> for PushView {}

impl Typing for PushView {
	fn draft(&mut self) -> &mut Option<Draft> {
		&mut self.draft
	}

	/// the name of a new bookmark, unless it is the one that jj thought of
	fn unwritten(&self, cx: &App) -> (String, String) {
		let name = String::from(self.name.read(cx).value());
		let is_mine = self.offer.ready().is_some_and(|offer| offer.name != name);
		(if is_mine { name } else { String::new() }, String::new())
	}

	fn sending(&self) -> Option<(u64, Entity<Session>)> {
		Some((self.sending?, self.session.clone()))
	}
}

/// what goes to a remote and under which bookmark, in place of the other views until it is pushed or called off
pub struct PushView {
	session: Entity<Session>,
	/// what it was opened for
	wanted: Option<PushWanted>,
	/// the change that is to get there, and nothing for the latest one of mine
	change: Option<Target>,
	/// the state of the repository that the offer is from
	operation: Option<String>,
	/// the last answer stays until the next one is there, so that nothing flickers
	offer: Loaded<Offer>,
	/// what there is to choose from, where the last entry stands for a new bookmark
	bookmarks: Vec<Option<OsString>>,
	bookmark: Option<OsString>,
	remotes: Vec<OsString>,
	remote: OsString,
	/// both lists, once it is known what is in them
	lists: Option<[Entity<Names>; 2]>,
	/// how a new bookmark is called
	name: Entity<InputState>,
	ways: Loaded<Vec<Way>>,
	/// whether they are of another choice than the one in the lists
	is_looking: bool,
	/// which of them it is
	way: usize,
	/// whether that one leaves the bookmark where it is, which stays so when jj is asked again
	leaves: Option<bool>,
	/// the commit whose files are in sight
	picked: Option<String>,
	changeset: Entity<Changeset>,
	/// the name that i gave to a new bookmark, under the change that it is for
	draft: Option<Draft>,
	sending: Option<u64>,
	focus: FocusHandle,
	list_focus: FocusHandle,
	scroll: UniformListScrollHandle,
	split: Entity<ResizableState>,
	_reading: Option<Task<()>>,
	_looking: Option<Task<()>>,
	_restoring: Option<Task<()>>,
	_hearing: [Subscription; 3],
	_outliving: [Subscription; 3],
	_choosing: Vec<Subscription>,
}

impl PushView {
	/// the height of a change, which every row of the list needs to have
	const ROW: f32 = 32.;
	/// how wide the names of the fields are
	const LABEL: f32 = 84.;
	/// how many names a list has before it gets a field to search them
	const IN_SIGHT: usize = 8;

	pub fn new(
		session: Entity<Session>,
		wanted: Option<PushWanted>,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let (change, picked) = wanted.clone().map(|wanted| (wanted.change, wanted.picked)).unzip();
		let (bookmark, remote) = picked.flatten().unzip();
		let name = cx.new(|cx| InputState::new(window, cx));
		let hearing = [
			cx.subscribe_in(&session, window, |this, _, _: &Refreshed, window, cx| this.read(window, cx)),
			cx.subscribe(&session, |this, _, finished: &Finished, cx| this.finished(finished, cx)),
			// what the name is changes nothing about the changes that go with it
			cx.subscribe(&name, |this, _, event: &InputEvent, cx| {
				if matches!(event, InputEvent::Change) {
					this.keep_soon(cx);
				}
				cx.notify();
			}),
		];
		let focus = cx.focus_handle();
		focus.focus(window, cx);
		let changeset = cx.new(|_| Changeset::new(session.clone()));
		let mut view = Self {
			session,
			wanted,
			change,
			operation: None,
			offer: Loaded::Loading,
			bookmarks: Vec::new(),
			bookmark,
			remotes: Vec::new(),
			remote: remote.unwrap_or_default(),
			lists: None,
			name,
			ways: Loaded::Loading,
			is_looking: true,
			way: 0,
			leaves: None,
			picked: None,
			changeset,
			draft: None,
			sending: None,
			focus,
			list_focus: cx.focus_handle(),
			scroll: UniformListScrollHandle::new(),
			split: cx.new(|_| ResizableState::default()),
			_reading: None,
			_looking: None,
			_restoring: None,
			_hearing: hearing,
			_outliving: Self::outlive(cx),
			_choosing: Vec::new(),
		};
		view.read(window, cx);
		view
	}

	pub fn is_for(&self, wanted: Option<&PushWanted>) -> bool {
		self.wanted.as_ref() == wanted
	}

	/// the bookmark and the remote that stand in the lists, once they are filled
	#[cfg(test)]
	pub fn listed(&self) -> Option<[OsString; 2]> {
		self.lists.as_ref()?;
		Some([self.bookmark.clone()?, self.remote.clone()])
	}

	/// asks jj what there is to push, where that can be something else than before
	fn read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		if session.references.ready().is_none() || (self.operation.is_some() && self.operation == session.operation) {
			return;
		}
		let Some(repository) = session.repository.jj().cloned() else {
			return;
		};
		self.operation.clone_from(&session.operation);
		let change = self.change.clone();
		self.is_looking = true;
		self._reading = Some(cx.spawn_in(window, async move |this, cx| {
			let offer = repository.offer(change.as_ref()).await;
			// the view may be closed by now
			this.update_in(cx, |this, window, cx| this.take_in(offer, window, cx)).ok();
		}));
	}

	/// fills the lists, where what i chose before stays chosen as long as it is still there
	fn take_in(&mut self, offer: Result<Offer, Failure>, window: &mut Window, cx: &mut Context<Self>) {
		cx.notify();
		let before = self.offer.ready().map(|offer| offer.name.clone());
		self.offer = Loaded::from(offer);
		let (Some(offer), Some(references)) = (self.offer.ready(), self.session.read(cx).references.ready()) else {
			self.is_looking = false;
			return;
		};
		let closest = offer.closest.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>();
		let others = references.branches.iter().filter(|branch| branch.also_at.is_none());
		let others = others.map(|branch| &branch.name).filter(|name| !closest.contains(name)).cloned();
		let bookmarks = closest.iter().cloned().chain(others).map(Some).chain([None]).collect::<Vec<_>>();
		let remotes = references.remotes.clone();
		// a name of my own stays, and the one that jj thought of goes with the change that it was for
		if before.is_none_or(|before| *self.name.read(cx).value() == *before) {
			let name = offer.name.clone();
			self.name.update(cx, |input, cx| input.set_value(name, window, cx));
		}
		if (self.lists.is_none() && self.bookmark.is_none()) || !bookmarks.contains(&self.bookmark) {
			self.bookmark = closest.first().cloned();
			(self.way, self.leaves) = (0, None);
		}
		if !remotes.contains(&self.remote) {
			let origin = remotes.iter().find(|name| *name == "origin");
			self.remote = origin.or(remotes.first()).cloned().unwrap_or_default();
		}
		if self.lists.is_none() || self.bookmarks != bookmarks || self.remotes != remotes {
			(self.bookmarks, self.remotes) = (bookmarks, remotes);
			self.fill_lists(window, cx);
		}
		self.begin_draft(window, cx);
		self.look(cx);
	}

	/// asks the disk for the name that i typed the last time, which is for a new bookmark again
	fn begin_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let change = self.offer.ready().map(|offer| CommitMenu::of_change(&offer.change).0);
		let repository = self.session.read(cx).repository.jj();
		let (None, Some(change), Some(repository)) = (&self.draft, change, repository) else {
			return;
		};
		let file = repository.draft(&format!("push-{}", DescribeArea::name(&change)));
		let (draft, restored) = Draft::new(file, cx);
		self.draft = Some(draft);
		self._restoring = Some(cx.spawn_in(window, async move |this, cx| {
			let Ok((name, _)) = restored.recv().await else {
				return;
			};
			// the view may be closed by now
			this
				.update_in(cx, |this, window, cx| {
					let Some(draft) = &mut this.draft else {
						return;
					};
					draft.is_restored = true;
					if name.is_empty() || this.unwritten(cx) != Default::default() {
						return;
					}
					this.name.update(cx, |input, cx| input.set_value(name, window, cx));
					// a bookmark that i picked in a menu stays the one that is meant
					if this.wanted.as_ref().is_none_or(|wanted| wanted.picked.is_none()) {
						(this.bookmark, this.way, this.leaves) = (None, 0, None);
						this.fill_lists(window, cx);
						this.look(cx);
					}
				})
				.ok();
		}));
	}

	fn fill_lists(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let bookmarks = self.bookmarks.iter().map(|name| match name {
			Some(name) => Choice::new(name.to_string_lossy()),
			None => Choice::new("New Bookmark\u{2026}"),
		});
		let remotes = self.remotes.iter().map(|name| Choice::new(name.to_string_lossy()));
		let places = [
			self.bookmarks.iter().position(|name| *name == self.bookmark),
			self.remotes.iter().position(|name| *name == self.remote),
		];
		let mut items = [bookmarks.collect::<Vec<_>>(), remotes.collect::<Vec<_>>()].into_iter().zip(places);
		let mut list = || {
			let (items, place) = items.next().unwrap_or_default();
			let is_long = items.len() > Self::IN_SIGHT;
			cx.new(|cx| {
				SelectState::new(SearchableVec::new(items), place.map(IndexPath::new), window, cx).searchable(is_long)
			})
		};
		let lists = [list(), list()];
		let [bookmark, remote] = &lists;
		self._choosing = vec![
			cx.subscribe(bookmark, |this, _, chosen: &SelectEvent<_>, cx| {
				let SelectEvent::Confirm(Some(chosen)) = chosen else {
					return;
				};
				// no bookmark that gets to a remote has a space in its name, so nothing looks like the entry for a new one
				this.bookmark = this.bookmarks.iter().flatten().find(|name| name.to_string_lossy() == **chosen).cloned();
				(this.way, this.leaves) = (0, None);
				this.look(cx);
			}),
			cx.subscribe(remote, |this, _, chosen: &SelectEvent<_>, cx| {
				let SelectEvent::Confirm(Some(chosen)) = chosen else {
					return;
				};
				if let Some(remote) = this.remotes.iter().find(|name| name.to_string_lossy() == **chosen) {
					this.remote.clone_from(remote);
					this.look(cx);
				}
			}),
		];
		self.lists = Some(lists);
	}

	/// what can be done with the bookmark that is chosen, the one that brings the change there first
	fn hows(&self) -> Option<Vec<How>> {
		let offer = self.offer.ready()?;
		let target = offer.change.revision.as_ref()?.change.target(&offer.change.hash);
		Some(match &self.bookmark {
			None => vec![How::New(target)],
			Some(name) => match offer.closest.iter().find(|(close, _)| close == name) {
				Some((_, 1..)) => vec![How::MoveTo(target), How::AsItIs],
				_ => vec![How::AsItIs],
			},
		})
	}

	fn push_by(&self, how: How, cx: &App) -> Push {
		let typed = || OsString::from(self.name.read(cx).value().trim());
		Push { remote: self.remote.clone(), bookmark: self.bookmark.clone().unwrap_or_else(typed), how }
	}

	/// where the remote had the bookmark when it was last heard from, and whether it is locked there
	fn is_there(&self, bookmark: &OsStr, cx: &App) -> Option<(String, bool)> {
		let name = [&self.remote, OsStr::new("/"), bookmark].into_iter().collect::<OsString>();
		let references = self.session.read(cx).references.ready()?;
		let there = references.remote_branches.iter().find(|there| there.name == name)?;
		Some((there.commit.clone(), there.immutable.is_some()))
	}

	/// asks jj what each of the ways would bring
	fn look(&mut self, cx: &mut Context<Self>) {
		cx.notify();
		let session = self.session.read(cx);
		let (Some(hows), Some(offer), Some(repository), Some(references)) =
			(self.hows(), self.offer.ready(), session.repository.jj().cloned(), session.references.ready())
		else {
			self.is_looking = false;
			return;
		};
		let ways = hows.into_iter().map(|how| {
			let push = self.push_by(how, cx);
			let here = match push.how {
				How::AsItIs => {
					let mine = references.branches.iter().find(|branch| branch.name == push.bookmark);
					mine.map_or("", |branch| &branch.commit)
				}
				How::MoveTo(_) | How::New(_) => &offer.change.hash,
			};
			let is_news = self.is_there(&push.bookmark, cx).is_none_or(|(there, _)| there != here);
			(push, is_news)
		});
		let ways = ways.collect::<Vec<_>>();
		self.is_looking = true;
		self._looking = Some(cx.spawn(async move |this, cx| {
			let mut known = Vec::new();
			for (push, is_news) in ways {
				known.push(repository.outgoing(&push).await.map(|brings| Way { how: push.how, brings, is_news }));
			}
			// the view may be closed by now
			this
				.update(cx, |this, cx| {
					this.ways = Loaded::from(known.into_iter().collect::<Result<Vec<_>, _>>());
					this.is_looking = false;
					let mut ways = this.ways.ready().into_iter().flatten();
					let place = ways.position(|way| Some(way.how == How::AsItIs) == this.leaves);
					this.choose(place.unwrap_or(0), cx);
				})
				.ok();
		}));
	}

	fn choose(&mut self, place: usize, cx: &mut Context<Self>) {
		self.way = place;
		self.leaves = self.way().map(|way| way.how == How::AsItIs);
		self.pick_one(cx);
	}

	fn way(&self) -> Option<&Way> {
		self.ways.ready()?.get(self.way)
	}

	fn changes(&self) -> &[Commit] {
		self.way().map(|way| &way.brings.changes[..]).unwrap_or_default()
	}

	/// shows the files of the change that was clicked, or of the first one where that one doesn't go along
	fn pick_one(&mut self, cx: &mut Context<Self>) {
		let is_listed = |change: &&Commit| Some(&change.hash) == self.picked.as_ref();
		let changes = self.changes();
		let picked = changes.iter().find(is_listed).or(changes.first()).cloned();
		self.picked = picked.as_ref().map(|change| change.hash.clone());
		let revision = picked.and_then(|change| change.revision);
		let commit = self.picked.clone();
		self.changeset.update(cx, |changeset, cx| changeset.show_revision(commit, revision, Vec::new(), cx));
		cx.notify();
	}

	fn pick(&mut self, place: usize, cx: &mut Context<Self>) {
		if let Some(change) = self.changes().get(place) {
			self.picked = Some(change.hash.clone());
			self.scroll.scroll_to_item(place, ScrollStrategy::Nearest);
			self.pick_one(cx);
		}
	}

	fn pick_neighbor(&mut self, is_next: bool, cx: &mut Context<Self>) {
		let place = self.changes().iter().position(|change| Some(&change.hash) == self.picked.as_ref());
		let place = place.map_or(Some(0), |place| if is_next { place.checked_add(1) } else { place.checked_sub(1) });
		if let Some(place) = place {
			self.pick(place, cx);
		}
	}

	/// the bookmark whose commits others have and would lose on the remote
	fn replaced(&self, cx: &App) -> Option<OsString> {
		let way = self.way().filter(|way| way.brings.replaces > 0)?;
		let push = self.push_by(way.how.clone(), cx);
		self.is_there(&push.bookmark, cx).filter(|(_, is_locked)| *is_locked).map(|_| push.bookmark)
	}

	fn can_push(&self, cx: &App) -> bool {
		let has_name = self.bookmark.is_some() || !self.name.read(cx).value().trim().is_empty();
		has_name && !self.is_looking && self.sending.is_none() && self.way().is_some_and(|way| way.is_news)
	}

	fn push(&mut self, cx: &mut Context<Self>) {
		if let Some(way) = self.way().filter(|_| self.can_push(cx)) {
			let push = self.push_by(way.how.clone(), cx);
			self.sending = Some(self.session.update(cx, |session, cx| session.act(jj::Action::Push(push), cx)));
			cx.notify();
		}
	}

	#[cfg(test)]
	pub fn is_sending(&self) -> bool {
		self.sending.is_some()
	}

	/// return pushes, but a red button wants to be pressed itself
	fn press(&mut self, cx: &mut Context<Self>) {
		if self.replaced(cx).is_none() {
			self.push(cx);
		}
	}

	/// calls a push off that is on its way, and otherwise goes back to what was there before
	fn close(&mut self, cx: &mut Context<Self>) {
		match self.sending {
			Some(ticket) => self.session.update(cx, |session, cx| session.cancel_activity(ticket, cx)),
			None => cx.emit(Closed),
		}
	}

	/// a push that the remote refused stays here, where the card beside it says why
	fn finished(&mut self, finished: &Finished, cx: &mut Context<Self>) {
		if self.sending == Some(finished.ticket) {
			self.sending = None;
			if finished.result.is_ok() {
				cx.emit(Closed);
			}
			cx.notify();
		}
	}

	/// what one way does, in a sentence
	fn words(&self, way: &Way) -> String {
		let counted = |count: usize, one: &str, many: &str| match count {
			1 => format!("1 {one}"),
			jj::Repository::LISTED.. => format!("{} or more {many}", jj::Repository::LISTED),
			_ => format!("{count} {many}"),
		};
		let remote = self.remote.to_string_lossy();
		match (way.is_news, way.brings.changes.len(), way.brings.replaces) {
			(false, ..) => String::from("There's nothing new to push."),
			(true, 0, 0) => format!("{remote} has all of the changes. Only the bookmark goes there."),
			(true, 0, gone) => format!("Takes {} off the bookmark on {remote}.", counted(gone, "commit", "commits")),
			(true, count, 0) => format!("Pushes {}.", counted(count, "change", "changes")),
			(true, count, gone) => {
				let (count, gone) = (counted(count, "change", "changes"), counted(gone, "commit", "commits"));
				format!("Pushes {count} in place of {gone} on {remote}.")
			}
		}
	}

	/// whether the description of the current change goes there without what i typed for it since
	fn leaves_text_behind(&self, cx: &App) -> bool {
		let session = self.session.read(cx);
		let Some(area) = session.describing.as_ref().and_then(|area| area.upgrade()) else {
			return false;
		};
		let area = area.read(cx);
		let goes = |change: &Commit| change.revision.as_ref().is_some_and(|one| one.change.letters == area.change());
		area.is_edited(cx) && self.changes().iter().any(goes)
	}

	fn field(label: &'static str, content: impl IntoElement) -> Div {
		let label = div().flex_none().w(px(Self::LABEL)).text_right().child(label);
		h_flex().gap_2().child(label).child(div().flex_1().min_w_0().child(content))
	}

	/// what belongs to the fields without a name of its own, and so stands below them
	fn below() -> Div {
		v_flex().pl(px(Self::LABEL + 8.))
	}

	fn heading(&self, cx: &App) -> Div {
		let title = match self.bookmark {
			None if self.lists.is_some() => "Push New Bookmark",
			_ => "Push Bookmark",
		};
		h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(cx.theme().border)
			.child(Icon::new(IconName::ArrowUpFromLine).small())
			.child(div().debug_selector(|| format!("heading {title}")).font_weight(FontWeight::MEDIUM).child(title))
	}

	/// the ways to choose from, or what the only one does
	fn choices(&self, cx: &Context<Self>) -> Option<Div> {
		let ways = self.ways.ready()?;
		let quiet = |words: String| div().text_sm().text_color(cx.theme().muted_foreground).child(words);
		let Some(bookmark) = self.bookmark.as_ref().map(|name| name.to_string_lossy()).filter(|_| ways.len() > 1) else {
			let way = self.way()?;
			return Some(Self::below().child(quiet(self.words(way))));
		};
		let radios = ways.iter().map(|way| {
			let (name, label) = match way.how {
				How::AsItIs => ("leave", format!("Leave {bookmark} where it is")),
				How::MoveTo(_) | How::New(_) => match self.change {
					None => ("move", format!("Move {bookmark} up to your latest change")),
					Some(_) => ("move", format!("Move {bookmark} up to this change")),
				},
			};
			let radio = Radio::new(name).debug_selector(|| String::from(name)).label(label);
			radio.off(self.sending.is_some()).child(quiet(self.words(way)))
		});
		let choose = cx.listener(|this, place: &usize, _, cx| this.choose(*place, cx));
		let radios = RadioGroup::vertical("ways").children(radios).selected_index(Some(self.way)).on_click(choose);
		Some(Self::below().child(radios))
	}

	/// what is lost on the remote, for a bookmark that others have
	fn warning(&self, cx: &App) -> Option<Div> {
		let bookmark = self.replaced(cx)?;
		let (bookmark, remote, theme) = (bookmark.to_string_lossy(), self.remote.to_string_lossy(), cx.theme());
		let words = format!(
			"The version of {bookmark} that's there now isn't part of yours anymore. Everyone who has it ends up with two \
			 versions."
		);
		let title = div().font_weight(FontWeight::MEDIUM).child(format!("This replaces {bookmark} on {remote}"));
		Some(
			h_flex()
				.debug_selector(|| String::from("replaces"))
				.items_start()
				.gap_2()
				.p_3()
				.rounded_md()
				.bg(theme.danger.opacity(0.12))
				.child(Icon::new(IconName::TriangleAlert).small().flex_none().mt_0p5().text_color(theme.danger))
				.child(
					v_flex()
						.flex_1()
						.min_w_0()
						.child(title)
						.child(div().text_sm().text_color(theme.muted_foreground).child(words)),
				),
		)
	}

	fn form(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let quiet = |words: &'static str| Self::below().text_sm().text_color(theme.muted_foreground).child(words);
		let is_sending = self.sending.is_some();
		let list = |label: &'static str, list: &Entity<Names>| {
			Self::field(label, Select::new(list).accessibility_label(label).off(is_sending))
		};
		let lists = self.lists.as_ref();
		let (bookmark, remote) = (lists.map(|[bookmark, _]| bookmark), lists.map(|[_, remote]| remote));
		let name = lists.filter(|_| self.bookmark.is_none()).map(|_| {
			let has_none = self.bookmarks.len() == 1 || self.offer.ready().is_some_and(|offer| offer.closest.is_empty());
			let references = self.session.read(cx).references.ready();
			let in_conflict = references.is_some_and(|known| known.branches.iter().any(|one| one.also_at.is_some()));
			let words = match has_none {
				true if in_conflict => "A bookmark in conflict can't be pushed. Push a new one, or resolve it first.",
				true => "None of these changes has a bookmark, and a push needs one. Change the name, or keep this one.",
				false => "The bookmark is made with the push.",
			};
			let input = Input::new(&self.name).aria_label("Name").off(is_sending);
			v_flex().gap_1().child(Self::field("Name:", input)).child(quiet(words))
		});
		let failure = [self.offer.failure(), self.ways.failure()].into_iter().flatten().next();
		let failure = failure.map(|failure| {
			div().text_color(theme.danger).child(Text::new("failure".into(), SharedString::from(failure.to_string())))
		});
		let typed = self.leaves_text_behind(cx).then(|| {
			quiet("The description you typed isn't in jj yet, so it doesn't go along.")
				.debug_selector(|| String::from("text stays"))
		});
		Preferences::form(Self::press, Self::close, cx)
			.track_focus(&self.focus)
			.flex_none()
			.p_3()
			.gap_3()
			.border_b_1()
			.border_color(theme.border)
			.children(bookmark.map(|bookmark| list("Bookmark:", bookmark)))
			.children(name)
			.children(remote.map(|remote| list("Destination:", remote)))
			.children(self.choices(cx))
			.children(typed)
			.children(self.warning(cx))
			.children(failure)
	}

	/// they stand below everything else, where they stay while jj is asked and the form above grows
	fn buttons(&self, cx: &Context<Self>) -> Div {
		let is_sending = self.sending.is_some();
		let replaced = self.replaced(cx);
		let push = Button::new("push").debug_selector(|| String::from("push bookmark"));
		let push = match &replaced {
			Some(name) => {
				push.danger().label(format!("Replace {} on {}", name.to_string_lossy(), self.remote.to_string_lossy()))
			}
			None => push.primary().label("Push Bookmark"),
		};
		let push = push.off(!self.can_push(cx)).loading(is_sending).on_click(cx.listener(|this, _, _, cx| this.push(cx)));
		let cancel = Button::new("cancel").debug_selector(|| String::from("cancel push")).label("Cancel");
		let cancel = cancel.on_click(cx.listener(|this, _, _, cx| this.close(cx)));
		let buttons = h_flex().flex_none().p_3().gap_2().justify_end().border_t_1().border_color(cx.theme().border);
		buttons.child(cancel).child(push)
	}

	fn row(&self, place: usize, change: &Commit, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let is_picked = self.picked.as_ref() == Some(&change.hash);
		let id = change.revision.as_ref().map(|revision| {
			let id = revision.change.short();
			let looks = id.looks(if is_picked { white() } else { theme.blue });
			StyledText::new(id.to_string()).with_highlights(looks)
		});
		let id = div().flex_none().font_family(theme.mono_font_family.clone()).text_xs().children(id);
		h_flex()
			.id(place)
			.debug_selector(|| format!("outgoing {place}"))
			.role(Role::ListItem)
			.aria_label(SharedString::from(change.words()))
			.h(px(Self::ROW))
			.w_full()
			.px_3()
			.gap_2()
			.border_b_1()
			.when(is_picked, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_picked, |row| row.border_color(theme.border).hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.list_focus.focus(window, cx);
				this.pick(place, cx);
			}))
			.child(id.when(!is_picked, |id| id.text_color(theme.muted_foreground)))
			.child(div().flex_1().truncate().child(change.words()))
			// jj won't push it
			.children(change.revision.as_ref().filter(|revision| revision.is_conflicted).map(|_| {
				let icon = Icon::new(IconName::TriangleAlert).small();
				let icon = icon.text_color(if is_picked { white() } else { theme.warning });
				div()
					.id("conflict")
					.debug_selector(|| format!("outgoing conflict {place}"))
					.flex_none()
					.child(icon)
					.tooltip(OpenMenu::hint("In conflict"))
			}))
	}

	fn list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let count = Gooey::with_room(self.changes().len(), Self::ROW);
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			let changes = this.changes().iter().enumerate().skip(range.start).take(range.len());
			changes.map(|(place, change)| this.row(place, change, cx)).collect::<Vec<_>>()
		});
		div()
			.id("outgoing")
			// the arrows do here what they do in the history
			.key_context("History")
			.track_focus(&self.list_focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.pick_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.pick_neighbor(false, cx)))
			.relative()
			.flex_1()
			.min_h_0()
			.child(uniform_list("outgoing-changes", count, rows).track_scroll(&self.scroll).size_full())
			.vertical_scrollbar(&self.scroll)
	}
}

impl Render for PushView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let title = h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.border_b_1()
			.border_color(theme.border)
			.font_weight(FontWeight::MEDIUM)
			.child("What gets pushed");
		let left = v_flex().size_full().border_r_1().border_color(theme.border).child(self.heading(cx));
		let left = left.child(self.form(cx)).child(title).child(self.list(cx)).child(self.buttons(cx));
		h_resizable("push")
			.with_state(&self.split)
			.child(resizable_panel().size(px(460.)).size_range(Gooey::LIST).child(left))
			.child(resizable_panel().size_range(Gooey::DETAILS).child(self.changeset.clone()))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{PushView, PushWanted},
		crate::{
			jj::Target,
			sandbox::Sandbox,
			ui::{
				main_window::Shown,
				screen::{Screen, ScreenWanted, Topic},
			},
		},
		gpui::{Entity, Modifiers, TestAppContext},
		std::{ffi::OsStr, fs, path::Path},
	};

	impl Shown<'_> {
		fn push_view(&mut self) -> Option<Entity<PushView>> {
			self.main.read_with(self.cx, |main, _| match main.screen() {
				Some(Screen::Push(view)) => Some(view),
				_ => None,
			})
		}

		/// opens the view and waits until it knows what there is to push
		fn open_push(&mut self) -> Entity<PushView> {
			self.click("toolbar Push", Modifiers::none());
			self.looked()
		}

		#[track_caller]
		fn looked(&mut self) -> Entity<PushView> {
			self.settle();
			let view = self.push_view().expect("the view");
			self.until("known", |shown| {
				view.read_with(shown.cx, |view, _| (!view.is_looking && view.ways.ready().is_some()).then_some(()))
			});
			self.cx.run_until_parked();
			view
		}

		/// what the view says about each way, and the words of the changes that go along with the chosen one
		fn told(&mut self, view: &Entity<PushView>) -> (Vec<String>, Vec<String>) {
			view.read_with(self.cx, |view, _| {
				let ways = view.ways.ready().expect("known").iter().map(|way| view.words(way)).collect();
				(ways, view.changes().iter().map(|change| change.words()).collect())
			})
		}
	}

	impl Sandbox {
		fn jj_bookmark(&self, folder: &Path, name: &'static str, revset: &'static str) {
			self.jj(folder, &["bookmark", "set", "--allow-backwards", name, "--revision", revset]);
		}
	}

	#[test]
	fn offer_test_bookmark_that_lags_moves_up_or_stays() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		// of the bookmarks that the clone has at this commit only one is mine
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.open_push();
		let ways = ["Pushes 2 changes.", "There's nothing new to push."].map(String::from).to_vec();
		assert_eq!(shown.told(&view), (ways.clone(), vec![String::from("two"), String::from("one")]));
		shown.click("leave", Modifiers::none());
		assert_eq!(shown.told(&view), (ways, Vec::new()));
		view.read_with(shown.cx, |view, cx| assert!(!view.can_push(cx)));
		shown.click("move", Modifiers::none());
		// the files of the newest one show until i click another one
		let two = sandbox.jj_id(&folder, "@-");
		assert_eq!(view.read_with(shown.cx, |view, _| view.picked.clone()), Some(two.clone()));
		shown.click("outgoing 1", Modifiers::none());
		assert_eq!(view.read_with(shown.cx, |view, _| view.picked.clone()), Some(sandbox.jj_id(&folder, "@--")));
		let states = sandbox.jj_states(&folder);
		shown.click("push bookmark", Modifiers::none());
		shown.until("closed", |shown| shown.push_view().is_none().then_some(()));
		assert_eq!(sandbox.on_remote("main"), two);
		assert_eq!(sandbox.jj_states(&folder), states + 2);
	}

	#[test]
	fn take_in_test_bookmark_picked_in_the_sidebar_shows_what_its_remote_loses_and_reaches_a_second_one() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.with_remote("second");
		sandbox.jj(&folder, &["git", "remote", "add", "second", "../second.git"]);
		sandbox.jj_commit(&folder, "work");
		sandbox.jj(&folder, &["bookmark", "create", "work", "--revision=@-"]);
		sandbox.jj(&folder, &["git", "push", "--remote=origin", "--bookmark=work"]);
		sandbox.jj(&folder, &["describe", "work", "--message=work again"]);
		let work = sandbox.jj_id(&folder, "work");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned()).expect("a session");
		for (remote, replaces) in [("origin", 1), ("second", 0)] {
			let picked = Some(("work".into(), remote.into()));
			let wanted = PushWanted { change: Target::Bookmark("work".into()), picked };
			session.update(shown.cx, |_, cx| cx.emit(ScreenWanted(Topic::Push(Some(wanted)))));
			let view = shown.looked();
			view.read_with(shown.cx, |view, _| {
				assert_eq!((view.bookmark.as_deref(), &*view.remote), (Some("work".as_ref()), remote.as_ref()));
				assert_eq!(view.way().expect("a way").brings.replaces, replaces);
			});
			shown.click("push bookmark", Modifiers::none());
			shown.until("closed", |shown| shown.push_view().is_none().then_some(()));
		}
		let there = sandbox.text(&sandbox.root().join("second.git"), &["rev-parse", "refs/heads/work"]);
		assert_eq!((sandbox.on_remote("work"), there), (work.clone(), work));
	}

	#[test]
	fn offer_test_change_picked_in_the_history_goes_and_the_one_above_stays() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		let one = sandbox.jj_id(&folder, "@--");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned()).expect("a session");
		let wanted = PushWanted { change: Target::Commit(one.clone()), picked: None };
		session.update(shown.cx, |_, cx| cx.emit(ScreenWanted(Topic::Push(Some(wanted)))));
		let view = shown.looked();
		assert_eq!(shown.told(&view).1, ["one"]);
		shown.click("push bookmark", Modifiers::none());
		shown.until("closed", |shown| shown.push_view().is_none().then_some(()));
		assert_eq!(sandbox.on_remote("main"), one);
	}

	#[test]
	fn row_test_change_in_conflict_is_marked_before_jj_refuses_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let write = |words: &str| fs::write(folder.join("one.txt"), words).expect("the file is written");
		write("here");
		sandbox.jj(&folder, &["commit", "--message", "here"]);
		sandbox.jj(&folder, &["bookmark", "create", "here", "--revision", "@-"]);
		sandbox.jj(&folder, &["new", "@--"]);
		write("there");
		sandbox.jj(&folder, &["commit", "--message", "there"]);
		sandbox.jj(&folder, &["new", "@-", "here", "--message", "both"]);
		let both = sandbox.jj_id(&folder, "@");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned()).expect("a session");
		let wanted = PushWanted { change: Target::Commit(both), picked: None };
		session.update(shown.cx, |_, cx| cx.emit(ScreenWanted(Topic::Push(Some(wanted)))));
		let view = shown.looked();
		assert_eq!(shown.told(&view).1[0], "(empty) both");
		shown.place("outgoing conflict 0");
		assert!(shown.cx.debug_bounds("outgoing conflict 1").is_none());
	}

	#[test]
	fn offer_test_empty_current_change_offers_its_parent_and_an_edit_makes_it_count() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.open_push();
		assert_eq!(shown.told(&view).1, ["one"]);
		fs::write(folder.join("edit"), "1").expect("a file");
		shown.looked();
		let listed = ["(no description set)", "one"].map(String::from);
		shown.until("the edit", |shown| (shown.told(&view).1 == listed).then_some(()));
		// jj takes no change without a description to a remote, which keeps the view and moves nothing
		let (main, before) = (sandbox.jj_id(&folder, "main"), sandbox.on_remote("main"));
		shown.click("push bookmark", Modifiers::none());
		shown.until("refused", |shown| view.read_with(shown.cx, |view, _| !view.is_sending()).then_some(()));
		assert!(shown.push_view().is_some());
		// the words of jj stand in the sheet
		assert!(shown.asks());
		assert_eq!((sandbox.jj_id(&folder, "main"), sandbox.on_remote("main")), (main, before));
	}

	#[test]
	fn offer_test_change_without_any_bookmark_gets_a_new_one() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["bookmark", "forget", "main"]);
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.open_push();
		shown.place("heading Push New Bookmark");
		let letters = sandbox.jj_change(&folder, "@-");
		let name = |shown: &mut Shown, view: &Entity<PushView>| {
			view.read_with(shown.cx, |view, cx| String::from(&*view.name.read(cx).value()))
		};
		assert_eq!(name(&mut shown, &view), format!("push-{}", &letters[..12]));
		// a name of mine stays whatever is read anew
		view.update_in(shown.cx, |view, window, cx| {
			view.name.update(cx, |input, cx| input.set_value("mine", window, cx));
		});
		sandbox.jj(&folder, &["describe", "--message=next"]);
		shown.looked();
		assert_eq!(name(&mut shown, &view), "mine");
		// and without any name there is nothing to push to
		view.update_in(shown.cx, |view, window, cx| {
			view.name.update(cx, |input, cx| input.set_value(" ", window, cx));
			assert!(!view.can_push(cx));
			view.name.update(cx, |input, cx| input.set_value("mine", window, cx));
		});
		shown.click("push bookmark", Modifiers::none());
		shown.until("closed", |shown| shown.push_view().is_none().then_some(()));
		assert_eq!(sandbox.on_remote("mine"), sandbox.jj_id(&folder, "mine"));
	}

	#[test]
	fn offer_test_locked_bookmark_that_loses_commits_is_red_and_return_does_not_push_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		sandbox.jj_bookmark(&folder, "main", "@-");
		sandbox.jj(&folder, &["git", "push", "--bookmark=main"]);
		// another version of what is there already
		sandbox.jj(&folder, &["new", "@--"]);
		sandbox.jj_commit(&folder, "other");
		sandbox.jj_bookmark(&folder, "main", "@-");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.open_push();
		shown.place("replaces");
		assert_eq!(shown.told(&view).0, ["Pushes 1 change in place of 1 commit on origin."]);
		let before = sandbox.on_remote("main");
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert_eq!(sandbox.on_remote("main"), before);
		shown.click("push bookmark", Modifiers::none());
		shown.until("closed", |shown| shown.push_view().is_none().then_some(()));
		assert_eq!(sandbox.on_remote("main"), sandbox.jj_id(&folder, "main"));
	}

	#[test]
	fn push_test_moved_remote_is_refused_and_keeps_the_view() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.open_push();
		sandbox.pushed_from(&elsewhere, "theirs", "theirs");
		let (theirs, mine) = (sandbox.on_remote("main"), sandbox.jj_id(&folder, "main"));
		shown.cx.simulate_keystrokes("enter");
		assert!(view.read_with(shown.cx, |view, _| view.is_sending()));
		shown.until("refused", |shown| view.read_with(shown.cx, |view, _| !view.is_sending()).then_some(()));
		assert!(shown.push_view().is_some());
		assert_eq!((sandbox.on_remote("main"), sandbox.jj_id(&folder, "main")), (theirs, mine));
	}

	#[test]
	fn close_test_escape_cancel_and_a_click_in_the_sidebar_push_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let (before, states) = (sandbox.on_remote("main"), sandbox.jj_states(&folder));
		for way in ["escape", "cancel push", "Workspace Working Copy"] {
			shown.open_push();
			match way {
				"escape" => shown.cx.simulate_keystrokes("escape"),
				_ => shown.click(way, Modifiers::none()),
			}
			shown.cx.run_until_parked();
			assert!(shown.push_view().is_none(), "{way}");
		}
		assert_eq!((sandbox.on_remote("main"), sandbox.jj_states(&folder)), (before, states));
	}

	#[test]
	fn push_test_command_return_makes_no_new_change_behind_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-shift-c");
		shown.cx.simulate_input("half a thou");
		shown.cx.run_until_parked();
		let current = sandbox.jj_change(&folder, "@");
		shown.open_push();
		shown.cx.simulate_keystrokes("cmd-enter");
		shown.settle();
		shown.settle();
		let said = sandbox.jj(&folder, &["log", "--no-graph", "--revisions=@-", "--template=description"]).output;
		let said = String::from_utf8_lossy(&said).into_owned();
		let is_open = shown.push_view().is_some();
		assert_eq!(sandbox.jj_change(&folder, "@"), current, "push open: {is_open}, the change below says {said:?}");
	}

	#[test]
	fn restore_test_name_outlasts_the_app_until_it_is_called_off() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("clone");
		sandbox.with_remote("names");
		sandbox.jj(&folder, &["git", "remote", "add", "origin", "../names.git"]);
		sandbox.jj_commit(&folder, "one");
		sandbox.jj_bookmark(&folder, "below", "@-");
		sandbox.jj_commit(&folder, "two");
		let drafted = || sandbox.drafted(&folder, &format!("push-{}", sandbox.jj_change(&folder, "@-"))).0;
		{
			let mut app = TestAppContext::single();
			let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
			let view = shown.open_push();
			shown.pause();
			assert_eq!(drafted(), "");
			view.update_in(shown.cx, |view, window, cx| {
				view.name.update(cx, |name, cx| name.replace_all("my-name", window, cx));
			});
			shown.pause();
			shown.until("kept", |_| (drafted() == "my-name").then_some(()));
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.open_push();
		let view = shown.looked();
		shown.until("the name", |shown| {
			view.read_with(shown.cx, |view, cx| (view.name.read(cx).value() == "my-name").then_some(()))
		});
		view.read_with(shown.cx, |view, _| assert!(view.bookmark.is_none()));
		shown.cx.simulate_keystrokes("escape");
		shown.until("called off", |_| drafted().is_empty().then_some(()));
		let view = shown.open_push();
		view.read_with(shown.cx, |view, _| assert_eq!(view.bookmark.as_deref(), Some(OsStr::new("below"))));
	}

	#[test]
	fn is_for_test_second_ask_keeps_what_i_typed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("clone");
		sandbox.with_remote("names");
		sandbox.jj(&folder, &["git", "remote", "add", "origin", "../names.git"]);
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.open_push();
		view.update_in(shown.cx, |view, window, cx| {
			assert!(view.bookmark.is_none());
			view.name.update(cx, |name, cx| {
				name.set_value("", window, cx);
				name.focus(window, cx);
			});
		});
		shown.cx.simulate_input("my-name");
		shown.cx.simulate_keystrokes("cmd-shift-u");
		let now = shown.looked();
		let name = now.read_with(shown.cx, |view, cx| view.name.read(cx).value().to_string());
		assert_eq!(name, "my-name", "same view: {}", now == view);
	}

	#[test]
	fn push_test_gives_way_to_another_screen_while_it_is_on_its_way() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		shown.open_push();
		let held = shown.holds_up(crate::jj::Action::New(Target::Current));
		shown.click("push bookmark", Modifiers::none());
		shown.click("toolbar Squash", Modifiers::none());
		shown.cx.run_until_parked();
		let is_push = shown.push_view().is_some();
		held.try_send(Ok(())).expect("held");
		assert!(!is_push, "a click on Squash does nothing and says nothing");
	}

	#[test]
	fn push_test_bookmark_that_is_gone_is_not_silently_another_one() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		sandbox.jj(&folder, &["bookmark", "create", "work", "--revision=@-"]);
		let before = sandbox.on_remote("main");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned()).expect("a session");
		let picked = Some(("work".into(), "origin".into()));
		let wanted = PushWanted { change: Target::Bookmark("work".into()), picked };
		session.update(shown.cx, |_, cx| cx.emit(ScreenWanted(Topic::Push(Some(wanted)))));
		let view = shown.looked();
		assert_eq!(view.read_with(shown.cx, |view, _| view.bookmark.clone()), Some("work".into()));
		sandbox.jj(&folder, &["bookmark", "rename", "work", "better"]);
		shown.settle();
		shown.settle();
		let (bookmark, can) = view.read_with(shown.cx, |view, cx| (view.bookmark.clone(), view.can_push(cx)));
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		let now = sandbox.on_remote("main");
		assert!(now == before, "stands at {bookmark:?} now, can push: {can}, and return pushed main");
	}
}
