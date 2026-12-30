mod branches;
mod committing;
mod conflicts;
mod history;
mod picking;
mod remotes;
mod repositories;
mod safety;
mod settings;
mod signing;
mod staging;
mod stashes;
mod submodules;
mod worktrees;

use {
	crate::{
		app::App,
		journey::Journey,
		screen::Held,
		words::Words,
		world::{Outcome, Place},
	},
	std::{
		fs::{self, Permissions},
		os::unix::fs::{PermissionsExt, symlink},
	},
};

/// the starts that more than one journey has
struct Start;

impl Start {
	/// twenty lines, long enough for two chunks
	fn lines(changed: &[usize]) -> String {
		let line = |number| match changed.contains(&number) {
			true => format!("changed {number}\n"),
			false => format!("line {number}\n"),
		};
		(1..=20).map(line).collect()
	}

	/// two commits on main, and a branch that adds a file to the first
	fn history(place: &Place) -> Outcome {
		fs::create_dir(place.repo())?;
		place.git("init --quiet")?;
		place.commit("base.txt", &Self::lines(&[]))?;
		place.git("switch --quiet --create topic")?;
		place.commit("topic.txt", "from the topic\n")?;
		place.git("switch --quiet main")?;
		place.commit("main.txt", "from main\n")
	}

	/// the history with two changed chunks of a file that nothing is staged of
	fn changed(place: &Place) -> Outcome {
		Self::history(place)?;
		place.write("base.txt", &Self::lines(&[2, 3, 18]))
	}

	/// the history with a file that is staged in parts and one that git doesn't know
	fn staged(place: &Place) -> Outcome {
		Self::changed(place)?;
		place.stage("base.txt", &Self::lines(&[2, 3]))?;
		place.write("new.txt", "nobody knows me\n")
	}

	/// changes of files with names and contents that programs stumble over, of a link and of a file that nobody else
	/// may read, and one more file that git doesn't know
	/// git writes the file with the line feed in its name with other line ends than it stands here
	fn strange(place: &Place) -> Outcome {
		Self::history(place)?;
		let files = [
			(Journey::FIRST_STRANGE, "no line feed at the end"),
			("a line\nfeed.txt", "from windows\r\n"),
			("binary.bin", "\0\u{1}\n"),
			(Journey::LAST_STRANGE, ""),
		];
		for (name, content) in files {
			place.write(name, content)?;
		}
		place.write(".gitattributes", "a* text eol=crlf\n")?;
		let link = place.repo().join("link");
		symlink("base.txt", &link)?;
		place.git("add --all")?;
		place.git("commit --quiet --message=strange")?;
		for (name, content) in files {
			place.write(name, &format!("{content}changed\r\n"))?;
		}
		place.write("a line\nfeed.txt", "from windows\r\nand not\n")?;
		let private = Permissions::from_mode(0o600);
		fs::set_permissions(place.repo().join("binary.bin"), private)?;
		fs::remove_file(&link)?;
		symlink("main.txt", &link)?;
		place.write("\u{fc}nknown to git.txt", "nobody knows me")
	}

	/// everything of it is in a stash
	fn stashed(place: &Place) -> Outcome {
		Self::staged(place)?;
		place.git("stash push --quiet --include-untracked --message later")
	}

	/// the topic has another version of a file that is changed here
	fn in_the_way(place: &Place) -> Outcome {
		Self::history(place)?;
		place.git("switch --quiet topic")?;
		place.commit("base.txt", "all new\n")?;
		place.git("switch --quiet main")?;
		place.write("base.txt", &Self::lines(&[2]))
	}

	/// the twenty lines with other words in the second one
	fn worded(words: &str) -> String {
		Self::lines(&[]).replace("line 2\n", &format!("{words}\n"))
	}

	/// main and the topic have other words in the same line, and main changed its own once more
	/// a file that git was never told of lies beside them
	fn clash(place: &Place) -> Outcome {
		Self::history(place)?;
		let commit = |words: &str| {
			place.write("base.txt", &Self::worded(words))?;
			place.git(&format!("commit --quiet --all --message={words}"))
		};
		place.git("switch --quiet topic")?;
		commit("theirs")?;
		place.git("switch --quiet main")?;
		commit("ours")?;
		commit("again")?;
		place.write("untold.txt", "nobody knows me\n")
	}

	/// the same with a change of another file, which a rebase would not begin with
	fn clash_and_change(place: &Place) -> Outcome {
		Self::clash(place)?;
		place.write("main.txt", "from main, and not committed\n")
	}

	fn clash_on_topic(place: &Place) -> Outcome {
		Self::clash(place)?;
		place.git("switch --quiet topic")
	}

	/// a stash with other words in a line that main has changed since
	fn clash_with_a_stash(place: &Place) -> Outcome {
		Self::history(place)?;
		place.write("base.txt", &Self::worded("later"))?;
		place.git("stash push --quiet --message later")?;
		place.write("base.txt", &Self::worded("ours"))?;
		place.git("commit --quiet --all --message=ours")?;
		place.write("main.txt", "from main, and not committed\n")
	}

	/// two commits on the topic, with a file that is staged in parts
	fn on_topic(place: &Place) -> Outcome {
		Self::history(place)?;
		place.git("switch --quiet topic")?;
		place.commit("more.txt", "more of the topic\n")?;
		place.write("base.txt", &Self::lines(&[2, 3, 18]))?;
		place.stage("base.txt", &Self::lines(&[2, 3]))
	}

	/// the topic is checked out and on the remote
	fn pushed_topic(place: &Place) -> Outcome {
		Self::remote(place)?;
		place.git("switch --quiet topic")?;
		place.git("push --quiet --set-upstream origin topic")
	}

	/// the history with a remote that knows main but not the topic, and a second clone of it
	fn remote(place: &Place) -> Outcome {
		Self::history(place)?;
		place.git_in(".", "init --quiet --bare remote.git")?;
		place.git("remote add origin ../remote.git")?;
		place.git("push --quiet --set-upstream origin main")?;
		place.git("remote set-head origin main")?;
		place.git_in(".", "clone --quiet remote.git other")?;
		// every copy of this place has its own remote
		place.git_in("other", "remote set-url origin ../remote.git")
	}

	/// main has gone on here and on the remote
	fn apart(place: &Place) -> Outcome {
		Self::remote(place)?;
		Self::pushed_by_another(place)?;
		place.commit("mine.txt", "from here\n")
	}

	/// somebody else pushes a commit to the branch they are on, which is main at first
	fn pushed_by_another(place: &Place) -> Outcome {
		fs::write(place.root.join("other/theirs.txt"), "from there\n")?;
		place.git_in("other", "add --all")?;
		place.git_in("other", "commit --quiet --message=theirs.txt")?;
		place.git_in("other", "push --quiet")
	}
}

impl Journey {
	const SHOWS_CHANGES: fn(&mut App) -> Outcome = |app| app.click(Words::WORKING_COPY).map(drop);
	/// the files of the strange start that git knows, in the order of the list, and a click that picks them all
	const FIRST_STRANGE: &str = "-dash.txt";
	const LAST_STRANGE: &str = "\u{e9} and a space.txt";
	const PICKS_STRANGE: fn(&mut App) -> Outcome = |app| {
		Self::SHOWS_CHANGES(app)?;
		app.click(Self::FIRST_STRANGE)?;
		let shift = Held { shift: true, ..Held::default() };
		app.click_with(Self::LAST_STRANGE, shift).map(drop)
	};
	const PULLS: fn(&mut App) -> Outcome = |app| app.click(Words::PULL_IN_BAR).map(drop);
	/// up to the warning about what goes from the remote
	const FORCES: fn(&mut App) -> Outcome = |app| {
		app.click(Words::PUSH_IN_BAR)?;
		app.show_option("Force Push")?;
		app.tick("Force Push", true)?;
		app.click(Words::PUSH).map(drop)
	};

	/// every journey, one list for each part of the app
	pub const AREAS: &[&[Self]] = &[
		Self::STAGING,
		Self::COMMITTING,
		Self::STASHES,
		Self::BRANCHES,
		Self::CONFLICTS,
		Self::RESOLVING,
		Self::HISTORY,
		Self::REMOTES,
		Self::WORKTREES,
		Self::SUBMODULES,
		Self::REPOSITORIES,
		Self::SETTINGS,
		Self::SIGNING,
		Self::SAFETY,
	];
}
