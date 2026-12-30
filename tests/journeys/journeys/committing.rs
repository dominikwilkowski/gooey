use {
	super::Start,
	crate::{journey::Journey, words::Words},
};

impl Journey {
	pub const COMMITTING: &[Self] = &[
		Self {
			name: "commit",
			start: Start::staged,
			ask: &[Self::SHOWS_CHANGES, |app| app.fill(Words::SUBJECT, "Hello").map(drop)],
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| place.git("commit --quiet --message=Hello"),
			hook: Some("pre-commit"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "commit files with strange names",
			start: |place| {
				Start::strange(place)?;
				place.git("add --all")
			},
			ask: &[Self::SHOWS_CHANGES, |app| app.fill(Words::SUBJECT, "Hello").map(drop)],
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| place.git("commit --quiet --message=Hello"),
			..Self::PLAIN
		},
		Self {
			name: "amend",
			start: Start::staged,
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.key("cmd-shift-c")?;
				app.tick(Words::AMEND, true)
			}],
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| place.git("commit --quiet --amend --no-edit"),
			hook: Some("pre-commit"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "amend what is pushed",
			start: |place| {
				Start::remote(place)?;
				place.write("base.txt", "all new\n")?;
				place.git("add --all")
			},
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.key("cmd-shift-c")?;
				app.tick(Words::AMEND, true)?;
				app.click(Words::COMMIT).map(drop)
			}],
			warns: &[Words::REWRITES_MAIN, "takes the commit out from under everyone who has it"],
			go: |app| app.click(Words::REWRITES),
			by_hand: |place| place.git("commit --quiet --amend --no-edit"),
			..Self::PLAIN
		},
		Self {
			name: "commit without a branch",
			start: |place| {
				Start::staged(place)?;
				place.git("switch --quiet --detach")
			},
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.fill(Words::SUBJECT, "Hello")?;
				app.click(Words::COMMIT).map(drop)
			}],
			warns: &["Commit to a Detached HEAD?"],
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| place.git("commit --quiet --message=Hello"),
			..Self::PLAIN
		},
	];
}
