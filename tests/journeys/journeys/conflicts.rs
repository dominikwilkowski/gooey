use {
	super::Start,
	crate::{
		app::{App, Reached},
		journey::{Journey, Undo},
		words::Words,
		world::{Outcome, Place},
	},
};

impl Journey {
	const MERGES: fn(&mut App) -> Outcome = |app| {
		app.choose_on("topic", "Merge “topic” into “main”…")?;
		app.tick(Words::MERGE_COMMIT, true)
	};
	pub(super) const REBASES: fn(&mut App) -> Outcome =
		|app| app.choose_on("main", "Rebase “topic” onto “main”…").map(drop);
	const PICKS: fn(&mut App) -> Outcome = |app| {
		app.click("topic")?;
		app.choose_on("theirs", Words::CHERRY_PICK_ITEM)?;
		app.tick(Words::COMMITS_PICK, true)
	};
	pub(super) const REVERTS: fn(&mut App) -> Outcome = |app| {
		app.click(Words::HISTORY)?;
		app.choose_on("ours", Words::REVERT_ITEM)?;
		app.tick(Words::COMMITS_REVERT, true)
	};

	/// a journey that stops in a conflict and is aborted, which stops at every place that an abort has
	const STOPS: Self = Self { start: Start::clash_and_change, aborts: true, ..Self::PLAIN };

	/// a journey that starts with such a stop and with the solution of it, made in a terminal
	pub(super) const ENDS: Self = Self { undo: Undo::Never, outside: Self::WRITES, ..Self::STOPS };

	/// the panel says what happened, in which files, and how to go on and back in a terminal
	fn stopped(reached: Reached, app: &App, between: &str, commands: &[&str]) -> Outcome<Reached> {
		reached.then(|| {
			let always = [
				"Git couldn't merge 1 file on its own.",
				"base.txt",
				between,
				"git add --sparse -- base.txt",
				"Open in Terminal",
			];
			let words = always.iter().chain(commands);
			words.copied().try_for_each(|words| app.must_say(words))?;
			Ok(Reached::Rest)
		})
	}

	/// somebody solves the conflict in an editor and a terminal, which the app has to notice without a click
	fn solved(app: &mut App) -> Outcome {
		Self::solve(app.place)?;
		app.sees("the solution", |screen| screen.says(Words::SOLVED))
	}

	fn solve(place: &Place) -> Outcome {
		place.write("base.txt", &Start::worded("both"))?;
		place.git("add base.txt")
	}

	/// git's abort goes by the times of the files, which are others in a copy until git was asked for the status
	fn look(place: &Place) -> Outcome {
		place.git("status --short")
	}

	fn abort(place: &Place) -> Outcome {
		Self::look(place)?;
		place.git("merge --abort")
	}

	pub const CONFLICTS: &[Self] = &[
		Self {
			name: "merge in conflict",
			ask: &[Self::MERGES],
			go: |app| {
				let reached = app.click(Words::MERGE)?;
				let commands = ["git merge --continue", "git merge --abort"];
				Self::stopped(reached, app, "Changed in main and in topic", &commands)
			},
			by_hand: |place| place.git_stops("merge --no-edit --no-ff topic"),
			..Self::STOPS
		},
		Self {
			name: "finish a merge",
			first: |app| {
				Self::MERGES(app)?;
				app.click(Words::MERGE)?;
				Self::solved(app)
			},
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| {
				place.git_stops("merge --no-edit --no-ff topic")?;
				Self::solve(place)?;
				place.git("commit --quiet")
			},
			hook: Some("pre-commit"),
			..Self::ENDS
		},
		Self {
			name: "abort a merge begun in a terminal",
			start: |place| {
				Start::clash_and_change(place)?;
				place.git_stops("merge --no-edit topic")
			},
			first: |app| Self::look(app.place),
			ask: &[|app| app.click(Words::ABORT).map(drop)],
			warns: &[
				Words::LOSES[0],
				"Everything goes back to where it was before the merge began.",
				Words::LOSES[1],
				"base.txt",
			],
			go: |app| app.click(Words::ABORTS),
			by_hand: Self::abort,
			loses: &["file repo/base.txt"],
			undo: Undo::Never,
			// somebody was faster
			outside: |place| {
				Self::abort(place)?;
				Self::WRITES(place)
			},
			..Self::PLAIN
		},
		Self {
			name: "rebase in conflict",
			start: Start::clash_on_topic,
			ask: &[Self::REBASES],
			go: |app| {
				let reached = app.click(Words::REBASE)?;
				let commands = ["git rebase --continue", "git rebase --abort"];
				Self::stopped(reached, app, "Changed in main and in commit", &commands)
			},
			by_hand: |place| place.git_stops("rebase --quiet main"),
			..Self::STOPS
		},
		Self {
			name: "finish a rebase",
			start: Start::clash_on_topic,
			first: |app| {
				Self::REBASES(app)?;
				app.click(Words::REBASE)?;
				Self::solved(app)
			},
			go: |app| app.click("Continue"),
			by_hand: |place| {
				place.git_stops("rebase --quiet main")?;
				Self::solve(place)?;
				place.git("rebase --continue")
			},
			undo: Undo::Back(&[]),
			..Self::ENDS
		},
		Self {
			name: "cherry-pick in conflict",
			ask: &[Self::PICKS],
			go: |app| {
				let reached = app.click(Words::CHERRY_PICK)?;
				let commands = ["git cherry-pick --continue", "git cherry-pick --abort"];
				Self::stopped(reached, app, "Changed in main and in commit", &commands)
			},
			by_hand: |place| place.git_stops("cherry-pick topic"),
			..Self::STOPS
		},
		Self {
			name: "finish a cherry-pick",
			first: |app| {
				Self::PICKS(app)?;
				app.click(Words::CHERRY_PICK)?;
				Self::solved(app)
			},
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| {
				place.git_stops("cherry-pick topic")?;
				Self::solve(place)?;
				place.git("commit --quiet")
			},
			..Self::ENDS
		},
		Self {
			name: "revert in conflict",
			ask: &[Self::REVERTS],
			go: |app| {
				let reached = app.click(Words::REVERT)?;
				let commands = ["git revert --continue", "git revert --abort"];
				Self::stopped(reached, app, "Changed in main and in the state before", &commands)
			},
			by_hand: |place| place.git_stops("revert --no-edit HEAD~1"),
			..Self::STOPS
		},
		Self {
			name: "finish a revert",
			first: |app| {
				Self::REVERTS(app)?;
				app.click(Words::REVERT)?;
				Self::solved(app)
			},
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| {
				place.git_stops("revert --no-edit HEAD~1")?;
				Self::solve(place)?;
				place.git("commit --quiet")
			},
			..Self::ENDS
		},
		Self {
			name: "stash in conflict",
			start: Start::clash_with_a_stash,
			ask: &[|app| {
				app.click(Words::APPLY_STASH_IN_BAR)?;
				app.tick(Words::DELETES_STASH, false)?;
				app.tick(Words::RESTAGES, false)
			}],
			go: |app| {
				let reached = app.click(Words::APPLY_STASH)?;
				let commands = ["The stash is still in the list.", "git reset --merge"];
				Self::stopped(reached, app, "Changed in main and in the stash", &commands)
			},
			by_hand: |place| place.git_stops("stash apply --quiet"),
			..Self::STOPS
		},
		Self {
			name: "solve a stash in a terminal",
			start: |place| {
				Start::clash_with_a_stash(place)?;
				place.git_stops("stash apply --quiet")
			},
			ask: &[|app| app.must_say("Applying “later” to main stopped.")],
			// nothing is left to do in the app, which only has to notice
			go: |app| {
				app.place.git("add base.txt")?;
				app.sees("the end of the conflict", |screen| !screen.says("Applying “later” to main stopped."))?;
				Ok(Reached::Rest)
			},
			by_hand: |place| place.git("add base.txt"),
			undo: Undo::Never,
			outside: Self::WRITES,
			..Self::PLAIN
		},
	];
}
