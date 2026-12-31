use {
	super::Start,
	crate::{
		app::{App, Reached},
		journey::{Journey, Undo},
		screen::Held,
		words::Words,
		world::Outcome,
	},
	std::fs,
};

impl Journey {
	const QUIT_WAITS: &str = "Gooey quits as soon as this is done:";
	const WRITES_SUBJECT: fn(&mut App) -> Outcome = |app| app.fill(Words::SUBJECT, "Hello").map(drop);

	/// a commit whose hook stands still, so that everything after it comes while it runs
	const SLOW_COMMIT: Self = Self {
		start: |place| {
			Start::staged(place)?;
			place.slow_hook("pre-commit")
		},
		ask: &[Self::SHOWS_CHANGES, Self::WRITES_SUBJECT],
		by_hand: |place| place.git("commit --quiet --no-verify --message=Hello"),
		..Self::PLAIN
	};

	/// asks the app to quit, which has to wait for the commit and say so
	fn quit(app: &mut App) -> Outcome<Reached> {
		app.choose(Words::QUIT)?;
		app.must_say(Self::QUIT_WAITS)?;
		app.must_say("repo: Committing")?;
		Ok(Reached::Rest)
	}

	/// stops the commit to quit, and takes a look at the next start
	fn stop_and_quit(app: &mut App) -> Outcome<Reached> {
		app
			.click(Words::COMMIT)?
			.then(|| Self::quit(app))?
			.then(|| app.click("Stop and Quit"))?
			.then(|| app.quits())?
			// the next start knows what was cut short, and only finds out by the undo that it changed nothing
			.then(|| app.choose("Undo Commit \u{201c}Hello\u{201d}"))?
			.then(|| {
				app.must_say("never happened")?;
				Ok(Reached::Rest)
			})
	}

	/// the box that leaves the hooks out is off until i tick it
	fn runs_hooks(app: &App) -> Outcome {
		match app.is_ticked(Words::SKIP_HOOKS)? {
			true => app.lost("the hooks are left out without a tick of mine"),
			false => Ok(()),
		}
	}

	pub const SAFETY: &[Self] = &[
		Self {
			name: "move to trash",
			start: Start::staged,
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.click("base.txt")?;
				let shift = Held { shift: true, ..Held::default() };
				app.click_with("new.txt", shift).map(drop)
			}],
			go: |app| app.choose_on("base.txt", "Move to Trash"),
			by_hand: |place| {
				fs::remove_file(place.repo().join("base.txt"))?;
				Ok(fs::remove_file(place.repo().join("new.txt"))?)
			},
			..Self::PLAIN
		},
		Self {
			name: "stash one file",
			start: |place| {
				Start::staged(place)?;
				place.stage("main.txt", "staged and not picked\n")
			},
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.choose_on("base.txt", "Stash…")?;
				app.must_ask("Your other files stay as they are.")?;
				app.fill(Words::MESSAGE, "later").map(drop)
			}],
			go: |app| app.click("Save Stash"),
			by_hand: |place| place.git("stash push --quiet --message later -- base.txt"),
			// git also puts into the stash what is staged of the other files, and the app only the picked ones
			differs: &["stash"],
			..Self::PLAIN
		},
		Self {
			name: "commit without the hooks",
			start: |place| {
				Start::staged(place)?;
				place.fail_hook("pre-commit")?;
				place.fail_hook("commit-msg")
			},
			first: |app| {
				Self::SHOWS_CHANGES(app)?;
				Self::WRITES_SUBJECT(app)?;
				Self::runs_hooks(app)
			},
			ask: &[|app| app.tick(Words::SKIP_HOOKS, true)],
			go: |app| app.click(Words::COMMIT),
			..Self::SLOW_COMMIT
		},
		Self {
			name: "push without the hook",
			start: |place| {
				Start::remote(place)?;
				place.commit("mine.txt", "from here\n")?;
				place.fail_hook("pre-push")
			},
			first: |app| {
				app.click(Words::PUSH_IN_BAR)?;
				app.show_option(Words::SKIP_HOOKS)?;
				Self::runs_hooks(app)?;
				app.cancel()
			},
			ask: &[|app| {
				app.click(Words::PUSH_IN_BAR)?;
				app.show_option(Words::SKIP_HOOKS)?;
				app.tick(Words::SKIP_HOOKS, true)
			}],
			go: |app| app.click(Words::PUSH),
			by_hand: |place| place.git("push --quiet --no-verify origin main"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "quit while a commit runs",
			go: |app| app.click(Words::COMMIT)?.then(|| Self::quit(app))?.then(|| app.let_go())?.then(|| app.quits()),
			..Self::SLOW_COMMIT
		},
		Self {
			name: "do not quit after all",
			go: |app| {
				app.click(Words::COMMIT)?.then(|| Self::quit(app))?.then(|| app.click("Don't Quit"))?.then(|| {
					app.must_not_say(Self::QUIT_WAITS)?;
					app.let_go()
				})
			},
			..Self::SLOW_COMMIT
		},
		Self {
			name: "stop a commit and quit",
			go: Self::stop_and_quit,
			by_hand: |_| Ok(()),
			undo: Undo::Never,
			..Self::SLOW_COMMIT
		},
		Self {
			name: "stop a commit whose hook takes a minute and quit",
			start: |place| {
				Start::staged(place)?;
				place.sleeping_hook("pre-commit")
			},
			go: |app| {
				Self::stop_and_quit(app)?.then(|| match app.place.still_sleeps()? {
					true => app.lost("git or its hook outlived the app"),
					false => Ok(Reached::Rest),
				})
			},
			// the branch, what is staged and the lock files are in the picture that is compared with this one
			by_hand: |_| Ok(()),
			undo: Undo::Never,
			..Self::SLOW_COMMIT
		},
		Self {
			name: "stage and commit behind a slow push",
			start: |place| {
				Start::remote(place)?;
				place.commit("mine.txt", "from here\n")?;
				place.write("base.txt", &Start::lines(&[2, 3, 18]))?;
				place.stage("base.txt", &Start::lines(&[2, 3]))?;
				place.write("new.txt", "nobody knows me\n")?;
				place.slow_hook("pre-push")
			},
			ask: &[Self::SHOWS_CHANGES, |app| app.click(Words::PUSH_IN_BAR).map(drop)],
			go: |app| {
				app.click(Words::PUSH)?.then(|| {
					app.click("Stage All")?;
					app.fill(Words::SUBJECT, "Hello")?;
					app.click(Words::COMMIT)?;
					app.must_say("Pushing")?;
					app.let_go()
				})
			},
			by_hand: |place| {
				place.git("push --quiet --no-verify origin main")?;
				place.git("add --all")?;
				place.git("commit --quiet --message=Hello")
			},
			undo: Undo::Back(&["remote.git ", "repo refs/remotes/"]),
			// the commit and then what was staged
			undos: 2,
			..Self::PLAIN
		},
		Self {
			name: "call off a fetch that waits",
			start: |place| {
				Start::remote(place)?;
				place.git_in("other", "push --quiet origin main:refs/heads/news")?;
				place.commit("mine.txt", "from here\n")?;
				place.slow_hook("pre-push")
			},
			ask: &[|app| app.click(Words::PUSH_IN_BAR).map(drop)],
			go: |app| {
				app.click(Words::PUSH)?.then(|| {
					app.click(Words::FETCH_IN_BAR)?;
					app.click("Fetch")?;
					app.must_say("Fetching origin")?;
					// it is the newest, so it stands above the push
					app.click("Stop#1")?;
					app.must_not_say("Fetching origin")?;
					app.let_go()
				})
			},
			// a fetch would bring the news
			by_hand: |place| place.git("push --quiet --no-verify origin main"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "undo to here",
			start: Start::changed,
			first: |app| {
				app.choose("Create New Tag…")?;
				app.fill(Words::NAME, "one")?;
				app.click(Words::CREATE_TAG)?;
				app.choose_on("topic", "Create New Branch from “topic”…")?;
				app.fill(Words::NAME, "fresh")?;
				app.tick("Check Out Branch", false)?;
				app.click(Words::CREATE_BRANCH)?;
				Self::SHOWS_CHANGES(app)?;
				app.click("Stage All").map(drop)
			},
			go: |app| {
				app.choose(Words::UNDO_HISTORY)?;
				for action in ["Create tag one", "Create branch fresh", "Stage base.txt"] {
					app.must_say(action)?;
				}
				app.click("Undo to Here (2 actions)")?.then(|| app.key("cmd-w"))
			},
			by_hand: |place| place.git("tag one"),
			..Self::PLAIN
		},
	];
}
