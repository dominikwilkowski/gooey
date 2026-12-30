use {
	super::Start,
	crate::{
		app::App,
		journey::{Journey, Race, Undo},
		words::Words,
		world::{Outcome, Place},
	},
	std::fs,
};

impl Start {
	/// the twenty lines with other words in the second and in the eighteenth one
	fn worded_twice(second: &str, eighteenth: &str) -> String {
		Self::worded(second).replace("line 18\n", &format!("{eighteenth}\n"))
	}

	/// main has other words in both lines, and the topic has others there in two commits, one for each line
	/// what else is changed on main is in nobody's way
	fn clash_twice(place: &Place) -> Outcome {
		Self::history(place)?;
		place.git("switch --quiet topic")?;
		for eighteenth in ["line 18", "theirs"] {
			place.write("base.txt", &Self::worded_twice("theirs", eighteenth))?;
			place.git("commit --quiet --all --message=theirs")?;
		}
		place.git("switch --quiet main")?;
		place.write("base.txt", &Self::worded_twice("ours", "ours"))?;
		place.git("commit --quiet --all --message=ours")
	}

	/// a picture in one color, two points wide and so many high, in the one form that has only plain letters in it
	fn image(color: u8, height: u32) -> String {
		let mut image = Vec::from(*b"BM");
		// how long it is, where the points begin, how large the heading is, how wide and how high it is
		for number in [54 + 8 * height, 0, 54, 40, 2, height] {
			image.extend(u32::to_le_bytes(number));
		}
		// one layer, 24 bits for each point, not packed
		image.extend([1, 0, 24, 0]);
		image.extend([0; 24]);
		for _ in 0..height {
			image.extend([color, 0, 0, color, 0, 0, 0, 0]);
		}
		String::from_utf8_lossy(&image).into_owned()
	}

	/// main and the topic have added another picture under the same name, each with a size of its own
	fn images(place: &Place) -> Outcome {
		Self::history(place)?;
		place.git("switch --quiet topic")?;
		place.commit(Journey::IMAGE, &Self::image(100, 1))?;
		place.git("switch --quiet main")?;
		place.commit(Journey::IMAGE, &Self::image(20, 2))?;
		place.git_stops("merge --no-edit --no-ff topic")
	}

	/// a cherry-pick stopped at a file that main has deleted
	fn picked_after_a_deletion(place: &Place) -> Outcome {
		Self::clash(place)?;
		place.git("rm --quiet base.txt")?;
		place.git("commit --quiet --message=deleted")?;
		place.git_stops("cherry-pick topic")
	}
}

impl Journey {
	const IMAGE: &str = "picture.bmp";
	const SHOWS: fn(&mut App) -> Outcome = |app| {
		app.click(Words::WORKING_COPY)?;
		app.click("base.txt").map(drop)
	};

	/// a journey through a file in conflict, whose bytes, stages and place in the operation all come back
	/// somebody saves the file in an editor after it was picked and before it is written, which has to stay
	const PICKING: Self = Self {
		first: Self::SHOWS,
		go: |app| app.click(Words::RESOLVE),
		outside: |place| {
			place.write("base.txt", "all solved in an editor\n")?;
			Self::WRITES(place)
		},
		..Self::PLAIN
	};

	fn resolve(place: &Place, content: &str) -> Outcome {
		place.write("base.txt", content)?;
		place.git("add base.txt")
	}

	pub const RESOLVING: &[Self] = &[
		Self {
			name: "pick the lines of a merge",
			start: |place| {
				Start::clash_twice(place)?;
				place.write("main.txt", "from main, and not committed\n")?;
				place.git_stops("merge --no-edit --no-ff topic")
			},
			first: |app| {
				Self::SHOWS(app)?;
				app.must_say("0 of 2 picked")?;
				// the first conflict has no such button anymore once it is picked
				app.click("Use This#1")?;
				app.click("Use This#2")?;
				app.must_say("2 of 2 picked")
			},
			by_hand: |place| Self::resolve(place, &Start::worded_twice("ours", "theirs")),
			// a line below the conflicts leaves them as they are, but not what was picked
			race: Some(Race {
				run: |place| {
					let mut file = fs::read_to_string(place.repo().join("base.txt"))?;
					file.push_str("from an editor\n");
					place.write("base.txt", &file)
				},
				made: "file repo/base.txt",
				says: "The file changed, so pick again. 0 of 2 picked",
			}),
			sha256: true,
			..Self::PICKING
		},
		Self {
			name: "pick the lines of the second step of a rebase",
			start: |place| {
				Start::clash_twice(place)?;
				place.git("switch --quiet topic")?;
				place.git_stops("rebase --quiet main")?;
				Self::resolve(place, &Start::worded_twice("theirs", "ours"))?;
				place.git_stops("rebase --continue")
			},
			first: |app| {
				Self::SHOWS(app)?;
				app.click("Use Both")?;
				app.must_say("1 of 1 picked")
			},
			by_hand: |place| Self::resolve(place, &Start::worded_twice("theirs", "ours\ntheirs")),
			..Self::PICKING
		},
		Self {
			name: "delete the file of a cherry-pick that one side deleted",
			start: Start::picked_after_a_deletion,
			go: |app| app.click("Delete File"),
			by_hand: |place| place.git("rm --quiet base.txt"),
			..Self::PICKING
		},
		Self {
			name: "keep the file of a cherry-pick that one side deleted",
			start: Start::picked_after_a_deletion,
			go: |app| app.click("Use This"),
			by_hand: |place| place.git("add base.txt"),
			..Self::PICKING
		},
		Self {
			name: "keep a file with conflict marks as it is",
			start: |place| {
				Start::clash(place)?;
				place.git_stops("merge --no-edit --no-ff topic")?;
				place.write("base.txt", "a guide\n<<<<<<< mine\nan example\n")
			},
			first: |app| {
				Self::SHOWS(app)?;
				app.must_say("The file still has conflict marks.")
			},
			go: |app| app.click("Keep the File as It Is"),
			by_hand: |place| place.git("add base.txt"),
			..Self::PICKING
		},
		Self {
			name: "pick the lines of a stash",
			start: |place| {
				Start::clash_with_a_stash(place)?;
				place.git_stops("stash apply --quiet")
			},
			first: |app| {
				Self::SHOWS(app)?;
				app.click("Use *#2")?;
				app.must_say("1 of 1 picked")
			},
			by_hand: |place| Self::resolve(place, &Start::worded("later")),
			..Self::PICKING
		},
		Self {
			name: "pick the lines of a revert",
			start: |place| {
				Start::clash_and_change(place)?;
				place.git_stops("revert --no-edit HEAD~1")
			},
			first: |app| {
				Self::SHOWS(app)?;
				app.must_say("Before the commit")?;
				app.click("Use *#2")?;
				app.must_say("1 of 1 picked")
			},
			by_hand: |place| Self::resolve(place, &Start::lines(&[])),
			..Self::PICKING
		},
		Self {
			name: "pick the lines of a squash",
			start: |place| {
				Start::clash_twice(place)?;
				place.git_stops("merge --squash topic")
			},
			first: |app| {
				Self::SHOWS(app)?;
				app.must_say("Squashing topic into main")?;
				app.click("Use This#2")?;
				app.click("Use Both#1")?;
				app.must_say("2 of 2 picked")
			},
			by_hand: |place| Self::resolve(place, &Start::worded_twice("theirs", "ours\ntheirs")),
			..Self::PICKING
		},
		Self {
			name: "take one side of an image",
			start: Start::images,
			first: |app| {
				app.click(Words::WORKING_COPY)?;
				app.click(Self::IMAGE)?;
				// each button has to stand above the picture that it takes
				for (button, size) in [("Use This#1", "2 × 2 pixels"), ("Use This#2", "2 × 1 pixels")] {
					let (left, _, right, _) = app.thing(size)?.place;
					let (across, _) = app.thing(button)?.middle();
					if !(left..right).contains(&across) {
						return app.lost(format!("{button:?} is not above {size:?}"));
					}
				}
				Ok(())
			},
			go: |app| app.click("Use This#2"),
			by_hand: |place| {
				place.write(Self::IMAGE, &Start::image(100, 1))?;
				place.git("add picture.bmp")
			},
			outside: |place| {
				place.write(Self::IMAGE, &Start::image(60, 2))?;
				Self::WRITES(place)
			},
			..Self::PICKING
		},
		Self {
			name: "finish a revert with picks",
			start: Start::clash_and_change,
			first: |app| {
				Self::REVERTS(app)?;
				app.click(Words::REVERT)?;
				Self::SHOWS(app)?;
				app.click("Use *#2")?;
				app.click(Words::RESOLVE).map(drop)
			},
			go: |app| {
				app.click(Words::COMMIT)?.then(|| {
					// the way back to the conflict is still in the menu, and must leave the commit alone
					let reached = app.take_back("Undo Resolve base.txt")?;
					match app.says_it_stays() {
						true => Ok(reached),
						false => app.lost("the undo of the picks said nothing"),
					}
				})
			},
			by_hand: |place| {
				place.git_stops("revert --no-edit HEAD~1")?;
				Self::resolve(place, &Start::lines(&[]))?;
				place.git("commit --quiet")
			},
			..Self::ENDS
		},
		Self {
			name: "finish a rebase with picks",
			start: Start::clash_on_topic,
			first: |app| {
				Self::REBASES(app)?;
				app.click(Words::REBASE)?;
				Self::SHOWS(app)?;
				app.click("Use *#2")?;
				app.click(Words::RESOLVE).map(drop)
			},
			go: |app| app.click("Continue"),
			by_hand: |place| {
				place.git_stops("rebase --quiet main")?;
				Self::resolve(place, &Start::worded("theirs"))?;
				place.git("rebase --continue")
			},
			undo: Undo::Back(&[]),
			..Self::ENDS
		},
	];
}
