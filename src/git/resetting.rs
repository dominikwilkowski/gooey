use {
	super::{Commit, Done, GitError, Repository, Risk},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, JournalError, Kind, State},
	},
	std::{collections::BTreeSet, ffi::OsStr, path::PathBuf, pin::Pin},
};

impl Repository {
	/// sets the branch that is checked out, or a checkout without a branch, to a commit
	/// with my changes kept nothing else moves, so that everything between the two commits shows as staged
	/// otherwise the files go along, and git refuses where that would overwrite a change of mine
	pub(super) async fn reset(&self, to: &OsStr, keeps_changes: bool, asked: Risk) -> Result<Done, GitError> {
		// git ends a pick or a revert that waits without a word, and no undo could have it wait again
		if self.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		let hash = self.resolved(to).await?;
		// a reset waits for its turn, so by now it can reach what others have, where it did not when i was asked
		if self.reset_risk(OsStr::new(&hash)).await? > asked {
			return Err(GitError::ResetsAnother);
		}
		let (way, before) = match keeps_changes {
			true => ("--soft", self.head().await?),
			false => {
				// git goes by the times of the files here, and takes one that was only written anew for a changed one
				self.refresh_index().await?;
				// this way everything that is staged is staged no more, so the entry says what it was
				("--keep", self.leaving(Some(&hash)).await?)
			}
		};
		let reset = Invocation::git(Effect::Writes, &self.folder, &["reset", "--quiet", way]);
		// without the word that ends the revisions, git stops where a file has the name of the commit
		let reset = reset.operand(&hash)?.value("--");
		let title = format!("Reset to {}", Commit::short(&hash));
		let entry = self.change(Kind::Reset, title, before, self.succeed(reset)).await?;
		Ok(entry.map_or(Done::Quietly, Done::Reset))
	}

	/// takes a reset back: the branch goes to the commit it left, and what was staged is staged again
	pub(super) async fn put_reset_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let State::Head { commit, index, .. } = &entry.before else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// moving the branch in the middle of a merge or a rebase would pull the ground from under it
		if self.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		// what git has cleaned away since can never come back
		if !self.holds(commit.iter().chain(index)).await? {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let (Some(commit), Some(index)) = (commit, index) else {
			return self.put_branch_alone_back(entry, after, now).await;
		};
		// with everything staged again, the way back is the one of a pull, which carries along what is staged
		let as_a_move = Entry { kind: Kind::Moved, ..entry.clone() };
		let staged = Self::paths_in(&self.differing_in(commit, index, &[]).await?);
		if let Some(done) = self.put_swapped_back(entry, after, now, &staged).await? {
			return Ok(done);
		}
		let staged = Vec::from_iter(staged);
		let is_as_left = now == after || Box::pin(self.is_staged_again(after, now, index, &staged)).await?;
		let ready = if is_as_left && !staged.is_empty() {
			self.stage_as_in(index, &staged).await?;
			Some(self.current(&entry.before).await?)
		} else {
			None
		};
		let (left, found) = ready.as_ref().map_or((after, now), |ready| (ready, ready));
		// this is the deepest way back of all, so its steps are kept off the stack
		let undone = Box::pin(self.put_head_back(&as_a_move, left, found)).await;
		// where the way back is refused, everything is as the reset left it, so that it can be asked for again
		if undone.is_err()
			&& let (Some(ready), State::Head { index: Some(left), .. }) = (&ready, after)
			&& let Ok(now) = self.checked_out().await
			&& now.has_the_index_of(ready)
		{
			self.stage_as_in(left, &staged).await.ok();
		}
		undone
	}

	/// takes a reset back where a staged name is a file on one side and a folder on the other, which git cleared away,
	/// and does nothing where there is no such name
	/// a switch would take the one for a file in its way, so the index and the files go straight to what was staged,
	/// and the branch follows
	/// what is staged beside those names is staged first, because the files can hold more than that
	/// a try that stopped after any of these steps goes on from there
	/// it is kept off the stack like every way back, also while it is made
	fn put_swapped_back<'undo>(
		&'undo self,
		entry: &'undo Entry,
		after: &'undo State,
		now: &'undo State,
		staged: &'undo BTreeSet<PathBuf>,
	) -> Pin<Box<dyn Future<Output = Result<Option<Done>, GitError>> + Send + 'undo>> {
		Box::pin(async move {
			let (
				State::Head { branch, commit: commit @ Some(back_at), index: index @ Some(wanted), .. },
				State::Head { commit: Some(made), index: Some(left), .. },
			) = (&entry.before, after)
			else {
				return Ok(None);
			};
			let moved = Self::paths_in(&self.differing_in(back_at, made, &[]).await?);
			let Some(beside) = self.beside_the_swapped(staged, &moved) else {
				return Ok(None);
			};
			let is_as_left = now == after
				|| self.is_staged_again(after, now, wanted, &beside).await?
				|| now.has_the_checkout_of(after) && matches!(now, State::Head { index, .. } if index.as_ref() == Some(wanted));
			if !is_as_left {
				return Ok(None);
			}
			self.stage_as_in(wanted, &beside).await?;
			if let Err(refusal) = self.carry_index(None, index).await {
				self.stage_as_in(left, &beside).await.ok();
				return Err(refusal);
			}
			let moved = self.move_branch_back(branch, commit, made, "gooey: undo reset");
			if let Err(refusal) = moved.await {
				// everything goes to where the reset left it, and where that fails, the next try goes on from here
				let is_left =
					self.stage_as_in(left, &beside).await.is_ok() && self.carry_index(None, &Some(left.clone())).await.is_ok();
				if !is_left {
					self.stage_as_in(wanted, &beside).await.ok();
				}
				return Err(refusal);
			}
			self.give_back(entry, after, &self.tree_of(back_at).await?).await?;
			self.let_go(entry).await.map(Some)
		})
	}

	/// what is staged beside the names that are a file on one side of a reset and a folder on the other, and nothing
	/// where there is no such name
	fn beside_the_swapped(&self, staged: &BTreeSet<PathBuf>, moved: &BTreeSet<PathBuf>) -> Option<Vec<PathBuf>> {
		let above = |paths: &BTreeSet<PathBuf>| {
			let above = paths.iter().flat_map(|path| path.ancestors().skip(1));
			above.map(PathBuf::from).collect::<BTreeSet<_>>()
		};
		let (above_moved, above_staged) = (above(moved), above(staged));
		let is_swapped = |path: &PathBuf, among: &BTreeSet<PathBuf>, above: &BTreeSet<PathBuf>| {
			above.contains(path) || path.ancestors().skip(1).any(|above| among.contains(above))
		};
		if !staged.iter().any(|path| is_swapped(path, moved, &above_moved)) {
			return None;
		}
		// git takes the name of a folder for all that is in it, and a file that stands there and that the reset
		// didn't write holds what is staged, or more
		let beside = staged.iter().filter(|path| {
			let on_disk = self.folder.join(path).symlink_metadata();
			on_disk.is_ok_and(|on_disk| !on_disk.is_dir() && !moved.contains(*path))
				|| !is_swapped(path, moved, &above_moved) && !is_swapped(path, staged, &above_staged)
		});
		Some(beside.cloned().collect())
	}

	/// whether all that differs from what the reset left is that some paths are staged as a tree has them, which is
	/// how far an undo got where the app died after its first step
	async fn is_staged_again(&self, after: &State, now: &State, tree: &str, paths: &[PathBuf]) -> Result<bool, GitError> {
		let (State::Head { index: Some(left), .. }, State::Head { index: Some(found), .. }) = (after, now) else {
			return Ok(false);
		};
		let mut but_for_the_index = now.clone();
		if let State::Head { index, .. } = &mut but_for_the_index {
			*index = Some(left.clone());
		}
		if but_for_the_index != *after {
			return Ok(false);
		}
		let since = Self::paths_in(&self.differing_in(left, found, &[]).await?);
		let unlike = Self::paths_in(&self.differing_in(tree, found, &[]).await?);
		Ok(since.iter().all(|path| paths.contains(path)) && !paths.iter().any(|path| unlike.contains(path)))
	}

	/// takes a reset back that moved nothing but the branch
	async fn put_branch_alone_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let (State::Head { branch, commit, .. }, State::Head { commit: Some(made), .. }) = (&entry.before, after) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		if now != after {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		self.move_branch_back(branch, commit, made, "gooey: undo reset").await?;
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// gives some paths of the index what a tree has for them, and touches no file
	async fn stage_as_in(&self, tree: &str, paths: &[PathBuf]) -> Result<(), GitError> {
		// without a name git would take it for a reset of everything
		if paths.is_empty() {
			return Ok(());
		}
		let options = [&["reset", "--quiet"][..], &Self::NAMES_ON_THE_INPUT].concat();
		let reset = Invocation::git(Effect::Writes, &self.folder, &options);
		let reset = reset.operand(tree)?.value("--").input(Self::names(paths));
		self.succeed(reset).await.map(drop)
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, Invocation, InvocationError},
			git::{Action, Done, GitError, Repository, Risk},
			sandbox::Sandbox,
			undo::{Journal, Kind},
		},
		std::{
			ffi::{OsStr, OsString},
			fs,
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	/// with my changes kept and without that
	const WAYS: [bool; 2] = [true, false];

	impl Sandbox {
		/// a repository on main with three commits, given oldest first: `file` holds the number of its commit,
		/// `second` and `folder/inside` arrive with the second one, and `untouched` and `beside` are the same in
		/// all of them
		fn with_three_commits(&self, name: &str) -> (PathBuf, [String; 3]) {
			let files: [(&str, &[u8]); 3] = [("file", b"1\n"), ("untouched", b"1\n"), ("beside", b"1\n")];
			let folder = self.committed(name, &files);
			let first = self.text(&folder, &["rev-parse", "HEAD"]);
			fs::create_dir(folder.join("folder")).expect("a folder");
			fs::write(folder.join("folder/inside"), b"arrived\n").expect("written");
			fs::write(folder.join("second"), b"arrived\n").expect("written");
			self.commit(&folder, "file", "2\n");
			let second = self.text(&folder, &["rev-parse", "HEAD"]);
			self.commit(&folder, "file", "3\n");
			let third = self.text(&folder, &["rev-parse", "HEAD"]);
			(folder, [first, second, third])
		}

		/// work that is in no commit, in files that no commit after the first one touched: a staged change with
		/// more on top, a new file that is staged, one that is staged and gone, a staged deletion and a file that
		/// git doesn't know
		fn with_work_on_top(&self, folder: &Path) {
			fs::write(folder.join("untouched"), b"staged\n").expect("written");
			fs::write(folder.join("staged new"), b"new\n").expect("written");
			fs::write(folder.join("staged and gone"), b"nowhere else\n").expect("written");
			fs::remove_file(folder.join("beside")).expect("removed");
			self.git(folder, &["add", "--all"]);
			fs::remove_file(folder.join("staged and gone")).expect("removed");
			fs::write(folder.join("untouched"), b"staged\nand more\n").expect("written");
			fs::write(folder.join("notes"), b"mine\n").expect("written");
		}

		fn reset_to(to: &str, keeps_changes: bool) -> Action {
			Action::Reset { to: OsString::from(to), keeps_changes, asked: Risk::Main }
		}

		/// a reset that has to go through
		fn resets(&self, folder: &Path, to: &str, keeps_changes: bool) -> u64 {
			match self.apply(folder, Self::reset_to(to, keeps_changes)) {
				Ok(Done::Reset(entry)) => entry,
				other => panic!("keeps changes {keeps_changes}: {other:?}"),
			}
		}

		fn taken_back(to: &str) -> Result<Done, GitError> {
			Ok(Done::Undone(format!("Reset to {}", &to[..8])))
		}

		fn stale(to: &str) -> Result<Done, GitError> {
			Err(GitError::UndoStale(format!("Reset to {}", &to[..8])))
		}

		/// a repository of its own with one commit, in a folder of another one, which is a submodule there once
		/// it is added
		pub(crate) fn nested(&self, folder: &Path, name: &str) -> PathBuf {
			let inner = folder.join(name);
			fs::create_dir(&inner).expect("a new folder");
			self.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
			self.commit(&inner, "file", "first\n");
			inner
		}

		fn tree_at(&self, folder: &Path, commit: &str) -> String {
			let tree = Invocation::git(Effect::Reads, folder, &["rev-parse", "--verify"])
				.operand(format!("{commit}^{{tree}}"))
				.expect("a name");
			String::from(String::from_utf8_lossy(&self.run(tree).output).trim_end())
		}

		/// what git's cleanup leaves of a repository in which nobody looks back
		fn cleaned_up(&self, folder: &Path) {
			self.git(folder, &["reflog", "expire", "--expire=now", "--all"]);
			self.git(folder, &["gc", "--quiet", "--prune=now"]);
		}

		/// takes away everything that keeps a commit or a tree which no branch holds, as a cleanup of somebody
		/// who removed the references of the app does
		fn loses_what_no_branch_holds(&self, folder: &Path) {
			let pins = self.text(folder, &["for-each-ref", "--format=%(refname)", "refs/gooey"]);
			for pin in pins.lines() {
				let unpin = Invocation::git(Effect::Writes, folder, &["update-ref", "-d"]);
				assert!(self.run(unpin.operand(pin).expect("a name")).succeeded());
			}
			self.cleaned_up(folder);
		}
	}

	#[test]
	fn reset_test_each_way_replaces_what_it_says_and_undo_brings_all_of_it_back() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("ways");
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			let entry = sandbox.resets(&folder, &first, keeps_changes);
			let left = sandbox.snapshot(&folder);
			assert_eq!((left.head.trim_end(), &left.branch), (first.as_str(), &start.branch), "{keeps_changes}");
			if keeps_changes {
				assert_eq!((&left.index, &left.files), (&start.index, &start.files));
			} else {
				assert_eq!(sandbox.text(&folder, &["write-tree"]), sandbox.tree_at(&folder, &first));
				let mut files = start.files.clone();
				files.insert(PathBuf::from("file"), b"1\n mode 100644".to_vec());
				files.remove(Path::new("second"));
				files.remove(Path::new("folder/inside"));
				assert_eq!(left.files, files);
			}
			// the undo button of the report means this reset
			assert_eq!(sandbox.apply(&folder, Action::Undo(Some(entry))), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_never_runs_the_kind_that_throws_changes_away() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("commands");
			sandbox.with_work_on_top(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			sandbox.apply(&folder, Action::Undo(None)).expect("taken back");
			let entries = sandbox.entries();
			let mut commands = entries.iter().map(|entry| entry.command.clone());
			let way = if keeps_changes { "--soft" } else { "--keep" };
			assert!(commands.any(|command| command.contains(way)), "{way}");
			let mut commands = entries.iter().map(|entry| entry.command.clone());
			assert!(!commands.any(|command| command.contains("--hard")), "{way}");
		}
	}

	#[test]
	fn reset_test_change_in_a_file_that_the_commits_differ_in_is_refused_by_git_and_nothing_moves() {
		// a file that differs, one that only the commit has which is left, and a staged change of either
		for (file, stages) in [("file", false), ("second", false), ("file", true)] {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("in the way");
			sandbox.with_work_on_top(&folder);
			fs::write(folder.join(file), b"nowhere else\n").expect("written");
			if stages {
				sandbox.git(&folder, &["add", "file"]);
			}
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::reset_to(&first, false));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{file} {stages}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{file} {stages}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{file} {stages}");
			// the way that writes no file has nothing to write over
			sandbox.resets(&folder, &first, true);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{file} {stages}");
			assert_eq!(sandbox.snapshot(&folder), start, "{file} {stages}");
		}
	}

	#[test]
	fn reset_test_what_was_staged_as_the_commit_has_it_comes_back_in_the_index_and_on_disk() {
		let sandbox = Sandbox::new();
		let (folder, [first, _, third]) = sandbox.with_three_commits("staged the same");
		// a change, a deletion and beside them something that the commits don't differ in
		fs::write(folder.join("file"), b"1\n").expect("written");
		sandbox.git(&folder, &["rm", "--quiet", "second"]);
		fs::write(folder.join("untouched"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("untouched"), b"and more\n").expect("written");
		let start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &first, false);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first));
		assert_eq!(sandbox.snapshot(&folder), start);
		// and a file that is staged as new here and arrives with the commit
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~2"]);
		fs::write(folder.join("second"), b"arrived\n").expect("written");
		sandbox.git(&folder, &["add", "second"]);
		let start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &third, false);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&third));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reset_test_to_the_commit_that_is_checked_out_unstages_everything_and_undo_stages_it_again() {
		let sandbox = Sandbox::new();
		let (folder, [.., third]) = sandbox.with_three_commits("in place");
		sandbox.with_work_on_top(&folder);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::reset_to(&third, true)), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		sandbox.resets(&folder, &third, false);
		let left = sandbox.snapshot(&folder);
		assert_eq!((&left.head, &left.files), (&start.head, &start.files));
		assert_eq!(sandbox.text(&folder, &["diff", "--cached"]), "");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&third));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reset_test_working_copy_that_is_already_as_the_commit_has_it_leaves_nothing_to_undo() {
		let sandbox = Sandbox::new();
		let (folder, [.., third]) = sandbox.with_three_commits("nothing to do");
		let start = sandbox.snapshot(&folder);
		for keeps_changes in WAYS {
			assert_eq!(
				sandbox.apply(&folder, Sandbox::reset_to(&third, keeps_changes)),
				Ok(Done::Quietly),
				"{keeps_changes}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_words_that_are_no_commit_reset_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_three_commits("words");
		sandbox.with_work_on_top(&folder);
		let start = sandbox.snapshot(&folder);
		let looks_like_an_option = GitError::Invocation(InvocationError::OperandLooksLikeOption);
		for (word, refusal) in [
			("--hard", looks_like_an_option.clone()),
			("--soft", looks_like_an_option.clone()),
			("-", looks_like_an_option),
			("", GitError::NoSuchCommit),
			("nothing of that name", GitError::NoSuchCommit),
			("HEAD~99", GitError::NoSuchCommit),
			// a tree, a file, every commit but one, and a range
			("HEAD^{tree}", GitError::NoSuchCommit),
			("file", GitError::NoSuchCommit),
			("^main", GitError::NoSuchCommit),
			("main~2..main", GitError::NoSuchCommit),
			("main~2 main", GitError::NoSuchCommit),
		] {
			for keeps_changes in WAYS {
				assert_eq!(
					sandbox.apply(&folder, Sandbox::reset_to(word, keeps_changes)),
					Err(refusal.clone()),
					"{word:?} {keeps_changes}"
				);
				assert_eq!(sandbox.snapshot(&folder), start, "{word:?} {keeps_changes}");
			}
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn reset_test_file_named_like_the_commit_is_not_taken_for_it() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("named like a commit");
			// a repository can bring such a file along, and so can a branch that is merged later
			fs::write(folder.join(&first), b"a file with the name of a commit\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a name"]);
			sandbox.with_work_on_top(&folder);
			// and files that git doesn't know can have the name of the commit i am on, and of every tree that
			// a reset or its undo names
			let checked_out = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			for named in [
				sandbox.tree_at(&folder, &first),
				sandbox.tree_at(&folder, &checked_out),
				sandbox.text(&folder, &["write-tree"]),
				checked_out,
			] {
				fs::write(folder.join(named), b"a file with the name of something else\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), first, "{keeps_changes}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_branch_without_a_commit_gets_one_alone_and_undo_takes_it_away_again() {
		let sandbox = Sandbox::new();
		let (folder, [first, ..]) = sandbox.with_three_commits("no commit yet");
		// a new branch that starts from nothing, with every file staged as new
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "fresh"]);
		sandbox.with_work_on_top(&folder);
		let start = sandbox.snapshot(&folder);
		// git has nothing to go by for the files, and says so
		let refused = sandbox.apply(&folder, Sandbox::reset_to(&first, false));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		sandbox.resets(&folder, &first, true);
		let left = sandbox.snapshot(&folder);
		assert_eq!(left.head.trim_end(), first);
		assert_eq!((&left.index, &left.files), (&start.index, &start.files));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reset_test_checkout_without_a_branch_moves_alone_and_undo_moves_it_back() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, _, third]) = sandbox.with_three_commits("detached");
			sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			let left = sandbox.snapshot(&folder);
			assert_eq!((left.head.trim_end(), left.branch.as_str()), (first.as_str(), ""), "{keeps_changes}");
			// the branch that the checkout came from is none of its business
			assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), third, "{keeps_changes}");
			// and once that branch has moved on, the commit that was left is under no name at all
			sandbox.git(&folder, &["branch", "--quiet", "--force", "main", "HEAD"]);
			sandbox.cleaned_up(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_commit_and_changes_that_the_branch_left_come_back_after_git_has_cleaned_up() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("cleaned up");
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			// two commits and what was staged are under no name now, and git removes what nothing holds
			sandbox.cleaned_up(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
		}
	}

	#[test]
	fn put_reset_back_test_commit_that_is_gone_makes_the_entry_stale_and_leaves_everything() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("gone");
			sandbox.with_work_on_top(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			sandbox.loses_what_no_branch_holds(&folder);
			let left = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::stale(&first), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), left, "{keeps_changes}");
			// an entry that can never be undone again stands in the way of no older one
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{keeps_changes}");
		}
	}

	#[test]
	fn put_reset_back_test_one_missing_part_is_noticed_where_the_rest_is_still_there() {
		// what was staged is gone, and the commit is held by another branch
		let sandbox = Sandbox::new();
		let (folder, [first, ..]) = sandbox.with_three_commits("only what was staged");
		sandbox.git(&folder, &["branch", "--quiet", "holds-the-commit"]);
		sandbox.with_work_on_top(&folder);
		sandbox.resets(&folder, &first, false);
		sandbox.loses_what_no_branch_holds(&folder);
		let left = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::stale(&first));
		assert_eq!(sandbox.snapshot(&folder), left);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn reset_test_merge_pick_revert_or_rebase_that_waits_for_its_end_is_not_reset_away() {
		let waiting: [&[&'static str]; 5] = [
			&["merge", "--quiet", "other"],
			&["cherry-pick", "other"],
			&["revert", "--no-edit", "HEAD~1"],
			&["rebase", "--quiet", "other"],
			// a merge that went well and waits for its commit
			&["merge", "--quiet", "--no-commit", "--no-ff", "beside"],
		];
		for command in waiting {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("waiting", &[("file", b"1\n")]);
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "beside", "main"]);
			sandbox.commit(&folder, "beside", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "2\n");
			sandbox.commit(&folder, "file", "mine\n");
			sandbox.run(Invocation::git(Effect::Writes, &folder, command));
			let stopped = sandbox.snapshot(&folder);
			for keeps_changes in WAYS {
				assert_eq!(
					sandbox.apply(&folder, Sandbox::reset_to(&first, keeps_changes)),
					Err(GitError::OperationInProgress),
					"{command:?} {keeps_changes}"
				);
				assert_eq!(sandbox.snapshot(&folder), stopped, "{command:?} {keeps_changes}");
			}
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{command:?}");
		}
	}

	#[test]
	fn reset_test_conflict_that_stashed_changes_left_is_not_reset_away() {
		let sandbox = Sandbox::new();
		let (folder, [first, ..]) = sandbox.with_three_commits("conflict");
		fs::write(folder.join("file"), b"put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "4\n");
		// no file of the repository says that something waits here, only the index does
		let options = ["stash", "apply", "--quiet"];
		sandbox.run(Invocation::git(Effect::Writes, &folder, &options));
		let conflict = sandbox.snapshot(&folder);
		assert!(!sandbox.text(&folder, &["ls-files", "--unmerged"]).is_empty());
		for keeps_changes in WAYS {
			assert_eq!(
				sandbox.apply(&folder, Sandbox::reset_to(&first, keeps_changes)),
				Err(GitError::OperationInProgress),
				"{keeps_changes}"
			);
			assert_eq!(sandbox.snapshot(&folder), conflict, "{keeps_changes}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_pick_of_several_commits_that_waits_between_two_of_them_is_no_reason_to_refuse() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("several", &[("file", b"1\n")]);
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.commit(&folder, "second", "theirs\n");
			sandbox.commit(&folder, "third", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "mine\n");
			let pick = ["cherry-pick", "main..other"];
			assert!(!sandbox.run(Invocation::git(Effect::Writes, &folder, &pick)).succeeded());
			// the conflict is solved and committed in a terminal, and two commits are still to come
			fs::write(folder.join("file"), b"solved\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=solved"]);
			let in_progress = |when: &str| {
				let status = sandbox.text(&folder, &["status"]);
				assert!(status.contains("Cherry-pick currently in progress"), "{when} {keeps_changes}");
			};
			in_progress("before");
			let waiting = sandbox.snapshot(&folder);
			// git resets here as well, and the list of what is still to come stays as it is
			sandbox.resets(&folder, &first, keeps_changes);
			in_progress("after the reset");
			if !keeps_changes {
				// git moves no files to another commit until the series is over, which is its own to say
				let left = sandbox.snapshot(&folder);
				let refused = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
				assert_eq!(sandbox.snapshot(&folder), left);
				in_progress("after the refusal");
				sandbox.git(&folder, &["cherry-pick", "--quit"]);
			}
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			if keeps_changes {
				in_progress("after the undo");
			}
			assert_eq!(sandbox.snapshot(&folder), waiting, "{keeps_changes}");
		}
	}

	#[test]
	fn put_reset_back_test_merge_that_began_since_keeps_the_ground_under_it() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, _, third]) = sandbox.with_three_commits("merging since");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "side", "HEAD~2"]);
			sandbox.commit(&folder, "theirs", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.resets(&folder, &first, keeps_changes);
			if keeps_changes {
				// git merges only while nothing is staged
				sandbox.git(&folder, &["reset", "--quiet", "--hard"]);
			}
			sandbox.git(&folder, &["merge", "--quiet", "--no-commit", "--no-ff", "side"]);
			let merging = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), merging, "{keeps_changes}");
			assert!(folder.join(".git/MERGE_HEAD").exists(), "{keeps_changes}");
			// and once the merge is given up, the reset can still be taken back
			sandbox.git(&folder, &["merge", "--abort"]);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), third, "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_file_that_git_does_not_know_is_never_written_over_for_good() {
		// a file where one arrives, files in a folder where one arrives, and a file where a folder is needed
		for obstacle in ["second", "second/deep/inside", "folder"] {
			for ignored in [false, true] {
				let case = format!("{obstacle} {ignored}");
				let sandbox = Sandbox::new();
				let (folder, [.., third]) = sandbox.with_three_commits("in the way");
				sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~2"]);
				let mine = folder.join(obstacle);
				fs::create_dir_all(mine.parent().expect("inside the repository")).expect("folders");
				fs::write(&mine, b"nowhere else\n").expect("written");
				let start = sandbox.snapshot(&folder);
				if ignored {
					Sandbox::ignoring(&folder, "second\nfolder\n");
					// git writes over it without a word, so it is copied and named
					let reset = Sandbox::reset_to(&third, false);
					sandbox.goes_over_and_back(&folder, reset, &[obstacle], &[]);
				} else {
					let refused = sandbox.apply(&folder, Sandbox::reset_to(&third, false));
					assert!(matches!(refused, Err(GitError::Refused(_))), "{case}: {refused:?}");
					assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
				}
				assert_eq!(sandbox.snapshot(&folder), start, "{case}");
				// the way that writes no file has nothing to write over
				sandbox.resets(&folder, &third, true);
				assert_eq!(fs::read(&mine).expect("there"), b"nowhere else\n", "{case}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(sandbox.snapshot(&folder), start, "{case}: {undone:?}");
			}
		}
	}

	#[test]
	fn reset_test_file_that_git_was_told_not_to_look_at_is_not_written_over_for_good() {
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			for keeps_changes in WAYS {
				let sandbox = Sandbox::new();
				let (folder, [first, ..]) = sandbox.with_three_commits("hidden");
				sandbox.git(&folder, &["update-index", mark, "file"]);
				fs::write(folder.join("file"), b"nowhere else\n").expect("written");
				let start = sandbox.snapshot(&folder);
				let reset = sandbox.apply(&folder, Sandbox::reset_to(&first, keeps_changes));
				if sandbox.snapshot(&folder) != start {
					let undone = sandbox.apply(&folder, Action::Undo(None));
					assert_eq!(sandbox.snapshot(&folder), start, "{mark} {keeps_changes}: {reset:?} {undone:?}");
				}
			}
		}
	}

	#[test]
	fn reset_test_file_that_is_only_announced_to_git_keeps_what_it_holds() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("announced");
			fs::write(folder.join("announced"), b"nowhere else\n").expect("written");
			sandbox.git(&folder, &["add", "--intent-to-add", "announced"]);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			let back = sandbox.snapshot(&folder);
			assert_eq!((&back.head, &back.files), (&start.head, &start.files), "{keeps_changes}");
			// the way that replaces what is staged can't bring the announcement back
			if keeps_changes {
				assert_eq!(back.index, start.index);
			}
		}
	}

	#[test]
	fn reset_test_file_that_a_commit_renamed_in_its_letters_alone_stands_in_nobodys_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters between", &[("File", b"1\n"), ("beside", b"1\n")]);
		let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
		fs::write(folder.join("beside"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		// this disk has one name for both, so the file of the other commit finds its own older self in its place
		sandbox.resets(&folder, &first, false);
		assert_eq!(sandbox.text(&folder, &["ls-files"]), "File\nbeside");
		assert_eq!(fs::read(folder.join("File")).expect("on disk"), b"1\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn reset_test_file_where_this_disk_sees_the_folder_of_the_other_commit_goes_there_and_comes_back() {
		// this disk has one name for `Docs` and `docs`, so the file of one commit stands where the other needs
		// a folder, and it is the very file that leaves
		for (theirs, mine) in [("Docs", "docs/x"), ("docs/x", "Docs")] {
			let case = format!("from {mine} to {theirs}");
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("letters of a folder", &[("untouched", b"1\n")]);
			let make_room = |name: &str| {
				let file = folder.join(name);
				fs::create_dir_all(file.parent().expect("inside the repository")).expect("folders");
			};
			make_room(theirs);
			sandbox.commit(&folder, theirs, "theirs\n");
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["rm", "--quiet", "-r", theirs]);
			make_room(mine);
			sandbox.commit(&folder, mine, "mine\n");
			fs::write(folder.join("untouched"), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "untouched"]);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, false);
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), " M untouched", "{case}");
			assert_eq!(fs::read(folder.join(theirs)).expect("on disk"), b"theirs\n", "{case}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{case}");
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
		}
	}

	#[test]
	fn reset_test_checkout_of_a_part_of_the_repository_gets_no_file_of_the_other_part() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("sparse");
			let write = |content: &[u8]| {
				for part in ["inside", "outside"] {
					fs::create_dir_all(folder.join(part)).expect("a folder");
					fs::write(folder.join(part).join("file"), content).expect("written");
				}
			};
			write(b"first\n");
			sandbox.commit(&folder, "inside/beside", "first\n");
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			write(b"second\n");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=second"]);
			sandbox.git(&folder, &["sparse-checkout", "set", "--cone", "--sparse-index", "inside"]);
			fs::write(folder.join("inside/beside"), b"changed\n").expect("written");
			sandbox.git(&folder, &["add", "inside/beside"]);
			let start = sandbox.snapshot(&folder);
			assert!(!folder.join("outside").exists(), "the test left it out");
			sandbox.resets(&folder, &first, keeps_changes);
			assert!(!folder.join("outside").exists(), "{keeps_changes}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			assert!(!folder.join("outside").exists(), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_names_of_files_and_of_the_branch_that_git_could_read_as_something_else() {
		// each stands once in the first folder, which the commits differ in, and once in the second one, which
		// only holds what is staged
		let names = [
			"-dash",
			"with space",
			"line\nfeed",
			"caf\u{e9} \u{1f600}",
			// an accent that is written as a sign of its own, as other systems write it
			"cafe\u{301}",
			"*",
			":(top)file",
			"--hard",
			"HEAD",
			"deep/er/file",
			"main",
		];
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("names");
			let write = |below: &str, content: &[u8]| {
				let below = folder.join(below);
				fs::create_dir_all(below.join("deep/er")).expect("folders");
				for name in names {
					fs::write(below.join(name), content).expect("written");
				}
			};
			write("", b"first\n");
			write("beside", b"first\n");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=first"]);
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "caf\u{e9}/\u{1f600}+HEAD"]);
			write("", b"second\n");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=second"]);
			// git writes the accent as one sign, and the undo has git write the file
			fs::remove_file(folder.join("cafe\u{301}")).expect("removed");
			sandbox.git(&folder, &["checkout", "--quiet", "--", "."]);
			write("beside", b"staged\n");
			sandbox.git(&folder, &["add", "--all"]);
			write("beside", b"not staged\n");
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			let left = sandbox.snapshot(&folder);
			assert_eq!((left.head.trim_end(), &left.branch), (first.as_str(), &start.branch), "{keeps_changes}");
			let written: &[u8] = if keeps_changes { b"second\n" } else { b"first\n" };
			for name in names {
				assert_eq!(fs::read(folder.join(name)).expect("readable"), written, "{keeps_changes} {name:?}");
				assert_eq!(
					fs::read(folder.join("beside").join(name)).expect("readable"),
					b"not staged\n",
					"{keeps_changes} {name:?}"
				);
			}
			// the branch that has the name of a file is where it was
			assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/main"]), first, "{keeps_changes}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}: {undone:?}");
		}
	}

	#[test]
	fn reset_test_repository_with_long_hashes() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("long hashes");
			fs::create_dir(&folder).expect("a new folder");
			sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
			for file in ["untouched", "beside"] {
				sandbox.commit(&folder, file, "1\n");
			}
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(first.len(), 64);
			sandbox.commit(&folder, "file", "2\n");
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), first, "{keeps_changes}");
			sandbox.cleaned_up(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_linked_working_tree_resets_its_own_branch_and_keeps_its_own_undo_list() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, _, third]) = sandbox.with_three_commits("main tree");
			let linked = sandbox.root().join("linked tree");
			let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "-b", "side"]);
			assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
			sandbox.with_work_on_top(&folder);
			sandbox.with_work_on_top(&linked);
			let side = smol::block_on(Repository::open(&linked, Arc::clone(sandbox.runner()), &[])).expect("a repository");
			let start = (sandbox.snapshot(&folder), sandbox.snapshot(&linked));
			let reset = smol::block_on(side.apply(Sandbox::reset_to(&first, keeps_changes)));
			assert!(matches!(reset, Ok(Done::Reset(_))), "{keeps_changes}: {reset:?}");
			assert_eq!(sandbox.text(&linked, &["rev-parse", "side"]), first, "{keeps_changes}");
			// the tree beside it has its own branch, its own files and its own list of what can be undone
			assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), third, "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start.0, "{keeps_changes}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{keeps_changes}");
			assert_eq!(smol::block_on(side.apply(Action::Undo(None))), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!((sandbox.snapshot(&folder), sandbox.snapshot(&linked)), start, "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_submodule_stays_at_its_own_commit_with_its_own_files() {
		// also where a file of the repository tells git to pass over the submodule
		for passed_over in ["", "\tignore = all\n"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_three_commits("with a submodule");
			let inner = sandbox.nested(&folder, "inner");
			let modules = format!("[submodule \"inner\"]\n\tpath = inner\n\turl = ./inner\n{passed_over}");
			fs::write(folder.join(".gitmodules"), modules).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			let with_the_first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.commit(&folder, "file", "4\n");
			// a commit that only the submodule has and that is staged, and work in it that is in no commit
			sandbox.commit(&inner, "file", "second\n");
			sandbox.git(&folder, &["add", "--force", "inner"]);
			fs::write(inner.join("file"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let inside = sandbox.snapshot(&inner);
			sandbox.resets(&folder, &with_the_first, false);
			assert_eq!(sandbox.snapshot(&inner), inside, "{passed_over}");
			assert_ne!(sandbox.snapshot(&folder).index, start.index);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&inner), inside, "{passed_over}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{passed_over}: {undone:?}");
		}
	}

	#[test]
	fn reset_test_submodule_with_work_in_it_is_not_cleared_away_for_a_file_of_the_commit() {
		// the commit has a file under the very name of the submodule, or under one that this disk takes for it
		for (name, in_the_way) in [("inner", "inner/.git"), ("INNER", "inner/file")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("file for a submodule", &[("inner", b"a plain file\n")]);
			let with_the_file = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["rm", "--quiet", "inner"]);
			let inner = sandbox.nested(&folder, name);
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			fs::write(inner.join("file"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let inside = sandbox.snapshot(&inner);
			assert_eq!(
				sandbox.apply(&folder, Sandbox::reset_to(&with_the_file, false)),
				Err(GitError::UntrackedInTheWay(PathBuf::from(in_the_way))),
				"{name}"
			);
			assert!(inner.join(".git").is_dir(), "{name}: the submodule is gone");
			assert_eq!(sandbox.snapshot(&inner), inside, "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
		}
	}

	#[test]
	fn put_reset_back_test_submodule_that_was_filled_since_is_not_cleared_away_for_the_file_that_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("filled since");
		let inner = sandbox.nested(&folder, "inner");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		let with_the_submodule = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let aside = sandbox.root().join("aside");
		fs::rename(&inner, &aside).expect("moved");
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "inner"]);
		sandbox.commit(&folder, "inner", "a plain file\n");
		let start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &with_the_submodule, false);
		// the reset left an empty folder for the submodule, which gets its content and work since
		fs::remove_dir(&inner).expect("the empty folder that git made");
		fs::rename(&aside, &inner).expect("moved");
		fs::write(inner.join("file"), b"nowhere else\n").expect("written");
		let since = sandbox.snapshot(&folder);
		let inside = sandbox.snapshot(&inner);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UntrackedInTheWay(PathBuf::from("inner/.git")))
		);
		assert_eq!(sandbox.snapshot(&inner), inside);
		assert_eq!(sandbox.snapshot(&folder), since);
		// and once it is out of the way, the undo works
		fs::rename(&inner, &aside).expect("moved");
		fs::create_dir(&inner).expect("an empty folder");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&with_the_submodule));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reset_test_repository_and_file_that_stand_in_the_place_of_each_other_stay_as_they_are() {
		for target in ["HEAD", "HEAD~1"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("swapped", &[("was a file", b"1\n"), ("other", b"1\n")]);
			let was_a_submodule = sandbox.nested(&folder, "was a submodule");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			sandbox.commit(&folder, "was a file", "2\n");
			let target = sandbox.text(&folder, &["rev-parse", target]);
			// a repository of its own with work in it where git has a file, and a file where it has a submodule
			fs::remove_file(folder.join("was a file")).expect("removed");
			let repository = sandbox.nested(&folder, "was a file");
			fs::write(repository.join("work"), b"nowhere else\n").expect("written");
			fs::rename(&was_a_submodule, sandbox.root().join("aside")).expect("moved");
			fs::write(&was_a_submodule, b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let inside = sandbox.snapshot(&repository);
			let reset = sandbox.apply(&folder, Sandbox::reset_to(&target, false));
			assert!(repository.join(".git").is_dir(), "{reset:?}");
			assert_eq!(sandbox.snapshot(&repository), inside, "{reset:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{reset:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{reset:?}");
		}
	}

	#[test]
	fn reset_test_submodule_of_the_commit_takes_the_folder_that_stands_there_and_no_file() {
		// the name of the submodule, and the file that stands in its place or where it needs a folder
		for (name, in_the_way) in [("inner", "inner"), ("deep/inner", "deep")] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_three_commits("submodule arrives");
			fs::create_dir_all(folder.join(name).parent().expect("inside the repository")).expect("folders");
			let inner = sandbox.nested(&folder, name);
			sandbox.git(&folder, &["add", name]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			let with_it = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			// git leaves the folder of a submodule where it is when the branch goes to a commit without it
			fs::write(inner.join("file"), b"nowhere else\n").expect("written");
			let inside = sandbox.snapshot(&inner);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, "HEAD~1", false);
			let without = sandbox.snapshot(&folder);
			assert_eq!(sandbox.snapshot(&inner), inside, "{name}");
			sandbox.resets(&folder, &with_it, false);
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			assert_eq!(sandbox.snapshot(&inner), inside, "{name}");
			// both ways back leave it there too
			for expected in [&without, &start] {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(sandbox.snapshot(&folder), *expected, "{name}: {undone:?}");
				assert_eq!(sandbox.snapshot(&inner), inside, "{name}: {undone:?}");
			}
			// a file that git doesn't know is written over by nothing
			sandbox.resets(&folder, "HEAD~1", false);
			fs::rename(folder.join(in_the_way), sandbox.root().join("aside")).expect("moved");
			fs::write(folder.join(in_the_way), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::reset_to(&with_it, false));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{name}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
		}
	}

	#[test]
	fn put_reset_back_test_submodule_whose_folder_git_left_standing_is_in_nobodys_way() {
		// a submodule that is only staged as new
		let sandbox = Sandbox::new();
		let (folder, [.., third]) = sandbox.with_three_commits("folder stays");
		let inner = sandbox.nested(&folder, "inner");
		sandbox.git(&folder, &["add", "inner"]);
		fs::write(inner.join("file"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let inside = sandbox.snapshot(&inner);
		sandbox.resets(&folder, &third, false);
		assert!(!sandbox.text(&folder, &["ls-files"]).contains("inner"));
		assert_eq!(sandbox.snapshot(&inner), inside);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&third));
		assert_eq!(sandbox.snapshot(&inner), inside);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_reset_back_test_lock_on_the_branch_stops_the_undo_before_anything_comes_back() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("locked branch");
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, keeps_changes);
			let left = sandbox.snapshot(&folder);
			// another git that died has left its lock on the branch
			let lock = folder.join(".git/refs/heads/main.lock");
			fs::write(&lock, b"").expect("a lock");
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{keeps_changes}: {refused:?}");
			assert!(lock.exists(), "{keeps_changes}: the app removed a lock of git");
			assert_eq!(sandbox.snapshot(&folder), left, "{keeps_changes}");
			// and once the lock is gone, the way back is still there
			fs::remove_file(&lock).expect("removed");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
		}
	}

	#[test]
	fn put_reset_back_test_index_that_can_not_be_written_leaves_the_branch_where_the_reset_left_it() {
		// the disk is full when git gets to stage again what was staged, before the branch goes back for what the
		// reset left alone, and after it for what was staged as the commit has it
		for command in ["reset --quiet --pathspec", "read-tree -m -u"] {
			let sandbox = Sandbox::with_program(&format!(
				concat!(
					"case \"$*\" in '{}'*)\n",
					"\t[ -e \"$(dirname \"$0\")/full\" ] || exec git \"$@\"\n",
					"\techo 'fatal: unable to write new index file' >&2\n",
					"\texit 128;;\n",
					"esac\n",
					"exec git \"$@\"",
				),
				command
			));
			let (folder, [first, ..]) = sandbox.with_three_commits("full disk");
			fs::write(folder.join("file"), b"1\n").expect("written");
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, false);
			let left = sandbox.snapshot(&folder);
			let full = sandbox.root().join("full");
			fs::write(&full, b"").expect("written");
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{command}: {refused:?}");
			fs::remove_file(&full).expect("removed");
			assert_eq!(sandbox.snapshot(&folder), left, "{command}");
			// and once there is room again, the way back is still there
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{command}");
			assert_eq!(sandbox.snapshot(&folder), start, "{command}");
		}
	}

	#[test]
	fn put_reset_back_test_commit_or_branch_that_changed_since_stops_the_undo() {
		for keeps_changes in WAYS {
			// a commit that was made since, and another branch at the same commit and with the same files
			let changes: [&[&'static str]; 2] =
				[&["commit", "--quiet", "--allow-empty", "--message=since"], &["checkout", "--quiet", "-b", "elsewhere"]];
			for change in changes {
				let sandbox = Sandbox::new();
				let (folder, [first, ..]) = sandbox.with_three_commits("since");
				sandbox.with_work_on_top(&folder);
				sandbox.resets(&folder, &first, keeps_changes);
				sandbox.git(&folder, change);
				let since = (sandbox.snapshot(&folder), sandbox.text(&folder, &["for-each-ref", "refs/heads"]));
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::stale(&first), "{keeps_changes} {change:?}");
				let now = (sandbox.snapshot(&folder), sandbox.text(&folder, &["for-each-ref", "refs/heads"]));
				assert_eq!(now, since, "{keeps_changes} {change:?}");
			}
		}
	}

	#[test]
	fn put_reset_back_test_what_was_staged_or_written_since_is_not_written_over() {
		for stages in [true, false] {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("since");
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, false);
			// something staged since, or an edit of a file that the way back writes
			fs::write(folder.join("file"), b"written since\n").expect("written");
			if stages {
				sandbox.git(&folder, &["add", "file"]);
			}
			let since = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), since, "{stages}: {refused:?}");
			if stages {
				assert_eq!(refused, Sandbox::stale(&first));
				continue;
			}
			// git says which file is in the way, and once it is as git wrote it, the undo works
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			fs::write(folder.join("file"), b"1\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first));
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn put_reset_back_test_file_that_appeared_where_one_comes_back_is_not_written_over() {
		for ignored in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("appeared since");
			sandbox.with_work_on_top(&folder);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, false);
			// the reset took the file away, and something else has its name now
			fs::write(folder.join("second"), b"made since\n").expect("written");
			if ignored {
				Sandbox::ignoring(&folder, "second\n");
			}
			let since = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Action::Undo(None));
			match ignored {
				true => assert_eq!(refused, Err(GitError::IgnoredInTheWay(PathBuf::from("second")))),
				false => assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}"),
			}
			assert_eq!(sandbox.snapshot(&folder), since, "{ignored}");
			// and once it is out of the way, everything comes back
			fs::remove_file(folder.join("second")).expect("removed");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "{ignored}");
			assert_eq!(sandbox.snapshot(&folder), start, "{ignored}");
		}
	}

	#[test]
	fn put_reset_back_test_what_the_reset_never_touched_may_change_and_stays_as_it_is() {
		// after a reset that left the index alone, something more is staged
		let sandbox = Sandbox::new();
		let (folder, [first, _, third]) = sandbox.with_three_commits("staged since");
		sandbox.with_work_on_top(&folder);
		sandbox.resets(&folder, &first, true);
		sandbox.git(&folder, &["add", "notes"]);
		let since = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first));
		let back = sandbox.snapshot(&folder);
		assert_eq!((back.head.trim_end(), &back.index, &back.files), (third.as_str(), &since.index, &since.files));
		// after a reset that left a file with changes alone, more is written into it
		let (folder, [first, ..]) = sandbox.with_three_commits("written since");
		sandbox.with_work_on_top(&folder);
		let mut start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &first, false);
		fs::write(folder.join("untouched"), b"written since\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first));
		start.files.insert(PathBuf::from("untouched"), b"written since\n mode 100644".to_vec());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reset_test_git_that_stops_before_it_moves_the_branch_leaves_nothing_that_undo_does_not_put_back() {
		// another git that died has left its lock on the branch, or a hook says no to every move of a branch
		let refuses = concat!(
			"[ \"$1\" = prepared ] || exit 0\n",
			"while read -r old new name; do\n",
			"\tcase \"$name\" in HEAD | refs/heads/*) exit 1 ;; esac\n",
			"done",
		);
		for hook in [None, Some(refuses)] {
			for keeps_changes in WAYS {
				let sandbox = Sandbox::new();
				let (folder, [first, ..]) = sandbox.with_three_commits("stopped");
				// something that is staged as the commit has it, too
				fs::write(folder.join("file"), b"1\n").expect("written");
				sandbox.with_work_on_top(&folder);
				let start = sandbox.snapshot(&folder);
				match hook {
					Some(script) => Sandbox::with_hook(&folder, "reference-transaction", script),
					None => fs::write(folder.join(".git/refs/heads/main.lock"), b"").expect("a lock"),
				}
				let reset = sandbox.apply(&folder, Sandbox::reset_to(&first, keeps_changes));
				assert!(matches!(reset, Err(GitError::Refused(_))), "{hook:?} {keeps_changes}: {reset:?}");
				// and what stopped git is still there when i ask for the way back
				let undone = sandbox.apply(&folder, Action::Undo(None));
				let expected = match keeps_changes {
					true => Ok(Done::NothingToUndo),
					false => Sandbox::taken_back(&first),
				};
				assert_eq!(undone, expected, "{hook:?} {keeps_changes}");
				assert_eq!(sandbox.snapshot(&folder), start, "{hook:?} {keeps_changes}");
			}
		}
	}

	#[test]
	fn reset_test_app_killed_before_or_after_git_ran_is_dropped_or_reported_and_never_guessed() {
		for keeps_changes in WAYS {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("killed");
			sandbox.with_work_on_top(&folder);
			let repository = sandbox.open(&folder);
			let journal = Journal::new(&folder.join(".git"));
			let start = sandbox.snapshot(&folder);
			let before = match keeps_changes {
				true => smol::block_on(repository.head()),
				false => smol::block_on(repository.leaving(Some(&first))),
			}
			.expect("a state");
			// the app is killed before git did anything, which leaves an entry and no change
			journal.begin(Kind::Reset, String::from("Reset"), before.clone()).expect("written");
			// one that writes files can have been stopped among them, and nothing tells my changes from its own
			let answer = match keeps_changes {
				true => Ok(Done::never_happened("Reset")),
				false => Err(GitError::UndoInterrupted(String::from("Reset"))),
			};
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), answer, "{keeps_changes}");
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps_changes}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{keeps_changes}");
			// the app is killed after git was done, which leaves an entry that doesn't say what happened
			journal.begin(Kind::Reset, String::from("Reset"), before).expect("written");
			let way = if keeps_changes { "--soft" } else { "--keep" };
			sandbox.git(&folder, &["reset", "--quiet", way, "HEAD~2"]);
			let left = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoInterrupted(String::from("Reset"))),
				"{keeps_changes}"
			);
			assert_eq!(sandbox.snapshot(&folder), left, "{keeps_changes}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{keeps_changes}");
		}
	}

	#[test]
	fn reset_test_hooks_that_fail_after_git_wrote_are_run_and_make_nothing_a_failure() {
		let sandbox = Sandbox::new();
		let (folder, [first, ..]) = sandbox.with_three_commits("hooks");
		sandbox.with_work_on_top(&folder);
		let ran = sandbox.root().join("ran");
		let script = format!("echo ran >> '{}'; exit 2", ran.display());
		for hook in ["post-checkout", "post-index-change"] {
			Sandbox::with_hook(&folder, hook, &script);
		}
		let start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &first, false);
		assert!(ran.exists(), "no hook ran");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reset_test_program_that_a_file_of_the_commit_names_does_not_run_before_i_allowed_it() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let harmless = "[core]\n\tautocrlf = false\n";
		let folder = sandbox.committed(
			"read in",
			&[(".gitattributes", b"other filter=new\n"), ("shared", harmless.as_bytes()), ("other", b"1\n")],
		);
		// the settings of the repository read a file of the working copy in, which names a program in the
		// commit that the branch is reset to, and none as it is now
		let naming = format!("{harmless}[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		sandbox.commit(&folder, "shared", &naming);
		let named = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		fs::write(folder.join("other"), b"2\n").expect("written");
		assert!(!ran.exists(), "the test itself ran the program");
		sandbox.resets(&folder, &named, false);
		assert!(!ran.exists(), "the program ran");
		// every further action asks about the program first, the way back among them
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::NamesPrograms(_))), "{undone:?}");
		assert!(!ran.exists(), "the program ran");
		assert!(matches!(sandbox.undoable(&folder), Ok(Some(_))));
	}

	#[test]
	fn put_reset_back_test_bytes_that_git_would_write_differently_come_back_as_they_were() {
		// every line ends the way windows ends it, which git keeps as plain line feeds and writes back as such, in
		// a file that holds no change to git and that the reset writes all the same
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("bytes", &[(".gitattributes", b"file text=auto\n"), ("file", b"1\n")]);
		let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "one\ntwo\n");
		fs::write(folder.join("file"), b"one\r\ntwo\r\n").expect("written");
		let reset = Sandbox::reset_to(&first, false);
		sandbox.goes_over_and_back(&folder, reset, &["file"], &[]);
	}

	#[test]
	fn put_reset_back_test_edit_that_git_does_not_see_in_a_file_that_the_reset_wrote_stays() {
		// a file that both commits have, and one that only the commit has which the branch was reset to
		for (file, edited) in [("file", &b"3\r\n"[..]), ("second", b"arrived\r\n")] {
			let sandbox = Sandbox::new();
			let (folder, [_, _, third]) = sandbox.with_three_commits("quiet edit");
			fs::write(folder.join(".git/info/attributes"), "* text=auto\n").expect("written");
			sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~2"]);
			sandbox.resets(&folder, &third, false);
			// the line ends of windows, which git takes for the plain ones that it keeps, so no change shows
			fs::write(folder.join(file), edited).expect("written");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{file}");
			let since = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::HiddenInTheWay(PathBuf::from(file))),
				"{file}"
			);
			assert_eq!(sandbox.snapshot(&folder), since, "{file}");
		}
	}

	#[test]
	fn put_reset_back_test_bytes_come_back_where_a_change_of_mine_decides_how_git_reads_the_file() {
		// git reads a file again that is as young as the index or younger, and goes by its size and times where the
		// index is younger, so the clock decides whether git sees what my rule makes of the file
		// the index gets its time by hand after every command from the reset on, so that both come up
		for (reads_again, time) in [(true, "200101010000"), (false, "203001010000")] {
			let sandbox = Sandbox::with_program(
				"git \"$@\"\nexit=$?\nif [ -e ../time ]; then touch -t \"$(cat ../time)\" .git/index; fi\nexit $exit",
			);
			// a filter keeps the output of a run out of the repository, and i have just turned it on for the file
			sandbox.with_my_config("[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n");
			let folder = sandbox.committed("attributes", &[(".gitattributes", b"file text eol=crlf\n"), ("file", b"1\n")]);
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.commit(&folder, "file", "code\noutput\n");
			let mine = b"file filter=without-output\n";
			fs::write(folder.join(".gitattributes"), mine).expect("written");
			fs::write(folder.join("file"), b"code\noutput of a run\n").expect("written");
			assert_eq!(
				sandbox.text(&folder, &["status", "--porcelain"]),
				" M .gitattributes",
				"the test needs a file that git takes for unchanged"
			);
			let start = sandbox.snapshot(&folder);
			fs::write(sandbox.root().join("time"), time).expect("written");
			let reset = sandbox.apply(&folder, Sandbox::reset_to(&first, false));
			assert!(matches!(reset, Ok(Done::WroteOver { .. })), "{reset:?}");
			if reads_again {
				// by my rule the file that git has just written looks changed, and git writes over no such file
				let left = sandbox.snapshot(&folder);
				let refused = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
				assert_eq!(sandbox.snapshot(&folder), left);
				// and once my change is out of the way, the undo works
				let theirs = b"file text eol=crlf\n";
				fs::write(folder.join(".gitattributes"), theirs).expect("written");
			}
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first), "reads again: {reads_again}");
			// down to the bytes that no commit holds
			fs::write(folder.join(".gitattributes"), mine).expect("written");
			assert_eq!(sandbox.snapshot(&folder), start, "reads again: {reads_again}");
		}
	}

	#[test]
	fn reset_test_file_that_i_took_out_of_the_index_and_kept_is_not_taken_away() {
		let sandbox = Sandbox::new();
		let (folder, [first, ..]) = sandbox.with_three_commits("kept on disk");
		// the commit has no file of that name, and git knows of no file here that it could take away
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "second"]);
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::reset_to(&first, false));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn reset_test_file_that_was_only_written_anew_does_not_stand_in_the_way() {
		let sandbox = Sandbox::new();
		let (folder, [first, ..]) = sandbox.with_three_commits("written anew");
		sandbox.touch(&folder.join("file"));
		sandbox.touch(&folder.join("second"));
		let start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &first, false);
		sandbox.touch(&folder.join("file"));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Sandbox::taken_back(&first));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn move_branch_back_test_commit_made_meanwhile_stays_on_the_branch() {
		let sandbox = Sandbox::new();
		let (folder, [first, _, third]) = sandbox.with_three_commits("meanwhile");
		sandbox.resets(&folder, &first, true);
		sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=since"]);
		let since = sandbox.snapshot(&folder);
		// the undo still believes that the branch is at the commit that the reset left
		let repository = sandbox.open(&folder);
		let (branch, before) = (Some(b"refs/heads/main".to_vec()), Some(third));
		let moved = repository.move_branch_back(&branch, &before, &first, "a test");
		assert!(matches!(smol::block_on(moved), Err(GitError::Refused(_))));
		assert_eq!(sandbox.snapshot(&folder), since);
	}

	#[test]
	fn reset_test_file_whose_staged_name_differs_in_its_letters_alone_keeps_what_it_holds() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("File", b"committed\n")]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let reset = sandbox.apply(&folder, Sandbox::reset_to("HEAD", false));
		assert_eq!(fs::read(folder.join("file")).expect("on disk"), b"changed\n", "{reset:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{reset:?} {undone:?}");
	}

	#[test]
	fn reset_test_file_in_the_place_of_a_submodule_that_is_only_staged_is_not_written_over() {
		// the commit that the branch goes to has a file under the name, or a submodule at another commit
		for brings_a_file in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("staged and swapped", &[("untouched", b"1\n")]);
			let inner = folder.join("inner");
			if brings_a_file {
				sandbox.commit(&folder, "inner", "a plain file\n");
			} else {
				sandbox.nested(&folder, "inner");
				sandbox.git(&folder, &["add", "inner"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
				fs::rename(&inner, sandbox.root().join("first")).expect("moved");
			}
			let target = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
			// a submodule is staged as new, and then a file with work in it takes the place of its folder
			fs::remove_dir(&inner).ok();
			sandbox.nested(&folder, "inner");
			sandbox.commit(&inner, "file", "second\n");
			sandbox.git(&folder, &["add", "inner"]);
			fs::rename(&inner, sandbox.root().join("second")).expect("moved");
			fs::write(&inner, b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let reset = sandbox.apply(&folder, Sandbox::reset_to(&target, false));
			if sandbox.snapshot(&folder) != start {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(sandbox.snapshot(&folder), start, "{brings_a_file}: {reset:?} {undone:?}");
			}
		}
	}

	#[test]
	fn reset_risk_test_commits_that_leave_the_branch_decide_and_not_the_way_of_a_rebase() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("risks");
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.commit(&folder, "file", "3\n");
		let risk = |to: &str| smol::block_on(sandbox.open(&folder).reset_risk(OsStr::new(to)));
		// a rebase onto a commit of the same line does nothing, while a reset takes commits off
		assert_eq!(risk("HEAD~1"), Ok(Risk::NeverPushed));
		sandbox.git(&folder, &["push", "--quiet", "origin", "HEAD~1:refs/heads/topic"]);
		assert_eq!(risk("HEAD~1"), Ok(Risk::NeverPushed));
		assert_eq!(risk("HEAD~2"), Ok(Risk::Pushed));
		assert_eq!(risk("HEAD"), Ok(Risk::NeverPushed));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		assert_eq!(risk("topic"), Ok(Risk::NeverPushed));
		sandbox.commit(&folder, "untouched", "2\n");
		assert_eq!(risk("HEAD~1"), Ok(Risk::Main));
		assert_eq!(risk("no such thing"), Err(GitError::NoSuchCommit));
	}

	#[test]
	fn reset_test_commits_that_were_pushed_since_the_question_stay() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("since the question");
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "2\n");
		let reset = |asked| Action::Reset { to: OsString::from("HEAD~1"), keeps_changes: true, asked };
		sandbox.git(&folder, &["push", "--quiet", "origin", "topic"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, reset(Risk::NeverPushed)), Err(GitError::ResetsAnother));
		assert_eq!(sandbox.snapshot(&folder), start);
		let done = sandbox.apply(&folder, reset(Risk::Pushed));
		assert!(matches!(done, Ok(Done::Reset(_))), "{done:?}");
	}

	#[test]
	fn undo_test_undo_of_a_reset_with_something_staged_that_was_killed_at_any_command_can_go_on() {
		// a git that never answers anymore after so many commands that can write, which is when the app is killed
		let dies = r#"here="${0%/*}"
if [ -e "$here/dead" ]; then exec sleep 20; fi
[ -e "$here/left" ] || exec git "$@"
git "$@"
exit=$?
case " $* " in
*' commit-tree '*|*' update-ref '*|*' switch '*|*' reset '*|*' read-tree '*|*' update-index '*)
	read -r left < "$here/left"
	if [ "$left" -le 1 ]; then : > "$here/dead"; exec sleep 20; fi
	echo $((left - 1)) > "$here/left";;
esac
exit $exit"#;
		let mut lost = Vec::new();
		for count in 1..20 {
			let sandbox = Sandbox::with_program(dies);
			let (folder, [first, ..]) = sandbox.with_three_commits("killed");
			fs::write(folder.join("untouched"), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "untouched"]);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, false);
			let left = sandbox.root().join("left");
			fs::write(&left, format!("{count}\n")).expect("written");
			let killed = sandbox.is_cut_off(&folder, Action::Undo(None));
			fs::remove_file(&left).expect("removed");
			if !killed {
				assert_eq!(sandbox.snapshot(&folder), start);
				assert_eq!(lost, [], "killed after so many commands, and what undo said then");
				return;
			}
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let is_back = sandbox.snapshot(&folder) == start;
			if !is_back && sandbox.undoable(&folder) == Ok(None) {
				lost.push((count, undone));
			}
		}
		panic!("the undo never came to its end");
	}

	#[test]
	fn put_reset_back_test_staged_again_by_hand_goes_on_only_where_nothing_else_was_staged() {
		for also in [None, Some("beside"), Some("untouched")] {
			let sandbox = Sandbox::new();
			let (folder, [first, ..]) = sandbox.with_three_commits("again");
			fs::write(folder.join("untouched"), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "untouched"]);
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &first, false);
			if let Some(also) = also {
				fs::write(folder.join(also), b"since\n").expect("written");
			}
			sandbox.git(&folder, &["add", "--all"]);
			let since = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let (expected, left) = match also {
				None => (Sandbox::taken_back(&first), start),
				Some(_) => (Sandbox::stale(&first), since),
			};
			assert_eq!(undone, expected, "{also:?}");
			assert_eq!(sandbox.snapshot(&folder), left, "{also:?}");
		}
	}

	#[test]
	fn put_reset_back_test_staged_name_that_is_a_file_here_and_a_folder_there_is_back() {
		// what main, the commit to reset to and the index have at the name, where nothing is an empty name
		for [mine, theirs, staged] in [
			["", "name", "name/one"],
			["", "name/one", "name"],
			["name", "", "name/one"],
			["name/one", "", "name"],
			["name", "name/one", "name/one"],
			["name", "name/one", "name/two"],
			["name/one", "name", "name/two"],
		] {
			let shape = format!("{mine:?} {theirs:?} {staged:?}");
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("swapped", &[("beside", b"1\n")]);
			let put = |name: &str, content: &str| {
				let at = folder.join("name");
				if at.is_dir() {
					fs::remove_dir_all(&at).expect("removed");
				} else if at.is_file() {
					fs::remove_file(&at).expect("removed");
				}
				if name.contains('/') {
					fs::create_dir(&at).expect("a folder");
				}
				if !name.is_empty() {
					fs::write(folder.join(name), content).expect("written");
				}
				sandbox.git(&folder, &["add", "--all"]);
			};
			let commit = ["commit", "--quiet", "--allow-empty", "--message=name"];
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			put(theirs, "theirs\n");
			sandbox.git(&folder, &commit);
			let topic = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			put(mine, "mine\n");
			sandbox.git(&folder, &commit);
			fs::write(folder.join("beside"), "staged\n").expect("written");
			put(staged, "nowhere else\n");
			fs::write(folder.join("beside"), "staged\nand more\n").expect("written");
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &topic, false);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Sandbox::taken_back(&topic), "{shape}");
			assert_eq!(sandbox.snapshot(&folder), start, "{shape}");
		}
	}

	#[test]
	fn put_reset_back_test_file_of_mine_in_the_place_of_a_staged_folder_stays_until_it_is_gone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("in the way", &[("beside", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "name", "theirs\n");
		let topic = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/one"), "nowhere else\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &topic, false);
		fs::write(folder.join("name"), "typed since\n").expect("written");
		let since = sandbox.snapshot(&folder);
		assert!(sandbox.apply(&folder, Action::Undo(None)).is_err());
		assert_eq!(sandbox.snapshot(&folder), since);
		fs::write(folder.join("name"), "theirs\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Sandbox::taken_back(&topic));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_swapped_back_test_undo_that_stopped_after_any_step_can_be_tried_again() {
		// killed after each of its commands, and refused by a branch that another git has locked
		for stopped_at in ["reset --quiet --pathspec", "read-tree -m -u", "update-ref -m", "a lock"] {
			let sandbox = Sandbox::with_program(&format!(
				"case \"$*\" in *'{stopped_at}'*) if [ -e ../armed ]; then rm ../armed; git \"$@\"; : > ../dead; exec sleep 20; fi;; esac\nexec git \"$@\""
			));
			let folder = sandbox.committed("stopped", &[("beside", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "name", "theirs\n");
			let topic = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			fs::create_dir(folder.join("name")).expect("a folder");
			fs::write(folder.join("name/one"), "nowhere else\n").expect("written");
			fs::write(folder.join("beside"), "staged\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			fs::write(folder.join("beside"), "staged\nand more\n").expect("written");
			let start = sandbox.snapshot(&folder);
			sandbox.resets(&folder, &topic, false);
			if stopped_at == "a lock" {
				let lock = folder.join(".git/refs/heads/main.lock");
				fs::write(&lock, "").expect("locked");
				let left = sandbox.snapshot(&folder);
				assert!(sandbox.apply(&folder, Action::Undo(None)).is_err());
				assert_eq!(sandbox.snapshot(&folder), left, "the refused undo left a mix");
				fs::remove_file(&lock).expect("unlocked");
			} else {
				fs::write(sandbox.root().join("armed"), "").expect("armed");
				sandbox.cut_off(&folder, Action::Undo(None));
			}
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Sandbox::taken_back(&topic), "{stopped_at}");
			assert_eq!(sandbox.snapshot(&folder), start, "{stopped_at}");
		}
	}

	#[test]
	fn put_swapped_back_test_refusal_whose_first_step_forward_fails_writes_over_nothing() {
		// the branch doesn't move, and another git has the index right after that
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *'gooey: undo reset'*) if [ -e ../armed ]; then mv ../armed ../refused; exit 1; fi;; *'reset --quiet --pathspec'*) if [ -e ../refused ]; then rm ../refused; exit 1; fi;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("stopped", &[("beside", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "name", "theirs\n");
		let topic = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/one"), "nowhere else\n").expect("written");
		fs::write(folder.join("beside"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		sandbox.resets(&folder, &topic, false);
		fs::write(sandbox.root().join("armed"), "").expect("armed");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(refused.is_err(), "{refused:?}");
		assert!(!sandbox.root().join("refused").exists(), "nothing failed");
		assert_eq!(Sandbox::read(&folder, "beside"), "staged\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Sandbox::taken_back(&topic));
		assert_eq!(sandbox.snapshot(&folder), start);
	}
}
