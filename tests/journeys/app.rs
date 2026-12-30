use {
	crate::{
		screen::{Button, Command, Held, Kind, Screen, Thing},
		words::Words,
		world::{Failure, Outcome, Place, World},
	},
	std::{
		env,
		fmt::Display,
		fs::{self, DirEntry, File},
		io::{BufRead, BufReader, Write},
		path::{Path, PathBuf},
		process::{Child, ChildStdin, Stdio},
		sync::mpsc::{self, Receiver, RecvTimeoutError},
		thread,
		time::{Duration, Instant},
	},
};

/// how the app answered
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reached {
	/// it is done and at rest
	Rest,
	/// one of its commands stands still where the test asked for that
	Stop,
}

impl Reached {
	/// goes on only where the app was not stopped, because one that stands still answers nothing
	pub fn then(self, next: impl FnOnce() -> Outcome<Self>) -> Outcome<Self> {
		match self {
			Self::Rest => next(),
			Self::Stop => Ok(Self::Stop),
		}
	}
}

/// the app in a process of its own, with somebody in front of it who reads the screen and clicks
pub struct App<'place> {
	pub place: &'place Place<'place>,
	child: Child,
	input: ChildStdin,
	answers: Receiver<String>,
	errors: PathBuf,
	pub screen: Screen,
}

impl<'place> App<'place> {
	/// says to this very program that it is the app, and in which world
	pub const ROLE: &'static str = "GOOEY_JOURNEYS_APP";

	/// how long something that comes without a click may take on a mac that is busy with builds
	const PATIENCE: Duration = Duration::from_secs(120);

	/// starts the app with the repository of the place
	pub fn open(place: &'place Place<'place>) -> Outcome<Self> {
		Self::start(place, Some(&place.repo()))
	}

	pub fn start(place: &'place Place<'place>, folder: Option<&Path>) -> Outcome<Self> {
		let errors = place.world.run().join("errors");
		let mut child = place
			.world
			.command(&env::current_exe()?)
			.env(Self::ROLE, place.world.root())
			// one thread for files is enough, and makes it possible to wait for everything it was given
			.env("BLOCKING_MAX_THREADS", "1")
			.args(folder)
			.current_dir(&place.root)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(File::create(&errors)?)
			.spawn()?;
		let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
			return Failure::because("the app has no pipes");
		};
		let (sender, answers) = mpsc::channel();
		// ends with the app, whose output it reads
		thread::spawn(move || {
			for line in BufReader::new(output).lines().map_while(Result::ok) {
				if sender.send(line).is_err() {
					break;
				}
			}
		});
		let mut app = Self { place, child, input, answers, errors, screen: Screen::default() };
		app.send(Command::Look)?;
		// the harness makes the folder itself, so only a day that the app wrote shows that it is the right one
		let is_new = |day: DirEntry| {
			let name = day.file_name();
			!name.to_string_lossy().starts_with(World::OLD_DAYS)
		};
		match fs::read_dir(place.world.log())?.flatten().any(is_new) {
			true => Ok(app),
			false => app.lost("the activity log is not where the old days of a test are"),
		}
	}

	/// does something and waits until the app is at rest, or stands still in the middle where the test asked for it
	pub fn send(&mut self, command: Command) -> Outcome<Reached> {
		writeln!(self.input, "{}", serde_json::to_string(&command)?)?;
		loop {
			match self.answers.recv_timeout(Duration::from_millis(5)) {
				Ok(answer) => {
					self.screen = serde_json::from_str(&answer)?;
					break;
				}
				Err(RecvTimeoutError::Timeout) if self.place.world.has_stopped() => {
					return Ok(Reached::Stop);
				}
				Err(RecvTimeoutError::Timeout) => {}
				Err(RecvTimeoutError::Disconnected) => {
					let errors = fs::read_to_string(&self.errors).unwrap_or_default();
					return Failure::because(format!("the app ended by itself: {errors}"));
				}
			}
		}
		if self.screen.says_itself(World::SECRET) {
			return self.lost("a password is on the screen");
		}
		match self.screen.is_settled {
			true => Ok(Reached::Rest),
			false => self.lost("the app did not come to rest"),
		}
	}

	/// lets a hook that stood still go on, and the app with it
	pub fn let_go(&mut self) -> Outcome<Reached> {
		self.place.world.let_go()?;
		self.send(Command::Look)
	}

	/// waits until the app has quit by itself, and starts it again
	pub fn quits(&mut self) -> Outcome<Reached> {
		self.place.world.let_go()?;
		match self.answers.recv_timeout(Self::PATIENCE) {
			Err(RecvTimeoutError::Disconnected) => {
				self.restart()?;
				Ok(Reached::Rest)
			}
			_ => self.lost("the app is still there"),
		}
	}

	/// looks at the screen until something is so there, without a click and without coming back to the app
	pub fn sees(&mut self, what: &str, is_so: impl Fn(&Screen) -> bool) -> Outcome {
		let began = Instant::now();
		while !is_so(&self.screen) {
			if began.elapsed() > Self::PATIENCE {
				return self.lost(format!("the app did not notice by itself: {what}"));
			}
			thread::sleep(Duration::from_millis(50));
			self.send(Command::Look)?;
		}
		Ok(())
	}

	/// ends the app and starts it again
	pub fn restart(&mut self) -> Outcome {
		self.restart_with(&self.place.repo())
	}

	pub fn restart_with(&mut self, folder: &Path) -> Outcome {
		self.end();
		*self = Self::start(self.place, Some(folder))?;
		Ok(())
	}

	/// ends the app the way a power cut does
	pub fn kill(mut self) {
		self.end();
	}

	fn end(&mut self) {
		// an app that ended already needs no killing
		self.child.kill().ok();
		self.child.wait().ok();
	}

	/// the one thing in front with these words, of the kinds in their order
	/// a star at the end stands for any words, such as a hash, and `#2` for the second of several such things
	fn find(&self, words: &str, kinds: &[Kind]) -> Outcome<Thing> {
		let numbered = words.rsplit_once('#');
		let numbered = numbered.and_then(|(words, number)| Some((words, number.parse().ok()?)));
		let (wanted, number) = numbered.map_or((words, None), |(words, number)| (words, Some(number)));
		let fits = |thing: &&Thing| match wanted.strip_suffix('*') {
			Some(start) => thing.words.starts_with(start),
			None => thing.words == wanted,
		};
		for kind in kinds {
			let things = self.screen.in_front().filter(|thing| thing.kind == *kind);
			let found = things.filter(fits).collect::<Vec<_>>();
			match (&found[..], number) {
				([], _) => {}
				([thing], None) => return Ok((*thing).clone()),
				(_, None) => {
					return self.lost(format!("{words:?} is there {} times", found.len()));
				}
				(_, Some::<usize>(number)) => {
					if let Some(thing) = found.get(number - 1) {
						return Ok((*thing).clone());
					}
				}
			}
		}
		self.lost(format!("{words:?} is not in front"))
	}

	/// fails with some words and what is on the screen
	pub fn lost<Value>(&self, words: impl Display) -> Outcome<Value> {
		Failure::because(format!("{words}\n{}", self.screen))
	}

	/// the same outcome, with what is on the screen where it is a failure
	pub fn shown<Value>(&self, outcome: Outcome<Value>) -> Outcome<Value> {
		outcome.or_else(|failure| self.lost(failure.0))
	}

	/// something that can be clicked, by its words
	pub fn thing(&self, words: &str) -> Outcome<Thing> {
		let thing = self.find(words, &[Kind::Button, Kind::Box, Kind::Row, Kind::Other, Kind::Words])?;
		match thing.is_off {
			true => self.lost(format!("{words:?} can't be clicked")),
			false => Ok(thing),
		}
	}

	fn press(&mut self, words: &str, button: Button, times: usize, held: Held) -> Outcome<Reached> {
		let at = self.thing(words)?.middle();
		self.send(Command::Click { at, button, times, held })
	}

	pub fn click(&mut self, words: &str) -> Outcome<Reached> {
		self.press(words, Button::Left, 1, Held::default())
	}

	pub fn click_with(&mut self, words: &str, held: Held) -> Outcome<Reached> {
		self.press(words, Button::Left, 1, held)
	}

	pub fn double_click(&mut self, words: &str) -> Outcome<Reached> {
		self.press(words, Button::Left, 2, Held::default())
	}

	/// the box in front of a file, which has no words of its own
	pub fn tick_file(&mut self, file: &str) -> Outcome<Reached> {
		let (_, height) = self.find(file, &[Kind::Row])?.middle();
		let is_its = |thing: &&Thing| {
			let (_, top, _, bottom) = thing.place;
			thing.kind == Kind::Box && (top..bottom).contains(&height)
		};
		let Some(at) = self.screen.in_front().find(is_its).map(Thing::middle) else {
			return self.lost(format!("{file:?} has no box"));
		};
		self.send(Command::Click { at, button: Button::Left, times: 1, held: Held::default() })
	}

	pub fn right_click(&mut self, words: &str) -> Outcome<Reached> {
		self.press(words, Button::Right, 1, Held::default())
	}

	/// an item of the menu that a right click opens
	pub fn choose_on(&mut self, words: &str, item: &str) -> Outcome<Reached> {
		self.right_click(words)?;
		self.click(item)
	}

	/// an item of the menu bar
	pub fn choose(&mut self, item: &str) -> Outcome<Reached> {
		match self.can_choose(item) {
			true => self.send(Command::Choose(String::from(item))),
			false => self.lost(format!("{item:?} can't be chosen in the menu bar")),
		}
	}

	pub fn drag(&mut self, words: &str, onto: &str) -> Outcome<Reached> {
		self.drag_with(words, onto, Held::default())
	}

	pub fn drag_with(&mut self, words: &str, onto: &str, held: Held) -> Outcome<Reached> {
		let (from, to) = (self.thing(words)?.middle(), self.thing(onto)?.middle());
		self.send(Command::Drag { from, to, held })
	}

	/// i was in another program and look at the app again
	pub fn come_back(&mut self) -> Outcome<Reached> {
		self.send(Command::Back)
	}

	/// a folder from the finder, let go of over something in the app
	pub fn drop_folder(&mut self, folder: &str, onto: &str) -> Outcome<Reached> {
		let folder = self.place.root.join(folder);
		let at = self.thing(onto)?.middle();
		self.send(Command::Drop { folder, at })
	}

	/// a button that asks for a folder or a file, which gets this one, a folder that is made when it is not there
	pub fn pick(&mut self, button: &str, picked: &str) -> Outcome<Reached> {
		let picked = self.place.root.join(picked);
		if !picked.exists() {
			fs::create_dir_all(&picked)?;
		}
		self.send(Command::Pick(picked))?;
		self.click(button)
	}

	pub fn key(&mut self, keys: &str) -> Outcome<Reached> {
		self.send(Command::Key(String::from(keys)))
	}

	fn click_field(&mut self, field: &str) -> Outcome<Reached> {
		let field = self.find(field, &[Kind::Field])?;
		// one with a list of choices can be less wide than the row it says it is
		let at = (field.place.0 + 12., field.middle().1);
		self.send(Command::Click { at, button: Button::Left, times: 1, held: Held::default() })
	}

	/// picks one of the choices of a field that has a list of them
	pub fn select(&mut self, field: &str, choice: &str) -> Outcome<Reached> {
		self.click_field(field)?;
		// the list is drawn over everything else, and knows nothing of the dialog that it belongs to
		let mut things = self.screen.things.iter().rev();
		let fits = |thing: &&Thing| matches!(thing.kind, Kind::Row | Kind::Button) && thing.words == choice;
		let Some(at) = things.find(fits).map(Thing::middle) else {
			return self.lost(format!("{field:?} has no {choice:?}"));
		};
		self.send(Command::Click { at, button: Button::Left, times: 1, held: Held::default() })
	}

	/// replaces what a field holds
	pub fn fill(&mut self, field: &str, text: &str) -> Outcome<Reached> {
		self.click_field(field)?;
		self.key("cmd-a")?;
		self.send(Command::Type(String::from(text)))
	}

	pub fn tick(&mut self, name: &str, ticked: bool) -> Outcome {
		if self.is_ticked(name)? != ticked {
			self.click(name)?;
		}
		match self.is_ticked(name)? == ticked {
			true => Ok(()),
			false => self.lost(format!("{name:?} did not take the tick")),
		}
	}

	/// has the box in sight that stands under the heading of a dialog, which is as it was left the last time
	pub fn show_option(&mut self, name: &str) -> Outcome {
		match self.find(name, &[Kind::Box]) {
			Ok(_) => Ok(()),
			Err(_) => self.click("Options").map(drop),
		}
	}

	pub fn is_ticked(&self, name: &str) -> Outcome<bool> {
		Ok(self.find(name, &[Kind::Box])?.ticked == Some(true))
	}

	/// fails unless these words are on the screen
	pub fn must_say(&self, words: &str) -> Outcome {
		match self.screen.says(words) {
			true => Ok(()),
			false => self.lost(format!("the app doesn't say {words:?}")),
		}
	}

	/// fails unless the dialog in front has these words, or the whole screen where there is none
	pub fn must_ask(&self, words: &str) -> Outcome {
		match self.screen.says_in_front(words) {
			true => Ok(()),
			false => self.lost(format!("nobody asks {words:?}")),
		}
	}

	pub fn must_not_say(&self, words: &str) -> Outcome {
		match self.screen.says(words) {
			true => self.lost(format!("the app says {words:?}")),
			false => Ok(()),
		}
	}

	/// fails while something with exactly these words is there, such as a row that should have gone
	pub fn must_lack(&self, words: &str) -> Outcome<Reached> {
		match self.screen.things.iter().any(|thing| thing.words == words) {
			true => self.lost(format!("{words:?} is still there")),
			false => Ok(Reached::Rest),
		}
	}

	/// the title of the dialog in front
	pub fn dialog(&self) -> Option<&str> {
		let mut things = self.screen.things.iter().rev();
		let dialog = things.find(|thing| thing.kind == Kind::Dialog);
		dialog.map(|dialog| &dialog.words[..])
	}

	/// what undoes the last action: the item of the menu bar, which names it, or a button in front, which names a
	/// change of the settings or stands on a card
	pub fn undo(&self) -> Option<&str> {
		let mut items = self.screen.menu_bar.iter();
		let item = items.find(|item| item.starts_with(Words::UNDO) && *item != Words::UNDO_HISTORY).map(String::as_str);
		// a change that can't be read has no name on its button, which every window with a toolbar has as well
		let has_toolbar = self.find(Words::REPOSITORIES, &[Kind::Button]).is_ok();
		let button = || {
			let mut buttons = self.screen.in_front();
			let named = |thing: &&Thing| {
				let is_undo = thing.words.starts_with("Undo ") || !has_toolbar && thing.words == Words::UNDO;
				thing.kind == Kind::Button && !thing.is_off && is_undo
			};
			buttons.find(named).map(|button| &button.words[..])
		};
		let card = || {
			let card = self.find(Words::UNDO_ON_CARD, &[Kind::Button]);
			card.ok().map(|_| Words::UNDO_ON_CARD)
		};
		item.or_else(button).or_else(card)
	}

	pub fn take_back(&mut self, way: &str) -> Outcome<Reached> {
		match self.can_choose(way) {
			true => self.choose(way),
			false => self.click(way),
		}
	}

	/// whether the menu bar has this item for the window in front
	pub fn can_choose(&self, item: &str) -> bool {
		self.screen.menu_bar.iter().any(|name| name == item)
	}

	/// whether the app says in plain words that the last action has no way back
	pub fn says_it_stays(&self) -> bool {
		Words::STAYS.iter().any(|words| self.screen.says(words))
	}

	/// whether git waits with something that the app can abort
	pub fn waits(&self) -> bool {
		self.dialog().is_none() && self.find(Words::ABORT, &[Kind::Button]).is_ok()
	}

	/// clicks the button of the dialog in front that changes nothing
	pub fn cancel(&mut self) -> Outcome {
		for words in Words::CANCELS {
			if self.find(words, &[Kind::Button]).is_ok() {
				self.click(words)?;
				return match self.dialog() {
					None => Ok(()),
					Some(_) => self.lost("the dialog is still there"),
				};
			}
		}
		self.lost("nothing cancels this")
	}
}

impl Drop for App<'_> {
	fn drop(&mut self) {
		self.end();
	}
}
