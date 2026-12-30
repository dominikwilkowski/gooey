use {
	crate::{
		app::{App, Reached},
		words::Words,
		world::{Failure, Hash, Outcome, Picture, Place, World},
	},
	std::{
		fmt::{self, Display, Formatter, Write},
		fs,
	},
};

/// what somebody does with the app, from the first click to the undo
/// the harness does it, undoes it, calls it off, and breaks it in every way that it knows
pub struct Journey {
	pub name: &'static str,
	/// a program that not every mac has, without which the journey is left out
	pub needs: Option<&'static str>,
	/// makes the repositories that it starts from
	pub start: fn(&Place) -> Outcome,
	/// what is done in the app before the first click that counts, and goes back together with the rest
	pub first: fn(&mut App) -> Outcome,
	/// everything before the last click, in steps that each may end with a dialog, which the harness then cancels
	pub ask: &'static [fn(&mut App) -> Outcome],
	/// what the last dialog has to say
	pub warns: &'static [&'static str],
	/// the last click, after which the app does something
	pub go: fn(&mut App) -> Outcome<Reached>,
	/// the same thing in a terminal, which must leave the same behind
	pub by_hand: fn(&Place) -> Outcome,
	/// the first part of the same thing alone, for what has no undo and takes several commands of git, where a kill
	/// in between leaves what a terminal closed at that moment would, which is a known limit
	pub halfway: Option<fn(&Place) -> Outcome>,
	/// words in the names of things that can't be the same as in a terminal, such as a stash with the time in its words
	pub differs: &'static [&'static str],
	pub undo: Undo,
	/// goes to where the way back is offered, where that is not in the menu bar
	pub way: fn(&mut App) -> Outcome,
	/// how often undo is pressed until everything is back
	pub undos: usize,
	/// whether abort is the way back for as long as git waits with it, for something that stops in a conflict
	pub aborts: bool,
	/// whether it takes commits off their branch, where only the undo has to bring back one that came from a terminal
	pub rewrites: bool,
	/// the names of what goes for good, which the last dialog warns of
	pub loses: &'static [&'static str],
	/// words in the names of what git may leave behind when the app is killed, which is a known limit
	pub leaves: &'static [&'static str],
	/// a hook of git that can say no to it
	pub hook: Option<&'static str>,
	pub race: Option<Race>,
	/// whether it goes the same way once more in a repository with SHA-256
	pub sha256: bool,
	/// what somebody does in a terminal while the last dialog is open
	pub outside: fn(&Place) -> Outcome,
	/// whether the app ends on its own words about git not being able to do this
	pub is_refused: bool,
}

/// what somebody else does to the remote, or to a file, before the last click
pub struct Race {
	pub run: fn(&Place) -> Outcome,
	/// the name of what they made in the picture, which the answer must leave alone
	pub made: &'static str,
	/// how the app says no
	pub says: &'static str,
}

/// what is left to bring back
pub enum Undo {
	/// everything is as it was at the start, except for things with one of these words in their names
	Back(&'static [&'static str]),
	/// the same, but only until the app quits
	UntilQuit(&'static [&'static str]),
	/// there is nothing in the app that takes it back
	Never,
}

/// what a step of a journey found, with a few words for the line it gets
type Found = Outcome<String>;

impl Journey {
	/// a journey that does nothing, for the parts that another one doesn't name
	pub const PLAIN: Self = Self {
		name: "",
		needs: None,
		start: |_| Ok(()),
		first: |_| Ok(()),
		ask: &[],
		warns: &[],
		go: |_| Ok(Reached::Rest),
		by_hand: |_| Ok(()),
		halfway: None,
		differs: &[],
		undo: Undo::Back(&[]),
		way: |_| Ok(()),
		undos: 1,
		aborts: false,
		rewrites: false,
		loses: &[],
		leaves: &[],
		hook: None,
		race: None,
		sha256: false,
		outside: Self::COMMITS_AND_WRITES,
		is_refused: false,
	};

	/// a commit of its own, and a file that git is never told of
	const COMMITS_AND_WRITES: fn(&Place) -> Outcome = |place| {
		place.write("outside.txt", "written in a terminal\n")?;
		place.git("add outside.txt")?;
		place.git("commit --quiet --no-verify --message=outside --only -- outside.txt")?;
		Self::WRITES(place)
	};
	/// only the file, for where git takes no commit of single files because it waits with something
	pub const WRITES: fn(&Place) -> Outcome = |place| place.write("notes.txt", "never told git about it\n");

	/// far more points than any action has, so that a mistake of the harness ends
	const POINTS: usize = 400;

	/// goes through the journey in every way, and says for each step how it went
	pub fn travel(&self, hash: Hash) -> Vec<(&'static str, Found)> {
		if let Some(Err(missing)) = self.needs.map(World::installed) {
			return vec![("left out", Ok(missing.0))];
		}
		let world = match self.world(hash) {
			Ok(world) => world,
			Err(failure) => return vec![("start", Err(failure))],
		};
		let mut steps = vec![("do and undo", self.done_and_undone(&world))];
		steps.push(("outside change", self.changed_outside(&world)));
		if let Some(hook) = self.hook {
			steps.push(("failing hook", self.stopped_by(hook, &world)));
		}
		if let Some(race) = &self.race {
			steps.push(("race", self.raced(race, &world)));
		}
		steps.push(("killed", self.killed(&world)));
		if !matches!(self.undo, Undo::Never) && !self.is_refused {
			steps.push(("killed in the undo", self.killed_in_the_undo(&world)));
		}
		steps
	}

	fn world(&self, hash: Hash) -> Outcome<World> {
		let world = World::new(&self.title(hash), hash)?;
		(self.start)(&world.start())?;
		match hash == Hash::Sha256 && world.start().head()?.len() != 64 {
			true => Failure::because("the repository doesn't have SHA-256"),
			false => Ok(world),
		}
	}

	/// what it is called in a repository with these names of commits
	pub fn title(&self, hash: Hash) -> String {
		match hash {
			Hash::Sha1 => String::from(self.name),
			Hash::Sha256 => format!("{} with SHA-256", self.name),
		}
	}

	/// what stays after an undo
	fn stays(&self) -> &[&str] {
		match self.undo {
			Undo::Back(stays) | Undo::UntilQuit(stays) => stays,
			Undo::Never => &[],
		}
	}

	fn ask_all(&self, app: &mut App) -> Outcome {
		self.ask.iter().try_for_each(|ask| ask(app))
	}

	/// everything up to the last click
	fn prepare(&self, app: &mut App) -> Outcome {
		(self.first)(app)?;
		self.ask_all(app)
	}

	/// what the app offers to take it back, in the words of the button or the item
	fn way_back(&self, app: &App) -> Option<String> {
		match self.aborts && app.waits() {
			true => Some(String::from(Words::ABORT)),
			false => app.undo().map(String::from),
		}
	}

	/// presses abort, and calls it off once where it asks, which has to change nothing
	fn aborted(app: &mut App) -> Outcome<Reached> {
		let reached = app.click(Words::ABORT)?;
		if reached == Reached::Stop || app.dialog().is_none() {
			return Ok(reached);
		}
		Words::LOSES.iter().try_for_each(|words| app.must_ask(words))?;
		let staged = ["diff", "--cached", "--name-only", "HEAD"];
		let staged = app.place.ask(&app.place.repo(), &staged)?;
		String::from_utf8_lossy(&staged).lines().try_for_each(|name| app.must_ask(name))?;
		let before = app.place.picture()?;
		app.cancel()?;
		let is = app.place.picture()?;
		app.shown(is.must_be(&before, "calling off an abort should change nothing"))?;
		app.click(Words::ABORT)?;
		app.click(Words::ABORTS)
	}

	/// what commands in a terminal leave behind
	fn left_by(&self, by_hand: fn(&Place) -> Outcome, world: &World) -> Outcome<Picture> {
		let twin = world.fresh()?;
		by_hand(&twin)?;
		Ok(twin.picture()?.without(self.differs))
	}

	/// takes the action back, which takes one undo for each part that the app wrote down of its own
	/// what comes after one that the app refuses is pressed too, because only the end says what is left
	fn undone(&self, app: &mut App) -> Outcome<Undone> {
		let mut undone = Undone { reached: Reached::Rest, count: 0, was_refused: false };
		while let Some(item) = self.way_back(app) {
			undone.count += 1;
			undone.reached = match item == Words::ABORT {
				true => Self::aborted(app)?,
				false => app.take_back(&item)?,
			};
			if undone.reached == Reached::Stop {
				return Ok(undone);
			}
			undone.was_refused |= app.says_it_stays();
			// it stays where the undo refused and can be tried again
			if self.way_back(app).as_ref() == Some(&item) {
				break;
			}
		}
		match undone.count {
			0 => app.lost("there is nothing to undo"),
			_ => Ok(undone),
		}
	}

	fn done_and_undone(&self, world: &World) -> Found {
		let wanted = self.left_by(self.by_hand, world)?;
		let place = world.fresh()?;
		let start = place.picture()?;
		let mut app = App::open(&place)?;
		let must_be = |app: &App, wanted: &Picture, what: &str| app.shown(place.picture()?.must_be(wanted, what));
		must_be(&app, &start, "opening it should change nothing")?;
		(self.first)(&mut app)?;
		let before = place.picture()?;
		let mut words = String::new();
		for count in 1..=self.ask.len() {
			self.ask[..count].iter().try_for_each(|ask| ask(&mut app))?;
			if let Some(dialog) = app.dialog() {
				write!(words, "“{dialog}” cancelled, ")?;
				app.cancel()?;
				must_be(&app, &before, "cancel should change nothing")?;
			}
		}
		self.ask_all(&mut app)?;
		self.warns.iter().try_for_each(|words| app.must_ask(words))?;
		(self.go)(&mut app)?;
		let is = place.picture()?.without(self.differs);
		app.shown(is.must_be(&wanted, "it should be as git leaves it"))?;
		if self.is_refused {
			app.must_say(Words::REFUSED)?;
			app.cancel()?;
			return Ok(words + "refused as git does");
		}
		if let Some(dialog) = app.dialog() {
			return app.lost(format!("“{dialog}” is still open"));
		}
		words += "done as git does";
		if !matches!(self.undo, Undo::Never) {
			let stays = self.stays();
			let item = self.way_back(&app).unwrap_or_default();
			if item == Words::UNDO && app.can_choose(&item) {
				return app.lost("the undo doesn't say what it takes back");
			}
			let count = self.undone(&mut app)?.count;
			let is = place.picture()?.without(stays);
			app.shown(is.must_be(&start.without(stays), "undo should bring everything back"))?;
			if count != self.undos {
				return app.lost(format!("it took {count} times undo, not {}", self.undos));
			}
			write!(words, ", “{item}” brought it back")?;
			if count > 1 {
				write!(words, " with {} more after it", count - 1)?;
			}
		} else if let Some(item) = app.undo() {
			return app.lost(format!("“{item}” is offered for something that has no undo"));
		}
		Ok(words)
	}

	/// somebody commits something and writes a file in a terminal while the dialog is open
	fn changed_outside(&self, world: &World) -> Found {
		let twin = world.fresh()?;
		(self.outside)(&twin)?;
		let alone = twin.picture()?.without(self.stays());
		let done = self.left_by(self.by_hand, world)?;
		let place = world.fresh()?;
		let mut app = App::open(&place)?;
		self.prepare(&mut app)?;
		let head = place.head()?;
		(self.outside)(&place)?;
		let commit = Some(place.head()?).filter(|commit| *commit != head);
		let before = place.picture()?;
		(self.go)(&mut app)?;
		let mut words = String::from(match app.dialog() {
			Some(_) => "answered with a dialog",
			None => "done",
		});
		let on_branch = commit.as_deref().filter(|_| !self.rewrites);
		self.nothing_lost(&app, &before, &done, on_branch)?;
		let was_refused = app.says_it_stays();
		if app.dialog().is_some() {
			app.cancel()?;
		}
		(self.way)(&mut app)?;
		if self.way_back(&app).is_some() {
			let undone = self.undone(&mut app)?;
			let is_back = place.picture()?.without(self.stays()) == alone;
			words += match is_back {
				true => ", undone to right after the change",
				false if was_refused || undone.was_refused => ", the undo said that it can't",
				false => return app.lost("the undo did not bring it back and said nothing"),
			};
		} else if !matches!(self.undo, Undo::Never) && !was_refused {
			let is = place.picture()?.without(self.stays());
			let before = before.without(self.stays());
			app.shown(is.must_be(&before, "no undo is offered for what it did"))?;
			words += ", and nothing changed";
		}
		self.nothing_lost(&app, &before, &done, commit.as_deref())?;
		// a change that somebody makes is noticed without a click, at the latest when i come back to the app
		place.write("later.txt", "written later\n")?;
		// the worktree beside it or the submodule in it may be the one that is open
		for other in ["tree", "repo/sub"] {
			let other = place.root.join(other);
			if other.is_dir() {
				fs::write(other.join("later.txt"), "written later\n")?;
			}
		}
		// a window of its own, such as the one with the settings, may be in front
		if !app.can_choose(Words::SHOW_WORKING_COPY) {
			app.key("cmd-w")?;
		}
		app.come_back()?;
		app.choose(Words::SHOW_WORKING_COPY)?;
		// the list of repositories may be on screen, with none of them open
		if app.thing(Words::WORKING_COPY).is_ok() {
			app.must_say("later.txt")?;
		}
		Ok(words)
	}

	/// what is gone without a word of the last dialog about it
	fn lost(&self, place: &Place, before: &Picture, done: Option<&Picture>) -> Outcome<Vec<String>> {
		let mut lost = place.lost(before, done)?;
		lost.retain(|name| !self.loses.contains(&&name[..]));
		Ok(lost)
	}

	/// everything of a picture is still somewhere, and a commit from a terminal is still on a branch or below what is
	/// checked out
	fn nothing_lost(&self, app: &App, before: &Picture, done: &Picture, commit: Option<&str>) -> Outcome {
		let lost = self.lost(app.place, before, Some(done))?;
		if !lost.is_empty() {
			return app.lost(format!("lost: {}", lost.join(", ")));
		}
		let Some(commit) = commit else {
			return Ok(());
		};
		let options = ["for-each-ref", "--contains", commit, "--format=%(refname)"];
		let names = app.place.ask(&app.place.repo(), &options)?;
		let names = String::from_utf8_lossy(&names);
		let below_head = ["merge-base", "--is-ancestor", commit, "HEAD"];
		let is_checked_out = app.place.ask(&app.place.repo(), &below_head).is_ok();
		match is_checked_out || names.lines().any(|name| !name.starts_with("refs/gooey/")) {
			true => Ok(()),
			false => app.lost("the commit from the terminal is on no branch anymore"),
		}
	}

	fn stopped_by(&self, hook: &str, world: &World) -> Found {
		let twin = world.fresh()?;
		twin.fail_hook(hook)?;
		if (self.by_hand)(&twin).is_ok() {
			return Failure::because(format!("git doesn't run {hook} for this"));
		}
		let wanted = twin.picture()?;
		let place = world.fresh()?;
		place.fail_hook(hook)?;
		let start = place.picture()?;
		let mut app = App::open(&place)?;
		self.prepare(&mut app)?;
		(self.go)(&mut app)?;
		app.must_say("the hook says no")?;
		let is = place.picture()?;
		app.shown(is.must_be(&wanted, "it should be as git leaves it"))?;
		if app.dialog().is_some() {
			app.cancel()?;
		}
		// what waits for its end is git's to end, by a commit or an abort, and the app has no undo for it
		if !self.aborts && is.0.keys().any(|name| name.contains("waits MERGE_HEAD")) {
			return Ok(format!("{hook} said no, and the merge waits as it does in git"));
		}
		if is.without(self.stays()) != start.without(self.stays()) {
			self.undone(&mut app)?;
			let is = place.picture()?.without(self.stays());
			app.shown(is.must_be(&start.without(self.stays()), "undo should bring it back"))?;
			return Ok(format!("{hook} said no, and the way back brought it back"));
		}
		Ok(format!("{hook} said no, and nothing changed"))
	}

	/// the remote moves on while the dialog is open, so what the dialog said doesn't hold anymore
	fn raced(&self, race: &Race, world: &World) -> Found {
		let place = world.fresh()?;
		let mut app = App::open(&place)?;
		self.prepare(&mut app)?;
		(race.run)(&place)?;
		let before = place.picture()?;
		(self.go)(&mut app)?;
		app.must_say(race.says)?;
		let Some(made) = before.0.get(race.made) else {
			return app.lost(format!("nobody made {}", race.made));
		};
		match place.picture()?.0.get(race.made) == Some(made) {
			true => Ok(String::from("refused, and what they made is still there")),
			false => app.lost(format!("{} is gone", race.made)),
		}
	}

	fn killed(&self, world: &World) -> Found {
		self.killed_everywhere(world, |app| self.prepare(app), |app| (self.go)(app))
	}

	fn killed_in_the_undo(&self, world: &World) -> Found {
		self.killed_everywhere(
			world,
			|app| {
				self.prepare(app)?;
				(self.go)(app)?;
				Ok(())
			},
			|app| self.undone(app).map(|undone| undone.reached),
		)
	}

	/// kills the app at every point of an action, one after the other, and looks at what the next start makes of it
	fn killed_everywhere(
		&self,
		world: &World,
		before: impl Fn(&mut App) -> Outcome,
		act: impl Fn(&mut App) -> Outcome<Reached>,
	) -> Found {
		let done = self.left_by(self.by_hand, world)?;
		let halfway = self.halfway.map(|by_hand| self.left_by(by_hand, world));
		let halfway = halfway.transpose()?;
		let mut ends = Ends::default();
		for point in 1..=Self::POINTS {
			let place = world.fresh()?;
			let start = place.picture()?;
			let mut app = App::open(&place)?;
			before(&mut app)?;
			world.stop_at(point)?;
			let reached = act(&mut app)?;
			app.kill();
			let last = world.last_point();
			world.never_stop()?;
			let failed = |words: String| Failure(format!("killed {last} (point {point}): {words}"));
			let told = ends.told;
			self.recovers(&place, &start, &done, halfway.as_ref(), &mut ends).map_err(|failure| failed(failure.0))?;
			if ends.told > told {
				let lost = self.lost(&place, &start, Some(&done))?;
				if !lost.is_empty() {
					return Err(failed(format!("it can't be undone, and lost: {}", lost.join(", "))));
				}
				if reached == Reached::Rest && matches!(self.undo, Undo::Back(_)) {
					return Failure::because("the undo of what was done did not survive the end of the app");
				}
			}
			if reached == Reached::Rest {
				return Ok(match point {
					1 => format!("nothing to stop it at, only killed after it, {ends}"),
					_ => format!("{} points, {ends}", point - 1),
				});
			}
		}
		Failure::because("the action has no end")
	}

	/// starts the app again, which must bring everything back or say that it can't
	fn recovers(
		&self,
		place: &Place,
		start: &Picture,
		done: &Picture,
		halfway: Option<&Picture>,
		ends: &mut Ends,
	) -> Outcome {
		let mut app = App::open(place)?;
		let lost = self.lost(place, start, None)?;
		if !lost.is_empty() {
			return app.lost(format!("lost: {}", lost.join(", ")));
		}
		let is_start = |picture: &Picture| picture.without(self.stays()) == start.without(self.stays());
		let found = place.picture()?.without(self.leaves);
		(self.way)(&mut app)?;
		if self.way_back(&app).is_some() {
			let undone = self.undone(&mut app)?;
			let lost = self.lost(place, start, None)?;
			if !lost.is_empty() {
				return app.lost(format!("the undo lost: {}", lost.join(", ")));
			}
			let is = place.picture()?.without(self.leaves);
			if is_start(&is) {
				match (is_start(&found), undone.was_refused) {
					(true, false) => ends.untouched += 1,
					(true, true) => ends.told_late += 1,
					(false, _) => ends.undone += 1,
				}
			} else if undone.was_refused {
				ends.told += 1;
			} else {
				let is = is.without(self.stays());
				let start = start.without(self.stays());
				return app.shown(is.must_be(&start, "undo should bring it back or say something"));
			}
		} else if is_start(&found) {
			ends.untouched += 1;
		} else if app.says_it_stays() {
			ends.told += 1;
		} else if !matches!(self.undo, Undo::Back(_)) && found.without(self.differs) == *done {
			ends.done += 1;
		} else if matches!(self.undo, Undo::Never) && halfway == Some(&found.without(self.differs)) {
			ends.halfway += 1;
		} else {
			let start = start.without(self.stays());
			let is = found.without(self.stays());
			return app.shown(is.must_be(&start, "there is no undo and no word about it"));
		}
		Ok(())
	}
}

/// how it went to press undo until there was nothing left
struct Undone {
	reached: Reached,
	count: usize,
	/// whether the app said of one of them that it can't be undone
	was_refused: bool,
}

/// how often the start after a kill found what
#[derive(Default)]
struct Ends {
	undone: usize,
	untouched: usize,
	told: usize,
	/// an undo that was offered although all was back already, and that said it can't be done
	told_late: usize,
	done: usize,
	halfway: usize,
}

impl Display for Ends {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let Self { undone, untouched, told, told_late, done, halfway } = self;
		write!(
			formatter,
			"{undone} times undone, {untouched} times all was as at the start, {told} times the app said that \
			it can't be undone"
		)?;
		if *told_late > 0 {
			write!(formatter, ", {told_late} times it said so although all was back")?;
		}
		if *done > 0 {
			write!(formatter, ", {done} times it was done")?;
		}
		if *halfway > 0 {
			write!(formatter, ", {halfway} times it was done in part")?;
		}
		Ok(())
	}
}
