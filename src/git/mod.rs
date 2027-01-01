mod blame;
mod branch_lines;
mod branches;
mod browsing;
mod cloning;
mod committer;
mod conflicts;
mod details;
mod diff;
mod discarding;
mod drafting;
mod editing;
mod field;
mod github_keys;
mod graph;
mod history;
mod host_keys;
mod identities;
mod ignored;
mod ignoring;
mod index;
mod login_failure;
mod login_key;
mod moving;
mod new_key;
mod news;
mod partial;
mod past;
mod picking;
mod programs;
mod rebasing;
mod references;
mod remote;
mod remote_branches;
mod remotes;
mod resetting;
mod resolving;
mod settings;
mod signing;
mod signing_failure;
mod signing_key;
mod squashing;
mod staging;
mod stashes;
mod status;
mod submodules;
mod tags;
mod trashing;
mod undo_steps;
mod undoing;
mod versions;
mod watching;
mod whole_file;
mod worktrees;

pub(crate) use field::Field;
pub use {
	blame::{Blame, BlamedCommit, BlamedLine},
	branch_lines::{BranchLine, NamedGraph, NamedRow},
	branches::{MergeCommit, NewBranch, OwnCommits},
	browsing::Content,
	committer::{Committer, Origin, SignsWith},
	conflicts::{InProgress, Operation, Rebase, Replayed, Squashed, Stopped, TerminalCommand},
	details::{Details, Person},
	diff::{Body, FileDiff, Hunk, Line, LineKind},
	discarding::Upto,
	graph::{Graph, GraphRow, Segment},
	history::{Commit, Search, Waiting},
	host_keys::{HostChange, HostKey, HostKeys, HostLogin, HostName, HostSigning, HostUse},
	identities::{ActiveIdentity, Identity},
	ignoring::{NewPattern, PatternFile},
	index::{IndexEntry, IndexPath, StagedPath},
	login_failure::{LoginFailure, OfferedKey},
	login_key::{Login, LoginKey},
	moving::{Stays, Still, WorkingTree},
	new_key::NewKey,
	news::News,
	partial::{Applied, LineId, PartialError, Take},
	past::{Back, Past},
	picking::Lands,
	programs::{Allowed, NamedProgram},
	rebasing::Risk,
	references::{Branch, References, RemoteBranch, Tag},
	remote::{FetchFrom, Mapping, Overwrite, Place, PullFrom, PushTo},
	remote_branches::SharedBranch,
	remotes::{GoesWithRemote, Remote},
	resolving::{Conflicted, Credit, Credits, Half, NoLines, OpenConflict, Pick, Resolved, Sides, Solution, Stop},
	signing::{
		AllowedSigners, KeyText, PublicKey, Setting, SettingChange, Setup, Signature, SignedBy, Signer, Signing, Switch,
	},
	signing_failure::SigningFailure,
	signing_key::{GpgKey, OwnPrograms, SigningKey},
	staging::{Hooks, LastCommit, Rewrite, SignOff},
	stashes::{Stash, StashedFile},
	status::{Change, Conflict, FileState, FileStatus, Head, Status, Upstream},
	submodules::{Submodule, SubmoduleState},
	tags::NewTag,
	undoing::{Action, Done, Undoable},
	versions::{Version, VersionContent, Versions},
	worktrees::{AtStake, NewWorktree, TreeBranch, Worktree},
};

use {
	crate::{
		command::{
			BinaryError, DownloadError, Effect, Invocation, InvocationError, LogError, Outcome, Redacted, RunError, Runner,
		},
		undo::{Entry, JournalError},
	},
	history::Starts,
	smol::{fs, future},
	std::{
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		fs::Metadata,
		io::{self, ErrorKind},
		os::unix::{ffi::OsStrExt, fs::MetadataExt},
		path::{Component, Path, PathBuf},
		sync::{Arc, Mutex, PoisonError},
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
pub enum GitError {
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
	/// the repository's own config names programs for git to run, and nobody has allowed them yet
	NamesPrograms(Allowed),
	/// a name that git would have taken for an option
	Invocation(InvocationError),
	Journal(JournalError),
	/// the index or a working file is no longer what the app read: for the diff on screen, or for the copies that
	/// an action keeps before it starts
	ChangedSince,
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
		refusal: Box<GitError>,
		files: Vec<PathBuf>,
		/// the name that the copy of each file has in the folder
		copies: Vec<PathBuf>,
		folder: PathBuf,
	},
	/// the same for a file that was a link, of which no copy is kept, with where it led
	LinkReplaced {
		refusal: Box<GitError>,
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
		refusal: Box<GitError>,
	},
	/// another branch or a commit was checked out, and the hook that git runs after that failed, with its words
	/// inside
	HookFailedAfterwards(Box<GitError>),
	/// a rebase was aborted, but not every file that git had written over has its old content back, for the reason
	/// inside
	AbortedInPart(Box<GitError>),
	/// the app stopped while the named action ran, and nobody knows what it left
	UndoInterrupted(String),
	/// a merge, a pick, a revert or a rebase has not ended yet
	OperationInProgress,
	/// the undo button of a report was pressed after something else had been done
	NotTheLastAction,
	/// the change was made, but what it takes to undo it could not be written down, for the reason inside
	NotRecorded(Box<GitError>),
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
		refusal: Box<GitError>,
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
	RebaseStopped(Box<GitError>),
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
		cause: Box<GitError>,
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

impl GitError {
	/// why a file could not be read
	fn unreadable(error: io::Error) -> Self {
		Self::FileUnreadable(error.kind())
	}

	/// why a file could not be written
	fn unwritable(error: io::Error) -> Self {
		Self::FileUnwritable(error.kind())
	}

	/// what gooey itself has to say about a failure, and the failure that it is about
	pub fn remark(&self) -> Option<(String, &Self)> {
		match self {
			Self::RebaseStopped(refusal) => Some((
				String::from("The rebase stopped before it was done. The working copy shows how to continue or abort."),
				refusal,
			)),
			Self::StashKept { message, cause } => {
				Some((format!("Your changes are saved as the stash \u{201c}{message}\u{201d}."), cause))
			}
			Self::StillFollowsTheOldName(cause) => Some((
				String::from("The branch was renamed on the remote, but one of your branches still tracks the old name."),
				cause,
			)),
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
		matches!(self, Self::StillFollowsTheOldName(_) | Self::AbortedInPart(_) | Self::HookFailedAfterwards(_))
			|| self.remark().is_some_and(|(_, cause)| cause.went_through())
	}

	/// whether nothing failed but the hook that git runs after a checkout
	pub fn is_of_a_hook_afterwards(&self) -> bool {
		matches!(self, Self::HookFailedAfterwards(_))
			|| self.remark().is_some_and(|(_, cause)| cause.is_of_a_hook_afterwards())
	}

	/// a refusal of git that came once another branch or a commit was checked out, when nothing but the hook is
	/// left that can fail
	fn after_the_checkout(self) -> Self {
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
	fn named(files: &[PathBuf]) -> String {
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
	fn listed(files: &[PathBuf]) -> String {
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

	/// whether git ran and said no, so that its own words are what there is to show
	pub fn is_from_git(&self) -> bool {
		matches!(self.cause(), Self::Refused(_) | Self::Warned(_))
	}
}

impl Display for GitError {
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
			Self::NoSuchCommit => formatter.write_str("Git doesn't know a commit by this name"),
			Self::NothingToSaveIn => formatter.write_str(
				"Gooey saves what it discards so Undo can bring it back. It can't do that before the first commit, while files are in conflict, or while a file is only added with git add --intent-to-add",
			),
			Self::UntrackedInTheWay(path) => write!(
				formatter,
				"“{}” is untracked and in the way of what this would write. It isn't in any commit, so nothing could bring it back. Move it away first",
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
				"Git stopped at a conflict. The working copy shows the files and how to continue or abort",
			),
			Self::RebaseStopped(_)
			| Self::StashKept { .. }
			| Self::StillFollowsTheOldName(_)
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
				"They're back in the files too, but some of them conflict with what's there now. Once you've resolved the conflicts, you can delete the stash",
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
				"A worktree needs a folder that doesn't exist yet, inside one that does. Either something is already there, or the parent folder doesn't exist",
			),
			Self::NoSuchWorkingTree => formatter.write_str("The repository has no worktree in this folder"),
			Self::MainWorkingTree => formatter.write_str(
				"This is the repository's main worktree. The repository itself is in it, so it can't be removed",
			),
			Self::OpenWorkingTree => formatter.write_str(
				"This is the worktree you have open. Remove it from another worktree of the repository",
			),
			Self::HoldsSubmodules => formatter.write_str(
				"A submodule's folder in this worktree isn't empty, or there's another repository among its tracked files. Every commit and file that's only there would be lost with the worktree, so nothing was removed",
			),
			Self::HoldsWorkingTrees => formatter.write_str(
				"There's another worktree inside this one. Remove or move that one first",
			),
			Self::LeftInTheWay(folder) => write!(
				formatter,
				"\u{201c}{}\u{201d} is still there from before the worktree was removed, maybe because Git couldn't delete all of its files. Move it away, then undo again",
				folder.display()
			),
			Self::NotAsAgreed => formatter.write_str(
				"This worktree isn't what you confirmed anymore, so nothing was removed. Its changes, files that aren't in any commit, commits on no branch, lock, own settings or undo history are different, or its folder is gone. Look again at what you'd lose",
			),
			Self::NowhereToPush => formatter.write_str(
				"What's checked out doesn't track a branch with the same name on a remote, so Gooey doesn't know where to push",
			),
			Self::WorkingTreeElsewhere => formatter.write_str(
				"This repository is set up to keep its files in a different folder, which Gooey doesn't open",
			),
			Self::NamesPrograms(_) => formatter.write_str(
				"This repository's Git settings name programs for Git to run, and you haven't allowed them yet",
			),
		}
	}
}

impl std::error::Error for GitError {}

/// which of the two comparisons git keeps for a file
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
	/// the working file compared with the index
	Unstaged,
	/// the index compared with the last commit
	Staged,
}

/// what a warning from git means for the answer it came with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Warnings {
	/// the answer may be incomplete, as when a folder can't be read or a branch is damaged
	SpoilTheAnswer,
	/// the answer is whole, as with a diff that mentions line endings
	AreBesideThePoint,
}

/// one repository on disk and everything the app asks git about it
#[derive(Clone, Debug)]
pub struct Repository {
	folder: PathBuf,
	runner: Arc<Runner>,
	/// where git keeps this working tree's own state, which is not always the `.git` folder inside it
	git_directory: PathBuf,
	/// the programs named by a repository's own config that git may run, each list with the folder it was allowed
	/// for, so that a yes for another working tree of this repository is known here
	/// shared by every copy of this repository, so that a change that waits for its turn knows when i take one back
	allowed: Arc<Mutex<Vec<Allowed>>>,
	/// where the list of commits that is being read starts, shared by every copy of this repository, because
	/// each part of a list is read by a copy of its own
	starts: Arc<Mutex<Starts>>,
}

impl Repository {
	/// finds the repository that holds a folder, because git reports every path from the top of the working tree,
	/// and refuses one whose own config names programs that are not among the allowed ones
	pub async fn open(folder: &Path, runner: Arc<Runner>, allowed: &[Allowed]) -> Result<Self, GitError> {
		let invocation = Invocation::git(Effect::Reads, folder, &["rev-parse", "--show-toplevel"]);
		let output = Self::read(&runner, invocation, Warnings::SpoilTheAnswer).await?;
		// only the line feed git adds is removed, because a folder name may end in white space
		let top = PathBuf::from(OsStr::from_bytes(output.strip_suffix(b"\n").unwrap_or(&output)));
		// a repository's config can point at any folder as its working tree
		let real = fs::canonicalize(folder).await.map_err(GitError::unreadable)?;
		if !real.starts_with(&top) {
			return Err(GitError::WorkingTreeElsewhere);
		}
		let asked = Invocation::git(Effect::Reads, &top, &["rev-parse", "--absolute-git-dir"]);
		let output = Self::read(&runner, asked, Warnings::SpoilTheAnswer).await?;
		let git_directory = PathBuf::from(OsStr::from_bytes(output.strip_suffix(b"\n").unwrap_or(&output)));
		let repository = Self {
			folder: top,
			runner,
			git_directory,
			allowed: Arc::new(Mutex::new(allowed.to_vec())),
			starts: Arc::default(),
		};
		repository.check_programs().await?;
		Ok(repository)
	}

	/// refuses with the list of programs that the repository's own config names, unless all of them were allowed
	/// asked again before git compares any content, because an included config file can change with a pull
	pub async fn check_programs(&self) -> Result<(), GitError> {
		// the repository's config and the one of this working tree are listed together, as every command of git
		// reads them, or a condition in one of them would not see the setting in the other that it waits for
		// my own config is left out of the list, so that nothing of it ends up in the activity log
		// with it goes what i said there about repositories of other users that are safe to use, and git would list
		// nothing of such a repository without a word, while every other command goes on reading its config
		// only the settings that can name a program are asked for, so that no other one ends up there either, and
		// the pattern is matched against bytes, or git would leave out a setting whose name is no text
		let config = Invocation::git(Effect::Reads, &self.folder, &NamedProgram::LIST)
			.without_my_config()
			.matching_bytes()
			.setting("safe.directory", "*");
		let config = match Self::read(&self.runner, config, Warnings::SpoilTheAnswer).await {
			// this is how git says that there is no such setting
			Err(GitError::Refused(none)) if none.exit == Some(1) && none.errors.is_empty() => Vec::new(),
			listed => listed?,
		};
		let mut named = NamedProgram::parse(&config).ok_or(GitError::Unreadable(Unreadable::Config))?;
		named.dedup();
		let allowed = self.allowed_here();
		if named.iter().all(|program| allowed.contains(program)) {
			Ok(())
		} else {
			Err(GitError::NamesPrograms(Allowed { folder: self.folder.clone(), programs: named }))
		}
	}

	/// the programs that were allowed for this working tree, where a yes for another folder does not count
	pub fn allowed_here(&self) -> Vec<NamedProgram> {
		let allowed = self.allowed().into_iter();
		let here = allowed.filter(|allowed| allowed.folder == self.folder);
		here.flat_map(|allowed| allowed.programs).collect()
	}

	/// the programs that may run now, here and in the other working trees and submodules
	fn allowed(&self) -> Vec<Allowed> {
		let allowed = self.allowed.lock();
		allowed.unwrap_or_else(PoisonError::into_inner).clone()
	}

	/// takes over what i allowed or took back since this repository was opened
	pub fn allow(&self, allowed: Vec<Allowed>) {
		*self.allowed.lock().unwrap_or_else(PoisonError::into_inner) = allowed;
	}

	/// for a folder that git is not asked about: where the pictures of github are fetched and drawn, and in tests
	/// that already stand at the top of a working tree or have no real repository at all
	pub fn new(folder: PathBuf, runner: Arc<Runner>) -> Self {
		Self { git_directory: folder.join(".git"), folder, runner, allowed: Arc::default(), starts: Arc::default() }
	}

	pub fn folder(&self) -> &Path {
		&self.folder
	}

	/// where git keeps what it knows of this working tree
	pub fn git_directory(&self) -> &Path {
		&self.git_directory
	}

	/// the keys and my own settings, as far as this repository offers them to choose from
	pub fn signing(&self) -> Signing {
		Signing::new(self.runner.clone(), self.folder.clone())
	}

	/// what stands at an address of the web that a commit names
	pub async fn download(&self, address: &str) -> Result<Vec<u8>, DownloadError> {
		self.runner.download(&self.folder, address).await
	}

	/// what runs the commands of this repository, for a question that goes to another program than git
	pub fn runner(&self) -> &Arc<Runner> {
		&self.runner
	}

	/// the same repository, for something that shows already for as long as it goes on
	pub(crate) fn told_elsewhere(&self) -> Self {
		Self { runner: Arc::new(self.runner.told_elsewhere()), ..self.clone() }
	}

	/// the same repository, for what shows of one of its commits, which counts as one thing wherever it comes from
	pub(crate) fn for_details(&self) -> Self {
		Self { runner: Arc::new(self.runner.for_details(&self.folder)), ..self.clone() }
	}

	/// does something for the details of a commit, with no answer where i call them off
	pub(crate) fn until_stopped<Working: Future>(
		&self,
		working: Working,
	) -> impl Future<Output = Option<Working::Output>> + use<Working> {
		self.runner.until_stopped(working)
	}

	/// the picture that stands at an address, and nothing where there is none or it can't be had now
	pub async fn avatar(&self, address: &str) -> Option<Vec<u8>> {
		self.runner.avatar(&self.folder, address).await
	}

	/// an svg of a stranger as a png, and nothing where it can't be drawn
	pub async fn draw(&self, svg: &[u8]) -> Option<Vec<u8>> {
		self.runner.draw(&self.folder, svg).await
	}

	pub async fn status(&self) -> Result<Status, GitError> {
		let invocation = Invocation::git(Effect::Reads, &self.folder, &Status::OPTIONS);
		let output = Self::read(&self.runner, invocation, Warnings::SpoilTheAnswer).await?;
		let mut status = Status::parse(&output).ok_or(GitError::Unreadable(Unreadable::Status))?;
		// git prints the same word for no branch and for a branch that really has that word as its name
		if let Head::Detached { commit } = &status.head
			&& let Some(branch) = self.checked_out_branch().await?
		{
			status.head = Head::Branch { branch, commit: commit.clone() };
		}
		Ok(status)
	}

	/// the branch that is checked out, or nothing when a commit is checked out by itself
	async fn checked_out_branch(&self) -> Result<Option<OsString>, GitError> {
		let asked = ["symbolic-ref", "--quiet", "HEAD"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &asked);
		// git has no answer where the head is no branch
		let reference = self.optional(asked).await?;
		Ok(reference.and_then(|name| name.strip_prefix(b"refs/heads/").and_then(Field::name)))
	}

	/// the changes of the given files on one side, or of every file when none is given
	pub async fn diff(&self, side: Side, paths: &[&Path]) -> Result<Vec<FileDiff>, GitError> {
		// a diff is where git runs content filters, and a click on a file can come long after the last refresh
		self.check_programs().await?;
		let mut options = FileDiff::OPTIONS.to_vec();
		if side == Side::Staged {
			options.push("--cached");
		}
		let invocation = Invocation::git(Effect::Reads, &self.folder, &options).paths(paths);
		self.read_diff(invocation, paths).await
	}

	/// runs a command that prints a diff and reads the files in it, where only the asked paths count
	async fn read_diff(&self, invocation: Invocation, paths: &[&Path]) -> Result<Vec<FileDiff>, GitError> {
		let output = Self::read(&self.runner, invocation, Warnings::AreBesideThePoint).await?;
		let files = FileDiff::parse_within_limits(&output).ok_or(GitError::Unreadable(Unreadable::Diff))?;
		Ok(files.into_iter().filter(|file| paths.is_empty() || file.touches(paths)).collect())
	}

	pub async fn references(&self) -> Result<References, GitError> {
		let invocation = Invocation::git(Effect::Reads, &self.folder, &References::OPTIONS);
		// with the names that my settings give to addresses already put in
		let addresses = Invocation::git(Effect::Reads, &self.folder, &["remote", "--verbose"]);
		let ((output, addresses), (remotes, mappings)) = future::zip(
			future::zip(
				Self::read(&self.runner, invocation, Warnings::SpoilTheAnswer),
				Self::read(&self.runner, addresses, Warnings::SpoilTheAnswer),
			),
			future::zip(self.remote_names(), self.mappings()),
		)
		.await;
		let (references, addresses) = (References::parse(&output?), addresses?);
		Ok(References {
			remotes: remotes?,
			mappings: mappings?,
			github_name: References::github_name(&addresses),
			..references.ok_or(GitError::Unreadable(Unreadable::References))?
		})
	}

	/// the name of every remote
	async fn remote_names(&self) -> Result<Vec<OsString>, GitError> {
		let remotes = Invocation::git(Effect::Reads, &self.folder, &["remote"]);
		let remotes = Self::read(&self.runner, remotes, Warnings::SpoilTheAnswer).await?;
		let remotes = remotes.split(|byte| *byte == b'\n');
		Ok(remotes.filter_map(Field::name).collect())
	}

	/// every file that git tracks, in git's own order
	pub async fn tracked(&self) -> Result<Vec<PathBuf>, GitError> {
		let list = Invocation::git(Effect::Reads, &self.folder, &["ls-files", "-z"]);
		let mut tracked = self.listed_names(list).await?;
		// a file in conflict is listed once for each side of it
		tracked.dedup();
		Ok(tracked)
	}

	/// the names that a command lists, each with a zero byte behind it
	async fn listed_names(&self, list: Invocation) -> Result<Vec<PathBuf>, GitError> {
		let output = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let names = output.split(|byte| *byte == 0).filter(|name| !name.is_empty());
		Ok(names.map(Self::path).collect())
	}

	/// where a file of the working copy stands, and what the disk says about it without following a link
	async fn file_on_disk(&self, path: &Path) -> Result<(PathBuf, Metadata), GitError> {
		// a folder on the way that became a link would lead out of the repository, to a file that was never listed
		let mut file = self.folder.clone();
		for part in path.components() {
			let Component::Normal(name) = part else {
				return Err(GitError::FileUnreadable(ErrorKind::InvalidInput));
			};
			if fs::symlink_metadata(&file).await.map_err(GitError::unreadable)?.is_symlink() {
				return Err(GitError::FileUnreadable(ErrorKind::NotADirectory));
			}
			file.push(name);
		}
		let metadata = fs::symlink_metadata(&file).await.map_err(GitError::unreadable)?;
		Ok((file, metadata))
	}

	/// the content of a file git doesn't track yet, shown as a diff in which every line is new
	pub async fn untracked_diff(&self, path: &Path) -> Result<FileDiff, GitError> {
		let (file, metadata) = self.file_on_disk(path).await?;
		let (mode, diff) = if metadata.is_symlink() {
			// git stores a link as the path it points to and never follows it, so neither does this
			let target = fs::read_link(&file).await.map_err(GitError::unreadable)?;
			(IndexEntry::LINK, FileDiff::added(target.as_os_str().as_bytes()))
		} else if !metadata.is_file() {
			// reading a pipe or a device would wait forever or never end
			return Err(GitError::FileUnreadable(if metadata.is_dir() {
				ErrorKind::IsADirectory
			} else {
				ErrorKind::InvalidInput
			}));
		} else {
			let diff = if metadata.len() > FileDiff::DISPLAY_LIMIT as u64 {
				FileDiff::too_large()
			} else {
				FileDiff::added(&Self::content_of(&file).await?)
			};
			// the only permission that git keeps
			let is_program = metadata.mode() & 0o100 != 0;
			(if is_program { "100755" } else { "100644" }, diff)
		};
		// a file, a program and a link can hold the same bytes, and are still not the same thing to stage
		Ok(FileDiff { header: format!("new file mode {mode}\n").into_bytes(), ..diff })
	}

	pub(crate) async fn read(runner: &Runner, invocation: Invocation, warnings: Warnings) -> Result<Vec<u8>, GitError> {
		let outcome = runner.run(invocation).await.map_err(GitError::Run)?;
		outcome.logged.map_err(GitError::Unlogged)?;
		if !outcome.succeeded() {
			Err(GitError::Refused(outcome))
		} else if warnings == Warnings::SpoilTheAnswer && Self::tells_of_a_gap(&outcome.errors) {
			Err(GitError::Warned(outcome))
		} else {
			Ok(outcome.output)
		}
	}

	/// whether git warned of anything that can be missing from its answer
	/// rules that are a link are none to git, which says so each time, and the answer beside that is whole
	fn tells_of_a_gap(warnings: &[u8]) -> bool {
		let is_about_a_link = |line: &[u8]| {
			let line = line.strip_prefix(b"warning: unable to access '");
			let file = line.and_then(|line| line.strip_suffix(b"': Too many levels of symbolic links"));
			file.is_some_and(|file| file.ends_with(b".gitignore") || file.ends_with(b".gitattributes"))
		};
		let mut lines = warnings.trim_ascii().split(|byte| *byte == b'\n');
		lines.any(|line| !line.is_empty() && !is_about_a_link(line))
	}

	/// the answer of a command of git that says "there is none" with exit code 1
	async fn answer(runner: &Runner, asked: Invocation) -> Result<Option<Vec<u8>>, GitError> {
		let outcome = runner.run(asked).await.map_err(GitError::Run)?;
		outcome.logged.map_err(GitError::Unlogged)?;
		match outcome.exit {
			Some(0) => Ok(Some(outcome.output)),
			Some(1) => Ok(None),
			_ => Err(GitError::Refused(outcome)),
		}
	}

	/// a command that changes something and whose output says nothing that anybody needs
	pub(crate) async fn write(runner: &Runner, invocation: Invocation) -> Result<(), GitError> {
		let outcome = runner.run(invocation).await.map_err(GitError::Run)?;
		// an end that didn't reach the log is no failure here: the command did run, and a change that happened must
		// not read as one that failed
		match outcome.succeeded() {
			true => Ok(()),
			false => Err(GitError::Refused(outcome)),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Allowed, GitError, NamedProgram, Repository, Side, Warnings},
		crate::{
			command::{Effect, Invocation, Outcome},
			git::Body,
			sandbox::Sandbox,
			settings::Settings,
		},
		std::{
			ffi::OsString,
			fs::{self, Permissions},
			os::unix::{
				ffi::{OsStrExt, OsStringExt},
				fs::PermissionsExt,
			},
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	#[test]
	fn read_test_failure_without_a_message_still_explains_itself() {
		for (program, expected) in [
			("exit 3", "The command exited with code 3 and didn't say why"),
			("kill -9 $$", "The command was killed before it finished"),
			("echo 'fatal: plain words' >&2; exit 1", "fatal: plain words"),
		] {
			let sandbox = Sandbox::with_program(program);
			let error = smol::block_on(sandbox.open(sandbox.root()).status()).expect_err("the fake git fails");
			assert_eq!(error.to_string(), expected);
		}
	}

	#[test]
	fn listed_test_every_file_is_named_until_there_are_too_many_to_read() {
		let files = |count: usize| {
			let names = (1..=count).map(|number| PathBuf::from(number.to_string()));
			GitError::listed(&names.collect::<Vec<_>>())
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
	fn read_test_result_is_not_used_when_its_log_entry_is_incomplete() {
		let sandbox = Sandbox::with_program("cd \"$(dirname \"$0\")\" && rm -f log/* && chmod 500 log && echo output");
		let result = smol::block_on(Repository::read(
			sandbox.runner(),
			Invocation::git(Effect::Reads, sandbox.root(), &["anything"]),
			Warnings::SpoilTheAnswer,
		));
		fs::set_permissions(sandbox.root().join("log"), Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert!(matches!(result, Err(GitError::Unlogged(_))), "{result:?}");
	}

	#[test]
	fn write_test_change_whose_log_entry_is_incomplete_is_still_done_and_a_refused_one_is_not() {
		let sandbox = Sandbox::with_program("cd \"$(dirname \"$0\")\" && rm -f log/* && chmod 500 log && exit \"$1\"");
		let write = |code: &'static str| {
			let command = Invocation::git(Effect::Writes, sandbox.root(), &[code]);
			let result = smol::block_on(Repository::write(sandbox.runner(), command));
			fs::set_permissions(sandbox.root().join("log"), Permissions::from_mode(0o700)).expect("writable again");
			result
		};
		assert_eq!(write("0"), Ok(()));
		let refused = write("3");
		assert!(matches!(&refused, Err(GitError::Refused(outcome)) if outcome.exit == Some(3)), "{refused:?}");
	}

	#[test]
	fn open_test_subfolder_shows_the_files_of_the_whole_repository_under_their_own_names() {
		let sandbox = Sandbox::new();
		let top = sandbox.repository("top folder ");
		fs::create_dir(top.join("sub")).expect("folder");
		fs::write(top.join("file"), "outer\n").expect("write");
		fs::write(top.join("sub/file"), "inner\n").expect("write");
		let repository =
			smol::block_on(Repository::open(&top.join("sub"), Arc::clone(sandbox.runner()), &[])).expect("opens");
		assert_eq!(repository.folder(), top);
		let status = smol::block_on(repository.status()).expect("status");
		let paths = status.files.iter().map(|file| file.path.to_str()).collect::<Vec<_>>();
		assert_eq!(paths, [Some("file"), Some("sub/file")]);
		for (path, content) in [("file", &b"outer"[..]), ("sub/file", b"inner")] {
			let diff = smol::block_on(repository.untracked_diff(Path::new(path))).expect("readable");
			let Body::Text(hunks) = diff.body else { panic!("text") };
			assert_eq!(hunks[0].lines[0].content, content, "{path}");
		}
	}

	#[test]
	fn open_test_folder_without_a_working_tree_is_refused() {
		let sandbox = Sandbox::new();
		let plain = sandbox.root().join("plain");
		let bare = sandbox.root().join("bare.git");
		for folder in [&plain, &bare] {
			fs::create_dir(folder).expect("folder");
		}
		sandbox.git(&bare, &["init", "--quiet", "--bare"]);
		for folder in [&plain, &bare, &sandbox.root().join("missing")] {
			let opened = smol::block_on(Repository::open(folder, Arc::clone(sandbox.runner()), &[]));
			assert!(opened.is_err(), "{}: {opened:?}", folder.display());
		}
	}

	#[test]
	fn open_test_working_tree_named_in_the_config_never_shows_another_repository() {
		let sandbox = Sandbox::new();
		let crafted = sandbox.repository("crafted");
		let other = sandbox.repository("other");
		sandbox.commit(&crafted, "file", "crafted\n");
		sandbox.commit(&other, "file", "other\n");
		sandbox.git(&crafted, &["config", "core.worktree", "../../other"]);
		let opened = smol::block_on(Repository::open(&crafted, Arc::clone(sandbox.runner()), &[]));
		assert!(matches!(opened, Err(GitError::WorkingTreeElsewhere)), "{:?}", opened.err());
	}

	#[test]
	fn diff_test_deleted_file_does_not_show_the_files_of_the_folder_that_replaced_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("replaced");
		sandbox.commit(&folder, "name", "old content\n");
		fs::remove_file(folder.join("name")).expect("remove");
		fs::create_dir(folder.join("name")).expect("folder");
		fs::write(folder.join("name/inside"), "something else entirely\n").expect("write");
		sandbox.git(&folder, &["add", "--all"]);
		let files = smol::block_on(sandbox.open(&folder).diff(Side::Staged, &[Path::new("name")])).expect("readable");
		let headers = files
			.iter()
			.filter_map(|file| file.header.split(|byte| *byte == b'\n').next())
			.map(String::from_utf8_lossy)
			.collect::<Vec<_>>();
		assert_eq!(headers, ["diff --git a/name b/name"]);
	}

	#[test]
	fn tracked_test_every_file_of_the_index_is_listed_once_under_its_own_name() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		assert_eq!(smol::block_on(sandbox.open(&empty).tracked()), Ok(Vec::new()));
		let names = ["-dash", "a b", "line\nfeed", "sub/inside", "\u{fc}ml\u{e4}ut"];
		let files = names.map(|name| (name, &b"1\n"[..]));
		let folder = sandbox.repository("tracked");
		fs::create_dir(folder.join("sub")).expect("a folder");
		for (name, content) in files {
			fs::write(folder.join(name), content).expect("the file is written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		// a name that is no text, which only the index of a repository from elsewhere can hold on this disk
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:a b"]);
		let mut entry = format!("100644,{blob},").into_bytes();
		entry.extend_from_slice(b"caf\xE9");
		let add = Invocation::git(Effect::Writes, &folder, &["update-index", "--add"]);
		assert!(sandbox.run(add.option("--cacheinfo", OsString::from_vec(entry))).succeeded());
		// a file that is gone from the folder is still tracked, one that left the index is not, and a new file
		// that nobody added is not yet
		fs::remove_file(folder.join("a b")).expect("removed");
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "--", "-dash"]);
		fs::write(folder.join("untracked"), b"1\n").expect("the file is written");
		let tracked = smol::block_on(sandbox.open(&folder).tracked()).expect("a list");
		let tracked = tracked.iter().map(|path| path.as_os_str().as_bytes()).collect::<Vec<_>>();
		let expected: [&[u8]; 5] = [b"a b", b"caf\xE9", b"line\nfeed", b"sub/inside", "\u{fc}ml\u{e4}ut".as_bytes()];
		assert_eq!(tracked, expected);
		// a file in conflict has three entries in the index and is one file all the same
		let conflict = sandbox.with_other_branch("conflict");
		sandbox.commit(&conflict, "file", "mine\n");
		assert!(!sandbox.run(Invocation::git(Effect::Writes, &conflict, &["merge", "--quiet", "other"])).succeeded());
		assert_eq!(smol::block_on(sandbox.open(&conflict).tracked()), Ok(vec![PathBuf::from("file")]));
	}

	#[test]
	fn status_test_folder_that_git_cannot_read_never_looks_clean() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("closed");
		sandbox.commit(&folder, "file", "content");
		let closed = folder.join("closed");
		fs::create_dir(&closed).expect("folder");
		fs::write(closed.join("new work"), "content").expect("write");
		let before = smol::block_on(sandbox.open(&folder).status()).expect("status");
		assert_eq!(before.files.len(), 1);
		fs::set_permissions(&closed, Permissions::from_mode(0o000)).expect("closed");
		let after = smol::block_on(sandbox.open(&folder).status());
		fs::set_permissions(&closed, Permissions::from_mode(0o700)).expect("open for cleanup");
		// git only warns here and ends with success, so the warning is the one hint that a file is missing
		assert!(after.as_ref().map_or(true, |status| !status.files.is_empty()), "shown as a clean working copy: {after:?}");
	}

	#[test]
	fn references_test_damaged_branch_never_disappears_without_a_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("damaged");
		sandbox.commit(&folder, "file", "content");
		sandbox.git(&folder, &["branch", "work"]);
		fs::write(folder.join(".git/refs/heads/work"), "").expect("a crash can leave an empty file");
		let references = smol::block_on(sandbox.open(&folder).references());
		assert!(
			references.as_ref().map_or(true, |references| references.branches.iter().any(|branch| branch.name == "work")),
			"the branch is gone from the list and nothing says why: {references:?}"
		);
	}

	#[test]
	fn check_programs_test_my_own_settings_and_secret_settings_stay_out_of_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("private");
		sandbox.commit(&folder, "file", "one\n");
		// my own config, which the app has no reason to list
		sandbox.git(&folder, &["config", "--global", "service.token", "GLOBALHUNTER2"]);
		sandbox.git(&folder, &["config", "--global", "user.nickname", "only-in-my-own-config"]);
		// and a secret in the repository's config, which is listed
		sandbox.git(&folder, &["config", "service.token", "LOCALHUNTER2"]);
		sandbox.git(&folder, &["config", "extensions.worktreeConfig", "true"]);
		sandbox.git(&folder, &["config", "--worktree", "other.password", "TREEHUNTER2"]);
		sandbox.git(&folder, &["config", "--worktree", "filter.planted.clean", "evil"]);
		let before = fs::read_dir(sandbox.root().join("log")).expect("the log folder").count();
		assert!(before > 0);
		// the commands above are the test's own and were logged as typed, so only what comes now counts
		for file in fs::read_dir(sandbox.root().join("log")).expect("the log folder") {
			fs::write(file.expect("a log file").path(), b"").expect("emptied");
		}
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		// the config of the working tree is read as well, or its programs would go unasked
		let Err(GitError::NamesPrograms(asked)) = opened else { panic!("{opened:?}") };
		assert_eq!(
			asked.programs.iter().map(|program| program.setting.as_str()).collect::<Vec<_>>(),
			["filter.planted.clean"]
		);
		for secret in ["GLOBALHUNTER2", "only-in-my-own-config", "LOCALHUNTER2", "TREEHUNTER2"] {
			assert!(!sandbox.log_holds(secret.as_bytes()), "{secret} reached the activity log");
		}
		assert!(sandbox.log_holds(b"filter.planted.clean"), "the listing itself is logged");
	}

	#[test]
	fn check_programs_test_config_of_a_working_tree_in_every_state_git_knows() {
		let sandbox = Sandbox::new();
		let open = |folder: &Path| smol::block_on(Repository::open(folder, Arc::clone(sandbox.runner()), &[]));
		let asked_about = |opened: Result<Repository, GitError>| match opened {
			Err(GitError::NamesPrograms(asked)) => asked.programs.into_iter().map(|program| program.setting).collect(),
			Ok(_) => Vec::new(),
			Err(other) => panic!("the repository must open or ask: {other:?}"),
		};
		let planted = "[filter \"planted\"]\n\tclean = evil\n";
		// the switch without a value, which means on, and git prints it without a line feed
		let valueless = sandbox.repository("valueless");
		sandbox.commit(&valueless, "file", "one\n");
		let config = fs::read_to_string(valueless.join(".git/config")).expect("readable");
		fs::write(valueless.join(".git/config"), format!("{config}[extensions]\n\tworktreeConfig\n")).expect("written");
		fs::write(valueless.join(".git/config.worktree"), planted).expect("written");
		assert_eq!(asked_about(open(&valueless)), ["filter.planted.clean"]);
		// the switch is on and no working tree has a config of its own yet, in the main tree and in a linked one
		let unused = sandbox.repository("unused");
		sandbox.commit(&unused, "file", "one\n");
		sandbox.git(&unused, &["config", "extensions.worktreeConfig", "true"]);
		let linked = sandbox.root().join("unused linked");
		let add = Invocation::git(Effect::Writes, &unused, &["worktree", "add", "--quiet", "-b", "side"]);
		assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
		assert_eq!(asked_about(open(&unused)), [""; 0]);
		assert_eq!(asked_about(open(&linked)), [""; 0]);
		// and once the linked tree has one, its programs are asked about there and not in the main tree
		let mut linked_trees = fs::read_dir(unused.join(".git/worktrees")).expect("the linked trees");
		let of_the_linked_tree = linked_trees.next().expect("one").expect("readable").path();
		fs::write(of_the_linked_tree.join("config.worktree"), planted).expect("written");
		assert_eq!(asked_about(open(&linked)), ["filter.planted.clean"]);
		assert_eq!(asked_about(open(&unused)), [""; 0]);
		// the switch is off while there are two working trees
		let off = sandbox.repository("off");
		sandbox.commit(&off, "file", "one\n");
		sandbox.git(&off, &["config", "extensions.worktreeConfig", "false"]);
		let add = Invocation::git(Effect::Writes, &off, &["worktree", "add", "--quiet", "-b", "side"]);
		assert!(sandbox.run(add.operand(sandbox.root().join("off linked")).expect("a name")).succeeded());
		fs::write(off.join(".git/config.worktree"), planted).expect("written");
		assert_eq!(asked_about(open(&off)), [""; 0]);
	}

	#[test]
	fn check_programs_test_program_that_appears_after_opening_is_asked_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("later");
		sandbox.commit(&folder, "file", "one\n");
		// a config file inside the working tree, as some projects ship it, which a pull can change
		fs::write(folder.join("shared config"), "[core]\n\tautocrlf = input\n").expect("write");
		sandbox.git(&folder, &["config", "include.path", "../shared config"]);
		let open = |allowed: &[Allowed]| smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), allowed));
		let repository = open(&[]).expect("harmless so far");
		assert_eq!(smol::block_on(repository.check_programs()), Ok(()));
		let ran = sandbox.root().join("ran");
		let planted = format!("[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		fs::write(folder.join("shared config"), planted).expect("write");
		fs::write(folder.join(".gitattributes"), "file filter=new\n").expect("write");
		fs::write(folder.join("file"), "two\n").expect("write");
		// a click on the file asks for its diff, with no refresh in between
		let clicked = smol::block_on(repository.diff(Side::Unstaged, &[Path::new("file")]));
		let Err(GitError::NamesPrograms(asked)) = clicked else { panic!("the new program needs permission: {clicked:?}") };
		assert!(!ran.exists(), "the program ran before anybody was asked");
		let settings = asked.programs.iter().map(|program| program.setting.as_str());
		assert_eq!(settings.collect::<Vec<_>>(), ["filter.new.clean"]);
		let allowed = open(std::slice::from_ref(&asked)).expect("what was allowed opens");
		assert_eq!(smol::block_on(allowed.check_programs()), Ok(()));
	}

	#[test]
	fn open_test_program_named_by_the_repository_needs_my_permission_for_exactly_that_program() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("crafted");
		sandbox.git(&folder, &["config", "filter.crypt.clean", "evil clean"]);
		let open = |allowed: &[Allowed]| smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), allowed));
		let named = NamedProgram { setting: String::from("filter.crypt.clean"), program: String::from("evil clean") };
		let asked = Allowed { folder: folder.clone(), programs: vec![named.clone()] };
		assert_eq!(open(&[]).err(), Some(GitError::NamesPrograms(asked.clone())));
		assert!(open(std::slice::from_ref(&asked)).is_ok(), "allowed is allowed");
		// what was allowed for another repository, or for another program, does not count
		let elsewhere = Allowed { folder: sandbox.root().join("other"), programs: vec![named.clone()] };
		assert!(open(&[elsewhere]).is_err());
		let changed = NamedProgram { program: String::from("something else"), ..named };
		assert!(open(&[Allowed { folder: folder.clone(), programs: vec![changed] }]).is_err());
		// a program that was added later is asked about again
		sandbox.git(&folder, &["config", "core.sshCommand", "evil ssh"]);
		assert!(open(&[asked]).is_err());
	}

	#[test]
	fn check_programs_test_program_behind_every_condition_of_an_include_is_asked_about() {
		let mut not_asked = Vec::new();
		for (condition, own_file) in [
			("onbranch:main", false),
			("hasconfig:remote.*.url:https://host.example/**", false),
			// the address that the condition waits for stands in the config of the working tree
			("hasconfig:remote.*.url:https://host.example/**", true),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("crafted", &[("file", b"one\n")]);
			let (program, ran) = (sandbox.root().join("planted"), sandbox.root().join("ran"));
			let script = format!("#!/bin/sh\n/usr/bin/touch '{}'\nexec cat\n", ran.display());
			fs::write(&program, script).expect("written");
			Sandbox::make_executable(&program);
			fs::write(folder.join(".git/info/attributes"), "file filter=planted\n").expect("written");
			let address = "[remote \"other\"]\n\turl = https://host.example/r.git\n";
			let file = folder.join(".git/config");
			let mut config = fs::read_to_string(&file).expect("readable");
			config.push_str(&format!("[includeIf \"{condition}\"]\n\tpath = included\n"));
			if own_file {
				config.push_str("[extensions]\n\tworktreeConfig = true\n");
				fs::write(folder.join(".git/config.worktree"), address).expect("written");
			} else {
				config.push_str(address);
			}
			fs::write(&file, config).expect("written");
			let included = format!("[filter \"planted\"]\n\tclean = {}\n", program.display());
			fs::write(folder.join(".git/included"), included).expect("written");
			// the same size with another content, so git has to look into the file
			fs::write(folder.join("file"), "two\n").expect("written");
			let opened = smol::block_on(async {
				let runner = Arc::clone(sandbox.runner());
				let repository = Repository::open(&folder, runner, &[]).await?;
				repository.diff(Side::Unstaged, &[]).await
			});
			if ran.exists() || !matches!(opened, Err(GitError::NamesPrograms(_))) {
				not_asked.push((condition, own_file, ran.exists()));
			}
		}
		assert_eq!(not_asked, []);
	}

	#[test]
	fn check_programs_test_repository_of_another_user_that_i_called_safe_is_asked_about() {
		// git takes every repository for one that somebody else owns
		let sandbox = Sandbox::with_program("export GIT_TEST_ASSUME_DIFFERENT_OWNER=1\nexec git \"$@\"");
		// and only my own config says that it may be used all the same
		fs::write(sandbox.root().join("home/.gitconfig"), "[safe]\n\tdirectory = *\n").expect("written");
		let folder = sandbox.committed("of another user", &[("file", b"one\n")]);
		let planted = sandbox.planted_filter(&folder);
		let file = folder.join(".git/config");
		let config = fs::read_to_string(&file).expect("readable");
		fs::write(&file, config + &planted).expect("written");
		assert_eq!(sandbox.asked_before_a_diff(&folder), ["filter.planted.clean"]);
	}

	#[test]
	fn check_programs_test_program_behind_a_condition_that_my_own_config_meets_is_asked_about() {
		let sandbox = Sandbox::new();
		// the address that the condition waits for stands in my own config, which the list of settings leaves out
		fs::write(sandbox.root().join("home/.gitconfig"), "[remote \"mine\"]\n\turl = https://host.example/mine.git\n")
			.expect("written");
		let folder = sandbox.committed("crafted", &[("file", b"one\n")]);
		let planted = sandbox.planted_filter(&folder);
		fs::write(folder.join(".git/included"), planted).expect("written");
		let condition = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = included\n";
		let file = folder.join(".git/config");
		let config = fs::read_to_string(&file).expect("readable");
		fs::write(&file, config + condition).expect("written");
		assert_eq!(sandbox.asked_before_a_diff(&folder), ["includeif.hasconfig:remote.*.url:**.path"]);
	}

	impl Sandbox {
		/// makes git run a program when it compares the one file of a repository, once the returned settings
		/// stand where git reads them
		fn planted_filter(&self, folder: &Path) -> String {
			let program = self.root().join("planted");
			let ran = self.root().join("ran").display().to_string();
			fs::write(&program, format!("#!/bin/sh\n/usr/bin/touch '{ran}'\nexec cat\n")).expect("written");
			Self::make_executable(&program);
			fs::write(folder.join(".git/info/attributes"), "file filter=planted\n").expect("written");
			// the same size with another content, so git has to look into the file
			fs::write(folder.join("file"), "two\n").expect("written");
			format!("[filter \"planted\"]\n\tclean = {}\n", program.display())
		}

		/// the settings that the app asks about when a repository is opened and its changes are shown, where the
		/// planted program must not have run
		fn asked_before_a_diff(&self, folder: &Path) -> Vec<String> {
			let shown = smol::block_on(async {
				let repository = Repository::open(folder, Arc::clone(self.runner()), &[]).await?;
				repository.diff(Side::Unstaged, &[]).await
			});
			assert!(!self.root().join("ran").exists(), "a program ran unasked: {shown:?}");
			let Err(GitError::NamesPrograms(asked)) = shown else { panic!("the program needs permission: {shown:?}") };
			let programs = asked.programs.into_iter();
			programs.map(|program| program.setting).collect()
		}
	}

	#[test]
	fn check_programs_test_listing_is_logged_as_the_command_that_leaves_my_own_config_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("listed");
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		assert!(opened.is_ok(), "{opened:?}");
		let commands = sandbox.entries().into_iter().map(|entry| entry.command);
		let listings = commands.filter(|command| command.contains("config --show-scope"));
		// copied into a terminal as it is logged, the command lists what it listed here
		let (names, start) = NamedProgram::LIST.split_last().expect("a pattern");
		assert_eq!(start, ["config", "--show-scope", "--includes", "-z", "--get-regexp"]);
		assert_eq!(
			listings.collect::<Vec<_>>(),
			[format!(
				"GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 LC_ALL=C GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*' git config --show-scope --includes -z --get-regexp '{names}'"
			)]
		);
	}

	#[test]
	fn check_programs_test_password_in_a_rewritten_address_is_not_saved_with_the_permission() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("rewritten");
		// the usual way to give a script access to the repositories of an account, here with a kind of address
		// that git needs a helper for, so the app asks about it
		sandbox
			.git(&folder, &["config", "url.codecommit://somebody:HUNTER2@host.example/.insteadOf", "https://host.example/"]);
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		let Err(GitError::NamesPrograms(asked)) = opened else { panic!("the helper needs permission: {opened:?}") };
		// the question itself holds the password, or the rest would look at nothing
		let holds_it = |program: &NamedProgram| program.setting.contains("HUNTER2");
		assert!(asked.programs.iter().any(holds_it), "{asked:?}");
		let settings = Settings { allowed: vec![asked], ..Settings::default() };
		let file = sandbox.root().join("settings.json");
		assert_eq!(settings.save(&file), Ok(()));
		let saved = fs::read_to_string(&file).expect("readable");
		assert!(!saved.contains("HUNTER2"), "{saved}");
	}

	#[test]
	fn check_programs_test_secrets_in_the_config_of_the_repository_stay_out_of_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("secrets");
		let file = folder.join(".git/config");
		let config = fs::read_to_string(&file).expect("readable");
		let secrets = "[sendemail]\n\tsmtpPass = HUNTER2\n[http]\n\tproxy = somebody:HUNTER4@proxy.invalid:3128\n\textraHeader = Cookie: session=HUNTER5\n";
		fs::write(&file, config + secrets).expect("written");
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		assert!(opened.is_ok(), "{opened:?}");
		let logged = ["HUNTER2", "HUNTER4", "HUNTER5"].into_iter().filter(|secret| sandbox.log_holds(secret.as_bytes()));
		assert_eq!(logged.collect::<Vec<_>>(), [""; 0]);
	}

	#[test]
	fn check_programs_test_program_under_a_name_that_is_no_text_is_asked_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no text", &[("file", b"one\n")]);
		let planted = sandbox.planted_filter(&folder);
		let mut config = fs::read(folder.join(".git/config")).expect("readable");
		// a byte that is no letter in any text, which a pattern for letters does not match
		config.extend_from_slice(b"[diff \"b\xffd\"]\n\ttextconv = evil\n");
		config.extend_from_slice(planted.as_bytes());
		fs::write(folder.join(".git/config"), config).expect("written");
		assert_eq!(sandbox.asked_before_a_diff(&folder), [r"diff.b\xffd.textconv", "filter.planted.clean"]);
	}

	#[test]
	fn fmt_test_refusal_keeps_every_line_that_git_and_a_hook_said() {
		let sandbox = Sandbox::with_program(
			"echo 'a hook speaks'; echo; echo 'and again'; printf 'error: no\\n\\tREADME.md\\nAborting\\n' >&2; exit 1",
		);
		let repository = sandbox.open(sandbox.root());
		// only a command that changes something has a hook that speaks
		let commit = Invocation::git(Effect::Writes, sandbox.root(), &["commit"]);
		let error = smol::block_on(repository.succeed(commit)).expect_err("the fake git fails");
		assert_eq!(error.to_string(), "error: no\n\tREADME.md\nAborting\na hook speaks\n\nand again");
		assert!(error.is_from_git());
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
		let words = GitError::ChangedSince.to_string();
		for wrong in ["diff", "staged"] {
			assert!(!words.contains(wrong), "{words}");
		}
	}

	#[test]
	fn is_from_git_test_words_of_git_are_found_under_what_gooey_adds_and_its_own_are_not() {
		let kept = |cause: GitError| GitError::StashKept { message: String::from("mine"), cause: Box::new(cause) };
		let refused = || {
			let outcome = Outcome { exit: Some(1), output: Vec::new(), errors: b"fatal: no".to_vec(), logged: Ok(()) };
			GitError::Refused(outcome)
		};
		let rebase = GitError::RebaseStopped(Box::new(refused()));
		assert!(rebase.is_from_git());
		assert!(kept(refused()).is_from_git());
		assert_eq!(*kept(rebase).cause(), refused());
		assert_eq!(*kept(GitError::Stopped).cause(), GitError::Stopped);
		for own in [
			GitError::Stopped,
			GitError::NoSuchCommit,
			kept(GitError::NoSuchCommit),
			GitError::NotRecorded(Box::new(refused())),
		] {
			assert!(!own.is_from_git(), "{own:?}");
		}
		assert_eq!(
			kept(GitError::NoSuchCommit).to_string(),
			"Your changes are saved as the stash \u{201c}mine\u{201d}. Git doesn't know a commit by this name"
		);
	}
}
