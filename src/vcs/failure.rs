use {
	super::{NoSwitch, Tool},
	crate::{
		command::{BinaryError, InvocationError, LogError, Outcome, Redacted, RunError},
		git::{Allowed, HostName, LoginFailure},
		jj::HeldBack,
		undo::{Entry, JournalError},
	},
	std::{
		ffi::OsString,
		fmt::{self, Display, Formatter},
		io::{self, ErrorKind},
		path::{Path, PathBuf},
	},
};

/// the commands whose output can turn out not to have the shape git documents
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreadable {
	Status,
	Diff,
	References,
	Config,
	Index,
	History,
	/// the commits that jj lists
	Log,
	Commit,
	Blame,
	Files,
	Worktrees,
	Stashes,
	KeyTypes,
	GpgKeys,
	Fingerprints,
	Signatures,
	/// what openssh says it logs in to a host with
	Login,
	/// the list of repositories that gh gets from github
	Repositories,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
	Run(RunError),
	/// the command ran and said no, and its own words are the best explanation
	Refused(Outcome),
	/// git answered and warned, and a warning about a list means that something is missing from it
	Warned(Outcome),
	/// the command only read, so its result is dropped instead of trusted without a complete log entry
	Unlogged(LogError),
	Unreadable(Unreadable),
	/// more than the app can show line by line without filling the memory
	TooLargeToShow,
	/// a file that the app reads itself, such as one git doesn't track yet
	FileUnreadable(ErrorKind),
	/// the repository of this folder keeps its files in another place, so names on screen would belong to other files
	WorkingTreeElsewhere,
	/// this folder is in a repository of jj, and no jj was found
	NoJj(PathBuf),
	/// the jj that was found or chosen is none that the app can use
	Jj(BinaryError),
	/// the repository of jj with this folder has no `.git` in it, so git can't be asked about its commits
	NotColocated(PathBuf),
	/// the repository's own config names programs for git to run, and nobody has allowed them yet
	NamesPrograms(Allowed),
	/// something that only this tool has, in a repository that is worked on with the other one
	OnlyIn(Tool),
	/// why the repository goes on with the tool that it is worked on with
	NoSwitch(NoSwitch),
	/// a name that git would have taken for an option
	Invocation(InvocationError),
	Journal(JournalError),
	/// the index or a working file is no longer what the app read: for the diff on screen, or for the copies that
	/// an action keeps before it starts
	ChangedSince,
	/// a change has another description than the one that is to be written over
	DescribedSince,
	/// the change that was to be committed is not the one that the files belong to anymore
	NotCurrentAnymore,
	/// the change of jj that was clicked has another version by now, several of them or none
	RewrittenSince,
	/// a revset is not the one that was on screen anymore, or another one has its name by now
	RevsetChangedSince,
	/// a revset was saved, but jj goes by what another place in its settings says
	RevsetSetElsewhere,
	/// jj made something else of a file than the lines that were picked, and that was taken back
	NotAsPicked(PathBuf),
	/// the bookmark or the tag that an action is about is not here anymore, which a push would delete on the remote too
	NameGone,
	/// the bookmark that was to be moved up does not stand below the change anymore, so its place would be lost
	MovedSince,
	/// what there was to decide about is not as it was on screen anymore
	SolvedSince,
	/// what kept the files from being saved, without which nothing else may change
	HeldBack(Box<HeldBack>),
	/// the change has no lines that could go into the index one by one
	OnlyAsAWhole,
	/// the picked lines can't be taken without the change that gives the old last line its line feed
	Inseparable,
	/// the repository is no longer as the named action left it, so taking that action back would overwrite something
	UndoStale(String),
	/// the activity log has no sign that the app removed the working tree of the named action, so nothing says that
	/// the entry is not one that somebody else wrote
	RemovalNotLogged(String),
	/// an action was not taken back, for the reason inside, and files that it had git write over don't have their
	/// old content, of which the copies stay in this folder
	CopiesKept {
		refusal: Box<Failure>,
		files: Vec<PathBuf>,
		/// the name that the copy of each file has in the folder
		copies: Vec<PathBuf>,
		folder: PathBuf,
	},
	/// the same for a file that was a link, of which no copy is kept, with where it led
	LinkReplaced {
		refusal: Box<Failure>,
		path: PathBuf,
		target: PathBuf,
	},
	/// the named action was taken back except for these names, each with the object that it had
	UndoneInPart {
		title: String,
		left_out: Vec<(Vec<u8>, String)>,
	},
	/// this many actions were taken back, down to the named one, and the next one was refused
	/// `here_only` says whether a remote branch still holds a commit of them
	UndoneUpTo {
		actions: usize,
		last: String,
		here_only: bool,
		refusal: Box<Failure>,
	},
	/// another branch or a commit was checked out, and the hook that git runs after that failed, with its words
	/// inside
	HookFailedAfterwards(Box<Failure>),
	/// a rebase was aborted, but not every file that git had written over has its old content back, for the reason
	/// inside
	AbortedInPart(Box<Failure>),
	/// the app stopped while the named action ran, and nobody knows what it left
	UndoInterrupted(String),
	/// a merge, a pick, a revert or a rebase has not ended yet
	OperationInProgress,
	/// the undo button of a report was pressed after something else had been done
	NotTheLastAction,
	/// the change was made, but what it takes to undo it could not be written down, for the reason inside
	NotRecorded(Box<Failure>),
	/// i stopped the change while it was running
	Stopped,
	/// nothing is checked out that follows a branch of its own name on a remote, so a push has no place to go
	NowhereToPush,
	/// this branch holds commits that no other branch, remote branch or tag has, and nobody said that they can go
	OnlyOnThisBranch(OsString),
	/// a name that stands for no commit, or for more than one
	NoSuchCommit,
	/// the files can't be saved before they are changed: there is no commit yet, the index holds a conflict, or a
	/// file is only announced to git
	NothingToSaveIn,
	/// a file that git doesn't track stands where a discard would write, and it is in no commit
	UntrackedInTheWay(PathBuf),
	/// a file that jj doesn't track stands where the change to edit has one, and the next save would put it in there
	NotTrackedInTheWay(PathBuf),
	/// what this path holds can't be saved before it is written: it is a submodule, or git was told not to look
	/// at the file
	CanNotBeSaved(PathBuf),
	/// a file or a folder that the app writes, makes or removes itself
	FileUnwritable(ErrorKind),
	/// a name for a new tag that git would not take as it is written
	NotATagName,
	/// no branch or tag has exactly this name, which is also what a word such as `@{-1}` comes to
	NoSuchReference,
	/// the branch or tag only points at another one, or another one points at it
	PointerReference,
	/// the branch is checked out somewhere under a name that only this disk takes for the same
	CheckedOutInAnotherSpelling,
	/// a branch or tag has the name already, or a name that this disk can't tell from it
	NameTaken,
	/// a name for a new branch that git would read as something else than a name
	NotABranchName,
	/// what the checked-out branch follows was not fetched as one branch, so there is nothing to merge
	NoOneBranchToPull,
	/// a file that git ignores stands where a file of the repository would arrive, and it is in no commit
	IgnoredInTheWay(PathBuf),
	/// a merge of two lines of commits that git refuses while anything is staged, as this file is
	StagedInTheWay(PathBuf),
	/// a merge of two lines of commits would write a file that has changes
	ChangedInTheWay(PathBuf),
	/// a file holds bytes that a filter or the rules for line ends hide from git, which would write the file anew
	HiddenInTheWay(PathBuf),
	/// a login with ssh failed, and inside is what git and openssh said themselves
	LoginFailed {
		failure: LoginFailure,
		refusal: Box<Self>,
	},
	/// it was refused or stopped on the way, for the reason inside, and git had written over these files by then,
	/// which held something that is in no commit
	WroteOver {
		refusal: Box<Failure>,
		files: Vec<PathBuf>,
	},
	/// changes that are not committed would stop in a conflict with what is staged
	ConflictWithStaged,
	/// a file that the app would write in place has a second name somewhere on this disk
	HardLinked,
	/// this file was written or staged after the last look at it and before a discard or an undo wrote it
	WrittenMeanwhile(PathBuf),
	/// a file in conflict was resolved, and by the end of that it held something else than what was written, so an
	/// undo would write over the work of whoever saved it
	SavedMeanwhile(PathBuf),
	/// another branch was checked out, or a commit was made, while the first half of a pull ran
	MovedMeanwhile,
	/// a change that waited for one that failed or was stopped, and was never started
	NotStarted,
	/// a question would have opened over something else or in a window that is closed, with the name of what i asked
	/// for
	NotAsked(&'static str),
	/// the stash that an action names is not in the list of stashes
	NoSuchStash,
	/// what i asked to abort has ended, moved on or made room for something else since it was shown
	NoLongerInProgress,
	/// a name that no line of a file of patterns can say: an empty one, one with a line feed in it, or a path
	/// that is not made of plain names from the top of the working tree down
	NotAPattern,
	/// where a pattern would be added stands a link, a folder or anything else that is no plain file, or a file
	/// that has a second name somewhere on this disk, or the folder of the private patterns is a link
	NoPlainPatternFile,
	/// the file of patterns holds more than an undo entry is made to keep
	PatternFileTooLarge,
	/// the file of patterns was edited, made, removed or given a second name between the look at it and the new
	/// line, which was not added
	PatternFileChanged,
	/// a sparse checkout leaves the `.gitignore` out, so git reads its patterns from the index, and a new file
	/// would take the place of all of them
	PatternsNotCheckedOut,
	/// git stopped at a conflict and waits there, to go on once the conflict is solved or to be aborted
	InConflict,
	/// a rebase stopped on its way for another reason, which git's refusal inside gives, and waits there
	RebaseStopped(Box<Failure>),
	/// a branch was checked out while a rebase waits, which git itself never does, and taking the rebase back
	/// would move a branch back over the commits that it got since
	LeftWhileStopped,
	/// no fetch has left here what the remote holds of the branch, so nobody can say what a force push replaces
	RemoteBranchUnknown,
	/// what a force push would replace is no longer what the confirmation listed
	NotAsShown,
	/// the repository holds only a part of its history, so what a force push replaces can't be listed in full
	PartOfTheHistory,
	/// a file of the repository gives commits other parents than they have, so what a force push replaces can't
	/// be listed
	Grafted,
	/// the last commit is not the one that an amend was asked for anymore, or a remote holds it that did not then
	AmendsAnother,
	/// the rebase would make commits anew that others may have, which it would not have done when it was asked for
	RebasesAnother,
	/// the reset would take commits off the branch that others may have, which it would not have done when it was
	/// asked for
	ResetsAnother,
	/// the remote has a branch of the name already that another one there was to get
	NameTakenThere,
	/// a disk can keep the new name of a branch on a remote in the same file as its old one or as another branch
	OneFileThere,
	/// a branch was renamed on its remote, and what follows it here could not be told
	StillFollowsTheOldName(Box<Self>),
	/// a name was deleted here and on these remotes, and the next one said no
	DeletedInPart(Vec<OsString>, Box<Self>),
	/// openssh, which makes and checks the signatures, could not be started
	NoOpenSsh(ErrorKind),
	/// the gpg that git signs with gave no answer about its keys
	Gpg(BinaryError),
	/// the settings that a signing setup writes are no longer what was shown before it
	SettingsChangedSince,
	/// settings can't get their old values back, because another file that git reads beside their config file has
	/// some of them too: one that the config file includes, or the second config file of my home
	DecidedElsewhere(String),
	/// the line that names a key is no longer in the file of allowed signers as it was listed
	NoSuchSigner,
	/// a name that openssh would not read as the one name of one person in the file of allowed signers
	NotAPrincipal,
	/// a text that openssh does not take for a public key
	NotAPublicKey,
	/// something else wrote a file of mine while the app was about to replace it
	FileChangedSince(PathBuf),
	/// what was typed is no name of a host
	NotAHost,
	/// my own config of openssh names keys for a host, which openssh would try beside the one of the app
	HostHasAKey {
		host: HostName,
		keys: Vec<String>,
	},
	/// my own config of openssh has openssh try other keys beside the one that a host is to log in with, in this
	/// file and on this line, counted from one, or in a file that it reads where no line of its own decides it
	HostTriesOthers {
		host: HostName,
		file: PathBuf,
		/// in a box, so that no error grows by it: every step of an undo holds errors on a small stack, and the way
		/// back of a reset has no room for larger ones
		line: Option<Box<(usize, String)>>,
	},
	/// the file of the key that a host is to log in with is not there
	HostKeyGone(PathBuf),
	/// git left what reads the keys of the hosts in front of a key or a format of my own config
	LeadNotLast,
	/// openssh gave no answer about what it logs in with
	OpenSsh(BinaryError),
	/// an identity with a zero byte in its name or email, which would cut short the word that carries it to git
	NotAnIdentity,
	/// git's settings name an author or a committer of their own, which take the place of the name and email
	/// that an identity sets
	AuthorSetApart,
	/// something stands already where a clone was to go
	FolderTaken,
	/// a clone is complete, but could not take its place, where something was put meanwhile, so it stays in this
	/// folder beside it
	ClonedBeside(PathBuf),
	/// an address with the mark in it that the list of remotes shows where a password or a token is
	MarkInAddress,
	/// the address of the remote stands in another file than the settings of the repository, which is not gooey's to
	/// change
	RemoteSetElsewhere,
	/// the entry of the named action is from a build before 2026-12-28, which wrote a mark in place of a password
	/// or a token, so nothing could write the setting back that held it
	SecretNotKept(String),
	/// some remote branches of a remote that was renamed or removed are none that an undo could bring back, and
	/// this stands inside the word for a change that was made and not recorded
	RemoteBranchesNotKept,
	/// changes that were put aside came back into files that differ by now, where git left the marks of a conflict
	BackInConflict,
	/// changes that were put aside came back but for these files, which git didn't track and where something else
	/// stands by now
	NotAllBack(Vec<PathBuf>),
	/// these files are still where they were, although macos was asked to move them to the trash
	NotTrashed(Vec<PathBuf>),
	/// files that macos did not open in an editor
	NotOpened(Vec<PathBuf>),
	/// something stands where an undo would make a file again that went to the trash
	StandsThereAgain(PathBuf),
	/// something stands where a conflict was to be opened again, which would be written over
	StandsInThePlace(PathBuf),
	/// changes were put aside under these words for something that then failed or was stopped, or could not be
	/// brought back afterwards, so they are still in the list of stashes
	StashKept {
		message: String,
		cause: Box<Failure>,
	},
	/// a new working tree needs a folder that is not there yet, inside a folder that is
	NotANewFolder,
	/// the repository has no working tree in the folder that an action names
	NoSuchWorkingTree,
	/// the working tree that the repository was made with holds the repository itself
	MainWorkingTree,
	/// the working tree that is open, whose undo journal would go with it
	OpenWorkingTree,
	/// a submodule in the working tree holds something, or another repository stands between its tracked files,
	/// and that would go with it while no list of files names it
	HoldsSubmodules,
	/// jj leaves these files of a workspace out, such as large ones, so they would be lost with it
	LeavesOut(Vec<PathBuf>),
	/// another working tree of the repository stands inside the folder of this one and would go with it
	HoldsWorkingTrees,
	/// what has stood here since before a working tree was removed, such as files that git could not delete, is
	/// in the way of the undo, which can be tried again once it is gone
	LeftInTheWay(PathBuf),
	/// what the working tree holds that is in no commit or under no name, or what else stands against removing it
	/// without a word, is not what i was shown and agreed to
	NotAsAgreed,
	/// the index records no submodule at the path that an action names
	NoSuchSubmodule,
	/// `.gitmodules` has no name with an address for the submodule, or more than one
	SubmoduleNotNamed,
	/// git passes the submodule over, because it is not initialized or its settings switch it off
	SubmoduleNotInitialized,
	/// the two sides of a merge record different commits for the submodule
	SubmoduleInConflict,
	/// the commit that the repository records for the submodule is not in it, also after a fetch
	RecordedCommitMissing,
	/// the repository that git kept of a submodule still serves this other folder, with changes there or with a
	/// commit on no branch that no remote has, which git would leave behind
	WorkInFormerFolder(PathBuf),
}

impl Failure {
	/// why a file could not be read
	pub(crate) fn unreadable(error: io::Error) -> Self {
		Self::FileUnreadable(error.kind())
	}

	/// why a file could not be written
	pub(crate) fn unwritable(error: io::Error) -> Self {
		Self::FileUnwritable(error.kind())
	}

	/// what gooey itself has to say about a failure, and the failure that it is about
	pub fn remark(&self) -> Option<(String, &Self)> {
		match self {
			Self::RebaseStopped(refusal) => Some((
				String::from("The rebase stopped before it was done. The working tree shows how to continue or abort."),
				refusal,
			)),
			Self::StashKept { message, cause } => {
				Some((format!("Your changes are saved as the stash \u{201c}{message}\u{201d}."), cause))
			}
			Self::StillFollowsTheOldName(cause) => Some((
				String::from("The branch was renamed on the remote, but one of your branches still tracks the old name."),
				cause,
			)),
			Self::DeletedInPart(remotes, cause) => {
				let on = remotes.iter().map(PathBuf::from).collect::<Vec<_>>();
				Some((format!("It's gone here and on {}, but the next remote said no.", Self::named(&on)), cause))
			}
			Self::HookFailedAfterwards(refusal) => {
				Some((String::from("The checkout went through, but then the post-checkout hook failed."), refusal))
			}
			Self::AbortedInPart(refusal) => Some((
				String::from("The rebase was aborted, but not every file Git overwrote got its old content back."),
				refusal,
			)),
			Self::UndoneUpTo { actions, last, here_only, refusal } => {
				let last = Entry::shown(last);
				let undone = match actions {
					1 => format!("\u{201c}{last}\u{201d} was undone, and then Undo stopped."),
					_ => format!("{actions} actions were undone, down to \u{201c}{last}\u{201d}, and then Undo stopped."),
				};
				let pushed = match (here_only, actions) {
					(false, _) => "",
					(true, 1) => " The commit was already pushed, so the remote still has it.",
					(true, _) => " The remote still has the commits that were already pushed.",
				};
				Some((format!("{undone}{pushed}"), refusal))
			}
			Self::WroteOver { refusal, files } => Some((
				format!(
					"Git overwrote {}. Undo brings the old content back. If a merge, cherry-pick or rebase is in progress now, that only works once it's aborted, or once Gooey has continued the rebase to the end.",
					Self::listed(files)
				),
				refusal,
			)),
			Self::CopiesKept { refusal, files, copies, folder } => Some((
				format!(
					"Before the action began, Gooey copied {}. The old content is in \u{201c}{}\u{201d} as {}{}. Copy it out now if you need it, because Gooey deletes it when it clears old undo history.",
					Self::listed(files),
					folder.display(),
					Self::named(copies),
					if copies.len() > 1 { ", in that order" } else { "" }
				),
				refusal,
			)),
			Self::LinkReplaced { refusal, path, target } => Some((
				format!(
					"Before the action began, \u{201c}{}\u{201d} was a symlink to \u{201c}{}\u{201d}.",
					path.display(),
					target.display()
				),
				refusal,
			)),
			Self::LoginFailed { failure, refusal } => Some((failure.to_string(), refusal)),
			_ => None,
		}
	}

	/// whether what was asked for went through, and only what goes with it did not
	pub fn went_through(&self) -> bool {
		matches!(
			self,
			Self::StillFollowsTheOldName(_)
				| Self::DeletedInPart(..)
				| Self::AbortedInPart(_)
				| Self::HookFailedAfterwards(_)
		) || self.remark().is_some_and(|(_, cause)| cause.went_through())
	}

	/// whether nothing failed but the hook that git runs after a checkout
	pub fn is_of_a_hook_afterwards(&self) -> bool {
		matches!(self, Self::HookFailedAfterwards(_))
			|| self.remark().is_some_and(|(_, cause)| cause.is_of_a_hook_afterwards())
	}

	/// a refusal of git that came once another branch or a commit was checked out, when nothing but the hook is
	/// left that can fail
	pub(crate) fn after_the_checkout(self) -> Self {
		match self {
			Self::Refused(Outcome { exit: Some(_), .. }) => Self::HookFailedAfterwards(Box::new(self)),
			other => other,
		}
	}

	/// the login that failed, also under what gooey has to say about the rest
	pub fn login_failure(&self) -> Option<&LoginFailure> {
		match self {
			Self::LoginFailed { failure, .. } => Some(failure),
			_ => self.remark()?.1.login_failure(),
		}
	}

	/// how many files a sentence names, because a folder that was cleared can have held thousands
	const NAMED: usize = 10;

	/// some files, as part of a sentence
	pub(crate) fn named(files: &[PathBuf]) -> String {
		let named = files.iter().take(Self::NAMED);
		let mut names = named.map(|file| format!("\u{201c}{}\u{201d}", file.display())).collect::<Vec<_>>();
		if files.len() > Self::NAMED {
			names.push(format!("{} more", files.len() - Self::NAMED));
		}
		let last = names.pop().unwrap_or_default();
		match &names[..] {
			[] => last,
			names => format!("{} and {last}", names.join(", ")),
		}
	}

	/// some files that git wrote over, as part of a sentence
	pub(crate) fn listed(files: &[PathBuf]) -> String {
		format!("{}, whose content wasn't in any commit", Self::named(files))
	}

	/// the same words of gooey about another failure
	pub fn about(mut self, cause: Self) -> Self {
		let mut inner = &mut self;
		while let Self::RebaseStopped(next)
		| Self::StashKept { cause: next, .. }
		| Self::WroteOver { refusal: next, .. }
		| Self::CopiesKept { refusal: next, .. }
		| Self::LinkReplaced { refusal: next, .. } = inner
		{
			inner = next;
		}
		*inner = cause;
		self
	}

	/// the failure itself, without what gooey has to say about it
	pub fn cause(&self) -> &Self {
		self.remark().map_or(self, |(_, cause)| cause.cause())
	}

	/// whether the tool ran and said no, so that its own words are what there is to show
	pub fn is_from_tool(&self) -> bool {
		matches!(self.cause(), Self::Refused(_) | Self::Warned(_))
	}
}

impl Display for Failure {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Run(error) => error.fmt(formatter),
			Self::Refused(outcome) | Self::Warned(outcome) => {
				// git mostly explains itself on its error output, and for some refusals on the normal one
				// a password or a token in an address stays in the log, but is never shown
				let explanations = [&outcome.errors, &outcome.output]
					.map(|text| String::from_utf8_lossy(&Redacted::from_bytes(text).bytes).into_owned());
				let explanation = explanations.iter().map(|text| text.trim()).find(|text| !text.is_empty());
				match (explanation, outcome.exit) {
					(Some(explanation), _) => formatter.write_str(explanation),
					(None, Some(code)) => write!(formatter, "The command exited with code {code} and didn't say why"),
					(None, None) => formatter.write_str("The command was killed before it finished"),
				}
			}
			Self::TooLargeToShow => formatter.write_str("This is too large to show line by line"),
			Self::FileUnreadable(kind) => write!(formatter, "Couldn't read the file: {kind}"),
			Self::Unlogged(error) => write!(formatter, "{error}, so the result wasn't used"),
			Self::Unreadable(Unreadable::Status) => {
				formatter.write_str("Couldn't read Git's status output")
			}
			Self::Unreadable(Unreadable::Diff) => {
				formatter.write_str("Couldn't read Git's diff output")
			}
			Self::Unreadable(Unreadable::References) => {
				formatter.write_str("Couldn't read Git's list of branches and tags")
			}
			Self::Unreadable(Unreadable::Config) => {
				formatter.write_str("Couldn't read Git's list of settings")
			}
			Self::Unreadable(Unreadable::Worktrees) => {
				formatter.write_str("Couldn't read Git's list of worktrees")
			}
			Self::Unreadable(Unreadable::Stashes) => {
				formatter.write_str("Couldn't read Git's list of stashes")
			}
			Self::Unreadable(Unreadable::Repositories) => {
				formatter.write_str("Couldn't read the list of repositories from GitHub")
			}
			Self::Unreadable(Unreadable::Blame) => {
				formatter.write_str("Couldn't read Git's blame output for this file")
			}
			Self::Unreadable(Unreadable::Files) => {
				formatter.write_str("Couldn't read Git's list of files")
			}
			Self::Unreadable(Unreadable::Commit) => {
				formatter.write_str("Couldn't read Git's output for this commit")
			}
			Self::Unreadable(Unreadable::History) => {
				formatter.write_str("Couldn't read Git's list of commits")
			}
			Self::Unreadable(Unreadable::Log) => {
				formatter.write_str("Couldn't read jj's list of commits")
			}
			Self::Unreadable(Unreadable::Index) => {
				formatter.write_str("Couldn't read Git's list of staged files")
			}
			Self::Unreadable(Unreadable::GpgKeys) => {
				formatter.write_str("Couldn't read GPG's list of keys")
			}
			Self::Unreadable(Unreadable::KeyTypes) => {
				formatter.write_str("Couldn't read OpenSSH's list of key types")
			}
			Self::Unreadable(Unreadable::Fingerprints) => {
				formatter.write_str("Couldn't read OpenSSH's fingerprints for the public keys")
			}
			Self::Unreadable(Unreadable::Login) => formatter
				.write_str("Couldn't read what OpenSSH would log in with, so nothing was written"),
			Self::Unreadable(Unreadable::Signatures) => {
				formatter.write_str("Couldn't read Git's signature output for these commits")
			}
			Self::Invocation(error) => error.fmt(formatter),
			Self::Journal(error) => error.fmt(formatter),
			Self::ChangedSince => formatter.write_str(
				"A file has changed since Gooey read it, so nothing was done. Try again",
			),
			Self::RevsetSetElsewhere => formatter.write_str(
				"It's saved, but another place in your jj settings has the last word about it, so nothing changed. Run jj config list --include-overridden to see which",
			),
			Self::RevsetChangedSince => formatter.write_str(
				"Something else just changed this revset or took its name, so nothing was saved. Look at it again",
			),
			Self::DescribedSince => formatter.write_str(
				"The description was changed since Gooey read it, so nothing was done. Your text is still here",
			),
			Self::NotCurrentAnymore => formatter.write_str(
				"Another change is the current one by now, so nothing was done. Your text is still with its change",
			),
			Self::NotAsPicked(path) => write!(
				formatter,
				"jj can't take only these lines of \u{201c}{}\u{201d}, so nothing was done. Select the whole file instead",
				path.display()
			),
			Self::RewrittenSince => formatter.write_str(
				"This change was rewritten or abandoned since Gooey read it, so nothing was done. Try again",
			),
			Self::NameGone => formatter.write_str("This bookmark or tag isn't here anymore, so nothing was done"),
			Self::MovedSince => {
				formatter.write_str("The bookmark was moved since Gooey read it, so nothing was done. Look at it again")
			}
			Self::SolvedSince => formatter.write_str(
				"Something changed since Gooey read this, so nothing was done. Look at it again",
			),
			Self::HeldBack(reason) => reason.fmt(formatter),
			Self::OnlyAsAWhole => formatter.write_str(
				"This change can only be staged, unstaged or discarded as a whole file, not line by line",
			),
			Self::Inseparable => formatter.write_str(
				"These lines can't be staged, unstaged or discarded on their own, because the last line of the file has no newline. Select the change to that line too",
			),
			Self::UndoStale(title) => write!(
				formatter,
				"\u{201c}{}\u{201d} can't be undone anymore, because the repository has changed since",
				Entry::shown(title)
			),
			Self::RemovalNotLogged(title) => write!(
				formatter,
				"\u{201c}{}\u{201d} can't be undone anymore, because the activity log doesn't show that Gooey did it",
				Entry::shown(title)
			),
			Self::UndoneInPart { title, left_out } => {
				let names = left_out.iter().map(|(name, object)| {
					format!("{} ({object})", String::from_utf8_lossy(name))
				});
				write!(
					formatter,
					"\u{201c}{}\u{201d} was only partly undone. These didn't come back: {}",
					Entry::shown(title),
					names.collect::<Vec<_>>().join(", ")
				)
			}
			Self::UndoInterrupted(title) => write!(
				formatter,
				"\u{201c}{}\u{201d} can't be undone, because Gooey didn't get to write down what it changed. Check what it left behind",
				Entry::shown(title)
			),
			Self::OperationInProgress => formatter.write_str(
				"A merge, cherry-pick, revert or rebase is in progress. Finish or abort it first",
			),
			Self::NotTheLastAction => formatter.write_str(
				"Something else was done since, so this isn't the last action anymore. Use Undo in the Edit menu to go back step by step",
			),
			Self::NotRecorded(error) => write!(formatter, "The change was made, but it can't be undone. {error}"),
			Self::Stopped => formatter.write_str("Stopped. Git may have changed something before it was stopped"),
			Self::OnlyOnThisBranch(branch) => write!(
				formatter,
				"The branch \u{201c}{}\u{201d} has commits that aren't on any other branch, remote branch or tag, so it wasn't deleted. Tick Force Deletion to delete it anyway",
				branch.display()
			),
			Self::NoSuchCommit => formatter.write_str("There's no commit by this name"),
			Self::NothingToSaveIn => formatter.write_str(
				"Gooey saves what it discards so Undo can bring it back. It can't do that before the first commit, while files are in conflict, or while a file is only added with git add --intent-to-add",
			),
			Self::UntrackedInTheWay(path) => write!(
				formatter,
				"“{}” is untracked and in the way of what this would write. It isn't in any commit, so nothing could bring it back. Move it away first",
				path.display()
			),
			Self::NotTrackedInTheWay(path) => write!(
				formatter,
				"“{}” isn't tracked, and the change you want to edit has a file there. jj would save yours over it. Move it away first",
				path.display()
			),
			Self::CanNotBeSaved(path) => write!(
				formatter,
				"Gooey can't save “{}” before it's overwritten: it's a submodule, or it's marked assume-unchanged or skip-worktree. Remove the mark with git update-index --no-assume-unchanged or --no-skip-worktree and the file name",
				path.display()
			),
			Self::FileUnwritable(kind) => write!(formatter, "Couldn't write to the disk: {kind}"),
			Self::NotATagName => formatter.write_str("Git won't take this as a tag name"),
			Self::NoSuchReference => formatter.write_str("There's no branch or tag with exactly this name"),
			Self::PointerReference => formatter.write_str(
				"This name is a symbolic ref to another branch or tag, or another one points at it. Gooey leaves those alone",
			),
			Self::CheckedOutInAnotherSpelling => formatter.write_str(
				"This branch is checked out under a different spelling of its name, which only this disk treats as the same. Check it out under its exact name first",
			),
			Self::NameTaken => formatter.write_str("This name is taken, or this disk can't tell the name or one of its folders apart from one that's already there"),
			Self::NotABranchName => formatter.write_str("Git won't take this as a plain branch name"),
			Self::NoOneBranchToPull => formatter.write_str(
				"Gooey pulls exactly one branch. This one tracks none or several, or the branch it tracks is gone from the remote",
			),
			Self::IgnoredInTheWay(path) => write!(
				formatter,
				"Git ignores “{}”, and this would overwrite it. It isn't in any commit, so nothing could bring it back. Move it away first",
				path.display()
			),
			Self::StagedInTheWay(path) => write!(
				formatter,
				"Git won't start a merge that isn't a fast-forward while anything is staged, and \u{201c}{}\u{201d} is. Commit or unstage it first",
				path.display()
			),
			Self::ChangedInTheWay(path) => write!(
				formatter,
				"\u{201c}{}\u{201d} has uncommitted changes, and this would overwrite the file. Commit or discard them first",
				path.display()
			),
			Self::HiddenInTheWay(path) => write!(
				formatter,
				"\u{201c}{}\u{201d} has content that Git doesn't see as a change, because a filter or the line-ending rules hide it, and this would overwrite the file. That content isn't in any commit, so nothing could bring it back. Move the file away first",
				path.display()
			),
			Self::ConflictWithStaged => formatter.write_str(
				"These changes would conflict with what's staged, and then nobody could tell the two apart. Commit or unstage what's staged first",
			),
			Self::HardLinked => formatter.write_str(
				"This file is hard-linked to another one on this disk, so Gooey won't write to it. Edit it yourself or discard the whole file, which leaves the other one alone",
			),
			Self::WrittenMeanwhile(path) => write!(
				formatter,
				"\u{201c}{}\u{201d} was saved or staged while Gooey was writing other files, so Gooey stopped and left it alone. If this was a discard, only the changes in .gitattributes files were discarded by then. To get those back, move this file away or unstage it again, then undo. If this was an undo, do the same and undo again",
				path.display()
			),
			Self::SavedMeanwhile(path) => write!(
				formatter,
				"\u{201c}{}\u{201d} was saved while Gooey was resolving it, so there's no Undo for this. Check what's staged",
				path.display()
			),
			Self::MovedMeanwhile => formatter.write_str(
				"Something else checked out another branch or made a commit while Gooey was fetching, so nothing was merged. Pull again",
			),
			Self::NotStarted => formatter.write_str(
				"This wasn't started, because the change before it failed or was stopped",
			),
			Self::NotAsked(what) => write!(
				formatter,
				"Gooey had a question about \u{201c}{what}\u{201d}, but you'd moved on, so nothing was done"
			),
			Self::NoSuchStash => formatter.write_str("This stash isn't in the list anymore"),
			Self::NoSuchSubmodule => formatter.write_str("The repository has no submodule in this folder"),
			Self::SubmoduleNotNamed => formatter.write_str(
				".gitmodules has no entry with a URL for this submodule, or more than one, so Git can't initialize or update it",
			),
			Self::SubmoduleNotInitialized => formatter.write_str(
				"Git skips this submodule, because it isn't initialized or this repository's Git settings turn it off. Initialize it first",
			),
			Self::SubmoduleInConflict => formatter.write_str(
				"The two sides of a merge record different commits for this submodule. Resolve that conflict first",
			),
			Self::RecordedCommitMissing => formatter.write_str(
				"The submodule doesn't have the commit this repository records for it. Fetching from its remotes didn't get it, and neither did asking for that one commit",
			),
			Self::WorkInFormerFolder(path) => write!(
				formatter,
				"This submodule's repository is still in use in “{}”, with changes or with a commit that no remote has. Git would leave them behind without saying so. Commit them on a branch there first",
				path.display()
			),
			Self::NoLongerInProgress => formatter.write_str(
				"What was in progress has ended or moved on since it was shown, so nothing was done",
			),
			Self::NotAPattern => formatter.write_str(
				"This name can't be written as an ignore pattern: it's empty, has a newline in it, or isn't a plain path inside the repository",
			),
			Self::NoPlainPatternFile => formatter.write_str(
				"The file this pattern would go into is a symlink, is in a symlinked folder, is hard-linked or isn't a regular file. A line added to it could land in a file outside the repository, so Gooey leaves it alone. Git itself doesn't read a .gitignore through a symlink",
			),
			Self::PatternFileTooLarge => formatter.write_str(
				"The file this pattern would go into is larger than one megabyte, which is more than Gooey keeps for an undo. Add the line yourself",
			),
			Self::PatternFileChanged => formatter.write_str(
				"Something else changed the file this pattern would go into at the same moment, so nothing was added. Ignore again",
			),
			Self::PatternsNotCheckedOut => formatter.write_str(
				"This repository's sparse checkout leaves its .gitignore out, so Git reads the patterns from the index. A new .gitignore would replace all of them, so Gooey doesn't make one. Add the pattern to the repository's private patterns (.git/info/exclude) instead",
			),
			Self::InConflict => formatter.write_str(
				"Git stopped at a conflict. The working tree shows the files and how to continue or abort",
			),
			Self::RebaseStopped(_)
			| Self::StashKept { .. }
			| Self::StillFollowsTheOldName(_)
			| Self::DeletedInPart(..)
			| Self::AbortedInPart(_)
			| Self::HookFailedAfterwards(_)
			| Self::UndoneUpTo { .. }
			| Self::WroteOver { .. }
			| Self::LoginFailed { .. }
			| Self::CopiesKept { .. }
			| Self::LinkReplaced { .. } => match self.remark() {
				Some((remark, cause)) => write!(formatter, "{remark} {cause}"),
				None => Ok(()),
			},
			Self::LeftWhileStopped => formatter.write_str(
				"A branch was checked out after the rebase stopped, so aborting the rebase would move a branch back and take newer commits off it. Nothing was changed. To end the rebase and keep everything as it is, run git rebase --quit in Terminal",
			),
			Self::RemoteBranchUnknown => formatter.write_str(
				"Gooey can't say what a force push would replace, because this branch has no remote branch here: it was never fetched, the remote's settings leave it out of a fetch (as after a single-branch clone), or the branch is pushed to a different remote than the one it tracks. A fetch only helps in the first case",
			),
			Self::NotAsShown => formatter.write_str(
				"What this would change on the remote isn't what was shown anymore, so nothing was pushed. Look at it again",
			),
			Self::PartOfTheHistory => formatter.write_str(
				"This is a shallow clone, so Gooey can't list everything a force push would replace. Fetch the rest of the history first (git fetch --unshallow)",
			),
			Self::Grafted => formatter.write_str(
				"This repository has a grafts file (info/grafts in its Git folder) that gives commits other parents than they really have, so Gooey can't list everything a force push would replace. Git can turn the file into something safer: git replace --convert-graft-file",
			),
			Self::AmendsAnother => formatter.write_str(
				"The last commit changed or was pushed in the meantime, so nothing was amended. If it's still the commit you mean, press Commit again. If another commit is the last one now, copy your message first, then untick Amend and tick it again to load that commit's message",
			),
			Self::RebasesAnother => formatter.write_str(
				"Another branch was checked out in the meantime, or the commits were pushed, so nothing was rebased. If you still want this rebase, start it again",
			),
			Self::ResetsAnother => formatter.write_str(
				"Another branch was checked out in the meantime, or the commits were pushed, so nothing was reset. If you still want this reset, start it again",
			),
			Self::Gpg(error) => write!(formatter, "Couldn't list your GPG keys: {error}"),
			Self::NoOpenSsh(ErrorKind::NotFound) => formatter.write_str(
				"The OpenSSH that Gooey uses is gone. Choose another one in the Signing tab of Preferences",
			),
			Self::NameTakenThere => formatter.write_str(
				"The remote already has a branch with this name, so nothing was renamed. Choose another name",
			),
			Self::OneFileThere => formatter.write_str(
				"The remote has a branch whose name differs from this one only in spelling. A disk that keeps both in one file, like this one, could lose a branch, so nothing was renamed. Choose another name. If you only want to change this branch's spelling, rename it to something else first, then to this name",
			),
			Self::NoOpenSsh(kind) => write!(
				formatter,
				"Couldn't start OpenSSH: {kind}. Signing needs its ssh and ssh-keygen programs"
			),
			Self::SettingsChangedSince => formatter.write_str(
				"The Git settings have changed since you saw these changes, so nothing was written. Look at them again",
			),
			Self::DecidedElsewhere(title) => write!(
				formatter,
				"\u{201c}{}\u{201d} can't be undone, because Git also reads some of these settings from another file: one that the config file includes, or a second config file in your home folder. Which one Git uses depends on their order, and Gooey can't bring that back. Change them in Terminal",
				Entry::shown(title)
			),
			Self::NoSuchSigner => formatter.write_str(
				"This line isn't in the allowed signers file anymore, so nothing was removed",
			),
			Self::FileChangedSince(file) => write!(
				formatter,
				"Something else just changed {}, so nothing was written. Try again",
				file.display()
			),
			Self::NotAHost => {
				formatter.write_str("Type just the host name, like github.com")
			}
			Self::HostHasAKey { host, keys } => write!(
				formatter,
				"Your ~/.ssh/config already names {} for {host}, and SSH would try both. Remove that line first, or change the key there",
				keys.join(", ")
			),
			Self::HostTriesOthers {
				host,
				file,
				line: Some(line),
			} => {
				let (number, words) = &**line;
				write!(
					formatter,
					"Line {number} of {}, \u{201c}{words}\u{201d}, lets SSH try other keys for {host} too, so nothing was written. Remove it or move it below Gooey's lines",
					file.display()
				)
			}
			Self::HostTriesOthers {
				host,
				file,
				line: None,
			} => write!(
				formatter,
				"A file included above Gooey's lines in {} sets IdentitiesOnly to no for {host}, so SSH would try other keys too. Nothing was written",
				file.display()
			),
			Self::LeadNotLast => formatter.write_str(
				"Git couldn't move [includeIf \"hasconfig:remote.*.url:**\"] to the end of your Git config, so a signing key or format below it overrides every host's key. Move that section to the end of the file yourself",
			),
			Self::HostKeyGone(file) => write!(
				formatter,
				"The key \u{201c}{}\u{201d} is gone, so nothing was written. Choose another one",
				file.display()
			),
			Self::OpenSsh(error) => write!(formatter, "Couldn't ask OpenSSH what it logs in with: {error}"),
			Self::NotAnIdentity => {
				formatter.write_str("An identity's name and email can't have a null byte in them")
			}
			Self::AuthorSetApart => formatter.write_str(
				"The Git settings have their own author or committer (author.name, author.email, committer.name or committer.email). Git commits with those whatever identity you choose, and Gooey doesn't show them",
			),
			Self::NotAPrincipal => formatter.write_str(
				"This can't be a name in the allowed signers file. It can't be empty, start with #, or have a space, a comma, a double quote or one of * ? ! in it",
			),
			Self::NotAPublicKey => formatter.write_str(
				"This isn't a public key. A public key is one line that starts with the key type, like what's in a .pub file",
			),
			Self::FolderTaken => formatter.write_str(
				"Something with this name is already in that folder, and Gooey won't clone over it. Choose another name or another folder",
			),
			Self::ClonedBeside(path) => write!(
				formatter,
				"The clone is complete, but it couldn't be moved into place, most likely because something was put there while it ran. Nothing was overwritten. The clone is in \u{201c}{}\u{201d}",
				path.display()
			),
			Self::MarkInAddress => formatter.write_str(
				"This URL has \u{201c}[removed]\u{201d} in it, which is what Gooey shows in place of a password or token. That's not part of a URL, so nothing was written. Type the URL in full",
			),
			Self::RemoteSetElsewhere => formatter.write_str(
				"This remote's URL isn't in this repository's Git settings, so it can't be edited here",
			),
			Self::SecretNotKept(title) => write!(
				formatter,
				"\u{201c}{}\u{201d} can't be undone. An older Gooey left a password or token out of its undo history",
				Entry::shown(title)
			),
			Self::RemoteBranchesNotKept => formatter.write_str(
				"Some of this remote's branches are stored here under another name, share a folder with branches that aren't the remote's, have names this disk can't tell apart, or point at one of your branches. A fetch gets what the remote still has",
			),
			Self::BackInConflict => formatter.write_str(
				"They're back in the files too, but some of them conflict with what's there now. Once you've resolved the conflicts, you can drop the stash",
			),
			Self::NotAllBack(files) => write!(
				formatter,
				"What you asked for is done, but Git couldn't bring {} back. Nothing is lost: the stash is still in the list and has all of your changes",
				Self::named(files)
			),
			Self::NotOpened(files) => write!(
				formatter,
				"macOS couldn't open {} in an editor. The activity log says why",
				Self::named(files)
			),
			Self::NotTrashed(files) => write!(
				formatter,
				"macOS didn't move {} to the Trash. What's named here is still where it was, and the activity log says why",
				Self::named(files)
			),
			Self::StandsInThePlace(path) => write!(
				formatter,
				"There's already something at \u{201c}{}\u{201d}, so the conflict wasn't reopened. Move it away, then try again",
				path.display()
			),
			Self::StandsThereAgain(path) => write!(
				formatter,
				"Something else is where \u{201c}{}\u{201d} was, and Undo never overwrites anything. Move it away, then undo again",
				path.display()
			),
			Self::NotANewFolder => formatter.write_str(
				"This needs a folder that doesn't exist yet, inside one that does. Either something is already there, or the parent folder doesn't exist",
			),
			Self::NoSuchWorkingTree => formatter.write_str("The repository has no worktree or workspace in this folder"),
			Self::MainWorkingTree => formatter.write_str(
				"This is the repository's main worktree. The repository itself is in it, so it can't be removed",
			),
			Self::OpenWorkingTree => formatter.write_str(
				"This is the worktree you have open. Remove it from another worktree of the repository",
			),
			Self::HoldsSubmodules => formatter.write_str(
				"A submodule's folder in this worktree isn't empty, or there's another repository among its tracked files. Every commit and file that's only there would be lost with the worktree, so nothing was removed",
			),
			Self::LeavesOut(files) => {
				let (file, more) = (files.first().map_or(Path::new(""), PathBuf::as_path).display(), files.len().saturating_sub(1));
				let (files, they) = match more {
					0 => (format!("\u{201c}{file}\u{201d}"), "it"),
					1 => (format!("\u{201c}{file}\u{201d} and 1 more file"), "them"),
					_ => (format!("\u{201c}{file}\u{201d} and {more} more files"), "them"),
				};
				write!(
					formatter,
					"jj doesn't save {files} in this workspace, so nothing was removed. Open the workspace and track, ignore or move {they} first"
				)
			}
			Self::HoldsWorkingTrees => formatter.write_str(
				"There's another worktree or workspace inside this one. Remove or move that one first",
			),
			Self::LeftInTheWay(folder) => write!(
				formatter,
				"\u{201c}{}\u{201d} is still there from before it was removed, maybe because not all of its files could be deleted. Move it away, then undo again",
				folder.display()
			),
			Self::NotAsAgreed => formatter.write_str(
				"What you confirmed isn't true anymore, so nothing was removed. The changes in there, files that aren't in any commit, commits on no branch, lock, own settings or undo history are different, or the folder is gone. Look again at what you'd lose",
			),
			Self::NowhereToPush => formatter.write_str(
				"What's checked out doesn't track a branch with the same name on a remote, so Gooey doesn't know where to push",
			),
			Self::WorkingTreeElsewhere => formatter.write_str(
				"This repository is set up to keep its files in a different folder, which Gooey doesn't open",
			),
			Self::NoJj(_) => formatter.write_str(
				"This repository uses jj, and jj isn't installed. Install it with brew install jj, or choose one in Preferences",
			),
			Self::Jj(error) => error.fmt(formatter),
			Self::NotColocated(_) => formatter.write_str(
				"This jj repository isn't colocated with Git, which Gooey needs. Run jj git colocation enable in it to change that",
			),
			Self::NamesPrograms(_) => formatter.write_str(
				"This repository's Git settings name programs for Git to run, and you haven't allowed them yet",
			),
			Self::OnlyIn(Tool::Git) => formatter.write_str("This only works with Git, and this repository uses jj"),
			Self::NoSwitch(reason) => reason.fmt(formatter),
			Self::OnlyIn(Tool::Jj) => formatter.write_str("This only works with jj, and this repository uses Git"),
		}
	}
}

impl std::error::Error for Failure {}

impl From<HeldBack> for Failure {
	/// a save that failed has words of its own already
	fn from(reason: HeldBack) -> Self {
		match reason {
			HeldBack::Failed(failure) => failure,
			reason => Self::HeldBack(Box::new(reason)),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Failure,
		crate::{command::Outcome, sandbox::Sandbox},
		std::{fs, path::PathBuf},
	};

	#[test]
	fn listed_test_every_file_is_named_until_there_are_too_many_to_read() {
		let files = |count: usize| {
			let names = (1..=count).map(|number| PathBuf::from(number.to_string()));
			Failure::listed(&names.collect::<Vec<_>>())
		};
		let held = ", whose content wasn't in any commit";
		for (count, names) in [
			(1, "\u{201c}1\u{201d}"),
			(2, "\u{201c}1\u{201d} and \u{201c}2\u{201d}"),
			(3, "\u{201c}1\u{201d}, \u{201c}2\u{201d} and \u{201c}3\u{201d}"),
		] {
			assert_eq!(files(count), format!("{names}{held}"));
		}
		// a folder that made room for a file can have held thousands
		assert!(files(10).contains("and \u{201c}10\u{201d}"));
		let many = files(4_000);
		assert!(many.ends_with(&format!("\u{201c}10\u{201d} and 3990 more{held}")), "{many}");
	}

	#[test]
	fn fmt_test_list_that_was_not_finished_is_no_part_of_the_words_about_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("broken", &[("file", b"1\n")]);
		fs::write(folder.join(".git/refs/heads/broken"), "no hash\n").expect("written");
		let warned = smol::block_on(sandbox.open(&folder).references()).expect_err("a warning");
		assert_eq!(warned.to_string(), "warning: ignoring broken ref refs/heads/broken");
		let sandbox =
			Sandbox::with_program("yes 'part of a list' | head -c 1000000; echo 'fatal: bad object' >&2; exit 128");
		let repository = sandbox.open(sandbox.root());
		let refused = smol::block_on(repository.status()).expect_err("the fake git fails");
		assert_eq!(refused.to_string(), "fatal: bad object");
	}

	#[test]
	fn fmt_test_file_that_changed_under_a_discard_or_a_save_is_not_called_a_diff_that_was_staged() {
		// a discard and a save of a stash answer this as well, with no diff on screen and nothing to stage
		let words = Failure::ChangedSince.to_string();
		for wrong in ["diff", "staged"] {
			assert!(!words.contains(wrong), "{words}");
		}
	}

	#[test]
	fn is_from_tool_test_words_of_git_are_found_under_what_gooey_adds_and_its_own_are_not() {
		let kept = |cause: Failure| Failure::StashKept { message: String::from("mine"), cause: Box::new(cause) };
		let refused = || {
			let outcome = Outcome { exit: Some(1), output: Vec::new(), errors: b"fatal: no".to_vec(), logged: Ok(()) };
			Failure::Refused(outcome)
		};
		let rebase = Failure::RebaseStopped(Box::new(refused()));
		assert!(rebase.is_from_tool());
		assert!(kept(refused()).is_from_tool());
		assert_eq!(*kept(rebase).cause(), refused());
		assert_eq!(*kept(Failure::Stopped).cause(), Failure::Stopped);
		for own in
			[Failure::Stopped, Failure::NoSuchCommit, kept(Failure::NoSuchCommit), Failure::NotRecorded(Box::new(refused()))]
		{
			assert!(!own.is_from_tool(), "{own:?}");
		}
		assert_eq!(
			kept(Failure::NoSuchCommit).to_string(),
			"Your changes are saved as the stash \u{201c}mine\u{201d}. There's no commit by this name"
		);
	}
}
