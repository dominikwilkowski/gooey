use {
	super::{GitError, Repository},
	crate::{
		command::Invocation,
		undo::{JournalError, Kind, Own, State},
	},
	smol::fs,
};

impl Repository {
	/// runs a merge that makes no commit and leaves what it changes staged, which git calls a squash
	/// it is taken back like a pick that only stages: the branch stayed where it was, and the index and the files go
	/// back to what was staged before
	/// the tree that git stages tells its work from what a hook stages right after it
	pub(super) async fn squash(
		&self,
		title: String,
		before: State,
		arriving: String,
		merge: Invocation,
	) -> Result<Option<u64>, GitError> {
		let State::Head { commit: Some(mine), .. } = &before else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// what git makes of the index, where whatever is staged already stays as it is
		let staged = async {
			let trial = self.with_own_index()?;
			trial.repository.step_index(mine, &arriving).await?;
			trial.repository.index_tree().await
		};
		let files = self.written_on_the_way(mine, &[&arriving]).await?;
		// where git refuses that it refuses the squash as well, in its own words
		let own = Some(match staged.await.ok().flatten() {
			Some(tree) => Own::Staging { tree, files },
			None => Own::Files(files),
		});
		let squashed = self.change_with(Kind::Moved, title, before, own, self.succeed(merge)).await?;
		// git leaves words for the commit of what it staged, which the next commit in a terminal would start from,
		// also after an undo, when they are about a squash that is no longer there
		// words that can't be removed are no reason to call a squash that went well a failure
		let words = self.git_directory.join("SQUASH_MSG");
		fs::remove_file(words).await.ok();
		Ok(squashed)
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, Invocation, InvocationError},
			git::{Action, Done, GitError, Hooks, Lands, MergeCommit, Repository, SignOff},
			sandbox::Sandbox,
			undo::{Journal, Kind},
		},
		std::{
			ffi::{OsStr, OsString},
			fs,
			os::unix::{ffi::OsStrExt, fs::symlink},
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	impl Sandbox {
		/// gives a new repository a commit on main and a branch named other with two commits more, which change
		/// `file`, take `gone` away and bring `theirs` and `folder/inside`, while `untouched` is the same on both
		fn with_changes_to_squash(&self, folder: &Path) {
			for file in ["file", "gone", "untouched"] {
				fs::write(folder.join(file), b"1\n").expect("written");
			}
			self.git(folder, &["add", "--all"]);
			self.git(folder, &["commit", "--quiet", "--message=start"]);
			self.git(folder, &["checkout", "--quiet", "-b", "other"]);
			fs::remove_file(folder.join("gone")).expect("removed");
			fs::create_dir(folder.join("folder")).expect("a folder");
			fs::write(folder.join("folder/inside"), b"theirs\n").expect("written");
			self.commit(folder, "theirs", "theirs\n");
			self.commit(folder, "file", "2\n");
			self.git(folder, &["checkout", "--quiet", "main"]);
		}

		/// a repository like that, in which main has a commit of its own where the two are to be merged, and none
		/// where main could just move forward
		fn to_squash(&self, name: &str, diverged: bool) -> PathBuf {
			let folder = self.repository(name);
			self.with_changes_to_squash(&folder);
			if diverged {
				self.commit(&folder, "mine", "mine\n");
			}
			folder
		}

		fn squash(revision: &str) -> Action {
			Action::Merge(OsString::from(revision), MergeCommit::Never)
		}

		/// the name of every file that is staged or committed
		fn tracked(&self, folder: &Path) -> String {
			self.text(folder, &["ls-files"])
		}
	}

	#[test]
	fn squash_test_changes_are_staged_without_a_commit_and_undo_goes_back_around_my_changes() {
		for (diverged, detached) in [(false, false), (false, true), (true, false), (true, true)] {
			let case = format!("diverged {diverged}, detached {detached}");
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("squash", diverged);
			if detached {
				sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
			}
			// git merges two lines of commits only while nothing is staged, and carries what is staged along
			// where the branch could just move forward
			if !diverged {
				fs::write(folder.join("untouched"), b"staged\n").expect("written");
				sandbox.git(&folder, &["add", "untouched"]);
			}
			fs::write(folder.join("untouched"), b"changed again\n").expect("written");
			fs::write(folder.join("notes"), b"not known to git\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let branches = sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
			// named in full as the window names it
			let squashed = sandbox.apply(&folder, Sandbox::squash("refs/heads/other"));
			let Ok(Done::Merged(entry)) = squashed else { panic!("{case}: {squashed:?}") };
			// no commit is made, no branch moves, and nothing waits for its end
			let left = sandbox.snapshot(&folder);
			assert_eq!((&left.head, &left.branch), (&start.head, &start.branch), "{case}");
			assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]), branches, "{case}");
			assert!(!folder.join(".git/MERGE_HEAD").exists(), "{case}");
			// nor do words for a commit, which would outlive an undo of what they are about
			assert!(!folder.join(".git/SQUASH_MSG").exists(), "{case}");
			// what the other branch changed is staged and in the files, and my own changes are where they were
			let mine = if diverged { "mine\n" } else { "" };
			assert_eq!(sandbox.tracked(&folder), format!("file\nfolder/inside\n{mine}theirs\nuntouched"), "{case}");
			let staged = if diverged { "1\n" } else { "staged\n" };
			for (file, in_the_index, on_disk) in [
				("file", "2\n", "2\n"),
				("theirs", "theirs\n", "theirs\n"),
				("folder/inside", "theirs\n", "theirs\n"),
				("untouched", staged, "changed again\n"),
			] {
				assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, file)), in_the_index, "{case} {file}");
				assert_eq!(fs::read_to_string(folder.join(file)).expect("readable"), on_disk, "{case} {file}");
			}
			assert!(!folder.join("gone").exists(), "{case}");
			assert_eq!(fs::read(folder.join("notes")).expect("readable"), b"not known to git\n", "{case}");
			// the undo button of the report means this merge
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(Some(entry))),
				Ok(Done::Undone(String::from("Merge other"))),
				"{case}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
		}
	}

	#[test]
	fn squash_test_commit_of_what_it_staged_is_a_commit_like_any_other_and_both_are_undone_in_turn() {
		let sandbox = Sandbox::new();
		let folder = sandbox.to_squash("committed", true);
		let start = sandbox.snapshot(&folder);
		assert!(matches!(sandbox.apply(&folder, Sandbox::squash("other")), Ok(Done::Merged(_))));
		let squashed = sandbox.snapshot(&folder);
		let committed = sandbox.apply(&folder, Action::Commit(String::from("All of other"), SignOff::No, Hooks::Run));
		assert!(matches!(committed, Ok(Done::Committed(_))), "{committed:?}");
		// one commit on top of mine, which has no commit of the other branch behind it
		assert_eq!(
			sandbox.text(&folder, &["log", "-1", "--format=%s %P"]),
			format!("All of other {}", start.head.trim_end())
		);
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Commit \u{201c}All of other\u{201d}")))
		);
		assert_eq!(sandbox.snapshot(&folder), squashed);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn squash_test_changes_that_are_here_already_leave_nothing_more_to_undo() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("twice", diverged);
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			assert!(matches!(sandbox.apply(&folder, Sandbox::squash("other")), Ok(Done::Merged(_))), "{diverged}");
			let squashed = sandbox.snapshot(&folder);
			// asked for again, where a merge of two lines of commits waits for me to commit what is staged
			let again = sandbox.apply(&folder, Sandbox::squash("other"));
			let expected = match diverged {
				true => Err(GitError::StagedInTheWay(PathBuf::from("file"))),
				false => Ok(Done::Quietly),
			};
			assert_eq!(again, expected, "{diverged}");
			assert_eq!(sandbox.snapshot(&folder), squashed, "{diverged}");
			// and the one squash that there was is still the one to take back
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{diverged}");
		}
	}

	#[test]
	fn squash_test_lock_that_another_git_left_behind_stops_the_squash_and_stays() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("locked", diverged);
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let lock = folder.join(".git/index.lock");
			fs::write(&lock, b"").expect("a lock");
			let refused = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{diverged}: {refused:?}");
			assert!(lock.exists(), "{diverged}: the app removed a lock of git");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{diverged}");
			fs::remove_file(&lock).expect("removed");
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_conflict_is_said_in_the_words_of_git_leaves_no_undo_and_git_has_a_way_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.to_squash("conflict", false);
		// a commit before it, which must still be there to take back afterwards
		fs::write(folder.join("file"), b"mine\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
		assert!(matches!(
			sandbox.apply(&folder, Action::Commit(String::from("Mine"), SignOff::No, Hooks::Run)),
			Ok(Done::Committed(_))
		));
		fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
		fs::write(folder.join("notes"), b"not known to git\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::squash("other"));
		let refused = refused.expect_err("both changed the same line");
		assert!(refused.to_string().to_lowercase().contains("conflict"), "{refused}");
		let stopped = sandbox.snapshot(&folder);
		assert_eq!(stopped.head, start.head);
		assert_eq!(sandbox.text(&folder, &["diff", "--name-only", "--diff-filter=U"]), "file");
		// git leaves no mark of a merge, so its own way to give a merge up knows of none
		assert!(!folder.join(".git/MERGE_HEAD").exists());
		// while the conflict waits, the action before it is not taken back
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Commit \u{201c}Mine\u{201d}"))));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress));
		assert_eq!(sandbox.snapshot(&folder), stopped);
		// this is git's way back from it, which keeps what i changed beside it
		sandbox.git(&folder, &["reset", "--merge"]);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Commit \u{201c}Mine\u{201d}")))
		);
	}

	#[test]
	fn squash_test_undo_brings_back_bytes_that_git_does_not_see_in_files_that_the_squash_wrote() {
		// the output of a run that a filter of mine keeps out of the repository, and line ends that git converts,
		// in a file that the other branch changed and in one that it took away
		let cases: [(&str, &[u8]); 2] =
			[("filter=without-output", b"code\noutput of a run\n"), ("text=auto", b"code\r\noutput\r\n")];
		for (attribute, unseen) in cases {
			for diverged in [false, true] {
				let case = format!("{attribute}, diverged {diverged}");
				let sandbox = Sandbox::new();
				fs::write(
					sandbox.root().join("home/.gitconfig"),
					"[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n",
				)
				.expect("the config is written");
				let attributes = format!("file {attribute}\ngone {attribute}\n");
				let files =
					[(".gitattributes", attributes.as_bytes()), ("file", &b"code\noutput\n"[..]), ("gone", b"code\noutput\n")];
				let folder = sandbox.committed("bytes", &files);
				sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
				fs::remove_file(folder.join("gone")).expect("removed");
				sandbox.commit(&folder, "file", "code\nmore code\noutput\n");
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				if diverged {
					sandbox.commit(&folder, "mine", "mine\n");
				}
				for file in ["file", "gone"] {
					fs::write(folder.join(file), unseen).expect("written");
				}
				assert_eq!(
					sandbox.text(&folder, &["status", "--porcelain"]),
					"",
					"{case}: the test needs files that git takes for unchanged"
				);
				let start = sandbox.snapshot(&folder);
				let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
				let Ok(Done::WroteOver { files, .. }) = squashed else { panic!("{case}: {squashed:?}") };
				assert_eq!(files, [PathBuf::from("file"), PathBuf::from("gone")], "{case}");
				assert_eq!(fs::read(folder.join("file")).expect("readable"), b"code\nmore code\noutput\n", "{case}");
				assert!(!folder.join("gone").exists(), "{case}");
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))), "{case}");
				assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			}
		}
	}

	#[test]
	fn squash_test_undo_writes_over_nothing_that_was_written_or_staged_since() {
		// an edit that shows, edits that git's rules for line ends hide, in a file that the squash changed and in
		// one that it brought, and a file that i staged
		let since: [(&str, &[u8], bool, bool); 4] = [
			("file", b"edited since\n", false, true),
			("file", b"2\r\n", false, false),
			("theirs", b"theirs\r\n", false, false),
			("notes", b"staged since\n", true, true),
		];
		for (file, content, stages, shows) in since {
			for diverged in [false, true] {
				let case = format!("{file} {content:?}, diverged {diverged}");
				let sandbox = Sandbox::new();
				let folder = sandbox.to_squash("since", diverged);
				fs::write(folder.join(".git/info/attributes"), "* text=auto\n").expect("written");
				assert!(matches!(sandbox.apply(&folder, Sandbox::squash("other")), Ok(Done::Merged(_))), "{case}");
				let status = sandbox.text(&folder, &["status", "--porcelain"]);
				let as_squashed = fs::read(folder.join(file)).ok();
				fs::write(folder.join(file), content).expect("written");
				if stages {
					sandbox.git(&folder, &["add", "--all"]);
				}
				assert_eq!(
					sandbox.text(&folder, &["status", "--porcelain"]) != status,
					shows,
					"{case}: the test needs git to see exactly the edits that show"
				);
				let since = sandbox.snapshot(&folder);
				let refused = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(sandbox.snapshot(&folder), since, "{case}");
				match (stages, shows) {
					(true, _) => {
						let stale = GitError::UndoStale(String::from("Merge other"));
						assert_eq!(refused, Err(stale), "{case}");
						assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
						continue;
					}
					(false, true) => assert!(matches!(refused, Err(GitError::Refused(_))), "{case}: {refused:?}"),
					(false, false) => {
						let hidden = GitError::HiddenInTheWay(PathBuf::from(file));
						assert_eq!(refused, Err(hidden), "{case}");
					}
				}
				// and once the file is as the squash left it, the way back is still there
				let as_squashed = as_squashed.expect("a file of the squash");
				fs::write(folder.join(file), as_squashed).expect("written");
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))), "{case}");
			}
		}
	}

	#[test]
	fn squash_test_undo_brings_a_file_back_that_i_deleted_since() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("deleted since", diverged);
			let start = sandbox.snapshot(&folder);
			assert!(matches!(sandbox.apply(&folder, Sandbox::squash("other")), Ok(Done::Merged(_))));
			fs::remove_file(folder.join("file")).expect("removed");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_undo_writes_over_no_file_that_appeared_where_one_comes_back() {
		for ignored in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("appeared since", true);
			let start = sandbox.snapshot(&folder);
			assert!(matches!(sandbox.apply(&folder, Sandbox::squash("other")), Ok(Done::Merged(_))));
			// the squash took the file away, and something else has its name now
			fs::write(folder.join("gone"), b"made since\n").expect("written");
			if ignored {
				Sandbox::ignoring(&folder, "gone\n");
			}
			let since = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Action::Undo(None));
			match ignored {
				true => {
					let ignored = GitError::IgnoredInTheWay(PathBuf::from("gone"));
					assert_eq!(refused, Err(ignored));
				}
				false => assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}"),
			}
			assert_eq!(sandbox.snapshot(&folder), since, "{ignored}");
			// and once it is out of the way, everything comes back
			fs::remove_file(folder.join("gone")).expect("removed");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{ignored}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{ignored}");
		}
	}

	#[test]
	fn squash_test_work_of_mine_that_no_commit_holds_stops_the_squash_before_anything_is_written() {
		for (file, tracked) in [("theirs", false), ("file", true)] {
			for diverged in [false, true] {
				let case = format!("{file}, diverged {diverged}");
				let sandbox = Sandbox::new();
				let folder = sandbox.to_squash("in the way", diverged);
				fs::write(folder.join(file), b"nowhere else\n").expect("written");
				let start = sandbox.snapshot(&folder);
				let refused = sandbox.apply(&folder, Sandbox::squash("other"));
				let in_the_way = PathBuf::from(file);
				match (diverged, tracked) {
					// where the branch could just move forward, git looks itself and says no in its own words
					(false, _) => assert!(matches!(refused, Err(GitError::Refused(_))), "{case}: {refused:?}"),
					(true, false) => {
						assert_eq!(refused, Err(GitError::UntrackedInTheWay(in_the_way)));
					}
					(true, true) => {
						assert_eq!(refused, Err(GitError::ChangedInTheWay(in_the_way)));
					}
				}
				assert_eq!(sandbox.snapshot(&folder), start, "{case}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
			}
		}
	}

	#[test]
	fn squash_test_ignored_file_that_git_writes_over_without_a_word_comes_back() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("ignored", diverged);
			Sandbox::ignoring(&folder, "theirs\n");
			fs::write(folder.join("theirs"), b"nowhere else\n").expect("written");
			sandbox.goes_over_and_back(&folder, Sandbox::squash("other"), &["theirs"], &[]);
		}
	}

	#[test]
	fn squash_test_file_that_is_only_announced_to_git_keeps_what_it_holds() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("announced", diverged);
			fs::write(folder.join("announced"), b"nowhere else\n").expect("written");
			sandbox.git(&folder, &["add", "--intent-to-add", "announced"]);
			let start = sandbox.snapshot(&folder);
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			if diverged {
				// git first saves what is staged here, which it can't while it knows a file by its name alone
				assert!(matches!(squashed, Err(GitError::Refused(_))), "{squashed:?}");
				assert_eq!(sandbox.snapshot(&folder), start);
				assert_eq!(sandbox.undoable(&folder), Ok(None));
				continue;
			}
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{squashed:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
			// the announcement itself is in no tree and does not come back
			assert_eq!(sandbox.snapshot(&folder).files, start.files);
		}
	}

	#[test]
	fn squash_test_words_that_are_no_commit_squash_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.to_squash("words", true);
		fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let looks_like_an_option = GitError::Invocation(InvocationError::OperandLooksLikeOption);
		for (word, refusal) in [
			("--abort", looks_like_an_option.clone()),
			("--no-ff", looks_like_an_option.clone()),
			("-", looks_like_an_option),
			("", GitError::NoSuchCommit),
			("nothing of that name", GitError::NoSuchCommit),
			("other --no-squash", GitError::NoSuchCommit),
			("HEAD~99", GitError::NoSuchCommit),
			// a tree, a file, every commit but one, and a range
			("other^{tree}", GitError::NoSuchCommit),
			("file", GitError::NoSuchCommit),
			("^other", GitError::NoSuchCommit),
			("main..other", GitError::NoSuchCommit),
		] {
			assert_eq!(sandbox.apply(&folder, Sandbox::squash(word)), Err(refusal), "{word:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{word:?}");
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn squash_test_names_and_kinds_of_files_that_git_could_take_for_something_else() {
		let names = [
			"-dash",
			"with space",
			"line\nfeed",
			"caf\u{e9} \u{1f600}",
			// an accent that is written as a sign of its own, as other systems write it
			"cafe\u{301}",
			"*",
			":(top)file",
			"--squash",
			"HEAD",
			"deep/er/file",
			"main",
		];
		let branch = "caf\u{e9}/\u{1f600}+HEAD";
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("names");
			fs::create_dir_all(folder.join("deep/er")).expect("folders");
			let write = |content: &[u8]| {
				for name in names {
					fs::write(folder.join(name), content).expect("written");
				}
			};
			write(b"first\n");
			for file in ["beside", "becomes a link", "may run", "old name"] {
				fs::write(folder.join(file), b"first\n").expect("written");
			}
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=first"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "caf\u{e9}/\u{1f600}+HEAD"]);
			// content without a line feed at its end, a link where a file was, a file that may run now, a file
			// under another name, an empty file, and one that is no text
			write(b"second");
			fs::remove_file(folder.join("becomes a link")).expect("removed");
			symlink("with space", folder.join("becomes a link")).expect("a link");
			Sandbox::make_executable(&folder.join("may run"));
			sandbox.git(&folder, &["mv", "old name", "new name"]);
			fs::write(folder.join("empty"), b"").expect("written");
			fs::write(folder.join("no text"), [0, 159, 146, 150, 255, 13, 10]).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=second"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			if diverged {
				sandbox.commit(&folder, "mine", "mine\n");
			}
			fs::write(folder.join("beside"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let squash = Sandbox::squash(&format!("refs/heads/{branch}"));
			let squashed = sandbox.apply(&folder, squash);
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{diverged}: {squashed:?}");
			assert_eq!(sandbox.snapshot(&folder).head, start.head, "{diverged}");
			// what is staged is what the other branch holds, with my own commit where i have one
			let differs = Invocation::git(Effect::Reads, &folder, &["diff", "--cached", "--name-only"]);
			let differs = sandbox.run(differs.operand(branch).expect("a name"));
			let mine = if diverged { &b"mine\n"[..] } else { b"" };
			assert_eq!(differs.output, mine, "{diverged}");
			// and the files hold what is staged, apart from my own change
			assert_eq!(sandbox.text(&folder, &["diff", "--name-only"]), "beside", "{diverged}");
			assert_eq!(fs::read_link(folder.join("becomes a link")).expect("a link"), Path::new("with space"), "{diverged}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(format!("Merge {branch}"))), "{diverged}");
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_branch_without_a_commit_takes_nothing_and_keeps_what_is_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.to_squash("no commit yet", false);
		// a new branch that starts from nothing, with every file staged as new
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "fresh"]);
		fs::write(folder.join("file"), b"on disk and nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn squash_test_repository_with_long_hashes_after_git_has_cleaned_up() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("long hashes");
			fs::create_dir(&folder).expect("a new folder");
			sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
			sandbox.with_changes_to_squash(&folder);
			if diverged {
				sandbox.commit(&folder, "mine", "mine\n");
			} else {
				fs::write(folder.join("untouched"), b"staged and nowhere else\n").expect("written");
				sandbox.git(&folder, &["add", "untouched"]);
			}
			fs::write(folder.join("untouched"), b"on disk and nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			assert_eq!(start.head.trim_end().len(), 64);
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{diverged}: {squashed:?}");
			assert_eq!(sandbox.staged(&folder, "file"), b"2\n", "{diverged}");
			// what was staged before is in no commit, and only the app keeps it
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_linked_working_tree_gets_the_changes_alone_and_keeps_its_own_undo_list() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("main tree", false);
			let linked = sandbox.root().join("linked tree");
			let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "-b", "side"]);
			assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
			if diverged {
				sandbox.commit(&linked, "mine", "mine\n");
			}
			for tree in [&folder, &linked] {
				fs::write(tree.join("untouched"), b"changed and not staged\n").expect("written");
			}
			// words that i wrote down for a squash in the tree beside it
			let words = folder.join(".git/SQUASH_MSG");
			fs::write(&words, b"mine\n").expect("written");
			let side = smol::block_on(Repository::open(&linked, Arc::clone(sandbox.runner()), &[])).expect("a repository");
			let start = (sandbox.snapshot(&folder), sandbox.snapshot(&linked));
			let squashed = smol::block_on(side.apply(Sandbox::squash("other")));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{diverged}: {squashed:?}");
			assert_eq!(sandbox.staged(&linked, "file"), b"2\n", "{diverged}");
			// the tree beside it has its own index, its own files and its own list of what can be undone
			assert_eq!(sandbox.snapshot(&folder), start.0, "{diverged}");
			// and its own words for a commit, while git's words about this squash are gone
			assert_eq!(fs::read(&words).expect("readable"), b"mine\n", "{diverged}");
			let own = sandbox.text(&linked, &["rev-parse", "--absolute-git-dir"]);
			assert!(!Path::new(&own).join("SQUASH_MSG").exists(), "{diverged}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{diverged}");
			assert_eq!(
				smol::block_on(side.apply(Action::Undo(None))),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!((sandbox.snapshot(&folder), sandbox.snapshot(&linked)), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_submodule_that_the_other_branch_moved_stays_at_its_own_commit() {
		// the submodule itself is where my commit has it, or where their commit has it
		for in_step in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("outer", &[("file", b"1\n")]);
			let inner = folder.join("inner");
			fs::create_dir(&inner).expect("a new folder");
			sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
			sandbox.commit(&inner, "file", "first\n");
			let first = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			sandbox.commit(&folder, "file", "with a submodule\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&inner, "file", "second\n");
			let second = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			sandbox.commit(&folder, "theirs", "the submodule moved on\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			if in_step {
				let back = Invocation::git(Effect::Writes, &inner, &["checkout", "--quiet"]);
				assert!(sandbox.run(back.operand(first.as_str()).expect("a hash")).succeeded());
			}
			sandbox.commit(&inner, "work", "in no commit of the outer repository\n");
			fs::write(inner.join("file"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let inside = sandbox.snapshot(&inner);
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{in_step}: {squashed:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", ":inner"]), second, "{in_step}");
			// the app moves no submodule by itself, on the way there and on the way back
			assert_eq!(sandbox.snapshot(&inner), inside, "{in_step}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&inner), inside, "{in_step}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{in_step}: {undone:?}");
		}
	}

	#[test]
	fn squash_test_submodule_that_the_other_branch_brings_or_takes_away_keeps_its_folder_both_ways() {
		for takes_away in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("outer", &[("file", b"1\n")]);
			let inner = sandbox.nested(&folder, "inner");
			if takes_away {
				sandbox.git(&folder, &["add", "inner"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			}
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			if takes_away {
				sandbox.git(&folder, &["rm", "--quiet", "--cached", "inner"]);
			} else {
				sandbox.git(&folder, &["add", "inner"]);
			}
			sandbox.git(&folder, &["commit", "--quiet", "--message=theirs"]);
			// git leaves the folder of a submodule where it is, whatever the branch says that is checked out
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			fs::write(inner.join("file"), b"nowhere else\n").expect("written");
			fs::write(folder.join("file"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let inside = sandbox.snapshot(&inner);
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{takes_away}: {squashed:?}");
			let tracked = if takes_away { "file" } else { "file\ninner" };
			assert_eq!(sandbox.tracked(&folder), tracked, "{takes_away}");
			assert_eq!(sandbox.snapshot(&inner), inside, "{takes_away}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{takes_away}"
			);
			assert_eq!(sandbox.snapshot(&inner), inside, "{takes_away}");
			assert_eq!(sandbox.snapshot(&folder), start, "{takes_away}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{takes_away}");
		}
	}

	#[test]
	fn squash_test_submodule_with_work_in_it_is_not_cleared_away_for_a_file_of_the_other_branch() {
		// the other branch has a file under the very name of the submodule, or under one that this disk takes
		// for it
		for (name, in_the_way) in [("inner", "inner/.git"), ("INNER", "inner/file")] {
			for diverged in [false, true] {
				let case = format!("{name}, diverged {diverged}");
				let sandbox = Sandbox::new();
				let folder = sandbox.repository("submodule in the way");
				let inner = sandbox.nested(&folder, name);
				sandbox.commit(&folder, "file", "1\n");
				// the submodule has no folder while the branch is checked out that has a file there
				sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
				let aside = sandbox.root().join("aside");
				fs::rename(&inner, &aside).expect("moved");
				sandbox.git(&folder, &["rm", "--quiet", "--cached", "-r", "."]);
				sandbox.commit(&folder, "inner", "a plain file\n");
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				fs::remove_dir(&inner).expect("the empty folder that git made for the submodule");
				fs::rename(&aside, &inner).expect("moved");
				if diverged {
					sandbox.commit(&folder, "mine", "mine\n");
				}
				fs::write(inner.join("file"), b"nowhere else\n").expect("written");
				let start = sandbox.snapshot(&folder);
				let inside = sandbox.snapshot(&inner);
				assert_eq!(
					sandbox.apply(&folder, Sandbox::squash("other")),
					Err(GitError::UntrackedInTheWay(PathBuf::from(in_the_way))),
					"{case}"
				);
				assert!(inner.join(".git").is_dir(), "{case}: the submodule is gone");
				assert_eq!(sandbox.snapshot(&inner), inside, "{case}");
				assert_eq!(sandbox.snapshot(&folder), start, "{case}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
			}
		}
	}

	#[test]
	fn squash_test_checkout_of_a_part_of_the_repository_gets_no_file_of_the_other_part() {
		for diverged in [false, true] {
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
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			write(b"second\n");
			sandbox.commit(&folder, "outside/theirs", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			if diverged {
				sandbox.commit(&folder, "inside/mine", "mine\n");
			}
			sandbox.git(&folder, &["sparse-checkout", "set", "--cone", "--sparse-index", "inside"]);
			fs::write(folder.join("inside/beside"), b"changed\n").expect("written");
			let start = sandbox.snapshot(&folder);
			assert!(!folder.join("outside").exists(), "the test left it out");
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{diverged}: {squashed:?}");
			assert_eq!(fs::read(folder.join("inside/file")).expect("readable"), b"second\n", "{diverged}");
			assert!(!folder.join("outside").exists(), "{diverged}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert!(!folder.join("outside").exists(), "{diverged}");
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_file_that_the_other_branch_renamed_in_its_letters_alone_stands_in_nobodys_way() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("letters", &[("File", b"1\n"), ("untouched", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.git(&folder, &["mv", "File", "file"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			if diverged {
				sandbox.commit(&folder, "mine", "mine\n");
			}
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			// this disk has one name for both, so the file of the other branch finds its own older self in its place
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{diverged}: {squashed:?}");
			let mine = if diverged { "mine\n" } else { "" };
			assert_eq!(sandbox.tracked(&folder), format!("file\n{mine}untouched"), "{diverged}");
			let left = sandbox.snapshot(&folder);
			assert_eq!(left.files.get(Path::new("file")), Some(&b"1\n mode 100644".to_vec()), "{diverged}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_file_where_this_disk_sees_the_folder_of_the_other_branch_goes_there_and_comes_back() {
		// this disk has one name for `Docs` and `docs`, so my file stands where the other branch needs a folder,
		// and it is the very file that leaves
		for (theirs, mine) in [("Docs", "docs/x"), ("docs/x", "Docs")] {
			for diverged in [false, true] {
				let case = format!("from {mine} to {theirs}, diverged {diverged}");
				let sandbox = Sandbox::new();
				let folder = sandbox.committed("letters of a folder", &[("untouched", b"1\n")]);
				let make_room = |name: &str| {
					let file = folder.join(name);
					fs::create_dir_all(file.parent().expect("inside the repository")).expect("folders");
				};
				make_room(mine);
				sandbox.commit(&folder, mine, "mine\n");
				sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
				sandbox.git(&folder, &["rm", "--quiet", "-r", mine]);
				make_room(theirs);
				sandbox.commit(&folder, theirs, "theirs\n");
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				if diverged {
					sandbox.commit(&folder, "my own", "mine\n");
				}
				fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
				let start = sandbox.snapshot(&folder);
				let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
				assert!(matches!(squashed, Ok(Done::Merged(_))), "{case}: {squashed:?}");
				let my_own = if diverged { "my own\n" } else { "" };
				assert_eq!(sandbox.tracked(&folder), format!("{theirs}\n{my_own}untouched"), "{case}");
				let left = sandbox.snapshot(&folder);
				assert_eq!(left.files.get(Path::new(theirs)), Some(&b"theirs\n mode 100644".to_vec()), "{case}");
				assert_eq!(left.files.get(Path::new(mine)), None, "{case}");
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))), "{case}");
				assert_eq!(sandbox.snapshot(&folder), start, "{case}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
			}
		}
	}

	#[test]
	fn squash_test_merge_that_git_refuses_leaves_nothing_to_undo_whatever_stands_at_its_names() {
		// a file that git doesn't know, one that it was told not to look at, and one that this disk takes for a
		// file of the other branch, where the branch could just move forward and git itself is the one to say no
		for obstacle in ["not known", "not looked at", "other letters"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("refused", &[("File", b"1\n"), ("file one", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.git(&folder, &["mv", "File", "file"]);
			fs::write(folder.join("theirs"), b"theirs\n").expect("written");
			sandbox.commit(&folder, "file one", "2\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			match obstacle {
				"not known" => fs::write(folder.join("theirs"), b"nowhere else\n").expect("written"),
				"not looked at" => {
					sandbox.git(&folder, &["update-index", "--assume-unchanged", "file one"]);
					fs::write(folder.join("file one"), b"nowhere else\n").expect("written");
				}
				_ => fs::write(folder.join("File"), b"nowhere else\n").expect("written"),
			}
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{obstacle}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{obstacle}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{obstacle}");
		}
	}

	#[test]
	fn squash_test_file_of_the_other_branch_whose_name_this_disk_can_not_hold_costs_nothing_of_mine() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("no text", diverged);
			// a name that is no text, as a repository from another system can bring it
			sandbox.git(&folder, &["checkout", "--quiet", "other"]);
			let blob = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
			let entry = [format!("100644,{blob},").as_bytes(), b"no \xff text"].concat();
			let add = Invocation::git(Effect::Writes, &folder, &["update-index", "--add"])
				.option("--cacheinfo", OsStr::from_bytes(&entry));
			assert!(sandbox.run(add).succeeded());
			sandbox.git(&folder, &["commit", "--quiet", "--message=no text"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			if !diverged {
				fs::write(folder.join("untouched"), b"staged\n").expect("written");
				sandbox.git(&folder, &["add", "untouched"]);
			}
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			// git stops at the file that it can't make, after it wrote others and before it staged anything
			let stopped = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(stopped, Err(GitError::Refused(_))), "{diverged}: {stopped:?}");
			// what is committed, what is staged and what i changed are as they were, and nothing is offered that
			// would write over what git left
			let left = sandbox.snapshot(&folder);
			assert_eq!(
				(&left.head, &left.index, left.files.get(Path::new("untouched"))),
				(&start.head, &start.index, start.files.get(Path::new("untouched"))),
				"{diverged}"
			);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{diverged}");
			assert_eq!(sandbox.snapshot(&folder), left, "{diverged}");
		}
	}

	#[test]
	fn squash_test_hooks_that_fail_after_git_wrote_are_run_and_make_nothing_a_failure() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.to_squash("hooks", diverged);
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let ran = sandbox.root().join("ran");
			for hook in ["post-merge", "post-checkout", "post-index-change"] {
				let script = format!("echo {hook} >> '{}'; exit 2", ran.display());
				Sandbox::with_hook(&folder, hook, &script);
			}
			let start = sandbox.snapshot(&folder);
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{diverged}: {squashed:?}");
			let hooks = fs::read_to_string(&ran).expect("a hook ran");
			assert!(hooks.contains("post-merge"), "{diverged}: {hooks}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
		}
	}

	#[test]
	fn squash_test_program_that_a_file_of_the_other_branch_names_does_not_run_before_i_allowed_it() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let ran = sandbox.root().join("ran");
			let harmless = "[core]\n\tautocrlf = false\n";
			let folder = sandbox.committed(
				"read in",
				&[(".gitattributes", b"changed filter=new\n"), ("shared", harmless.as_bytes()), ("changed", b"1\n")],
			);
			// the settings of the repository read a file of the working copy in, which names a program on the
			// other branch, and none as it is here
			let naming = format!("{harmless}[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "shared", &naming);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			if diverged {
				sandbox.commit(&folder, "mine", "mine\n");
			}
			sandbox.git(&folder, &["config", "include.path", "../shared"]);
			fs::write(folder.join("changed"), b"2\n").expect("written");
			assert!(!ran.exists(), "the test itself ran the program");
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{diverged}: {squashed:?}");
			assert!(!ran.exists(), "{diverged}: the program ran");
			// every further action asks about the program first, the way back among them
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::NamesPrograms(_))), "{diverged}: {undone:?}");
			assert!(!ran.exists(), "{diverged}: the program ran");
			assert!(matches!(sandbox.undoable(&folder), Ok(Some(_))));
		}
	}

	#[test]
	fn squash_test_way_back_is_on_disk_before_git_starts() {
		// what the folder of undo entries holds at the moment at which git's merge starts
		let sandbox =
			Sandbox::with_program("case \"$*\" in 'merge --quiet'*) ls .git/gooey/undo > ../on-disk;; esac\nexec git \"$@\"");
		let folder = sandbox.to_squash("written first", true);
		Sandbox::ignoring(&folder, "theirs\n");
		fs::write(folder.join("theirs"), b"nowhere else\n").expect("written");
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(squashed, Ok(Done::WroteOver { .. })), "{squashed:?}");
		let on_disk = fs::read_to_string(sandbox.root().join("on-disk")).expect("git's merge ran");
		let kinds = on_disk.lines().filter_map(|name| name.split_once('.'));
		let kinds = kinds.map(|(_, kind)| kind).collect::<Vec<_>>();
		assert_eq!(kinds, ["copies", "json"]);
	}

	#[test]
	fn squash_test_app_killed_before_or_after_git_ran_is_dropped_or_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.to_squash("killed", true);
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let before = smol::block_on(repository.checked_out()).expect("a state");
		// the app is killed before git did anything, which leaves an entry and no change
		// a change of mine could be one that git left there, and then the undo must not say that nothing happened
		for (is_changed, answer) in [
			(false, Ok(Done::never_happened("Merge other"))),
			(true, Err(GitError::UndoInterrupted(String::from("Merge other")))),
		] {
			if is_changed {
				fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			journal.begin(Kind::Moved, String::from("Merge other"), before.clone()).expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), answer);
			assert_eq!(sandbox.snapshot(&folder), start, "{is_changed}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{is_changed}");
		}
		// the app is killed after git was done, which leaves an entry that doesn't say what happened
		journal.begin(Kind::Moved, String::from("Merge other"), before).expect("written");
		sandbox.git(&folder, &["merge", "--quiet", "--squash", "other"]);
		let left = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoInterrupted(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), left);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn squash_test_git_that_dies_after_it_wrote_the_files_gets_no_way_back_that_could_write_over_them() {
		// git writes the files first and the index last, and here it dies in between
		let dies = concat!(
			"case \"$*\" in 'merge --quiet'*)\n",
			"\tcp .git/index ../index-before\n",
			"\tgit \"$@\" || exit\n",
			"\tcp ../index-before .git/index\n",
			"\trm .git/SQUASH_MSG\n",
			"\techo 'fatal: unable to write new index file' >&2\n",
			"\texit 128;;\n",
			"esac\n",
			"exec git \"$@\"",
		);
		for diverged in [false, true] {
			let sandbox = Sandbox::with_program(dies);
			let folder = sandbox.to_squash("died", diverged);
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let died = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(died, Err(GitError::Refused(_))), "{diverged}: {died:?}");
			let left = sandbox.snapshot(&folder);
			assert_eq!(
				(&left.head, &left.index, left.files.get(Path::new("file"))),
				(&start.head, &start.index, Some(&b"2\n mode 100644".to_vec())),
				"{diverged}: the test needs git to have written the files and nothing else"
			);
			// nobody can tell what git wrote from what somebody else wrote meanwhile, so nothing is offered that
			// would write over either, and what git wrote over is in a commit
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{diverged}");
			assert_eq!(sandbox.snapshot(&folder), left, "{diverged}");
		}
	}

	#[test]
	fn squash_test_git_that_fails_after_it_staged_everything_is_taken_back() {
		// the disk is full when git gets to write down its words for the commit, which it does last
		let fails = concat!(
			"case \"$*\" in 'merge --quiet'*)\n",
			"\tgit \"$@\" || exit\n",
			"\trm .git/SQUASH_MSG\n",
			"\techo 'fatal: could not write the message of the squash' >&2\n",
			"\texit 128;;\n",
			"esac\n",
			"exec git \"$@\"",
		);
		for diverged in [false, true] {
			let sandbox = Sandbox::with_program(fails);
			let folder = sandbox.to_squash("failed late", diverged);
			if !diverged {
				fs::write(folder.join("untouched"), b"staged\n").expect("written");
				sandbox.git(&folder, &["add", "untouched"]);
			}
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let failed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(failed, Err(GitError::Refused(_))), "{diverged}: {failed:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{diverged}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{diverged}");
		}
	}

	#[test]
	fn squash_test_edit_made_in_the_instant_before_git_merges_is_lost_neither_then_nor_by_an_undo() {
		// an editor saves a file that the squash writes, after the app has looked and before git does
		let saves =
			concat!("case \"$*\" in 'merge --quiet'*) printf 'saved meanwhile\\n' > file;; esac\n", "exec git \"$@\"",);
		for diverged in [false, true] {
			let sandbox = Sandbox::with_program(saves);
			let folder = sandbox.to_squash("meanwhile", diverged);
			let refused = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{diverged}: {refused:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(fs::read(folder.join("file")).expect("readable"), b"saved meanwhile\n", "{diverged}: {undone:?}");
			assert_eq!(undone, Ok(Done::NothingToUndo), "{diverged}");
			assert_eq!(sandbox.staged(&folder, "file"), b"1\n", "{diverged}");
		}
	}

	impl Sandbox {
		/// gives a new repository a folder with a file in it, and a branch named other that has a link in its place
		fn with_a_folder_to_replace_by_a_link(&self, folder: &Path) {
			fs::write(folder.join("target"), b"1\n").expect("written");
			fs::create_dir(folder.join("place")).expect("a folder");
			self.commit(folder, "place/inside", "output\n");
			self.git(folder, &["checkout", "--quiet", "-b", "other"]);
			fs::remove_dir_all(folder.join("place")).expect("removed");
			symlink("target", folder.join("place")).expect("a link");
			self.git(folder, &["add", "--all"]);
			self.git(folder, &["commit", "--quiet", "--message=a link"]);
			self.git(folder, &["checkout", "--quiet", "main"]);
		}
	}

	#[test]
	fn squash_test_undo_brings_a_folder_back_that_the_other_branch_replaced_by_a_link() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("folder to link");
		sandbox.with_a_folder_to_replace_by_a_link(&folder);
		let start = sandbox.snapshot(&folder);
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(squashed, Ok(Done::Merged(_))), "{squashed:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn squash_test_bytes_that_git_does_not_see_in_a_folder_that_a_link_replaces_are_not_lost() {
		let sandbox = Sandbox::new();
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n",
		)
		.expect("the config is written");
		let folder = sandbox.repository("work in the folder");
		fs::write(folder.join(".gitattributes"), "place/inside filter=without-output\n").expect("written");
		sandbox.with_a_folder_to_replace_by_a_link(&folder);
		// a filter of mine keeps the output of a run out of the repository, so it is in no commit
		let mine = b"output of a run\n";
		fs::write(folder.join("place/inside"), mine).expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(folder.join("place/inside")).ok().as_deref(), Some(&mine[..]), "{squashed:?} {undone:?}");
	}

	#[test]
	fn squash_test_file_that_i_took_out_of_the_index_and_kept_does_not_stop_the_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.to_squash("kept on disk", false);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "untouched"]);
		let start = sandbox.snapshot(&folder);
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(squashed, Ok(Done::Merged(_))), "{squashed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn squash_test_undo_waits_for_a_change_of_mine_that_decides_how_git_reads_the_file() {
		let sandbox = Sandbox::new();
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n",
		)
		.expect("the config is written");
		let folder = sandbox.committed("attributes", &[(".gitattributes", b"file text eol=crlf\n"), ("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "mine\n");
		// my change of the rules is not staged, and git writes files by the rules that are
		fs::write(folder.join(".gitattributes"), "file filter=without-output\n").expect("written");
		fs::write(folder.join("file"), b"1\n").expect("written");
		// git takes the file for unchanged, and remembers that once it was asked
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), " M .gitattributes");
		let start = sandbox.snapshot(&folder);
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(squashed, Ok(Done::Merged(_))), "{squashed:?}");
		// by my rule the file that git has just written looks changed, and git writes over no such file
		let left = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), left);
		// and once my change is out of the way, the undo works
		fs::write(folder.join(".gitattributes"), "file text eol=crlf\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Merge other"))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder).index, start.index);
		assert_eq!(fs::read(folder.join("file")).expect("there"), b"1\r\n");
	}

	#[test]
	fn squash_test_file_that_takes_the_place_of_a_folder_beside_a_link_is_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("a file");
		fs::create_dir(folder.join("place")).expect("a folder");
		sandbox.commit(&folder, "place/inside", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		fs::remove_dir_all(folder.join("place")).expect("removed");
		symlink("place", folder.join("a link")).expect("a link");
		sandbox.commit(&folder, "place", "a file now\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let start = sandbox.snapshot(&folder);
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(squashed, Ok(Done::Merged(_))), "{squashed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn squash_test_file_that_a_hook_wrote_is_not_written_over_and_one_that_it_took_away_comes_back() {
		for (hook, is_refused) in [("printf 'hook\\n' >> file", true), ("rm file", false)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("hook");
			let start = sandbox.snapshot(&folder);
			// the hook runs once the squash has written the file, so what it does is what the squash left
			Sandbox::with_hook(&folder, "post-merge", hook);
			let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(squashed, Ok(Done::Merged(_))), "{hook}: {squashed:?}");
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if is_refused {
				// git takes the file for changed, as it is, and what the hook wrote is in no commit
				assert!(matches!(undone, Err(GitError::Refused(_))), "{undone:?}");
				assert_eq!(sandbox.snapshot(&folder), left);
			} else {
				assert_eq!(undone, Ok(Done::Undone(String::from("Merge other"))));
				assert_eq!(sandbox.snapshot(&folder), start);
			}
		}
	}

	#[test]
	fn squash_test_undo_deletes_no_untracked_file_of_mine_that_a_hook_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook adds all");
		Sandbox::with_hook(&folder, "post-merge", "git add --all");
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(squashed.is_ok(), "{squashed:?}");
		assert_eq!(sandbox.tracked(&folder), "file\nmine");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(fs::read(folder.join("mine")).ok(), Some(b"nowhere else\n".to_vec()));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
	}

	#[test]
	fn squash_test_undo_deletes_no_untracked_file_that_a_hook_staged_before_git_failed() {
		// git fails after its hook ran, when everything is staged
		let fails = concat!(
			"case \"$*\" in 'merge --quiet'*)\n",
			"\tgit \"$@\" || exit\n",
			"\trm .git/SQUASH_MSG\n",
			"\techo 'fatal: could not write the message of the squash' >&2\n",
			"\texit 128;;\n",
			"esac\n",
			"exec git \"$@\"",
		);
		for diverged in [false, true] {
			let sandbox = Sandbox::with_program(fails);
			let folder = sandbox.to_squash("failed after the hook", diverged);
			Sandbox::with_hook(&folder, "post-merge", "git add --all");
			fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let failed = sandbox.apply(&folder, Sandbox::squash("other"));
			assert!(matches!(failed, Err(GitError::Refused(_))), "{diverged}: {failed:?}");
			assert_eq!(sandbox.staged(&folder, "mine"), b"nowhere else\n");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{diverged}"
			);
			assert_eq!(sandbox.snapshot(&folder).files, start.files, "{diverged}");
		}
	}

	#[test]
	fn squash_test_undo_deletes_no_untracked_file_that_a_hook_staged_along_with_a_conflict() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook stages a conflict");
		sandbox.commit(&folder, "file", "3\n");
		Sandbox::with_hook(&folder, "post-merge", "git add --all");
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		// git runs the hook after a squash that stopped, which leaves nothing in conflict and nothing that waits
		assert_eq!(sandbox.tracked(&folder), "file\nmine");
		assert_eq!(sandbox.staged(&folder, "mine"), b"nowhere else\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder).files, start.files);
	}

	#[test]
	fn squash_test_undo_where_git_solved_the_conflict_by_itself_as_i_solved_it_before() {
		// git can remember how i solved a conflict and stage that the next time, and it ends with an error all the same
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("solved before");
		sandbox.commit(&folder, "file", "3\n");
		sandbox.git(&folder, &["config", "rerere.enabled", "true"]);
		sandbox.git(&folder, &["config", "rerere.autoUpdate", "true"]);
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "other"]);
		assert!(!sandbox.run(merge).succeeded());
		sandbox.commit(&folder, "file", "both\n");
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		let start = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert_eq!(sandbox.staged(&folder, "file"), b"both\n");
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Merge other"))));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn squash_test_undo_where_my_own_way_to_compare_lines_merges_what_the_trial_could_not() {
		// git's trial of a merge leaves out `diff.algorithm`, which the merge itself goes by
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("my algorithm", &[("file", b"y\nz\nz\nz\nz\nz\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "y\nz\nz\nz\nz\ny\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "C\nz\ny\nz\nz\nz\n");
		sandbox.git(&folder, &["config", "diff.algorithm", "myers"]);
		let start = sandbox.snapshot(&folder);
		for action in
			[Sandbox::squash("other"), Action::CherryPick(vec![OsString::from("refs/heads/other")], Lands::Staged)]
		{
			let said = format!("{action:?}");
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{said}: {done:?}");
			assert_ne!(sandbox.snapshot(&folder), start, "{said}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{said}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{said}");
		}
	}

	#[test]
	fn squash_test_undo_after_a_cleanup_of_git_still_has_the_tree_that_it_goes_from() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("cleaned up");
		sandbox.commit(&folder, "untouched", "1\n");
		Sandbox::with_hook(&folder, "post-merge", "git add --all");
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		let squashed = sandbox.apply(&folder, Sandbox::squash("other"));
		assert!(squashed.is_ok(), "{squashed:?}");
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(fs::read(folder.join("mine")).ok(), Some(b"nowhere else\n".to_vec()));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
	}
}
