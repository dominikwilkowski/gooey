mod everyday;
mod jujutsu;

use {
	super::DebugWindow,
	crate::{
		activities::{Activities, Job, Stops},
		command::{Effect, Invocation, Outcome, Runner},
		ui::Gooey,
		vcs::{Failure, Tool},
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
	Everyday,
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
	EverydayJj,
	Bookmarks,
	RemoteMoved,
	RemoteGoneJj,
	ConflictedBookmark,
	ConflictedChange,
	SeveralConflicts,
	DivergentChange,
	Immutable,
	Stack,
	LongEvolution,
	LongHistoryJj,
	Workspaces,
	StaleWorkspace,
	NotColocated,
	GitHalfway,
	LargeFile,
	Untracked,
}

impl Practice {
	pub const ALL: [Self; 38] = [
		Self::Everyday,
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
		Self::EverydayJj,
		Self::Bookmarks,
		Self::RemoteMoved,
		Self::RemoteGoneJj,
		Self::ConflictedBookmark,
		Self::ConflictedChange,
		Self::SeveralConflicts,
		Self::DivergentChange,
		Self::Immutable,
		Self::Stack,
		Self::LongEvolution,
		Self::LongHistoryJj,
		Self::Workspaces,
		Self::StaleWorkspace,
		Self::NotColocated,
		Self::GitHalfway,
		Self::LargeFile,
		Self::Untracked,
	];

	fn tool(self) -> Tool {
		match self {
			Self::EverydayJj
			| Self::Bookmarks
			| Self::RemoteMoved
			| Self::RemoteGoneJj
			| Self::ConflictedBookmark
			| Self::ConflictedChange
			| Self::SeveralConflicts
			| Self::DivergentChange
			| Self::Immutable
			| Self::Stack
			| Self::LongEvolution
			| Self::LongHistoryJj
			| Self::Workspaces
			| Self::StaleWorkspace
			| Self::NotColocated
			| Self::GitHalfway
			| Self::LargeFile
			| Self::Untracked => Tool::Jj,
			_ => Tool::Git,
		}
	}

	/// its name on the button, and that of its folder
	pub fn label(self) -> &'static str {
		match self {
			Self::Everyday | Self::EverydayJj => "Everyday Repository",
			Self::ManyChanges => "Many Changes",
			Self::NoCommits => "No Commits Yet",
			Self::LongHistory | Self::LongHistoryJj => "Long History",
			Self::Remote => "Ahead and Behind",
			Self::RemoteGone | Self::RemoteGoneJj => "Remote Is Gone",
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
			Self::Bookmarks => "Bookmarks",
			Self::ConflictedChange => "Conflicted Change",
			Self::DivergentChange => "Divergent Change",
			Self::NotColocated => "Not Colocated",
			Self::LargeFile => "Large File",
			Self::StaleWorkspace => "Stale Workspace",
			Self::RemoteMoved => "Remote Has Moved On",
			Self::ConflictedBookmark => "Conflicted Bookmark",
			Self::SeveralConflicts => "Several Conflicts",
			Self::Immutable => "Immutable Changes",
			Self::Stack => "Stack of Changes",
			Self::LongEvolution => "Long Evolution Log",
			Self::Workspaces => "Workspaces",
			Self::GitHalfway => "Git Stopped Halfway",
			Self::Untracked => "Untracked Files",
		}
	}

	fn about(self) -> &'static str {
		match self {
			Self::Everyday => "Some weeks of work by four people, with branches, merges, tags, a stash and a worktree",
			Self::EverydayJj => "The same weeks with bookmarks, a change on the side and a second workspace",
			Self::ManyChanges => "Staged, unstaged, both, new, renamed, deleted, images, whitespace, long lines",
			Self::NoCommits => "git init and one new file",
			Self::LongHistory | Self::LongHistoryJj => "3,000 commits with merges",
			Self::Remote => "Branches, tags, and a local remote to fetch, pull and push",
			Self::RemoteGone => "Fetch, pull and push really fail here",
			Self::RemoteGoneJj => "Fetch and push really fail here",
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
			Self::Bookmarks => "A remote, a bookmark ahead of it, and elided revisions",
			Self::ConflictedChange => "A merge of two changes to the same line",
			Self::DivergentChange => "One change described in two ways at once",
			Self::NotColocated => "No .git folder",
			Self::LargeFile => "A new file over jj's limit of 1 MiB",
			Self::StaleWorkspace => "Its change was abandoned in another workspace",
			Self::RemoteMoved => "Fetch for bookmarks that moved, were amended, deleted or are new",
			Self::ConflictedBookmark => "Moved here and on the remote",
			Self::SeveralConflicts => "One with three sides and a deleted file, one that's solved on top",
			Self::Immutable => "Pushed, tagged, and somebody else's bookmark",
			Self::Stack => "Five changes with many files each, to squash, split and reorder",
			Self::LongEvolution => "One change, rewritten 50 times",
			Self::Workspaces => "Three of them, with something to do in each",
			Self::GitHalfway => "A merge that Git began and didn't finish",
			Self::Untracked => "snapshot.auto-track only takes .md files",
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
			// both tools have one with the same name
			key: format!("practice {self:?}").into(),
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
	pub async fn make(self, parent: &Path, runner: Arc<Runner>) -> Result<PathBuf, Failure> {
		static NEXT: AtomicUsize = AtomicUsize::new(1);
		let folder = parent.join(NEXT.fetch_add(1, Ordering::Relaxed).to_string()).join(self.label());
		let bench = Bench { runner, folder };
		match self {
			Self::NoFolder => return Ok(bench.folder),
			Self::NoRepository => {
				Bench::written(fs::create_dir_all(&bench.folder))?;
				return Ok(bench.folder);
			}
			// most repositories of jj were one of git before
			Self::EverydayJj | Self::LongHistoryJj => bench.begin().await?,
			_ if self.tool() == Tool::Git => bench.begin().await?,
			_ => bench.begin_jj(self != Self::NotColocated).await?,
		}
		match self {
			Self::Everyday => bench.everyday().await?,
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
			Self::Bookmarks => bench.bookmarks().await?,
			Self::EverydayJj => bench.everyday_in_jj().await?,
			Self::RemoteMoved => bench.remote_moved().await?,
			Self::RemoteGoneJj => {
				bench.change("README.md", "a remote that went away\n", "Start").await?;
				bench.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
				bench.jj(&["git", "remote", "add", "origin", "/nowhere/gone.git"]).await?;
			}
			Self::ConflictedBookmark => bench.conflicted_bookmark().await?,
			Self::ConflictedChange => {
				bench.two_sides().await?;
				bench.jj(&["new", "main", "topic", "--message=Merge topic"]).await?;
			}
			Self::SeveralConflicts => bench.several_conflicts().await?,
			Self::Immutable => bench.immutable().await?,
			Self::Stack => bench.stack().await?,
			Self::LongEvolution => bench.long_evolution().await?,
			Self::LongHistoryJj => {
				bench.long_history().await?;
				bench.begin_jj(true).await?;
			}
			Self::Workspaces => bench.workspaces().await?,
			Self::GitHalfway => {
				bench.two_sides().await?;
				bench.jj(&["new", "main"]).await?;
				bench.stops(&["merge", "--no-edit", "topic"]).await?;
			}
			Self::Untracked => bench.untracked().await?,
			Self::DivergentChange => {
				bench.change("idea.txt", "an idea\n", "An idea").await?;
				bench.jj(&["describe", "@-", "--message=The idea, as one says it"]).await?;
				bench.jj(&["describe", "@-", "--message=The idea, as another says it", "--at-operation=@-"]).await?;
			}
			Self::NotColocated => {
				bench.change("README.md", "only jj knows this one\n", "Start").await?;
				bench.write("README.md", "only jj knows this one, and this isn't saved yet\n")?;
			}
			Self::LargeFile => {
				bench.change("README.md", "a large file beside it\n", "Start").await?;
				bench.write("README.md", "a larger file beside it\n")?;
				bench.write("large.bin", vec![0; 2 * 1024 * 1024])?;
			}
			Self::StaleWorkspace => bench.stale_workspace().await?,
			Self::NoRepository | Self::NoFolder => {}
		}
		Ok(bench.folder)
	}

	/// the page with a button for each of them
	pub fn page(gooey: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let rows = |tool, cx: &App| {
			let practices = Self::ALL.into_iter().filter(|practice| practice.tool() == tool);
			let rows = practices.map(|practice| {
				let gooey = gooey.clone();
				let button = DebugWindow::button(practice.label(), move |_, cx| practice.open(&gooey, cx));
				DebugWindow::line(button, practice.about(), cx)
			});
			rows.collect::<Vec<_>>()
		};
		div()
			.child(
				DebugWindow::section(
					"Practice Repositories",
					"Each click makes a new one in the debug screen's own home and opens it. They're real, so break them.",
					cx,
				)
				.children(rows(Tool::Git, cx)),
			)
			.child(DebugWindow::section("The Same for Jujutsu", "They need jj on this Mac.", cx).children(rows(Tool::Jj, cx)))
	}
}

/// where a practice repository is made
struct Bench {
	runner: Arc<Runner>,
	folder: PathBuf,
}

impl Bench {
	fn written<Value>(result: io::Result<Value>) -> Result<Value, Failure> {
		result.map_err(|error| Failure::FileUnwritable(error.kind()))
	}

	async fn run(&self, invocation: Invocation) -> Result<Outcome, Failure> {
		self.runner.run(invocation).await.map_err(Failure::Run)
	}

	fn invocation(&self, options: &[&'static str]) -> Invocation {
		Invocation::git(Effect::Writes, &self.folder, options)
	}

	async fn must(&self, invocation: Invocation) -> Result<(), Failure> {
		let outcome = self.run(invocation).await?;
		if outcome.succeeded() { Ok(()) } else { Err(Failure::Refused(outcome)) }
	}

	async fn git(&self, options: &[&'static str]) -> Result<(), Failure> {
		self.must(self.invocation(options)).await
	}

	/// runs something that has to stop at a conflict, without which there is nothing to try out
	async fn stops(&self, options: &[&'static str]) -> Result<(), Failure> {
		let outcome = self.run(self.invocation(options)).await?;
		if outcome.succeeded() { Err(Failure::NoLongerInProgress) } else { Ok(()) }
	}

	async fn begin(&self) -> Result<(), Failure> {
		Self::written(fs::create_dir_all(&self.folder))?;
		self.git(&["init", "--quiet", "--initial-branch=main"]).await
	}

	/// an empty remote in a folder beside the repository
	async fn remote_beside(&self) -> Result<(), Failure> {
		let there = self.folder.with_file_name("remote.git");
		let make = self.invocation(&["init", "--quiet", "--bare", "--initial-branch=main"]);
		self.must(make.operand(there.as_os_str())?).await?;
		let add = self.invocation(&["remote", "add"]);
		self.must(add.operand("origin")?.operand(there.as_os_str())?).await
	}

	fn write(&self, file: &str, content: impl AsRef<[u8]>) -> Result<(), Failure> {
		let file = self.folder.join(file);
		if let Some(folder) = file.parent() {
			Self::written(fs::create_dir_all(folder))?;
		}
		Self::written(fs::write(file, content))
	}

	fn hook(&self, name: &str, script: &str) -> Result<(), Failure> {
		let file = format!(".git/hooks/{name}");
		self.write(&file, format!("#!/bin/sh\n{script}\n"))?;
		Self::written(fs::set_permissions(self.folder.join(file), Permissions::from_mode(0o755)))
	}

	/// writes a file and commits everything that is there
	async fn commit(&self, file: &str, content: impl AsRef<[u8]>, message: &str) -> Result<(), Failure> {
		self.write(file, content)?;
		self.git(&["add", "--all"]).await?;
		self.must(self.invocation(&["commit", "--quiet"]).option("--message", message)).await
	}

	async fn stash(&self, notes: &str, message: &str) -> Result<(), Failure> {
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

	async fn many_changes(&self) -> Result<(), Failure> {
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

	async fn long_history(&self) -> Result<(), Failure> {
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
	async fn remote(&self) -> Result<(), Failure> {
		self.remote_beside().await?;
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

	async fn trees(&self) -> Result<(), Failure> {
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
	async fn fork(&self) -> Result<(), Failure> {
		self.commit("shared.txt", "at first\n", "Start").await?;
		self.git(&["checkout", "--quiet", "-b", "topic"]).await?;
		self.commit("shared.txt", "as topic has it\n", "Change it on topic").await?;
		self.git(&["checkout", "--quiet", "main"]).await?;
		self.commit("shared.txt", "as main has it\n", "Change it on main").await?;
		self.git(&["checkout", "--quiet", "topic"]).await
	}

	async fn merge(&self) -> Result<(), Failure> {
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
			jj::{HeldBack, Repository, Target},
			sandbox::Sandbox,
			ui::image_heading::ImageHeading,
			vcs::{Commit, Edge, Failure, Head, Revision, Tool},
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
		for practice in Practice::ALL.into_iter().filter(|practice| practice.tool() == Tool::Git) {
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
			let asks = matches!(smol::block_on(repository.check_programs()), Err(Failure::NamesPrograms(_)));
			assert_eq!(asks, practice == Practice::Programs, "{practice:?}");
		}
	}

	#[test]
	fn make_test_every_practice_repository_of_jj_is_what_its_name_says() {
		let sandbox = Sandbox::new();
		// writes the config of jj too
		sandbox.jj_repository("config");
		for practice in Practice::ALL.into_iter().filter(|practice| practice.tool() == Tool::Jj) {
			let made = practice.make(sandbox.root(), Arc::clone(sandbox.runner()));
			let folder = smol::block_on(made).unwrap_or_else(|error| panic!("{practice:?}: {error}"));
			assert_eq!(smol::block_on(Tool::of(&folder)), Some(Tool::Jj), "{practice:?}");
			let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
			assert_eq!(matches!(opened, Err(Failure::NotColocated(_))), practice == Practice::NotColocated, "{practice:?}");
			let Ok(repository) = opened else {
				continue;
			};
			let saved = smol::block_on(repository.reading(true)).saved;
			let is_halfway = matches!(saved, Err(HeldBack::GitHalfway(_)));
			assert_eq!(is_halfway, practice == Practice::GitHalfway, "{practice:?}: {saved:?}");
			let is_stale = matches!(saved, Err(HeldBack::Stale));
			assert_eq!(is_stale, practice == Practice::StaleWorkspace, "{practice:?}");
			let leaves_out = saved.is_ok_and(|saved| !saved.left_out.is_empty());
			let leaves_some = [Practice::LargeFile, Practice::Untracked].contains(&practice);
			assert_eq!(leaves_out, leaves_some, "{practice:?}");
			let history = smol::block_on(repository.history(0, 100)).unwrap_or_else(|error| panic!("{practice:?}: {error}"));
			let any = |is: fn(&Revision) -> bool| {
				let mut revisions = history.iter().filter_map(|commit: &Commit| commit.revision.as_deref());
				revisions.any(is)
			};
			let has_conflict = [Practice::ConflictedChange, Practice::SeveralConflicts].contains(&practice);
			assert_eq!(any(|revision| revision.is_conflicted), has_conflict, "{practice:?}");
			assert_eq!(any(Revision::is_divergent), practice == Practice::DivergentChange, "{practice:?}");
			let mut edges = history.iter().flat_map(|commit| &commit.edges);
			let has_gap = edges.any(|edge| matches!(edge, Edge::Indirect(_)));
			assert_eq!(has_gap, [Practice::EverydayJj, Practice::Bookmarks].contains(&practice), "{practice:?}");
			let references = sandbox.jj_references(&folder);
			let is_torn = references.branches.iter().any(|bookmark| bookmark.also_at.is_some());
			assert_eq!(is_torn, practice == Practice::ConflictedBookmark, "{practice:?}");
			let is_so = match practice {
				Practice::EverydayJj => {
					let authors = history.iter().map(|commit| &commit.author).collect::<BTreeSet<_>>();
					authors.len() >= 3 && references.tags.len() == 2 && references.workspaces.len() == 2
				}
				Practice::Workspaces => references.workspaces.len() == 3,
				Practice::LongEvolution => smol::block_on(repository.evolution(&Target::Current)).expect("it").len() >= 50,
				Practice::LongHistoryJj => history.len() == 100,
				Practice::Immutable => {
					let revisions = history.iter().filter_map(|commit| commit.revision.as_ref());
					// main, the tag and the bookmark of somebody else
					revisions.filter(|revision| revision.immutable.is_some()).count() >= 3
				}
				Practice::RemoteMoved => {
					let before = references.remote_branches;
					sandbox.jj(&folder, &["git", "fetch"]);
					let after = sandbox.jj_references(&folder).remote_branches;
					let moved = |name: &str| {
						let [before, after] = [&before, &after].map(|all| all.iter().find(|branch| branch.name == name));
						before.map(|branch| &branch.commit) != after.map(|branch| &branch.commit)
					};
					let names = ["main", "feature/ahead", "feature/amended", "feature/deleted", "feature/new"];
					names.iter().all(|name| moved(&format!("origin/{name}")))
				}
				_ => true,
			};
			assert!(is_so, "{practice:?}");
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
