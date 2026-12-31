use {
	super::DebugWindow,
	crate::{
		activities::{Activities, Job, Stops},
		command::{Effect, Invocation, Outcome, Runner},
		git::GitError,
		ui::Gooey,
	},
	gpui::{App, Div, ParentElement, Window, div},
	gpui_kit_assets::IconName,
	std::{
		fs::{self, Permissions},
		io,
		os::unix::fs::PermissionsExt,
		path::{Path, PathBuf},
		sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		},
	},
};

/// a repository to try things out in, which is made anew each time
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Practice {
	ManyChanges,
	NoCommits,
	LongHistory,
	Remote,
	RemoteGone,
	Stashes,
	Trees,
	Detached,
	Merge,
	Rebase,
	CherryPick,
	Revert,
	StashConflict,
	Programs,
	SlowHooks,
	FailingHooks,
	NoRepository,
	NoFolder,
	Broken,
}

impl Practice {
	pub const ALL: [Self; 19] = [
		Self::ManyChanges,
		Self::NoCommits,
		Self::LongHistory,
		Self::Remote,
		Self::RemoteGone,
		Self::Stashes,
		Self::Trees,
		Self::Detached,
		Self::Merge,
		Self::Rebase,
		Self::CherryPick,
		Self::Revert,
		Self::StashConflict,
		Self::Programs,
		Self::SlowHooks,
		Self::FailingHooks,
		Self::NoRepository,
		Self::NoFolder,
		Self::Broken,
	];

	/// its name on the button, and that of its folder
	pub fn label(self) -> &'static str {
		match self {
			Self::ManyChanges => "Many Changes",
			Self::NoCommits => "No Commits Yet",
			Self::LongHistory => "Long History",
			Self::Remote => "Ahead and Behind",
			Self::RemoteGone => "Remote Is Gone",
			Self::Stashes => "Stashes",
			Self::Trees => "Worktrees and Submodules",
			Self::Detached => "Detached HEAD",
			Self::Merge => "Merge Conflict",
			Self::Rebase => "Stopped Rebase",
			Self::CherryPick => "Stopped Cherry-pick",
			Self::Revert => "Stopped Revert",
			Self::StashConflict => "Stash Conflict",
			Self::Programs => "Names a Program",
			Self::SlowHooks => "Slow Hooks",
			Self::FailingHooks => "Failing Hooks",
			Self::NoRepository => "Not a Repository",
			Self::NoFolder => "Missing Folder",
			Self::Broken => "Broken Repository",
		}
	}

	fn about(self) -> &'static str {
		match self {
			Self::ManyChanges => "Staged, unstaged, both, new, renamed, deleted, images, whitespace, long lines",
			Self::NoCommits => "git init and one new file",
			Self::LongHistory => "3,000 commits with merges",
			Self::Remote => "Branches, tags, and a local remote to fetch, pull and push",
			Self::RemoteGone => "Fetch, pull and push really fail here",
			Self::Stashes => "Three stashes, one with untracked files",
			Self::Trees => "A linked worktree, a locked one and a submodule",
			Self::Detached => "HEAD at an older commit",
			Self::Merge => "Changed by both, added by both, deleted by them, binary",
			Self::Rebase => "Stopped at the first of two commits",
			Self::CherryPick => "Stopped at a conflict",
			Self::Revert => "Stopped at a conflict",
			Self::StashConflict => "An applied stash that only fits in part",
			Self::Programs => "A filter that needs your permission",
			Self::SlowHooks => "Commit, check out and push take 20 seconds",
			Self::FailingHooks => "Commit and push are refused, check out fails afterwards",
			Self::NoRepository => "An empty folder",
			Self::NoFolder => "A folder that isn't there",
			Self::Broken => "HEAD holds garbage",
		}
	}

	/// makes the repository and opens it in the window to work in
	pub fn open(self, gooey: &Gooey, cx: &mut App) {
		let Ok(runner) = &gooey.runner else {
			return DebugWindow::say("Without the activity log nothing runs", cx);
		};
		let Some(home) = runner.home().map(Path::to_path_buf) else {
			return DebugWindow::say("There's no home to make it in", cx);
		};
		let label = self.label();
		let job = Job {
			key: format!("practice {label}").into(),
			icon: IconName::FolderGit2,
			doing: format!("Making \u{201c}{label}\u{201d}"),
			failed: format!("Couldn't make \u{201c}{label}\u{201d}"),
			stops: Stops::AtOnce,
			explain: None,
		};
		let work =
			async move |work: crate::activities::Work| self.make(&home.join("practice"), Arc::clone(work.runner())).await;
		let made = Activities::start(job, runner, cx, work, move |_| format!("Made \u{201c}{label}\u{201d}"));
		let gooey = gooey.clone();
		cx.spawn(async move |cx| {
			let made = made.await;
			cx.update(|cx| match made {
				Some(Ok(folder)) => gooey.show_window(Some(folder), cx),
				Some(Err(error)) => DebugWindow::say(format!("Couldn't make \u{201c}{label}\u{201d}: {error}"), cx),
				None => {}
			});
		})
		.detach();
	}

	/// makes the repository in a new folder below this one
	pub async fn make(self, parent: &Path, runner: Arc<Runner>) -> Result<PathBuf, GitError> {
		static NEXT: AtomicUsize = AtomicUsize::new(1);
		let folder = parent.join(NEXT.fetch_add(1, Ordering::Relaxed).to_string()).join(self.label());
		let bench = Bench { runner, folder };
		match self {
			Self::NoFolder => return Ok(bench.folder),
			Self::NoRepository => {
				Bench::written(fs::create_dir_all(&bench.folder))?;
				return Ok(bench.folder);
			}
			_ => bench.begin().await?,
		}
		match self {
			Self::ManyChanges => bench.many_changes().await?,
			Self::NoCommits => bench.write("first.txt", "nothing is committed yet\n")?,
			Self::LongHistory => bench.long_history().await?,
			Self::Remote => bench.remote().await?,
			Self::RemoteGone => {
				bench.commit("README.md", "a remote that went away\n", "Start").await?;
				bench.git(&["remote", "add", "origin", "/nowhere/gone.git"]).await?;
				bench.git(&["config", "branch.main.remote", "origin"]).await?;
				bench.git(&["config", "branch.main.merge", "refs/heads/main"]).await?;
			}
			Self::Stashes => {
				bench.commit("notes.txt", "one\ntwo\nthree\n", "Start").await?;
				bench.stash("one\nTWO\nthree\n", "half an idea").await?;
				bench.write("new idea.txt", "git doesn't track this one\n")?;
				bench.stash("ONE\ntwo\nthree\n", "with a new file").await?;
				bench.stash("one\ntwo\nthree\nfour\n", "before lunch").await?;
			}
			Self::Trees => bench.trees().await?,
			Self::Detached => {
				for (text, message) in [("one\n", "One"), ("two\n", "Two"), ("three\n", "Three")] {
					bench.commit("numbers.txt", text, message).await?;
				}
				bench.git(&["checkout", "--quiet", "--detach", "HEAD~1"]).await?;
			}
			Self::Merge => bench.merge().await?,
			Self::Rebase => {
				bench.fork().await?;
				bench.commit("other.txt", "another file\n", "Second of topic").await?;
				bench.stops(&["rebase", "main"]).await?;
			}
			Self::CherryPick => {
				bench.fork().await?;
				bench.git(&["checkout", "--quiet", "main"]).await?;
				bench.stops(&["cherry-pick", "topic"]).await?;
			}
			Self::Revert => {
				bench.fork().await?;
				bench.commit("shared.txt", "even later\n", "Change it again").await?;
				bench.stops(&["revert", "--no-edit", "HEAD~1"]).await?;
			}
			Self::StashConflict => {
				bench.commit("notes.txt", "one\n", "Start").await?;
				bench.stash("stashed\n", "won't fit").await?;
				bench.commit("notes.txt", "committed\n", "Change the same line").await?;
				bench.stops(&["stash", "apply"]).await?;
			}
			Self::Programs => {
				bench.write(".gitattributes", "*.secret filter=crypt\n")?;
				bench.commit("a.secret", "nothing secret\n", "Start").await?;
				bench.git(&["config", "filter.crypt.clean", "cat"]).await?;
				bench.git(&["config", "filter.crypt.smudge", "cat"]).await?;
			}
			Self::SlowHooks => {
				bench.remote().await?;
				for hook in ["pre-commit", "post-checkout", "pre-push"] {
					bench.hook(hook, "echo 'This takes a while' >&2\nsleep 20")?;
				}
				bench.write("app.txt", "commit me\n")?;
			}
			Self::FailingHooks => {
				bench.remote().await?;
				for hook in ["pre-commit", "post-checkout", "pre-push"] {
					bench.hook(hook, "echo \"The hook $(basename \"$0\") says no\" >&2\nexit 1")?;
				}
				bench.write("app.txt", "commit me\n")?;
			}
			Self::Broken => bench.write(".git/HEAD", "garbage\n")?,
			Self::NoRepository | Self::NoFolder => {}
		}
		Ok(bench.folder)
	}

	/// the page with a button for each of them
	pub fn page(gooey: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let rows = Self::ALL.map(|practice| {
			let gooey = gooey.clone();
			let button = DebugWindow::button(practice.label(), move |_, cx| practice.open(&gooey, cx));
			DebugWindow::line(button, practice.about(), cx)
		});
		div().child(
			DebugWindow::section(
				"Practice Repositories",
				"Each click makes a new one in the debug screen's own home and opens it. They're real, so break them.",
				cx,
			)
			.children(rows),
		)
	}
}

/// where a practice repository is made
struct Bench {
	runner: Arc<Runner>,
	folder: PathBuf,
}

impl Bench {
	fn written<Value>(result: io::Result<Value>) -> Result<Value, GitError> {
		result.map_err(|error| GitError::FileUnwritable(error.kind()))
	}

	async fn run(&self, invocation: Invocation) -> Result<Outcome, GitError> {
		self.runner.run(invocation).await.map_err(GitError::Run)
	}

	fn invocation(&self, options: &[&'static str]) -> Invocation {
		Invocation::git(Effect::Writes, &self.folder, options)
	}

	async fn must(&self, invocation: Invocation) -> Result<(), GitError> {
		let outcome = self.run(invocation).await?;
		if outcome.succeeded() { Ok(()) } else { Err(GitError::Refused(outcome)) }
	}

	async fn git(&self, options: &[&'static str]) -> Result<(), GitError> {
		self.must(self.invocation(options)).await
	}

	/// runs something that has to stop at a conflict, without which there is nothing to try out
	async fn stops(&self, options: &[&'static str]) -> Result<(), GitError> {
		let outcome = self.run(self.invocation(options)).await?;
		if outcome.succeeded() { Err(GitError::NoLongerInProgress) } else { Ok(()) }
	}

	async fn begin(&self) -> Result<(), GitError> {
		Self::written(fs::create_dir_all(&self.folder))?;
		self.git(&["init", "--quiet", "--initial-branch=main"]).await
	}

	fn write(&self, file: &str, content: impl AsRef<[u8]>) -> Result<(), GitError> {
		let file = self.folder.join(file);
		if let Some(folder) = file.parent() {
			Self::written(fs::create_dir_all(folder))?;
		}
		Self::written(fs::write(file, content))
	}

	fn hook(&self, name: &str, script: &str) -> Result<(), GitError> {
		let file = format!(".git/hooks/{name}");
		self.write(&file, format!("#!/bin/sh\n{script}\n"))?;
		Self::written(fs::set_permissions(self.folder.join(file), Permissions::from_mode(0o755)))
	}

	/// writes a file and commits everything that is there
	async fn commit(&self, file: &str, content: impl AsRef<[u8]>, message: &str) -> Result<(), GitError> {
		self.write(file, content)?;
		self.git(&["add", "--all"]).await?;
		self.must(self.invocation(&["commit", "--quiet"]).option("--message", message)).await
	}

	async fn stash(&self, notes: &str, message: &str) -> Result<(), GitError> {
		self.write("notes.txt", notes)?;
		let stash = self.invocation(&["stash", "push", "--quiet", "--include-untracked"]);
		self.must(stash.option("--message", message)).await
	}

	/// a square in one color as a bmp, the one kind of image that takes no packing
	pub fn image([red, green, blue]: [u8; 3], side: u32) -> Vec<u8> {
		// each row is filled up to four bytes
		let row = (side * 3).next_multiple_of(4);
		let size = row * side;
		let mut image = Vec::from(*b"BM");
		for number in [54 + size, 0, 54, 40, side, side, 1 | 24 << 16, 0, size, 2835, 2835, 0, 0] {
			image.extend(number.to_le_bytes());
		}
		for _ in 0..side {
			let start = image.len();
			(0..side).for_each(|_| image.extend([blue, green, red]));
			image.resize(start + row as usize, 0);
		}
		image
	}

	async fn many_changes(&self) -> Result<(), GitError> {
		let numbers = |changed: &[usize]| {
			let lines = (1..=60).map(|line| match changed.contains(&line) {
				true => format!("line {line}, which I changed\n"),
				false => format!("line {line}\n"),
			});
			lines.collect::<String>()
		};
		let code = "/// says hello\nfn hello(name: &str) -> String {\n\tformat!(\"Hello {name}\")\n}\n";
		self.write("src/hello.rs", code)?;
		self.write("src/deep/down/here/module.rs", "pub const DEPTH: usize = 4;\n")?;
		self.write("old name.txt", "a file that gets another name\nand keeps its content\nline for line\n")?;
		self.write("goes.txt", "gone soon\n")?;
		self.write("whitespace.txt", "no space at the end\n\ttabs\n    spaces\n")?;
		self.write("picture.bmp", Self::image([0, 99, 225], 96))?;
		self.write("data.bin", [0, 159, 146, 150, 0, 1, 2])?;
		self.write("run.sh", "#!/bin/sh\necho hello\n")?;
		self.write(".gitignore", "ignored.log\n")?;
		self.write("both.txt", numbers(&[]))?;
		self.commit("numbers.txt", numbers(&[]), "Start").await?;
		// staged
		self.write("both.txt", numbers(&[3]))?;
		self.write("src/deep/down/here/module.rs", "pub const DEPTH: usize = 5;\n")?;
		self.git(&["add", "--all"]).await?;
		self.git(&["mv", "old name.txt", "new name.txt"]).await?;
		// not staged
		self.write("both.txt", numbers(&[3, 30]))?;
		self.write("numbers.txt", numbers(&[5, 6, 25, 55]))?;
		self.write("src/hello.rs", code.replace("Hello {name}", "Hello {name}, how are you?"))?;
		self.write("whitespace.txt", "no space at the end   \n    tabs\n\tspaces\n")?;
		self.write("picture.bmp", Self::image([225, 0, 140], 120))?;
		self.write("data.bin", [0, 159, 146, 150, 0, 9, 9, 9])?;
		Self::written(fs::remove_file(self.folder.join("goes.txt")))?;
		Self::written(fs::set_permissions(self.folder.join("run.sh"), Permissions::from_mode(0o755)))?;
		// not tracked
		let long = "this line is so long that it has to be scrolled sideways, ".repeat(12);
		self.write("long lines.txt", format!("short\n{long}\nshort again\n"))?;
		self.write("no newline at the end.txt", "the last line has no newline")?;
		self.write("empty.txt", "")?;
		self.write("\u{fc}ml\u{e4}ut \u{1f980}.txt", "a name with other letters\n")?;
		self.write("ignored.log", "nobody sees this\n")
	}

	/// who wrote a commit of a long history, where a few people write half of it and many others the rest
	/// each of them is a picture that github is asked for, so there are enough to wait for and far fewer than commits
	fn author(commit: usize) -> String {
		const REGULARS: [&str; 3] = ["Debra Bugg", "Patch Adams", "Mo Dem"];
		const FIRST: [&str; 15] = [
			"Ada", "Bo", "Cleo", "Dev", "Edda", "Finn", "Gita", "Hugo", "Ines", "Jun", "Kai", "Lena", "Milo", "Nora", "Otis",
		];
		const LAST: [&str; 10] =
			["Branch", "Cherry", "Fork", "Hook", "Merge", "Patch", "Rebase", "Stash", "Tagg", "Woodtree"];
		let turn = commit / 2;
		match commit % 2 {
			0 => String::from(REGULARS[turn % REGULARS.len()]),
			_ => format!("{} {}", FIRST[turn % FIRST.len()], LAST[turn / FIRST.len() % LAST.len()]),
		}
	}

	async fn long_history(&self) -> Result<(), GitError> {
		const COMMITS: usize = 3_000;
		let mut stream = String::new();
		for commit in 1..=COMMITS {
			let (words, day) = (format!("Commit number {commit}"), 1_700_000_000 + commit * 9_000);
			let author = Self::author(commit);
			let email = author.to_lowercase().replace(' ', ".");
			stream.push_str(&format!(
				"commit refs/heads/main\nmark :{commit}\ncommitter {author} <{email}@example.com> {day} +0100\ndata {}\n{words}\n",
				words.len()
			));
			if commit > 1 {
				stream.push_str(&format!("from :{}\n", commit - 1));
			}
			// a second line that left some commits ago comes back
			if commit > 12 && commit % 10 == 0 {
				stream.push_str(&format!("merge :{}\n", commit - 7));
			}
			let content = format!("this is version {commit}\n");
			stream.push_str(&format!("M 644 inline file {}.txt\ndata {}\n{content}\n", commit % 25, content.len()));
		}
		self.must(self.invocation(&["fast-import", "--quiet"]).input(stream.into_bytes())).await?;
		self.git(&["reset", "--quiet", "--hard"]).await
	}

	/// a branch that is ahead of its remote and behind it, others of every kind, and tags
	async fn remote(&self) -> Result<(), GitError> {
		let there = self.folder.with_file_name("remote.git");
		let make = self.invocation(&["init", "--quiet", "--bare", "--initial-branch=main"]);
		self.must(make.operand(there.as_os_str())?).await?;
		let add = self.invocation(&["remote", "add"]);
		self.must(add.operand("origin")?.operand(there.as_os_str())?).await?;
		self.commit("README.md", "a repository with a remote\n", "Start").await?;
		self.git(&["tag", "v0.1.0"]).await?;
		self.git(&["checkout", "--quiet", "-b", "feature/login"]).await?;
		self.commit("login.txt", "log in\n", "Add a login").await?;
		self.git(&["checkout", "--quiet", "-b", "feature/logout"]).await?;
		self.commit("logout.txt", "log out\n", "Add a logout").await?;
		self.git(&["checkout", "--quiet", "main"]).await?;
		self.git(&["merge", "--quiet", "--no-ff", "--no-edit", "feature/login"]).await?;
		self.git(&["tag", "--annotate", "--message=The second one", "v0.2.0"]).await?;
		self.commit("theirs.txt", "one\n", "Something new on the remote").await?;
		self.commit("theirs.txt", "two\n", "Something else on the remote").await?;
		self.git(&["push", "--quiet", "--set-upstream", "origin", "main", "feature/login"]).await?;
		self.git(&["push", "--quiet", "origin", "HEAD:refs/heads/only-there"]).await?;
		self.git(&["remote", "set-head", "origin", "main"]).await?;
		self.git(&["reset", "--quiet", "--hard", "HEAD~2"]).await?;
		self.commit("mine.txt", "mine\n", "Something of mine").await?;
		self.write("mine.txt", "mine, and not committed yet\n")
	}

	async fn trees(&self) -> Result<(), GitError> {
		let inner = Self { runner: Arc::clone(&self.runner), folder: self.folder.with_file_name("library") };
		inner.begin().await?;
		inner.commit("library.txt", "used by others\n", "A library").await?;
		self.commit("README.md", "with worktrees and a submodule\n", "Start").await?;
		let add = self.invocation(&["submodule", "--quiet", "add"]);
		// a script that doesn't know the word that ends the options in front of an operand
		self.must(add.paths([inner.folder.as_os_str(), "library".as_ref()])).await?;
		self.git(&["commit", "--quiet", "--message=Add the library"]).await?;
		// newer there than what is recorded here
		inner.commit("library.txt", "used by many others\n", "A better library").await?;
		for (branch, options) in [
			("beside", &["worktree", "add", "--quiet", "-b", "beside"][..]),
			("locked", &["worktree", "add", "--quiet", "--lock", "--reason", "it's on a slow disk", "-b", "locked"][..]),
		] {
			let folder = self.folder.with_file_name(branch);
			self.must(self.invocation(options).operand(folder.as_os_str())?).await?;
			Self::written(fs::write(folder.join("new here.txt"), "not committed\n"))?;
		}
		Ok(())
	}

	/// two branches that change the same line, with the topic checked out
	async fn fork(&self) -> Result<(), GitError> {
		self.commit("shared.txt", "at first\n", "Start").await?;
		self.git(&["checkout", "--quiet", "-b", "topic"]).await?;
		self.commit("shared.txt", "as topic has it\n", "Change it on topic").await?;
		self.git(&["checkout", "--quiet", "main"]).await?;
		self.commit("shared.txt", "as main has it\n", "Change it on main").await?;
		self.git(&["checkout", "--quiet", "topic"]).await
	}

	async fn merge(&self) -> Result<(), GitError> {
		let text = |first: &str, last: &str| format!("{first}\n{}{last}\n", "the same on both sides\n".repeat(9));
		self.write("deleted there.txt", "at first\n")?;
		self.write("picture.bmp", Self::image([120, 120, 120], 64))?;
		self.commit("text.txt", text("at first", "at first"), "Start").await?;
		self.git(&["checkout", "--quiet", "-b", "topic"]).await?;
		Self::written(fs::remove_file(self.folder.join("deleted there.txt")))?;
		self.write("picture.bmp", Self::image([225, 0, 140], 64))?;
		self.write("added by both.txt", "as topic has it\n")?;
		self.commit("text.txt", text("as topic has it", "topic ends like this"), "Change it all on topic").await?;
		self.git(&["checkout", "--quiet", "main"]).await?;
		self.write("deleted there.txt", "changed here\n")?;
		self.write("picture.bmp", Self::image([0, 99, 225], 64))?;
		self.write("added by both.txt", "as main has it\n")?;
		self.commit("text.txt", text("as main has it", "main ends like this"), "Change it all on main").await?;
		self.stops(&["merge", "--no-edit", "topic"]).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Bench, Practice},
		crate::{
			git::{GitError, Head},
			sandbox::Sandbox,
			ui::image_heading::ImageHeading,
		},
		gpui::ImageFormat,
		std::{collections::BTreeSet, fs, sync::Arc},
	};

	#[test]
	fn make_test_every_practice_repository_is_what_its_name_says() {
		let sandbox = Sandbox::new();
		// as in the home of the debug screen
		let config = "[protocol \"file\"]\n\tallow = always\n";
		fs::write(sandbox.root().join("home/.gitconfig"), config).expect("a config");
		for practice in Practice::ALL {
			let made = practice.make(sandbox.root(), Arc::clone(sandbox.runner()));
			let folder = smol::block_on(made).unwrap_or_else(|error| panic!("{practice:?}: {error}"));
			assert_eq!(folder.exists(), practice != Practice::NoFolder, "{practice:?}");
			let repository = sandbox.open(&folder);
			let status = smol::block_on(repository.status());
			if let Practice::NoRepository | Practice::NoFolder | Practice::Broken = practice {
				assert!(status.is_err(), "{practice:?}");
				continue;
			}
			let status = status.unwrap_or_else(|error| panic!("{practice:?}: {error}"));
			let waits = smol::block_on(repository.in_progress(&status)).expect("an answer");
			let stopped =
				[Practice::Merge, Practice::Rebase, Practice::CherryPick, Practice::Revert, Practice::StashConflict];
			assert_eq!(waits.is_some(), stopped.contains(&practice), "{practice:?}: {waits:?}");
			assert_eq!(
				matches!(status.head, Head::Detached { .. }),
				[Practice::Detached, Practice::Rebase].contains(&practice),
				"{practice:?}"
			);
			let asks = matches!(smol::block_on(repository.check_programs()), Err(GitError::NamesPrograms(_)));
			assert_eq!(asks, practice == Practice::Programs, "{practice:?}");
		}
	}

	#[test]
	fn author_test_long_history_has_many_people_in_it_and_far_fewer_than_commits() {
		let authors = (1..=3_000).map(Bench::author).collect::<BTreeSet<_>>();
		assert_eq!(authors.len(), 153);
	}

	#[test]
	fn image_test_every_side_gives_a_picture_of_that_size() {
		for side in [1, 2, 3, 4, 5, 96] {
			let image = Bench::image([1, 2, 3], side);
			assert_eq!(ImageHeading::format(&image), Some(ImageFormat::Bmp), "{side}");
			assert_eq!(ImageHeading::size(ImageFormat::Bmp, &image), Some((side, side)), "{side}");
			let size = u32::from_le_bytes([image[2], image[3], image[4], image[5]]);
			assert_eq!(size as usize, image.len(), "{side}");
		}
	}
}
