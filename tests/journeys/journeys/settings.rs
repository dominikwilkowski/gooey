use {
	super::Start,
	crate::{
		app::{App, Reached},
		journey::{Journey, Undo},
		words::Words,
		world::{Failure, Outcome, Place, World},
	},
	gooey::command::{ActivityLog, Effect, Invocation},
	std::fs,
};

impl Start {
	/// two days of the activity log from long ago, with one command each
	fn old_days(place: &Place) -> Outcome {
		Self::history(place)?;
		let log = place.world.log();
		for (day, option) in [("2020-01-01", "--version"), ("2020-02-02", "--exec-path")] {
			let new = place.root.join("new-log");
			let failed = |error| Failure::because(format!("{error}"));
			let written = ActivityLog::open(&new).and_then(|log| {
				let started = Invocation::git(Effect::Writes, &place.root, &[option]);
				log.finished(log.started(&started)?, Some(0), b"from long ago\n", b"")
			});
			written.or_else(failed)?;
			fs::create_dir_all(&log)?;
			for file in fs::read_dir(&new)? {
				let file = file?.path();
				let kind = file.extension().unwrap_or_default();
				fs::rename(&file, log.join(day).with_extension(kind))?;
			}
			fs::remove_dir(new)?;
		}
		Ok(())
	}

	/// two more programs that are called git, of which only one is one
	fn programs(place: &Place) -> Outcome {
		Self::staged(place)?;
		let git = fs::read_to_string(place.world.root().join("bin/git"))?;
		World::script(&place.root.join(Journey::OTHER_GIT), &git)?;
		World::script(&place.root.join(Journey::NO_GIT), "#!/bin/sh\necho hello\n")
	}

	/// an identity that is saved, beside the one of the config
	fn identity(place: &Place) -> Outcome {
		Self::staged(place)?;
		place.set("identities", Journey::GRACE)
	}
}

impl Journey {
	const GRACE: &str = r#"[{"name":"Grace","email":"grace@example.com","signing_key":null}]"#;
	const OTHER_GIT: &str = "tools/git";
	const NO_GIT: &str = "tools/no-git";
	const FIRST_DAY: &[&str] = &["log 2020-01-01.data", "log 2020-01-01.index"];
	const BOTH_DAYS: &[&str] =
		&["log 2020-01-01.data", "log 2020-01-01.index", "log 2020-02-02.data", "log 2020-02-02.index"];

	/// the chosen git is used at once, and by the next start too, where it answers
	fn uses(app: &mut App, git: &str) -> Outcome<Reached> {
		Self::shows_used(app, git)?;
		app.restart()?;
		Self::SHOWS_CHANGES(app)?;
		app.must_say("new.txt")?;
		Self::shows_used(app, git)?;
		app.key("cmd-w")
	}

	fn shows_used(app: &mut App, git: &str) -> Outcome {
		let git = app.place.root.join(git);
		Self::shows_tab(app, "Git")?;
		match app.thing(&git.to_string_lossy())?.ticked {
			Some(true) => Ok(()),
			_ => app.lost("another git is used"),
		}
	}

	/// a tab of the preferences, whether their window is open or not
	pub fn shows_tab(app: &mut App, tab: &str) -> Outcome {
		app.key("cmd-,")?;
		app.click(tab).map(drop)
	}

	/// removes the files of some days, as a person can who wants them gone
	fn forgets(place: &Place, days: &[&str]) -> Outcome {
		let log = place.world.log();
		for day in days {
			fs::remove_file(log.join(day.trim_start_matches("log ")))?;
		}
		Ok(())
	}

	pub const SETTINGS: &[Self] = &[
		Self {
			name: "add an identity",
			start: Start::history,
			first: |app| {
				Self::shows_tab(app, "Identities")?;
				app.click("Add…")?;
				app.fill("Name#2", "Nobody")?;
				app.click("Cancel")?;
				app.click("Add…").map(drop)
			},
			ask: &[|app| {
				app.fill("Name#2", "Grace")?;
				app.fill("Email#2", "grace@example.com").map(drop)
			}],
			go: |app| app.click("Save"),
			by_hand: |place| place.set("identities", Self::GRACE),
			undo: Undo::UntilQuit(&[]),
			..Self::PLAIN
		},
		Self {
			name: "remove an identity",
			start: Start::identity,
			first: |app| Self::shows_tab(app, "Identities"),
			go: |app| app.click("Remove from the list"),
			by_hand: |place| place.set("identities", "[]"),
			undo: Undo::UntilQuit(&[]),
			..Self::PLAIN
		},
		Self {
			name: "use an identity for a repository",
			start: Start::identity,
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.click("Commits as Ada <ada@example.com>, not signed")?;
				app.click("Grace <grace@example.com>").map(drop)
			}],
			warns: &["This only changes this repository's Git settings."],
			go: |app| app.click(Words::CHANGE_SETTINGS),
			by_hand: |place| {
				place.git("config user.name Grace")?;
				place.git("config user.email grace@example.com")
			},
			..Self::PLAIN
		},
		Self {
			name: "commit under an identity",
			start: |place| {
				Start::identity(place)?;
				place.git("config user.name Grace")?;
				place.git("config user.email grace@example.com")
			},
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.must_say("Commits as Grace <grace@example.com>, not signed")?;
				app.fill(Words::SUBJECT, "Hello").map(drop)
			}],
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| place.git("-c user.name=Grace -c user.email=grace@example.com commit --quiet --message=Hello"),
			..Self::PLAIN
		},
		Self {
			name: "make an identity the default",
			start: Start::identity,
			first: |app| Self::shows_tab(app, "Identities"),
			ask: &[|app| app.click("Make Default").map(drop)],
			warns: &[Self::MY_OWN, "Before: Ada", "Before: ada@example.com", "grace@example.com"],
			go: |app| app.click(Words::CHANGE_SETTINGS)?.then(|| app.must_lack("Make Default")),
			by_hand: |place| {
				place.git("config --global user.name Grace")?;
				place.git("config --global user.email grace@example.com")
			},
			way: |app| Self::shows_tab(app, "Identities"),
			..Self::PLAIN
		},
		Self {
			name: "choose another git",
			start: Start::programs,
			first: |app| Self::shows_tab(app, "Git"),
			go: |app| {
				app.pick("Choose Other…", Self::OTHER_GIT)?;
				app.must_not_say("Didn't switch to")?;
				Self::uses(app, Self::OTHER_GIT)
			},
			by_hand: |place| {
				let git = place.root.join(Self::OTHER_GIT);
				place.set("git", &format!("{git:?}"))
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "choose a program that is no git",
			start: Start::programs,
			first: |app| Self::shows_tab(app, "Git"),
			go: |app| {
				app.pick("Choose Other…", Self::NO_GIT)?;
				app.must_say("Didn't switch to")?;
				app.must_say("This program didn't answer with a Git version")?;
				app.key("cmd-w")?;
				// what was used before goes on working
				Self::SHOWS_CHANGES(app)?;
				app.must_say("new.txt")?;
				Ok(Reached::Rest)
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "choose another git once the chosen one is gone",
			start: |place| {
				Start::programs(place)?;
				let gone = place.root.join("gone/git");
				place.set("git", &format!("{gone:?}"))
			},
			first: |app| {
				app.must_say("The Git that Gooey uses is gone")?;
				app.click("Choose Git…").map(drop)
			},
			go: |app| {
				app.pick("Choose Other…", Self::OTHER_GIT)?;
				app.key("cmd-w")?;
				app.must_not_say("The Git that Gooey uses is gone")?;
				Self::uses(app, Self::OTHER_GIT)
			},
			by_hand: |place| {
				let git = place.root.join(Self::OTHER_GIT);
				place.set("git", &format!("{git:?}"))
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "clear the activity log",
			start: Start::old_days,
			first: |app| Self::shows_tab(app, "Activity Log"),
			ask: &[|app| app.click("Clear Now…").map(drop), |app| app.click("Older than a year").map(drop)],
			warns: &[
				"Clears every command logged from 1 January 2020 to 2 February 2020",
				"This can't be undone.",
				"Undo won't bring back a worktree you removed on those days.",
			],
			go: |app| app.click(Words::CLEAR),
			by_hand: |place| Self::forgets(place, Self::BOTH_DAYS),
			undo: Undo::Never,
			loses: Self::BOTH_DAYS,
			..Self::PLAIN
		},
		Self {
			name: "clear the activity log until a command",
			start: Start::old_days,
			first: |app| {
				app.choose("Activity Log")?;
				app.tick("Hide commands that only read", true)
			},
			ask: &[|app| app.choose_on("git --exec-path", "Clear Until Here…").map(drop)],
			warns: &[
				"Clears 1 command older than this one",
				"This can't be undone.",
				"Undo won't bring back a worktree you removed before this command.",
			],
			go: |app| app.click(Words::CLEAR),
			by_hand: |place| Self::forgets(place, Self::FIRST_DAY),
			undo: Undo::Never,
			loses: Self::FIRST_DAY,
			..Self::PLAIN
		},
		Self {
			name: "keep the activity log for a shorter time",
			start: Start::old_days,
			first: |app| Self::shows_tab(app, "Activity Log"),
			ask: &[|app| app.select("Keep the log:", "1 Year").map(drop)],
			warns: &["2 days in the activity log are older than a year.", "This can't be undone."],
			go: |app| app.click(Words::CLEAR),
			by_hand: |place| {
				place.set("log_kept", r#""Year""#)?;
				Self::forgets(place, Self::BOTH_DAYS)
			},
			undo: Undo::Never,
			loses: Self::BOTH_DAYS,
			..Self::PLAIN
		},
		Self {
			name: "keep the activity log for a time that takes nothing",
			start: Start::history,
			first: |app| Self::shows_tab(app, "Activity Log"),
			go: |app| {
				app.select("Keep the log:", "30 Days")?;
				match app.dialog() {
					Some(_) => app.lost("it asks although nothing goes"),
					None => Ok(Reached::Rest),
				}
			},
			by_hand: |place| place.set("log_kept", r#""Month""#),
			undo: Undo::Never,
			..Self::PLAIN
		},
	];
}
