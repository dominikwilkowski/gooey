use {
	super::{Action, MergeCommit, NewWorktree, PushTo, TreeBranch},
	crate::vcs::{Commit, FileDiff, References},
	std::{
		ffi::OsString,
		path::{Path, PathBuf},
		slice,
	},
};

/// where a change takes place, which decides when the sidebar shows it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
	Fetch,
	/// a fetch that nobody asked for, which says nothing but what its line does
	BackgroundFetch,
	Pull,
	Push,
	/// the files move to another commit
	CheckOut,
	/// only what is staged changes, which the lists of the files show by themselves
	Index,
	Local,
}

/// a change in words
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Described {
	pub reach: Reach,
	/// what is said while it waits or runs, once it is over, and in front of what a failure is about
	pub words: [&'static str; 3],
	/// what it is about, such as the remote and, where only one is meant, the branch there
	pub what: String,
}

/// what a change can bring with it, which others have to know before it is over
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Consequences {
	/// whether nobody asked for it, and so nobody waits for it
	pub in_background: bool,
	/// the branch that it goes to
	pub switches_to: Option<OsString>,
	/// whether something else can be checked out because of it
	pub moves_head: bool,
	/// whether a push that asks nothing can go somewhere else because of it
	pub moves_push: bool,
	/// whether it can end in a conflict that only git's own words tell of, while a rebase has an error for that
	pub can_stop_at_a_conflict: bool,
	/// the new branch that is there once it is done
	pub makes_branch: Option<OsString>,
	pub makes_tree: Option<PathBuf>,
	/// the old name of a branch and its new one
	pub renames: Option<(OsString, OsString)>,
	/// a branch or a tag, named in full
	pub deletes: Option<OsString>,
}

impl Action {
	fn files(paths: &[PathBuf]) -> String {
		match paths {
			[path] => path.display().to_string(),
			paths => format!("{} files", paths.len()),
		}
	}

	fn lines(diff: &FileDiff) -> String {
		let path = diff.new_path.as_ref().or(diff.old_path.as_ref());
		let path = path.map(|path| path.display().to_string());
		format!("lines in {}", path.unwrap_or_default())
	}

	/// a change in words, as far as it can be told before git is asked
	pub fn described(&self, references: &References, undoing: &str) -> Described {
		const STAGE: [&str; 3] = ["Staging", "Staged", "Stage failed:"];
		const UNSTAGE: [&str; 3] = ["Unstaging", "Unstaged", "Unstage failed:"];
		const FETCH: [&str; 3] = ["Fetching", "Fetched", "Fetch failed:"];
		const PUSH: [&str; 3] = ["Pushing", "Pushed", "Push failed:"];
		const DELETE: [&str; 3] = ["Deleting", "Deleted", "Delete failed:"];
		const DROP: [&str; 3] = ["Dropping", "Dropped", "Drop failed:"];
		const DISCARD: [&str; 3] = ["Discarding", "Discarded", "Discard failed:"];
		let said = |reach, words, what| Described { reach, words, what };
		let local = |words, what| said(Reach::Local, words, what);
		let index = |words, what| said(Reach::Index, words, what);
		let check_out = |done, name: &OsString| {
			let words = ["Checking out", done, "Check Out failed:"];
			said(Reach::CheckOut, words, Commit::short_name(name))
		};
		let remote = |name: &OsString| name.to_string_lossy().into_owned();
		let folder = |path: &Path| {
			let name = path.file_name().unwrap_or(path.as_os_str());
			name.to_string_lossy().into_owned()
		};
		match self {
			Self::Stage(paths) => index(STAGE, Self::files(paths)),
			Self::StageUntracked(path, _) => index(STAGE, path.display().to_string()),
			Self::StageAll => index(STAGE, String::from("all changes")),
			Self::StageLines(diff, _) => index(STAGE, Self::lines(diff)),
			Self::Unstage(paths) => index(UNSTAGE, Self::files(paths)),
			Self::UnstageAll => index(UNSTAGE, String::from("all changes")),
			Self::UnstageLines(diff, _) => index(UNSTAGE, Self::lines(diff)),
			Self::Commit(..) => local(["Committing", "Committed", "Commit failed"], String::new()),
			Self::Amend(..) => local(["Amending", "Amended", "Amend failed"], String::new()),
			Self::Fetch(from) => {
				let what = match (&from.remote, &references.remotes[..]) {
					(Some(remote), _) | (None, [remote]) => remote.to_string_lossy().into_owned(),
					_ => String::from("all remotes"),
				};
				said(Reach::Fetch, FETCH, what)
			}
			Self::FetchInBackground => {
				let what = match &references.fetched_unasked()[..] {
					[remote] => remote.to_string_lossy().into_owned(),
					remotes if remotes.len() == references.remotes.len() => String::from("all remotes"),
					remotes => format!("{} remotes", remotes.len()),
				};
				said(Reach::BackgroundFetch, FETCH, what)
			}
			Self::Pull(from) => {
				let followed = || references.place(&references.followed()?.to_string_lossy());
				let place = from.place.clone().or_else(followed);
				let what = place.map(|place| place.to_string()).unwrap_or_default();
				said(Reach::Pull, ["Pulling", "Pulled", "Pull failed:"], what)
			}
			Self::Push(push) => said(Reach::Push, PUSH, push.place.to_string()),
			Self::QuickPush => said(Reach::Push, PUSH, String::from("HEAD")),
			Self::ForcePush(shown) => said(Reach::Push, PUSH, shown.push.place.to_string()),
			Self::Switch(name) | Self::CheckOut(name) | Self::CheckOutRevision(name) => check_out("Checked out", name),
			Self::CreateBranch(new) if new.checks_out => check_out("Created branch", &new.name),
			Self::CreateBranch(new) => {
				local(["Creating branch", "Created branch", "Create Branch failed:"], Commit::short_name(&new.name))
			}
			Self::RenameBranch { from, to } => {
				local(["Renaming", "Renamed", "Rename failed:"], format!("{} to {}", from.display(), to.display()))
			}
			Self::DeleteBranch(name, _) | Self::DeleteTag(name) => local(DELETE, Commit::short_name(name)),
			Self::DeleteStash(_) => local(DROP, String::from("stash")),
			Self::Track { branch, followed } => {
				let what = Commit::short_name(followed.as_ref().unwrap_or(branch));
				let words = match followed {
					Some(_) => ["Tracking", "Tracking", "Tracking failed:"],
					None => ["Removing tracking from", "Removed tracking from", "Tracking failed:"],
				};
				local(words, what)
			}
			Self::DeleteRemoteBranch(shown) => {
				let place = &shown.place;
				let what = format!("{} on {}", Commit::short_name(&place.branch), remote(&place.remote));
				said(Reach::Push, DELETE, what)
			}
			Self::RenameRemoteBranch(shown, to) => {
				let place = &shown.place;
				let (from, on) = (Commit::short_name(&place.branch), remote(&place.remote));
				said(Reach::Push, ["Renaming", "Renamed", "Rename failed:"], format!("{from} to {} on {on}", to.display()))
			}
			Self::Merge(name, MergeCommit::Never) => {
				local(["Squashing", "Squashed", "Squash failed:"], Commit::short_name(name))
			}
			Self::Merge(name, _) => local(["Merging", "Merged", "Merge failed:"], Commit::short_name(name)),
			Self::CherryPick(commits, _) => {
				let what = match &commits[..] {
					[commit] => Commit::short_name(commit),
					commits => format!("{} commits", commits.len()),
				};
				local(["Cherry-picking", "Cherry-picked", "Cherry-pick failed:"], what)
			}
			Self::Revert(commit, _) => local(["Reverting", "Reverted", "Revert failed:"], Commit::short_name(commit)),
			Self::Rebase(onto, _) => local(["Rebasing onto", "Rebased onto", "Rebase failed:"], Commit::short_name(onto)),
			Self::Reset { to, .. } => local(["Resetting to", "Reset to", "Reset failed:"], Commit::short_name(to)),
			Self::ContinueRebase(shown) => local(["Continuing", "Finished", "Continue failed:"], shown.operation.to_string()),
			Self::Abort(shown) => local(["Aborting", "Aborted", "Abort failed:"], shown.operation.to_string()),
			Self::CreateTag(new) => {
				local(["Creating tag", "Created tag", "Create Tag failed:"], Commit::short_name(&new.name))
			}
			Self::Discard(paths, _) => local(DISCARD, Self::files(paths)),
			Self::DiscardLines(diff, _) => local(DISCARD, Self::lines(diff)),
			Self::Resolve(solution) => {
				local(["Resolving", "Resolved", "Resolve failed:"], solution.path().display().to_string())
			}
			Self::Reopen(shown) => {
				local(["Reopening conflict in", "Reopened conflict in", "Reopen failed:"], shown.path.display().to_string())
			}
			Self::Trash(paths) => local(["Moving to Trash:", "Moved to Trash:", "Move to Trash failed:"], Self::files(paths)),
			Self::SaveStash { paths, .. } if paths.is_empty() => {
				local(["Stashing", "Stashed", "Stash failed"], String::new())
			}
			Self::SaveStash { paths, .. } => local(["Stashing", "Stashed", "Stash failed:"], Self::files(paths)),
			Self::WithStash { then, .. } => then.described(references, undoing),
			Self::ApplyStash { .. } => local(["Applying", "Applied", "Apply failed:"], String::from("stash")),
			Self::ApplyStashedFile { file, .. } => {
				local(["Applying", "Applied", "Apply failed:"], Self::files(slice::from_ref(&file.path)))
			}
			Self::Ignore(new, _) => local(["Ignoring", "Ignored", "Ignore failed:"], new.to_string()),
			Self::Configure(_) => local(["Changing settings", "Settings changed", "Changing settings failed"], String::new()),
			Self::AddRemote { name, .. } => local(["Adding remote", "Added remote", "Add Remote failed:"], remote(name)),
			Self::EditRemote { shown, .. } => {
				local(["Editing remote", "Edited remote", "Edit Remote failed:"], remote(&shown.name))
			}
			Self::RenameRemote { from, to } => local(
				["Renaming remote", "Renamed remote", "Rename Remote failed:"],
				format!("{} to {}", from.display(), to.display()),
			),
			Self::RemoveRemote(name) => local(["Removing remote", "Removed remote", "Remove Remote failed:"], remote(name)),
			Self::CreateWorktree(new) => {
				local(["Adding worktree", "Added worktree", "Add Worktree failed:"], folder(&new.folder))
			}
			Self::RemoveWorktree(tree, _) => {
				local(["Removing worktree", "Removed worktree", "Remove Worktree failed:"], folder(tree))
			}
			Self::InitializeSubmodule(path) => local(
				["Initializing submodule", "Initialized submodule", "Initialize Submodule failed:"],
				path.display().to_string(),
			),
			Self::UpdateSubmodule(path) => {
				local(["Updating submodule", "Updated submodule", "Update Submodule failed:"], path.display().to_string())
			}
			Self::Undo(_) => local(["Undoing:", "Undone:", "Undo failed:"], String::from(undoing)),
			Self::UndoTo(shown) => local(
				["Undoing:", "Undone:", "Undo failed:"],
				match shown.len() {
					0 | 1 => String::from(undoing),
					actions => format!("{actions} actions"),
				},
			),
		}
	}

	/// what it can bring with it, where a change behind a stash brings the same as without one
	pub fn consequences(&self) -> Consequences {
		let mut all = Consequences::default();
		match self {
			Self::WithStash { then, .. } => return then.consequences(),
			Self::FetchInBackground => all.in_background = true,
			Self::Switch(branch) | Self::CheckOutRevision(branch) => {
				all.switches_to = Some(branch.clone());
				all.moves_head = true;
			}
			Self::CheckOut(_) | Self::Undo(_) | Self::UndoTo(_) => all.moves_head = true,
			Self::CreateBranch(new) => {
				all.makes_branch = Some(new.name.clone());
				all.moves_head = new.checks_out;
			}
			Self::CreateWorktree(NewWorktree { folder, branch }) => {
				all.makes_tree = Some(folder.clone());
				if let TreeBranch::New { name, .. } = branch {
					all.makes_branch = Some(name.clone());
				}
			}
			Self::RenameBranch { from, to } => {
				all.renames = Some((from.clone(), to.clone()));
				all.moves_push = true;
			}
			Self::Track { .. }
			| Self::RenameRemote { .. }
			| Self::RenameRemoteBranch(..)
			| Self::Push(PushTo { follows: true, .. }) => all.moves_push = true,
			Self::DeleteBranch(name, _) => all.deletes = Some(References::full("refs/heads", name)),
			Self::DeleteTag(name) => all.deletes = Some(References::full("refs/tags", name)),
			Self::Merge(..) | Self::Pull(_) | Self::CherryPick(..) | Self::Revert(..) => all.can_stop_at_a_conflict = true,
			_ => {}
		}
		all.moves_push |= all.moves_head;
		all
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			git::{
				Action, Consequences, FetchFrom, MergeCommit, NewBranch, NewWorktree, OwnCommits, PullFrom, PushTo, TreeBranch,
			},
			sandbox::Sandbox,
			vcs::{Place, References},
		},
		std::{ffi::OsString, path::PathBuf},
	};

	#[test]
	fn described_test_change_is_named_by_what_it_does_and_to_what() {
		let hash = "0123456789abcdef".repeat(4);
		let word = |text: &str| OsString::from(text);
		let create = |checks_out: bool| {
			Action::CreateBranch(NewBranch { name: word("topic"), start: word("main"), tracks: false, checks_out })
		};
		let stashed = |then: Action| Action::WithStash { message: String::new(), reapplies: true, then: Box::new(then) };
		let merge = |name: &str| Action::Merge(word(name), MergeCommit::WhenNeeded);
		for (action, words) in [
			(Action::Switch(word("feature/long name")), "Checking out feature/long name"),
			(Action::CheckOut(word(&hash)), "Checking out 01234567"),
			(Action::CheckOutRevision(word(&hash[..40])), "Checking out 01234567"),
			// a name of these letters alone is no hash
			(Action::CheckOutRevision(word("decade")), "Checking out decade"),
			(create(true), "Checking out topic"),
			(stashed(Action::Switch(word("topic"))), "Checking out topic"),
			(create(false), "Creating branch topic"),
			(stashed(Action::Pull(PullFrom::default())), "Pulling"),
			(Action::StageAll, "Staging all changes"),
			(Action::Stage(vec![PathBuf::from("a"), PathBuf::from("b")]), "Staging 2 files"),
			(merge("refs/heads/topic"), "Merging topic"),
			(merge("refs/remotes/origin/a/b"), "Merging origin/a/b"),
			(Action::SaveStash { message: String::new(), untracked: false, paths: Vec::new() }, "Stashing"),
		] {
			let said = action.described(&References::default(), "");
			assert_eq!(format!("{} {}", said.words[0], said.what).trim_end(), words);
		}
	}

	#[test]
	fn described_test_remote_and_branch_are_told_before_git_is_asked_and_never_made_up() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("named");
		let read = || smol::block_on(sandbox.open(&folder).references()).expect("references");
		let references = read();
		let next = Place { remote: OsString::from("fork"), branch: OsString::from("refs/heads/next") };
		let pull = |place: Option<Place>| Action::Pull(PullFrom { place, rebases: false });
		let fetch = |remote: Option<&str>| Action::Fetch(FetchFrom { remote: remote.map(OsString::from), prunes: false });
		let put_aside = Action::WithStash { message: String::new(), reapplies: false, then: Box::new(pull(None)) };
		for (action, expected) in [
			(Action::Push(PushTo::main()), "origin refs/heads/main"),
			(pull(Some(next)), "fork refs/heads/next"),
			(pull(None), "origin refs/heads/main"),
			(put_aside, "origin refs/heads/main"),
			(fetch(Some("fork")), "fork"),
			(fetch(None), "origin"),
		] {
			let named = action.described(&references, "").what;
			assert_eq!(named, expected, "{action:?}");
		}
		sandbox.git(&folder, &["remote", "add", "fork", "nowhere"]);
		assert_eq!(fetch(None).described(&read(), "").what, "all remotes");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(pull(None).described(&read(), "").what, "");
	}

	#[test]
	fn consequences_test_change_behind_a_stash_has_those_of_the_change() {
		let switch = Action::Switch(OsString::from("topic"));
		let expected = Consequences {
			switches_to: Some(OsString::from("topic")),
			moves_head: true,
			moves_push: true,
			..Consequences::default()
		};
		assert_eq!(switch.consequences(), expected);
		let stashed = Action::WithStash { message: String::new(), reapplies: true, then: Box::new(switch) };
		assert_eq!(stashed.consequences(), expected);
	}

	#[test]
	fn consequences_test_new_branch_is_known_also_where_a_worktree_makes_it() {
		let (name, start) = (OsString::from("topic"), OsString::from("main"));
		let new = NewBranch { name: name.clone(), start: start.clone(), tracks: false, checks_out: false };
		let branch = Action::CreateBranch(new).consequences();
		assert_eq!(branch, Consequences { makes_branch: Some(name.clone()), ..Consequences::default() });
		let folder = PathBuf::from("/elsewhere");
		let tree = |branch| Action::CreateWorktree(NewWorktree { folder: folder.clone(), branch }).consequences();
		let made = tree(TreeBranch::New { name: name.clone(), start, tracks: false });
		assert_eq!((made.makes_branch, made.makes_tree), (Some(name.clone()), Some(folder.clone())));
		let there = tree(TreeBranch::Existing(name));
		assert_eq!((there.makes_branch, there.makes_tree), (None, Some(folder.clone())));
	}

	#[test]
	fn consequences_test_deleted_names_are_full() {
		let branch = Action::DeleteBranch(OsString::from("topic"), OwnCommits::Keep);
		assert_eq!(branch.consequences().deletes, Some(OsString::from("refs/heads/topic")));
		let tag = Action::DeleteTag(OsString::from("v1"));
		assert_eq!(tag.consequences().deletes, Some(OsString::from("refs/tags/v1")));
	}
}
