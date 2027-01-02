use {
	super::{file_row::FileRow, question::Question},
	crate::{
		git::{Action, AtStake, Repository, Worktree},
		jj::{self, Leaving},
		vcs::{Commit, FileState, FileStatus},
	},
	std::{
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// a worktree that goes with everything that is only there
impl Question {
	/// asks before a worktree is removed, and warns with a list of everything that would go with it
	pub fn remove_worktree(tree: &Worktree, stake: AtStake) -> Self {
		let name = tree.path.file_name().unwrap_or(tree.path.as_os_str());
		let name = FileRow::one_line(&name.to_string_lossy());
		let folder = FileRow::one_line(&tree.path.to_string_lossy());
		let branch = tree.branch.as_deref().map(Repository::short);
		let branch = branch.map(String::from_utf8_lossy);
		// a worktree without a commit can't be added again as it was, and there is no branch yet that could stay
		let (holds, undo) = match (&tree.commit, &branch) {
			(None, _) => (
				String::from("It's empty."),
				String::from("Undo can't bring the worktree back, because nothing was committed there yet."),
			),
			(Some(_), Some(branch)) => (
				format!("Everything in it is committed and the branch \u{201c}{branch}\u{201d} stays."),
				format!("Undo brings the worktree back in the same folder, on \u{201c}{branch}\u{201d}."),
			),
			(Some(commit), None) => (
				String::from("Everything in it is committed."),
				format!("Undo brings the worktree back in the same folder, at {}.", Commit::short(commit)),
			),
		};
		let (items, headings) = Self::at_stake(&stake);
		let text = if items.is_empty() {
			format!("Remove the worktree \u{201c}{name}\u{201d} and its folder \u{201c}{folder}\u{201d}? {holds} {undo}")
		} else {
			// what does come back of the list, so that nobody has to guess about the rest
			let mut back = Vec::new();
			// the other commits, such as the changes that a rebase put aside, are under no name that undo knows
			let mut listed = stake.commits.iter().map(|commit| &commit.hash);
			if branch.is_none() && listed.any(|hash| Some(hash) == tree.commit.as_ref()) {
				back.push("that commit with the ones before it");
			}
			if stake.locked.is_some() {
				back.push("the lock");
			}
			let rest = match (&tree.commit, &back[..]) {
				(None, _) => String::new(),
				(Some(_), []) => String::from(" Nothing on the list comes back with it."),
				(Some(_), back) => format!(" From the list, Undo only brings back {}.", back.join(" and ")),
			};
			format!(
				"If you remove the worktree \u{201c}{name}\u{201d} in \u{201c}{folder}\u{201d}, you lose everything listed below.\n\n{undo}{rest}"
			)
		};
		Self {
			items,
			headings,
			..Self::plain("Remove Worktree", text, "Remove Worktree", Action::RemoveWorktree(tree.path.clone(), stake))
		}
	}

	/// asks before a workspace is removed, where everything but what is listed is in its change by now
	pub fn remove_workspace(leaving: Leaving) -> Self {
		let name = FileRow::one_line(&leaving.name.to_string_lossy());
		let folder = leaving.folder.as_deref().unwrap_or(Path::new("")).to_string_lossy();
		let folder = FileRow::one_line(&folder);
		let change = match &leaving.change.revision {
			// jj lets go of a change that holds nothing
			Some(revision) if revision.is_empty && leaving.change.subject.is_empty() => {
				String::from("There are no edits in its change.")
			}
			Some(revision) => {
				let (id, words) = (revision.change.short(), revision.change.described(&leaving.change.subject));
				format!("Its change {id} \u{201c}{}\u{201d} stays in the history.", FileRow::one_line(&words))
			}
			None => String::new(),
		};
		let (mut items, mut headings) = (Vec::new(), Vec::new());
		let text = if leaving.stake.is_missing {
			format!(
				"jj can't find the folder of the workspace \u{201c}{name}\u{201d}. It may have been moved, or its disk isn't connected. Remove the workspace anyway? {change} Edits made there since jj last saved aren't in it."
			)
		} else {
			(items, headings) = Self::at_stake(&leaving.stake);
			let undo = "Undo brings the workspace back in the same folder.";
			match items.is_empty() {
				true => format!(
					"Remove the workspace \u{201c}{name}\u{201d} and its folder \u{201c}{folder}\u{201d}? {change} {undo}"
				),
				false => format!(
					"If you remove the workspace \u{201c}{name}\u{201d} in \u{201c}{folder}\u{201d}, you lose everything listed below.\n\n{change} {undo} Nothing on the list comes back with it."
				),
			}
		};
		Self {
			// no undo brings back what is listed
			is_final: !items.is_empty(),
			items,
			headings,
			..Self::plain("Remove Workspace", text, "Remove Workspace", jj::Action::RemoveWorkspace(Box::new(leaving)))
		}
	}

	/// git lists every file that it doesn't track by itself, and names a folder only where a repository is in it
	fn is_repository(file: &FileStatus) -> bool {
		file.path.as_os_str().as_bytes().ends_with(b"/")
	}

	/// everything that goes with a worktree, in groups below a heading each, with the places of the headings
	fn at_stake(stake: &AtStake) -> (Vec<String>, Vec<usize>) {
		let files = |wanted: fn(&FileStatus) -> bool| {
			let files = stake.files.iter().filter(|file| wanted(file));
			files.map(|file| file.path.clone()).collect::<Vec<_>>()
		};
		let named = |paths: &[PathBuf]| {
			let mut paths = paths.iter().collect::<Vec<_>>();
			paths.sort_by_cached_key(|path| FileStatus::by_name(path));
			let names = paths.into_iter().map(|path| FileRow::one_line(&path.to_string_lossy()).to_string());
			names.collect::<Vec<_>>()
		};
		let counted = |heading: &str, names: Vec<String>| {
			let heading = format!("{heading} ({})", names.len());
			(!names.is_empty()).then_some((heading, names))
		};
		let alone = |heading: &str, is_so: bool| is_so.then(|| (String::from(heading), Vec::<String>::new()));
		let commits = stake.commits.iter().map(Self::named).collect::<Vec<_>>();
		let reason = stake.locked.iter().map(|reason| {
			let reason = reason.to_string_lossy();
			FileRow::one_line(&reason).to_string()
		});
		let undoable = match stake.undo_entries.len() {
			0 => None,
			1 => Some(String::from("Undo for 1 action there")),
			count => Some(format!("Undo for {count} actions there")),
		};
		let groups = [
			stake.is_missing.then(|| {
				let why = "It may have been moved, or its disk isn't connected";
				let unseen = "Gooey can't see what's in it, and what Git keeps for it is deleted too";
				let words = vec![String::from(why), String::from(unseen)];
				(String::from("Its folder is missing"), words)
			}),
			// the most that can be lost here, so a long list of files must not push it out of sight
			counted(
				"Repositories inside it, with all their commits",
				named(&[files(Self::is_repository), stake.repositories.clone()].concat()),
			),
			counted("Uncommitted changes", named(&files(|file| file.state != FileState::Untracked))),
			counted(
				"Untracked files",
				named(&files(|file| file.state == FileState::Untracked && !Self::is_repository(file))),
			),
			counted("Changes that Git doesn't show", named(&stake.hidden)),
			counted("Ignored files", named(&stake.ignored)),
			counted("Commits on no branch", commits),
			alone("A merge, rebase or something like it in progress", stake.is_in_progress),
			stake.locked.is_some().then(|| {
				let reason = reason.filter(|reason| !reason.is_empty());
				(String::from("It's locked"), reason.collect())
			}),
			undoable.map(|heading| (heading, Vec::new())),
			alone("Its own settings", stake.has_own_settings),
		];
		let (mut items, mut headings) = (Vec::new(), Vec::new());
		for (heading, names) in groups.into_iter().flatten() {
			headings.push(items.len());
			items.push(heading);
			items.extend(names);
		}
		(items, headings)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Question,
		crate::{
			git::{Action, AtStake, Worktree},
			sandbox::Sandbox,
			vcs::{Commit, FileState, FileStatus},
		},
		std::{
			ffi::OsString,
			fs,
			path::{Path, PathBuf},
		},
	};

	impl Question {
		/// the question about the worktree in a folder, as git says it is now
		fn of_worktree(sandbox: &Sandbox, repository: &Path, folder: &Path) -> Self {
			let repository = sandbox.open(repository);
			let trees = smol::block_on(repository.worktrees()).expect("a list");
			let tree = trees.into_iter().find(|tree| tree.path == folder);
			let stake = smol::block_on(repository.at_stake(folder)).expect("what is at stake");
			Self::remove_worktree(&tree.expect("listed"), stake)
		}
	}

	fn tree(branch: Option<&str>, commit: Option<&str>) -> Worktree {
		Worktree {
			path: PathBuf::from("/code/tree"),
			branch: branch.map(|branch| format!("refs/heads/{branch}").into_bytes()),
			commit: commit.map(String::from),
			..Worktree::default()
		}
	}

	#[test]
	fn remove_worktree_test_with_nothing_at_stake_it_is_a_plain_question_that_names_undo() {
		let asked = Question::remove_worktree(&tree(Some("a/b"), Some("c")), AtStake::default());
		assert_eq!(asked.items, Vec::<String>::new());
		assert_eq!(
			asked.text,
			"Remove the worktree \u{201c}tree\u{201d} and its folder \u{201c}/code/tree\u{201d}? Everything in it is committed and the branch \u{201c}a/b\u{201d} stays. Undo brings the worktree back in the same folder, on \u{201c}a/b\u{201d}."
		);
		// a folder with line feeds in its name starts no sentence of its own in the question
		let broken = Worktree { path: PathBuf::from("/code/two\n\nlines"), ..tree(Some("a/b"), Some("c")) };
		let asked = Question::remove_worktree(&broken, AtStake::default());
		assert_eq!(
			asked.text,
			"Remove the worktree \u{201c}two\u{21b5}\u{21b5}lines\u{201d} and its folder \u{201c}/code/two\u{21b5}\u{21b5}lines\u{201d}? Everything in it is committed and the branch \u{201c}a/b\u{201d} stays. Undo brings the worktree back in the same folder, on \u{201c}a/b\u{201d}."
		);
		// what is removed is the folder as it is named
		assert!(matches!(asked.action.git(), Some(Action::RemoveWorktree(folder, _)) if *folder == broken.path));
	}

	#[test]
	fn remove_worktree_test_everything_at_stake_has_a_heading_and_a_name_and_nothing_is_left_out() {
		let file = |path: &str, state: FileState| FileStatus {
			path: PathBuf::from(path),
			original: None,
			state,
			submodule: false,
			is_gone: false,
		};
		let stake = AtStake {
			files: vec![
				file("edited", FileState::Changed { staged: None, unstaged: Some(crate::vcs::Change::Modified) }),
				file("two\nlines", FileState::Untracked),
				file("Capital", FileState::Untracked),
				file("a letter", FileState::Untracked),
			],
			commits: vec![Commit {
				hash: String::from("0123456789abcdef"),
				edges: Vec::new(),
				author: OsString::new(),
				email: OsString::new(),
				subject: OsString::from("only here"),
				authored: None,
				revision: None,
			}],
			ignored: vec![PathBuf::from("target/")],
			repositories: vec![PathBuf::from("vendor/lib/")],
			hidden: vec![PathBuf::from("marked")],
			locked: Some(OsString::from("on the usb disk")),
			is_in_progress: true,
			has_own_settings: true,
			undo_entries: vec![2, 1],
			is_missing: false,
		};
		let checked_out = tree(None, Some("0123456789abcdef"));
		let asked = Question::remove_worktree(&checked_out, stake.clone());
		let listed = [
			(true, "Repositories inside it, with all their commits (1)"),
			(false, "vendor/lib/"),
			(true, "Uncommitted changes (1)"),
			(false, "edited"),
			(true, "Untracked files (3)"),
			(false, "a letter"),
			(false, "Capital"),
			(false, "two\u{21b5}lines"),
			(true, "Changes that Git doesn't show (1)"),
			(false, "marked"),
			(true, "Ignored files (1)"),
			(false, "target/"),
			(true, "Commits on no branch (1)"),
			(false, "01234567 only here"),
			(true, "A merge, rebase or something like it in progress"),
			(true, "It's locked"),
			(false, "on the usb disk"),
			(true, "Undo for 2 actions there"),
			(true, "Its own settings"),
		];
		let items = asked.items.iter().enumerate();
		let items = items.map(|(place, item)| (asked.headings.contains(&place), item.as_str()));
		assert_eq!(items.collect::<Vec<_>>(), listed);
		assert_eq!(
			asked.text,
			"If you remove the worktree \u{201c}tree\u{201d} in \u{201c}/code/tree\u{201d}, you lose everything listed below.\n\nUndo brings the worktree back in the same folder, at 01234567. From the list, Undo only brings back that commit with the ones before it and the lock."
		);
		// the very list that was shown is what the removal is held to
		assert!(
			matches!(asked.action.git(), Some(Action::RemoveWorktree(folder, agreed)) if folder == Path::new("/code/tree") && *agreed == stake)
		);
	}

	#[test]
	fn remove_worktree_test_undo_is_never_promised_where_it_can_not_keep_the_word() {
		let locked = AtStake { locked: Some(OsString::new()), ..AtStake::default() };
		let never = "Undo can't bring the worktree back, because nothing was committed there yet.";
		for stake in [AtStake::default(), locked] {
			let asked = Question::remove_worktree(&tree(Some("new"), None), stake);
			assert!(asked.text.ends_with(never), "{}", asked.text);
		}
		// commits beside a branch are not the ones that are checked out, and none of those comes back
		let beside = AtStake { undo_entries: vec![1], ..AtStake::default() };
		let asked = Question::remove_worktree(&tree(Some("a"), Some("c")), beside);
		assert!(asked.text.ends_with("Nothing on the list comes back with it."), "{}", asked.text);
	}

	#[test]
	fn remove_worktree_test_change_that_a_rebase_put_aside_is_never_promised_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("aside");
		sandbox.commit(&folder, "file", "3\n");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		sandbox.commit(&tree, "second", "1\n");
		fs::write(tree.join("second"), "nowhere else\n").expect("written");
		sandbox.stops(&tree, &["rebase", "--autostash", "main"]);
		let asked = Question::of_worktree(&sandbox, &folder, &tree);
		// git makes a commit of what was staged beside the one of the change
		let commits = String::from("Commits on no branch (2)");
		assert!(asked.items.contains(&commits), "{:?}", asked.items);
		assert!(asked.text.ends_with("Nothing on the list comes back with it."), "{}", asked.text);
	}

	#[test]
	fn remove_worktree_test_real_worktree_with_files_and_one_whose_folder_is_gone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("asked");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let nothing = Question::of_worktree(&sandbox, &folder, &tree);
		assert_eq!(nothing.items, Vec::<String>::new());
		Sandbox::ignoring(&folder, "target\n");
		fs::write(tree.join("file"), "changed\n").expect("written");
		fs::write(tree.join("target"), "x\n").expect("written");
		fs::write(tree.join("-notes"), "mine\n").expect("written");
		assert_eq!(
			Question::of_worktree(&sandbox, &folder, &tree).items,
			["Uncommitted changes (1)", "file", "Untracked files (1)", "-notes", "Ignored files (1)", "target",]
		);
		fs::rename(&tree, sandbox.root().join("elsewhere")).expect("moved");
		let missing = Question::of_worktree(&sandbox, &folder, &tree);
		assert_eq!(missing.items[0], "Its folder is missing");
	}

	#[test]
	fn remove_worktree_test_repository_inside_is_not_passed_off_as_a_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("around");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let own = sandbox.committed("own", &[("file", b"nowhere else\n")]);
		fs::rename(own, tree.join("own")).expect("moved");
		fs::write(tree.join("notes"), "mine\n").expect("written");
		assert_eq!(
			Question::of_worktree(&sandbox, &folder, &tree).items,
			["Repositories inside it, with all their commits (1)", "own/", "Untracked files (1)", "notes",]
		);
	}

	#[test]
	fn remove_worktree_test_branch_without_a_commit_is_not_said_to_stay_because_it_goes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unborn", &[("file", b"1\n")]);
		let add = ["worktree", "add", "--quiet", "--orphan", "-b", "new", "../tree"];
		sandbox.git(&folder, &add);
		let asked = Question::of_worktree(&sandbox, &folder, &sandbox.root().join("tree"));
		sandbox.apply(&folder, asked.action.clone()).expect("removed");
		let left = sandbox.text(&folder, &["branch", "--format=%(refname:short)"]);
		assert_eq!(left, "main");
		let promise = "the branch \u{201c}new\u{201d} stays";
		assert!(!asked.text.contains(promise), "{}", asked.text);
	}
}
