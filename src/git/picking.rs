use {
	super::{Commit, Done, GitError, Repository},
	crate::{
		command::{Effect, Invocation},
		undo::{JournalError, Kind, Own, State},
	},
	serde::{Deserialize, Serialize},
	std::ffi::{OsStr, OsString},
};

/// where the changes of a picked or reverted commit land
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lands {
	/// in a new commit for each
	Committed,
	/// in the index and the files, for me to commit
	Staged,
}

/// the two ways to bring the changes of a commit here again
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Replay {
	Pick,
	Revert,
}

impl Repository {
	/// applies the changes of some commits on top of what is checked out, in the order given
	pub(super) async fn cherry_pick(&self, commits: &[OsString], lands: Lands) -> Result<Done, GitError> {
		let title = match commits {
			[_] => String::from("Cherry-pick 1 commit"),
			_ => format!("Cherry-pick {} commits", commits.len()),
		};
		let picked = self.replay(Replay::Pick, title, commits, lands).await?;
		Ok(picked.map_or(Done::Quietly, Done::Picked))
	}

	/// takes the changes of a commit back with changes that do the opposite
	pub(super) async fn revert(&self, commit: &OsStr, lands: Lands) -> Result<Done, GitError> {
		// git shortens hashes for people, and a part of what it was given is enough to tell the entries apart
		let title = format!("Revert {}", Commit::short(&commit.to_string_lossy()));
		let had_a_list = self.has("sequencer")?;
		let reverted = self.replay(Replay::Revert, title, &[commit.to_owned()], lands).await;
		// a list whose one revert could not start says that something is going on, where nothing is
		// whatever becomes of the list, the refusal of the revert is the answer
		if reverted.is_err()
			&& !had_a_list
			&& matches!(self.has("sequencer"), Ok(true))
			&& matches!(self.concludes_something().await, Ok(false))
		{
			let end = Invocation::git(Effect::Writes, &self.folder, &["revert", "--quit"]);
			self.succeed(end).await.ok();
		}
		let reverted = reverted?;
		if lands == Lands::Staged {
			// git leaves a revert without a commit as one that is still going on, which would make my next
			// commit its end and stand in the way of an undo, while nothing is left to do but to commit
			// only the mark of this revert goes, where git's own way to end it would end everything else too
			let end = Invocation::git(Effect::Writes, &self.folder, &["update-ref", "--no-deref", "-d"]);
			self.succeed(end.operand("REVERT_HEAD")?).await?;
		}
		Ok(reverted.map_or(Done::Quietly, Done::Reverted))
	}

	/// runs a pick or a revert of some commits, which are asked for by their hashes, so that no word of mine is
	/// read as something else than a commit
	async fn replay(
		&self,
		way: Replay,
		title: String,
		commits: &[OsString],
		lands: Lands,
	) -> Result<Option<u64>, GitError> {
		// a merge or a pick that waits for its end would get these changes mixed into it, or lose its place
		if self.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		let options: &[&'static str] = match way {
			// a commit whose change is here already is left out, and one that never held a change is taken as it
			// is, where git would stop for either and wait for a word about it
			// my settings can name another way to merge for a pick, which writes other files than the look ahead
			// saw, or none, while a revert is always merged the one way
			Replay::Pick => &["cherry-pick", "--no-edit", "--allow-empty", "--empty=drop", "--strategy=ort"],
			Replay::Revert => &["revert", "--no-edit"],
		};
		let without_commit: &[&'static str] = match lands {
			Lands::Committed => &[],
			Lands::Staged => &["--no-commit"],
		};
		let mut hashes = Vec::with_capacity(commits.len());
		for commit in commits {
			hashes.push(self.resolved(commit).await?);
		}
		let State::Head { commit, index, .. } = self.checked_out().await? else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// before the first commit, what is checked out is the tree without files
		let head = match &commit {
			Some(commit) => self.tree_of(commit).await?,
			None => self.empty_tree().await?,
		};
		// changes that are not committed are merged into what is staged
		let start = match (lands, index) {
			(Lands::Staged, Some(index)) => index,
			_ => head.clone(),
		};
		// and where that stops in a conflict, nobody could tell what was staged from what arrived, and git has no
		// way back that keeps what was staged
		let (trees, stops) = self.trial_replay(way, &hashes, &start).await?;
		if stops && start != head {
			return Err(GitError::ConflictWithStaged);
		}
		let trees = trees.iter().map(String::as_str).collect::<Vec<_>>();
		let mut replay = Invocation::git(Effect::Writes, &self.folder, &[options, without_commit].concat());
		// git writes down that a revert was only to stage nowhere but next to a list of commits, and without it
		// nobody could tell after a conflict that no commit was asked for
		// two names make a list, also where they are the same commit, which git then reverts once
		if (way, lands) == (Replay::Revert, Lands::Staged) && !self.has("sequencer")? {
			for hash in &hashes {
				replay = replay.operand(hash)?;
			}
		}
		for hash in hashes {
			replay = replay.operand(hash)?;
		}
		// a repository without a commit has nothing to go back to, and so no entry that could keep a copy
		if commit.is_none() {
			for tree in trees {
				self.overlooks_nothing(&start, tree).await?;
			}
			return self.move_files(replay).await.map(|_| None);
		}
		let before = self.leaving_for(&start, &trees).await?;
		let own = match (lands, trees.last()) {
			(Lands::Staged, Some(tree)) => {
				Some(Own::Staging { tree: String::from(*tree), files: self.written_on_the_way(&start, &trees).await? })
			}
			_ => None,
		};
		self.change_with(Kind::Moved, title, before, own, self.succeed(replay)).await
	}

	/// the trees that picks or reverts make on their way, on top of a tree, and whether they would stop
	/// each step is a merge of the commit with what is here, seen from the other side of the change, and each step
	/// writes its files, also one that the next step takes away again
	/// a step that stops in a conflict does not end the look, because the steps after it are made once the
	/// conflict is solved, by a command in a terminal that asks about nothing
	pub(super) async fn trial_replay(
		&self,
		way: Replay,
		hashes: &[String],
		start: &str,
	) -> Result<(Vec<String>, bool), GitError> {
		let empty = self.empty_tree().await?;
		let mut trees = Vec::<String>::with_capacity(hashes.len());
		let mut stops = false;
		let trial = self.trial().await?;
		for hash in hashes {
			// the first commit of a history changed nothing but added everything
			let parent = self.commit_of(format!("{hash}^").as_bytes()).await?.unwrap_or_else(|| empty.clone());
			let (from, to) = match way {
				Replay::Pick => (parent, hash.clone()),
				Replay::Revert => (hash.clone(), parent),
			};
			let step =
				trial.clone().option("--merge-base", from).operand(trees.last().map_or(start, String::as_str))?.operand(to)?;
			// where git can't say what a step writes, nobody knows which files it writes over, so nothing is picked,
			// and git's own words say why
			let (tree, is_clean) = self.trial_merge(step).await?;
			// the real command stops here with what it made of the commit in the files, and what it goes on from
			// is whatever becomes of that, which the tree that git names for the conflict stands in for
			stops |= !is_clean;
			trees.push(tree);
		}
		Ok((trees, stops))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Lands,
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, GitError, Hooks, SignOff, Undoable},
			sandbox::Sandbox,
		},
		std::{
			ffi::OsString,
			fs,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// a repository on main with a branch named other that has three commits, each to a file of its own
		fn with_commits_to_pick(&self, name: &str) -> (PathBuf, Vec<OsString>) {
			let folder = self.committed(name, &[("file", b"1\n"), ("untouched", b"1\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			let mut commits = Vec::new();
			for file in ["first", "second", "third"] {
				fs::write(folder.join(file), format!("{file}\n")).expect("the file is written");
				self.git(&folder, &["add", "--all"]);
				let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet"]);
				assert!(self.run(commit.option("--message", format!("add {file}"))).succeeded());
				commits.push(OsString::from(self.text(&folder, &["rev-parse", "HEAD"])));
			}
			self.git(&folder, &["checkout", "--quiet", "main"]);
			(folder, commits)
		}

		fn messages(&self, folder: &Path) -> String {
			self.text(folder, &["log", "--format=%s"])
		}
	}

	#[test]
	fn cherry_pick_test_commits_arrive_in_the_order_given_and_one_undo_takes_them_all_back() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("pick");
		fs::write(folder.join("untouched"), b"changed and not staged\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let picked = sandbox.apply(&folder, Action::CherryPick(vec![commits[0].clone()], Lands::Committed));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		assert_eq!(sandbox.messages(&folder), "add first\nstart");
		assert_eq!(fs::read(folder.join("first")).expect("arrived"), b"first\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Cherry-pick 1 commit"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// the third before the second, as i asked
		let both = vec![commits[2].clone(), commits[1].clone()];
		let picked = sandbox.apply(&folder, Action::CherryPick(both, Lands::Committed));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		assert_eq!(sandbox.messages(&folder), "add second\nadd third\nstart");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Cherry-pick 2 commits"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn cherry_pick_test_changes_that_are_only_staged_leave_my_own_staged_changes_as_they_were() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("staged");
		fs::write(folder.join("untouched"), b"staged by me\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("untouched"), b"changed again\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let picked = sandbox.apply(&folder, Action::CherryPick(commits[..2].to_vec(), Lands::Staged));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		assert_eq!(sandbox.messages(&folder), "start", "no commit was made");
		assert_eq!(sandbox.staged(&folder, "first"), b"first\n");
		assert_eq!(sandbox.staged(&folder, "second"), b"second\n");
		assert_eq!(sandbox.staged(&folder, "untouched"), b"staged by me\n");
		assert!(!folder.join(".git/CHERRY_PICK_HEAD").exists(), "nothing is left to end");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Cherry-pick 2 commits"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn cherry_pick_test_conflict_is_said_in_the_words_of_git_and_an_undo_waits_for_its_end() {
		let sandbox = Sandbox::new();
		let (folder, mut commits) = sandbox.with_commits_to_pick("conflict");
		// a commit on the other branch that changes the line i change too
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		commits.push(OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"])));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		let start = sandbox.snapshot(&folder);
		// alone, the commit in conflict moves nothing, and there is nothing to undo
		let refused = sandbox.apply(&folder, Action::CherryPick(vec![commits[3].clone()], Lands::Committed));
		let refused = refused.expect_err("both changed the same line");
		assert!(refused.to_string().to_lowercase().contains("conflict"), "{refused}");
		assert!(folder.join(".git/CHERRY_PICK_HEAD").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		sandbox.git(&folder, &["cherry-pick", "--abort"]);
		assert_eq!(sandbox.snapshot(&folder), start);
		// after a commit that went through, the pick is still going on, and undo must not pull the ground from under it
		let two = vec![commits[0].clone(), commits[3].clone()];
		assert!(sandbox.apply(&folder, Action::CherryPick(two, Lands::Committed)).is_err());
		assert_eq!(sandbox.messages(&folder), "add first\ncommit\nstart");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress));
		assert_eq!(sandbox.messages(&folder), "add first\ncommit\nstart");
		// aborted in a terminal, everything is as before, which counts as undone, and nothing is left that an undo
		// could take back wrongly
		sandbox.git(&folder, &["cherry-pick", "--abort"]);
		assert_eq!(sandbox.snapshot(&folder), start);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Cherry-pick 2 commits"))));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn cherry_pick_test_ignored_file_of_mine_comes_back_with_an_undo() {
		for lands in [Lands::Committed, Lands::Staged] {
			let sandbox = Sandbox::new();
			let (folder, commits) = sandbox.with_commits_to_pick("ignored");
			Sandbox::ignoring(&folder, "second\n");
			fs::write(folder.join("second"), b"nowhere else\n").expect("the file is written");
			let action = Action::CherryPick(commits, lands);
			sandbox.goes_over_and_back(&folder, action, &["second"], &[]);
		}
	}

	#[test]
	fn cherry_pick_test_ignored_file_of_mine_comes_back_after_a_conflict_was_aborted() {
		let sandbox = Sandbox::new();
		let (folder, mut commits) = sandbox.with_commits_to_pick("after a conflict");
		// a commit on the other branch that changes the line i change too
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		commits.push(OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"])));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		Sandbox::ignoring(&folder, "second\n");
		fs::write(folder.join("second"), b"nowhere else\n").expect("the file is written");
		let abort = ["cherry-pick", "--abort"];
		// the commit that brings the file goes first, and git stops at the one after it
		let both = vec![commits[1].clone(), commits[3].clone()];
		let action = Action::CherryPick(both, Lands::Committed);
		sandbox.goes_over_and_back(&folder, action, &["second"], &abort);
		// where git stops before it gets to the file, an abort leaves nothing to give back, which the undo says
		let start = sandbox.snapshot(&folder);
		let both = vec![commits[3].clone(), commits[1].clone()];
		let picked = sandbox.apply(&folder, Action::CherryPick(both, Lands::Committed));
		assert!(matches!(picked, Err(GitError::Refused(_))), "{picked:?}");
		sandbox.git(&folder, &abort);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::NothingLeft {
				title: String::from("Cherry-pick 2 commits"),
				has_happened: true,
				next: Undoable::default(),
			})
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn cherry_pick_test_ignored_file_comes_back_where_git_moves_a_new_file_into_a_folder_that_i_renamed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("renamed folder");
		fs::create_dir(folder.join("old")).expect("a folder");
		fs::write(folder.join("old/second"), "a second file\n").expect("the file is written");
		sandbox.commit(&folder, "old/first", "the first file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "old/secrets.env", "committed there\n");
		let theirs = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["mv", "old", "new"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
		// the commit adds a file to the old folder, and git puts it where that folder went
		Sandbox::ignoring(&folder, "secrets.env\n");
		fs::write(folder.join("new/secrets.env"), b"nowhere else\n").expect("the file is written");
		// git leaves its move to me to confirm, as a conflict
		for (lands, ended) in [(Lands::Committed, ["cherry-pick", "--abort"]), (Lands::Staged, ["reset", "--merge"])] {
			let action = Action::CherryPick(vec![theirs.clone()], lands);
			sandbox.goes_over_and_back(&folder, action, &["new/secrets.env"], &ended);
		}
	}

	#[test]
	fn cherry_pick_test_words_that_are_no_commit_pick_nothing_and_end_nothing() {
		let sandbox = Sandbox::new();
		let (folder, mut commits) = sandbox.with_commits_to_pick("names");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		commits.push(OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"])));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		// a pick that stopped, which the words below would end, skip or throw away
		assert!(sandbox.apply(&folder, Action::CherryPick(vec![commits[3].clone()], Lands::Committed)).is_err());
		let stopped = sandbox.snapshot(&folder);
		for word in ["--abort", "--quit", "--skip", "--continue", "-n", "", "-", "nothing of that name", "HEAD~99"] {
			for lands in [Lands::Committed, Lands::Staged] {
				let refused = sandbox.apply(&folder, Action::CherryPick(vec![OsString::from(word)], lands));
				assert!(refused.is_err(), "{word:?}: {refused:?}");
				assert_eq!(sandbox.snapshot(&folder), stopped, "{word:?}");
				assert!(folder.join(".git/CHERRY_PICK_HEAD").exists(), "{word:?}");
				let refused = sandbox.apply(&folder, Action::Revert(OsString::from(word), lands));
				assert!(refused.is_err(), "{word:?}: {refused:?}");
				assert_eq!(sandbox.snapshot(&folder), stopped, "{word:?}");
			}
		}
		assert!(sandbox.apply(&folder, Action::CherryPick(Vec::new(), Lands::Committed)).is_err());
		assert_eq!(sandbox.snapshot(&folder), stopped);
		// and where nothing is going on, the same words are still no commits
		sandbox.git(&folder, &["cherry-pick", "--abort"]);
		let clean = sandbox.snapshot(&folder);
		for word in [
			"--abort",
			"--quit",
			"--skip",
			"--continue",
			"-n",
			"",
			"-",
			"nothing of that name",
			"HEAD~99",
			"main..other",
			"main other",
			"^main",
		] {
			for lands in [Lands::Committed, Lands::Staged] {
				let refused = sandbox.apply(&folder, Action::CherryPick(vec![OsString::from(word)], lands));
				assert!(refused.is_err(), "{word:?}: {refused:?}");
				let refused = sandbox.apply(&folder, Action::Revert(OsString::from(word), lands));
				assert!(refused.is_err(), "{word:?}: {refused:?}");
				assert_eq!(sandbox.snapshot(&folder), clean, "{word:?}");
			}
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn undo_test_words_of_a_change_that_was_only_staged_are_not_offered_for_the_next_commit() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("words");
		for action in [
			Action::CherryPick(vec![commits[0].clone()], Lands::Staged),
			Action::Revert(OsString::from("HEAD"), Lands::Staged),
		] {
			let done = sandbox.apply(&folder, action);
			assert!(folder.join(".git/MERGE_MSG").exists(), "{done:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			assert!(!folder.join(".git/MERGE_MSG").exists(), "{undone:?}");
		}
	}

	#[test]
	fn undo_test_words_that_stay_for_the_next_commit_are_not_called_undone() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("stuck words");
		let action = Action::CherryPick(vec![commits[0].clone()], Lands::Staged);
		let done = sandbox.apply(&folder, action);
		let words = folder.join(".git/MERGE_MSG");
		// nobody can remove a folder as if it were a file
		fs::remove_file(&words).expect("the words of the pick are there");
		fs::create_dir(&words).expect("a new folder");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::FileUnwritable(_))), "{done:?} {undone:?}");
		// everything else is back by now, as after a kill right before the end, and only the words are left
		fs::remove_dir(&words).expect("removed");
		fs::write(&words, "add first\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert!(!words.exists());
	}

	#[test]
	fn undo_test_words_go_too_where_only_an_ignored_file_was_left_to_bring_back() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("ignored");
		Sandbox::ignoring(&folder, "first\n");
		fs::write(folder.join("first"), b"nowhere else\n").expect("written");
		let action = Action::CherryPick(vec![commits[0].clone()], Lands::Staged);
		sandbox.apply(&folder, action).expect("a pick");
		let words = folder.join(".git/MERGE_MSG");
		let kept = fs::read(&words).expect("the words of the pick");
		// where the undo is when the app is killed before it gives the file back
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		fs::write(&words, kept).expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(fs::read(folder.join("first")).expect("the file"), b"nowhere else\n");
		assert!(!words.exists());
	}

	#[test]
	fn undo_test_words_of_a_merge_that_began_since_stay() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("began since");
		let action = Action::CherryPick(vec![commits[0].clone()], Lands::Staged);
		sandbox.apply(&folder, action).expect("a pick");
		// a terminal takes the pick back and begins a merge that changes no file
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		let merge = ["merge", "--quiet", "--no-commit", "--strategy=ours", "other"];
		sandbox.git(&folder, &merge);
		let words = folder.join(".git/MERGE_MSG");
		assert!(folder.join(".git/MERGE_HEAD").exists() && words.exists());
		sandbox.apply(&folder, Action::Undo(None)).ok();
		assert!(words.exists());
	}

	#[test]
	fn cherry_pick_test_commit_whose_change_is_here_already_leaves_no_pick_going_on() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("already here");
		assert!(matches!(
			sandbox.apply(&folder, Action::CherryPick(vec![commits[0].clone()], Lands::Committed)),
			Ok(Done::Picked(_))
		));
		let start = sandbox.snapshot(&folder);
		// the same change again has nothing to add, alone and in front of one that has
		for again in [vec![commits[0].clone()], vec![commits[0].clone(), commits[1].clone()]] {
			let picked = sandbox.apply(&folder, Action::CherryPick(again.clone(), Lands::Committed));
			assert!(!folder.join(".git/CHERRY_PICK_HEAD").exists(), "{picked:?}");
			assert!(!folder.join(".git/sequencer").exists(), "{picked:?}");
			if again.len() == 1 {
				assert_eq!(picked, Ok(Done::Quietly));
				assert_eq!(sandbox.snapshot(&folder), start);
			} else {
				assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
				assert_eq!(sandbox.messages(&folder), "add second\nadd first\nstart");
			}
		}
	}

	#[test]
	fn cherry_pick_test_merge_commit_is_refused_and_nothing_moves() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_commits_to_pick("merge");
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "other"]);
		let merge = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "elsewhere", "HEAD~1"]);
		let start = sandbox.snapshot(&folder);
		for lands in [Lands::Committed, Lands::Staged] {
			let refused = sandbox.apply(&folder, Action::CherryPick(vec![merge.clone()], lands));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
			assert!(!folder.join(".git/CHERRY_PICK_HEAD").exists());
			let refused = sandbox.apply(&folder, Action::Revert(merge.clone(), lands));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
			assert!(!folder.join(".git/REVERT_HEAD").exists());
		}
	}

	#[test]
	fn cherry_pick_test_repository_with_long_hashes_and_one_without_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("long hashes");
		fs::create_dir(&folder).expect("a new folder");
		sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
		sandbox.commit(&folder, "file", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "picked", "picked\n");
		let commit = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		assert_eq!(commit.len(), 64);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let start = sandbox.snapshot(&folder);
		let picked = sandbox.apply(&folder, Action::CherryPick(vec![commit.clone()], Lands::Committed));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// a branch without a commit has nothing to go back to, and nothing of it is lost either way
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "fresh"]);
		sandbox.git(&folder, &["rm", "--quiet", "-r", "--cached", "."]);
		fs::remove_file(folder.join("file")).expect("removed");
		let picked = sandbox.apply(&folder, Action::CherryPick(vec![commit], Lands::Committed));
		assert_eq!(picked, Ok(Done::Quietly));
		assert_eq!(fs::read(folder.join("picked")).expect("arrived"), b"picked\n");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn replay_test_merge_or_pick_that_waits_for_its_end_is_left_as_it_is() {
		// a merge whose conflict i have solved and staged, and a pick of two commits that stopped at the first
		for waiting in ["merge", "pick"] {
			let sandbox = Sandbox::new();
			let (folder, commits) = sandbox.with_commits_to_pick("waiting");
			sandbox.git(&folder, &["checkout", "--quiet", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			let theirs = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.commit(&folder, "later", "later\n");
			let later = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "mine\n");
			let mine = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
			let start = Invocation::git(Effect::Writes, &folder, &[if waiting == "merge" { "merge" } else { "cherry-pick" }]);
			let start = if waiting == "merge" {
				start.operand("other")
			} else {
				start.operand(theirs).and_then(|start| start.operand(later))
			};
			assert!(!sandbox.run(start.expect("names")).succeeded(), "{waiting}");
			fs::write(folder.join("file"), b"solved\n").expect("the file is written");
			sandbox.git(&folder, &["add", "file"]);
			let marks = || {
				let marks = ["MERGE_HEAD", "CHERRY_PICK_HEAD", "sequencer"].map(|mark| folder.join(".git").join(mark).exists());
				(marks, sandbox.snapshot(&folder))
			};
			let stopped = marks();
			for lands in [Lands::Committed, Lands::Staged] {
				let reverted = sandbox.apply(&folder, Action::Revert(mine.clone(), lands));
				assert_eq!(reverted, Err(GitError::OperationInProgress), "{waiting} {lands:?}");
				let picked = sandbox.apply(&folder, Action::CherryPick(vec![commits[0].clone()], lands));
				assert_eq!(picked, Err(GitError::OperationInProgress), "{waiting} {lands:?}");
				assert_eq!(marks(), stopped, "{waiting} {lands:?}");
			}
		}
	}

	#[test]
	fn revert_test_changes_that_are_only_staged_end_nothing_but_this_revert() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("sequence");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		let theirs = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		// a pick of three commits in a terminal stops at the first, which i solve and commit by hand, so that only
		// git's list of what is still to pick says that something is going on
		let pick = Invocation::git(Effect::Writes, &folder, &["cherry-pick"]).operand(theirs);
		let pick = pick.and_then(|pick| pick.operand(&commits[0])).and_then(|pick| pick.operand(&commits[1]));
		assert!(!sandbox.run(pick.expect("names")).succeeded());
		fs::write(folder.join("file"), b"solved\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--no-edit"]);
		assert!(folder.join(".git/sequencer").exists(), "the test needs a list of commits that are still to pick");
		let to_pick = fs::read(folder.join(".git/sequencer/todo")).expect("readable");
		let solved = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		let reverted = sandbox.apply(&folder, Action::Revert(solved, Lands::Staged));
		assert!(matches!(reverted, Ok(Done::Reverted(_))), "{reverted:?}");
		// and git's list of what is still to pick is as it was
		assert_eq!(fs::read(folder.join(".git/sequencer/todo")).ok(), Some(to_pick), "{reverted:?}");
		assert!(!folder.join(".git/REVERT_HEAD").exists(), "{reverted:?}");
	}

	#[test]
	fn cherry_pick_test_commit_that_never_held_a_change_is_picked_as_it_is_and_stops_nothing() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("empty");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=empty on purpose"]);
		let empty = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let start = sandbox.snapshot(&folder);
		let picked = sandbox.apply(&folder, Action::CherryPick(vec![empty, commits[0].clone()], Lands::Committed));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		assert!(!folder.join(".git/CHERRY_PICK_HEAD").exists());
		assert_eq!(sandbox.messages(&folder), "add first\nempty on purpose\nstart");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn cherry_pick_test_commit_that_git_can_not_read_stops_the_pick_and_the_abort_goes_back_to_the_start() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("broken");
		// the content of the second commit's file is gone from the repository
		let blob = sandbox.text(&folder, &["rev-parse", "other~1:second"]);
		fs::remove_file(folder.join(".git/objects").join(&blob[..2]).join(&blob[2..])).expect("removed");
		let start = sandbox.snapshot(&folder);
		let picked = sandbox.apply(&folder, Action::CherryPick(commits.clone(), Lands::Committed));
		// git's own word about why not, but never a quiet part of them called done
		assert!(matches!(picked, Err(GitError::Refused(_))), "{picked:?}");
		// git stops where it can't write the file, which is after the commit before it, and waits there
		assert_eq!(sandbox.messages(&folder), "add first\nstart");
		let stopped = sandbox.snapshot(&folder);
		// it lets no undo pull the ground from under the pick, and its own way back is whole
		let refused = sandbox.apply(&folder, Action::Undo(None));
		let refused = refused.expect_err("the pick waits");
		assert!(refused.to_string().contains("while cherry-picking"), "{refused}");
		assert_eq!(sandbox.snapshot(&folder), stopped);
		let shown = sandbox.waiting(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn revert_test_list_that_can_not_be_ended_does_not_hide_why_the_revert_was_refused() {
		let sandbox =
			Sandbox::with_program("case \"$*\" in 'revert --quit') echo 'fatal: no' >&2; exit 128;; esac\nexec git \"$@\"");
		let (folder, _) = sandbox.with_commits_to_pick("no end");
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "other"]);
		let merge = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "elsewhere", "HEAD~1"]);
		let refused = sandbox.apply(&folder, Action::Revert(merge, Lands::Staged));
		let Err(GitError::Refused(refusal)) = &refused else { panic!("git reverts no merge: {refused:?}") };
		let said = String::from_utf8_lossy(&refusal.errors);
		assert!(said.contains("is a merge"), "{said}");
		assert!(!said.contains("fatal: no"), "{said}");
		// the list that the app could not end is still there
		assert!(folder.join(".git/sequencer").exists());
	}

	#[test]
	fn revert_test_commit_is_taken_back_by_a_new_one_and_undo_removes_that() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("revert");
		sandbox.git(&folder, &["merge", "--quiet", "other"]);
		fs::write(folder.join("untouched"), b"changed and not staged\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let reverted = sandbox.apply(&folder, Action::Revert(commits[1].clone(), Lands::Committed));
		assert!(matches!(reverted, Ok(Done::Reverted(_))), "{reverted:?}");
		assert!(!folder.join("second").exists());
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "Revert \"add second\"");
		let title = format!("Revert {}", &commits[1].to_string_lossy()[..8]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title.clone())));
		assert_eq!(sandbox.snapshot(&folder), start);
		// only staged, with a staged change of my own beside it
		fs::write(folder.join("file"), b"staged by me\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		let reverted = sandbox.apply(&folder, Action::Revert(commits[1].clone(), Lands::Staged));
		assert!(matches!(reverted, Ok(Done::Reverted(_))), "{reverted:?}");
		assert!(!folder.join("second").exists());
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "add third");
		assert!(!folder.join(".git/REVERT_HEAD").exists(), "nothing is left to end");
		assert_eq!(sandbox.staged(&folder, "file"), b"staged by me\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn revert_test_ignored_file_of_mine_comes_back_with_an_undo() {
		for lands in [Lands::Committed, Lands::Staged] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("comes back", &[("file", b"1\n"), ("settings", b"shared\n")]);
			// the file leaves the repository, and i keep my own under that name, ignored
			sandbox.git(&folder, &["rm", "--quiet", "--cached", "settings"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=keep it out"]);
			let removal = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
			Sandbox::ignoring(&folder, "settings\n");
			fs::write(folder.join("settings"), b"nowhere else\n").expect("the file is written");
			let action = Action::Revert(removal, lands);
			sandbox.goes_over_and_back(&folder, action, &["settings"], &[]);
		}
	}

	#[test]
	fn revert_test_conflict_is_said_in_the_words_of_git_and_is_no_action_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("conflict", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		let second = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.commit(&folder, "file", "3\n");
		let refused = sandbox.apply(&folder, Action::Revert(second, Lands::Committed));
		let refused = refused.expect_err("the line was changed again since");
		assert!(refused.to_string().to_lowercase().contains("conflict"), "{refused}");
		assert!(folder.join(".git/REVERT_HEAD").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn revert_test_conflict_in_changes_that_are_only_staged_leaves_a_revert_that_git_can_abort() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged revert", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		let second = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.commit(&folder, "file", "3\n");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Revert(second, Lands::Staged));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(folder.join(".git/REVERT_HEAD").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		sandbox.git(&folder, &["revert", "--abort"]);
		assert!(!folder.join(".git/REVERT_HEAD").exists());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	impl Sandbox {
		/// a repository where main and another branch changed the same line, with their commit
		fn with_a_conflict_to_pick(&self) -> (PathBuf, OsString) {
			let folder = self.with_other_branch("staged conflict");
			let theirs = OsString::from(self.text(&folder, &["rev-parse", "other"]));
			self.commit(&folder, "file", "mine\n");
			(folder, theirs)
		}
	}

	#[test]
	fn replay_test_staged_work_comes_back_after_a_conflict_in_changes_that_are_only_staged() {
		for way in ["pick", "revert"] {
			let sandbox = Sandbox::new();
			let (folder, theirs) = sandbox.with_a_conflict_to_pick();
			// the only copy of this is in the index and in the file
			fs::write(folder.join("file"), b"my staged work\n").expect("the file is written");
			sandbox.git(&folder, &["add", "file"]);
			let start = sandbox.snapshot(&folder);
			let action = match way {
				"pick" => Action::CherryPick(vec![theirs], Lands::Staged),
				_ => Action::Revert(OsString::from("HEAD"), Lands::Staged),
			};
			// it is seen before anything moves, because git has no way back from there that keeps what was staged
			assert_eq!(sandbox.apply(&folder, action), Err(GitError::ConflictWithStaged), "{way}");
			assert_eq!(sandbox.snapshot(&folder), start, "{way}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{way}");
			assert_eq!(sandbox.snapshot(&folder), start, "{way}");
		}
	}

	#[test]
	fn cherry_pick_test_older_commit_is_not_undone_in_the_middle_of_a_staged_pick_in_conflict() {
		let sandbox = Sandbox::new();
		let (folder, theirs) = sandbox.with_a_conflict_to_pick();
		fs::write(folder.join("later"), b"later\n").expect("the file is written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("later")])), Ok(Done::Quietly));
		assert!(matches!(
			sandbox.apply(&folder, Action::Commit(String::from("later"), SignOff::No, Hooks::Run)),
			Ok(Done::Committed(_))
		));
		// git leaves no mark of such a pick but the conflict in the index
		let pick = Invocation::git(Effect::Writes, &folder, &["cherry-pick", "--no-commit"]);
		assert!(!sandbox.run(pick.operand(theirs).expect("a hash")).succeeded());
		let stopped = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), stopped, "{undone:?}");
		assert!(undone.is_err(), "{undone:?}");
	}

	#[test]
	fn cherry_pick_test_undo_without_a_branch_brings_staged_changes_back_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("detached");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		fs::write(folder.join("untouched"), b"staged by me\n").expect("the file is written");
		sandbox.git(&folder, &["add", "untouched"]);
		let start = sandbox.snapshot(&folder);
		let picked = sandbox.apply(&folder, Action::CherryPick(vec![commits[0].clone()], Lands::Staged));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Cherry-pick 1 commit"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn replay_test_ignored_file_is_safe_where_my_settings_name_another_way_to_merge() {
		for lands in [Lands::Committed, Lands::Staged] {
			let sandbox = Sandbox::new();
			fs::write(sandbox.root().join("home/.gitconfig"), "[pull]\n\ttwohead = resolve\n")
				.expect("the config is written");
			let folder = sandbox.repository("another way");
			fs::create_dir(folder.join("old")).expect("a folder");
			fs::write(folder.join("old/second"), "a second file\n").expect("the file is written");
			sandbox.commit(&folder, "old/first", "the first file\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "old/secrets.env", "committed there\n");
			let theirs = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["mv", "old", "new"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			// the look ahead sees the new file arrive in the renamed folder, and this way to merge knows no renames
			Sandbox::ignoring(&folder, "secrets.env\n");
			fs::create_dir_all(folder.join("old")).expect("a folder");
			let ignored = folder.join("old/secrets.env");
			fs::write(&ignored, b"nowhere else\n").expect("the file is written");
			let picked = sandbox.apply(&folder, Action::CherryPick(vec![theirs], lands));
			assert_eq!(
				String::from_utf8_lossy(&fs::read(&ignored).expect("still there")),
				"nowhere else\n",
				"{lands:?}: {picked:?}"
			);
		}
	}

	#[test]
	fn replay_test_pick_is_not_quietly_dropped_where_my_settings_name_another_way_to_merge() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[pull]\n\ttwohead = ours\n").expect("the config is written");
		let (folder, commits) = sandbox.with_commits_to_pick("ours");
		let picked = sandbox.apply(&folder, Action::CherryPick(vec![commits[0].clone()], Lands::Committed));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		assert_eq!(fs::read(folder.join("first")).expect("arrived"), b"first\n");
	}

	#[test]
	fn cherry_pick_test_changes_join_what_is_staged_where_the_two_do_not_meet() {
		let sandbox = Sandbox::new();
		let (folder, commits) = sandbox.with_commits_to_pick("joins");
		fs::write(folder.join("untouched"), b"staged by me\n").expect("the file is written");
		sandbox.git(&folder, &["add", "untouched"]);
		let start = sandbox.snapshot(&folder);
		let picked = sandbox.apply(&folder, Action::CherryPick(vec![commits[0].clone()], Lands::Staged));
		assert!(matches!(picked, Ok(Done::Picked(_))), "{picked:?}");
		assert_eq!(sandbox.staged(&folder, "untouched"), b"staged by me\n");
		assert_eq!(sandbox.staged(&folder, "first"), b"first\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Cherry-pick 1 commit"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn cherry_pick_test_conflict_without_anything_staged_stops_the_way_git_stops() {
		let sandbox = Sandbox::new();
		let (folder, theirs) = sandbox.with_a_conflict_to_pick();
		let stopped = sandbox.apply(&folder, Action::CherryPick(vec![theirs], Lands::Staged));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		// the conflict is in the file for me to solve, and nothing of it can be undone
		let file = fs::read(folder.join("file")).expect("readable");
		assert!(file.starts_with(b"<<<<<<<"), "{:?}", String::from_utf8_lossy(&file));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn revert_test_change_really_goes_where_my_settings_name_another_way_to_merge() {
		let sandbox = Sandbox::new();
		// this way to merge keeps my side whatever the other side says, so a revert through it changes nothing
		fs::write(sandbox.root().join("home/.gitconfig"), "[pull]\n\ttwohead = ours\n").expect("the config is written");
		let folder = sandbox.committed("ours", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		let reverted = sandbox.apply(&folder, Action::Revert(OsString::from("HEAD"), Lands::Committed));
		assert!(matches!(reverted, Ok(Done::Reverted(_))), "{reverted:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"1\n");
	}

	#[test]
	fn cherry_pick_test_ignored_file_comes_back_that_one_commit_wrote_over_and_the_next_took_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("comes and goes", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "local.env", "theirs\n");
		let brings = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.git(&folder, &["rm", "--quiet", "local.env"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=gone again"]);
		let takes_away = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "local.env\n");
		fs::write(folder.join("local.env"), b"nowhere else\n").expect("the file is written");
		// what the two commits leave together has no such file, and still the first one writes it
		for lands in [Lands::Committed, Lands::Staged] {
			let action = Action::CherryPick(vec![brings.clone(), takes_away.clone()], lands);
			sandbox.goes_over_and_back(&folder, action, &["local.env"], &[]);
		}
	}

	/// helpers for the tests that attack what git does not look at before it writes a file
	impl Sandbox {
		/// a repository whose last commit changed a file, with a commit on another branch that changes it again,
		/// and with line ends on disk that git converts, so that git takes the file for unchanged
		fn with_line_ends_in_the_way(&self, name: &str) -> (PathBuf, OsString) {
			let folder = self.committed(name, &[(".gitattributes", b"* text=auto\n"), ("file", b"1\n")]);
			self.commit(&folder, "file", "2\n");
			self.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			self.commit(&folder, "file", "3\n");
			let other = OsString::from(self.text(&folder, &["rev-parse", "HEAD"]));
			self.git(&folder, &["checkout", "--quiet", "main"]);
			fs::write(folder.join("file"), b"2\r\n").expect("the file is written");
			assert_eq!(self.text(&folder, &["status", "--porcelain"]), "");
			(folder, other)
		}

		/// a repository whose last commit put a submodule where a file was, with a commit on another branch that
		/// puts the file there again, and with a change in the submodule that is not committed
		fn with_submodule_in_the_way(&self) -> (PathBuf, OsString) {
			fs::write(self.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n")
				.expect("the settings are written");
			self.committed("inner", &[("file", b"1\n")]);
			let folder = self.committed("outer", &[("inner", b"a file\n")]);
			self.git(&folder, &["rm", "--quiet", "inner"]);
			self.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			self.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			self.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			self.git(&folder, &["rm", "--quiet", "inner"]);
			self.commit(&folder, "inner", "a file again\n");
			let other = OsString::from(self.text(&folder, &["rev-parse", "HEAD"]));
			fs::remove_file(folder.join("inner")).expect("the file makes room");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			self.git(&folder, &["submodule", "--quiet", "update"]);
			assert_eq!(self.text(&folder, &["status", "--porcelain"]), "");
			fs::write(folder.join("inner/file"), b"changed\n").expect("the file is written");
			(folder, other)
		}
	}

	#[test]
	fn cherry_pick_test_line_ends_that_git_converts_come_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let (folder, other) = sandbox.with_line_ends_in_the_way("pick over line ends");
		for lands in [Lands::Committed, Lands::Staged] {
			let action = Action::CherryPick(vec![other.clone()], lands);
			sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
		}
	}

	#[test]
	fn revert_test_line_ends_that_git_converts_come_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_line_ends_in_the_way("revert over line ends");
		for lands in [Lands::Committed, Lands::Staged] {
			let action = Action::Revert(OsString::from("HEAD"), lands);
			sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
		}
	}

	#[test]
	fn cherry_pick_test_changes_in_a_submodule_stay_where_the_commit_puts_a_file_at_its_name() {
		let sandbox = Sandbox::new();
		let (folder, other) = sandbox.with_submodule_in_the_way();
		let start = sandbox.snapshot(&folder);
		for lands in [Lands::Committed, Lands::Staged] {
			assert_eq!(
				sandbox.apply(&folder, Action::CherryPick(vec![other.clone()], lands)),
				Err(GitError::UntrackedInTheWay(PathBuf::from("inner/.git"))),
				"{lands:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{lands:?}");
		}
	}

	#[test]
	fn revert_test_changes_in_a_submodule_stay_where_the_file_at_its_name_comes_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_submodule_in_the_way();
		let start = sandbox.snapshot(&folder);
		for lands in [Lands::Committed, Lands::Staged] {
			assert_eq!(
				sandbox.apply(&folder, Action::Revert(OsString::from("HEAD"), lands)),
				Err(GitError::UntrackedInTheWay(PathBuf::from("inner/.git"))),
				"{lands:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{lands:?}");
		}
	}

	#[test]
	fn cherry_pick_test_undo_writes_over_no_line_ends_that_git_converts_in_a_file_written_since() {
		let sandbox = Sandbox::new();
		let (folder, other) = sandbox.with_line_ends_in_the_way("line ends since a pick");
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		for lands in [Lands::Staged, Lands::Committed] {
			let picked = sandbox.apply(&folder, Action::CherryPick(vec![other.clone()], lands));
			assert!(matches!(picked, Ok(Done::Picked(_))), "{lands:?} {picked:?}");
			// an editor writes the file anew with the line ends of windows, and git sees no change
			fs::write(folder.join("file"), b"3\r\n").expect("the file is written");
			let start = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::HiddenInTheWay(PathBuf::from("file"))),
				"{lands:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{lands:?}");
			// and with the line ends that git writes the way back is open
			fs::write(folder.join("file"), b"3\n").expect("the file is written");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Cherry-pick 1 commit"))),
				"{lands:?}"
			);
			assert_eq!(fs::read(folder.join("file")).ok(), Some(b"2\n".to_vec()));
		}
	}

	#[test]
	fn cherry_pick_test_ignored_file_is_safe_where_git_can_not_say_what_a_pick_would_write() {
		for lands in [Lands::Committed, Lands::Staged] {
			// only the look ahead fails, and the pick itself would work
			let sandbox =
				Sandbox::with_program("case \"$*\" in merge-tree*) echo 'fatal: no' >&2; exit 128;; esac\nexec git \"$@\"");
			let (folder, commits) = sandbox.with_commits_to_pick("no answer");
			Sandbox::ignoring(&folder, "first\n");
			fs::write(folder.join("first"), b"nowhere else\n").expect("the file is written");
			let picked = sandbox.apply(&folder, Action::CherryPick(vec![commits[0].clone()], lands));
			assert_eq!(
				String::from_utf8_lossy(&fs::read(folder.join("first")).expect("still there")),
				"nowhere else\n",
				"{lands:?}: {picked:?}"
			);
			// and nothing is picked, with git's own words for the reason
			let Err(GitError::Refused(refusal)) = &picked else {
				panic!("{lands:?}: nobody knows what the pick writes: {picked:?}")
			};
			assert_eq!(String::from_utf8_lossy(&refusal.errors), "fatal: no\n", "{lands:?}");
		}
	}

	#[test]
	fn replay_test_undo_of_staged_changes_deletes_no_untracked_file_of_mine_that_a_hook_staged() {
		for action in ["pick", "revert"] {
			let sandbox = Sandbox::new();
			let (folder, commits) = sandbox.with_commits_to_pick("hook stages");
			let action = match action {
				"pick" => Action::CherryPick(vec![commits[0].clone()], Lands::Staged),
				_ => {
					sandbox.git(&folder, &["checkout", "--quiet", "other"]);
					Action::Revert(commits[0].clone(), Lands::Staged)
				}
			};
			fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			// a hook that stages everything once, when git has staged its own changes
			Sandbox::with_hook(&folder, "post-index-change", "git diff --cached --quiet && exit 0\nrm \"$0\"\ngit add --all");
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{done:?}");
			assert_eq!(sandbox.staged(&folder, "mine"), b"nowhere else\n");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			assert_eq!(sandbox.snapshot(&folder).files, start.files);
		}
	}

	#[test]
	fn replay_test_undo_of_several_picks_deletes_no_untracked_file_that_a_hook_staged_before_git_failed() {
		// the last of them stops in a conflict, which the hook stages along with everything else, or git fails late
		let mut lost = Vec::new();
		for conflicts in [true, false] {
			let sandbox = Sandbox::with_program(match conflicts {
				true => "exec git \"$@\"",
				false => "case \" $* \" in *' cherry-pick '*) git \"$@\"; exit 1;; esac\nexec git \"$@\"",
			});
			let (folder, commits) = sandbox.with_commits_to_pick("several");
			sandbox.git(&folder, &["checkout", "--quiet", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			let last = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			if conflicts {
				sandbox.commit(&folder, "file", "ours\n");
			}
			fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let waits_for = match conflicts {
				true => "git ls-files --unmerged | grep -q . || exit 0",
				false => "git diff --cached --quiet && exit 0",
			};
			Sandbox::with_hook(&folder, "post-index-change", &format!("{waits_for}\nrm \"$0\"\ngit add --all"));
			let pick = Action::CherryPick(vec![commits[0].clone(), last], Lands::Staged);
			let failed = sandbox.apply(&folder, pick);
			assert!(failed.is_err(), "{conflicts}: {failed:?}");
			assert_eq!(sandbox.staged(&folder, "mine"), b"nowhere else\n");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if sandbox.snapshot(&folder).files.get(Path::new("mine")) != start.files.get(Path::new("mine")) {
				lost.push((conflicts, undone));
			}
		}
		assert_eq!(lost, []);
	}

	#[test]
	fn replay_test_undo_of_a_staged_pick_where_git_solved_the_conflict_by_itself() {
		// git can remember how i solved a conflict and stage that the next time, and it ends with an error all the same
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("solved before");
		sandbox.commit(&folder, "file", "3\n");
		sandbox.git(&folder, &["config", "rerere.enabled", "true"]);
		sandbox.git(&folder, &["config", "rerere.autoUpdate", "true"]);
		let pick = Invocation::git(Effect::Writes, &folder, &["cherry-pick", "other"]);
		assert!(!sandbox.run(pick).succeeded());
		sandbox.commit(&folder, "file", "both\n");
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		let start = sandbox.snapshot(&folder);
		let pick = Action::CherryPick(vec![OsString::from("other")], Lands::Staged);
		let stopped = sandbox.apply(&folder, pick);
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert_eq!(sandbox.staged(&folder, "file"), b"both\n");
		let title = String::from("Cherry-pick 1 commit");
		assert_eq!(sandbox.undoable(&folder), Ok(Some(title.clone())));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn replay_test_undo_of_a_staged_pick_whose_conflict_a_hook_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("conflict that a hook staged");
		sandbox.commit(&folder, "file", "3\n");
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		Sandbox::with_hook(
			&folder,
			"post-index-change",
			"git ls-files --unmerged | grep -q . || exit 0\nrm \"$0\"\ngit add --all",
		);
		let pick = Action::CherryPick(vec![OsString::from("other")], Lands::Staged);
		let stopped = sandbox.apply(&folder, pick);
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert_eq!(sandbox.staged(&folder, "mine"), b"nowhere else\n");
		let title = String::from("Cherry-pick 1 commit");
		assert_eq!(sandbox.undoable(&folder), Ok(Some(title.clone())));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)));
		assert_eq!(sandbox.snapshot(&folder).files, start.files);
	}

	#[test]
	fn replay_test_undo_keeps_my_work_in_the_files_of_a_commit_that_git_never_got_to() {
		// the first commit stops in a conflict, so git never looks at the files of the second one
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("never got to", &[("file", b"1\n"), ("changed", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		fs::write(folder.join("changed"), b"theirs\n").expect("written");
		fs::write(folder.join("ignored"), b"theirs\n").expect("written");
		sandbox.commit(&folder, "new", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "ours\n");
		Sandbox::ignoring(&folder, "ignored\n");
		for file in ["changed", "ignored", "new"] {
			fs::write(folder.join(file), b"nowhere else\n").expect("written");
		}
		let start = sandbox.snapshot(&folder);
		Sandbox::with_hook(
			&folder,
			"post-index-change",
			"git ls-files --unmerged | grep -q . || exit 0\nrm \"$0\"\ngit add --all --force",
		);
		let commits = ["other~1", "other"].map(OsString::from);
		let failed = sandbox.apply(&folder, Action::CherryPick(commits.to_vec(), Lands::Staged));
		assert!(failed.is_err(), "{failed:?}");
		assert_eq!(sandbox.staged(&folder, "changed"), b"nowhere else\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Cherry-pick 2 commits"))));
		assert_eq!(sandbox.snapshot(&folder).files, start.files);
	}

	#[test]
	fn replay_test_undo_deletes_no_untracked_file_that_a_hook_staged_before_the_pick_failed() {
		// git fails after it has staged its changes, and by then its hook has staged the rest
		// a revert that fails there is one that waits, and that is aborted and not undone
		let sandbox =
			Sandbox::with_program("case \" $* \" in *' cherry-pick '*) git \"$@\"; exit 1;; esac\nexec git \"$@\"");
		let (folder, commits) = sandbox.with_commits_to_pick("failed after the hook");
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		Sandbox::with_hook(&folder, "post-index-change", "git diff --cached --quiet && exit 0\nrm \"$0\"\ngit add --all");
		let pick = Action::CherryPick(vec![commits[0].clone()], Lands::Staged);
		let failed = sandbox.apply(&folder, pick);
		assert!(matches!(failed, Err(GitError::Refused(_))), "{failed:?}");
		assert_eq!(sandbox.staged(&folder, "mine"), b"nowhere else\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Cherry-pick 1 commit"))));
		assert_eq!(sandbox.snapshot(&folder).files, start.files);
	}

	#[test]
	fn replay_test_undo_of_a_pick_that_stopped_between_two_commits_takes_back_what_was_staged() {
		// a git that is stopped after the first commit, whose file the second one changes again
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' cherry-pick '*) git cherry-pick --no-commit refs/tags/one; exit 1;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("between two");
		sandbox.git(&folder, &["tag", "one", "other"]);
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "file", "3\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let start = sandbox.snapshot(&folder);
		let commits = ["refs/tags/one", "refs/heads/other"].map(OsString::from);
		let picked = sandbox.apply(&folder, Action::CherryPick(commits.to_vec(), Lands::Staged));
		assert!(matches!(picked, Err(GitError::Refused(_))), "{picked:?}");
		assert_eq!(sandbox.staged(&folder, "file"), b"2\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}
}
