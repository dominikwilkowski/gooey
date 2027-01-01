use {
	super::{
		Change, Commit, Conflict, Done, Field, FileState, FileStatus, GitError, Head, IndexPath, Lands, Repository,
		StagedPath, Stash, Status, Unreadable, Warnings, picking::Replay,
	},
	crate::{
		command::{Effect, Invocation, ShellWord},
		undo::{Entry, Own, State},
	},
	serde::{Deserialize, Serialize},
	smol::fs,
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter, Write},
		io::ErrorKind,
		iter,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		pin::Pin,
	},
};

/// a rebase that waits, as far as its files say what it is about
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rebase {
	/// the branch that is rebased, and nothing where none was checked out
	pub branch: Option<OsString>,
	pub onto: Option<String>,
	/// what was typed for the commit it rebases onto, which says which one of two branches at it was meant and is
	/// only looked up for what is shown
	pub onto_name: Option<OsString>,
	/// the commit it stopped at, and nothing where it stopped between two commits
	pub commit: Option<String>,
	/// the commit that comes in where it makes a merge again, which is not the one it stopped at
	pub merged: Option<String>,
	/// the step it is at and the number of steps, as git counts them
	pub progress: Option<(usize, usize)>,
}

/// a pick or a revert that waits
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replayed {
	/// the commit it stopped at, whose hash git may have shortened
	/// it is missing where git left no mark of it, and where i made the commit myself while others wait
	pub commit: Option<String>,
	/// the commit of a single pick that only stages, which git keeps no mark of and which its conflicts prove
	pub proven: Option<String>,
	/// how many commits come after that one
	pub waiting: usize,
	/// a single revert from a terminal counts as one that makes a commit, because git leaves no trace of the wish
	/// for none
	pub lands: Lands,
}

impl Replayed {
	/// the commit that it is about, however that is known
	pub fn known(&self) -> Option<&str> {
		self.commit.as_deref().or(self.proven.as_deref())
	}
}

/// what a squash brings in, which git keeps no mark of and which its conflicts prove
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Squashed {
	/// what was typed for it, where git wrote that down
	pub name: Option<OsString>,
	pub commit: String,
}

/// what git has begun and not ended
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
	/// the commits that are merged into what is checked out
	Merge(Vec<String>),
	/// a merge that was to stage its changes and make no commit
	Squash(Option<Squashed>),
	/// boxed, because it knows much more than the others
	Rebase(Box<Rebase>),
	/// patches from a mailbox, which only a terminal starts and which look much like a rebase
	Patches,
	CherryPick(Replayed),
	Revert(Replayed),
	/// a stash that was applied and is still in the list, which leaves no other mark than the files in conflict
	/// nothing where several stashes hold the same
	Stash(Option<Stash>),
	/// files in conflict and nothing that says where they came from, as after `git apply --3way` or after an
	/// operation that was ended with `--quit`
	Unknown,
}

/// why git waits
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
	Conflict,
	/// no file is in conflict anymore, and the commit is still to be made
	Solved,
	/// nothing is left to commit, because the changes are here already
	Empty,
	/// a merge that a rebase makes again and that changes nothing here, which git would leave out without a word,
	/// and the commits it brings in with it
	EmptyMerge,
	/// nothing is staged where something should be: git could not apply a patch, or my solution is only in the files
	NotStaged,
	/// git could not begin with this commit, as where a file of mine stands in its way
	NotStarted,
	/// the changes are staged and git made no commit of them, as when a hook or the signing refused it
	Uncommitted,
	/// a rebase was told to stop at this commit so that i can change it
	Edit,
	/// a commit still has its old words, because a hook or the signing refused the new ones
	NotReworded,
	/// a command that a rebase was told to run has failed
	Command,
	/// between two commits, as where a rebase was told to pause or where i made the commit myself
	Paused,
}

/// everything the interface needs to say what is going on and how to get out of it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InProgress {
	pub operation: Operation,
	/// the commits that the operation is about, and the one that is checked out without a branch, as far as git
	/// still has them
	pub commits: Vec<Commit>,
	pub stopped: Stopped,
	/// the first line of the message that git prepared, such as `Merge branch 'topic'`
	pub subject: Option<OsString>,
	/// what git calls the side that comes in while files are in conflict: a branch as it was typed, or a commit by
	/// its hash and its subject
	/// a git before 2.98 doesn't write it down
	pub label: Option<OsString>,
	pub files: Vec<(PathBuf, Conflict)>,
	/// whether i made a commit since git stopped at a pick, a revert or a patch, after which git's abort only ends
	/// the operation and leaves every commit and file as it is
	pub moved: bool,
	/// what an abort throws away besides these files, whoever changed it: everything that is staged, and files
	/// that git ignores where it puts one of its own
	/// for a rebase also what was never staged, except for a submodule, which git leaves at the commit it is at,
	/// and every file that git was told to take for unchanged, because it can't say whether it is
	/// the app's own abort of a stash that it applied brings it back as long as no tracked file and nothing staged
	/// changed since, while the copied command throws it away
	pub lost: Vec<PathBuf>,
}

/// a git command for me to copy, word by word, which its display makes safe to paste into a shell
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalCommand(pub Vec<OsString>);

impl TerminalCommand {
	fn git(options: &[&str]) -> Self {
		let words = [&["git"], options].concat();
		Self(words.into_iter().map(OsString::from).collect())
	}

	/// tells git that some files are solved as they are on disk now, also where a file is gone
	/// the names count from the top folder of the repository
	pub fn solve<Name: AsRef<OsStr>>(paths: impl IntoIterator<Item = Name>) -> Self {
		let paths = paths.into_iter().map(|path| path.as_ref().to_owned());
		let paths = paths.collect::<Vec<_>>();
		// a terminal takes some signs for a pattern, which would solve other files too, and git on a mac rewrites
		// accents, after which the name is no longer the one in the index
		let is_plain = |path: &OsString| {
			let bytes = path.as_bytes();
			bytes.is_ascii() && !bytes.starts_with(b":") && !bytes.iter().any(|byte| b"*?[\\".contains(byte))
		};
		let by_the_letter: &[&'static str] =
			if paths.iter().all(is_plain) { &[] } else { &["-c", "core.precomposeUnicode=false", "--literal-pathspecs"] };
		// git writes a file in conflict also where a sparse checkout leaves it out, and takes it back only then
		let mut command = Self::git(&[by_the_letter, &["add", "--sparse", "--"]].concat());
		command.0.extend(paths);
		command
	}
}

impl Display for TerminalCommand {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		for (number, word) in self.0.iter().enumerate() {
			if number > 0 {
				formatter.write_char(' ')?;
			}
			ShellWord(word.as_bytes()).fmt(formatter)?;
		}
		Ok(())
	}
}

impl InProgress {
	/// whether the files in conflict are of something that i began while the operation waited, such as a stash that
	/// i applied on top of a merge, and then nothing says what comes in
	pub fn is_of_something_else(&self) -> bool {
		let (label, subject) = (self.label.as_deref(), self.subject.as_deref());
		self.operation.is_not_behind(label, subject)
	}

	/// one of the commits that the operation is about, whose hash git can have shortened
	pub fn known(&self, commit: &str) -> Option<&Commit> {
		let mut commits = self.commits.iter();
		commits.find(|known| known.hash.starts_with(commit))
	}

	/// the start of the hash of such a commit, as long as it is everywhere else
	pub fn short<'app>(&'app self, commit: &'app str) -> &'app str {
		Commit::short(self.known(commit).map_or(commit, |known| &known.hash))
	}

	/// whether the app itself can go on, which it does with a rebase and without an editor
	/// a merge that changes nothing takes a commit first, and what is left out takes changes along that are in no
	/// commit
	pub fn can_go_on(&self) -> bool {
		matches!(self.operation, Operation::Rebase(_))
			&& match self.stopped {
				Stopped::Conflict | Stopped::EmptyMerge => false,
				Stopped::Empty => self.lost.is_empty(),
				_ => true,
			}
	}

	/// what goes on once every file is solved, and nothing where solving the files is all there is to do
	pub fn resume(&self) -> Option<TerminalCommand> {
		let go_on = match (self.stopped, &self.operation) {
			// git mostly refuses to go on with a commit that would hold nothing, and wants to be told to leave it out
			(Stopped::Empty, _) => "--skip",
			// git would go on without the commit and not say so, and it takes a single one in the middle of a list
			(
				Stopped::NotStarted,
				Operation::CherryPick(Replayed { commit: Some(commit), .. })
				| Operation::Revert(Replayed { commit: Some(commit), .. }),
			) => commit,
			_ => "--continue",
		};
		let options = match &self.operation {
			Operation::Merge(_) => ["merge", go_on],
			// only a commit keeps the merge, and the rebase is paused after it and goes on from there
			Operation::Rebase(_) if self.stopped == Stopped::EmptyMerge => ["commit", "--no-edit"],
			Operation::Rebase(_) => ["rebase", go_on],
			Operation::Patches => ["am", go_on],
			Operation::Squash(_)
			| Operation::Stash(_)
			| Operation::Unknown
			| Operation::CherryPick(Replayed { commit: None, lands: Lands::Staged, .. }) => return None,
			// git can't go on with changes that are staged and not committed, so the ones that wait are left out
			Operation::CherryPick(Replayed { lands: Lands::Staged, .. }) => ["cherry-pick", "--quit"],
			Operation::Revert(Replayed { lands: Lands::Staged, .. }) => ["revert", "--quit"],
			Operation::CherryPick(_) => ["cherry-pick", go_on],
			Operation::Revert(_) => ["revert", go_on],
		};
		Some(TerminalCommand::git(&options))
	}
}

impl Display for Operation {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Merge(_) | Self::Squash(_) => "merge",
			Self::Rebase(_) => "rebase",
			Self::Patches => "patches",
			Self::CherryPick(_) => "cherry-pick",
			Self::Revert(_) => "revert",
			Self::Stash(_) => "stash",
			Self::Unknown => "operation",
		})
	}
}

impl Operation {
	/// what git calls the side of any stash, which is no name that a branch can have
	const STASHED: &'static [u8] = b"Stashed changes";

	/// whether a commit ends it, while a rebase goes on with the words that it has, whatever stands in the fields
	pub fn ends_in_a_commit(&self) -> bool {
		matches!(self, Self::Merge(_) | Self::Squash(_) | Self::CherryPick(_) | Self::Revert(_))
	}

	/// what waits where some stashes fit the conflicts
	fn stash(mut stashes: Vec<Stash>) -> Self {
		match stashes.len() {
			0 => Self::Unknown,
			1 => Self::Stash(stashes.pop()),
			_ => Self::Stash(None),
		}
	}

	/// whether the files in conflict are of something else, by what git calls the side that comes in and by the first
	/// line of its message
	fn is_not_behind(&self, label: Option<&OsStr>, subject: Option<&OsStr>) -> bool {
		let Some(label) = label.map(OsStr::as_bytes) else {
			return false;
		};
		// a revert goes back to the parent of its commit
		let parent = label.strip_prefix(b"parent of ");
		let hash = Field::split_once(parent.unwrap_or(label), b" (");
		let hash = hash.and_then(|(hash, _)| Field::hash(hash));
		let is_of = |commit: &Option<String>| {
			hash.as_ref().is_some_and(|hash| {
				let same = |commit: &String| commit.starts_with(hash) || hash.starts_with(commit);
				commit.as_ref().is_none_or(same)
			})
		};
		let is_subject = subject.is_some_and(|subject| subject.as_bytes() == label);
		!match self {
			Self::Rebase(rebase) if rebase.merged.is_none() => {
				// the other one of git's two ways to rebase works with patches, which go by their subject
				is_subject || parent.is_none() && is_of(&rebase.commit)
			}
			Self::Merge(_) | Self::Rebase(_) => hash.is_none() && label != Self::STASHED,
			Self::Patches => is_subject,
			Self::CherryPick(Replayed { commit, proven: None, .. }) => parent.is_none() && is_of(commit),
			Self::Revert(revert) => parent.is_some() && is_of(&revert.commit),
			_ => true,
		}
	}

	/// the commit whose side is there in a conflict, as far as anything says which one it is
	pub fn incoming(&self) -> Option<&str> {
		match self {
			// of several only the last can stop
			Self::Merge(merged) => merged.last().map(String::as_str),
			Self::Squash(squashed) => squashed.as_ref().map(|squashed| &squashed.commit[..]),
			Self::Rebase(rebase) => rebase.merged.as_deref().or(rebase.commit.as_deref()),
			Self::CherryPick(replayed) | Self::Revert(replayed) => replayed.known(),
			Self::Stash(stash) => stash.as_ref().map(|stash| &stash.commit[..]),
			Self::Patches | Self::Unknown => None,
		}
	}

	pub fn abort(&self) -> TerminalCommand {
		TerminalCommand::git(self.way_back())
	}

	/// whether git has an abort for it, which goes back to the start, where the other way back also takes along what
	/// was staged before
	pub fn has_an_abort(&self) -> bool {
		self.way_back().contains(&"--abort")
	}

	fn way_back(&self) -> &'static [&'static str] {
		match self {
			Self::Merge(_) => &["merge", "--abort"],
			Self::Rebase(_) => &["rebase", "--abort"],
			Self::Patches => &["am", "--abort"],
			// git has no mark of these that it could abort by, and this is what its own ways to abort come to:
			// everything staged goes, also what has nothing to do with the operation, and a new file goes from the
			// disk with it, while changes that were never staged stay
			Self::Squash(_)
			| Self::Stash(_)
			| Self::Unknown
			| Self::CherryPick(Replayed { commit: None, lands: Lands::Staged, .. }) => &["reset", "--merge"],
			Self::CherryPick(_) => &["cherry-pick", "--abort"],
			Self::Revert(_) => &["revert", "--abort"],
		}
	}
}

impl Repository {
	/// what git has begun and not ended, read from its own files, so that it is gone once it was ended anywhere
	pub async fn in_progress(&self, status: &Status) -> Result<Option<InProgress>, GitError> {
		let files = status.files.iter().filter_map(|file| match file.state {
			FileState::Conflicted(conflict) => Some((file.path.clone(), conflict)),
			_ => None,
		});
		let mut files = files.collect::<Vec<_>>();
		files.sort_by_cached_key(|(path, _)| FileStatus::by_name(path));
		// most of the time nothing waits, and then git is not asked for anything
		if files.is_empty() && !self.is_marked()? {
			return Ok(None);
		}
		let head = match &status.head {
			Head::Unborn { .. } => None,
			Head::Branch { commit, .. } | Head::Detached { commit } => Some(commit.as_str()),
		};
		let (message, label) = self.written_down(!files.is_empty()).await?;
		let mut operation = match self.marked_operation(head).await? {
			Some(operation) => operation,
			None if files.is_empty() => return Ok(None),
			None => {
				let paths = files.iter().map(|(path, _)| path.as_path());
				self.unmarked_operation(message.as_deref(), paths, label.as_deref()).await?
			}
		};
		// it only decides between two names, so where git stopped is compared without it
		if let Operation::Rebase(rebase) = &mut operation
			&& let Some(onto) = &rebase.onto
		{
			rebase.onto_name = self.onto_name(onto).await;
		}
		let moved = match &operation {
			Operation::CherryPick(_) | Operation::Revert(_) => self.moved("sequencer", head).await?,
			Operation::Patches => self.moved("rebase-apply", head).await?,
			_ => false,
		};
		let mut lost = self.lost_unseen(&operation, head, status).await?;
		let seen =
			status.files.iter().filter(|file| file.state.has_staged() || self.is_edited_since_the_start(file, &operation));
		lost.extend(seen.map(|file| file.path.clone()));
		let stopped =
			if files.is_empty() { self.stopped_at(status, &operation, message.is_some()).await? } else { Stopped::Conflict };
		let subject = self.subject_of(message.as_deref(), &operation)?;
		let mut shown = InProgress {
			commits: self.commits_of(&operation, &status.head).await,
			operation,
			stopped,
			subject,
			label,
			files,
			moved,
			lost: lost.into_iter().collect(),
		};
		// the message is then of something else too
		if shown.is_of_something_else() {
			shown.subject = None;
		}
		Ok(Some(shown))
	}

	/// the message that git prepared, and what it calls the side that comes in
	async fn written_down(&self, is_in_conflict: bool) -> Result<(Option<Vec<u8>>, Option<OsString>), GitError> {
		let message = match self.has("rebase-apply")? {
			true => "rebase-apply/final-commit",
			false => "MERGE_MSG",
		};
		let message = self.kept(message).await?;
		if !is_in_conflict {
			return Ok((message, None));
		}
		// git also writes down what it puts behind the markers of both sides: the base, here and there
		let labels = self.kept("MERGE_LABELS").await?.unwrap_or_default();
		let label = labels.split(|byte| *byte == b'\n').nth(2);
		Ok((message, label.and_then(Field::name)))
	}

	/// what a file in conflict comes from, given the mark that git left of what waits, and nothing where it is of
	/// something that i began while that waited
	pub(super) async fn behind(&self, path: &Path, marked: Option<Operation>) -> Result<Option<Operation>, GitError> {
		let (message, label) = self.written_down(true).await?;
		let (message, label) = (message.as_deref(), label.as_deref());
		let operation = match marked {
			Some(operation) => operation,
			None => self.unmarked_operation(message, iter::once(path), label).await?,
		};
		let subject = self.subject_of(message, &operation)?;
		let is_behind = !operation.is_not_behind(label, subject.as_deref());
		Ok(is_behind.then_some(operation))
	}

	/// what files in conflict come from where git left no mark of it, by what the message of git and the files say
	async fn unmarked_operation(
		&self,
		message: Option<&[u8]>,
		files: impl Iterator<Item = &Path>,
		label: Option<&OsStr>,
	) -> Result<Operation, GitError> {
		// a message that names none of these files is left from something before them
		let has_a_message = message.is_some_and(|message| Self::lists_one_of(message, files));
		let conflicts = self.index_paths(&StagedPath::CONFLICTS).await?;
		let label = label.map(OsStr::as_bytes);
		// a stash has no message, so one that is there is left from what was solved in the same file before it
		if !has_a_message || label == Some(Operation::STASHED) {
			return Ok(Operation::stash(self.stashes_behind(&conflicts).await?));
		}
		let label = label.and_then(|label| label.split(|byte| *byte == b' ').next());
		let squashed = self.kept("SQUASH_MSG").await?;
		let commit = match &squashed {
			// the newest commit of the branch comes first
			Some(squashed) => Self::lines(squashed).find_map(|line| Field::hash(line.strip_prefix(b"commit ")?)),
			None => label.and_then(Field::hash),
		};
		// both can be left from something before, and then the commit doesn't hold these files
		let commit = match commit {
			Some(commit) if self.held_by(&[&commit], &conflicts).await? == [true] => Some(commit),
			_ => None,
		};
		// a stash can hold the same as what git wrote down, and a git that writes no labels says nothing of it
		if commit.is_none() {
			let stashes = self.stashes_behind(&conflicts).await?;
			if !stashes.is_empty() {
				return Ok(Operation::stash(stashes));
			}
		}
		Ok(match squashed {
			Some(_) => Operation::Squash(commit.map(|commit| Squashed { name: label.and_then(Field::name), commit })),
			None => Operation::CherryPick(Replayed { commit: None, proven: commit, waiting: 0, lands: Lands::Staged }),
		})
	}

	/// the commits that the sides of a conflict are named by, where one that can't be read is no reason to hide what
	/// waits
	async fn commits_of(&self, operation: &Operation, head: &Head) -> Vec<Commit> {
		let mut named = match operation {
			Operation::Merge(merged) => merged.iter().map(String::as_str).collect(),
			Operation::Rebase(rebase) => {
				[&rebase.onto, &rebase.commit, &rebase.merged].into_iter().filter_map(Option::as_deref).collect()
			}
			// a stash goes by its own words
			Operation::Stash(_) => Vec::new(),
			_ => operation.incoming().into_iter().collect(),
		};
		// a rebase checks out a commit itself, and goes by the one below its own
		if let Head::Detached { commit } = head
			&& !matches!(operation, Operation::Rebase(_))
		{
			named.push(commit);
		}
		if named.is_empty() {
			return Vec::new();
		}
		let log = [&Commit::LIST[..], &["--no-walk"]].concat();
		let log = Invocation::git(Effect::Reads, &self.folder, &log);
		let log = log.input(named.join("\n").into_bytes());
		self.listed_by(log).await.unwrap_or_default()
	}

	/// a rebase starts without changed files, so these came since, and git throws them away to go back or to leave
	/// out a commit
	/// a submodule can be at another commit from the start, and git leaves it there
	fn is_edited_since_the_start(&self, file: &FileStatus, operation: &Operation) -> bool {
		let FileState::Changed { staged: None, unstaged } = file.state else {
			return false;
		};
		let path = self.folder.join(&file.path);
		let is_folder = path.is_dir() && !path.is_symlink();
		matches!(operation, Operation::Rebase(_)) && (unstaged != Some(Change::Modified) || !is_folder)
	}

	/// why git waits where no file is in conflict
	async fn stopped_at(&self, status: &Status, operation: &Operation, has_message: bool) -> Result<Stopped, GitError> {
		let solved = self.solved().await?;
		let done = self.kept("rebase-merge/done").await?.unwrap_or_default();
		match Self::steps(&done).last().and_then(|mut words| words.next()) {
			Some(b"exec" | b"x") => return Ok(Stopped::Command),
			// a commit that is to be changed can stop in a conflict first, and is not made then
			Some(b"edit" | b"e") if self.has("rebase-merge/amend")? => return Ok(Stopped::Edit),
			// the commit is made with its old words first, and one that i made myself after a conflict has mine
			Some(b"reword" | b"r") if !has_message && solved.is_empty() => {
				return Ok(Stopped::NotReworded);
			}
			_ => {}
		}
		// git writes the message together with the changes of a commit
		if !has_message {
			return Ok(match operation {
				Operation::CherryPick(Replayed { commit: Some(_), .. })
				| Operation::Revert(Replayed { commit: Some(_), .. }) => Stopped::NotStarted,
				_ => Stopped::Paused,
			});
		}
		let nothing_staged = !status.files.iter().any(|file| file.state.has_staged());
		let is_only_in_the_files = status.files.iter().any(|file| {
			let is_solution = solved.contains(&file.path) && file.state.has_unstaged();
			(is_solution && !file.state.has_staged()) || (nothing_staged && self.is_edited_since_the_start(file, operation))
		});
		if is_only_in_the_files {
			return Ok(Stopped::NotStaged);
		}
		Ok(match operation {
			Operation::Patches if nothing_staged => Stopped::NotStaged,
			Operation::Rebase(_) if nothing_staged && self.has("MERGE_HEAD")? => Stopped::EmptyMerge,
			// a merge is a commit of its own, also where it changes nothing
			_ if nothing_staged && !matches!(operation, Operation::Merge(_)) => Stopped::Empty,
			_ if solved.is_empty() => Stopped::Uncommitted,
			_ => Stopped::Solved,
		})
	}

	/// the first line that says something in the message that git prepared for an operation
	fn subject_of(&self, message: Option<&[u8]>, operation: &Operation) -> Result<Option<OsString>, GitError> {
		// git prepares no message for these, so one that is there tells of something else
		let message = message.filter(|_| !matches!(operation, Operation::Stash(_) | Operation::Unknown));
		let Some(message) = message else {
			return Ok(None);
		};
		// git puts comments around the words of commits that a rebase puts together, and starts with one, behind a
		// sign that my settings can change
		let is_put_together = self.has("rebase-merge/message-squash")?;
		let comment = message.split(|byte| *byte == b' ').next();
		let comment = comment.filter(|_| is_put_together);
		let subject = Self::lines(message).find(|line| comment.is_none_or(|comment| !line.starts_with(comment)));
		// a squash has no words of its own in front of the list of files
		let subject = subject.filter(|line| !Self::heads_the_conflicts(line));
		Ok(subject.and_then(Field::name))
	}

	/// what an abort throws away without a word in the status: files that git ignores or was told to take for
	/// unchanged, and what stands in the place of a file that is gone or of a folder with a file in conflict
	async fn lost_unseen(
		&self,
		operation: &Operation,
		head: Option<&str>,
		status: &Status,
	) -> Result<BTreeSet<PathBuf>, GitError> {
		// everything else goes back to the commit that is checked out
		let start = self.start_of(operation).await?;
		let mut lost = match start.or(head.map(String::from)) {
			Some(start) => self.all_ignored_in_the_way(OsStr::new(&start)).await?,
			None => BTreeSet::new(),
		};
		// git puts the folder of a file in conflict back over a file that took its place
		let in_conflict = status.files.iter();
		let in_conflict = in_conflict.filter(|file| matches!(file.state, FileState::Conflicted(_)));
		let in_conflict = in_conflict.map(|file| file.path.clone());
		let in_conflict = in_conflict.collect::<BTreeSet<_>>();
		let mut standing = self.untracked_at(Self::names(&in_conflict)).await?;
		standing.retain(|standing| {
			let mut below = in_conflict.iter();
			below.any(|path| path != standing && path.starts_with(standing))
		});
		lost.extend(standing);
		if matches!(operation, Operation::Rebase(_)) {
			let marked = self.marked().await?.into_iter();
			let taken_for_unchanged = marked.filter(|(mark, _)| mark.is_ascii_lowercase());
			lost.extend(taken_for_unchanged.map(|(_, name)| Self::path(&name)));
			// git clears a folder where such a file was, with all it holds, and a file where the folder of it was
			// one with a repository in it counts as a file of another type
			let gone = status.files.iter().filter(|file| {
				matches!(file.state, FileState::Changed { unstaged: Some(Change::Deleted | Change::TypeChanged), .. })
			});
			let gone = gone.map(|file| file.path.clone()).chain(lost.iter().cloned());
			let gone = Self::names(&gone.collect::<Vec<_>>());
			lost.extend(self.untracked_at(gone).await?);
		}
		Ok(lost)
	}

	/// the commit that git noted down before the first of several steps, and that its abort sets the branch back to
	async fn start_of(&self, operation: &Operation) -> Result<Option<String>, GitError> {
		let starts: &[&str] = match operation {
			Operation::Rebase(_) => &["rebase-merge/orig-head", "rebase-apply/orig-head"],
			// git keeps this one with the references, which can be in tables
			Operation::Patches => return self.commit_of(b"ORIG_HEAD").await,
			Operation::CherryPick(_) | Operation::Revert(_) => &["sequencer/head"],
			_ => &[],
		};
		for name in starts {
			let kept = self.kept(name).await?.unwrap_or_default();
			if let Some(commit) = Field::hash(kept.trim_ascii_end()) {
				return self.commit_of(commit.as_bytes()).await;
			}
		}
		Ok(None)
	}

	/// the commits that an abort takes off the branch, newest first: the ones made since the operation began that
	/// change something else than a commit that comes back does, because a conflict was solved in them or they are
	/// new
	pub async fn lost_commits(&self, shown: &InProgress) -> Result<Vec<Commit>, GitError> {
		if shown.moved {
			return Ok(Vec::new());
		}
		let made = match (self.start_of(&shown.operation).await?, &shown.operation) {
			(Some(start), Operation::Rebase(rebase)) if let Some(onto) = &rebase.onto => {
				format!("{start}...HEAD\n^{onto}\n")
			}
			(Some(start), _) => format!("{start}...HEAD\n"),
			// patches that began before the first commit of a branch take all of it along
			(None, Operation::Patches) => String::from("HEAD\n"),
			(None, _) => return Ok(Vec::new()),
		};
		let list = [&Commit::LIST[..], &["--right-only", "--cherry-pick"]].concat();
		let list = Invocation::git(Effect::Reads, &self.folder, &list).input(made.into_bytes());
		self.listed_by(list).await
	}

	pub(super) const SOLVED: [&'static str; 3] = ["ls-files", "--resolve-undo", "-z"];

	/// the files whose conflict was solved, which git remembers in the index until its next merge
	async fn solved(&self) -> Result<BTreeSet<PathBuf>, GitError> {
		let solved = self.index_paths(&Self::SOLVED).await?.into_iter();
		Ok(solved.map(|solved| PathBuf::from(OsStr::from_bytes(&solved.path))).collect())
	}

	/// the stashes that the other side of every conflict can come from
	async fn stashes_behind(&self, conflicts: &[IndexPath]) -> Result<Vec<Stash>, GitError> {
		let stashes = self.stashes().await?;
		let commits = stashes.iter().map(|stash| &stash.commit[..]);
		let held = self.held_by(&commits.collect::<Vec<_>>(), conflicts).await?;
		let held = stashes.into_iter().zip(held).filter(|(_, held)| *held);
		Ok(held.map(|(stash, _)| stash).collect())
	}

	/// whether each of some commits can be the other side of every conflict, by what it holds
	async fn held_by(&self, commits: &[&str], conflicts: &[IndexPath]) -> Result<Vec<bool>, GitError> {
		// the file in the commit, and in the one that it was made on
		let names = commits.iter().flat_map(|commit| {
			let names = conflicts.iter().map(|conflict| &conflict.path[..]);
			let commit = commit.as_bytes();
			names.flat_map(move |name| [commit, b":", name, b"\0", commit, b"^1:", name, b"\0"].concat())
		});
		let options = ["cat-file", "--batch-check=%(objectname)", "-Z"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &options).input(names.collect());
		let held = Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await?;
		// where a commit has no such file, git answers with words, and the conflict has no such side
		let held = held.split(|byte| *byte == 0);
		let held = held.filter(|answer| !answer.is_empty()).map(Field::hash);
		let held = held.collect::<Vec<_>>();
		let sides = conflicts.iter().map(|conflict| {
			let side = |stage| {
				let side = conflict.entries.iter().find(|entry| entry.stage == stage);
				side.map(|entry| entry.blob.clone())
			};
			(side(3), side(1))
		});
		let sides = sides.collect::<Vec<_>>();
		// the last conflict can have been solved since the status was read
		let commits = held.chunks(2 * sides.len().max(1));
		let held = commits.map(|held| {
			let mut held = held.chunks(2).zip(&sides);
			// a side that is missing is held by a commit that deleted the file, which had it before, and not by one
			// that never knew it
			held.len() == sides.len()
				&& held
					.all(|(held, (theirs, base))| held.first() == Some(theirs) && (theirs.is_some() || held.get(1) == Some(base)))
		});
		Ok(held.collect())
	}

	/// the paths of the index as ls-files lists them with some options
	pub(super) async fn index_paths(&self, options: &[&'static str]) -> Result<Vec<IndexPath>, GitError> {
		let list = Invocation::git(Effect::Reads, &self.folder, options);
		let list = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		IndexPath::parse(&list).ok_or(GitError::Unreadable(Unreadable::Index))
	}

	/// goes back to before an operation, if everything about it is still as it was shown
	/// what was solved or staged since, or only edited during a rebase, would be thrown away with the rest, and it is
	/// in no commit
	pub(super) async fn abort(&self, shown: &InProgress) -> Result<Done, GitError> {
		let status = self.status().await?;
		let now = self.in_progress(&status).await?;
		if now.as_ref() != Some(shown) {
			return Err(GitError::NoLongerInProgress);
		}
		// a rebase has a way back of its own, which gives back what git wrote over
		if matches!(shown.operation, Operation::Rebase(_)) {
			return self.abort_rebase(shown, &status).await;
		}
		// a stash that met a renamed file is not known by its files, and the way back fits only where everything is
		// as that stash left it
		let can_be_a_stash = matches!(shown.operation, Operation::Stash(_) | Operation::Unknown);
		let applied = self.applied_in_conflict().filter(|_| can_be_a_stash);
		// what was staged before a stash came is a part of it to git, and only the app knows it from what it saved
		if let Some(entry) = &applied
			&& let Some(after) = &entry.after
			&& let Ok(now) = self.current(&entry.before).await
		{
			match self.put_back(entry, after, &now).await {
				// something was staged since, or a file that the stash wrote was edited, so git's way is the one that is
				// left, which throws away what was staged before the stash
				Err(GitError::UndoStale(_)) => {}
				done => return done,
			}
		}
		// git refuses to go back over a file that was staged and edited after that, and what it holds is among what
		// the question named, so the edit is staged too, except where the abort only ends the operation
		// a folder in the place of such a file would be staged with all that it holds, which the question didn't name
		let edited = status.files.iter().filter(|file| {
			let on_disk = self.folder.join(&file.path).symlink_metadata();
			!shown.moved
				&& file.state.has_staged()
				&& file.state.has_unstaged()
				&& !on_disk.is_ok_and(|on_disk| on_disk.is_dir())
		});
		let edited = edited.map(|file| file.path.as_os_str().as_bytes());
		let edited = edited.collect::<Vec<_>>();
		if !edited.is_empty() {
			let stage = Invocation::git(Effect::Writes, &self.folder, &Self::STAGE);
			self.succeed(stage.input(edited.join(&0))).await?;
		}
		let abort = Invocation::git(Effect::Writes, &self.folder, shown.operation.way_back());
		let left = self.commit_id().await?;
		let outcome = self.succeed(abort).await?;
		// the way back is gone, whatever becomes of the undo information
		self.retire_solutions(left).await.ok();
		// an entry that has nothing left to bring back is none to undo
		if let Some(entry) = &applied
			&& let Ok(now) = self.current(&entry.before).await
			&& now == entry.before
		{
			self.forget(entry.id).await?;
		}
		// git ends a list of commits without going back where i made a commit since, and only says so
		Ok(if outcome.errors.is_empty() { Done::Quietly } else { Done::GitSays(GitError::Warned(outcome).to_string()) })
	}

	/// takes out of what can be undone what was staged of files in conflict, whose undo would bring back a conflict
	/// that belongs to nothing once the operation or the step of a rebase is over
	/// that is what was staged on the commit that was left or that is checked out now, because a solution on any other
	/// one is of an operation that has ended since, and comes back with the undo of its commit
	pub(super) async fn retire_solutions(&self, left: Option<String>) -> Result<(), GitError> {
		let ends = [left, self.commit_id().await?];
		let journal = self.journal();
		for id in journal.ids()? {
			let is_solution = journal.read(id).is_ok_and(|entry| {
				let State::Index { staged, commit, .. } = &entry.before else {
					return false;
				};
				// a conflict that was opened again is only in what the action left
				let left = entry.after.iter().flat_map(State::staged);
				let mut entries = staged.iter().chain(left).flat_map(|path| &path.entries);
				ends.contains(commit) && entries.any(|entry| entry.stage > 0)
			});
			if is_solution {
				journal.retire(id)?;
			}
		}
		Ok(())
	}

	/// whether an action staged what solves a conflict whose operation or step is over, here or in a terminal, so that
	/// an undo would bring the conflict back into something else
	/// git remembers a solved conflict until the index is written anew, and once it doesn't, the solution must still
	/// be staged, and either something waits or the conflict is one of a stash, which nothing waits for
	pub(super) fn is_solution_of_the_past<'undo>(
		&'undo self,
		entry: &'undo Entry,
		after: &'undo State,
		now: &'undo State,
	) -> Pin<Box<dyn Future<Output = Result<bool, GitError>> + Send + 'undo>> {
		let State::Index { staged, file, .. } = &entry.before else {
			return Box::pin(async { Ok(false) });
		};
		let (left, now) = (after.staged(), now.staged());
		let solved = staged.iter().filter(|path| {
			let mut entries = path.entries.iter();
			entries.any(|side| side.stage > 0) && !left.contains(path)
		});
		let solved = solved.map(|path| IndexPath { path: path.path.clone(), entries: path.entries.clone() });
		let mut solved = solved.collect::<Vec<_>>();
		Box::pin(async move {
			// where git refused to stage the solution, only the file has it, and that is a solution of this step too
			if solved.is_empty() && file.is_none() {
				return Ok(false);
			}
			// what comes next can wait at the same commit, and git can still remember a conflict that is over
			if let Some(Own::Stopped(stop)) = &entry.own
				&& **stop != self.stop().await?
			{
				return Ok(true);
			}
			let remembered = self.index_paths(&Self::SOLVED).await?;
			solved.retain(|path| !remembered.contains(path));
			if solved.is_empty() {
				return Ok(false);
			}
			let is_staged = solved.iter().all(|path| {
				let mut left_there = left.iter().filter(|kept| kept.path == path.path);
				left_there.any(|kept| now.contains(kept))
			});
			let belongs_here =
				is_staged && (self.concludes_something().await? || !self.stashes_behind(&solved).await?.is_empty());
			Ok(!belongs_here)
		})
	}

	/// the undo entry of a stash that stopped in a conflict, where that is the last thing that the app did
	/// an entry that can't be read is none to go by, and git has its own way back
	fn applied_in_conflict(&self) -> Option<Entry> {
		let journal = self.journal();
		let newest = journal.ids().ok()?.first().copied()?;
		let entry = journal.read(newest).ok()?;
		matches!(entry.after, Some(State::Applied { index: None, .. })).then_some(entry)
	}

	/// whether git can have left a mark of something in progress, by what stands in its folder
	/// where it keeps the references in tables, the marks of a pick and a revert are in there too, and only git can
	/// say more
	fn is_marked(&self) -> Result<bool, GitError> {
		for mark in Self::UNFINISHED.into_iter().chain(["reftable"]) {
			if self.has(mark)? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// the message that git prepared for the next commit and would open an editor with, without the files in conflict
	/// that it lists below as a comment, and nothing where git has none or it is no text
	pub async fn prepared_message(&self) -> Result<Option<String>, GitError> {
		let Some(message) = self.kept("MERGE_MSG").await? else {
			return Ok(None);
		};
		let squashed = self.kept("SQUASH_MSG").await?.unwrap_or_default();
		let message = [&squashed, Self::without_the_conflicts(&message)].concat();
		let message = String::from_utf8(message).ok();
		Ok(message.filter(|message| !message.trim().is_empty()))
	}

	fn without_the_conflicts(message: &[u8]) -> &[u8] {
		let lines = message.split_inclusive(|byte| *byte == b'\n').collect::<Vec<_>>();
		let heading = lines.iter().rposition(|line| Self::heads_the_conflicts(line.trim_ascii_end()));
		let sign = heading.and_then(|heading| lines[heading].split(|byte| *byte == b' ').next());
		let is_comment = |line: &&[u8]| sign.is_some_and(|sign| line.starts_with(sign));
		let comments = lines.iter().rev().take_while(|line| is_comment(line)).count();
		let own = lines.len() - comments;
		// a message of mine can have such a line itself, and more words below it
		match heading {
			Some(heading) if own <= heading => {
				let own = &message[..lines[..own].concat().len()];
				// git puts one empty line above them
				own.strip_suffix(b"\n").filter(|own| own.ends_with(b"\n")).unwrap_or(own)
			}
			_ => message,
		}
	}

	/// what is in progress where git left a mark of it
	pub(super) async fn marked_operation(&self, head: Option<&str>) -> Result<Option<Operation>, GitError> {
		if self.has("rebase-apply/applying")? {
			return Ok(Some(Operation::Patches));
		}
		// asked for by their full names, these are never a branch that somebody gave the same name
		let marks = Invocation::git(
			Effect::Reads,
			&self.folder,
			&[
				"for-each-ref",
				"--include-root-refs",
				"--format=%(refname)%00%(objectname)",
				"CHERRY_PICK_HEAD",
				"REVERT_HEAD",
				"REBASE_HEAD",
			],
		);
		// git walks over all references for this and warns about any damaged one, which says nothing about these
		let marks = Self::read(&self.runner, marks, Warnings::AreBesideThePoint).await?;
		let marks = Self::lines(&marks).map(|line| {
			let (name, hash) = Field::split_once(line, b"\0")?;
			Some((name, Field::hash(hash)?))
		});
		let mut marks = marks.collect::<Option<BTreeMap<_, _>>>().ok_or(GitError::Unreadable(Unreadable::References))?;
		// a rebase comes first, because its steps can be merges and picks themselves
		for (folder, step, steps) in [("rebase-merge", "msgnum", "end"), ("rebase-apply", "next", "last")] {
			if !self.has(folder)? {
				continue;
			}
			let fact = async |name: &str| {
				let fact = self.kept(&format!("{folder}/{name}")).await?;
				Ok::<_, GitError>(fact.unwrap_or_default().trim_ascii_end().to_vec())
			};
			let step = Field::number(&fact(step).await?);
			let branch = fact("head-name").await?;
			let onto = Field::hash(&fact("onto").await?);
			return Ok(Some(Operation::Rebase(Box::new(Rebase {
				branch: branch.strip_prefix(b"refs/heads/").and_then(Field::name),
				onto_name: None,
				onto,
				commit: marks.remove(&b"REBASE_HEAD"[..]),
				// as in any merge, only the last of several can stop
				merged: self.merged().await?.and_then(|mut merged| merged.pop()),
				progress: step.zip(Field::number(&fact(steps).await?)),
			}))));
		}
		if let Some(merged) = self.merged().await? {
			return Ok(Some(Operation::Merge(merged)));
		}
		let todo = self.kept("sequencer/todo").await?.unwrap_or_default();
		let options = self.kept("sequencer/opts").await?.unwrap_or_default();
		let lands = if Self::lines(&options).any(|line| line.trim_ascii() == b"no-commit = true") {
			Lands::Staged
		} else {
			Lands::Committed
		};
		let replayed =
			|commit| Replayed { commit, proven: None, waiting: Self::steps(&todo).count().saturating_sub(1), lands };
		if let Some(commit) = marks.remove(&b"CHERRY_PICK_HEAD"[..]) {
			return Ok(Some(Operation::CherryPick(replayed(Some(commit)))));
		}
		if let Some(commit) = marks.remove(&b"REVERT_HEAD"[..]) {
			return Ok(Some(Operation::Revert(replayed(Some(commit)))));
		}
		let mut words = Self::steps(&todo).next().into_iter().flatten();
		let way = match words.next() {
			Some(b"pick") => Replay::Pick,
			Some(b"revert") => Replay::Revert,
			_ => return Ok(None),
		};
		let hash = words.next().unwrap_or_default();
		let commit = match Field::hash(hash) {
			Some(hash) if lands == Lands::Committed && self.is_made(way, &hash, head).await? => None,
			commit => commit,
		};
		Ok(Some(match way {
			Replay::Pick => Operation::CherryPick(replayed(commit)),
			Replay::Revert => Operation::Revert(replayed(commit)),
		}))
	}

	/// the commits that a merge brings in, where one waits for its commit
	async fn merged(&self) -> Result<Option<Vec<String>>, GitError> {
		let Some(merged) = self.kept("MERGE_HEAD").await? else {
			return Ok(None);
		};
		let merged = Self::lines(&merged).filter_map(Field::hash);
		let merged = merged.collect::<Vec<_>>();
		// a tag with words of its own is noted down by its own hash, and one that can't be read is no reason to hide
		// what waits
		let options = ["rev-list", "--no-walk=unsorted", "--stdin"];
		let commits = Invocation::git(Effect::Reads, &self.folder, &options);
		let commits = commits.input(merged.join("\n").into_bytes());
		let commits = Self::read(&self.runner, commits, Warnings::AreBesideThePoint).await;
		Ok(Some(match commits {
			Ok(commits) => Self::lines(&commits).filter_map(Field::hash).collect(),
			Err(_) => merged,
		}))
	}

	/// what was typed for the commit that a rebase is onto, which git only writes down beside the moves of what is
	/// checked out, and nothing where that can't be read, because it only decides between two names
	async fn onto_name(&self, onto: &str) -> Option<OsString> {
		// the app gives git the hash
		if let Ok(Some(picked)) = self.picked_onto() {
			return Some(picked);
		}
		let last = [
			"log",
			"--walk-reflogs",
			"--max-count=1",
			"--fixed-strings",
			"--grep-reflog=rebase (start): checkout ",
			"--format=%H%x00%gs",
			"--no-show-signature",
			"--encoding=UTF-8",
		];
		let last = Invocation::git(Effect::Reads, &self.folder, &last);
		let last = Self::read(&self.runner, last, Warnings::AreBesideThePoint).await;
		let last = last.ok()?;
		// where git was told to write no such list, the last entry can be of a rebase before this one
		let last = last.strip_prefix(onto.as_bytes())?;
		let (_, name) = Field::split_once(last.trim_ascii_end(), b"checkout ")?;
		Field::name(name)
	}

	/// whether the first commit of a list without a mark is made, and not one that git could not begin with
	async fn is_made(&self, way: Replay, hash: &str, head: Option<&str>) -> Result<bool, GitError> {
		let moved = self.moved("sequencer", head).await?;
		let Some(head) = head.filter(|_| !moved) else {
			return Ok(true);
		};
		// git moves that place along with a single commit that it takes in the middle of the list
		let tree = self.tree_of(head).await?;
		let replayed = self.trial_replay(way, &[String::from(hash)], &tree).await;
		match replayed {
			Ok((trees, stops)) => Ok(!stops && trees == [tree]),
			// where git can't say, the commit is not known to be made
			Err(GitError::Refused(_)) => Ok(false),
			Err(error) => Err(error),
		}
	}

	/// whether i made a commit since git stopped, which it noted in this folder of its own
	async fn moved(&self, folder: &str, head: Option<&str>) -> Result<bool, GitError> {
		let stopped_at = self.kept(&format!("{folder}/abort-safety")).await?;
		let head = head.unwrap_or_default().as_bytes();
		Ok(stopped_at.is_some_and(|stopped_at| stopped_at.trim_ascii_end() != head))
	}

	/// whether git keeps something under this name in its folder for this working tree
	pub(super) fn has(&self, name: &str) -> Result<bool, GitError> {
		let found = self.git_directory.join(name).try_exists();
		// what can't be looked at is not the same as what isn't there
		found.map_err(GitError::unreadable)
	}

	/// what git keeps in a file under this name in its folder for this working tree
	/// only a plain file is read, because a pipe that somebody put there would never end
	pub(super) async fn kept(&self, name: &str) -> Result<Option<Vec<u8>>, GitError> {
		let file = self.git_directory.join(name);
		let content = match fs::symlink_metadata(&file).await {
			Ok(metadata) if metadata.is_file() => fs::read(&file).await,
			Ok(_) => return Ok(None),
			Err(error) => Err(error),
		};
		match content {
			Ok(content) => Ok(Some(content)),
			// git can end the operation between two looks at its folder
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
			Err(error) => Err(GitError::FileUnreadable(error.kind())),
		}
	}

	pub(super) fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
		text.split(|byte| *byte == b'\n').filter(|line| !line.is_empty())
	}

	/// the steps in a list of git's sequencer, each as its words, between which git takes any run of spaces and
	/// tabs, also in front of the first one
	pub(super) fn steps(list: &[u8]) -> impl Iterator<Item = impl Iterator<Item = &[u8]>> {
		Self::lines(list).map(|step| {
			let words = step.split(|byte| matches!(byte, b' ' | b'\t'));
			words.filter(|word| !word.is_empty())
		})
	}

	/// git lists the files in conflict at the end of a message that it prepares, behind a sign for a comment that
	/// my settings can change
	fn heads_the_conflicts(line: &[u8]) -> bool {
		line.ends_with(b" Conflicts:")
	}

	/// whether one of these files is in that list, where each stands behind a tab
	fn lists_one_of<'file>(message: &[u8], files: impl Iterator<Item = &'file Path>) -> bool {
		// the sign for a comment comes again after a line feed in a name, so only its first line is compared
		let names = files.map(|path| {
			let mut lines = path.as_os_str().as_bytes().split(|byte| *byte == b'\n');
			lines.next().unwrap_or_default()
		});
		let names = names.collect::<BTreeSet<_>>();
		Self::lines(message)
			.skip_while(|line| !Self::heads_the_conflicts(line))
			.filter_map(|line| Field::split_once(line, b"\t"))
			.any(|(_, listed)| names.contains(listed))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{InProgress, Operation, Rebase, Replayed, Squashed, Stopped, TerminalCommand},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Conflict, Done, GitError, Hooks, Lands, MergeCommit, Repository, Risk, SignOff},
			sandbox::{Random, Sandbox, Snapshot},
		},
		std::{
			collections::BTreeSet,
			ffi::{OsStr, OsString},
			fs::{self, Permissions},
			os::unix::{
				ffi::{OsStrExt, OsStringExt},
				fs::{PermissionsExt, symlink},
			},
			path::{Path, PathBuf},
			process::{Command, Output},
			sync::Arc,
		},
	};

	impl Sandbox {
		/// a repository on main and a branch named topic, which both changed the same line of the file
		/// topic has a second commit behind that, and a file named other is the same on both
		pub(crate) fn with_two_sides(&self, name: &str) -> PathBuf {
			let folder = self.repository(name);
			self.with_two_sides_in(&folder);
			folder
		}

		fn with_two_sides_in(&self, folder: &Path) {
			fs::write(folder.join("other"), "1\n").expect("written");
			self.commit(folder, "file", "base\n");
			self.git(folder, &["checkout", "--quiet", "-b", "topic"]);
			self.commit(folder, "file", "theirs\n");
			self.commit(folder, "second", "second\n");
			self.git(folder, &["checkout", "--quiet", "main"]);
			self.commit(folder, "file", "ours\n");
		}

		fn hash(&self, folder: &Path, name: &str) -> String {
			let hash = Invocation::git(Effect::Reads, folder, &["rev-parse", "--verify"]);
			let hash = self.run(hash.operand(name).expect("a name"));
			assert!(hash.succeeded(), "{name}");
			String::from(String::from_utf8_lossy(&hash.output).trim_end())
		}

		/// a git command that has to stop
		pub(crate) fn stops(&self, folder: &Path, options: &[&'static str]) {
			let outcome = self.run(Invocation::git(Effect::Writes, folder, options));
			assert!(!outcome.succeeded(), "git {options:?} went through");
		}

		fn opened(&self, folder: &Path) -> Repository {
			smol::block_on(Repository::open(folder, Arc::clone(self.runner()), &[])).expect("opens")
		}

		fn looked_at(&self, folder: &Path) -> Result<Option<InProgress>, GitError> {
			let repository = self.opened(folder);
			let status = smol::block_on(repository.status()).expect("a status");
			smol::block_on(repository.in_progress(&status))
		}

		fn in_progress(&self, folder: &Path) -> Option<InProgress> {
			self.looked_at(folder).expect("readable")
		}

		pub(crate) fn waiting(&self, folder: &Path) -> InProgress {
			self.in_progress(folder).expect("something is going on")
		}

		/// the hashes of the commits that an abort takes along
		pub(crate) fn lost_commits(&self, folder: &Path) -> Vec<String> {
			let shown = self.waiting(folder);
			let made = smol::block_on(self.opened(folder).lost_commits(&shown));
			let made = made.expect("a list").into_iter();
			made.map(|commit| commit.hash).collect()
		}

		fn operation(&self, folder: &Path) -> Operation {
			self.waiting(folder).operation
		}

		/// what waits after the stash at a place of the list was applied
		fn stash(&self, folder: &Path, place: usize) -> Operation {
			let mut stashes = smol::block_on(self.open(folder).stashes()).expect("a list");
			Operation::Stash(Some(stashes.remove(place)))
		}

		fn why(&self, folder: &Path) -> Stopped {
			self.waiting(folder).stopped
		}

		/// what one side of a conflict holds, where 2 is what git calls ours
		fn staged_side(&self, folder: &Path, side: u8, path: &str) -> Vec<u8> {
			let show = Invocation::git(Effect::Reads, folder, &["cat-file", "blob"]);
			let side = show.operand(format!(":{side}:{path}")).expect("a name");
			self.run(side).output
		}

		/// runs a copied command the way a terminal does, with nothing but the home of the sandbox
		fn pasted(&self, folder: &Path, command: &TerminalCommand) -> Output {
			let home = self.root().join("home");
			Command::new("/bin/zsh")
				.args(["-f", "-c", &command.to_string()])
				.current_dir(folder)
				.env_clear()
				.env("PATH", Self::search_path(self.root()))
				.env("HOME", &home)
				.env("GIT_CONFIG_NOSYSTEM", "1")
				.env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
				.env("GIT_EDITOR", "true")
				.env("GIT_AUTHOR_NAME", "Test")
				.env("GIT_AUTHOR_EMAIL", "test@example.invalid")
				.env("GIT_COMMITTER_NAME", "Test")
				.env("GIT_COMMITTER_EMAIL", "test@example.invalid")
				.output()
				.expect("the shell starts")
		}

		fn pastes(&self, folder: &Path, command: &TerminalCommand) {
			let output = self.pasted(folder, command);
			assert!(output.status.success(), "{command}: {}", String::from_utf8_lossy(&output.stderr));
		}

		/// stops a rebase and has it go on with a list of steps of the test
		pub(crate) fn with_steps(&self, name: &str, steps: impl Fn(&str) -> String) -> PathBuf {
			let folder = self.with_two_sides(name);
			self.git(&folder, &["checkout", "--quiet", "topic"]);
			self.stops(&folder, &["rebase", "--force-rebase", "--exec=false", "main~1"]);
			let tip = self.hash(&folder, "topic");
			fs::write(folder.join(".git/rebase-merge/git-rebase-todo"), steps(&tip)).expect("written");
			self.run(Invocation::git(Effect::Writes, &folder, &["rebase", "--continue"]));
			folder
		}

		/// a rebase that waits at a merge, with a file in conflict
		pub(crate) fn with_a_merge_to_make_again(&self, name: &str) -> PathBuf {
			let folder = self.with_two_sides(name);
			self.git(&folder, &["branch", "side", "topic~1"]);
			self.stops(&folder, &["merge", "side"]);
			fs::write(folder.join("file"), "both\n").expect("written");
			self.git(&folder, &["add", "file"]);
			self.git(&folder, &["commit", "--quiet", "--message=merged"]);
			self.commit(&folder, "after", "after\n");
			self.git(&folder, &["checkout", "--quiet", "-b", "base", "main~3"]);
			self.commit(&folder, "third", "third\n");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			self.stops(&folder, &["rebase", "--rebase-merges", "base"]);
			folder
		}
	}

	impl Operation {
		fn picked(commit: Option<String>, waiting: usize, lands: Lands) -> Self {
			Self::CherryPick(Replayed { commit, proven: None, waiting, lands })
		}

		/// a single pick that only stages, whose commit nothing but its conflicts tell
		fn staged(commit: String) -> Self {
			Self::CherryPick(Replayed { commit: None, proven: Some(commit), waiting: 0, lands: Lands::Staged })
		}
	}

	impl TerminalCommand {
		fn text(command: Option<Self>) -> Option<String> {
			command.map(|command| command.to_string())
		}
	}

	/// one way to come into a conflict in the file, with what git says about it afterwards
	struct Case {
		name: &'static str,
		/// what is checked out first
		on: &'static str,
		command: &'static [&'static str],
		subject: Option<&'static str>,
		resume: Option<&'static str>,
		abort: &'static str,
		operation: fn(&Sandbox, &Path) -> Operation,
		/// the commits that both sides are named by, in no order
		commits: &'static [&'static str],
	}

	impl Case {
		const ALL: [Self; 9] = [
			Self {
				name: "merge",
				on: "main",
				command: &["merge", "topic"],
				subject: Some("Merge branch 'topic'"),
				resume: Some("git merge --continue"),
				abort: "git merge --abort",
				operation: |sandbox, folder| Operation::Merge(vec![sandbox.hash(folder, "topic")]),
				commits: &["topic"],
			},
			Self {
				name: "squash",
				on: "main",
				command: &["merge", "--squash", "topic"],
				subject: None,
				resume: None,
				abort: "git reset --merge",
				operation: |sandbox, folder| {
					Operation::Squash(Some(Squashed {
						name: Some(OsString::from("topic")),
						commit: sandbox.hash(folder, "topic"),
					}))
				},
				commits: &["topic"],
			},
			Self {
				name: "rebase",
				on: "topic",
				command: &["rebase", "main"],
				subject: Some("commit"),
				resume: Some("git rebase --continue"),
				abort: "git rebase --abort",
				operation: |sandbox, folder| {
					Operation::Rebase(Box::new(Rebase {
						branch: Some(OsString::from("topic")),
						onto: Some(sandbox.hash(folder, "main")),
						onto_name: Some(OsString::from("main")),
						commit: Some(sandbox.hash(folder, "topic~1")),
						merged: None,
						progress: Some((1, 2)),
					}))
				},
				commits: &["main", "topic~1"],
			},
			Self {
				name: "rebase the older way",
				on: "topic",
				command: &["rebase", "--apply", "main"],
				subject: Some("commit"),
				resume: Some("git rebase --continue"),
				abort: "git rebase --abort",
				operation: |sandbox, folder| {
					Operation::Rebase(Box::new(Rebase {
						branch: Some(OsString::from("topic")),
						onto: Some(sandbox.hash(folder, "main")),
						onto_name: Some(OsString::from("main")),
						commit: Some(sandbox.hash(folder, "topic~1")),
						merged: None,
						progress: Some((1, 2)),
					}))
				},
				commits: &["main", "topic~1"],
			},
			Self {
				name: "pick",
				on: "main",
				command: &["cherry-pick", "topic~1"],
				subject: Some("commit"),
				resume: Some("git cherry-pick --continue"),
				abort: "git cherry-pick --abort",
				operation: |sandbox, folder| Operation::picked(Some(sandbox.hash(folder, "topic~1")), 0, Lands::Committed),
				commits: &["topic~1"],
			},
			Self {
				name: "two picks",
				on: "main",
				command: &["cherry-pick", "topic~1", "topic"],
				subject: Some("commit"),
				resume: Some("git cherry-pick --continue"),
				abort: "git cherry-pick --abort",
				operation: |sandbox, folder| Operation::picked(Some(sandbox.hash(folder, "topic~1")), 1, Lands::Committed),
				commits: &["topic~1"],
			},
			Self {
				name: "staged pick",
				on: "main",
				command: &["cherry-pick", "--no-commit", "topic~1"],
				subject: Some("commit"),
				resume: None,
				abort: "git reset --merge",
				operation: |sandbox, folder| Operation::staged(sandbox.text(folder, &["rev-parse", "--short", "topic~1"])),
				commits: &["topic~1"],
			},
			Self {
				name: "two staged picks",
				on: "main",
				command: &["cherry-pick", "--no-commit", "topic~1", "topic"],
				subject: Some("commit"),
				resume: Some("git cherry-pick --quit"),
				abort: "git cherry-pick --abort",
				operation: |sandbox, folder| {
					let short = sandbox.text(folder, &["rev-parse", "--short", "topic~1"]);
					Operation::picked(Some(short), 1, Lands::Staged)
				},
				commits: &["topic~1"],
			},
			Self {
				name: "revert",
				on: "topic",
				command: &["revert", "--no-edit", "main"],
				subject: Some("Revert \"commit\""),
				resume: Some("git revert --continue"),
				abort: "git revert --abort",
				operation: |sandbox, folder| {
					Operation::Revert(Replayed {
						commit: Some(sandbox.hash(folder, "main")),
						proven: None,
						waiting: 0,
						lands: Lands::Committed,
					})
				},
				commits: &["main"],
			},
		];

		/// the repository right before the conflict, with a change of mine that has nothing to do with it where
		/// git allows one
		fn begin(&self, sandbox: &Sandbox) -> (PathBuf, Snapshot) {
			let folder = sandbox.with_two_sides(self.name);
			let checkout = Invocation::git(Effect::Writes, &folder, &["checkout", "--quiet"]);
			assert!(sandbox.run(checkout.operand(self.on).expect("a name")).succeeded());
			if self.command[0] != "rebase" {
				fs::write(folder.join("other"), "mine and not staged\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.in_progress(&folder), None, "{}", self.name);
			sandbox.stops(&folder, self.command);
			(folder, start)
		}
	}

	#[test]
	fn in_progress_test_every_conflict_says_what_it_is_and_its_copied_commands_lead_out_of_it() {
		for case in Case::ALL {
			let sandbox = Sandbox::new();
			let (folder, _) = case.begin(&sandbox);
			let found = sandbox.waiting(&folder);
			let lost = match case.name {
				// the second commit of the branch comes along without a conflict
				"merge" | "squash" => vec![PathBuf::from("second")],
				_ => Vec::new(),
			};
			let commits = found.commits.iter().map(|commit| commit.hash.clone());
			let about = case.commits.iter().map(|name| sandbox.hash(&folder, name));
			assert_eq!(commits.collect::<BTreeSet<_>>(), about.collect::<BTreeSet<_>>(), "{}", case.name);
			assert_eq!(
				found,
				InProgress {
					operation: (case.operation)(&sandbox, &folder),
					commits: found.commits.clone(),
					stopped: Stopped::Conflict,
					subject: case.subject.map(OsString::from),
					label: found.label.clone(),
					files: vec![(PathBuf::from("file"), Conflict::BothModified)],
					moved: false,
					lost,
				},
				"{}",
				case.name
			);
			let abort = found.operation.abort().to_string();
			assert_eq!(abort, case.abort, "{}", case.name);
			let resume = found.resume();
			assert_eq!(TerminalCommand::text(resume.clone()).as_deref(), case.resume, "{}", case.name);
			// solved outside the app, with nothing but what the app gave me to copy
			fs::write(folder.join("file"), "both\n").expect("written");
			sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
			let solved = sandbox.in_progress(&folder);
			let Some(resume) = resume else {
				assert_eq!(solved, None, "{}", case.name);
				continue;
			};
			let solved = solved.expect("still waits to go on");
			assert_eq!(solved.files, [], "{}", case.name);
			assert_eq!(solved.stopped, Stopped::Solved, "{}", case.name);
			sandbox.pastes(&folder, &resume);
			assert_eq!(sandbox.in_progress(&folder), None, "{}", case.name);
			assert_eq!(fs::read(folder.join("file")).expect("readable"), b"both\n", "{}", case.name);
		}
	}

	#[test]
	fn in_progress_test_squash_and_staged_pick_name_their_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("by hand");
		// a tip that is older than what it stands on and never touched the file
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let old = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--amend", "--no-edit"]);
		assert!(sandbox.run(old.option("--date", "2001-01-01T00:00:00Z")).succeeded());
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["branch", "a-twin", "topic"]);
		let tip = sandbox.hash(&folder, "topic");
		let labels = folder.join(".git/MERGE_LABELS");
		for (command, name) in [
			(["merge", "--squash", "topic"], Some("topic")),
			(["merge", "--squash", "refs/heads/topic"], Some("refs/heads/topic")),
			(["cherry-pick", "--no-commit", "topic~1"], None),
		] {
			sandbox.stops(&folder, &command);
			let source =
				|name: Option<&str>| Operation::Squash(Some(Squashed { name: name.map(OsString::from), commit: tip.clone() }));
			let short = sandbox.text(&folder, &["rev-parse", "--short", "topic~1"]);
			let is_squash = name.is_some();
			let expected = match is_squash {
				true => source(name),
				false => Operation::staged(short),
			};
			assert_eq!(sandbox.operation(&folder), expected, "{command:?}");
			// an older git doesn't write the labels down, and only a squash has another way to its commit
			fs::remove_file(&labels).expect("git wrote it");
			let expected = match is_squash {
				true => source(None),
				false => Operation::picked(None, 0, Lands::Staged),
			};
			assert_eq!(sandbox.operation(&folder), expected, "{command:?}");
			sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		}
	}

	#[test]
	fn in_progress_test_left_over_labels_name_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("left over");
		let git = folder.join(".git");
		sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic~1"]);
		let labels = fs::read_to_string(git.join("MERGE_LABELS")).expect("git wrote it");
		let real = sandbox.text(&folder, &["rev-parse", "--short", "topic~1"]);
		assert!(labels.contains(&real), "{labels}");
		// a commit that has another version of the file, one without the file, and words that are no commit
		let another = sandbox.text(&folder, &["rev-parse", "--short", "main"]);
		sandbox.git(&folder, &["branch", "beef", "topic~1"]);
		for word in [&another, "0000000", "beefbeef", "--all", "", "\0\0"] {
			fs::write(git.join("MERGE_LABELS"), labels.replace(&real, word)).expect("written");
			assert_eq!(sandbox.operation(&folder), Operation::picked(None, 0, Lands::Staged), "{word:?}");
		}
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		sandbox.stops(&folder, &["merge", "--squash", "topic"]);
		let main = sandbox.hash(&folder, "main");
		fs::write(git.join("SQUASH_MSG"), format!("Squashed\n\ncommit {main}\n")).expect("written");
		assert_eq!(sandbox.operation(&folder), Operation::Squash(None));
	}

	#[test]
	fn in_progress_test_rebase_onto_main_with_a_twin_branch_says_main() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("twins");
		sandbox.git(&folder, &["branch", "a-twin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let onto = |folder: &Path| match sandbox.operation(folder) {
			Operation::Rebase(rebase) => rebase.onto_name,
			waits => panic!("{waits:?}"),
		};
		// my own way to search can take the round brackets for a pattern
		sandbox.git(&folder, &["config", "grep.patternType", "extended"]);
		sandbox.git(&folder, &["config", "log.showSignature", "true"]);
		for command in [&["rebase", "main"][..], &["rebase", "--apply", "main"], &["rebase", "--onto", "main", "main~1"]] {
			sandbox.stops(&folder, command);
			assert_eq!(onto(&folder).as_deref(), Some(OsStr::new("main")), "{command:?}");
			sandbox.git(&folder, &["rebase", "--abort"]);
		}
		// a pull writes other words, so the last ones that are known are of a rebase onto what main was before
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "later", "later\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&folder, &["pull", "--rebase", ".", "main"]);
		assert_eq!(onto(&folder), None);
		sandbox.git(&folder, &["rebase", "--abort"]);
		// and git can have been told to write none at all
		sandbox.git(&folder, &["config", "core.logAllRefUpdates", "false"]);
		fs::remove_dir_all(folder.join(".git/logs")).expect("removed");
		sandbox.stops(&folder, &["rebase", "main"]);
		assert_eq!(onto(&folder), None);
	}

	#[test]
	fn in_progress_test_merge_step_of_a_rebase_names_the_merged_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_merge_to_make_again("again");
		let shown = sandbox.waiting(&folder);
		let Operation::Rebase(rebase) = &shown.operation else {
			panic!("{shown:?}");
		};
		let merged = rebase.merged.clone().expect("a merge");
		assert_ne!(Some(&merged), rebase.commit.as_ref());
		let theirs = Invocation::git(Effect::Reads, &folder, &["cat-file", "blob"]);
		let theirs = sandbox.run(theirs.operand(format!("{merged}:file")).expect("a name"));
		assert_eq!(theirs.output, sandbox.staged_side(&folder, 3, "file"));
		assert!(shown.commits.iter().any(|commit| commit.hash == merged));
	}

	#[test]
	fn in_progress_test_stash_is_the_one_that_was_applied() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("which");
		for words in ["first", "second", "third"] {
			fs::write(folder.join("file"), words).expect("written");
			let push = Invocation::git(Effect::Writes, &folder, &["stash", "push", "--quiet"]);
			assert!(sandbox.run(push.option("--message", words)).succeeded());
		}
		sandbox.commit(&folder, "file", "since\n");
		for (place, words) in [(0, "third"), (1, "second"), (2, "first")] {
			let apply = Invocation::git(Effect::Writes, &folder, &["stash", "apply", "--quiet"]);
			let apply = apply.operand(place.to_string()).expect("a place");
			assert!(!sandbox.run(apply).succeeded());
			let Operation::Stash(Some(stash)) = sandbox.operation(&folder) else {
				panic!("no stash");
			};
			assert_eq!(stash.message, OsString::from(format!("On main: {words}")));
			sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		}
	}

	#[test]
	fn in_progress_test_commit_that_is_checked_out_without_a_branch_is_known() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("detached");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.stops(&folder, &["merge", "topic"]);
		let hashes = sandbox.waiting(&folder).commits.into_iter();
		let hashes = hashes.map(|commit| commit.hash).collect::<BTreeSet<_>>();
		let sides = ["main", "topic"].map(|side| sandbox.hash(&folder, side));
		assert_eq!(hashes, BTreeSet::from(sides));
	}

	#[test]
	fn abort_test_every_operation_goes_back_to_the_start_and_leaves_nothing_to_undo() {
		for case in Case::ALL {
			let sandbox = Sandbox::new();
			let (folder, start) = case.begin(&sandbox);
			// a start on solving it is thrown away with the rest
			fs::write(folder.join("file"), "half solved\n").expect("written");
			let shown = sandbox.waiting(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "{}", case.name);
			assert_eq!(sandbox.snapshot(&folder), start, "{}", case.name);
			assert_eq!(sandbox.in_progress(&folder), None, "{}", case.name);
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{}", case.name);
		}
	}

	#[test]
	fn abort_test_conflicts_that_the_app_ran_into_itself_and_the_undo_of_what_came_before() {
		let by_hash = |sandbox: &Sandbox, folder: &Path, name: &str| OsString::from(sandbox.hash(folder, name));
		for name in ["merge", "squash", "pick", "staged pick", "revert", "staged revert"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides(name);
			// what turned the base into ours can't be taken back once the line is another one again
			let reverted = by_hash(&sandbox, &folder, "main");
			sandbox.commit(&folder, "file", "later\n");
			fs::write(folder.join("before"), "before\n").expect("written");
			sandbox.git(&folder, &["add", "before"]);
			let commit = sandbox.apply(&folder, Action::Commit(String::from("before"), SignOff::No, Hooks::Run));
			assert!(matches!(commit, Ok(Done::Committed(_))), "{name}: {commit:?}");
			let theirs = by_hash(&sandbox, &folder, "topic~1");
			let start = sandbox.snapshot(&folder);
			let action = match name {
				"merge" => Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded),
				"squash" => Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::Never),
				"pick" => Action::CherryPick(vec![theirs], Lands::Committed),
				"staged pick" => Action::CherryPick(vec![theirs], Lands::Staged),
				"revert" => Action::Revert(reverted, Lands::Committed),
				_ => Action::Revert(reverted, Lands::Staged),
			};
			let stopped = sandbox.apply(&folder, action);
			assert!(matches!(stopped, Err(GitError::Refused(_))), "{name}: {stopped:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress), "{name}");
			let shown = sandbox.waiting(&folder);
			let is_named = match shown.operation {
				Operation::Merge(_) => name == "merge",
				Operation::Squash(_) => name == "squash",
				Operation::CherryPick(_) => name.ends_with("pick"),
				Operation::Revert(_) => name.ends_with("revert"),
				_ => false,
			};
			assert!(is_named, "{name}: {shown:?}");
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			// no words are left for a later commit, as after a squash that went through
			assert!(!folder.join(".git/SQUASH_MSG").exists(), "{name}");
			// the commit from before the conflict can be taken back as if nothing had happened
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Commit \u{201c}before\u{201d}"))),
				"{name}"
			);
		}
	}

	#[test]
	fn abort_test_file_that_git_wrote_over_comes_back_with_the_undo_or_with_a_rebase_right_away() {
		// both bring the file named second, which stands there ignored, and stop in the conflict of the other one
		for (action, comes_back_by_itself) in [
			(Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded), false),
			(Action::Rebase(OsString::from("refs/heads/topic"), Risk::Main), true),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("written over");
			Sandbox::ignoring(&folder, "/second\n");
			fs::write(folder.join("second"), "mine\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let said = format!("{action:?}");
			let stopped = sandbox.apply(&folder, action);
			assert!(matches!(stopped, Err(GitError::WroteOver { .. })), "{said}: {stopped:?}");
			let shown = sandbox.waiting(&folder);
			let aborts = sandbox.apply(&folder, Action::Abort(shown));
			assert_eq!(aborts, Ok(Done::Quietly), "{said}");
			if !comes_back_by_itself {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{said}: {undone:?}");
			}
			let mine = fs::read(folder.join("second")).expect("readable");
			assert_eq!(mine, b"mine\n", "{said}");
			assert_eq!(sandbox.snapshot(&folder), start, "{said}");
		}
	}

	#[test]
	fn in_progress_test_stash_is_not_taken_for_a_pick_that_left_its_message_behind() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stash");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "since\n");
		// a pick that went through and only staged its changes leaves the message of the commit where it is
		sandbox.git(&folder, &["cherry-pick", "--no-commit", "topic"]);
		assert!(folder.join(".git/MERGE_MSG").exists());
		assert_eq!(sandbox.in_progress(&folder), None);
		fs::write(folder.join("other"), "mine and not staged\n").expect("written");
		let stash = sandbox.hash(&folder, "stash@{0}");
		let start = sandbox.snapshot(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash.clone()));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
		let found = sandbox.waiting(&folder);
		assert_eq!(found.operation, sandbox.stash(&folder, 0));
		assert_eq!(found.subject, None);
		assert_eq!(found.files, [(PathBuf::from("file"), Conflict::BothModified)]);
		assert_eq!(found.lost, [Path::new("second")]);
		assert_eq!(found.resume(), None);
		assert_eq!(found.operation.abort().to_string(), "git reset --merge");
		// git can't tell what was staged before from what the stash brought, and the app can
		assert_eq!(sandbox.apply(&folder, Action::Abort(found)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.in_progress(&folder), None);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.hash(&folder, "stash@{0}"), stash, "the stash stays in the list");
	}

	impl Sandbox {
		/// a stash that the app applied and that did not fit, with an edit and something staged that were there
		/// before, and the start of it all
		fn stash_in_conflict(&self, name: &str) -> (PathBuf, Snapshot) {
			let folder = self.with_two_sides(name);
			fs::write(folder.join("file"), "put aside\n").expect("written");
			self.git(&folder, &["stash", "push", "--quiet"]);
			self.commit(&folder, "file", "since\n");
			fs::write(folder.join("staged"), "staged and nowhere else\n").expect("written");
			self.git(&folder, &["add", "staged"]);
			fs::write(folder.join("other"), "mine and not staged\n").expect("written");
			let start = self.snapshot(&folder);
			let stash = self.hash(&folder, "stash@{0}");
			let applied = self.apply(&folder, Self::applying(stash));
			assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
			(folder, start)
		}
	}

	#[test]
	fn abort_test_stash_in_conflict_goes_back_to_the_exact_start_like_its_undo() {
		let abort = |sandbox: &Sandbox, folder: &Path| Action::Abort(sandbox.waiting(folder));
		let undo = |_: &Sandbox, _: &Path| Action::Undo(None);
		for (name, way) in [("abort", abort as fn(&Sandbox, &Path) -> Action), ("undo", undo)] {
			let sandbox = Sandbox::new();
			let (folder, start) = sandbox.stash_in_conflict(name);
			let back = sandbox.apply(&folder, way(&sandbox, &folder));
			assert_eq!(back, Ok(Done::Undone(String::from("Apply stash"))), "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			assert_eq!(sandbox.in_progress(&folder), None, "{name}");
			// the conflict is over, so the next undo is about nothing or about what came before
			let again = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(again, Ok(Done::NothingToUndo), "{name}");
		}
	}

	#[test]
	fn abort_test_stash_whose_conflict_i_edited_goes_the_way_of_git_and_names_what_goes() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.stash_in_conflict("half solved");
		fs::write(folder.join("file"), "half solved\n").expect("written");
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, [Path::new("staged")]);
		let aborted = sandbox.apply(&folder, Action::Abort(shown));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.in_progress(&folder), None);
		assert_eq!(Sandbox::read(&folder, "file"), "since\n");
		assert_eq!(Sandbox::read(&folder, "other"), "mine and not staged\n");
		let stashes = sandbox.text(&folder, &["stash", "list"]);
		assert_eq!(stashes.lines().count(), 1);
	}

	#[test]
	fn abort_test_stash_after_which_i_edited_another_file_brings_back_what_was_staged() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.stash_in_conflict("another file");
		fs::write(folder.join("other"), "edited since\n").expect("written");
		let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert_eq!(aborted, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.in_progress(&folder), None);
		assert_eq!(Sandbox::read(&folder, "file"), "since\n");
		assert_eq!(Sandbox::read(&folder, "other"), "edited since\n");
		let staged = sandbox.text(&folder, &["show", ":staged"]);
		assert_eq!(staged, "staged and nowhere else");
		let stashes = sandbox.text(&folder, &["stash", "list"]);
		assert_eq!(stashes.lines().count(), 1);
	}

	#[test]
	fn abort_test_stash_from_a_terminal_leaves_the_undo_of_an_older_one_of_the_app_alone() {
		let sandbox = Sandbox::new();
		let (folder, start) = sandbox.stash_in_conflict("older");
		let shown = sandbox.waiting(&folder);
		sandbox.apply(&folder, Action::Abort(shown)).expect("back");
		sandbox.stops(&folder, &["stash", "apply"]);
		let shown = sandbox.waiting(&folder);
		let aborted = sandbox.apply(&folder, Action::Abort(shown));
		assert_eq!(aborted, Ok(Done::Quietly));
		// git alone takes what was staged with it, which the list of what goes says before
		assert_ne!(sandbox.snapshot(&folder), start);
		assert!(!folder.join("staged").exists());
	}

	#[test]
	fn abort_test_stash_from_a_terminal_leaves_what_the_app_did_last_as_it_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("renamed");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "since\n");
		let rename = Action::RenameBranch { from: OsString::from("topic"), to: OsString::from("renamed") };
		sandbox.apply(&folder, rename).expect("renamed");
		let start = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["stash", "apply"]);
		let shown = sandbox.waiting(&folder);
		let aborted = sandbox.apply(&folder, Action::Abort(shown));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_test_changes_that_come_back_in_conflict_after_a_switch_stay_in_the_stash() {
		let applied = || Done::Undone(String::from("Apply stash"));
		for (name, half_solved, says) in [("untouched", None, applied()), ("half solved", Some("half\n"), Done::Quietly)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch(name);
			fs::write(folder.join("file"), "mine\n").expect("written");
			let switched = sandbox.apply(
				&folder,
				Action::WithStash {
					message: String::from("aside"),
					reapplies: true,
					then: Box::new(Action::Switch(OsString::from("other"))),
				},
			);
			let Err(GitError::StashKept { cause, .. }) = &switched else {
				panic!("{name}: {switched:?}");
			};
			assert_eq!(**cause, GitError::BackInConflict, "{name}");
			if let Some(half_solved) = half_solved {
				fs::write(folder.join("file"), half_solved).expect("written");
			}
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.operation, sandbox.stash(&folder, 0), "{name}");
			let aborted = sandbox.apply(&folder, Action::Abort(shown));
			assert_eq!(aborted, Ok(says), "{name}");
			let text = |command: &[&'static str]| sandbox.text(&folder, command);
			assert_eq!(text(&["status", "--porcelain"]), "", "{name}");
			assert_eq!(text(&["show", "stash@{0}:file"]), "mine", "{name}");
			assert_eq!(text(&["branch", "--show-current"]), "other", "{name}");
			// the stash that was applied is dealt with, and the undo is about the switch before it
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{name}: {undone:?}");
			assert_eq!(text(&["branch", "--show-current"]), "main", "{name}");
			// what was put aside for the switch is back where it was
			assert_eq!(text(&["status", "--porcelain"]), " M file", "{name}");
			assert_eq!(text(&["stash", "list"]), "", "{name}");
		}
	}

	#[test]
	fn in_progress_test_stash_is_not_taken_for_a_squash_that_left_its_message_behind() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stash");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.git(&folder, &["checkout", "--quiet", "topic~1"]);
		// a squash that went through leaves its message until the commit
		sandbox.git(&folder, &["merge", "--squash", "topic"]);
		assert!(folder.join(".git/SQUASH_MSG").exists());
		assert_eq!(sandbox.in_progress(&folder), None);
		sandbox.stops(&folder, &["stash", "apply"]);
		assert_eq!(sandbox.operation(&folder), sandbox.stash(&folder, 0));
	}

	#[test]
	fn in_progress_test_stash_is_not_taken_for_what_was_solved_in_another_file_before_it() {
		for command in [&["cherry-pick", "--no-commit", "topic~1"][..], &["merge", "--squash", "topic"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("stash");
			fs::write(folder.join("other"), "put aside\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.commit(&folder, "other", "since\n");
			sandbox.stops(&folder, command);
			fs::write(folder.join("file"), "both\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			assert_eq!(sandbox.in_progress(&folder), None, "{command:?}");
			sandbox.stops(&folder, &["stash", "apply"]);
			let found = sandbox.waiting(&folder);
			assert_eq!(
				(found.operation, found.subject, found.files),
				(sandbox.stash(&folder, 0), None, vec![(PathBuf::from("other"), Conflict::BothModified)]),
				"{command:?}"
			);
		}
	}

	#[test]
	fn in_progress_test_stash_is_not_taken_for_a_pick_whose_own_words_name_the_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stash");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.git(&folder, &["commit", "--quiet", "--amend", "--message=see\n\n\tfile"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "since\n");
		sandbox.git(&folder, &["cherry-pick", "--no-commit", "topic"]);
		let message = fs::read_to_string(folder.join(".git/MERGE_MSG")).expect("readable");
		assert!(message.contains("\n\tfile"), "{message}");
		sandbox.stops(&folder, &["stash", "apply"]);
		assert_eq!(sandbox.operation(&folder), sandbox.stash(&folder, 0));
	}

	#[test]
	fn in_progress_test_staged_pick_of_a_file_whose_name_breaks_the_list_of_git() {
		for name in ["line\nfeed", "\nfeed", "a\ttab"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("names");
			sandbox.commit(&folder, name, "base\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, name, "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, name, "ours\n");
			sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic"]);
			assert_eq!(
				sandbox.operation(&folder),
				Operation::staged(sandbox.text(&folder, &["rev-parse", "--short", "topic"])),
				"{name:?}"
			);
		}
	}

	#[test]
	fn in_progress_test_damaged_branch_that_has_nothing_to_do_with_it_hides_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("damaged branch");
		let start = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["cherry-pick", "topic~1"]);
		// a loss of power can leave a branch without a byte in it
		let broken = folder.join(".git/refs/heads/broken");
		fs::write(&broken, "").expect("written");
		let shown = sandbox.waiting(&folder);
		let commit = sandbox.hash(&folder, "topic~1");
		assert_eq!(shown.operation, Operation::picked(Some(commit), 0, Lands::Committed));
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.in_progress(&folder), None);
		fs::remove_file(broken).expect("still there");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_test_conflict_that_was_solved_or_replaced_since_it_was_shown_loses_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stale");
		sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic~1"]);
		let shown = sandbox.waiting(&folder);
		// solved and staged in a terminal, while the app still shows the conflict
		fs::write(folder.join("file"), "solved by me\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let solved = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown.clone())), Err(GitError::NoLongerInProgress));
		assert_eq!(sandbox.snapshot(&folder), solved);
		// and something else is in progress by now
		sandbox.git(&folder, &["commit", "--quiet", "--message=solved"]);
		sandbox.stops(&folder, &["merge", "topic"]);
		let merging = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Err(GitError::NoLongerInProgress));
		assert_eq!(sandbox.snapshot(&folder), merging);
		assert!(folder.join(".git/MERGE_HEAD").exists());
	}

	#[test]
	fn abort_test_solution_that_was_staged_since_it_was_shown_is_not_thrown_away() {
		for case in Case::ALL {
			let sandbox = Sandbox::new();
			let (folder, _) = case.begin(&sandbox);
			let shown = sandbox.waiting(&folder);
			fs::write(folder.join("file"), "solved by me\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			let solved = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Err(GitError::NoLongerInProgress), "{}", case.name);
			assert_eq!(sandbox.snapshot(&folder), solved, "{}", case.name);
		}
	}

	#[test]
	fn abort_test_undo_of_what_was_staged_on_the_way_brings_back_no_conflict_of_what_is_over() {
		for name in ["merge", "pick", "two picks", "revert"] {
			let case = Case::ALL.into_iter().find(|case| case.name == name);
			let sandbox = Sandbox::new();
			let (folder, start) = case.expect("a case").begin(&sandbox);
			// my own side is the solution, after which nothing is staged that the commit doesn't have
			let ours = sandbox.staged_side(&folder, 2, "file");
			fs::write(folder.join("file"), ours).expect("written");
			let stage = Action::Stage(vec![PathBuf::from("file")]);
			assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly), "{name}");
			let shown = sandbox.waiting(&folder);
			let aborted = sandbox.apply(&folder, Action::Abort(shown));
			assert_eq!(aborted, Ok(Done::Quietly), "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let unmerged = sandbox.text(&folder, &["ls-files", "--unmerged"]);
			assert_eq!(unmerged, "", "{name}: {undone:?}");
			assert_eq!(undone, Ok(Done::NothingToUndo), "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
		}
	}

	#[test]
	fn undo_test_solution_brings_back_no_conflict_of_what_a_terminal_ended() {
		for (name, ends) in [
			("merge", &["merge", "--abort"][..]),
			("merge", &["reset", "--quiet", "--hard"]),
			("pick", &["cherry-pick", "--abort"]),
			("pick", &["cherry-pick", "--skip"]),
			("two picks", &["cherry-pick", "--abort"]),
			("revert", &["revert", "--abort"]),
			("squash", &["reset", "--quiet", "--hard"]),
			("staged pick", &["reset", "--quiet", "--hard"]),
		] {
			let case = Case::ALL.into_iter().find(|case| case.name == name);
			let sandbox = Sandbox::new();
			let (folder, _) = case.expect("a case").begin(&sandbox);
			// my own side is the solution, after which nothing is staged that the commit doesn't have
			let ours = sandbox.staged_side(&folder, 2, "file");
			fs::write(folder.join("file"), ours).expect("written");
			let stage = Action::Stage(vec![PathBuf::from("file")]);
			assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly), "{name}");
			sandbox.git(&folder, ends);
			let ended = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), ended, "{ends:?}: {undone:?}");
			assert_eq!(undone, Err(GitError::UndoStale(String::from("Stage file"))), "{ends:?}");
		}
	}

	#[test]
	fn abort_test_undo_of_a_solution_does_not_stay_where_a_pick_before_it_went_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("second pick");
		let start = sandbox.snapshot(&folder);
		// the first of the two commits goes through, so the conflict is solved on another commit than the start
		sandbox.stops(&folder, &["cherry-pick", "topic", "topic~1"]);
		fs::write(folder.join("file"), "solved\n").expect("written");
		let stage = Action::Stage(vec![PathBuf::from("file")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		let shown = sandbox.waiting(&folder);
		let aborted = sandbox.apply(&folder, Action::Abort(shown));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn abort_test_solution_that_was_committed_long_ago_is_still_undone_after_another_abort() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("older solution");
		fs::write(folder.join("other"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "other", "since\n");
		sandbox.stops(&folder, &["stash", "apply"]);
		fs::write(folder.join("other"), "solved\n").expect("written");
		let stage = Action::Stage(vec![PathBuf::from("other")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		let commit = Action::Commit(String::from("solved"), SignOff::No, Hooks::Run);
		let committed = sandbox.apply(&folder, commit);
		assert!(matches!(committed, Ok(Done::Committed(_))), "{committed:?}");
		sandbox.stops(&folder, &["merge", "topic"]);
		let shown = sandbox.waiting(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		for title in ["Commit \u{201c}solved\u{201d}", "Stage other"] {
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
		}
	}

	#[test]
	fn abort_test_what_was_staged_before_the_merge_is_still_undone_after_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("staged before");
		fs::write(folder.join("new"), "mine\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::StageAll), Ok(Done::Quietly));
		sandbox.git(&folder, &["commit", "--quiet", "--message=mine"]);
		fs::write(folder.join("other"), "mine\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::StageAll), Ok(Done::Quietly));
		let unstage = Action::Unstage(vec![PathBuf::from("other")]);
		assert_eq!(sandbox.apply(&folder, unstage), Ok(Done::Quietly));
		sandbox.stops(&folder, &["merge", "topic"]);
		let shown = sandbox.waiting(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Unstage other"))));
		assert_eq!(sandbox.staged(&folder, "other"), b"mine\n");
	}

	#[test]
	fn abort_test_file_that_was_staged_after_a_stash_from_a_terminal_is_named_before_it_goes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stash");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "since\n");
		let start = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["stash", "apply"]);
		let shown = sandbox.waiting(&folder);
		assert_eq!((&shown.operation, &shown.lost), (&sandbox.stash(&folder, 0), &vec![]));
		fs::write(folder.join("new"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		let staged = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Err(GitError::NoLongerInProgress));
		assert_eq!(sandbox.snapshot(&folder), staged);
		// shown again it says what goes, and the file goes from the disk too
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, [Path::new("new")]);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_test_edit_that_was_never_staged_is_named_before_a_rebase_throws_it_away() {
		for name in ["rebase", "rebase the older way"] {
			let case = Case::ALL.into_iter().find(|case| case.name == name);
			let sandbox = Sandbox::new();
			let (folder, start) = case.expect("a case").begin(&sandbox);
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, Vec::<PathBuf>::new(), "{name}");
			fs::write(folder.join("other"), "mine and not staged\n").expect("written");
			let edited = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Err(GitError::NoLongerInProgress), "{name}");
			assert_eq!(sandbox.snapshot(&folder), edited, "{name}");
			// shown again it says what goes, and then it goes as it does in a terminal
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, [Path::new("other")], "{name}");
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
		}
	}

	#[test]
	fn abort_test_every_file_that_goes_with_a_rebase_is_named_and_none_that_stays() {
		let write = |file: PathBuf| fs::write(file, "nowhere else\n").expect("written");
		let folder_for = |file: PathBuf| {
			fs::remove_file(&file).expect("removed");
			fs::create_dir(&file).expect("a folder");
			write(file.join("notes"));
		};
		type Changes<'test> = &'test dyn Fn(&Sandbox, &Path);
		// each with what the question names, and with the file that it doesn't name and the abort stops at
		let cases: [(&str, Changes, &[&str], Option<&str>); 7] = [
			("edited", &|_, folder| write(folder.join("other")), &["other"], None),
			(
				"staged as new",
				&|sandbox, folder| {
					write(folder.join("new"));
					sandbox.git(folder, &["add", "new"]);
				},
				&["new"],
				None,
			),
			("a folder for a file", &|_, folder| folder_for(folder.join("other")), &["other", "other/notes"], None),
			(
				"a folder for a file that git takes for unchanged",
				&|sandbox, folder| {
					sandbox.git(folder, &["update-index", "--assume-unchanged", "other"]);
					folder_for(folder.join("other"));
				},
				&["other", "other/notes"],
				None,
			),
			(
				"a folder for a file whose end is staged as well",
				&|sandbox, folder| {
					write(folder.join("other"));
					sandbox.git(folder, &["add", "other"]);
					folder_for(folder.join("other"));
				},
				&["other", "other/notes"],
				None,
			),
			("a folder for the file in conflict", &|_, folder| folder_for(folder.join("file")), &[], Some("file/notes")),
			("not tracked", &|_, folder| write(folder.join("new")), &[], None),
		];
		for (name, change, lost, in_the_way) in cases {
			for rebase in [&["rebase", "main"][..], &["rebase", "--apply", "main"]] {
				let said = format!("{name} {rebase:?}");
				let sandbox = Sandbox::new();
				let folder = sandbox.with_two_sides("goes");
				sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
				let start = sandbox.snapshot(&folder);
				sandbox.stops(&folder, rebase);
				change(&sandbox, &folder);
				let waiting = sandbox.snapshot(&folder);
				let shown = sandbox.waiting(&folder);
				let expected = lost.iter().map(PathBuf::from).collect::<Vec<_>>();
				assert_eq!(shown.lost, expected, "{said}");
				let aborted = sandbox.apply(&folder, Action::Abort(shown));
				let left = sandbox.snapshot(&folder);
				if let Some(path) = in_the_way {
					let refusal = GitError::UntrackedInTheWay(PathBuf::from(path));
					assert_eq!(aborted, Err(refusal), "{said}");
					assert_eq!(left, waiting, "{said}");
					continue;
				}
				assert_eq!(aborted, Ok(Done::Quietly), "{said}");
				assert_eq!((left.index, left.head), (start.index, start.head), "{said}");
				let gone = waiting.files.iter();
				let gone = gone.filter(|(path, held)| left.files.get(*path) != Some(held));
				let unnamed = gone.filter(|(path, _)| *path != "file" && !expected.contains(path));
				assert_eq!(unnamed.count(), 0, "{said}");
			}
		}
	}

	#[test]
	fn abort_test_undo_still_goes_back_from_what_came_before_a_rebase_whose_abort_took_work_along() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("before");
		Sandbox::ignoring(&folder, "/second\n");
		fs::write(folder.join("second"), "mine\n").expect("written");
		let rename = Action::RenameBranch { from: OsString::from("main"), to: OsString::from("trunk") };
		let first = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, rename), Ok(Done::Quietly));
		let start = sandbox.snapshot(&folder);
		// the rebase brings the file named second, which it writes over
		let rebase = Action::Rebase(OsString::from("refs/heads/topic"), Risk::Main);
		let stopped = sandbox.apply(&folder, rebase);
		assert!(matches!(stopped, Err(GitError::WroteOver { .. })), "{stopped:?}");
		for file in ["other", "new"] {
			fs::write(folder.join(file), "nowhere else\n").expect("written");
		}
		assert_eq!(sandbox.apply(&folder, Action::StageAll), Ok(Done::Quietly));
		let shown = sandbox.waiting(&folder);
		for file in ["other", "new"] {
			assert!(shown.lost.contains(&PathBuf::from(file)), "{shown:?}");
		}
		let aborted = sandbox.apply(&folder, Action::Abort(shown));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename branch main to trunk")))
		);
		assert_eq!(sandbox.snapshot(&folder), first);
	}

	#[test]
	fn abort_test_submodule_at_another_commit_is_not_named_because_a_rebase_leaves_it_there() {
		for rebase in [&["rebase", "main"][..], &["rebase", "--apply", "main"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("outer");
			let inner = folder.join("inner");
			fs::create_dir(&inner).expect("a new folder");
			sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
			sandbox.commit(&inner, "file", "first\n");
			sandbox.with_two_sides_in(&folder);
			sandbox.commit(&inner, "file", "second\n");
			let second = sandbox.hash(&inner, "HEAD");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.stops(&folder, rebase);
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, Vec::<PathBuf>::new(), "{rebase:?}");
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "{rebase:?}");
			assert_eq!(sandbox.hash(&inner, "HEAD"), second, "{rebase:?}");
			// and it is no solution that waits to be staged
			sandbox.stops(&folder, rebase);
			sandbox.git(&folder, &["checkout", "--quiet", "--ours", "--", "file"]);
			sandbox.git(&folder, &["add", "file"]);
			let waiting = sandbox.waiting(&folder);
			assert_eq!(waiting.stopped, Stopped::Empty, "{rebase:?}");
			sandbox.pastes(&folder, &waiting.resume().expect("goes on"));
			assert_eq!(sandbox.in_progress(&folder), None, "{rebase:?}");
			assert_eq!(sandbox.hash(&inner, "HEAD"), second, "{rebase:?}");
		}
	}

	#[test]
	fn abort_test_link_to_a_folder_or_folder_in_place_of_a_file_is_named_before_a_rebase_throws_it_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("folders");
		for name in ["one", "two"] {
			fs::create_dir(folder.join(name)).expect("a new folder");
			fs::write(folder.join(name).join("file"), "1\n").expect("written");
		}
		let link = folder.join("link");
		symlink("one", &link).expect("a link");
		sandbox.with_two_sides_in(&folder);
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&folder, &["rebase", "main"]);
		fs::remove_file(&link).expect("removed");
		symlink("two", &link).expect("a link");
		let other = folder.join("other");
		fs::remove_file(&other).expect("removed");
		fs::create_dir(&other).expect("a new folder");
		fs::write(other.join("notes"), "mine\n").expect("written");
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, ["link", "other", "other/notes"].map(PathBuf::from));
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(fs::read_link(&link).expect("a link"), Path::new("one"));
		assert_eq!(fs::read(&other).expect("a file again"), b"1\n");
	}

	#[test]
	fn abort_test_commit_that_i_made_since_stays_and_git_says_so() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("moved");
		sandbox.stops(&folder, &["cherry-pick", "topic~1", "topic"]);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=by hand"]);
		let mine = sandbox.snapshot(&folder);
		let shown = sandbox.waiting(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Abort(shown)),
			Ok(Done::GitSays(String::from("warning: You seem to have moved HEAD. Not rewinding, check your HEAD!")))
		);
		assert_eq!(sandbox.snapshot(&folder), mine);
		assert_eq!(sandbox.in_progress(&folder), None);
	}

	#[test]
	fn lost_commits_test_solved_commit_of_every_kind_of_list_is_named_and_the_abort_takes_it() {
		const PATCHES: [&str; 3] = ["am", ".git/patches/1", ".git/patches/2"];
		for (name, command) in [
			("picks", &["cherry-pick", "topic~1", "topic"][..]),
			("reverts", &["revert", "--no-edit", "topic~1", "topic"]),
			("patches", &PATCHES),
			("patches in tables", &PATCHES),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides(name);
			for (patch, options) in
				[("1", ["format-patch", "-1", "--stdout", "topic~1"]), ("2", ["format-patch", "-1", "--stdout", "topic"])]
			{
				let patches = folder.join(".git/patches");
				fs::create_dir_all(&patches).expect("a folder");
				let content = sandbox.git(&folder, &options).output;
				fs::write(patches.join(patch), content).expect("written");
			}
			if name == "patches in tables" {
				sandbox.git(&folder, &["refs", "migrate", "--ref-format=reftable"]);
			}
			let start = sandbox.hash(&folder, "HEAD");
			sandbox.stops(&folder, command);
			assert_eq!(sandbox.lost_commits(&folder), [""; 0], "{name}");
			// the solution has what the second step brings too, so that one stops with no file in conflict
			fs::write(folder.join("file"), "solved with care\n").expect("written");
			if name != "reverts" {
				fs::write(folder.join("second"), "second\n").expect("written");
			}
			sandbox.git(&folder, &["add", "--all"]);
			let resume = sandbox.waiting(&folder).resume().expect("goes on");
			let resumed = sandbox.pasted(&folder, &resume);
			assert!(!resumed.status.success(), "{name}");
			assert_eq!(sandbox.waiting(&folder).files, [], "{name}");
			let solved = sandbox.hash(&folder, "HEAD");
			assert_ne!(solved, start, "{name}");
			assert_eq!(sandbox.lost_commits(&folder), [solved], "{name}");
			let shown = sandbox.waiting(&folder);
			let aborted = sandbox.apply(&folder, Action::Abort(shown));
			assert!(aborted.is_ok(), "{name}: {aborted:?}");
			assert_eq!(sandbox.hash(&folder, "HEAD"), start, "{name}");
		}
	}

	#[test]
	fn lost_commits_test_commit_of_mine_is_named_only_where_git_goes_back_behind_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("by hand");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "aside"]);
		sandbox.commit(&folder, "aside", "aside\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let start = sandbox.hash(&folder, "HEAD");
		sandbox.stops(&folder, &["cherry-pick", "topic~1", "topic"]);
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=by hand"]);
		let mine = sandbox.hash(&folder, "HEAD");
		assert_eq!(sandbox.lost_commits(&folder), [""; 0]);
		// after a single pick in the middle of the list git goes back again, behind my commit too
		sandbox.git(&folder, &["cherry-pick", "aside"]);
		let picked = sandbox.hash(&folder, "HEAD");
		assert_eq!(sandbox.lost_commits(&folder), [picked, mine]);
		let shown = sandbox.waiting(&folder);
		let aborted = sandbox.apply(&folder, Action::Abort(shown));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.hash(&folder, "HEAD"), start);
	}

	#[test]
	fn lost_commits_test_patches_on_a_branch_without_a_commit_take_all_of_it_along() {
		let sandbox = Sandbox::new();
		let source = sandbox.with_two_sides("source");
		let folder = sandbox.repository("unborn");
		for (patch, options) in [
			("1", ["format-patch", "-1", "--root", "--stdout", "topic~2"]),
			("2", ["format-patch", "-1", "--root", "--stdout", "main"]),
			("3", ["format-patch", "-1", "--root", "--stdout", "main"]),
		] {
			let content = sandbox.git(&source, &options).output;
			fs::write(folder.join(".git").join(patch), content).expect("written");
		}
		sandbox.stops(&folder, &["am", ".git/2"]);
		assert_eq!(sandbox.lost_commits(&folder).len(), 0);
		sandbox.git(&folder, &["am", "--abort"]);
		// the same patch does not fit twice
		sandbox.stops(&folder, &["am", ".git/1", ".git/2", ".git/3"]);
		assert_eq!(sandbox.lost_commits(&folder).len(), 2);
		let shown = sandbox.waiting(&folder);
		let aborted = sandbox.apply(&folder, Action::Abort(shown));
		assert!(aborted.is_ok(), "{aborted:?}");
		let head = Invocation::git(Effect::Reads, &folder, &["rev-parse", "--verify", "HEAD"]);
		assert!(!sandbox.run(head).succeeded());
	}

	#[test]
	fn resume_test_commit_that_was_solved_to_what_is_here_already_is_left_out() {
		// what comes after it, and a change that was never staged, are still there afterwards
		for (name, line, picks_the_second) in [
			("pick", "ours\n", false),
			("two picks", "ours\n", true),
			("revert", "theirs\n", true),
			("rebase", "ours\n", true),
			("rebase the older way", "ours\n", true),
		] {
			let case = Case::ALL.into_iter().find(|case| case.name == name);
			let sandbox = Sandbox::new();
			let (folder, _) = case.expect("a case").begin(&sandbox);
			let other = fs::read(folder.join("other")).expect("readable");
			sandbox.git(&folder, &["checkout", "--quiet", "--ours", "--", "file"]);
			sandbox.git(&folder, &["add", "file"]);
			let waiting = sandbox.waiting(&folder);
			assert_eq!(waiting.stopped, Stopped::Empty, "{name}");
			sandbox.pastes(&folder, &waiting.resume().expect("goes on"));
			assert_eq!(sandbox.in_progress(&folder), None, "{name}");
			assert_eq!(sandbox.staged(&folder, "file"), line.as_bytes(), "{name}");
			assert_eq!(folder.join("second").exists(), picks_the_second, "{name}");
			let left = fs::read(folder.join("other")).expect("readable");
			assert_eq!(left, other, "{name}");
		}
	}

	#[test]
	fn resume_test_merge_inside_a_rebase_that_was_solved_to_what_is_here_already_is_not_left_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_merge_to_make_again("merge step");
		// a solution that is only in the file is not staged, as at every other step of a rebase
		sandbox.git(&folder, &["reset", "--quiet", "--", "file"]);
		let waiting = sandbox.waiting(&folder);
		assert_eq!(waiting.stopped, Stopped::NotStaged);
		let resume = waiting.resume().expect("goes on");
		assert!(!sandbox.pasted(&folder, &resume).status.success());
		sandbox.git(&folder, &["checkout", "--quiet", "HEAD", "--", "file"]);
		for (stopped, resume) in [(Stopped::EmptyMerge, "git commit --no-edit"), (Stopped::Paused, "git rebase --continue")]
		{
			let waiting = sandbox.waiting(&folder);
			assert!(matches!(waiting.operation, Operation::Rebase(_)));
			assert_eq!(waiting.stopped, stopped);
			let command = waiting.resume().expect("goes on");
			assert_eq!(command.to_string(), resume);
			sandbox.pastes(&folder, &command);
		}
		assert_eq!(sandbox.in_progress(&folder), None);
		assert_eq!(sandbox.staged(&folder, "file"), b"ours\n");
		assert_eq!(sandbox.staged(&folder, "after"), b"after\n");
		// the merge is still there, with what it brought in as its second parent
		assert_eq!(sandbox.text(&folder, &["show", "--no-patch", "--format=%s", "main~1"]), "merged");
		assert_eq!(sandbox.text(&folder, &["show", "main~1^2:file"]), "theirs");
		assert_eq!(sandbox.text(&folder, &["show", "main~1^2:third"]), "third");
	}

	#[test]
	fn resume_test_solution_that_is_not_staged_is_never_thrown_away_by_going_on() {
		for name in ["rebase", "rebase the older way"] {
			let case = Case::ALL.into_iter().find(|case| case.name == name);
			let sandbox = Sandbox::new();
			let (folder, _) = case.expect("a case").begin(&sandbox);
			fs::write(folder.join("file"), "solved by me\n").expect("written");
			// the conflict ends, and the solution is in the file only
			sandbox.git(&folder, &["reset", "--quiet", "--", "file"]);
			let waiting = sandbox.waiting(&folder);
			assert_eq!(waiting.stopped, Stopped::NotStaged, "{name}");
			let resume = waiting.resume().expect("goes on");
			assert!(!sandbox.pasted(&folder, &resume).status.success(), "{name}");
			assert_eq!(fs::read(folder.join("file")).expect("readable"), b"solved by me\n", "{name}");
			sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
			sandbox.pastes(&folder, &resume);
			assert_eq!(sandbox.in_progress(&folder), None, "{name}");
			assert_eq!(sandbox.staged(&folder, "file"), b"solved by me\n", "{name}");
		}
	}

	#[test]
	fn abort_test_lock_of_somebody_else_stops_it_and_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("locked");
		sandbox.stops(&folder, &["merge", "topic"]);
		let (shown, stopped) = (sandbox.waiting(&folder), sandbox.snapshot(&folder));
		let lock = folder.join(".git/index.lock");
		fs::write(&lock, "").expect("written");
		let refused = sandbox.apply(&folder, Action::Abort(shown.clone()));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(lock.exists());
		assert_eq!(sandbox.snapshot(&folder), stopped);
		assert_eq!(sandbox.waiting(&folder), shown);
	}

	#[test]
	fn abort_test_hook_that_refuses_it_is_reported_and_the_way_out_stays_open() {
		for case in Case::ALL.iter().filter(|case| ["merge", "rebase", "two picks"].contains(&case.name)) {
			let sandbox = Sandbox::new();
			let (folder, start) = case.begin(&sandbox);
			let shown = sandbox.waiting(&folder);
			// this hook can refuse every move of a branch
			Sandbox::with_hook(&folder, "reference-transaction", "touch .git/ran; exit 1");
			let refused = sandbox.apply(&folder, Action::Abort(shown.clone()));
			assert!(folder.join(".git/ran").exists(), "{}: {refused:?}", case.name);
			assert!(matches!(refused, Err(GitError::Refused(_))), "{}: {refused:?}", case.name);
			fs::remove_file(folder.join(".git/hooks/reference-transaction")).expect("removed");
			// git may have put the files back before the hook was asked, and is still at the same operation
			let left = sandbox.waiting(&folder);
			assert_eq!(left.operation, shown.operation, "{}", case.name);
			assert_eq!(sandbox.apply(&folder, Action::Abort(left)), Ok(Done::Quietly), "{}", case.name);
			assert_eq!(sandbox.snapshot(&folder), start, "{}", case.name);
		}
	}

	#[test]
	fn solve_test_every_kind_of_conflict_under_names_that_a_shell_or_git_could_misread() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("kinds");
		let names = ["-dash", "it's $HOME `x`", "line\nfeed", ":(top)magic", "star*", "cafe\u{301}", "back\\slash"];
		let write = |content: &str, names: &[&str]| {
			for name in names {
				fs::write(folder.join(name), format!("{name} {content}\n")).expect("written");
			}
		};
		let commit = || {
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=commit"]);
		};
		// the names go in as they are written, as they do where such a file was made on another system
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "false"]);
		write("base", &names[..5]);
		write("a longer text of its own, so that git sees where it went", &["moved"]);
		commit();
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		write("theirs", &["-dash", ":(top)magic", "cafe\u{301}", "star*", "star too"]);
		fs::remove_file(folder.join("line\nfeed")).expect("removed");
		fs::rename(folder.join("moved"), folder.join("their name")).expect("moved");
		commit();
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		write("ours", &["-dash", "line\nfeed", "cafe\u{301}", "star*", "star too"]);
		fs::remove_file(folder.join(":(top)magic")).expect("removed");
		fs::rename(folder.join("moved"), folder.join("our name")).expect("moved");
		commit();
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		sandbox.stops(&folder, &["merge", "topic"]);
		let mut left = sandbox.in_progress(&folder).expect("a conflict").files;
		let expected = [
			("-dash", Conflict::BothModified),
			(":(top)magic", Conflict::DeletedByUs),
			("cafe\u{301}", Conflict::BothAdded),
			("line\nfeed", Conflict::DeletedByThem),
			("moved", Conflict::BothDeleted),
			("our name", Conflict::AddedByUs),
			("star too", Conflict::BothAdded),
			("star*", Conflict::BothModified),
			("their name", Conflict::AddedByThem),
		];
		let mut found = left.clone();
		found.sort_by(|one, other| one.0.cmp(&other.0));
		let mut expected = expected.map(|(name, conflict)| (PathBuf::from(name), conflict));
		expected.sort_by(|one, other| one.0.cmp(&other.0));
		assert_eq!(found, expected);
		// one by one, each command solves its own file and no other one
		while let Some(position) = left.iter().position(|(name, _)| name != Path::new("star too")) {
			let (name, _) = left.remove(position);
			sandbox.pastes(&folder, &TerminalCommand::solve([&name]));
			let now = sandbox.in_progress(&folder).expect("still merging").files;
			assert_eq!(now, left, "{name:?}");
		}
		sandbox.pastes(&folder, &TerminalCommand::solve(["star too"]));
		assert_eq!(sandbox.in_progress(&folder).map(|now| now.stopped), Some(Stopped::Solved));
	}

	#[test]
	fn solve_test_only_names_that_need_it_make_the_command_longer() {
		assert_eq!(TerminalCommand::solve(["src/main.rs", "a b"]).to_string(), "git add --sparse -- src/main.rs 'a b'");
		for name in [":x", "a*", "a?", "a[b]", "a\\b", "\u{e9}"] {
			let words = TerminalCommand::solve(["plain", name]).0;
			assert_eq!(
				words,
				["git", "-c", "core.precomposeUnicode=false", "--literal-pathspecs", "add", "--sparse", "--", "plain", name]
			);
		}
	}

	#[test]
	fn display_test_shells_read_back_exactly_the_words_and_nothing_acts_on_the_terminal() {
		let mut words = [
			&b"plain"[..],
			b"",
			b"-rf",
			b"with space",
			b"it's \"quoted\" $HOME `id` $(id) \\ !x ~ # ; & | > *",
			b"line\nfeed and\ttab",
			b"\x1b[201~\nid\n",
			b"caf\xe9 \xff\xfe",
			b"\x01'\\\x7f7",
			"é 日本語 🙂 \u{85}0".as_bytes(),
			b"=ls",
		]
		.map(<[u8]>::to_vec)
		.to_vec();
		let mut random = Random(0xC0F);
		for _ in 0..200 {
			let length = random.next() as usize % 12;
			words.push(random.bytes(b"a0'\"\\$`\n\x1b\r \xc3\xa9\xff!*~", length));
		}
		let command = TerminalCommand(words.iter().cloned().map(OsString::from_vec).collect());
		let shown = command.to_string();
		assert!(!shown.contains(char::is_control), "{shown:?}");
		let expected = words.iter().flat_map(|word| [&word[..], b"\0"].concat()).collect::<Vec<_>>();
		for shell in ["/bin/zsh", "/bin/bash"] {
			let script = OsStr::from_bytes(b"printf '%s\\0' ").to_owned();
			let script = [script, OsString::from(&shown)].join(OsStr::new(""));
			let read = Command::new(shell).arg("-c").arg(script).env_clear().output();
			assert_eq!(read.expect("the shell starts").stdout, expected, "{shell}");
		}
	}

	#[test]
	fn in_progress_test_rebase_that_waits_for_another_reason_than_a_conflict() {
		let sandbox = Sandbox::new();
		// a command that failed, with the words that git writes and with their short forms
		let failed = sandbox.with_steps("command", |_| String::from("exec false\n"));
		assert_eq!(sandbox.why(&failed), Stopped::Command);
		let short = sandbox.with_steps("short", |_| String::from("x false\n"));
		assert_eq!(sandbox.why(&short), Stopped::Command);
		let Operation::Rebase(rebase) = sandbox.operation(&short) else { panic!("a rebase") };
		assert_eq!((rebase.commit, rebase.progress), (None, Some((3, 3))));
		// git takes any run of spaces and tabs around the words of a step that i wrote myself
		for (name, step) in [("tab", "exec\tfalse\n"), ("spaces", " \t x \t false\n")] {
			let wide = sandbox.with_steps(name, |_| String::from(step));
			assert_eq!(sandbox.why(&wide), Stopped::Command, "{name}");
		}
		let wide = sandbox.with_steps("wide", |tip| format!("\tedit \t{tip}\twords\n"));
		assert_eq!(sandbox.why(&wide), Stopped::Edit);
		// a stop to change a commit
		for word in ["edit", "e"] {
			let edit = sandbox.with_steps(word, |tip| format!("{word} {tip} words\n"));
			assert_eq!(sandbox.why(&edit), Stopped::Edit, "{word}");
			let Operation::Rebase(rebase) = sandbox.operation(&edit) else { panic!("a rebase") };
			assert_eq!(rebase.commit, Some(sandbox.hash(&edit, "topic")));
		}
		// a stop between two commits
		let paused = sandbox.with_steps("break", |_| String::from("break\n"));
		assert_eq!(sandbox.why(&paused), Stopped::Paused);
		// a commit whose changes are here already
		let empty = sandbox.with_two_sides("empty");
		sandbox.commit(&empty, "second", "second\n");
		sandbox.git(&empty, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&empty, &["rebase", "--empty=stop", "--reapply-cherry-picks", "-Xours", "main"]);
		assert_eq!(sandbox.why(&empty), Stopped::Empty);
		// a hook that refuses the commit
		let hook = sandbox.with_two_sides("hook");
		sandbox.git(&hook, &["checkout", "--quiet", "topic"]);
		Sandbox::with_hook(&hook, "prepare-commit-msg", "exit 1");
		sandbox.stops(&hook, &["rebase", "--force-rebase", "main~1"]);
		assert_eq!(sandbox.why(&hook), Stopped::Uncommitted);
		// a conflict that i solved and committed by hand, while the next commit waits
		let by_hand = sandbox.with_two_sides("by hand");
		sandbox.git(&by_hand, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&by_hand, &["rebase", "main"]);
		sandbox.git(&by_hand, &["add", "file"]);
		sandbox.git(&by_hand, &["commit", "--quiet", "--message=by hand"]);
		assert_eq!(sandbox.why(&by_hand), Stopped::Paused);
		// none of them has a file in conflict, and all of them can be aborted
		for folder in [failed, short, paused, empty, hook, by_hand] {
			let found = sandbox.in_progress(&folder).expect("a rebase");
			assert_eq!(found.files, [], "{folder:?}");
			let tip = sandbox.hash(&folder, "topic");
			assert_eq!(sandbox.apply(&folder, Action::Abort(found)), Ok(Done::Quietly), "{folder:?}");
			assert_eq!(sandbox.in_progress(&folder), None, "{folder:?}");
			assert_eq!(sandbox.hash(&folder, "HEAD"), tip, "{folder:?}");
			assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/topic");
		}
	}

	#[test]
	fn in_progress_test_edit_that_stopped_in_a_conflict_first_is_a_conflict_and_then_solved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_steps("edit", |_| String::from("break\n"));
		// the commit of main changes the line that this branch changed too
		let theirs = sandbox.hash(&folder, "main");
		let todo = folder.join(".git/rebase-merge/git-rebase-todo");
		fs::write(todo, format!("edit {theirs} words\n")).expect("written");
		sandbox.stops(&folder, &["rebase", "--continue"]);
		assert_eq!(sandbox.why(&folder), Stopped::Conflict);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		assert_eq!(sandbox.why(&folder), Stopped::Solved);
	}

	#[test]
	fn in_progress_test_pick_that_waits_without_a_conflict() {
		let sandbox = Sandbox::new();
		// i ended the first of two picks with a commit of my own, and git waits to go on with the second
		let rest = sandbox.with_two_sides("rest");
		sandbox.stops(&rest, &["cherry-pick", "topic~1", "topic"]);
		fs::write(rest.join("file"), "both\n").expect("written");
		sandbox.git(&rest, &["add", "file"]);
		sandbox.git(&rest, &["commit", "--quiet", "--message=by hand"]);
		let found = sandbox.in_progress(&rest).expect("one pick waits");
		assert_eq!(found.operation, Operation::picked(None, 1, Lands::Committed));
		assert_eq!(found.stopped, Stopped::Paused);
		sandbox.pastes(&rest, &found.resume().expect("goes on"));
		assert_eq!(sandbox.in_progress(&rest), None);
		assert_eq!(fs::read(rest.join("second")).expect("picked"), b"second\n");
		// a hook refused the commit of a pick
		let refused = sandbox.with_two_sides("refused");
		Sandbox::with_hook(&refused, "prepare-commit-msg", "exit 1");
		let start = sandbox.snapshot(&refused);
		sandbox.stops(&refused, &["cherry-pick", "topic"]);
		let found = sandbox.in_progress(&refused).expect("the pick waits");
		assert_eq!(found.stopped, Stopped::Uncommitted);
		assert_eq!(found.files, []);
		assert_eq!(sandbox.apply(&refused, Action::Abort(found)), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&refused), start);
		// a merge that i solved to exactly what i had still needs its commit
		let mine = sandbox.with_two_sides("mine");
		sandbox.git(&mine, &["checkout", "--quiet", "-b", "one", "topic~1"]);
		sandbox.git(&mine, &["checkout", "--quiet", "main"]);
		sandbox.stops(&mine, &["merge", "one"]);
		sandbox.git(&mine, &["checkout", "--ours", "--", "file"]);
		sandbox.git(&mine, &["add", "file"]);
		assert_eq!(sandbox.why(&mine), Stopped::Solved);
		// and a pick that i solved the same way has nothing left to commit
		sandbox.git(&mine, &["merge", "--abort"]);
		sandbox.stops(&mine, &["cherry-pick", "one"]);
		sandbox.git(&mine, &["checkout", "--ours", "--", "file"]);
		sandbox.git(&mine, &["add", "file"]);
		assert_eq!(sandbox.why(&mine), Stopped::Empty);
	}

	#[test]
	fn in_progress_test_several_reverts_that_only_stage_or_that_i_went_on_with_by_hand() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("reverts");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		// the line of the file is another one than the first of the two left it
		sandbox.commit(&folder, "file", "later\n");
		let start = sandbox.snapshot(&folder);
		let reverted = Some(sandbox.hash(&folder, "topic~2"));
		sandbox.stops(&folder, &["revert", "--no-commit", "topic~2", "topic~1"]);
		let staged = Operation::Revert(Replayed { commit: reverted, proven: None, waiting: 1, lands: Lands::Staged });
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.operation, staged);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown.clone())), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		// ended with what is solved, where the other one is left out
		sandbox.stops(&folder, &["revert", "--no-commit", "topic~2", "topic~1"]);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
		sandbox.pastes(&folder, &shown.resume().expect("a way to end it"));
		assert_eq!(sandbox.in_progress(&folder), None);
		assert_eq!(sandbox.staged(&folder, "file"), b"both\n");
		assert_eq!(sandbox.staged(&folder, "second"), b"second\n");
		// the first one ended by a commit of mine, and the other one goes on from there
		sandbox.git(&folder, &["reset", "--quiet", "--hard"]);
		sandbox.stops(&folder, &["revert", "--no-edit", "topic~2", "topic~1"]);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=by hand"]);
		let rest = sandbox.waiting(&folder);
		assert_eq!(
			rest.operation,
			Operation::Revert(Replayed { commit: None, proven: None, waiting: 1, lands: Lands::Committed })
		);
		sandbox.pastes(&folder, &rest.resume().expect("goes on"));
		assert_eq!(sandbox.in_progress(&folder), None);
		assert!(!folder.join("second").exists());
	}

	#[test]
	fn in_progress_test_working_trees_wait_each_for_themselves() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("tree");
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet"]);
		let add = add.operand(&linked).and_then(|add| add.operand("topic"));
		assert!(sandbox.run(add.expect("names")).succeeded());
		sandbox.stops(&linked, &["rebase", "main"]);
		assert_eq!(sandbox.in_progress(&folder), None);
		sandbox.stops(&folder, &["cherry-pick", "topic~1"]);
		assert!(matches!(sandbox.operation(&linked), Operation::Rebase(_)));
		let picking = sandbox.operation(&folder);
		assert!(matches!(picking, Operation::CherryPick(_)), "{picking:?}");
		// what is aborted in one of them goes on in the other
		let rebasing = sandbox.waiting(&linked);
		assert_eq!(smol::block_on(sandbox.opened(&linked).apply(Action::Abort(rebasing))), Ok(Done::Quietly));
		assert_eq!(sandbox.in_progress(&linked), None);
		assert_eq!(sandbox.operation(&folder), picking);
	}

	#[test]
	fn in_progress_test_long_hashes_another_store_of_references_and_no_branch() {
		let formats: [&[&'static str]; 2] = [
			&["init", "--quiet", "--initial-branch=main", "--object-format=sha256"],
			&["init", "--quiet", "--initial-branch=main", "--ref-format=reftable"],
		];
		for init in formats {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("formats");
			fs::create_dir(&folder).expect("a new folder");
			sandbox.git(&folder, init);
			sandbox.with_two_sides_in(&folder);
			sandbox.stops(&folder, &["cherry-pick", "topic~1"]);
			let commit = sandbox.hash(&folder, "topic~1");
			let shown = sandbox.waiting(&folder);
			let picked = Operation::picked(Some(commit.clone()), 0, Lands::Committed);
			assert_eq!(shown.operation, picked, "{init:?}");
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
			// a rebase of a commit that no branch is checked out for
			sandbox.git(&folder, &["checkout", "--quiet", "--detach", "topic"]);
			sandbox.stops(&folder, &["rebase", "main"]);
			let rebase = Operation::Rebase(Box::new(Rebase {
				branch: None,
				onto: Some(sandbox.hash(&folder, "main")),
				onto_name: Some(OsString::from("main")),
				commit: Some(commit),
				merged: None,
				progress: Some((1, 2)),
			}));
			assert_eq!(sandbox.operation(&folder), rebase, "{init:?}");
		}
	}

	#[test]
	fn in_progress_test_patches_from_a_mailbox_are_no_rebase() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("patches");
		sandbox.git(&folder, &["format-patch", "--quiet", "-1", "--output=patch", "topic~1"]);
		let start = sandbox.hash(&folder, "main");
		// without the way over the files of both sides, git leaves no conflict and nothing of the patch
		for (options, stopped) in
			[(&["am", "--3way", "patch"][..], Stopped::Conflict), (&["am", "patch"], Stopped::NotStaged)]
		{
			sandbox.stops(&folder, options);
			let shown = sandbox.waiting(&folder);
			assert_eq!((&shown.operation, shown.stopped), (&Operation::Patches, stopped));
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
			assert_eq!(sandbox.in_progress(&folder), None);
			assert_eq!(sandbox.hash(&folder, "HEAD"), start);
		}
		// going on never leaves the patch out, and takes it once i made its change by hand
		sandbox.stops(&folder, &["am", "patch"]);
		let resume = sandbox.waiting(&folder).resume().expect("goes on");
		assert!(!sandbox.pasted(&folder, &resume).status.success());
		assert_eq!(sandbox.why(&folder), Stopped::NotStaged);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
		sandbox.pastes(&folder, &resume);
		assert_eq!(sandbox.in_progress(&folder), None);
		assert_eq!(sandbox.hash(&folder, "HEAD~1"), start);
	}

	#[test]
	fn in_progress_test_nothing_begun_and_branches_named_like_the_marks_of_git() {
		let sandbox = Sandbox::new();
		assert_eq!(sandbox.in_progress(&sandbox.repository("empty")), None);
		let folder = sandbox.with_two_sides("named");
		for name in ["CHERRY_PICK_HEAD", "REVERT_HEAD", "REBASE_HEAD", "MERGE_HEAD"] {
			let branch = Invocation::git(Effect::Writes, &folder, &["branch"]);
			assert!(sandbox.run(branch.operand(name).expect("a name")).succeeded());
		}
		assert_eq!(sandbox.in_progress(&folder), None);
	}

	#[test]
	fn in_progress_test_half_written_malformed_and_planted_files_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("damaged");
		let git = folder.join(".git");
		// a rebase that was killed right after it began, or whose list is still open in an editor
		fs::create_dir(git.join("rebase-merge")).expect("a new folder");
		let begun = Rebase { branch: None, onto: None, onto_name: None, commit: None, merged: None, progress: None };
		let found = sandbox.in_progress(&folder).expect("a rebase");
		assert_eq!((found.operation, found.stopped), (Operation::Rebase(Box::new(begun.clone())), Stopped::Paused));
		// a pipe never ends, and a link can lead anywhere
		let secret = sandbox.root().join("secret");
		fs::write(&secret, "refs/heads/secret\n").expect("written");
		symlink(&secret, git.join("rebase-merge/head-name")).expect("a link");
		let pipe = Command::new("/usr/bin/mkfifo").arg(git.join("rebase-merge/done")).status();
		assert!(pipe.expect("mkfifo starts").success());
		assert_eq!(sandbox.operation(&folder), Operation::Rebase(Box::new(begun)));
		fs::remove_file(git.join("rebase-merge/done")).expect("removed");
		fs::remove_file(git.join("rebase-merge/head-name")).expect("removed");
		// whatever the files hold, there is an answer and the app goes on
		let mut random = Random(0xBAD);
		let alphabet = b"0123abcdef \n#pickexecbreakrevert-commit = true Conflicts:\xff\0refs/heads/";
		fs::create_dir(git.join("sequencer")).expect("a new folder");
		for round in 0..60 {
			for name in [
				"rebase-merge/msgnum",
				"rebase-merge/end",
				"rebase-merge/done",
				"rebase-merge/head-name",
				"rebase-merge/onto",
				"sequencer/todo",
				"sequencer/opts",
				"MERGE_MSG",
			] {
				let length = random.next() as usize % 80;
				fs::write(git.join(name), random.bytes(alphabet, length)).expect("written");
			}
			assert!(matches!(sandbox.operation(&folder), Operation::Rebase(_)), "{round}");
			fs::rename(git.join("rebase-merge"), git.join("elsewhere")).expect("moved");
			assert!(sandbox.looked_at(&folder).is_ok(), "{round}");
			fs::rename(git.join("elsewhere"), git.join("rebase-merge")).expect("moved");
		}
	}

	impl Sandbox {
		/// aborts what is going on, after which a file of mine is either still there or was named as lost before
		fn aborts_without_a_silent_loss(&self, folder: &Path, name: &str) {
			let mine = fs::read(folder.join(name)).expect("readable");
			let shown = self.waiting(folder);
			let named = shown.lost.contains(&PathBuf::from(name));
			let abort = shown.operation.abort();
			let aborted = self.apply(folder, Action::Abort(shown));
			if aborted.is_err() {
				// the app left everything alone, and the command that it gives me to copy goes through
				assert_eq!(fs::read(folder.join(name)).expect("readable"), mine);
				self.pastes(folder, &abort);
			}
			let left = fs::read(folder.join(name)).unwrap_or_default();
			assert!(
				named || left == mine,
				"{abort} put {:?} over {:?} in {name}, which it named nowhere: {aborted:?}",
				String::from_utf8_lossy(&left),
				String::from_utf8_lossy(&mine)
			);
		}
	}

	#[test]
	fn abort_test_ignored_file_at_the_old_name_of_a_rename_is_named_before_a_merge_throws_it_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("renamed");
		fs::write(folder.join("settings"), "the settings\nof everybody\n").expect("written");
		sandbox.commit(&folder, "file", "base\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		// the usual way to stop tracking settings: the file becomes an example, and its old name is ignored
		sandbox.git(&folder, &["mv", "settings", "settings.example"]);
		fs::write(folder.join(".gitignore"), "/settings\n").expect("written");
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "ours\n");
		sandbox.stops(&folder, &["merge", "topic"]);
		fs::write(folder.join("settings"), "my password\n").expect("written");
		sandbox.aborts_without_a_silent_loss(&folder, "settings");
	}

	#[test]
	fn abort_test_ignored_file_is_named_before_a_rebase_throws_it_away() {
		for rebase in [&["rebase", "main"][..], &["rebase", "--apply", "main"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("ignored");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			Sandbox::ignoring(&folder, "/second\n");
			sandbox.stops(&folder, rebase);
			// the commit that brings a file of this name is not there yet
			fs::write(folder.join("second"), "mine\n").expect("written");
			sandbox.aborts_without_a_silent_loss(&folder, "second");
		}
	}

	#[test]
	fn abort_test_file_that_git_was_told_not_to_look_at_is_named_before_a_rebase_throws_it_away() {
		for rebase in [&["rebase", "main"][..], &["rebase", "--apply", "main"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("hidden");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.git(&folder, &["update-index", "--assume-unchanged", "other"]);
			fs::write(folder.join("other"), "mine\n").expect("written");
			sandbox.stops(&folder, rebase);
			assert_eq!(fs::read(folder.join("other")).expect("readable"), b"mine\n", "the rebase itself leaves it alone");
			sandbox.aborts_without_a_silent_loss(&folder, "other");
		}
	}

	#[test]
	fn resume_test_pick_that_git_could_not_start_is_not_left_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("not started");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.commit(&folder, "third", "third\n");
		let commits = ["topic~1", "topic"].map(|name| OsString::from(sandbox.hash(&folder, name)));
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// the first of the two goes through, and the second would write over a file of mine
		let third = folder.join("third");
		fs::write(&third, "mine\n").expect("written");
		let stopped = sandbox.apply(&folder, Action::CherryPick(commits.to_vec(), Lands::Committed));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		assert!(folder.join("second").exists());
		let shown = sandbox.waiting(&folder);
		fs::rename(&third, folder.join("moved away")).expect("moved");
		if let Some(resume) = shown.resume() {
			let output = sandbox.pasted(&folder, &resume);
			assert!(
				third.exists() || !output.status.success(),
				"{resume} says that all went well and left the second commit out"
			);
		}
		// this is what i am told where i made the last commit myself and nothing is left to pick
		assert_ne!(shown.operation, Operation::picked(None, 0, Lands::Committed));
	}

	#[test]
	fn in_progress_test_solution_of_a_pick_or_a_revert_that_i_unstaged_is_not_called_empty() {
		let mut wrong = Vec::new();
		for name in ["pick", "revert"] {
			let case = Case::ALL.into_iter().find(|case| case.name == name);
			let sandbox = Sandbox::new();
			let (folder, _) = case.expect("a case").begin(&sandbox);
			fs::write(folder.join("file"), "solved by me\n").expect("written");
			sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
			let unstage = Action::Unstage(vec![PathBuf::from("file")]);
			assert_eq!(sandbox.apply(&folder, unstage), Ok(Done::Quietly), "{name}");
			let waiting = sandbox.waiting(&folder);
			// going on with a skip would leave out the commit that i have just solved
			if waiting.stopped != Stopped::NotStaged {
				let resume = TerminalCommand::text(waiting.resume());
				wrong.push((name, waiting.stopped, resume));
			}
		}
		assert_eq!(wrong, []);
	}

	#[test]
	fn in_progress_test_solution_of_a_merge_that_i_unstaged_is_not_called_solved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("merge");
		sandbox.stops(&folder, &["merge", "topic"]);
		fs::write(folder.join("file"), "solved by me\n").expect("written");
		sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
		let unstage = Action::Unstage(vec![PathBuf::from("file")]);
		assert_eq!(sandbox.apply(&folder, unstage), Ok(Done::Quietly));
		// a merge that goes on from here holds my side of the file and nothing of my solution
		assert_eq!(sandbox.why(&folder), Stopped::NotStaged);
	}

	#[test]
	fn resume_test_revert_that_was_only_to_stage_makes_no_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("staged revert");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let reverted = OsString::from(sandbox.hash(&folder, "main"));
		let stopped = sandbox.apply(&folder, Action::Revert(reverted, Lands::Staged));
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		let start = sandbox.hash(&folder, "HEAD");
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
		let resume = sandbox.in_progress(&folder).and_then(|waiting| waiting.resume());
		if let Some(resume) = &resume {
			sandbox.pastes(&folder, resume);
		}
		assert_eq!(sandbox.staged(&folder, "file"), b"both\n");
		assert_eq!(
			sandbox.hash(&folder, "HEAD"),
			start,
			"a commit that i didn't ask for was made by {:?}",
			TerminalCommand::text(resume)
		);
	}

	#[test]
	fn solve_test_file_outside_of_a_sparse_checkout() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("sparse");
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/other"]);
		// git writes a file in conflict to the disk, also where the rest of its folder is not there
		sandbox.stops(&folder, &["merge", "topic"]);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
		assert_eq!(sandbox.waiting(&folder).files, []);
	}

	#[test]
	fn display_test_history_of_bash_never_gets_into_a_name() {
		// bash on a mac takes an escaped quote for the end of the name when it looks for signs of its history
		let command = TerminalCommand(vec![OsString::from("it's\t!!")]);
		let lines = format!("set -o history -o histexpand\n: 'a former command'\nprintf %s {command}\n");
		let sandbox = Sandbox::new();
		let script = sandbox.root().join("script");
		fs::write(&script, lines).expect("written");
		let read = Command::new("/bin/bash")
			.args(["--norc", "--noprofile"])
			.env_clear()
			.env("HOME", sandbox.root().join("home"))
			.stdin(fs::File::open(&script).expect("readable"))
			.output()
			.expect("the shell starts");
		assert_eq!(String::from_utf8_lossy(&read.stdout), "it's\t!!", "{command}");
	}

	#[test]
	fn in_progress_test_hook_that_refuses_a_commit_whose_own_words_list_conflicts_is_no_solved_conflict() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("words");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		// a commit of the app keeps the list that git puts under the message of a merge
		fs::write(folder.join("third"), "third\n").expect("written");
		sandbox.git(&folder, &["add", "third"]);
		let message = String::from("Merge it\n\n# Conflicts:\n#\tfile\n");
		let committed = sandbox.apply(&folder, Action::Commit(message, SignOff::No, Hooks::Run));
		assert!(matches!(committed, Ok(Done::Committed(_))), "{committed:?}");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::with_hook(&folder, "prepare-commit-msg", "exit 1");
		sandbox.stops(&folder, &["cherry-pick", "topic"]);
		assert_eq!(sandbox.why(&folder), Stopped::Uncommitted);
	}

	#[test]
	fn in_progress_test_stash_is_not_taken_for_what_was_solved_in_the_same_file_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stash");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic~1"]);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		assert_eq!(sandbox.in_progress(&folder), None);
		sandbox.stops(&folder, &["stash", "apply"]);
		assert_eq!(sandbox.operation(&folder), sandbox.stash(&folder, 0));
	}

	#[test]
	fn in_progress_test_conflict_in_a_repository_without_any_stash_is_not_taken_for_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("no stash");
		sandbox.git(&folder, &["format-patch", "--quiet", "-1", "--output=../patch", "topic~1"]);
		sandbox.stops(&folder, &["apply", "--3way", "../patch"]);
		assert_eq!(sandbox.text(&folder, &["stash", "list"]), "");
		// a stash would still be in the list after an abort, and what stands in these files is nowhere else
		assert!(!matches!(sandbox.operation(&folder), Operation::Stash(_)));
	}

	#[test]
	fn in_progress_test_subject_of_commits_that_a_rebase_puts_together_is_no_comment_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_steps("squash", |_| String::from("break\n"));
		let (first, second) = (sandbox.hash(&folder, "topic"), sandbox.hash(&folder, "main"));
		let steps = format!("pick {first} words\nsquash {second} words\n");
		fs::write(folder.join(".git/rebase-merge/git-rebase-todo"), steps).expect("written");
		sandbox.stops(&folder, &["rebase", "--continue"]);
		let waiting = sandbox.waiting(&folder);
		assert_eq!(waiting.stopped, Stopped::Conflict);
		assert_eq!(waiting.subject, Some(OsString::from("commit")));
	}

	#[test]
	fn in_progress_test_hook_that_refuses_new_words_for_a_commit_is_no_pause_between_two_commits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_steps("reword", |_| String::from("break\n"));
		let steps = format!("reword {} words\n", sandbox.hash(&folder, "topic"));
		fs::write(folder.join(".git/rebase-merge/git-rebase-todo"), steps).expect("written");
		Sandbox::with_hook(&folder, "commit-msg", "touch .git/ran; exit 1");
		sandbox.stops(&folder, &["rebase", "--continue"]);
		assert!(folder.join(".git/ran").exists());
		assert_ne!(sandbox.why(&folder), Stopped::Paused);
	}

	#[test]
	fn abort_test_every_ignored_file_is_named_where_git_goes_back_over_several_commits() {
		for command in [&["cherry-pick", "topic~1", "topic"][..], &["am", "--3way", "../patches"], &["rebase", "main"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("several");
			for name in ["one", "two", "file"] {
				sandbox.commit(&folder, name, "base\n");
			}
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.git(&folder, &["rm", "--quiet", "one", "two"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=gone"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.git(&folder, &["format-patch", "--quiet", "--output=../patches", "main"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "ours\n");
			if command[0] == "rebase" {
				// the other way around, the branch has the files and what it goes on top of has not
				sandbox.git(&folder, &["branch", "--quiet", "--move", "main", "swap"]);
				sandbox.git(&folder, &["branch", "--quiet", "--move", "topic", "main"]);
			}
			Sandbox::ignoring(&folder, "/one\n/two\n");
			sandbox.stops(&folder, command);
			for name in ["one", "two"] {
				assert!(!folder.join(name).exists(), "{command:?}");
				fs::write(folder.join(name), "mine\n").expect("written");
			}
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, [Path::new("one"), Path::new("two")]);
			let aborted = sandbox.apply(&folder, Action::Abort(shown));
			assert_eq!(aborted, Ok(Done::Quietly), "{command:?}");
			// the list is no false alarm
			let left = fs::read(folder.join("one")).expect("readable");
			assert_eq!(left, b"base\n", "{command:?}");
		}
	}

	#[test]
	fn in_progress_test_file_that_git_was_told_not_to_look_at_is_no_solution_and_only_named_if_it_goes() {
		for (mark, lost) in [("--assume-unchanged", &[PathBuf::from("other")][..]), ("--skip-worktree", &[])] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("marked");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.git(&folder, &["update-index", mark, "other"]);
			fs::write(folder.join("other"), "mine\n").expect("written");
			sandbox.stops(&folder, &["rebase", "main"]);
			sandbox.git(&folder, &["checkout", "--quiet", "--ours", "--", "file"]);
			sandbox.git(&folder, &["add", "file"]);
			let waiting = sandbox.waiting(&folder);
			assert_eq!((waiting.stopped, &waiting.lost[..]), (Stopped::Empty, lost));
			sandbox.aborts_without_a_silent_loss(&folder, "other");
		}
	}

	#[test]
	fn in_progress_test_start_of_a_rebase_that_is_no_commit_hides_nothing() {
		for start in ["", "no hash\n", "0123456789\n"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("damaged start");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.stops(&folder, &["rebase", "main"]);
			fs::write(folder.join(".git/rebase-merge/orig-head"), start).expect("written");
			assert_eq!(sandbox.why(&folder), Stopped::Conflict, "{start:?}");
		}
	}

	#[test]
	fn in_progress_test_conflict_before_the_first_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("unborn");
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "new"]);
		sandbox.git(&folder, &["rm", "--quiet", "-r", "--force", "."]);
		// the commit changes a file that is not here
		sandbox.stops(&folder, &["cherry-pick", "topic~1"]);
		let waiting = sandbox.waiting(&folder);
		assert_eq!(
			(waiting.stopped, waiting.files),
			(Stopped::Conflict, vec![(PathBuf::from("file"), Conflict::DeletedByUs)])
		);
	}

	#[test]
	fn resume_test_list_goes_on_after_the_commit_that_git_could_not_start() {
		for (name, way, content) in [("pick", "cherry-pick", "picked\n"), ("revert", "revert", "base\n")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository(name);
			for file in ["one", "two", "three"] {
				fs::write(folder.join(file), "base\n").expect("written");
			}
			sandbox.commit(&folder, "file", "base\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			for file in ["one", "two", "three"] {
				sandbox.commit(&folder, file, "picked\n");
			}
			let command: &[&'static str] = if way == "revert" {
				&["revert", "--no-edit", "topic~2", "topic~1", "topic"]
			} else {
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				&["cherry-pick", "topic~2", "topic~1", "topic"]
			};
			let start = sandbox.hash(&folder, "HEAD");
			let short = sandbox.text(&folder, &["rev-parse", "--short", "topic~1"]);
			fs::write(folder.join("two"), "mine\n").expect("written");
			sandbox.stops(&folder, command);
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.stopped, Stopped::NotStarted, "{name}");
			let resume = shown.resume().expect("goes on");
			assert_eq!(resume.to_string(), format!("git {way} {short}"));
			// as long as my file is in the way nothing moves
			assert!(!sandbox.pasted(&folder, &resume).status.success(), "{name}");
			assert_eq!(sandbox.waiting(&folder), shown, "{name}");
			fs::write(folder.join("two"), sandbox.staged(&folder, "two")).expect("written");
			sandbox.pastes(&folder, &resume);
			// the commit is made now, and is neither offered again nor left out
			let made = sandbox.waiting(&folder);
			assert_eq!(made.stopped, Stopped::Paused, "{name}");
			sandbox.pastes(&folder, &made.resume().expect("goes on"));
			assert_eq!(sandbox.in_progress(&folder), None, "{name}");
			for file in ["one", "two", "three"] {
				assert_eq!(sandbox.staged(&folder, file), content.as_bytes(), "{name}");
			}
			assert_eq!(sandbox.hash(&folder, "HEAD~3"), start, "{name}");
		}
	}

	#[test]
	fn in_progress_test_solution_that_is_staged_and_edited_again_is_solved_and_half_of_one_is_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("halves");
		sandbox.commit(&folder, "second", "mine\n");
		sandbox.stops(&folder, &["merge", "topic"]);
		for name in ["file", "second"] {
			fs::write(folder.join(name), "both\n").expect("written");
		}
		sandbox.pastes(&folder, &TerminalCommand::solve(["file", "second"]));
		fs::write(folder.join("file"), "both, and more\n").expect("written");
		assert_eq!(sandbox.why(&folder), Stopped::Solved);
		sandbox.git(&folder, &["reset", "--quiet", "--", "second"]);
		assert_eq!(sandbox.why(&folder), Stopped::NotStaged);
	}

	#[test]
	fn revert_test_that_was_only_to_stage_ends_with_my_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("staged revert");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let reverted = sandbox.hash(&folder, "main");
		let revert = Action::Revert(OsString::from(&reverted), Lands::Staged);
		let stopped = sandbox.apply(&folder, revert.clone());
		assert!(matches!(stopped, Err(GitError::Refused(_))), "{stopped:?}");
		let shown = sandbox.waiting(&folder);
		assert_eq!(
			shown.operation,
			Operation::Revert(Replayed { commit: Some(reverted), proven: None, waiting: 0, lands: Lands::Staged })
		);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.pastes(&folder, &TerminalCommand::solve(["file"]));
		let ended = sandbox.apply(&folder, Action::Commit(String::from("mine"), SignOff::No, Hooks::Run));
		assert_eq!(ended, Ok(Done::Concluded));
		assert_eq!(sandbox.in_progress(&folder), None);
		assert!(!folder.join(".git/sequencer").exists());
	}

	#[test]
	fn revert_test_that_could_not_start_leaves_nothing_going_on() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("no start");
		let reverted = OsString::from(sandbox.hash(&folder, "main"));
		fs::write(folder.join("file"), "mine and not staged\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Revert(reverted, Lands::Staged));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.in_progress(&folder), None);
		assert!(!folder.join(".git/sequencer").exists());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn revert_test_in_the_middle_of_a_list_of_picks_leaves_the_list_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("list");
		sandbox.stops(&folder, &["cherry-pick", "topic~1", "topic"]);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=by hand"]);
		let todo = folder.join(".git/sequencer/todo");
		let list = fs::read(&todo).expect("a list");
		let mine = OsString::from(sandbox.hash(&folder, "HEAD"));
		// one that can't start, and one that goes through
		fs::write(folder.join("file"), "mine and not staged\n").expect("written");
		let refused = sandbox.apply(&folder, Action::Revert(mine.clone(), Lands::Staged));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(fs::read(&todo).expect("still there"), list);
		sandbox.git(&folder, &["checkout", "--quiet", "--", "file"]);
		let reverted = sandbox.apply(&folder, Action::Revert(mine, Lands::Staged));
		assert!(matches!(reverted, Ok(Done::Reverted(_))), "{reverted:?}");
		assert_eq!(sandbox.staged(&folder, "file"), b"ours\n");
		assert_eq!(fs::read(&todo).expect("still there"), list);
	}

	#[test]
	fn in_progress_test_conflict_is_only_a_stash_while_the_list_holds_what_was_applied() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stashes");
		for content in ["wanted\n", "newer\n"] {
			fs::write(folder.join("file"), content).expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
		}
		// a merge that git was told to forget is no stash, also where there are some
		sandbox.stops(&folder, &["merge", "topic"]);
		sandbox.git(&folder, &["merge", "--quit"]);
		let left = sandbox.waiting(&folder);
		assert_eq!((left.operation, left.subject), (Operation::Unknown, None));
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		sandbox.commit(&folder, "file", "since\n");
		// this leaves its message behind, which says nothing about what comes after it
		sandbox.git(&folder, &["cherry-pick", "--no-commit", "topic"]);
		// the older one of the two
		sandbox.stops(&folder, &["stash", "apply", "stash@{1}"]);
		assert_eq!(sandbox.operation(&folder), sandbox.stash(&folder, 1));
		sandbox.git(&folder, &["stash", "drop", "--quiet", "stash@{1}"]);
		let left = sandbox.waiting(&folder);
		assert_eq!(left.operation, Operation::Unknown);
		assert_eq!((left.resume(), &left.subject), (None, &None));
		assert_eq!(sandbox.apply(&folder, Action::Abort(left)), Ok(Done::Quietly));
		assert_eq!(sandbox.in_progress(&folder), None);
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"since\n");
	}

	#[test]
	fn in_progress_test_stash_that_deleted_the_file_which_changed_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("deleted");
		assert_eq!(
			smol::block_on(sandbox.open(&folder).stashes_behind(&[])),
			Ok(Vec::new()),
			"there is neither a conflict nor a stash"
		);
		fs::write(folder.join("file"), "another one\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "since\n");
		sandbox.stops(&folder, &["stash", "apply"]);
		let found = sandbox.waiting(&folder);
		assert_eq!(
			(found.operation, found.files),
			(sandbox.stash(&folder, 0), vec![(PathBuf::from("file"), Conflict::DeletedByThem)])
		);
		// the stash that is left holds the file
		sandbox.git(&folder, &["stash", "drop", "--quiet"]);
		assert_eq!(sandbox.operation(&folder), Operation::Unknown);
	}

	#[test]
	fn in_progress_test_squash_whose_other_side_deleted_a_file_is_no_stash_that_never_had_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("squashed", &[("other", b"1\n")]);
		// a stash from before the file was there
		fs::write(folder.join("other"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "old", "base\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.git(&folder, &["rm", "--quiet", "old"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=gone"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "old", "mine\n");
		sandbox.stops(&folder, &["merge", "--squash", "topic"]);
		let found = sandbox.waiting(&folder);
		assert_eq!(
			(found.operation, found.files),
			(
				Operation::Squash(Some(Squashed {
					name: Some(OsString::from("topic")),
					commit: sandbox.hash(&folder, "topic"),
				})),
				vec![(PathBuf::from("old"), Conflict::DeletedByThem)]
			)
		);
		// a stash that gave the file another name holds the other side under the new one, where the commit it was
		// made on has nothing
		let folder = sandbox.committed("renamed", &[("file", b"1\n2\n3\n4\n5\n")]);
		sandbox.git(&folder, &["mv", "file", "moved"]);
		fs::write(folder.join("moved"), "1\n2\n3\n4\nput aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "1\n2\n3\n4\nsince\n");
		sandbox.stops(&folder, &["stash", "apply"]);
		assert_eq!(sandbox.operation(&folder), sandbox.stash(&folder, 0));
	}

	#[test]
	fn in_progress_test_commit_to_reword_that_i_made_after_a_conflict_has_no_old_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_steps("reword", |_| String::from("break\n"));
		// the commit of main changes the line that this branch changed too
		let steps = format!("reword {} words\n", sandbox.hash(&folder, "main"));
		let todo = folder.join(".git/rebase-merge/git-rebase-todo");
		fs::write(&todo, steps).expect("written");
		sandbox.stops(&folder, &["rebase", "--continue"]);
		assert_eq!(sandbox.why(&folder), Stopped::Conflict);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=by hand"]);
		assert_eq!(sandbox.why(&folder), Stopped::Paused);
		// and where a hook refused the new words, the rebase goes on with the old ones
		let steps = format!("r {} words\n", sandbox.hash(&folder, "topic"));
		fs::write(&todo, steps).expect("written");
		Sandbox::with_hook(&folder, "commit-msg", "exit 1");
		sandbox.run(Invocation::git(Effect::Writes, &folder, &["rebase", "--continue"]));
		let waiting = sandbox.waiting(&folder);
		assert_eq!(waiting.stopped, Stopped::NotReworded);
		sandbox.pastes(&folder, &waiting.resume().expect("goes on"));
		assert_eq!(sandbox.in_progress(&folder), None);
	}

	#[test]
	fn in_progress_test_subject_behind_the_comments_of_git_in_another_spelling() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_steps("fixup", |_| String::from("break\n"));
		sandbox.git(&folder, &["config", "core.commentString", "//"]);
		let steps =
			format!("pick {} words\nfixup {} words\n", sandbox.hash(&folder, "topic"), sandbox.hash(&folder, "main"));
		fs::write(folder.join(".git/rebase-merge/git-rebase-todo"), steps).expect("written");
		sandbox.stops(&folder, &["rebase", "--continue"]);
		let waiting = sandbox.waiting(&folder);
		assert_eq!(waiting.stopped, Stopped::Conflict);
		assert_eq!(waiting.subject, Some(OsString::from("commit")));
	}

	#[test]
	fn in_progress_test_git_is_asked_for_nothing_while_nothing_waits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("quiet", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		let repository = sandbox.open(&folder);
		let status = smol::block_on(repository.status()).expect("a status");
		let asked = sandbox.entries().len();
		assert_eq!(smol::block_on(repository.in_progress(&status)), Ok(None));
		assert_eq!(sandbox.entries().len(), asked);
	}

	impl Sandbox {
		fn prepared(&self, folder: &Path) -> Option<String> {
			smol::block_on(self.open(folder).prepared_message()).expect("readable")
		}
	}

	#[test]
	fn prepared_message_test_words_of_mine_stay_and_the_list_of_git_goes_whatever_its_sign_is() {
		let own = "subject\n\n# with a sign\nsee Conflicts:\n#\tno file\n; end\n";
		for (sign, cleanup) in [("#", "default"), (";", "default"), ("#", "scissors"), ("%%", "default")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("words");
			sandbox.set(&folder, "core.commentString", sign);
			sandbox.git(&folder, &["checkout", "--quiet", "topic~1"]);
			let amend = ["commit", "--quiet", "--amend", "--cleanup=verbatim", "--file=-"];
			let amend = Invocation::git(Effect::Writes, &folder, &amend).input(own.into());
			assert!(sandbox.run(amend).succeeded());
			let commit = sandbox.hash(&folder, "HEAD");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.set(&folder, "commit.cleanup", cleanup);
			let pick = Invocation::git(Effect::Writes, &folder, &["cherry-pick"]);
			assert!(!sandbox.run(pick.operand(commit).expect("a hash")).succeeded());
			let kept = fs::read_to_string(folder.join(".git/MERGE_MSG")).expect("readable");
			assert!(kept.contains(&format!("{sign}\tfile")), "{kept}");
			let prepared = sandbox.prepared(&folder).expect("a message");
			assert_eq!(prepared, own, "{sign} {cleanup}");
		}
	}

	#[test]
	fn prepared_message_test_nothing_where_git_has_none_or_only_the_list_or_bytes_that_are_no_text() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("no words");
		assert_eq!(sandbox.prepared(&folder), None);
		for message in [&b""[..], b"\n# Conflicts:\n#\tfile\n", b"caf\xe9\n"] {
			fs::write(folder.join(".git/MERGE_MSG"), message).expect("written");
			assert_eq!(sandbox.prepared(&folder), None, "{message:?}");
		}
		fs::write(folder.join(".git/MERGE_MSG"), "# Conflicts:\nmine").expect("written");
		assert_eq!(sandbox.prepared(&folder).as_deref(), Some("# Conflicts:\nmine"));
	}

	#[test]
	fn abort_test_leftover_of_a_rebase_that_was_killed_is_not_said_to_have_ended() {
		// what git leaves where it was killed before it noted down the branch, or after it had ended
		for left in [None, Some("autostash")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("killed");
			let rebase = folder.join(".git/rebase-merge");
			fs::create_dir(&rebase).expect("a new folder");
			if let Some(left) = left {
				let commit = sandbox.hash(&folder, "topic");
				fs::write(rebase.join(left), format!("{commit}\n")).expect("written");
			}
			let shown = sandbox.waiting(&folder);
			let aborted = sandbox.apply(&folder, Action::Abort(shown));
			assert!(
				aborted != Err(GitError::NoLongerInProgress) || sandbox.in_progress(&folder).is_none(),
				"{left:?}: it still waits, and the app says that it has ended"
			);
		}
	}

	#[test]
	fn continue_rebase_test_leftover_of_a_rebase_that_was_killed_is_answered_in_the_words_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("killed");
		fs::create_dir(folder.join(".git/rebase-merge")).expect("a new folder");
		let shown = sandbox.waiting(&folder);
		let went_on = sandbox.apply(&folder, Action::ContinueRebase(shown));
		assert!(matches!(went_on, Err(GitError::Refused(_))), "{went_on:?}");
	}

	#[test]
	fn undo_test_solution_that_i_staged_again_after_an_abort_brings_back_no_conflict() {
		for (name, ends) in
			[("merge", &["merge", "--abort"][..]), ("pick", &["cherry-pick", "--abort"]), ("revert", &["revert", "--abort"])]
		{
			let case = Case::ALL.into_iter().find(|case| case.name == name);
			let sandbox = Sandbox::new();
			let (folder, _) = case.expect("a case").begin(&sandbox);
			fs::write(folder.join("file"), b"solved\n").expect("written");
			let stage = Action::Stage(vec![PathBuf::from("file")]);
			assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly), "{name}");
			sandbox.git(&folder, ends);
			// the same change by hand, with no operation around it
			fs::write(folder.join("file"), b"solved\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			let start = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{name}: {undone:?}");
			assert_eq!(undone, Err(GitError::UndoStale(String::from("Stage file"))), "{name}");
		}
	}

	#[test]
	fn undo_test_solution_that_i_staged_brings_back_no_conflict_of_an_empty_step_that_was_left_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("left out");
		sandbox.git(&folder, &["config", "core.editor", "true"]);
		sandbox.git(&folder, &["branch", "first", "topic~1"]);
		sandbox.stops(&folder, &["rebase", "main", "first"]);
		// what is here already, so the step has nothing to commit and the rebase ends where it began
		fs::write(folder.join("file"), "ours\n").expect("written");
		let stage = Action::Stage(vec![PathBuf::from("file")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		sandbox.git(&folder, &["rebase", "--continue"]);
		assert_eq!(sandbox.in_progress(&folder), None, "the test needs it over");
		let remembered = sandbox.text(&folder, &["ls-files", "--resolve-undo"]);
		assert_ne!(remembered, "", "the test needs git to remember it");
		let left = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let stale = GitError::UndoStale(String::from("Stage file"));
		assert_eq!(undone, Err(stale));
		assert_eq!(sandbox.snapshot(&folder), left);
	}

	#[test]
	fn undo_test_solution_that_i_staged_brings_back_no_conflict_of_a_rebase_that_was_quit_or_went_on() {
		for goes_on in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("quit");
			sandbox.stops(&folder, &["rebase", "main", "topic"]);
			fs::write(folder.join("file"), "solved\n").expect("written");
			let stage = Action::Stage(vec![PathBuf::from("file")]);
			assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
			if goes_on {
				let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
				assert_eq!(sandbox.apply(&folder, commit), Ok(Done::Concluded));
			} else {
				sandbox.git(&folder, &["rebase", "--quit"]);
				let remembered = sandbox.text(&folder, &["ls-files", "--resolve-undo"]);
				assert_ne!(remembered, "", "the test needs git to remember it");
			}
			assert_eq!(sandbox.in_progress(&folder).is_some(), goes_on);
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let stale = GitError::UndoStale(String::from("Stage file"));
			assert_eq!(undone, Err(stale), "{goes_on}");
			assert_eq!(sandbox.snapshot(&folder), left);
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn undo_test_solution_comes_back_where_git_has_forgotten_the_name_of_what_a_rebase_is_onto() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("forgotten");
		sandbox.stops(&folder, &["rebase", "main", "topic"]);
		let conflict = sandbox.text(&folder, &["ls-files", "--stage"]);
		fs::write(folder.join("file"), "solved\n").expect("written");
		let stage = Action::Stage(vec![PathBuf::from("file")]);
		assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
		let name = || match sandbox.operation(&folder) {
			Operation::Rebase(rebase) => rebase.onto_name,
			other => panic!("{other:?}"),
		};
		assert_eq!(name(), Some(OsString::from("main")));
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		assert_eq!(name(), None, "the test needs it gone");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Stage file"))));
		assert_eq!(sandbox.text(&folder, &["ls-files", "--stage"]), conflict);
	}

	#[test]
	fn stage_test_look_at_where_git_stopped_that_fails_refuses_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("unreadable");
		sandbox.stops(&folder, &["cherry-pick", "topic~1", "topic"]);
		let conflict = sandbox.text(&folder, &["ls-files", "--stage"]);
		fs::write(folder.join("file"), "solved\n").expect("written");
		fs::write(folder.join("other"), "2\n").expect("written");
		let paths = |path: &str| vec![PathBuf::from(path)];
		let list = folder.join(".git/sequencer/todo");
		let allow = |mode| {
			fs::set_permissions(&list, Permissions::from_mode(mode)).expect("a list of steps");
		};
		allow(0o000);
		let stop = smol::block_on(sandbox.open(&folder).stop());
		assert!(stop.is_err(), "the test needs it unreadable");
		for action in [Action::Stage(paths("other")), Action::Unstage(paths("other")), Action::Stage(paths("file"))] {
			let said = format!("{action:?}");
			assert_eq!(sandbox.apply(&folder, action), Ok(Done::Quietly), "{said}");
		}
		allow(0o644);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Stage file"))));
		assert_eq!(sandbox.text(&folder, &["ls-files", "--stage"]), conflict);
		// and what tells a conflict that is over without the mark still holds
		allow(0o000);
		let staged = sandbox.apply(&folder, Action::Stage(paths("file")));
		assert_eq!(staged, Ok(Done::Quietly));
		allow(0o644);
		sandbox.git(&folder, &["checkout", "--quiet", "--", "other"]);
		sandbox.git(&folder, &["cherry-pick", "--abort"]);
		assert_eq!(sandbox.in_progress(&folder), None, "the test needs it over");
		let left = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let stale = GitError::UndoStale(String::from("Stage file"));
		assert_eq!(undone, Err(stale));
		assert_eq!(sandbox.snapshot(&folder), left);
	}

	#[test]
	fn undo_test_solution_comes_back_after_a_hook_refused_the_commit_that_ends_the_merge() {
		// with a solution of my own, and with my own side, which shows as nothing staged
		for solution in ["solved\n", "ours\n"] {
			let case = Case::ALL.into_iter().find(|case| case.name == "merge");
			let sandbox = Sandbox::new();
			let (folder, _) = case.expect("a case").begin(&sandbox);
			let conflict = sandbox.text(&folder, &["ls-files", "--stage"]);
			fs::write(folder.join("file"), solution).expect("written");
			let stage = Action::Stage(vec![PathBuf::from("file")]);
			assert_eq!(sandbox.apply(&folder, stage), Ok(Done::Quietly));
			Sandbox::with_hook(&folder, "pre-commit", "exit 1");
			sandbox.stops(&folder, &["commit", "--quiet", "--no-edit"]);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Stage file"))),
				"{solution}"
			);
			assert_eq!(sandbox.text(&folder, &["ls-files", "--stage"]), conflict, "{solution}");
		}
	}

	#[test]
	fn lost_unseen_test_file_that_took_the_place_of_the_folder_of_a_conflict_is_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("taken", &[("file", b"1\n")]);
		fs::create_dir(folder.join("folder")).expect("a folder");
		sandbox.commit(&folder, "folder/inside", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "folder/inside", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "folder/inside", "mine\n");
		sandbox.stops(&folder, &["merge", "topic"]);
		let named = || {
			let stopped = sandbox.looked_at(&folder).expect("readable");
			stopped.expect("a merge that waits").lost
		};
		assert!(!named().contains(&PathBuf::from("folder")));
		fs::remove_dir_all(folder.join("folder")).expect("removed");
		fs::write(folder.join("folder"), "nowhere else\n").expect("written");
		assert!(named().contains(&PathBuf::from("folder")), "{:?}", named());
	}

	#[test]
	fn abort_test_file_that_was_edited_after_it_was_staged_does_not_stop_the_way_back() {
		let operations = [
			&["merge", "topic"][..],
			&["merge", "--squash", "topic"],
			&["cherry-pick", "topic"],
			&["cherry-pick", "--no-commit", "topic"],
			&["revert", "HEAD~1"],
		];
		for operation in operations {
			let sandbox = Sandbox::new();
			let files: [(&str, &[u8]); 5] =
				[("open", b"1\n"), ("solved", b"1\n"), ("merged", b"1\n"), ("gone", b"1\n"), ("mine", b"1\n")];
			let folder = sandbox.committed("edited again", &files);
			let write = |name: &str, content: &str| {
				fs::write(folder.join(name), content).expect("written");
			};
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			for name in ["open", "solved", "merged", "gone"] {
				write(name, "theirs\n");
			}
			sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=theirs"]);
			if operation[0] != "revert" {
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			}
			write("open", "ours\n");
			write("solved", "ours\n");
			sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=ours"]);
			// never staged, so no abort touches it
			write("mine", "not staged\n");
			let start = sandbox.snapshot(&folder);
			sandbox.stops(&folder, operation);
			write("solved", "both\n");
			sandbox.git(&folder, &["add", "solved"]);
			write("solved", "both, and more\n");
			write("merged", "theirs, and more\n");
			fs::remove_file(folder.join("gone")).expect("removed");
			let shown = sandbox.waiting(&folder);
			for name in ["solved", "merged", "gone"] {
				assert!(shown.lost.contains(&PathBuf::from(name)), "{operation:?}: {name}");
			}
			let aborted = sandbox.apply(&folder, Action::Abort(shown));
			assert_eq!(aborted, Ok(Done::Quietly), "{operation:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{operation:?}");
			assert_eq!(sandbox.in_progress(&folder), None, "{operation:?}");
		}
	}

	#[test]
	fn abort_test_folder_in_the_place_of_a_staged_file_keeps_what_the_question_did_not_name() {
		for inside in ["not tracked", "ignored", "a repository"] {
			let sandbox = Sandbox::new();
			let files: [(&str, &[u8]); 3] = [("open", b"1\n"), ("merged", b"1\n"), (".gitignore", b"*.env\n")];
			let folder = sandbox.committed("a folder since", &files);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			for name in ["open", "merged"] {
				fs::write(folder.join(name), "theirs\n").expect("written");
			}
			sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=theirs"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "open", "ours\n");
			sandbox.stops(&folder, &["merge", "topic"]);
			fs::remove_file(folder.join("merged")).expect("removed");
			let work = match inside {
				"a repository" => sandbox.nested(&folder, "merged").join("work"),
				kind => {
					fs::create_dir(folder.join("merged")).expect("a folder");
					let name = if kind == "ignored" { "my.env" } else { "work" };
					folder.join("merged").join(name)
				}
			};
			fs::write(&work, "nowhere else\n").expect("written");
			let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
			let held = fs::read_to_string(&work).ok();
			assert_eq!(held.as_deref(), Some("nowhere else\n"), "{inside}: {aborted:?}");
		}
	}

	#[test]
	fn abort_test_stash_that_met_a_renamed_file_brings_back_what_was_staged() {
		for is_committed in [false, true] {
			let sandbox = Sandbox::new();
			let lines = |first: &str| format!("{first}\n{}", "the same\n".repeat(20));
			let old = lines("1");
			let folder = sandbox.committed("renamed", &[("old", old.as_bytes()), ("other", b"1\n")]);
			fs::write(folder.join("old"), lines("put aside")).expect("written");
			assert!(sandbox.apply(&folder, Sandbox::save("", false)).is_ok());
			let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
			sandbox.git(&folder, &["mv", "old", "new"]);
			fs::write(folder.join("new"), lines("mine")).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			if is_committed {
				sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			}
			fs::write(folder.join("other"), "staged, and nowhere else\n").expect("written");
			sandbox.git(&folder, &["add", "other"]);
			let start = sandbox.snapshot(&folder);
			let applied = sandbox.apply(&folder, Sandbox::applying(stash));
			assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
			let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
			assert_eq!(sandbox.snapshot(&folder), start, "{is_committed}: {aborted:?}");
		}
	}
}
