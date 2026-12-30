use {
	super::Start,
	crate::{
		journey::Journey,
		screen::Held,
		words::Words,
		world::{Outcome, Place},
	},
	std::fs,
};

impl Start {
	/// a list of what git leaves alone whose last line has no end, and two new files in a folder
	fn ignoring(place: &Place) -> Outcome {
		Self::staged(place)?;
		place.write(".gitignore", "/build/")?;
		place.git("add .gitignore")?;
		place.write("notes/one [1].txt", "one\n")?;
		place.write("notes/two.log", "two\n")
	}
}

impl Journey {
	/// adds a line to the list that never leaves this mac
	fn excludes(place: &Place, line: &str) -> Outcome {
		let list = place.repo().join(".git/info/exclude");
		let old = fs::read_to_string(&list)?;
		Ok(fs::write(list, old + line)?)
	}

	pub const STAGING: &[Self] = &[
		Self {
			name: "stage a file",
			start: Start::changed,
			ask: &[Self::SHOWS_CHANGES],
			go: |app| app.tick_file("base.txt"),
			by_hand: |place| place.git("add base.txt"),
			..Self::PLAIN
		},
		Self {
			name: "unstage a file",
			start: Start::staged,
			ask: &[Self::SHOWS_CHANGES],
			go: |app| app.choose_on("base.txt", "Unstage*"),
			by_hand: |place| place.git("restore --staged base.txt"),
			..Self::PLAIN
		},
		Self {
			name: "stage a chunk",
			start: Start::changed,
			ask: &[Self::SHOWS_CHANGES, |app| app.click("base.txt").map(drop)],
			go: |app| app.click("Stage Chunk#2"),
			by_hand: |place| place.stage("base.txt", &Start::lines(&[18])),
			..Self::PLAIN
		},
		Self {
			name: "stage lines",
			start: Start::changed,
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.click("base.txt")?;
				app.click("line 3")?;
				app.click_with("changed 3", Held { command: true, ..Held::default() }).map(drop)
			}],
			go: |app| app.click("Stage Lines"),
			by_hand: |place| place.stage("base.txt", &Start::lines(&[3])),
			..Self::PLAIN
		},
		Self {
			name: "unstage a chunk",
			start: Start::staged,
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.click("base.txt")?;
				app.click("Staged").map(drop)
			}],
			go: |app| app.click("Unstage Chunk"),
			by_hand: |place| place.stage("base.txt", &Start::lines(&[])),
			..Self::PLAIN
		},
		Self {
			name: "stage everything",
			start: Start::staged,
			ask: &[Self::SHOWS_CHANGES],
			go: |app| app.click("Stage All"),
			by_hand: |place| place.git("add --all"),
			..Self::PLAIN
		},
		Self {
			name: "stage files with strange names",
			start: Start::strange,
			ask: &[Self::PICKS_STRANGE],
			go: |app| app.choose_on(Self::FIRST_STRANGE, "Stage 5 Files"),
			by_hand: |place| place.git("add --update"),
			..Self::PLAIN
		},
		Self {
			name: "discard files with strange names",
			start: Start::strange,
			ask: &[Self::PICKS_STRANGE, |app| app.choose_on(Self::FIRST_STRANGE, "Discard Local Changes…").map(drop)],
			go: |app| app.click(Words::DISCARD),
			by_hand: |place| place.git("reset --quiet --hard"),
			..Self::PLAIN
		},
		Self {
			name: "discard a file",
			start: Start::staged,
			ask: &[Self::SHOWS_CHANGES, |app| app.choose_on("base.txt", "Discard Local Changes…").map(drop)],
			go: |app| app.click(Words::DISCARD),
			by_hand: |place| place.git("restore --staged --worktree --source=HEAD base.txt"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "discard everything",
			start: Start::staged,
			ask: &[|app| app.choose("Discard All Local Changes…").map(drop)],
			go: |app| app.click("Discard All Changes"),
			by_hand: |place| place.git("reset --quiet --hard"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "discard a chunk",
			start: Start::changed,
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.click("base.txt")?;
				app.click("Discard Chunk#1").map(drop)
			}],
			go: |app| app.click(Words::DISCARD),
			by_hand: |place| place.write("base.txt", &Start::lines(&[18])),
			..Self::PLAIN
		},
		Self {
			name: "discard a line",
			start: Start::changed,
			ask: &[Self::SHOWS_CHANGES, |app| {
				app.click("base.txt")?;
				// a click on the only picked line lets go of it, and it is still picked after a cancel
				app.click("changed 2")?;
				app.click("changed 3")?;
				app.click("Discard Lines").map(drop)
			}],
			go: |app| app.click(Words::DISCARD),
			by_hand: |place| {
				let lines = Start::lines(&[2, 3, 18]);
				place.write("base.txt", &lines.replace("changed 3\n", ""))
			},
			..Self::PLAIN
		},
		Self {
			name: "ignore a file",
			start: Start::ignoring,
			ask: &[Self::SHOWS_CHANGES],
			go: |app| {
				app.choose_on("notes/one [1].txt", "Ignore")?;
				app.click("“one [1].txt”")?;
				app.thing("notes/two.log")?;
				app.must_lack("notes/one [1].txt")
			},
			by_hand: |place| place.write(".gitignore", "/build/\n/notes/one \\[1].txt\n"),
			..Self::PLAIN
		},
		Self {
			name: "exclude every file with an ending",
			start: Start::ignoring,
			ask: &[Self::SHOWS_CHANGES],
			go: |app| {
				app.choose_on("notes/two.log", "Exclude")?;
				app.click("All “.log” Files")?;
				app.must_lack("notes/two.log")
			},
			by_hand: |place| Self::excludes(place, "*.log\n"),
			..Self::PLAIN
		},
		Self {
			name: "exclude a file that git tracks",
			start: Start::ignoring,
			ask: &[Self::SHOWS_CHANGES],
			go: |app| {
				app.choose_on("base.txt", "Exclude")?;
				app.click("“base.txt”")
			},
			by_hand: |place| Self::excludes(place, "/base.txt\n"),
			..Self::PLAIN
		},
	];
}
