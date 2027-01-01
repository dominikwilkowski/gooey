use {
	super::{
		AtStake, FetchFrom, Field, FileDiff, GitError, Hooks, InProgress, IndexEntry, IndexPath, Lands, LastCommit, LineId,
		MergeCommit, NewBranch, NewPattern, NewTag, NewWorktree, News, Overwrite, OwnCommits, PartialError, Past,
		PatternFile, Place, PullFrom, PushTo, References, Remote, Repository, Resolved, Risk, Setting, Setup, SharedBranch,
		SignOff, Solution, StagedPath, Stash, StashedFile, Unreadable, Upto, Warnings, branches::OnDisk,
		signing::ConfigFile,
	},
	crate::{
		command::{Effect, Invocation, InvocationError, Outcome, Runner},
		undo::{Entry, FileCopy, Journal, JournalError, Kind, ListedStash, Own, State, WorkingCopy},
	},
	smol::{channel::Receiver, future},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		fs::File,
		io::ErrorKind,
		iter,
		os::unix::ffi::OsStrExt,
		path::PathBuf,
		pin::Pin,
		slice,
		sync::{Arc, Mutex, OnceLock},
		time::SystemTime,
	},
};

/// one change of a repository that the app makes
#[derive(Clone, Debug)]
pub enum Action {
	Stage(Vec<PathBuf>),
	/// a file that git doesn't track, which must still be what the diff showed when git gets to it
	StageUntracked(PathBuf, FileDiff),
	Unstage(Vec<PathBuf>),
	/// every file that has something to stage, as the repository is when the action gets its turn
	StageAll,
	UnstageAll,
	/// the picked lines of a diff, which must still be the diff of the file when git gets to it
	StageLines(FileDiff, BTreeSet<LineId>),
	UnstageLines(FileDiff, BTreeSet<LineId>),
	Commit(String, SignOff, Hooks),
	/// replaces the last commit by one with this message and with what is staged, as long as it still is the
	/// commit that was the last one when the amend was asked for, in nobody's hands that it was not in then
	Amend(String, SignOff, Hooks, LastCommit),
	/// brings remote branches up to date
	Fetch(FetchFrom),
	/// the same from every remote and without anybody asking for it, so it asks nothing itself, clears nothing
	/// away and leaves nothing to undo
	FetchInBackground,
	/// joins what a remote branch has with what is checked out, after fetching it
	Pull(PullFrom),
	/// sends the commits of a branch to one on a remote, which can be a new one
	Push(PushTo),
	/// pushes what is checked out when it has its turn, to where that goes without a question
	QuickPush,
	/// replaces what the remote has of the checked-out branch, exactly as the confirmation showed it
	ForcePush(Overwrite),
	/// checks out a branch by its name
	Switch(OsString),
	/// checks out a commit without a branch
	CheckOut(OsString),
	/// checks out what i typed: a branch by its name, and the commit of anything else without a branch
	CheckOutRevision(OsString),
	CreateBranch(NewBranch),
	RenameBranch {
		from: OsString,
		to: OsString,
	},
	DeleteBranch(OsString, OwnCommits),
	/// has a branch of mine follow a branch of a remote, named in full, or nothing
	Track {
		branch: OsString,
		followed: Option<OsString>,
	},
	/// deletes a branch on its remote, exactly as the warning showed it
	DeleteRemoteBranch(SharedBranch),
	/// gives a branch another name on its remote, exactly as the warning showed it, and has the branches of mine
	/// that follow it follow the new name
	RenameRemoteBranch(SharedBranch, OsString),
	/// merges a branch, a tag or a commit into what is checked out, where a branch is named in full
	Merge(OsString, MergeCommit),
	/// applies the changes of some commits here, in the order given
	CherryPick(Vec<OsString>, Lands),
	/// takes the changes of a commit back
	Revert(OsString, Lands),
	/// makes the commits of what is checked out anew on top of a branch, a tag or a commit, where a branch is
	/// named in full, and only while that means no more for others than what was asked about
	Rebase(OsString, Risk),
	/// sets what is checked out to a commit, where nothing but the branch moves with my changes kept, and only
	/// while that means no more for others than what was asked about
	Reset {
		to: OsString,
		keeps_changes: bool,
		asked: Risk,
	},
	/// goes on with a rebase that waits, as long as everything about it is still as it was shown
	ContinueRebase(InProgress),
	CreateTag(NewTag),
	DeleteTag(OsString),
	/// throws away the changes of some files, back to what is staged or back to the commit
	Discard(Vec<PathBuf>, Upto),
	/// throws away the picked lines of a diff of what is not staged
	DiscardLines(FileDiff, BTreeSet<LineId>),
	/// writes a file in conflict with the lines or the side that i picked, and stages it
	Resolve(Box<Solution>),
	/// puts a file that was resolved back into the conflict as git left it
	Reopen(Box<Resolved>),
	/// moves files to the trash of macos, whether git tracks them or not
	Trash(Vec<PathBuf>),
	/// puts every change aside as a stash, with words about it and, if asked for, with the files that git
	/// doesn't track
	SaveStash {
		message: String,
		untracked: bool,
		/// the only files whose changes are put aside, and nothing for those of all
		paths: Vec<PathBuf>,
	},
	/// puts every change aside under these words, together with the files that git doesn't track, because those can
	/// stand in the way as well, then does something, and brings them back afterwards where i ticked that
	WithStash {
		message: String,
		reapplies: bool,
		then: Box<Self>,
	},
	/// brings the changes of a stash, named by its commit, back into the files
	ApplyStash {
		stash: String,
		/// whether what was staged is staged again
		staged: bool,
		/// whether the stash is deleted afterwards, which git leaves be where a change did not fit
		delete: bool,
	},
	/// brings the changes of one file of a stash, named by its commit, back into the files
	ApplyStashedFile {
		stash: String,
		file: StashedFile,
	},
	/// deletes a stash, named by its commit
	DeleteStash(String),
	/// has git leave a file, a folder or every file of an extension alone, by a new line in the file of patterns
	/// that is committed or in the one that stays on this mac
	Ignore(NewPattern, PatternFile),
	/// writes settings into the config of the repository, such as the ones that make git sign with an ssh key
	/// or commit under another name, if they are still as the setup was shown
	Configure(Setup),
	/// makes a remote of this name that fetches from this address
	AddRemote {
		name: OsString,
		address: OsString,
	},
	/// gives a remote the addresses that a dialog has at its end, which was opened with the remote as the list of
	/// remotes showed it: an address that is still as it was shown stays as it is, and without one for pushing a
	/// push goes where a fetch reads from
	EditRemote {
		shown: Remote,
		fetch: OsString,
		push: Option<OsString>,
	},
	RenameRemote {
		from: OsString,
		to: OsString,
	},
	/// removes a remote with its remote branches and with what the branches say about following it
	RemoveRemote(OsString),
	/// goes back to before what is in progress, which must still be what was shown
	Abort(InProgress),
	/// adds a working tree in a folder that is not there yet
	CreateWorktree(NewWorktree),
	/// removes the working tree in a folder, with exactly what i was shown and said can go with it, which is
	/// nothing for a working tree that holds nothing of its own
	RemoveWorktree(PathBuf, AtStake),
	/// writes the address of the submodule in this folder into the settings of the repository
	InitializeSubmodule(PathBuf),
	/// checks out the commit that the repository records for the submodule in this folder, after cloning it
	/// where its folder holds nothing yet
	UpdateSubmodule(PathBuf),
	/// takes back the newest action, or only the one with this number when the button of a report asks for it
	Undo(Option<u64>),
	/// takes back these actions one after the other, which are the newest ones as their list showed them
	UndoTo(Vec<u64>),
}

/// what an action did, as far as it is worth a word
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Done {
	/// what happened shows by itself, such as a file that is staged now
	Quietly,
	/// the old last line had no line feed, so the change that gives it one came along
	Widened,
	/// a commit, with the number under which it can be taken back
	Committed(u64),
	/// a commit that ended a merge or a pick, which has no undo entry of its own
	Concluded,
	/// a commit that replaced the last one, with the number under which the old one comes back
	Amended(u64),
	/// a pull that moved the branch, with the number under which it can be taken back
	Pulled(u64),
	/// a pull that brought the first commits, where there was nothing to go back to
	PulledFirst,
	Pushed,
	/// a push whose place was not known before it had its turn
	PushedTo(Place),
	/// a fetch in the background that brought something
	Found(News),
	/// a fetch that cleared remote branches away, with the number under which they come back
	Pruned(u64),
	/// a branch, a tag, a remote or a working tree that was deleted, with the number under which it comes back
	Deleted(u64),
	/// a merge that moved the branch or staged its changes, with the number under which it can be taken back
	Merged(u64),
	/// a commit that is checked out without a branch, with the number under which what was checked out comes back
	CheckedOut(u64),
	Picked(u64),
	Reverted(u64),
	/// a rebase that went through, with the number under which the old commits come back
	Rebased(u64),
	/// a reset, with the number under which the branch goes back and what was staged is staged again
	Reset(u64),
	Discarded(u64),
	Stashed(u64),
	/// nothing was changed that a stash holds
	NothingStashed,
	Applied(u64),
	/// a stash was applied and not every change of it fit, with the number under which all of it can be taken back
	/// and with the files that git wrote over, which held something that is in no commit
	AppliedWithConflicts {
		entry: u64,
		files: Vec<PathBuf>,
		/// the files of the stash that git doesn't track and didn't write, because something stands in their place
		left: Vec<PathBuf>,
		/// the ones that it didn't write either, where nothing stands, because it gave up at one of those above
		skipped: Vec<PathBuf>,
	},
	/// a pattern was added that names these files of the index, which git goes on tracking whatever it ignores,
	/// with the number under which the pattern can be taken back
	StillTracked {
		entry: u64,
		files: Vec<PathBuf>,
	},
	/// settings were written, with the number under which they get their old values back
	Configured(u64),
	/// a submodule whose address reached the settings, with the number under which they get back what they held
	Initialized(u64),
	/// a submodule that was moved to the recorded commit, with the number under which it gets back what was
	/// checked out there
	Updated(u64),
	/// it went through and wrote over these files, which held something that is in no commit, with the number under
	/// which all of it can be taken back, and none where steps came after it that have to be taken back first
	WroteOver {
		entry: Option<u64>,
		files: Vec<PathBuf>,
	},
	Undone(String),
	/// a commit was taken back that a remote branch already holds, where it stays
	UndoneHereOnly(String),
	/// several actions were taken back, down to this one, and whether a remote branch still holds a commit of them
	UndoneTo {
		actions: usize,
		last: String,
		here_only: bool,
	},
	/// nothing is left to take back of the action that was up for an undo, with what there is to undo now
	NothingLeft {
		title: String,
		/// not where the app ended before the action did anything
		has_happened: bool,
		next: Undoable,
	},
	NothingToUndo,
	/// git did it and had something to say about it, as when an abort leaves a commit of mine where it is
	GitSays(String),
}

/// what an undo has to take back
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Undoable {
	/// the numbers of the actions, the newest first
	pub entries: Vec<u64>,
	/// the newest one in the words of the undo menu, and nothing where it can't be read
	pub title: String,
}

impl Undoable {
	pub(super) fn of(journal: &Journal) -> Self {
		// a journal that can't be read refuses the next action with the reason
		let expired = journal.expired().unwrap_or_default();
		let mut entries = journal.ids().unwrap_or_default();
		entries.retain(|id| !expired.contains(id));
		let newest = entries.first().and_then(|newest| journal.read(*newest).ok());
		// the journal keeps a title as it was typed, and a button or a menu shows it as the activity log would
		let title = newest.map(|newest| Entry::shown(newest.name()).to_string());
		Self { entries, title: title.unwrap_or_default() }
	}
}

impl Display for Done {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			// the card and the sidebar say what was done in the words of what was asked for
			Self::Quietly
			| Self::Committed(_)
			| Self::Concluded
			| Self::Amended(_)
			| Self::Pulled(_)
			| Self::PulledFirst
			| Self::Pushed
			| Self::PushedTo(_)
			| Self::Deleted(_)
			| Self::Merged(_)
			| Self::CheckedOut(_)
			| Self::Picked(_)
			| Self::Reverted(_)
			| Self::Rebased(_)
			| Self::Reset(_)
			| Self::Discarded(_)
			| Self::Applied(_)
			| Self::Configured(_)
			| Self::Initialized(_)
			| Self::Updated(_) => Ok(()),
			Self::Widened => formatter
				.write_str("Also staged the newline added to the old last line. The lines after it can't be staged without it"),
			Self::Found(news) => news.fmt(formatter),
			Self::Pruned(_) => formatter.write_str("Pruned what's gone on the remote"),
			Self::Stashed(_) => formatter.write_str("Stashed"),
			Self::NothingStashed => formatter.write_str("Nothing to stash"),
			Self::AppliedWithConflicts { files, left, skipped, .. } => {
				formatter.write_str(
					"Applied, but some changes conflict. The files in conflict have both versions, and the stash stays in the list",
				)?;
				if !left.is_empty() {
					write!(formatter, ". Git didn't restore {} because something's already there", GitError::named(left))?;
				}
				if !skipped.is_empty() {
					write!(formatter, ". Git also skipped {}", GitError::named(skipped))?;
				}
				match &files[..] {
					[] => Ok(()),
					files => write!(formatter, ". Git overwrote {}. Undo brings the old content back", GitError::listed(files)),
				}
			}
			Self::StillTracked { files, .. } => match &files[..] {
				[file] => write!(
					formatter,
					"Added the pattern, but it does nothing for \u{201c}{}\u{201d}. Git already tracks it, and never ignores a tracked file",
					file.display()
				),
				files => write!(
					formatter,
					"Added the pattern, but it does nothing for {} of these files. Git already tracks them, and never ignores a tracked file",
					files.len()
				),
			},
			Self::WroteOver { entry, files } => write!(
				formatter,
				"Git overwrote {}. {}",
				GitError::listed(files),
				match entry {
					Some(_) => "Undo brings the old content back",
					None => "It takes more than one Undo in the Edit menu to bring the old content back",
				}
			),
			Self::Undone(title) => write!(formatter, "Undone: {}", Entry::shown(title)),
			Self::GitSays(words) => formatter.write_str(words),
			Self::UndoneHereOnly(title) => write!(
				formatter,
				"Undone here: {}. The commit was already pushed, so the remote still has it",
				Entry::shown(title)
			),
			Self::UndoneTo { actions, last, here_only } => write!(
				formatter,
				"Undone: {actions} actions, down to {}{}",
				Entry::shown(last),
				match here_only {
					true => ". The remote still has the commits that were already pushed",
					false => "",
				}
			),
			Self::NothingLeft { title, has_happened, next } => {
				let title = Entry::shown(title);
				let why = match has_happened {
					true => "has nothing left to undo",
					false => "never happened",
				};
				write!(formatter, "\u{201c}{title}\u{201d} {why}")?;
				match &next.title[..] {
					"" => Ok(()),
					next => write!(formatter, ". Undo now takes back \u{201c}{next}\u{201d}"),
				}
			}
			Self::NothingToUndo => formatter.write_str("Nothing to undo"),
		}
	}
}

impl Repository {
	/// how many paths one command is asked about, so that the paths of a large folder fit on its command line
	pub(super) const PATHS_AT_ONCE: usize = 500;

	/// the one way in for everything that changes a repository: one change at a time, and none before the programs
	/// that the repository names were allowed
	pub async fn apply(&self, action: Action) -> Result<Done, GitError> {
		// an undo in the middle of a commit would take back what that commit is about to hold
		let _alone = match action {
			// nobody waits for this one, so it is left out while something else goes on
			Action::FetchInBackground => {
				let journal = Journal::new(&self.shared_directory().await?);
				journal.try_lock()?.ok_or(GitError::NotStarted)?
			}
			_ => self.alone().await?,
		};
		// a change that is refused halfway can have no undo, so what is allowed as it begins holds until its end
		let begun = Self { allowed: Arc::new(Mutex::new(self.allowed())), ..self.clone() };
		begun.check_programs().await?;
		let known = begun.journal().ids()?.first().copied();
		let result = begun.carried_out(action).await;
		match (result, begun.written_over_since(known)) {
			// that a change did not fit must not get lost behind the names of the files
			(Ok(Done::AppliedWithConflicts { entry, left, skipped, .. }), Some((_, files))) => {
				Ok(Done::AppliedWithConflicts { entry, files, left, skipped })
			}
			(Ok(_), Some((entry, files))) => Ok(Done::WroteOver { entry, files }),
			(Err(refusal), Some((_, files))) => Err(GitError::WroteOver { refusal: Box::new(refusal), files }),
			(result, None) => result,
		}
	}

	/// the lock that keeps two changes of the repository apart, held for as long as the returned file is open
	/// it is a file in the git directory, so it also holds for another window and a second app, and it is the git
	/// directory that every working tree of the repository shares, as they share its branches and stashes
	pub(super) async fn alone(&self) -> Result<File, GitError> {
		let journal = Journal::new(&self.shared_directory().await?);
		Ok(smol::unblock(move || journal.lock()).await?)
	}

	/// the names of the files that git wrote over during an action, with the newest entry where taking that back
	/// brings all of them back, which it doesn't where only an older one keeps some
	/// whatever keeps an entry from being read says nothing about how the action went
	fn written_over_since(&self, known: Option<u64>) -> Option<(Option<u64>, Vec<PathBuf>)> {
		let journal = self.journal();
		let ids = journal.ids().ok()?;
		let newest = ids.first().copied();
		let made = ids.iter().take_while(|id| Some(**id) > known);
		let steps = made.filter_map(|id| {
			let entry = journal.read(*id).ok()?;
			let files = entry.before.written_over_in(entry.after.as_ref()?);
			(!files.is_empty()).then_some((*id, files))
		});
		let (steps, files) = steps.unzip::<u64, _, Vec<_>, Vec<_>>();
		let files = Vec::from_iter(files.into_iter().flatten().collect::<BTreeSet<_>>());
		let reached = newest.and_then(|newest| journal.read(newest).ok());
		let reached = reached.filter(|newest| {
			let first = newest.part_of.as_ref().map_or(newest.id, |whole| whole.first);
			steps.iter().all(|step| *step >= first)
		});
		(!files.is_empty()).then_some((reached.map(|newest| newest.id), files))
	}

	/// the change that an action asks for, as a chain of steps of its own
	/// each kind of change is a long chain, and side by side they would not fit on the small stack of a thread
	/// that runs changes in the background
	fn carried_out(&self, action: Action) -> Pin<Box<dyn Future<Output = Result<Done, GitError>> + Send + '_>> {
		match action {
			Action::Stage(files) => Box::pin(async move { self.stage(&files).await.map(|()| Done::Quietly) }),
			Action::StageUntracked(file, shown) => {
				Box::pin(async move { self.stage_untracked(&file, &shown).await.map(|()| Done::Quietly) })
			}
			Action::Unstage(files) => Box::pin(async move { self.unstage(&files).await.map(|()| Done::Quietly) }),
			Action::StageAll => Box::pin(async move {
				// read now, because a file can have come into conflict since the list on screen was made
				let files = self.status().await?.files;
				let unstaged = files.iter().filter(|file| file.state.has_unstaged());
				let paths = unstaged.map(|file| &file.path).collect::<Vec<_>>();
				self.stage(&paths).await.map(|()| Done::Quietly)
			}),
			Action::UnstageAll => Box::pin(async move {
				let files = self.status().await?.files;
				let staged = files.iter().filter(|file| file.state.has_staged());
				let paths = staged.flat_map(|file| file.staged_names()).collect::<Vec<_>>();
				self.unstage(&paths).await.map(|()| Done::Quietly)
			}),
			Action::StageLines(diff, picked) => Box::pin(async move { self.stage_lines(&diff, &picked).await }),
			Action::UnstageLines(diff, picked) => {
				Box::pin(async move { self.unstage_lines(&diff, &picked).await.map(|()| Done::Quietly) })
			}
			Action::Commit(message, sign_off, hooks) => Box::pin(async move { self.commit(&message, sign_off, hooks).await }),
			Action::Amend(message, sign_off, hooks, asked) => {
				Box::pin(async move { self.amend(&message, sign_off, hooks, &asked).await })
			}
			Action::Fetch(from) => Box::pin(async move { self.fetch(&from).await }),
			Action::FetchInBackground => Box::pin(async move { self.fetch_in_background().await }),
			Action::Pull(from) => Box::pin(async move { self.pull(&from).await }),
			Action::Push(push) => Box::pin(async move { self.push(&push).await }),
			Action::QuickPush => Box::pin(async move {
				let push = self.place_to_push().await?;
				self.push(&push).await.map(|_| Done::PushedTo(push.place))
			}),
			Action::ForcePush(shown) => Box::pin(async move { self.force_push(&shown).await }),
			Action::Switch(branch) => Box::pin(async move { self.switch(&branch).await }),
			Action::CheckOut(commit) => Box::pin(async move { self.check_out(&commit).await }),
			Action::CheckOutRevision(_) => Box::pin(async move {
				let meant = self.meant(action).await?;
				self.carried_out(meant).await
			}),
			Action::CreateBranch(new) => Box::pin(async move { self.create_branch(&new).await }),
			Action::RenameBranch { from, to } => Box::pin(async move { self.rename_branch(&from, &to).await }),
			Action::DeleteBranch(branch, own_commits) => {
				Box::pin(async move { self.delete_branch(&branch, own_commits).await })
			}
			Action::Track { branch, followed } => Box::pin(async move { self.track(&branch, followed.as_deref()).await }),
			Action::DeleteRemoteBranch(shown) => Box::pin(async move { self.delete_remote_branch(&shown).await }),
			Action::RenameRemoteBranch(shown, to) => Box::pin(async move { self.rename_remote_branch(&shown, &to).await }),
			Action::Merge(revision, commit) => Box::pin(async move { self.merge(&revision, commit).await }),
			Action::CherryPick(commits, lands) => Box::pin(async move { self.cherry_pick(&commits, lands).await }),
			Action::Revert(commit, lands) => Box::pin(async move { self.revert(&commit, lands).await }),
			Action::Rebase(onto, asked) => Box::pin(async move { self.rebase(&onto, asked).await }),
			Action::Reset { to, keeps_changes, asked } => {
				Box::pin(async move { self.reset(&to, keeps_changes, asked).await })
			}
			Action::ContinueRebase(shown) => Box::pin(async move { self.continue_rebase(&shown).await }),
			Action::CreateTag(new) => Box::pin(async move { self.create_tag(&new).await }),
			Action::DeleteTag(name) => Box::pin(async move { self.delete_tag(&name).await }),
			Action::Discard(paths, upto) => Box::pin(async move { self.discard(&paths, upto).await }),
			Action::DiscardLines(diff, picked) => Box::pin(async move { self.discard_lines(&diff, &picked).await }),
			Action::Resolve(solution) => Box::pin(async move { self.resolve(&solution).await }),
			Action::Reopen(shown) => Box::pin(async move { self.reopen(&shown).await }),
			Action::Trash(paths) => Box::pin(async move { self.trash(&paths).await }),
			Action::SaveStash { message, untracked, paths } => {
				Box::pin(async move { self.save_stash(&message, untracked, &paths).await })
			}
			Action::WithStash { message, reapplies, then } => {
				Box::pin(async move { self.with_stash(message, reapplies, *then).await })
			}
			Action::ApplyStash { stash, staged, delete } => {
				Box::pin(async move { self.apply_stash(&stash, staged, delete).await })
			}
			Action::ApplyStashedFile { stash, file } => Box::pin(async move { self.apply_stashed_file(&stash, &file).await }),
			Action::DeleteStash(stash) => Box::pin(async move { self.delete_stash(&stash).await }),
			Action::Ignore(new, file) => Box::pin(async move { self.ignore(&new, file).await }),
			Action::Configure(setup) => Box::pin(async move { self.configure(&setup).await }),
			Action::AddRemote { name, address } => Box::pin(async move { self.add_remote(&name, &address).await }),
			Action::EditRemote { shown, fetch, push } => {
				Box::pin(async move { self.edit_remote(&shown, &fetch, push.as_deref()).await })
			}
			Action::RenameRemote { from, to } => Box::pin(async move { self.rename_remote(&from, &to).await }),
			Action::RemoveRemote(name) => Box::pin(async move { self.remove_remote(&name).await }),
			Action::Abort(shown) => Box::pin(async move { self.abort(&shown).await }),
			Action::CreateWorktree(new) => Box::pin(async move { self.create_worktree(&new).await }),
			Action::RemoveWorktree(folder, agreed) => Box::pin(async move { self.remove_worktree(&folder, &agreed).await }),
			Action::InitializeSubmodule(path) => Box::pin(async move { self.initialize_submodule(&path).await }),
			Action::UpdateSubmodule(path) => Box::pin(async move { self.update_submodule(&path).await }),
			Action::Undo(only) => Box::pin(async move { self.undo(only).await }),
			Action::UndoTo(shown) => Box::pin(async move { self.undo_to(&shown).await }),
		}
	}

	/// an action with the words in it turned into what they stand for now
	/// a word is a branch where one has that name, as for git, and otherwise the commit it stands for
	async fn meant(&self, action: Action) -> Result<Action, GitError> {
		Ok(match action {
			Action::CheckOutRevision(typed) => match self.exact(&Self::reference_of(&typed)).await? {
				Some(_) => Action::Switch(typed),
				None => Action::CheckOut(OsString::from(self.resolved(&typed).await?)),
			},
			// a tag comes here by its name in full
			Action::CheckOut(named) => Action::CheckOut(OsString::from(self.resolved(&named).await?)),
			// git can only follow a branch that it gets by its name
			Action::CreateBranch(new) if !new.tracks => {
				Action::CreateBranch(NewBranch { start: OsString::from(self.resolved(&new.start).await?), ..new })
			}
			action => action,
		})
	}

	/// puts the changes aside, does something else, and brings them back where that is asked for
	/// each step is an action with an undo entry of its own, and a step that fails is the last one, so that the
	/// stash stays where it is until its changes are back in the files
	/// where they are to come back all of it is one change to me, so one undo takes back every step
	async fn with_stash(&self, message: String, reapplies: bool, then: Action) -> Result<Done, GitError> {
		// a word such as `stash@{0}` or `HEAD@{1}` means something else once there is one more stash
		let then = self.meant(then).await?;
		// where it has nothing to do, no step of the change has its name
		let title = match &then {
			Action::Switch(branch) => Self::switch_title(branch),
			Action::CheckOut(commit) => Self::check_out_title(&commit.to_string_lossy()),
			Action::Pull(_) => String::from("Pull"),
			_ => String::from("Stash"),
		};
		let known = self.journal().kept()?.first().copied();
		// every step goes through the list of actions, which keeps it off the stack
		let save = Action::SaveStash {
			message: message.clone(),
			// before the first commit git puts nothing aside, and a file that it doesn't track is no reason to stop
			untracked: self.commit_id().await?.is_some(),
			paths: Vec::new(),
		};
		let first = match self.carried_out(save).await {
			Ok(Done::Stashed(first)) => first,
			Ok(_) => return self.carried_out(then).await,
			// the changes are in the stash by then, and the change that they were put aside for never began
			Err(GitError::NotRecorded(cause)) => {
				return Err(GitError::StashKept { message, cause });
			}
			// git can fail once the stash is there, and so can the look at the programs that comes after it
			Err(refusal) => {
				return Err(match self.has_stashed_since(known).await {
					true => GitError::StashKept { message, cause: Box::new(refusal) },
					false => refusal,
				});
			}
		};
		let stash = self.journal().read(first).ok();
		let stash = stash.and_then(|saved| Self::put_aside(slice::from_ref(&saved)));
		let stash = stash.map(|(commit, _)| commit);
		let steps = async {
			let done = self.carried_out(then).await;
			if !reapplies {
				// where nothing came after the stash, the stash is all that was done
				let entries = self.journal().ids().unwrap_or_default();
				return done.map(|done| match entries.first() == Some(&first) {
					true => Done::Stashed(first),
					false => done,
				});
			}
			// where only a hook failed afterwards, the files are those of the other commit and nothing is in the way
			if let Err(failed) = &done
				&& !failed.went_through()
			{
				return done;
			}
			// the files that just arrived can hold settings that name a program, and git compares content next
			self.check_programs().await?;
			let stash = stash.clone().ok_or(GitError::NoSuchStash)?;
			self.re_apply(stash).await?;
			done
		};
		let done = Box::pin(steps).await;
		if reapplies {
			// where that can't be written down, each step can still be taken back by itself
			self.journal().join(first, title).ok();
		}
		let Err(cause) = done else {
			return done;
		};
		// the changes can be back in the files and the stash gone with that, and then nothing is kept in it
		Err(match &stash {
			Some(stash) if self.is_no_stash(stash).await => cause,
			_ => GitError::StashKept { message, cause: Box::new(cause) },
		})
	}

	/// brings the changes of a stash back into the files, and deletes it once all of them are there as they were
	/// what puts changes aside and brings them back is a long chain already, so this is kept off its stack
	fn re_apply(&self, stash: String) -> Pin<Box<dyn Future<Output = Result<(), GitError>> + Send + '_>> {
		Box::pin(async move {
			let [_, untracked] = self.written_by_stash(&stash).await?;
			// git writes none of these, because something stands in their place
			let (mut left, free) = untracked.into_iter().partition::<Vec<_>, _>(|path| self.is_taken(path));
			let apply = Action::ApplyStash { stash, staged: false, delete: true };
			match self.carried_out(apply).await {
				// it is said before any conflict, because only the stash holds such a file and must not be deleted
				Ok(Done::AppliedWithConflicts { left, skipped, .. }) if !(left.is_empty() && skipped.is_empty()) => {
					Err(GitError::NotAllBack([left, skipped].concat()))
				}
				Ok(Done::AppliedWithConflicts { .. }) => Err(GitError::BackInConflict),
				Err(GitError::Refused(_)) if !left.is_empty() => {
					// git can give up at the first one, and then those after it are not there either
					left.extend(free.into_iter().filter(|path| !self.is_taken(path)));
					Err(GitError::NotAllBack(left))
				}
				back => back.map(drop),
			}
		})
	}

	/// whether a save that failed got to make its stash, by the list that its entry found, which can be retired by now
	/// the numbers of the entries tell the new one, because the clock can have been set back
	async fn has_stashed_since(&self, known: Option<u64>) -> bool {
		let journal = self.journal();
		let newest = journal.kept().unwrap_or_default().into_iter().next();
		let save = newest.filter(|newest| Some(*newest) > known);
		let save = save.and_then(|id| journal.kept_entry(id));
		let Some((entry, _)) = save else {
			return false;
		};
		let State::Stashes { list: before, .. } = &entry.before else {
			return false;
		};
		let now = self.stash_list().await.unwrap_or_default();
		now.first().is_some_and(|newest| !before.contains(newest))
	}

	/// carries an action out, and where i stop it says what is left of it
	/// `seen` is what the remotes had before a fetch in the background, and `undoable` what there was to take back
	/// before the action
	pub async fn apply_until(
		&self,
		action: Action,
		seen: Option<References>,
		undoable: &Undoable,
		stopped: &Receiver<()>,
	) -> Result<Done, GitError> {
		let in_background = action.consequences().in_background;
		// the actions that an undo is about, by which the journal can say how far it got
		let undoes = match &action {
			Action::Undo(_) => Some((undoable.entries.clone(), 1)),
			Action::UndoTo(shown) => {
				let there = undoable.entries.iter().copied();
				let there = there.filter(|id| shown.contains(id));
				Some((there.collect::<Vec<_>>(), shown.len()))
			}
			_ => None,
		};
		// the words for a stash that the change makes first, which is still there where i stop the change,
		// with the stashes from before it
		// without that list nothing can be said for sure about a stash, and so nothing is
		let mut aside = None;
		let acting = async {
			if let Action::WithStash { message, .. } = &action {
				aside = self.stashes().await.ok().map(|before| (message.clone(), before));
			}
			// boxed, because the stack of a thread in the background is small
			Box::pin(self.apply(action)).await
		};
		if let Some(result) = Runner::unless_stopped(acting, stopped, in_background).await {
			return result;
		}
		match (seen, undoes) {
			(Some(seen), _) => self.brought_since(&seen).await,
			(None, Some((undoes, at_most))) => Err(self.undo_stopped(&undoes, at_most).await),
			(None, None) => Err(self.stopped(aside).await),
		}
	}

	/// what there is to say after i stopped a change, which can have put my changes aside by then
	/// `aside` has the words for that and the stashes from before the change, because an older stash can have the
	/// very same words, and only one that was not there yet holds these changes
	pub async fn stopped(&self, aside: Option<(String, Vec<Stash>)>) -> GitError {
		let Some((message, before)) = aside else {
			return GitError::Stopped;
		};
		let stashes = self.stashes().await.unwrap_or_default();
		let newest = stashes.first();
		match newest.is_some_and(|newest| !before.contains(newest)) {
			true => GitError::StashKept { message, cause: Box::new(GitError::Stopped) },
			false => GitError::Stopped,
		}
	}

	/// whether an action moves the files to another commit while something is not committed, also if that is only
	/// a file that git doesn't track, which is when i am asked first whether to put the changes aside
	pub async fn moves_changes(&self, action: &Action) -> Result<bool, GitError> {
		let moves = match action {
			Action::Switch(_) | Action::CheckOut(_) | Action::Pull(_) => true,
			// what is no commit is refused at once, and putting changes aside for it would help nobody
			Action::CheckOutRevision(typed) => self.switched_to(typed).await?.is_some(),
			Action::CreateBranch(new) if new.checks_out => {
				let start = self.commit_of(new.start.as_bytes()).await?;
				start.is_some() && start != self.commit_id().await?
			}
			_ => false,
		};
		if !moves {
			return Ok(false);
		}
		// git compares content for the status, with programs that the repository can have come to name since
		self.check_programs().await?;
		Ok(!self.status().await?.files.is_empty())
	}

	/// what there is to take back, which is read without git and changes nothing
	pub fn undoable(&self) -> Undoable {
		Undoable::of(&self.journal())
	}

	/// every action that can be taken back, the newest first, which is read without git and changes nothing
	/// it reads every entry, so it is only for the window that lists them
	pub fn past(&self) -> Result<Vec<Past>, GitError> {
		Ok(Past::of(&self.journal())?)
	}

	/// when an action was last written down or taken back, by which a list of them knows that it is out of date
	pub fn past_changed(&self) -> Option<SystemTime> {
		self.journal().changed()
	}

	/// takes back the newest action, but only if the repository is still as that action left it
	pub(super) async fn undo(&self, mut only: Option<u64>) -> Result<Done, GitError> {
		// an entry that is older than entries are kept is no longer one to undo
		Box::pin(self.forget_expired()).await?;
		// entries are read one by one, so a damaged old entry stands in the way only when its turn comes
		for id in self.journal().ids()? {
			let entry = self.journal().read(id)?;
			Box::pin(self.pack_misspelled(&entry.before)).await?;
			let now = match self.current(&entry.before).await {
				// a link, a second name or a folder where a file of patterns was is a change like any other, and
				// the entry must not stand in the way of the ones before it for as long as that stays there
				Err(GitError::NoPlainPatternFile) => {
					if only.is_some_and(|only| only != id) {
						return Err(GitError::NotTheLastAction);
					}
					self.journal().retire(id)?;
					return Err(GitError::UndoStale(entry.title));
				}
				// what the files hold can't be named during a conflict, which is not about anything to discard
				Err(GitError::NothingToSaveIn) if self.concludes_something().await? => {
					return Err(GitError::OperationInProgress);
				}
				now => now?,
			};
			// nothing is left to say or to keep
			if now == entry.before
				&& entry.can_be_void()
				&& self.not_as_copied(&entry.before).await?.is_empty()
				&& !Box::pin(self.may_have_left_files(&entry)).await
			{
				self.forget(id).await?;
				let whole = entry.part_of.as_ref();
				// undo stops here, because the older action was never named on screen
				if whole.is_none_or(|whole| whole.first == id) && only.is_none_or(|only| only == id) {
					return Ok(Done::NothingLeft {
						title: String::from(entry.name()),
						has_happened: entry.after.is_some(),
						next: self.undoable(),
					});
				}
				// the steps before it are the same change to me, and the next entry is one of them
				if whole.is_some() {
					only.take_if(|only| *only == id);
				}
				continue;
			}
			// the undo button of a report means the action it reports and no other one
			if only.is_some_and(|only| only != id) {
				return Err(GitError::NotTheLastAction);
			}
			let undone = match &entry.part_of {
				Some(whole) => Box::pin(self.undo_whole(whole, &entry, &now)).await?,
				None => self.undo_entry(&entry, &now).await?,
			};
			// what the steps before in the same rebase wrote over comes back with it
			let given_back = self.give_back_from(entry.goes_on_from).await;
			// by then the branch is back, which the refusal alone would not say
			given_back.map_err(|refusal| GitError::UndoneUpTo {
				actions: 1,
				last: String::from(entry.name()),
				here_only: false,
				refusal: Box::new(refusal),
			})?;
			return Ok(undone);
		}
		match only {
			Some(_) => Err(GitError::NotTheLastAction),
			None => Ok(Done::NothingToUndo),
		}
	}

	/// whether an action that has no end can have been stopped among its files, which git writes before the index and
	/// the branch, so that the files are all that says it ever began
	/// changes that were there before give the same answer, because nothing tells them apart, and so does an ignored
	/// file that something else made since
	async fn may_have_left_files(&self, entry: &Entry) -> bool {
		let there = match (&entry.after, &entry.before) {
			// a conflict fits in no tree, and of what moves a branch only the abort of a rebase begins in one, while a
			// commit and a reset that keeps the changes have no tree here because they write no files
			(None, State::Head { index: None, .. }) => return entry.kind == Kind::Moved,
			(None, State::Head { .. }) => Ok(Some(self.clone())),
			(None, State::Submodule { path, checkout: Some(_) }) => self.inside(&Self::path(path)).await,
			// nothing says which ignored files stood in a working tree that git began to remove
			(None, State::Worktree { is_there: true, .. }) => return true,
			_ => return false,
		};
		// a folder where git finds no repository anymore is not as it was either
		let Ok(Some(there)) = there else {
			return true;
		};
		let status = there.status().await;
		let is_changed = status.map_or(true, |status| {
			let mut files = status.files.iter();
			files.any(|file| file.state.has_unstaged())
		});
		if is_changed {
			return true;
		}
		// the status says nothing of an ignored file, and only when it was made tells one of git's from mine
		let others = ["ls-files", "--others", "-z"];
		let others = Invocation::git(Effect::Reads, &there.folder, &others);
		let Ok(others) = Self::read(&self.runner, others, Warnings::SpoilTheAnswer).await else {
			return true;
		};
		// a number can be ahead of a clock that was set back, and the time of the file is later after a join
		let began = Journal::moment(entry.id);
		let written = self.journal().written(entry.id);
		let began = written.map_or(began, |written| written.min(began));
		smol::unblock(move || {
			Self::paths_in(&others).iter().any(|path| {
				let file = there.folder.join(path).symlink_metadata();
				let made = file.and_then(|file| file.created());
				made.is_ok_and(|made| made >= began)
			})
		})
		.await
	}

	/// takes back the action of an entry, given the same part of the repository as it is now
	pub(super) async fn undo_entry(&self, entry: &Entry, now: &State) -> Result<Done, GitError> {
		let Some(after) = &entry.after else {
			let refusal = GitError::UndoInterrupted(entry.title.clone());
			return Err(self.given_up(entry, now, refusal).await?);
		};
		// before anything is compared or written, because a mark would be taken for a value
		if entry.lacks_a_secret() {
			return self.undo_filled(entry, now).await;
		}
		if self.is_undone(entry, after, now).await? {
			return self.let_go(entry).await;
		}
		if self.is_solution_of_the_past(entry, after, now).await? {
			let refusal = GitError::UndoStale(entry.title.clone());
			return Err(self.given_up(entry, now, refusal).await?);
		}
		let refusal = match self.put_back(entry, after, now).await {
			// no rebase has a say in what the settings are
			Err(refusal @ GitError::DecidedElsewhere(_)) => refusal,
			// while a rebase, a merge or a pick waits, what is checked out is on its way, and only its end says what can
			// never be undone again, but for what solved a conflict of a step that is over, which was refused above
			// what solved a conflict, or left one, is a part of what waits, and its copies are named right away
			// what the files hold can't be named during a conflict either
			Err(GitError::UndoStale(_) | GitError::NothingToSaveIn)
				if self.waiting_rebase()?.is_some() || !Self::is_of_a_conflict(entry) && self.concludes_something().await? =>
			{
				return Err(GitError::OperationInProgress);
			}
			Err(refusal @ (GitError::UndoStale(_) | GitError::RemovalNotLogged(_))) => refusal,
			done => return done,
		};
		// an entry that can never be undone again must not stand in the way of the ones before it, while what it
		// protects stays protected until it is too old
		Err(self.given_up(entry, now, refusal).await?)
	}

	/// whether an action solved a file in conflict, or applied a stash that stopped in a conflict
	fn is_of_a_conflict(entry: &Entry) -> bool {
		matches!(entry.before, State::Index { file: Some(_), .. })
			|| matches!(entry.after, Some(State::Applied { index: None, .. }))
	}

	/// whether an undo did all of this before and the app died before the entry went, or before the last steps, which
	/// are taken here
	/// only what is exactly as the action found it counts, and nothing does where the action changed nothing
	/// it is kept off the stack like every way back
	fn is_undone<'undo>(
		&'undo self,
		entry: &'undo Entry,
		after: &'undo State,
		now: &'undo State,
	) -> Pin<Box<dyn Future<Output = Result<bool, GitError>> + Send + 'undo>> {
		let is_back = *now == entry.before && now != after;
		match (entry.kind, &entry.before, after) {
			(Kind::Created, State::Head { branch, .. }, State::Head { branch: Some(made), commit: Some(commit), .. })
				if branch.as_ref() != Some(made) =>
			{
				Box::pin(async move { Ok(is_back && self.is_rid_of(entry, made, commit, branch.is_some()).await?) })
			}
			(
				Kind::Created,
				State::Worktree { branch, commit: None, .. },
				State::Worktree { branch: Some(made), commit: Some(commit), .. },
			) if branch.as_ref() == Some(made) => {
				let is_gone = matches!(now, State::Worktree { is_there: false, .. });
				Box::pin(async move {
					Ok(
						is_gone
							&& !self.stands_elsewhere(entry, branch).await?
							&& self.is_rid_of(entry, made, commit, true).await?,
					)
				})
			}
			(Kind::Created, State::Worktree { branch, .. }, _) if is_back => {
				Box::pin(async move { Ok(!self.stands_elsewhere(entry, branch).await?) })
			}
			(Kind::Stashed, State::Stashes { .. }, State::Stashes { list, .. }) if is_back => {
				Box::pin(self.is_brought_back(&entry.before, list))
			}
			(Kind::Deleted, State::Fetched(found), State::Fetched(left)) if is_back => Box::pin(self.has_again(found, left)),
			// the branch alone doesn't say whether what the commit held is still staged
			(Kind::Committed | Kind::Amended, _, State::Head { commit: Some(made), .. }) if is_back => {
				Box::pin(async move { Ok(self.index_tree().await? == Some(self.tree_of(made).await?)) })
			}
			(_, State::Head { index: Some(_), .. }, _) if is_back => Box::pin(self.has_written_back(&entry.before, after)),
			(_, State::Submodule { path, checkout: Some(before) }, State::Submodule { checkout: Some(left), .. })
				if is_back =>
			{
				Box::pin(async move {
					match self.inside(&Self::path(path)).await? {
						Some(inside) => inside.has_written_back(before, left).await,
						None => Ok(false),
					}
				})
			}
			// git lists a working tree before it writes the first file of it
			(Kind::Deleted, State::Worktree { path, .. }, _) if is_back => Box::pin(async move {
				match self.linked(&Self::path(path)).await {
					Err(GitError::NoSuchWorkingTree) => Ok(false),
					tree => Ok(tree?.status().await?.files.is_empty()),
				}
			}),
			(
				_,
				State::Index { .. }
				| State::Head { .. }
				| State::Tag { .. }
				| State::Patterns { .. }
				| State::Worktree { .. }
				| State::Submodule { .. },
				_,
			) => Box::pin(async move { Ok(is_back) }),
			// every other way back goes on by itself from wherever it stopped
			_ => Box::pin(async { Ok(false) }),
		}
	}

	/// whether the files that an action wrote went back with the branch and the index, which a reset in a terminal
	/// can leave as they are
	async fn has_written_back(&self, before: &State, after: &State) -> Result<bool, GitError> {
		let (State::Head { commit, index: Some(index), .. }, State::Head { commit: made, index: left, .. }) =
			(before, after)
		else {
			return Ok(false);
		};
		let written = match (made, left) {
			(Some(made), _) if commit.as_ref() != Some(made) => {
				let from = self.tree_or_none(commit).await?;
				self.differing_in(from, made, &[]).await?
			}
			// what was only staged moved no branch
			(_, Some(left)) => self.differing_in(index, left, &[]).await?,
			_ => return Ok(false),
		};
		let written = Self::paths_in(&written);
		let files = self.status().await?.files;
		let mut unstaged = files.iter().filter(|file| file.state.has_unstaged());
		if unstaged.any(|file| written.contains(&file.path)) {
			return Ok(false);
		}
		// git status says nothing of an ignored file, and one that stood there before the action has a copy
		let mine = Self::copied(before);
		let made = written.difference(&mine).cloned().collect::<Vec<_>>();
		let left_over = self.untracked_under(&made).await?;
		Ok(!left_over.iter().any(|path| made.contains(path)))
	}

	/// takes back the action of an entry of a build before 2026-12-28, with what the settings hold now in place of
	/// each mark, and says which settings stay away because nothing tells what they held
	/// a step of its own that is kept off the stack, because the entry that it fills would otherwise lie on the stack
	/// of every undo, and the deepest of them, the way back of a reset, has no room for it
	fn undo_filled<'undo>(
		&'undo self,
		entry: &'undo Entry,
		now: &'undo State,
	) -> Pin<Box<dyn Future<Output = Result<Done, GitError>> + Send + 'undo>> {
		Box::pin(async move {
			let (entry, left_out) = entry.filled_from(now);
			if entry.lacks_a_secret() {
				let refusal = GitError::SecretNotKept(entry.title.clone());
				return Err(self.given_up(&entry, now, refusal).await?);
			}
			let undone = Box::pin(self.undo_entry(&entry, now)).await?;
			let title = entry.title;
			match left_out.is_empty() {
				true => Ok(undone),
				false => Err(GitError::UndoneInPart { title, left_out }),
			}
		})
	}

	/// retires the entry of an action that was taken back, and says which names stay away, each with what is known of
	/// what it held
	pub(super) fn undone_but_for(&self, entry: &Entry, left_out: Vec<(Vec<u8>, String)>) -> Result<Done, GitError> {
		self.journal().retire(entry.id)?;
		let title = entry.title.clone();
		match left_out.is_empty() {
			true => Ok(Done::Undone(title)),
			false => Err(GitError::UndoneInPart { title, left_out }),
		}
	}

	/// retires an entry that can never be undone, and has the refusal say where the copies are of the files that git
	/// wrote over, as far as those don't have their old content
	pub(super) async fn given_up(&self, entry: &Entry, now: &State, refusal: GitError) -> Result<GitError, GitError> {
		let mut files = entry.before.written_over_in(now);
		// nobody knows how far a save or a discard got that was stopped, or what became of the stash since, and a file
		// that was resolved is the only one that held what i had typed around its conflicts
		if entry.after.is_none() || matches!(entry.before, State::Index { .. }) {
			let other = self.not_as_copied(&entry.before).await;
			files.extend(other.unwrap_or_default());
		}
		files.extend(self.only_copied(entry).await?);
		let copies = entry.before.copies().iter().enumerate();
		let copies = copies.collect::<Vec<_>>();
		let is_told = !files.is_empty() && matches!(self.holds_copies(entry.id, &copies).await, Ok(true));
		// nothing is waited for after this, because a retired entry means to a stop that the undo went through
		self.journal().retire(entry.id)?;
		Ok(match is_told {
			true => self.copies_kept(entry, &files, refusal),
			false => Self::link_told(entry, refusal),
		})
	}

	/// the files of a save that hold other bytes than before, where the stash has other bytes too, as with line ends
	/// that git changes, so that only the copies have them
	async fn only_copied(&self, entry: &Entry) -> Result<BTreeSet<PathBuf>, GitError> {
		let (State::Stashes { copies, list: found, .. }, Some(State::Stashes { list: left, .. })) =
			(&entry.before, &entry.after)
		else {
			return Ok(BTreeSet::new());
		};
		let mut files = self.not_as_copied(&entry.before).await?;
		// a terminal can have stored one of its own meanwhile, and nobody can tell which of them is the one
		for made in left.iter().filter(|made| !found.contains(made)) {
			let untracked = format!("{}^3", made.commit);
			for copy in copies {
				let path = Self::path(&copy.path);
				for tree in [&made.commit, &untracked] {
					if files.contains(&path) && self.blob_in(tree, &path).await?.as_ref() == Some(&copy.bytes) {
						files.remove(&path);
					}
				}
			}
		}
		Ok(files)
	}

	/// a refusal that also says where the copies of some files are
	pub(super) fn copies_kept(&self, entry: &Entry, files: &BTreeSet<PathBuf>, refusal: GitError) -> GitError {
		let copies = entry.before.copies().iter().enumerate();
		let copies = copies.map(|(number, copy)| {
			let copied_as = PathBuf::from(number.to_string());
			(copied_as, Self::path(&copy.path))
		});
		let (copies, files) = copies.filter(|(_, file)| files.contains(file)).unzip();
		GitError::CopiesKept { refusal: Box::new(refusal), files, copies, folder: self.journal().copies_folder(entry.id) }
	}

	/// what a change that can be undone goes through: the undo entry, the pin, the action, and at the end what the
	/// action left behind
	/// gives back the number of the entry, and none when the action changed nothing
	pub(super) fn change(
		&self,
		kind: Kind,
		title: String,
		before: State,
		action: impl Future<Output = Result<impl Sized, GitError>>,
	) -> impl Future<Output = Result<Option<u64>, GitError>> {
		// every change goes through here, and most of them on a stack that is small
		Box::pin(self.change_with(kind, title, before, None, action))
	}

	/// holds for as long as the entry lives what the action can leave without anything that holds it
	/// kept off the stack like the action itself
	fn keep_alive<'step>(
		&'step self,
		id: u64,
		kind: Kind,
		before: &'step State,
		staged: &'step Option<String>,
	) -> Pin<Box<dyn Future<Output = Result<(), GitError>> + Send + 'step>> {
		Box::pin(async move {
			let object = match before {
				// what the index and the files held is in no commit, and each of the trees needs holding
				State::WorkingCopy(WorkingCopy { index, files, .. }) => {
					return self.pin_trees(id, &[index, files], None).await;
				}
				// a branch that is moved can leave its commits behind, as a rebase and a reset do, and then nothing
				// else holds them, like the commits of a checkout without a branch
				State::Head { branch, commit: Some(commit), index, along, .. }
					if branch.is_none() || matches!(kind, Kind::Moved | Kind::Reset) =>
				{
					let along = along.iter().filter_map(|(_, commit)| commit.as_ref());
					let commits = iter::once(commit).chain(along).chain(staged);
					let commits = commits.map(String::as_str);
					return self.hold(id, &commits.collect::<Vec<_>>(), index).await;
				}
				// the commit that an amend replaces is under no name afterwards
				State::Head { commit: Some(commit), .. } if kind == Kind::Amended => Some(commit),
				// the tree of the index is in no commit, and an undo needs it to stage again what was staged
				State::Head { index, .. } => index.as_ref(),
				// a stash that is deleted is under no name anymore
				State::Stashes { list, .. } => return self.pin_commits(id, list).await,
				State::Applied { files, index: Some(index), stash, .. } => match &**files {
					// and neither is one that is deleted once it is applied
					State::WorkingCopy(WorkingCopy { index: counted, files, .. }) => {
						let trees = [index, counted, files];
						return self.pin_trees(id, &trees, Some(&stash.commit)).await;
					}
					_ => None,
				},
				// a name that the remote no longer has can be all that holds its object here
				State::Fetched(found) => {
					let objects = found.iter().map(|(_, object)| object.as_str());
					return self.pin_objects(id, objects.collect()).await;
				}
				// remote branches go with their remote, and with them the commits that only they hold
				State::Remotes { references: Some(references), .. } if kind == Kind::Deleted => {
					let commits = references.iter().map(|reference| reference.commit.as_str());
					return self.pin_objects(id, commits.collect()).await;
				}
				// a branch that is deleted takes along the commits that only it holds
				State::Branches(branches) => branches.iter().find_map(|branch| branch.commit.as_ref()),
				// a tag with words of its own is an object that only the tag holds
				State::Tag { object, .. } => object.as_ref(),
				// a commit that is checked out without a branch is under no name once its working tree is gone
				State::Worktree { is_there: true, commit, .. } => commit.as_ref(),
				_ if Self::staged_blobs(before).next().is_some() => {
					return self.pin(id, Self::staged_blobs(before)).await;
				}
				// a new entry has nothing that keeps anything, so there is nothing to take away either
				_ => None,
			};
			match object {
				Some(object) => self.point_pin_at(id, object).await,
				None => Ok(()),
			}
		})
	}

	/// the same with what tells the work of the action from that of others, where its states alone don't
	pub(super) async fn change_with(
		&self,
		kind: Kind,
		title: String,
		before: State,
		own: Option<Own>,
		action: impl Future<Output = Result<impl Sized, GitError>>,
	) -> Result<Option<u64>, GitError> {
		let ended = OnceLock::new();
		Box::pin(self.change_until(kind, title, before, own, &ended, action)).await
	}

	/// the same for an action that goes on after it wrote its last file, and that says when that was
	pub(super) async fn change_until(
		&self,
		kind: Kind,
		title: String,
		before: State,
		own: Option<Own>,
		ended: &OnceLock<SystemTime>,
		action: impl Future<Output = Result<impl Sized, GitError>>,
	) -> Result<Option<u64>, GitError> {
		Box::pin(self.forget_expired()).await?;
		let beside = self.beside(&before).await?;
		// what git is about to stage is in no index once a hook has staged more, and an undo starts from it
		let staged = match &own {
			Some(Own::Staging { tree, .. }) => Some(self.keeper(tree, &[]).await?),
			_ => None,
		};
		let mut entries = before.staged().iter().flat_map(|path| &path.entries);
		let own = match entries.any(|entry| entry.stage > 0) {
			// only an undo needs it, so what git would do goes on without it, and the undo asks what git remembers
			true => self.stop().await.ok().map(Box::new).map(Own::Stopped),
			false => own,
		};
		let goes_on_from = match kind {
			Kind::Moved => self.last_of_the_rebase()?,
			_ => None,
		};
		let mut entry = self.journal().begin(kind, title, before.clone())?;
		entry.beside = beside;
		entry.goes_on_from = goes_on_from;
		if let State::Settings(found) = &before {
			let file = ConfigFile::OfTheRepository;
			entry.lines = Setting::lines(&self.runner, &self.folder, file, found).await;
		}
		let id = entry.id;
		let pinned = self.keep_alive(id, kind, &before, &staged).await;
		let kept = match pinned {
			// no commit and no stash keeps a file byte for byte
			Ok(()) if !before.copies().is_empty() => self.keep_copies(id, before.copies()).await,
			pinned => pinned,
		};
		if let Err(refusal) = kept {
			// without all of it the entry would promise more than it can keep, and what was made so far goes
			self.forget(id).await?;
			return Err(refusal);
		}
		// the action and the look at what it left are chains of steps of their own, kept off the stack
		let outcome = Box::pin(action).await;
		let ended = *ended.get_or_init(SystemTime::now);
		// git that failed can have stopped before the tree, or staged a conflict as i solved it before, so all that
		// is known then is which files it writes
		entry.own = own.map(|own| match own {
			Own::Staging { tree, .. } if outcome.is_ok() => Own::Tree(tree),
			Own::Staging { files, .. } => Own::Files(files),
			own => own,
		});
		// an action that wrote files can have written one that the settings of the repository read in, with a
		// program in it that nobody allowed, and git would run it to say what the action left in the files
		// so it is looked for here, whatever became of the action, and without an answer nothing is compared
		let unchecked = match (&outcome, &before) {
			(Err(named @ GitError::NamesPrograms(_)), _) => Some(named.clone()),
			(_, State::WorkingCopy(_) | State::Applied { .. }) => Box::pin(self.check_programs()).await.err(),
			_ => None,
		};
		let after = match (unchecked, &outcome) {
			// the entry goes on keeping what it saved, and can't be undone
			(Some(named @ GitError::NamesPrograms(_)), _) => {
				self.journal().retire(id)?;
				return Err(match &before {
					// the copy of a file that was resolved is all that still has what i had typed in it
					State::Index { .. } => self.all_copies_kept(&entry, named),
					_ => named,
				});
			}
			(Some(_), Err(_)) => {
				self.journal().retire(id)?;
				return outcome.map(|_| None);
			}
			(Some(unanswered), Ok(_)) => Err(unanswered),
			(None, _) => self.current(&before).await,
		};
		// a file that was written between two rounds of the action holds somebody's work, which the look at what
		// the action left would take for the action's own, and an undo would write the older content over it
		let after = match (&outcome, after) {
			(Err(GitError::WrittenMeanwhile(_)), Ok(after)) => Box::pin(self.left_beside(&before, after)).await,
			(_, Ok(after)) => Box::pin(self.without_newer(&before, after, ended)).await,
			(_, unreadable) => unreadable,
		};
		// an action that failed and left a conflict, or a merge or a pick that waits for its end, is ended or
		// aborted in git's own ways and is nothing to undo
		let stopped = match &after {
			Ok(after) if outcome.is_err() && before.has_the_checkout_of(after) => {
				// where the entry keeps copies of files, it is what brings those back after an abort
				before.copies().is_empty() && (after.has_a_conflict() || matches!(self.concludes_something().await, Ok(true)))
			}
			_ => false,
		};
		let has_switched = kind == Kind::Switched && matches!(&after, Ok(after) if !before.has_the_checkout_of(after));
		let recorded = match after {
			// an action that found something changed since has written nothing, so what differs by now is
			// somebody else's work, which an undo would overwrite
			Ok(after)
				if after == before
					|| stopped
					|| matches!(outcome, Err(GitError::ChangedSince | GitError::PatternFileChanged)) =>
			{
				self.forget(id).await.map(|()| None)
			}
			Ok(after) => self.journal().finish(entry, after).map(|()| Some(id)).map_err(GitError::from),
			Err(unreadable) => Err(unreadable),
		};
		match (outcome, recorded) {
			(Err(refusal), Ok(Some(_))) if has_switched => Err(refusal.after_the_checkout()),
			// git's own refusal explains more than a failure to write down what it left behind
			(Err(refusal), _) => Err(refusal),
			// the change is made, and to say that it failed would be as wrong as to say nothing
			(Ok(_), Err(unrecorded)) => Err(GitError::NotRecorded(Box::new(unrecorded))),
			(Ok(_), recorded) => recorded,
		}
	}

	/// everything that is staged, in the form the undo journal compares
	/// it comes from git's own comparison of the index with the commit, so every path has the name the index
	/// gives it, whatever name it was asked for under
	pub(super) async fn staged(&self) -> Result<State, GitError> {
		let commit = self.commit_id().await?;
		let against = match &commit {
			Some(commit) => commit.clone(),
			// before the first commit everything in the index is new, which is what a comparison with no files says
			None => self.empty_tree().await?,
		};
		let changed = Invocation::git(Effect::Reads, &self.folder, &StagedPath::LIST).operand(against)?;
		let conflicts = Invocation::git(Effect::Reads, &self.folder, &StagedPath::CONFLICTS);
		// asked side by side, because every change of the index asks this twice
		let (changed, conflicts) = future::zip(
			Self::read(&self.runner, changed, Warnings::SpoilTheAnswer),
			Self::read(&self.runner, conflicts, Warnings::SpoilTheAnswer),
		)
		.await;
		let staged = StagedPath::parse(&changed?, &conflicts?).ok_or(GitError::Unreadable(Unreadable::Index))?;
		Ok(State::Index { staged, commit, file: None })
	}

	/// the tree that holds no files, which stands for what was there before the first commit
	pub(super) async fn empty_tree(&self) -> Result<String, GitError> {
		let empty = Invocation::git(Effect::Reads, &self.folder, &["hash-object", "-t", "tree", "--stdin"]);
		let hash = Self::read(&self.runner, empty.input(Vec::new()), Warnings::SpoilTheAnswer).await?;
		Ok(String::from_utf8_lossy(hash.trim_ascii_end()).into_owned())
	}

	/// the same part of the repository that a recorded state describes, as it is now
	/// every change stands on the stack while it asks this, so each answer is kept off it
	pub(super) fn current<'asked>(
		&'asked self,
		recorded: &'asked State,
	) -> Pin<Box<dyn Future<Output = Result<State, GitError>> + Send + 'asked>> {
		match recorded {
			State::Index { file: None, .. } => Box::pin(self.staged()),
			State::Index { file: Some((path, _)), .. } => self.staged_beside(Self::path(path)),
			State::Head { index: None, copies, along, .. } if copies.is_empty() && along.is_empty() => Box::pin(self.head()),
			State::Head { copies, along, .. } => Box::pin(self.checked_out_like(copies, along)),
			State::Branches(branches) => Box::pin(async {
				let names = branches.iter().map(|branch| &branch.name[..]).collect::<Vec<_>>();
				self.branches(&names).await
			}),
			State::WorkingCopy(recorded) => {
				Box::pin(async { Ok(State::WorkingCopy(self.working_copy_like(recorded).await?)) })
			}
			State::Tag { name, .. } => Box::pin(self.tag(name)),
			State::Stashes { copies, gone, waiting, in_the_way, .. } => Box::pin(async {
				Ok(State::Stashes {
					list: self.stash_list().await?,
					copies: copies.clone(),
					gone: gone.clone(),
					waiting: waiting.clone(),
					in_the_way: self.as_copied(in_the_way, copies).await?,
				})
			}),
			State::Applied { files, stash, in_the_way, .. } => Box::pin(self.applied_like(stash, files, in_the_way)),
			State::Files { .. } => Box::pin(self.files_at(recorded.files())),
			State::Patterns { file, line, .. } => Box::pin(self.patterns(*file, line)),
			State::Settings(recorded) => Box::pin(async { self.settings(&Setting::named(recorded)).await }),
			// whose keys count and which key a host gets is mine to say and no part of a repository, so no entry of
			// one speaks of it
			State::Signer { .. } | State::HostKey { .. } => Box::pin(async { Err(GitError::Journal(JournalError::Damaged)) }),
			State::Fetched(found) => Box::pin(self.still_fetched(found)),
			State::Remotes { names, references, .. } => Box::pin(self.remote_state(names, references.is_some())),
			State::Worktree { path, branch, .. } => Box::pin(self.tree_at(path, branch)),
			State::SubmoduleSettings { name, .. } => Box::pin(self.submodule_settings(name)),
			State::Submodule { path, .. } => Box::pin(self.submodule_checkout(path)),
		}
	}

	/// puts a part of the repository back from the state an action left to the state it found, and says
	/// `UndoStale` when the repository is no longer as the action left it
	/// each way back is a long chain of steps, kept off the stack like the way there
	pub(super) fn put_back<'undo>(
		&'undo self,
		entry: &'undo Entry,
		after: &'undo State,
		now: &'undo State,
	) -> Pin<Box<dyn Future<Output = Result<Done, GitError>> + Send + 'undo>> {
		match (&entry.before, after, now) {
			_ if entry.kind == Kind::Reset => Box::pin(self.put_reset_back(entry, after, now)),
			(State::Index { .. }, State::Index { .. }, State::Index { .. }) => {
				Box::pin(self.put_index_back(entry, after, now))
			}
			(State::Head { .. }, State::Head { .. }, State::Head { .. }) => Box::pin(self.put_head_back(entry, after, now)),
			(State::Branches(_), State::Branches(_), State::Branches(_)) => {
				Box::pin(self.put_branches_back(entry, after, now))
			}
			(State::Tag { .. }, State::Tag { .. }, State::Tag { .. }) => Box::pin(self.put_tag_back(entry, after, now)),
			(State::WorkingCopy(_), State::WorkingCopy(_), State::WorkingCopy(_)) => {
				Box::pin(self.put_discard_back(entry, after, now))
			}
			(State::Applied { .. }, State::Applied { .. }, State::Applied { .. }) => {
				Box::pin(self.take_stash_out(entry, after, now))
			}
			(State::Stashes { .. }, State::Stashes { .. }, State::Stashes { .. }) => {
				Box::pin(self.put_stashes_back(entry, after, now))
			}
			(State::Files { .. }, State::Files { .. }, State::Files { .. }) => {
				Box::pin(self.put_files_back(entry, after, now))
			}
			(State::Patterns { .. }, State::Patterns { .. }, State::Patterns { .. }) => {
				Box::pin(self.put_patterns_back(entry, after, now))
			}
			(State::Settings(_), State::Settings(_), State::Settings(_)) => {
				Box::pin(self.put_settings_back(entry, after, now))
			}
			// a name that is there again, or another one that went, is no doing of the fetch
			(State::Fetched(_), State::Fetched(left), State::Fetched(now)) if now != left => {
				Box::pin(async { Err(GitError::UndoStale(entry.title.clone())) })
			}
			(State::Fetched(found), State::Fetched(left), State::Fetched(_)) => {
				Box::pin(self.put_pruned_back(entry, found, left))
			}
			(State::Remotes { .. }, State::Remotes { .. }, State::Remotes { .. }) => {
				Box::pin(self.put_remotes_back(entry, after, now))
			}
			(State::Worktree { .. }, State::Worktree { .. }, State::Worktree { .. }) => {
				Box::pin(self.put_worktree_back(entry, after, now))
			}
			(State::SubmoduleSettings { .. }, State::SubmoduleSettings { .. }, State::SubmoduleSettings { .. }) => {
				Box::pin(self.put_submodule_settings_back(entry, after, now))
			}
			(State::Submodule { .. }, State::Submodule { .. }, State::Submodule { .. }) => {
				Box::pin(self.put_submodule_back(entry, after))
			}
			_ => Box::pin(async { Err(GitError::Journal(JournalError::Damaged)) }),
		}
	}

	/// takes back a change of what is staged, path by path
	async fn put_index_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let (
			State::Index { staged: before, .. },
			State::Index { staged: after, commit, file: left },
			State::Index { staged: now, commit: now_commit, .. },
		) = (&entry.before, after, now)
		else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let (before, after, now) = (Self::by_path(before), Self::by_path(after), Self::by_path(now));
		let changed = Self::differing(&before, &after);
		let since = Self::differing(&after, &now);
		// another commit, or another change of the same files, would be overwritten
		// where all is staged as before, an undo was cut off before it got to the file
		let is_changed = || {
			// a file that was written counts also where staging it failed
			let written = left.iter().map(|(path, _)| &path[..]);
			let mut changed = changed.iter().copied().chain(written);
			now != before && changed.any(|path| Self::is_in_the_way(path, &since))
		};
		if commit != now_commit || is_changed() {
			return Err(stale());
		}
		// a path that was not staged before held what the commit holds
		let mut restored = Vec::with_capacity(changed.len());
		for path in &changed {
			let entries = match (before.get(path), after.get(path)) {
				(Some(before), _) => before.entries.clone(),
				// which git doesn't say of a file that is in conflict now
				(None, Some(after)) if after.entries.iter().any(|entry| entry.stage > 0) => {
					Vec::from_iter(self.committed(commit.as_deref(), path).await?)
				}
				(None, after) => Vec::from_iter(after.and_then(|after| after.committed.clone())),
			};
			restored.push(IndexPath { path: path.to_vec(), entries });
		}
		let needed = restored.iter().flat_map(|path| &path.entries);
		if !self.holds(Self::blobs(needed)).await? {
			return Err(stale());
		}
		// what the action staged may exist nowhere else, so it is kept for as long as an entry lives
		let replaced = changed.iter().filter_map(|path| after.get(path));
		let replaced = Self::blobs(replaced.flat_map(|path| &path.entries));
		// together with what the entry protected so far, because the write below can still fail
		self.pin(entry.id, Self::staged_blobs(&entry.before).chain(replaced)).await?;
		match left {
			Some((path, left)) => self.put_conflict_back(entry, path, left, &restored).await?,
			None => self.write_index(&restored).await?,
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// takes back an action that threw changes of files away
	async fn put_discard_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let (
			State::WorkingCopy(WorkingCopy { index: before, .. }),
			State::WorkingCopy(WorkingCopy { index: left, .. }),
			State::WorkingCopy(WorkingCopy { index: found, .. }),
		) = (&entry.before, after, now)
		else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// the undo puts the index back as a whole and at its very end, so the index is as the action left it, or
		// back already where only the entry was still to be put away
		if found != left && found != before {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		self.put_working_copy_back(entry, after, now).await?;
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// takes back an action that changed what is checked out: a commit, a pull, a merge, or a switch to another
	/// branch, also to one that the action made
	pub(super) async fn put_head_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let (
			State::Head { commit: before, branch, index, copies, along },
			State::Head { commit: made, branch: branch_after, along: along_after, .. },
		) = (&entry.before, after)
		else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		if now != after && copies.is_empty() {
			return Err(stale());
		}
		// moving or leaving a branch in the middle of a merge or a rebase would pull the ground from under it
		if self.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		// a branch that the action made goes with it, through the same gate as a branch that i delete
		let created = branch_after.as_ref().filter(|made| entry.kind == Kind::Created && Some(*made) != branch.as_ref());
		let copies = copies.iter().enumerate().collect::<Vec<_>>();
		if !self.holds_copies(entry.id, &copies).await? {
			return Err(stale());
		}
		if now != after {
			let is_back = now.has_the_index_of(&entry.before);
			let is_gone = match (created, made) {
				(Some(created), _) if self.exact(created).await?.is_none() => true,
				(Some(created), Some(made)) if is_back => self.is_rid_of(entry, created, made, branch.is_some()).await?,
				(created, _) => created.is_none(),
			};
			// an abort, or an undo that stopped before its last step, has put back all but the files that git wrote
			// over
			if is_gone && is_back {
				if let Some(created) = created {
					self.put_settings_before(entry.own.as_ref(), created).await?;
				}
				let tree = self.tree_or_none(before).await?;
				self.give_back(entry, after, &tree).await?;
				return self.let_go(entry).await;
			}
			let mut changed = after.changed_in(now).chain(now.changed_in(after));
			return Err(match changed.next() {
				// with the file as git wrote it, the way back is open again
				Some(path) if now.has_the_index_of(after) => GitError::ChangedInTheWay(path),
				_ => stale(),
			});
		}
		if let Some(created) = created {
			self.can_go(created).await?;
		}
		// a branch that another working tree has checked out by now is not moved away under its files
		if !along.is_empty() {
			let trees = self.worktrees().await?;
			for checked_out in trees.iter().filter_map(|tree| tree.branch.as_deref()) {
				for (name, _) in along {
					// a terminal can have checked `middle` out as `MIDDLE`, which is one file on this disk
					if self.on_disk(checked_out, name)? == OnDisk::OneFile {
						return Err(stale());
					}
				}
			}
		}
		// a name that git would take for an option can't be gone back to, today or later
		let name = |branch: &Vec<u8>| OsStr::from_bytes(Self::short(branch)).to_owned();
		let git = |options: &[&'static str]| Invocation::git(Effect::Writes, &self.folder, options);
		// git carries what is staged and what is changed along to the commit it checks out, and refuses where
		// that would overwrite a change of mine or a file that it ignores
		let back = match (entry.kind, branch, before, made) {
			// a hook can have checked out another branch, and then the commit is not where this would look
			(Kind::Committed | Kind::Amended, _, _, Some(made)) if branch == branch_after => {
				return self.undo_commit(entry, branch, before, made).await;
			}
			// git stopped after it had moved the files and before it moved the branch, so only the files go back
			(Kind::Moved | Kind::Switched | Kind::Created, ..) if (branch, before) == (branch_after, made) => None,
			// the branch goes back to the commit it was at and stays checked out
			(Kind::Moved, Some(moved), Some(before), Some(_)) if branch == branch_after => {
				// the name goes in as the value of the option, so git can't take it for anything else
				let back = git(&["switch", "--quiet", "--no-track", "--no-overwrite-ignore"]);
				Some(back.option("-C", name(moved)).operand(Self::as_commit(before))?)
			}
			// the same where no branch was checked out
			(Kind::Moved, None, Some(_), Some(_)) if branch_after.is_none() => {
				Some(self.way_back(branch, before).await?.ok_or_else(stale)?)
			}
			(Kind::Switched | Kind::Created, ..) => Some(self.way_back(branch, before).await?.ok_or_else(stale)?),
			_ => return Err(stale()),
		};
		let way = match back {
			Some(back) => Some((back, self.tree_or_none(before).await?)),
			None => None,
		};
		if let (Some((_, goes_to)), Some(made)) = (&way, made) {
			// the way back writes files like the way there
			self.overlooks_nothing(made, goes_to).await?;
			// a commit that is left without a branch at it is under no name afterwards, so the app holds it,
			// together with the commit to go back to where only the entry holds that one, because the way back can
			// still fail: where no branch was checked out, and where a branch was moved off its commits, as a
			// rebase does
			// a branch that the action made goes below, and it may be all that holds its commit, as when it was
			// made to bring a lost commit back
			if entry.kind == Kind::Moved || branch_after.is_none() || created.is_some() {
				let only_here = before.iter().filter(|_| branch.is_none() || entry.kind == Kind::Moved);
				let along = along.iter().chain(along_after);
				let along = along.filter_map(|(_, commit)| commit.as_ref());
				let kept = only_here.chain([made]).chain(along).map(String::as_str);
				self.hold(entry.id, &Vec::from_iter(kept), index).await?;
			}
		}
		// the branch that the action made goes with it, once it is no longer checked out here, and the ones that it
		// moved along go back, all of them or none
		let last = async {
			match (created, made) {
				(Some(created), Some(made)) => self.delete_made(entry, created, made).await,
				_ if along == along_after => Ok(()),
				_ => {
					// a name without a commit before and after would be deleted by such a line
					let back = along.iter().zip(along_after);
					let back = back.filter(|(before, after)| before != after);
					let back = back.flat_map(|((name, commit), (_, left))| {
						let commit = commit.as_deref().unwrap_or_default().as_bytes();
						match left {
							// an empty old value asks nothing of git, and a name that the action left free must still
							// be free
							None => [b"create ", &name[..], b"\0", commit, b"\0"].concat(),
							Some(left) => {
								let left = left.as_bytes();
								[b"update ", &name[..], b"\0", commit, b"\0", left, b"\0"].concat()
							}
						}
					});
					// a name that only points at another one stays a pointer, as it did when git moved it along
					let options = ["update-ref", "--stdin", "-z"];
					let write = Invocation::git(Effect::Writes, &self.folder, &options);
					self.succeed(write.input(back.collect())).await.map(drop)
				}
			}
		};
		// the way back is a long chain of steps by itself, kept off the stack
		Box::pin(self.go_back(entry, &entry.before, after, way, last)).await?;
		// where this fails, everything else is back, and the next try has only this left to do
		if !copies.is_empty() {
			let tree = self.tree_or_none(before).await?;
			self.give_back(entry, after, &tree).await?;
		}
		self.let_go(entry).await
	}

	/// the end of an undo, once everything is back
	/// git kept the words of a pick or a revert that was only staged, and would offer them for the next commit, which is
	/// about something else now, but a merge that began since has words of its own there
	pub(super) async fn let_go(&self, entry: &Entry) -> Result<Done, GitError> {
		// kept off the stack, because this comes at the end of a long chain of steps
		if matches!(entry.own, Some(Own::Tree(_))) && !Box::pin(self.concludes_something()).await? {
			let words = smol::fs::remove_file(self.git_directory.join("MERGE_MSG"));
			match Box::pin(words).await {
				Err(error) if error.kind() != ErrorKind::NotFound => {
					return Err(GitError::FileUnwritable(error.kind()));
				}
				_ => {}
			}
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// the command that checks out again what a switch left, and none where its branch is gone or is at another
	/// commit than it was left at, which is not the place that was left
	pub(super) async fn way_back(
		&self,
		branch: &Option<Vec<u8>>,
		commit: &Option<String>,
	) -> Result<Option<Invocation>, GitError> {
		let git = |options: &[&'static str]| Invocation::git(Effect::Writes, &self.folder, options);
		let Some(branch) = branch else {
			let commit = commit.as_ref().ok_or(GitError::Journal(JournalError::Damaged))?;
			let back = git(&["switch", "--quiet", "--detach", "--no-overwrite-ignore"]);
			return Ok(Some(back.operand(Self::as_commit(commit))?));
		};
		if self.exact(branch).await? != *commit {
			return Ok(None);
		}
		let name = OsStr::from_bytes(Self::short(branch));
		let back = git(&["switch", "--quiet", "--no-guess", "--no-overwrite-ignore"]);
		Ok(match commit {
			// a name that git would take for an option can't be gone back to, today or later
			Some(_) => back.operand(name).ok(),
			// a branch without a commit is no reference, and this is git's way to stand on one
			None => Some(back.option("--orphan", name)),
		})
	}

	/// goes the way back to what was checked out, by a command and to the tree given with it, with what was staged
	/// there, and takes a last step that belongs to it
	/// where git had moved the files and not the branch, there is no way back to go, and putting the index back is
	/// all there is to undo
	/// what is checked out before and after is told apart from the entry, which can be the one of a repository
	/// around this one
	pub(super) async fn go_back(
		&self,
		entry: &Entry,
		before: &State,
		after: &State,
		way: Option<(Invocation, String)>,
		last: impl Future<Output = Result<(), GitError>>,
	) -> Result<(), GitError> {
		let State::Head { index, .. } = before else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let (moved, went_to) = match way {
			Some((back, goes_to)) => (self.move_files(back).await.map(drop), Some(goes_to)),
			None => (Ok(()), None),
		};
		if !before.has_the_checkout_of(&self.head().await?) {
			// git's own words say why it stopped, and where it said nothing a hook has checked out something else
			// on the way, which is then no longer what the entry knows the way back from
			moved?;
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		// a hook that runs after the switch can fail, and then the switch has happened all the same
		// what was staged and is the same in the commit that was left went out of the index on the way there,
		// and git doesn't stage it again on the way back
		// it is staged again by git's own rule for what a switch carries along, which leaves alone every path
		// that has something staged now, so what a hook staged on the way stays in the index and on disk
		// the same goes for changes that were only staged, from the tree that they made
		// where git failed on the way to that tree, only the files that it writes go back
		// after half a step the index goes back as a whole, because all that differs is what git wrote
		let from = match (&went_to, &entry.own, index) {
			(Some(went_to), ..) => Some(went_to.clone()),
			(None, Some(Own::Tree(tree)), _) => Some(tree.clone()),
			(None, Some(Own::Files(files)), Some(index)) => self.staged_among(files, index).await?,
			_ => None,
		};
		let finished = match self.carry_index(from, index).await {
			Ok(()) => last.await,
			refused => refused,
		};
		if let (Err(_), Some(went_to)) = (&finished, went_to) {
			self.go_forward_again(entry, after, &went_to).await;
		}
		finished
	}

	/// the tree of a commit, which is empty for a branch without one
	pub(super) async fn tree_or_none(&self, commit: &Option<String>) -> Result<String, GitError> {
		match commit {
			Some(commit) => self.tree_of(commit).await,
			None => self.empty_tree().await,
		}
	}

	/// takes the step of an undo back where the undo went back and then failed, so that the repository is as the
	/// action left it and the undo can be tried again
	/// the way forward starts at the tree that the undo went back to, and is not gone where git would overlook
	/// something on it
	/// what the undo reports is its own refusal, whatever becomes of this step
	async fn go_forward_again(&self, entry: &Entry, after: &State, went_to: &str) {
		let State::Head { commit: Some(made), branch, .. } = after else {
			return;
		};
		// git compares content on the way, and the settings can by now name a program that nobody allowed
		if self.check_programs().await.is_err() {
			return;
		}
		// the way forward writes files like the way back, and a hook can have written into one of them since, so
		// where git would overlook something the repository stays where the undo went
		let overlooked = self.overlooks_nothing(went_to, made);
		if overlooked.await.is_err() {
			return;
		}
		let name = |branch: &Vec<u8>| OsStr::from_bytes(Self::short(branch)).to_owned();
		let git = |options: &[&'static str]| Invocation::git(Effect::Writes, &self.folder, options);
		let again = match (entry.kind, branch) {
			(Kind::Moved, Some(moved)) => {
				let again = git(&["switch", "--quiet", "--no-track", "--no-overwrite-ignore"]);
				let again = again.option("-C", name(moved));
				again.operand(Self::as_commit(made))
			}
			(_, Some(there)) => {
				let again = git(&["switch", "--quiet", "--no-guess", "--no-overwrite-ignore"]);
				again.operand(name(there))
			}
			(_, None) => {
				let again = git(&["switch", "--quiet", "--detach", "--no-overwrite-ignore"]);
				again.operand(Self::as_commit(made))
			}
		};
		if let Ok(again) = again {
			self.move_files(again).await.ok();
		}
	}

	/// a hash as the name of its commit and of nothing else
	/// git takes a bare hash for the branch of that name where there is one, and a branch can be named like a hash
	pub(super) fn as_commit(hash: &str) -> String {
		format!("{hash}^{{commit}}")
	}

	/// runs a command that moves the files to another commit and that no entry could undo, as the ones of an undo
	/// and those before the first commit, and moves the files back when git stops after it moved them and before it
	/// moved the branch, so that it can be tried again
	pub(super) async fn move_files(&self, command: Invocation) -> Result<Outcome, GitError> {
		let start = self.checked_out().await?;
		let refusal = match self.succeed(command).await {
			Ok(outcome) => return Ok(outcome),
			Err(refusal) => refusal,
		};
		let (State::Head { branch, commit, index, .. }, State::Head { branch: now, commit: commit_now, .. }) =
			(&start, self.head().await?)
		else {
			return Err(refusal);
		};
		// a merge that stopped in a conflict has its own way back, and a branch that moved is no half step
		if (branch, commit) == (&now, &commit_now) && !self.concludes_something().await? {
			// git's own words say why it stopped, and an entry of the journal still knows the way back if this fails
			self.carry_index(None, index).await.ok();
		}
		Err(refusal)
	}

	/// moves the index and the files to a tree that the index made before, by the rule that git has for what a
	/// switch carries along: a path moves only where it holds what the tree to start from holds, and git refuses
	/// to overwrite a file that was changed since
	/// started from the tree of a commit, every path with something staged is left alone, and without a tree to
	/// start from the index goes back as a whole
	pub(super) async fn carry_index(&self, from: Option<String>, wanted: &Option<String>) -> Result<(), GitError> {
		let (Some(wanted), Some(left)) = (wanted, self.index_tree().await?) else {
			return Ok(());
		};
		// where the tree to start from is the wanted one, no path would move
		if *wanted == left || from.as_ref() == Some(wanted) {
			return Ok(());
		}
		// git compares content from here on, and the files that it wrote before it stopped can be ones that the
		// settings of the repository read in
		self.check_programs().await?;
		// the command below refuses to overwrite a file that git doesn't know, but not one that git ignores, and it
		// doesn't look at everything that the files hold
		let from = from.unwrap_or(left);
		self.overlooks_nothing(&from, wanted).await?;
		self.refresh_index().await?;
		let back = Invocation::git(Effect::Writes, &self.folder, &["read-tree", "-m", "-u"]);
		self.succeed(back.operand(from)?.operand(wanted.as_str())?).await.map(drop)
	}

	/// the files that differ between a tree and some others, which git writes on its way through those, without the
	/// ones where something of mine stands that no commit has
	/// git stops before it writes over that, so whatever is staged there later on is still mine
	pub(super) async fn written_on_the_way(&self, from: &str, to: &[&str]) -> Result<Vec<Vec<u8>>, GitError> {
		let mut written = BTreeSet::new();
		for tree in to {
			let differing = self.differing_from(&[from, tree], &[]).await?;
			written.extend(differing.into_iter().map(|file| file.path));
		}
		let untracked = self.untracked_at(Self::names(&written));
		let untracked = untracked.await?;
		// git does write over a file that it ignores, and the entry has a copy of that one
		let ignored = self.ignored_among(&untracked).await?;
		let untracked = untracked.into_iter().filter(|path| !ignored.contains(path));
		// a file that is gone holds nothing of mine, and git moves a submodule without a look at its files
		let changed = self.differing_from(&[], &[]).await?.into_iter();
		let changed = changed.filter(|file| !file.ends_as_nothing() && !file.is_submodule());
		for mine in untracked.chain(changed.map(|file| file.path)) {
			written.remove(&mine);
		}
		Ok(Self::as_names(&Vec::from_iter(written)))
	}

	/// a tree with what is staged now for some files, and for every other one with what another tree has
	async fn staged_among(&self, files: &[Vec<u8>], other: &str) -> Result<Option<String>, GitError> {
		let staged = self.index_paths(&IndexPath::LIST).await?;
		let staged = staged.into_iter().map(|staged| (staged.path, staged.entries));
		let mut staged = staged.collect::<BTreeMap<_, _>>();
		let staged =
			files.iter().map(|path| IndexPath { path: path.clone(), entries: staged.remove(path).unwrap_or_default() });
		let own = self.with_own_index()?;
		let read = Invocation::git(Effect::Writes, &self.folder, &["read-tree"]);
		own.repository.succeed(read.operand(other)?).await?;
		own.repository.write_index(&Vec::from_iter(staged)).await?;
		own.repository.index_tree().await
	}

	/// has git look at every file again, because the commands that come after compare files by their times, and
	/// take a file that was only written anew for a changed one
	pub(super) async fn refresh_index(&self) -> Result<(), GitError> {
		let options = ["update-index", "-q", "--refresh"];
		let refresh = Invocation::git(Effect::Writes, &self.folder, &options);
		// git ends this with an error where a file did change, which is no failure here
		self.runner.run(refresh).await.map_err(GitError::Run)?;
		Ok(())
	}

	/// the tree that the index makes, and none while it holds a conflict, which fits in no tree
	pub(super) async fn index_tree(&self) -> Result<Option<String>, GitError> {
		let write = Invocation::git(Effect::Writes, &self.folder, &["write-tree"]);
		let written = self.runner.run(write).await.map_err(GitError::Run)?;
		if written.succeeded() {
			let tree = String::from_utf8_lossy(written.output.trim_ascii_end());
			return Ok(Some(tree.into_owned()));
		}
		// any other failure, such as a lock that somebody holds, says nothing about what the index holds
		let conflicts = Invocation::git(Effect::Reads, &self.folder, &StagedPath::CONFLICTS);
		let conflicts = Self::read(&self.runner, conflicts, Warnings::SpoilTheAnswer).await?;
		if conflicts.is_empty() { Err(GitError::Refused(written)) } else { Ok(None) }
	}

	/// the hash of the one commit that a name stands for, so that a word which is no commit, or which stands for
	/// several, never reaches a command that would make something else of it
	pub(super) async fn resolved(&self, name: &OsStr) -> Result<String, GitError> {
		self.commit_of(name.as_bytes()).await?.ok_or(GitError::NoSuchCommit)
	}

	/// the commit that git takes a name for, and none when it takes it for nothing
	pub(super) async fn commit_of(&self, branch: &[u8]) -> Result<Option<String>, GitError> {
		let asked = Invocation::git(Effect::Reads, &self.folder, &["rev-parse", "--verify", "--quiet"]);
		let commit = [branch, b"^{commit}"].concat();
		let commit = self.optional(asked.operand(OsStr::from_bytes(&commit))?).await?;
		// git answers a word such as `^main` with a hash that has a sign in front, which is no commit to anybody
		Ok(commit.and_then(|commit| Field::hash(&commit)))
	}

	/// moves the branch back from a commit that the app made, while the index and the files stay as they are
	async fn undo_commit(
		&self,
		entry: &Entry,
		branch: &Option<Vec<u8>>,
		before: &Option<String>,
		made: &str,
	) -> Result<Done, GitError> {
		// the commit must be the one the action made: the child of the one before, or the one that took its place
		let parents = match (entry.kind, before) {
			// a commit that was replaced and is gone since can never come back
			(Kind::Amended, Some(before)) if !self.holds(std::iter::once(before)).await? => {
				return Err(GitError::UndoStale(entry.title.clone()));
			}
			(Kind::Amended, Some(before)) => self.parents_of(before).await?,
			_ => Vec::from_iter(before.clone()),
		};
		if self.parents_of(made).await? != parents {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let pushed = self.is_on_a_remote(made).await?;
		// no branch will hold the commit anymore, so the app holds it for as long as an entry lives
		// the commit that an amend replaced is held along with it, because nothing else holds that one, and the
		// move below can still fail
		let replaced = before.iter().filter(|_| entry.kind == Kind::Amended);
		let kept = replaced.map(String::as_str).chain([made]);
		self.hold(entry.id, &Vec::from_iter(kept), &None).await?;
		let words = "gooey: undo commit";
		self.move_branch_back(branch, before, made, words).await?;
		self.journal().retire(entry.id)?;
		let title = entry.title.clone();
		Ok(if pushed { Done::UndoneHereOnly(title) } else { Done::Undone(title) })
	}

	/// moves what is checked out back to the commit before, with some words for the reflog, while the index and the
	/// files stay as they are
	pub(super) async fn move_branch_back(
		&self,
		branch: &Option<Vec<u8>>,
		before: &Option<String>,
		made: &str,
		words: &'static str,
	) -> Result<(), GitError> {
		// git moves the branch only if it still points at the commit named last, so nothing new is lost
		let moved = match (before, branch) {
			(Some(before), _) => {
				let options = ["update-ref", "-m", words];
				let update = Invocation::git(Effect::Writes, &self.folder, &options);
				update.operand("HEAD")?.operand(before)?.operand(made)?
			}
			// before the first commit the branch had no commit, so it goes back to having none
			(None, Some(branch)) => {
				let update = Invocation::git(Effect::Writes, &self.folder, &["update-ref", "-d"]);
				update.operand(OsStr::from_bytes(branch))?.operand(made)?
			}
			(None, None) => return Err(GitError::Journal(JournalError::Damaged)),
		};
		self.succeed(moved).await.map(drop)
	}

	fn by_path(staged: &[StagedPath]) -> BTreeMap<&[u8], &StagedPath> {
		staged.iter().map(|path| (&path.path[..], path)).collect()
	}

	/// the paths that are staged differently in two lists of everything staged
	fn differing<'path>(
		one: &BTreeMap<&'path [u8], &StagedPath>,
		other: &BTreeMap<&'path [u8], &StagedPath>,
	) -> BTreeSet<&'path [u8]> {
		let paths = one.keys().chain(other.keys()).copied();
		paths.filter(|path| one.get(path) != other.get(path)).collect()
	}

	/// whether writing the index entries of a path would touch one of the other paths: the path itself,
	/// a folder above it that is a file there, or something below it
	pub(super) fn is_in_the_way(path: &[u8], others: &BTreeSet<&[u8]>) -> bool {
		let below = [path, b"/"].concat();
		let slashes = path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
		let mut above = slashes.map(|(end, _)| &path[..end]);
		others.contains(path)
			|| above.any(|folder| others.contains(folder))
			|| others.range(&below[..]..).next().is_some_and(|next| next.starts_with(&below))
	}

	/// the commits that a commit was made on top of
	async fn parents_of(&self, commit: &str) -> Result<Vec<String>, GitError> {
		let asked = Invocation::git(Effect::Reads, &self.folder, &["rev-parse"]).operand(format!("{commit}^@"))?;
		let answer = Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await?;
		// only hashes count, because the command also repeats words of its own command line
		Ok(answer.split(|byte| *byte == b'\n').filter_map(Field::hash).collect())
	}

	pub(super) async fn is_on_a_remote(&self, commit: &str) -> Result<bool, GitError> {
		let options = ["for-each-ref", "--count=1", "--format=%(refname)"];
		let remotes = Invocation::git(Effect::Reads, &self.folder, &options).option("--contains", commit);
		let remotes = remotes.operand("refs/remotes")?;
		let found = Self::read(&self.runner, remotes, Warnings::SpoilTheAnswer).await?;
		Ok(!found.trim_ascii().is_empty())
	}

	/// gives some paths exactly these index entries, where a path without entries leaves the index
	pub(super) async fn write_index(&self, wanted: &[IndexPath]) -> Result<(), GitError> {
		// git forgets that a file is left out of a sparse checkout when its entry is written anew
		let mut left_out = Vec::new();
		for some in wanted.chunks(Self::PATHS_AT_ONCE) {
			let marks = Invocation::git(Effect::Reads, &self.folder, &["ls-files", "-t", "-z"]);
			let marks = marks.paths(some.iter().map(|path| OsStr::from_bytes(&path.path)));
			let marks = Self::read(&self.runner, marks, Warnings::SpoilTheAnswer).await?;
			let marked = marks.split(|byte| *byte == 0).filter_map(|mark| mark.strip_prefix(b"S "));
			let kept = marked.filter(|path| {
				// git can't leave out a file in conflict
				some.iter().any(|wanted| wanted.path == *path && matches!(&wanted.entries[..], [entry] if entry.stage == 0))
			});
			left_out.extend(kept.flat_map(|path| [path, b"\0"].concat()));
		}
		// git wants a hash of zeros to remove a path, as long as its real hashes
		let format = Invocation::git(Effect::Reads, &self.folder, &["rev-parse", "--show-object-format"]);
		let format = Self::read(&self.runner, format, Warnings::SpoilTheAnswer).await?;
		let hash_length = if format.trim_ascii() == b"sha256" { 64 } else { 40 };
		let lines = IndexPath::replace(wanted, hash_length);
		let write = Invocation::git(Effect::Writes, &self.folder, &IndexPath::WRITE).input(lines);
		self.succeed(write).await?;
		if !left_out.is_empty() {
			let options = ["update-index", "--skip-worktree", "-z", "--stdin"];
			let mark = Invocation::git(Effect::Writes, &self.folder, &options).input(left_out);
			self.succeed(mark).await?;
		}
		Ok(())
	}

	/// whether the repository still has these objects, because an index entry can be written for a blob that is
	/// gone, and nothing could be read from it afterwards
	pub(super) async fn holds<'hash>(&self, objects: impl Iterator<Item = &'hash String>) -> Result<bool, GitError> {
		let names = objects.flat_map(|name| [name.as_bytes(), b"\n"].concat()).collect::<Vec<_>>();
		let check = Invocation::git(Effect::Reads, &self.folder, &["cat-file", "--batch-check"]);
		let answer = Self::read(&self.runner, check.input(names), Warnings::SpoilTheAnswer).await?;
		Ok(!answer.split(|byte| *byte == b'\n').any(|line| line.ends_with(b" missing")))
	}

	/// the objects of this repository that some index entries need, where a submodule's commit lives in another one
	fn blobs<'entry>(entries: impl Iterator<Item = &'entry IndexEntry>) -> impl Iterator<Item = &'entry String> {
		entries.filter(|entry| entry.mode != IndexEntry::SUBMODULE).map(|entry| &entry.blob)
	}

	/// what is staged in a state and exists in no commit, so that only the app can keep it
	fn staged_blobs(state: &State) -> impl Iterator<Item = &String> {
		Self::blobs(state.staged().iter().flat_map(|path| &path.entries))
	}

	/// keeps some trees alive for as long as an undo entry lives, through one tree that holds them all, and the
	/// commit of a stash where there is one
	async fn pin_trees(&self, id: u64, trees: &[&String], stash: Option<&str>) -> Result<(), GitError> {
		let listing =
			trees.iter().enumerate().flat_map(|(number, tree)| format!("040000 tree {tree}\t{number}\0").into_bytes());
		let all = Invocation::git(Effect::Writes, &self.folder, &["mktree", "-z"]).input(listing.collect());
		let all = self.succeed(all).await?.output;
		let mut all = String::from_utf8_lossy(all.trim_ascii_end()).into_owned();
		if let Some(stash) = stash {
			all = self.keeper(&all, &[stash]).await?;
		}
		self.point_pin_at(id, &all).await
	}

	/// keeps staged blobs alive for as long as an undo entry lives, through one tree that names them all
	/// they are in no commit, and git's cleanup removes such objects by their age, which can be old
	async fn pin<'hash>(&self, id: u64, blobs: impl Iterator<Item = &'hash String>) -> Result<(), GitError> {
		let listing = blobs.enumerate().flat_map(|(number, blob)| format!("100644 blob {blob}\t{number}\0").into_bytes());
		let listing = listing.collect::<Vec<_>>();
		if listing.is_empty() {
			return self.unpin(id).await;
		}
		// a blob that is not here is left to whoever misses it, and never fetched to make a tree of it
		let tree = Invocation::git(Effect::Writes, &self.folder, &["mktree", "-z", "--missing"]).input(listing);
		let tree = self.succeed(tree).await?.output;
		self.point_pin_at(id, &String::from_utf8_lossy(tree.trim_ascii_end())).await
	}

	/// keeps some commits alive, together with the tree of an index where there is one
	/// commits that only a checkout without a branch holds are out of sight once a branch is checked out, and so
	/// is a commit that an undo moves away from
	async fn hold(&self, id: u64, commits: &[&str], index: &Option<String>) -> Result<(), GitError> {
		let kept = match (index, commits) {
			(None, [commit]) => String::from(*commit),
			(None, _) => self.keeper(&self.empty_tree().await?, commits).await?,
			(Some(index), _) => self.keeper(index, commits).await?,
		};
		self.point_pin_at(id, &kept).await
	}

	/// keeps alive what is checked out here for an undo that the repository around this one offers
	/// the entry is retired from the start, so nobody is offered it here, and what it keeps goes with it once it is
	/// too old
	pub(super) async fn keep_for_another(&self, title: String, checkout: &State) -> Result<(), GitError> {
		let State::Head { commit, index, .. } = checkout else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		Box::pin(self.forget_expired()).await?;
		let entry = self.journal().begin(Kind::Switched, title, checkout.clone())?;
		self.journal().retire(entry.id)?;
		match (commit, index) {
			(Some(commit), _) => self.hold(entry.id, &[commit], index).await,
			(None, Some(index)) => self.point_pin_at(entry.id, index).await,
			(None, None) => Ok(()),
		}
	}

	/// keeps the commits of some stashes alive for as long as an undo entry lives
	pub(super) async fn pin_commits(&self, id: u64, stashes: &[ListedStash]) -> Result<(), GitError> {
		if stashes.is_empty() {
			return self.unpin(id).await;
		}
		let commits = stashes.iter().map(|stash| stash.commit.as_str());
		let commits = commits.collect::<Vec<_>>();
		let all = self.keeper(&self.empty_tree().await?, &commits).await?;
		self.point_pin_at(id, &all).await
	}

	/// keeps objects of any kind alive for as long as an undo entry lives
	/// a commit holds many others and saves each of them a file, and a tag with words of its own fits in none, so
	/// it gets a pin of its own
	async fn pin_objects(&self, id: u64, objects: BTreeSet<&str>) -> Result<(), GitError> {
		let asked = objects.iter().flat_map(|object| format!("{object}\n").into_bytes());
		let kinds = ["cat-file", "--batch-check=%(objecttype)"];
		let kinds = Invocation::git(Effect::Reads, &self.folder, &kinds).input(asked.collect());
		let kinds = Self::read(&self.runner, kinds, Warnings::SpoilTheAnswer).await?;
		let kinds = kinds.split(|byte| *byte == b'\n');
		let (mut commits, mut kept) = (Vec::new(), Vec::new());
		for (object, kind) in objects.into_iter().zip(kinds) {
			match kind {
				b"commit" => commits.push(object),
				_ => kept.push(String::from(object)),
			}
		}
		// they stand in the command itself, which macos only takes up to a length
		for some in commits.chunks(1_000) {
			kept.push(self.keeper(&self.empty_tree().await?, some).await?);
		}
		let pins = kept
			.iter()
			.enumerate()
			.flat_map(|(number, object)| format!("update {}/{number}\0{object}\0\0", Self::pin_name(id)).into_bytes());
		self.write_pins(pins.collect()).await
	}

	/// a commit that the app makes of a tree, on top of the commits that it is to keep alive, and puts nowhere
	pub(super) async fn keeper(&self, tree: &str, commits: &[&str]) -> Result<String, GitError> {
		let options = ["commit-tree", "--no-gpg-sign"];
		let mut keeper = Invocation::git(Effect::Writes, &self.folder, &options)
			.option("-m", "kept by gooey for an undo")
			// the commit needs a name for who made it, which a new mac may not have yet
			.setting("user.name", "Gooey")
			.setting("user.email", "gooey@localhost");
		for commit in commits {
			keeper = keeper.option("-p", commit);
		}
		let keeper = self.succeed(keeper.operand(tree)?).await?.output;
		Ok(String::from_utf8_lossy(keeper.trim_ascii_end()).into_owned())
	}

	/// the tree of a commit
	pub(super) async fn tree_of(&self, commit: &str) -> Result<String, GitError> {
		let tree = Invocation::git(Effect::Reads, &self.folder, &["rev-parse", "--verify", "--quiet"]);
		let tree = tree.operand(format!("{commit}^{{tree}}"))?;
		let tree = Self::read(&self.runner, tree, Warnings::SpoilTheAnswer).await?;
		Ok(String::from_utf8_lossy(tree.trim_ascii_end()).into_owned())
	}

	/// the reference that carries the number of an undo entry and keeps one object alive
	pub(super) async fn point_pin_at(&self, id: u64, object: &str) -> Result<(), GitError> {
		// a reference that someone planted as a pointer to a branch must never lead to that branch
		let pin = Invocation::git(Effect::Writes, &self.folder, &["update-ref", "--no-deref"]);
		self.succeed(pin.operand(Self::pin_name(id))?.operand(object)?).await.map(drop)
	}

	/// removes the one pin of an undo entry, or each of several
	pub(super) async fn unpin(&self, id: u64) -> Result<(), GitError> {
		let options = ["for-each-ref", "--format=%(refname)"];
		let pins = Invocation::git(Effect::Reads, &self.folder, &options);
		let pins = pins.operand(Self::pin_name(id))?;
		let pins = Self::read(&self.runner, pins, Warnings::AreBesideThePoint).await?;
		let pins = pins.split(|byte| *byte == b'\n');
		let gone = pins.filter(|pin| !pin.is_empty()).flat_map(|pin| [b"delete ", pin, b"\0\0"].concat());
		let gone = gone.collect::<Vec<_>>();
		match gone.is_empty() {
			true => Ok(()),
			false => self.write_pins(gone).await,
		}
	}

	/// makes or removes many pins in one step
	async fn write_pins(&self, changes: Vec<u8>) -> Result<(), GitError> {
		let options = ["update-ref", "--no-deref", "--stdin", "-z"];
		let write = Invocation::git(Effect::Writes, &self.folder, &options).input(changes);
		self.succeed(write).await.map(drop)
	}

	/// removes an undo entry and what it kept alive
	pub(super) async fn forget(&self, id: u64) -> Result<(), GitError> {
		self.unpin(id).await?;
		Ok(self.journal().remove(id)?)
	}

	/// removes every undo entry that is older than entries are kept, with what each kept alive
	/// this stands in front of every change, so the pins of all of them are read once and go in one step, and
	/// where no entry is that old, no command runs
	/// every caller keeps it off the stack, which is small where changes run in the background
	pub(super) async fn forget_expired(&self) -> Result<(), GitError> {
		let expired = BTreeSet::from_iter(self.journal().expired()?);
		if expired.is_empty() {
			return Ok(());
		}
		let options = ["for-each-ref", "--format=%(refname)"];
		let pins = Invocation::git(Effect::Reads, &self.folder, &options);
		let pins = pins.operand(Self::PINS)?;
		let pins = Self::read(&self.runner, pins, Warnings::AreBesideThePoint).await?;
		let gone = pins.split(|byte| *byte == b'\n').filter(|pin| {
			// the whole number counts, because the pins of entries that are kept stand in the same list, and so do
			// those of other working trees
			let number = pin.strip_prefix(Self::PINS.as_bytes());
			let number = number.and_then(|number| number.strip_prefix(b"/"));
			let number = number.and_then(|number| number.split(|byte| *byte == b'/').next());
			let number = number.and_then(|number| str::from_utf8(number).ok()?.parse::<u64>().ok());
			number.is_some_and(|number| expired.contains(&number))
		});
		let gone = gone.flat_map(|pin| [b"delete ", pin, b"\0\0"].concat());
		let gone = gone.collect::<Vec<_>>();
		if !gone.is_empty() {
			self.write_pins(gone).await?;
		}
		// the entries go after their pins, so that what a crash in between leaves is still an entry that is too old
		for id in expired {
			self.journal().remove(id)?;
		}
		Ok(())
	}

	/// where the pins of the undo entries are, each under the number of its entry
	const PINS: &'static str = "refs/gooey/undo";

	pub(super) fn pin_name(id: u64) -> String {
		format!("{}/{id}", Self::PINS)
	}

	pub(super) fn journal(&self) -> Journal {
		Journal::new(&self.git_directory).keeping(self.runner.undo_kept())
	}

	/// the git directory that every working tree of the repository shares, which a working tree that was added
	/// names in a file of its own git directory
	pub(super) async fn shared_directory(&self) -> Result<PathBuf, GitError> {
		match smol::fs::read(self.git_directory.join("commondir")).await {
			Ok(shared) => {
				let shared = OsStr::from_bytes(shared.trim_ascii_end());
				Ok(self.git_directory.join(shared))
			}
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(self.git_directory.clone()),
			Err(error) => Err(GitError::FileUnreadable(error.kind())),
		}
	}

	/// what is checked out, in the form the undo journal compares
	pub(super) async fn head(&self) -> Result<State, GitError> {
		let asked = Invocation::git(Effect::Reads, &self.folder, &["symbolic-ref", "--quiet", "HEAD"]);
		Ok(State::Head {
			branch: self.optional(asked).await?,
			commit: self.commit_id().await?,
			index: None,
			copies: Vec::new(),
			along: Vec::new(),
		})
	}

	/// what is checked out together with the tree of the index, for the actions that move the files along
	pub(super) async fn checked_out(&self) -> Result<State, GitError> {
		self.checked_out_beside(BTreeSet::new()).await
	}

	/// the same with a name for the bytes of some files that git writes over on the way
	pub(super) async fn checked_out_beside(&self, copied: BTreeSet<PathBuf>) -> Result<State, GitError> {
		let (State::Head { branch, commit, .. }, index) = (self.head().await?, self.index_tree().await?) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		Ok(State::Head { branch, commit, index, copies: self.copies(copied).await?, along: Vec::new() })
	}

	/// what is checked out, with these files and branches as they are now
	async fn checked_out_like(
		&self,
		copies: &[FileCopy],
		along: &[(Vec<u8>, Option<String>)],
	) -> Result<State, GitError> {
		let copied = copies.iter().map(|copy| Self::path(&copy.path));
		let mut now = self.checked_out_beside(copied.collect()).await?;
		if let State::Head { along: now, .. } = &mut now {
			let names = along.iter().map(|(name, _)| &name[..]);
			*now = self.along(names.collect()).await?;
		}
		Ok(now)
	}

	/// the commit that is checked out, which a repository has none of before its first commit
	pub(super) async fn commit_id(&self) -> Result<Option<String>, GitError> {
		self.commit_of(b"HEAD").await
	}

	/// the answer of a command that says "there is none" with exit code 1, without the line feed at its end
	pub(super) async fn optional(&self, asked: Invocation) -> Result<Option<Vec<u8>>, GitError> {
		let answer = Self::answer(&self.runner, asked).await?;
		Ok(answer.map(|answer| answer.trim_ascii_end().to_vec()))
	}

	/// runs a command that changes something and turns git's "no" into an error with git's own words
	pub(super) async fn succeed(&self, invocation: Invocation) -> Result<Outcome, GitError> {
		let outcome = self.runner.run(invocation).await.map_err(GitError::Run)?;
		if outcome.succeeded() {
			Ok(outcome)
		} else {
			// a hook can speak on the normal output while git explains itself on the other one
			let said = [&outcome.errors, &outcome.output].map(|text| text.trim_ascii_end());
			let said = said.into_iter().filter(|text| !text.is_empty());
			let errors = said.collect::<Vec<_>>().join(&b'\n');
			// on the heap, or every command that changes something would need the stack for this rare question too
			Err(Box::pin(self.explained(Outcome { errors, ..outcome })).await)
		}
	}
}

#[cfg(test)]
impl Repository {
	/// the title of what an undo took back, for tests that step back through the list of actions
	pub(super) async fn undone(&self) -> Result<Option<String>, GitError> {
		match self.undo(None).await? {
			Done::Undone(title) | Done::UndoneHereOnly(title) => Ok(Some(title)),
			_ => Ok(None),
		}
	}
}

impl From<JournalError> for GitError {
	fn from(error: JournalError) -> Self {
		Self::Journal(error)
	}
}

impl From<PartialError> for GitError {
	fn from(error: PartialError) -> Self {
		match error {
			PartialError::Mismatch => Self::ChangedSince,
			PartialError::UnterminatedLine => Self::Inseparable,
		}
	}
}

impl From<InvocationError> for GitError {
	fn from(error: InvocationError) -> Self {
		Self::Invocation(error)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Action, Done, Hooks, Undoable},
		crate::{
			command::{Effect, Invocation, RunError},
			git::{
				FetchFrom, FileState, GitError, Head, Identity, Lands, MergeCommit, NewBranch, NewPattern, NewTag, NewWorktree,
				OwnCommits, PatternFile, PullFrom, PushTo, Repository, Risk, Side, SignOff, Stash, TreeBranch, Upto,
			},
			sandbox::{Sandbox, Snapshot},
			undo::{Journal, JournalError, Kind},
			vcs::LineKind,
		},
		serde_json::Value,
		smol::future,
		std::{
			ffi::{OsStr, OsString},
			fs,
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
			time::{Duration, SystemTime},
		},
	};

	impl Done {
		/// what an undo says of an action that did nothing, where it was the only one
		pub fn never_happened(title: &str) -> Self {
			Self::NothingLeft { title: String::from(title), has_happened: false, next: Undoable::default() }
		}
	}

	impl Sandbox {
		/// what is left where the app ends after it has written an action down and before git did any of it
		pub fn died_before(&self, folder: &Path, title: &str) -> u64 {
			let repository = self.open(folder);
			let head = smol::block_on(repository.head()).expect("read");
			let journal = repository.journal();
			let begun = journal.begin(Kind::Switched, String::from(title), head);
			begun.expect("written").id
		}
	}

	#[test]
	fn undoable_test_names_the_newest_action_also_where_the_app_ended_before_it_did() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("undoable");
		let repository = sandbox.open(&folder);
		assert_eq!(repository.undoable(), Undoable::default());
		// too old for an undo, which would say that there is nothing to take back
		let entries = folder.join(".git/gooey/undo");
		fs::create_dir_all(&entries).expect("a folder");
		fs::write(entries.join("00000000000000000001.json"), "{}").expect("written");
		assert_eq!(repository.undoable(), Undoable::default());
		sandbox.apply(&folder, Action::Switch(OsString::from("other"))).expect("switched");
		let switched = repository.undoable();
		assert_eq!(switched.title, "Check out other");
		assert_eq!(switched.entries.len(), 1);
		// the app ended before this one did, and it may have done nothing
		let before = smol::block_on(repository.head()).expect("read");
		let cut_short =
			repository.journal().begin(Kind::Switched, String::from("Switch to main"), before).expect("written");
		assert_eq!(
			repository.undoable(),
			Undoable { entries: vec![cut_short.id, switched.entries[0]], title: String::from("Switch to main") }
		);
	}

	#[test]
	fn carry_index_test_ignored_file_that_stands_where_a_file_goes_back_is_not_overwritten() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ignored", &[("file", b"1\n"), ("env", b"old\n")]);
		let wanted = sandbox.text(&folder, &["write-tree"]);
		// the file leaves the index, git is told to ignore it, and it gets content that no commit has
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "env"]);
		fs::write(folder.join(".git/info/exclude"), "env\n").expect("written");
		fs::write(folder.join("env"), b"nowhere else\n").expect("the file is written");
		let restored = smol::block_on(sandbox.open(&folder).carry_index(None, &Some(wanted)));
		assert_eq!(fs::read(folder.join("env")).expect("still there"), b"nowhere else\n", "{restored:?}");
		assert_eq!(restored, Err(GitError::IgnoredInTheWay(PathBuf::from("env"))));
	}

	#[test]
	fn undo_test_index_that_changed_since_is_left_alone_and_older_actions_stay_undoable() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("stale", &[("a", b"1\n"), ("b", b"1\n")]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		smol::block_on(repository.stage(&[Path::new("b")])).expect("staged");
		// staged again outside the app, with content that exists nowhere else
		fs::write(folder.join("b"), b"3\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("b"), b"4\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(smol::block_on(repository.undone()), Err(GitError::UndoStale(String::from("Stage b"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage a"))));
		assert_eq!(sandbox.staged(&folder, "a"), b"1\n");
		assert_eq!(sandbox.staged(&folder, "b"), b"3\n");
		assert_eq!(smol::block_on(repository.undone()), Ok(None));
	}

	#[test]
	fn undo_test_commit_made_elsewhere_makes_older_actions_stale() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("elsewhere", &[("a", b"1\n"), ("b", b"1\n")]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		assert!(matches!(smol::block_on(repository.commit("In the app", SignOff::No, Hooks::Run)), Ok(Done::Committed(_))));
		smol::block_on(repository.stage(&[Path::new("b")])).expect("staged");
		sandbox.git(&folder, &["commit", "--quiet", "--message=outside the app"]);
		let start = sandbox.snapshot(&folder);
		// what was staged is in a commit now, and the commit of the app is no longer the newest
		for title in ["Stage b", "Commit \u{201c}In the app\u{201d}", "Stage a"] {
			assert_eq!(smol::block_on(repository.undone()), Err(GitError::UndoStale(String::from(title))));
			assert_eq!(sandbox.snapshot(&folder), start);
		}
		assert_eq!(smol::block_on(repository.undone()), Ok(None));
	}

	#[test]
	fn undo_test_commit_stays_while_a_merge_is_going_on() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("merging", &[("file", b"base\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), b"ours\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		assert!(matches!(smol::block_on(repository.commit("Ours", SignOff::No, Hooks::Run)), Ok(Done::Committed(_))));
		let merge = sandbox.run(Invocation::git(Effect::Writes, &folder, &["merge", "other"]));
		assert!(!merge.succeeded(), "the two sides are in conflict");
		let start = sandbox.snapshot(&folder);
		assert_eq!(smol::block_on(repository.undone()), Err(GitError::OperationInProgress));
		assert_eq!(sandbox.snapshot(&folder), start);
		// the commit that ends the merge has two parents, and moving the branch back would forget one of them
		fs::write(folder.join("file"), b"both\n").expect("the file is written");
		smol::block_on(repository.stage(&[Path::new("file")])).expect("marked as solved");
		assert_eq!(smol::block_on(repository.commit("Merge", SignOff::No, Hooks::Run)), Ok(Done::Concluded));
		let merged = sandbox.snapshot(&folder);
		assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "--merges", "HEAD"]), "1");
		let mut refusals = Vec::new();
		while let Err(refusal) = smol::block_on(repository.undone()) {
			refusals.push(refusal);
		}
		assert_eq!(sandbox.snapshot(&folder), merged, "{refusals:?}");
		assert_eq!(refusals.len(), 2, "{refusals:?}");
	}

	#[test]
	fn undo_test_password_in_the_names_of_two_actions_is_not_said_where_the_newer_one_never_happened() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("secret names", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let subject = String::from("see https://me:HUNTER2@host.example/x");
		let commit = Action::Commit(subject, SignOff::No, Hooks::Run);
		sandbox.apply(&folder, commit).expect("committed");
		sandbox.died_before(&folder, "Switch to token=HUNTER3");
		assert_eq!(sandbox.open(&folder).undoable().title, "Switch to token=[removed]");
		let said = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			said.map(|done| done.to_string()).as_deref(),
			Ok(
				"\u{201c}Switch to token=[removed]\u{201d} never happened. Undo now takes back \u{201c}Commit \u{201c}see https://me:[removed]@host.example/x\u{201d}\u{201d}"
			)
		);
	}

	#[test]
	fn undo_test_action_that_never_finished_is_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("killed", &[("a", b"1\n"), ("b", b"1\n")]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		// the app is killed before git did anything, which leaves an entry and no change
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		let before = smol::block_on(repository.staged()).expect("a state");
		journal.begin(Kind::Staged, String::from("Stage b"), before).expect("written");
		let start = sandbox.snapshot(&folder);
		let next = repository.undoable().entries[1];
		// the undo takes back nothing, and names what the one after it is about
		let never_happened = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			never_happened,
			Ok(Done::NothingLeft {
				title: String::from("Stage b"),
				has_happened: false,
				next: Undoable { entries: vec![next], title: String::from("Stage a") },
			})
		);
		assert_eq!(
			never_happened.map(|done| done.to_string()),
			Ok(String::from("\u{201c}Stage b\u{201d} never happened. Undo now takes back \u{201c}Stage a\u{201d}"))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.apply(&folder, Action::Undo(Some(next))), Ok(Done::Undone(String::from("Stage a"))));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// with nothing left behind it there is nothing to offer
		let only = Done::never_happened("Stage b").to_string();
		assert_eq!(only, "\u{201c}Stage b\u{201d} never happened");
		// the app is killed after git was done, which leaves an entry that doesn't say what happened
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		let before = smol::block_on(repository.staged()).expect("a state");
		journal.begin(Kind::Staged, String::from("Stage b"), before).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let interrupted = GitError::UndoInterrupted(String::from("Stage b"));
		assert_eq!(smol::block_on(repository.undone()), Err(interrupted));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage a"))));
		assert_eq!(sandbox.staged(&folder, "a"), b"1\n");
		assert_eq!(sandbox.staged(&folder, "b"), b"2\n");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn undo_test_staged_version_that_was_replaced_survives_a_cleanup_of_the_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("pinned", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file"), b"newer\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		smol::block_on(repository.stage(&[Path::new("file")])).expect("staged");
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage file"))));
		assert_eq!(sandbox.staged(&folder, "file"), b"staged and nowhere else\n");
		assert_eq!(sandbox.snapshot(&folder), start);
		// what the undone action had staged may exist nowhere else either, so it is kept until the entry is too old
		fs::write(folder.join("file"), b"changed once more\n").expect("the file is written");
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let newer = Invocation::git(Effect::Reads, &folder, &["hash-object", "--stdin"]).input(b"newer\n".to_vec());
		let newer = String::from_utf8_lossy(&sandbox.run(newer).output).trim().to_owned();
		let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]).operand(newer).expect("a name");
		assert!(sandbox.run(kept).succeeded(), "the version that the undo took out of the index is gone");
	}

	#[test]
	fn undo_test_undo_that_failed_still_protects_what_it_would_bring_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused undo", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file"), b"newer\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("file")])).expect("staged");
		// another git has the index, so the undo can't write
		fs::write(folder.join(".git/index.lock"), b"").expect("a lock");
		let refused = smol::block_on(repository.undone());
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(folder.join(".git/index.lock")).expect("the test's own lock");
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage file"))));
		assert_eq!(sandbox.staged(&folder, "file"), b"staged and nowhere else\n");
	}

	#[test]
	fn undo_test_submodule_that_the_repository_says_to_pass_over_is_still_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ignored module", &[("file", b"one\n")]);
		let inner = folder.join("inner");
		fs::create_dir(&inner).expect("a new folder");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&inner, "file", "first\n");
		let modules = "[submodule \"inner\"]\n\tpath = inner\n\turl = ./inner\n";
		fs::write(folder.join(".gitmodules"), modules).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=with a submodule"]);
		sandbox.commit(&inner, "file", "second\n");
		sandbox.git(&folder, &["add", "inner"]);
		// the file that travels with the repository now tells git not to look at the submodule
		fs::write(folder.join(".gitmodules"), format!("{modules}\tignore = all\n")).expect("written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		smol::block_on(repository.unstage(&[Path::new("inner")])).expect("unstaged");
		assert_ne!(sandbox.snapshot(&folder).index, start.index, "nothing was unstaged");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Unstage inner"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_pull_that_i_aborted_and_cleaned_up_in_a_terminal_takes_no_commit_along() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("aborted pull");
		fs::write(elsewhere.join("env"), "theirs\n").expect("written");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.set(&folder, "pull.rebase", "false");
		Sandbox::ignoring(&folder, "env\n");
		fs::write(folder.join("env"), "secret\n").expect("written");
		fs::write(folder.join("file"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		sandbox.apply(&folder, commit).expect("committed");
		let committed = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(stopped, Err(GitError::WroteOver { .. })), "{stopped:?}");
		sandbox.git(&folder, &["merge", "--abort"]);
		fs::write(folder.join("env"), "secret\n").expect("written");
		let repository = sandbox.open(&folder);
		let shown = repository.undoable();
		assert!(shown.title.starts_with("Pull"), "{shown:?}");
		let done = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), committed, "{done:?}");
		// the commit is named before it goes, and by its own number the same press as on the card takes it back
		let next = repository.undoable();
		assert_eq!(next.title, "Commit \u{201c}mine\u{201d}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(next.entries.first().copied())), Ok(Done::Undone(next.title)));
	}

	#[test]
	fn undo_test_content_that_is_gone_is_never_written_into_the_index() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gone", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file"), b"newer\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("file")])).expect("staged");
		// somebody removes the references of the app and cleans up
		let pins = sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/gooey"]);
		let unpin = Invocation::git(Effect::Writes, &folder, &["update-ref", "-d"]);
		assert!(sandbox.run(unpin.operand(pins).expect("a name")).succeeded());
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(smol::block_on(repository.undone()), Err(GitError::UndoStale(String::from("Stage file"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.staged(&folder, "file"), b"newer\n", "the index must stay readable");
	}

	#[test]
	fn change_test_entries_older_than_two_weeks_are_forgotten_together_with_their_pins() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("old", &[("a", b"1\n"), ("b", b"1\n")]);
		// a version of the file that is staged and nowhere else, which is what an entry has to keep alive
		fs::write(folder.join("a"), b"staged\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		// the same entry and its pin, as if they were made fifteen days ago
		let undo = folder.join(".git/gooey/undo");
		let entry = fs::read_dir(&undo).expect("the journal").next().expect("one entry").expect("readable").path();
		let id = entry.file_stem().and_then(|stem| stem.to_str()).and_then(|stem| stem.parse::<u64>().ok());
		let old = id.expect("a number") - 15 * 24 * 60 * 60 * 1_000_000;
		let json = fs::read_to_string(&entry)
			.expect("readable")
			.replace(&format!("\"id\":{}", old + 15 * 24 * 60 * 60 * 1_000_000), &format!("\"id\":{old}"));
		fs::write(undo.join(format!("{old:020}.json")), json).expect("written");
		fs::remove_file(&entry).expect("removed");
		let tree = sandbox.text(&folder, &["for-each-ref", "--format=%(objectname)", "refs/gooey"]);
		let pin = Invocation::git(Effect::Writes, &folder, &["update-ref"]).operand(format!("refs/gooey/undo/{old}"));
		assert!(sandbox.run(pin.and_then(|pin| pin.operand(tree)).expect("names")).succeeded());
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Stage a"))));
		smol::block_on(repository.stage(&[Path::new("b")])).expect("staged");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage b"))));
		assert_eq!(sandbox.undoable(&folder), Ok(None), "the old entry is still offered");
		let pins = sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/gooey"]);
		assert!(!pins.contains(&old.to_string()), "{pins}");
	}

	#[test]
	fn forget_expired_test_many_old_entries_cost_two_commands_and_a_kept_entry_with_the_same_first_digits_keeps_its_pin()
	{
		// a git that notes what it is asked
		let sandbox = Sandbox::with_program("echo \"$*\" >> \"$(dirname \"$0\")/noted\"\nexec git \"$@\"");
		let folder = sandbox.committed("many old", &[("a", b"1\n"), ("b", b"1\n")]);
		fs::write(folder.join("a"), b"staged\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		let stage = |file: &str| sandbox.apply(&folder, Action::Stage(vec![PathBuf::from(file)]));
		assert_eq!(stage("a"), Ok(Done::Quietly));
		let journal = Journal::new(&folder.join(".git"));
		let fresh = journal.ids().expect("readable")[0];
		let undo = folder.join(".git/gooey/undo");
		let json = fs::read_to_string(undo.join(format!("{fresh:020}.json"))).expect("readable");
		let tree = sandbox.text(&folder, &["for-each-ref", "--format=%(objectname)", "refs/gooey"]);
		let day = 24 * 60 * 60 * 1_000_000;
		// the digits of the second one are the first digits of the entry that is kept
		let old = [fresh - 15 * day, fresh / 10, fresh - 16 * day];
		let pins = [
			format!("refs/gooey/undo/{}", old[0]),
			format!("refs/gooey/undo/{}", old[1]),
			format!("refs/gooey/undo/{}/0", old[2]),
			format!("refs/gooey/undo/{}/1", old[2]),
		];
		for old in old {
			let json = json.replace(&format!("\"id\":{fresh}"), &format!("\"id\":{old}"));
			fs::write(undo.join(format!("{old:020}.json")), json).expect("written");
		}
		for pin in &pins {
			let pin = Invocation::git(Effect::Writes, &folder, &["update-ref"]).operand(pin);
			let pin = pin.and_then(|pin| pin.operand(&tree)).expect("names");
			assert!(sandbox.run(pin).succeeded());
		}
		let noted = sandbox.root().join("noted");
		fs::remove_file(&noted).expect("removed");
		assert_eq!(stage("b"), Ok(Done::Quietly));
		let noted = fs::read_to_string(&noted).expect("readable");
		let listings =
			noted.lines().filter(|command| command.contains("for-each-ref") && command.contains("refs/gooey/undo"));
		assert_eq!(listings.count(), 1, "{noted}");
		let kept = journal.ids().expect("readable");
		assert_eq!(kept.len(), 2, "{kept:?}");
		assert_eq!(kept[1], fresh);
		let left = Sandbox::names_in(&undo);
		assert_eq!(left.len(), 2, "{left:?}");
		let expected = kept.iter().map(|id| format!("refs/gooey/undo/{id}"));
		let mut expected = expected.collect::<Vec<_>>();
		expected.sort_unstable();
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/gooey"]), expected.join("\n"));
	}

	#[test]
	fn change_test_title_with_a_password_is_kept_in_full_and_every_window_shows_the_mark() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("typed", &[("file", b"1\n")]);
		let repository = sandbox.open(&folder);
		let start = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let subject = "see https://me:HUNTER2@example.com/x";
		let commit = Action::Commit(String::from(subject), SignOff::No, Hooks::Run);
		let committed = smol::block_on(repository.apply(commit));
		assert!(matches!(committed, Ok(Done::Committed(_))), "{committed:?}");
		let title = format!("Commit \u{201c}{subject}\u{201d}");
		let shown = "Commit \u{201c}see https://me:[removed]@example.com/x\u{201d}";
		// the undo notes keep what i typed, and the button, the menu and the list show the mark
		assert_eq!(sandbox.undoable(&folder), Ok(Some(title.clone())));
		assert_eq!(repository.undoable().title, shown);
		let past = repository.past().expect("readable");
		assert_eq!(past[0].title, shown);
		assert!(!format!("{past:?}").contains("HUNTER2"), "{past:?}");
		let undone = smol::block_on(repository.apply(Action::Undo(None)));
		assert_eq!(undone, Ok(Done::Undone(title.clone())));
		assert_eq!(Done::Undone(title.clone()).to_string(), format!("Undone: {shown}"));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), start);
		// and so does every sentence about an undo that names the action
		for said in [
			Done::UndoneHereOnly(title.clone()).to_string(),
			Done::UndoneTo { actions: 2, last: title.clone(), here_only: false }.to_string(),
			GitError::UndoStale(title.clone()).to_string(),
			GitError::RemovalNotLogged(title.clone()).to_string(),
			GitError::UndoInterrupted(title.clone()).to_string(),
			GitError::DecidedElsewhere(title.clone()).to_string(),
			GitError::SecretNotKept(title.clone()).to_string(),
			GitError::UndoneInPart { title: title.clone(), left_out: Vec::new() }.to_string(),
			GitError::UndoneUpTo { actions: 1, last: title.clone(), here_only: false, refusal: Box::new(GitError::Stopped) }
				.remark()
				.map(|(said, _)| said)
				.unwrap_or_default(),
		] {
			assert!(said.contains(shown) && !said.contains("HUNTER2"), "{said}");
		}
	}

	#[test]
	fn change_test_refusal_of_git_is_not_replaced_by_a_question_that_fails_afterwards() {
		// a git that can no longer say what is in conflict once it was asked for a checkout
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'ls-files --unmerged -z') [ -e ../asked ] && rm ../asked && echo 'fatal: no index' >&2 && exit 128;; switch*) : > ../asked;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("refused");
		// git refuses to write over this
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let refused = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(!sandbox.root().join("asked").exists(), "nothing was asked");
		let words = match &refused {
			Err(GitError::Refused(outcome)) => String::from_utf8_lossy(&outcome.errors),
			_ => panic!("{refused:?}"),
		};
		assert!(words.contains("would be overwritten"), "{words}");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn journal_test_shorter_length_never_removes_what_an_unfinished_entry_protects() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unfinished", &[("a", b"1\n"), ("b", b"1\n")]);
		let repository = sandbox.open(&folder);
		let day = Duration::from_secs(24 * 60 * 60);
		sandbox.runner().keep_undo_for(day * 365);
		// a file that was discarded is nowhere but in the entry, whose action never came to its end
		fs::write(folder.join("a"), b"nowhere else\n").expect("written");
		let discard = Action::Discard(vec![PathBuf::from("a")], Upto::Commit);
		let Ok(Done::Discarded(young)) = smol::block_on(repository.apply(discard)) else { panic!("not discarded") };
		let undo = folder.join(".git/gooey/undo");
		let old = young - 20 * 24 * 60 * 60 * 1_000_000;
		let [from, to] = [young, old].map(|id| undo.join(format!("{id:020}.json")));
		let json = fs::read(&from).expect("readable");
		let mut json = serde_json::from_slice::<Value>(&json).expect("json");
		json["id"] = Value::from(old);
		json["after"] = Value::Null;
		fs::write(&to, serde_json::to_vec(&json).expect("json")).expect("written");
		fs::remove_file(&from).expect("removed");
		sandbox.runner().keep_undo_for(day * 14);
		fs::write(folder.join("b"), b"2\n").expect("written");
		smol::block_on(repository.stage(&[Path::new("b")])).expect("staged");
		assert!(to.exists());
	}

	#[test]
	fn journal_test_shorter_length_lets_go_of_nothing_that_an_unfinished_entry_within_it_keeps_alive() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("kept", &[("a", b"1\n"), ("b", b"1\n")]);
		// a version of the file that is staged and nowhere else, which is what an entry has to keep alive
		fs::write(folder.join("a"), b"staged\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		// the same entry and its pin, as if the app had stopped in the middle of it twenty days ago
		let undo = folder.join(".git/gooey/undo");
		let entry = fs::read_dir(&undo).expect("the journal").next().expect("one entry").expect("readable").path();
		let json = fs::read(&entry).expect("readable");
		let mut json = serde_json::from_slice::<Value>(&json).expect("json");
		let id = json["id"].as_u64().expect("a number");
		let old = id - 20 * 24 * 60 * 60 * 1_000_000;
		json["id"] = Value::from(old);
		json["after"] = Value::Null;
		let json = serde_json::to_vec(&json).expect("json");
		fs::write(undo.join(format!("{old:020}.json")), json).expect("written");
		fs::remove_file(&entry).expect("removed");
		let pins = || sandbox.text(&folder, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/gooey"]);
		let kept = pins().replace(&id.to_string(), &old.to_string());
		let (name, tree) = kept.split_once(' ').expect("one pin");
		let pin = Invocation::git(Effect::Writes, &folder, &["update-ref"]).operand(name);
		let pin = pin.and_then(|pin| pin.operand(tree)).expect("names");
		assert!(sandbox.run(pin).succeeded());
		let unpin = ["update-ref", "-d"];
		let unpin = Invocation::git(Effect::Writes, &folder, &unpin);
		let unpin = unpin.operand(format!("refs/gooey/undo/{id}"));
		assert!(sandbox.run(unpin.expect("a name")).succeeded());
		assert_eq!(pins(), kept);
		let day = Duration::from_secs(24 * 60 * 60);
		let changed = |days: u32, content: &[u8]| {
			sandbox.runner().keep_undo_for(day * days);
			fs::write(folder.join("b"), content).expect("the file is written");
			smol::block_on(repository.stage(&[Path::new("b")])).expect("staged");
			let is_there = undo.join(format!("{old:020}.json")).exists();
			(is_there, pins().contains(&kept))
		};
		// from a year down to thirty days it is still young enough, and so is what it keeps alive
		assert_eq!(changed(365, b"2\n"), (true, true));
		assert_eq!(changed(30, b"3\n"), (true, true));
		// and it never came to its end, so the two weeks from before there was a choice do not let go of it either
		assert_eq!(changed(14, b"4\n"), (true, true));
	}

	#[test]
	fn apply_test_program_that_the_repository_came_to_name_is_asked_about_before_anything_changes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("programs", &[("file", b"one\ntwo\n")]);
		fs::write(folder.join("shared config"), "[core]\n\tautocrlf = false\n").expect("written");
		sandbox.git(&folder, &["config", "include.path", "../shared config"]);
		let opened = Repository::open(&folder, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("harmless so far");
		fs::write(folder.join("file"), b"1\n2\n").expect("the file is written");
		let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
		let ran = sandbox.root().join("ran");
		let planted = format!("[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		fs::write(folder.join("shared config"), planted).expect("written");
		fs::write(folder.join(".git/info/attributes"), "file filter=new\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let picked = diff.lines(&[(LineKind::Added, b"1")]);
		let file = vec![PathBuf::from("file")];
		let actions = [
			Action::Fetch(FetchFrom::default()),
			Action::Pull(PullFrom::default()),
			Action::Push(PushTo::main()),
			Action::Switch(OsString::from("main")),
			Action::StageAll,
			Action::UnstageAll,
			Action::Stage(file.clone()),
			Action::StageLines(diff.clone(), picked.clone()),
			Action::Unstage(file),
			Action::UnstageLines(diff, picked),
			Action::Commit(String::from("Message"), SignOff::No, Hooks::Run),
			Action::Undo(None),
		];
		for action in actions {
			let answer = smol::block_on(repository.apply(action.clone()));
			assert!(matches!(answer, Err(GitError::NamesPrograms(_))), "{action:?}: {answer:?}");
		}
		assert!(!ran.exists(), "the program ran before anybody was asked");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_file_that_came_to_stand_in_the_way_is_never_pushed_out_of_the_index() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("in the way");
		fs::create_dir(folder.join("a")).expect("a folder");
		sandbox.commit(&folder, "a/b", "committed\n");
		fs::remove_dir_all(folder.join("a")).expect("removed");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("a/b")])).expect("the deletion is staged");
		// outside the app a file takes the place of the folder, staged with content that is nowhere else
		fs::write(folder.join("a"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("a"), b"newer\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(smol::block_on(repository.undone()), Err(GitError::UndoStale(String::from("Stage a/b"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.staged(&folder, "a"), b"staged and nowhere else\n");
	}

	#[test]
	fn change_test_planted_reference_never_leads_to_a_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("planted pin", &[("a", b"1\n")]);
		sandbox.git(&folder, &["branch", "precious"]);
		let repository = sandbox.open(&folder);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		// the repository came with an old entry whose reference is a pointer to a branch
		let undo = folder.join(".git/gooey/undo");
		let entry = fs::read_dir(&undo).expect("the journal").next().expect("one entry").expect("readable").path();
		let id = entry.file_stem().and_then(|stem| stem.to_str()).and_then(|stem| stem.parse::<u64>().ok());
		let id = id.expect("a number");
		let old = id - 15 * 24 * 60 * 60 * 1_000_000;
		let json = fs::read_to_string(&entry).expect("readable").replace(&format!("\"id\":{id}"), &format!("\"id\":{old}"));
		fs::write(undo.join(format!("{old:020}.json")), json).expect("written");
		let plant = Invocation::git(Effect::Writes, &folder, &["symbolic-ref"]).operand(format!("refs/gooey/undo/{old}"));
		assert!(sandbox.run(plant.and_then(|plant| plant.operand("refs/heads/precious")).expect("names")).succeeded());
		// the next change cleans up what is too old
		fs::write(folder.join("a"), b"3\n").expect("the file is written");
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "precious"]), sandbox.text(&folder, &["rev-parse", "main"]));
		assert!(!sandbox.text(&folder, &["for-each-ref", "refs/gooey"]).contains(&old.to_string()));
	}

	#[test]
	fn undo_test_commit_whose_hook_checked_out_another_branch_moves_no_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("switching hook", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "other"]);
		let hook = folder.join(".git/hooks/post-commit");
		fs::write(&hook, "#!/bin/sh\ngit checkout --quiet other\n").expect("the hook is written");
		Sandbox::make_executable(&hook);
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		smol::block_on(repository.commit("On main", SignOff::No, Hooks::Run)).expect("committed");
		let branches = sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/other", "the hook did not switch");
		// taking the commit back from here would move the other branch to where main was
		let answer = smol::block_on(repository.undone());
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]), branches, "{answer:?}");
	}

	#[test]
	fn undo_test_commit_that_was_taken_back_stays_in_the_repository() {
		let sandbox = Sandbox::new();
		for (name, first) in [("first commit", true), ("later commit", false)] {
			let folder = sandbox.repository(name);
			if !first {
				sandbox.commit(&folder, "file", "1\n");
			}
			fs::write(folder.join("file"), b"committed and then replaced\n").expect("the file is written");
			sandbox.git(&folder, &["add", "--all"]);
			let repository = sandbox.open(&folder);
			smol::block_on(repository.commit("Soon undone", SignOff::No, Hooks::Run)).expect("committed");
			let made = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			// what the commit holds is replaced in the index and in the working file before it is undone
			fs::write(folder.join("file"), b"something else\n").expect("the file is written");
			sandbox.git(&folder, &["add", "--all"]);
			assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Commit \u{201c}Soon undone\u{201d}"))));
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]).operand(format!("{made}^{{commit}}"));
			assert!(sandbox.run(kept.expect("a name")).succeeded(), "{name}: the commit is gone for good");
		}
	}

	#[test]
	fn undo_test_button_of_an_older_commit_never_takes_back_a_newer_action() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("button", &[("a", b"1\n"), ("b", b"1\n")]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "a"]);
		let repository = sandbox.open(&folder);
		let Ok(Done::Committed(entry)) =
			smol::block_on(repository.apply(Action::Commit(String::from("First"), SignOff::No, Hooks::Run)))
		else {
			panic!("committed")
		};
		// another window stages a file, and then the button next to "Committed" is pressed in the first one
		smol::block_on(repository.apply(Action::Stage(vec![PathBuf::from("b")]))).expect("staged");
		let start = sandbox.snapshot(&folder);
		assert_eq!(smol::block_on(repository.apply(Action::Undo(Some(entry)))), Err(GitError::NotTheLastAction));
		assert_eq!(sandbox.snapshot(&folder), start);
		// step by step it still works, and then the button's commit is the last action again
		assert_eq!(smol::block_on(repository.apply(Action::Undo(None))), Ok(Done::Undone(String::from("Stage b"))));
		let undone = Done::Undone(String::from("Commit \u{201c}First\u{201d}"));
		assert_eq!(smol::block_on(repository.apply(Action::Undo(Some(entry)))), Ok(undone));
		assert_eq!(smol::block_on(repository.apply(Action::Undo(Some(entry)))), Err(GitError::NotTheLastAction));
	}

	#[test]
	fn undo_test_damaged_old_entry_stands_in_the_way_only_when_its_turn_comes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("damaged", &[("a", b"1\n"), ("b", b"1\n")]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		let undo = folder.join(".git/gooey/undo");
		let old = fs::read_dir(&undo).expect("the journal").next().expect("one entry").expect("readable").path();
		smol::block_on(repository.stage(&[Path::new("b")])).expect("staged");
		fs::write(&old, b"{\"id\":").expect("damaged");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage b"))));
		let start = sandbox.snapshot(&folder);
		assert_eq!(smol::block_on(repository.undone()), Err(GitError::Journal(JournalError::Damaged)));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn apply_test_stage_all_leaves_a_file_alone_that_came_into_conflict() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("conflict", &[("mine", b"base\n"), ("other", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.commit(&folder, "mine", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "ours\n");
		assert!(!sandbox.run(Invocation::git(Effect::Writes, &folder, &["merge", "side"])).succeeded());
		fs::write(folder.join("other"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		assert_eq!(smol::block_on(repository.apply(Action::StageAll)), Ok(Done::Quietly));
		// staging the file with its conflict marks in it would tell git that the conflict is solved
		assert!(matches!(Sandbox::state_in(&repository, "mine"), FileState::Conflicted(_)));
		assert!(Sandbox::state_in(&repository, "other").has_staged());
		assert_eq!(smol::block_on(repository.apply(Action::UnstageAll)), Ok(Done::Quietly));
		assert!(!Sandbox::state_in(&repository, "other").has_staged());
		assert!(matches!(Sandbox::state_in(&repository, "mine"), FileState::Conflicted(_)));
	}

	#[test]
	fn change_test_file_in_conflict_is_staged_also_where_git_can_not_say_where_it_stopped() {
		let sandbox = Sandbox::with_program(concat!(
			"case \"$*\" in *include-root-refs*) [ ! -e ../deaf ] || exit 128;; esac\n",
			"exec git \"$@\"",
		));
		let folder = sandbox.with_two_sides("solved");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "topic"]);
		assert!(!sandbox.run(merge).succeeded());
		fs::write(folder.join("file"), b"solved\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let deaf = sandbox.root().join("deaf");
		fs::write(&deaf, b"").expect("written");
		let stage = Action::Stage(vec![PathBuf::from("file")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["ls-files", "--unmerged"]), "", "it was not staged");
		fs::remove_file(deaf).expect("removed");
		assert!(sandbox.apply(&folder, Action::Undo(None)).is_ok());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn apply_test_undo_waits_for_the_commit_that_is_running() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("waiting", &[("a", b"1\n"), ("b", b"1\n")]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		fs::write(folder.join("b"), b"2\n").expect("the file is written");
		let hook = folder.join(".git/hooks/pre-commit");
		fs::write(&hook, "#!/bin/sh\n/bin/sleep 1\n").expect("the hook is written");
		Sandbox::make_executable(&hook);
		// two windows on one repository are two values that know nothing of each other
		let (repository, other_window) = (sandbox.open(&folder), sandbox.open(&folder));
		for name in ["a", "b"] {
			let staged = smol::block_on(repository.apply(Action::Stage(vec![PathBuf::from(name)])));
			assert_eq!(staged, Ok(Done::Quietly));
		}
		let start = sandbox.snapshot(&folder);
		let commit = repository.apply(Action::Commit(String::from("Both"), SignOff::No, Hooks::Run));
		let undo = async {
			// by now the commit is waiting for its hook
			smol::Timer::after(Duration::from_millis(300)).await;
			other_window.apply(Action::Undo(None)).await
		};
		let (committed, undone) = smol::block_on(future::zip(commit, undo));
		assert!(matches!(committed, Ok(Done::Committed(_))));
		// the undo came second, so it takes back the commit as a whole and nothing out of it
		assert_eq!(undone, Ok(Done::Undone(String::from("Commit \u{201c}Both\u{201d}"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&folder, &["diff", "--name-only", "HEAD", "HEAD@{1}"]), "a\nb");
	}

	#[test]
	fn undo_test_file_outside_a_sparse_checkout_does_not_turn_into_a_deletion() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("sparse", &[("inside", b"1\n"), ("outside", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "outside", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/inside"]);
		// a change of a file that is left out on purpose is staged without the file coming to the disk
		sandbox.git(&folder, &["cherry-pick", "--no-commit", "other"]);
		let repository = sandbox.open(&folder);
		let status = |repository: &Repository| smol::block_on(repository.status()).expect("a status").files;
		let start = (sandbox.snapshot(&folder), status(&repository));
		smol::block_on(repository.unstage(&[Path::new("outside")])).expect("unstaged");
		assert!(smol::block_on(repository.undone()).expect("undone").is_some());
		assert_eq!((sandbox.snapshot(&folder), status(&repository)), start);
	}

	#[test]
	fn apply_test_lock_that_is_a_link_never_empties_the_file_it_points_to() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("planted lock", &[("file", b"1\n")]);
		let precious = sandbox.root().join("precious");
		fs::write(&precious, b"nowhere else\n").expect("the file is written");
		// a repository that came as a folder, in an archive or on a disk, brings its git directory along
		fs::create_dir(folder.join(".git/gooey")).expect("a folder");
		symlink(&precious, folder.join(".git/gooey/lock")).expect("a link");
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		let stage = Action::Stage(vec![PathBuf::from("file")]);
		let answer = smol::block_on(sandbox.open(&folder).apply(stage));
		assert_eq!(fs::read(&precious).expect("readable"), b"nowhere else\n", "{answer:?}");
	}

	#[test]
	fn undo_test_commit_that_was_already_pushed_says_so() {
		let sandbox = Sandbox::new();
		let remote = sandbox.root().join("remote.git");
		fs::create_dir(&remote).expect("a folder");
		sandbox.git(&remote, &["init", "--quiet", "--bare", "--initial-branch=main"]);
		let folder = sandbox.committed("pushed", &[("file", b"1\n")]);
		sandbox.git(&folder, &["remote", "add", "origin", "../remote.git"]);
		sandbox.git(&folder, &["push", "--quiet", "--set-upstream", "origin", "main"]);
		let repository = sandbox.open(&folder);
		let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let answers = [false, true].map(|pushed| {
			fs::write(folder.join("file"), b"2\n").expect("the file is written");
			sandbox.git(&folder, &["add", "--all"]);
			let commit = Action::Commit(String::from("Shared"), SignOff::No, Hooks::Run);
			assert!(matches!(smol::block_on(repository.apply(commit)), Ok(Done::Committed(_))));
			if pushed {
				sandbox.git(&folder, &["push", "--quiet"]);
			}
			let undone = smol::block_on(repository.apply(Action::Undo(None)));
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), first, "{undone:?}");
			undone
		});
		let title = || String::from("Commit \u{201c}Shared\u{201d}");
		assert_eq!(answers, [Ok(Done::Undone(title())), Ok(Done::UndoneHereOnly(title()))]);
	}

	#[test]
	fn undo_test_index_that_git_can_not_read_for_a_moment_leaves_the_entry_as_it_is() {
		// git fails to make a tree of the index while a file says so, as it does when somebody holds a lock
		let sandbox = Sandbox::with_program(
			"case \"$*\" in write-tree*) [ -e ../held ] && { echo 'fatal: locked' >&2; exit 128; };; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("locked");
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		let locked = sandbox.root().join("held");
		fs::write(&locked, b"").expect("written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(&locked).expect("removed");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/main");
	}

	#[test]
	fn undo_test_entry_older_than_two_weeks_is_not_taken_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("too old", &[("a", b"1\n")]);
		fs::write(folder.join("a"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("a")])).expect("staged");
		// the same entry, as if it was made fifteen days ago
		let undo = folder.join(".git/gooey/undo");
		let entry = fs::read_dir(&undo).expect("the journal").next().expect("one entry").expect("readable").path();
		let id =
			entry.file_stem().and_then(|stem| stem.to_str()).and_then(|stem| stem.parse::<u64>().ok()).expect("a number");
		let old = id - 15 * 24 * 60 * 60 * 1_000_000;
		let json = fs::read_to_string(&entry).expect("readable").replace(&format!("\"id\":{id}"), &format!("\"id\":{old}"));
		fs::write(undo.join(format!("{old:020}.json")), json).expect("written");
		fs::remove_file(&entry).expect("removed");
		assert_eq!(smol::block_on(repository.undone()), Ok(None));
		assert_eq!(sandbox.staged(&folder, "a"), b"2\n");
		assert_eq!(fs::read_dir(&undo).expect("the journal").count(), 0);
	}

	#[test]
	fn undo_test_switch_that_was_cut_off_among_its_files_is_not_passed_over_as_if_it_had_done_nothing() {
		// git writes the files first, then the index and at last the branch
		for wrote in ["echo 2 > file", "echo new > added"] {
			let sandbox = Sandbox::with_program(&format!(
				"case \"$*\" in switch*) {wrote}; : > ../dead; exec sleep 20;; esac\nexec git \"$@\""
			));
			let folder = sandbox.with_other_branch("among the files");
			fs::write(folder.join("mine"), "1\n").expect("written");
			sandbox.apply(&folder, Action::StageAll).expect("staged");
			sandbox.cut_off(&folder, Action::Switch(OsString::from("other")));
			let left = sandbox.snapshot(&folder);
			let shown = sandbox.open(&folder).undoable().entries;
			// the button of a report means the action that it reports
			assert_eq!(sandbox.apply(&folder, Action::Undo(Some(shown[1]))), Err(GitError::NotTheLastAction), "{wrote}");
			assert_eq!(
				sandbox.apply(&folder, Action::UndoTo(shown)),
				Err(GitError::UndoInterrupted(String::from("Check out other"))),
				"{wrote}"
			);
			assert_eq!(sandbox.snapshot(&folder), left, "{wrote}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage mine"))), "{wrote}");
		}
	}

	#[test]
	fn undo_test_switch_that_was_cut_off_after_it_wrote_an_ignored_file_is_not_said_to_have_never_happened() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in switch*) echo theirs > made; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("ignored here", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "made", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "made\n");
		let start = sandbox.snapshot(&folder);
		sandbox.cut_off(&folder, Action::Switch(OsString::from("other")));
		// the file that git wrote for the other branch is still there
		assert_ne!(sandbox.snapshot(&folder), start);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoInterrupted(String::from("Check out other")))
		);
	}

	#[test]
	fn undo_test_ignored_file_from_before_does_not_say_that_a_switch_began() {
		let sandbox = Sandbox::with_program("case \"$*\" in switch*) : > ../dead; exec sleep 20;; esac\nexec git \"$@\"");
		let folder = sandbox.with_other_branch("built before");
		Sandbox::ignoring(&folder, "made\n");
		fs::write(folder.join("made"), "mine\n").expect("written");
		sandbox.cut_off(&folder, Action::Switch(OsString::from("other")));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::never_happened("Check out other")));
	}

	#[test]
	fn with_stash_test_stash_that_git_could_not_clear_away_after_is_named_with_the_reason() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("half cleared");
		fs::write(folder.join("file"), "mine\n").expect("written");
		fs::write(folder.join("notes"), "nowhere else\n").expect("written");
		let locked = folder.join("shut");
		fs::create_dir(&locked).expect("a folder");
		fs::write(locked.join("inside"), "mine too\n").expect("written");
		fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("shut");
		let switch = Action::Switch(OsString::from("other"));
		let refused = sandbox.apply(&folder, with_stash(switch, true));
		fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("open");
		assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
		assert!(!folder.join("notes").exists());
		assert!(matches!(&refused, Err(GitError::StashKept { message, .. }) if message == "put aside"), "{refused:?}");
	}

	#[test]
	fn with_stash_test_older_stash_is_not_taken_for_the_changes_after_the_clock_went_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("set back");
		fs::write(folder.join("file"), "older\n").expect("written");
		let save = Action::SaveStash { message: String::from("put aside"), untracked: true, paths: Vec::new() };
		let Ok(Done::Stashed(older)) = sandbox.apply(&folder, save) else {
			panic!("nothing is saved");
		};
		let entry = folder.join(format!(".git/gooey/undo/{older:020}.json"));
		let entry = fs::File::options().write(true).open(entry);
		let later = SystemTime::now() + Duration::from_secs(3600);
		entry.expect("open").set_modified(later).expect("set");
		fs::write(folder.join("file"), "mine\n").expect("written");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "file"]);
		let switch = Action::Switch(OsString::from("other"));
		assert_eq!(sandbox.apply(&folder, with_stash(switch, true)), Err(GitError::CanNotBeSaved(PathBuf::from("file"))));
	}

	#[test]
	fn with_stash_test_stash_that_brings_back_settings_with_a_program_is_named_with_the_question() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("settings");
		let names = "[filter \"planted\"]\n\tclean = cat\n";
		sandbox.commit(&folder, "settings", names);
		sandbox.git(&folder, &["config", "include.path", "../settings"]);
		// mine names no program, so nothing is asked before the change begins
		fs::write(folder.join("settings"), "# mine\n").expect("written");
		let switch = Action::Switch(OsString::from("other"));
		let refused = sandbox.apply(&folder, with_stash(switch, true));
		assert_eq!(fs::read_to_string(folder.join("settings")).expect("readable"), names);
		assert_eq!(sandbox.text(&folder, &["show", "stash@{0}:settings"]), "# mine");
		let Err(GitError::StashKept { message, cause }) = &refused else {
			panic!("{refused:?}");
		};
		assert_eq!(message, "put aside");
		assert!(matches!(**cause, GitError::NamesPrograms(_)), "{cause:?}");
	}

	#[test]
	fn with_stash_test_stash_that_could_not_be_written_down_is_named_and_the_switch_did_not_happen() {
		let sandbox = Sandbox::with_program(
			"git \"$@\"; exit=$?\ncase \"$*\" in *'stash push'*) chmod 500 .git/gooey/undo;; esac\nexit $exit",
		);
		let folder = sandbox.with_other_branch("aside");
		fs::write(folder.join("file"), "mine\n").expect("written");
		let switch = Action::WithStash {
			message: String::from("aside"),
			reapplies: true,
			then: Box::new(Action::Switch(OsString::from("other"))),
		};
		let switched = sandbox.apply(&folder, switch);
		let write = JournalError::Write(ErrorKind::PermissionDenied);
		assert_eq!(
			switched,
			Err(GitError::StashKept { message: String::from("aside"), cause: Box::new(GitError::Journal(write)) })
		);
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/main");
		assert_eq!(sandbox.text(&folder, &["show", "stash@{0}:file"]), "mine");
	}

	#[test]
	fn undo_test_switch_that_stopped_halfway_is_repaired_by_the_undo() {
		// git moves the files to the other branch and stops before it moves the branch
		let sandbox = Sandbox::with_program(
			"case \"$*\" in\nswitch*) git read-tree -m -u HEAD refs/heads/other; exit 1;;\nesac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("halfway");
		let start = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"2\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_bytes_that_git_does_not_see_as_a_change_are_not_written_over_on_the_way_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hidden since");
		fs::write(folder.join(".git/info/attributes"), "* text=auto\n").expect("the rules are written");
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		// a line end that git converts, so the file is no changed file to git
		fs::write(folder.join("file"), b"2\r\n").expect("the file is written");
		let status = Invocation::git(Effect::Reads, &folder, &["status", "--porcelain"]);
		assert_eq!(sandbox.run(status).output, b"");
		let now = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::HiddenInTheWay(PathBuf::from("file"))));
		assert_eq!(sandbox.snapshot(&folder), now);
		// the way back stays open for when the file holds nothing but what git wrote
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
	}

	#[test]
	fn move_files_test_program_that_the_files_of_a_half_step_name_does_not_run_before_i_allowed_it() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let harmless = "[core]\n\tautocrlf = false\n";
		let folder = sandbox.committed(
			"half a step",
			&[(".gitattributes", b"dirty filter=new\n"), ("shared", harmless.as_bytes()), ("dirty", b"1\n")],
		);
		// the other branch has a file of settings that names a program
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		let naming = format!("{harmless}[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		sandbox.commit(&folder, "shared", &naming);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		fs::write(folder.join("dirty"), b"2\n").expect("the file is written");
		// git moves the files and then finds that it can't move the branch
		fs::write(folder.join(".git/HEAD.lock"), b"").expect("the lock is written");
		let stopped = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert!(!ran.exists(), "the program ran");
		assert_eq!(fs::read(folder.join("dirty")).expect("readable"), b"2\n");
		// and nothing else runs it either until i have allowed it
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::NamesPrograms(_))), "{undone:?}");
		assert!(!ran.exists(), "the program ran");
	}

	#[test]
	fn apply_test_staging_every_line_fits_on_the_stack_of_a_background_thread() {
		// the other kinds of change go through the same small stack wherever a test applies them
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("small stack", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"changed\nand more\n").expect("the file is written");
		let shown = |side| Sandbox::shown(&sandbox.open(&folder), side, "file");
		let unstaged = shown(Side::Unstaged);
		let lines = unstaged.changes();
		let done = sandbox.apply(&folder, Action::StageLines(unstaged, lines));
		assert_eq!(done, Ok(Done::Quietly));
		let staged = shown(Side::Staged);
		let lines = staged.changes();
		for action in [
			Action::UnstageLines(staged, lines),
			Action::StageAll,
			Action::UnstageAll,
			Action::Stage(vec![PathBuf::from("file")]),
			Action::Unstage(vec![PathBuf::from("file")]),
		] {
			assert_eq!(sandbox.apply(&folder, action), Ok(Done::Quietly));
		}
	}

	impl Sandbox {
		/// carries an action out, takes it back, looks whether everything is as it was, and carries it out again
		fn there_and_back(&self, folder: &Path, action: Action) {
			let start = self.snapshot(folder);
			let done = self.apply(folder, action.clone());
			assert!(done.is_ok(), "{action:?}: {done:?}");
			let left = self.snapshot(folder);
			let undone = self.apply(folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{action:?}: {undone:?}");
			assert_eq!(self.snapshot(folder), start, "{action:?}");
			let again = self.apply(folder, action.clone());
			assert!(again.is_ok(), "{action:?}: {again:?}");
			// a commit made again can have another time, and with it another hash
			assert_eq!(self.snapshot(folder).files, left.files, "{action:?}");
		}
	}

	#[test]
	fn apply_test_git_that_vanishes_before_or_in_the_middle_of_a_commit_is_said_plainly() {
		// an update of git takes the file away while the app runs
		let script = "[ \"$1\" = commit ] && [ -e \"$0.going\" ] && rm \"$0\"\nexec git \"$@\"";
		let sandbox = Sandbox::with_program(script);
		let program = sandbox.root().join("program");
		let folder = sandbox.committed("vanishing", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		let commit = || Action::Commit(String::from("words"), SignOff::No, Hooks::Run);
		let gone = GitError::Run(RunError::Start(ErrorKind::NotFound));
		let bytes = fs::read(&program).expect("readable");
		let bring_back = || {
			fs::write(&program, &bytes).expect("written");
			Sandbox::make_executable(&program);
		};
		fs::remove_file(&program).expect("removed");
		assert_eq!(sandbox.apply(&folder, commit()), Err(gone.clone()));
		bring_back();
		assert_eq!(sandbox.snapshot(&folder), start);
		// the commit itself is made, and nothing can be asked about it anymore
		fs::write(sandbox.root().join("program.going"), b"").expect("written");
		assert_eq!(sandbox.apply(&folder, commit()), Err(GitError::NotRecorded(Box::new(gone))));
		fs::remove_file(sandbox.root().join("program.going")).expect("removed");
		bring_back();
		assert_eq!(sandbox.text(&folder, &["log", "--format=%s"]), "words\nstart");
		// an undo doesn't guess what such a commit changed, and the next commit is an ordinary one again
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoInterrupted(String::from("Commit \u{201c}words\u{201d}")))
		);
		fs::write(folder.join("file"), b"3\n").expect("written");
		let stage = Action::Stage(vec![PathBuf::from("file")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		sandbox.there_and_back(&folder, commit());
	}

	#[test]
	fn apply_test_every_main_action_and_its_undo_in_a_repository_with_long_hashes() {
		// the git on the search path of the tests, and the one that an app started from the finder gets
		for git in ["git", "/usr/bin/git"] {
			let sandbox = Sandbox::with_git(PathBuf::from(git));
			let folder = sandbox.root().join("long hashes");
			fs::create_dir(&folder).expect("a new folder");
			let init = ["init", "--quiet", "--initial-branch=main"];
			let init = Invocation::git(Effect::Writes, &folder, &init);
			assert!(sandbox.run(init.option("--object-format", "sha256")).succeeded());
			let write = |content: &str| fs::write(folder.join("file"), content).expect("written");
			let content = || fs::read_to_string(folder.join("file")).expect("readable");
			let head = || sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let act = |action| sandbox.there_and_back(&folder, action);
			let branch = |name: &str, checks_out| {
				Action::CreateBranch(NewBranch {
					name: OsString::from(name),
					start: OsString::from("HEAD"),
					tracks: false,
					checks_out,
				})
			};
			let shown = |side| Sandbox::shown(&sandbox.open(&folder), side, "file");
			// the first commit of all, which goes back to a repository without any
			write("one\ntwo\nthree\n");
			act(Action::StageAll);
			act(Action::Commit(String::from("first"), SignOff::No, Hooks::Run));
			let first = head();
			assert_eq!(first.len(), 64);

			write("1\ntwo\n3\n");
			let diff = shown(Side::Unstaged);
			let one = diff.lines(&[(LineKind::Removed, b"one"), (LineKind::Added, b"1")]);
			act(Action::StageLines(diff, one));
			assert_eq!(sandbox.staged(&folder, "file"), b"1\ntwo\nthree\n");
			let diff = shown(Side::Staged);
			let lines = diff.changes();
			act(Action::UnstageLines(diff, lines));
			assert_eq!(sandbox.staged(&folder, "file"), b"one\ntwo\nthree\n");
			let diff = shown(Side::Unstaged);
			let three = diff.lines(&[(LineKind::Removed, b"three"), (LineKind::Added, b"3")]);
			act(Action::DiscardLines(diff, three));
			assert_eq!(content(), "1\ntwo\nthree\n");
			act(Action::Discard(vec![PathBuf::from("file")], Upto::Commit));
			assert_eq!(content(), "one\ntwo\nthree\n");

			act(branch("topic", true));
			write("one\ntwo\nthree\nfour\n");
			act(Action::StageAll);
			act(Action::Commit(String::from("on topic"), SignOff::No, Hooks::Run));
			let last = smol::block_on(sandbox.open(&folder).last_commit()).expect("read");
			let last = last.expect("a commit to amend");
			let words = String::from("on topic, said better");
			act(Action::Amend(words, SignOff::No, Hooks::Run, last));
			let topic = head();
			act(Action::Switch(OsString::from("main")));
			act(Action::CheckOut(OsString::from(&topic)));
			act(Action::Switch(OsString::from("main")));
			fs::write(folder.join("mine"), "mine\n").expect("written");
			act(Action::StageAll);
			act(Action::Commit(String::from("on main"), SignOff::No, Hooks::Run));
			let mine = head();
			let merge = Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded);
			act(merge);
			let merged = head();
			assert_eq!(sandbox.text(&folder, &["show", "--no-patch", "--format=%P"]), format!("{mine} {topic}"));
			act(Action::Revert(OsString::from(&mine), Lands::Committed));
			assert!(!folder.join("mine").exists());
			act(Action::CherryPick(vec![OsString::from(&mine)], Lands::Committed));
			assert!(folder.join("mine").exists());

			for message in [None, Some(String::from("words"))] {
				let name = OsString::from(if message.is_some() { "words" } else { "plain" });
				act(Action::CreateTag(NewTag { name: name.clone(), revision: OsString::from(&merged), message }));
				act(Action::DeleteTag(name));
			}
			act(branch("short-lived", false));
			act(Action::RenameBranch { from: OsString::from("short-lived"), to: OsString::from("renamed") });
			act(Action::DeleteBranch(OsString::from("renamed"), OwnCommits::Keep));

			write("put aside\n");
			act(Action::SaveStash { message: String::from("aside"), untracked: false, paths: Vec::new() });
			let repository = sandbox.open(&folder);
			let stash = smol::block_on(repository.stashes()).expect("stashes").remove(0);
			assert_eq!(stash.commit.len(), 64);
			act(Sandbox::applying(stash.commit.clone()));
			assert_eq!(content(), "put aside\n");
			act(Action::DeleteStash(stash.commit));
			assert_eq!(smol::block_on(repository.stashes()), Ok(Vec::new()));

			// and what only reads
			let history = smol::block_on(repository.history(0, 100)).expect("a history");
			let listed = sandbox.text(&folder, &["rev-list", "--topo-order", "--all"]);
			assert!(history.iter().all(|commit| listed.contains(&commit.hash)));
			assert_eq!(history[0].hash, head());
			assert_eq!(history.last().map(|commit| &commit.hash), Some(&first));
			let blame = smol::block_on(repository.blame(Path::new("file"), Some(OsStr::new(&topic))));
			let blame = blame.expect("a blame");
			let blamed = blame.lines.iter().map(|line| blame.commits[line.commit].hash.as_str()).collect::<Vec<_>>();
			assert_eq!(blamed, [&first, &first, &first, &topic]);
			let trees = smol::block_on(repository.worktrees()).expect("working trees");
			assert_eq!(trees[0].commit, Some(head()));
			let status = smol::block_on(repository.status()).expect("a status");
			let on_main = Head::Branch { branch: OsString::from("main"), commit: head() };
			assert_eq!(status.head, on_main);
		}
	}

	#[test]
	fn apply_test_git_that_vanishes_behind_a_discard_or_a_stash_is_not_said_to_have_done_nothing() {
		let script = "[ \"$1 $2\" = \"$(cat \"$0.going\")\" ] && rm \"$0\"\nexec git \"$@\"";
		let mut denied = Vec::new();
		for last in ["restore --quiet", "stash apply"] {
			let sandbox = Sandbox::with_program(script);
			let going = sandbox.root().join("program.going");
			fs::write(&going, "").expect("written");
			let files: [(&str, &[u8]); 2] = [("file", b"1\n"), ("other", b"1\n")];
			let folder = sandbox.committed("vanishing", &files);
			fs::write(folder.join("file"), b"put aside\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			fs::write(folder.join("other"), b"mine\n").expect("written");
			let content = || ["file", "other"].map(|name| fs::read(folder.join(name)).ok());
			let start = content();
			let action = if last == "stash apply" {
				Sandbox::applying(sandbox.text(&folder, &["rev-parse", "stash@{0}"]))
			} else {
				Action::Discard(vec![PathBuf::from("other")], Upto::Commit)
			};
			fs::write(&going, last).expect("written");
			let outcome = sandbox.apply(&folder, action);
			assert!(!sandbox.root().join("program").exists(), "{last}: {outcome:?}");
			assert_ne!(content(), start, "{last}: git did its work before it was gone");
			// these words mean that nothing was started
			if matches!(outcome, Err(GitError::Run(RunError::Start(_)))) {
				denied.push(last);
			}
		}
		assert_eq!(denied, [""; 0]);
	}

	#[test]
	fn undo_test_branch_named_like_the_commit_that_was_left_is_not_checked_out_instead() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("decoy");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach", "other"]);
		sandbox.commit(&folder, "file", "made without a branch\n");
		let start = sandbox.snapshot(&folder);
		let left = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("main"))), Ok(Done::Quietly));
		let decoy = Invocation::git(Effect::Writes, &folder, &["update-ref"])
			.operand(format!("refs/heads/{left}"))
			.and_then(|decoy| decoy.operand("refs/heads/main"));
		assert!(sandbox.run(decoy.expect("names")).succeeded());
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn change_test_program_that_a_written_file_names_does_not_run_where_the_look_for_it_failed() {
		// the first look at the settings after git wrote the files fails, as when a lock or a full disk is in the
		// way for a moment
		let sandbox = Sandbox::with_program(
			"case \"$*\" in\nrestore*) : > ../restored;;\n'config --show-scope'*) [ ! -e ../restored ] || [ -e ../tried ] || { : > ../tried; echo 'fatal: no' >&2; exit 128; };;\nesac\nexec git \"$@\"",
		);
		let ran = sandbox.root().join("ran");
		let settings = format!("[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		let folder = sandbox.committed(
			"read in",
			&[(".gitattributes", b"other filter=new\n"), ("shared", settings.as_bytes()), ("other", b"1\n")],
		);
		// the settings read a file in that names a program in the commit and none as it is now
		fs::write(folder.join("shared"), b"").expect("the file is written");
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		fs::write(folder.join("other"), b"2\n").expect("the file is written");
		let discarded = sandbox.apply(&folder, Action::Discard(vec![PathBuf::from("shared")], Upto::Commit));
		assert!(sandbox.root().join("tried").exists(), "{discarded:?}");
		assert!(discarded.is_err(), "{discarded:?}");
		assert!(!ran.exists(), "the program ran: {discarded:?}");
	}

	#[test]
	fn go_forward_again_test_what_a_filter_hides_is_not_written_over_after_a_failed_undo() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[filter \"strip\"]\n\tclean = grep -v ^output\n\tsmudge = cat\n");
		let folder =
			sandbox.committed("hidden on the way", &[(".gitattributes", b"notebook filter=strip\n"), ("notebook", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "notebook", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let create = Action::CreateBranch(NewBranch {
			name: OsString::from("topic"),
			start: OsString::from("refs/heads/other"),
			tracks: false,
			checks_out: true,
		});
		assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
		// the notebook gets output, which the filter hides from git, as soon as the undo is back on main
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = main ] || exit 0\nprintf 'output of a long night\\n' >> notebook",
		);
		// another git holds the new branch, so the undo can't delete it
		let lock = folder.join(".git/refs/heads/topic.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(
			fs::read_to_string(folder.join("notebook")).ok(),
			Some(String::from("1\noutput of a long night\n")),
			"{refused:?}"
		);
	}

	#[test]
	fn is_written_by_git_test_hexadecimal_words_of_mine_that_name_no_blob_come_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder =
			sandbox.committed("hexadecimal of mine", &[(".gitattributes", b"file ident\n"), ("file", b"$Id$\n1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "$Id$\n2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// as long as the name that git wrote and made of the same signs, but git never wrote it, because no blob
		// has that name
		let name = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
		let written = fs::read_to_string(folder.join("file")).expect("readable");
		assert!(written.contains(&name), "{written}");
		let mine = "a".repeat(name.len());
		fs::write(folder.join("file"), written.replace(&name, &mine)).expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let action = Action::Switch(OsString::from("other"));
		sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
	}

	#[test]
	fn is_written_by_git_test_name_of_the_blob_of_another_file_comes_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed(
			"name of another file",
			&[(".gitattributes", b"file ident\n"), ("file", b"$Id$\n1\n"), ("another", b"another\n")],
		);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "$Id$\n2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// the repository has a blob of this name, but no commit has it under this file, so git never wrote it here
		let name = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD:another"]);
		let written = fs::read_to_string(folder.join("file")).expect("readable");
		assert!(written.contains(&name), "{written}");
		fs::write(folder.join("file"), written.replace(&name, &mine)).expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let action = Action::Switch(OsString::from("other"));
		sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
	}

	/// two lines of commits apart in `file`, on main, with a change in `beside` and a file that git doesn't track
	fn with_changes(sandbox: &Sandbox, name: &str) -> PathBuf {
		let folder = sandbox.committed(name, &[("file", b"1\n"), ("beside", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("beside"), b"mine\n").expect("written");
		fs::write(folder.join("new"), b"not known to git\n").expect("written");
		folder
	}

	fn with_stash(then: Action, reapplies: bool) -> Action {
		Action::WithStash { message: String::from("put aside"), reapplies, then: Box::new(then) }
	}

	fn stash_names(sandbox: &Sandbox, folder: &Path) -> String {
		sandbox.text(folder, &["stash", "list", "--format=%gs"])
	}

	#[test]
	fn with_stash_test_changes_come_back_after_the_switch_and_one_undo_takes_all_of_it_back() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "back again");
		let start = sandbox.snapshot(&folder);
		let switch = || Action::Switch(OsString::from("other"));
		let done = sandbox.apply(&folder, with_stash(switch(), true));
		assert_eq!(done, Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "other");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"2\n");
		assert_eq!(fs::read(folder.join("beside")).expect("readable"), b"mine\n");
		assert_eq!(stash_names(&sandbox, &folder), "");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(stash_names(&sandbox, &folder), "");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn with_stash_test_without_the_tick_the_stash_stays_with_the_untracked_files_in_it() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "stays");
		let start = sandbox.snapshot(&folder);
		let commit = sandbox.text(&folder, &["rev-parse", "other"]);
		let done = sandbox.apply(&folder, with_stash(Action::CheckOut(OsString::from(&commit)), false));
		// the button of the report takes the check out back, which is the newest step
		let Ok(Done::CheckedOut(entry)) = done else {
			panic!("{done:?}");
		};
		assert_eq!(fs::read(folder.join("beside")).expect("readable"), b"1\n");
		assert!(!folder.join("new").exists());
		assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
		assert_eq!(sandbox.text(&folder, &["show", "stash@{0}^3:new"]), "not known to git");
		for only in [Some(entry), None] {
			let undone = sandbox.apply(&folder, Action::Undo(only));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		}
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	/// main and other, where other has files that git doesn't track on main, as some of what this makes there
	fn with_untracked(sandbox: &Sandbox, name: &str, theirs: &[&str]) -> PathBuf {
		let folder = sandbox.committed(name, &[("file", b"1\n"), ("beside", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		for file in theirs {
			let file = folder.join(file);
			fs::create_dir_all(file.parent().expect("a folder")).expect("made");
			fs::write(file, b"theirs\n").expect("written");
		}
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "."]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=theirs"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		folder
	}

	#[test]
	fn with_stash_test_untracked_file_that_the_other_branch_has_stays_in_the_stash_and_the_switch_stands() {
		let name = "notes with spaces.txt";
		let bytes = b"mine\r\nno end \xff";
		for (reapplies, changes) in [(true, true), (true, false), (false, true), (false, false)] {
			let sandbox = Sandbox::new();
			let folder = with_untracked(&sandbox, "his case", &[name]);
			fs::write(folder.join(name), bytes).expect("written");
			fs::write(folder.join("only mine"), bytes).expect("written");
			if changes {
				fs::write(folder.join("beside"), b"mine\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			let switch = Action::Switch(OsString::from("other"));
			let done = sandbox.apply(&folder, with_stash(switch, reapplies));
			let on_disk = |file: &str| fs::read(folder.join(file)).ok();
			assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "other");
			assert_eq!(on_disk(name).as_deref(), Some(&b"theirs\n"[..]));
			assert_eq!(on_disk("only mine").is_some(), reapplies);
			let is_back = on_disk("beside").as_deref() == Some(b"mine\n");
			assert_eq!(is_back, reapplies && changes);
			// all of it is still in the stash
			assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
			for file in [name, "only mine"] {
				let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "blob"]);
				let kept = kept.operand(format!("stash@{{0}}^3:{file}")).expect("a name");
				assert_eq!(sandbox.run(kept).output, bytes);
			}
			if reapplies {
				assert_eq!(
					done,
					Err(GitError::StashKept {
						message: String::from("put aside"),
						cause: Box::new(GitError::NotAllBack(vec![PathBuf::from(name)])),
					})
				);
				let said = done.map_err(|error| error.to_string()).expect_err("words");
				assert_eq!(
					said,
					"Your changes are saved as the stash \u{201c}put aside\u{201d}. What you asked for is done, but Git couldn't bring \u{201c}notes with spaces.txt\u{201d} back. Nothing is lost: the stash is still in the list and has all of your changes"
				);
			} else {
				assert_eq!(done, Ok(Done::Quietly));
			}
			// with the tick all of it is one change, which one undo takes back
			let steps = ["Check out other", "Stash"];
			for step in steps.into_iter().take(if reapplies { 1 } else { 2 }) {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(undone, Ok(Done::Undone(String::from(step))));
			}
			assert_eq!(sandbox.snapshot(&folder), start, "{reapplies} {changes}");
			assert_eq!(stash_names(&sandbox, &folder), "");
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn with_stash_test_conflict_beside_an_untracked_file_that_stays_never_says_to_delete_the_stash() {
		let sandbox = Sandbox::new();
		let folder = with_untracked(&sandbox, "both", &["new"]);
		fs::write(folder.join("file"), b"mine\n").expect("written");
		fs::write(folder.join("new"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let switch = Action::Switch(OsString::from("other"));
		let Err(refusal) = sandbox.apply(&folder, with_stash(switch, true)) else {
			panic!("nothing was in the way");
		};
		let left = GitError::NotAllBack(vec![PathBuf::from("new")]);
		assert_eq!(*refusal.cause(), left);
		let conflicts = sandbox.text(&folder, &["diff", "--name-only", "--diff-filter=U"]);
		assert_eq!(conflicts, "file");
		assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
		// one undo takes the conflict out again, and the switch and the stash with it
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(stash_names(&sandbox, &folder), "");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn with_stash_test_conflict_beside_a_file_that_git_could_not_write_never_says_to_delete_the_stash() {
		let sandbox = Sandbox::new();
		let folder = with_untracked(&sandbox, "skipped", &[]);
		fs::write(folder.join("file"), b"mine\n").expect("written");
		fs::create_dir(folder.join("kept")).expect("a folder");
		fs::write(folder.join("kept/free"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		// nothing stands where the file was, and nothing may be made in its folder
		Sandbox::with_hook(&folder, "post-checkout", "rm \"$0\"\nmkdir kept\nchmod 555 kept");
		let switch = Action::Switch(OsString::from("other"));
		let Err(refusal) = sandbox.apply(&folder, with_stash(switch, true)) else {
			panic!("the file could be written");
		};
		assert!(!folder.join("kept/free").exists());
		let left = GitError::NotAllBack(vec![PathBuf::from("kept/free")]);
		assert_eq!(*refusal.cause(), left);
		// nothing is in the way of this one
		let said = refusal.to_string();
		assert!(!said.contains("in the way"), "{said}");
		let conflicts = sandbox.text(&folder, &["diff", "--name-only", "--diff-filter=U"]);
		assert_eq!(conflicts, "file");
		assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
		// and once the folder can be written to again, one undo brings everything back
		fs::set_permissions(folder.join("kept"), fs::Permissions::from_mode(0o755)).expect("set");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(stash_names(&sandbox, &folder), "");
	}

	#[test]
	fn with_stash_test_only_untracked_files_go_along_whole_folders_too_and_ignored_ones_stay() {
		for (name, files) in [("one file", &["new"][..]), ("a folder", &["new/a", "new/deep/b c", "new/-dash"])] {
			let sandbox = Sandbox::new();
			let folder = with_untracked(&sandbox, name, &[]);
			Sandbox::ignoring(&folder, "ignored\n");
			for file in files.iter().chain(&["ignored"]) {
				let file = folder.join(file);
				fs::create_dir_all(file.parent().expect("a folder")).expect("made");
				fs::write(&file, b"mine\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			let switch = || Action::Switch(OsString::from("other"));
			let left = |file: &&str| folder.join(file).exists();
			let done = sandbox.apply(&folder, with_stash(switch(), false));
			assert_eq!(done, Ok(Done::Quietly), "{name}");
			assert!(!files.iter().any(&left), "{name}");
			assert!(left(&"ignored"), "{name}");
			for step in ["Check out other", "Stash"] {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(undone, Ok(Done::Undone(String::from(step))), "{name}");
			}
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			let done = sandbox.apply(&folder, with_stash(switch(), true));
			assert_eq!(done, Ok(Done::Quietly), "{name}");
			assert!(files.iter().all(left), "{name}");
			assert_eq!(stash_names(&sandbox, &folder), "", "{name}");
			// with the tick all of it is one change, which one undo takes back
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let whole = Ok(Done::Undone(String::from("Check out other")));
			assert_eq!(undone, whole, "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
		}
	}

	#[test]
	fn with_stash_test_repository_of_its_own_in_an_untracked_folder_stays_where_it_is() {
		for beside in [true, false] {
			let sandbox = Sandbox::new();
			let folder = with_untracked(&sandbox, "outer", &[]);
			let inner = sandbox.committed("inner", &[("theirs", b"1\n")]);
			fs::create_dir(folder.join("new")).expect("made");
			fs::rename(inner, folder.join("new/inner")).expect("moved in");
			fs::write(folder.join("new/inner/mine"), b"mine\n").expect("written");
			if beside {
				fs::write(folder.join("new/file"), b"mine\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			let nested = sandbox.snapshot(&folder.join("new/inner"));
			for reapplies in [false, true] {
				let switch = Action::Switch(OsString::from("other"));
				let done = sandbox.apply(&folder, with_stash(switch, reapplies));
				assert_eq!(done, Ok(Done::Quietly), "{beside} {reapplies}");
				assert_eq!(sandbox.snapshot(&folder.join("new/inner")), nested);
				assert_eq!(folder.join("new/file").exists(), beside && reapplies, "{beside} {reapplies}");
				while sandbox.undoable(&folder) != Ok(None) {
					let undone = sandbox.apply(&folder, Action::Undo(None));
					assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
				}
				assert_eq!(sandbox.snapshot(&folder), start, "{beside} {reapplies}");
				assert_eq!(stash_names(&sandbox, &folder), "");
			}
		}
	}

	#[test]
	fn with_stash_test_files_that_git_wrote_over_are_named_and_come_back() {
		for reapplies in [false, true] {
			let sandbox = Sandbox::new();
			let folder = with_changes(&sandbox, "written over");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.git(&folder, &["checkout", "--quiet", "other"]);
			sandbox.commit(&folder, "env", "theirs\n");
			sandbox.commit(&folder, "notes", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["stash", "pop", "--quiet"]);
			fs::write(folder.join(".git/info/exclude"), "env\nnotes\n").expect("written");
			for mine in ["env", "notes"] {
				fs::write(folder.join(mine), b"nowhere else\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			let switch = Action::Switch(OsString::from("other"));
			let switched = sandbox.apply(&folder, with_stash(switch, reapplies));
			let Ok(done @ Done::WroteOver { entry, .. }) = &switched else {
				panic!("{switched:?}");
			};
			let said = done.to_string();
			assert!(said.contains("\u{201c}env\u{201d} and \u{201c}notes\u{201d}"), "{said}");
			assert!(said.ends_with("Undo brings the old content back"), "{said}");
			// the button takes the switch back, and with it the stash where that was part of it
			assert!(entry.is_some(), "{done:?}");
			let steps = if reapplies { 1 } else { 2 };
			let first = entry.iter().copied().map(Some);
			for only in first.chain([None; 4]).take(steps) {
				let undone = sandbox.apply(&folder, Action::Undo(only));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			}
			assert_eq!(sandbox.snapshot(&folder), start, "{reapplies}");
			assert_eq!(stash_names(&sandbox, &folder), "");
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn with_stash_test_conflict_on_the_way_back_stays_as_git_leaves_it_and_keeps_the_stash() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "conflict");
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, with_stash(Action::Switch(OsString::from("other")), true));
		let Err(GitError::StashKept { message, cause }) = &stopped else {
			panic!("{stopped:?}");
		};
		assert_eq!(message, "put aside");
		assert_eq!(**cause, GitError::BackInConflict);
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "other");
		let conflicts = sandbox.text(&folder, &["diff", "--name-only", "--diff-filter=U"]);
		assert_eq!(conflicts, "file");
		assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
		// one undo takes the conflict out again, and the switch and the stash with it
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(stash_names(&sandbox, &folder), "");
	}

	#[test]
	fn with_stash_test_changes_come_back_also_where_only_the_hook_failed_after_the_switch() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "hook afterwards");
		let start = sandbox.snapshot(&folder);
		Sandbox::with_hook(&folder, "post-checkout", "echo no luck; exit 1");
		let switch = Action::Switch(OsString::from("other"));
		let done = sandbox.apply(&folder, with_stash(switch, true));
		assert!(matches!(done, Err(GitError::HookFailedAfterwards(_))), "{done:?}");
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "other");
		assert_eq!(fs::read(folder.join("beside")).expect("readable"), b"mine\n");
		assert_eq!(stash_names(&sandbox, &folder), "");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn with_stash_test_step_that_fails_leaves_the_stash_and_names_it_and_the_reason() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "refused");
		// git checks no branch out in two places
		sandbox.linked_tree(&folder, "elsewhere", "other");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, with_stash(Action::Switch(OsString::from("other")), true));
		let Err(error) = refused else {
			panic!("{refused:?}");
		};
		assert!(error.is_from_git(), "{error:?}");
		let said = error.to_string();
		assert!(said.starts_with("Your changes are saved as the stash \u{201c}put aside\u{201d}. fatal: "), "{said}");
		assert!(said.contains("elsewhere"), "{said}");
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
		assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
		assert!(!folder.join("new").exists());
		// and the next undo brings the changes back
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn with_stash_test_nothing_moves_where_the_changes_could_not_be_put_aside() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "not saved");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "file"]);
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, with_stash(Action::Switch(OsString::from("other")), false));
		assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("file"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(stash_names(&sandbox, &folder), "");
	}

	#[test]
	fn with_stash_test_pull_brings_the_commits_and_leaves_the_stash() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("pulled");
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let pulled = sandbox.apply(&folder, with_stash(Action::Pull(PullFrom::default()), false));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
		assert_eq!(stash_names(&sandbox, &folder), "On main: put aside");
	}

	#[test]
	fn stopped_test_stash_is_named_only_where_the_change_got_to_make_it() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "stopped");
		let repository = sandbox.open(&folder);
		let before = || smol::block_on(repository.stashes()).expect("a list");
		let stopped = |before: Option<Vec<Stash>>| {
			let aside = before.map(|before| (String::from("put aside"), before));
			smol::block_on(repository.stopped(aside))
		};
		let push = |message: &str| {
			let push = Invocation::git(Effect::Writes, &folder, &["stash", "push", "--quiet"]);
			assert!(sandbox.run(push.option("--message", message)).succeeded());
		};
		assert_eq!(stopped(None), GitError::Stopped);
		assert_eq!(stopped(Some(before())), GitError::Stopped);
		// an older stash that only ends with the words, and one that has exactly these, hold other changes
		for (older, change) in [("not put aside", "older\n"), ("put aside", "old\n")] {
			fs::write(folder.join("beside"), change).expect("written");
			push(older);
			fs::write(folder.join("beside"), b"mine\n").expect("written");
			assert_eq!(stopped(Some(before())), GitError::Stopped, "{older}");
		}
		let older = before();
		push("put aside");
		assert_eq!(
			stopped(Some(older.clone())),
			GitError::StashKept { message: String::from("put aside"), cause: Box::new(GitError::Stopped) }
		);
		assert_eq!(stopped(None), GitError::Stopped);
		// the changes came back before the stop, and with them the stash went, or an older one went elsewhere
		sandbox.git(&folder, &["stash", "pop", "--quiet"]);
		assert_eq!(stopped(Some(older.clone())), GitError::Stopped);
		sandbox.git(&folder, &["stash", "drop", "--quiet"]);
		assert_eq!(stopped(Some(older)), GitError::Stopped);
	}

	#[test]
	fn moves_changes_test_asked_only_before_the_files_move_and_also_for_an_untracked_file() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "moves");
		sandbox.git(&folder, &["branch", "same"]);
		// a tag of the same name on something that is no commit does not hide the branch
		sandbox.git(&folder, &["tag", "other", "main:file"]);
		let repository = sandbox.open(&folder);
		let word = |text: &str| OsString::from(text);
		let create = |start: &str, checks_out: bool| {
			Action::CreateBranch(NewBranch { name: word("topic"), start: word(start), tracks: false, checks_out })
		};
		let moving = [
			Action::Switch(word("other")),
			Action::CheckOut(word("other")),
			Action::CheckOutRevision(word("other")),
			Action::Pull(PullFrom::default()),
			create("refs/heads/other", true),
		];
		let staying = [
			// a branch at the commit that is checked out carries everything along
			create("refs/heads/same", true),
			create("refs/heads/other", false),
			// a typing mistake is refused at once
			create("no such branch", true),
			Action::CheckOutRevision(word("no such branch")),
			Action::Fetch(FetchFrom::default()),
			Action::Push(PushTo::main()),
			Action::StageAll,
			with_stash(Action::Pull(PullFrom::default()), false),
		];
		let asks = |action: &Action| smol::block_on(repository.moves_changes(action));
		let ways: [fn(&Path); 3] = [
			|_| {},
			|folder| fs::write(folder.join("beside"), b"1\n").expect("written"),
			|folder| fs::remove_file(folder.join("new")).expect("removed"),
		];
		// a changed and an untracked file, the untracked one alone, and nothing at all
		for (change, has_changes) in ways.into_iter().zip([true, true, false]) {
			change(&folder);
			for action in &moving {
				assert_eq!(asks(action), Ok(has_changes), "{action:?}");
			}
			for action in &staying {
				assert_eq!(asks(action), Ok(false), "{action:?}");
			}
		}
	}

	#[test]
	fn moves_changes_test_program_that_nobody_allowed_is_not_run_to_look_for_changes() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "program");
		fs::write(folder.join(".gitattributes"), "* filter=new\n").expect("written");
		sandbox.git(&folder, &["config", "filter.new.clean", "touch ../ran; cat"]);
		let asked = smol::block_on(sandbox.open(&folder).moves_changes(&Action::Switch(OsString::from("other"))));
		assert!(matches!(asked, Err(GitError::NamesPrograms(_))), "{asked:?}");
		assert!(!sandbox.root().join("ran").exists());
	}

	#[test]
	fn with_stash_test_first_pull_beside_a_file_that_git_does_not_track_goes_ahead() {
		let sandbox = Sandbox::new();
		let (full, _) = sandbox.with_remote("full");
		let folder = sandbox.repository("empty");
		for setting in [
			["config", "remote.origin.url", "../full.git"],
			["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"],
			["config", "branch.main.remote", "origin"],
			["config", "branch.main.merge", "refs/heads/main"],
		] {
			sandbox.git(&folder, &setting);
		}
		fs::write(folder.join("notes"), "mine\n").expect("written");
		// the question comes up here, and there is nothing to put aside, as beside any other commit
		let pull = Action::Pull(PullFrom::default());
		let asks = smol::block_on(sandbox.open(&folder).moves_changes(&pull));
		assert_eq!(asks, Ok(true));
		let pulled = sandbox.apply(&folder, with_stash(pull, false));
		assert_eq!(pulled, Ok(Done::PulledFirst));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), sandbox.text(&full, &["rev-parse", "HEAD"]));
		assert_eq!(fs::read(folder.join("notes")).expect("readable"), b"mine\n");
	}

	#[test]
	fn with_stash_test_staged_file_before_the_first_commit_is_refused_in_the_words_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("empty");
		fs::write(folder.join("staged"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "staged"]);
		let start = sandbox.snapshot(&folder);
		let pull = Action::Pull(PullFrom::default());
		let refused = sandbox.apply(&folder, with_stash(pull, false));
		let words = refused.map_err(|refusal| refusal.to_string());
		assert_eq!(words, Err(String::from("You do not have the initial commit yet")));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn with_stash_test_revision_means_what_it_meant_before_the_stash() {
		let create = |start: &str| {
			Action::CreateBranch(NewBranch {
				name: OsString::from("topic"),
				start: OsString::from(start),
				tracks: false,
				checks_out: true,
			})
		};
		// the stash that is made on the way is the newest one, and it moves what was checked out before by a line
		for word in ["stash@{0}", "HEAD@{1}"] {
			for then in [Action::CheckOutRevision(OsString::from(word)), create(word)] {
				let sandbox = Sandbox::new();
				let folder = with_changes(&sandbox, "words");
				sandbox.git(&folder, &["stash", "push", "--quiet"]);
				sandbox.git(&folder, &["checkout", "--quiet", "other"]);
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				fs::write(folder.join("beside"), b"mine again\n").expect("written");
				let meant = Invocation::git(Effect::Reads, &folder, &["rev-parse", "--verify"]);
				let meant = sandbox.run(meant.operand(word).expect("a word")).output;
				let done = sandbox.apply(&folder, with_stash(then.clone(), false));
				assert!(done.is_ok(), "{then:?}: {done:?}");
				assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]).as_bytes(), meant.trim_ascii_end(), "{then:?}");
			}
		}
	}

	#[test]
	fn with_stash_test_stash_that_is_gone_is_not_named_as_kept() {
		// once the changes are back, nothing can be written down anymore
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' stash pop '*) git \"$@\"; status=$?; chmod a-w .git/gooey/undo; exit $status;; esac\nexec git \"$@\"",
		);
		let folder = with_changes(&sandbox, "gone");
		let switch = Action::Switch(OsString::from("other"));
		let done = sandbox.apply(&folder, with_stash(switch, true));
		fs::set_permissions(folder.join(".git/gooey/undo"), fs::Permissions::from_mode(0o700)).expect("writable again");
		assert_eq!(stash_names(&sandbox, &folder), "");
		assert_eq!(fs::read(folder.join("beside")).expect("readable"), b"mine\n");
		assert!(matches!(done, Err(GitError::NotRecorded(_))), "{done:?}");
	}

	#[test]
	fn with_stash_test_without_the_tick_the_list_is_not_read_once_more() {
		let sandbox = Sandbox::new();
		let looks = || {
			let entries = sandbox.entries().into_iter();
			entries.filter(|entry| entry.command.contains(" stash list ")).count()
		};
		let switch = Action::Switch(OsString::from("other"));
		let save = Action::SaveStash { message: String::from("put aside"), untracked: false, paths: Vec::new() };
		let alone = with_changes(&sandbox, "alone");
		assert!(sandbox.apply(&alone, save).is_ok());
		let needed = looks();
		assert!(needed > 0);
		let folder = with_changes(&sandbox, "then switched");
		assert_eq!(sandbox.apply(&folder, with_stash(switch, false)), Ok(Done::Quietly));
		assert_eq!(looks(), 2 * needed);
	}

	#[test]
	fn with_stash_test_action_that_had_nothing_to_do_gives_the_change_its_name_all_the_same() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("nothing new");
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		for (then, title) in [
			(Action::Pull(PullFrom::default()), String::from("Pull")),
			(Action::Switch(OsString::from("main")), String::from("Check out main")),
		] {
			fs::write(folder.join("file"), b"mine\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let done = sandbox.apply(&folder, with_stash(then, true));
			assert_eq!(done, Ok(Done::Quietly), "{title}");
			assert_eq!(sandbox.snapshot(&folder), start, "{title}");
			let past = sandbox.open(&folder).past().expect("readable");
			assert_eq!(past.len(), 1, "{past:?}");
			assert_eq!(past[0].title, title);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title.clone())));
			assert_eq!(sandbox.snapshot(&folder), start, "{title}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{title}");
		}
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.git(&folder, &["tag", "v1"]);
		// typed, and as the sidebar names a tag
		for check_out in
			[Action::CheckOutRevision(OsString::from("main~0")), Action::CheckOut(OsString::from("refs/tags/v1"))]
		{
			let said = format!("{check_out:?}");
			fs::write(folder.join("file"), b"mine\n").expect("written");
			let done = sandbox.apply(&folder, with_stash(check_out, true));
			assert_eq!(done, Ok(Done::Quietly), "{said}");
			assert_eq!(sandbox.open(&folder).undoable().title, format!("Check out {}", &head[..8]), "{said}");
		}
	}

	#[test]
	fn undo_test_button_of_an_older_action_leaves_a_pattern_entry_alone() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "older button");
		let discard = Action::Discard(vec![PathBuf::from("beside")], Upto::Commit);
		let Ok(Done::Discarded(older)) = sandbox.apply(&folder, discard) else {
			panic!("nothing was discarded");
		};
		let ignore = Action::Ignore(NewPattern::File(PathBuf::from("new")), PatternFile::Gitignore);
		let ignored = sandbox.apply(&folder, ignore);
		assert!(ignored.is_ok(), "{ignored:?}");
		let entries = sandbox.open(&folder).undoable().entries;
		fs::remove_file(folder.join(".gitignore")).expect("removed");
		fs::create_dir(folder.join(".gitignore")).expect("a folder");
		assert_eq!(sandbox.apply(&folder, Action::Undo(Some(older))), Err(GitError::NotTheLastAction));
		assert_eq!(sandbox.open(&folder).undoable().entries, entries);
	}

	#[test]
	fn undo_test_applied_stash_that_an_older_version_wrote_down_like_a_discard() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "older version");
		let start = sandbox.snapshot(&folder);
		let stage = Action::Stage(vec![PathBuf::from("beside")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		let staged = sandbox.snapshot(&folder);
		let discard = Action::Discard(vec![PathBuf::from("beside")], Upto::Commit);
		let Ok(Done::Discarded(id)) = sandbox.apply(&folder, discard) else {
			panic!("nothing was discarded");
		};
		// the same two states under the other kind, which is what builds before 2026-12-27 wrote
		let entry = folder.join(format!(".git/gooey/undo/{id:020}.json"));
		let written = fs::read_to_string(&entry).expect("readable");
		assert!(written.contains("\"kind\":\"discarded\""), "{written}");
		let older = written.replace("\"kind\":\"discarded\"", "\"kind\":\"applied\"");
		fs::write(&entry, older).expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in beside"))));
		assert_eq!(sandbox.snapshot(&folder), staged);
		assert!(sandbox.apply(&folder, Action::Undo(None)).is_ok());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn with_stash_test_every_untracked_file_that_did_not_come_back_is_named() {
		let sandbox = Sandbox::new();
		// the other branch has a file where mine has a folder
		let folder = with_untracked(&sandbox, "all of them", &["notes"]);
		fs::create_dir(folder.join("notes")).expect("made");
		let mine = ["notes/today", "todo"];
		for file in mine {
			fs::write(folder.join(file), b"mine\n").expect("written");
		}
		let switch = Action::Switch(OsString::from("other"));
		let done = sandbox.apply(&folder, with_stash(switch, true));
		let Err(refusal) = done else {
			panic!("nothing was in the way: {done:?}");
		};
		let GitError::NotAllBack(named) = refusal.cause() else {
			panic!("{refusal:?}");
		};
		// git gives up at the first file of the two, and the other one is not in the folder either
		for file in mine {
			let is_back = fs::read(folder.join(file)).is_ok_and(|bytes| bytes == b"mine\n");
			let is_named = named.contains(&PathBuf::from(file));
			assert!(is_back || is_named, "{file} is gone without a word, said: {refusal}");
		}
	}

	impl Sandbox {
		/// what is in a repository, as far as an undo can have a say in it
		fn facts(&self, folder: &Path) -> (Snapshot, [String; 4]) {
			let texts = [
				&["for-each-ref", "--exclude=refs/gooey"][..],
				&["stash", "list", "--format=%H %gs"],
				&["worktree", "list", "--porcelain"],
				&["config", "--list", "--local"],
			];
			// settings that come back stand in another order than before
			let sorted = |options| {
				let text = self.text(folder, options);
				let mut lines = text.lines().collect::<Vec<_>>();
				lines.sort_unstable();
				lines.join("\n")
			};
			(self.snapshot(folder), texts.map(sorted))
		}

		/// does something, takes it back, has the app die before the entry of that went, and asks for the undo again
		fn dies_at_the_end_of_the_undo(&self, folder: &Path, action: Action) {
			let said = format!("{action:?}");
			let (start, older) = (self.facts(folder), self.undoable(folder));
			assert!(older.as_ref().is_ok_and(Option::is_some), "{said}");
			let journal = Journal::new(&folder.join(".git"));
			let known = journal.ids().expect("a list");
			let done = self.apply(folder, action);
			assert!(done.is_ok(), "{said}: {done:?}");
			let mut steps = journal.ids().expect("a list");
			steps.retain(|id| !known.contains(id));
			let undone = self.apply(folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{said}: {undone:?}");
			assert_eq!(self.facts(folder), start, "{said}");
			// the entry of the first step is the last one that goes
			journal.revive(*steps.last().expect("an entry"));
			let again = self.apply(folder, Action::Undo(None));
			assert_eq!(self.facts(folder), start, "{said}: {again:?}");
			assert!(matches!(again, Ok(Done::Undone(_))), "{said}: {again:?}");
			assert_eq!(self.undoable(folder), older, "{said}");
		}
	}

	#[test]
	fn undo_test_undo_that_had_worked_when_the_app_died_counts_and_takes_nothing_older_back() {
		let sandbox = Sandbox::with_trash();
		let (folder, elsewhere) = sandbox.with_remote("died");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:gone"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", ":gone"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "there", "there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "here", "here\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "beside"]);
		sandbox.commit(&folder, "more", "more\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let tag = |name: &str| {
			Action::CreateTag(NewTag { name: OsString::from(name), revision: OsString::from("HEAD"), message: None })
		};
		sandbox.apply(&folder, tag("older")).expect("a tag");
		let branch = |checks_out| {
			Action::CreateBranch(NewBranch {
				name: OsString::from("new"),
				start: OsString::from("refs/heads/other"),
				tracks: false,
				checks_out,
			})
		};
		let other = || OsString::from("other");
		let reset = |keeps_changes| Action::Reset { to: OsString::from("HEAD~1"), keeps_changes, asked: Risk::Main };
		let tree = |branch| Action::CreateWorktree(NewWorktree { folder: sandbox.root().join("tree"), branch });
		sandbox.git(&folder, &["branch", "linked"]);
		let linked = sandbox.linked_tree(&folder, "linked", "linked");
		let stake = smol::block_on(sandbox.open(&folder).at_stake(&linked));
		let stake = stake.expect("a stake");
		for clean in [
			tag("new"),
			Action::DeleteTag(OsString::from("older")),
			Action::Switch(other()),
			Action::CheckOut(OsString::from("HEAD~1")),
			branch(true),
			branch(false),
			Action::RenameBranch { from: other(), to: OsString::from("renamed") },
			Action::DeleteBranch(other(), OwnCommits::GiveUp),
			Action::Track { branch: OsString::from("main"), followed: None },
			Action::Fetch(FetchFrom { remote: None, prunes: true }),
			Action::Merge(OsString::from("refs/heads/other"), MergeCommit::WhenNeeded),
			Action::CherryPick(vec![other()], Lands::Committed),
			Action::CherryPick(vec![other()], Lands::Staged),
			Action::Revert(OsString::from("HEAD"), Lands::Committed),
			Action::Rebase(OsString::from("refs/heads/other"), Risk::Main),
			reset(true),
			reset(false),
			tree(TreeBranch::Existing(other())),
			tree(TreeBranch::New { name: OsString::from("new"), start: OsString::from("refs/heads/other"), tracks: false }),
			Action::RemoveWorktree(linked, stake),
			Action::AddRemote { name: OsString::from("new"), address: OsString::from("/nowhere") },
			Action::RenameRemote { from: OsString::from("origin"), to: OsString::from("renamed") },
			Action::RemoveRemote(OsString::from("origin")),
		] {
			sandbox.dies_at_the_end_of_the_undo(&folder, clean);
		}
		fs::write(folder.join("file"), b"changed\n").expect("written");
		fs::write(folder.join("here"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "here"]);
		fs::write(folder.join("new"), b"new\n").expect("written");
		let save = |paths: Vec<PathBuf>| Action::SaveStash { message: String::from("aside"), untracked: true, paths };
		let here = || vec![PathBuf::from("here")];
		for changed in [
			Action::Stage(vec![PathBuf::from("new")]),
			Action::Unstage(here()),
			Action::Commit(String::from("mine"), SignOff::No, Hooks::Run),
			Action::Amend(
				String::from("mine"),
				SignOff::No,
				Hooks::Run,
				smol::block_on(sandbox.open(&folder).last_commit()).expect("read").expect("a commit"),
			),
			Action::Discard(here(), Upto::Commit),
			Action::Discard(vec![PathBuf::from("file")], Upto::Index),
			Action::Trash(vec![PathBuf::from("new")]),
			save(Vec::new()),
			save(here()),
			Action::WithStash {
				message: String::from("aside"),
				reapplies: true,
				then: Box::new(Action::Switch(OsString::from("beside"))),
			},
			Action::Ignore(NewPattern::File(PathBuf::from("new")), PatternFile::Exclude),
		] {
			sandbox.dies_at_the_end_of_the_undo(&folder, changed);
		}
		sandbox.apply(&folder, save(Vec::new())).expect("a stash");
		let stash = || sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		for with_a_stash in
			[Action::ApplyStash { stash: stash(), staged: true, delete: true }, Action::DeleteStash(stash())]
		{
			sandbox.dies_at_the_end_of_the_undo(&folder, with_a_stash);
		}
	}

	#[test]
	fn undo_test_undo_that_gave_an_ignored_file_back_when_the_app_died_takes_nothing_older_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ignored", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "secrets.env", "committed there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "secrets.env\n");
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("written");
		sandbox.git(&folder, &["tag", "older"]);
		let older = Action::DeleteTag(OsString::from("older"));
		sandbox.apply(&folder, older).expect("deleted");
		let other = OsString::from("refs/heads/other");
		for action in [
			Action::Merge(other.clone(), MergeCommit::WhenNeeded),
			Action::Merge(other.clone(), MergeCommit::Always),
			Action::Merge(other.clone(), MergeCommit::Never),
			Action::Rebase(other.clone(), Risk::Main),
			Action::Switch(OsString::from("other")),
			Action::CherryPick(vec![other], Lands::Staged),
		] {
			sandbox.dies_at_the_end_of_the_undo(&folder, action);
		}
	}

	#[test]
	fn undo_test_undo_that_had_worked_when_the_app_died_counts_where_an_accent_is_two_signs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_accents("branches");
		sandbox.git(&folder, &["tag", "older"]);
		let older = || Action::DeleteTag(OsString::from("older"));
		sandbox.apply(&folder, older()).expect("deleted");
		let mine = || OsString::from("cafe\u{301}");
		let whole = || OsString::from("refs/heads/cafe\u{301}");
		for action in [
			Action::DeleteBranch(mine(), OwnCommits::GiveUp),
			Action::RenameBranch { from: mine(), to: OsString::from("renamed") },
			Action::Track { branch: mine(), followed: None },
			Action::Switch(mine()),
			Action::Merge(whole(), MergeCommit::WhenNeeded),
			Action::Merge(whole(), MergeCommit::Always),
		] {
			sandbox.dies_at_the_end_of_the_undo(&folder, action);
		}
		let folder = sandbox.with_accent_in_a_name("files", b"*.txt text=auto\n");
		let file = "cafe\u{301}.txt";
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "false"]);
		fs::write(folder.join(file), b"theirs\n").expect("written");
		fs::write(folder.join("neu\u{308}"), b"theirs\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=theirs"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		sandbox.git(&folder, &["tag", "older"]);
		sandbox.apply(&folder, older()).expect("deleted");
		let other = || OsString::from("refs/heads/other");
		for clean in [
			Action::Switch(OsString::from("other")),
			Action::Merge(other(), MergeCommit::Always),
			Action::CherryPick(vec![other()], Lands::Staged),
		] {
			sandbox.dies_at_the_end_of_the_undo(&folder, clean);
		}
		fs::write(folder.join(file), b"mine\r\n").expect("written");
		for changed in
			[Sandbox::discard(&[file], Upto::Commit), Sandbox::save("", false), Action::Stage(vec![PathBuf::from(file)])]
		{
			sandbox.dies_at_the_end_of_the_undo(&folder, changed);
		}
	}

	#[test]
	fn undo_test_undo_of_a_save_with_a_submodule_passed_over_that_had_worked_when_the_app_died_counts() {
		// before 2.98 git leaves such a submodule out of what it stages again
		for git in ["git", "/usr/bin/git"] {
			let sandbox = Sandbox::with_git(PathBuf::from(git));
			let folder = sandbox.holding_a_submodule("passed over");
			sandbox.commit(&folder.join("inner"), "file", "newer\n");
			fs::write(folder.join("beside"), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["config", "submodule.inner.ignore", "all"]);
			sandbox.git(&folder, &["tag", "older"]);
			let older = Action::DeleteTag(OsString::from("older"));
			sandbox.apply(&folder, older).expect("deleted");
			sandbox.dies_at_the_end_of_the_undo(&folder, Sandbox::save("", false));
		}
	}

	#[test]
	fn undo_test_undo_of_a_submodule_and_an_identity_that_had_worked_when_the_app_died_counts() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("died");
		let inner = || PathBuf::from("inner");
		sandbox.git(&folder, &["submodule", "--quiet", "deinit", "--all"]);
		sandbox.git(&folder, &["tag", "older"]);
		let older = Action::DeleteTag(OsString::from("older"));
		sandbox.apply(&folder, older).expect("deleted");
		sandbox.dies_at_the_end_of_the_undo(&folder, Action::InitializeSubmodule(inner()));
		for action in [Action::InitializeSubmodule(inner()), Action::UpdateSubmodule(inner())] {
			sandbox.apply(&folder, action).expect("done");
		}
		sandbox.commit(&folder.join("inner"), "file", "mine\n");
		let checkout = || sandbox.snapshot(&folder.join("inner"));
		let start = checkout();
		sandbox.dies_at_the_end_of_the_undo(&folder, Action::UpdateSubmodule(inner()));
		assert_eq!(checkout(), start);
		let identity =
			Identity { name: String::from("Work"), email: String::from("work@example.invalid"), signing_key: None };
		let setup = smol::block_on(sandbox.open(&folder).identity_setup(Some(&identity)));
		let configure = Action::Configure(setup.expect("a setup"));
		sandbox.dies_at_the_end_of_the_undo(&folder, configure);
	}

	#[test]
	fn undo_test_branch_that_i_left_in_a_terminal_is_not_taken_for_the_rest_of_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("left");
		let new = Action::CreateBranch(NewBranch {
			name: OsString::from("new"),
			start: OsString::from("refs/heads/other"),
			tracks: false,
			checks_out: true,
		});
		sandbox.apply(&folder, new).expect("a branch");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let start = sandbox.facts(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Create branch new"))));
		assert_eq!(sandbox.facts(&folder), start);
	}

	#[test]
	fn undo_test_commit_that_a_reset_in_a_terminal_took_out_of_the_index_never_counts_as_undone() {
		let sandbox = Sandbox::new();
		let message = || String::from("mine");
		for amends in [false, true] {
			for way in ["--hard", "--mixed"] {
				let name = format!("{way} {amends}");
				let folder = sandbox.committed(&name, &[("file", b"1\n")]);
				fs::write(folder.join("file"), b"mine\n").expect("written");
				sandbox.git(&folder, &["add", "file"]);
				let last = smol::block_on(sandbox.open(&folder).last_commit());
				let last = last.expect("read").expect("a commit");
				let commit = match amends {
					true => Action::Amend(message(), SignOff::No, Hooks::Run, last),
					false => Action::Commit(message(), SignOff::No, Hooks::Run),
				};
				sandbox.apply(&folder, commit).expect("a commit");
				sandbox.git(&folder, &["reset", "--quiet", way, "HEAD@{1}"]);
				let start = sandbox.facts(&folder);
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Err(GitError::UndoStale(_))), "{name}: {undone:?}");
				assert_eq!(sandbox.facts(&folder), start, "{name}");
			}
		}
	}

	#[test]
	fn undo_test_files_that_a_reset_in_a_terminal_left_as_the_action_wrote_them_never_count_as_undone() {
		let sandbox = Sandbox::new();
		let other = || OsString::from("refs/heads/other");
		// the other branch changes a file in one case, and has a new one in the other
		for file in ["file", "new"] {
			for (name, action) in [
				("merge", Action::Merge(other(), MergeCommit::Always)),
				("forward", Action::Merge(other(), MergeCommit::WhenNeeded)),
				("pick", Action::CherryPick(vec![other()], Lands::Committed)),
				("staged", Action::CherryPick(vec![other()], Lands::Staged)),
				("reset", Action::Reset { to: other(), keeps_changes: false, asked: Risk::Main }),
			] {
				let name = format!("{name} {file}");
				let folder = sandbox.committed(&name, &[("file", b"1\n")]);
				sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
				sandbox.commit(&folder, file, "2\n");
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				sandbox.git(&folder, &["tag", "before"]);
				let done = sandbox.apply(&folder, action);
				assert!(done.is_ok(), "{name}: {done:?}");
				sandbox.git(&folder, &["reset", "--quiet", "before"]);
				let start = sandbox.facts(&folder);
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Err(GitError::UndoStale(_))), "{name}: {undone:?}");
				assert_eq!(sandbox.facts(&folder), start, "{name}");
			}
		}
	}

	#[test]
	fn undo_test_submodule_whose_files_a_reset_in_a_terminal_left_never_counts_as_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("left");
		let inner = folder.join("inner");
		sandbox.git(&inner, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&inner, "file", "mine\n");
		sandbox.git(&inner, &["tag", "before"]);
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		sandbox.apply(&folder, update).expect("updated");
		sandbox.git(&inner, &["reset", "--quiet", "before"]);
		let start = sandbox.snapshot(&inner);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn undo_test_removed_working_tree_that_git_lists_again_without_its_files_never_counts_as_undone() {
		// where the app dies between the two commands of its own undo, and a folder that is gone once more
		for is_there in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("again");
			let tree = sandbox.linked_tree(&folder, "linked", "other");
			let stake = smol::block_on(sandbox.open(&folder).at_stake(&tree));
			let remove = Action::RemoveWorktree(tree.clone(), stake.expect("a stake"));
			sandbox.apply(&folder, remove).expect("removed");
			let add = ["worktree", "add", "--quiet", "--no-checkout", "../linked", "other"];
			sandbox.git(&folder, &add);
			if !is_there {
				fs::remove_dir_all(&tree).expect("removed");
			}
			let start = sandbox.facts(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::UndoStale(_))), "{is_there}: {undone:?}");
			assert_eq!(sandbox.facts(&folder), start, "{is_there}");
		}
	}

	#[test]
	fn undo_test_save_whose_stash_was_dropped_in_a_terminal_never_counts_as_undone() {
		let sandbox = Sandbox::new();
		for (name, prepare) in [
			("edited", &["checkout", "HEAD~1", "--", "file"][..]),
			("deleted", &["ls-files"]),
			("staged as gone", &["rm", "--quiet", "--cached", "beside"]),
		] {
			let folder = sandbox.committed(name, &[("file", b"1\n"), ("beside", b"1\n")]);
			sandbox.commit(&folder, "file", "2\n");
			sandbox.git(&folder, prepare);
			if name == "deleted" {
				fs::remove_file(folder.join("file")).expect("removed");
			}
			let save = Action::SaveStash { message: String::from("aside"), untracked: false, paths: Vec::new() };
			sandbox.apply(&folder, save).expect("a stash");
			sandbox.git(&folder, &["stash", "drop", "--quiet"]);
			let start = sandbox.facts(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Stash"))), "{name}");
			assert_eq!(sandbox.facts(&folder), start, "{name}");
		}
	}

	#[test]
	fn undo_test_pruned_branch_that_came_back_at_another_commit_never_counts_as_undone() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("came back");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:gone"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", ":gone"]);
		let prune = Action::Fetch(FetchFrom { remote: None, prunes: true });
		sandbox.apply(&folder, prune).expect("pruned");
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:gone"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let start = sandbox.facts(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.facts(&folder), start);
	}

	#[test]
	fn undo_test_undo_of_a_new_branch_that_was_killed_at_any_command_is_taken_to_its_end() {
		// a git that never answers anymore after so many commands that can write, which is when the app is killed
		let dies = r#"here="${0%/*}"
if [ -e "$here/dead" ]; then exec sleep 20; fi
[ -e "$here/left" ] || exec git "$@"
git "$@"
exit=$?
case " $* " in
*' commit-tree '*|*' update-ref '*|*' switch '*|*' worktree remove '*|*' branch '*|*' config '*)
	read -r left < "$here/left"
	if [ "$left" -le 1 ]; then : > "$here/dead"; exec sleep 20; fi
	echo $((left - 1)) > "$here/left";;
esac
exit $exit"#;
		for kind in ["branch", "branch with settings", "working tree"] {
			let mut survived = false;
			for count in 1..20 {
				let sandbox = Sandbox::with_program(dies);
				let folder = sandbox.with_other_branch("killed");
				if kind == "branch with settings" {
					sandbox.set(&folder, "branch.new.description", "older");
				}
				sandbox.git(&folder, &["tag", "older"]);
				let older = Action::DeleteTag(OsString::from("older"));
				sandbox.apply(&folder, older).expect("deleted");
				let older = sandbox.undoable(&folder);
				let (name, start) = (OsString::from("new"), OsString::from("refs/heads/other"));
				let new = match kind {
					"working tree" => Action::CreateWorktree(NewWorktree {
						folder: sandbox.root().join("tree"),
						branch: TreeBranch::New { name, start, tracks: false },
					}),
					_ => Action::CreateBranch(NewBranch { name, start, tracks: false, checks_out: true }),
				};
				let start = sandbox.facts(&folder);
				sandbox.apply(&folder, new).expect("a branch");
				let left = sandbox.root().join("left");
				fs::write(&left, format!("{count}\n")).expect("written");
				let killed = sandbox.is_cut_off(&folder, Action::Undo(None));
				fs::remove_file(&left).expect("removed");
				if killed {
					let undone = sandbox.apply(&folder, Action::Undo(None));
					assert!(matches!(undone, Ok(Done::Undone(_))), "{kind} after {count}: {undone:?}");
				}
				assert_eq!(sandbox.facts(&folder), start, "{kind} after {count}");
				assert_eq!(sandbox.undoable(&folder), older, "{kind} after {count}");
				if !killed {
					survived = true;
					break;
				}
			}
			assert!(survived, "{kind}: the undo never came to its end");
		}
	}

	#[test]
	fn undo_test_ignored_file_that_a_reset_in_a_terminal_left_never_counts_as_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ignored", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "made.log", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "*.log\n");
		sandbox.git(&folder, &["tag", "before"]);
		let merge = Action::Merge(OsString::from("refs/heads/other"), MergeCommit::Always);
		sandbox.apply(&folder, merge).expect("merged");
		sandbox.git(&folder, &["reset", "--quiet", "before"]);
		// the file of the other branch wasn't here before, and git status says nothing of it
		assert!(folder.join("made.log").exists());
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
	}

	#[test]
	fn undo_test_merge_that_a_terminal_took_back_counts_as_undone_where_a_name_changed_its_letters() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("Notes", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.git(&folder, &["mv", "Notes", "notes"]);
		sandbox.git(&folder, &["commit", "--quiet", "-m", "letters"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["tag", "before"]);
		let merge = Action::Merge(OsString::from("refs/heads/other"), MergeCommit::Always);
		sandbox.apply(&folder, merge).expect("merged");
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "before"]);
		let back = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Merge other"))));
		assert_eq!(sandbox.snapshot(&folder), back);
	}

	#[test]
	fn undo_test_undo_of_a_new_branch_that_was_killed_before_it_gave_an_ignored_file_back_goes_on() {
		// a git that never answers anymore once the old branch is checked out again, which is when the app is killed
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' switch '*) if [ -e ../armed ]; then rm ../armed; git \"$@\"; : > ../dead; exec sleep 20; fi;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("killed", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "secrets.env", "committed there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "secrets.env\n");
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("written");
		let start = sandbox.facts(&folder);
		let new = Action::CreateBranch(NewBranch {
			name: OsString::from("new"),
			start: OsString::from("refs/heads/other"),
			tracks: false,
			checks_out: true,
		});
		let done = sandbox.apply(&folder, new);
		assert!(matches!(done, Ok(Done::WroteOver { .. })), "{done:?}");
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		sandbox.cut_off(&folder, Action::Undo(None));
		// nothing changed since but what the undo itself did
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Create branch new"))));
		assert_eq!(sandbox.facts(&folder), start);
	}

	#[test]
	fn with_stash_test_app_killed_while_the_changes_come_back_names_the_only_copy_of_the_exact_bytes() {
		// a git that never answers anymore once the changes are back, which is when the app is killed
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' stash pop '*) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let rules: (&str, &[u8]) = (".gitattributes", b"*.txt text=auto\n");
		let folder = sandbox.committed("killed", &[rules, ("page.txt", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "there", "there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// git keeps the line ends of this file in another form, so no stash holds these bytes
		let mine = b"1\r\nmine\r\n";
		fs::write(folder.join("page.txt"), mine).expect("written");
		let switch = Action::Switch(OsString::from("other"));
		sandbox.cut_off(&folder, with_stash(switch, true));
		let mut said = Vec::new();
		while sandbox.undoable(&folder) != Ok(None) {
			said.push(sandbox.apply(&folder, Action::Undo(None)));
			assert!(said.len() < 9, "{said:?}");
		}
		let is_back = fs::read(folder.join("page.txt")).is_ok_and(|held| held == mine);
		let is_named = said.iter().any(|said| {
			let Err(GitError::CopiesKept { folder, copies, .. }) = said else {
				return false;
			};
			let mut copies = copies.iter();
			copies.any(|copy| fs::read(folder.join(copy)).is_ok_and(|held| held == mine))
		});
		assert!(is_back || is_named, "nothing says where the bytes are: {said:?}");
	}

	#[test]
	fn given_up_test_apply_that_was_killed_names_the_only_copy_of_the_exact_bytes() {
		// a git that never answers anymore once the stash is applied, which is when the app is killed
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' stash apply '*|*' stash pop '*) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let mut unnamed = Vec::new();
		for delete in [false, true] {
			let rules: (&str, &[u8]) = (".gitattributes", b"*.txt text=auto\n");
			let name = format!("killed {delete}");
			let folder = sandbox.committed(&name, &[rules, ("page.txt", b"1\n2\n")]);
			fs::write(folder.join("page.txt"), b"1\n2\nstashed\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			// git takes this file for unchanged and writes over it, and no object holds these bytes
			let mine = b"1\r\n2\n";
			fs::write(folder.join("page.txt"), mine).expect("written");
			let stash = sandbox.text(&folder, &["rev-parse", "refs/stash"]);
			let staged = false;
			sandbox.cut_off(&folder, Action::ApplyStash { stash, staged, delete });
			let said = sandbox.apply(&folder, Action::Undo(None));
			let is_back = fs::read(folder.join("page.txt")).is_ok_and(|held| held == mine);
			if !is_back && !matches!(said, Err(GitError::CopiesKept { .. })) {
				unnamed.push(format!("delete {delete}: {said:?}"));
			}
		}
		assert_eq!(unnamed, Vec::<String>::new());
	}

	#[test]
	fn undo_entry_test_undo_during_a_conflict_leaves_the_older_action_to_be_undone_after_it() {
		for older in [
			Action::Switch(OsString::from("elsewhere")),
			// what the files hold can't even be compared during a conflict
			Action::Discard(vec![PathBuf::from("other")], Upto::Index),
			Sandbox::save("", false),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("waits");
			sandbox.git(&folder, &["branch", "elsewhere"]);
			if !matches!(older, Action::Switch(_)) {
				fs::write(folder.join("other"), "mine\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			let label = format!("{older:?}");
			assert!(sandbox.apply(&folder, older).is_ok(), "{label}");
			let merge = Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded);
			assert!(sandbox.apply(&folder, merge).is_err(), "{label}");
			for _ in 0..2 {
				let refused = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(refused, Err(GitError::OperationInProgress), "{label}");
			}
			sandbox.git(&folder, &["merge", "--abort"]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{label}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{label}");
		}
	}
}
