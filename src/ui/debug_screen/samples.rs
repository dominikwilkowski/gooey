use {
	crate::{
		command::{BinaryError, InvocationError, LogError, Outcome, RunError},
		git::{
			Action, Allowed, AtStake, Done, FetchFrom, GitError, GoesWithRemote, Hooks, HostName, InProgress, Lands,
			LastCommit, LoginFailure, MergeCommit, NamedProgram, NewBranch, NewPattern, NewTag, NewWorktree, News,
			OfferedKey, Operation, Overwrite, OwnCommits, PatternFile, PullFrom, PushTo, Remote, Rewrite, Risk, SharedBranch,
			SignOff, Stash, StashedFile, Stopped, TreeBranch, Undoable, Unreadable, Upto, Worktree,
		},
		undo::JournalError,
		update::UpdateError,
		vcs::{Change, Commit, Conflict, FileDiff, FileState, FileStatus, Head, LineId, Place, RemoteBranch, Status},
	},
	std::{
		collections::BTreeSet,
		ffi::OsString,
		fmt::{Debug, Display},
		io::ErrorKind,
		path::PathBuf,
	},
};

/// lists samples of every variant of an enum, where one that is added later doesn't compile until it has its line
macro_rules! samples {
	($($variant:pat => $samples:expr,)*) => {{
		let _every_one_is_listed = |variant: &_| match variant {
			$($variant => {})*
		};
		let mut samples = Vec::new();
		$(samples.extend($samples);)*
		// tells the compiler what the match is about
		samples.iter().for_each(_every_one_is_listed);
		samples
	}};
}

/// something of everything that can happen, made up
pub struct Samples;

impl Samples {
	const HASH: &str = "3f1c9a7b2d4e5f60718293a4b5c6d7e8f9012345";
	const OTHER: &str = "90ab12cd34ef567890ab12cd34ef567890ab12cd";
	const ENTRY: u64 = crate::ui::session::Session::NO_ENTRY;

	/// the name that something has in the code
	pub fn name(sample: &impl Debug) -> String {
		let whole = format!("{sample:?}");
		let end = whole.find(|letter: char| !letter.is_ascii_alphanumeric()).unwrap_or(whole.len());
		String::from(&whole[..end])
	}

	/// its name in the code with the start of what the app says about it
	pub fn titled(sample: &(impl Debug + Display)) -> String {
		let words = sample.to_string();
		let line = words.lines().next().unwrap_or_default();
		let start = line.chars().take(90).collect::<String>();
		format!("{}: {start}", Self::name(sample))
	}

	pub fn path(name: &str) -> PathBuf {
		PathBuf::from(name)
	}

	pub fn refused(words: &str) -> GitError {
		GitError::Refused(Self::outcome(words))
	}

	pub fn outcome(words: &str) -> Outcome {
		Outcome { exit: Some(1), output: Vec::new(), errors: Vec::from(words), logged: Ok(()) }
	}

	pub fn rejected() -> GitError {
		Self::refused(
			"To github.com:somebody/something.git\n ! [rejected]        main -> main (non-fast-forward)\nerror: failed to push some refs to 'github.com:somebody/something.git'\nhint: Updates were rejected because the tip of your current branch is behind\nhint: its remote counterpart.\n",
		)
	}

	pub fn not_signed() -> GitError {
		Self::refused(
			"error: gpg failed to sign the data:\ngpg: signing failed: Inappropriate ioctl for device\nfatal: failed to write commit object\n",
		)
	}

	pub fn login_failure() -> GitError {
		let keys = [("id_ed25519", Some("ssh-ed25519")), ("id_old", None)];
		let keys = keys.map(|(file, kind)| OfferedKey {
			file: Self::path("/Users/somebody/.ssh").join(file),
			kind: kind.map(String::from),
		});
		let failure =
			LoginFailure::Refused { host: String::from("github.com"), keys: Some(Vec::from(keys)), is_kind: false };
		GitError::LoginFailed {
			failure,
			refusal: Box::new(Self::refused(
				"git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n",
			)),
		}
	}

	fn boxed() -> Box<GitError> {
		Box::new(Self::refused("fatal: something went wrong that Git has words for\n"))
	}

	fn host() -> Option<HostName> {
		HostName::try_from(String::from("git.example.com")).ok()
	}

	pub fn allowed() -> Allowed {
		let program =
			NamedProgram { setting: String::from("filter.crypt.clean"), program: String::from("/opt/tools/crypt --clean") };
		Allowed { folder: Self::path("/Users/somebody/project"), programs: vec![program] }
	}

	pub fn errors() -> Vec<GitError> {
		let host = Self::host;
		let path = || Self::path("src/main.rs");
		samples! {
			GitError::Run(_) => [
				GitError::Run(RunError::Log(LogError::Write(ErrorKind::StorageFull))),
				GitError::Run(RunError::Start(ErrorKind::NotFound)),
				GitError::Run(RunError::NotForThisMac),
				GitError::Run(RunError::Interrupted(ErrorKind::BrokenPipe)),
			],
			GitError::Refused(_) => [
				Self::refused("fatal: something went wrong that Git has words for\n"),
				Self::rejected(),
				Self::not_signed(),
				Self::refused("error: user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured\nfatal: failed to write commit object\n"),
				Self::refused("fatal: Unable to create '/project/.git/index.lock': File exists.\n"),
				Self::refused(&"remote: a very long answer that goes on and on\n".repeat(200)),
				Self::refused(""),
			],
			GitError::Warned(_) => [GitError::Warned(Self::outcome("warning: it worked, but look at this\n"))],
			GitError::Unlogged(_) => [GitError::Unlogged(LogError::Write(ErrorKind::PermissionDenied))],
			GitError::Unreadable(_) => [GitError::Unreadable(Unreadable::Status), GitError::Unreadable(Unreadable::Diff)],
			GitError::TooLargeToShow => [GitError::TooLargeToShow],
			GitError::FileUnreadable(_) => [GitError::FileUnreadable(ErrorKind::PermissionDenied)],
			GitError::WorkingTreeElsewhere => [GitError::WorkingTreeElsewhere],
			GitError::NamesPrograms(_) => [GitError::NamesPrograms(Self::allowed())],
			GitError::Invocation(_) => [GitError::Invocation(InvocationError::OperandLooksLikeOption)],
			GitError::Journal(_) => [
				GitError::Journal(JournalError::Damaged),
				GitError::Journal(JournalError::Linked),
				GitError::Journal(JournalError::Write(ErrorKind::StorageFull)),
			],
			GitError::ChangedSince => [GitError::ChangedSince],
			GitError::OnlyAsAWhole => [GitError::OnlyAsAWhole],
			GitError::Inseparable => [GitError::Inseparable],
			GitError::UndoStale(_) => [GitError::UndoStale(String::from("Commit"))],
			GitError::RemovalNotLogged(_) => [GitError::RemovalNotLogged(String::from("Commit"))],
			GitError::CopiesKept { .. } => [GitError::CopiesKept {
				refusal: Self::boxed(),
				files: vec![path()],
				copies: vec![Self::path("main.rs 1")],
				folder: Self::path("/Users/somebody/project/.git/gooey/copies"),
			}],
			GitError::LinkReplaced { .. } => [GitError::LinkReplaced {
				refusal: Self::boxed(),
				path: path(),
				target: Self::path("../elsewhere/main.rs"),
			}],
			GitError::UndoneInPart { .. } => [GitError::UndoneInPart {
				title: String::from("Discard 2 Files"),
				left_out: vec![(Vec::from(b"src/main.rs"), String::from("it changed since"))],
			}],
			GitError::UndoneUpTo { .. } => [GitError::UndoneUpTo {
				actions: 2,
				last: String::from("Commit"),
				here_only: false,
				refusal: Self::boxed(),
			}],
			GitError::HookFailedAfterwards(_) => [GitError::HookFailedAfterwards(Self::boxed())],
			GitError::AbortedInPart(_) => [GitError::AbortedInPart(Self::boxed())],
			GitError::UndoInterrupted(_) => [GitError::UndoInterrupted(String::from("Merge topic"))],
			GitError::OperationInProgress => [GitError::OperationInProgress],
			GitError::NotTheLastAction => [GitError::NotTheLastAction],
			GitError::NotRecorded(_) => [GitError::NotRecorded(Self::boxed())],
			GitError::Stopped => [GitError::Stopped],
			GitError::NowhereToPush => [GitError::NowhereToPush],
			GitError::OnlyOnThisBranch(_) => [GitError::OnlyOnThisBranch("topic".into())],
			GitError::NoSuchCommit => [GitError::NoSuchCommit],
			GitError::NothingToSaveIn => [GitError::NothingToSaveIn],
			GitError::UntrackedInTheWay(_) => [GitError::UntrackedInTheWay(path())],
			GitError::CanNotBeSaved(_) => [GitError::CanNotBeSaved(path())],
			GitError::FileUnwritable(_) => [GitError::FileUnwritable(ErrorKind::ReadOnlyFilesystem)],
			GitError::NotATagName => [GitError::NotATagName],
			GitError::NoSuchReference => [GitError::NoSuchReference],
			GitError::PointerReference => [GitError::PointerReference],
			GitError::CheckedOutInAnotherSpelling => [GitError::CheckedOutInAnotherSpelling],
			GitError::NameTaken => [GitError::NameTaken],
			GitError::NotABranchName => [GitError::NotABranchName],
			GitError::NoOneBranchToPull => [GitError::NoOneBranchToPull],
			GitError::IgnoredInTheWay(_) => [GitError::IgnoredInTheWay(path())],
			GitError::StagedInTheWay(_) => [GitError::StagedInTheWay(path())],
			GitError::ChangedInTheWay(_) => [GitError::ChangedInTheWay(path())],
			GitError::HiddenInTheWay(_) => [GitError::HiddenInTheWay(path())],
			GitError::LoginFailed { .. } => [Self::login_failure()],
			GitError::WroteOver { .. } => [GitError::WroteOver { refusal: Self::boxed(), files: vec![path()] }],
			GitError::ConflictWithStaged => [GitError::ConflictWithStaged],
			GitError::HardLinked => [GitError::HardLinked],
			GitError::WrittenMeanwhile(_) => [GitError::WrittenMeanwhile(path())],
			GitError::SavedMeanwhile(_) => [GitError::SavedMeanwhile(path())],
			GitError::MovedMeanwhile => [GitError::MovedMeanwhile],
			GitError::NotStarted => [GitError::NotStarted],
			GitError::NotAsked(_) => [GitError::NotAsked("Merge")],
			GitError::NoSuchStash => [GitError::NoSuchStash],
			GitError::NoLongerInProgress => [GitError::NoLongerInProgress],
			GitError::NotAPattern => [GitError::NotAPattern],
			GitError::NoPlainPatternFile => [GitError::NoPlainPatternFile],
			GitError::PatternFileTooLarge => [GitError::PatternFileTooLarge],
			GitError::PatternFileChanged => [GitError::PatternFileChanged],
			GitError::PatternsNotCheckedOut => [GitError::PatternsNotCheckedOut],
			GitError::InConflict => [GitError::InConflict],
			GitError::RebaseStopped(_) => [GitError::RebaseStopped(Self::boxed())],
			GitError::LeftWhileStopped => [GitError::LeftWhileStopped],
			GitError::RemoteBranchUnknown => [GitError::RemoteBranchUnknown],
			GitError::NotAsShown => [GitError::NotAsShown],
			GitError::PartOfTheHistory => [GitError::PartOfTheHistory],
			GitError::Grafted => [GitError::Grafted],
			GitError::AmendsAnother => [GitError::AmendsAnother],
			GitError::RebasesAnother => [GitError::RebasesAnother],
			GitError::ResetsAnother => [GitError::ResetsAnother],
			GitError::NameTakenThere => [GitError::NameTakenThere],
			GitError::OneFileThere => [GitError::OneFileThere],
			GitError::StillFollowsTheOldName(_) => [GitError::StillFollowsTheOldName(Self::boxed())],
			GitError::NoOpenSsh(_) => [GitError::NoOpenSsh(ErrorKind::NotFound)],
			GitError::Gpg(_) => [GitError::Gpg(BinaryError::Hangs)],
			GitError::SettingsChangedSince => [GitError::SettingsChangedSince],
			GitError::DecidedElsewhere(_) => [GitError::DecidedElsewhere(String::from("user.signingKey"))],
			GitError::NoSuchSigner => [GitError::NoSuchSigner],
			GitError::NotAPrincipal => [GitError::NotAPrincipal],
			GitError::NotAPublicKey => [GitError::NotAPublicKey],
			GitError::FileChangedSince(_) => [GitError::FileChangedSince(path())],
			GitError::NotAHost => [GitError::NotAHost],
			GitError::HostHasAKey { .. } => {
				host().map(|host| GitError::HostHasAKey { host, keys: vec![String::from("~/.ssh/id_ed25519")] })
			},
			GitError::HostTriesOthers { .. } => host().map(|host| GitError::HostTriesOthers {
				host,
				file: Self::path("/Users/somebody/.ssh/config"),
				line: Some(Box::new((12, String::from("IdentitiesOnly no")))),
			}),
			GitError::HostKeyGone(_) => [GitError::HostKeyGone(Self::path("/Users/somebody/.ssh/id_gone"))],
			GitError::LeadNotLast => [GitError::LeadNotLast],
			GitError::OpenSsh(_) => [GitError::OpenSsh(BinaryError::NoOpenSsh), GitError::OpenSsh(BinaryError::NoVersion)],
			GitError::NotAnIdentity => [GitError::NotAnIdentity],
			GitError::AuthorSetApart => [GitError::AuthorSetApart],
			GitError::FolderTaken => [GitError::FolderTaken],
			GitError::ClonedBeside(_) => [GitError::ClonedBeside(Self::path("/Users/somebody/project 2"))],
			GitError::MarkInAddress => [GitError::MarkInAddress],
			GitError::RemoteSetElsewhere => [GitError::RemoteSetElsewhere],
			GitError::SecretNotKept(_) => [GitError::SecretNotKept(String::from("origin"))],
			GitError::RemoteBranchesNotKept => [GitError::RemoteBranchesNotKept],
			GitError::BackInConflict => [GitError::BackInConflict],
			GitError::NotAllBack(_) => [GitError::NotAllBack(vec![path()])],
			GitError::NotTrashed(_) => [GitError::NotTrashed(vec![path()])],
			GitError::NotOpened(_) => [GitError::NotOpened(vec![path()])],
			GitError::StandsThereAgain(_) => [GitError::StandsThereAgain(path())],
			GitError::StandsInThePlace(_) => [GitError::StandsInThePlace(path())],
			GitError::StashKept { .. } => {
				[GitError::StashKept { message: String::from("before the merge"), cause: Self::boxed() }]
			},
			GitError::NotANewFolder => [GitError::NotANewFolder],
			GitError::NoSuchWorkingTree => [GitError::NoSuchWorkingTree],
			GitError::MainWorkingTree => [GitError::MainWorkingTree],
			GitError::OpenWorkingTree => [GitError::OpenWorkingTree],
			GitError::HoldsSubmodules => [GitError::HoldsSubmodules],
			GitError::HoldsWorkingTrees => [GitError::HoldsWorkingTrees],
			GitError::LeftInTheWay(_) => [GitError::LeftInTheWay(path())],
			GitError::NotAsAgreed => [GitError::NotAsAgreed],
			GitError::NoSuchSubmodule => [GitError::NoSuchSubmodule],
			GitError::SubmoduleNotNamed => [GitError::SubmoduleNotNamed],
			GitError::SubmoduleNotInitialized => [GitError::SubmoduleNotInitialized],
			GitError::SubmoduleInConflict => [GitError::SubmoduleInConflict],
			GitError::RecordedCommitMissing => [GitError::RecordedCommitMissing],
			GitError::WorkInFormerFolder(_) => [GitError::WorkInFormerFolder(Self::path("/Users/somebody/old"))],
		}
	}

	pub fn news() -> News {
		let branch = |name: &str, commit: &str| RemoteBranch { name: name.into(), commit: String::from(commit) };
		News::pretend(
			vec![branch("origin/main", Self::HASH), branch("origin/main", Self::OTHER)],
			vec![branch("origin/new-idea", Self::OTHER)],
		)
	}

	pub fn done() -> Vec<Done> {
		let title = || String::from("Commit");
		let files = || vec![Self::path("src/main.rs"), Self::path("README.md")];
		let next = || Undoable { entries: vec![Self::ENTRY], title: title() };
		let entry = Self::ENTRY;
		samples! {
			Done::Quietly => [Done::Quietly],
			Done::Widened => [Done::Widened],
			Done::Committed(_) => [Done::Committed(entry)],
			Done::Concluded => [Done::Concluded],
			Done::Amended(_) => [Done::Amended(entry)],
			Done::Pulled(_) => [Done::Pulled(entry)],
			Done::PulledFirst => [Done::PulledFirst],
			Done::Pushed => [Done::Pushed],
			Done::PushedTo(_) => [Done::PushedTo(Self::place("main"))],
			Done::Found(_) => [Done::Found(Self::news())],
			Done::Pruned(_) => [Done::Pruned(entry)],
			Done::Deleted(_) => [Done::Deleted(entry)],
			Done::Merged(_) => [Done::Merged(entry)],
			Done::CheckedOut(_) => [Done::CheckedOut(entry)],
			Done::Picked(_) => [Done::Picked(entry)],
			Done::Reverted(_) => [Done::Reverted(entry)],
			Done::Rebased(_) => [Done::Rebased(entry)],
			Done::Reset(_) => [Done::Reset(entry)],
			Done::Discarded(_) => [Done::Discarded(entry)],
			Done::Stashed(_) => [Done::Stashed(entry)],
			Done::NothingStashed => [Done::NothingStashed],
			Done::Applied(_) => [Done::Applied(entry)],
			Done::AppliedWithConflicts { .. } => {
				[Done::AppliedWithConflicts { entry, files: files(), left: Vec::new(), skipped: files() }]
			},
			Done::StillTracked { .. } => [Done::StillTracked { entry, files: files() }],
			Done::Configured(_) => [Done::Configured(entry)],
			Done::Initialized(_) => [Done::Initialized(entry)],
			Done::Updated(_) => [Done::Updated(entry)],
			Done::WroteOver { .. } => [Done::WroteOver { entry: Some(entry), files: files() }],
			Done::Undone(_) => [Done::Undone(title())],
			Done::UndoneHereOnly(_) => [Done::UndoneHereOnly(title())],
			Done::UndoneTo { .. } => [Done::UndoneTo { actions: 3, last: title(), here_only: false }],
			Done::NothingLeft { .. } => [Done::NothingLeft { title: title(), has_happened: true, next: next() }],
			Done::NothingToUndo => [Done::NothingToUndo],
			Done::GitSays(_) => [Done::GitSays(String::from("Already up to date."))],
		}
	}

	pub fn place(branch: &str) -> Place {
		Place { remote: "origin".into(), branch: format!("refs/heads/{branch}").into() }
	}

	fn push_to(branch: &str) -> PushTo {
		PushTo {
			branch: format!("refs/heads/{branch}").into(),
			place: Self::place(branch),
			fetched_as: Some(format!("refs/remotes/origin/{branch}").into()),
			tags: false,
			follows: false,
			hooks: Hooks::Run,
		}
	}

	pub fn push() -> Action {
		Action::Push(Self::push_to("main"))
	}

	pub fn commit() -> Action {
		Action::Commit(String::from("A made up commit"), SignOff::No, Hooks::Run)
	}

	pub fn commits() -> Vec<Commit> {
		let commit = |hash: &str, subject: &str| Commit {
			hash: String::from(hash),
			author: "Debra Bugg".into(),
			email: "debra@example.com".into(),
			subject: subject.into(),
			authored: Some(1_798_675_200),
			..Commit::default()
		};
		vec![commit(Self::HASH, "Say hello to everybody"), commit(Self::OTHER, "Stop shouting")]
	}

	pub fn overwrite(on_main: bool) -> Overwrite {
		Overwrite {
			push: Self::push_to(if on_main { "main" } else { "topic" }),
			sends: String::from(Self::HASH),
			expects: String::from(Self::OTHER),
			replaces: Self::commits(),
			on_main,
		}
	}

	pub fn shared(on_main: bool) -> SharedBranch {
		let name = if on_main { "main" } else { "topic" };
		SharedBranch {
			name: format!("origin/{name}").into(),
			place: Self::place(name),
			commit: String::from(Self::HASH),
			only_there: Self::commits(),
			is_partial: false,
			followers: vec![name.into()],
			on_main,
		}
	}

	pub fn last(rewrite: Rewrite) -> LastCommit {
		LastCommit { hash: String::from(Self::HASH), message: String::from("Say hello"), rewrite }
	}

	pub fn waits() -> InProgress {
		InProgress {
			operation: Operation::Merge(vec![String::from(Self::HASH)]),
			commits: Self::commits(),
			stopped: Stopped::Conflict,
			subject: Some("Merge branch 'topic'".into()),
			label: Some("topic".into()),
			files: vec![(Self::path("src/main.rs"), Conflict::BothModified)],
			moved: false,
			lost: Vec::new(),
		}
	}

	pub fn diffs() -> Vec<FileDiff> {
		let diff = concat!(
			"diff --git a/src/hello.rs b/src/hello.rs\n",
			"index 3f1c9a7b2d4e5f60718293a4b5c6d7e8f9012345..90ab12cd34ef567890ab12cd34ef567890ab12cd 100644\n",
			"--- a/src/hello.rs\n",
			"+++ b/src/hello.rs\n",
			"@@ -1,5 +1,6 @@\n",
			" /// says hello\n",
			"-fn hello(name: &str) {\n",
			"-\tprintln!(\"Hello {name}\");\n",
			"+fn hello(name: &str, is_loud: bool) {\n",
			"+\tlet name = if is_loud { name.to_uppercase() } else { String::from(name) };\n",
			"+\tprintln!(\"Hello {name}, this line goes on for so long that nobody can read all of it without scrolling sideways at least once or twice\");\n",
			" }\n",
			" \n",
			"@@ -40,3 +41,2 @@ fn main() {\n",
			" \thello(\"you\");\n",
			"-\thello(\"nobody\");\n",
			" }\n",
			"\\ No newline at end of file\n",
		);
		FileDiff::parse(diff.as_bytes()).unwrap_or_default()
	}

	fn diff() -> FileDiff {
		let mut diffs = Self::diffs();
		diffs.remove(0)
	}

	pub fn lines() -> (FileDiff, BTreeSet<LineId>) {
		(Self::diff(), BTreeSet::from([LineId { hunk: 0, line: 1 }, LineId { hunk: 0, line: 2 }]))
	}

	pub fn stashed_file() -> StashedFile {
		StashedFile { path: Self::path("src/main.rs"), renamed_from: None, untracked: false }
	}

	pub fn stashes() -> Vec<Stash> {
		let stash = |commit: &str, message: &str| Stash {
			commit: String::from(commit),
			message: message.into(),
			when: Some(1_798_675_200),
		};
		vec![stash(Self::HASH, "On main: half an idea"), stash(Self::OTHER, "WIP on topic: 90ab12c Stop shouting")]
	}

	pub fn remote() -> Remote {
		Remote {
			name: "origin".into(),
			fetch: vec![String::from("git@github.com:somebody/something.git")],
			push: Vec::new(),
		}
	}

	pub fn goes_with_remote() -> GoesWithRemote {
		GoesWithRemote {
			branches: vec!["origin/main".into(), "origin/topic".into()],
			followers: vec!["main".into()],
			no_undo: None,
			no_undo_of_a_rename: None,
		}
	}

	pub fn files() -> Vec<FileStatus> {
		let file = |path: &str, state| FileStatus {
			path: Self::path(path),
			original: None,
			state,
			submodule: false,
			is_gone: false,
		};
		let changed = |staged, unstaged| FileState::Changed { staged, unstaged };
		let conflicts = [
			Conflict::BothModified,
			Conflict::BothAdded,
			Conflict::BothDeleted,
			Conflict::AddedByUs,
			Conflict::AddedByThem,
			Conflict::DeletedByUs,
			Conflict::DeletedByThem,
		];
		let conflicts = conflicts.map(|conflict| file(&format!("{conflict:?}.txt"), FileState::Conflicted(conflict)));
		let files = [
			file("src/main.rs", changed(Some(Change::Modified), None)),
			file("src/hello.rs", changed(None, Some(Change::Modified))),
			file("src/both.rs", changed(Some(Change::Added), Some(Change::Modified))),
			file("gone.txt", changed(None, Some(Change::Deleted))),
			FileStatus {
				original: Some(Self::path("old name.txt")),
				..file("new name.txt", changed(Some(Change::Renamed), None))
			},
			file("link", changed(Some(Change::TypeChanged), None)),
			file("copy.txt", changed(Some(Change::Copied), None)),
			FileStatus { submodule: true, ..file("library", changed(None, Some(Change::Modified))) },
			file("new.txt", FileState::Untracked),
		];
		files.into_iter().chain(conflicts).collect()
	}

	/// the files that are not in conflict, on a branch
	pub fn status() -> Status {
		let files = Self::files().into_iter();
		Status {
			head: Head::Branch { branch: "main".into(), commit: String::from(Self::HASH) },
			upstream: None,
			stashes: 2,
			files: files.filter(|file| !matches!(file.state, FileState::Conflicted(_))).collect(),
		}
	}

	pub fn worktree() -> Worktree {
		Worktree {
			path: Self::path("/Users/somebody/beside"),
			commit: Some(String::from(Self::HASH)),
			branch: Some(Vec::from(b"refs/heads/beside")),
			..Worktree::default()
		}
	}

	pub fn at_stake() -> AtStake {
		AtStake {
			files: Self::status().files,
			commits: Self::commits(),
			ignored: vec![Self::path("target")],
			hidden: vec![Self::path("secret.txt")],
			locked: Some("it's on a slow disk".into()),
			is_in_progress: true,
			has_own_settings: true,
			..AtStake::default()
		}
	}

	pub fn hash() -> OsString {
		Self::HASH.into()
	}

	/// one of each, but for the three that only git itself can make, which the practice repositories have for real
	pub fn actions() -> Vec<Action> {
		let topic = || OsString::from("refs/heads/topic");
		let files = || vec![Self::path("src/main.rs"), Self::path("README.md")];
		let (diff, lines) = Self::lines();
		let stash = || String::from(Self::HASH);
		samples! {
			Action::Fetch(_) => [
				Action::Fetch(FetchFrom::default()),
				Action::Fetch(FetchFrom { remote: Some("origin".into()), prunes: true }),
			],
			Action::FetchInBackground => [Action::FetchInBackground],
			Action::Pull(_) => [Action::Pull(PullFrom::default())],
			Action::Push(_) => [Self::push()],
			Action::QuickPush => [Action::QuickPush],
			Action::ForcePush(_) => [Action::ForcePush(Self::overwrite(false))],
			Action::Commit(..) => [Self::commit()],
			Action::Amend(..) => [Action::Amend(String::from("Better"), SignOff::No, Hooks::Run, Self::last(Rewrite::Local))],
			Action::Stage(_) => [Action::Stage(files())],
			Action::StageUntracked(..) => [Action::StageUntracked(Self::path("new.txt"), diff.clone())],
			Action::Unstage(_) => [Action::Unstage(files())],
			Action::StageAll => [Action::StageAll],
			Action::UnstageAll => [Action::UnstageAll],
			Action::StageLines(..) => [Action::StageLines(diff.clone(), lines.clone())],
			Action::UnstageLines(..) => [Action::UnstageLines(diff.clone(), lines.clone())],
			Action::Switch(_) => [Action::Switch("topic".into())],
			Action::CheckOut(_) => [Action::CheckOut("origin/topic".into())],
			Action::CheckOutRevision(_) => [Action::CheckOutRevision(Self::hash())],
			Action::CreateBranch(_) => [true, false].map(|checks_out| {
				Action::CreateBranch(NewBranch { name: "new-idea".into(), start: "HEAD".into(), tracks: false, checks_out })
			}),
			Action::RenameBranch { .. } => [Action::RenameBranch { from: "topic".into(), to: "better".into() }],
			Action::DeleteBranch(..) => [Action::DeleteBranch("topic".into(), OwnCommits::Keep)],
			Action::Track { .. } => [Some("refs/remotes/origin/topic".into()), None]
				.map(|followed| Action::Track { branch: "topic".into(), followed }),
			Action::DeleteRemoteBranch(_) => [Action::DeleteRemoteBranch(Self::shared(false))],
			Action::RenameRemoteBranch(..) => [Action::RenameRemoteBranch(Self::shared(false), "better".into())],
			Action::Merge(..) => {
				[Action::Merge(topic(), MergeCommit::WhenNeeded), Action::Merge(topic(), MergeCommit::Never)]
			},
			Action::CherryPick(..) => [
				Action::CherryPick(vec![Self::hash()], Lands::Committed),
				Action::CherryPick(vec![Self::hash(), Self::OTHER.into()], Lands::Committed),
			],
			Action::Revert(..) => [Action::Revert(Self::hash(), Lands::Committed)],
			Action::Rebase(..) => [Action::Rebase("refs/heads/main".into(), Risk::NeverPushed)],
			Action::Reset { .. } => {
				[Action::Reset { to: Self::hash(), keeps_changes: true, asked: Risk::NeverPushed }]
			},
			Action::ContinueRebase(_) => [Action::ContinueRebase(Self::waits())],
			Action::Abort(_) => [Action::Abort(Self::waits())],
			Action::CreateTag(_) => {
				[Action::CreateTag(NewTag { name: "v1.0.0".into(), revision: "HEAD".into(), message: None })]
			},
			Action::DeleteTag(_) => [Action::DeleteTag("v1.0.0".into())],
			Action::Discard(..) => [Action::Discard(files(), Upto::Commit)],
			Action::DiscardLines(..) => [Action::DiscardLines(diff.clone(), lines.clone())],
			Action::Resolve(_) => [],
			Action::Reopen(_) => [],
			Action::Trash(_) => [Action::Trash(files())],
			Action::SaveStash { .. } => {
				[Action::SaveStash { message: String::from("half an idea"), untracked: true, paths: Vec::new() }]
			},
			Action::WithStash { .. } => [Action::WithStash {
				message: String::from("before the switch"),
				reapplies: true,
				then: Box::new(Action::Switch("topic".into())),
			}],
			Action::ApplyStash { .. } => [Action::ApplyStash { stash: stash(), staged: true, delete: false }],
			Action::ApplyStashedFile { .. } => {
				[Action::ApplyStashedFile { stash: stash(), file: Self::stashed_file() }]
			},
			Action::DeleteStash(_) => [Action::DeleteStash(stash())],
			Action::Ignore(..) => [Action::Ignore(NewPattern::Extension("log".into()), PatternFile::Gitignore)],
			Action::Configure(_) => [],
			Action::AddRemote { .. } => {
				[Action::AddRemote { name: "fork".into(), address: "https://example.com/fork.git".into() }]
			},
			Action::EditRemote { .. } => [Action::EditRemote {
				shown: Self::remote(),
				fetch: "https://example.com/other.git".into(),
				push: None,
			}],
			Action::RenameRemote { .. } => [Action::RenameRemote { from: "origin".into(), to: "upstream".into() }],
			Action::RemoveRemote(_) => [Action::RemoveRemote("origin".into())],
			Action::CreateWorktree(_) => [Action::CreateWorktree(NewWorktree {
				folder: Self::path("/Users/somebody/beside"),
				branch: TreeBranch::Existing("topic".into()),
			})],
			Action::RemoveWorktree(..) => [Action::RemoveWorktree(Self::path("/Users/somebody/beside"), Self::at_stake())],
			Action::InitializeSubmodule(_) => [Action::InitializeSubmodule(Self::path("library"))],
			Action::UpdateSubmodule(_) => [Action::UpdateSubmodule(Self::path("library"))],
			Action::Undo(_) => [Action::Undo(None)],
			Action::UndoTo(_) => [Action::UndoTo(vec![Self::ENTRY, Self::ENTRY - 1])],
		}
	}

	pub fn updates() -> Vec<UpdateError> {
		samples! {
			UpdateError::Unreachable => [UpdateError::Unreachable],
			UpdateError::Unreadable => [UpdateError::Unreadable],
			UpdateError::NotUnpacked => [UpdateError::NotUnpacked],
			UpdateError::Untrusted => [UpdateError::Untrusted],
			UpdateError::NeverMoved => [UpdateError::NeverMoved],
			UpdateError::Disk(_) => [UpdateError::Disk(ErrorKind::StorageFull)],
			UpdateError::Run(_) => [UpdateError::Run(RunError::Start(ErrorKind::NotFound))],
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Samples,
		crate::git::Action,
		std::{collections::BTreeSet, fmt::Debug},
	};

	/// the name of every variant that the code of an enum lists
	fn variants(source: &str, start: &str) -> BTreeSet<String> {
		let (_, rest) = source.split_once(start).expect("the enum");
		let (body, _) = rest.split_once("\n}").expect("its end");
		let lines = body.lines().filter_map(|line| line.strip_prefix('\t'));
		let names = lines.filter(|line| line.starts_with(|letter: char| letter.is_ascii_uppercase()));
		names.map(|line| line.chars().take_while(char::is_ascii_alphanumeric).collect()).collect()
	}

	fn names(samples: &[impl Debug]) -> BTreeSet<String> {
		samples.iter().map(Samples::name).collect()
	}

	#[test]
	fn samples_test_nothing_that_can_happen_is_left_out() {
		let errors = variants(include_str!("../../git/mod.rs"), "pub enum GitError {");
		assert!(errors.len() > 80);
		assert_eq!(names(&Samples::errors()), errors);
		let undoing = include_str!("../../git/undoing.rs");
		assert_eq!(names(&Samples::done()), variants(undoing, "pub enum Done {"));
		let mut actions = variants(undoing, "pub enum Action {");
		// only git itself can make these
		for made_by_git in ["Resolve", "Reopen", "Configure"] {
			assert!(actions.remove(made_by_git));
		}
		assert_eq!(names(&Samples::actions()), actions);
	}

	#[test]
	fn titled_test_every_title_is_one_line_that_says_something() {
		let errors = Samples::errors();
		let titles =
			errors.iter().map(Samples::titled).chain(Samples::done().into_iter().map(|done| Samples::titled(&done)));
		for title in titles {
			assert!(!title.contains('\n') && title.chars().count() < 140, "{title}");
			assert!(title.split_once(": ").is_some_and(|(name, _)| !name.is_empty()), "{title}");
		}
	}

	#[test]
	fn actions_test_no_undo_of_a_sample_is_one_that_a_journal_can_have() {
		for action in Samples::actions() {
			if let Action::UndoTo(entries) = action {
				assert!(entries.iter().all(|entry| *entry > u64::MAX / 2));
			}
		}
	}
}
