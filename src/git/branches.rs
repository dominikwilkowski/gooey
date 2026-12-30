use {
	super::{Commit, Done, Field, GitError, Repository, Unreadable, Warnings},
	crate::{
		command::{Effect, Invocation, InvocationError},
		undo::{BranchState, Entry, JournalError, Kind, Own, State},
	},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		os::unix::ffi::{OsStrExt, OsStringExt},
	},
};

/// a branch to make, as the dialog asks for it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewBranch {
	pub name: OsString,
	/// the branch, tag or commit that the new branch starts at, where a branch is named in full as in
	/// `refs/heads/topic`, because a tag of the same name would win over the short name
	pub start: OsString,
	/// whether the new branch follows the branch it starts at
	pub tracks: bool,
	pub checks_out: bool,
}

/// which commit a merge makes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeCommit {
	/// none where the branch only has to move forward
	WhenNeeded,
	Always,
	/// none at all: what the merge changes is staged for a commit of mine, which git calls a squash
	Never,
}

/// a local branch or a tag as git lists it
pub(super) struct Listed {
	/// in full, as in `refs/heads/main`
	pub(super) name: Vec<u8>,
	/// the commit of a branch, and for a tag what it points at, which can be a tag with words of its own
	pub(super) object: String,
	/// the reference that this one only points at, and nothing for one of its own
	pub(super) points_at: Vec<u8>,
}

/// what this disk makes of two names of branches
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OnDisk {
	/// they go separate ways
	Apart,
	/// they would be one and the same file, as two spellings of one name are
	OneFile,
	/// one needs a folder where the other is a file
	Nested,
	/// they share a folder that is spelled in two ways, of which the disk keeps only one
	FolderInTwoSpellings,
}

/// what happens to a branch that holds commits which no other branch, remote branch or tag has
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnCommits {
	/// the branch stays, and the app says why
	Keep,
	/// i was shown the commits and said that they can go
	GiveUp,
}

impl Repository {
	/// a merge, whatever my own settings say about stashing on the way, which would put changes back without
	/// what was staged, or about the way to merge, which the look ahead for what is written over could not follow
	/// each merge adds whether a branch may just move forward, and whether it makes a commit at all
	const MERGE: [&'static str; 5] = ["merge", "--quiet", "--no-edit", "--strategy=ort", "--no-autostash"];

	/// makes a branch, and checks it out where the dialog says so
	pub(super) async fn create_branch(&self, new: &NewBranch) -> Result<Done, GitError> {
		let name = self.on_this_mac(&new.name).await?;
		let reference = Self::reference_of(&name);
		// the dialog decides what the new branch follows, not my settings
		let following = if new.tracks { "--track" } else { "--no-track" };
		let title = format!("Create branch {}", new.name.display());
		// git can only follow a branch that it gets by its name, and any other start goes by its commit, so that git
		// starts where the app has looked for files to copy, whatever else has that name
		// read now, it also tells a branch that this action leaves behind from one that somebody else makes under
		// the name in the same moment
		let (start, from) = if new.tracks {
			let start = self.switched_to(&new.start).await?;
			let start = start.ok_or(GitError::NoSuchCommit)?;
			(start, new.start.clone())
		} else {
			let start = self.resolved(&new.start).await?;
			let from = OsString::from(Self::as_commit(&start));
			(start, from)
		};
		let making = |options: &[&'static str]| {
			let making = Invocation::git(Effect::Writes, &self.folder, options);
			// git goes to the start as it is spelled, or it would take the twin of a name whose accent is two signs
			making.as_spelled_in(&from)
		};
		if new.checks_out {
			// the name goes in as the value of the option, so git can't take it for anything else, and this
			// option never moves a branch that is already there
			let create = making(&["switch", "--quiet", "--no-guess", following]);
			let create = create.option("-c", &name).operand(&from)?;
			let before = self.leaving(Some(&start)).await?;
			let was_there = self.exact(&reference).await?.is_some();
			let own = self.settings_before(&reference).await?;
			// the entries of the journal are numbered upwards, and no other change runs beside this one
			let known = self.journal().ids()?.first().copied();
			let created = self.change_with(Kind::Created, title, before.clone(), own.clone(), self.succeed(create)).await;
			let now = self.head().await;
			let is_checked_out = matches!(&now, Ok(State::Head { branch: Some(now), .. }) if *now == reference);
			// a hook can check out another branch right away, and fail or not, and an undo would then take that
			// one for the new branch and delete it, so this entry only goes on keeping what it saved, and the files
			// that git wrote over are named here, because no undo will
			// where git stopped halfway, what was checked out before still is, and the entry knows the way back
			let is_as_before = now.is_ok_and(|now| before.has_the_checkout_of(&now));
			let is_elsewhere = !is_checked_out && !is_as_before;
			let recorded = self.journal().ids()?.first().copied();
			let created = match recorded.filter(|id| is_elsewhere && Some(*id) > known) {
				Some(id) => {
					let entry = self.journal().read(id)?;
					// without a look at what git left there is nothing to compare, and that failure is the answer
					let left = entry.after.as_ref().unwrap_or(&entry.before);
					match created {
						Ok(_) => {
							let stale = GitError::UndoStale(entry.title.clone());
							return match self.given_up(&entry, left, stale).await? {
								GitError::UndoStale(_) => Ok(Done::Quietly),
								kept => Err(kept),
							};
						}
						Err(refusal) => Err(self.given_up(&entry, left, refusal).await?),
					}
				}
				None => created,
			};
			if let Err(refusal) = created {
				// git makes the branch before it checks it out, and a failure in between would leave behind a
				// branch that no undo knows, so it goes again, and git's own words about the failure stay
				let is_left_behind = matches!(self.exact(&reference).await, Ok(Some(made)) if made == start);
				if is_left_behind && !was_there && !is_checked_out {
					self.delete_left_behind(&reference, own.as_ref()).await.ok();
				}
				// i can ask for the name of the branch that i am on already, and then git did nothing
				return Err(match is_checked_out && !is_as_before {
					true => refusal.after_the_checkout(),
					false => refusal,
				});
			}
		} else {
			let create = making(&["branch", "--quiet", following]);
			let create = create.operand(&name)?.operand(&from)?;
			self.new_reference(&name, None).await?;
			let before = self.branches(&[&reference]).await?;
			self.change(Kind::Created, title, before, self.succeed(create)).await?;
		}
		Ok(Done::Quietly)
	}

	/// the name that a branch of mine gets for this one, where an accent of two signs is one sign
	/// git on a mac reads the two signs in the name of a file as one, so the branch would have two names otherwise
	pub(super) async fn on_this_mac(&self, name: &OsStr) -> Result<OsString, GitError> {
		if name.is_ascii() {
			return Ok(OsString::from(name));
		}
		let ask = Invocation::git(Effect::Reads, &self.folder, &["check-ref-format"]);
		let ask = ask.setting("core.precomposeUnicode", "true");
		// this command reads its words by their place, so the name can't be taken for an option
		let ask = ask.option("--branch", name);
		let written = Self::read(&self.runner, ask, Warnings::SpoilTheAnswer).await?;
		Ok(OsString::from_vec(written.trim_ascii_end().to_vec()))
	}

	/// gives a branch another name, which git refuses where a branch of that name is there already
	pub(super) async fn rename_branch(&self, from: &OsStr, to: &OsStr) -> Result<Done, GitError> {
		let old = Self::reference_of(from);
		self.can_go(&old).await?;
		let new = self.new_reference(to, Some(&old)).await?;
		self.pack_names().await?;
		let rename = Invocation::git(Effect::Writes, &self.folder, &["branch", "--quiet", "--move"]);
		let rename = rename.as_spelled().operand(from)?.operand(to)?;
		let title = format!("Rename branch {} to {}", from.display(), to.display());
		let before = self.branches(&[&old, &new]).await?;
		self.change(Kind::Renamed, title, before, self.succeed(rename)).await?;
		Ok(Done::Quietly)
	}

	/// deletes a branch that is not checked out anywhere
	/// its commit is kept for as long as the undo entry lives, so the commits that only it held can come back
	pub(super) async fn delete_branch(&self, name: &OsStr, own_commits: OwnCommits) -> Result<Done, GitError> {
		let reference = Self::reference_of(name);
		self.can_go(&reference).await?;
		self.pack_names().await?;
		if own_commits == OwnCommits::Keep && !self.only_on(&reference).await?.is_empty() {
			return Err(GitError::OnlyOnThisBranch(OsString::from(name)));
		}
		let delete = self.deletion_of(&reference)?;
		let title = format!("Delete branch {}", name.display());
		let before = self.branches(&[&reference]).await?;
		let entry = self.change(Kind::Deleted, title, before, self.succeed(delete)).await?;
		Ok(entry.map_or(Done::Quietly, Done::Deleted))
	}

	/// has a branch of mine follow a branch of a remote, named in full, or nothing
	pub(super) async fn track(&self, name: &OsStr, followed: Option<&OsStr>) -> Result<Done, GitError> {
		let reference = Self::reference_of(name);
		let listed = self.listed().await?;
		let own = listed.iter().find(|own| own.name == reference);
		// what a name follows that only points at a branch, git can write into the settings of that branch
		if !own.ok_or(GitError::NoSuchReference)?.points_at.is_empty() {
			return Err(GitError::PointerReference);
		}
		// git takes this name for what is checked out, and would change what that branch follows
		if name == "HEAD" {
			return Err(GitError::NotABranchName);
		}
		let track = Invocation::git(Effect::Writes, &self.folder, &["branch", "--quiet"]);
		let (track, title) = match followed {
			Some(followed) => {
				let shown = followed.as_bytes();
				let shown = shown.strip_prefix(b"refs/remotes/").unwrap_or(shown);
				let shown = OsStr::from_bytes(shown);
				let title = format!("Set {} to track {}", name.display(), shown.display());
				(track.option("--set-upstream-to", followed), title)
			}
			None => {
				let unset = ["branch", "--quiet", "--unset-upstream"];
				let unset = Invocation::git(Effect::Writes, &self.folder, &unset);
				(unset, format!("Remove tracking from {}", name.display()))
			}
		};
		let track = track.as_spelled().operand(name)?;
		let before = self.branches(&[&reference]).await?;
		let entry = self.change(Kind::Configured, title, before, self.succeed(track)).await?;
		Ok(entry.map_or(Done::Quietly, Done::Configured))
	}

	/// gives a branch that is there its settings back, whatever commits it got since
	async fn put_tracking_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let (State::Branches(before), State::Branches(left), State::Branches(found)) = (&entry.before, after, now) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let ([before], [left], [found]) = (&before[..], &left[..], &found[..]) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// an undo that was stopped halfway has put back the first of the old settings
		let begun = entry.own == Some(Own::Undoing) && before.settings.starts_with(&found.settings);
		// the settings of a branch that is gone would go to the next one of its name
		if found.commit.is_none() || (found.settings != left.settings && !begun) {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let section = Self::section_of(&before.name);
		self.undo_section(entry, after, &section, &found.settings, &before.settings).await
	}

	/// merges a branch, a tag or a commit into what is checked out, where a branch is named in full as in
	/// `refs/heads/topic`
	pub(super) async fn merge(&self, revision: &OsStr, commit: MergeCommit) -> Result<Done, GitError> {
		let theirs = self.resolved(revision).await?;
		// a branch is named in full, because a tag of the same name would win, and under its short name where that
		// means the same commit, because git writes the name it is given into the message of the merge
		// one short name means something else to a merge: every commit that the last fetch marked
		let short = OsStr::from_bytes(Self::short_with_remote(revision.as_bytes()));
		// a short name with a dash in front is one that git would take for an option, so it stands for nothing
		let means_the_same = matches!(
			self.commit_of(short.as_bytes()).await,
			Ok(Some(commit)) if commit == theirs
		);
		let named = if means_the_same && short != "FETCH_HEAD" { short } else { revision };
		let title = format!("Merge {}", short.display());
		let merged = self.merge_into_head(title, named, None, commit).await?;
		Ok(merged.map_or(Done::Quietly, Done::Merged))
	}

	/// merges something into what is checked out, under the name that git's merge is to know it by
	/// a message that is given stands in for the one that git would make of the name
	/// gives back the number of the undo entry, and none when nothing moved or nothing can be gone back to
	pub(super) async fn merge_into_head(
		&self,
		title: String,
		known_as: &OsStr,
		message: Option<OsString>,
		commit: MergeCommit,
	) -> Result<Option<u64>, GitError> {
		let State::Head { branch, commit: mine, .. } = self.head().await? else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// without a commit of my own, what arrives is their commit as it is
		// it goes by its hash, because a file of mine can have the name it is known by, and git can't tell the two
		// apart where a command takes both
		// with a commit of mine, what arrives is what the merge would make, and where git can't say what that is,
		// nobody knows which files it writes over, so nothing is merged, and git's own words say why
		let arriving = match &mine {
			Some(_) => self.merged_with(known_as).await?,
			None => self.resolved(known_as).await?,
		};
		let before = match &mine {
			Some(_) => self.leaving(Some(&arriving)).await?,
			// a repository without a commit has nothing to go back to, and so no entry that could keep a copy
			None => {
				self.overlooks_nothing(&self.empty_tree().await?, &arriving).await?;
				self.checked_out().await?
			}
		};
		// my settings can forbid a branch to just move forward, which git takes for a contradiction of a squash
		let mut fast_forward = match commit {
			MergeCommit::WhenNeeded | MergeCommit::Never => "--ff",
			MergeCommit::Always => "--no-ff",
		};
		// when git's merge of two lines of commits is refused, for whatever reason, it puts every file back as the
		// index has it, also a file that it was told not to look at, and what that file held is gone
		// so unless the branch only moves forward, no file may carry such a mark
		if let Some(mine) = &mine {
			let base = Invocation::git(Effect::Reads, &self.folder, &["merge-base"]);
			let base = base.as_spelled().operand(mine.as_str())?;
			let base = self.optional(base.operand(known_as)?).await?;
			let base = base.and_then(|base| Field::hash(&base));
			// everything of theirs is here already
			if base.is_some() && base == self.commit_of(known_as.as_bytes()).await? {
				return Ok(None);
			}
			if commit != MergeCommit::Always && base.as_ref() == Some(mine) {
				// git makes a merge of some tags even where the branch could move forward, unless it is told not to
				fast_forward = "--ff-only";
			} else {
				self.looks_at_everything().await?;
				self.has_room_for(mine, &arriving, &before).await?;
			}
		}
		let squash: &[&'static str] = match commit {
			MergeCommit::Never => &["--squash"],
			MergeCommit::WhenNeeded | MergeCommit::Always => &[],
		};
		let options = [&Self::MERGE[..], &[fast_forward], squash].concat();
		let merge = Invocation::git(Effect::Writes, &self.folder, &options);
		let merge = merge.as_spelled_in(known_as).operand(known_as)?;
		// a branch can have options of its own for every merge into it: to squash, not to commit, or another
		// way to merge, which would write other files than the look ahead saw
		// git looks for them under `HEAD` where no branch is checked out
		let into = branch.as_deref().map_or(&b"HEAD"[..], Self::short);
		let own_options = [b"branch.", into, b".mergeoptions"].concat();
		let merge = merge.setting(OsStr::from_bytes(&own_options), "");
		// git makes the message of a merge of names as they are, whatever a setting says about the encoding of
		// commits, which would only put a wrong label on it
		let merge = merge.setting("i18n.commitEncoding", "UTF-8");
		// whoever made the message has put the list of commits into it where my settings ask for one
		// it goes to git on its input, because such a list can be longer than a command may be
		let merge = match message {
			Some(message) => {
				merge.option("--file", "/dev/stdin").input(message.into_encoded_bytes()).setting("merge.log", "false")
			}
			None => merge,
		};
		// a repository without a commit has nothing to go back to
		if mine.is_none() {
			return self.move_files(merge).await.map(|_| None);
		}
		if commit == MergeCommit::Never {
			return self.squash(title, before, arriving, merge).await;
		}
		self.change(Kind::Moved, title, before, self.succeed(merge)).await
	}

	/// refuses a merge of two lines of commits where git itself would refuse it
	/// git then puts every file back as the commit has it and applies my changes anew, which takes along what stands
	/// in the place of a file that is gone, and writes every changed file through the filters of the repository
	async fn has_room_for(&self, mine: &str, arriving: &str, before: &State) -> Result<(), GitError> {
		let changed = ["diff", "--name-only", "-z", "--no-renames"];
		// git starts such a merge only where nothing is staged
		// my commit is named by its hash, which no file of the repository can be taken for
		let staged = [&changed[..], &["--cached", "--ignore-submodules=none"]].concat();
		let staged = Invocation::git(Effect::Reads, &self.folder, &staged).operand(mine)?;
		let staged = Self::read(&self.runner, staged, Warnings::AreBesideThePoint).await?;
		let mut staged = staged.split(|byte| *byte == 0);
		if let Some(name) = staged.next().filter(|name| !name.is_empty()) {
			return Err(GitError::StagedInTheWay(Self::path(name)));
		}
		// what is copied is no reason to refuse: a file in which git sees no change
		let copies = before.copies().iter();
		let copied = copies.map(|copy| &copy.path[..]).collect::<BTreeSet<_>>();
		// and it writes no file that has changes, nor one that needs the place of such a file
		// a submodule is not written: git moves what the commit says about it and leaves its folder alone, and
		// only one that arrives needs room
		let without = ["--ignore-submodules=all"];
		let arrives = ["--diff-filter=A"];
		let mut written = self.differing_in(mine, arriving, &without).await?;
		written.extend(self.differing_in(mine, arriving, &arrives).await?);
		let places = written.split(|byte| *byte == 0);
		let places = places.filter(|name| !name.is_empty()).collect::<BTreeSet<_>>();
		// git compares files by their times here, and takes a file that was only written anew for a changed one
		self.refresh_index().await?;
		let changed = Invocation::git(Effect::Reads, &self.folder, &changed);
		let changed = Self::read(&self.runner, changed, Warnings::AreBesideThePoint).await?;
		let mut changed = changed.split(|byte| *byte == 0);
		let is_refused = |name: &[u8]| Self::is_in_the_way(name, &places) && !copied.contains(name);
		if let Some(name) = changed.find(|name| is_refused(name)) {
			return Err(GitError::ChangedInTheWay(Self::path(name)));
		}
		// nor does it write where a file stands that it doesn't know, copied or not, unless it ignores the file
		let mut untracked = self.untracked_at(written.clone()).await?;
		// a file that their side has in other letters finds its own older self there, which goes away with the merge
		untracked.retain(|path| {
			let spelled = self.spelled_on_disk(path);
			!spelled.is_some_and(|name| places.contains(name.as_os_str().as_bytes()))
		});
		let ignored = self.ignored_among(&untracked).await?;
		match untracked.into_iter().find(|path| !ignored.contains(path)) {
			Some(path) => Err(GitError::UntrackedInTheWay(path)),
			None => Ok(()),
		}
	}

	/// the tree that a merge into what is checked out would make, which is the one way to know which files
	/// arrive here
	async fn merged_with(&self, known_as: &OsStr) -> Result<String, GitError> {
		let merge = self.trial().await?.as_spelled();
		let merge = merge.operand("HEAD")?.operand(known_as)?;
		let (tree, _) = self.trial_merge(merge).await?;
		Ok(tree)
	}

	/// the way to compare lines that my settings name, which every merge goes by
	pub(super) async fn diff_algorithm(&self) -> Result<Option<Vec<u8>>, GitError> {
		let algorithm = ["config", "--get", "diff.algorithm"];
		self.optional(Invocation::git(Effect::Reads, &self.folder, &algorithm)).await
	}

	/// a merge that only says what it would make
	/// it goes by none of my own ways to compare lines, which every other merge of git does, so it is told
	pub(super) async fn trial(&self) -> Result<Invocation, GitError> {
		let algorithm = self.diff_algorithm().await?;
		let options = ["merge-tree", "--write-tree", "--no-messages"];
		let trial = Invocation::git(Effect::Writes, &self.folder, &options);
		Ok(match algorithm {
			Some(algorithm) => {
				let algorithm = [&b"diff-algorithm="[..], &algorithm].concat();
				trial.option("--strategy-option", OsString::from_vec(algorithm))
			}
			None => trial,
		})
	}

	/// runs a merge that touches neither the index nor the files, and gives the tree it would make, and whether
	/// it would get there without a conflict
	/// git also names a tree when the merge would stop in a conflict, and says so with exit code 1, and where it
	/// can't say there is none, which is a refusal in git's own words
	pub(super) async fn trial_merge(&self, merge: Invocation) -> Result<(String, bool), GitError> {
		let merged = self.runner.run(merge).await.map_err(GitError::Run)?;
		let tree = merged.output.split(|byte| *byte == b'\n').next().and_then(Field::hash);
		match (tree, merged.exit) {
			(Some(tree), Some(0)) => Ok((tree, true)),
			(Some(tree), Some(1)) => Ok((tree, false)),
			_ => Err(GitError::Refused(merged)),
		}
	}

	/// checks out another branch, which git refuses where it would overwrite a change of mine
	pub(super) async fn switch(&self, branch: &OsStr) -> Result<Done, GitError> {
		let options = ["switch", "--quiet", "--no-guess"];
		let switch = Invocation::git(Effect::Writes, &self.folder, &options);
		let switch = switch.as_spelled_in(branch).operand(branch)?;
		let title = Self::switch_title(branch);
		// what stands for no commit is git's own to refuse
		let there = self.switched_to(branch).await?;
		let before = self.leaving(there.as_deref()).await?;
		self.change(Kind::Switched, title, before, self.succeed(switch)).await?;
		Ok(Done::Quietly)
	}

	pub(super) fn switch_title(branch: &OsStr) -> String {
		format!("Check out {}", branch.display())
	}

	pub(super) fn check_out_title(hash: &str) -> String {
		format!("Check out {}", Commit::short(hash))
	}

	/// checks out a commit without a branch, to look at an old state of the files
	pub(super) async fn check_out(&self, commit: &OsStr) -> Result<Done, GitError> {
		// asked for by its hash, so that a word which is no commit is never taken for a branch, and as the commit
		// of that hash, so that a branch which somebody named like the hash is not taken for it either
		let hash = self.resolved(commit).await?;
		let title = Self::check_out_title(&hash);
		let options = ["switch", "--quiet", "--detach"];
		let switch = Invocation::git(Effect::Writes, &self.folder, &options).operand(Self::as_commit(&hash))?;
		let before = self.leaving(Some(&hash)).await?;
		let entry = self.change(Kind::Switched, title, before, self.succeed(switch)).await?;
		// nothing on the way says that no branch is checked out anymore, so the report does, with the way back
		Ok(entry.map_or(Done::Quietly, Done::CheckedOut))
	}

	/// the commit that git's switch goes to by a name, which it takes for a branch first, also where a tag has the
	/// same one, and then for a word such as `@{-1}`
	pub(super) async fn switched_to(&self, name: &OsStr) -> Result<Option<String>, GitError> {
		match self.commit_of(&Self::reference_of(name)).await? {
			Some(there) => Ok(Some(there)),
			None => self.commit_of(name.as_bytes()).await,
		}
	}

	/// what is checked out, with the files that git writes over without a word on the way to a commit or tree
	pub(super) async fn leaving(&self, to: Option<&str>) -> Result<State, GitError> {
		let from = self.leaves_from().await?;
		self.leaving_for(&from, &Vec::from_iter(to)).await
	}

	/// the commit that a move of the files starts from, or the tree of no files
	pub(super) async fn leaves_from(&self) -> Result<String, GitError> {
		match self.commit_id().await? {
			Some(commit) => Ok(commit),
			// before the first commit git moves the files from no files at all, and the index can hold some
			None => self.empty_tree().await,
		}
	}

	/// every local branch as git lists it, which is the one place where a name means that name and nothing else
	pub(super) async fn listed(&self) -> Result<Vec<Listed>, GitError> {
		self.listed_under("refs/heads").await
	}

	/// every branch, every tag or every remote branch as git lists it
	pub(super) async fn listed_under(&self, kind: &'static str) -> Result<Vec<Listed>, GitError> {
		let options = ["for-each-ref", "--format=%(refname)%00%(objectname)%00%(symref)", kind];
		let list = Invocation::git(Effect::Reads, &self.folder, &options);
		let list = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let lines = list.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
		let listed = lines.map(|line| {
			let fields = line.split(|byte| *byte == 0).collect::<Vec<_>>();
			let [name, object, points_at] = fields[..] else {
				return None;
			};
			Some(Listed { name: name.to_vec(), object: Field::hash(object)?, points_at: points_at.to_vec() })
		});
		listed.collect::<Option<_>>().ok_or(GitError::Unreadable(Unreadable::References))
	}

	/// the branches or the tags that a name in full is one of
	async fn listed_with(&self, reference: &[u8]) -> Result<Vec<Listed>, GitError> {
		let kind = if reference.starts_with(b"refs/tags/") { "refs/tags" } else { "refs/heads" };
		self.listed_under(kind).await
	}

	/// what the branch or the tag points at that has exactly this name in full, where git's own lookup would also
	/// try the name in other places
	pub(super) async fn exact(&self, reference: &[u8]) -> Result<Option<String>, GitError> {
		let found = self.listed_with(reference).await?.into_iter().find(|listed| listed.name == reference);
		Ok(found.map(|listed| listed.object))
	}

	/// the commits of some branches, named in full, as they are now
	pub(super) async fn along(&self, names: BTreeSet<&[u8]>) -> Result<Vec<(Vec<u8>, Option<String>)>, GitError> {
		if names.is_empty() {
			return Ok(Vec::new());
		}
		let listed = self.listed().await?;
		let along = names.into_iter().map(|name| {
			let found = listed.iter().find(|branch| branch.name == name);
			(name.to_vec(), found.map(|branch| branch.object.clone()))
		});
		Ok(along.collect())
	}

	/// some branches as they are now, named in full, in the form the undo journal compares
	pub(super) async fn branches(&self, names: &[&[u8]]) -> Result<State, GitError> {
		let settings = self.own_settings().await?;
		let listed = self.listed().await?;
		let branches = names.iter().map(|name| {
			let section = Self::section_of(name);
			let found = listed.iter().find(|branch| branch.name == *name);
			BranchState {
				name: name.to_vec(),
				commit: found.map(|branch| branch.object.clone()),
				settings: Self::settings_of(&section, &settings),
			}
		});
		Ok(State::Branches(branches.collect()))
	}

	/// takes back an action that made, renamed or deleted a branch without checking anything out
	pub(super) async fn put_branches_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		if entry.kind == Kind::Configured {
			return self.put_tracking_back(entry, after, now).await;
		}
		let stale = || GitError::UndoStale(entry.title.clone());
		let (State::Branches(before), State::Branches(left), State::Branches(found)) = (&entry.before, after, now) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// an undo that stopped after git had put the names back has only settings left to write
		// where a rename goes back, git first gives the old name all that the new one had
		let has_all = |place: usize, found: &BranchState| match (place, &left[..]) {
			(0, [_, renamed]) => found.settings == renamed.settings,
			_ => false,
		};
		let mut places = before.iter().zip(found).enumerate();
		let is_begun = places.all(|(place, (before, found))| {
			before.commit == found.commit && (before.settings.starts_with(&found.settings) || has_all(place, found))
		});
		// a branch that got a commit since, or a name that is taken again, would be lost or overwritten
		if now != after && !is_begun {
			return Err(stale());
		}
		let short = |branch: &BranchState| OsString::from_vec(Self::short(&branch.name).to_vec());
		let git = |options: &[&'static str]| Invocation::git(Effect::Writes, &self.folder, options).as_spelled();
		// an entry is only what the app writes when each branch went the way its kind says, and an entry that came
		// with the repository must not get a branch deleted that it merely names
		let back = match (entry.kind, &before[..], &left[..]) {
			_ if is_begun => None,
			(Kind::Created, [BranchState { commit: None, .. }], [made @ BranchState { commit: Some(commit), .. }]) => {
				// what goes for an undo goes through the same gate as what goes for an action
				self.can_go(&made.name).await?;
				// the branch may be all that holds its commit, as when it was made to bring a lost commit back
				self.point_pin_at(entry.id, commit).await?;
				// git refuses where the branch is checked out in another working tree
				Some(self.deletion_of(&made.name))
			}
			(Kind::Renamed, [old @ BranchState { commit: Some(_), .. }, new @ BranchState { commit: None, .. }], _) => {
				self.can_go(&new.name).await?;
				// a branch that was made since may sit where this disk would keep the old name
				let makes_room = Some(&new.name[..]);
				if self.is_taken_since(entry, &old.name, makes_room).await? {
					return Err(stale());
				}
				let back = git(&["branch", "--quiet", "--move"]).operand(short(new));
				Some(back.and_then(|back| back.operand(short(old))))
			}
			(Kind::Deleted, [deleted @ BranchState { commit: Some(commit), .. }], _) => {
				// without its commit, or with its place taken, the branch can never come back
				if !self.holds(std::iter::once(commit)).await? || self.is_taken_since(entry, &deleted.name, None).await? {
					return Err(stale());
				}
				// it follows what its settings say, which are written back below
				let again = git(&["branch", "--quiet", "--no-track"]).operand(short(deleted));
				Some(again.and_then(|again| again.operand(commit.as_str())))
			}
			_ => return Err(GitError::Journal(JournalError::Damaged)),
		};
		if let Some(back) = back {
			// a name that git would take for an option can't be given to it, today or later
			self.succeed_among_names(back.map_err(|_| stale())?).await?;
		}
		// git moves and removes settings together with a branch, and takes along what was left under a name before
		let names = before.iter().map(|branch| &branch.name[..]).collect::<Vec<_>>();
		let State::Branches(current) = self.branches(&names).await? else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		for (recorded, current) in before.iter().zip(&current) {
			let section = Self::section_of(&recorded.name);
			self.put_section_back(&section, &current.settings, &recorded.settings).await?;
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// what the settings say about a branch that an action is about to make and check out, for the undo entry
	pub(super) async fn settings_before(&self, reference: &[u8]) -> Result<Option<Own>, GitError> {
		let settings = self.own_settings().await?;
		let settings = Self::settings_of(&Self::section_of(reference), &settings);
		Ok((!settings.is_empty()).then_some(Own::Settings(settings)))
	}

	/// deletes a branch that git made for an action that failed after that, and leaves the settings that stood
	/// there before it
	pub(super) async fn delete_left_behind(&self, reference: &[u8], own: Option<&Own>) -> Result<(), GitError> {
		self.succeed(self.deletion_of(reference)?).await?;
		self.put_settings_before(own, reference).await.map(drop)
	}

	/// deletes the branch that an action made, and leaves the settings that stood there before it
	pub(super) async fn delete_made(&self, entry: &Entry, reference: &[u8], made: &String) -> Result<(), GitError> {
		// a commit that came to it on the way back is under no other name
		if self.exact(reference).await?.as_ref() != Some(made) {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let delete = self.deletion_of(reference);
		let delete = delete.map_err(|_| GitError::UndoStale(entry.title.clone()))?;
		self.succeed_among_names(delete).await?;
		self.put_settings_before(entry.own.as_ref(), reference).await.map(drop)
	}

	/// whether the branch that an action made is gone, once what was there before it is back, where an undo that
	/// stopped in between is taken to its end
	/// `can_tell` says whether the pin of the entry tells such an undo from me, who left the branch in a terminal
	pub(super) async fn is_rid_of(
		&self,
		entry: &Entry,
		made: &[u8],
		commit: &String,
		can_tell: bool,
	) -> Result<bool, GitError> {
		if self.exact(made).await?.is_none() {
			return match &entry.own {
				Some(own) => self.put_settings_before(Some(own), made).await,
				None => Ok(true),
			};
		}
		// the pin holds a commit from the first step of an undo on, and before that a tree or nothing
		let pin = Self::pin_name(entry.id);
		if !can_tell || self.commit_of(pin.as_bytes()).await?.is_none() {
			return Ok(false);
		}
		self.can_go(made).await?;
		self.delete_made(entry, made, commit).await?;
		Ok(true)
	}

	/// writes the settings again that stood there before an action made a branch, once that branch is gone, and
	/// says whether it did
	/// it goes on where an undo stopped halfway, and leaves whatever else the name got since
	pub(super) async fn put_settings_before(&self, own: Option<&Own>, reference: &[u8]) -> Result<bool, GitError> {
		let Some(Own::Settings(settings)) = own else {
			return Ok(false);
		};
		let section = Self::section_of(reference);
		let now = Self::settings_of(&section, &self.own_settings().await?);
		let goes_on = settings.starts_with(&now);
		if goes_on {
			self.put_section_back(&section, &now, settings).await?;
		}
		Ok(goes_on)
	}

	/// the name in full of a branch that is about to be made, where a rename gives the name of the branch that
	/// makes room for it
	/// git must take the name exactly as it is written, because the undo journal goes by the name, and `@{-1}`
	/// for one is a way to say "the branch before this one"
	pub(super) async fn new_reference(&self, name: &OsStr, makes_room: Option<&[u8]>) -> Result<Vec<u8>, GitError> {
		// this command reads its words by their place, so the name can't be taken for an option
		let check = Invocation::git(Effect::Reads, &self.folder, &["check-ref-format"]).option("--branch", name);
		let checked = Self::read(&self.runner, check, Warnings::SpoilTheAnswer).await?;
		// git makes a branch named `@` and then takes that name for what is checked out wherever it is used
		if checked.trim_ascii_end() != name.as_bytes() || name == "@" {
			return Err(GitError::NotABranchName);
		}
		let reference = Self::reference_of(name);
		if self.in_the_way(&reference, makes_room).await?.is_empty() { Ok(reference) } else { Err(GitError::NameTaken) }
	}

	/// refuses unless a branch or a tag, named in full, can be renamed or deleted without leaving something behind
	/// that leads nowhere
	pub(super) async fn can_go(&self, reference: &[u8]) -> Result<(), GitError> {
		let listed = self.listed_with(reference).await?;
		// git would take a word such as `@{-1}` for the branch that was checked out before, and the undo journal
		// would know nothing of that branch
		let Some(own) = listed.iter().find(|branch| branch.name == reference) else {
			return Err(GitError::NoSuchReference);
		};
		// a pointer would be left without its branch, or come back from an undo as a branch of its own
		if !own.points_at.is_empty() || listed.iter().any(|branch| branch.points_at == reference) {
			return Err(GitError::PointerReference);
		}
		// git tells by the letters whether a branch is checked out, and this disk checks out `OTHER` where the
		// branch is `other`, so the checkout would be left without its branch
		let trees = self.worktrees().await?;
		let checked_out = trees.iter().filter_map(|tree| tree.branch.as_deref());
		for checked_out in checked_out.filter(|checked_out| *checked_out != reference) {
			if self.on_disk(checked_out, reference)? == OnDisk::OneFile {
				return Err(GitError::CheckedOutInAnotherSpelling);
			}
		}
		Ok(())
	}

	/// moves every branch and tag out of a file of its own into the one list that git keeps, before one of them goes
	/// this disk has one file for `v1` and `V1`, and where only one of them stands in it git would delete both
	pub(super) async fn pack_names(&self) -> Result<(), GitError> {
		// git takes a file whose accent is two signs for the name with one sign, and would pack it over the branch
		// or the tag that really has that name
		let [listed, spelled] = self.listed_and_spelled().await?;
		let mut listed = listed.iter();
		if listed.any(|(name, object)| spelled.get(name).is_some_and(|own| own != object)) {
			return self.pack_returned().await;
		}
		let pack = Invocation::git(Effect::Writes, &self.folder, &["pack-refs", "--all"]);
		self.succeed(pack).await.map(drop)
	}

	/// every name with its object, first as git lists it on a mac and then as it is spelled
	async fn listed_and_spelled(&self) -> Result<[BTreeMap<Vec<u8>, Vec<u8>>; 2], GitError> {
		let options = ["for-each-ref", "--format=%(refname)%00%(objectname)"];
		let list = Invocation::git(Effect::Reads, &self.folder, &options);
		let read = async |list| {
			let list = Self::read(&self.runner, list, Warnings::AreBesideThePoint).await?;
			let lines = list.split(|byte| *byte == b'\n');
			let names = lines.filter_map(|line| Field::split_once(line, b"\0"));
			let names = names.map(|(name, object)| (name.to_vec(), object.to_vec()));
			Ok::<_, GitError>(names.collect::<BTreeMap<_, _>>())
		};
		let listed = read(list.clone()).await?;
		// a name with an accent has one in both lists, so without any there is nothing more to ask
		let spelled = match listed.keys().all(|name| name.is_ascii()) {
			true => listed.clone(),
			false => read(list.as_spelled()).await?,
		};
		Ok([listed, spelled])
	}

	/// the same for a name that an undo has just brought back, which is in a file of its own again
	/// git would also read that file for the names beside it, and on a mac it would list an accent that is written as
	/// two signs as one
	pub(super) async fn pack_returned(&self) -> Result<(), GitError> {
		let pack = Invocation::git(Effect::Writes, &self.folder, &["pack-refs", "--all"]);
		self.succeed(pack.as_spelled()).await.map(drop)
	}

	/// runs the command of an undo that takes a branch or a tag away or gives one its name back
	pub(super) async fn succeed_among_names(&self, command: Invocation) -> Result<(), GitError> {
		self.pack_names().await?;
		self.succeed(command).await?;
		self.pack_returned().await
	}

	/// has git list a name as it is spelled that an undo has just brought back or brought back before it was cut off
	/// such a name is in a file of its own, and one with an accent of two signs is listed with one sign until then
	pub(super) async fn pack_misspelled(&self, before: &State) -> Result<(), GitError> {
		let names = match before {
			State::Remotes { references: Some(references), .. } => {
				references.iter().map(|reference| &reference.name).collect()
			}
			_ => Vec::from_iter(Self::taken_away(before)),
		};
		if names.iter().all(|name| name.is_ascii()) {
			return Ok(());
		}
		let [listed, spelled] = self.listed_and_spelled().await?;
		let mut names = names.into_iter();
		match names.any(|name| !listed.contains_key(name) && spelled.contains_key(name)) {
			true => self.pack_returned().await,
			false => Ok(()),
		}
	}

	/// the branch or the tag that an action takes away
	fn taken_away(before: &State) -> Option<&Vec<u8>> {
		match before {
			State::Tag { name, object: Some(_) } => Some(name),
			State::Branches(branches) => {
				let gone = branches.iter().find(|branch| branch.commit.is_some());
				gone.map(|branch| &branch.name)
			}
			_ => None,
		}
	}

	/// the names that share a file or a folder on this disk with the branch or the tag that an action takes away
	pub(super) async fn beside(&self, before: &State) -> Result<Vec<Vec<u8>>, GitError> {
		let Some(gone) = Self::taken_away(before) else {
			return Ok(Vec::new());
		};
		let mut beside = self.in_the_way(gone, None).await?;
		beside.retain(|name| name != gone);
		Ok(beside)
	}

	/// whether a name that an undo gives back is in the way of one that was not there before the action
	pub(super) async fn is_taken_since(
		&self,
		entry: &Entry,
		reference: &[u8],
		makes_room: Option<&[u8]>,
	) -> Result<bool, GitError> {
		let in_the_way = self.in_the_way(reference, makes_room).await?;
		Ok(in_the_way.iter().any(|name| !entry.beside.contains(name)))
	}

	/// the branches or the tags that a name in full would get in the way of
	/// the branch that makes room in a rename may still need a folder where the new name is a file, or the other
	/// way around, but two spellings of one name stay one name
	pub(super) async fn in_the_way(&self, reference: &[u8], makes_room: Option<&[u8]>) -> Result<Vec<Vec<u8>>, GitError> {
		let mut in_the_way = Vec::new();
		for taken in self.listed_with(reference).await? {
			let allowed: &[OnDisk] = match makes_room {
				Some(leaving) if leaving == taken.name => &[OnDisk::Apart, OnDisk::Nested],
				_ => &[OnDisk::Apart],
			};
			if !allowed.contains(&self.on_disk(&taken.name, reference)?) {
				in_the_way.push(taken.name);
			}
		}
		Ok(in_the_way)
	}

	/// whether this disk keeps two names in full apart, as files and in every folder on the way to them
	pub(super) fn are_apart(&self, one: &[u8], other: &[u8]) -> Result<bool, GitError> {
		Ok(self.on_disk(one, other)? == OnDisk::Apart)
	}

	/// what this disk makes of two names in full
	/// it has one name for upper and lower case and for more than that, for every folder of a name, and git only
	/// notices while the older branch is a file of its own, so after a cleanup the newer branch would be read where
	/// the older one is looked for
	pub(super) fn on_disk(&self, one: &[u8], other: &[u8]) -> Result<OnDisk, GitError> {
		let is_slash = |byte: &u8| *byte == b'/';
		let (mut parts, mut other_parts) = (one.split(is_slash), other.split(is_slash));
		let mut spelled_in_two_ways = false;
		loop {
			match (parts.next(), other_parts.next()) {
				(None, None) => return Ok(OnDisk::OneFile),
				(None, _) | (_, None) => return Ok(OnDisk::Nested),
				(Some(part), Some(other_part)) if self.is_one_name(part, other_part)? => {
					spelled_in_two_ways |= part != other_part;
				}
				// from here on they go separate ways
				_ if spelled_in_two_ways => return Ok(OnDisk::FolderInTwoSpellings),
				_ => return Ok(OnDisk::Apart),
			}
		}
	}

	/// whether this disk keeps two parts of names in one file or folder
	fn is_one_name(&self, part: &[u8], other: &[u8]) -> Result<bool, GitError> {
		if part == other || (part.is_ascii() && other.is_ascii()) {
			return Ok(part.eq_ignore_ascii_case(other));
		}
		// a name that is no text can't be a file on this disk at all, so it shares one with nothing
		if str::from_utf8(part).is_err() || str::from_utf8(other).is_err() {
			return Ok(false);
		}
		// beyond the plain letters only the disk itself knows: a sharp s and two s, an accent as one sign or as two
		Ok(self.journal().has_one_name_for(OsStr::from_bytes(part), OsStr::from_bytes(other))?)
	}

	/// the section of the settings that is about a branch, which is named in full
	fn section_of(reference: &[u8]) -> Vec<u8> {
		[b"branch.", Self::short(reference)].concat()
	}

	pub(super) fn reference_of(branch: &OsStr) -> Vec<u8> {
		[b"refs/heads/", branch.as_bytes()].concat()
	}

	/// the command that deletes a branch, named in full
	/// git's own idea of a merged branch only looks at what is checked out and at the followed branch, so whether
	/// the commits of the branch can go is asked before this, and git is told to go ahead
	pub(super) fn deletion_of(&self, reference: &[u8]) -> Result<Invocation, InvocationError> {
		let options = ["branch", "--quiet", "--delete", "--force"];
		Invocation::git(Effect::Writes, &self.folder, &options)
			.as_spelled()
			.operand(OsStr::from_bytes(Self::short(reference)))
	}

	/// the name of a branch as lists show it and as commands take it
	pub fn short(reference: &[u8]) -> &[u8] {
		reference.strip_prefix(b"refs/heads/").unwrap_or(reference)
	}

	/// the name of a branch as a terminal takes it, which has the remote in front for a branch of a remote
	pub(super) fn short_with_remote(reference: &[u8]) -> &[u8] {
		let remote = reference.strip_prefix(b"refs/remotes/");
		remote.unwrap_or(Self::short(reference))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{MergeCommit, NewBranch, OwnCommits},
		crate::{
			command::{Effect, Invocation, InvocationError},
			git::{Action, Done, GitError, NewTag, Repository},
			sandbox::Sandbox,
			undo::{BranchState, Journal, Kind, State},
		},
		std::{
			ffi::OsString,
			fs::{self, File, Permissions},
			hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
			iter,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
			time::{Duration, SystemTime},
		},
	};

	impl MergeCommit {
		const EACH: [Self; 3] = [Self::WhenNeeded, Self::Always, Self::Never];
	}

	impl Sandbox {
		/// every local branch with its commit, and every setting of the repository, which hold what a branch follows
		fn branches(&self, folder: &Path) -> String {
			let branches = self.text(folder, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads"]);
			let settings = self.text(folder, &["config", "--local", "--list"]);
			format!("{branches}\n{settings}")
		}

		fn new_branch(name: &str, start: &str, tracks: bool, checks_out: bool) -> Action {
			Action::CreateBranch(NewBranch { name: OsString::from(name), start: OsString::from(start), tracks, checks_out })
		}

		fn delete(name: &str, own_commits: OwnCommits) -> Action {
			Action::DeleteBranch(OsString::from(name), own_commits)
		}

		fn merge(revision: &str, commit: MergeCommit) -> Action {
			Action::Merge(OsString::from(revision), commit)
		}
	}

	#[test]
	fn create_branch_test_new_branch_is_checked_out_with_my_changes_and_undo_leaves_no_trace() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("create");
		fs::write(folder.join("staged"), b"staged\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("staged"), b"changed again\n").expect("the file is written");
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		// from where i am, and from another branch whose files differ
		for from in ["main", "other"] {
			let created = sandbox.apply(&folder, Sandbox::new_branch("feature/new", from, false, true));
			assert_eq!(created, Ok(Done::Quietly), "{from}");
			assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/feature/new");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), sandbox.text(&folder, &["rev-parse", from]));
			assert_eq!(sandbox.staged(&folder, "staged"), b"staged\n");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Create branch feature/new"))), "{from}");
			assert_eq!(sandbox.snapshot(&folder), start, "{from}");
			assert_eq!(sandbox.branches(&folder), branches, "{from}");
		}
	}

	#[test]
	fn create_branch_test_without_checking_out_nothing_moves_and_what_it_follows_is_what_i_said() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("create");
		// my settings would make every new branch follow its start, or none
		for (number, setting) in ["always", "false"].into_iter().enumerate() {
			let always = Invocation::git(Effect::Writes, &folder, &["config"]).operand("branch.autoSetupMerge");
			assert!(sandbox.run(always.and_then(|always| always.operand(setting)).expect("names")).succeeded());
			let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
			for tracks in [false, true] {
				let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "origin/main", tracks, false));
				assert_eq!(created, Ok(Done::Quietly), "{number} {tracks}");
				assert_eq!(sandbox.snapshot(&folder), start, "{number} {tracks}");
				let follows = sandbox.text(&folder, &["for-each-ref", "--format=%(upstream)", "refs/heads/topic"]);
				assert_eq!(follows, if tracks { "refs/remotes/origin/main" } else { "" }, "{number}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(undone, Ok(Done::Undone(String::from("Create branch topic"))), "{number} {tracks}");
				assert_eq!(sandbox.branches(&folder), branches, "{number} {tracks}");
			}
		}
	}

	#[test]
	fn create_branch_test_name_that_is_taken_moves_no_branch_and_leaves_nothing_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("taken");
		// one branch at another commit than the new one would start at, one at the very same, and the one i am on
		sandbox.git(&folder, &["branch", "same"]);
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		for name in ["other", "same", "main"] {
			for checks_out in [false, true] {
				let refused = sandbox.apply(&folder, Sandbox::new_branch(name, "main", false, checks_out));
				if checks_out {
					assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
				} else {
					assert_eq!(refused, Err(GitError::NameTaken), "{name}");
				}
				assert_eq!(sandbox.snapshot(&folder), start, "{name} {checks_out}");
				assert_eq!(sandbox.branches(&folder), branches, "{name} {checks_out}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{name} {checks_out}");
			}
		}
	}

	#[test]
	fn create_branch_test_refusal_on_a_branch_without_a_commit_is_not_said_to_have_gone_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unborn", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "other"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "new"]);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "file"]);
		fs::write(folder.join("file"), "mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		// git would have to write over my file, and what it was asked for is the name i am on already
		let create = Sandbox::new_branch("new", "refs/heads/other", false, true);
		let refused = sandbox.apply(&folder, create);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn create_branch_test_names_and_starts_that_git_would_read_as_something_else_make_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("names");
		// one of the names below stands for the branch that was checked out before, which is gone, so git would
		// make it anew
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "visited"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "visited"]);
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		let names = ["-x", "--force", "@{-1}", "a b", "", "a..b", "x.lock", "HEAD", "@", "line\nfeed", "a:b", "-"];
		for name in names {
			for checks_out in [false, true] {
				// with a checkout, git decides what these two words mean
				if checks_out && name.starts_with('@') {
					continue;
				}
				let refused = sandbox.apply(&folder, Sandbox::new_branch(name, "main", false, checks_out));
				assert!(refused.is_err(), "{name:?} {checks_out}: {refused:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{name:?} {checks_out}");
				assert_eq!(sandbox.branches(&folder), branches, "{name:?} {checks_out}");
			}
		}
		for start_point in ["--force", "-", "", "nothing of that name", "main --force", "@{-1}x"] {
			for checks_out in [false, true] {
				let refused = sandbox.apply(&folder, Sandbox::new_branch("fine", start_point, false, checks_out));
				assert!(refused.is_err(), "{start_point:?} {checks_out}: {refused:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{start_point:?} {checks_out}");
				assert_eq!(sandbox.branches(&folder), branches, "{start_point:?} {checks_out}");
			}
		}
		// odd and still a plain name
		for name in ["+topic", "caf\u{e9}/\u{1f600}", "refs/heads/nested", "feature/{a,b}"] {
			let created = sandbox.apply(&folder, Sandbox::new_branch(name, "other", false, false));
			assert_eq!(created, Ok(Done::Quietly), "{name:?}");
			let reference = format!("refs/heads/{name}");
			let made = Invocation::git(Effect::Reads, &folder, &["rev-parse", "--verify", "--quiet"]);
			let made = sandbox.run(made.operand(reference).expect("a name"));
			assert_eq!(String::from_utf8_lossy(&made.output).trim(), sandbox.text(&folder, &["rev-parse", "other"]));
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))), "{name:?}");
			assert_eq!(sandbox.branches(&folder), branches, "{name:?}");
		}
	}

	#[test]
	fn create_branch_test_undo_keeps_a_branch_that_got_a_commit_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("committed since", &[("file", b"1\n")]);
		for checks_out in [false, true] {
			let name = if checks_out { "checked-out" } else { "aside" };
			assert_eq!(sandbox.apply(&folder, Sandbox::new_branch(name, "main", false, checks_out)), Ok(Done::Quietly));
			// a commit made in a terminal, on the new branch
			sandbox.git(&folder, &["checkout", "--quiet", name]);
			sandbox.commit(&folder, "file", "work on the new branch\n");
			let made = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["checkout", "--quiet", if checks_out { name } else { "main" }]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::UndoStale(_))), "{checks_out}: {undone:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", name]), made, "{checks_out}");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		}
	}

	#[test]
	fn create_branch_test_ignored_file_comes_back_with_an_undo_and_stays_private() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("ignored");
		let mine = Permissions::from_mode(0o600);
		fs::set_permissions(folder.join("secrets.env"), mine).expect("a mode that can be set");
		let action = Sandbox::new_branch("new", "other", false, true);
		sandbox.goes_over_and_back(&folder, action, &["secrets.env"], &[]);
	}

	/// helpers for the tests that have git write over a file that it ignores
	impl Sandbox {
		/// a repository on main with a file that git ignores, where the branch named other has a file of that name
		fn with_an_ignored_file(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"1\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			self.commit(&folder, "secrets.env", "committed there\n");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			Self::ignoring(&folder, "secrets.env\n");
			fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("the file is written");
			folder
		}
	}

	#[test]
	fn switch_test_undo_leaves_an_ignored_file_alone_that_was_written_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("written since");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(matches!(switched, Ok(Done::WroteOver { .. })), "{switched:?}");
		let file = folder.join("secrets.env");
		fs::write(&file, b"written since\n").expect("the file is written");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::ChangedInTheWay(PathBuf::from("secrets.env")))
		);
		assert_eq!(fs::read(&file).ok(), Some(b"written since\n".to_vec()));
		// with the file as git wrote it, the way back is open again
		fs::write(&file, b"committed there\n").expect("the file is written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn switch_test_ignored_file_comes_back_after_i_switched_back_in_a_terminal() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("back by hand");
		let start = sandbox.snapshot(&folder);
		let there_and_back = || {
			let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
			assert!(matches!(switched, Ok(Done::WroteOver { .. })), "{switched:?}");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		};
		there_and_back();
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		// and what i made there since is not written over
		there_and_back();
		let file = folder.join("secrets.env");
		fs::write(&file, b"written since\n").expect("the file is written");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UntrackedInTheWay(PathBuf::from("secrets.env")))
		);
		assert_eq!(fs::read(&file).ok(), Some(b"written since\n".to_vec()));
	}

	#[test]
	fn switch_test_conflict_that_waits_is_refused_by_git_itself_and_leaves_nothing_to_undo() {
		for is_merge in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_an_ignored_file("conflict waits");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "mine\n");
			let earlier = Sandbox::new_branch("earlier", "main", false, false);
			assert_eq!(sandbox.apply(&folder, earlier), Ok(Done::Quietly));
			let stopping: &[&str] = match is_merge {
				true => &["merge", "side"],
				false => &["cherry-pick", "--no-commit", "side"],
			};
			let stopped = Invocation::git(Effect::Writes, &folder, stopping);
			assert!(!sandbox.run(stopped).succeeded());
			let start = sandbox.snapshot(&folder);
			for action in [Action::Switch(OsString::from("other")), Sandbox::new_branch("new", "other", false, true)] {
				let refused = sandbox.apply(&folder, action);
				assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
				assert_eq!(sandbox.snapshot(&folder), start);
				let newest = sandbox.undoable(&folder);
				assert_eq!(newest, Ok(Some(String::from("Create branch earlier"))));
			}
			// what was done before can still be taken back
			sandbox.git(&folder, &["reset", "--quiet", "--hard"]);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Create branch earlier"))));
		}
	}

	#[test]
	fn switch_test_undo_is_not_done_before_a_file_is_back_where_a_folder_took_its_place() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("folder", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		fs::create_dir(folder.join("conf")).expect("a folder");
		sandbox.commit(&folder, "conf/inside", "committed there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "conf\n");
		fs::write(folder.join("conf"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(matches!(switched, Ok(Done::WroteOver { .. })), "{switched:?}");
		// git keeps the folder on the way back for what i made in it
		fs::write(folder.join("conf/new"), b"made since\n").expect("the file is written");
		for _ in 0..2 {
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UntrackedInTheWay(PathBuf::from("conf"))));
			let made = fs::read(folder.join("conf/new"));
			assert_eq!(made.ok(), Some(b"made since\n".to_vec()));
		}
		let aside = sandbox.root().join("aside");
		fs::rename(folder.join("conf"), aside).expect("moved away");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn switch_test_ignored_file_that_can_not_be_copied_keeps_the_switch_from_starting() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("no copy");
		let file = folder.join("secrets.env");
		let start = sandbox.snapshot(&folder);
		let mode = |mode: u32| {
			fs::set_permissions(&file, Permissions::from_mode(mode)).expect("a mode");
		};
		mode(0o000);
		let refused = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		mode(0o644);
		assert!(refused.is_err(), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// nor is there a copy of a link, which has no bytes of its own
		fs::remove_file(&file).expect("removed");
		symlink("elsewhere", &file).expect("a link");
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Switch(OsString::from("other"))),
			Err(GitError::IgnoredInTheWay(PathBuf::from("secrets.env")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rename_branch_test_name_changes_with_everything_that_hangs_on_it_and_undo_changes_it_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("rename");
		sandbox.git(&folder, &["branch", "aside", "main"]);
		sandbox.git(&folder, &["config", "branch.aside.description", "kept"]);
		for (from, to) in [("main", "trunk"), ("aside", "feature/aside"), ("main", "+plus")] {
			let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
			let renamed = Action::RenameBranch { from: OsString::from(from), to: OsString::from(to) };
			assert_eq!(sandbox.apply(&folder, renamed), Ok(Done::Quietly), "{from}");
			let listed = sandbox.branches(&folder);
			assert!(listed.contains(&format!("refs/heads/{to} ")), "{from}: {listed}");
			assert!(!listed.contains(&format!("refs/heads/{from} ")), "{from}: {listed}");
			assert!(!listed.contains(&format!("branch.{from}.")), "{from}: {listed}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(format!("Rename branch {from} to {to}"))));
			assert_eq!(sandbox.snapshot(&folder), start, "{from}");
			assert_eq!(sandbox.branches(&folder), branches, "{from}");
		}
	}

	#[test]
	fn rename_branch_test_name_that_is_taken_or_is_no_name_changes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("taken");
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		// each with the refusal of the app, and with none where git itself refuses the name
		let pairs = [
			("main", "other", Some(GitError::NameTaken)),
			("other", "main", Some(GitError::NameTaken)),
			("main", "-x", None),
			("main", "@{-1}", Some(GitError::NotABranchName)),
			("main", "a b", None),
			("main", "", None),
			("-x", "fine", Some(GitError::NoSuchReference)),
			("nothing of that name", "fine", Some(GitError::NoSuchReference)),
			("main", "main", Some(GitError::NameTaken)),
		];
		for (from, to, expected) in pairs {
			let renamed = Action::RenameBranch { from: OsString::from(from), to: OsString::from(to) };
			let refused = sandbox.apply(&folder, renamed);
			match expected {
				Some(expected) => assert_eq!(refused, Err(expected), "{from:?} to {to:?}"),
				None => assert!(matches!(refused, Err(GitError::Refused(_))), "{from:?} to {to:?}: {refused:?}"),
			}
			assert_eq!(sandbox.branches(&folder), branches, "{from:?} to {to:?}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{from:?} to {to:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{from:?} to {to:?}: {refused:?}");
		}
	}

	#[test]
	fn new_reference_test_name_that_differs_from_a_branch_only_in_case_is_taken() {
		// on a disk that has one name for both, git reads the new branch where it looks for the old one, once the old
		// one is no longer a file of its own, which is how git's cleanup leaves it
		for (old, new) in [("other", "OTHER"), ("caf\u{e9}", "CAF\u{c9}"), ("stra\u{df}e", "STRASSE")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("case", &[("file", b"1\n")]);
			let create = Invocation::git(Effect::Writes, &folder, &["checkout", "--quiet"]).option("-b", old);
			assert!(sandbox.run(create).succeeded());
			sandbox.commit(&folder, "file", "only here\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["branch", "aside"]);
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
			let attempts = [
				Sandbox::new_branch(new, "main", false, false),
				Action::RenameBranch { from: OsString::from("aside"), to: OsString::from(new) },
				Action::RenameBranch { from: OsString::from(old), to: OsString::from(new) },
			];
			for (number, attempt) in attempts.into_iter().enumerate() {
				assert_eq!(sandbox.apply(&folder, attempt), Err(GitError::NameTaken), "{new} {number}");
				assert_eq!(sandbox.branches(&folder), branches, "{new} {number}");
				assert_eq!(sandbox.snapshot(&folder), start, "{new} {number}");
			}
			// and the old branch still needs my word before it goes with its commit
			let refused = sandbox.apply(&folder, Action::DeleteBranch(OsString::from(old), OwnCommits::Keep));
			assert_eq!(refused, Err(GitError::OnlyOnThisBranch(OsString::from(old))), "{new}");
		}
	}

	#[test]
	fn create_branch_test_name_that_differs_only_in_case_is_left_to_git_and_undo_leaves_no_trace() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("case left to git");
		for is_packed in [false, true] {
			if is_packed {
				sandbox.git(&folder, &["pack-refs", "--all"]);
			}
			let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
			let created = sandbox.apply(&folder, Sandbox::new_branch("OTHER", "main", false, true));
			// git refuses while the branch that is there has a file of its own, and makes the new one once it is packed
			assert_eq!(created.is_ok(), is_packed, "{created:?}");
			if is_packed {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			}
			assert_eq!(sandbox.snapshot(&folder), start, "{is_packed}: {created:?}");
			assert_eq!(sandbox.branches(&folder), branches, "{is_packed}: {created:?}");
		}
	}

	#[test]
	fn new_reference_test_folder_that_differs_from_one_that_is_there_only_in_case_is_taken() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("folders", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "feature/a"]);
		sandbox.git(&folder, &["branch", "deep/er/x"]);
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		// on this disk the new branch would land in the folder that is there, under a name that the list of
		// branches then shows in another way than what is checked out says
		for name in ["Feature/b", "feature/A", "FEATURE/a", "deep/ER/y", "Deep/er/x/y"] {
			let refused = sandbox.apply(&folder, Sandbox::new_branch(name, "main", false, false));
			assert_eq!(refused, Err(GitError::NameTaken), "{name}");
			assert_eq!(sandbox.branches(&folder), branches, "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
		}
		// a folder with exactly the name of one that is there is no clash
		for name in ["feature/b", "deep/er/y", "deep/other", "features/a"] {
			assert_eq!(sandbox.apply(&folder, Sandbox::new_branch(name, "main", false, false)), Ok(Done::Quietly), "{name}");
		}
	}

	#[test]
	fn delete_branch_test_setting_without_a_value_comes_back_as_the_yes_it_means() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("flag", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "topic"]);
		let config = folder.join(".git/config");
		let mut settings = fs::read(&config).expect("readable");
		settings.extend_from_slice(b"[branch \"topic\"]\n\trebase\n");
		fs::write(&config, settings).expect("written");
		let rebases = || sandbox.text(&folder, &["config", "--type=bool", "--get", "branch.topic.rebase"]);
		assert_eq!(rebases(), "true");
		assert!(matches!(sandbox.apply(&folder, Sandbox::delete("topic", OwnCommits::Keep)), Ok(Done::Deleted(_))));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete branch topic"))));
		assert_eq!(rebases(), "true");
	}

	#[test]
	fn merge_test_branch_named_in_full_is_merged_where_a_tag_has_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("same name");
		// a tag of the same name on another commit, which git prefers wherever the short name is used
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.git(&folder, &["tag", "other", "main"]);
		let theirs = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD^2"]), theirs);
		// the message can't use the short name here, which would read as the tag
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "Merge branch 'refs/heads/other'");
		// and a new branch starts where the branch is, not where the tag is
		for checks_out in [false, true] {
			let name = if checks_out { "second" } else { "first" };
			let created = sandbox.apply(&folder, Sandbox::new_branch(name, "refs/heads/other", false, checks_out));
			assert_eq!(created, Ok(Done::Quietly), "{checks_out}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", name]), theirs, "{checks_out}");
		}
	}

	#[test]
	fn rename_branch_test_undo_overwrites_no_branch_that_took_the_old_name_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("taken since");
		let renamed = Action::RenameBranch { from: OsString::from("other"), to: OsString::from("renamed") };
		assert_eq!(sandbox.apply(&folder, renamed), Ok(Done::Quietly));
		sandbox.git(&folder, &["branch", "other", "main"]);
		let branches = sandbox.branches(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.branches(&folder), branches);
	}

	#[test]
	fn delete_branch_test_branch_comes_back_with_its_commit_and_all_its_settings() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("delete");
		sandbox.git(&folder, &["branch", "--quiet", "--track", "topic", "origin/main"]);
		// settings whose values could be read as options, are empty, or stand there twice
		for (name, value) in [("description", "--force"), ("note", ""), ("merge", "refs/heads/second"), ("rebase", "true")]
		{
			let setting = format!("branch.topic.{name}");
			let add = Invocation::git(Effect::Writes, &folder, &["config", "--add"]).operand(setting);
			assert!(sandbox.run(add.expect("a name").value(value)).succeeded());
		}
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		let deleted = sandbox.apply(&folder, Sandbox::delete("topic", OwnCommits::Keep));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		let left = sandbox.branches(&folder);
		assert!(!left.contains("topic"), "{left}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Delete branch topic"))));
		assert_eq!(sandbox.branches(&folder), branches);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn delete_branch_test_commits_that_only_it_holds_need_my_word_and_come_back_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("own commits");
		let branches = sandbox.branches(&folder);
		let refused = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::Keep));
		assert_eq!(refused, Err(GitError::OnlyOnThisBranch(OsString::from("other"))));
		assert_eq!(sandbox.branches(&folder), branches);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		let deleted = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::GiveUp));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		// nothing but the app holds the commit now, and git removes what nothing holds
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Delete branch other"))));
		assert_eq!(sandbox.branches(&folder), branches);
		assert_eq!(sandbox.text(&folder, &["show", "other:file"]), "2");
	}

	#[test]
	fn delete_branch_test_branch_that_is_checked_out_here_or_in_another_working_tree_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("checked out");
		let elsewhere = sandbox.root().join("second tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet"]).operand(&elsewhere);
		assert!(sandbox.run(add.and_then(|add| add.operand("other")).expect("names")).succeeded());
		let branches = sandbox.branches(&folder);
		for name in ["main", "other"] {
			for own_commits in [OwnCommits::Keep, OwnCommits::GiveUp] {
				let refused = sandbox.apply(&folder, Sandbox::delete(name, own_commits));
				assert!(refused.is_err(), "{name}: {refused:?}");
				assert_eq!(sandbox.branches(&folder), branches, "{name}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
			}
		}
	}

	#[test]
	fn delete_branch_test_names_that_are_no_branch_delete_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("names");
		sandbox.git(&folder, &["branch", "aside"]);
		sandbox.git(&folder, &["tag", "v1"]);
		let branches = sandbox.branches(&folder);
		let references = sandbox.text(&folder, &["for-each-ref"]);
		for name in ["-D", "--all", "--remotes", "", "origin/main", "v1", "refs/heads/aside", "aside main", "*", "a*"] {
			let refused = sandbox.apply(&folder, Sandbox::delete(name, OwnCommits::GiveUp));
			assert!(refused.is_err(), "{name:?}: {refused:?}");
			assert_eq!(sandbox.branches(&folder), branches, "{name:?}");
			assert_eq!(
				sandbox.text(&folder, &["for-each-ref", "refs/heads", "refs/remotes", "refs/tags"]),
				references,
				"{name:?}"
			);
		}
	}

	#[test]
	fn delete_branch_test_undo_moves_no_branch_that_took_the_name_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("name taken");
		assert!(matches!(sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::GiveUp)), Ok(Done::Deleted(_))));
		sandbox.git(&folder, &["branch", "other", "main"]);
		let branches = sandbox.branches(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.branches(&folder), branches);
	}

	#[test]
	fn merge_test_branch_moves_forward_or_gets_a_merge_commit_and_undo_goes_back_around_my_changes() {
		for commit in [MergeCommit::WhenNeeded, MergeCommit::Always] {
			for diverged in [false, true] {
				let sandbox = Sandbox::new();
				let folder = sandbox.committed("merge", &[("file", b"1\n"), ("untouched", b"1\n")]);
				sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
				sandbox.commit(&folder, "file", "2\n");
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				// my own settings would squash the merge or leave it without a commit
				sandbox.git(&folder, &["config", "branch.main.mergeOptions", "--squash --no-commit"]);
				if diverged {
					sandbox.commit(&folder, "mine", "mine\n");
				}
				// git merges two lines of commits only when nothing is staged, and carries staged changes along
				// where the branch only moves forward
				let fast_forward = !diverged && commit == MergeCommit::WhenNeeded;
				if fast_forward {
					fs::write(folder.join("untouched"), b"staged\n").expect("the file is written");
					sandbox.git(&folder, &["add", "--all"]);
				}
				fs::write(folder.join("untouched"), b"changed again\n").expect("the file is written");
				let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
				// named in full as the window names it, and the message still has the short name
				let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", commit));
				assert!(matches!(merged, Ok(Done::Merged(_))), "{commit:?} {diverged}: {merged:?}");
				assert_eq!(fs::read(folder.join("file")).expect("readable"), b"2\n");
				let parents = sandbox.text(&folder, &["rev-list", "--parents", "-1", "HEAD"]);
				let with_commit = diverged || commit == MergeCommit::Always;
				assert_eq!(parents.split(' ').count(), if with_commit { 3 } else { 2 }, "{commit:?} {diverged}");
				if with_commit {
					assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "Merge branch 'other'");
				}
				let staged = if fast_forward { &b"staged\n"[..] } else { b"1\n" };
				assert_eq!(sandbox.staged(&folder, "untouched"), staged, "{commit:?} {diverged}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(undone, Ok(Done::Undone(String::from("Merge other"))), "{commit:?} {diverged}");
				assert_eq!(sandbox.snapshot(&folder), start, "{commit:?} {diverged}");
				assert_eq!(sandbox.branches(&folder), branches, "{commit:?} {diverged}");
			}
		}
	}

	#[test]
	fn merge_test_branch_of_a_remote_whose_name_starts_with_a_dash_is_merged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("dash");
		sandbox.commit(&folder, "mine", "mine\n");
		// git takes such a name for a remote, and the name in full is no option
		sandbox.git(&folder, &["update-ref", "refs/remotes/-x/other", "other"]);
		let theirs = sandbox.text(&folder, &["rev-parse", "refs/remotes/-x/other"]);
		let merge = Sandbox::merge("refs/remotes/-x/other", MergeCommit::WhenNeeded);
		let merged = sandbox.apply(&folder, merge);
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD^2"]), theirs);
	}

	#[test]
	fn merge_test_remote_branch_is_named_as_a_terminal_names_it_unless_a_branch_of_mine_has_that_name() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("remote branch");
		let theirs = sandbox.pushed_from(&elsewhere, "theirs", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "mine", "mine\n");
		let subject = || sandbox.text(&folder, &["log", "-1", "--format=%s"]);
		// named in full as the window names it, which is not what goes into the history that is pushed
		let merge = || Sandbox::merge("refs/remotes/origin/main", MergeCommit::WhenNeeded);
		let merged = sandbox.apply(&folder, merge());
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(subject(), "Merge remote-tracking branch 'origin/main' into topic");
		let title = String::from("Merge origin/main");
		assert_eq!(sandbox.undoable(&folder), Ok(Some(title.clone())));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)));
		// a branch of mine takes the short name for another commit, which git would merge in its place
		sandbox.git(&folder, &["branch", "origin/main", "topic"]);
		let merged = sandbox.apply(&folder, merge());
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD^2"]), theirs);
		assert_eq!(subject(), "Merge remote-tracking branch 'refs/remotes/origin/main' into topic");
	}

	#[test]
	fn merge_test_without_a_branch_checked_out_undo_goes_back_to_the_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("detached");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&folder, "mine", "made without a branch\n");
		let start = sandbox.snapshot(&folder);
		let merged = sandbox.apply(&folder, Sandbox::merge("other", MergeCommit::WhenNeeded));
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "--merges", "HEAD"]), "1");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn merge_test_conflict_is_said_in_the_words_of_git_and_is_no_action_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("conflict");
		sandbox.commit(&folder, "file", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let refused = sandbox.apply(&folder, Sandbox::merge("other", MergeCommit::WhenNeeded));
		let refused = refused.expect_err("both changed the same line");
		assert!(refused.to_string().to_lowercase().contains("conflict"), "{refused}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), mine);
		assert!(folder.join(".git/MERGE_HEAD").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn merge_test_nothing_to_merge_moves_nothing_and_leaves_nothing_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("up to date");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		let start = sandbox.snapshot(&folder);
		for commit in MergeCommit::EACH {
			assert_eq!(sandbox.apply(&folder, Sandbox::merge("main", commit)), Ok(Done::Quietly));
			assert_eq!(sandbox.snapshot(&folder), start);
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn merge_test_ignored_file_of_mine_comes_back_with_an_undo() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_an_ignored_file("ignored");
			if diverged {
				sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=mine"]);
			}
			for commit in MergeCommit::EACH {
				let action = Sandbox::merge("other", commit);
				sandbox.goes_over_and_back(&folder, action, &["secrets.env"], &[]);
			}
		}
	}

	#[test]
	fn merge_test_ignored_file_comes_back_after_a_conflict_was_aborted() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("aborted", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		fs::write(folder.join("file"), b"theirs\n").expect("written");
		sandbox.commit(&folder, "secrets.env", "committed there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		Sandbox::ignoring(&folder, "secrets.env\n");
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("the file is written");
		let merge = || Sandbox::merge("other", MergeCommit::WhenNeeded);
		let start = sandbox.snapshot(&folder);
		// while the merge waits an undo waits too, also after i went to work on the conflict
		let merged = sandbox.apply(&folder, merge());
		assert!(matches!(merged, Err(GitError::WroteOver { .. })), "{merged:?}");
		for solved in [false, true] {
			if solved {
				fs::write(folder.join("file"), b"solved\n").expect("written");
				sandbox.git(&folder, &["add", "file"]);
			}
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress));
		}
		sandbox.git(&folder, &["merge", "--abort"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		sandbox.goes_over_and_back(&folder, merge(), &["secrets.env"], &["merge", "--abort"]);
	}

	#[test]
	fn undo_test_merge_that_a_terminal_took_back_whole_stops_the_undo_and_names_the_action_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("void");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let tag = NewTag { name: OsString::from("v1"), revision: OsString::from("HEAD"), message: None };
		sandbox.apply(&folder, Action::CreateTag(tag)).expect("a tag");
		let merged = sandbox.apply(&folder, Sandbox::merge("other", MergeCommit::WhenNeeded));
		assert!(matches!(merged, Err(GitError::WroteOver { .. })), "{merged:?}");
		sandbox.git(&folder, &["merge", "--abort"]);
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("written");
		let aborted = sandbox.snapshot(&folder);
		// an undo is about what the menu names, and nothing is left of that here
		assert_eq!(sandbox.open(&folder).undoable().title, "Merge other");
		let said = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			said.map(|done| done.to_string()),
			Ok(String::from(
				"\u{201c}Merge other\u{201d} has nothing left to undo. Undo now takes back \u{201c}Create tag v1\u{201d}"
			))
		);
		assert_eq!(sandbox.snapshot(&folder), aborted);
		sandbox.apply(&folder, Action::Undo(None)).expect("something to undo");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_merge_that_was_concluded_says_where_the_old_content_of_an_ignored_file_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("concluded");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("the file is written");
		let merged = sandbox.apply(&folder, Sandbox::merge("other", MergeCommit::WhenNeeded));
		assert!(matches!(merged, Err(GitError::WroteOver { .. })), "{merged:?}");
		sandbox.commit(&folder, "file", "solved\n");
		let start = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start);
		let reason = Sandbox::reason_beside_the_copy(undone);
		assert!(matches!(reason, GitError::UndoStale(_)), "{reason:?}");
	}

	#[test]
	fn merge_test_names_that_git_would_read_as_something_else_merge_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("names");
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.git(&folder, &["tag", "v1", "other"]);
		let start = sandbox.snapshot(&folder);
		for name in ["--abort", "-", "", "--squash", "other --squash", "nothing of that name", "@{upstream}", "-s ours"] {
			let refused = sandbox.apply(&folder, Sandbox::merge(name, MergeCommit::WhenNeeded));
			assert!(refused.is_err(), "{name:?}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name:?}");
		}
		// a tag and a commit by its hash are fine
		let hash = sandbox.text(&folder, &["rev-parse", "other"]);
		for name in ["v1", hash.as_str()] {
			let merged = sandbox.apply(&folder, Sandbox::merge(name, MergeCommit::WhenNeeded));
			assert!(matches!(merged, Ok(Done::Merged(_))), "{name}: {merged:?}");
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))), "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
		}
	}

	#[test]
	fn switch_test_commits_made_without_a_branch_stay_until_the_switch_can_no_longer_be_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("left behind", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&folder, "file", "made without a branch\n");
		let left = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("main"))), Ok(Done::Quietly));
		// no branch holds the commit, and git forgets such commits when it cleans up
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), left);
	}

	#[test]
	fn switch_test_other_branch_is_checked_out_and_undo_goes_back_also_to_no_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("switching", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "feature/\u{fc}n\u{ef}"]);
		let start = sandbox.snapshot(&folder);
		let branch = OsString::from("feature/\u{fc}n\u{ef}");
		assert_eq!(sandbox.apply(&folder, Action::Switch(branch.clone())), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/feature/\u{fc}n\u{ef}");
		let undone = Done::Undone(String::from("Check out feature/\u{fc}n\u{ef}"));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(undone));
		assert_eq!(sandbox.snapshot(&folder), start);
		// from a commit that no branch is checked out at
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		let detached = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(branch)), Ok(Done::Quietly));
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), detached);
		// the branch that is checked out already is no change
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("main"))), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("main"))), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)).map(drop), Ok(()));
		assert_eq!(sandbox.snapshot(&folder), detached);
	}

	#[test]
	fn switch_test_change_of_mine_that_the_other_branch_would_overwrite_stops_the_switch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("overwriting", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "other\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), b"my own work\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn switch_test_names_that_git_would_read_as_something_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("names", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "other"]);
		// a remote branch of that name must not be turned into a new local branch on the way
		sandbox.git(&folder, &["remote", "add", "origin", "../nowhere.git"]);
		let remote = Invocation::git(Effect::Writes, &folder, &["update-ref"]).operand("refs/remotes/origin/only-there");
		assert!(sandbox.run(remote.and_then(|remote| remote.operand("HEAD")).expect("names")).succeeded());
		let start = sandbox.snapshot(&folder);
		for name in ["--detach", "-", "only-there", "no such branch", "other~0", ""] {
			let refused = sandbox.apply(&folder, Action::Switch(OsString::from(name)));
			assert!(refused.is_err(), "{name:?}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name:?}");
		}
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]).lines().count(), 2);
	}

	#[test]
	fn switch_test_ignored_file_of_mine_is_never_overwritten_for_good() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ignored", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "secrets.env", "committed there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "secrets.env\n");
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_undo_brings_back_what_was_staged_when_the_other_branch_holds_the_same() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("same change");
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_failure_halfway_does_not_leave_the_files_of_the_other_branch_staged_here() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("locked head");
		let start = sandbox.snapshot(&folder);
		let lock = folder.join(".git/HEAD.lock");
		fs::write(&lock, b"").expect("a lock");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(switched.is_err(), "{switched:?}");
		fs::remove_file(&lock).expect("the test's own lock");
		// an undo that puts it right would be as good as a switch that leaves nothing behind
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_undo_leaves_alone_what_was_staged_in_a_terminal_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("staged since");
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		fs::write(folder.join("new"), b"staged in a terminal\n").expect("the file is written");
		sandbox.git(&folder, &["add", "new"]);
		// going back and leaving it staged would be as good as refusing to go back
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.staged(&folder, "new"), b"staged in a terminal\n", "{undone:?}");
		assert_eq!(fs::read(folder.join("new")).expect("still there"), b"staged in a terminal\n", "{undone:?}");
	}

	#[test]
	fn switch_test_commits_made_in_a_submodule_without_a_branch_stay_checked_out() {
		let sandbox = Sandbox::new();
		// git refuses to clone a submodule from this disk unless my settings allow it
		fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		// the other branch wants the submodule at another commit
		let inner = folder.join("inner");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&inner, "file", "2\n");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=moved"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "HEAD~1"]);
		sandbox.commit(&inner, "file", "work in the submodule\n");
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["config", "submodule.recurse", "true"]);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), mine, "no branch holds the commit: {switched:?}");
	}

	#[test]
	fn switch_test_undo_stages_again_what_was_staged_also_after_git_has_cleaned_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("cleaned up", &[("file", b"1\n"), ("second", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		// both files change in one commit, so no commit has the one without the other
		fs::write(folder.join("second"), b"2\n").expect("the file is written");
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// one file is staged as the other branch has it, so the index is a mix that no commit holds
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		// git removes what nothing points to, and the tree of the index is in no commit
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn switch_test_branch_that_is_gone_is_not_taken_for_one_with_its_full_name_inside_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("nested gone");
		// what a slip in a terminal leaves behind, and git finds it where it looks for refs/heads/other
		sandbox.git(&folder, &["branch", "refs/heads/other", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("main"))), Ok(Done::Quietly));
		sandbox.git(&folder, &["branch", "--quiet", "-D", "other"]);
		let start = sandbox.snapshot(&folder);
		// the branch to go back to is gone for good, which is said once and then no longer stands in the way
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn check_out_test_commit_is_checked_out_without_a_branch_and_undo_goes_back_to_the_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("old commit");
		sandbox.git(&folder, &["tag", "--annotate", "--message=words", "v1", "other"]);
		fs::write(folder.join("mine"), b"not in the repository\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let other = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		// by its hash, by a branch named in full, and by a tag with words of its own
		for commit in [other.as_str(), "refs/heads/other", "v1"] {
			let checked_out = sandbox.apply(&folder, Action::CheckOut(OsString::from(commit)));
			let Ok(Done::CheckedOut(entry)) = checked_out else {
				panic!("{commit}: {checked_out:?}");
			};
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), other, "{commit}");
			let on_a_branch = Invocation::git(Effect::Reads, &folder, &["symbolic-ref", "--quiet", "HEAD"]);
			assert!(!sandbox.run(on_a_branch).succeeded(), "{commit}: a branch is checked out");
			// the commit that is checked out already is nothing to report and nothing to take back
			assert_eq!(sandbox.apply(&folder, Action::CheckOut(OsString::from(commit))), Ok(Done::Quietly), "{commit}");
			// the number in the report is the one that its undo button goes back by
			assert!(matches!(sandbox.apply(&folder, Action::Undo(Some(entry))), Ok(Done::Undone(_))), "{commit}");
			assert_eq!(sandbox.snapshot(&folder), start, "{commit}");
		}
		// a word that is no commit, and one that git would read as an option
		let no_commit = ["", "nothing of that name", "main..other", "HEAD:file"];
		let no_commit = no_commit.map(|word| (word, GitError::NoSuchCommit));
		let option = GitError::Invocation(InvocationError::OperandLooksLikeOption);
		let options = ["--orphan", "-", "--detach"].map(|word| (word, option.clone()));
		for (word, expected) in no_commit.into_iter().chain(options) {
			assert_eq!(sandbox.apply(&folder, Action::CheckOut(OsString::from(word))), Err(expected), "{word:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{word:?}");
		}
		// a change of mine that the commit would overwrite stops it
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert!(matches!(sandbox.apply(&folder, Action::CheckOut(OsString::from(other))), Err(GitError::Refused(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn switch_test_undo_goes_back_to_a_branch_that_has_no_commit_yet() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no commit yet", &[("file", b"1\n")]);
		sandbox.git(&folder, &["switch", "--quiet", "--orphan", "fresh"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("main"))), Ok(Done::Quietly));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn switch_test_branch_that_is_gone_does_not_block_the_undo_of_older_actions_forever() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gone", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "other"]);
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		let stage = Action::Stage(vec![PathBuf::from("file")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		sandbox.git(&folder, &["branch", "--quiet", "-D", "main"]);
		let first = sandbox.apply(&folder, Action::Undo(None));
		assert!(first.is_err(), "{first:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))));
	}

	#[test]
	fn switch_test_undo_that_worked_is_not_called_a_failure_because_of_a_hook_that_runs_after_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("failing hook");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		Sandbox::with_hook(&folder, "post-checkout", "exit 1");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		assert_eq!(undone, Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn switch_test_hook_that_fails_afterwards_is_not_called_a_failed_switch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook afterwards");
		let start = sandbox.snapshot(&folder);
		let commit = OsString::from(sandbox.text(&folder, &["rev-parse", "other"]));
		Sandbox::with_hook(&folder, "post-checkout", "echo no luck; exit 1");
		for (action, branch) in [
			(Action::Switch(OsString::from("other")), "other"),
			(Action::CheckOut(commit), ""),
			(Sandbox::new_branch("topic", "refs/heads/other", false, true), "topic"),
		] {
			let said = format!("{action:?}");
			let done = sandbox.apply(&folder, action);
			let current = sandbox.text(&folder, &["branch", "--show-current"]);
			assert_eq!(current, branch, "{said}");
			assert_eq!(fs::read(folder.join("file")).ok(), Some(b"2\n".to_vec()));
			let Err(GitError::HookFailedAfterwards(refusal)) = &done else {
				panic!("{said}: {done:?}");
			};
			assert_eq!(refusal.to_string(), "no luck", "{said}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{said}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{said}");
		}
	}

	#[test]
	fn switch_test_refusal_that_moved_nothing_is_not_said_to_have_gone_through() {
		for action in
			[Action::Switch(OsString::from("other")), Sandbox::new_branch("topic", "refs/heads/other", false, true)]
		{
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("hook before");
			sandbox.git(&folder, &["checkout", "--quiet", "other"]);
			sandbox.commit(&folder, "video", "large\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			// a hook that would fail once all files are there, and a filter of mine that fails halfway through them
			Sandbox::with_hook(&folder, "post-checkout", "exit 1");
			sandbox.with_my_config("[filter \"remote\"]\n\tsmudge = false\n\trequired\n");
			fs::write(folder.join(".git/info/attributes"), "video filter=remote\n").expect("written");
			let refused = sandbox.apply(&folder, action);
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			let current = sandbox.text(&folder, &["branch", "--show-current"]);
			assert_eq!(current, "main");
		}
	}

	#[test]
	fn switch_test_branch_whose_name_starts_with_a_plus() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("plus", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "+topic"]);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("+topic"))), Ok(Done::Quietly));
	}

	/// helpers for the tests that attack a whole branch action together with its undo
	impl Sandbox {
		fn rename(from: &str, to: &str) -> Action {
			Action::RenameBranch { from: OsString::from(from), to: OsString::from(to) }
		}

		/// whether git still has a commit after it removed everything that nothing holds
		fn survives_a_cleanup(&self, folder: &Path, commit: &str) -> bool {
			self.git(folder, &["reflog", "expire", "--expire=now", "--all"]);
			self.git(folder, &["gc", "--quiet", "--prune=now"]);
			let kept = Invocation::git(Effect::Reads, folder, &["cat-file", "-e"]).operand(format!("{commit}^{{commit}}"));
			self.run(kept.expect("a name")).succeeded()
		}

		/// an entry that came with the repository and that the app takes for one of its own
		fn plants_an_entry(&self, folder: &Path, kind: Kind, before: State, after: State) {
			let journal = Journal::new(&folder.join(".git"));
			let entry = journal.begin(kind, String::from("Planted"), before);
			journal.finish(entry.expect("written"), after).expect("written");
		}
	}

	#[test]
	fn rename_branch_test_undo_does_not_give_the_branch_settings_left_over_under_the_new_name() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("left over");
		// a branch of the new name was there once, and something else left its settings behind
		sandbox.git(&folder, &["config", "branch.trunk.remote", "elsewhere"]);
		sandbox.git(&folder, &["config", "branch.trunk.merge", "refs/heads/old"]);
		let settings = || {
			let listed = sandbox.branches(&folder);
			let own = listed.lines().filter(|line| line.starts_with("branch.main."));
			own.map(String::from).collect::<Vec<_>>()
		};
		let start = settings();
		assert_eq!(sandbox.apply(&folder, Sandbox::rename("main", "trunk")), Ok(Done::Quietly));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(settings(), start, "{undone:?}");
	}

	#[test]
	fn branches_test_branch_with_a_full_name_inside_its_name_does_not_stand_in_for_a_deleted_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("nested", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "topic"]);
		// what a slip in a terminal leaves behind, and git finds it where it looks for refs/heads/topic
		sandbox.git(&folder, &["branch", "refs/heads/topic"]);
		let branches = sandbox.branches(&folder);
		let deleted = sandbox.apply(&folder, Sandbox::delete("topic", OwnCommits::Keep));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete branch topic"))));
		assert_eq!(sandbox.branches(&folder), branches);
	}

	#[test]
	fn branches_test_password_in_the_first_setting_is_never_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("first setting", &[("file", b"1\n")]);
		// written in front of every other setting, where nothing but the start of the list stands before it
		let config = folder.join(".git/config");
		let rest = fs::read_to_string(&config).expect("the settings");
		let remote = "[remote \"origin\"]\n\turl = https://dominik:correct HUNTER2@host.example/r.git\n";
		fs::write(&config, format!("{remote}{rest}")).expect("written");
		let branches = smol::block_on(sandbox.open(&folder).branches(&[b"refs/heads/main"]));
		assert!(branches.is_ok(), "{branches:?}");
		assert!(!sandbox.log_shows(b"HUNTER2"));
	}

	#[test]
	fn branches_test_new_branch_beside_one_with_a_full_name_inside_its_name_can_be_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("nested create");
		sandbox.git(&folder, &["branch", "refs/heads/topic"]);
		let branches = sandbox.branches(&folder);
		for start in ["main", "other"] {
			assert_eq!(sandbox.apply(&folder, Sandbox::new_branch("topic", start, false, false)), Ok(Done::Quietly));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.branches(&folder), branches, "{start}: {undone:?}");
		}
	}

	#[test]
	fn put_branches_back_test_undo_hides_no_branch_whose_name_this_disk_takes_for_the_same() {
		for renames in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("case since");
			let gone =
				if renames { Sandbox::rename("other", "renamed") } else { Sandbox::delete("other", OwnCommits::GiveUp) };
			assert!(sandbox.apply(&folder, gone).is_ok());
			// made in a terminal since, with work of its own, and packed as git's cleanup does it
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "OTHER"]);
			sandbox.commit(&folder, "file", "work on the newer branch\n");
			let newer = sandbox.text(&folder, &["rev-parse", "refs/heads/OTHER"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/OTHER"]), newer, "{renames}: {undone:?}");
		}
	}

	#[test]
	fn new_reference_test_accents_written_in_two_ways_are_one_name_on_this_disk() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("accents", &[("file", b"1\n")]);
		// a branch from another system, whose accent is a sign of its own
		let old = "refs/heads/cafe\u{301}";
		sandbox.commit(&folder, "file", "only here\n");
		let theirs = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		fs::write(
			folder.join(".git/packed-refs"),
			format!("# pack-refs with: peeled fully-peeled sorted \n{theirs} {old}\n"),
		)
		.expect("written");
		let listed = || sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/heads"]);
		assert!(listed().contains(old), "{}", listed());
		let created = sandbox.apply(&folder, Sandbox::new_branch("caf\u{e9}", "main", false, false));
		let own = smol::block_on(sandbox.open(&folder).only_on(old.as_bytes())).expect("a list");
		assert_eq!(own.len(), 1, "the older branch is read as the new one: {created:?}\n{}", listed());
	}

	#[test]
	fn put_branches_back_test_accent_of_two_signs_comes_back_and_its_twin_with_one_sign_stays() {
		let (mine, twin) = ("cafe\u{301}", "caf\u{e9}");
		for (has_twin, renames) in [(true, false), (true, true), (false, false), (false, true)] {
			let told = format!("has a twin {has_twin}, renames {renames}");
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("twins");
			sandbox.git(&folder, &["branch", "a", "other"]);
			if has_twin {
				sandbox.git(&folder, &["branch", "b", "main"]);
			}
			// a repository that came with both in the one list of git
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let packed = folder.join(".git/packed-refs");
			let names = fs::read_to_string(&packed).expect("readable");
			let names = names.replace("refs/heads/a\n", &format!("refs/heads/{mine}\n"));
			let names = names.replace("refs/heads/b\n", &format!("refs/heads/{twin}\n"));
			fs::write(&packed, names).expect("written");
			// git writes this into every new repository on a mac
			sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
			let start = sandbox.branches(&folder);
			assert!(start.contains(mine) && start.contains(twin) == has_twin, "{start}");
			let (action, title) = if renames {
				let title = format!("Rename branch {mine} to renamed");
				(Sandbox::rename(mine, "renamed"), title)
			} else {
				let delete = Sandbox::delete(mine, OwnCommits::GiveUp);
				(delete, format!("Delete branch {mine}"))
			};
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{told}: {done:?}");
			let left = sandbox.branches(&folder);
			assert!(!left.contains(mine) && left.contains(twin) == has_twin, "{told}: {left}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)), "{told}");
			assert_eq!(sandbox.branches(&folder), start, "{told}");
		}
	}

	#[test]
	fn delete_branch_test_branch_that_is_checked_out_under_another_case_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("checked out in another case");
		// typed in a terminal, which works on this disk and leaves HEAD at a name that no list has
		sandbox.git(&folder, &["checkout", "--quiet", "OTHER"]);
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		let deleted = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::Keep));
		assert_eq!(sandbox.branches(&folder), branches, "{deleted:?}");
		assert_eq!(sandbox.snapshot(&folder), start, "{deleted:?}");
	}

	#[test]
	fn delete_branch_test_commits_that_only_a_pointer_to_the_branch_shows_need_my_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pointer");
		sandbox.git(&folder, &["symbolic-ref", "refs/heads/alias", "refs/heads/other"]);
		let branches = sandbox.branches(&folder);
		// the pointer leads nowhere once the branch is gone, so the branch stays whatever i say about its commits
		for own_commits in [OwnCommits::Keep, OwnCommits::GiveUp] {
			let refused = sandbox.apply(&folder, Sandbox::delete("other", own_commits));
			assert_eq!(refused, Err(GitError::PointerReference), "{own_commits:?}");
			assert_eq!(sandbox.branches(&folder), branches, "{own_commits:?}");
		}
	}

	#[test]
	fn delete_branch_test_undo_brings_a_pointer_back_as_a_pointer() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pointer back");
		sandbox.git(&folder, &["symbolic-ref", "refs/heads/alias", "refs/heads/other"]);
		let deleted = sandbox.apply(&folder, Sandbox::delete("alias", OwnCommits::GiveUp));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let target = sandbox.text(&folder, &["for-each-ref", "--format=%(symref)", "refs/heads/alias"]);
		assert_eq!(target, "refs/heads/other", "{deleted:?} {undone:?}");
	}

	#[test]
	fn delete_branch_test_name_that_stands_for_another_branch_deletes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("stands for");
		let branches = sandbox.branches(&folder);
		let deleted = sandbox.apply(&folder, Sandbox::delete("@{-1}", OwnCommits::GiveUp));
		assert_eq!(sandbox.branches(&folder), branches, "{deleted:?}");
	}

	#[test]
	fn rename_branch_test_old_name_that_stands_for_another_branch_renames_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("stands for");
		let branches = sandbox.branches(&folder);
		for name in ["@{-1}", "@"] {
			let renamed = sandbox.apply(&folder, Sandbox::rename(name, "fine"));
			assert_eq!(sandbox.branches(&folder), branches, "{name}: {renamed:?}");
		}
	}

	#[test]
	fn put_branches_back_test_planted_entry_can_not_name_a_branch_by_what_was_checked_out_before() {
		for kind in [Kind::Created, Kind::Renamed] {
			let sandbox = Sandbox::new();
			// the commits of other are my work since the repository arrived
			let folder = sandbox.with_other_branch("planted");
			let branches = sandbox.branches(&folder);
			let none = |name: &str| BranchState {
				name: format!("refs/heads/{name}").into_bytes(),
				commit: None,
				settings: Vec::new(),
			};
			let state = State::Branches(match kind {
				Kind::Renamed => vec![none("elsewhere"), none("@{-1}")],
				_ => vec![none("@{-1}")],
			});
			sandbox.plants_an_entry(&folder, kind, state.clone(), state);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.branches(&folder), branches, "{kind:?}: {undone:?}");
		}
	}

	#[test]
	fn put_branches_back_test_commit_of_a_branch_whose_creation_was_undone_survives_a_cleanup() {
		for checks_out in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("rescued", &[("file", b"1\n")]);
			sandbox.commit(&folder, "file", "work that lost its branch\n");
			let lost = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
			// a new branch brings the commit back into sight, and command-z takes the branch away again
			assert_eq!(sandbox.apply(&folder, Sandbox::new_branch("rescue", &lost, false, checks_out)), Ok(Done::Quietly));
			assert!(sandbox.survives_a_cleanup(&folder, &lost), "the branch holds it");
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
			assert!(
				sandbox.survives_a_cleanup(&folder, &lost),
				"{checks_out}: the undo let go of the only thing that held the commit"
			);
		}
	}

	#[test]
	fn delete_branch_test_settings_that_a_locked_config_kept_do_not_come_back_twice() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("locked config");
		sandbox.git(&folder, &["branch", "--quiet", "--track", "topic", "origin/main"]);
		let branches = sandbox.branches(&folder);
		let lock = folder.join(".git/config.lock");
		fs::write(&lock, b"").expect("a lock");
		let deleted = sandbox.apply(&folder, Sandbox::delete("topic", OwnCommits::Keep));
		fs::remove_file(&lock).expect("the test's own lock");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.branches(&folder), branches, "{deleted:?} {undone:?}");
	}

	#[test]
	fn create_branch_test_failure_halfway_leaves_no_branch_behind_that_no_undo_knows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("halfway");
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		let lock = folder.join(".git/HEAD.lock");
		fs::write(&lock, b"").expect("a lock");
		let created = sandbox.apply(&folder, Sandbox::new_branch("new", "other", false, true));
		assert!(created.is_err(), "{created:?}");
		fs::remove_file(&lock).expect("the test's own lock");
		// an undo that puts it right would be as good as a refusal that leaves nothing behind
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{created:?}, {undone:?}");
		assert_eq!(sandbox.branches(&folder), branches, "{created:?}, {undone:?}");
	}

	#[test]
	fn merge_test_ignored_file_is_safe_where_a_folder_that_was_renamed_takes_new_files_along() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("renamed folder");
		fs::create_dir(folder.join("old")).expect("a folder");
		fs::write(folder.join("old/second"), "a second file\n").expect("the file is written");
		sandbox.commit(&folder, "old/first", "the first file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "old/secrets.env", "committed there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["mv", "old", "new"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
		// without looking for renames the file arrives under its old folder
		sandbox.git(&folder, &["config", "branch.main.mergeOptions", "-Xno-renames"]);
		Sandbox::ignoring(&folder, "secrets.env\n");
		fs::create_dir(folder.join("old")).expect("a folder");
		let ignored = folder.join("old/secrets.env");
		fs::write(&ignored, b"nowhere else\n").expect("the file is written");
		let merged = sandbox.apply(&folder, Sandbox::merge("other", MergeCommit::WhenNeeded));
		assert_eq!(fs::read(&ignored).expect("still there"), b"nowhere else\n", "{merged:?}");
	}

	#[test]
	fn merge_test_options_that_a_branch_has_for_its_merges_change_nothing_however_they_are_written() {
		// git reads this setting like a line in a shell, with quotes, with short options run together, and more
		let written =
			["-Xno-renames", "\"-Xno-renames\"", "'-X' no-renames", "-nXno-renames", "-qXno-renames", "\\-Xno-renames"];
		for options in written {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("own options");
			fs::create_dir(folder.join("old")).expect("a folder");
			fs::write(folder.join("old/second"), "a second file\n").expect("the file is written");
			sandbox.commit(&folder, "old/first", "the first file\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "old/secrets.env", "committed there\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["mv", "old", "new"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			let set = Invocation::git(Effect::Writes, &folder, &["config"]).operand("branch.main.mergeOptions");
			assert!(sandbox.run(set.expect("a name").value(options)).succeeded());
			// without looking for renames their file would arrive under the old folder, over mine
			Sandbox::ignoring(&folder, "secrets.env\n");
			fs::create_dir(folder.join("old")).expect("a folder");
			let ignored = folder.join("old/secrets.env");
			fs::write(&ignored, b"nowhere else\n").expect("the file is written");
			let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
			assert_eq!(fs::read(&ignored).expect("still there"), b"nowhere else\n", "{options}: {merged:?}");
			// git looked for renames as it does by itself, and asks where the new file belongs
			let asked = merged.expect_err("a question about the place of the file").to_string();
			assert!(asked.contains("new/secrets.env"), "{options}: {asked}");
		}
		// and options that would make another kind of merge of it
		// with a branch checked out and without one, where git looks for the options under another name
		let written = ["-s ours", "--strategy=ours", "-Xours", "--squash", "--no-commit --no-ff", "--ff-only"];
		let settings = ["branch.main.mergeOptions", "branch.HEAD.mergeOptions"];
		for (options, setting) in written.into_iter().flat_map(|options| settings.map(|setting| (options, setting))) {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("own options");
			sandbox.commit(&folder, "mine", "mine\n");
			if setting == "branch.HEAD.mergeOptions" {
				sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
			}
			let set = Invocation::git(Effect::Writes, &folder, &["config"]).operand(setting);
			assert!(sandbox.run(set.expect("a name").value(options)).succeeded());
			let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
			assert!(matches!(merged, Ok(Done::Merged(_))), "{options} {setting}: {merged:?}");
			let parents = sandbox.text(&folder, &["rev-list", "--parents", "-1", "HEAD"]);
			assert_eq!(parents.split(' ').count(), 3, "{options} {setting}");
			assert_eq!(fs::read(folder.join("file")).expect("readable"), b"2\n", "{options} {setting}");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{options} {setting}");
		}
	}

	#[test]
	fn merge_test_my_own_default_way_to_merge_changes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("default way");
		sandbox.commit(&folder, "mine", "mine\n");
		// with this way to merge, git would keep my side and throw theirs away
		sandbox.git(&folder, &["config", "pull.twohead", "ours"]);
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"2\n");
	}

	#[test]
	fn put_branches_back_test_undo_takes_no_branch_away_from_under_a_checkout_or_a_pointer() {
		// a branch made aside, a branch made and checked out, and a branch that got another name
		for case in ["aside", "checked out", "renamed"] {
			for holder in ["checkout in other letters", "pointer"] {
				let sandbox = Sandbox::new();
				let folder = sandbox.with_other_branch("held");
				let made = match case {
					"aside" => Sandbox::new_branch("topic", "main", false, false),
					"checked out" => Sandbox::new_branch("topic", "main", false, true),
					_ => Sandbox::rename("other", "topic"),
				};
				assert_eq!(sandbox.apply(&folder, made), Ok(Done::Quietly), "{case}");
				// in a terminal, something comes to stand on the branch that the undo would take away
				let second = sandbox.root().join("second tree");
				match holder {
					"pointer" => {
						sandbox.git(&folder, &["symbolic-ref", "refs/heads/alias", "refs/heads/topic"]);
					}
					_ if case == "checked out" => {
						let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "--force"]);
						let add = add.operand(&second).and_then(|add| add.operand("TOPIC"));
						assert!(sandbox.run(add.expect("names")).succeeded());
					}
					_ => {
						sandbox.git(&folder, &["checkout", "--quiet", "TOPIC"]);
					}
				}
				let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(undone.is_err(), "{case}, {holder}: {undone:?}");
				assert_eq!(sandbox.branches(&folder), branches, "{case}, {holder}: {undone:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{case}, {holder}: {undone:?}");
			}
		}
	}

	#[test]
	fn create_branch_test_failure_does_not_delete_a_branch_that_somebody_else_made_under_the_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("made meanwhile");
		// the hook stands for a terminal: it turns the app's new branch down and makes one of that name itself,
		// in the moment between the app's look at the names and git's own
		// it does so once, and after that lets everything through, also a delete
		let once = folder.join(".git/turned-down");
		let meanwhile = format!(
			"[ -n \"$INSIDE\" ] || [ -e '{0}' ] && exit 0\ncase \"$1\" in\nprepared) grep -q refs/heads/topic && exit 1;;\naborted) touch '{0}'; INSIDE=1 git branch topic other;;\nesac\nexit 0",
			once.display()
		);
		Sandbox::with_hook(&folder, "reference-transaction", &meanwhile);
		let start = sandbox.snapshot(&folder);
		let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "main", false, true));
		assert!(created.is_err(), "{created:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "topic"]), sandbox.text(&folder, &["rev-parse", "other"]));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn new_reference_test_branch_whose_name_is_no_text_stands_in_the_way_of_no_other_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no text", &[("file", b"1\n")]);
		// a branch from another system, in an encoding that this disk takes for no name at all
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut packed = format!("# pack-refs with: peeled fully-peeled sorted \n{commit} refs/heads/caf").into_bytes();
		packed.extend_from_slice(b"\xe9\n");
		fs::write(folder.join(".git/packed-refs"), packed).expect("written");
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]).lines().count(), 2);
		for name in ["fine", "caf\u{e9}"] {
			assert_eq!(sandbox.apply(&folder, Sandbox::new_branch(name, "main", false, false)), Ok(Done::Quietly), "{name}");
		}
		assert_eq!(sandbox.apply(&folder, Sandbox::rename("main", "tr\u{fc}nk")), Ok(Done::Quietly));
	}

	#[test]
	fn merge_test_file_that_git_was_told_not_to_look_at_is_not_overwritten() {
		// what else makes git refuse the merge, and whether the hidden file is one that the merge would change
		let reasons = ["nothing else", "a changed file in the way", "an untracked file in the way", "something staged"];
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			for (reason, hidden) in reasons.into_iter().flat_map(|reason| [(reason, "file"), (reason, "apart")]) {
				for commit in MergeCommit::EACH {
					for diverged in [false, true] {
						let sandbox = Sandbox::new();
						let folder = sandbox.committed("hidden", &[("file", b"1\n"), ("apart", b"1\n"), ("second", b"1\n")]);
						sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
						fs::write(folder.join("second"), b"2\n").expect("written");
						fs::write(folder.join("new"), b"new\n").expect("written");
						sandbox.commit(&folder, "file", "2\n");
						sandbox.git(&folder, &["checkout", "--quiet", "main"]);
						if diverged {
							sandbox.commit(&folder, "mine", "mine\n");
						}
						let hide = Invocation::git(Effect::Writes, &folder, &["update-index", mark]).paths([hidden]);
						assert!(sandbox.run(hide).succeeded());
						fs::write(folder.join(hidden), b"nowhere else\n").expect("written");
						match reason {
							"a changed file in the way" => fs::write(folder.join("second"), b"changed\n").expect("written"),
							"an untracked file in the way" => fs::write(folder.join("new"), b"mine\n").expect("written"),
							"something staged" => {
								fs::write(folder.join("mine too"), b"staged\n").expect("written");
								sandbox.git(&folder, &["add", "mine too"]);
							}
							_ => {}
						}
						let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", commit));
						let case = format!("{mark}, {reason}, hidden {hidden}, {commit:?}, diverged {diverged}: {merged:?}");
						// whatever git says and does, what the file held is still there
						assert_eq!(fs::read(folder.join(hidden)).expect("readable"), b"nowhere else\n", "{case}");
						// a merge of two lines of commits is not even tried while any file is hidden
						if diverged || commit == MergeCommit::Always {
							assert_eq!(merged, Err(GitError::CanNotBeSaved(PathBuf::from(hidden))), "{case}");
						}
						// and where the branch only moves forward, past a hidden file that the merge leaves alone, it
						// goes through
						if !diverged
							&& commit == MergeCommit::WhenNeeded
							&& hidden == "apart"
							&& matches!(reason, "nothing else" | "something staged")
						{
							assert!(matches!(merged, Ok(Done::Merged(_))), "{case}");
						}
					}
				}
			}
		}
	}

	#[test]
	fn merge_test_tag_that_git_would_rather_merge_than_move_to_does_not_cost_a_hidden_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("loose tag", &[("file", b"1\n"), ("apart", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		// a tag with words of its own that is under no name anymore, which git merges where it could move forward
		sandbox.git(&folder, &["tag", "--annotate", "--message=words", "v1"]);
		let tag = sandbox.text(&folder, &["rev-parse", "refs/tags/v1"]);
		sandbox.git(&folder, &["tag", "--delete", "v1"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "apart"]);
		fs::write(folder.join("apart"), b"nowhere else\n").expect("written");
		// and something staged, for which git refuses a merge of two lines of commits
		fs::write(folder.join("mine too"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "mine too"]);
		let merged = sandbox.apply(&folder, Sandbox::merge(&tag, MergeCommit::WhenNeeded));
		assert_eq!(fs::read(folder.join("apart")).expect("readable"), b"nowhere else\n", "{merged:?}");
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), sandbox.text(&folder, &["rev-parse", "other"]));
	}

	#[test]
	fn merge_test_nothing_to_merge_is_no_reason_to_ask_about_hidden_files() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("old branch");
		sandbox.git(&folder, &["merge", "--quiet", "other"]);
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "mine"]);
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		for commit in MergeCommit::EACH {
			let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", commit));
			assert_eq!(merged, Ok(Done::Quietly), "{commit:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{commit:?}");
		}
	}

	#[test]
	fn merge_test_file_named_like_what_is_checked_out_is_no_reason_to_refuse() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("named HEAD");
		sandbox.commit(&folder, "HEAD", "a file with that name\n");
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
	}

	#[test]
	fn merge_test_ignored_file_under_the_name_git_gives_a_file_in_conflict_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("folder and file", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "data", "a file there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::create_dir(folder.join("data")).expect("a folder");
		sandbox.commit(&folder, "data/mine", "a folder here\n");
		Sandbox::ignoring(&folder, "*~other\n");
		// git moves their file out of the way of my folder, to a name made of the branch
		fs::write(folder.join("data~other"), b"nowhere else\n").expect("the file is written");
		let action = Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded);
		sandbox.goes_over_and_back(&folder, action, &["data~other"], &["merge", "--abort"]);
	}

	#[test]
	fn merge_test_merge_that_a_hook_refused_and_i_aborted_does_not_block_the_undo_before_it() {
		for hook in ["pre-merge-commit", "commit-msg"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("refusing hook");
			sandbox.commit(&folder, "mine", "mine\n");
			assert_eq!(sandbox.apply(&folder, Sandbox::new_branch("earlier", "main", false, false)), Ok(Done::Quietly));
			let start = sandbox.snapshot(&folder);
			Sandbox::with_hook(&folder, hook, "exit 1");
			let refused = sandbox.apply(&folder, Sandbox::merge("other", MergeCommit::WhenNeeded));
			assert!(refused.is_err(), "{hook}: {refused:?}");
			sandbox.git(&folder, &["merge", "--abort"]);
			assert_eq!(sandbox.snapshot(&folder), start, "{hook}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Create branch earlier"))),
				"{hook}"
			);
		}
	}

	#[test]
	fn rename_branch_test_branch_that_is_checked_out_under_another_case_keeps_its_commits_on_screen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("renamed in another case");
		sandbox.git(&folder, &["checkout", "--quiet", "OTHER"]);
		let start = sandbox.snapshot(&folder);
		let renamed = sandbox.apply(&folder, Sandbox::rename("other", "fine"));
		// what is checked out may get the new name along or the rename may be refused, but never lose its commit
		assert_eq!(sandbox.snapshot(&folder).head, start.head, "{renamed:?}");
	}

	#[test]
	fn merge_test_branch_named_like_the_list_of_fetched_commits_brings_only_itself() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("fetched");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "second"]);
		sandbox.commit(&folder, "not asked for", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// git merges every commit that the last fetch marked when it is given this name
		sandbox.git(&folder, &["fetch", "--quiet", ".", "other", "second"]);
		sandbox.git(&folder, &["branch", "FETCH_HEAD", "other"]);
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/FETCH_HEAD", MergeCommit::Always));
		assert!(!folder.join("not asked for").exists(), "{merged:?}");
	}

	#[test]
	fn put_branches_back_test_commit_that_is_gone_does_not_block_the_undo_of_older_actions_forever() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("commit gone");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_branch("earlier", "main", false, false)), Ok(Done::Quietly));
		let deleted = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::GiveUp));
		let Ok(Done::Deleted(entry)) = deleted else { panic!("deleted: {deleted:?}") };
		// somebody removes the reference of the app and cleans up
		let unpin =
			Invocation::git(Effect::Writes, &folder, &["update-ref", "-d"]).operand(format!("refs/gooey/undo/{entry}"));
		assert!(sandbox.run(unpin.expect("a name")).succeeded());
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let first = sandbox.apply(&folder, Action::Undo(None));
		assert!(first.is_err(), "{first:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Create branch earlier"))));
	}

	#[test]
	fn merge_test_git_is_never_left_to_refuse_a_merge_of_two_lines_and_put_the_files_back() {
		let cases = [
			("mine", GitError::StagedInTheWay(PathBuf::from("mine"))),
			("file", GitError::ChangedInTheWay(PathBuf::from("file"))),
			("theirs", GitError::UntrackedInTheWay(PathBuf::from("theirs"))),
		];
		for commit in MergeCommit::EACH {
			for (written, expected) in &cases {
				let sandbox = Sandbox::new();
				let folder = sandbox.committed("refused", &[("file", b"1\n"), ("settings", b"1\n")]);
				sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
				sandbox.commit(&folder, "file", "theirs\n");
				sandbox.commit(&folder, "theirs", "theirs\n");
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				sandbox.commit(&folder, "mine", "1\n");
				// where git refuses such a merge itself, it brings a file that is gone back over what stands there
				fs::remove_file(folder.join("settings")).expect("removed");
				fs::create_dir(folder.join("settings")).expect("a folder");
				fs::write(folder.join("settings/mine"), b"nowhere else\n").expect("written");
				// a change of my own file that is staged, a change of a file that the merge writes, or a file that
				// git doesn't know where one of theirs arrives
				fs::write(folder.join(written), b"nowhere else\n").expect("written");
				if *written == "mine" {
					sandbox.git(&folder, &["add", "mine"]);
				}
				let start = sandbox.snapshot(&folder);
				let merge = Action::Merge(OsString::from("refs/heads/other"), commit);
				assert_eq!(sandbox.apply(&folder, merge).as_ref(), Err(expected), "{written}");
				assert_eq!(sandbox.snapshot(&folder), start, "{written}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{written}");
			}
		}
	}

	#[test]
	fn merge_test_changes_beside_what_the_merge_writes_stay_and_the_merge_is_made() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("beside", &[("file", b"1\n"), ("beside", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "1\n");
		fs::write(folder.join("beside"), b"changed\n").expect("written");
		fs::write(folder.join("new"), b"not known to git\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let merge = Action::Merge(OsString::from("refs/heads/other"), MergeCommit::WhenNeeded);
		assert!(matches!(sandbox.apply(&folder, merge), Ok(Done::Merged(_))));
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"theirs\n");
		assert_eq!(fs::read(folder.join("beside")).expect("readable"), b"changed\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn merge_test_file_that_was_only_written_anew_does_not_stand_in_the_way() {
		for git in ["git", "/usr/bin/git"] {
			let sandbox = Sandbox::with_git(PathBuf::from(git));
			let folder = sandbox.committed("anew", &[("file", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "mine", "1\n");
			let start = sandbox.snapshot(&folder);
			sandbox.touch(&folder.join("file"));
			let merge = Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded);
			let merged = sandbox.apply(&folder, merge);
			assert!(matches!(merged, Ok(Done::Merged(_))), "{git}: {merged:?}");
			let file = fs::read(folder.join("file")).expect("readable");
			assert_eq!(file, b"theirs\n", "{git}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))), "{git}");
			assert_eq!(sandbox.snapshot(&folder), start, "{git}");
		}
	}

	#[test]
	fn merge_test_submodule_that_the_merge_moves_stands_in_the_way_of_nothing() {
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
			let move_to = |commit: &str| {
				let checkout = Invocation::git(Effect::Writes, &inner, &["checkout", "--quiet"]);
				assert!(sandbox.run(checkout.operand(commit).expect("a hash")).succeeded());
			};
			move_to(&first);
			sandbox.commit(&folder, "mine", "1\n");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD:inner"]), first);
			// the submodule itself is where my commit has it, or where their commit has it, as after a pull
			if !in_step {
				move_to(&second);
			}
			let here = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			let merge = Action::Merge(OsString::from("refs/heads/other"), MergeCommit::WhenNeeded);
			let merged = sandbox.apply(&folder, merge);
			assert!(matches!(merged, Ok(Done::Merged(_))), "{in_step}: {merged:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD:inner"]), second, "{in_step}");
			// and the app moves no submodule by itself
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), here, "{in_step}");
		}
	}

	#[test]
	fn merge_test_squash_while_something_waits_for_its_end_is_left_to_git_and_undo_waits_for_the_end() {
		let waiting: [&[&'static str]; 6] = [
			&["merge", "--quiet", "other"],
			&["cherry-pick", "other"],
			&["revert", "--no-edit", "HEAD~1"],
			&["rebase", "--quiet", "other"],
			// a merge that went well and waits for its commit, and a rebase that stopped with nothing in conflict
			&["merge", "--quiet", "--no-commit", "--no-ff", "beside"],
			&["rebase", "--quiet", "--exec", "false", "HEAD~1"],
		];
		for command in waiting {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("waiting", &[("file", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "beside", "main"]);
			sandbox.commit(&folder, "beside", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "apart", "main"]);
			sandbox.commit(&folder, "apart", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "2\n");
			sandbox.commit(&folder, "file", "mine\n");
			sandbox.run(Invocation::git(Effect::Writes, &folder, command));
			let stopped = sandbox.snapshot(&folder);
			let squashed = sandbox.apply(&folder, Sandbox::merge("apart", MergeCommit::Never));
			if command.contains(&"--exec") {
				// a rebase that stopped with nothing in conflict takes what is staged into its next commit
				assert!(matches!(squashed, Ok(Done::Merged(_))), "{squashed:?}");
				let left = sandbox.snapshot(&folder);
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress));
				assert_eq!(sandbox.snapshot(&folder), left);
				assert!(matches!(sandbox.undoable(&folder), Ok(Some(_))));
				continue;
			}
			assert!(squashed.is_err(), "{command:?}: {squashed:?}");
			assert_eq!(sandbox.snapshot(&folder), stopped, "{command:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{command:?}");
		}
	}

	#[test]
	fn merge_test_squash_of_a_tag_that_git_would_rather_merge_carries_along_what_is_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("loose tag", &[("file", b"1\n"), ("apart", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		// a tag with words of its own that is under no name anymore, which git merges where it could move forward
		sandbox.git(&folder, &["tag", "--annotate", "--message=words", "v1"]);
		let tag = sandbox.text(&folder, &["rev-parse", "refs/tags/v1"]);
		sandbox.git(&folder, &["tag", "--delete", "v1"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "apart"]);
		fs::write(folder.join("apart"), b"nowhere else\n").expect("written");
		// and something staged, for which git refuses a merge of two lines of commits
		fs::write(folder.join("mine too"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "mine too"]);
		let start = sandbox.snapshot(&folder);
		let squashed = sandbox.apply(&folder, Sandbox::merge(&tag, MergeCommit::Never));
		assert_eq!(fs::read(folder.join("apart")).expect("readable"), b"nowhere else\n", "{squashed:?}");
		assert!(matches!(squashed, Ok(Done::Merged(_))), "{squashed:?}");
		assert_eq!(sandbox.snapshot(&folder).head, start.head);
		assert_eq!(sandbox.staged(&folder, "file"), b"2\n");
		assert_eq!(sandbox.staged(&folder, "mine too"), b"staged\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn merge_test_squash_is_made_whatever_my_settings_say_about_merge_commits() {
		// git takes each of these for a contradiction of a squash and stops, unless it is told otherwise
		let settings = [
			("merge.ff", "false"),
			("branch.main.mergeOptions", "--no-ff"),
			("branch.main.mergeOptions", "--commit"),
			("branch.main.mergeOptions", "--no-squash"),
		];
		for (setting, value) in settings {
			for diverged in [false, true] {
				let sandbox = Sandbox::new();
				let folder = sandbox.with_other_branch("own settings");
				if diverged {
					sandbox.commit(&folder, "mine", "mine\n");
				}
				let set = Invocation::git(Effect::Writes, &folder, &["config"]).operand(setting);
				assert!(sandbox.run(set.expect("a name").value(value)).succeeded());
				let start = sandbox.snapshot(&folder);
				let squashed = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::Never));
				assert!(matches!(squashed, Ok(Done::Merged(_))), "{setting} {value} {diverged}: {squashed:?}");
				assert_eq!(sandbox.snapshot(&folder).head, start.head, "{setting} {value} {diverged}");
				assert_eq!(sandbox.staged(&folder, "file"), b"2\n", "{setting} {value} {diverged}");
			}
		}
	}

	#[test]
	fn merge_test_file_that_their_side_renamed_in_its_letters_alone_stands_in_nobodys_way() {
		for commit in MergeCommit::EACH {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("letters", &[("File", b"1\n"), ("untouched", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.git(&folder, &["mv", "File", "file"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "mine", "mine\n");
			fs::write(folder.join("untouched"), b"changed and not staged\n").expect("written");
			let start = sandbox.snapshot(&folder);
			// this disk has one name for both, so their file finds its own older self in its place
			let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", commit));
			assert!(matches!(merged, Ok(Done::Merged(_))), "{commit:?}: {merged:?}");
			assert_eq!(sandbox.text(&folder, &["ls-files"]), "file\nmine\nuntouched", "{commit:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Merge other"))),
				"{commit:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{commit:?}");
		}
	}

	#[test]
	fn switch_test_undo_leaves_what_a_hook_staged_on_the_way_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook stages");
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = main ] || exit 0\nprintf 'from the hook\\n' > notes\ngit add notes",
		);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		assert!(!folder.join("notes").exists());
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(fs::read(folder.join("notes")).ok(), Some(b"from the hook\n".to_vec()));
		assert_eq!(sandbox.staged(&folder, "notes"), b"from the hook\n");
	}

	#[test]
	fn switch_test_undo_deletes_nothing_that_a_hook_staged_on_the_way_back_beside_what_was_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook stages beside");
		fs::write(folder.join("staged"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "staged"]);
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = main ] || exit 0\nprintf 'from the hook\\n' > notes\ngit add notes",
		);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		assert!(!folder.join("notes").exists());
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/main");
		assert_eq!(sandbox.staged(&folder, "staged"), b"staged\n");
		assert_eq!(fs::read(folder.join("notes")).ok(), Some(b"from the hook\n".to_vec()), "{undone:?}");
	}

	#[test]
	fn switch_test_undo_does_not_go_back_to_a_branch_that_was_moved_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("moved since");
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		sandbox.git(&folder, &["update-ref", "refs/heads/main", "refs/heads/other"]);
		let start = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn create_branch_test_undo_deletes_no_branch_that_a_hook_checked_out_instead() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook switches");
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = topic ] && git checkout --quiet other\nexit 0",
		);
		let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "main", false, true));
		assert_eq!(created, Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/other");
		let branches = sandbox.branches(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(sandbox.branches(&folder), branches);
	}

	#[test]
	fn create_branch_test_undo_deletes_no_branch_that_a_failing_hook_checked_out_instead() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("failing hook switches");
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = topic ] || exit 0\ngit checkout --quiet other\nexit 1",
		);
		let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "main", false, true));
		assert!(matches!(created, Err(GitError::Refused(_))), "{created:?}");
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/other");
		let branches = sandbox.branches(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.branches(&folder), branches, "{undone:?}");
		assert_eq!(undone, Ok(Done::NothingToUndo));
	}

	/// helpers for the tests of what is said where an action over an ignored file can never be undone
	impl Sandbox {
		/// the reason why the action can't be undone, after a look at whether the ignored file is named and the
		/// folder that is named with it holds the old content
		fn reason_beside_the_copy(result: Result<Done, GitError>) -> GitError {
			let Err(GitError::CopiesKept { refusal, files, folder, .. }) = result else { panic!("{result:?}") };
			assert_eq!(files, [PathBuf::from("secrets.env")]);
			let copy = fs::read(folder.join("0"));
			assert_eq!(copy.ok(), Some(b"nowhere else\n".to_vec()));
			*refusal
		}
	}

	#[test]
	fn create_branch_test_ignored_file_is_named_where_a_hook_checked_out_another_branch() {
		for exit in [0, 1] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_an_ignored_file("hook over an ignored file");
			sandbox.git(&folder, &["branch", "third", "other"]);
			Sandbox::with_hook(
				&folder,
				"post-checkout",
				&format!("[ \"$(git symbolic-ref --short HEAD)\" = topic ] || exit 0\ngit checkout --quiet third\nexit {exit}"),
			);
			let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "other", false, true));
			// only a refusal of git is shown in the sheet with git's own words
			let is_from_git = matches!(&created, Err(error) if error.is_from_git());
			assert_eq!(is_from_git, exit == 1, "{created:?}");
			let reason = Sandbox::reason_beside_the_copy(created);
			// the words of git about a failure stay, and a branch that was made stays as well
			match exit {
				0 => assert!(matches!(reason, GitError::UndoStale(_)), "{reason:?}"),
				_ => assert!(matches!(reason, GitError::Refused(_)), "{reason:?}"),
			}
			let branches = sandbox.branches(&folder);
			assert_eq!(branches.contains("topic"), exit == 0, "{branches}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
			assert_eq!(sandbox.branches(&folder), branches);
		}
	}

	#[test]
	fn create_branch_test_ignored_file_is_named_where_git_makes_a_branch_of_another_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("the branch before");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "before"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["branch", "--quiet", "--delete", "before"]);
		let created = sandbox.apply(&folder, Sandbox::new_branch("@{-1}", "other", false, true));
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/before");
		let reason = Sandbox::reason_beside_the_copy(created);
		assert!(matches!(reason, GitError::UndoStale(_)), "{reason:?}");
	}

	#[test]
	fn create_branch_test_undo_is_not_called_done_while_the_new_branch_is_still_there() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("left in a terminal");
		let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "other", false, true));
		assert!(matches!(created, Ok(Done::WroteOver { .. })), "{created:?}");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let branches = sandbox.branches(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let reason = Sandbox::reason_beside_the_copy(undone);
		assert!(matches!(reason, GitError::UndoStale(_)), "{reason:?}");
		assert_eq!(sandbox.branches(&folder), branches);
	}

	#[test]
	fn create_branch_test_checkout_that_stopped_halfway_is_repaired_by_the_undo() {
		// git moves the files to the start of the new branch and stops before it makes the branch
		let sandbox = Sandbox::with_program(
			"case \"$*\" in\nswitch*) git read-tree -m -u HEAD refs/heads/other; exit 1;;\nesac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("create halfway");
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		let stopped = sandbox.apply(&folder, Sandbox::new_branch("topic", "refs/heads/other", false, true));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"2\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Create branch topic"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.branches(&folder), branches);
	}

	/// helpers for the tests that attack what is checked out with names and files of all kinds
	impl Sandbox {
		/// runs a git command that must work, with words that are only known when the test runs
		fn given(&self, folder: &Path, options: &[&'static str], words: &[&str]) {
			let command = Invocation::git(Effect::Writes, folder, options);
			let command =
				words.iter().fold(command, |command, word| command.operand(*word).expect("a word that is no option"));
			let outcome = self.run(command);
			assert!(outcome.succeeded(), "git {options:?} {words:?} failed: {}", String::from_utf8_lossy(&outcome.errors));
		}
	}

	#[test]
	fn check_out_test_branch_named_like_the_hash_is_not_checked_out_instead() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("named like a hash");
		let wanted = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		// git makes such a branch without a word
		sandbox.given(&folder, &["branch"], &[&wanted, "main"]);
		let checked_out = sandbox.apply(&folder, Action::CheckOut(OsString::from(&wanted)));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), wanted, "{checked_out:?}");
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"2\n".to_vec()));
	}

	#[test]
	fn switch_test_undo_brings_back_what_a_filter_of_mine_hides_from_git() {
		let sandbox = Sandbox::new();
		// my own settings strip the output of a notebook, so git says that the file has no change
		fs::write(sandbox.root().join("home/.gitconfig"), "[filter \"strip\"]\n\tclean = sed /^output/d\n")
			.expect("written");
		let folder = sandbox.committed("notebook", &[(".gitattributes", b"file filter=strip\n"), ("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), b"1\noutput of a long night\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_undo_brings_back_line_ends_that_git_converts() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("line ends", &[(".gitattributes", b"* text=auto\n"), ("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), b"1\r\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_from_a_branch_without_a_commit_nothing_of_mine_is_overwritten() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unborn", &[("file", b"1\n")]);
		sandbox.git(&folder, &["switch", "--quiet", "--orphan", "fresh"]);
		for staged in [false, true] {
			fs::write(folder.join("file"), b"mine\n").expect("written");
			if staged {
				sandbox.git(&folder, &["add", "file"]);
			}
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Action::Switch(OsString::from("main")));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{staged} {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{staged}");
		}
		sandbox.git(&folder, &["rm", "--quiet", "--force", "file"]);
		fs::write(folder.join("staged"), b"mine\n").expect("written");
		sandbox.git(&folder, &["add", "staged"]);
		fs::write(folder.join("loose"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("main")));
		assert_eq!(switched, Ok(Done::Quietly));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		// and an edit made since is not lost on the way to a branch without a commit
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("main")));
		assert_eq!(switched, Ok(Done::Quietly));
		fs::write(folder.join("file"), b"edited since\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"edited since\n".to_vec()), "{undone:?}");
	}

	#[test]
	fn switch_test_undo_deletes_no_untracked_file_of_mine_that_a_hook_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook adds all");
		Sandbox::with_hook(&folder, "post-checkout", "git add --all");
		fs::write(folder.join("staged"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "staged"]);
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert_eq!(switched, Ok(Done::Quietly));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(folder.join("mine")).ok(), Some(b"nowhere else\n".to_vec()), "{undone:?}");
	}

	#[test]
	fn switch_test_undo_that_a_hook_led_elsewhere_is_not_called_done() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook leads elsewhere");
		sandbox.git(&folder, &["branch", "third"]);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = main ] && git checkout --quiet third\nexit 0",
		);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/third");
		assert!(undone.is_err(), "main is not checked out: {undone:?}");
	}

	#[test]
	fn switch_test_repository_of_mine_without_files_is_not_deleted_for_a_file_of_that_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("around", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "nested", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let nested = sandbox.committed("around/nested", &[("work", b"nowhere else\n")]);
		// everything of it is in its commits, and nothing is checked out
		sandbox.git(&nested, &["switch", "--quiet", "--orphan", "fresh"]);
		let commit = sandbox.text(&nested, &["rev-parse", "refs/heads/main"]);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(nested.join(".git").is_dir(), "{switched:?}");
		assert_eq!(sandbox.text(&nested, &["rev-parse", "refs/heads/main"]), commit);
	}

	#[test]
	fn switch_test_file_that_git_was_told_not_to_look_at_is_not_overwritten() {
		let sandbox = Sandbox::new();
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			let folder = sandbox.with_other_branch(&format!("marked {mark}"));
			let marking = Invocation::git(
				Effect::Writes,
				&folder,
				match mark {
					"--skip-worktree" => &["update-index", "--skip-worktree", "file"],
					_ => &["update-index", "--assume-unchanged", "file"],
				},
			);
			assert!(sandbox.run(marking).succeeded());
			fs::write(folder.join("file"), b"mine\n").expect("written");
			let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(fs::read(folder.join("file")).ok(), Some(b"mine\n".to_vec()), "{mark} {switched:?} {undone:?}");
		}
	}

	#[test]
	fn switch_test_ignored_files_come_back_where_a_file_becomes_a_folder_or_a_folder_a_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("turned around", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		fs::create_dir(folder.join("one")).expect("a folder");
		fs::write(folder.join("one/inside"), b"there\n").expect("written");
		sandbox.commit(&folder, "two", "there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "one\ntwo/deep/mine\n");
		// both at once: an ignored file where the folder goes, and one in a folder where the file goes
		fs::write(folder.join("one"), b"mine\n").expect("written");
		fs::create_dir_all(folder.join("two/deep")).expect("folders");
		fs::write(folder.join("two/deep/mine"), b"mine\n").expect("written");
		let action = Action::Switch(OsString::from("other"));
		sandbox.goes_over_and_back(&folder, action, &["one", "two/deep/mine"], &[]);
	}

	#[test]
	fn check_out_test_undo_keeps_the_commit_that_only_the_checkout_held() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("lost commit");
		let lost = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "other"]);
		assert!(matches!(sandbox.apply(&folder, Action::CheckOut(OsString::from(&lost))), Ok(Done::CheckedOut(_))));
		assert!(sandbox.survives_a_cleanup(&folder, &lost));
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert!(sandbox.survives_a_cleanup(&folder, &lost), "the commit is gone");
	}

	#[test]
	fn check_out_test_repositories_with_long_hashes_and_other_reference_storage() {
		let sandbox = Sandbox::new();
		let formats: [&[&'static str]; 2] = [
			&["init", "--quiet", "--initial-branch=main", "--object-format=sha256"],
			&["init", "--quiet", "--initial-branch=main", "--ref-format=reftable"],
		];
		for (number, format) in formats.into_iter().enumerate() {
			let folder = sandbox.root().join(format!("format {number}"));
			fs::create_dir(&folder).expect("a folder");
			sandbox.git(&folder, format);
			sandbox.commit(&folder, "file", "1\n");
			let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.commit(&folder, "file", "2\n");
			let start = sandbox.snapshot(&folder);
			assert!(matches!(sandbox.apply(&folder, Action::CheckOut(OsString::from(&first))), Ok(Done::CheckedOut(_))));
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), first);
			sandbox.commit(&folder, "file", "without a branch\n");
			let detached = sandbox.snapshot(&folder);
			let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("main"))), Ok(Done::Quietly));
			assert_eq!(sandbox.snapshot(&folder), start);
			assert!(sandbox.survives_a_cleanup(&folder, &mine));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), detached, "{undone:?}");
			let stale = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(stale, Err(GitError::UndoStale(_))), "{stale:?}");
			assert_eq!(sandbox.snapshot(&folder), detached);
		}
	}

	#[test]
	fn switch_test_undo_does_not_check_out_a_branch_that_another_working_tree_took_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("two trees");
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		let tree = sandbox.root().join("second tree");
		let path = tree.to_str().expect("text");
		sandbox.given(&folder, &["worktree", "add", "--quiet"], &[path, "main"]);
		let (start, there) = (sandbox.snapshot(&folder), sandbox.snapshot(&tree));
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(refused.is_err(), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.snapshot(&tree), there);
	}

	/// helpers for the tests that attack submodules
	impl Sandbox {
		/// a repository on main with a submodule named inner, and two branches that have a file and a folder of
		/// that name instead
		fn with_submodule(&self) -> PathBuf {
			fs::write(self.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
			self.committed("inner", &[("file", b"1\n")]);
			let folder = self.committed("outer", &[("file", b"1\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "as-file"]);
			self.commit(&folder, "inner", "a file\n");
			self.git(&folder, &["checkout", "--quiet", "-b", "as-folder", "main"]);
			fs::create_dir(folder.join("inner")).expect("a folder");
			self.commit(&folder, "inner/file", "in a folder\n");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			folder
		}

		fn adds_the_submodule(&self, folder: &Path) {
			self.git(folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			self.git(folder, &["commit", "--quiet", "--message=a submodule"]);
		}
	}

	#[test]
	fn switch_test_changes_in_a_submodule_stay_where_the_other_branch_has_a_file_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule();
		sandbox.adds_the_submodule(&folder);
		let inner = folder.join("inner");
		fs::write(inner.join("file"), b"changed\n").expect("written");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("as-file")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(inner.join("file")).ok(), Some(b"changed\n".to_vec()), "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_changes_in_a_submodule_stay_where_the_other_branch_has_a_folder_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule();
		sandbox.adds_the_submodule(&folder);
		let inner = folder.join("inner");
		fs::write(inner.join("file"), b"changed\n").expect("written");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("as-folder")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(inner.join("file")).ok(), Some(b"changed\n".to_vec()), "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_commits_of_a_repository_inside_stay_where_the_other_branch_has_a_file_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule();
		// a repository made in place keeps its commits in its own folder
		let inner = sandbox.committed("outer/inner", &[("file", b"nowhere else\n")]);
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["add", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a repository inside"]);
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("as-file")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(inner.join(".git").is_dir(), "the only copy of {mine} is gone: {switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_words_that_git_reads_as_a_branch_are_left_to_git_and_undo_goes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("left to git");
		sandbox.git(&folder, &["checkout", "--quiet", "--force", "other"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("the file is written");
		// the branch before this one, and on this disk the branch in capitals
		for word in ["@{-1}", "OTHER"] {
			let action = Action::Switch(OsString::from(word));
			sandbox.goes_over_and_back(&folder, action, &["secrets.env"], &[]);
		}
		let start = sandbox.snapshot(&folder);
		for word in ["-", "--force", ""] {
			let refused = sandbox.apply(&folder, Action::Switch(OsString::from(word)));
			assert!(matches!(refused, Err(GitError::Invocation(_))), "{refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{word:?}");
		}
	}

	#[test]
	fn switch_test_file_named_like_the_branch_in_full_does_not_block_the_switch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("named like a file");
		// git can't tell a name that is a branch and a file from each other where a command takes both
		fs::create_dir_all(folder.join("refs/heads")).expect("folders");
		fs::write(folder.join("refs/heads/other"), b"mine\n").expect("written");
		fs::write(folder.join("other"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/other");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn merge_test_file_named_like_the_branch_does_not_block_a_merge_before_the_first_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("named like a file");
		sandbox.git(&folder, &["switch", "--quiet", "--orphan", "fresh"]);
		fs::write(folder.join("other"), b"mine\n").expect("written");
		let theirs = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
		assert_eq!(merged, Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
		assert_eq!(fs::read(folder.join("other")).ok(), Some(b"mine\n".to_vec()));
	}

	#[test]
	fn merge_test_file_named_like_the_branch_does_not_hide_why_git_refuses_the_merge() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("named like a file", &[("file", b"1\n")]);
		// a branch that shares no commit with mine, so git can't say what a merge of the two would make
		sandbox.git(&folder, &["switch", "--quiet", "--orphan", "other"]);
		sandbox.commit(&folder, "theirs", "1\n");
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		fs::write(folder.join("other"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
		let Err(GitError::Refused(outcome)) = &refused else { panic!("{refused:?}") };
		let words = String::from_utf8_lossy(&outcome.errors);
		assert!(words.contains("unrelated histories"), "{words}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn switch_test_branch_named_like_a_hash_or_a_tag_is_the_one_that_is_checked_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("same names");
		let main = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.given(&folder, &["branch"], &[&main, "other"]);
		sandbox.git(&folder, &["tag", "other", "main"]);
		let there = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let start = sandbox.snapshot(&folder);
		for name in [main.as_str(), "other"] {
			assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from(name))), Ok(Done::Quietly));
			assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), format!("refs/heads/{name}"));
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), there);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{name} {undone:?}");
		}
	}

	#[test]
	fn switch_test_undo_that_could_not_stage_again_can_be_tried_again() {
		// the index is locked by somebody for the moment in which the undo stages again what was staged
		let sandbox = Sandbox::with_program(
			"case \"$*\" in\n*read-tree*) [ -e ../tried ] || { : > ../tried; echo 'fatal: index.lock' >&2; exit 128; };;\nesac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("staging fails");
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		assert!(!sandbox.root().join("tried").exists());
		let first = sandbox.apply(&folder, Action::Undo(None));
		assert!(sandbox.root().join("tried").exists());
		let second = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{first:?}, {second:?}");
	}

	#[test]
	fn switch_test_commits_made_in_a_linked_working_tree_without_a_branch_come_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("linked");
		let tree = sandbox.root().join("linked tree");
		let path = tree.to_str().expect("text");
		sandbox.given(&folder, &["worktree", "add", "--quiet", "--detach"], &[path, "main"]);
		// where git keeps what belongs to this tree only is asked for, because its .git is a file
		let runner = Arc::clone(sandbox.runner());
		let linked = smol::block_on(Repository::open(&tree, runner, &[])).expect("a repository");
		let apply = |action| smol::block_on(linked.apply(action));
		sandbox.commit(&tree, "file", "made in the linked one\n");
		let start = sandbox.snapshot(&tree);
		let refused = apply(Action::Switch(OsString::from("main")));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&tree), start);
		assert_eq!(apply(Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		sandbox.git(&tree, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = apply(Action::Undo(None));
		assert_eq!(sandbox.snapshot(&tree), start, "{undone:?}");
	}

	#[test]
	fn switch_test_file_that_is_only_announced_and_files_outside_a_sparse_checkout_stay() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("announced");
		fs::write(folder.join("staged"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "staged"]);
		fs::write(folder.join("announced"), b"mine\n").expect("written");
		sandbox.git(&folder, &["add", "--intent-to-add", "announced"]);
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert_eq!(switched, Ok(Done::Quietly));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		let folder = sandbox.with_other_branch("sparse");
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/nothing"]);
		assert!(!folder.join("file").exists());
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"mine\n".to_vec()), "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_file_whose_name_the_other_branch_spells_differently_keeps_my_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("spelling", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.git(&folder, &["mv", "file", "FILE"]);
		sandbox.commit(&folder, "FILE", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?}, {undone:?}");
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"mine\n".to_vec()), "{switched:?}");
	}

	#[test]
	fn switch_test_file_that_is_only_staged_stays_in_the_index_where_the_other_branch_has_its_name_in_capitals() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged beside", &[("base", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "FILE", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), b"in no commit\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		// this disk has one place for both names, so git writes the file of the other branch over mine and takes
		// it away again on the way back, and the index is then all that holds what i staged
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert_eq!(sandbox.staged(&folder, "file"), b"in no commit\n", "{switched:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.staged(&folder, "file"), b"in no commit\n", "{undone:?}");
	}

	/// helpers for the tests that attack what git does not see of a file
	impl Sandbox {
		/// a repository like the one with another branch, whose file has line ends on disk that git converts, so
		/// that git takes the file for unchanged
		fn with_line_ends_that_git_converts(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[(".gitattributes", b"* text=auto\n"), ("file", b"1\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			self.commit(&folder, "file", "2\n");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			fs::write(folder.join("file"), b"1\r\n").expect("written");
			assert_eq!(self.text(&folder, &["status", "--porcelain"]), "");
			folder
		}
	}

	#[test]
	fn check_out_test_line_ends_that_git_converts_come_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_line_ends_that_git_converts("check out over line ends");
		let other = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let action = Action::CheckOut(OsString::from(other));
		sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
	}

	#[test]
	fn create_branch_test_line_ends_that_git_converts_come_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_line_ends_that_git_converts("create over line ends");
		let action = Sandbox::new_branch("topic", "refs/heads/other", false, true);
		sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
	}

	#[test]
	fn merge_test_line_ends_that_git_converts_come_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_line_ends_that_git_converts("merge over line ends");
		// the branch only has to move forward, which writes the files like a switch, or gets a merge
		for commit in MergeCommit::EACH {
			let action = Sandbox::merge("refs/heads/other", commit);
			sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
		}
	}

	#[test]
	fn switch_test_line_ends_come_back_with_an_undo_where_the_rule_for_them_is_only_staged() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"* text eol=crlf\n"), ("file", b"1\n2\n")];
		let folder = sandbox.committed("rule staged only", &files);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "3\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::remove_file(folder.join(".gitattributes")).expect("removed");
		// what git wrote by the staged rules is nobody's work, and what i write over it is
		let switch = || Action::Switch(OsString::from("other"));
		let done = sandbox.apply(&folder, switch());
		assert!(matches!(done, Ok(Done::Quietly)), "{done:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		fs::write(folder.join("file"), b"1\r\n2\n").expect("written");
		sandbox.goes_over_and_back(&folder, switch(), &["file"], &[]);
	}

	#[test]
	fn switch_test_line_ends_come_back_with_an_undo_where_another_rule_for_them_is_staged() {
		let (rule, none) = ("* text eol=crlf\n", "\n");
		// the rules of main, those of the other branch, the staged ones, and what the file holds
		let cases = [
			("goes", [rule, rule, none], "1\r\n2\r\n"),
			("goes as there", [rule, none, none], "1\r\n2\n"),
			("comes", [none, none, rule], "1\r\n2\n"),
		];
		for (name, [here, there, staged], held) in cases {
			let sandbox = Sandbox::new();
			let files = [(".gitattributes", here.as_bytes()), ("file", &b"1\n2\n"[..])];
			let folder = sandbox.committed(name, &files);
			let rules = folder.join(".gitattributes");
			let stage = |rule| {
				fs::write(&rules, rule).expect("written");
				sandbox.git(&folder, &["add", ".gitattributes"]);
			};
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			stage(there);
			sandbox.commit(&folder, "file", "3\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			// git looks at the file while a rule makes it no change, and not again once that rule is gone
			fs::write(&rules, rule).expect("written");
			fs::write(folder.join("file"), held).expect("written");
			let file = File::options().write(true).open(folder.join("file"));
			let earlier = SystemTime::now() - Duration::from_secs(60);
			let aged = file.and_then(|file| file.set_modified(earlier));
			aged.expect("an earlier time");
			sandbox.git(&folder, &["add", "file"]);
			stage(staged);
			if staged == rule {
				fs::remove_file(&rules).expect("removed");
			}
			let switch = Action::Switch(OsString::from("other"));
			sandbox.goes_over_and_back(&folder, switch, &["file"], &[]);
		}
	}

	#[test]
	fn switch_test_line_ends_come_back_with_an_undo_where_the_rule_for_them_is_not_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("rule on disk only", &[(".gitattributes", b"\n"), ("file", b"1\n2\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "3\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// git goes by the staged rules while it switches, and by those on disk everywhere else
		fs::write(folder.join(".gitattributes"), b"* text eol=crlf\n").expect("written");
		fs::write(folder.join("file"), b"1\r\n2\n").expect("written");
		let action = Action::Switch(OsString::from("other"));
		sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
	}

	#[test]
	fn switch_test_undo_writes_over_no_line_ends_that_git_converts_in_a_file_written_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_line_ends_that_git_converts("line ends since");
		fs::write(folder.join("file"), b"1\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		// an editor writes the file anew with the line ends of windows, and git sees no change
		fs::write(folder.join("file"), b"2\r\n").expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(refused, Err(GitError::HiddenInTheWay(PathBuf::from("file"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// and with the file moved away the way back is open
		fs::rename(folder.join("file"), sandbox.root().join("kept")).expect("moved");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
	}

	#[test]
	fn switch_test_changes_in_a_submodule_stay_where_the_other_branch_has_a_file_of_the_folder_above() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "as-file"]);
		sandbox.commit(&folder, "deps", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "deps/inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		let inner = folder.join("deps/inner");
		fs::write(inner.join("file"), b"changed\n").expect("written");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("as-file")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(inner.join("file")).ok(), Some(b"changed\n".to_vec()), "{switched:?}, {undone:?}");
	}

	#[test]
	fn switch_test_submodule_whose_folder_holds_nothing_makes_room_for_a_file_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule();
		sandbox.adds_the_submodule(&folder);
		// as after a clone that never fetched the submodule
		fs::remove_dir_all(folder.join("inner")).expect("removed");
		fs::create_dir(folder.join("inner")).expect("a folder");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("as-file"))), Ok(Done::Quietly));
		assert_eq!(fs::read(folder.join("inner")).ok(), Some(b"a file\n".to_vec()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn switch_test_changes_in_a_submodule_stay_where_the_other_branch_has_a_file_of_its_name_in_capitals() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule();
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "in-capitals"]);
		sandbox.commit(&folder, "INNER", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds_the_submodule(&folder);
		fs::write(folder.join("inner/file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		// this disk keeps both names in one place, so the file would take the place of the folder
		assert_eq!(
			sandbox.apply(&folder, Action::Switch(OsString::from("in-capitals"))),
			Err(GitError::UntrackedInTheWay(PathBuf::from("INNER/.git")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn switch_test_changes_in_a_submodule_stay_where_the_other_branch_has_a_file_of_the_folder_above_in_capitals() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "in-capitals"]);
		sandbox.commit(&folder, "DEPS", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "deps/inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		fs::write(folder.join("deps/inner/file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Switch(OsString::from("in-capitals"))),
			Err(GitError::UntrackedInTheWay(PathBuf::from("DEPS/inner/.git")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	/// helpers for the tests that attack names which this disk keeps in one place
	impl Sandbox {
		/// a branch named both whose commit adds a file under a name that the disk can't hold beside what is there,
		/// made without a checkout, which could not write it
		fn with_a_file_beside(&self, folder: &Path, name: &str) {
			self.with_an_entry_beside(folder, "100644", name);
		}

		/// the same for an entry of any kind, where the mode 160000 makes it a submodule, whose commit is in no
		/// repository that git would look into
		fn with_an_entry_beside(&self, folder: &Path, mode: &str, name: &str) {
			let blob = self.text(folder, &["hash-object", "-w", "file"]);
			let add = Invocation::git(Effect::Writes, folder, &["update-index", "--add"]);
			assert!(self.run(add.option("--cacheinfo", format!("{mode},{blob},{name}"))).succeeded());
			let tree = self.text(folder, &["write-tree"]);
			self.given(folder, &["read-tree"], &["HEAD"]);
			let commit = Invocation::git(Effect::Writes, folder, &["commit-tree", "-p", "HEAD"]).option("-m", "both");
			let commit = self.run(commit.operand(tree).expect("a hash"));
			let commit = String::from_utf8_lossy(commit.output.trim_ascii_end()).into_owned();
			self.given(folder, &["branch", "both"], &[&commit]);
			assert_eq!(self.text(folder, &["status", "--porcelain"]), "");
		}
	}

	#[test]
	fn switch_test_changes_in_a_submodule_that_stays_are_safe_from_a_file_of_its_name_in_capitals() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule();
		sandbox.adds_the_submodule(&folder);
		// the other branch has the submodule as it is here, and beside it a file that this disk has no place for
		sandbox.with_a_file_beside(&folder, "INNER");
		fs::write(folder.join("inner/file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Switch(OsString::from("both"))),
			Err(GitError::UntrackedInTheWay(PathBuf::from("INNER/.git")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn switch_test_repository_inside_that_is_staged_before_the_first_commit_is_safe_from_a_file_of_its_name_in_capitals()
	{
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outer", &[("INNER", b"a file\n")]);
		// on a branch without a commit, all that git knows of the repository inside is in the index
		sandbox.git(&folder, &["switch", "--quiet", "--orphan", "fresh"]);
		let inner = sandbox.committed("outer/inner", &[("file", b"nowhere else\n")]);
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["add", "inner"]);
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("main")));
		assert!(inner.join(".git").is_dir(), "the only copy of {mine} is gone: {switched:?}");
		assert_eq!(switched, Err(GitError::UntrackedInTheWay(PathBuf::from("INNER/.git"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), mine);
	}

	#[test]
	fn switch_test_changes_in_a_folder_come_back_from_a_file_of_its_name_in_capitals() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		fs::create_dir(folder.join("deps")).expect("a folder");
		sandbox.commit(&folder, "deps/file", "1\n");
		// the other branch has the folder as it is here, and beside it a file that this disk has no place for
		sandbox.with_a_file_beside(&folder, "DEPS");
		fs::write(folder.join("deps/file"), b"changed\n").expect("written");
		let action = Action::Switch(OsString::from("both"));
		sandbox.goes_over_and_back(&folder, action, &["deps/file"], &[]);
	}

	#[test]
	fn switch_test_line_ends_that_git_converts_come_back_from_what_arrives_under_the_name_in_capitals() {
		// the other branch has the file as it is here, and beside it a file, a folder or a submodule that this
		// disk keeps in the same place, for which git writes over a file that it takes for unchanged
		for (mode, beside) in [("100644", "FILE"), ("100644", "FILE/inside"), ("160000", "FILE")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_line_ends_that_git_converts("line ends beside");
			sandbox.with_an_entry_beside(&folder, mode, beside);
			let action = Action::Switch(OsString::from("both"));
			sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
			// a file that holds nothing but what git wrote is in nobody's way
			fs::write(folder.join("file"), b"1\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("both"))), Ok(Done::Quietly), "{mode} {beside}");
		}
	}

	#[test]
	fn switch_test_line_ends_of_a_staged_file_that_the_other_branch_holds_too_are_nobodys_business() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged and arriving", &[(".gitattributes", b"* text=auto\n"), ("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "new", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// git keeps a file that is staged as the other branch has it, and does not write it anew
		fs::write(folder.join("new"), b"1\r\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		assert_eq!(fs::read(folder.join("new")).ok(), Some(b"1\r\n".to_vec()));
	}

	#[test]
	fn merge_test_undo_goes_back_to_the_commit_also_where_a_branch_is_named_like_its_hash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("decoy for a merge");
		let start = sandbox.snapshot(&folder);
		let before = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		// git makes such a branch without a word
		sandbox.given(&folder, &["branch"], &[&before, "other"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn check_out_test_undo_that_failed_still_protects_the_commit_to_go_back_to() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("refused way back");
		// a commit that no branch holds is checked out, and another commit is checked out from there
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&folder, "file", "made without a branch\n");
		let start = sandbox.snapshot(&folder);
		let other = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		assert!(matches!(sandbox.apply(&folder, Action::CheckOut(OsString::from(other))), Ok(Done::CheckedOut(_))));
		// another git holds what is checked out for a moment, so the undo is refused and can be tried again
		let lock = folder.join(".git/HEAD.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(&lock).expect("the test's own lock");
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn switch_test_undo_that_could_not_stage_again_runs_no_program_that_nobody_allowed() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let folder =
			sandbox.committed("hook names a program", &[(".gitattributes", b"file filter=new\n"), ("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// the settings read a file in that is not there yet
		sandbox.git(&folder, &["config", "include.path", "read-in"]);
		// what is staged is what the other branch holds, so the undo has something to stage again
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		// on the way back a hook writes that file, with a program in it, and leaves the file of the repository
		// looking changed, so that git would have to compare what it holds
		let naming = format!("[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		fs::write(sandbox.root().join("naming"), naming).expect("written");
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = main ] || exit 0\ncp ../naming .git/read-in\ntouch -t 200001010000 file",
		);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::NamesPrograms(_))), "{undone:?}");
		assert!(!ran.exists(), "the program ran");
	}

	#[test]
	fn create_branch_test_branch_named_like_the_hash_of_the_start_is_not_started_from_instead() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("decoy for a start");
		let wanted = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		// git makes such a branch without a word
		sandbox.given(&folder, &["branch"], &[&wanted, "main"]);
		for checks_out in [false, true] {
			let created = sandbox.apply(&folder, Sandbox::new_branch("topic", &wanted, false, checks_out));
			assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/topic"]), wanted, "{checks_out} {created:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Create branch topic"))),
				"{checks_out}"
			);
		}
	}

	#[test]
	fn create_branch_test_refusal_of_git_leaves_the_undo_of_the_action_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("refused create");
		fs::write(folder.join("staged"), b"staged\n").expect("written");
		let stage = Action::Stage(vec![PathBuf::from("staged")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		// a change of mine that the start of the new branch would overwrite
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let refused = sandbox.apply(&folder, Sandbox::new_branch("topic", "refs/heads/other", false, true));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage staged"))));
	}

	#[test]
	fn switch_test_what_a_filter_hid_is_not_written_over_on_a_branch_that_has_no_filter() {
		let sandbox = Sandbox::new();
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[filter \"strip\"]\n\tclean = grep -v ^output\n\tsmudge = cat\n",
		)
		.expect("the settings are written");
		let folder =
			sandbox.committed("filter gone", &[(".gitattributes", b"notebook filter=strip\n"), ("notebook", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "plain"]);
		sandbox.git(&folder, &["rm", "--quiet", ".gitattributes"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no filter"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "third"]);
		sandbox.commit(&folder, "notebook", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let notebook = folder.join("notebook");
		let mine = b"1\noutput of a long night\n";
		fs::write(&notebook, mine).expect("written");
		// written a while ago, so git goes by the time of the file and does not read it again
		let earlier = SystemTime::now() - Duration::from_secs(3600);
		let file = fs::File::options().write(true).open(&notebook);
		file.and_then(|file| file.set_modified(earlier)).expect("a time that can be set");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		// the same notebook is on this branch, so it stays as it is
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("plain"))), Ok(Done::Quietly));
		assert_eq!(fs::read(&notebook).ok(), Some(mine.to_vec()));
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("third")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(&notebook).ok(), Some(mine.to_vec()), "{switched:?}, {undone:?}");
	}

	#[test]
	fn create_branch_test_undo_that_could_not_delete_the_branch_can_be_tried_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("locked branch");
		// something staged that the start of the new branch holds as well
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
		assert_eq!(
			sandbox.apply(&folder, Sandbox::new_branch("topic", "refs/heads/other", false, true)),
			Ok(Done::Quietly)
		);
		let lock = folder.join(".git/refs/heads/topic.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(&lock).expect("the test's own lock");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Create branch topic"))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.branches(&folder), branches);
	}

	#[test]
	fn switch_test_folder_with_an_accent_written_as_two_signs_makes_room_for_a_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("accents");
		fs::create_dir(folder.join("notes")).expect("a folder");
		// the way many mac apps write such a name, which git keeps as one sign
		sandbox.commit(&folder, "notes/cafe\u{301}", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.git(&folder, &["rm", "--quiet", "-r", "notes"]);
		sandbox.commit(&folder, "notes", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::remove_dir_all(folder.join("notes")).expect("the test's own folder");
		fs::create_dir(folder.join("notes")).expect("a folder");
		fs::write(folder.join("notes/cafe\u{301}"), b"1\n").expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain", "--ignored"]), "");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		// git itself sees nothing in the way
		sandbox.git(&folder, &["switch", "--quiet", "--no-overwrite-ignore", "other"]);
		assert_eq!(switched, Ok(Done::Quietly));
	}

	#[test]
	fn merge_test_message_stays_readable_where_the_repository_names_another_encoding() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("encoding of a merge");
		sandbox.given(&folder, &["branch", "--move"], &["other", "gr\u{fc}\u{df}e"]);
		sandbox.git(&folder, &["config", "i18n.commitEncoding", "ISO-8859-1"]);
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/gr\u{fc}\u{df}e", MergeCommit::Always));
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		assert_eq!(
			sandbox.text(&folder, &["log", "-1", "--encoding=UTF-8", "--format=%s"]),
			"Merge branch 'gr\u{fc}\u{df}e'"
		);
	}

	#[test]
	fn switch_test_file_that_git_put_its_own_words_into_is_no_reason_to_refuse_after_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ident", &[(".gitattributes", b"file ident\n"), ("file", b"$Id$\n1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "$Id$\n2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// git wrote the hash of the file into its first line, and i edit another line and commit
		let written = fs::read_to_string(folder.join("file")).expect("readable");
		assert!(written.starts_with("$Id: "), "{written}");
		sandbox.commit(&folder, "file", &written.replace("\n1\n", "\n3\n"));
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		// git itself sees nothing in the way
		sandbox.git(&folder, &["switch", "--quiet", "--no-overwrite-ignore", "other"]);
		assert_eq!(switched, Ok(Done::Quietly));
	}

	#[test]
	fn merge_test_line_ends_come_back_after_a_merge_took_the_rule_for_them_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("line ends rule gone", &[(".gitattributes", b"* text=auto\n"), ("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "plain"]);
		sandbox.git(&folder, &["rm", "--quiet", ".gitattributes"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no rule"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "third"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let path = folder.join("file");
		fs::write(&path, b"1\r\n").expect("written");
		let earlier = SystemTime::now() - Duration::from_secs(3600);
		let file = fs::File::options().write(true).open(&path);
		file.and_then(|file| file.set_modified(earlier)).expect("a time that can be set");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let merge = |branch: &str| Sandbox::merge(branch, MergeCommit::WhenNeeded);
		let merged = sandbox.apply(&folder, merge("refs/heads/plain"));
		assert_eq!(fs::read(&path).ok(), Some(b"1\r\n".to_vec()), "{merged:?}");
		sandbox.goes_over_and_back(&folder, merge("refs/heads/third"), &["file"], &[]);
	}

	#[test]
	fn create_branch_test_undo_that_failed_still_protects_what_was_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused delete", &[("file", b"1\n"), ("apart", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		fs::write(folder.join("apart"), b"2\n").expect("written");
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// something staged that the start of the new branch holds as well, beside a file that it holds otherwise,
		// so that no commit has the tree of what is staged
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Sandbox::new_branch("topic", "refs/heads/other", false, true)),
			Ok(Done::Quietly)
		);
		// another git holds the new branch for a moment, so the undo is refused and can be tried again
		let lock = folder.join(".git/refs/heads/topic.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(&lock).expect("the test's own lock");
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn switch_test_words_of_mine_where_git_puts_the_name_of_a_blob_come_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ident of mine", &[(".gitattributes", b"file ident\n"), ("file", b"$Id$\n1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "$Id$\n2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// git wrote the name of the blob into the first line, and i write words of my own in its place, as many
		// signs as the name has, which git drops from what it keeps of the file
		let name = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
		let written = fs::read_to_string(folder.join("file")).expect("readable");
		assert!(written.contains(&name), "{written}");
		let mine = format!("{:z<width$}", "words of mine", width = name.len());
		fs::write(folder.join("file"), written.replace(&name, &mine)).expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let action = Action::Switch(OsString::from("other"));
		sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
	}

	#[test]
	fn merge_test_folder_whose_file_the_disk_spells_another_way_makes_room_for_a_file() {
		// an accent that the disk has as two signs and git as one, and a letter that the disk has in lower case
		for (tracked, on_disk) in [("notes/cafe\u{301}", "notes/cafe\u{301}"), ("notes/Readme", "notes/readme")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("spelled another way");
			fs::create_dir(folder.join("notes")).expect("a folder");
			sandbox.commit(&folder, tracked, "1\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.git(&folder, &["rm", "--quiet", "-r", "notes"]);
			sandbox.commit(&folder, "notes", "a file\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			// a commit of my own, so that the merge is one of two lines of commits
			sandbox.commit(&folder, "mine", "mine\n");
			fs::remove_dir_all(folder.join("notes")).expect("the test's own folder");
			fs::create_dir(folder.join("notes")).expect("a folder");
			fs::write(folder.join(on_disk), b"1\n").expect("written");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain", "--ignored"]), "", "{on_disk}");
			let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
			assert!(matches!(merged, Ok(Done::Merged(_))), "{on_disk} {merged:?}");
			assert_eq!(fs::read(folder.join("notes")).ok(), Some(b"a file\n".to_vec()), "{on_disk}");
		}
	}

	#[test]
	fn merge_test_untracked_file_in_a_folder_that_makes_room_does_not_have_git_put_the_files_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused", &[("file", b"1\n"), ("settings", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "notes", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "1\n");
		// where git refuses such a merge itself, it brings a file that is gone back over what stands there
		fs::remove_file(folder.join("settings")).expect("removed");
		fs::create_dir(folder.join("settings")).expect("a folder");
		fs::write(folder.join("settings/mine"), b"nowhere else\n").expect("written");
		// a folder of mine that git doesn't know, where a file of theirs arrives
		fs::create_dir(folder.join("notes")).expect("a folder");
		fs::write(folder.join("notes/today"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let merged = sandbox.apply(&folder, Sandbox::merge("refs/heads/other", MergeCommit::WhenNeeded));
		assert!(merged.is_err(), "{merged:?}");
		assert_eq!(sandbox.snapshot(&folder), start, "{merged:?}");
	}

	#[test]
	fn switch_test_ignored_file_comes_back_with_an_undo_where_a_filter_stopped_the_switch_halfway() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("filter fails");
		sandbox.git(&folder, &["checkout", "--quiet", "--force", "other"]);
		sandbox.commit(&folder, "video", "large\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("the file is written");
		// a filter of mine that can't do its work for a moment, as one that has to download a file without a network
		sandbox.with_my_config("[filter \"remote\"]\n\tsmudge = false\n\trequired\n");
		fs::write(folder.join(".git/info/attributes"), "video filter=remote\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(
			matches!(&switched, Err(GitError::WroteOver { files, .. }) if files == &[PathBuf::from("secrets.env")]),
			"{switched:?}"
		);
		// nobody touched anything since, and the report has just said that an undo brings the old content back
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read_to_string(folder.join("secrets.env")).ok(), Some(String::from("nowhere else\n")), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn create_branch_test_ignored_file_comes_back_where_the_tag_it_starts_at_has_the_name_of_a_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("same names");
		sandbox.git(&folder, &["tag", "other", "main"]);
		let start = sandbox.snapshot(&folder);
		// the tag is asked for, and git starts from the branch of that name
		let new = Sandbox::new_branch("topic", "other", false, true);
		let created = sandbox.apply(&folder, new);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{created:?} {undone:?}");
	}

	#[test]
	fn create_branch_test_ignored_file_is_safe_where_only_git_knows_which_commit_the_start_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("two names");
		let start = sandbox.snapshot(&folder);
		// git takes three dots for the commit that both sides have in common, and only where it checks one out
		let new = Sandbox::new_branch("topic", "other...other", false, true);
		let created = sandbox.apply(&folder, new);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{created:?} {undone:?}");
	}

	#[test]
	fn switch_test_ignored_folder_with_a_git_folder_in_capitals_leaves_an_undo_that_can_be_read() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("capitals");
		sandbox.git(&folder, &["checkout", "--quiet", "--force", "other"]);
		sandbox.commit(&folder, "inner", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "/inner\n");
		fs::create_dir_all(folder.join("inner/.GIT")).expect("folders");
		fs::write(folder.join("inner/.GIT/notes"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?} {undone:?}");
	}

	#[test]
	fn switch_test_ignored_file_with_a_second_name_gets_its_name_back_in_the_letters_it_had() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("letters");
		fs::rename(folder.join("secrets.env"), folder.join("Secrets.env")).expect("renamed");
		fs::hard_link(folder.join("Secrets.env"), sandbox.root().join("backup")).expect("a name");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?} {undone:?}");
	}

	#[test]
	fn switch_test_ignored_bare_repository_is_still_one_after_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("bare inside");
		sandbox.git(&folder, &["checkout", "--quiet", "--force", "other"]);
		sandbox.commit(&folder, "mirror", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "/mirror\n");
		fs::create_dir(folder.join("mirror")).expect("a folder");
		let mirror = folder.join("mirror");
		sandbox.git(&mirror, &["init", "--quiet", "--bare"]);
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{switched:?} {undone:?}");
		let asked = Invocation::git(Effect::Reads, &mirror, &["rev-parse", "--is-bare-repository"]);
		assert_eq!(sandbox.run(asked).output, b"true\n", "{switched:?} {undone:?}");
	}

	#[test]
	fn create_branch_test_ignored_file_comes_back_where_a_followed_branch_shares_its_name_with_a_tag() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_an_ignored_file("followed");
		sandbox.git(&folder, &["tag", "other", "main"]);
		let start = sandbox.snapshot(&folder);
		// git writes the files of the branch, and only then finds that the tag of that name can't be followed
		let new = Sandbox::new_branch("topic", "other", true, true);
		let created = sandbox.apply(&folder, new);
		assert!(
			matches!(&created, Err(GitError::WroteOver { files, .. }) if files == &[PathBuf::from("secrets.env")]),
			"{created:?}"
		);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn check_out_revision_test_branch_is_switched_to_and_everything_else_is_a_commit_alone() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("typed");
		sandbox.git(&folder, &["branch", "topic"]);
		sandbox.commit(&folder, "file", "2\n");
		// a tag of the same name does not take the place of the branch, as with git's own checkout
		sandbox.git(&folder, &["tag", "topic"]);
		sandbox.git(&folder, &["tag", "v1"]);
		let first = sandbox.text(&folder, &["rev-parse", "origin/main"]);
		let second = sandbox.text(&folder, &["rev-parse", "main"]);
		let typed = |word: &str| {
			let action = Action::CheckOutRevision(OsString::from(word));
			sandbox.apply(&folder, action)
		};
		for (word, commit, branch) in [
			("topic", &first, "topic"),
			("v1", &second, ""),
			("origin/main", &first, ""),
			(&second[..], &second, ""),
			(&first[..8], &first, ""),
			("main", &second, "main"),
			("HEAD~1", &first, ""),
		] {
			let checked_out = typed(word);
			assert!(checked_out.is_ok(), "{word}: {checked_out:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), *commit);
			let current = sandbox.text(&folder, &["branch", "--show-current"]);
			assert_eq!(current, branch, "{word}");
		}
		let start = sandbox.snapshot(&folder);
		assert_eq!(typed("nothing"), Err(GitError::NoSuchCommit));
		assert!(matches!(typed("--detach"), Err(GitError::Invocation(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_branches_back_test_undo_of_a_new_branch_keeps_one_made_since_in_other_letters() {
		for checks_out in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("letters since", &[("file", b"1\n")]);
			let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "main", false, checks_out));
			assert_eq!(created, Ok(Done::Quietly), "{checks_out}");
			// the cleanup of git takes the new branch out of its file, and a terminal makes one with work of its own
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let work = sandbox.text(&folder, &["commit-tree", "-p", "HEAD", "-m", "work", "HEAD^{tree}"]);
			let make = Invocation::git(Effect::Writes, &folder, &["branch", "TOPIC"]);
			assert!(sandbox.run(make.operand(&work).expect("a hash")).succeeded(), "{checks_out}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let left = sandbox.text(&folder, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads"]);
			assert!(
				left.contains(&format!("refs/heads/TOPIC {work}")),
				"checked out {checks_out}: the work on the newer branch is under no name anymore: {undone:?}\n{left}"
			);
		}
	}

	#[test]
	fn put_branches_back_test_deleted_branch_comes_back_beside_one_in_other_letters() {
		for (mine, theirs) in [("topic", "TOPIC"), ("feature/a", "Feature/b")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("letters beside", &[("file", b"1\n")]);
			let work =
				|message: &'static str| sandbox.text(&folder, &["commit-tree", "-p", "HEAD", "-m", message, "HEAD^{tree}"]);
			for (name, commit) in [(mine, work("mine")), (theirs, work("theirs"))] {
				let make = Invocation::git(Effect::Writes, &folder, &["branch"]);
				let make = make.operand(name).and_then(|make| make.operand(commit));
				assert!(sandbox.run(make.expect("names")).succeeded(), "{name}");
				sandbox.git(&folder, &["pack-refs", "--all"]);
			}
			let branches = sandbox.branches(&folder);
			let deleted = sandbox.apply(&folder, Sandbox::delete(mine, OwnCommits::GiveUp));
			assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			sandbox.git(&folder, &["pack-refs", "--all"]);
			assert_eq!(sandbox.branches(&folder), branches, "{mine}: {undone:?}");
		}
	}

	#[test]
	fn pack_names_test_branch_beside_one_in_other_letters_asks_goes_and_comes_back_without_it() {
		for gone in [
			Sandbox::delete("other", OwnCommits::Keep),
			Sandbox::delete("other", OwnCommits::GiveUp),
			Sandbox::rename("other", "renamed"),
		] {
			// mine is in the list of git since a cleanup, and theirs was made after it and has the file to itself
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("file to itself");
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let make = Invocation::git(Effect::Writes, &folder, &["branch", "OTHER", "main"]);
			assert!(sandbox.run(make).succeeded());
			let (start, branches) = (sandbox.snapshot(&folder), sandbox.branches(&folder));
			let theirs = sandbox.text(&folder, &["rev-parse", "main"]);
			let told = format!("{gone:?}");
			let asks = matches!(gone, Action::DeleteBranch(_, OwnCommits::Keep));
			let done = sandbox.apply(&folder, gone);
			if asks {
				// git would read theirs under the name of mine, and then nothing seems to be only on mine
				let refusal = GitError::OnlyOnThisBranch(OsString::from("other"));
				assert_eq!(done, Err(refusal));
				assert_eq!(sandbox.branches(&folder), branches);
				continue;
			}
			assert!(done.is_ok(), "{told}: {done:?}");
			let left = sandbox.branches(&folder);
			assert!(left.contains(&format!("refs/heads/OTHER {theirs}")), "{told}: {left}");
			assert!(!left.contains("refs/heads/other "), "{told}: {left}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{told}: {undone:?}");
			assert_eq!(sandbox.branches(&folder), branches, "{told}");
			// a list can be right where the name alone still leads to the other branch
			let read = sandbox.text(&folder, &["rev-parse", "refs/heads/OTHER"]);
			assert_eq!(read, theirs, "{told}");
			assert_eq!(sandbox.snapshot(&folder), start, "{told}");
		}
	}

	#[test]
	fn put_head_back_test_undo_of_a_checked_out_branch_keeps_one_at_its_commit_in_other_letters() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters at one commit", &[("file", b"1\n")]);
		let start = sandbox.snapshot(&folder);
		let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "main", false, true));
		assert_eq!(created, Ok(Done::Quietly));
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let make = Invocation::git(Effect::Writes, &folder, &["branch", "TOPIC", "main"]);
		assert!(sandbox.run(make).succeeded());
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Create branch topic"))));
		let left = sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/heads"]);
		assert_eq!(left, "refs/heads/TOPIC\nrefs/heads/main");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn create_branch_test_undo_deletes_no_branch_that_got_a_commit_on_the_way_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("commit on the way");
		let created = sandbox.apply(&folder, Sandbox::new_branch("topic", "other", false, true));
		assert_eq!(created, Ok(Done::Quietly));
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = main ] || exit 0\nrm \"$0\"\ngit update-ref refs/heads/topic \"$(git commit-tree -p topic -m new 'topic^{tree}')\"",
		);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Create branch topic")))
		);
		assert_eq!(sandbox.text(&folder, &["log", "--format=%s", "-1", "refs/heads/topic"]), "new");
	}

	#[test]
	fn create_branch_test_undo_leaves_the_settings_that_stood_there_before_the_branch() {
		for checks_out in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("settings before");
			sandbox.git(&folder, &["config", "branch.topic.description", "mine"]);
			let branches = sandbox.branches(&folder);
			let create = Sandbox::new_branch("topic", "other", false, checks_out);
			assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Create branch topic"))),
				"{checks_out}"
			);
			assert_eq!(sandbox.branches(&folder), branches, "{checks_out}");
		}
	}

	#[test]
	fn delete_branch_test_password_in_a_setting_comes_back_to_the_byte_and_is_shown_nowhere() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("secret setting");
		let address = "https://somebody:HUNTER2@example.com/some.git";
		for setting in [["config", "branch.other.remote", address], ["config", "branch.other.description", "mine"]] {
			sandbox.git(&folder, &setting);
		}
		sandbox.empty_the_log();
		let start = sandbox.branches(&folder);
		let deleted = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::GiveUp));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		// the undo notes keep the password, and no window shows it
		assert!(Sandbox::journal_holds(&folder, address.as_bytes()));
		let past = format!("{:?}", sandbox.open(&folder).past());
		assert!(past.contains("Delete branch other") && !past.contains("HUNTER2"), "{past}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete branch other"))));
		assert_eq!(sandbox.branches(&folder), start);
		assert_eq!(sandbox.text(&folder, &["show", "other:file"]), "2");
		assert_eq!(sandbox.text(&folder, &["config", "branch.other.remote"]), address);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert!(!sandbox.log_shows(b"HUNTER2"), "it is shown in the activity log");
	}

	/// writes the newest entry as a build before 2026-12-28 did, with a mark and a number in place of a password
	fn as_an_older_version_wrote_it(folder: &Path) {
		let journal = Journal::new(&folder.join(".git"));
		let id = journal.ids().expect("readable")[0];
		let mut entry = journal.read(id).expect("an entry");
		let mut marked = 0;
		for state in iter::once(&mut entry.before).chain(&mut entry.after) {
			let settings = match state {
				State::Branches(branches) => {
					let branches = branches.iter_mut().flat_map(|branch| &mut branch.settings);
					branches.map(|setting| (setting.shown(), &mut setting.value, &mut setting.secret)).collect::<Vec<_>>()
				}
				State::Remotes { settings, .. } => {
					settings.iter_mut().map(|setting| (setting.shown(), &mut setting.value, &mut setting.secret)).collect()
				}
				other => panic!("settings: {other:?}"),
			};
			for (shown, value, secret) in settings.into_iter().filter(|(shown, ..)| shown.removed) {
				let number = BuildHasherDefault::<DefaultHasher>::default().hash_one(&value[..]);
				(*value, *secret) = (shown.bytes, Some(number));
				marked += 1;
			}
		}
		assert!(marked > 0, "{entry:?}");
		let file = folder.join(format!(".git/gooey/undo/{id:020}.json"));
		fs::write(file, serde_json::to_vec(&entry).expect("json")).expect("written");
	}

	#[test]
	fn undo_test_deleted_branch_in_an_entry_of_an_older_version_comes_back_without_its_password() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("older delete");
		let address = "https://somebody:HUNTER2@example.com/some.git";
		sandbox.git(&folder, &["config", "branch.other.remote", address]);
		let commit = sandbox.text(&folder, &["rev-parse", "other"]);
		let deleted = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::GiveUp));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		as_an_older_version_wrote_it(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		// the entry holds the commit, which is my work, and only the password is not in it
		assert_eq!(
			sandbox.text(&folder, &["for-each-ref", "--format=%(objectname)", "refs/heads/other"]),
			commit,
			"{undone:?}"
		);
		// what stays away is said, and the mark is never written for it
		assert!(undone.is_err(), "{undone:?}");
		let config = fs::read_to_string(folder.join(".git/config")).expect("readable");
		assert!(!config.contains("[removed]"), "{config}");
	}

	#[test]
	fn undo_test_entry_of_an_older_version_names_the_setting_that_it_has_no_password_for() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("older in part");
		let address = "https://somebody:HUNTER2@example.com/some.git";
		for setting in [["config", "branch.other.remote", address], ["config", "branch.other.description", "mine"]] {
			sandbox.git(&folder, &setting);
		}
		let deleted = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::GiveUp));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		as_an_older_version_wrote_it(&folder);
		let title = String::from("Delete branch other");
		let left_out = vec![(b"remote".to_vec(), String::from("https://somebody:[removed]@example.com/some.git"))];
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoneInPart { title, left_out }));
		// every setting that the entry holds in full is back, and the one that it doesn't is not made up
		assert_eq!(
			sandbox.text(&folder, &["config", "--get-regexp", "^branch\\.other\\."]),
			"branch.other.description mine"
		);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn undo_test_entry_of_an_older_version_that_needs_no_password_is_undone_as_before() {
		let address = "https://somebody:HUNTER2@example.com/some.git";
		// git moves the settings back with the name, and what was added only has to go
		let rename = Action::RenameBranch { from: OsString::from("other"), to: OsString::from("topic") };
		let add = Action::AddRemote { name: OsString::from("second"), address: OsString::from(address) };
		for action in [rename, add] {
			let asked = format!("{action:?}");
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("older");
			sandbox.git(&folder, &["config", "branch.other.pushRemote", address]);
			let state =
				|| (sandbox.text(&folder, &["for-each-ref"]), sandbox.text(&folder, &["config", "--local", "--list"]));
			let start = state();
			assert_eq!(sandbox.apply(&folder, action), Ok(Done::Quietly), "{asked}");
			as_an_older_version_wrote_it(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let refs = |state: &(String, String)| {
				let refs = state.0.lines().filter(|line| !line.contains("refs/gooey/"));
				(refs.map(String::from).collect::<Vec<_>>(), state.1.clone())
			};
			assert_eq!(refs(&state()), refs(&start), "{asked}: {undone:?}");
		}
	}

	#[test]
	fn delete_branch_test_description_that_only_reads_like_a_secret_comes_back_in_full() {
		for words in [
			"token: refresh it before it ends",
			"password=hunter fails in the login form",
			"first line\nsecret: line two\nsee https://example.com/issues?id=5&token=abc",
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("prose");
			sandbox.git(&folder, &["config", "branch.other.description", words]);
			let deleted = sandbox.apply(&folder, Sandbox::delete("other", OwnCommits::GiveUp));
			assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Delete branch other"))),
				"{words}"
			);
			assert_eq!(sandbox.text(&folder, &["config", "branch.other.description"]), words);
		}
	}

	#[test]
	fn create_branch_test_failure_halfway_leaves_the_settings_that_stood_there_before_the_branch() {
		let address = "https://somebody:HUNTER2@example.com/some.git";
		// git takes the settings along with the branch, and a password comes back like any other value
		for (setting, value) in [("branch.topic.description", "mine"), ("branch.topic.pushRemote", address)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("settings halfway");
			sandbox.git(&folder, &["config", setting, value]);
			let lock = folder.join(".git/HEAD.lock");
			fs::write(&lock, b"").expect("a lock");
			let create = Sandbox::new_branch("topic", "refs/heads/other", true, true);
			let created = sandbox.apply(&folder, create);
			assert!(matches!(created, Err(GitError::Refused(_))), "{created:?}");
			fs::remove_file(&lock).expect("the test's own lock");
			assert_eq!(sandbox.text(&folder, &["config", setting]), value);
			assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads/topic"]), "", "{setting}");
		}
	}

	#[test]
	fn create_branch_test_undo_leaves_the_password_that_stood_under_the_name_before_the_branch() {
		for checks_out in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("secret before");
			let address = "https://somebody:HUNTER2@example.com/some.git";
			sandbox.git(&folder, &["config", "branch.topic.pushRemote", address]);
			sandbox.empty_the_log();
			let start = (sandbox.snapshot(&folder), sandbox.branches(&folder));
			let create = Sandbox::new_branch("topic", "other", false, checks_out);
			assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
			let past = format!("{:?}", sandbox.open(&folder).past());
			assert!(!past.contains("HUNTER2"), "{past}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Create branch topic"))),
				"{checks_out}"
			);
			assert_eq!((sandbox.snapshot(&folder), sandbox.branches(&folder)), start, "{checks_out}");
			assert_eq!(sandbox.text(&folder, &["config", "branch.topic.pushRemote"]), address, "{checks_out}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{checks_out}");
			assert!(!sandbox.log_shows(b"HUNTER2"), "{checks_out}");
		}
	}

	#[test]
	fn rename_branch_test_undo_brings_back_the_password_in_the_settings_that_stood_under_the_new_name() {
		let config = |sandbox: &Sandbox, folder: &Path| {
			let listed = sandbox.text(folder, &["config", "--local", "--list"]);
			let own = listed.lines().filter(|line| line.starts_with("branch."));
			let mut own = own.map(String::from).collect::<Vec<_>>();
			own.sort_unstable();
			own
		};
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("secret beside");
		let address = "https://somebody:HUNTER2@example.com/some.git";
		sandbox.git(&folder, &["config", "branch.topic.pushremote", address]);
		sandbox.git(&folder, &["config", "branch.other.description", "mine"]);
		let names = ["for-each-ref", "refs/heads"];
		let state = || (config(&sandbox, &folder), sandbox.text(&folder, &names));
		let start = state();
		let rename = Action::RenameBranch { from: OsString::from("other"), to: OsString::from("topic") };
		assert_eq!(sandbox.apply(&folder, rename), Ok(Done::Quietly));
		assert_ne!(state(), start);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename branch other to topic")))
		);
		assert_eq!(state(), start);
	}

	#[test]
	fn rename_branch_test_undo_of_a_branch_with_a_password_goes_back_whole() {
		let config = |sandbox: &Sandbox, folder: &Path| {
			let listed = sandbox.text(folder, &["config", "--local", "--list"]);
			let own = listed.lines().filter(|line| line.starts_with("branch."));
			let mut own = own.map(String::from).collect::<Vec<_>>();
			own.sort_unstable();
			own
		};
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("secret beside");
		let address = "https://somebody:HUNTER2@example.com/some.git";
		sandbox.git(&folder, &["config", "branch.other.pushremote", address]);
		sandbox.git(&folder, &["config", "branch.topic.description", "mine"]);
		let names = ["for-each-ref", "refs/heads"];
		let state = || (config(&sandbox, &folder), sandbox.text(&folder, &names));
		let start = state();
		let rename = Action::RenameBranch { from: OsString::from("other"), to: OsString::from("topic") };
		assert_eq!(sandbox.apply(&folder, rename), Ok(Done::Quietly));
		assert_ne!(state(), start);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename branch other to topic")))
		);
		assert_eq!(state(), start);
	}

	#[test]
	fn create_branch_test_undo_that_stopped_after_the_deletion_gives_the_settings_back_when_asked_again() {
		for checks_out in [false, true] {
			let sandbox = Sandbox::with_program(
				"case \" $* \" in *' config --local --add '*) [ -e ../armed ] && rm ../armed && exit 1;; esac\nexec git \"$@\"",
			);
			let folder = sandbox.with_other_branch("killed");
			sandbox.git(&folder, &["config", "branch.topic.description", "mine"]);
			let create = Sandbox::new_branch("topic", "other", false, checks_out);
			assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
			fs::write(sandbox.root().join("armed"), b"").expect("written");
			let first = sandbox.apply(&folder, Action::Undo(None));
			assert!(!sandbox.root().join("armed").exists());
			let second = sandbox.apply(&folder, Action::Undo(None));
			let settings = sandbox.text(&folder, &["config", "--local", "--list"]);
			assert!(settings.contains("branch.topic.description=mine"), "{checks_out}: {first:?}, {second:?}");
		}
	}

	#[test]
	fn create_branch_test_undo_leaves_settings_that_the_name_got_after_the_branch_was_deleted() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("newer settings");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "env", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["config", "branch.topic.description", "old"]);
		Sandbox::ignoring(&folder, "env\n");
		fs::write(folder.join("env"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let create = Sandbox::new_branch("topic", "other", false, true);
		let created = sandbox.apply(&folder, create);
		assert!(matches!(created, Ok(Done::WroteOver { .. })), "{created:?}");
		// in a terminal, where git takes the old setting away together with the branch
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
		sandbox.git(&folder, &["config", "branch.topic.description", "newer"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Create branch topic"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&folder, &["config", "--get-all", "branch.topic.description"]), "newer");
	}

	#[test]
	fn put_branches_back_test_undo_that_stopped_while_it_wrote_settings_goes_on_unless_they_changed() {
		// git writes a section that it makes anew at the end of the file
		let state = |sandbox: &Sandbox, folder: &Path| {
			let branches = sandbox.branches(folder);
			let mut lines = branches.lines().map(String::from).collect::<Vec<_>>();
			lines.sort_unstable();
			lines
		};
		let rename = Action::RenameBranch { from: OsString::from("other"), to: OsString::from("topic") };
		for action in [Sandbox::delete("other", OwnCommits::GiveUp), rename] {
			for changes in [false, true] {
				// git writes the first setting back and fails at the second one
				let sandbox = Sandbox::with_program(
					"case \" $* \" in *' config --local --add '*pushremote*) [ -e ../armed ] && rm ../armed && exit 1;; esac\nexec git \"$@\"",
				);
				let folder = sandbox.with_other_branch("stopped");
				for (name, value) in [
					("branch.other.description", "mine"),
					("branch.other.pushremote", "elsewhere"),
					("branch.topic.description", "for later"),
				] {
					sandbox.git(&folder, &["config", name, value]);
				}
				let start = state(&sandbox, &folder);
				let done = sandbox.apply(&folder, action.clone());
				assert!(done.is_ok(), "{done:?}");
				fs::write(sandbox.root().join("armed"), b"").expect("written");
				let first = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(first, Err(GitError::Refused(_))), "{first:?}");
				if changes {
					let words = ["config", "branch.other.description", "newer"];
					sandbox.git(&folder, &words);
				}
				let left = state(&sandbox, &folder);
				let second = sandbox.apply(&folder, Action::Undo(None));
				if changes {
					assert!(matches!(second, Err(GitError::UndoStale(_))), "{second:?}");
					assert_eq!(state(&sandbox, &folder), left);
				} else {
					assert!(matches!(second, Ok(Done::Undone(_))), "{second:?}");
					assert_eq!(state(&sandbox, &folder), start);
				}
			}
		}
	}

	impl Sandbox {
		/// has a branch follow one of a remote, named in full, or nothing
		fn track(branch: &str, followed: Option<&str>) -> Action {
			Action::Track { branch: OsString::from(branch), followed: followed.map(OsString::from) }
		}
	}

	#[test]
	fn track_test_undo_brings_every_setting_of_the_branch_back_also_after_a_commit() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("tracks");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:other"]);
		sandbox.git(&folder, &["config", "branch.main.description", "my words"]);
		let settings = || sandbox.text(&folder, &["config", "--get-regexp", "^branch"]);
		let start = settings();
		for followed in [Some("refs/remotes/origin/other"), None] {
			let done = sandbox.apply(&folder, Sandbox::track("main", followed));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			let follows = settings();
			assert!(follows.contains("description my words"), "{follows}");
			assert_eq!(follows.contains("branch.main.merge refs/heads/other"), followed.is_some());
			assert!(!follows.contains("refs/heads/main"), "{follows}");
			// made in a terminal, so that no entry of the app stands before this one
			sandbox.commit(&folder, "file", &format!("{followed:?}\n"));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			assert_eq!(settings(), start);
		}
	}

	#[test]
	fn track_test_what_the_branch_was_told_to_follow_since_is_not_overwritten() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("since");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:other"]);
		let done = sandbox.apply(&folder, Sandbox::track("main", None));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let other = ["branch", "--quiet", "--set-upstream-to=origin/other"];
		sandbox.git(&folder, &other);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Remove tracking from main")))
		);
		assert_eq!(sandbox.text(&folder, &["config", "branch.main.merge"]), "refs/heads/other");
	}

	#[test]
	fn track_test_word_that_only_leads_to_a_branch_changes_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("words");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "second"]);
		let alias = ["symbolic-ref", "refs/heads/alias", "refs/heads/main"];
		sandbox.git(&folder, &alias);
		let start = sandbox.text(&folder, &["config", "--local", "--list"]);
		for (word, refusal) in
			[("@{-1}", GitError::NoSuchReference), ("gone", GitError::NoSuchReference), ("alias", GitError::PointerReference)]
		{
			for followed in [Some("refs/remotes/origin/main"), None] {
				let refused = sandbox.apply(&folder, Sandbox::track(word, followed));
				assert_eq!(refused, Err(refusal.clone()), "{word}");
			}
		}
		assert_eq!(sandbox.text(&folder, &["config", "--local", "--list"]), start);
	}

	#[test]
	fn put_tracking_back_test_undo_that_was_stopped_halfway_can_be_tried_again() {
		// a git that is stopped at the second setting that it is to put back
		let stops = "case \"$*\" in *'config --local --add'*)\n\tcount=\"$(dirname \"$0\")/count\"\n\techo x >> \"$count\"\n\tif [ \"$(wc -l < \"$count\")\" -eq 2 ]; then echo 'fatal: stopped here' >&2; exit 1; fi;;\nesac\nexec git \"$@\"";
		let sandbox = Sandbox::with_program(stops);
		let (folder, _) = sandbox.with_remote("halfway");
		sandbox.git(&folder, &["config", "branch.main.description", "my words"]);
		let settings = || {
			let settings = sandbox.text(&folder, &["config", "--get-regexp", "^branch"]);
			let mut settings = settings.lines().map(String::from).collect::<Vec<_>>();
			settings.sort();
			settings
		};
		let start = settings();
		let done = sandbox.apply(&folder, Sandbox::track("main", None));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let stopped = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		let again = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(settings(), start, "after {again:?}");
	}

	#[test]
	fn put_tracking_back_test_only_an_undo_that_has_begun_goes_on_from_fewer_settings() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("begun");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:other"]);
		let start = sandbox.branches(&folder);
		let other = || sandbox.apply(&folder, Sandbox::track("main", Some("refs/remotes/origin/other")));
		assert!(matches!(other(), Ok(Done::Configured(_))));
		// one that could not even begin, because somebody writes the settings, takes nothing from the next try
		let lock = folder.join(".git/config.lock");
		fs::write(&lock, b"").expect("written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(&lock).expect("removed");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.branches(&folder), start);
		// that i had it follow nothing since is no undo that was stopped
		assert!(matches!(other(), Ok(Done::Configured(_))));
		sandbox.git(&folder, &["branch", "--unset-upstream", "main"]);
		let left = sandbox.branches(&folder);
		let stale = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(stale, Err(GitError::UndoStale(_))), "{stale:?}");
		assert_eq!(sandbox.branches(&folder), left);
	}

	#[test]
	fn put_tracking_back_test_old_remote_that_i_set_again_by_hand_is_no_undo_that_was_stopped() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("by hand");
		let done = sandbox.apply(&folder, Sandbox::track("main", None));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		sandbox.git(&folder, &["config", "branch.main.remote", "origin"]);
		let left = sandbox.branches(&folder);
		let stale = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(stale, Err(GitError::UndoStale(_))), "{stale:?}");
		assert_eq!(sandbox.branches(&folder), left);
	}

	#[test]
	fn put_branches_back_test_undo_of_a_deletion_that_was_stopped_halfway_can_be_tried_again() {
		// a git that is stopped once, at a setting in the middle of those that it is to put back
		let stops = "case \"$*\" in *' --add '*'.merge '*) [ -e \"$0.stopped\" ] || { touch \"$0.stopped\"; exit 1; };;\nesac\nexec git \"$@\"";
		let sandbox = Sandbox::with_program(stops);
		let (folder, _) = sandbox.with_remote("half deleted");
		let topic = ["branch", "--quiet", "--track", "topic", "origin/main"];
		sandbox.git(&folder, &topic);
		sandbox.git(&folder, &["config", "branch.topic.description", "my words"]);
		let start = sandbox.branches(&folder);
		let deleted = sandbox.apply(&folder, Sandbox::delete("topic", OwnCommits::Keep));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		let stopped = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert_ne!(sandbox.branches(&folder), start);
		let again = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(again, Ok(Done::Undone(_))), "{again:?}");
		assert_eq!(sandbox.branches(&folder), start);
	}

	#[test]
	fn track_test_undo_brings_back_a_password_that_went_and_leaves_one_that_stayed() {
		let address = "https://somebody:HUNTER2@example.com/some.git";
		// the remote itself, which the action takes out, and a setting beside it, which the action leaves alone
		for name in ["branch.main.remote", "branch.main.pushremote"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("secret beside");
			sandbox.git(&folder, &["config", name, address]);
			sandbox.empty_the_log();
			let start = sandbox.branches(&folder);
			let done = sandbox.apply(&folder, Sandbox::track("main", None));
			assert!(matches!(done, Ok(Done::Configured(_))), "{name}: {done:?}");
			assert_ne!(sandbox.branches(&folder), start, "{name}");
			let past = format!("{:?}", sandbox.open(&folder).past());
			assert!(!past.contains("HUNTER2"), "{past}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Remove tracking from main"))),
				"{name}"
			);
			assert_eq!(sandbox.branches(&folder), start, "{name}");
			assert_eq!(sandbox.text(&folder, &["config", name]), address);
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
			assert!(!sandbox.log_shows(b"HUNTER2"), "{name}");
		}
	}

	#[test]
	fn track_test_branch_that_git_takes_for_what_is_checked_out_leaves_that_one_alone() {
		for name in ["HEAD", "@"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("called head");
			let make = Invocation::git(Effect::Writes, &folder, &["update-ref"]);
			let make = make.operand(format!("refs/heads/{name}"));
			let make = make.and_then(|make| make.operand("main"));
			assert!(sandbox.run(make.expect("names")).succeeded());
			let settings = || {
				let read = Invocation::git(Effect::Reads, &folder, &["config", "--get-regexp"]);
				let read = read.operand("^branch\\.main").expect("a pattern");
				String::from_utf8_lossy(&sandbox.run(read).output).into_owned()
			};
			let start = settings();
			let done = sandbox.apply(&folder, Sandbox::track(name, None));
			assert_eq!(settings(), start, "{name}: {done:?}");
		}
	}

	impl Sandbox {
		/// a repository whose one list of names has two branches that only differ in how their accent is written,
		/// as a clone of a server that is no mac can have, each with a file of its own and with something to follow
		pub(crate) fn with_accents(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"1\n")]);
			for (create, own) in
				[(["checkout", "--quiet", "-b", "a", "main"], "mine"), (["checkout", "--quiet", "-b", "b", "main"], "twin")]
			{
				self.git(&folder, &create);
				self.commit(&folder, own, "1\n");
			}
			self.git(&folder, &["checkout", "--quiet", "main"]);
			self.git(&folder, &["pack-refs", "--all"]);
			let packed = folder.join(".git/packed-refs");
			let names = fs::read_to_string(&packed).expect("readable");
			let names = names.replace("refs/heads/a\n", "refs/heads/cafe\u{301}\n");
			let names = names.replace("refs/heads/b\n", "refs/heads/caf\u{e9}\n");
			fs::write(&packed, names).expect("written");
			let config = folder.join(".git/config");
			let mut settings = fs::read_to_string(&config).expect("readable");
			for (branch, follows) in [("cafe\u{301}", "mine"), ("caf\u{e9}", "twin")] {
				settings.push_str(&format!("[branch \"{branch}\"]\n\tremote = .\n\tmerge = refs/heads/{follows}\n"));
			}
			fs::write(&config, settings).expect("written");
			// git writes this into every new repository on a mac
			self.git(&folder, &["config", "core.precomposeUnicode", "true"]);
			folder
		}

		/// the same as above in the order of the names, because git writes settings that come back at the end
		fn sorted_branches(&self, folder: &Path) -> Vec<String> {
			let branches = self.branches(folder);
			let mut lines = branches.lines().map(String::from).collect::<Vec<_>>();
			lines.sort();
			lines
		}
	}

	#[test]
	fn track_test_accent_of_two_signs_changes_that_branch_and_never_its_twin_with_one_sign() {
		for (followed, title) in [
			(None, "Remove tracking from cafe\u{301}"),
			(Some("refs/heads/main"), "Set cafe\u{301} to track refs/heads/main"),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_accents("tracking of twins");
			let start = sandbox.sorted_branches(&folder);
			let done = sandbox.apply(&folder, Sandbox::track("cafe\u{301}", followed));
			let left = sandbox.branches(&folder);
			assert!(
				left.contains("branch.caf\u{e9}.merge=refs/heads/twin"),
				"{title}: {done:?} changed what the other branch follows\n{left}"
			);
			assert!(matches!(done, Ok(Done::Configured(_))), "{title}: {done:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.sorted_branches(&folder), start, "{title}");
		}
	}

	#[test]
	fn switch_test_accent_of_two_signs_never_writes_the_files_of_its_twin_over_an_ignored_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_accents("switch between twins");
		// the twin has a file of this name, and the branch that is picked has none
		Sandbox::ignoring(&folder, "twin\n");
		fs::write(folder.join("twin"), b"nowhere else\n").expect("written");
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("cafe\u{301}")));
		assert!(switched.is_ok(), "{switched:?}");
		let head = fs::read_to_string(folder.join(".git/HEAD")).expect("readable");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			(head.as_str(), fs::read(folder.join("twin")).ok()),
			("ref: refs/heads/cafe\u{301}\n", Some(b"nowhere else\n".to_vec())),
			"{undone:?}"
		);
	}

	#[test]
	fn create_branch_test_followed_accent_of_two_signs_never_brings_the_files_of_its_twin() {
		for checks_out in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_accents("follows a twin");
			// the twin has a file of this name, and the branch that is followed has none
			Sandbox::ignoring(&folder, "twin\n");
			fs::write(folder.join("twin"), b"nowhere else\n").expect("written");
			let made = sandbox.apply(
				&folder,
				Action::CreateBranch(NewBranch {
					name: OsString::from("topic"),
					start: OsString::from("refs/heads/cafe\u{301}"),
					tracks: true,
					checks_out,
				}),
			);
			assert_eq!(made, Ok(Done::Quietly));
			let there = sandbox.text(&folder, &["ls-tree", "--name-only", "topic"]);
			assert!(there.contains("mine"), "{there}");
			let held = fs::read(folder.join("twin")).ok();
			assert_eq!(held, Some(b"nowhere else\n".to_vec()), "{checks_out}");
			let follows = sandbox.sorted_branches(&folder);
			let merge = String::from("branch.topic.merge=refs/heads/cafe\u{301}");
			assert!(follows.contains(&merge), "{follows:?}");
		}
	}

	#[test]
	fn merge_test_accent_of_two_signs_merges_that_branch_and_not_its_twin_with_one_sign() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_accents("merge of twins");
		let merge = Sandbox::merge("refs/heads/cafe\u{301}", MergeCommit::WhenNeeded);
		let merged = sandbox.apply(&folder, merge);
		assert!(matches!(merged, Ok(Done::Merged(_))), "{merged:?}");
		let there = ["mine", "twin"].map(|own| folder.join(own).exists());
		assert_eq!(there, [true, false]);
	}

	#[test]
	fn put_branches_back_test_undo_that_was_cut_off_never_gives_the_twin_another_commit() {
		// the app is killed when git has made the branch again and before its name is in the one list
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *--no-track*) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_accents("cut off beside a twin");
		let start = sandbox.branches(&folder);
		let delete = Sandbox::delete("cafe\u{301}", OwnCommits::GiveUp);
		let deleted = sandbox.apply(&folder, delete);
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		sandbox.cut_off(&folder, Action::Undo(None));
		let again = sandbox.apply(&folder, Action::Undo(None));
		let twin = |branches: &str| {
			let mut lines = branches.lines();
			lines.find(|line| line.starts_with("refs/heads/caf\u{e9} ")).map(String::from)
		};
		assert_eq!(
			twin(&sandbox.branches(&folder)),
			twin(&start),
			"after {again:?} the commits of the other branch are under no name"
		);
	}

	#[test]
	fn pack_misspelled_test_undo_that_was_cut_off_is_ended_by_the_next_one_where_no_twin_is_there() {
		// the name is back in a file of its own, which git lists with one sign
		let delete = Sandbox::delete("cafe\u{301}", OwnCommits::GiveUp);
		for (action, title) in [
			(delete, "Delete branch cafe\u{301}"),
			(Sandbox::rename("cafe\u{301}", "renamed"), "Rename branch cafe\u{301} to renamed"),
		] {
			let sandbox = Sandbox::with_program(
				"case \"$*\" in *--no-track*|*'renamed cafe'*) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
			);
			let folder = sandbox.with_accents("cut off alone");
			sandbox.git(&folder, &["branch", "--quiet", "-D", "caf\u{e9}"]);
			let start = sandbox.sorted_branches(&folder);
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{title}: {done:?}");
			sandbox.cut_off(&folder, Action::Undo(None));
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.sorted_branches(&folder), start, "{title}");
		}
	}

	#[test]
	fn pack_names_test_other_branch_that_goes_after_a_cut_off_undo_leaves_the_twin_its_commit() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *--no-track*) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_accents("another one goes");
		sandbox.git(&folder, &["branch", "--quiet", "third", "main"]);
		let start = sandbox.sorted_branches(&folder);
		let deleted = sandbox.apply(&folder, Sandbox::delete("cafe\u{301}", OwnCommits::GiveUp));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		sandbox.cut_off(&folder, Action::Undo(None));
		let deleted = sandbox.apply(&folder, Sandbox::delete("third", OwnCommits::GiveUp));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		let branches = sandbox.sorted_branches(&folder);
		for name in ["cafe\u{301}", "caf\u{e9}"] {
			let name = format!("refs/heads/{name} ");
			let mut was = start.iter().filter(|line| line.starts_with(&name));
			let was = was.next().expect("a branch");
			assert!(branches.contains(was), "{was}: {branches:?}");
		}
	}

	#[test]
	fn put_tracking_back_test_undo_that_was_cut_off_before_it_took_a_setting_out_can_be_tried_again() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *--remove-section*) [ -e ../armed ] && rm ../armed && : > ../dead && exec sleep 20;; esac\nexec git \"$@\"",
		);
		let (folder, _) = sandbox.with_remote("cut off");
		// a setting that the action leaves, so that the undo has a part to take out first
		sandbox.git(&folder, &["config", "branch.main.description", "my words"]);
		let start = sandbox.sorted_branches(&folder);
		let done = sandbox.apply(&folder, Sandbox::track("main", None));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		sandbox.cut_off(&folder, Action::Undo(None));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove tracking from main"))));
		assert_eq!(sandbox.sorted_branches(&folder), start);
	}

	#[test]
	fn put_branches_back_test_undo_of_a_rename_that_was_cut_off_sorts_out_settings_left_under_the_new_name() {
		// git has given the branch its old name back, and with it what was left over under the new one
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *'renamed topic') git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let (folder, _) = sandbox.with_remote("cut off rename");
		let topic = ["branch", "--quiet", "--track", "topic", "origin/main"];
		sandbox.git(&folder, &topic);
		sandbox.git(&folder, &["config", "branch.renamed.rebase", "true"]);
		let start = sandbox.sorted_branches(&folder);
		let renamed = sandbox.apply(&folder, Sandbox::rename("topic", "renamed"));
		assert_eq!(renamed, Ok(Done::Quietly));
		sandbox.cut_off(&folder, Action::Undo(None));
		let again = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.sorted_branches(&folder), start, "{again:?}");
	}

	#[test]
	fn create_branch_test_remote_branch_whose_accent_is_two_signs_is_checked_out_itself_and_not_its_twin() {
		let (theirs, twin) = ("cafe\u{301}", "caf\u{e9}");
		for (has_twin, name) in [(true, theirs), (true, "topic"), (true, "gr\u{fc}n"), (false, theirs)] {
			let told = format!("has a twin {has_twin}, as {name}");
			let sandbox = Sandbox::new();
			let folder = sandbox.with_an_ignored_file("accents");
			// as a clone leaves them, with both names in the one list of git
			sandbox.git(&folder, &["update-ref", "refs/remotes/origin/a", "other"]);
			sandbox.git(&folder, &["update-ref", "refs/remotes/origin/b", "main"]);
			if !has_twin {
				sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/b"]);
			}
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let packed = folder.join(".git/packed-refs");
			let names = fs::read_to_string(&packed).expect("readable");
			let names = names.replace("origin/a\n", &format!("origin/{theirs}\n"));
			let names = names.replace("origin/b\n", &format!("origin/{twin}\n"));
			fs::write(&packed, names).expect("written");
			for (setting, value) in [
				("remote.origin.url", "nowhere"),
				("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
				// git writes this into every new repository on a mac
				("core.precomposeUnicode", "true"),
			] {
				sandbox.given(&folder, &["config"], &[setting, value]);
			}
			let (start, before) = (sandbox.branches(&folder), sandbox.snapshot(&folder));
			let wanted = sandbox.text(&folder, &["rev-parse", "other"]);
			let there = format!("refs/remotes/origin/{theirs}");
			let created = sandbox.apply(&folder, Sandbox::new_branch(name, &there, true, true));
			let secrets = [PathBuf::from("secrets.env")];
			assert!(
				matches!(&created, Ok(Done::WroteOver { entry: Some(_), files }) if *files == secrets),
				"{told}: {created:?}"
			);
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), wanted, "{told}");
			// the new branch has the name that git gives it on a mac, and follows the one with two signs
			let own = if name == theirs { twin } else { name };
			let follows = ["config", "--local", "--get-regexp", "^branch"];
			assert_eq!(
				sandbox.text(&folder, &follows),
				format!("branch.{own}.remote origin\nbranch.{own}.merge refs/heads/{theirs}"),
				"{told}"
			);
			assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), format!("refs/heads/{own}"), "{told}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{told}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), before, "{told}");
			assert_eq!(sandbox.branches(&folder), start, "{told}");
		}
	}
}
