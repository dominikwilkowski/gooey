use {
	super::Start,
	crate::{journey::Journey, words::Words},
};

impl Journey {
	pub const HISTORY: &[Self] = &[
		Self {
			name: "cherry-pick",
			start: Start::history,
			ask: &[|app| {
				app.click("topic")?;
				app.choose_on("topic.txt", Words::CHERRY_PICK_ITEM)?;
				app.tick(Words::COMMITS_PICK, true)
			}],
			go: |app| app.click(Words::CHERRY_PICK),
			by_hand: |place| place.git("cherry-pick topic"),
			..Self::PLAIN
		},
		Self {
			name: "cherry-pick without a commit",
			start: Start::history,
			ask: &[|app| {
				app.click("topic")?;
				app.choose_on("topic.txt", Words::CHERRY_PICK_ITEM)?;
				app.tick(Words::COMMITS_PICK, false)
			}],
			go: |app| app.click(Words::CHERRY_PICK),
			by_hand: |place| place.git("cherry-pick --no-commit topic"),
			..Self::PLAIN
		},
		Self {
			name: "revert",
			start: Start::history,
			ask: &[|app| {
				app.click(Words::HISTORY)?;
				app.choose_on("main.txt", Words::REVERT_ITEM)?;
				app.tick(Words::COMMITS_REVERT, true)
			}],
			go: |app| app.click(Words::REVERT),
			by_hand: |place| place.git("revert --no-edit HEAD"),
			..Self::PLAIN
		},
		Self {
			name: "revert without a commit",
			start: Start::history,
			ask: &[|app| {
				app.click(Words::HISTORY)?;
				app.choose_on("main.txt", Words::REVERT_ITEM)?;
				app.tick(Words::COMMITS_REVERT, false)
			}],
			go: |app| app.click(Words::REVERT),
			by_hand: |place| {
				place.git("revert --no-commit HEAD")?;
				// the app leaves nothing in progress, so that the next commit is an ordinary one
				place.git("update-ref --no-deref -d REVERT_HEAD")
			},
			..Self::PLAIN
		},
		Self {
			name: "reset and keep the changes",
			start: Start::on_topic,
			ask: &[|app| {
				app.click(Words::HISTORY)?;
				app.choose_on("topic.txt", Words::RESET_ITEM)?;
				app.tick(Words::KEEPS_CHANGES, true)
			}],
			go: |app| app.click(Words::RESET),
			by_hand: |place| place.git("reset --quiet --soft HEAD~1"),
			rewrites: true,
			..Self::PLAIN
		},
		Self {
			name: "reset and leave the changes",
			start: Start::on_topic,
			ask: &[|app| {
				app.click(Words::HISTORY)?;
				app.choose_on("topic.txt", Words::RESET_ITEM)?;
				app.tick(Words::KEEPS_CHANGES, false)
			}],
			go: |app| app.click(Words::RESET),
			by_hand: |place| {
				// git compares the times of the files of a copy only after a look at them
				place.git("status --short")?;
				place.git("reset --quiet --keep HEAD~1")
			},
			rewrites: true,
			..Self::PLAIN
		},
		Self {
			name: "reset what is pushed",
			start: Start::pushed_topic,
			ask: &[
				|app| {
					app.click(Words::HISTORY)?;
					app.choose_on("base.txt", Words::RESET_ITEM)?;
					app.tick(Words::KEEPS_CHANGES, false)
				},
				|app| app.click(Words::RESET).map(drop),
			],
			warns: &[
				"Take Pushed Commits off “topic”?",
				"may already be on a remote, so others may have them too",
				"Undo brings the commits back here.",
			],
			go: |app| app.click("Reset Anyway"),
			by_hand: |place| {
				// git compares the times of the files of a copy only after a look at them
				place.git("status --short")?;
				place.git("reset --quiet --keep HEAD~1")
			},
			rewrites: true,
			..Self::PLAIN
		},
		Self {
			name: "reset main",
			start: Start::staged,
			ask: &[
				|app| {
					app.click(Words::HISTORY)?;
					app.choose_on("base.txt", Words::RESET_ITEM)?;
					app.tick(Words::KEEPS_CHANGES, true)
				},
				|app| app.click(Words::RESET).map(drop),
			],
			warns: &[Words::REWRITES_MAIN, Words::TAKES_FROM_MAIN],
			go: |app| app.click(Words::REWRITES),
			by_hand: |place| place.git("reset --quiet --soft HEAD~1"),
			rewrites: true,
			..Self::PLAIN
		},
	];
}
