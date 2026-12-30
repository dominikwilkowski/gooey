use {
	super::{Commit, Done, GitError, Place, Repository, branches::OnDisk},
	crate::command::{Effect, Invocation},
	std::{
		ffi::{OsStr, OsString},
		os::unix::ffi::{OsStrExt, OsStringExt},
	},
};

/// a branch of a remote whose name is about to go there, with what that means, as far as the last fetch knows
/// the warning shows it, and the name only goes while every part of it still holds
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedBranch {
	/// as the lists show it, with its remote in front
	pub name: OsString,
	pub place: Place,
	/// the commit that the branch was at when it was last fetched, and the only one that its name goes from
	pub commit: String,
	/// the commits that no other branch, remote branch or tag here holds, newest first
	pub only_there: Vec<Commit>,
	/// whether this repository holds only a part of its history, so that the list above can lack some
	pub is_partial: bool,
	/// the branches of mine that follow it
	pub followers: Vec<OsString>,
	/// whether others build on it, because it is main or the default of a remote, or may be
	pub on_main: bool,
}

impl Repository {
	/// a push that gives a commit another name on the remote, takes a name away or replaces commits there, so none of
	/// the tags and submodules goes with it that settings can have a push send along
	pub(super) const NAMING: [&'static str; 3] = ["push", "--no-follow-tags", "--no-recurse-submodules"];

	/// what goes with the name of a branch on its remote, for the warning before it is deleted or renamed there
	pub async fn shared_branch(&self, name: &OsStr) -> Result<SharedBranch, GitError> {
		let references = self.references().await?;
		let mut branches = references.remote_branches.iter();
		let branch = branches.find(|branch| branch.name == name);
		let branch = branch.ok_or(GitError::NoSuchReference)?;
		let place = references.place_of(branch).ok_or(GitError::NoSuchReference)?;
		let here = [b"refs/remotes/", name.as_bytes()].concat();
		// a name that only points at this one, as the default of a remote does, holds nothing of its own
		let pointers = self.listed_under("refs/remotes").await?.into_iter();
		let pointers = pointers.filter(|listed| listed.points_at == here);
		let but = [here.clone()].into_iter().chain(pointers.map(|listed| listed.name)).flat_map(|name| {
			let name = name.strip_prefix(b"refs/remotes/").unwrap_or(&name);
			[b"--exclude=", name, b"\n"].concat()
		});
		let others = [branch.commit.as_bytes(), b"\n--not\n--branches\n--tags\n", &but.collect::<Vec<_>>(), b"--remotes\n"];
		let whole = match self.has_whole_history().await {
			Err(GitError::PartOfTheHistory | GitError::Grafted) => false,
			whole => whole.map(|()| true)?,
		};
		let mine = references.branches.iter();
		let followers = mine.filter(|mine| mine.follows.as_ref() == Some(&place));
		Ok(SharedBranch {
			name: name.to_owned(),
			commit: branch.commit.clone(),
			only_there: self.listed_as_shared(others.concat()).await?,
			is_partial: !whole,
			followers: followers.map(|mine| mine.name.clone()).collect(),
			on_main: self.has_a_main_branch(&[Self::short(place.branch.as_bytes())]).await?,
			place,
		})
	}

	/// takes a branch off its remote, exactly as the warning showed it
	/// others can have built on it, so there is nothing to undo
	pub(super) async fn delete_remote_branch(&self, shown: &SharedBranch) -> Result<Done, GitError> {
		self.is_still_as(shown).await?;
		let branch = &shown.place.branch;
		let options = [&Self::NAMING[..], &["--quiet", "--delete"]].concat();
		let delete = Invocation::git(Effect::Writes, &self.folder, &options);
		// the remote refuses where the branch is no longer at the commit that was shown
		let delete = Self::for_no_other_name(delete, branch)?.lease(branch, &shown.commit)?;
		let delete = delete.operand(&shown.place.remote)?.operand(branch)?;
		self.succeed(delete).await?;
		Ok(Done::Quietly)
	}

	/// gives a branch another name on its remote, for which git takes both changes in one push
	/// the remote makes both or none, so a push that is refused or stopped never leaves the branch there twice
	pub(super) async fn rename_remote_branch(&self, shown: &SharedBranch, to: &OsStr) -> Result<Done, GitError> {
		self.is_still_as(shown).await?;
		let Place { remote, branch: old } = &shown.place;
		let new = OsString::from_vec(Self::reference_of(to));
		// where the names are packed, git sees no `Topic` beside `topic` and writes it, and that file is then read
		// for the other name too, or deleted as the old one, there and in what is kept of the remote here
		let references = self.references().await?;
		let known = references.remote_branches.iter();
		let known = known.filter_map(|branch| references.place_of(branch));
		for known in known.filter(|known| known.remote == *remote && known.branch != new) {
			if self.on_disk(known.branch.as_bytes(), new.as_bytes())? == OnDisk::OneFile {
				return Err(GitError::OneFileThere);
			}
		}
		let gives = [shown.commit.as_bytes(), b"^{commit}:", new.as_bytes()].concat();
		let takes = [b":", old.as_bytes()].concat();
		let push = |effect, options: &[&'static str]| {
			let options = [&Self::NAMING[..], &["--atomic"], options].concat();
			let push = Invocation::git(effect, &self.folder, &options);
			let push = Self::for_no_other_name(push, &new)?.absent(&new)?;
			let push = Self::for_no_other_name(push, old)?.lease(old, &shown.commit)?;
			let push = push.operand(remote)?.operand(OsStr::from_bytes(&gives))?;
			push.operand(OsStr::from_bytes(&takes))
		};
		// where the new name is there and at this very commit, git has nothing to send for it and would only take
		// the old one away, so it first says what it would do, in the one form that tells this apart
		let trial = push(Effect::Reads, &["--dry-run", "--porcelain"])?;
		let trial = self.succeed(trial).await;
		let said = match &trial {
			Ok(said) | Err(GitError::Refused(said)) => &said.output[..],
			Err(_) => &[],
		};
		let mut lines = said.split(|byte| *byte == b'\n');
		if lines.any(|line| match line.split(|byte| *byte == b'\t').collect::<Vec<_>>()[..] {
			[b"=", ..] => true,
			[b"!", names, reason] => !names.starts_with(b"(delete)") && reason.ends_with(b"(stale info)"),
			_ => false,
		}) {
			return Err(GitError::NameTakenThere);
		}
		trial?;
		self.succeed(push(Effect::Writes, &["--quiet"])?).await?;
		for follower in &shown.followers {
			let setting = [b"branch.", follower.as_bytes(), b".merge"].concat();
			// a branch can follow several, of which the others stay as they are
			let options = ["config", "--local", "--fixed-value", "--replace-all"];
			let follow = Invocation::git(Effect::Writes, &self.folder, &options)
				.as_spelled()
				.operand(OsStr::from_bytes(&setting))?
				.value(&new)
				.value(old);
			let followed = self.succeed(follow).await;
			followed.map_err(|cause| GitError::StillFollowsTheOldName(Box::new(cause)))?;
		}
		Ok(Done::Quietly)
	}

	/// refuses where a fetch or a change here since would have the name go with something that nobody was shown
	async fn is_still_as(&self, shown: &SharedBranch) -> Result<(), GitError> {
		match self.shared_branch(&shown.name).await? == *shown {
			true => Ok(()),
			false => Err(GitError::NotAsShown),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::SharedBranch,
		crate::{
			command::{Effect, Invocation, InvocationError},
			git::{Action, Done, GitError, OwnCommits},
			sandbox::Sandbox,
		},
		std::{
			ffi::{OsStr, OsString},
			fs,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// a repository that has pushed a branch named topic with one commit of its own, which it follows, with main
		/// checked out, and a second clone, in which the branch is checked out
		pub fn with_shared_topic(&self, name: &str) -> (PathBuf, PathBuf) {
			let (folder, elsewhere) = self.with_remote(name);
			self.git(&folder, &["remote", "set-head", "origin", "main"]);
			self.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			self.commit(&folder, "file", "topic\n");
			let publish = ["push", "--quiet", "--set-upstream", "origin", "topic"];
			self.git(&folder, &publish);
			self.git(&folder, &["checkout", "--quiet", "main"]);
			self.git(&elsewhere, &["fetch", "--quiet"]);
			self.git(&elsewhere, &["checkout", "--quiet", "topic"]);
			(folder, elsewhere)
		}

		fn shared(&self, folder: &Path, name: &str) -> SharedBranch {
			let shown = smol::block_on(self.open(folder).shared_branch(OsStr::new(name)));
			shown.expect("a remote branch")
		}

		/// the first lines of the commits that would be on no other branch
		fn only_there(&self, folder: &Path) -> Vec<OsString> {
			let shown = self.shared(folder, "origin/topic").only_there.into_iter();
			shown.map(|commit| commit.subject).collect()
		}

		fn renamed_there(shown: &SharedBranch, to: &str) -> Action {
			Action::RenameRemoteBranch(shown.clone(), OsString::from(to))
		}

		/// what a branch follows, by the settings of the repository
		fn merges_with(&self, folder: &Path, setting: &'static str) -> String {
			self.text(folder, &["config", "--local", "--get-all", setting])
		}
	}

	#[test]
	fn delete_remote_branch_test_the_branch_goes_there_and_nothing_else_does() {
		let sandbox = Sandbox::new();
		// long hashes, too
		let settings = "[init]\n\tdefaultObjectFormat = sha256\n[push]\n\tfollowTags = true\n";
		fs::write(sandbox.root().join("home/.gitconfig"), settings).expect("written");
		let (folder, _) = sandbox.with_shared_topic("goes");
		sandbox.git(&folder, &["tag", "--message=mine", "v1", "main"]);
		let start = sandbox.snapshot(&folder);
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let topic = sandbox.text(&folder, &["rev-parse", "topic"]);
		let shown = sandbox.shared(&folder, "origin/topic");
		assert_eq!(shown.commit, topic);
		assert_eq!(shown.followers, [OsString::from("topic")]);
		assert!(!shown.on_main && !shown.is_partial);
		let deleted = sandbox.apply(&folder, Action::DeleteRemoteBranch(shown));
		assert_eq!(deleted, Ok(Done::Quietly));
		assert_eq!(sandbox.names_at("goes.git"), format!("refs/heads/main {main}"));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "topic"]), topic);
		// a push is nothing that gooey can take back
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		let entries = sandbox.entries();
		let push = entries.iter().find(|entry| entry.command.contains(" --delete "));
		let push = &push.expect("the push is logged").command;
		assert!(push.contains(&format!("--force-with-lease=refs/heads/topic:{topic}")));
		assert!(push.ends_with("origin refs/heads/topic"), "{push}");
	}

	#[test]
	fn delete_remote_branch_test_commit_that_somebody_pushed_meanwhile_is_never_lost() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_shared_topic("moved");
		let shown = sandbox.shared(&folder, "origin/topic");
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		for action in [Action::DeleteRemoteBranch(shown.clone()), Sandbox::renamed_there(&shown, "topic")] {
			let refused = sandbox.apply(&folder, action);
			assert!(matches!(refused, Err(GitError::Refused(_) | GitError::NameTakenThere)), "{refused:?}");
			let there = sandbox.names_at("moved.git");
			assert!(there.contains(&format!("refs/heads/topic {theirs}")), "{there}");
		}
		// once it is fetched, the warning that was shown is about something else
		sandbox.git(&folder, &["fetch", "--quiet"]);
		for action in [Action::DeleteRemoteBranch(shown.clone()), Sandbox::renamed_there(&shown, "other")] {
			assert_eq!(sandbox.apply(&folder, action), Err(GitError::NotAsShown));
		}
		assert!(sandbox.names_at("moved.git").contains(&theirs));
	}

	#[test]
	fn delete_remote_branch_test_longer_name_that_git_takes_for_the_branch_stays() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("nested name");
		let shown = sandbox.shared(&folder, "origin/topic");
		let remote = sandbox.root().join("nested name.git");
		let nested = "refs/heads/refs/heads/topic";
		sandbox.git(&remote, &["update-ref", nested, "refs/heads/topic"]);
		sandbox.git(&remote, &["update-ref", "-d", "refs/heads/topic"]);
		let deleted = sandbox.apply(&folder, Action::DeleteRemoteBranch(shown));
		assert!(matches!(deleted, Err(GitError::Refused(_))), "{deleted:?}");
		assert!(sandbox.names_at("nested name.git").contains(nested));
	}

	#[test]
	fn rename_remote_branch_test_new_name_has_the_commit_and_my_branch_follows_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("renamed");
		// it also follows a second one, which nobody renames
		let second = ["config", "--add", "branch.topic.merge", "refs/heads/topic.two"];
		sandbox.git(&folder, &second);
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let topic = sandbox.text(&folder, &["rev-parse", "topic"]);
		let shown = sandbox.shared(&folder, "origin/topic");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "+new/n\u{e4}me"));
		assert_eq!(renamed, Ok(Done::Quietly));
		assert_eq!(sandbox.names_at("renamed.git"), format!("refs/heads/+new/n\u{e4}me {topic}\nrefs/heads/main {main}"));
		assert_eq!(sandbox.merges_with(&folder, "branch.topic.merge"), "refs/heads/+new/n\u{e4}me\nrefs/heads/topic.two");
		assert_eq!(sandbox.merges_with(&folder, "branch.main.merge"), "refs/heads/main");
	}

	#[test]
	fn rename_remote_branch_test_name_that_is_taken_there_stays_whatever_it_is_at() {
		// a branch at another commit, and one at the very same commit, which git has nothing to send to
		for taken_at in ["main", "topic"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_shared_topic("taken");
			let shown = sandbox.shared(&folder, "origin/topic");
			// made by somebody else, and never fetched here
			let remote = sandbox.root().join("taken.git");
			sandbox.git(&remote, &["branch", "new", taken_at]);
			let start = sandbox.names_at("taken.git");
			let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "new"));
			assert_eq!(renamed, Err(GitError::NameTakenThere), "{taken_at}");
			assert_eq!(sandbox.names_at("taken.git"), start, "{taken_at}");
		}
	}

	#[test]
	fn rename_remote_branch_test_name_in_other_letters_never_takes_the_branch_off_the_remote() {
		// the names of the remote are in one list, as after a cleanup, on a disk that has one file for both
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("letters");
		let remote = sandbox.root().join("letters.git");
		for packed in [&remote, &folder] {
			sandbox.git(packed, &["pack-refs", "--all"]);
		}
		// nothing else holds the commit
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
		let start = sandbox.names_at("letters.git");
		let shown = sandbox.shared(&folder, "origin/topic");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "Topic"));
		assert_eq!(sandbox.names_at("letters.git"), start, "after {renamed:?}");
		assert_eq!(renamed, Err(GitError::OneFileThere));
		assert_eq!(sandbox.shared(&folder, "origin/topic"), shown);
		// the way around it that the error names
		for (from, to) in [("origin/topic", "between"), ("origin/between", "Topic")] {
			let shown = sandbox.shared(&folder, from);
			let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, to));
			assert_eq!(renamed, Ok(Done::Quietly), "{to}");
		}
		let there = sandbox.names_at("letters.git");
		assert!(there.contains(&format!("refs/heads/Topic {}", shown.commit)));
		assert_eq!(sandbox.shared(&folder, "origin/Topic").commit, shown.commit);
	}

	#[test]
	fn rename_remote_branch_test_old_name_that_can_not_go_leaves_the_remote_as_it_was() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("both");
		let shown = sandbox.shared(&folder, "origin/topic");
		let remote = sandbox.root().join("both.git");
		sandbox.git(&remote, &["config", "receive.denyDeletes", "true"]);
		let (start, there) = (sandbox.snapshot(&folder), sandbox.names_at("both.git"));
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "new"));
		assert!(matches!(renamed, Err(GitError::Refused(_))), "{renamed:?}");
		assert_eq!(sandbox.names_at("both.git"), there);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.merges_with(&folder, "branch.topic.merge"), "refs/heads/topic");
	}

	#[test]
	fn rename_remote_branch_test_name_that_is_none_sends_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("no name");
		let shown = sandbox.shared(&folder, "origin/topic");
		let start = sandbox.names_at("no name.git");
		let refused = Err(GitError::Invocation(InvocationError::NotOneReference));
		assert_eq!(sandbox.apply(&folder, Sandbox::renamed_there(&shown, "a:b")), refused);
		for name in ["", "a b", "*", "a..b", "topic/", "new.lock"] {
			let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, name));
			assert!(matches!(renamed, Err(GitError::Refused(_))), "{name:?}: {renamed:?}");
		}
		assert_eq!(sandbox.names_at("no name.git"), start);
	}

	#[test]
	fn shared_branch_test_commits_count_as_lost_unless_another_name_holds_them() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("holders");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		assert_eq!(sandbox.only_there(&folder), [""; 0]);
		// checked out without a branch, which is no name
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
		assert_eq!(sandbox.only_there(&folder), ["commit"]);
		// a pointer at the branch goes with it
		let head = ["remote", "set-head", "origin", "topic"];
		sandbox.git(&folder, &head);
		assert_eq!(sandbox.only_there(&folder), ["commit"]);
		assert!(sandbox.shared(&folder, "origin/topic").on_main);
		sandbox.git(&folder, &["tag", "kept"]);
		assert_eq!(sandbox.only_there(&folder), [""; 0]);
		sandbox.git(&folder, &["tag", "--delete", "kept"]);
		// a commit that stands for this one here alone is not there for anybody else
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let replace = Invocation::git(Effect::Writes, &folder, &["replace"]);
		let replace = replace.operand("HEAD").and_then(|with| with.operand(main));
		assert!(sandbox.run(replace.expect("names")).succeeded());
		assert_eq!(sandbox.only_there(&folder), ["commit"]);
	}

	#[test]
	fn shared_branch_test_clone_with_a_part_of_the_history_says_that_its_list_can_lack_some() {
		let sandbox = Sandbox::new();
		sandbox.with_shared_topic("part");
		let address = format!("file://{}", sandbox.root().join("part.git").display());
		let options = ["clone", "--quiet", "--depth=1", "--no-single-branch"];
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &options);
		let clone = clone.operand(address).and_then(|clone| clone.operand("shallow"));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		let shallow = sandbox.root().join("shallow");
		let shown = sandbox.shared(&shallow, "origin/topic");
		assert!(shown.is_partial);
		assert_eq!(shown.only_there.len(), 1);
	}

	#[test]
	fn rename_remote_branch_test_old_name_that_somebody_deleted_is_not_said_to_be_there() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("went");
		let shown = sandbox.shared(&folder, "origin/topic");
		let remote = sandbox.root().join("went.git");
		sandbox.git(&remote, &["update-ref", "-d", "refs/heads/topic"]);
		let start = sandbox.names_at("went.git");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "new"));
		assert!(matches!(renamed, Err(GitError::Refused(_))), "{renamed:?}");
		// what somebody took off the remote does not come back there under the new name either
		assert_eq!(sandbox.names_at("went.git"), start);
	}

	#[test]
	fn rename_remote_branch_test_commit_that_somebody_pushed_meanwhile_is_not_called_a_taken_name() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_shared_topic("newer");
		let shown = sandbox.shared(&folder, "origin/topic");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let start = sandbox.names_at("newer.git");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "new"));
		assert!(matches!(renamed, Err(GitError::Refused(_))), "{renamed:?}");
		assert_eq!(sandbox.names_at("newer.git"), start);
	}

	#[test]
	fn rename_remote_branch_test_name_that_only_the_second_push_address_has_changes_neither() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("first");
		sandbox.with_shared_topic("second");
		for address in ["../first.git", "../second.git"] {
			let add = ["config", "--add", "remote.origin.pushurl", address];
			sandbox.git(&folder, &add);
		}
		// both hold the very same branch
		sandbox.git(&folder, &["push", "--quiet", "--force", "origin", "topic"]);
		sandbox.git(&sandbox.root().join("second.git"), &["branch", "new", "main"]);
		let there = || ["first.git", "second.git"].map(|name| sandbox.names_at(name));
		let start = there();
		let shown = sandbox.shared(&folder, "origin/topic");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "new"));
		assert_eq!(renamed, Err(GitError::NameTakenThere));
		assert_eq!(there(), start);
	}

	#[test]
	fn rename_remote_branch_test_name_that_the_disk_there_takes_for_another_branch_leaves_that_one() {
		// a remote on a disk that has one file for both spellings, with its names in one list as after a cleanup
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("another");
		let remote = sandbox.root().join("another.git");
		for packed in [&remote, &folder] {
			sandbox.git(packed, &["pack-refs", "--all"]);
		}
		let main = |place: &Path, name| sandbox.text(place, &["rev-parse", name]);
		let there = main(&remote, "refs/heads/main");
		let start = sandbox.names_at("another.git");
		let shown = sandbox.shared(&folder, "origin/topic");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "Main"));
		assert_eq!(sandbox.names_at("another.git"), start, "after {renamed:?}");
		assert_eq!(renamed, Err(GitError::OneFileThere));
		assert_eq!(main(&folder, "refs/remotes/origin/main"), there);
	}

	#[test]
	fn rename_remote_branch_test_new_name_with_an_accent_of_two_signs_is_the_one_that_my_branch_follows() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("accent");
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let shown = sandbox.shared(&folder, "origin/topic");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "neu\u{308}"));
		assert_eq!(renamed, Ok(Done::Quietly));
		let remote = sandbox.root().join("accent.git");
		// a server that is no mac shows the name the way it was sent
		sandbox.git(&remote, &["config", "core.precomposeUnicode", "false"]);
		let there = sandbox.text(&remote, &["for-each-ref", "--format=%(refname)"]);
		assert_eq!(there, "refs/heads/main\nrefs/heads/neu\u{308}");
		assert_eq!(sandbox.merges_with(&folder, "branch.topic.merge"), "refs/heads/neu\u{308}");
	}

	#[test]
	fn put_section_back_test_branch_follows_the_same_accent_of_two_signs_after_an_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("accent back");
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let shown = sandbox.shared(&folder, "origin/topic");
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "neu\u{308}"));
		assert_eq!(renamed, Ok(Done::Quietly));
		let topic = OsString::from("topic");
		for (action, title) in [
			(Action::DeleteBranch(topic.clone(), OwnCommits::GiveUp), "Delete branch topic"),
			(Action::Track { branch: topic, followed: None }, "Remove tracking from topic"),
		] {
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{title}: {done:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.merges_with(&folder, "branch.topic.merge"), "refs/heads/neu\u{308}", "{title}");
		}
	}

	#[test]
	fn rename_remote_branch_test_old_name_with_an_accent_of_two_signs_is_followed_no_longer() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("old accent");
		let remote = sandbox.root().join("old accent.git");
		let old = "refs/heads/cafe\u{301}";
		// the server and the settings of my branch hold the name the way somebody else wrote it
		for place in [&remote, &folder] {
			sandbox.git(place, &["config", "core.precomposeUnicode", "false"]);
		}
		let write = Invocation::git(Effect::Writes, &remote, &["update-ref"])
			.operand(old)
			.and_then(|write| write.operand("refs/heads/topic"));
		assert!(sandbox.run(write.expect("names")).succeeded());
		sandbox.set(&folder, "branch.topic.merge", old);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&folder, &["pack-refs", "--all"]);
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let shown = sandbox.shared(&folder, "origin/cafe\u{301}");
		assert_eq!(shown.followers, [OsString::from("topic")]);
		let renamed = sandbox.apply(&folder, Sandbox::renamed_there(&shown, "new"));
		assert_eq!(renamed, Ok(Done::Quietly));
		assert_eq!(
			sandbox.text(&remote, &["for-each-ref", "--format=%(refname)"]),
			"refs/heads/main\nrefs/heads/new\nrefs/heads/topic"
		);
		assert_eq!(sandbox.merges_with(&folder, "branch.topic.merge"), "refs/heads/new");
	}
}
