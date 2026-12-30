use {
	super::Start,
	crate::{
		app::App,
		journey::{Journey, Undo},
		words::Words,
		world::{Outcome, Place},
	},
	std::fs,
};

impl Start {
	/// the topic is checked out in a folder beside the repository
	fn beside(place: &Place) -> Outcome {
		Self::changed(place)?;
		place.git("worktree add --quiet ../tree topic")
	}

	/// with a file that is changed there, one that is staged and one that git doesn't know
	fn busy_beside(place: &Place) -> Outcome {
		Self::beside(place)?;
		fs::write(place.root.join("tree/staged.txt"), "staged in the tree\n")?;
		place.git_in("tree", "add staged.txt")?;
		fs::write(place.root.join("tree/topic.txt"), "changed in the tree\n")?;
		Ok(fs::write(place.root.join("tree/new.txt"), "nobody knows me\n")?)
	}
}

impl Journey {
	const REMOVES_TREE: fn(&mut App) -> Outcome = |app| app.choose_on("tree", "Remove…").map(drop);

	/// somebody goes on working in the worktree while the question about it is open
	const WRITES_IN_TREE: fn(&Place) -> Outcome =
		|place| Ok(fs::write(place.root.join("tree/late.txt"), "just written\n")?);

	pub const WORKTREES: &[Self] = &[
		Self {
			name: "create a worktree",
			start: Start::changed,
			ask: &[
				|app| app.choose("Create New Worktree…").map(drop),
				|app| {
					app.click("Existing Branch")?;
					app.select("Branch:", "topic")?;
					app.fill(Words::FOLDER, &app.place.root.join("tree").to_string_lossy()).map(drop)
				},
			],
			go: |app| app.click(Words::CREATE_WORKTREE),
			by_hand: |place| place.git("worktree add --quiet ../tree topic"),
			..Self::PLAIN
		},
		Self {
			name: "create a worktree with a new branch",
			start: Start::changed,
			ask: &[
				|app| app.choose_on("topic", "Create New Worktree from “topic”…").map(drop),
				|app| {
					app.click("New Branch")?;
					app.fill(Words::NAME, "fresh")?;
					app.fill(Words::FOLDER, &app.place.root.join("tree").to_string_lossy()).map(drop)
				},
			],
			go: |app| app.click(Words::CREATE_WORKTREE),
			by_hand: |place| place.git("worktree add --quiet --no-track -b fresh ../tree topic"),
			..Self::PLAIN
		},
		Self {
			name: "commit in a worktree",
			start: Start::busy_beside,
			first: |app| app.double_click("tree").map(drop),
			ask: &[Self::SHOWS_CHANGES, |app| app.fill(Words::SUBJECT, "Hello").map(drop)],
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| place.git_in("tree", "commit --quiet --message=Hello"),
			way: |app| match app.thing("tree (topic)") {
				Ok(_) => Ok(()),
				Err(_) => app.double_click("tree").map(drop),
			},
			..Self::PLAIN
		},
		Self {
			name: "remove a worktree",
			start: Start::beside,
			ask: &[Self::REMOVES_TREE],
			warns: &[
				"Everything in it is committed and the branch “topic” stays.",
				"Undo brings the worktree back in the same folder, on “topic”.",
			],
			go: |app| app.click(Words::REMOVE_WORKTREE),
			by_hand: |place| place.git("worktree remove ../tree"),
			outside: Self::WRITES_IN_TREE,
			..Self::PLAIN
		},
		Self {
			name: "remove a worktree with changes",
			start: Start::busy_beside,
			ask: &[Self::REMOVES_TREE],
			warns: &[
				"you lose everything listed below.",
				"Nothing on the list comes back with it.",
				"Uncommitted changes (2)",
				"staged.txt",
				"topic.txt",
				"Untracked files (1)",
				"new.txt",
			],
			go: |app| app.click(Words::REMOVE_WORKTREE),
			by_hand: |place| place.git("worktree remove --force ../tree"),
			undo: Undo::Back(&[
				"file tree/new.txt",
				"file tree/topic.txt",
				"tree index 0 topic.txt",
				"file tree/staged.txt",
				"tree index 0 staged.txt",
			]),
			loses: &["file tree/new.txt", "file tree/topic.txt", "file tree/staged.txt"],
			outside: Self::WRITES_IN_TREE,
			..Self::PLAIN
		},
		Self {
			name: "remove a worktree with commits on no branch",
			start: |place| {
				Start::changed(place)?;
				place.git("worktree add --quiet --detach ../tree topic")?;
				fs::write(place.root.join("tree/lone.txt"), "on no branch\n")?;
				place.git_in("tree", "add --all")?;
				place.git_in("tree", "commit --quiet --message=lone")
			},
			ask: &[Self::REMOVES_TREE],
			warns: &[
				"Commits on no branch (1)",
				"lone",
				"From the list, Undo only brings back that commit with the ones before it.",
			],
			go: |app| app.click(Words::REMOVE_WORKTREE),
			by_hand: |place| place.git("worktree remove ../tree"),
			outside: Self::WRITES_IN_TREE,
			..Self::PLAIN
		},
	];
}
