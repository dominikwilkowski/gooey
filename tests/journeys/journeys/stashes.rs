use {
	super::Start,
	crate::{journey::Journey, words::Words},
};

impl Journey {
	pub const STASHES: &[Self] = &[
		Self {
			name: "save a stash",
			start: Start::staged,
			ask: &[
				|app| app.click(Words::SAVE_STASH_IN_BAR).map(drop),
				|app| {
					app.fill(Words::MESSAGE, "later")?;
					app.tick("Include Untracked Files", true)
				},
			],
			go: |app| app.click("Save Stash"),
			by_hand: |place| place.git("stash push --quiet --include-untracked --message later"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "stash files with strange names",
			start: Start::strange,
			ask: &[Self::PICKS_STRANGE, |app| {
				app.choose_on(Self::FIRST_STRANGE, "Stash 5 Files…")?;
				app.fill(Words::MESSAGE, "later").map(drop)
			}],
			go: |app| app.click("Save Stash"),
			by_hand: |place| place.git("stash push --quiet --message later"),
			..Self::PLAIN
		},
		Self {
			name: "apply a stash",
			start: Start::stashed,
			ask: &[|app| {
				app.click(Words::STASHES)?;
				app.drag("later", Words::WORKING_COPY)?;
				app.tick(Words::DELETES_STASH, false)?;
				app.tick(Words::RESTAGES, false)
			}],
			go: |app| app.click(Words::APPLY_STASH),
			by_hand: |place| place.git("stash apply --quiet"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "apply a stash and delete it",
			start: Start::stashed,
			ask: &[|app| {
				app.click(Words::APPLY_STASH_IN_BAR)?;
				app.tick(Words::DELETES_STASH, true)?;
				app.tick(Words::RESTAGES, true)
			}],
			go: |app| app.click(Words::APPLY_STASH),
			by_hand: |place| place.git("stash pop --quiet --index"),
			..Self::PLAIN
		},
		Self {
			name: "delete a stash",
			start: Start::stashed,
			ask: &[|app| {
				app.click(Words::STASHES)?;
				app.choose_on("later", "Delete Stash…").map(drop)
			}],
			go: |app| app.click("Delete Stash"),
			by_hand: |place| place.git("stash drop --quiet"),
			..Self::PLAIN
		},
	];
}
