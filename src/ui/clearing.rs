use {
	super::{Gooey, off::Off},
	crate::{
		command::{ActivityLog, Age, LogError, Runner},
		settings::{Settings, SettingsFile},
	},
	gpui::{App, AppContext, Context, InteractiveElement, ParentElement, Styled, Text, Window, div},
	gpui_component::{
		WindowExt,
		button::{Button, ButtonVariants},
		dialog::{AlertDialog, DialogFooter},
		radio::{Radio, RadioGroup},
		v_flex,
	},
	jiff::{ZonedDateTime, civil::Date},
	std::{
		cell::Cell,
		collections::BTreeSet,
		fmt::{self, Display, Formatter},
		fs,
		path::Path,
		rc::Rc,
		sync::Arc,
	},
};

/// a number of bytes the way the finder writes it
pub struct Weight(pub u64);

impl Display for Weight {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let bytes = self.0 as f64;
		match self.0 {
			1 => formatter.write_str("1 byte"),
			0..1_000 => write!(formatter, "{} bytes", self.0),
			1_000..999_500 => write!(formatter, "{:.0} KB", bytes / 1e3),
			999_500..999_950_000 => write!(formatter, "{:.1} MB", bytes / 1e6),
			_ => write!(formatter, "{:.1} GB", bytes / 1e9),
		}
	}
}

/// what goes when everything of an age is cleared
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Old {
	age: Age,
	/// whole days go, up to this one, which stays
	before: Date,
	days: BTreeSet<Date>,
	bytes: u64,
}

impl Old {
	const CLEAR: &'static str = "Clear Entries";

	/// has the log let go of the days that are older than i keep it for, which it does with the first command of
	/// each day and asks for the length then, so one that i choose in the preferences needs no telling
	pub fn expire_by(log: &ActivityLog, file: SettingsFile) {
		log.keep_for(move || {
			// a second running app may have chosen forever or a longer time since, which only the file knows, and
			// what i chose here may not be saved yet, so the longer of the two counts
			let (mine, saved) = file.newest().log_kept.zip(Self::saved(file.path()))?;
			Some(mine.max(saved))
		});
	}

	/// for how long the file of the settings says that the log is kept, which is forever for a file that says
	/// nothing that can be used, and a damaged one is left where it is
	fn saved(file: &Path) -> Option<Age> {
		let json = fs::read(file).ok()?;
		serde_json::from_slice::<Settings>(&json).ok()?.log_kept
	}

	/// asks how much of the log goes, once it is known what each choice would take, and hands the view the first
	/// day that stays when the red button is pressed, or the reason why the log can't be read
	pub fn ask_in<View: 'static>(
		runner: Arc<Runner>,
		window: &mut Window,
		cx: &mut Context<View>,
		answer: impl Fn(&mut View, Result<Date, LogError>, &mut Context<View>) + 'static,
	) {
		let today = ZonedDateTime::now().date();
		let choices = cx.background_spawn(async move { Self::choices(runner.log(), today) });
		let looking = cx.spawn_in(window, async move |view, cx| {
			let choices = choices.await;
			// the window may be closed by now
			view
				.update_in(cx, |view, window, cx| match choices {
					Ok(choices) => {
						// held for as long as the question stands, which can be longer than its window shows the view
						let view = cx.entity();
						Self::ask(choices, window, cx, move |before, cx| {
							view.update(cx, |view, cx| answer(view, Ok(before), cx));
						})
					}
					Err(error) => answer(view, Err(error), cx),
				})
				.ok();
		});
		Gooey::ask_once(cx.entity_id(), looking, window, cx);
	}

	/// what each choice would take, which reads the folder of the log
	fn choices(log: &ActivityLog, today: Date) -> Result<Vec<Self>, LogError> {
		let choices = Age::ALL.into_iter().map(|age| Self::read(log, age, today));
		choices.collect()
	}

	/// what goes when everything of an age is cleared, which reads the folder of the log
	pub fn read(log: &ActivityLog, age: Age, today: Date) -> Result<Self, LogError> {
		let before = age.before(today);
		Ok(Self { age, before, days: log.days_before(before)?, bytes: log.size_before(before)? })
	}

	/// whether no day would go
	pub fn is_empty(&self) -> bool {
		self.days.is_empty()
	}

	/// asks whether the days may go that are older than the length i chose to keep the log for, and hands on the
	/// first day that stays once the red button is pressed
	pub fn ask_to_keep_for(self, window: &mut Window, cx: &mut App, yes: impl Fn(Date, &mut Window, &mut App) + 'static) {
		let before = self.before;
		let yes = move |window: &mut Window, cx: &mut App| yes(before, window, cx);
		Gooey::ask_for_good("Clear Old Entries", Self::CLEAR, format!("{self:#}"), false, window, cx, yes);
	}

	/// asks how much of the log goes, and hands on the first day that stays once the red button is pressed
	fn ask(choices: Vec<Self>, window: &mut Window, cx: &mut App, yes: impl Fn(Date, &mut App) + 'static) {
		let (choices, yes) = (Rc::new(choices), Rc::new(yes));
		let chosen = Rc::new(Cell::new(0));
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let Some(old) = choices.get(chosen.get()) else {
				return alert;
			};
			let ages = choices.iter().enumerate();
			let ages = ages.map(|(place, old)| Radio::new(("age", place)).label(format!("Older than {}", old.age)));
			let choose = chosen.clone();
			let ages = RadioGroup::vertical("ages").children(ages).selected_index(Some(chosen.get())).on_click(
				move |place, window, _| {
					choose.set(*place);
					window.refresh();
				},
			);
			let (before, yes) = (old.before, yes.clone());
			let is_empty = old.days.is_empty();
			let alert = alert.bg(Gooey::sheet(cx));
			Gooey::for_good(alert, "Clear Old Entries", Self::CLEAR, is_empty, move |_, cx| yes(before, cx)).child(
				v_flex()
					.gap_3()
					.child(ages)
					// three lines of room, so that the buttons stay where they are for every choice
					.child(div().min_h_20().child(Text::new("question".into(), old.to_string().into()))),
			)
		});
	}
}

impl Gooey {
	/// asks in a sentence whether something goes for good
	pub fn ask_for_good(
		title: &'static str,
		button: &'static str,
		words: String,
		is_empty: bool,
		window: &mut Window,
		cx: &mut App,
		yes: impl Fn(&mut Window, &mut App) + 'static,
	) {
		let yes = Rc::new(yes);
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let (yes, words) = (yes.clone(), words.clone());
			let alert = alert.bg(Gooey::sheet(cx));
			Self::for_good(alert, title, button, is_empty, move |window, cx| yes(window, cx)).child(
				div().debug_selector(|| format!("question {words}")).child(Text::new("question".into(), words.clone().into())),
			)
		});
	}

	/// the look of every question whether something goes for good, with a button that is red and does nothing where
	/// nothing would go
	fn for_good(
		alert: AlertDialog,
		title: &'static str,
		button: &'static str,
		is_empty: bool,
		yes: impl Fn(&mut Window, &mut App) + 'static,
	) -> AlertDialog {
		alert
			.centered()
			.title(title)
			.footer(
				DialogFooter::new().child(Gooey::cancel().debug_selector(|| String::from("keep-entries"))).child(
					Button::new("clear")
						.debug_selector(|| String::from("clear-entries"))
						.label(button)
						.danger()
						.off(is_empty)
						.on_click(move |_, window, cx| {
							window.close_dialog(cx);
							yes(window, cx);
						}),
				),
			)
			// a red button wants to be pressed itself, so return does nothing
			.on_ok(|_, _, _| false)
	}
}

impl Display for Old {
	/// what goes, and with `#` how many days that is before it, for a question that has no list of ages above it
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let written = |day: &Date| day.strftime("%-d %B %Y").to_string();
		let (Some(oldest), Some(newest)) = (self.days.first(), self.days.last()) else {
			return write!(formatter, "Nothing in the activity log is older than {}.", self.age);
		};
		if formatter.alternate() {
			let days = match self.days.len() {
				1 => String::from("1 day in the activity log is"),
				days => format!("{days} days in the activity log are"),
			};
			write!(formatter, "{days} older than {}. ", self.age)?;
		}
		let days = match oldest == newest {
			true => {
				write!(formatter, "Clears every command logged on {}", written(newest))?;
				"that day"
			}
			false => {
				write!(formatter, "Clears every command logged from {} to {}", written(oldest), written(newest))?;
				"those days"
			}
		};
		// the undo of a removed worktree asks the log for the removal, so it goes with the line of it
		write!(
			formatter,
			" and frees {}. This can't be undone. Undo won't bring back a worktree you removed on {days}.",
			Weight(self.bytes)
		)
	}
}

/// what goes when everything older than one command is cleared
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Older {
	commands: usize,
	/// how many older commands stay, because they may still run
	staying: usize,
	bytes: u64,
	/// whether the list leaves out some commands, which go like the ones that it shows
	is_filtered: bool,
}

impl Older {
	/// what it would take, which reads the log
	pub fn read(log: &ActivityLog, day: Date, id: u64, is_filtered: bool) -> Result<Self, LogError> {
		let (commands, bytes) = log.older(day, id)?;
		Ok(Self { commands, staying: log.staying(day, id)?, bytes, is_filtered })
	}

	/// asks whether all of it goes, and lets it be known once the red button is pressed
	pub fn ask(self, window: &mut Window, cx: &mut App, yes: impl Fn(&mut App) + 'static) {
		let (words, is_empty) = (self.to_string(), self.commands == 0);
		let yes = move |_: &mut Window, cx: &mut App| yes(cx);
		Gooey::ask_for_good("Clear Until Here", Old::CLEAR, words, is_empty, window, cx, yes);
	}
}

impl Display for Older {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let commands = |count: usize| match count {
			1 => "command",
			_ => "commands",
		};
		let hidden = match self.is_filtered {
			true => ", shown in the list or not,",
			false => "",
		};
		match (self.commands, self.staying) {
			(0, 0) => {
				return formatter.write_str("Nothing in the activity log is older than this command.");
			}
			(0, _) => formatter.write_str("Nothing can be cleared.")?,
			// the undo of a removed worktree asks the log for the removal, so it goes with the line of it
			(gone, _) => write!(
				formatter,
				"Clears {gone} {} older than this one{hidden} and frees {}. This can't be undone. Undo won't bring back a worktree you removed before this command.",
				commands(gone),
				Weight(self.bytes)
			)?,
		}
		// what stays is said, or the words would deny a line that the list shows right below this command
		match self.staying {
			0 => Ok(()),
			1 => formatter.write_str(" 1 older command may still be running, so it stays."),
			staying => write!(formatter, " {staying} older commands may still be running, so they stay."),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Age, Old, Older, Weight},
		crate::{
			command::{ActivityLog, Effect, Invocation},
			sandbox::Sandbox,
			settings::{Settings, SettingsFile},
			ui::Gooey,
		},
		jiff::{ToSpan, ZonedDateTime, civil::date},
		std::fs,
	};

	impl Sandbox {
		/// a day of the log this many days ago, with nothing in it
		fn log_day_ago(&self, days: i32) {
			let day = ZonedDateTime::now().date() - days.days();
			fs::write(self.root().join(format!("log/{day}.index")), b"\n").expect("written");
		}

		/// how many days ago the days of the log are, after this app started again and ran a command
		fn log_days_ago_after_a_command(&self, file: &SettingsFile) -> Vec<i32> {
			// the app that starts has a log that never looked at its folder
			let log = ActivityLog::open(&self.root().join("log")).expect("the log opens");
			Old::expire_by(&log, file.clone());
			let status = Invocation::git(Effect::Reads, self.root(), &["status"]);
			let started = log.started(&status).expect("start written");
			log.finished(started, Some(0), b"", b"").expect("end written");
			let today = ZonedDateTime::now().date();
			let days = log.days().expect("days").into_iter();
			days.map(|day| (today - day).get_days()).collect()
		}
	}

	#[test]
	fn expire_by_test_days_older_than_the_log_is_kept_go_with_a_command_and_none_at_the_start_or_while_it_is_kept_forever()
	 {
		let sandbox = Sandbox::with_program("true");
		let every = [0, 29, 30, 31, 89, 90, 91, 364, 400];
		for days in every {
			sandbox.log_day_ago(days);
		}
		let file = Gooey::sandboxed(&sandbox).settings_file.expect("settings");
		let days = || sandbox.runner().log().days().map(|days| days.len());
		// settings that say nothing keep the log forever
		assert_eq!(sandbox.log_days_ago_after_a_command(&file), every);
		// a length that the settings hold when the app starts clears nothing until a command is added
		file.edit(|settings| settings.log_kept = Some(Age::Quarter));
		smol::block_on(file.save()).expect("saved");
		Old::expire_by(sandbox.runner().log(), file.clone());
		assert_eq!(days(), Ok(every.len()));
		assert_eq!(sandbox.log_days_ago_after_a_command(&file), [0, 29, 30, 31, 89, 90]);
		// and the length is asked for with the command, so one that i choose later needs no telling
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("the log opens");
		Old::expire_by(&log, file.clone());
		file.edit(|settings| settings.log_kept = Some(Age::Month));
		smol::block_on(file.save()).expect("saved");
		let status = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
		log.started(&status).expect("start written");
		assert_eq!(days(), Ok(3));
	}

	#[test]
	fn expire_by_test_forever_that_a_second_running_app_saved_removes_nothing() {
		let sandbox = Sandbox::with_program("true");
		sandbox.log_day_ago(400);
		let path = sandbox.root().join("shared/settings.json");
		let [first, second] = [Some(Age::Month), None].map(|log_kept| {
			let file = SettingsFile::open(path.clone()).expect("settings");
			file.edit(|settings| settings.log_kept = log_kept);
			smol::block_on(file.save()).expect("saved");
			file
		});
		assert_eq!(second.newest().log_kept, None);
		assert_eq!(Settings::load(&path).map(|saved| saved.log_kept), Ok(None));
		assert_eq!(sandbox.log_days_ago_after_a_command(&first), [0, 400]);
	}

	#[test]
	fn expire_by_test_longer_of_what_i_chose_and_what_the_file_holds_counts_and_a_damaged_file_stays() {
		let sandbox = Sandbox::with_program("true");
		let path = sandbox.root().join("settings.json");
		for (mine, saved, left) in [
			// forever that i chose a moment ago, while the disk still holds the shorter time
			(None, r#"{"log_kept": "Month"}"#, &[0, 40, 100, 400][..]),
			(Some(Age::Month), r#"{"log_kept": "Year"}"#, &[0, 40, 100]),
			(Some(Age::Year), r#"{"log_kept": "Quarter"}"#, &[0, 40, 100]),
			(Some(Age::Quarter), r#"{"log_kept": "Month"}"#, &[0, 40]),
			// a file that nobody can read says nothing, and stays for whoever repairs it
			(Some(Age::Month), r#"{"log_kept": "Month", "#, &[0, 40, 100, 400]),
		] {
			for days in [40, 100, 400] {
				sandbox.log_day_ago(days);
			}
			let file = SettingsFile::open(path.clone()).expect("settings");
			file.edit(|settings| settings.log_kept = mine);
			fs::write(&path, saved).expect("written");
			assert_eq!(sandbox.log_days_ago_after_a_command(&file), left, "{mine:?} {saved}");
			assert_eq!(fs::read_to_string(&path).expect("the file"), saved);
		}
	}

	#[test]
	fn fmt_test_old_with_its_count_says_how_many_days_go_before_what_goes() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		for (day, length) in [
			(date(2026, 12, 26), 7),
			(date(2026, 11, 26), 70),
			(date(2026, 11, 25), 700),
			(date(2026, 3, 4), 7_000),
			(date(2025, 12, 25), 700_000),
		] {
			let file = sandbox.root().join(format!("log/{day}.index"));
			fs::write(file, vec![b'\n'; length]).expect("written");
		}
		let words = Age::ALL.map(|age| {
			let old = Old::read(log, age, date(2026, 12, 26)).expect("read");
			format!("{old:#}")
		});
		assert_eq!(
			words,
			[
				"3 days in the activity log are older than 30 days. Clears every command logged from 25 December 2025 to 25 November 2026 and frees 708 KB. This can't be undone. Undo won't bring back a worktree you removed on those days.",
				"2 days in the activity log are older than 90 days. Clears every command logged from 25 December 2025 to 4 March 2026 and frees 707 KB. This can't be undone. Undo won't bring back a worktree you removed on those days.",
				"1 day in the activity log is older than a year. Clears every command logged on 25 December 2025 and frees 700 KB. This can't be undone. Undo won't bring back a worktree you removed on that day.",
			]
		);
	}

	#[test]
	fn is_empty_test_only_a_time_that_takes_no_file_of_the_log_takes_nothing() {
		let sandbox = Sandbox::with_program("true");
		let (log, today) = (sandbox.runner().log(), date(2026, 12, 26));
		let file = sandbox.root().join("log/2026-11-26.index");
		fs::write(file, b"\n").expect("written");
		let is_empty = |age| Old::read(log, age, today).map(|old| old.is_empty());
		assert_eq!(is_empty(Age::Month), Ok(true));
		// outputs that a clearing left behind when it failed halfway take room and go too
		fs::write(sandbox.root().join("log/2026-11-25.data"), b"left").expect("written");
		assert_eq!(is_empty(Age::Month), Ok(false));
		assert_eq!(is_empty(Age::Quarter), Ok(true));
	}

	#[test]
	fn fmt_test_older_says_how_many_commands_go_how_much_that_frees_and_which_undo_is_lost() {
		let older = [
			(0, 0, 0, true),
			(1, 0, 999, false),
			(1, 0, 1, true),
			(1234, 0, 12_345_678, true),
			(0, 1, 0, false),
			(0, 2, 0, true),
			(2, 1, 2_000, false),
			(1, 12, 2_000, true),
		];
		let words = older.map(|(commands, staying, bytes, is_filtered)| {
			let older = Older { commands, staying, bytes, is_filtered };
			older.to_string()
		});
		assert_eq!(
			words,
			[
				"Nothing in the activity log is older than this command.",
				"Clears 1 command older than this one and frees 999 bytes. This can't be undone. Undo won't bring back a worktree you removed before this command.",
				"Clears 1 command older than this one, shown in the list or not, and frees 1 byte. This can't be undone. Undo won't bring back a worktree you removed before this command.",
				"Clears 1234 commands older than this one, shown in the list or not, and frees 12.3 MB. This can't be undone. Undo won't bring back a worktree you removed before this command.",
				"Nothing can be cleared. 1 older command may still be running, so it stays.",
				"Nothing can be cleared. 2 older commands may still be running, so they stay.",
				"Clears 2 commands older than this one and frees 2 KB. This can't be undone. Undo won't bring back a worktree you removed before this command. 1 older command may still be running, so it stays.",
				"Clears 1 command older than this one, shown in the list or not, and frees 2 KB. This can't be undone. Undo won't bring back a worktree you removed before this command. 12 older commands may still be running, so they stay.",
			]
		);
	}

	#[test]
	fn choices_test_each_names_the_days_and_the_bytes_that_go_and_no_other() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let days = [
			(date(2026, 12, 26), 7),
			(date(2026, 11, 26), 70),
			(date(2026, 11, 25), 700),
			(date(2026, 3, 4), 7_000),
			(date(2025, 12, 26), 70_000),
			(date(2025, 12, 25), 700_000),
		];
		for (day, length) in days {
			let file = sandbox.root().join(format!("log/{day}.index"));
			fs::write(file, vec![b'\n'; length]).expect("written");
		}
		let choices = Old::choices(log, date(2026, 12, 26)).expect("choices");
		let words = choices.iter().map(Old::to_string).collect::<Vec<_>>();
		assert_eq!(
			words,
			[
				"Clears every command logged from 25 December 2025 to 25 November 2026 and frees 778 KB. This can't be undone. Undo won't bring back a worktree you removed on those days.",
				"Clears every command logged from 25 December 2025 to 4 March 2026 and frees 777 KB. This can't be undone. Undo won't bring back a worktree you removed on those days.",
				"Clears every command logged on 25 December 2025 and frees 700 KB. This can't be undone. Undo won't bring back a worktree you removed on that day.",
			]
		);
		// what the first choice says is what clearing up to its day does
		log.clear(choices[0].before).expect("cleared");
		assert_eq!(log.days(), Ok(vec![date(2026, 12, 26), date(2026, 11, 26)]));
		let choices = Old::choices(log, date(2026, 12, 26)).expect("choices");
		let words = choices.iter().map(Old::to_string).collect::<Vec<_>>();
		assert_eq!(
			words,
			[
				"Nothing in the activity log is older than 30 days.",
				"Nothing in the activity log is older than 90 days.",
				"Nothing in the activity log is older than a year.",
			]
		);
	}

	#[test]
	fn fmt_test_weight_has_the_unit_that_it_fills() {
		let written = [0, 1, 999, 1_000, 1_999, 999_499, 999_500, 12_345_678, 999_949_999, 999_950_000, 5_250_000_000];
		let written = written.map(|bytes| Weight(bytes).to_string());
		assert_eq!(
			written,
			["0 bytes", "1 byte", "999 bytes", "1 KB", "2 KB", "999 KB", "1.0 MB", "12.3 MB", "999.9 MB", "1.0 GB", "5.2 GB"]
		);
	}

	#[test]
	fn read_test_older_command_that_stays_is_not_denied_by_the_words() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		// it still runs, so it stays, and the list shows it right below the other one
		let _fetching = log.started(&fetch).expect("start written");
		sandbox.run(Invocation::git(Effect::Writes, sandbox.root(), &["add"]));
		let entries = sandbox.entries();
		assert_eq!(entries.len(), 2);
		let older = Older::read(log, entries[1].day, entries[1].id, false).expect("counted");
		assert_ne!(older.to_string(), "Nothing in the activity log is older than this command.");
	}
}
