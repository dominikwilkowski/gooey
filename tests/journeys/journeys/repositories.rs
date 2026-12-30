use {
	super::Start,
	crate::{
		app::{App, Reached},
		journey::{Journey, Undo},
		words::Words,
		world::{Failure, Outcome, Place},
	},
	std::{
		fs::{self, File, Permissions},
		os::unix::fs::{PermissionsExt, symlink},
		process::Command,
		thread,
		time::Duration,
	},
};

impl Start {
	/// a repository with a working tree beside it, which has to follow it, and a folder to go to
	fn with_tree(place: &Place) -> Outcome {
		Self::staged(place)?;
		place.git("worktree add --quiet ../tree -b beside")?;
		Ok(fs::create_dir(place.root.join("elsewhere"))?)
	}

	/// the same with a name, a folder and a place in the list, and the folder to go to on another disk
	fn with_disk(place: &Place, size: &str) -> Outcome {
		Self::staged(place)?;
		place.git("worktree add --quiet ../tree -b beside")?;
		place.git_in(".", "init --quiet last")?;
		place.list(&[("Mine", "repo"), ("Last", "last")])?;
		place.world.add_disk(size)?;
		Ok(symlink("../../disk/place", place.root.join("elsewhere"))?)
	}

	/// three repositories in the list, with the one that goes in the middle
	fn listed(place: &Place) -> Outcome {
		Self::staged(place)?;
		place.git_in(".", "init --quiet second")?;
		place.git_in(".", "init --quiet last")?;
		place.list(&[("Mine", "repo"), ("Other", "second"), ("Last", "last")])
	}

	/// a github with repositories of mine, two of which are cloned by their real address and come from here
	fn hosted(place: &Place) -> Outcome {
		Self::remote(place)?;
		let hosted = place.root.join("hosted");
		fs::create_dir_all(hosted.join("ada"))?;
		for name in ["copy-10", "zebra"] {
			let clone = format!("clone --quiet --bare remote.git hosted/ada/{name}.git");
			place.git_in(".", &clone)?;
		}
		place.add_to_config(&format!("[url \"{}/\"]\n\tinsteadOf = https://github.com/\n", hosted.display()))?;
		place.world.use_gh(Some(Journey::LISTING))
	}
}

impl Journey {
	/// a gh with a login that lists a full page and finds one that is not on it
	const LISTING: &str = r#"#!/bin/sh
one() {
	printf '{"full_name":"ada/%s","private":%s,"description":"%s","clone_url":"https://github.com/ada/%s.git","pushed_at":null}' "$1" "$2" "$3" "$1"
}
case "$*" in
*search/repositories*) printf '{"total_count":1,"items":['; one zebra true 'found by asking'; echo ']}' ;;
*orgs*) echo '[]' ;;
*repos*page=1*)
	printf '['
	for number in $(seq 10 58); do one "copy-$number" false 'one of many'; printf ','; done
	one copy-59 true 'the last one'; echo ']' ;;
*repos*) echo '[]' ;;
*) echo '{"login":"ada","avatar_url":null}' ;;
esac
"#;
	const LOGGED_OUT: &str = r#"#!/bin/sh
echo 'To get started with GitHub CLI, please run:  gh auth login' >&2
exit 4
"#;

	const SHOWS_GITHUB: fn(&mut App) -> Outcome = |app| {
		app.click(Words::REPOSITORIES)?;
		app.click("GitHub").map(drop)
	};

	fn asks_to_move(app: &mut App, folder: &str) -> Outcome {
		app.click(Words::REPOSITORIES)?;
		app.right_click("repo")?;
		app.pick("Move to…", folder).map(drop)
	}

	fn asks_to_move_mine(app: &mut App, folder: &str) -> Outcome {
		app.click(Words::REPOSITORIES)?;
		app.right_click("Mine")?;
		app.pick("Move to…", folder).map(drop)
	}

	/// what a person does without the app, who then has to bring the two working trees together again
	fn moves(place: &Place) -> Outcome {
		let folders = [place.root.join("repo"), place.root.join("elsewhere/repo")];
		// goes to another disk as well
		if !Command::new("/bin/mv").args(folders).status()?.success() {
			return Failure::because("the repository could not be moved");
		}
		let tree = place.root.join("tree");
		place.git_in("elsewhere/repo", &format!("worktree repair {}", tree.display()))
	}

	/// a move that fails says why and offers nothing, and the list still leads to the repository
	fn stays_put(app: &mut App, words: &[&str]) -> Outcome<Reached> {
		app.click("Move")?;
		words.iter().try_for_each(|words| app.must_say(words))?;
		let settings = fs::read_to_string(app.place.world.support().join("settings.json"))?;
		if settings.contains("/elsewhere/") || settings.contains("/closed/") {
			return app.lost("the list names the place that it never got to");
		}
		// a copy that was begun is gone again, also where not one file was in it yet
		for folder in ["elsewhere", "closed"] {
			let folder = app.place.root.join(folder);
			if folder.exists() && fs::read_dir(folder)?.next().is_some() {
				return app.lost("something is left at the new place");
			}
		}
		app.click("Dismiss")?;
		app.double_click("Mine")?;
		app.thing("repo (main)")?;
		Ok(Reached::Rest)
	}

	/// has the app stand still between the folder at its new place and the list that names it, where no program of
	/// git runs that could: the settings are written into a pipe that nobody reads
	fn stops_before_the_list(app: &mut App) -> Outcome {
		let world = app.place.world;
		let pipe = world.support().join("settings.json.unfinished");
		let made = Command::new("/usr/bin/mkfifo").arg(&pipe).status()?;
		if !made.success() {
			return app.lost("there is no pipe");
		}
		let (notes, stopped) = (world.support().join("moving.journal"), world.run().join("stopped"));
		let watching = thread::spawn(move || {
			for _ in 0..6000 {
				let step = fs::read_to_string(&notes).unwrap_or_default();
				if step.contains("listing") {
					return File::create(&stopped).map(drop);
				}
				thread::sleep(Duration::from_millis(5));
			}
			Ok(())
		});
		let reached = app.click("Move")?;
		if watching.join().is_err() || reached == Reached::Rest {
			return app.lost("the move went on to its end");
		}
		let is_between = app.place.root.join("elsewhere/repo").is_dir()
			&& !fs::read_to_string(world.support().join("settings.json"))?.contains("elsewhere");
		fs::remove_file(pipe)?;
		world.never_stop()?;
		match is_between {
			true => Ok(()),
			false => app.lost("the app did not stop in the middle"),
		}
	}

	/// kills the app right there, after which the list has to follow the repository
	fn is_cut_short(app: &mut App) -> Outcome {
		Self::stops_before_the_list(app)?;
		app.restart()?;
		let world = app.place.world;
		match fs::read_to_string(world.support().join("settings.json"))?.contains("elsewhere/repo") {
			true => Ok(()),
			false => app.lost("the list doesn't name the new place"),
		}
	}

	pub const REPOSITORIES: &[Self] = &[
		Self {
			name: "create a repository",
			start: Start::history,
			ask: &[
				|app| app.choose("Create New Repository…").map(drop),
				|app| {
					app.fill(Words::NEW_FOLDER, "made")?;
					app.pick(Words::CHOOSE, ".").map(drop)
				},
			],
			go: |app| app.click("Create"),
			by_hand: |place| place.git_in(".", "init --quiet made"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "clone",
			start: Start::remote,
			ask: &[
				|app| app.choose(Words::NEW_CLONE).map(drop),
				|app| {
					let address = app.place.root.join("remote.git");
					app.fill(Words::URL, &address.to_string_lossy())?;
					app.fill(Words::NEW_FOLDER, "cloned")?;
					app.pick(Words::CHOOSE, ".").map(drop)
				},
			],
			go: |app| app.click(Words::CLONE),
			by_hand: |place| place.git_in(".", "clone --quiet remote.git cloned"),
			undo: Undo::Never,
			leaves: &["gooey-clone-"],
			..Self::PLAIN
		},
		Self {
			name: "clone from an address with a password",
			start: Start::history,
			ask: &[|app| {
				app.choose(Words::NEW_CLONE)?;
				app.fill(Words::URL, &Start::with_a_password())?;
				app.fill(Words::NEW_FOLDER, "cloned")?;
				app.pick(Words::CHOOSE, ".").map(drop)
			}],
			go: |app| app.click(Words::CLONE),
			// no program of a journey gets to the network
			by_hand: |place| {
				let address = Start::with_a_password();
				place.git_stops(&format!("clone --quiet {address} ../cloned"))
			},
			undo: Undo::Never,
			is_refused: true,
			leaves: &["gooey-clone-"],
			..Self::PLAIN
		},
		Self {
			name: "clone into the default folder after a restart",
			start: Start::remote,
			ask: &[
				|app| {
					app.key("cmd-,")?;
					app.pick(Words::CHOOSE, "projects")?;
					app.key("cmd-w")?;
					app.restart()
				},
				|app| {
					app.choose(Words::NEW_CLONE)?;
					app.must_say("projects")?;
					let address = app.place.root.join("remote.git");
					app.fill(Words::URL, &address.to_string_lossy())?;
					app.fill(Words::NEW_FOLDER, "cloned").map(drop)
				},
			],
			go: |app| app.click(Words::CLONE),
			by_hand: |place| place.git_in(".", "clone --quiet remote.git projects/cloned"),
			undo: Undo::Never,
			leaves: &["gooey-clone-"],
			..Self::PLAIN
		},
		Self {
			name: "add a repository",
			start: |place| {
				Start::history(place)?;
				place.git_in(".", "init --quiet second")
			},
			ask: &[|app| app.click(Words::REPOSITORIES).map(drop)],
			go: |app| {
				app.drop_folder("second", "repo")?;
				app.must_say("second")?;
				app.restart()?;
				app.click(Words::REPOSITORIES)?;
				app.must_say("second")?;
				Ok(Reached::Rest)
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "move a repository",
			start: Start::with_tree,
			ask: &[|app| Self::asks_to_move(app, "elsewhere")],
			go: |app| app.click("Move"),
			by_hand: Self::moves,
			undo: Undo::UntilQuit(&[]),
			..Self::PLAIN
		},
		Self {
			name: "move a repository, cut short after it arrived",
			start: Start::with_tree,
			ask: &[|app| Self::asks_to_move(app, "elsewhere")],
			go: |app| {
				Self::is_cut_short(app)?;
				app.click(Words::REPOSITORIES)?;
				// there is one of it, and it opens where it is now
				app.double_click("repo")?;
				app.thing("repo (main)")?;
				Ok(Reached::Rest)
			},
			by_hand: Self::moves,
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "move a repository to another disk",
			start: |place| Start::with_disk(place, "8m"),
			ask: &[|app| Self::asks_to_move_mine(app, "elsewhere")],
			warns: &["When it goes to another disk, Gooey copies it first"],
			go: |app| app.click("Move"),
			by_hand: |place| {
				Self::moves(place)?;
				place.list(&[("Mine", "elsewhere/repo"), ("Last", "last")])
			},
			undo: Undo::UntilQuit(&[]),
			..Self::PLAIN
		},
		Self {
			name: "move a repository to another disk, cut short with the copy in place",
			start: |place| Start::with_disk(place, "8m"),
			ask: &[|app| Self::asks_to_move_mine(app, "elsewhere")],
			go: |app| {
				Self::stops_before_the_list(app)?;
				app.restart_with(&app.place.root.join("repo"))?;
				app.must_say("The repository is still in its old folder")?;
				app.must_say("is the copy that was made, and Gooey leaves it alone.")?;
				let copy = app.place.root.join("elsewhere/repo");
				if fs::read(copy.join("new.txt"))? != fs::read(app.place.root.join("repo/new.txt"))? {
					return app.lost("the copy is not whole");
				}
				// i do what the card says
				fs::remove_dir_all(copy)?;
				app.click("Dismiss")
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "move a repository to a disk that is full",
			start: |place| {
				Start::with_disk(place, "1m")?;
				place.write("large.txt", &"more than fits\n".repeat(100_000))
			},
			ask: &[|app| Self::asks_to_move_mine(app, "elsewhere")],
			go: |app| {
				let words = ["The move stopped at", "The repository is still where it was"];
				Self::stays_put(app, &words)
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "move a repository to a folder that is closed",
			start: |place| {
				Start::listed(place)?;
				let closed = place.root.join("closed");
				fs::create_dir(&closed)?;
				Ok(fs::set_permissions(closed, Permissions::from_mode(0o500))?)
			},
			ask: &[|app| Self::asks_to_move_mine(app, "closed")],
			go: |app| Self::stays_put(app, &["This folder isn't writable"]),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "remove a repository from the list",
			start: Start::listed,
			ask: &[|app| app.click(Words::REPOSITORIES).map(drop)],
			go: |app| {
				app.choose_on("Other", "Remove from List")?;
				app.must_say("Its folder is still on disk")?;
				app.must_lack("Other")
			},
			by_hand: |place| place.list(&[("Mine", "repo"), ("Last", "last")]),
			undo: Undo::UntilQuit(&[]),
			..Self::PLAIN
		},
		Self {
			name: "move a repository to where something has its name",
			start: |place| {
				Start::with_tree(place)?;
				place.write("../taken/repo/mine.txt", "mine\n")
			},
			ask: &[|app| Self::asks_to_move(app, "taken")],
			go: |app| {
				app.click("Move")?;
				app.must_say("Something with this name is already there")?;
				Ok(Reached::Rest)
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "clone while the default folder is missing",
			start: Start::remote,
			first: |app| {
				app.key("cmd-,")?;
				app.pick(Words::CHOOSE, "projects")?;
				app.key("cmd-w")?;
				fs::remove_dir(app.place.root.join("projects"))?;
				app.restart()
			},
			ask: &[|app| {
				app.choose(Words::NEW_CLONE)?;
				let address = app.place.root.join("remote.git");
				app.fill(Words::URL, &address.to_string_lossy())?;
				app.fill(Words::NEW_FOLDER, "cloned")?;
				app.must_say("This folder doesn't exist. Choose another one.")?;
				if app.thing(Words::CLONE).is_ok() {
					return app.lost("it can be cloned into a folder that is not there");
				}
				app.pick(Words::CHOOSE, ".").map(drop)
			}],
			go: |app| app.click(Words::CLONE),
			by_hand: |place| place.git_in(".", "clone --quiet remote.git cloned"),
			undo: Undo::Never,
			leaves: &["gooey-clone-"],
			..Self::PLAIN
		},
		Self {
			name: "clone from the list of github with another name",
			start: Start::hosted,
			ask: &[Self::SHOWS_GITHUB, |app| {
				app.must_say("50 repositories, and there are more")?;
				app.double_click("ada/copy-10")?;
				app.fill(Words::NEW_FOLDER, "mine")?;
				app.pick(Words::CHOOSE, ".").map(drop)
			}],
			go: |app| app.click(Words::CLONE),
			by_hand: |place| place.git_in(".", "clone --quiet https://github.com/ada/copy-10.git mine"),
			undo: Undo::Never,
			leaves: &["gooey-clone-"],
			..Self::PLAIN
		},
		Self {
			name: "clone what github found for some words",
			start: Start::hosted,
			ask: &[Self::SHOWS_GITHUB, |app| {
				app.fill("Search My Account", "zeb")?;
				app.sees("ada/zebra", |screen| screen.says("ada/zebra"))?;
				app.must_not_say("ada/copy-10")?;
				app.click("Clone…")?;
				app.pick(Words::CHOOSE, ".").map(drop)
			}],
			go: |app| app.click(Words::CLONE),
			by_hand: |place| place.git_in(".", "clone --quiet https://github.com/ada/zebra.git zebra"),
			undo: Undo::Never,
			leaves: &["gooey-clone-"],
			..Self::PLAIN
		},
		Self {
			name: "start without gh",
			start: |place| {
				Start::history(place)?;
				place.world.use_gh(None)
			},
			go: |app| {
				app.must_say("which isn't installed. Run this in Terminal:")?;
				app.must_say("brew install gh")?;
				app.must_say("gh auth login --hostname github.com")?;
				app.click("Dismiss")?;
				app.must_not_say("which isn't installed")?;
				Ok(Reached::Rest)
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "start with gh logged out",
			start: |place| {
				Start::history(place)?;
				place.world.use_gh(Some(Self::LOGGED_OUT))
			},
			go: |app| {
				app.must_say("which isn't logged in. Run this in Terminal:")?;
				app.must_say("gh auth login --hostname github.com")?;
				app.must_not_say("brew install gh")?;
				app.click("Dismiss")?;
				app.must_not_say("which isn't logged in")?;
				Ok(Reached::Rest)
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
	];
}
