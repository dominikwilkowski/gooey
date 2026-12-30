use {
	super::Start,
	crate::{
		app::Reached,
		journey::{Journey, Undo},
		screen::Held,
		words::Words,
	},
};

impl Journey {
	pub const BRANCHES: &[Self] = &[
		Self {
			name: "create a branch",
			start: Start::staged,
			ask: &[|app| app.choose("Create New Branch…").map(drop), |app| app.fill(Words::NAME, "fresh").map(drop)],
			go: |app| app.click(Words::CREATE_BRANCH),
			by_hand: |place| place.git("switch --quiet --create fresh --no-track main"),
			hook: Some("post-checkout"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "create a branch and stay",
			start: Start::history,
			ask: &[|app| {
				app.choose_on("topic", "Create New Branch from “topic”…")?;
				app.fill(Words::NAME, "fresh")?;
				app.tick("Check Out Branch", false)
			}],
			go: |app| app.click(Words::CREATE_BRANCH),
			by_hand: |place| place.git("branch --no-track fresh topic"),
			..Self::PLAIN
		},
		Self {
			name: "switch",
			start: Start::history,
			go: |app| app.double_click("topic"),
			by_hand: |place| place.git("switch --quiet topic"),
			hook: Some("post-checkout"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "switch with changes put aside",
			start: Start::in_the_way,
			ask: &[|app| {
				app.double_click("topic")?;
				app.fill(Words::MESSAGE, "later")?;
				app.tick(Words::REAPPLIES, false)
			}],
			go: |app| app.click(Words::STASH_CHANGES),
			by_hand: |place| {
				place.git("stash push --quiet --include-untracked --message later")?;
				place.git("switch --quiet topic")
			},
			// the switch and then the stash
			undos: 2,
			..Self::PLAIN
		},
		Self {
			name: "switch with changes brought along",
			start: |place| {
				Start::staged(place)?;
				place.git("branch --quiet --force topic HEAD~1")
			},
			ask: &[|app| {
				app.double_click("topic")?;
				app.tick(Words::REAPPLIES, true)
			}],
			go: |app| app.click(Words::STASH_CHANGES),
			by_hand: |place| {
				place.git("stash push --quiet --include-untracked")?;
				place.git("switch --quiet topic")?;
				place.git("stash pop --quiet")
			},
			..Self::PLAIN
		},
		Self {
			name: "switch with changes in conflict",
			start: Start::in_the_way,
			ask: &[|app| {
				app.double_click("topic")?;
				app.fill(Words::MESSAGE, "later")?;
				app.tick(Words::REAPPLIES, true)
			}],
			go: |app| {
				let reached = app.click(Words::STASH_CHANGES)?;
				if reached == Reached::Rest {
					app.must_say("base.txt")?;
					app.must_say("Open in Terminal")?;
				}
				Ok(reached)
			},
			by_hand: |place| {
				place.git("stash push --quiet --include-untracked --message later")?;
				place.git("switch --quiet topic")?;
				place.git_stops("stash pop --quiet")
			},
			..Self::PLAIN
		},
		Self {
			name: "switch with changes in the way",
			start: Start::in_the_way,
			ask: &[|app| app.double_click("topic").map(drop)],
			go: |app| app.click("Don't Stash"),
			// git leaves everything as it is
			by_hand: |place| place.git_stops("switch --quiet topic"),
			is_refused: true,
			..Self::PLAIN
		},
		Self {
			name: "check out a commit",
			start: Start::history,
			ask: &[|app| app.click(Words::HISTORY).map(drop)],
			go: |app| app.choose_on("base.txt", "Check Out*"),
			by_hand: |place| place.git("switch --quiet --detach main~1"),
			..Self::PLAIN
		},
		Self {
			name: "track a remote branch",
			start: |place| {
				Start::remote(place)?;
				place.git("push --quiet origin topic")?;
				place.git("branch --quiet --delete --force topic")
			},
			ask: &[|app| app.choose_on("topic", "Track*").map(drop)],
			go: |app| app.click("Create"),
			by_hand: |place| place.git("branch --quiet --track topic origin/topic"),
			..Self::PLAIN
		},
		Self {
			name: "rename a branch",
			start: |place| {
				Start::history(place)?;
				place.git("config branch.topic.description later")
			},
			ask: &[|app| app.choose_on("topic", "Rename “topic”…").map(drop), |app| app.fill(Words::NAME, "other").map(drop)],
			go: |app| app.click("Rename"),
			by_hand: |place| place.git("branch --move topic other"),
			..Self::PLAIN
		},
		Self {
			name: "rename the branch that is checked out",
			start: |place| {
				Start::pushed_topic(place)?;
				place.write("base.txt", &Start::lines(&[2]))
			},
			ask: &[|app| {
				app.choose_on("topic#1", "Rename “topic”…")?;
				app.fill(Words::NAME, "other").map(drop)
			}],
			go: |app| app.click("Rename"),
			by_hand: |place| place.git("branch --move other"),
			..Self::PLAIN
		},
		Self {
			name: "delete a branch",
			start: |place| {
				Start::history(place)?;
				place.git("branch --quiet --force topic HEAD~1")
			},
			ask: &[|app| {
				app.choose_on("topic", "Delete “topic”…")?;
				app.tick(Words::FORCES_DELETION, false)
			}],
			warns: &["Deletes the local branch “topic”. Remote branches stay."],
			go: |app| app.click(Words::DELETE_BRANCH),
			by_hand: |place| place.git("branch --quiet --delete topic"),
			..Self::PLAIN
		},
		Self {
			name: "delete a branch with commits of its own",
			start: Start::history,
			ask: &[|app| {
				app.choose_on("topic", "Delete “topic”…")?;
				app.tick(Words::FORCES_DELETION, false)
			}],
			go: |app| {
				app.click(Words::DELETE_BRANCH)?.then(|| {
					app.must_say(
						"The branch “topic” has commits that aren't on any other branch, remote branch or tag, so it wasn't deleted.",
					)?;
					Ok(Reached::Rest)
				})
			},
			by_hand: |place| place.git_stops("branch --quiet --delete topic"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "delete a branch by force",
			start: |place| {
				Start::remote(place)?;
				place.git("branch --quiet --set-upstream-to=origin/main topic")?;
				place.git("config branch.topic.description later")
			},
			ask: &[|app| {
				app.choose_on("topic", "Delete “topic”…")?;
				app.tick(Words::FORCES_DELETION, true)
			}],
			go: |app| app.click(Words::DELETE_BRANCH),
			by_hand: |place| place.git("branch --quiet --delete --force topic"),
			..Self::PLAIN
		},
		Self {
			name: "merge by going forward",
			start: |place| {
				Start::history(place)?;
				place.git("reset --quiet --hard HEAD~1")?;
				place.write("base.txt", &Start::lines(&[2]))
			},
			ask: &[
				|app| app.choose_on("topic", "Merge “topic” into “main”…").map(drop),
				|app| app.tick(Words::MERGE_COMMIT, false),
			],
			go: |app| app.click(Words::MERGE),
			by_hand: |place| place.git("merge --quiet topic"),
			..Self::PLAIN
		},
		Self {
			name: "merge with a merge commit",
			start: |place| {
				Start::history(place)?;
				place.git("reset --quiet --hard HEAD~1")
			},
			ask: &[|app| {
				app.choose_on("topic", "Merge “topic” into “main”…")?;
				app.tick(Words::MERGE_COMMIT, true)
			}],
			go: |app| app.click(Words::MERGE),
			by_hand: |place| place.git("merge --quiet --no-edit --no-ff topic"),
			hook: Some("pre-merge-commit"),
			aborts: true,
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "merge by drag and drop",
			start: Start::changed,
			ask: &[|app| {
				app.drag("topic", "main")?;
				app.tick(Words::MERGE_COMMIT, false)
			}],
			go: |app| app.click(Words::MERGE),
			by_hand: |place| place.git("merge --quiet --no-edit topic"),
			..Self::PLAIN
		},
		Self {
			name: "squash",
			start: Start::changed,
			ask: &[|app| {
				app.choose_on("topic", "Merge “topic” into “main”…")?;
				app.tick(Words::MERGE_COMMIT, false)?;
				app.tick(Words::SQUASHES, true)
			}],
			go: |app| app.click(Words::MERGE),
			by_hand: |place| place.git("merge --quiet --squash topic"),
			// the app removes the message that git leaves for the next commit, which nobody may make right away
			differs: &["SQUASH_MSG"],
			..Self::PLAIN
		},
		Self {
			name: "rebase",
			start: |place| {
				Start::history(place)?;
				place.git("switch --quiet topic")
			},
			ask: &[|app| app.choose_on("main", "Rebase “topic” onto “main”…").map(drop)],
			go: |app| app.click(Words::REBASE),
			by_hand: |place| place.git("rebase --quiet main"),
			hook: Some("pre-rebase"),
			rewrites: true,
			..Self::PLAIN
		},
		Self {
			name: "rebase by drag and drop",
			start: |place| {
				Start::history(place)?;
				place.git("switch --quiet topic")
			},
			ask: &[|app| {
				let option = Held { option: true, ..Held::default() };
				app.drag_with("main", "topic", option).map(drop)
			}],
			go: |app| app.click(Words::REBASE),
			by_hand: |place| place.git("rebase --quiet main"),
			rewrites: true,
			..Self::PLAIN
		},
		Self {
			name: "rebase what is pushed",
			start: Start::pushed_topic,
			ask: &[
				|app| app.choose_on("main#1", "Rebase “topic” onto “main”…").map(drop),
				|app| app.click(Words::REBASE).map(drop),
			],
			warns: &[
				"Rebase Pushed Commits?",
				"may already be on a remote, so others may have them too",
				"whatever they built on them no longer fits",
			],
			go: |app| app.click("Rebase Anyway"),
			by_hand: |place| place.git("rebase --quiet main"),
			rewrites: true,
			..Self::PLAIN
		},
		Self {
			name: "rebase main",
			start: Start::history,
			ask: &[
				|app| app.choose_on("topic", "Rebase “main” onto “topic”…").map(drop),
				|app| app.click(Words::REBASE).map(drop),
			],
			warns: &[Words::REWRITES_MAIN, Words::TAKES_FROM_MAIN],
			go: |app| app.click(Words::REWRITES),
			by_hand: |place| place.git("rebase --quiet topic"),
			rewrites: true,
			..Self::PLAIN
		},
		Self {
			name: "create a tag",
			start: Start::history,
			ask: &[|app| {
				app.choose_on("topic", "Create New Tag from “topic”…")?;
				app.fill(Words::NAME, "v1").map(drop)
			}],
			go: |app| app.click(Words::CREATE_TAG),
			by_hand: |place| place.git("tag v1 topic"),
			..Self::PLAIN
		},
		Self {
			name: "create a tag with a message",
			start: Start::history,
			ask: &[
				|app| app.choose("Create New Tag…").map(drop),
				|app| {
					app.fill(Words::NAME, "v1")?;
					app.fill(Words::MESSAGE, "first").map(drop)
				},
			],
			go: |app| app.click(Words::CREATE_TAG),
			by_hand: |place| place.git("tag --annotate --message=first v1 main"),
			..Self::PLAIN
		},
		Self {
			name: "delete a tag",
			start: |place| {
				Start::history(place)?;
				place.git("tag --annotate --message=first v1 topic")
			},
			ask: &[|app| app.choose_on("v1", "Delete “v1”…").map(drop)],
			warns: &["It stays on any remote that has it."],
			go: |app| app.click("Delete Tag"),
			by_hand: |place| place.git("tag --delete v1"),
			..Self::PLAIN
		},
	];
}
