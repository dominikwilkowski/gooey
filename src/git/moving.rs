use {
	super::{GitError, Repository, Warnings},
	crate::{
		command::{Effect, Invocation, Runner},
		undo::Journal,
	},
	std::{
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		fs::{self, File},
		io::{self, ErrorKind},
		os::unix::ffi::OsStrExt,
		path::{Component, Path, PathBuf},
	},
};

/// why a working tree has to stay in its folder for now
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stays {
	/// the app is changing something in it, or in another working tree of its repository
	Changing,
	/// git or another program holds its index
	IndexLocked,
	/// a merge, a pick, a revert or a rebase has not ended, or files are in conflict
	Concluding,
	Bisecting,
	/// it is a part of another repository, which names the folder it stands in
	Submodule,
	/// what git keeps for it is not a folder of its own inside it, so that would stay behind or lose its way
	KeptElsewhere,
	/// a setting names the folder of its files by a way that does not lead to them from another place
	NamesItsFolder,
	/// a submodule in it, or a repository of its own that goes along, has linked working trees of its own, which
	/// git would not point at the new place
	SubmoduleWithTrees,
	/// the file holds a path to another folder that leads there only for as long as the repository is where it
	/// is, and git has no command that writes such a path anew
	LosesItsWay(PathBuf),
	/// git or the disk would not say, and a move is not made on a guess
	Unknown(GitError),
}

impl Display for Stays {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Changing => formatter.write_str(
				"Gooey is changing something in this repository. Move it when that's done",
			),
			Self::IndexLocked => formatter.write_str(
				"Git is busy in this repository, or was stopped halfway: there's an index.lock file. Move the repository when Git is done. Gooey never removes that file on its own",
			),
			Self::Concluding => formatter.write_str(
				"A merge, cherry-pick, revert or rebase is in progress, or files are in conflict. Finish or abort it first",
			),
			Self::Bisecting => formatter.write_str(
				"A bisect is in progress. End it first, with git bisect reset",
			),
			Self::Submodule => formatter.write_str(
				"This is a submodule. The repository it belongs to names the folder it's in, so it can't be moved on its own",
			),
			Self::KeptElsewhere => formatter.write_str(
				"Git keeps this folder's history somewhere other than its own .git folder, so Gooey can't move it in one piece",
			),
			Self::NamesItsFolder => formatter.write_str(
				"The core.worktree setting names the folder this repository's files are in, and after a move it would still name the old one. Remove the setting first with git config --unset core.worktree",
			),
			Self::SubmoduleWithTrees => formatter.write_str(
				"A submodule of this repository, or another repository inside it, has its own linked worktrees, and they'd stop working when the repository moves. Remove them first with git worktree remove, in the submodule or the repository inside",
			),
			Self::LosesItsWay(file) => write!(
				formatter,
				"The file \u{201c}{}\u{201d} has a path to another folder in it that would break once the repository is moved, and Git would stop working with what it names. Gooey can't fix such a path, so the repository stays where it is",
				file.display()
			),
			Self::Unknown(error) => write!(
				formatter,
				"Couldn't find out whether this repository can be moved now. {error}"
			),
		}
	}
}

impl std::error::Error for Stays {}

/// the two kinds of working tree that can go to another folder, each in its own way
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkingTree {
	/// the one a repository was made with, which holds everything git keeps in its own `.git` folder
	Main,
	/// one that was added to a repository, which only that repository can take elsewhere
	Linked,
}

/// a working tree that can go to another folder now, and that the app starts no change in for as long as this
/// is held
/// with it go the repositories of their own inside it, and with a repository the working trees that it keeps
/// inside its own git folder, so none starts in those either
#[derive(Debug)]
pub struct Still {
	pub kind: WorkingTree,
	_alone: Vec<File>,
}

impl Repository {
	/// what git writes down while it looks for the commit that broke something
	const BISECT: &'static str = "BISECT_LOG";
	const INDEX_LOCK: &'static str = "index.lock";
	/// what git leaves among the files of a working tree while a merge, a rebase, a pick or a revert waits there
	/// the last one is all there is of a row of picks or reverts between two of them
	pub(super) const UNFINISHED: [&'static str; 6] =
		["MERGE_HEAD", "rebase-merge", "rebase-apply", "CHERRY_PICK_HEAD", "REVERT_HEAD", "sequencer"];
	/// what a file that stands in for a git folder says before the path to that folder
	const KEPT_IN: &'static [u8] = b"gitdir: ";
	/// the folders in which git keeps, inside what it keeps for one working tree, what it keeps for others: the
	/// linked ones and the submodules
	const OF_OTHERS: [&'static str; 2] = ["worktrees", "modules"];

	/// refuses unless the working tree can go to another folder as it is now, with the repositories of their own
	/// that stand in the given folders inside it
	pub async fn stand_still(&self, inside: Vec<PathBuf>) -> Result<Still, Stays> {
		// the lock comes first, so that no change of the app starts between this look and the move
		let shared = self.shared_directory().await.map_err(Stays::Unknown)?;
		let journal = Journal::new(&shared);
		let alone = smol::unblock(move || journal.try_lock()).await;
		let alone = alone.map_err(|error| Stays::Unknown(GitError::from(error)))?.ok_or(Stays::Changing)?;
		let kind = self.kind(&shared).await?;
		Self::is_at_rest(&self.git_directory)?;
		// files in conflict, and a pick that git keeps among its references, leave no mark to look for
		if self.concludes_something().await.map_err(Stays::Unknown)? {
			return Err(Stays::Concluding);
		}
		let git_directory = self.git_directory.clone();
		let others = smol::unblock(move || Self::hold_the_others(&git_directory, &shared, &inside));
		let (whole, others) = others.await?;
		self.keeps_its_lenders(&self.git_directory)?;
		for kept in &whole {
			self.keeps_its_lenders(kept)?;
			self.keeps_its_ways(kept).await?;
		}
		let mut alone = vec![alone];
		alone.extend(others);
		Ok(Still { kind, _alone: alone })
	}

	/// holds still every other working tree whose own state goes along to the new place: the linked ones and
	/// the submodules that git keeps inside the git folder of this one, the repositories of their own inside
	/// it, and the linked ones and the submodules of all of those
	/// the app can have each of them open as a repository of its own, and git can be at work in each
	/// a linked tree of any but the repository itself keeps it where it is, also where only the tree stands inside,
	/// because after a move git is only asked to bring the repository itself and its own linked trees together
	/// again
	/// with the locks comes each git folder that is no linked tree's, and so has settings and objects of its own
	fn hold_the_others(
		git_directory: &Path,
		shared: &Path,
		inside: &[PathBuf],
	) -> Result<(Vec<PathBuf>, Vec<File>), Stays> {
		let unreadable = |error: io::Error| Stays::Unknown(GitError::FileUnreadable(error.kind()));
		let of_others = |kept: &Path| Self::OF_OTHERS.map(|folder| kept.join(folder));
		let mut unsearched = Vec::from(of_others(git_directory));
		let (mut held, mut alone) = (Vec::new(), Vec::new());
		let shared = fs::canonicalize(shared).map_err(unreadable)?;
		let mut tree_of_another = None;
		for folder in inside {
			let dot_git = folder.join(".git");
			if fs::symlink_metadata(&dot_git).is_ok_and(|metadata| metadata.is_dir()) {
				alone.extend(Self::hold_still(&dot_git)?);
				unsearched.extend(of_others(&dot_git));
				held.push(dot_git);
			} else if let Some(named) = Self::named_in(&dot_git)? {
				// one that only names its git folder in a file is a linked tree or a submodule, and those of this
				// repository are found where it keeps them
				let kept = folder.join(named);
				let is_own = fs::canonicalize(&kept).is_ok_and(|real| real.starts_with(&shared));
				if Self::has_mark(&kept, "commondir") && !is_own {
					tree_of_another = Some(kept.join("gitdir"));
				}
			}
		}
		let own_trees = git_directory.join("worktrees");
		let mut submodule_has_trees = false;
		while let Some(folder) = unsearched.pop() {
			let entries = match fs::read_dir(&folder) {
				Ok(entries) => entries,
				// a repository without linked working trees or without submodules has no such folder
				Err(error) if error.kind() == ErrorKind::NotFound => continue,
				Err(error) => return Err(unreadable(error)),
			};
			for entry in entries {
				let entry = entry.map_err(unreadable)?;
				// a link is not followed to wherever it leads
				if !entry.file_type().map_err(unreadable)?.is_dir() {
					continue;
				}
				let kept = entry.path();
				// a submodule with a slash in its name is kept in a folder inside a folder
				if !Self::has_mark(&kept, "HEAD") {
					unsearched.push(kept);
					continue;
				}
				unsearched.extend(of_others(&kept));
				alone.extend(Self::hold_still(&kept)?);
				// a linked tree has a file that names its folder, which a submodule has not
				if Self::has_mark(&kept, "gitdir") {
					submodule_has_trees |= folder != own_trees;
				} else {
					held.push(kept);
				}
			}
		}
		// said last, because everything above is over by itself or with one command
		if submodule_has_trees {
			return Err(Stays::SubmoduleWithTrees);
		}
		if let Some(names_it) = tree_of_another {
			return Err(Stays::LosesItsWay(names_it));
		}
		Ok((held, alone))
	}

	/// refuses where the way to a repository that objects are borrowed from would lead somewhere else once the
	/// folder of this working tree stands elsewhere
	fn keeps_its_lenders(&self, kept: &Path) -> Result<(), Stays> {
		// git reads such a way from the folder of the objects
		let objects = kept.join("objects");
		let borrowed = objects.join("info/alternates");
		let lenders = Self::written_in(&borrowed)?;
		let holds = |lender: &[u8]| {
			let lender = Path::new(OsStr::from_bytes(lender));
			Self::leads_on(lender, &objects, &self.folder)
		};
		let mut lenders = lenders.split(|byte| *byte == b'\n');
		// a way in quotes is spelled in a way of its own, and what can't be read is not taken for a way that holds
		if lenders.any(|lender| lender.starts_with(b"\"") || !holds(lender)) {
			Err(Stays::LosesItsWay(borrowed))
		} else {
			Ok(())
		}
	}

	/// refuses where git would no longer find its way between what it keeps for a repository and the files of that
	/// one, once the folder of this working tree stands elsewhere
	/// git writes such a way anew only between the repository itself and its own linked trees
	async fn keeps_its_ways(&self, kept: &Path) -> Result<(), Stays> {
		let named = Invocation::git(Effect::Reads, kept, &["config", "--get", "core.worktree"]);
		let Some(files) = self.optional(named).await.map_err(Stays::Unknown)? else {
			return Ok(());
		};
		let files = Path::new(OsStr::from_bytes(&files));
		if !Self::leads_on(files, kept, &self.folder) {
			return Err(Stays::LosesItsWay(kept.join("config")));
		}
		// files that are not there have no way back
		let Ok(files) = fs::canonicalize(kept.join(files)) else {
			return Ok(());
		};
		let stand_in = files.join(".git");
		match Self::named_in(&stand_in)? {
			Some(back) if !Self::leads_on(&back, &files, &self.folder) => Err(Stays::LosesItsWay(stand_in)),
			// a folder is what git keeps itself, and what is not there leads nowhere
			_ => Ok(()),
		}
	}

	/// the git folder that a file names which stands in for one, and nothing where there is no such file
	fn named_in(stand_in: &Path) -> Result<Option<PathBuf>, Stays> {
		let written = Self::written_in(stand_in)?;
		let named = written.strip_prefix(Self::KEPT_IN);
		// only the line feed git adds is removed, because a folder name may end in white space
		let named = named.map(|named| named.strip_suffix(b"\n").unwrap_or(named));
		Ok(named.map(|named| PathBuf::from(OsStr::from_bytes(named))))
	}

	/// what one of the small files holds in which git keeps a path, and nothing where there is no such file, also
	/// because a file has the name of the folder that it would be in
	/// only a file is read, as by git itself, because a pipe under its name would be waited on forever
	fn written_in(file: &Path) -> Result<Vec<u8>, Stays> {
		let unreadable = |error: io::Error| Stays::Unknown(GitError::FileUnreadable(error.kind()));
		match fs::metadata(file) {
			Ok(found) if found.is_file() => fs::read(file).map_err(unreadable),
			Ok(_) => Ok(Vec::new()),
			Err(error) => match error.kind() {
				ErrorKind::NotFound | ErrorKind::NotADirectory => Ok(Vec::new()),
				_ => Err(unreadable(error)),
			},
		}
	}

	/// whether a path that is written in one folder still leads to what it leads to now once another folder,
	/// with everything in it, stands elsewhere under whatever name
	fn leads_on(written: &Path, base: &Path, moving: &Path) -> bool {
		let real = (fs::canonicalize(base), fs::canonicalize(base.join(written)));
		// what leads nowhere now has no way to lose
		let (Ok(base), Ok(target)) = real else {
			return true;
		};
		match base.strip_prefix(moving) {
			// a way from inside holds for as long as it never leaves the folder, whose place and name change
			Ok(below) if written.is_relative() => {
				let mut depth = below.components().count();
				written.components().all(|part| match part {
					Component::ParentDir => depth.checked_sub(1).map(|above| depth = above).is_some(),
					Component::Normal(_) => {
						depth += 1;
						true
					}
					_ => true,
				})
			}
			// a way from the top of the disk, or from outside, only holds for what stays where it is
			_ => !target.starts_with(moving),
		}
	}

	/// keeps the app from starting a change in one working tree, by what git keeps for it, and refuses while
	/// the app or git is at work there or something waits there for its end
	/// a linked tree has no lock of its own, it is held with the one of the repository that it was added to
	fn hold_still(kept: &Path) -> Result<Option<File>, Stays> {
		let lock = if Self::has_mark(kept, "commondir") {
			None
		} else {
			let lock = Journal::new(kept).try_lock();
			let lock = lock.map_err(|error| Stays::Unknown(GitError::from(error)))?;
			Some(lock.ok_or(Stays::Changing)?)
		};
		Self::is_at_rest(kept)?;
		Ok(lock)
	}

	/// refuses while git is at work in a working tree or something waits there for its end, as far as the files
	/// say it that git leaves in what it keeps for that tree
	pub(super) fn is_at_rest(kept: &Path) -> Result<(), Stays> {
		let waits = |mark: &&str| Self::has_mark(kept, mark);
		if Self::has_mark(kept, Self::INDEX_LOCK) {
			Err(Stays::IndexLocked)
		} else if Self::UNFINISHED.iter().any(waits) {
			Err(Stays::Concluding)
		} else if Self::has_mark(kept, Self::BISECT) {
			Err(Stays::Bisecting)
		} else {
			Ok(())
		}
	}

	async fn kind(&self, shared: &Path) -> Result<WorkingTree, Stays> {
		let above = ["rev-parse", "--show-superproject-working-tree"];
		let above = Invocation::git(Effect::Reads, &self.folder, &above);
		let above = Self::read(&self.runner, above, Warnings::SpoilTheAnswer).await;
		if !above.map_err(Stays::Unknown)?.is_empty() {
			return Err(Stays::Submodule);
		}
		// git names the folder itself, also where a link stands in its place, which would go along as a link and
		// leave behind what it leads to
		if self.git_directory == self.folder.join(".git") {
			// asked of git, which reads the setting from every file that can hold it
			let named = ["config", "--get", "core.worktree"];
			let named = Invocation::git(Effect::Reads, &self.folder, &named);
			// only the way from the git folder to the folder it stands in leads to the files from any place
			return match self.optional(named).await.map_err(Stays::Unknown)?.as_deref() {
				None | Some(b"..") => Ok(WorkingTree::Main),
				Some(_) => Err(Stays::NamesItsFolder),
			};
		}
		if shared == self.git_directory { Err(Stays::KeptElsewhere) } else { Ok(WorkingTree::Linked) }
	}

	/// whether git has something of this name among what it keeps for a working tree
	fn has_mark(kept: &Path, name: &str) -> bool {
		fs::symlink_metadata(kept.join(name)).is_ok()
	}

	/// has git take a linked working tree to another folder, which also tells the repository where it is now
	/// git refuses for one that is locked and for one that holds submodules, and never with force
	pub async fn move_worktree(runner: &Runner, from: &Path, to: &Path) -> Result<(), GitError> {
		let moving = Invocation::git(Effect::Writes, from, &["worktree", "move"]);
		let moving = moving.operand(from)?.operand(to)?;
		Self::write(runner, moving).await
	}

	/// has git bring a repository and its linked working trees together again, after the repository or one of
	/// its working trees went to another folder
	/// git is told where each linked tree is now, because it finds none by itself that went along, and none
	/// that the repository names by the way that led there from its old place
	pub async fn repair_worktrees(runner: &Runner, to: &Path, trees: &[PathBuf]) -> Result<(), GitError> {
		let mut repair = Invocation::git(Effect::Writes, to, &["worktree", "repair"]);
		// one whose folder was gone before is still gone, and git would call that a failure
		let there = trees.iter().filter(|tree| fs::symlink_metadata(tree).is_ok());
		for tree in there {
			repair = repair.operand(tree)?;
		}
		Self::write(runner, repair).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Stays, WorkingTree},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, GitError, Repository},
			sandbox::Sandbox,
			undo::Journal,
		},
		std::{
			fs,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::Duration,
		},
	};

	impl Sandbox {
		/// whether a folder could go elsewhere now, asked of the repository as the app opens it
		fn standing(&self, folder: &Path) -> Result<WorkingTree, Stays> {
			self.standing_with(folder, &[])
		}

		/// the same for a folder that takes along the folders that are listed inside it
		fn standing_with(&self, folder: &Path, inside: &[&Path]) -> Result<WorkingTree, Stays> {
			let opened = Repository::open(folder, Arc::clone(self.runner()), &[]);
			let repository = smol::block_on(opened).expect("a repository that opens");
			let inside = inside.iter().map(|folder| folder.to_path_buf()).collect();
			smol::block_on(repository.stand_still(inside)).map(|still| still.kind)
		}

		/// a repository whose two branches both changed the one file, so that bringing them together stops
		fn about_to_conflict(&self, name: &str) -> PathBuf {
			let folder = self.with_other_branch(name);
			self.commit(&folder, "file", "3\n");
			folder
		}
	}

	#[test]
	fn stand_still_test_every_kind_of_working_tree_is_told_from_the_others() {
		let sandbox = Sandbox::new();
		let outer = sandbox.holding_a_submodule("outer");
		let main = sandbox.with_other_branch("main\nwith a line feed ");
		let linked = sandbox.linked_tree(&main, "-linked", "other");
		assert_eq!(sandbox.standing(&main), Ok(WorkingTree::Main));
		assert_eq!(sandbox.standing(&linked), Ok(WorkingTree::Linked));
		// asked from a folder inside, the answer is about the whole working tree
		fs::create_dir(linked.join("inside")).expect("a new folder");
		assert_eq!(sandbox.standing(&linked.join("inside")), Ok(WorkingTree::Linked));
		// a repository that holds submodules is whole in its folder, a submodule is not
		assert_eq!(sandbox.standing(&outer), Ok(WorkingTree::Main));
		assert_eq!(sandbox.standing(&outer.join("inner")), Err(Stays::Submodule));
		// before the first commit, without a branch, and with long hashes
		let unborn = sandbox.repository("unborn");
		assert_eq!(sandbox.standing(&unborn), Ok(WorkingTree::Main));
		sandbox.git(&main, &["checkout", "--quiet", "--detach"]);
		assert_eq!(sandbox.standing(&main), Ok(WorkingTree::Main));
		let long = sandbox.root().join("long hashes");
		fs::create_dir(&long).expect("a new folder");
		sandbox.git(&long, &["init", "--quiet", "--object-format=sha256"]);
		assert_eq!(sandbox.standing(&long), Ok(WorkingTree::Main));
		// what git keeps is somewhere else: behind a link, or in a folder that the repository was made with
		let behind_a_link = sandbox.committed("behind a link", &[("file", b"1\n")]);
		let kept = sandbox.root().join("kept");
		fs::rename(behind_a_link.join(".git"), &kept).expect("renamed");
		symlink(&kept, behind_a_link.join(".git")).expect("linked");
		assert_eq!(sandbox.standing(&behind_a_link), Err(Stays::KeptElsewhere));
		let apart = sandbox.root().join("apart");
		fs::create_dir(&apart).expect("a new folder");
		let init = Invocation::git(Effect::Writes, &apart, &["init", "--quiet"]);
		let init = init.option("--separate-git-dir", sandbox.root().join("kept apart"));
		assert!(sandbox.run(init).succeeded());
		assert_eq!(sandbox.standing(&apart), Err(Stays::KeptElsewhere));
	}

	#[test]
	fn stand_still_test_work_that_has_not_ended_keeps_the_working_tree_where_it_is() {
		let sandbox = Sandbox::new();
		for (name, command, stays) in [
			("merge", &["merge", "other"][..], Stays::Concluding),
			("rebase", &["rebase", "other"], Stays::Concluding),
			("pick", &["cherry-pick", "other"], Stays::Concluding),
			// one that stopped in no conflict and only waits for its commit
			("revert", &["revert", "--no-commit", "HEAD"], Stays::Concluding),
			("bisect", &["bisect", "start"], Stays::Bisecting),
		] {
			let folder = sandbox.about_to_conflict(name);
			assert_eq!(sandbox.standing(&folder), Ok(WorkingTree::Main), "{name}");
			sandbox.run(Invocation::git(Effect::Writes, &folder, command));
			assert_eq!(sandbox.standing(&folder), Err(stays), "{name}");
		}
		// each working tree has its own, so what waits in the one a repository was made with does not hold a
		// linked one, which goes elsewhere alone
		let main = sandbox.about_to_conflict("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		sandbox.run(Invocation::git(Effect::Writes, &main, &["merge", "other"]));
		assert_eq!(sandbox.standing(&main), Err(Stays::Concluding));
		assert_eq!(sandbox.standing(&linked), Ok(WorkingTree::Linked));
		sandbox.git(&main, &["merge", "--abort"]);
		sandbox.git(&main, &["bisect", "start"]);
		assert_eq!(sandbox.standing(&main), Err(Stays::Bisecting));
		assert_eq!(sandbox.standing(&linked), Ok(WorkingTree::Linked));
	}

	#[test]
	fn stand_still_test_work_that_has_not_ended_in_a_linked_tree_keeps_its_repository_where_it_is() {
		let sandbox = Sandbox::new();
		// what git keeps for a linked tree stands inside the repository and would go along in the middle of it
		for (name, command, stays) in [
			("merge", &["merge", "main"][..], Stays::Concluding),
			("rebase", &["rebase", "main"], Stays::Concluding),
			("pick", &["cherry-pick", "main"], Stays::Concluding),
			("revert", &["revert", "--no-commit", "HEAD"], Stays::Concluding),
			("bisect", &["bisect", "start"], Stays::Bisecting),
		] {
			let main = sandbox.about_to_conflict(name);
			let linked = sandbox.linked_tree(&main, &format!("{name} linked"), "other");
			assert_eq!(sandbox.standing(&main), Ok(WorkingTree::Main), "{name}");
			sandbox.run(Invocation::git(Effect::Writes, &linked, command));
			assert_eq!(sandbox.standing(&linked), Err(stays.clone()), "{name}");
			assert_eq!(sandbox.standing(&main), Err(stays), "{name}");
		}
	}

	#[test]
	fn stand_still_test_lock_in_a_linked_tree_or_a_submodule_keeps_its_repository_where_it_is() {
		let sandbox = Sandbox::new();
		let outer = sandbox.holding_a_submodule("outer");
		// a submodule with a slash in its name, which git keeps in a folder inside a folder
		let add = ["submodule", "--quiet", "add", "../submodule source", "deep/inner"];
		sandbox.git(&outer, &add);
		sandbox.git(&outer, &["commit", "--quiet", "--message=a second submodule"]);
		sandbox.linked_tree(&outer, "linked", "main~0");
		sandbox.linked_tree(&outer.join("inner"), "sublinked", "main~0");
		// what git keeps for each, and where the app takes the lock for a change there: a linked tree shares the
		// one of its repository
		let kept = [
			("worktrees/linked", ""),
			("modules/inner", "modules/inner"),
			("modules/deep/inner", "modules/deep/inner"),
			("modules/inner/worktrees/sublinked", "modules/inner"),
		]
		.map(|(kept, locked)| (outer.join(".git").join(kept), outer.join(".git").join(locked)));
		for (kept, locked) in &kept {
			assert!(kept.join("HEAD").is_file(), "git keeps nothing in {kept:?}");
			// a change of the app that is running there
			let changing = Journal::new(locked).lock().expect("locked");
			assert_eq!(sandbox.standing(&outer), Err(Stays::Changing), "{kept:?}");
			drop(changing);
			// a lock of git, which is nobody's to take away
			let lock = kept.join("index.lock");
			fs::write(&lock, "of a git that was killed").expect("written");
			assert_eq!(sandbox.standing(&outer), Err(Stays::IndexLocked), "{kept:?}");
			assert_eq!(fs::read(&lock).expect("the lock is still there"), b"of a git that was killed");
			fs::remove_file(&lock).expect("the lock of the test itself");
		}
		// what waits in a submodule is kept inside the repository as well
		sandbox.git(&outer.join("inner"), &["bisect", "start"]);
		assert_eq!(sandbox.standing(&outer), Err(Stays::Bisecting));
		sandbox.git(&outer.join("inner"), &["bisect", "reset"]);
		sandbox.git(&outer.join("deep/inner"), &["revert", "--no-commit", "HEAD"]);
		assert_eq!(sandbox.standing(&outer), Err(Stays::Concluding));
		sandbox.git(&outer.join("deep/inner"), &["revert", "--abort"]);
		// with all of it over, what still keeps the repository is the linked tree of its submodule, which a
		// move would part from the submodule, and nothing stays held for a move that is not made
		assert_eq!(sandbox.standing(&outer), Err(Stays::SubmoduleWithTrees));
		for (kept, locked) in &kept {
			assert!(matches!(Journal::new(locked).try_lock(), Ok(Some(_))), "{kept:?}");
		}
		sandbox.git(&outer.join("inner"), &["worktree", "remove", "../../sublinked"]);
		let kept = &kept[..3];
		// now the repository can go, and while it is held no change starts in any of the others
		let opened = Repository::open(&outer, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("a repository that opens");
		let still = smol::block_on(repository.stand_still(Vec::new())).expect("nothing is going on");
		assert_eq!(still.kind, WorkingTree::Main);
		for (kept, locked) in kept {
			assert!(matches!(Journal::new(locked).try_lock(), Ok(None)), "{kept:?}");
		}
		drop(still);
		for (kept, locked) in kept {
			assert!(matches!(Journal::new(locked).try_lock(), Ok(Some(_))), "{kept:?}");
			// a lock that no change of the app would ever ask for is not made either
			assert_eq!(kept.join("gooey/lock").exists(), kept == locked, "{kept:?}");
		}
	}

	#[test]
	fn stand_still_test_repository_of_its_own_inside_is_held_still_with_what_it_stands_in() {
		let sandbox = Sandbox::new();
		let outer = sandbox.committed("outer", &[("file", b"1\n")]);
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		// a folder that is listed and no repository of its own is in nobody's way
		fs::create_dir(outer.join("plain")).expect("a new folder");
		assert_eq!(sandbox.standing_with(&outer, &[&outer.join("plain"), &outer.join("gone")]), Ok(WorkingTree::Main));
		assert_eq!(fs::read_dir(outer.join("plain")).expect("readable").count(), 0);
		assert!(outer.join("gone").symlink_metadata().is_err());
		// one stands in a repository and one in a linked tree, which git takes elsewhere with all that is in it
		for (around, name, kind) in
			[(&outer, "outer/inner", WorkingTree::Main), (&linked, "linked/inner", WorkingTree::Linked)]
		{
			let inner = sandbox.about_to_conflict(name);
			let kept = inner.join(".git");
			let standing = || sandbox.standing_with(around, &[&inner]);
			assert_eq!(standing(), Ok(kind), "{name}");
			// a change of the app that is running there
			let changing = Journal::new(&kept).lock().expect("locked");
			assert_eq!(standing(), Err(Stays::Changing), "{name}");
			drop(changing);
			// a lock of git, which is nobody's to take away
			let lock = kept.join("index.lock");
			fs::write(&lock, "of a git that was killed").expect("written");
			assert_eq!(standing(), Err(Stays::IndexLocked), "{name}");
			assert_eq!(fs::read(&lock).expect("the lock is still there"), b"of a git that was killed");
			fs::remove_file(&lock).expect("the lock of the test itself");
			sandbox.run(Invocation::git(Effect::Writes, &inner, &["merge", "other"]));
			assert_eq!(standing(), Err(Stays::Concluding), "{name}");
			sandbox.git(&inner, &["merge", "--abort"]);
			sandbox.git(&inner, &["bisect", "start"]);
			assert_eq!(standing(), Err(Stays::Bisecting), "{name}");
			sandbox.git(&inner, &["bisect", "reset"]);
			// a linked tree of its own, wherever that stands, would lose it, and is kept inside it with work
			// that may wait there
			let tree = sandbox.linked_tree(&inner, &format!("{name}-tree"), "other");
			assert_eq!(standing(), Err(Stays::SubmoduleWithTrees), "{name}");
			let lock = kept.join("worktrees/inner-tree/index.lock");
			fs::write(&lock, "of a git that was killed").expect("written");
			assert_eq!(standing(), Err(Stays::IndexLocked), "{name}");
			fs::remove_file(&lock).expect("the lock of the test itself");
			let remove = Invocation::git(Effect::Writes, &inner, &["worktree", "remove"]);
			assert!(sandbox.run(remove.operand(&tree).expect("a name")).succeeded());
			// while what is around it is held, no change of the app starts in it
			let opened = Repository::open(around, Arc::clone(sandbox.runner()), &[]);
			let repository = smol::block_on(opened).expect("a repository that opens");
			let still = smol::block_on(repository.stand_still(vec![inner.clone()]));
			let still = still.expect("nothing is going on");
			assert!(matches!(Journal::new(&kept).try_lock(), Ok(None)), "{name}");
			drop(still);
			assert!(matches!(Journal::new(&kept).try_lock(), Ok(Some(_))), "{name}");
		}
	}

	#[test]
	fn stand_still_test_lock_of_git_is_a_reason_to_stay_and_is_never_taken_away() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		for (folder, lock) in
			[(&main, main.join(".git/index.lock")), (&linked, main.join(".git/worktrees/linked/index.lock"))]
		{
			fs::write(&lock, "of a git that was killed").expect("written");
			assert_eq!(sandbox.standing(folder), Err(Stays::IndexLocked));
			assert_eq!(fs::read(&lock).expect("the lock is still there"), b"of a git that was killed");
			// a lock that points nowhere is a lock all the same
			fs::remove_file(&lock).expect("the lock of the test itself");
			symlink("nowhere", &lock).expect("linked");
			assert_eq!(sandbox.standing(folder), Err(Stays::IndexLocked));
			fs::remove_file(&lock).expect("the lock of the test itself");
		}
		assert_eq!(sandbox.standing(&main), Ok(WorkingTree::Main));
		assert_eq!(sandbox.standing(&linked), Ok(WorkingTree::Linked));
	}

	#[test]
	fn stand_still_test_change_of_the_app_is_neither_joined_nor_let_in() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		// the working trees of a repository share one lock, so a change in either holds both
		let journal = Journal::new(&main.join(".git"));
		for (folder, kind) in [(&main, WorkingTree::Main), (&linked, WorkingTree::Linked)] {
			let changing = journal.lock().expect("locked");
			assert_eq!(sandbox.standing(folder), Err(Stays::Changing));
			drop(changing);
			let opened = Repository::open(folder, Arc::clone(sandbox.runner()), &[]);
			let repository = smol::block_on(opened).expect("a repository that opens");
			let still = smol::block_on(repository.stand_still(Vec::new())).expect("nothing is going on");
			assert_eq!(still.kind, kind);
			// for as long as it is held, no change of the app starts there, and a second move neither
			assert!(matches!(journal.try_lock(), Ok(None)));
			assert_eq!(smol::block_on(repository.stand_still(Vec::new())).map(|still| still.kind), Err(Stays::Changing));
			drop(still);
			assert!(matches!(journal.try_lock(), Ok(Some(_))));
		}
	}

	#[test]
	fn stand_still_test_action_in_any_working_tree_waits_until_the_one_that_is_held_is_let_go() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		let open = |folder: &Path| {
			let opened = Repository::open(folder, Arc::clone(sandbox.runner()), &[]);
			smol::block_on(opened).expect("a repository that opens")
		};
		for held in [&main, &linked] {
			for changed in [&main, &linked] {
				let name = format!("from {} with {} held", changed.display(), held.display());
				let new = PathBuf::from(if held == &main { "one" } else { "two" });
				fs::write(changed.join(&new), "new\n").expect("written");
				let repository = open(held);
				let still = smol::block_on(repository.stand_still(Vec::new()));
				assert!(still.is_ok(), "{name}: {still:?}");
				let other = open(changed);
				let staging = thread::spawn(move || smol::block_on(other.apply(Action::Stage(vec![new]))));
				thread::sleep(Duration::from_millis(300));
				assert!(!staging.is_finished(), "{name}");
				drop(still);
				let staged = staging.join().expect("no panic");
				assert_eq!(staged, Ok(Done::Quietly), "{name}");
			}
		}
	}

	#[test]
	fn stand_still_test_git_that_fails_is_no_reason_to_move() {
		let sandbox = Sandbox::with_program("echo 'fatal: no' >&2; exit 128");
		fs::create_dir(sandbox.root().join(".git")).expect("a new folder");
		let repository = sandbox.open(sandbox.root());
		let standing = smol::block_on(repository.stand_still(Vec::new())).map(|still| still.kind);
		let Err(Stays::Unknown(GitError::Refused(outcome))) = standing else { panic!("{standing:?}") };
		assert_eq!(outcome.errors, b"fatal: no\n");
	}

	#[test]
	fn move_worktree_test_git_takes_a_linked_tree_to_a_folder_of_any_name_and_knows_where_it_is() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		fs::write(linked.join("not committed"), "work\n").expect("written");
		let mut at = linked;
		for name in ["-rf", "--force", " with space\nand line feed ", "caf\u{e9}"] {
			let before = sandbox.snapshot(&at);
			let to = sandbox.root().join(name);
			let moved = Repository::move_worktree(sandbox.runner(), &at, &to);
			assert_eq!(smol::block_on(moved), Ok(()), "{name:?}");
			assert!(at.symlink_metadata().is_err(), "{name:?} left the old folder");
			assert_eq!(sandbox.snapshot(&to), before, "{name:?}");
			let listed = smol::block_on(sandbox.open(&main).worktrees()).expect("a list");
			let paths = listed.iter().map(|worktree| worktree.path.as_path());
			assert_eq!(paths.collect::<Vec<_>>(), [main.as_path(), to.as_path()]);
			at = to;
		}
		let logged = sandbox.entries();
		let moves = logged.iter().filter(|entry| entry.command.starts_with("git worktree move"));
		assert_eq!(moves.count(), 4);
	}

	#[test]
	fn move_worktree_test_git_refuses_what_it_would_have_to_force_and_nothing_moves() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		sandbox.git(&main, &["worktree", "lock", "../linked"]);
		let to = sandbox.root().join("elsewhere");
		for (folder, words) in [(&linked, "cannot move a locked working tree"), (&main, "is a main working tree")] {
			let moved = Repository::move_worktree(sandbox.runner(), folder, &to);
			let Err(GitError::Refused(outcome)) = smol::block_on(moved) else { panic!("git moved {folder:?}") };
			let said = String::from_utf8_lossy(&outcome.errors);
			assert!(said.contains(words), "{said}");
			assert!(folder.join("file").exists() && to.symlink_metadata().is_err());
		}
	}

	#[test]
	fn repair_worktrees_test_linked_trees_find_a_repository_that_went_elsewhere() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		// one whose folder is gone must not keep the others from being found
		let gone = sandbox.linked_tree(&main, "gone", "main~0");
		fs::remove_dir_all(&gone).expect("removed");
		// one inside the repository goes wherever the repository goes, and so loses it in both directions
		sandbox.linked_tree(&main, "main/trees/-inside\n", "main~0");
		// and one of those is gone as well
		let gone_inside = sandbox.linked_tree(&main, "main/trees/gone", "main~0");
		fs::remove_dir_all(&gone_inside).expect("removed");
		let status = |folder: &Path| {
			let asked = Invocation::git(Effect::Reads, folder, &["status", "--porcelain"]);
			sandbox.run(asked).exit
		};
		let elsewhere = sandbox.root().join("elsewhere");
		fs::rename(&main, &elsewhere).expect("renamed");
		let inside = elsewhere.join("trees/-inside\n");
		assert_eq!(status(&linked), Some(128), "the test moved nothing");
		assert_eq!(status(&inside), Some(128), "the test moved nothing");
		// every tree where it is now, the ones that are gone among them
		let trees = [linked.clone(), gone.clone(), inside.clone(), elsewhere.join("trees/gone")];
		let repaired = Repository::repair_worktrees(sandbox.runner(), &elsewhere, &trees);
		assert_eq!(smol::block_on(repaired), Ok(()));
		assert_eq!(status(&linked), Some(0));
		assert_eq!(status(&inside), Some(0));
		assert_eq!(sandbox.trees_of(&elsewhere), [elsewhere.as_path(), &inside, &gone, &linked, &gone_inside]);
		// asked a second time, there is nothing left to put right, and nothing goes wrong
		let repaired = Repository::repair_worktrees(sandbox.runner(), &elsewhere, &trees);
		assert_eq!(smol::block_on(repaired), Ok(()));
		assert_eq!(status(&inside), Some(0));
		// a commit made in the linked tree lands in the repository where it is now
		sandbox.commit(&linked, "file", "from the linked tree\n");
		assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "other"]), sandbox.text(&linked, &["rev-parse", "HEAD"]));
		let logged = sandbox.entries();
		let repair =
			logged.iter().find(|entry| entry.command.starts_with("git worktree repair")).expect("the command is in the log");
		assert_eq!(Path::new(&repair.folder), elsewhere);
		assert_eq!(repair.effect, Effect::Writes);
		// a folder that is no repository is git's to refuse
		let plain = sandbox.root().join("plain");
		fs::create_dir(&plain).expect("a new folder");
		let repaired = Repository::repair_worktrees(sandbox.runner(), &plain, &[]);
		let repaired = smol::block_on(repaired);
		assert!(matches!(repaired, Err(GitError::Refused(_))), "{repaired:?}");
	}

	#[test]
	fn stand_still_test_row_of_picks_or_reverts_that_waits_between_two_of_them_has_not_ended() {
		let sandbox = Sandbox::new();
		for (name, command, said) in
			[("picks", ["cherry-pick", "main..other"], "Cherry-pick"), ("reverts", ["revert", "HEAD~3..HEAD~1"], "Revert")]
		{
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			for content in ["2\n", "3\n", "4\n"] {
				sandbox.commit(&folder, "file", content);
			}
			if name == "picks" {
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			}
			sandbox.commit(&folder, "file", "in the way\n");
			let started = sandbox.run(Invocation::git(Effect::Writes, &folder, &command));
			assert!(!started.succeeded(), "{name}: stops at the first one");
			assert_eq!(sandbox.standing(&folder), Err(Stays::Concluding), "{name}");
			// i solve the first one and commit it, and the others still wait for git to go on
			sandbox.commit(&folder, "file", "solved\n");
			let status = sandbox.text(&folder, &["status"]);
			assert!(status.contains(&format!("{said} currently in progress")), "{name}: {status}");
			assert_eq!(sandbox.standing(&folder), Err(Stays::Concluding), "{name}");
		}
	}

	#[test]
	fn leads_on_test_way_holds_only_where_neither_end_of_it_is_left_behind_or_named_by_what_changes() {
		let sandbox = Sandbox::new();
		let name = "-moving\n \u{fc}n\u{ef}";
		let (moving, outside) = (sandbox.root().join(name), sandbox.root().join("outside"));
		for folder in [&moving.join("inside/deep"), &outside.join("lender")] {
			fs::create_dir_all(folder).expect("new folders");
		}
		let (inside, link) = (moving.join("inside"), sandbox.root().join("link"));
		symlink(&inside, &link).expect("linked");
		for (written, base, holds) in [
			// from inside to inside, for as long as the way never leaves the folder
			(PathBuf::from("deep"), &inside, true),
			(PathBuf::new(), &inside, true),
			(PathBuf::from("./deep/../../inside/deep"), &inside, true),
			(Path::new("../..").join(name).join("inside/deep"), &inside, false),
			(inside.join("deep"), &inside, false),
			// from inside to what stays behind
			(PathBuf::from("../../outside/lender"), &inside, false),
			(outside.join("lender"), &inside, true),
			// from what stays behind
			(PathBuf::from("lender"), &outside, true),
			(Path::new("..").join(name).join("inside"), &outside, false),
			(moving.clone(), &outside, false),
			(outside.join("lender"), &outside, true),
			// what leads nowhere, or starts nowhere, has no way to lose
			(PathBuf::from("gone"), &inside, true),
			(PathBuf::from("../../gone"), &inside, true),
			(sandbox.root().join("gone"), &inside, true),
			(PathBuf::from("deep"), &moving.join("gone"), true),
			// a folder that is reached through a link is where it really is
			(PathBuf::from("deep"), &link, true),
			(PathBuf::from("../../outside"), &link, false),
		] {
			assert_eq!(Repository::leads_on(&written, base, &moving), holds, "{written:?} from {base:?}");
		}
	}

	#[test]
	fn stand_still_test_submodule_whose_way_only_holds_where_the_repository_is_keeps_it_there() {
		let sandbox = Sandbox::new();
		// what a repository keeps for a submodule goes along, with the ways that are written there
		let outer = sandbox.holding_a_submodule("outer");
		let (inner, kept) = (outer.join("inner"), outer.join(".git/modules/inner"));
		assert_eq!(sandbox.standing(&outer), Ok(WorkingTree::Main));
		// the way from there to the files of the submodule, and the way back
		let name = |way: &Path| {
			let set = Invocation::git(Effect::Writes, &inner, &["config"]);
			assert!(sandbox.run(set.option("core.worktree", way)).succeeded());
			// git finds the files by this way for as long as the repository is where it is
			let top = sandbox.text(&inner, &["rev-parse", "--show-toplevel"]);
			assert_eq!(Path::new(&top), inner, "{way:?}");
		};
		name(&inner);
		assert_eq!(sandbox.standing(&outer), Err(Stays::LosesItsWay(kept.join("config"))));
		name(Path::new("../../../inner"));
		assert_eq!(sandbox.standing(&outer), Ok(WorkingTree::Main));
		let stand_in = inner.join(".git");
		fs::write(&stand_in, format!("gitdir: {}\n", kept.display())).expect("written");
		let top = sandbox.text(&inner, &["rev-parse", "--show-toplevel"]);
		assert_eq!(Path::new(&top), inner);
		assert_eq!(sandbox.standing(&outer), Err(Stays::LosesItsWay(stand_in.clone())));
		// a pipe under that name is nothing that git reads, and nothing that the app waits on
		fs::remove_file(&stand_in).expect("removed");
		let made = std::process::Command::new("mkfifo").arg(&stand_in).status();
		assert!(made.expect("mkfifo runs").success());
		assert_eq!(sandbox.standing(&outer), Ok(WorkingTree::Main));
	}

	#[test]
	fn stand_still_test_folder_that_the_repository_names_for_itself_is_no_way_of_its_linked_trees() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		let set = Invocation::git(Effect::Writes, &main, &["config"]);
		assert!(sandbox.run(set.option("core.worktree", &main)).succeeded());
		// git leaves that setting alone in a linked tree, although it finds it from what it keeps for one
		let top = sandbox.text(&linked, &["rev-parse", "--show-toplevel"]);
		assert_eq!(Path::new(&top), linked);
		assert_eq!(sandbox.standing(&main), Err(Stays::NamesItsFolder));
		assert_eq!(sandbox.standing(&linked), Ok(WorkingTree::Linked));
	}

	#[test]
	fn stand_still_test_setting_that_names_the_folder_of_the_files_keeps_them_where_they_are() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let name = |way: &Path| {
			let set = Invocation::git(Effect::Writes, &folder, &["config"]);
			assert!(sandbox.run(set.option("core.worktree", way)).succeeded());
			// git finds the files by this way for as long as the repository is where it is
			let top = sandbox.text(&folder, &["rev-parse", "--show-toplevel"]);
			assert_eq!(Path::new(&top), folder, "{way:?}");
		};
		// from the top of the disk, and from the git folder by the name that the folder has now
		for way in [folder.as_path(), Path::new("../../project")] {
			name(way);
			assert_eq!(sandbox.standing(&folder), Err(Stays::NamesItsFolder), "{way:?}");
		}
		// the way from the git folder to the folder it stands in is the same at every place
		name(Path::new(".."));
		assert_eq!(sandbox.standing(&folder), Ok(WorkingTree::Main));
		sandbox.git(&folder, &["config", "--unset", "core.worktree"]);
		assert_eq!(sandbox.standing(&folder), Ok(WorkingTree::Main));
	}

	#[test]
	fn stand_still_test_way_to_a_lender_that_only_holds_where_the_repository_is_keeps_it_there() {
		let sandbox = Sandbox::new();
		let lender = sandbox.committed("lender", &[("file", b"1\n")]);
		let borrower = sandbox.root().join("borrower");
		let clone = ["clone", "--quiet", "--shared"];
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &clone).operand(&lender);
		let clone = clone.and_then(|clone| clone.operand(&borrower));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		let borrowed = borrower.join(".git/objects/info/alternates");
		// git wrote the way from the top of the disk, which leads to the lender from every place
		let written = fs::read_to_string(&borrowed).expect("readable");
		assert_eq!(Path::new(written.trim_end()), lender.join(".git/objects"));
		assert_eq!(sandbox.standing(&borrower), Ok(WorkingTree::Main));
		let lost = Err(Stays::LosesItsWay(borrowed.clone()));
		for (ways, standing) in [
			(String::from("../../../lender/.git/objects\n"), &lost),
			// one way that holds does not make up for one that does not
			(format!("{written}../../../lender/.git/objects\n"), &lost),
			// a way in quotes is spelled in a way of its own, which is not guessed at
			(String::from("\"../../../lender/.git/objects\"\n"), &lost),
			// a line that git does not read is no way
			(format!("# ../../../lender/.git/objects\n\n{written}"), &Ok(WorkingTree::Main)),
		] {
			fs::write(&borrowed, &ways).expect("written");
			assert_eq!(&sandbox.standing(&borrower), standing, "{ways:?}");
		}
		// what a repository keeps for a submodule goes along, and so does a repository of its own inside it
		let outer = sandbox.holding_a_submodule("outer");
		let kept = outer.join(".git/modules/inner");
		let borrowed = kept.join("objects/info/alternates");
		fs::write(&borrowed, "../../../../../lender/.git/objects\n").expect("written");
		assert_eq!(sandbox.standing(&outer), Err(Stays::LosesItsWay(borrowed.clone())));
		fs::remove_file(&borrowed).expect("removed");
		let inside = sandbox.committed("outer/own", &[("file", b"1\n")]);
		assert_eq!(sandbox.standing_with(&outer, &[&inside]), Ok(WorkingTree::Main));
		let borrowed = inside.join(".git/objects/info/alternates");
		fs::write(&borrowed, "../../../../lender/.git/objects\n").expect("written");
		assert_eq!(sandbox.standing_with(&outer, &[&inside]), Err(Stays::LosesItsWay(borrowed)));
	}

	#[test]
	fn stand_still_test_linked_tree_of_another_repository_inside_keeps_its_folder_where_it_is() {
		let sandbox = Sandbox::new();
		let moving = sandbox.with_other_branch("moving");
		let other = sandbox.with_other_branch("other repository");
		// its own linked trees go along, inside the repository and inside another tree of it
		let own = sandbox.linked_tree(&moving, "moving/own", "other");
		let inner = sandbox.linked_tree(&moving, "moving/own/inner", "main~0");
		assert_eq!(sandbox.standing_with(&moving, &[&own, &inner]), Ok(WorkingTree::Main));
		assert_eq!(sandbox.standing_with(&own, &[&inner]), Ok(WorkingTree::Linked));
		let tree = sandbox.linked_tree(&other, "moving/tree", "other");
		let names_it = other.join(".git/worktrees/tree/gitdir");
		assert_eq!(sandbox.standing_with(&moving, &[&own, &tree]), Err(Stays::LosesItsWay(names_it)));
	}

	#[test]
	fn stand_still_test_listed_folder_that_is_a_file_by_now_is_in_nobodys_way() {
		let sandbox = Sandbox::new();
		let outer = sandbox.committed("outer", &[("file", b"1\n")]);
		// it was a repository of its own when it was listed
		assert_eq!(sandbox.standing_with(&outer, &[&outer.join("file")]), Ok(WorkingTree::Main));
	}
}
