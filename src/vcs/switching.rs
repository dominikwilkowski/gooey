use {
	super::{Failure, FileState, Head, Status, Tool},
	crate::{
		command::{Effect, Invocation, Runner},
		git::{self, Allowed, Warnings},
		jj,
		undo::Journal,
	},
	smol::fs,
	std::{
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		fs::read_dir,
		io::ErrorKind,
		os::unix::{ffi::OsStrExt, fs::PermissionsExt},
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// why a repository goes on with the tool that it is worked on with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSwitch {
	/// the app is changing something in it
	Changing,
	/// a merge, a pick, a revert or a rebase has not ended, or files are in conflict
	Concluding,
	/// jj would save the big files themselves
	Lfs,
	/// files that were left out of the folder on purpose, which jj would take for deleted
	Sparse,
	/// the same by the word of jj, which git would take for deleted
	SparseInJj,
	/// the current change or what it is on is in conflict, for which git would show the files that jj keeps it in
	Unresolved,
	/// what git keeps for it is not in a folder of its own inside it
	KeptElsewhere,
}

impl Display for NoSwitch {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Changing => "Gooey is changing something in this repository. Try again when that's done",
			Self::Concluding => {
				"A merge, cherry-pick, revert or rebase is in progress, or files are in conflict. Finish or abort it first"
			}
			Self::Lfs => {
				"This repository uses Git LFS, and Jujutsu doesn't. It would save the big files themselves, so Gooey doesn't set it up here"
			}
			Self::Sparse => {
				"A sparse checkout leaves some files out of this folder, and Jujutsu would think you deleted them. Get them back first with git sparse-checkout disable"
			}
			Self::SparseInJj => {
				"This workspace leaves some files out, and Git would think you deleted them. Get them back first with jj sparse reset"
			}
			Self::Unresolved => {
				"The current change or its parent is in conflict, and Git can't show that. Resolve it first, or begin a new change somewhere else"
			}
			Self::KeptElsewhere => {
				"This folder has no .git folder of its own, because it's a linked worktree, a workspace or a submodule. Gooey can only switch where there is one"
			}
		})
	}
}

/// one thing that is different for a repository once it is worked on with the other tool
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Meaning {
	Stashes(usize),
	/// staged files, and how many of them have something else in the index than on the disk
	Staged {
		files: usize,
		differing: usize,
	},
	Untracked(usize),
	/// tracked files whose edits git was told not to look at
	Hidden(usize),
	/// the hooks that git runs here, by their names
	Hooks(Vec<String>),
	/// the filters that git sends files through here, by their names
	Filters(Vec<String>),
	/// the worktrees beside this one
	Worktrees(usize),
	/// jj has no name or no address to put into a change
	Nameless,
	/// the changes of mine that no bookmark leads to
	Unnamed(usize),
	Edited(usize),
	/// the current change has several parents, of which git knows one
	Merge,
	NoBranch,
	/// jj can't say what is in its repository
	Unreadable,
}

/// a repository that is about to be worked on with the other tool, and what that means for it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Switch {
	pub folder: PathBuf,
	pub to: Tool,
	pub meanings: Vec<Meaning>,
}

impl Switch {
	/// the file that says that i don't want to be asked whether to use jj here
	const DISMISSED: &'static str = ".git/gooey/jj-dismissed";

	/// what it would mean for the repository at the top of a folder, or why it can't be
	pub async fn look(folder: &Path, to: Tool, runner: Arc<Runner>, allowed: &[Allowed]) -> Result<Self, Failure> {
		// git would go on looking further up, and find another repository there
		match fs::symlink_metadata(folder.join(".git")).await {
			Ok(kept) if kept.is_dir() => {}
			Err(_) if fs::symlink_metadata(folder.join(".jj/repo")).await.is_ok_and(|kept| kept.is_dir()) => {
				return Err(Failure::NotColocated(folder.to_path_buf()));
			}
			_ => return Err(NoSwitch::KeptElsewhere.into()),
		}
		let git = git::Repository::open(folder, runner, allowed).await?;
		let meanings = match to {
			Tool::Git => Self::leaving_jj(&git).await?,
			Tool::Jj => {
				let status = git.status().await?;
				let listed = Self::listed(&git).await?;
				Self::can_go_on(&git, &status, &listed).await?;
				Self::leaving_git(&git, &status, &listed).await?
			}
		};
		Ok(Self { folder: git.folder().to_path_buf(), to, meanings })
	}

	/// every file that git tracks with a letter in front of it, which says what git was told to pass over
	async fn listed(git: &git::Repository) -> Result<Vec<u8>, Failure> {
		let listed = Invocation::git(Effect::Reads, git.folder(), &["ls-files", "-v", "-z"]);
		git::Repository::read(git.runner(), listed, Warnings::SpoilTheAnswer).await
	}

	async fn can_go_on(git: &git::Repository, status: &Status, listed: &[u8]) -> Result<(), Failure> {
		// jj also takes them for deleted where it was here before, and everything else holds its saves back by itself
		if listed.split(|byte| *byte == 0).any(|file| file.to_ascii_uppercase().starts_with(b"S ")) {
			return Err(NoSwitch::Sparse.into());
		}
		if Tool::has_jj(git.folder()).await {
			return Ok(());
		}
		if git.in_progress(status).await?.is_some() {
			return Err(NoSwitch::Concluding.into());
		}
		if Self::filters(git, listed).await?.iter().any(|filter| filter == "lfs") {
			return Err(NoSwitch::Lfs.into());
		}
		Ok(())
	}

	/// the filters that the rules of a repository name, out of a list of its files with a letter in front of each
	async fn filters(git: &git::Repository, listed: &[u8]) -> Result<Vec<String>, Failure> {
		let names = listed.split(|byte| *byte == 0).filter_map(|file| file.get(2..));
		let rules = names.filter(|name| name.ends_with(b".gitattributes"));
		// the one at the top can be new, and another one belongs to this repository alone
		let rules = rules.chain([&b".gitattributes"[..], &b".git/info/attributes"[..]]);
		let rules = rules.map(|name| git.folder().join(OsStr::from_bytes(name)));
		jj::Repository::filters_in(rules.collect()).await
	}

	async fn leaving_git(git: &git::Repository, status: &Status, listed: &[u8]) -> Result<Vec<Meaning>, Failure> {
		let count = |is: fn(FileState) -> bool| status.files.iter().filter(|file| is(file.state)).count();
		let staged = Meaning::Staged {
			files: count(FileState::has_staged),
			differing: count(|state| state.has_staged() && state.has_unstaged()),
		};
		let hidden = listed.split(|byte| *byte == 0).filter(|file| file.first().is_some_and(u8::is_ascii_lowercase));
		let meanings = [
			Meaning::Stashes(status.stashes),
			staged,
			Meaning::Untracked(count(|state| state == FileState::Untracked)),
			Meaning::Hidden(hidden.count()),
			Meaning::Hooks(Self::hooks(git).await?),
			Meaning::Filters(Self::filters(git, listed).await?),
			Meaning::Worktrees(git.worktrees().await?.len().saturating_sub(1)),
		];
		let mut meanings = Vec::from(meanings);
		meanings.retain(|meaning| !meaning.is_nothing());
		for setting in ["user.name", "user.email"] {
			let asked = Invocation::jj(Effect::Reads, git.folder(), &["config", "get"]).operand(setting)?;
			let known = git::Repository::read(git.runner(), asked, Warnings::AreBesideThePoint).await;
			if known.is_ok_and(|known| known.trim_ascii().is_empty()) {
				meanings.push(Meaning::Nameless);
				break;
			}
		}
		Ok(meanings)
	}

	/// the hooks that git would run, which are the files with the names of one that can be run
	async fn hooks(git: &git::Repository) -> Result<Vec<String>, Failure> {
		let asked = Invocation::git(Effect::Reads, git.folder(), &["rev-parse", "--git-path", "hooks"]);
		let folder = git::Repository::read(git.runner(), asked, Warnings::SpoilTheAnswer).await?;
		let folder = git.folder().join(OsStr::from_bytes(folder.strip_suffix(b"\n").unwrap_or(&folder)));
		let hooks = smol::unblock(move || {
			let files = read_dir(folder).into_iter().flatten().flatten();
			let files = files.filter(|file| {
				// also where it is a link
				let kept = file.path().metadata();
				kept.is_ok_and(|kept| kept.is_file() && kept.permissions().mode() & 0o111 != 0)
			});
			let names = files.filter_map(|file| file.file_name().into_string().ok());
			// the samples that git puts there, and the helpers of a program that made the hooks
			let mut names = names.filter(|name| !name.contains('.')).collect::<Vec<_>>();
			names.sort();
			names
		});
		Ok(hooks.await)
	}

	/// whether the current change is a merge, where git can go on with it at all
	/// a jj that gives no answer is in nobody's way
	async fn can_leave(git: &git::Repository) -> Result<bool, Failure> {
		let said = async |options: &[&'static str]| {
			let asked = Invocation::jj(Effect::Reads, git.folder(), options);
			git::Repository::read(git.runner(), asked, Warnings::AreBesideThePoint).await.unwrap_or_default()
		};
		if !matches!(said(&["sparse", "list"]).await.trim_ascii(), b"" | b".") {
			return Err(NoSwitch::SparseInJj.into());
		}
		const LETTERS: &str = "--template=if(conflict, \"c\") ++ \
			if(self.current_working_copy() && self.parents().len() > 1, \"m\")";
		let letters = said(&["log", "--no-graph", "--revisions=@ | @-", LETTERS]).await;
		if letters.contains(&b'c') {
			return Err(NoSwitch::Unresolved.into());
		}
		Ok(letters.contains(&b'm'))
	}

	/// git is asked what it will show, because jj may not be there or not able to answer
	async fn leaving_jj(git: &git::Repository) -> Result<Vec<Meaning>, Failure> {
		let options = ["log", "--no-graph", "--template=\"x\""];
		let mine = "mutable() ~ empty() ~ @ ~ ::(bookmarks() | remote_bookmarks() | tags())";
		let unnamed = Invocation::jj(Effect::Reads, git.folder(), &options).option("--revisions", mine);
		let unnamed = git::Repository::read(git.runner(), unnamed, Warnings::AreBesideThePoint).await;
		let is_merge = Self::can_leave(git).await?;
		let status = git.status().await?;
		let mut meanings = Vec::from([
			unnamed.map_or(Meaning::Unreadable, |unnamed| Meaning::Unnamed(unnamed.len())),
			Meaning::Edited(status.files.len()),
		]);
		meanings.extend(is_merge.then_some(Meaning::Merge));
		// on the first change of all jj leaves git at a name that is no branch
		let is_nowhere = match &status.head {
			Head::Detached { .. } => true,
			Head::Unborn { branch } => branch == "(null)",
			_ => false,
		};
		meanings.extend(is_nowhere.then_some(Meaning::NoBranch));
		meanings.retain(|meaning| !meaning.is_nothing());
		Ok(meanings)
	}

	/// does it, where everything that can have changed since the look is looked at again
	/// nothing of jj is ever removed, so that what only jj knows is there again once it is used again
	pub async fn carry_out(self, runner: Arc<Runner>, allowed: &[Allowed]) -> Result<(), Failure> {
		let git = git::Repository::open(&self.folder, runner, allowed).await?;
		if self.to == Tool::Git {
			Self::can_leave(&git).await?;
			return Self::note(&self.folder, Tool::USES_GIT).await;
		}
		let alone = git.alone().await?;
		Self::can_go_on(&git, &git.status().await?, &Self::listed(&git).await?).await?;
		if !Tool::has_jj(&self.folder).await {
			jj::Repository::begin(&git, alone).await?;
		}
		match fs::remove_file(self.folder.join(Tool::USES_GIT)).await {
			Err(error) if error.kind() != ErrorKind::NotFound => Err(Failure::unwritable(error)),
			_ => Ok(()),
		}
	}

	/// writes an empty file into the folder that the app has in the one of git, whose name says everything
	async fn note(folder: &Path, name: &'static str) -> Result<(), Failure> {
		let file = folder.join(name);
		let noted = smol::unblock(move || {
			file.parent().map_or(Ok(()), Journal::prepare_folder)?;
			match Journal::new_file(&file) {
				Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(Journal::write_error(error)),
				_ => Ok(()),
			}
		});
		Ok(noted.await?)
	}

	/// whether to ask if jj should be used here: it is there, it isn't used, and somebody made commits with it
	/// it is only worth a question, so whatever goes wrong is a no
	pub async fn is_worth_asking(git: &git::Repository) -> bool {
		let (folder, runner) = (git.folder(), git.runner());
		let kept = fs::symlink_metadata(folder.join(".git")).await;
		let was_dismissed = fs::symlink_metadata(folder.join(Self::DISMISSED)).await.is_ok();
		if !runner.jj().is_absolute()
			|| !kept.is_ok_and(|kept| kept.is_dir())
			|| was_dismissed
			|| Tool::has_jj(folder).await
		{
			return false;
		}
		let newest = ["log", "--max-count=100", "--format=raw", "--no-show-signature", "--branches", "--remotes"];
		let newest = Invocation::git(Effect::Reads, folder, &newest);
		let newest = git::Repository::read(runner, newest, Warnings::AreBesideThePoint).await.unwrap_or_default();
		// every line of a message is moved to the right
		newest.split(|byte| *byte == b'\n').any(|line| line.starts_with(b"change-id "))
	}

	/// never asks that again in a repository, also not in its copies and after it was moved
	pub async fn dismiss(folder: &Path) -> Result<(), Failure> {
		Self::note(folder, Self::DISMISSED).await
	}
}

impl Meaning {
	fn is_nothing(&self) -> bool {
		match self {
			Self::Stashes(count) | Self::Untracked(count) | Self::Hidden(count) | Self::Worktrees(count) => *count == 0,
			Self::Staged { files: count, .. } | Self::Unnamed(count) | Self::Edited(count) => *count == 0,
			Self::Hooks(names) | Self::Filters(names) => names.is_empty(),
			Self::Nameless | Self::Merge | Self::NoBranch | Self::Unreadable => false,
		}
	}

	/// what it is about, and what becomes of it
	pub fn words(&self) -> (String, String) {
		let counted = |count: usize, one: &str, more: &str| match count {
			1 => format!("1 {one}"),
			count => format!("{count} {more}"),
		};
		let they = |count: usize, one: &str, more: &str| String::from(if count == 1 { one } else { more });
		match self {
			Self::Stashes(count) => (
				counted(*count, "stash", "stashes"),
				they(
					*count,
					"It stays in Git, but Jujutsu doesn't show it. Apply it first if you still need it.",
					"They stay in Git, but Jujutsu doesn't show them. Apply them first if you still need them.",
				),
			),
			Self::Staged { files, differing } => {
				let goes = they(*files, "It goes", "They go");
				let mut words = format!(
					"{goes} into your current change, together with your other edits. Jujutsu has no staging, so a file you only untracked stays tracked."
				);
				if *differing > 0 {
					let which = counted(*differing, "file was", "files were");
					words += &format!(
						" {which} edited after staging, and only what's on disk is kept. Commit first if you need what's staged."
					);
				}
				(counted(*files, "staged file", "staged files"), words)
			}
			Self::Untracked(count) => (
				counted(*count, "untracked file", "untracked files"),
				they(
					*count,
					"It goes into your current change too, unless it's larger than jj's limit for new files.",
					"They go into your current change too, except for those larger than jj's limit for new files.",
				),
			),
			Self::Hidden(count) => (
				counted(*count, "file marked --assume-unchanged", "files marked --assume-unchanged"),
				they(
					*count,
					"Jujutsu doesn't know that mark, so your edits in it go into your current change.",
					"Jujutsu doesn't know that mark, so your edits in them go into your current change.",
				),
			),
			Self::Hooks(names) => (
				match names.as_slice() {
					[name] => format!("The {name} hook"),
					names => format!("{} hooks", names.len()),
				},
				String::from("Jujutsu doesn't run Git's hooks."),
			),
			Self::Filters(names) => (
				match names.as_slice() {
					[name] => format!("The {name} filter"),
					names => format!("The filters {}", names.join(", ")),
				},
				String::from(
					"Jujutsu doesn't run Git's filters. It saves the files as they are on disk, also what a filter would encrypt.",
				),
			),
			Self::Worktrees(count) => (
				counted(*count, "linked worktree", "linked worktrees"),
				they(
					*count,
					"It stays with Git. Jujutsu doesn't know about it.",
					"They stay with Git. Jujutsu doesn't know about them.",
				),
			),
			Self::Nameless => (
				String::from("Jujutsu doesn't know your name or email"),
				String::from(
					"It doesn't read them from Git, and changes without them can't be pushed. Set user.name and user.email with jj config set --user first.",
				),
			),
			Self::Unnamed(count) => (
				counted(*count, "change has no bookmark", "changes have no bookmark"),
				they(
					*count,
					"It's on no branch, so Git doesn't show it. Give it a bookmark first if you want to go on with it.",
					"They're on no branch, so Git doesn't show them. Give them a bookmark first if you want to go on with them.",
				),
			),
			Self::Edited(count) => (
				counted(*count, "edited file", "edited files"),
				they(
					*count,
					"It stays as it is, and is uncommitted again. Its description stays in Jujutsu.",
					"They stay as they are, and are uncommitted again. Their description stays in Jujutsu.",
				),
			),
			Self::Merge => (
				String::from("Your current change is a merge"),
				String::from("Git only goes on from its first parent. A commit there leaves the others out."),
			),
			Self::NoBranch => (
				String::from("No branch is checked out"),
				String::from("Jujutsu doesn't check out any. Switch to one before you commit."),
			),
			Self::Unreadable => (
				String::from("Jujutsu can't read its part"),
				String::from("Gooey can't tell which changes have no bookmark. They stay in the .jj folder."),
			),
		}
	}
}

impl From<NoSwitch> for Failure {
	fn from(reason: NoSwitch) -> Self {
		Self::NoSwitch(reason)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Meaning, NoSwitch, Switch},
		crate::{
			command::{Effect, Invocation},
			sandbox::Sandbox,
			vcs::{Failure, Tool},
		},
		std::{
			fs::{self, Permissions},
			os::unix::fs::PermissionsExt,
			path::Path,
			sync::Arc,
		},
	};

	impl Sandbox {
		/// gives jj a name, as i have one in its config
		fn named_in_jj(&self) {
			let config = "[user]\nname = \"Test Author\"\nemail = \"author@example.invalid\"\n";
			fs::write(Self::jj_config(self.root()), config).expect("written");
		}

		fn look_at(&self, folder: &Path, to: Tool) -> Result<Switch, Failure> {
			smol::block_on(Switch::look(folder, to, Arc::clone(self.runner()), &[]))
		}

		/// what a yes to the sheet does
		fn switch(&self, folder: &Path, to: Tool) -> Result<Vec<Meaning>, Failure> {
			let switch = self.look_at(folder, to)?;
			let meanings = switch.meanings.clone();
			smol::block_on(switch.carry_out(Arc::clone(self.runner()), &[]))?;
			Ok(meanings)
		}

		fn tool_of(folder: &Path) -> Option<Tool> {
			smol::block_on(Tool::of(folder))
		}

		fn file(folder: &Path, name: &str) -> String {
			fs::read_to_string(folder.join(name)).expect("readable")
		}
	}

	#[test]
	fn carry_out_test_every_file_branch_and_stash_stays_and_what_goes_away_was_said() {
		let sandbox = Sandbox::new();
		sandbox.named_in_jj();
		let (folder, _) = sandbox.with_remote("my project");
		sandbox.git(&folder, &["branch", "--track", "behind", "origin/main"]);
		sandbox.commit(&folder, "file", "pushed\n");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main", "main:late"]);
		sandbox.git(&folder, &["branch", "late", "main~1"]);
		sandbox.git(&folder, &["branch", "--set-upstream-to=origin/late", "late"]);
		sandbox.commit(&folder, "file", "ahead\n");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "--quiet"]);
		fs::write(folder.join("file"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		fs::write(folder.join("file"), "edited since\n").expect("written");
		fs::write(folder.join("new"), "new\n").expect("written");
		for (name, mode) in [("pre-commit", 0o755), ("pre-push.sample", 0o755), ("post-merge", 0o644)] {
			let hook = folder.join(".git/hooks").join(name);
			fs::create_dir_all(folder.join(".git/hooks")).expect("a folder");
			fs::write(&hook, "#!/bin/sh\n").expect("written");
			fs::set_permissions(hook, Permissions::from_mode(mode)).expect("set");
		}
		let refs =
			|| sandbox.text(&folder, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/stash"]);
		let (before, head) = (refs(), sandbox.text(&folder, &["rev-parse", "HEAD"]));
		let meanings = sandbox.switch(&folder, Tool::Jj).expect("switched");
		assert_eq!(
			meanings,
			[
				Meaning::Stashes(1),
				Meaning::Staged { files: 1, differing: 1 },
				Meaning::Untracked(1),
				Meaning::Hooks(vec![String::from("pre-commit")]),
			]
		);
		assert_eq!(Sandbox::tool_of(&folder), Some(Tool::Jj));
		assert_eq!(refs(), before);
		assert_eq!(sandbox.jj_id(&folder, "@-"), head);
		assert_eq!(
			(Sandbox::file(&folder, "file"), Sandbox::file(&folder, "new")),
			("edited since\n".into(), "new\n".into())
		);
		let references = sandbox.jj_references(&folder);
		let upstream = |name: &str| {
			let bookmark = references.branches.iter().find(|bookmark| bookmark.name == name).expect("a bookmark");
			bookmark.upstream.as_ref().and_then(|upstream| upstream.ahead_behind)
		};
		// jj would move the late one, and can't follow a branch of another name
		assert_eq!([upstream("main"), upstream("late"), upstream("behind")], [Some((1, 0)), None, None]);
	}

	#[test]
	fn carry_out_test_git_and_back_again_keeps_everything_that_only_jj_knows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("project");
		sandbox.jj_commit(&folder, "named");
		sandbox.jj(&folder, &["bookmark", "create", "main", "--revision=@-"]);
		sandbox.jj_commit(&folder, "nameless");
		fs::write(folder.join("edited"), "mine\n").expect("written");
		sandbox.jj(&folder, &["describe", "--message=words"]);
		let states = || sandbox.jj_states(&folder);
		let (before, change) = (states(), sandbox.jj_change(&folder, "@"));
		let meanings = sandbox.switch(&folder, Tool::Git).expect("switched");
		assert_eq!(meanings, [Meaning::Unnamed(1), Meaning::Edited(1), Meaning::NoBranch]);
		assert_eq!(Sandbox::tool_of(&folder), Some(Tool::Git));
		// from a folder inside of it too
		fs::create_dir(folder.join("inside")).expect("a folder");
		assert_eq!(Sandbox::tool_of(&folder.join("inside")), Some(Tool::Git));
		assert_eq!(Sandbox::file(&folder, "edited"), "mine\n");
		assert_eq!(states(), before);
		sandbox.switch(&folder, Tool::Git).expect("a second yes, from another window");
		sandbox.switch(&folder, Tool::Jj).expect("switched back");
		assert_eq!(Sandbox::tool_of(&folder), Some(Tool::Jj));
		assert_eq!((states(), sandbox.jj_change(&folder, "@")), (before, change));
	}

	#[test]
	fn look_test_repository_that_jj_would_damage_is_refused_and_nothing_is_made() {
		let sandbox = Sandbox::new();
		sandbox.named_in_jj();
		let lfs = sandbox.committed("lfs", &[(".gitattributes", b"*.png filter=lfs diff=lfs\n"), ("file", b"1\n")]);
		let sparse = sandbox.committed("sparse", &[("file", b"1\n"), ("left out", b"1\n")]);
		sandbox.git(&sparse, &["sparse-checkout", "set", "--no-cone", "/file"]);
		let merging = sandbox.committed("merging", &[("file", b"1\n")]);
		sandbox.git(&merging, &["switch", "--quiet", "--create", "topic"]);
		sandbox.commit(&merging, "other", "1\n");
		sandbox.git(&merging, &["switch", "--quiet", "main"]);
		sandbox.git(&merging, &["merge", "--quiet", "--no-ff", "--no-commit", "topic"]);
		let tree = sandbox.root().join("tree");
		sandbox.git(&merging, &["worktree", "add", "--quiet", "../tree", "topic"]);
		for (folder, why) in [
			(&lfs, NoSwitch::Lfs),
			(&sparse, NoSwitch::Sparse),
			(&merging, NoSwitch::Concluding),
			(&tree, NoSwitch::KeptElsewhere),
		] {
			assert_eq!(sandbox.look_at(folder, Tool::Jj), Err(Failure::NoSwitch(why)), "{folder:?}");
			assert!(!folder.join(".jj").exists(), "{folder:?}");
		}
	}

	#[test]
	fn look_test_files_that_were_left_out_or_hidden_are_never_taken_for_deleted_or_passed_on() {
		let sandbox = Sandbox::new();
		sandbox.named_in_jj();
		let folder = sandbox.committed("project", &[("file", b"1\n"), ("left out", b"1\n")]);
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "file"]);
		fs::write(folder.join("file"), "a password\n").expect("written");
		assert_eq!(sandbox.switch(&folder, Tool::Jj), Ok(vec![Meaning::Hidden(1)]));
		// the same again where jj was before
		sandbox.switch(&folder, Tool::Git).expect("switched");
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/file"]);
		assert_eq!(sandbox.switch(&folder, Tool::Jj), Err(Failure::NoSwitch(NoSwitch::Sparse)));
		assert_eq!(Sandbox::tool_of(&folder), Some(Tool::Git));
		sandbox.git(&folder, &["sparse-checkout", "disable"]);
		sandbox.switch(&folder, Tool::Jj).expect("switched");
		sandbox.jj(&folder, &["sparse", "set", "--clear", "--add", "file"]);
		assert_eq!(sandbox.switch(&folder, Tool::Git), Err(Failure::NoSwitch(NoSwitch::SparseInJj)));
		assert_eq!(Sandbox::tool_of(&folder), Some(Tool::Jj));
	}

	#[test]
	fn look_test_merge_is_said_and_a_conflict_is_refused() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("project");
		for (name, text) in [("one", "1\n"), ("two", "2\n")] {
			sandbox.jj(&folder, &["new", "root()"]);
			fs::write(folder.join(name), text).expect("written");
			sandbox.jj_commit(&folder, name);
		}
		// below the first change of all there is no branch and no commit, also once there are some
		sandbox.jj(&folder, &["new", "root()"]);
		assert!(sandbox.look_at(&folder, Tool::Git).expect("a look").meanings.contains(&Meaning::NoBranch));
		sandbox.jj(&folder, &["new", "subject(one)", "subject(two)"]);
		assert!(sandbox.look_at(&folder, Tool::Git).expect("a look").meanings.contains(&Meaning::Merge));
		sandbox.jj(&folder, &["new", "subject(one)"]);
		fs::write(folder.join("two"), "another\n").expect("written");
		sandbox.jj_commit(&folder, "three");
		sandbox.jj(&folder, &["new", "subject(two)", "subject(three)"]);
		for _ in 0..2 {
			assert_eq!(sandbox.look_at(&folder, Tool::Git), Err(Failure::NoSwitch(NoSwitch::Unresolved)));
			sandbox.jj(&folder, &["new"]);
		}
	}

	#[test]
	fn carry_out_test_what_was_begun_since_the_question_is_refused() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let switch = sandbox.look_at(&folder, Tool::Jj).expect("nothing in the way");
		fs::write(folder.join(".gitattributes"), "*.png filter=lfs\n").expect("written");
		let refused = smol::block_on(switch.carry_out(Arc::clone(sandbox.runner()), &[]));
		assert_eq!(refused, Err(Failure::NoSwitch(NoSwitch::Lfs)));
		assert!(!folder.join(".jj").exists());
	}

	#[test]
	fn carry_out_test_jj_that_fails_halfway_leaves_the_repository_to_git_as_it_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		// a file that can't be read can't be saved
		fs::write(folder.join("closed"), "1\n").expect("written");
		fs::set_permissions(folder.join("closed"), Permissions::from_mode(0o000)).expect("closed");
		let failed = sandbox.switch(&folder, Tool::Jj);
		assert!(matches!(failed, Err(Failure::Refused(_))), "{failed:?}");
		assert!(!folder.join(".jj").exists());
		assert_eq!(Sandbox::tool_of(&folder), Some(Tool::Git));
		assert_eq!(sandbox.text(&folder, &["diff", "--cached", "--name-only"]), "file");
		fs::remove_file(folder.join("closed")).expect("removed");
		sandbox.switch(&folder, Tool::Jj).expect("the next try");
	}

	#[test]
	fn look_test_broken_repository_of_jj_can_be_left_and_loses_nothing_by_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("project");
		sandbox.jj_commit(&folder, "one");
		fs::rename(folder.join(".jj/repo"), folder.join(".jj/gone")).expect("broken");
		let meanings = sandbox.switch(&folder, Tool::Git).expect("switched");
		assert!(meanings.contains(&Meaning::Unreadable), "{meanings:?}");
		assert_eq!(Sandbox::tool_of(&folder), Some(Tool::Git));
		assert!(folder.join(".jj/gone").exists());
	}

	#[test]
	fn leaving_git_test_filters_worktrees_and_a_missing_name_are_said() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[(".gitattributes", b"secret filter=vault\n# a filter=lfs\n")]);
		sandbox.git(&folder, &["worktree", "add", "--quiet", "../tree"]);
		let look = sandbox.look_at(&folder, Tool::Jj).expect("nothing in the way");
		let filters = Meaning::Filters(vec![String::from("vault")]);
		assert_eq!(look.meanings, [filters, Meaning::Worktrees(1), Meaning::Nameless]);
	}

	#[test]
	fn is_worth_asking_test_only_where_somebody_used_jj_and_never_again_after_a_no() {
		let sandbox = Sandbox::new();
		let made = sandbox.jj_repository("made");
		sandbox.jj_commit(&made, "one");
		sandbox.jj(&made, &["bookmark", "create", "main", "--revision=@-"]);
		let asks = |folder: &Path| smol::block_on(Switch::is_worth_asking(&sandbox.open(folder)));
		// it is in use already
		assert!(!asks(&made));
		let clone = sandbox.root().join("clone");
		let cloning = Invocation::git(Effect::Writes, sandbox.root(), &["clone", "--quiet"]);
		let cloning = cloning.operand("made").and_then(|cloning| cloning.operand("clone"));
		assert!(sandbox.run(cloning.expect("names")).succeeded());
		assert!(asks(&clone));
		let plain = sandbox.committed("plain", &[("file", b"1\n")]);
		sandbox.git(&plain, &["commit", "--quiet", "--allow-empty", "--message=one\n\nchange-id of nothing"]);
		assert!(!asks(&plain));
		smol::block_on(Switch::dismiss(&clone)).expect("noted");
		smol::block_on(Switch::dismiss(&clone)).expect("noted twice");
		assert!(!asks(&clone));
		// that was a no to the question, and not to a repository of jj
		sandbox.jj(&clone, &["git", "init", "--colocate"]);
		assert_eq!(Sandbox::tool_of(&clone), Some(Tool::Jj));
	}
}
