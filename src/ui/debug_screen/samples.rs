use {
	crate::{
		command::{BinaryError, InvocationError, LogError, Outcome, RunError},
		git::{
			self, Action, Allowed, AtStake, Done, FetchFrom, GoesWithRemote, Hooks, HostName, InProgress, Lands, LastCommit,
			LoginFailure, MergeCommit, NamedProgram, NewBranch, NewPattern, NewTag, NewWorktree, News, OfferedKey, Operation,
			Overwrite, OwnCommits, PatternFile, PullFrom, PushTo, Remote, Rewrite, Risk, SharedBranch, SignOff, Stash,
			StashedFile, Stopped, TreeBranch, Undoable, Upto, Worktree,
		},
		jj::{self, HeldBack, Named, Naming, Remoting, Restored, Step},
		undo::JournalError,
		update::UpdateError,
		vcs::{
			Change, Commit, Conflict, Failure, FileDiff, FileState, FileStatus, Head, LineId, Meaning, NoSwitch, Place,
			RemoteBranch, Status, Switch, Tool, Unreadable,
		},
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

	/// everything that can be different for a repository once it is worked on with a tool
	pub fn switch(to: Tool) -> Switch {
		let names = |names: [&str; 2]| names.map(String::from).to_vec();
		let meanings = samples! {
			Meaning::Stashes(_) => [Meaning::Stashes(2)],
			Meaning::Staged { .. } => [Meaning::Staged { files: 3, differing: 1 }],
			Meaning::Untracked(_) => [Meaning::Untracked(1)],
			Meaning::Hidden(_) => [Meaning::Hidden(1)],
			Meaning::Hooks(_) => [Meaning::Hooks(names(["commit-msg", "pre-commit"]))],
			Meaning::Filters(_) => [Meaning::Filters(vec![String::from("git-crypt")])],
			Meaning::Worktrees(_) => [Meaning::Worktrees(1)],
			Meaning::Nameless => [Meaning::Nameless],
			Meaning::Unnamed(_) => [Meaning::Unnamed(2)],
			Meaning::Edited(_) => [Meaning::Edited(2)],
			Meaning::Merge => [Meaning::Merge],
			Meaning::NoBranch => [Meaning::NoBranch],
			Meaning::Unreadable => [Meaning::Unreadable],
		};
		Switch { folder: Self::path("/Users/somebody/project"), to, meanings }
	}

	pub fn path(name: &str) -> PathBuf {
		PathBuf::from(name)
	}

	pub fn refused(words: &str) -> Failure {
		Failure::Refused(Self::outcome(words))
	}

	pub fn outcome(words: &str) -> Outcome {
		Outcome { exit: Some(1), output: Vec::new(), errors: Vec::from(words), logged: Ok(()) }
	}

	pub fn rejected() -> Failure {
		Self::refused(
			"To github.com:somebody/something.git\n ! [rejected]        main -> main (non-fast-forward)\nerror: failed to push some refs to 'github.com:somebody/something.git'\nhint: Updates were rejected because the tip of your current branch is behind\nhint: its remote counterpart.\n",
		)
	}

	pub fn not_signed() -> Failure {
		Self::refused(
			"error: gpg failed to sign the data:\ngpg: signing failed: Inappropriate ioctl for device\nfatal: failed to write commit object\n",
		)
	}

	pub fn login_failure() -> Failure {
		let keys = [("id_ed25519", Some("ssh-ed25519")), ("id_old", None)];
		let keys = keys.map(|(file, kind)| OfferedKey {
			file: Self::path("/Users/somebody/.ssh").join(file),
			kind: kind.map(String::from),
		});
		let failure =
			LoginFailure::Refused { host: String::from("github.com"), keys: Some(Vec::from(keys)), is_kind: false };
		Failure::LoginFailed {
			failure,
			refusal: Box::new(Self::refused(
				"git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n",
			)),
		}
	}

	fn boxed() -> Box<Failure> {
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

	pub fn errors() -> Vec<Failure> {
		let host = Self::host;
		let path = || Self::path("src/main.rs");
		samples! {
			Failure::Run(_) => [
				Failure::Run(RunError::Log(LogError::Write(ErrorKind::StorageFull))),
				Failure::Run(RunError::Start(ErrorKind::NotFound)),
				Failure::Run(RunError::NotForThisMac),
				Failure::Run(RunError::Interrupted(ErrorKind::BrokenPipe)),
			],
			Failure::Refused(_) => [
				Self::refused("fatal: something went wrong that Git has words for\n"),
				Self::rejected(),
				Self::not_signed(),
				Self::refused("error: user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured\nfatal: failed to write commit object\n"),
				Self::refused("fatal: Unable to create '/project/.git/index.lock': File exists.\n"),
				Self::refused(&"remote: a very long answer that goes on and on\n".repeat(200)),
				Self::refused(""),
			],
			Failure::Warned(_) => [Failure::Warned(Self::outcome("warning: it worked, but look at this\n"))],
			Failure::Unlogged(_) => [Failure::Unlogged(LogError::Write(ErrorKind::PermissionDenied))],
			Failure::Unreadable(_) => [Failure::Unreadable(Unreadable::Status), Failure::Unreadable(Unreadable::Diff)],
			Failure::TooLargeToShow => [Failure::TooLargeToShow],
			Failure::FileUnreadable(_) => [Failure::FileUnreadable(ErrorKind::PermissionDenied)],
			Failure::WorkingTreeElsewhere => [Failure::WorkingTreeElsewhere],
			Failure::NoJj(_) => [Failure::NoJj(Self::path("/Users/somebody/project"))],
			Failure::Jj(_) => [Failure::Jj(BinaryError::NoVersion(Tool::Jj))],
			Failure::NotColocated(_) => [Failure::NotColocated(Self::path("/Users/somebody/project"))],
			Failure::NamesPrograms(_) => [Failure::NamesPrograms(Self::allowed())],
			Failure::OnlyIn(_) => [Tool::Git, Tool::Jj].map(Failure::OnlyIn),
			Failure::Invocation(_) => [Failure::Invocation(InvocationError::OperandLooksLikeOption)],
			Failure::Journal(_) => [
				Failure::Journal(JournalError::Damaged),
				Failure::Journal(JournalError::Linked),
				Failure::Journal(JournalError::Write(ErrorKind::StorageFull)),
			],
			Failure::ChangedSince => [Failure::ChangedSince],
			Failure::DescribedSince => [Failure::DescribedSince],
			Failure::NotCurrentAnymore => [Failure::NotCurrentAnymore],
			Failure::NameGone => [Failure::NameGone],
			Failure::RevsetChangedSince => [Failure::RevsetChangedSince],
			Failure::RevsetSetElsewhere => [Failure::RevsetSetElsewhere],
			Failure::MovedSince => [Failure::MovedSince],
			Failure::RewrittenSince => [Failure::RewrittenSince],
			Failure::NotAsPicked(_) => [Failure::NotAsPicked(path())],
			Failure::SolvedSince => [Failure::SolvedSince],
			Failure::HeldBack(_) => [HeldBack::Stale, HeldBack::GitHalfway(Operation::Patches)].map(Failure::from),
			Failure::NoSwitch(_) => [
				NoSwitch::Changing,
				NoSwitch::Concluding,
				NoSwitch::Lfs,
				NoSwitch::Sparse,
				NoSwitch::KeptElsewhere,
			]
			.map(Failure::from),
			Failure::OnlyAsAWhole => [Failure::OnlyAsAWhole],
			Failure::Inseparable => [Failure::Inseparable],
			Failure::UndoStale(_) => [Failure::UndoStale(String::from("Commit"))],
			Failure::RemovalNotLogged(_) => [Failure::RemovalNotLogged(String::from("Commit"))],
			Failure::CopiesKept { .. } => [Failure::CopiesKept {
				refusal: Self::boxed(),
				files: vec![path()],
				copies: vec![Self::path("main.rs 1")],
				folder: Self::path("/Users/somebody/project/.git/gooey/copies"),
			}],
			Failure::LinkReplaced { .. } => [Failure::LinkReplaced {
				refusal: Self::boxed(),
				path: path(),
				target: Self::path("../elsewhere/main.rs"),
			}],
			Failure::UndoneInPart { .. } => [Failure::UndoneInPart {
				title: String::from("Discard 2 Files"),
				left_out: vec![(Vec::from(b"src/main.rs"), String::from("it changed since"))],
			}],
			Failure::UndoneUpTo { .. } => [Failure::UndoneUpTo {
				actions: 2,
				last: String::from("Commit"),
				here_only: false,
				refusal: Self::boxed(),
			}],
			Failure::HookFailedAfterwards(_) => [Failure::HookFailedAfterwards(Self::boxed())],
			Failure::AbortedInPart(_) => [Failure::AbortedInPart(Self::boxed())],
			Failure::UndoInterrupted(_) => [Failure::UndoInterrupted(String::from("Merge topic"))],
			Failure::OperationInProgress => [Failure::OperationInProgress],
			Failure::NotTheLastAction => [Failure::NotTheLastAction],
			Failure::NotRecorded(_) => [Failure::NotRecorded(Self::boxed())],
			Failure::Stopped => [Failure::Stopped],
			Failure::NowhereToPush => [Failure::NowhereToPush],
			Failure::OnlyOnThisBranch(_) => [Failure::OnlyOnThisBranch("topic".into())],
			Failure::NoSuchCommit => [Failure::NoSuchCommit],
			Failure::NothingToSaveIn => [Failure::NothingToSaveIn],
			Failure::UntrackedInTheWay(_) => [Failure::UntrackedInTheWay(path())],
			Failure::CanNotBeSaved(_) => [Failure::CanNotBeSaved(path())],
			Failure::FileUnwritable(_) => [Failure::FileUnwritable(ErrorKind::ReadOnlyFilesystem)],
			Failure::NotATagName => [Failure::NotATagName],
			Failure::NoSuchReference => [Failure::NoSuchReference],
			Failure::PointerReference => [Failure::PointerReference],
			Failure::CheckedOutInAnotherSpelling => [Failure::CheckedOutInAnotherSpelling],
			Failure::NameTaken => [Failure::NameTaken],
			Failure::NotABranchName => [Failure::NotABranchName],
			Failure::NoOneBranchToPull => [Failure::NoOneBranchToPull],
			Failure::IgnoredInTheWay(_) => [Failure::IgnoredInTheWay(path())],
			Failure::StagedInTheWay(_) => [Failure::StagedInTheWay(path())],
			Failure::ChangedInTheWay(_) => [Failure::ChangedInTheWay(path())],
			Failure::HiddenInTheWay(_) => [Failure::HiddenInTheWay(path())],
			Failure::LoginFailed { .. } => [Self::login_failure()],
			Failure::WroteOver { .. } => [Failure::WroteOver { refusal: Self::boxed(), files: vec![path()] }],
			Failure::ConflictWithStaged => [Failure::ConflictWithStaged],
			Failure::HardLinked => [Failure::HardLinked],
			Failure::WrittenMeanwhile(_) => [Failure::WrittenMeanwhile(path())],
			Failure::SavedMeanwhile(_) => [Failure::SavedMeanwhile(path())],
			Failure::MovedMeanwhile => [Failure::MovedMeanwhile],
			Failure::NotStarted => [Failure::NotStarted],
			Failure::NotAsked(_) => [Failure::NotAsked("Merge")],
			Failure::NoSuchStash => [Failure::NoSuchStash],
			Failure::NoLongerInProgress => [Failure::NoLongerInProgress],
			Failure::NotAPattern => [Failure::NotAPattern],
			Failure::NoPlainPatternFile => [Failure::NoPlainPatternFile],
			Failure::PatternFileTooLarge => [Failure::PatternFileTooLarge],
			Failure::PatternFileChanged => [Failure::PatternFileChanged],
			Failure::PatternsNotCheckedOut => [Failure::PatternsNotCheckedOut],
			Failure::InConflict => [Failure::InConflict],
			Failure::RebaseStopped(_) => [Failure::RebaseStopped(Self::boxed())],
			Failure::LeftWhileStopped => [Failure::LeftWhileStopped],
			Failure::RemoteBranchUnknown => [Failure::RemoteBranchUnknown],
			Failure::NotAsShown => [Failure::NotAsShown],
			Failure::PartOfTheHistory => [Failure::PartOfTheHistory],
			Failure::Grafted => [Failure::Grafted],
			Failure::AmendsAnother => [Failure::AmendsAnother],
			Failure::RebasesAnother => [Failure::RebasesAnother],
			Failure::ResetsAnother => [Failure::ResetsAnother],
			Failure::NameTakenThere => [Failure::NameTakenThere],
			Failure::OneFileThere => [Failure::OneFileThere],
			Failure::StillFollowsTheOldName(_) => [Failure::StillFollowsTheOldName(Self::boxed())],
			Failure::DeletedInPart(..) => [Failure::DeletedInPart(vec!["origin".into()], Self::boxed())],
			Failure::NoOpenSsh(_) => [Failure::NoOpenSsh(ErrorKind::NotFound)],
			Failure::Gpg(_) => [Failure::Gpg(BinaryError::Hangs)],
			Failure::SettingsChangedSince => [Failure::SettingsChangedSince],
			Failure::DecidedElsewhere(_) => [Failure::DecidedElsewhere(String::from("user.signingKey"))],
			Failure::NoSuchSigner => [Failure::NoSuchSigner],
			Failure::NotAPrincipal => [Failure::NotAPrincipal],
			Failure::NotAPublicKey => [Failure::NotAPublicKey],
			Failure::FileChangedSince(_) => [Failure::FileChangedSince(path())],
			Failure::NotAHost => [Failure::NotAHost],
			Failure::HostHasAKey { .. } => {
				host().map(|host| Failure::HostHasAKey { host, keys: vec![String::from("~/.ssh/id_ed25519")] })
			},
			Failure::HostTriesOthers { .. } => host().map(|host| Failure::HostTriesOthers {
				host,
				file: Self::path("/Users/somebody/.ssh/config"),
				line: Some(Box::new((12, String::from("IdentitiesOnly no")))),
			}),
			Failure::HostKeyGone(_) => [Failure::HostKeyGone(Self::path("/Users/somebody/.ssh/id_gone"))],
			Failure::LeadNotLast => [Failure::LeadNotLast],
			Failure::OpenSsh(_) => [Failure::OpenSsh(BinaryError::NoOpenSsh), Failure::OpenSsh(BinaryError::NoVersion(Tool::Git))],
			Failure::NotAnIdentity => [Failure::NotAnIdentity],
			Failure::AuthorSetApart => [Failure::AuthorSetApart],
			Failure::FolderTaken => [Failure::FolderTaken],
			Failure::ClonedBeside(_) => [Failure::ClonedBeside(Self::path("/Users/somebody/project 2"))],
			Failure::MarkInAddress => [Failure::MarkInAddress],
			Failure::RemoteSetElsewhere => [Failure::RemoteSetElsewhere],
			Failure::SecretNotKept(_) => [Failure::SecretNotKept(String::from("origin"))],
			Failure::RemoteBranchesNotKept => [Failure::RemoteBranchesNotKept],
			Failure::BackInConflict => [Failure::BackInConflict],
			Failure::NotAllBack(_) => [Failure::NotAllBack(vec![path()])],
			Failure::NotTrashed(_) => [Failure::NotTrashed(vec![path()])],
			Failure::NotOpened(_) => [Failure::NotOpened(vec![path()])],
			Failure::StandsThereAgain(_) => [Failure::StandsThereAgain(path())],
			Failure::StandsInThePlace(_) => [Failure::StandsInThePlace(path())],
			Failure::StashKept { .. } => {
				[Failure::StashKept { message: String::from("before the merge"), cause: Self::boxed() }]
			},
			Failure::NotANewFolder => [Failure::NotANewFolder],
			Failure::NoSuchWorkingTree => [Failure::NoSuchWorkingTree],
			Failure::MainWorkingTree => [Failure::MainWorkingTree],
			Failure::OpenWorkingTree => [Failure::OpenWorkingTree],
			Failure::HoldsSubmodules => [Failure::HoldsSubmodules],
			Failure::HoldsWorkingTrees => [Failure::HoldsWorkingTrees],
			Failure::LeavesOut(_) => [Failure::LeavesOut(vec!["film.mov".into(), "song.wav".into()])],
			Failure::LeftInTheWay(_) => [Failure::LeftInTheWay(path())],
			Failure::NotAsAgreed => [Failure::NotAsAgreed],
			Failure::NoSuchSubmodule => [Failure::NoSuchSubmodule],
			Failure::SubmoduleNotNamed => [Failure::SubmoduleNotNamed],
			Failure::SubmoduleNotInitialized => [Failure::SubmoduleNotInitialized],
			Failure::SubmoduleInConflict => [Failure::SubmoduleInConflict],
			Failure::RecordedCommitMissing => [Failure::RecordedCommitMissing],
			Failure::WorkInFormerFolder(_) => [Failure::WorkInFormerFolder(Self::path("/Users/somebody/old"))],
		}
	}

	pub fn news() -> News {
		let branch = |name: &str, commit: &str| {
			let (name, commit) = (name.into(), String::from(commit));
			RemoteBranch { name, commit, immutable: None, is_tracked: false }
		};
		News::pretend(
			vec![branch("origin/main", Self::HASH), branch("origin/main", Self::OTHER)],
			vec![branch("origin/new-idea", Self::OTHER)],
		)
	}

	pub fn done() -> Vec<Done> {
		let title = || String::from("Commit");
		let files = || vec![Self::path("src/main.rs"), Self::path("README.md")];
		let next = || Undoable { entries: vec![Self::ENTRY], title: Some(title()), step: None };
		let step = Self::step;
		let entry = Self::ENTRY;
		samples! {
			Done::Quietly => [Done::Quietly],
			Done::Made { .. } => ["", " and its bookmark topic"].map(|note| {
				Done::Made { back: step("Abandon commit", None), note: String::from(note) }
			}),
			Done::NothingChanged => [Done::NothingChanged],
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
			Done::SteppedBack(_) => [
				step("File edits", None),
				step("Push bookmark main to git remote origin", Some("The remote still has it")),
			]
			.map(Done::SteppedBack),
			Done::SteppedForward(_) => [Done::SteppedForward(step("File edits", None))],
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

	fn file(path: &str, state: FileState) -> FileStatus {
		FileStatus { path: Self::path(path), original: None, state, submodule: false, is_gone: false }
	}

	/// the files of a change of jj
	pub fn files_in_change() -> Vec<FileStatus> {
		let file = |path: &str, change, is_conflicted| Self::file(path, FileState::InChange { change, is_conflicted });
		vec![
			file("src/main.rs", Some(Change::Modified), false),
			file("new.txt", Some(Change::Added), false),
			file("gone.txt", Some(Change::Deleted), false),
			FileStatus { original: Some(Self::path("old name.txt")), ..file("new name.txt", Some(Change::Renamed), false) },
			file("copy.txt", Some(Change::Copied), false),
			file("link", Some(Change::TypeChanged), false),
			file("edited in conflict.txt", Some(Change::Modified), true),
			file("only in conflict.txt", None, true),
		]
	}

	pub fn files() -> Vec<FileStatus> {
		let file = Self::file;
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

	/// a step back to an operation that no repository has
	fn step(title: &str, leaves: Option<&'static str>) -> Step {
		let [seen, to] = [Self::HASH, Self::OTHER].map(String::from);
		Step { title: String::from(title), leaves, seen, to, keeps_remotes: true }
	}

	/// one of each that only jj can make
	pub fn jj_actions() -> Vec<jj::Action> {
		let change = || jj::Target::Change(String::from("kxqpwlmoyzrsntuvkxqpwlmoyzrsntuv"));
		let seen = || jj::Seen { target: change(), commit: String::from(Self::HASH) };
		let topic = || Named::Bookmark("topic".into());
		let push = |how| jj::Push { remote: "origin".into(), bookmark: "topic".into(), how };
		let (was, message) = (|| String::from("The idea"), || String::from("A better idea"));
		samples! {
			jj::Action::New(_) => [jj::Action::New(jj::Target::Current), jj::Action::New(change())],
			jj::Action::Edit(_) => [jj::Action::Edit(change())],
			jj::Action::Describe { .. } => [
				jj::Action::Describe { target: change(), was: was(), message: message() },
			],
			jj::Action::Commit { .. } => [
				jj::Action::Commit { change: String::from(Self::HASH), was: was(), message: message() },
			],
			jj::Action::Fetch(_) => [
				jj::Action::Fetch(vec!["origin".into()]),
				jj::Action::Fetch(vec!["origin".into(), "backup".into()]),
			],
			jj::Action::Push(_) => [jj::How::AsItIs, jj::How::MoveTo(change()), jj::How::New(change())].map(|how| {
				jj::Action::Push(push(how))
			}),
			jj::Action::Rebase { .. } => [
				jj::Action::Rebase { moved: jj::Moved::Source(change()), onto: jj::Target::Bookmark("main".into()) },
				jj::Action::Rebase { moved: jj::Moved::Immutable(change()), onto: jj::Target::Bookmark("main".into()) },
			],
			jj::Action::Merge { .. } => [jj::Target::Latest, jj::Target::Bookmark("main".into())].map(|onto| {
				jj::Action::Merge { onto, other: change() }
			}),
			jj::Action::Abandon(_) => [jj::Action::Abandon(change())],
			jj::Action::Revert(_) => [jj::Action::Revert(change())],
			jj::Action::Duplicate { .. } => [
				jj::Action::Duplicate { target: change(), onto: jj::Target::Current },
			],
			jj::Action::Squash { .. } => [
				jj::Action::Squash { from: seen(), into: seen(), parts: None, message: message() },
				jj::Action::Squash {
					from: seen(),
					into: seen(),
					parts: Some(jj::Parts::default()),
					message: message(),
				},
			],
			jj::Action::Split { .. } => [
				jj::Action::Split { change: seen(), parts: jj::Parts::default(), message: message() },
			],
			jj::Action::RestoreLines(_) => [Self::lines()].map(|(file, lines)| {
				jj::Action::RestoreLines(jj::Part { file, lines })
			}),
			jj::Action::RestoreVersion { .. } => [
				jj::Action::RestoreVersion { target: change(), version: String::from(Self::HASH), when: String::from("noon") },
			],
			jj::Action::Name(_) => [
				Naming::Create { name: topic(), target: change() },
				Naming::Move { name: "topic".into(), to: jj::Target::Latest, anyway: false },
				Naming::Move { name: "topic".into(), to: change(), anyway: true },
				Naming::Rename { from: "topic".into(), to: "other".into() },
				Naming::Delete { name: topic(), remotes: Vec::new() },
				Naming::Push { name: Named::Tag("v1".into()), remote: "origin".into(), deletes: false },
				Naming::Push { name: topic(), remote: "origin".into(), deletes: true },
				Naming::Track { name: "topic".into(), remote: "origin".into(), tracks: true },
				Naming::Track { name: "topic".into(), remote: "origin".into(), tracks: false },
			].map(jj::Action::Name),
			jj::Action::Remote(_) => [
				Remoting::Add { name: "fork".into(), address: "../fork.git".into() },
				Remoting::Edit { name: "fork".into(), fetch: Some("../other.git".into()), push: None },
				Remoting::Rename { from: "fork".into(), to: "upstream".into() },
				Remoting::Remove("fork".into()),
			].map(jj::Action::Remote),
			jj::Action::Restore(_) => [
				jj::Action::Restore(Restored { names: None, what: String::from("all files") }),
			],
			jj::Action::Resolve(_) => [jj::Action::Resolve(Box::new(jj::Resolution {
				target: change(),
				path: Self::path("src/main.rs"),
				solved: jj::Solved::Whole(Vec::new(), git::Half::Here),
			}))],
			jj::Action::Trash(_) => [jj::Action::Trash(vec!["notes.md".into()])],
			jj::Action::Ignore(..) => [
				jj::Action::Ignore(NewPattern::Extension("log".into()), PatternFile::Gitignore),
			],
			jj::Action::Track(_) => [jj::Action::Track(Self::path("film.mov"))],
			jj::Action::AddWorkspace(_) => [
				jj::Action::AddWorkspace(jj::NewWorkspace {
					name: "hotfix".into(),
					folder: Self::path("../example-hotfix"),
					onto: jj::Target::Bookmark("main".into()),
				}),
			],
			jj::Action::RemoveWorkspace(_) => [
				jj::Action::RemoveWorkspace(Box::new(jj::Leaving {
					name: "hotfix".into(),
					folder: Some(Self::path("../example-hotfix")),
					change: Commit::default(),
					stake: AtStake::default(),
				})),
			],
			jj::Action::Repair(..) => [jj::Fix::Keep(0), jj::Fix::Separate].map(|fix| {
				let about = jj::About::Divergent(String::from("kxqzmpvr"));
				let trouble = jj::Trouble { about, versions: Vec::new(), is_deleted: false, theirs: Vec::new(), base: None };
				jj::Action::Repair(Box::new(trouble), fix)
			}),
			jj::Action::AbandonOlder(_) => [jj::Action::AbandonOlder(String::from(Self::HASH))],
			jj::Action::Undo(_) => [jj::Action::Undo(Self::step("Push bookmark main to git remote origin", None))],
			jj::Action::Redo(_) => [jj::Action::Redo(Self::step("New empty commit", None))],
		}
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
		crate::{git::Action, sandbox::Sandbox, ui::session::Opened},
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
		let errors = variants(include_str!("../../vcs/failure.rs"), "pub enum Failure {");
		assert!(errors.len() > 80);
		assert_eq!(names(&Samples::errors()), errors);
		assert_eq!(names(&Samples::done()), variants(include_str!("../../vcs/action.rs"), "pub enum Done {"));
		let mut actions = variants(include_str!("../../git/undoing.rs"), "pub enum Action {");
		// only git itself can make these
		for made_by_git in ["Resolve", "Reopen", "Configure"] {
			assert!(actions.remove(made_by_git));
		}
		assert_eq!(names(&Samples::actions()), actions);
		assert_eq!(names(&Samples::jj_actions()), variants(include_str!("../../jj/action.rs"), "pub enum Action {"));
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
	fn actions_test_none_of_them_runs_in_a_repository_of_jj() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("all");
		Opened::with(sandbox.open_jj(&folder)).refuses(&sandbox, Samples::actions());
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
