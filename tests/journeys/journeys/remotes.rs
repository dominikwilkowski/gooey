use {
	super::Start,
	crate::{
		app::Reached,
		journey::{Journey, Race, Undo},
		words::Words,
		world::{Outcome, Place, World},
	},
};

impl Start {
	/// the address of a remote with a password in it, which nobody answers at
	pub fn with_a_password() -> String {
		format!("https://ada:{}@localhost/ada/repo.git", World::SECRET)
	}

	/// a branch on the remote with a commit that is nowhere else, which this repository has fetched
	fn shared_by_another(place: &Place) -> Outcome {
		Self::remote(place)?;
		place.git_in("other", "switch --quiet --create theirs")?;
		place.git_in("other", "push --quiet --set-upstream origin theirs")?;
		Self::pushed_by_another(place)?;
		place.git("fetch --quiet origin")
	}

	/// one more commit, while this repository still has the one before
	fn pushed_by_another_again(place: &Place) -> Outcome {
		place.git_in("other", "commit --quiet --allow-empty --message=more")?;
		place.git_in("other", "push --quiet")
	}

	/// the same commit on the main branch, which the remote only lets go of while another one is its default
	fn shared_on_main(place: &Place) -> Outcome {
		Self::remote(place)?;
		Self::pushed_by_another(place)?;
		place.git("push --quiet origin topic")?;
		place.git_in("remote.git", "symbolic-ref HEAD refs/heads/topic")?;
		place.git("fetch --quiet origin")
	}
}

impl Journey {
	pub const REMOTES: &[Self] = &[
		Self {
			name: "fetch",
			start: Start::apart,
			ask: &[|app| app.click(Words::FETCH_IN_BAR).map(drop)],
			go: |app| app.click("Fetch"),
			by_hand: |place| place.git("fetch --quiet origin"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "pull what is new",
			start: |place| {
				Start::remote(place)?;
				Start::pushed_by_another(place)
			},
			ask: &[Self::PULLS],
			go: |app| app.click(Words::PULL),
			by_hand: |place| place.git("pull --quiet origin refs/heads/main"),
			undo: Undo::Back(&["repo refs/remotes/"]),
			..Self::PLAIN
		},
		Self {
			name: "pull with a merge",
			start: |place| {
				Start::apart(place)?;
				place.git("config pull.rebase false")
			},
			ask: &[Self::PULLS],
			go: |app| app.click(Words::PULL),
			by_hand: |place| place.git("pull --quiet origin refs/heads/main"),
			undo: Undo::Back(&["repo refs/remotes/"]),
			hook: Some("pre-merge-commit"),
			..Self::PLAIN
		},
		Self {
			name: "pull with a rebase",
			start: Start::apart,
			ask: &[|app| {
				app.click(Words::PULL_IN_BAR)?;
				app.tick("Rebase Instead of Merge", true)
			}],
			go: |app| app.click(Words::PULL),
			by_hand: |place| place.git("pull --quiet --rebase origin refs/heads/main"),
			undo: Undo::Back(&["repo refs/remotes/"]),
			hook: Some("pre-rebase"),
			..Self::PLAIN
		},
		Self {
			name: "pull with changes put aside",
			start: |place| {
				Start::remote(place)?;
				Start::pushed_by_another(place)?;
				place.write("base.txt", &Start::lines(&[2]))
			},
			ask: &[Self::PULLS, |app| {
				app.click(Words::PULL)?;
				app.fill(Words::MESSAGE, "later").map(drop)
			}],
			go: |app| app.click(Words::STASH_CHANGES),
			by_hand: |place| {
				place.git("stash push --quiet --include-untracked --message later")?;
				place.git("pull --quiet origin refs/heads/main")
			},
			undo: Undo::Back(&["repo refs/remotes/"]),
			// the pull and then the stash
			undos: 2,
			..Self::PLAIN
		},
		Self {
			name: "push",
			start: |place| {
				Start::remote(place)?;
				place.commit("mine.txt", "from here\n")
			},
			ask: &[|app| app.click(Words::PUSH_IN_BAR).map(drop)],
			go: |app| app.click(Words::PUSH),
			by_hand: |place| place.git("push --quiet origin main"),
			undo: Undo::Never,
			hook: Some("pre-push"),
			sha256: true,
			..Self::PLAIN
		},
		Self {
			name: "publish",
			start: Start::remote,
			ask: &[|app| app.choose_on("topic", "Push “topic” to Remote…").map(drop)],
			go: |app| app.click("Push Branch"),
			by_hand: |place| place.git("push --quiet --set-upstream origin topic"),
			undo: Undo::Never,
			hook: Some("pre-push"),
			..Self::PLAIN
		},
		Self {
			name: "rejected push",
			start: Start::apart,
			ask: &[|app| app.click(Words::PUSH_IN_BAR).map(drop)],
			go: |app| app.click(Words::PUSH),
			by_hand: |place| place.git_stops("push --quiet origin main"),
			undo: Undo::Never,
			is_refused: true,
			..Self::PLAIN
		},
		Self {
			name: "force push",
			start: |place| {
				Start::remote(place)?;
				place.git("switch --quiet topic")?;
				place.git("push --quiet --set-upstream origin topic")?;
				place.git("commit --quiet --amend --message=again")
			},
			ask: &[Self::FORCES],
			warns: &["Remove Commits from the Remote?", Words::NO_WAY_BACK],
			race: Some(Race {
				run: |place| {
					place.git_in("other", "fetch --quiet")?;
					place.git_in("other", "switch --quiet topic")?;
					Start::pushed_by_another(place)
				},
				made: "remote.git refs/heads/topic",
				says: Words::REFUSED,
			}),
			go: |app| app.click("Force Push"),
			by_hand: |place| place.git("push --quiet --force origin topic"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "force push of a main branch",
			start: |place| {
				Start::apart(place)?;
				place.git("fetch --quiet origin")
			},
			ask: &[Self::FORCES],
			warns: &["Overwrite a Main Branch on the Remote?", Words::NO_WAY_BACK],
			go: |app| app.click("Overwrite Main Branch"),
			by_hand: |place| place.git("push --quiet --force origin main"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "force push over a commit that was fetched meanwhile",
			start: |place| {
				Start::pushed_topic(place)?;
				place.git("commit --quiet --amend --message=again")
			},
			ask: &[Self::FORCES],
			warns: &["Remove Commits from the Remote?", Words::NO_WAY_BACK],
			race: Some(Race {
				run: |place| {
					place.git_in("other", "fetch --quiet")?;
					place.git_in("other", "switch --quiet topic")?;
					Start::pushed_by_another(place)?;
					place.git("fetch --quiet origin")
				},
				made: "remote.git refs/heads/topic",
				says: "isn't what was shown anymore, so nothing was pushed",
			}),
			go: |app| app.click("Force Push"),
			by_hand: |place| place.git("push --quiet --force origin topic"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "rejected push, then pull, then push",
			start: |place| {
				Start::apart(place)?;
				place.git("config pull.rebase false")
			},
			ask: &[|app| app.click(Words::PUSH_IN_BAR).map(drop)],
			go: |app| {
				app
					.click(Words::PUSH)?
					.then(|| {
						app.must_say(Words::REFUSED)?;
						app.cancel()?;
						Self::PULLS(app)?;
						app.click(Words::PULL)
					})?
					// what somebody wrote meanwhile is not in the way
					.then(|| match app.dialog() {
						Some(_) => app.click("Don't Stash"),
						None => Ok(Reached::Rest),
					})?
					.then(|| {
						app.click(Words::PUSH_IN_BAR)?;
						app.click(Words::PUSH)
					})
			},
			by_hand: |place| {
				place.git("pull --quiet origin refs/heads/main")?;
				place.git("push --quiet origin main")
			},
			// what is on the remote stays there
			undo: Undo::Back(&["repo refs/remotes/", "remote.git "]),
			..Self::PLAIN
		},
		Self {
			name: "add a remote",
			start: |place| {
				Start::remote(place)?;
				place.git_in(".", "init --quiet --bare second.git")
			},
			ask: &[
				|app| app.choose("Add New Remote…").map(drop),
				|app| {
					app.fill(Words::NAME, "second")?;
					app.fill(Words::URL, "../second.git").map(drop)
				},
			],
			go: |app| app.click("Add Remote"),
			by_hand: |place| place.git("remote add second ../second.git"),
			..Self::PLAIN
		},
		Self {
			name: "edit a remote with a password",
			start: |place| {
				Start::remote(place)?;
				let address = Start::with_a_password();
				place.git(&format!("remote set-url origin {address}"))
			},
			ask: &[
				|app| {
					app.choose_on("origin", "Edit Remote URLs…")?;
					app.must_ask("[removed]@localhost/ada/repo.git")
				},
				|app| app.fill(Words::URL, "../remote.git").map(drop),
			],
			warns: &["stands for a password or token"],
			go: |app| app.click("Save"),
			by_hand: |place| place.git("remote set-url origin ../remote.git"),
			..Self::PLAIN
		},
		Self {
			name: "edit where a remote with a password pushes to",
			start: |place| {
				Start::remote(place)?;
				let address = Start::with_a_password();
				place.git(&format!("remote set-url origin {address}"))?;
				place.git("remote set-url --push origin ../remote.git")
			},
			ask: &[
				|app| {
					app.choose_on("origin", "Edit Remote URLs…")?;
					app.must_ask("[removed]@localhost/ada/repo.git")
				},
				|app| app.fill("Push URL:", "../other").map(drop),
			],
			go: |app| app.click("Save"),
			by_hand: |place| place.git("remote set-url --push origin ../other"),
			..Self::PLAIN
		},
		Self {
			name: "rename a remote",
			start: Start::remote,
			ask: &[
				|app| app.choose_on("origin", "Rename “origin”…").map(drop),
				|app| app.fill(Words::NAME, "upstream").map(drop),
			],
			go: |app| app.click("Rename"),
			by_hand: |place| place.git("remote rename origin upstream"),
			..Self::PLAIN
		},
		Self {
			name: "delete a remote",
			start: Start::shared_by_another,
			ask: &[|app| app.choose_on("origin", "Remove “origin”…").map(drop)],
			warns: &[
				"Nothing changes on the remote itself.",
				"Undo brings back the remote, its settings and its remote branches.",
				"origin/theirs",
			],
			go: |app| app.click("Remove Remote"),
			by_hand: |place| place.git("remote remove origin"),
			// the undo writes the settings anew, and git adds them in another order
			undo: Undo::Back(&["file with the config"]),
			..Self::PLAIN
		},
		Self {
			name: "delete a branch on a remote",
			start: Start::shared_by_another,
			ask: &[|app| app.choose_on("theirs", "Delete “origin/theirs”…").map(drop)],
			warns: &[
				"Delete Branch on the Remote?",
				Words::NO_WAY_BACK,
				"this commit isn't on any other branch or tag and will be lost with it:",
				"theirs.txt",
			],
			race: Some(Race {
				run: Start::pushed_by_another_again,
				made: "remote.git refs/heads/theirs",
				says: Words::REFUSED,
			}),
			go: |app| app.click("Delete Remote Branch"),
			by_hand: |place| place.git("push --quiet --delete origin theirs"),
			undo: Undo::Never,
			loses: &["repo refs/remotes/origin/theirs"],
			hook: Some("pre-push"),
			..Self::PLAIN
		},
		Self {
			name: "delete a main branch on a remote",
			start: Start::shared_on_main,
			ask: &[|app| app.choose_on("main#2", "Delete “origin/main”…").map(drop)],
			warns: &[
				"Delete a Main Branch on the Remote?",
				"is or may be a main branch that others build on",
				Words::NO_WAY_BACK,
				"theirs.txt",
			],
			go: |app| app.click("Delete Main Branch"),
			by_hand: |place| place.git("push --quiet --delete origin main"),
			undo: Undo::Never,
			loses: &["repo refs/remotes/origin/main", "repo refs/remotes/origin/HEAD"],
			..Self::PLAIN
		},
		Self {
			name: "rename a branch on a remote",
			start: Start::shared_by_another,
			ask: &[
				|app| app.choose_on("theirs", "Rename “origin/theirs”…").map(drop),
				|app| app.fill(Words::NAME, "ours").map(drop),
			],
			warns: &["Rename Branch on the Remote?", "Their branches keep tracking the old name", "This can't be undone."],
			race: Some(Race {
				run: Start::pushed_by_another_again,
				made: "remote.git refs/heads/theirs",
				says: Words::REFUSED,
			}),
			go: |app| app.click("Rename Remote Branch"),
			by_hand: |place| {
				place.git("push --quiet --atomic origin refs/remotes/origin/theirs:refs/heads/ours :refs/heads/theirs")
			},
			undo: Undo::Never,
			hook: Some("pre-push"),
			..Self::PLAIN
		},
		Self {
			name: "rename a main branch on a remote",
			start: Start::shared_on_main,
			ask: &[
				|app| app.choose_on("main#2", "Rename “origin/main”…").map(drop),
				|app| app.fill(Words::NAME, "trunk").map(drop),
			],
			warns: &["Rename a Main Branch on the Remote?", "This can't be undone.", "will track the new name"],
			go: |app| app.click("Rename Main Branch"),
			by_hand: |place| {
				place.git("push --quiet --atomic origin refs/remotes/origin/main:refs/heads/trunk :refs/heads/main")?;
				place.git("branch --quiet --set-upstream-to=origin/trunk main")
			},
			halfway: Some(|place| {
				place.git("push --quiet --atomic origin refs/remotes/origin/main:refs/heads/trunk :refs/heads/main")
			}),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "track",
			start: Start::remote,
			go: |app| {
				app.choose_on("topic", "Tracking")?;
				app.click("origin/main")
			},
			by_hand: |place| place.git("branch --quiet --set-upstream-to=origin/main topic"),
			..Self::PLAIN
		},
		Self {
			name: "stop tracking",
			start: Start::remote,
			go: |app| {
				app.choose_on("main#1", "Tracking")?;
				app.click("No Tracking")
			},
			by_hand: |place| place.git("branch --unset-upstream main"),
			..Self::PLAIN
		},
	];
}
