use {
	super::{
		Gooey,
		changeset::Changeset,
		history::When,
		off::Off,
		preferences::Preferences,
		push_view::Closed,
		session::{Finished, Refreshed, Session},
	},
	crate::{
		jj::{self, About, Cause, Fix, Stranded, Trouble, Version},
		vcs::{Commit, Failure},
	},
	gpui::{
		App, AppContext, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight, Hsla, IntoElement,
		ParentElement, Render, Role, SharedString, Styled, StyledText, Subscription, Task, Text, Window, div, prelude::*,
		px,
	},
	gpui_component::{
		ActiveTheme, Icon, ResizableState, Sizable,
		button::{Button, ButtonVariants},
		h_flex, h_resizable, resizable_panel,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::tz::TimeZone,
	std::ffi::OsString,
};

impl EventEmitter<Closed> for RepairView {}

/// one change with what it is in the matter, and what can be done with it
#[derive(Debug, PartialEq, Eq)]
struct Card {
	/// what it is in the matter, and nothing in a list of changes that are all the same in it
	title: Option<String>,
	commit: Commit,
	/// whether the version is told by its commit, because all of them have the same change id
	by_commit: bool,
	details: Vec<String>,
	fixes: Vec<(Fix, String)>,
}

/// the way out that is about everything at once
#[derive(Debug, PartialEq, Eq)]
struct Offer {
	title: String,
	text: String,
	fix: Fix,
	label: String,
	/// whether it is the one that is meant most of the time, which is blue and goes with return
	is_usual: bool,
}

/// everything that the screen says, which is the same few parts for anything that waits for a decision
#[derive(Debug, PartialEq, Eq)]
struct Page {
	title: String,
	text: String,
	/// what the changes are, where the cards don't say it
	heading: Option<String>,
	cards: Vec<Card>,
	notes: Vec<String>,
	offers: Vec<Offer>,
}

impl Page {
	fn of(trouble: &Trouble, zone: &TimeZone) -> Self {
		match &trouble.about {
			About::Divergent(_) => Self::divergent(trouble, zone),
			About::Bookmark(name) => Self::bookmark(trouble, &name.to_string_lossy(), zone),
			About::Stranded(stranded) => Self::stranded(trouble, stranded),
			About::Twice { .. } => Self::twice(trouble, zone),
		}
	}

	/// my changes that were left on something old, which one click puts where they belong
	fn stranded(trouble: &Trouble, stranded: &Stranded) -> Self {
		let (name, count) = (stranded.name.to_string_lossy(), trouble.versions.len());
		let changes = if count == 1 { String::from("change") } else { format!("{count} changes") };
		let (them, they, sit) = if count == 1 { ("it", "it", "sits") } else { ("them", "they", "sit") };
		let has_old = !trouble.leftovers.is_empty();
		let conflict = "If something doesn't fit, you get a conflict to solve, and Undo takes all of it back.";
		let mut notes = Vec::new();
		let (are_not, it_stays) = match &trouble.only_there[..] {
			[] => (String::new(), ""),
			[old] => (format!("\u{201c}{}\u{201d} isn't", old.words()), "It stays"),
			all => (format!("{} of the old changes aren't", all.len()), "They stay"),
		};
		if !are_not.is_empty() {
			notes.push(format!(
				"{are_not} in the new version. {it_stays} in the history, but your {changes} won't have those edits anymore."
			));
		}
		let (title, text, heading, offer, does, label) = match stranded.cause {
			Cause::Rewritten => {
				let remote = stranded.remote.as_deref().unwrap_or_default().to_string_lossy();
				let names = trouble.versions.iter().flat_map(|version| version.bookmarks.iter().cloned().map(OsString::from));
				let names = names.collect::<Vec<_>>();
				if has_old && !names.is_empty() {
					notes.push(format!(
						"If you push {} before that, the old versions end up on {remote} again.",
						Self::joined(&names)
					));
				}
				let old = if has_old { " The old copies then leave the history." } else { "" };
				let are = if count == 1 { "is" } else { "are" };
				(
					format!("{name} was rewritten on {remote}"),
					format!(
						"Someone changed commits you had built on and pushed them again. Your {changes} {are} safe, but {they} \
						 {sit} beside the new version, not on it."
					),
					format!("Your {changes}"),
					format!("Move {them} onto the new version"),
					format!("Rebases only your {changes}.{old} {conflict}"),
					format!("Rebase {}", Changeset::counted(count, "Change", "Changes")),
				)
			}
			Cause::Merged => {
				let trunk = trouble.onto.as_ref().map_or("trunk()", |onto| &onto.name);
				let old = match (trouble.leftovers.len(), &stranded.remote) {
					(0, _) => String::new(),
					(count, None) => format!(", and abandons the {count} merged ones together with their bookmark"),
					(count, Some(_)) => format!(", and abandons the {count} merged ones"),
				};
				(
					format!("{name} was merged"),
					format!(
						"Its edits are in {trunk} now, in other commits than the ones you built on. Your {changes} on top \
						 {sit} beside {trunk}, not on it."
					),
					format!("Your {changes} on top"),
					format!("Go on from {trunk}"),
					format!("Rebases your {changes} onto {trunk}{old}. {conflict}"),
					format!("Rebase Onto {trunk}"),
				)
			}
			Cause::LeftBehind => {
				let old = if has_old { " What was below before then leaves the history." } else { "" };
				(
					format!("{name} was moved with Git"),
					format!(
						"Git only moves the branch itself. Your {changes} on top stayed behind, so {they} {} on {name} anymore.",
						if count == 1 { "isn't" } else { "aren't" }
					),
					format!("Your {changes} that stayed behind"),
					format!("Bring {them} along"),
					format!("Rebases your {changes} onto {name}, where it is now.{old} {conflict}"),
					format!("Rebase Onto {name}"),
				)
			}
		};
		let cards = trouble.versions.iter().map(|version| Card {
			title: None,
			commit: version.commit.clone(),
			by_commit: false,
			details: Vec::new(),
			fixes: Vec::new(),
		});
		let offer = Offer { title: offer, text: does, fix: Fix::Rebase, label, is_usual: true };
		Self { title, text, heading: Some(heading), cards: cards.collect(), notes, offers: vec![offer] }
	}

	fn twice(trouble: &Trouble, zone: &TimeZone) -> Self {
		let titles = ["Your change from before", "The commit from Git"];
		let cards = trouble.versions.iter().zip(titles).map(|(version, title)| {
			let changed = Some(When::said(version.changed, zone)).filter(|changed| !changed.is_empty());
			Card {
				title: Some(String::from(title)),
				commit: version.commit.clone(),
				by_commit: false,
				details: changed.into_iter().collect(),
				fixes: Vec::new(),
			}
		});
		let change = trouble.versions.first().and_then(|mine| mine.commit.revision.as_ref());
		let change = change.map(|revision| revision.change.short().to_string()).unwrap_or_default();
		let words = match &trouble.versions[..] {
			[mine, git] if !mine.commit.subject.is_empty() && mine.commit.subject != git.commit.subject => {
				" Its description goes with it."
			}
			_ => "",
		};
		Self {
			title: String::from("These edits are in your history twice"),
			text: String::from(
				"You committed with Git while the same edits were already in your current change. Jujutsu kept both.",
			),
			heading: None,
			cards: cards.collect(),
			notes: Vec::new(),
			offers: vec![Offer {
				title: String::from("Keep the one from Git"),
				text: format!(
					"Abandons {change}, your change from before. No edits get lost, because the commit from Git has all of \
					 them.{words} Undo brings it back."
				),
				fix: Fix::Keep(1),
				label: format!("Abandon {change}"),
				is_usual: true,
			}],
		}
	}

	fn joined(names: &[OsString]) -> String {
		names.iter().map(|name| name.to_string_lossy()).collect::<Vec<_>>().join(", ")
	}

	fn divergent(trouble: &Trouble, zone: &TimeZone) -> Self {
		let versions = &trouble.versions;
		let is_pair = versions.len() == 2;
		let called = |version: &Version| format!("Version {}", version.number());
		let (count, places) = match is_pair {
			true => (String::from("two"), "two"),
			false => (versions.len().to_string(), "several"),
		};
		let cards = versions.iter().enumerate().map(|(place, version)| {
			let bookmarks = version.bookmarks.iter().chain(&version.remote_bookmarks).cloned().collect::<Vec<_>>();
			let bookmarks = match &bookmarks[..] {
				[] => None,
				[bookmark] => Some(format!("Bookmark: {bookmark}")),
				bookmarks => Some(format!("Bookmarks: {}", bookmarks.join(", "))),
			};
			let on_top = match version.on_top {
				0 => None,
				1 => Some(String::from("1 change on top of it")),
				count => Some(format!("{count} changes on top of it")),
			};
			let changed = Some(When::said(version.changed, zone)).filter(|changed| !changed.is_empty());
			let changed = changed.map(|changed| format!("Changed {changed}"));
			let locked = version.is_immutable().then(|| String::from("Immutable"));
			let squashes = versions.iter().enumerate().map(|(into, other)| {
				let label = format!("Squash Into {}", called(other));
				(Fix::Squash { from: place, into }, label)
			});
			let fixes = [(Fix::Keep(place), String::from("Keep This"))].into_iter().chain(squashes);
			Card {
				title: Some(called(version)),
				commit: version.commit.clone(),
				by_commit: true,
				details: changed.into_iter().chain(bookmarks).chain(on_top).chain(locked).collect(),
				fixes: fixes.filter(|(fix, _)| trouble.allows(*fix)).collect(),
			}
		});
		let cards = cards.collect::<Vec<_>>();
		let has_fix = |is_it: fn(&Fix) -> bool| cards.iter().flat_map(|card| &card.fixes).any(|(fix, _)| is_it(fix));
		let mut notes = Vec::new();
		if has_fix(|fix| matches!(fix, Fix::Keep(_))) {
			let mut keep = String::from(match is_pair {
				true => "Keep This abandons the other version.",
				false => "Keep This abandons all of the other versions.",
			});
			if versions.iter().any(|version| !version.bookmarks.is_empty()) {
				keep.push_str(" Its bookmarks move to the one you keep.");
			}
			if versions.iter().any(|version| version.on_top > 0) {
				keep.push_str(" Changes on top of it then sit on what was below it.");
			}
			notes.push(keep);
		}
		if has_fix(|fix| matches!(fix, Fix::Squash { .. })) {
			notes.push(String::from(
				"Squash Into puts the edits of one version into the other. The other one keeps its place and its \
				 description. If both changed the same lines, you get a conflict to solve.",
			));
		}
		if !notes.is_empty() {
			notes.push(String::from("Undo takes back either one."));
		}
		let offer = trouble.allows(Fix::Separate).then(|| {
			let kept = trouble.keeps_its_id();
			let others = versions.iter().enumerate().filter(|(place, _)| *place != kept);
			let others = others.map(|(_, version)| called(version)).collect::<Vec<_>>();
			let (title, label) = match is_pair {
				true => ("Or keep both as separate changes", "Keep Both Separately"),
				false => ("Or keep all of them as separate changes", "Keep All Separately"),
			};
			let text = match &others[..] {
				[other] => format!("{other} gets a new change ID. You can deal with it later."),
				others => format!("{} get new change IDs. You can deal with them later.", others.join(", ")),
			};
			Offer { title: title.into(), text, fix: Fix::Separate, label: label.into(), is_usual: false }
		});
		Self {
			title: format!("Change {} is divergent", trouble.what()),
			heading: None,
			text: format!(
				"It exists in {count} versions, because it was changed in {places} places, for example on two computers. \
				 Nothing is lost, and you can solve it whenever you like."
			),
			cards,
			notes,
			offers: Vec::from_iter(offer),
		}
	}

	fn bookmark(trouble: &Trouble, name: &str, zone: &TimeZone) -> Self {
		let pair = trouble.here_and_there();
		let moved = match (pair, trouble.is_deleted, &trouble.versions[..]) {
			(Some((_, there)), ..) => {
				format!("It moved here and on {} since your last fetch, to different changes.", Self::joined(&there.remotes))
			}
			(None, true, [there]) if !there.remotes.is_empty() => {
				format!("You deleted it here, and it moved on {} since your last fetch.", Self::joined(&there.remotes))
			}
			(None, true, _) => String::from("It was moved in one place and deleted in another."),
			(None, false, versions) => {
				format!("It was moved in more than one place, and stands at {} changes now.", versions.len())
			}
		};
		let cards = trouble.versions.iter().enumerate().map(|(place, version)| {
			let author = version.commit.author.to_string_lossy();
			let when = When::said(version.commit.authored, zone);
			let said = [author.as_ref(), &when].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>();
			Card {
				title: Some(match version.remotes.is_empty() {
					true => String::from("On this Mac"),
					false => format!("On {}", Self::joined(&version.remotes)),
				}),
				commit: version.commit.clone(),
				by_commit: false,
				details: vec![said.join(", ")],
				fixes: vec![(Fix::Keep(place), String::from("Use This"))],
			}
		});
		let (mut notes, mut offers) = (Vec::new(), Vec::new());
		if let Some((here, there)) = pair {
			let remote = Self::joined(&there.remotes);
			let gone = match &trouble.theirs[..] {
				[change] => format!("\u{201c}{}\u{201d}", change.words()),
				changes => Changeset::counted(changes.len(), "change", "changes"),
			};
			notes.push(format!("With the one on this Mac, your next push takes {gone} out of {name} on {remote}."));
			let without = if here.bookmarks.is_empty() { ", but without a bookmark" } else { "" };
			notes.push(format!("With the one on {remote}, your change stays in the history{without}."));
			if trouble.allows(Fix::Rebase) {
				offers.push(Offer {
					title: String::from("Or keep the work of both"),
					text: format!(
						"Rebases your work onto the one on {remote}. {name} then points to yours, and you can push it. If they \
						 don't fit together, you get a conflict to solve."
					),
					fix: Fix::Rebase,
					label: format!("Rebase Onto {remote}"),
					is_usual: true,
				});
			}
		}
		if trouble.allows(Fix::Delete) {
			let there = trouble.versions.iter().flat_map(|version| version.remotes.clone()).collect::<Vec<_>>();
			let stays = match &there[..] {
				[] => String::new(),
				there => format!(" It stays on {} until you push the deletion.", Self::joined(there)),
			};
			offers.push(Offer {
				title: String::from("Or delete the bookmark"),
				text: format!("The changes stay in the history.{stays}"),
				fix: Fix::Delete,
				label: String::from("Delete Bookmark"),
				is_usual: false,
			});
		}
		Self {
			title: format!("Bookmark {name} has a conflict"),
			heading: None,
			text: format!("{moved} Nothing is blocked. Only pushing {name} has to wait until this is solved."),
			cards: cards.collect(),
			notes,
			offers,
		}
	}
}

/// what waits for a decision and the ways out of it, in place of the other views until it is over or left alone
pub struct RepairView {
	session: Entity<Session>,
	about: About,
	/// the state of the repository that the facts are from
	operation: Option<String>,
	/// the last answer stays until the next one is there, so that nothing flickers
	trouble: Option<Trouble>,
	failure: Option<Failure>,
	/// the commit whose files are in sight
	picked: Option<String>,
	changeset: Entity<Changeset>,
	solving: Option<u64>,
	focus: FocusHandle,
	split: Entity<ResizableState>,
	_reading: Option<Task<()>>,
	_hearing: [Subscription; 2],
}

impl RepairView {
	pub fn new(session: Entity<Session>, about: About, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let hearing = [
			cx.subscribe(&session, |this, _, _: &Refreshed, cx| this.read(cx)),
			cx.subscribe(&session, |this, _, finished: &Finished, cx| {
				if this.solving == Some(finished.ticket) {
					this.solving = None;
					// where it was refused, something may be different from what shows
					this.operation = None;
					this.read(cx);
				}
			}),
		];
		let focus = cx.focus_handle();
		focus.focus(window, cx);
		let changeset = cx.new(|_| Changeset::new(session.clone()));
		let mut view = Self {
			session,
			about,
			operation: None,
			trouble: None,
			failure: None,
			picked: None,
			changeset,
			solving: None,
			focus,
			split: cx.new(|_| ResizableState::default()),
			_reading: None,
			_hearing: hearing,
		};
		view.read(cx);
		view
	}

	/// asks jj what there is to decide, where that can be something else than before
	fn read(&mut self, cx: &mut Context<Self>) {
		cx.notify();
		let session = self.session.read(cx);
		if self.operation.is_some() && self.operation == session.operation {
			return;
		}
		let Some(repository) = session.repository.jj().cloned() else {
			return;
		};
		self.operation.clone_from(&session.operation);
		let about = self.about.clone();
		self._reading = Some(cx.spawn(async move |this, cx| {
			let trouble = repository.trouble(&about).await;
			// the view may be closed by now
			this.update(cx, |this, cx| this.take_in(trouble, cx)).ok();
		}));
	}

	fn take_in(&mut self, trouble: Result<Option<Trouble>, Failure>, cx: &mut Context<Self>) {
		cx.notify();
		self.failure = None;
		match trouble {
			Ok(Some(trouble)) => {
				let is_listed = |hash: &String| trouble.versions.iter().any(|version| version.commit.hash == *hash);
				let picked = self.picked.take().filter(is_listed);
				let picked = picked.or_else(|| Some(trouble.versions.first()?.commit.hash.clone()));
				self.trouble = Some(trouble);
				if let Some(picked) = picked {
					self.pick(&picked, cx);
				}
			}
			Ok(None) => cx.emit(Closed),
			Err(failure) => self.failure = Some(failure),
		}
	}

	/// shows the files of one of the changes
	fn pick(&mut self, hash: &str, cx: &mut Context<Self>) {
		let mut versions = self.trouble.iter().flat_map(|trouble| &trouble.versions);
		let picked = versions.find(|version| version.commit.hash == hash);
		let revision = picked.and_then(|version| version.commit.revision.clone());
		self.picked = Some(String::from(hash));
		let commit = self.picked.clone();
		self.changeset.update(cx, |changeset, cx| changeset.show_revision(commit, revision, Vec::new(), cx));
		cx.notify();
	}

	pub fn is_about(&self, about: &About) -> bool {
		self.about == *about
	}

	pub fn is_solving(&self) -> bool {
		self.solving.is_some()
	}

	fn solve(&mut self, fix: Fix, cx: &mut Context<Self>) {
		if let Some(trouble) = self.trouble.clone().filter(|_| !self.is_solving()) {
			let repair = jj::Action::Repair(Box::new(trouble), fix);
			self.solving = Some(self.session.update(cx, |session, cx| session.act(repair, cx)));
			cx.notify();
		}
	}

	/// return does what the blue button does
	fn press(&mut self, cx: &mut Context<Self>) {
		let page = self.trouble.as_ref().map(|trouble| Page::of(trouble, &TimeZone::system()));
		if let Some(offer) = page.and_then(|page| page.offers.into_iter().find(|offer| offer.is_usual)) {
			self.solve(offer.fix, cx);
		}
	}

	fn close(&mut self, cx: &mut Context<Self>) {
		if !self.is_solving() {
			cx.emit(Closed);
		}
	}

	/// leaves it as it is, for good where nothing but the app says that there is something
	fn leave(&mut self, cx: &mut Context<Self>) {
		let about = self.about.clone();
		self.session.update(cx, |session, cx| session.let_be(&about, cx));
		self.close(cx);
	}

	fn solves(&self, fix: Fix, cx: &Context<Self>) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
		cx.listener(move |this, _, _, cx| {
			// the card below the button would take the click as well
			cx.stop_propagation();
			this.solve(fix, cx);
		})
	}

	fn card(&self, place: usize, card: Card, color: Hsla, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let hash = card.commit.hash.clone();
		let is_picked = self.picked.as_ref() == Some(&hash);
		let id = match &card.commit.revision {
			Some(revision) if !card.by_commit => {
				let id = revision.change.short();
				StyledText::new(id.to_string()).with_highlights(id.looks(theme.blue))
			}
			_ => StyledText::new(String::from(Commit::short(&hash))),
		};
		let id = div().flex_none().font_family(theme.mono_font_family.clone()).text_xs().child(id);
		let words = div().flex_1().min_w_0().truncate().child(card.commit.words());
		let details = card.details.into_iter().map(|said| div().text_sm().text_color(theme.muted_foreground).child(said));
		let buttons = card.fixes.into_iter().enumerate().map(|(number, (fix, label))| {
			Button::new(("fix", place * 16 + number))
				.debug_selector(|| format!("{label} {place}"))
				.label(label)
				.small()
				.off(self.is_solving())
				.on_click(self.solves(fix, cx))
		});
		let buttons = buttons.collect::<Vec<_>>();
		v_flex()
			.id(("card", place))
			.debug_selector(|| format!("card {place}"))
			.role(Role::ListItem)
			.aria_label(SharedString::from(match &card.title {
				Some(title) => format!("{title}, {}", card.commit.words()),
				None => card.commit.words(),
			}))
			.p_3()
			.gap_1()
			.rounded_md()
			.border_1()
			.border_color(if is_picked { color } else { theme.border })
			.bg(color.opacity(0.1))
			.on_click(cx.listener(move |this, _, _, cx| this.pick(&hash, cx)))
			.children(card.title.map(|title| div().font_weight(FontWeight::MEDIUM).text_color(color).child(title)))
			.child(h_flex().gap_2().child(id).child(words))
			.children(details)
			.when(!buttons.is_empty(), |card| card.child(h_flex().pt_1().gap_2().flex_wrap().children(buttons)))
	}

	fn offer(&self, place: usize, offer: Offer, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let button = Button::new(("offer", place)).debug_selector(|| offer.label.clone()).label(offer.label);
		let button = button.when(offer.is_usual, |button| button.primary()).loading(self.is_solving() && offer.is_usual);
		v_flex()
			.p_3()
			.gap_2()
			.rounded_md()
			.border_1()
			.border_color(theme.border)
			.child(div().font_weight(FontWeight::MEDIUM).child(offer.title))
			.child(div().text_sm().text_color(theme.muted_foreground).child(offer.text))
			.child(h_flex().justify_end().child(button.off(self.is_solving()).on_click(self.solves(offer.fix, cx))))
	}

	fn page(&self, page: Page, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let colors = if page.heading.is_some() { [theme.blue; 2] } else { [theme.blue, theme.warning] };
		let heading = page.heading.map(|heading| div().text_sm().font_weight(FontWeight::MEDIUM).child(heading));
		let cards = page.cards.into_iter().enumerate();
		let cards = cards.map(|(place, card)| self.card(place, card, colors[place % colors.len()], cx));
		let notes = page.notes.into_iter().map(|note| div().text_sm().text_color(theme.muted_foreground).child(note));
		let offers = page.offers.into_iter().enumerate().map(|(place, offer)| self.offer(place, offer, cx));
		v_flex().gap_3().child(page.text).children(heading).children(cards).children(notes).children(offers)
	}
}

impl Render for RepairView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let page = self.trouble.as_ref().map(|trouble| Page::of(trouble, &TimeZone::system()));
		let title = page.as_ref().map(|page| {
			let title = SharedString::from(page.title.clone());
			let words = div().debug_selector(|| title.to_string()).min_w_0().font_weight(FontWeight::MEDIUM).child(title);
			h_flex().min_w_0().gap_2().child(Icon::new(IconName::TriangleAlert).text_color(theme.warning)).child(words)
		});
		let page = page.map(|page| self.page(page, cx));
		let failure = self.failure.as_ref().map(|failure| {
			div().text_color(theme.danger).child(Text::new("failure".into(), SharedString::from(failure.to_string())))
		});
		let leave = Button::new("leave").debug_selector(|| String::from("leave it")).label("Leave It");
		let leave = leave.off(self.is_solving()).on_click(cx.listener(|this, _, _, cx| this.leave(cx)));
		// the card about the last thing that i did floats over the bottom, and everything can scroll out from under it
		let content = v_flex().p_3().pb_16().gap_3().children(page).children(failure);
		let left = Preferences::form(Self::press, Self::close, cx)
			.track_focus(&self.focus)
			.size_full()
			.border_r_1()
			.border_color(theme.border)
			.child(
				h_flex()
					.flex_none()
					.p_3()
					.gap_3()
					.border_b_1()
					.border_color(theme.border)
					.child(div().flex_1().min_w_0().children(title))
					.child(leave),
			)
			.child(div().flex_1().min_h_0().child(v_flex().size_full().overflow_y_scrollbar().child(content)));
		h_resizable("repair")
			.with_state(&self.split)
			.child(resizable_panel().size(px(460.)).size_range(Gooey::LIST).child(left))
			.child(resizable_panel().size_range(Gooey::DETAILS).child(self.changeset.clone()))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Page, RepairView},
		crate::{
			jj::{About, Cause, Fix, Onto, Stranded, Trouble, Version},
			sandbox::Sandbox,
			ui::{main_window::Shown, screen::Screen},
			vcs::{ChangeId, Commit, Failure, Immutable, Revision},
		},
		gpui::{Entity, Modifiers, TestAppContext},
		jiff::tz::TimeZone,
		std::{collections::BTreeSet, ffi::OsString, fs},
	};

	impl Shown<'_> {
		fn repair_view(&mut self) -> Option<Entity<RepairView>> {
			self.main.read_with(self.cx, |main, _| match main.screen() {
				Some(Screen::Repair(view)) => Some(view),
				_ => None,
			})
		}
	}

	impl Trouble {
		/// some versions of one change, each with its number and whether it is immutable
		fn among(about: About, versions: &[(usize, bool)]) -> Self {
			let versions = versions.iter().map(|(number, is_immutable)| {
				let change = ChangeId { letters: "k".repeat(32), unique: 2, offset: Some(*number) };
				let revision = Revision {
					change,
					immutable: is_immutable.then_some(Immutable::Theirs),
					is_empty: false,
					is_conflicted: false,
					is_hidden: false,
					is_below: false,
				};
				let commit = Commit {
					hash: number.to_string().repeat(40),
					subject: OsString::from(format!("words {number}")),
					author: OsString::from("Somebody"),
					authored: Some(0),
					revision: Some(Box::new(revision)),
					..Commit::default()
				};
				Version {
					commit,
					changed: Some(0),
					bookmarks: Vec::new(),
					remote_bookmarks: Vec::new(),
					on_top: 0,
					remotes: Vec::new(),
				}
			});
			Self::new(about, versions.collect())
		}
	}

	impl Page {
		fn buttons(&self) -> Vec<&str> {
			let cards = self.cards.iter().flat_map(|card| card.fixes.iter().map(|(_, label)| &label[..]));
			cards.chain(self.offers.iter().map(|offer| &offer.label[..])).collect()
		}
	}

	#[test]
	fn divergent_test_numbers_are_the_ones_of_jj_and_only_what_it_would_do_is_offered() {
		let about = || About::Divergent("k".repeat(32));
		let mut trouble = Trouble::among(about(), &[(0, false), (5, false)]);
		trouble.versions[1].bookmarks = vec![String::from("topic")];
		trouble.versions[1].on_top = 2;
		let page = Page::of(&trouble, &TimeZone::UTC);
		assert_eq!(
			page.buttons(),
			["Keep This", "Squash Into Version 5", "Keep This", "Squash Into Version 0", "Keep Both Separately"]
		);
		assert_eq!(
			page.cards[1].details,
			["Changed 1 January 1970 at 12:00 AM", "Bookmark: topic", "2 changes on top of it"]
		);
		assert_eq!(
			page.notes[0],
			"Keep This abandons the other version. Its bookmarks move to the one you keep. Changes on top of it then sit on \
			 what was below it."
		);
		assert_eq!(page.offers[0].text, "Version 5 gets a new change ID. You can deal with it later.");
		let page = Page::of(&Trouble::among(about(), &[(0, false), (1, true)]), &TimeZone::UTC);
		assert_eq!(page.buttons(), ["Keep This", "Keep Both Separately"]);
		assert_eq!(page.cards[1].fixes[0].0, Fix::Keep(1));
		assert_eq!(page.offers[0].text, "Version 0 gets a new change ID. You can deal with it later.");
		let page = Page::of(&Trouble::among(about(), &[(0, false), (1, false), (2, false)]), &TimeZone::UTC);
		assert_eq!(page.buttons(), ["Keep This", "Keep This", "Keep This", "Keep All Separately"]);
		assert_eq!(page.offers[0].text, "Version 1, Version 2 get new change IDs. You can deal with them later.");
		let page = Page::of(&Trouble::among(about(), &[(0, true), (1, true)]), &TimeZone::UTC);
		assert!(page.buttons().is_empty() && page.notes.is_empty());
	}

	#[test]
	fn bookmark_test_says_where_each_place_is_and_what_the_next_push_takes_away() {
		let mut trouble = Trouble::among(About::Bookmark(OsString::from("topic")), &[(0, false), (1, false)]);
		trouble.versions[1].remotes = vec![OsString::from("origin")];
		trouble.theirs = vec![trouble.versions[1].commit.clone()];
		let page = Page::of(&trouble, &TimeZone::UTC);
		assert_eq!(page.buttons(), ["Use This", "Use This", "Rebase Onto origin"]);
		let titles = page.cards.iter().map(|card| card.title.as_deref()).collect::<Vec<_>>();
		assert_eq!(titles, [Some("On this Mac"), Some("On origin")]);
		assert_eq!(
			page.notes,
			[
				"With the one on this Mac, your next push takes \u{201c}words 1\u{201d} out of topic on origin.",
				"With the one on origin, your change stays in the history, but without a bookmark.",
			]
		);
		trouble.versions.remove(0);
		(trouble.is_deleted, trouble.theirs) = (true, Vec::new());
		let page = Page::of(&trouble, &TimeZone::UTC);
		assert!(page.text.starts_with("You deleted it here, and it moved on origin"), "{}", page.text);
		assert_eq!(page.buttons(), ["Use This", "Delete Bookmark"]);
	}

	#[test]
	fn show_repair_test_click_on_a_bookmark_in_conflict_leads_there_and_return_rebases() {
		let sandbox = Sandbox::new();
		let (folder, about) = sandbox.jj_torn();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.click("Bookmarks main", Modifiers::none());
		shown.place("Bookmark main has a conflict");
		shown.click("leave it", Modifiers::none());
		shown.until("left alone", |shown| shown.repair_view().is_none().then_some(()));
		// it is still in conflict, which the list says as well
		shown.click("1 bookmark in conflict", Modifiers::none());
		shown.place("Rebase Onto origin");
		shown.cx.simulate_keystrokes("enter");
		shown.until("solved", |shown| shown.repair_view().is_none().then_some(()));
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
	}

	#[test]
	fn finished_test_facts_that_changed_meanwhile_are_read_again_and_nothing_is_done() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("clone");
		sandbox.jj_commit(&folder, "base");
		sandbox.jj_divergent(&folder);
		let about = About::Divergent(sandbox.jj_change(&folder, "@"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.click("1 divergent change", Modifiers::none());
		shown.place("card 1");
		let view = shown.repair_view().expect("the view");
		let seen = view.read_with(shown.cx, |view, _| view.trouble.clone());
		fs::write(folder.join("edit"), "1").expect("written");
		sandbox.jj(&folder, &["status"]);
		// clicked while the window still shows the versions from before
		view.update(shown.cx, |view, cx| {
			view.trouble = seen;
			view.solve(Fix::Keep(1), cx);
		});
		shown.until("refused", |shown| {
			shown.session(|session| matches!(session.report, Some(Err(Failure::SolvedSince)))).then_some(())
		});
		let now = sandbox.jj_trouble(&folder, &about).expect("both are still there");
		shown.until("read again", |shown| {
			let view = shown.repair_view()?;
			view.read_with(shown.cx, |view, _| (view.trouble.as_ref() == Some(&now)).then_some(()))
		});
		shown.click("Keep This 0", Modifiers::none());
		shown.until("solved", |shown| shown.repair_view().is_none().then_some(()));
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
	}

	#[test]
	fn stranded_test_counts_and_names_only_what_the_button_does() {
		let about = |cause, remote: Option<&str>| {
			About::Stranded(Box::new(Stranded {
				cause,
				name: OsString::from("topic"),
				remote: remote.map(OsString::from),
				was: String::from("0"),
				changes: Vec::new(),
				stands_on: BTreeSet::new(),
			}))
		};
		let page = |cause, remote, count: usize, old: usize| {
			let versions = (0..count).map(|number| (number, false)).collect::<Vec<_>>();
			let mut trouble = Trouble::among(about(cause, remote), &versions);
			trouble.versions[0].bookmarks = vec![String::from("mine")];
			trouble.leftovers = vec![Commit::default(); old];
			trouble.onto = Some(Onto { hash: String::from("1"), name: String::from("main") });
			let page = Page::of(&trouble, &TimeZone::UTC);
			(page.title.clone(), page.buttons().concat(), page.offers[0].text.clone(), page.notes.len())
		};
		let conflict = "If something doesn't fit, you get a conflict to solve, and Undo takes all of it back.";
		let (title, button, text, notes) = page(Cause::Rewritten, Some("origin"), 2, 1);
		assert_eq!((&title[..], &button[..], notes), ("topic was rewritten on origin", "Rebase 2 Changes", 1));
		assert_eq!(text, format!("Rebases only your 2 changes. The old copies then leave the history. {conflict}"));
		let (_, button, text, notes) = page(Cause::Rewritten, Some("origin"), 1, 0);
		assert_eq!((&button[..], notes), ("Rebase 1 Change", 0));
		assert_eq!(text, format!("Rebases only your change. {conflict}"));
		let (title, button, text, _) = page(Cause::Merged, None, 1, 2);
		assert_eq!((&title[..], &button[..]), ("topic was merged", "Rebase Onto main"));
		let expected = "Rebases your change onto main, and abandons the 2 merged ones together with their bookmark.";
		assert_eq!(text, format!("{expected} {conflict}"));
		let (title, button, text, _) = page(Cause::LeftBehind, None, 1, 0);
		assert_eq!((&title[..], &button[..]), ("topic was moved with Git", "Rebase Onto topic"));
		assert_eq!(text, format!("Rebases your change onto topic, where it is now. {conflict}"));
		let about = About::Twice { change: String::from("k"), commit: String::from("1") };
		let page = Page::of(&Trouble::among(about, &[(0, false), (0, false)]), &TimeZone::UTC);
		let titles = page.cards.iter().filter_map(|card| card.title.as_deref()).collect::<Vec<_>>();
		assert_eq!(titles, ["Your change from before", "The commit from Git"]);
		assert!(page.offers.iter().map(|offer| offer.fix).eq([Fix::Keep(1)]));
	}

	#[test]
	fn look_back_test_heading_leads_to_what_a_fetch_did_and_leave_it_stays_so_in_the_next_window() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_rewritten(true);
		{
			let mut app = TestAppContext::single();
			let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
			shown.click("feature was rewritten", Modifiers::none());
			shown.place("card 1");
			shown.cx.simulate_keystrokes("escape");
			shown.until("closed", |shown| shown.repair_view().is_none().then_some(()));
			shown.click("feature was rewritten", Modifiers::none());
			shown.cx.run_until_parked();
			shown.place("Rebase 2 Changes");
			shown.cx.simulate_keystrokes("enter");
			shown.until("solved", |shown| shown.repair_view().is_none().then_some(()));
			shown.until("gone", |shown| shown.cx.debug_bounds("feature was rewritten").is_none().then_some(()));
			// an undo brings the question back with the changes
			sandbox.jj(&folder, &["undo"]);
			sandbox.jj(&folder, &["undo"]);
			shown.main.update_in(shown.cx, |main, _, cx| {
				main.session().expect("open").update(cx, |session, cx| session.refresh(cx));
			});
			shown.click("feature was rewritten", Modifiers::none());
			shown.place("card 1");
			shown.click("leave it", Modifiers::none());
			shown.until("left alone", |shown| shown.repair_view().is_none().then_some(()));
			shown.until("left", |shown| shown.cx.debug_bounds("feature was rewritten").is_none().then_some(()));
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Workspaces clone");
		shown.until("looked", |shown| shown.session(|session| session.has_looked_back()).then_some(()));
		assert_eq!(shown.session(|session| session.left_behind().to_vec()), []);
	}
}
