use {
	super::{
		commit_menu::{Chosen, CommitMenu},
		dragged::{DropPlace, Held, HeldLabel, Target},
		push_view::PushWanted,
		question::Question,
		screen::Topic,
		session::Session,
		sidebar::{BranchKind, BranchRow},
	},
	crate::{
		jj::{self, Dropped, Landing, Moved, Naming, Place, Way},
		vcs::{Commit, Failure, Immutable, References, Tool},
	},
	gpui::{App, Context, Modifiers, SharedString, Task, WeakEntity, Window},
	gpui_kit_assets::IconName,
	std::{ffi::OsString, time::Duration},
};

/// a change or a bookmark of jj as its row stands for it, which stays the same while the list is read anew
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spot {
	/// how the words beside the pointer call it
	name: String,
	place: Place,
	/// why jj refuses to change it, in words
	immutable: Option<String>,
	is_root: bool,
	is_hidden: bool,
	/// whether it is a bookmark that stands at several places
	is_torn: bool,
}

impl Spot {
	pub fn of_commit(commit: &Commit, references: Option<&References>) -> Option<Self> {
		let revision = commit.revision.as_ref()?;
		let trunk = references.and_then(References::trunk);
		// the trunk is known by its name, and any other change by its id
		let trunk_here = trunk.filter(|trunk| {
			let mut mine = references.into_iter().flat_map(|references| &references.branches);
			mine.any(|mine| mine.name == *trunk && mine.commit == commit.hash && mine.also_at.is_none())
		});
		Some(Self {
			name: trunk_here.map_or_else(|| revision.change.short().to_string(), String::from),
			place: Place { target: CommitMenu::of_change(commit).0, commit: commit.hash.clone() },
			immutable: revision.immutable.map(|immutable: Immutable| immutable.reason(trunk)),
			is_root: revision.change.is_root(),
			is_hidden: revision.is_hidden,
			is_torn: false,
		})
	}

	/// only a bookmark is one, here or on a remote
	pub fn of_row(row: &BranchRow, references: &References) -> Option<Self> {
		let (commit, immutable, is_torn) = match &row.kind {
			BranchKind::Local(name) => {
				let mine = references.branches.iter().find(|mine| mine.name == *name)?;
				(&mine.commit, mine.immutable, mine.also_at.is_some())
			}
			BranchKind::Remote => {
				let name = row.short()?;
				let there = references.remote_branches.iter().find(|there| there.name == name)?;
				(&there.commit, there.immutable, false)
			}
			_ => return None,
		};
		Some(Self {
			name: Tool::Jj.short_name(&row.reference),
			place: Place { target: jj::Target::named(&row.reference, references)?, commit: commit.clone() },
			immutable: immutable.map(|immutable| immutable.reason(references.trunk())),
			is_root: false,
			is_hidden: false,
			is_torn,
		})
	}

	/// whether both stand for the same, also where its commit was written anew in between
	pub fn is(&self, other: &Self) -> bool {
		self.place.target == other.place.target
	}

	fn is_bookmark(&self) -> bool {
		matches!(self.place.target, jj::Target::Bookmark(_) | jj::Target::RemoteBookmark { .. })
	}

	/// why nothing at all can be done with it
	fn blocks(&self) -> Option<String> {
		match self {
			Self { is_hidden: true, .. } => Some(format!("{} was rewritten or abandoned", self.name)),
			Self { is_torn: true, .. } => Some(format!("{} is in conflict", self.name)),
			_ => None,
		}
	}
}

/// what is held of jj, with the repository that it is from
#[derive(Clone, Debug)]
pub struct Carried {
	pub spot: Spot,
	pub session: WeakEntity<Session>,
}

/// what a drop at some place is about, before jj was asked what would come of it
#[derive(Debug, PartialEq)]
enum Meant {
	/// it has no business there
	Nothing,
	/// it can't be done, for this reason
	Not(String),
	/// the push screen opens with this bookmark and this remote
	Push(OsString, OsString),
	Do {
		dropped: Dropped,
		/// whether i hold the keys that let immutable changes move
		forces: bool,
	},
}

/// the words beside the pointer
struct Words {
	does: Option<&'static str>,
	/// what it is done with
	title: String,
	hint: Option<String>,
	/// whether a drop does what they say
	fits: bool,
}

/// what jj said about the place that the pointer is over
pub struct Look {
	dropped: Dropped,
	/// the state of the repository that was asked about
	operation: Option<String>,
	landing: Option<Result<Landing, Failure>>,
	/// whether that takes so long that the words have to say so
	is_slow: bool,
	/// jj is stopped once the pointer is over something else
	_asking: [Task<()>; 2],
}

impl Look {
	/// how long the last words stay while jj is asked
	const PATIENCE: Duration = Duration::from_millis(400);
}

impl Carried {
	fn meant(&self, target: &Target, keys: Modifiers) -> Meant {
		let held = &self.spot;
		let onto = match target {
			Target::Spot(onto) => onto,
			Target::Row(BranchRow { kind: BranchKind::Server(remote), .. }) => {
				return match &held.place.target {
					jj::Target::Bookmark(_) if held.is_torn => Meant::Not(format!("{} is in conflict", held.name)),
					jj::Target::Bookmark(name) => Meant::Push(name.clone(), remote.clone()),
					_ => Meant::Nothing,
				};
			}
			_ => return Meant::Nothing,
		};
		if held.is(onto) {
			return Meant::Nothing;
		}
		let is_mine = matches!(held.place.target, jj::Target::Bookmark(_));
		let moves_bookmark = is_mine && !onto.is_bookmark();
		// a move is one way out of a conflict
		let blocks = held.blocks().filter(|_| !moves_bookmark).or_else(|| onto.blocks());
		if let Some(reason) = blocks {
			return Meant::Not(reason);
		}
		if held.is_root {
			return Meant::Not(String::from("The root change can't be moved"));
		}
		let forces = keys.alt && keys.shift && !held.is_bookmark();
		let way = match (moves_bookmark, keys.alt && !forces) {
			(true, _) => Way::Move,
			(false, true) => Way::Merge,
			(false, false) if held.is_bookmark() && !is_mine => {
				return Meant::Not(String::from("It's on a remote. Hold Option to merge it instead"));
			}
			(false, false) => Way::Rebase,
		};
		Meant::Do { dropped: Dropped { way, held: held.place.clone(), onto: onto.place.clone() }, forces }
	}

	/// the same for the repository as it is right now
	fn meant_at(&self, place: &DropPlace, cx: &App) -> Meant {
		let is_busy = self.session.read_with(cx, |session, _| session.is_busy()).unwrap_or(true);
		// another repository can have come into the window since
		if place.session != self.session {
			return Meant::Nothing;
		}
		match self.meant(&place.target, DropPlace::keys(cx)) {
			Meant::Push(..) | Meant::Do { .. } if is_busy => Meant::Not(String::from("Something is still running")),
			meant => meant,
		}
	}

	fn icon(&self) -> IconName {
		if self.spot.is_bookmark() { IconName::Bookmark } else { IconName::Layers }
	}

	fn does(way: Way) -> &'static str {
		match way {
			Way::Rebase => "Rebase",
			Way::Merge => "Merge",
			Way::Move => "Move",
		}
	}

	/// what a drop onto `onto` does, by what jj said, and until it did only what the keys stand for
	fn words(&self, dropped: &Dropped, onto: &str, forces: bool, landing: Option<&Result<Landing, Failure>>) -> Words {
		let name = &self.spot.name;
		let not = |reason: String| Words { does: None, title: name.clone(), hint: Some(reason), fits: false };
		let along = match landing {
			None => {
				let title = match dropped.way {
					Way::Rebase => format!("{name} onto {onto}"),
					Way::Merge => format!("{name} and {onto}"),
					Way::Move => format!("{name} to {onto}"),
				};
				let hint = Some(String::from("Asking jj\u{2026}"));
				return Words { does: Some(Self::does(dropped.way)), title, hint, fits: false };
			}
			Some(Err(failure)) => return not(failure.to_string()),
			// a bookmark that stands right at the change
			Some(Ok(Landing::OnTop)) if dropped.held.commit == dropped.onto.commit => {
				return not(String::from("It's there already"));
			}
			Some(Ok(Landing::OnTop)) => return not(format!("{onto} is on top of it")),
			Some(Ok(Landing::Nothing)) if dropped.way == Way::Merge => {
				return not(String::from("One of them has the other already"));
			}
			Some(Ok(Landing::Nothing)) => return not(String::from("It's there already")),
			Some(Ok(Landing::Fits { is_immutable: true, .. })) if !forces => {
				return not(String::from(match self.spot.is_bookmark() {
					true => "Some of its changes are immutable. Hold Option to merge instead",
					false => "It's immutable. Hold Option to merge, or Option and Shift to rebase it anyway",
				}));
			}
			Some(Ok(Landing::Fits { along, .. })) => *along,
			Some(Ok(Landing::Sideways)) => 0,
		};
		let more = match along {
			0 => String::new(),
			along => format!(" and {along} more"),
		};
		let (title, hint) = match (dropped.way, landing) {
			(Way::Rebase, Some(Ok(Landing::Fits { is_immutable: true, .. }))) => {
				(format!("{name}{more} onto {onto}"), "It's immutable. You'll be asked first")
			}
			(Way::Rebase, _) if self.spot.is_bookmark() => {
				(format!("{name}{more} onto {onto}"), "All of its changes. Hold Option to merge instead")
			}
			(Way::Rebase, _) if forces => (format!("{name}{more} onto {onto}"), "Hold Option alone to merge them instead"),
			(Way::Rebase, _) => (format!("{name}{more} onto {onto}"), "Hold Option to merge them instead"),
			(Way::Merge, _) => (format!("{name} and {onto}"), "In a new change on top of both"),
			(Way::Move, Some(Ok(Landing::Sideways))) => {
				(format!("{name} to {onto}"), "It leaves changes behind. You'll be asked first")
			}
			(Way::Move, _) => (format!("{name} to {onto}"), "Only the bookmark moves"),
		};
		Words { does: Some(Self::does(dropped.way)), title, hint: Some(String::from(hint)), fits: true }
	}

	/// does what the words said, after another look at the repository, because that can have changed since the last one
	pub fn drop_on(&self, place: &DropPlace, window: &mut Window, cx: &mut App) {
		// a slip that was faster than the words would do what nobody has read
		if !place.takes(cx) {
			return;
		}
		let (dropped, forces) = match self.meant_at(place, cx) {
			Meant::Do { dropped, forces } => (dropped, forces),
			Meant::Push(bookmark, remote) => {
				let wanted = PushWanted { change: jj::Target::Bookmark(bookmark.clone()), picked: Some((bookmark, remote)) };
				return Chosen::Show(Topic::Push(Some(wanted))).follow(&self.session, window, cx);
			}
			Meant::Nothing | Meant::Not(_) => return,
		};
		let repository = self.session.read_with(cx, |session, _| session.repository.jj().cloned());
		let (Ok(Some(repository)), Target::Spot(onto)) = (repository, place.target.clone()) else {
			return;
		};
		let this = self.clone();
		window
			.spawn(cx, async move |cx| {
				let landing = repository.landing(&dropped).await;
				// the window can be gone by now
				cx.update(|window, cx| match landing {
					Ok(landing) => {
						if let Some(chosen) = this.chosen(dropped, &onto, landing, forces) {
							chosen.follow(&this.session, window, cx);
						}
					}
					Err(failure) => {
						this.session.update(cx, |session, cx| session.report_failure(failure, cx)).ok();
					}
				})
				.ok();
			})
			.detach();
	}

	/// what an entry of a menu would do for the same, and nothing where the words say why it can't be done
	fn chosen(&self, dropped: Dropped, onto: &Spot, landing: Landing, forces: bool) -> Option<Chosen> {
		let act = |action: jj::Action| Some(Chosen::Act(action.into()));
		let ask = |question: Question| Some(Chosen::Ask(Box::new(question)));
		let moved = dropped.moved();
		let Dropped { way, held, onto: Place { target: to, .. } } = dropped;
		let place = format!("\u{201c}{}\u{201d}", onto.name);
		match (way, landing) {
			(_, Landing::OnTop | Landing::Nothing) => None,
			(Way::Rebase, Landing::Fits { is_immutable: false, .. }) => act(jj::Action::Rebase { moved, onto: to }),
			(Way::Rebase, Landing::Fits { along, .. }) => {
				let Moved::Source(moved) = moved else {
					return None;
				};
				let name = format!("\u{201c}{}\u{201d}", self.spot.name);
				let what = match along {
					0 => name,
					1 => format!("{name} and the change on top of it"),
					along => format!("{name} and the {along} changes on top of it"),
				};
				let reason = self.spot.immutable.as_deref().unwrap_or("Immutable by now");
				forces.then(|| Question::rebase_immutable(moved, Some((to, &place)), &what, reason)).and_then(ask)
			}
			(Way::Merge, _) => act(jj::Action::Merge { onto: to, other: held.target }),
			(Way::Rebase | Way::Move, landing) => {
				let jj::Target::Bookmark(name) = held.target else {
					return None;
				};
				match landing {
					Landing::Sideways => ask(Question::move_bookmark(&name, to, &place)),
					_ => act(jj::Action::Name(Naming::Move { name, to, anyway: false })),
				}
			}
		}
	}
}

impl Held {
	/// what a drop of something of jj does where the pointer is, or why it does nothing, and jj is asked about it
	/// whenever that is another place, another key or another state of the repository than the last time
	pub(super) fn words_in_jj(&mut self, carried: &Carried, window: &mut Window, cx: &mut Context<Self>) -> HeldLabel {
		let over = DropPlace::take_over(cx);
		let meant = over.as_ref().map_or(Meant::Nothing, |over| carried.meant_at(over, cx));
		let icon = match &meant {
			Meant::Do { dropped: Dropped { way: Way::Merge, .. }, .. } => IconName::GitMerge,
			Meant::Push(..) => IconName::ArrowUpFromLine,
			_ => carried.icon(),
		};
		let name = &carried.spot.name;
		let words = match meant {
			Meant::Nothing => Words { does: None, title: name.clone(), hint: None, fits: false },
			Meant::Not(reason) => Words { does: None, title: name.clone(), hint: Some(reason), fits: false },
			Meant::Push(_, remote) => Words {
				does: Some("Push"),
				title: format!("{name} to {}", remote.display()),
				hint: Some(String::from("You'll see what goes out first")),
				fits: true,
			},
			Meant::Do { dropped, forces } => {
				let onto = match over.as_ref().map(|over| &over.target) {
					Some(Target::Spot(onto)) => onto.name.as_str(),
					_ => "",
				};
				self.look_at(carried, &dropped, window, cx);
				let look = self.look.as_ref();
				if look.is_some_and(|look| look.landing.is_none() && !look.is_slow) {
					DropPlace::wait(over, window, cx);
					let nothing = HeldLabel { icon: carried.icon(), does: None, name: name.into(), hint: None };
					return self.said.clone().unwrap_or(nothing);
				}
				carried.words(&dropped, onto, forces, look.and_then(|look| look.landing.as_ref()))
			}
		};
		DropPlace::light(over.filter(|_| words.fits), window, cx);
		let label =
			HeldLabel { icon, does: words.does, name: words.title.into(), hint: words.hint.map(SharedString::from) };
		self.said = Some(label.clone());
		label
	}

	fn look_at(&mut self, carried: &Carried, dropped: &Dropped, window: &mut Window, cx: &mut Context<Self>) {
		let now =
			carried.session.read_with(cx, |session, _| Some((session.repository.jj()?.clone(), session.operation.clone())));
		let Ok(Some((repository, operation))) = now else {
			return;
		};
		if self.look.as_ref().is_some_and(|look| look.dropped == *dropped && look.operation == operation) {
			return;
		}
		let asked = dropped.clone();
		let asking = cx.spawn_in(window, async move |this, cx| {
			let landing = repository.landing(&asked).await;
			// let go of by now
			this
				.update_in(cx, |this, window, _| {
					if let Some(look) = &mut this.look {
						look.landing = Some(landing);
					}
					window.refresh();
				})
				.ok();
		});
		let waiting = cx.spawn_in(window, async move |this, cx| {
			cx.background_executor().timer(Look::PATIENCE).await;
			this
				.update_in(cx, |this, window, _| {
					if let Some(look) = &mut this.look {
						look.is_slow = true;
					}
					window.refresh();
				})
				.ok();
		});
		let asked = [asking, waiting];
		self.look = Some(Look { dropped: dropped.clone(), operation, landing: None, is_slow: false, _asking: asked });
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			jj::{Action, Target},
			sandbox::Sandbox,
			ui::{
				dragged::{DropPlace, EdgeScroll},
				main_window::Shown,
			},
		},
		gpui::{
			Modifiers, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput,
			TestAppContext, point, px, size,
		},
		std::path::PathBuf,
	};

	const NONE: Modifiers = Modifiers { control: false, alt: false, shift: false, platform: false, function: false };
	const OPTION: Modifiers = Modifiers { alt: true, ..NONE };
	const BOTH: Modifiers = Modifiers { alt: true, shift: true, ..NONE };

	impl Sandbox {
		/// two lines on top of the trunk that end in `mine` and `other`, with an empty current change beside them
		fn jj_lines(&self) -> PathBuf {
			let (folder, _) = self.jj_clone();
			for subject in ["one", "two"] {
				self.jj_commit(&folder, subject);
			}
			self.jj(&folder, &["bookmark", "create", "mine", "--revision=subject(two)"]);
			self.jj(&folder, &["new", "main"]);
			self.jj_commit(&folder, "side");
			self.jj(&folder, &["bookmark", "create", "other", "--revision=subject(side)"]);
			self.jj(&folder, &["new", "main"]);
			folder
		}
	}

	impl Shown<'_> {
		/// waits for these words beside the pointer, the second line of which can be anything that has to do with them
		fn says(&mut self, title: &str, hint: &str) {
			let (title, hint) = (&*format!("held {title}").leak(), &*format!("hint {hint}").leak());
			self.until(title, |shown| shown.cx.debug_bounds(title));
			if hint != "hint " {
				self.until(hint, |shown| shown.cx.debug_bounds(hint));
			}
		}

		fn is_outlined(&mut self) -> bool {
			self.cx.run_until_parked();
			self.cx.debug_bounds("menu outline").is_some()
		}

		/// what the card says, once it says anything
		fn card_says(&mut self) -> String {
			self.until("a card", |shown| shown.session(|session| Some(session.report.clone()?.ok()?.words)))
		}
	}

	#[test]
	fn words_in_jj_test_last_ones_and_the_light_stay_until_jj_has_answered() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let short = |revset: &str| String::from(&sandbox.jj_change(&folder, revset)[..8]);
		let (one, two, side) = (short("subject(one)"), short("subject(two)"), short("subject(side)"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let rows = ["subject(one)", "subject(two)", "subject(side)"].map(|revset| shown.row_of(&id(revset)));
		let [one_row, two_row, side_row] = rows;
		let leak = |words: String| &*words.leak();
		// one that is further up has it already, whatever the keys are
		shown.carry(one_row, two_row, NONE);
		shown.says(&one, &format!("{two} is on top of it"));
		shown.cx.simulate_modifiers_change(OPTION);
		let too_early = leak(format!("held Merge {one} and {two}"));
		shown.until("the answer", |shown| {
			assert!(shown.cx.debug_bounds(too_early).is_none());
			shown.cx.debug_bounds("hint One of them has the other already")
		});
		shown.drop(two_row, OPTION);
		shown.carry(one_row, side_row, NONE);
		shown.says(&format!("Rebase {one} and 1 more onto {side}"), "Hold Option to merge them instead");
		shown.cx.simulate_modifiers_change(OPTION);
		let before = leak(format!("held Rebase {one} and 1 more onto {side}"));
		shown.until("the other answer", |shown| {
			assert!(shown.cx.update(|_, cx| DropPlace::is_any_lit(cx)));
			let now = shown.cx.debug_bounds("hint In a new change on top of both");
			assert!(now.is_some() || shown.cx.debug_bounds(before).is_some());
			now
		});
	}

	#[test]
	fn drop_on_test_change_goes_onto_another_one_with_what_is_on_top_of_it_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let short = |revset: &str| String::from(&sandbox.jj_change(&folder, revset)[..8]);
		let (one, side) = (short("subject(one)"), short("subject(side)"));
		let before = id("subject(two)");
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let [from, to] = ["subject(one)", "subject(side)"].map(|revset| shown.row_of(&id(revset)));
		shown.carry(from, to, NONE);
		shown.says(&format!("Rebase {one} and 1 more onto {side}"), "Hold Option to merge them instead");
		assert!(shown.is_outlined());
		// the words go with the keys while the pointer rests
		shown.cx.simulate_modifiers_change(OPTION);
		shown.says(&format!("Merge {one} and {side}"), "In a new change on top of both");
		shown.cx.simulate_modifiers_change(NONE);
		// it was written anew in between, and is still the one that is meant
		sandbox.jj(&folder, &["describe", "subject(one)", "--message=one again"]);
		shown.says(&format!("Rebase {one} and 1 more onto {side}"), "Hold Option to merge them instead");
		shown.drop(to, NONE);
		assert_eq!(shown.card_says(), format!("Rebased {one} onto {side}"));
		assert!(!shown.asks());
		assert_eq!(id("subject(two)--"), id("subject(side)"));
		shown.click("undo reported", NONE);
		shown.until("undone", |_| (id("subject(exact:\"one again\")-") == id("main")).then_some(()));
		assert_ne!(id("subject(two)"), before);
	}

	#[test]
	fn drop_on_test_option_makes_a_merge_of_the_two_and_of_nothing_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let short = |revset: &str| String::from(&sandbox.jj_change(&folder, revset)[..8]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let [from, to] = ["subject(two)", "subject(side)"].map(|revset| shown.row_of(&id(revset)));
		let (two, side) = (id("subject(two)"), id("subject(side)"));
		shown.carry(from, to, OPTION);
		// nothing happens before the words say what it would be
		shown.says(
			&format!("Merge {} and {}", short("subject(two)"), short("subject(side)")),
			"In a new change on top of both",
		);
		shown.drop(to, OPTION);
		shown.card_says();
		assert_eq!([id("first_parent(@)"), id("@- ~ first_parent(@)")], [side, two]);
	}

	#[test]
	fn drop_on_test_nothing_happens_outside_or_on_itself_or_after_escape_or_by_a_click_that_slips() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let short = |revset: &str| String::from(&sandbox.jj_change(&folder, revset)[..8]);
		let (one, two) = (short("subject(one)"), short("subject(two)"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let rows = ["subject(one)", "subject(two)", "subject(side)", "main"].map(|revset| shown.row_of(&id(revset)));
		let [one_row, two_row, side_row, main_row] = rows;
		let states = sandbox.jj_states(&folder);
		shown.carry(one_row, one_row, NONE);
		shown.says(&one, "");
		assert!(!shown.is_outlined());
		shown.drop(one_row, NONE);
		for (to, hint) in [(two_row, format!("{two} is on top of it")), (main_row, String::from("It's there already"))] {
			shown.carry(one_row, to, NONE);
			shown.says(&one, &hint);
			assert!(!shown.is_outlined(), "{hint}");
			shown.drop(to, NONE);
		}
		let bookmark = "Bookmarks mine";
		shown.carry(two_row, bookmark, NONE);
		shown.says(&two, "It's there already");
		shown.drop(bookmark, NONE);
		shown.carry(one_row, "toolbar Fetch", NONE);
		shown.says(&one, "");
		shown.drop("toolbar Fetch", NONE);
		shown.carry(one_row, side_row, NONE);
		shown.cx.simulate_keystrokes("escape");
		assert!(!shown.cx.update(|_, cx| cx.has_active_drag()));
		shown.drop(side_row, NONE);
		// a click that slips by two pixels picks the row
		let from = shown.place(two_row);
		let (button, to) = (MouseButton::Left, from + point(px(2.), px(0.)));
		shown.cx.simulate_event(MouseDownEvent { position: from, button, click_count: 1, ..MouseDownEvent::default() });
		shown.cx.simulate_event(MouseMoveEvent { position: to, pressed_button: Some(button), modifiers: NONE });
		assert!(!shown.cx.update(|_, cx| cx.has_active_drag()));
		shown.cx.simulate_event(MouseUpEvent { position: to, button, click_count: 1, ..MouseUpEvent::default() });
		shown.settle();
		let picked = shown.selected_commit();
		assert_eq!(picked.as_deref(), Some(&*id("subject(two)")));
		assert!(!shown.asks());
		assert!(shown.session(|session| session.report.is_none()));
		assert_eq!(sandbox.jj_states(&folder), states);
	}

	#[test]
	fn drop_on_test_immutable_change_moves_only_with_both_keys_and_after_a_yes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		// with one on top that isn't immutable, so that jj lists it
		sandbox.jj(&folder, &["new", "subject(two)"]);
		sandbox.jj_commit(&folder, "top");
		sandbox.jj(&folder, &["new", "main"]);
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=subject(two)"]);
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let short = |revset: &str| String::from(&sandbox.jj_change(&folder, revset)[..8]);
		let (two, side, before) = (short("subject(two)"), short("subject(side)"), id("subject(two)"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let [from, to] = ["subject(two)", "subject(side)"].map(|revset| shown.row_of(&id(revset)));
		shown.carry(from, to, NONE);
		shown.says(&two, "It's immutable. Hold Option to merge, or Option and Shift to rebase it anyway");
		assert!(!shown.is_outlined());
		shown.drop(to, NONE);
		let states = sandbox.jj_states(&folder);
		for answer in ["escape", "yes"] {
			shown.carry(from, to, BOTH);
			shown.says(&format!("Rebase {two} and 1 more onto {side}"), "It's immutable. You'll be asked first");
			shown.drop(to, BOTH);
			shown.until("a question", |shown| shown.asks().then_some(()));
			assert_eq!((sandbox.jj_states(&folder), id("mine")), (states, before.clone()));
			match answer {
				"escape" => shown.cx.simulate_keystrokes("escape"),
				yes => shown.click(yes, NONE),
			}
		}
		assert_eq!(shown.card_says(), format!("Rebased {two} onto {side}"));
		assert_eq!(id("mine-"), id("subject(side)"));
		assert_eq!(id("v1"), before);
		shown.click("undo reported", NONE);
		shown.until("undone", |_| (id("mine") == before).then_some(()));
	}

	#[test]
	fn drop_on_test_bookmark_moves_to_a_change_and_asks_first_where_it_leaves_changes_behind() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let side = String::from(&sandbox.jj_change(&folder, "subject(side)")[..8]);
		let before = id("mine");
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let to = shown.row_of(&id("subject(side)"));
		shown.carry("Bookmarks mine", to, NONE);
		shown.says(&format!("Move mine to {side}"), "It leaves changes behind. You'll be asked first");
		shown.drop(to, NONE);
		shown.until("a question", |shown| shown.asks().then_some(()));
		assert_eq!(id("mine"), before);
		shown.click("yes", NONE);
		assert_eq!(shown.card_says(), format!("Moved bookmark mine to {side}"));
		assert_eq!(id("mine"), id("subject(side)"));
		shown.click("undo reported", NONE);
		shown.until("undone", |_| (id("mine") == before).then_some(()));
	}

	#[test]
	fn drop_on_test_bookmark_goes_onto_another_one_with_its_branch_and_to_a_remote_by_the_push_screen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let states = sandbox.jj_states(&folder);
		shown.carry("Bookmarks mine", "Remotes origin", NONE);
		shown.says("Push mine to origin", "You'll see what goes out first");
		shown.drop("Remotes origin", NONE);
		assert_eq!(shown.pushes(), ["mine", "origin"]);
		assert_eq!(sandbox.jj_states(&folder), states);
		shown.click("Workspace History", NONE);
		shown.carry("Bookmarks mine", "Bookmarks other", NONE);
		shown.says("Rebase mine and 1 more onto other", "All of its changes. Hold Option to merge instead");
		shown.drop("Bookmarks other", NONE);
		shown.card_says();
		assert_eq!(id("mine--"), id("other"));
	}

	#[test]
	fn follow_test_history_scrolls_while_a_change_is_held_at_its_edge() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1100.), px(320.)));
		let rows = ["@", "subject(side)"].map(|revset| shown.row_of(&sandbox.jj_id(&folder, revset)));
		let [from, to] = rows;
		shown.carry(from, to, NONE);
		let before = shown.place(to);
		let low = point(before.x, px(318.));
		shown.cx.simulate_event(MouseMoveEvent { position: low, pressed_button: Some(MouseButton::Left), modifiers: NONE });
		for _ in 0..3 {
			shown.cx.executor().advance_clock(EdgeScroll::PAUSE);
			shown.cx.run_until_parked();
		}
		assert!(shown.place(to).y < before.y);
		shown.cx.simulate_keystrokes("escape");
	}

	#[test]
	fn drop_on_test_nothing_can_be_dropped_while_something_runs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let one = String::from(&sandbox.jj_change(&folder, "subject(one)")[..8]);
		let before = id("subject(one)-");
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let [from, to] = ["subject(one)", "subject(side)"].map(|revset| shown.row_of(&id(revset)));
		let goes_on = shown.holds_up(Action::New(Target::Latest));
		shown.carry(from, to, NONE);
		shown.says(&one, "Something is still running");
		assert!(!shown.is_outlined());
		shown.drop(to, NONE);
		goes_on.try_send(Ok(())).expect("it waits");
		shown.settle();
		assert_eq!(id("subject(one)-"), before);
	}

	#[test]
	fn drop_on_test_key_that_goes_down_with_the_drop_makes_nothing_that_no_words_told_of() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let [from, to] = ["subject(two)", "subject(side)"].map(|revset| shown.row_of(&id(revset)));
		let current = id("@");
		shown.carry(from, to, NONE);
		shown.until("the answer", |shown| shown.cx.debug_bounds("hint Hold Option to merge them instead"));
		let position = shown.place(to);
		// both come before the next picture
		shown.cx.update(|window, cx| {
			let keys = ModifiersChangedEvent { modifiers: OPTION, ..ModifiersChangedEvent::default() };
			window.dispatch_event(PlatformInput::ModifiersChanged(keys), cx);
			let up = MouseUpEvent { position, button: MouseButton::Left, click_count: 1, modifiers: OPTION };
			window.dispatch_event(PlatformInput::MouseUp(up), cx);
		});
		shown.settle();
		shown.settle();
		assert_eq!(id("@"), current);
	}
}
