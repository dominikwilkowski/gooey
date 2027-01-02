use {
	super::{
		Fix, Leaving, LeftOut, Named, Naming, NewWorkspace, Part, Parts, Push, Remoting, Repository, Resolution, Restored,
		Seen, Step, Trouble, operations::Operation,
	},
	crate::{
		activities::Stops,
		command::{Effect, Invocation, Runner},
		git::{NewPattern, PatternFile},
		vcs::{Commit, Consequences, Described, Done, Failure, Place, Reach, References},
	},
	smol::{channel::Receiver, future},
	std::{
		borrow::Cow,
		ffi::{OsStr, OsString},
		fs::File,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		},
	},
};

/// one change of a repository that the app makes with jj
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
	/// begins a new change on top of another one
	New(Target),
	/// makes another change the current one
	Edit(Target),
	/// gives a change another description, which takes the place of the one that it was written over
	Describe {
		target: Target,
		was: String,
		message: String,
	},
	/// gives the current change a description and begins a new one on top of it
	Commit {
		change: String,
		was: String,
		message: String,
	},
	/// gets what is new on these remotes, each in an operation of its own
	Fetch(Vec<OsString>),
	Push(Push),
	/// puts changes on top of another one
	Rebase {
		moved: Moved,
		onto: Target,
	},
	/// begins a new change on top of two others
	Merge {
		onto: Target,
		other: Target,
	},
	Abandon(Target),
	/// puts a change that does the opposite right below the current one
	Revert(Target),
	/// puts a copy on top of another change, or right below the current one, where its files get here
	Duplicate {
		target: Target,
		onto: Target,
	},
	/// puts one change into another one, or only some parts of it, and that one gets this description
	Squash {
		from: Seen,
		into: Seen,
		parts: Option<Parts>,
		message: String,
	},
	/// takes some lines of the current change back to what its parents have
	RestoreLines(Part),
	/// takes some of a change into one of its own below the rest, which keeps the description and the bookmarks
	Split {
		change: Seen,
		parts: Parts,
		message: String,
	},
	/// gives a change the files that it had in one of its versions, which is called by when that came to be
	RestoreVersion {
		target: Target,
		version: String,
		when: String,
	},
	/// what has to do with a bookmark or a tag
	Name(Naming),
	Remote(Remoting),
	Restore(Restored),
	/// takes a file of any change out of its conflict
	Resolve(Box<Resolution>),
	Trash(Vec<PathBuf>),
	Ignore(NewPattern, PatternFile),
	/// takes a file into the current change that jj leaves out because of its size
	Track(PathBuf),
	AddWorkspace(NewWorkspace),
	/// removes a workspace with its folder, where that holds only what i was told of
	RemoveWorkspace(Box<Leaving>),
	/// decides about something that waits for it, where that is still as i saw it
	Repair(Box<Trouble>, Fix),
	/// lets go of every operation before this one, which no undo brings back
	AbandonOlder(String),
	/// goes back to the state before a step
	Undo(Step),
	/// goes forward again to the state before an undo
	Redo(Step),
}

/// what an action is about, by the name that leads to it also after a save wrote it anew
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
	/// the change that the files on the disk belong to
	Current,
	/// the same, or the one below it while the current one is only there for the next edit
	Latest,
	/// a change by all of its letters
	Change(String),
	/// one version of a change that has several, which the letters would name all of
	Commit(String),
	Bookmark(OsString),
	RemoteBookmark {
		remote: OsString,
		name: OsString,
	},
	Tag(OsString),
}

/// what a rebase moves
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Moved {
	/// this and everything around it that the destination doesn't have yet
	Branch(Target),
	/// this and everything on top of it
	Source(Target),
	/// the same, also where jj calls some of it immutable
	Immutable(Target),
}

impl Target {
	/// what a branch, a remote branch or a tag stands for that is named in full
	pub fn named(full: &OsStr, references: &References) -> Option<Self> {
		let short = |kind: &[u8]| full.as_bytes().strip_prefix(kind).map(OsStr::from_bytes);
		if let Some(bookmark) = short(b"refs/heads/") {
			return Some(Self::Bookmark(bookmark.to_owned()));
		}
		if let Some(tag) = short(b"refs/tags/") {
			return Some(Self::Tag(tag.to_owned()));
		}
		let name = short(b"refs/remotes/")?;
		let place = references.place_of(references.remote_branches.iter().find(|branch| branch.name == name)?)?;
		let name = OsStr::from_bytes(place.branch.as_bytes().strip_prefix(b"refs/heads/")?);
		Some(Self::RemoteBookmark { name: name.to_owned(), remote: place.remote })
	}

	/// the one commit that it stands for, where jj itself refuses a name that stands for two
	pub(super) fn revset(&self) -> String {
		match self {
			Self::Current | Self::Latest | Self::Change(_) | Self::Commit(_) => self.every(),
			_ => format!("exactly({}, 1)", self.every()),
		}
	}

	/// the same, where a name in conflict stands for all of its places and one that is gone for none
	pub(super) fn every(&self) -> String {
		match self {
			Self::Current => String::from("@"),
			Self::Latest => String::from(Repository::CURRENT),
			Self::Change(letters) => format!("change_id({letters})"),
			Self::Commit(hash) => format!("commit_id({hash})"),
			Self::Bookmark(name) => format!("bookmarks({})", Repository::exactly(name)),
			Self::RemoteBookmark { remote, name } => {
				format!("remote_bookmarks({}, remote={})", Repository::exactly(name), Repository::exactly(remote))
			}
			Self::Tag(name) => format!("tags({})", Repository::exactly(name)),
		}
	}

	/// its name, or the start of it, which is all that a line has room for
	pub(super) fn short(&self) -> Cow<'_, str> {
		match self {
			Self::Current | Self::Latest => Cow::from("@"),
			Self::Change(name) | Self::Commit(name) => Cow::from(Commit::short(name)),
			Self::Bookmark(name) | Self::Tag(name) => name.to_string_lossy(),
			Self::RemoteBookmark { remote, name } => Cow::from(format!("{}@{}", name.display(), remote.display())),
		}
	}
}

impl Action {
	/// a change in words, as far as it can be told before jj is asked
	pub fn described(&self) -> Described {
		let named = |target: &Target| target.short().into_owned();
		let (words, what) = match self {
			Self::Push(push) => {
				let branch = References::full("refs/heads", &push.bookmark);
				(["Pushing", "Pushed", "Push failed:"], Place { remote: push.remote.clone(), branch }.to_string())
			}
			Self::Fetch(remotes) => {
				let what = match &remotes[..] {
					[remote] => remote.to_string_lossy().into_owned(),
					_ => String::from("all remotes"),
				};
				(["Fetching", "Fetched", "Fetch failed:"], what)
			}
			Self::New(_) => (["Creating a new change", "Created a new change", "New failed:"], String::new()),
			Self::Edit(target) => (["Editing", "Edited", "Edit failed:"], named(target)),
			Self::Describe { target, .. } => (["Describing", "Described", "Describe failed:"], named(target)),
			Self::Commit { change, .. } => {
				(["Committing", "Committed", "Commit failed:"], String::from(Commit::short(change)))
			}
			Self::Rebase { moved: Moved::Branch(moved) | Moved::Source(moved) | Moved::Immutable(moved), onto } => {
				(["Rebasing", "Rebased", "Rebase failed:"], format!("{} onto {}", named(moved), named(onto)))
			}
			Self::Merge { onto, other } => {
				let what = match onto {
					Target::Latest => named(other),
					_ => format!("{} and {}", named(other), named(onto)),
				};
				(["Merging", "Merged", "Merge failed:"], what)
			}
			Self::Abandon(target) => (["Abandoning", "Abandoned", "Abandon failed:"], named(target)),
			Self::Revert(target) => (["Reverting", "Reverted", "Revert failed:"], named(target)),
			Self::Duplicate { target, .. } => (["Duplicating", "Duplicated", "Duplicate failed:"], named(target)),
			Self::Squash { from, into, .. } => {
				(["Squashing", "Squashed", "Squash failed:"], format!("{} into {}", named(&from.target), named(&into.target)))
			}
			Self::RestoreLines(part) => {
				let path = part.file.new_path.as_ref().or(part.file.old_path.as_ref());
				let what = format!("lines of {}", path.map(|path| path.display().to_string()).unwrap_or_default());
				(["Restoring", "Restored", "Restore failed:"], what)
			}
			Self::Split { change, .. } => (["Splitting", "Split", "Split failed:"], named(&change.target)),
			Self::RestoreVersion { target, when, .. } => {
				(["Restoring", "Restored", "Restore failed:"], format!("{} as it was at {when}", named(target)))
			}
			Self::Name(naming) => naming.described(),
			Self::Remote(remoting) => remoting.described(),
			Self::Restore(restored) => (["Restoring", "Restored", "Restore failed:"], restored.what.clone()),
			Self::Resolve(resolution) => {
				(["Resolving", "Resolved", "Resolve failed:"], resolution.path.to_string_lossy().into_owned())
			}
			Self::Trash(files) => {
				let what = match &files[..] {
					[file] => file.display().to_string(),
					files => format!("{} files", files.len()),
				};
				(["Moving to Trash:", "Moved to Trash:", "Move to Trash failed:"], what)
			}
			Self::Ignore(new, _) => (["Ignoring", "Ignored", "Ignore failed:"], new.to_string()),
			Self::Track(file) => (["Tracking", "Tracked", "Track failed:"], file.to_string_lossy().into_owned()),
			Self::AddWorkspace(new) => {
				(["Adding workspace", "Added workspace", "Add failed:"], new.name.to_string_lossy().into_owned())
			}
			Self::RemoveWorkspace(leaving) => {
				(["Removing workspace", "Removed workspace", "Remove failed:"], leaving.name.to_string_lossy().into_owned())
			}
			Self::Repair(trouble, fix) => trouble.described(*fix),
			Self::AbandonOlder(_) => (["Abandoning", "Abandoned", "Abandon failed:"], String::from("older operations")),
			Self::Undo(step) => (["Undoing:", "Undone:", "Undo failed:"], step.title.clone()),
			Self::Redo(step) => (["Redoing:", "Redone:", "Redo failed:"], step.title.clone()),
		};
		let reach = match self {
			Self::Fetch(_) => Reach::Fetch,
			Self::Push(_) => Reach::Push,
			Self::Name(naming) if naming.pushes() => Reach::Push,
			_ => Reach::Local,
		};
		Described { reach, words, what }
	}

	/// what it can bring with it
	pub fn consequences(&self) -> Consequences {
		// each of them can make another change the current one, and only what waits for a remote can be stopped
		let stops = match self {
			Self::Fetch(_) | Self::Push(_) => Stops::ByItself,
			Self::Name(naming) if naming.pushes() => Stops::ByItself,
			_ => Stops::Never,
		};
		let usual = Consequences { moves_head: true, stops, ..Consequences::default() };
		match self {
			Self::Name(Naming::Create { name: Named::Bookmark(name), .. }) => {
				Consequences { makes_branch: Some(name.clone()), ..usual }
			}
			Self::Name(Naming::Rename { from, to }) => Consequences { renames: Some((from.clone(), to.clone())), ..usual },
			Self::Name(Naming::Delete { name, .. }) => Consequences { deletes: Some(name.in_full()), ..usual },
			Self::AddWorkspace(new) => Consequences { makes_tree: Some(new.folder.clone()), ..usual },
			_ => usual,
		}
	}
}

impl Repository {
	/// the one way in for everything that changes a repository: one change at a time, and none before the programs
	/// that the repository names were allowed
	/// it saves first, as every command of jj does, and what keeps a click on refresh from saving keeps it from
	/// changing anything
	pub async fn apply(&self, action: Action, stopped: &Receiver<()>) -> Result<Done, Failure> {
		self.git.check_programs().await?;
		// another window can be at work here for as long as a remote takes
		let alone = Runner::unless_stopped(self.git.alone(), stopped, false).await;
		let alone = Arc::new(alone.unwrap_or(Err(Failure::Stopped))?);
		let left_out = self.save_alone(&alone).await?.left_out;
		let done = self.carry_out(action, &left_out, &alone, stopped).await?;
		if let Done::Made { back, .. } = &done {
			self.made().push(back.clone());
		}
		Ok(done)
	}

	async fn carry_out(
		&self,
		action: Action,
		left_out: &[LeftOut],
		alone: &Arc<File>,
		stopped: &Receiver<()>,
	) -> Result<Done, Failure> {
		match action {
			Action::New(target) => self.run_on("new", &target, alone).await,
			Action::Edit(target) => {
				self.check_that_it_is_one(&target).await?;
				self.check_the_way_to(&target, left_out).await?;
				self.run_on("edit", &target, alone).await
			}
			Action::Describe { target, was, message } => {
				self.check_that_it_is_one(&target).await?;
				self.check_description(&target, &was).await?;
				let describe = Invocation::jj(Effect::Writes, self.folder(), &["describe"]).option("--message", message);
				self.run_quietly(describe.operand(target.revset())?, alone).await
			}
			Action::Commit { change, was, message } => {
				if self.ask_about(&Target::Current, "change_id").await? != change.as_bytes() {
					return Err(Failure::NotCurrentAnymore);
				}
				self.check_description(&Target::Current, &was).await?;
				let commit = Invocation::jj(Effect::Writes, self.folder(), &["commit"]).option("--message", message);
				self.run_quietly(commit, alone).await
			}
			Action::Fetch(remotes) => {
				let mut failed = None;
				for remote in remotes {
					let fetch = Invocation::jj(Effect::Writes, self.folder(), &["git", "fetch"]);
					let fetch = fetch.option("--remote", Self::exactly(&remote));
					match self.on_a_remote(fetch, alone, stopped).await {
						Ok(()) => {}
						Err(Failure::Stopped) => return Err(Failure::Stopped),
						// one that can't be reached keeps none of the others from being fetched
						Err(failure) => failed = failed.or(Some(failure)),
					}
				}
				failed.map_or(Ok(Done::Quietly), Err)
			}
			Action::Push(push) => self.push(&push, alone, stopped).await.map(|()| Done::Pushed),
			Action::Rebase { moved, onto } => {
				let (what, moved, is_forced) = match &moved {
					Moved::Branch(moved) => ("--branch", moved, false),
					Moved::Source(moved) => ("--source", moved, false),
					Moved::Immutable(moved) => ("--source", moved, true),
				};
				self.check_that_it_is_one(moved).await?;
				self.check_that_it_is_one(&onto).await?;
				let rebase: &[_] = if is_forced { &["rebase", "--ignore-immutable"] } else { &["rebase"] };
				let rebase = Invocation::jj(Effect::Writes, self.folder(), rebase);
				let rebase = rebase.option(what, moved.revset()).option("--onto", onto.revset());
				self.run_as_a_step(rebase, String::new(), alone).await
			}
			Action::Merge { onto, other } => {
				self.check_that_it_is_one(&onto).await?;
				self.check_that_it_is_one(&other).await?;
				let (onto, other) = (Self::merged(&onto.revset()), Self::merged(&other.revset()));
				// one that the other one has already would be its parent twice
				if !self.is_nowhere(format!("{other} & ::{onto}")).await? {
					return Ok(Done::NothingChanged);
				}
				let new = Invocation::jj(Effect::Writes, self.folder(), &["new"]);
				// one that stands on top has everything of it already
				if !self.is_nowhere(format!("{other} & {onto}::")).await? {
					let note = String::from(", which was on top already");
					return self.run_as_a_step(new.operand(other)?, note, alone).await;
				}
				self.run_as_a_step(new.operand(onto)?.operand(other)?, String::new(), alone).await
			}
			Action::Abandon(target) => {
				self.check_that_it_is_one(&target).await?;
				let bookmarks = self
					.ask_about(
						&target,
						"local_bookmarks.filter(|own| !own.conflict()).map(|own| stringify(own.name())).join(\"\\0\")",
					)
					.await?;
				let bookmarks = String::from_utf8_lossy(&bookmarks);
				let note = match bookmarks.matches('\0').count() {
					_ if bookmarks.is_empty() => String::new(),
					0 => format!(" and its bookmark {bookmarks}"),
					_ => format!(" and its bookmarks {}", bookmarks.replace('\0', ", ")),
				};
				let abandon = Invocation::jj(Effect::Writes, self.folder(), &["abandon"]).operand(target.revset())?;
				self.run_as_a_step(abandon, note, alone).await
			}
			Action::Revert(target) => {
				self.check_that_it_is_one(&target).await?;
				let (place, note) = self.beside_the_current().await?;
				let revert = Invocation::jj(Effect::Writes, self.folder(), &["revert"]).option(place, "@");
				self.run_as_a_step(revert.option("--revisions", target.revset()), note, alone).await
			}
			Action::Duplicate { target, onto } => {
				self.check_that_it_is_one(&target).await?;
				self.check_that_it_is_one(&onto).await?;
				let (place, note) = match onto {
					Target::Current => self.beside_the_current().await?,
					_ => ("--onto", String::new()),
				};
				let duplicate = Invocation::jj(Effect::Writes, self.folder(), &["duplicate"]).option(place, onto.revset());
				self.run_as_a_step(duplicate.operand(target.revset())?, note, alone).await
			}
			Action::Squash { from, into, parts, message } => self.squash(&from, &into, parts.as_ref(), message, alone).await,
			Action::RestoreLines(part) => self.restore_lines(&part, alone).await,
			Action::Split { change, parts, message } => self.split(&change, &parts, message, alone).await,
			Action::RestoreVersion { target, version, .. } => self.restore_version(&target, &version, alone).await,
			Action::Name(naming) => self.apply_to_names(naming, alone, stopped).await,
			Action::Remote(remoting) => self.apply_to_remotes(remoting, alone).await,
			Action::Restore(restored) => self.restore_files(&restored, alone).await,
			Action::Resolve(resolution) => self.resolve_file(&resolution, alone).await,
			Action::Trash(files) => self.trash_files(&files, alone).await,
			Action::Ignore(new, file) => self.ignore_files(&new, file, alone).await,
			Action::Track(file) => {
				let track = Invocation::jj(Effect::Writes, self.folder(), &["file", "track", "--include-ignored"]);
				self.run_quietly(track.operand(Self::fileset(&file))?, alone).await?;
				// what is left out is only known from a save
				self.save_alone(alone).await?;
				Ok(Done::Quietly)
			}
			Action::AddWorkspace(new) => self.add_workspace(&new, alone).await,
			Action::RemoveWorkspace(agreed) => self.remove_workspace(&agreed, alone).await,
			Action::Repair(agreed, fix) => self.repair(&agreed, fix, alone).await,
			Action::AbandonOlder(oldest) => {
				let abandon = Invocation::jj(Effect::Writes, self.folder(), &["operation", "abandon"]);
				self.run_quietly(abandon.operand(format!("..{oldest}-"))?, alone).await
			}
			// the edits since then are saved by now, and are what the button names next
			Action::Undo(step) => self.restore(step, alone).await.map(Done::SteppedBack),
			Action::Redo(step) => self.restore(step, alone).await.map(Done::SteppedForward),
		}
	}

	/// one side of a merge, which is never a current change that is only there for the next edit
	pub(super) fn merged(side: &str) -> String {
		format!("coalesce({side} ~ @, {})", Self::CURRENT)
	}

	/// where a copy comes in so that the files have it at once, and what the card says about it
	/// below a merge it would take over both parents, and the merge would be none anymore
	async fn beside_the_current(&self) -> Result<(&'static str, String), Failure> {
		Ok(match self.is_nowhere(String::from("@ & merges()")).await? {
			true => ("--insert-before", String::new()),
			false => ("--insert-after", String::from(" on top of your merge")),
		})
	}

	/// a command that is about one change
	async fn run_on(&self, command: &'static str, target: &Target, alone: &Arc<File>) -> Result<Done, Failure> {
		self.check_that_it_is_one(target).await?;
		let asked = Invocation::jj(Effect::Writes, self.folder(), &[command]).operand(target.revset())?;
		self.run_quietly(asked, alone).await
	}

	/// a command that says all that there is to say by what shows afterwards
	pub(super) async fn run_quietly(&self, asked: Invocation, alone: &Arc<File>) -> Result<Done, Failure> {
		self.run_on_files(asked, alone).await.map(|()| Done::Quietly)
	}

	/// a command that can write files, which jj calls done also where it passed over one because something else stands
	/// in its place
	pub(super) async fn run_on_files(&self, asked: Invocation, alone: &Arc<File>) -> Result<(), Failure> {
		let outcome = Self::run_to_the_end(self.git.runner(), asked, future::pending(), Arc::clone(alone)).await?;
		if !outcome.succeeded() {
			return Err(Failure::Refused(outcome));
		}
		let passed_over = b"of those updates were skipped";
		match outcome.errors.windows(passed_over.len()).any(|words| words == passed_over) {
			true => Err(Failure::Warned(outcome)),
			false => Ok(()),
		}
	}

	/// a command that moves changes or names, which the card says with a way back
	/// `note` stands behind what the card says by itself
	pub(super) async fn run_as_a_step(
		&self,
		asked: Invocation,
		note: String,
		alone: &Arc<File>,
	) -> Result<Done, Failure> {
		let before = self.latest_operation().await?;
		self.run_quietly(asked, alone).await?;
		self.made_since(&before, note).await
	}

	/// the newest operation with its way back, where there is one since the other
	pub(super) async fn made_since(&self, before: &str, note: String) -> Result<Done, Failure> {
		let newest = self.operations("@", 1).await?.pop();
		// an editor can save in between, and its edits are not what this did
		let back = newest.filter(|newest| newest.id != before && !newest.is_save).and_then(Operation::taken_back);
		Ok(back.map_or(Done::NothingChanged, |back| Done::Made { back, note }))
	}

	/// the same, where the card has words of its own for it
	pub(super) async fn made_as(&self, before: &str, title: String, note: String) -> Result<Done, Failure> {
		Ok(match self.made_since(before, note).await? {
			Done::Made { back, note } => Done::Made { back: Step { title, ..back }, note },
			done => done,
		})
	}

	/// a commit for as long as nothing has rewritten it, so that jj itself refuses where an editor saved into it since
	/// somebody looked at it
	pub(super) fn as_seen(commit: &str) -> String {
		format!("exactly(commit_id({commit}) & ::visible_heads(), 1)")
	}

	/// runs a command that names these commits like that
	pub(super) async fn run_as_seen(
		&self,
		asked: Invocation,
		commits: &[&str],
		alone: &Arc<File>,
	) -> Result<(), Failure> {
		let failure = match self.run_on_files(asked, alone).await {
			Err(failure @ Failure::Refused(_)) => failure,
			done => return done,
		};
		for commit in commits {
			if self.is_nowhere(format!("commit_id({commit}) & ::visible_heads()")).await == Ok(true) {
				return Err(Failure::RewrittenSince);
			}
		}
		Err(failure)
	}

	/// has jj start the git that i chose, instead of the first one that it would find
	pub(crate) fn with_my_git(asked: Invocation, runner: &Runner) -> Invocation {
		// a path is never a value of toml, which jj takes as it is then
		asked.option("--config", format!("git.executable-path={}", runner.git().display()))
	}

	/// a command that reaches a remote, which a stop ends before anything else can begin here
	pub(super) async fn on_a_remote(
		&self,
		asked: Invocation,
		alone: &Arc<File>,
		stopped: &Receiver<()>,
	) -> Result<(), Failure> {
		let asked = Self::with_my_git(asked, self.git.runner());
		let (stop, heard) = (stopped.clone(), Arc::new(AtomicBool::new(false)));
		let hears = Arc::clone(&heard);
		let until = async move {
			// a session that goes away is no stop
			if stop.recv().await.is_err() {
				future::pending().await
			}
			hears.store(true, Ordering::Relaxed);
		};
		let outcome = Self::run_to_the_end(self.git.runner(), asked, until, Arc::clone(alone)).await?;
		match (heard.load(Ordering::Relaxed), outcome.succeeded()) {
			// jj was done with the remote by then, or not
			(true, _) => Err(Failure::Stopped),
			(false, true) => Ok(()),
			(false, false) => Err(Failure::Refused(outcome)),
		}
	}

	/// a push, after which a stop has the remote say what it took by then
	pub(super) async fn push_to(
		&self,
		push: Invocation,
		remote: &OsStr,
		alone: &Arc<File>,
		stopped: &Receiver<()>,
	) -> Result<(), Failure> {
		let pushed = self.on_a_remote(push, alone, stopped).await;
		if pushed == Err(Failure::Stopped) {
			let fetch = Invocation::jj(Effect::Writes, self.folder(), &["git", "fetch"]);
			self.on_a_remote(fetch.option("--remote", Self::exactly(remote)), alone, stopped).await.ok();
		}
		pushed
	}

	/// whether other files than these changed since an operation, as by an editor that saved in between, so that the
	/// way back to it would take edits along that nobody was asked about
	pub(super) async fn others_changed(&self, since: &str, own: &[PathBuf]) -> Result<bool, Failure> {
		let changed = |folder: &Path| {
			let changed = Invocation::jj(Effect::Reads, folder, &["diff", "--to=@"]);
			changed.option("--from", format!("at_operation({since}, @)")).option("--template", "path ++ \"\\0\"")
		};
		let changed = self.ask(changed).await?;
		let mut changed = changed.split(|byte| *byte == 0).filter(|file| !file.is_empty());
		Ok(changed.any(|changed| !own.iter().any(|own| own.as_os_str().as_bytes() == changed)))
	}

	/// brings the state back that a step leads to, unless something was done since, and gives the step that leads here
	/// again
	pub(super) async fn restore(&self, step: Step, alone: &Arc<File>) -> Result<Step, Failure> {
		if self.latest_operation().await? != step.seen {
			return Err(Failure::NotTheLastAction);
		}
		let (is_moved, back) = self.fit_workspaces(&step, alone).await?;
		let restore: &[_] = match step.keeps_remotes {
			true => &["operation", "restore", "--what=repo"],
			false => &["operation", "restore"],
		};
		let held = self.hold(&step).await?;
		let asked = Invocation::jj(Effect::Writes, self.folder(), restore).operand(&step.to)?;
		let done = self.run_on_files(asked, alone).await;
		self.let_go(held).await?;
		let mut is_saved = false;
		match done {
			// what it passed over can be what was to be there, as for a file that is tracked again, and a save tells
			Err(Failure::Warned(outcome)) => {
				let restored = self.latest_operation().await?;
				self.save_alone(alone).await?;
				is_saved = self.latest_operation().await? != restored;
				// one that it tracks again can have been edited meanwhile, and what stands there counts
				let own = Vec::from_iter(self.tracked_by_name(&step).await?);
				if is_saved && self.others_changed(&restored, &own).await? {
					return Err(Failure::Warned(outcome));
				}
			}
			done => done?,
		}
		self.fill_workspaces(back, alone).await;
		// jj saves once more as it begins, and the way back leads to that, or to where i am if nothing changed
		let mut newest = self.operations("@", 1 + usize::from(is_saved)).await?;
		let seen = newest.first().map_or(step.seen.clone(), |newest| newest.id.clone());
		Ok(match newest.pop() {
			// what came and went before that is a part of this step
			Some(_) if is_moved => Step { to: step.seen, seen, ..step },
			Some(restored) if restored.id != step.seen => {
				Step { to: restored.parents.into_iter().next().unwrap_or(step.seen), seen, ..step }
			}
			_ => Step { to: step.seen.clone(), ..step },
		})
	}

	/// refuses what is no longer the one thing that i clicked
	/// jj would bring back a version that was replaced, and make a merge on top of both versions of a change that has
	/// come to have two
	pub(super) async fn check_that_it_is_one(&self, target: &Target) -> Result<(), Failure> {
		if *target == Target::Current {
			return Ok(());
		}
		let found = self.ask_about(target, "if(self.hidden(), \"-\", \"+\")").await?;
		match (target, &found[..]) {
			(Target::Change(_) | Target::Commit(_), b"+") => Ok(()),
			(Target::Change(_) | Target::Commit(_), _) => Err(Failure::RewrittenSince),
			(_, b"") => Err(Failure::NameGone),
			// jj has its own words for a name that is in conflict
			_ => Ok(()),
		}
	}

	/// refuses to write over a description that nobody has seen here
	async fn check_description(&self, target: &Target, was: &str) -> Result<(), Failure> {
		let now = self.ask_about(target, "description").await?;
		if now == was.as_bytes() { Ok(()) } else { Err(Failure::DescribedSince) }
	}

	pub(super) async fn ask_about(&self, target: &Target, template: &'static str) -> Result<Vec<u8>, Failure> {
		self.ask(|folder| Self::log_of(folder, template, target.every())).await
	}

	pub(super) fn log_of(folder: &Path, template: &str, revset: String) -> Invocation {
		let log = Invocation::jj(Effect::Reads, folder, &["log", "--no-graph"]);
		log.option("--template", template).option("--revisions", revset)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Action, Moved, Target},
		crate::{
			command::{Effect, Invocation},
			jj::{HeldBack, Step},
			sandbox::Sandbox,
			vcs::{Done, Failure},
		},
		smol::channel,
		std::{
			ffi::{OsStr, OsString},
			fs,
			path::{Path, PathBuf},
			process, thread,
			time::{Duration, Instant},
		},
	};

	impl Sandbox {
		/// carries out an action of jj as another window would, which knows nothing of this one
		pub fn jj_apply(&self, folder: &Path, action: Action) -> Result<Done, Failure> {
			let (_stop, stopped) = channel::bounded(1);
			smol::block_on(self.open_jj(folder).apply(action, &stopped))
		}

		/// how many versions the change with these letters has
		fn jj_versions(&self, folder: &Path, letters: &str) -> usize {
			let commits = smol::block_on(self.open_jj(folder).history(0, 1000)).expect("a history");
			commits.iter().filter(|commit| commit.change() == Some(letters)).count()
		}
	}

	#[test]
	fn apply_test_save_at_the_same_time_makes_nothing_divergent() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("both");
		for round in 0..30 {
			fs::write(folder.join("edit"), round.to_string()).expect("a file");
			thread::scope(|threads| {
				let saves = threads.spawn(|| smol::block_on(sandbox.open_jj(&folder).reading(false)).saved);
				// every other round gives the change a description that the save could lose
				let action = match round % 2 {
					0 => Action::New(Target::Current),
					_ => {
						let change = sandbox.jj_change(&folder, "@");
						Action::Commit { change, was: String::new(), message: format!("round {round}\n") }
					}
				};
				assert_eq!(sandbox.jj_apply(&folder, action), Ok(Done::Quietly));
				let saved = saves.join().expect("an end");
				assert!(matches!(saved, Ok(_) | Err(HeldBack::Busy)), "{saved:?}");
			});
		}
		let commits = smol::block_on(sandbox.open_jj(&folder).history(0, 1000)).expect("a history");
		let divergent = commits.iter().filter(|commit| commit.revision.as_ref().is_some_and(|known| known.is_divergent()));
		assert_eq!(divergent.count(), 0);
		assert_eq!(commits.iter().filter(|commit| !commit.subject.is_empty()).count(), 15);
		// each round has its change, beside the one that is current and the first one of all
		assert_eq!(commits.len(), 32);
	}

	#[test]
	fn apply_test_waits_until_nothing_else_of_the_app_is_at_work() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("turn");
		let at_work = smol::block_on(sandbox.open_jj(&folder).git.alone()).expect("nothing else is at work");
		let states = sandbox.jj_states(&folder);
		thread::scope(|threads| {
			let new = threads.spawn(|| sandbox.jj_apply(&folder, Action::New(Target::Current)));
			thread::sleep(Duration::from_secs(1));
			assert!(!new.is_finished());
			assert_eq!(sandbox.jj_states(&folder), states);
			drop(at_work);
			assert_eq!(new.join().expect("an end"), Ok(Done::Quietly));
		});
		assert_eq!(sandbox.jj_states(&folder), states + 1);
	}

	#[test]
	fn apply_test_new_change_lands_on_the_one_it_was_asked_for() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("new");
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		fs::write(folder.join("edit"), "1").expect("a file");
		let (one, current) = (sandbox.jj_change(&folder, "subject(one)"), sandbox.jj_change(&folder, "@"));
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Change(one.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), one);
		assert!(!folder.join("edit").exists() && !folder.join("two.txt").exists());
		// what was on the disk is in the change that it was made in
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Change(current.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), current);
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		let current = sandbox.jj_change(&folder, "@");
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Current)), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), current);
	}

	#[test]
	fn apply_test_edit_of_a_change_that_a_save_wrote_anew_still_finds_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("anew");
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		sandbox.jj(&folder, &["edit", "subject(one)"]);
		let id = || sandbox.jj_id(&folder, "subject(two)");
		let (two, before) = (sandbox.jj_change(&folder, "subject(two)"), id());
		// the save takes this into the current change, and writes everything on top of it anew
		fs::write(folder.join("edit"), "1").expect("a file");
		assert_eq!(sandbox.jj_apply(&folder, Action::Edit(Target::Change(two.clone()))), Ok(Done::Quietly));
		assert_ne!(id(), before);
		assert_eq!(sandbox.jj_change(&folder, "@"), two);
		assert!(folder.join("edit").exists() && folder.join("two.txt").exists());
	}

	#[test]
	fn apply_test_divergent_change_with_an_unsaved_edit_is_refused_instead_of_brought_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("divergent");
		sandbox.jj_divergent(&folder);
		let (letters, version) = (sandbox.jj_change(&folder, "@"), sandbox.jj_id(&folder, "@"));
		assert_eq!(sandbox.jj_versions(&folder, &letters), 2);
		fs::write(folder.join("edit"), "1").expect("a file");
		// the save wrote this version anew, and the letters stand for both of them
		for target in [Target::Commit(version), Target::Change(letters.clone())] {
			for action in [Action::New(target.clone()), Action::Edit(target.clone())] {
				let words = format!("{action:?}");
				assert_eq!(sandbox.jj_apply(&folder, action), Err(Failure::RewrittenSince), "{words}");
			}
		}
		assert_eq!(sandbox.jj_versions(&folder, &letters), 2);
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		// the version as it is now is one that can be named
		let version = sandbox.jj_id(&folder, "@");
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Commit(version.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_id(&folder, "@-"), version);
	}

	impl Done {
		/// the way back that a card of it has
		pub fn back(self) -> Step {
			match self {
				Done::Made { back, .. } => back,
				other => panic!("{other:?}"),
			}
		}
	}

	impl Sandbox {
		/// what stands below a change
		pub fn jj_parents(&self, folder: &Path, revset: &str) -> Vec<String> {
			let log = ["log", "--no-graph", "--template", "parents.map(|parent| parent.commit_id()).join(\" \")"];
			let log = Invocation::jj(Effect::Reads, folder, &log).option("--revisions", revset);
			let parents = String::from_utf8(self.run(log).output).expect("text");
			parents.split(' ').map(String::from).collect()
		}

		/// two lines of work that both begin at a base, where i am on top of the first one
		pub fn jj_two_lines(&self, name: &str) -> (PathBuf, [Target; 3]) {
			let folder = self.jj_repository(name);
			for subject in ["base", "one"] {
				self.jj_commit(&folder, subject);
			}
			self.jj(&folder, &["new", "subject(base)"]);
			for subject in ["two", "three"] {
				self.jj_commit(&folder, subject);
			}
			self.jj(&folder, &["new", "subject(one)"]);
			let targets = ["subject(one)", "subject(two)", "subject(three)"];
			let targets = targets.map(|revset| Target::Change(self.jj_change(&folder, revset)));
			(folder, targets)
		}
	}

	#[test]
	fn apply_test_rebase_moves_what_was_asked_and_its_step_brings_it_back() {
		let sandbox = Sandbox::new();
		let (folder, [one, two, three]) = sandbox.jj_two_lines("rebased");
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let before = id("subject(three)");
		// everything around it goes along, and only what is on top of it
		for (moved, lowest) in [(Moved::Branch(three.clone()), "two"), (Moved::Source(three), "three")] {
			let words = format!("{moved:?}");
			let done = sandbox.jj_apply(&folder, Action::Rebase { moved, onto: one.clone() }).expect("rebased");
			assert_eq!(sandbox.jj_parents(&folder, &format!("subject({lowest})")), [id("subject(one)")], "{words}");
			assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(done.back())), Ok(Done::SteppedBack(_))), "{words}");
			assert_eq!(id("subject(three)"), before, "{words}");
		}
		let again =
			Action::Rebase { moved: Moved::Source(two), onto: Target::Change(sandbox.jj_change(&folder, "subject(base)")) };
		let states = sandbox.jj_states(&folder);
		assert_eq!(sandbox.jj_apply(&folder, again), Ok(Done::NothingChanged));
		assert_eq!(sandbox.jj_states(&folder), states);
	}

	#[test]
	fn apply_test_merge_brings_both_lines_together_and_leaves_out_an_empty_current_change() {
		let sandbox = Sandbox::new();
		let (folder, [one, _, three]) = sandbox.jj_two_lines("merged");
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		// what i have already is not merged once more
		assert_eq!(sandbox.jj_apply(&folder, Action::Merge { onto: Target::Latest, other: one }), Ok(Done::NothingChanged));
		let parents = [id("subject(one)"), id("subject(three)")];
		sandbox.jj_apply(&folder, Action::Merge { onto: Target::Latest, other: three.clone() }).expect("merged").back();
		assert_eq!(sandbox.jj_parents(&folder, "@"), parents);
		assert!(folder.join("one.txt").exists() && folder.join("three.txt").exists());
		sandbox.jj(&folder, &["new", "subject(one)"]);
		fs::write(folder.join("edit"), "1").expect("a file");
		let current = sandbox.jj_change(&folder, "@");
		sandbox.jj_apply(&folder, Action::Merge { onto: Target::Latest, other: three }).expect("merged").back();
		assert_eq!(sandbox.jj_parents(&folder, "@"), [id(&current), id("subject(three)")]);
		assert!(folder.join("edit").exists());
	}

	#[test]
	fn apply_test_copies_leave_a_merge_whole_and_a_change_on_top_needs_none() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let parents = |revset: &str| sandbox.jj_parents(&folder, revset).len();
		for name in ["one", "two"] {
			sandbox.jj(&folder, &["new", "main", "--message", name]);
			fs::write(folder.join(name), "1\n").expect("written");
		}
		sandbox.jj(&folder, &["new", "subject(one)", "subject(two)", "--message=merge"]);
		let (one, merge) = (sandbox.jj_change(&folder, "subject(one)"), sandbox.jj_change(&folder, "@"));
		let one = Target::Change(one);
		for copies in [Action::Revert(one.clone()), Action::Duplicate { target: one, onto: Target::Current }] {
			let Ok(Done::Made { note, .. }) = sandbox.jj_apply(&folder, copies) else { panic!("no step") };
			assert_eq!(note, " on top of your merge");
			assert_eq!((sandbox.jj_change(&folder, "@"), parents("@")), (merge.clone(), 2));
		}
		// the newest copy is on top of everything else
		let top = Target::Change(sandbox.jj_change(&folder, "latest(heads(all()))"));
		let Ok(Done::Made { note, .. }) =
			sandbox.jj_apply(&folder, Action::Merge { onto: Target::Latest, other: top.clone() })
		else {
			panic!("no step")
		};
		assert_eq!(note, ", which was on top already");
		assert_eq!(parents("@"), 1);
		let Target::Change(top) = top else { unreachable!() };
		assert_eq!(sandbox.jj_change(&folder, "@-"), top);
	}

	#[test]
	fn apply_test_abandon_names_the_bookmarks_that_go_along_and_its_step_brings_all_of_it_back() {
		let sandbox = Sandbox::new();
		let (folder, [one, two, _]) = sandbox.jj_two_lines("abandoned");
		sandbox.jj(&folder, &["bookmark", "create", "alone", "--revision", "subject(two)"]);
		let id = || sandbox.jj_id(&folder, "subject(two)");
		let before = id();
		let done = sandbox.jj_apply(&folder, Action::Abandon(two.clone())).expect("abandoned");
		let Done::Made { back, note } = done else { panic!("{done:?}") };
		assert_eq!(note, " and its bookmark alone");
		let commits = smol::block_on(sandbox.open_jj(&folder).history(0, 1000)).expect("a history");
		assert!(!commits.iter().any(|commit| commit.subject == "two"));
		sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
		assert_eq!((id(), sandbox.jj_id(&folder, "alone")), (before.clone(), before));
		sandbox.jj(&folder, &["bookmark", "create", "beside", "--revision", "subject(two)"]);
		// jj refuses to write the same commit twice, which the same change within one second would be
		thread::sleep(Duration::from_secs(1));
		let done = sandbox.jj_apply(&folder, Action::Abandon(two)).expect("abandoned");
		assert!(matches!(&done, Done::Made { note, .. } if note == " and its bookmarks alone, beside"), "{done:?}");
		let done = sandbox.jj_apply(&folder, Action::Abandon(one)).expect("abandoned");
		assert!(matches!(&done, Done::Made { note, .. } if note.is_empty()), "{done:?}");
	}

	#[test]
	fn apply_test_abandon_of_the_current_change_with_an_unsaved_edit_can_be_undone_with_the_edit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("edited");
		let edit = folder.join("edit");
		fs::write(&edit, "1").expect("a file");
		let back = sandbox.jj_apply(&folder, Action::Abandon(Target::Current)).expect("abandoned").back();
		assert!(!edit.exists());
		sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
		assert_eq!(fs::read_to_string(&edit).expect("the file"), "1");
	}

	#[test]
	fn apply_test_revert_and_copy_stand_below_the_current_change_and_keep_its_edits() {
		let sandbox = Sandbox::new();
		let (folder, [one, two, _]) = sandbox.jj_two_lines("below");
		fs::write(folder.join("edit"), "1").expect("a file");
		let current = sandbox.jj_change(&folder, "@");
		sandbox.jj_apply(&folder, Action::Revert(one.clone())).expect("reverted").back();
		assert_eq!(sandbox.jj_change(&folder, "@"), current);
		assert!(!folder.join("one.txt").exists() && folder.join("edit").exists());
		let copy = |onto| Action::Duplicate { target: two.clone(), onto };
		sandbox.jj_apply(&folder, copy(Target::Current)).expect("a copy").back();
		assert_eq!(sandbox.jj_change(&folder, "@"), current);
		assert!(folder.join("two.txt").exists() && folder.join("edit").exists());
		// one on top of another change leaves my files alone
		sandbox.jj_apply(&folder, copy(one)).expect("a copy").back();
		let copies = sandbox.jj_id(&folder, "children(subject(one)) & subject(two)");
		assert_eq!(copies.len(), sandbox.jj_id(&folder, "@").len());
	}

	#[test]
	fn apply_test_bookmarks_and_tags_are_found_by_their_names_and_by_nothing_else() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "mine");
		let mine = sandbox.jj_id(&folder, "@-");
		for command in [&["bookmark", "create", "to*", "--revision", "@-"][..], &["tag", "set", "v1", "--revision", "@-"]] {
			sandbox.jj(&folder, command);
		}
		let new = |target| sandbox.jj_apply(&folder, Action::New(target)).map(|_| sandbox.jj_id(&folder, "@-"));
		let named = |full: &str| Target::named(OsStr::new(full), &sandbox.jj_references(&folder)).expect("a target");
		assert_eq!(new(named("refs/heads/to*")), Ok(mine.clone()));
		assert_eq!(new(named("refs/tags/v1")), Ok(mine));
		let topic = Target::RemoteBookmark { remote: OsString::from("origin"), name: OsString::from("topic") };
		assert_eq!(named("refs/remotes/origin/topic"), topic);
		assert_eq!(new(topic), Ok(sandbox.jj_id(&folder, "topic@origin")));
		for gone in [Target::Bookmark(OsString::from("t")), Target::Tag(OsString::from("v"))] {
			assert_eq!(new(gone), Err(Failure::NameGone));
		}
	}

	#[test]
	fn apply_test_pushed_bookmark_still_leads_to_its_commit_after_that_was_amended_here() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "mine");
		sandbox.jj(&folder, &["bookmark", "create", "pushed", "--revision", "@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark", "pushed"]);
		let there = sandbox.jj_id(&folder, "pushed@origin");
		sandbox.jj(&folder, &["describe", "@-", "--message", "amended"]);
		assert_ne!(sandbox.jj_id(&folder, "pushed"), there);
		let target = Target::RemoteBookmark { remote: OsString::from("origin"), name: OsString::from("pushed") };
		assert_eq!(sandbox.jj_apply(&folder, Action::New(target)), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_id(&folder, "@-"), there);
	}

	#[test]
	fn apply_test_bookmark_in_conflict_is_refused_in_the_words_of_jj() {
		let sandbox = Sandbox::new();
		let (folder, [one, ..]) = sandbox.jj_two_lines("two places");
		sandbox.jj(&folder, &["bookmark", "create", "torn", "--revision", "subject(one)"]);
		sandbox.jj(&folder, &["bookmark", "set", "torn", "--revision", "subject(three)", "--allow-backwards"]);
		sandbox.jj(
			&folder,
			&["--at-operation=@-", "bookmark", "set", "torn", "--revision", "subject(two)", "--allow-backwards"],
		);
		let torn = Target::Bookmark(OsString::from("torn"));
		let rebase = Action::Rebase { moved: Moved::Source(one), onto: torn };
		let refused = sandbox.jj_apply(&folder, rebase).expect_err("it stands at two changes");
		assert!(refused.is_from_tool() && refused.to_string().contains("more than"), "{refused}");
	}

	#[test]
	fn apply_test_immutable_change_is_refused_in_the_words_of_jj() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let (trunk, current) = (sandbox.jj_change(&folder, "trunk()"), sandbox.jj_id(&folder, "@"));
		let refused = sandbox.jj_apply(&folder, Action::Edit(Target::Change(trunk.clone()))).expect_err("it is locked");
		assert!(refused.is_from_tool(), "{refused:?}");
		assert!(refused.to_string().contains("is immutable"), "{refused}");
		assert_eq!(sandbox.jj_id(&folder, "@"), current);
		// one on top of it is what jj offers instead
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Change(trunk.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), trunk);
	}

	impl Sandbox {
		fn jj_description(&self, folder: &Path, revset: &str) -> String {
			let asked = Invocation::jj(Effect::Reads, folder, &["log", "--no-graph", "--template=description"]);
			String::from_utf8(self.run(asked.option("--revisions", revset)).output).expect("a text")
		}

		/// gives a change a description as the fields do, which know the one that it has
		fn jj_describe(&self, folder: &Path, letters: &str, was: &str, message: &str) -> Result<Done, Failure> {
			let target = Target::Change(String::from(letters));
			let (was, message) = (String::from(was), String::from(message));
			self.jj_apply(folder, Action::Describe { target, was, message })
		}
	}

	#[test]
	fn describe_test_text_with_a_dash_a_hash_and_jj_in_front_arrives_as_typed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("typed");
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		let one = sandbox.jj_change(&folder, "subject(one)");
		let mut was = String::from("one\n");
		// what comes before is no part of it, and no line counts as a comment or as a word for jj
		for message in
			["--help\n", "-m\n\n# hash\n", "JJ: one\nJJ: two\n", "\"$(rm)\" \u{e9} \u{1f600}\n\n\n\nlast  \n", ""]
		{
			assert_eq!(sandbox.jj_describe(&folder, &one, &was, message), Ok(Done::Quietly), "{message:?}");
			assert_eq!(sandbox.jj_description(&folder, &one), message);
			was = String::from(message);
		}
		// it keeps its place, and what is on top comes along
		assert_eq!(sandbox.jj_change(&folder, "subject(two)-"), one);
		assert_eq!(sandbox.jj_change(&folder, "@--"), one);
	}

	#[test]
	fn describe_test_description_of_terminal_is_not_written_over() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("seen");
		sandbox.jj_commit(&folder, "one");
		let (one, current) = (sandbox.jj_change(&folder, "@-"), sandbox.jj_change(&folder, "@"));
		sandbox.jj(&folder, &["describe", "@-", "--message=from terminal"]);
		sandbox.jj(&folder, &["describe", "--message=here as well"]);
		let states = sandbox.jj_states(&folder);
		assert_eq!(sandbox.jj_describe(&folder, &one, "one\n", "mine\n"), Err(Failure::DescribedSince));
		let commit = Action::Commit { change: current, was: String::new(), message: String::from("mine\n") };
		assert_eq!(sandbox.jj_apply(&folder, commit), Err(Failure::DescribedSince));
		assert_eq!(sandbox.jj_description(&folder, "@-"), "from terminal\n");
		assert_eq!(sandbox.jj_description(&folder, "@"), "here as well\n");
		assert_eq!(sandbox.jj_states(&folder), states);
	}

	#[test]
	fn commit_test_text_never_goes_into_a_change_that_terminal_made_current() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("moved");
		let change = sandbox.jj_change(&folder, "@");
		sandbox.jj(&folder, &["new"]);
		let (now, states) = (sandbox.jj_change(&folder, "@"), sandbox.jj_states(&folder));
		let commit = Action::Commit { change, was: String::new(), message: String::from("mine\n") };
		assert_eq!(sandbox.jj_apply(&folder, commit), Err(Failure::NotCurrentAnymore));
		assert_eq!((sandbox.jj_change(&folder, "@"), sandbox.jj_states(&folder)), (now, states));
		assert_eq!(sandbox.jj_description(&folder, "@"), "");
	}

	#[test]
	fn commit_test_unsaved_edit_goes_into_the_change_that_gets_the_text() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("edit");
		let change = sandbox.jj_change(&folder, "@");
		fs::write(folder.join("edit"), "1").expect("a file");
		let states = sandbox.jj_states(&folder);
		let commit = Action::Commit { change: change.clone(), was: String::new(), message: String::from("mine\n\nbody\n") };
		assert_eq!(sandbox.jj_apply(&folder, commit), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), change);
		assert_eq!(sandbox.jj_description(&folder, "@-"), "mine\n\nbody\n");
		let (within, asked) = (folder.join("edit"), ["file", "show", "--revision=@-", "edit"]);
		assert!(within.exists());
		assert_eq!(sandbox.jj(&folder, &asked).output, b"1");
		// the save and one more, so that one undo takes all of it back
		assert_eq!(sandbox.jj_states(&folder), states + 2);
	}

	#[test]
	fn describe_test_immutable_change_is_refused_in_the_words_of_jj() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let (trunk, was) = (sandbox.jj_change(&folder, "trunk()"), sandbox.jj_description(&folder, "trunk()"));
		let refused = sandbox.jj_describe(&folder, &trunk, &was, "mine\n").expect_err("it is locked");
		assert!(refused.to_string().contains("is immutable"), "{refused}");
		assert_eq!(sandbox.jj_description(&folder, "trunk()"), was);
	}

	#[test]
	fn apply_test_nothing_runs_while_another_jj_waits_in_an_editor() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("waits");
		sandbox.jj_commit(&folder, "one");
		let one = sandbox.jj_change(&folder, "@-");
		let mut terminal = sandbox.jj_in_terminal(&folder);
		let states = sandbox.jj_states(&folder);
		for action in [Action::New(Target::Current), Action::Edit(Target::Change(one.clone()))] {
			let refused = sandbox.jj_apply(&folder, action);
			let Err(Failure::HeldBack(reason)) = refused else { panic!("it ran: {refused:?}") };
			assert!(matches!(*reason, HeldBack::OtherJj(_)), "{reason:?}");
		}
		assert_eq!(sandbox.jj_states(&folder), states);
		fs::write(sandbox.root().join("may end"), "").expect("a file");
		assert!(terminal.wait().expect("an end").success());
		assert_eq!(sandbox.jj_apply(&folder, Action::Edit(Target::Change(one))), Ok(Done::Quietly));
	}

	#[test]
	fn apply_test_stale_working_copy_stops_it_like_a_save() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj(&folder, &["workspace", "add", "../second"]);
		let second = sandbox.root().join("second");
		fs::write(second.join("edit"), "1").expect("a file");
		sandbox.jj(&second, &["status"]);
		sandbox.jj(&folder, &["abandon", "second@"]);
		let refused = sandbox.jj_apply(&second, Action::New(Target::Current)).expect_err("it is stale");
		assert_eq!(refused, Failure::from(HeldBack::Stale));
		assert_eq!(refused.to_string(), HeldBack::Stale.to_string());
	}

	impl Sandbox {
		/// what the undo button names, after the save that every refresh makes
		pub fn jj_step(&self, folder: &Path) -> Step {
			smol::block_on(self.open_jj(folder).reading(false)).undoable.step.expect("something to take back")
		}
	}

	#[test]
	fn apply_test_edit_since_the_look_undoes_nothing_and_is_saved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("looked");
		sandbox.jj_commit(&folder, "one");
		let (looked, current) = (sandbox.jj_step(&folder), sandbox.jj_change(&folder, "@"));
		fs::write(folder.join("edit"), "1").expect("a file");
		let states = sandbox.jj_states(&folder);
		assert_eq!(sandbox.jj_apply(&folder, Action::Undo(looked.clone())), Err(Failure::NotTheLastAction));
		assert_eq!((sandbox.jj_states(&folder), sandbox.jj_change(&folder, "@")), (states + 1, current));
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		// what goes now is the edit, and the commit only with the next one
		let step = sandbox.jj_step(&folder);
		assert_eq!(step.title, "File edits");
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(step)), Ok(Done::SteppedBack(_))));
		assert!(!folder.join("edit").exists() && folder.join("one.txt").exists());
		assert_eq!(sandbox.jj_step(&folder).title, looked.title);
	}

	#[test]
	fn apply_test_undo_of_250_saves_is_one_operation() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("saves");
		sandbox.jj_commit(&folder, "one");
		for round in 0..250 {
			fs::write(folder.join("edit"), round.to_string()).expect("a file");
			sandbox.jj(&folder, &["util", "snapshot"]);
		}
		let (step, states) = (sandbox.jj_step(&folder), sandbox.jj_states(&folder));
		assert_eq!(step.title, "File edits");
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(step)), Ok(Done::SteppedBack(_))));
		assert!(!folder.join("edit").exists() && folder.join("one.txt").exists());
		assert_eq!(sandbox.jj_states(&folder), states + 1);
	}

	#[test]
	fn apply_test_card_of_an_undo_brings_the_files_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("card");
		sandbox.jj_commit(&folder, "one");
		fs::write(folder.join("edit"), "1").expect("a file");
		let step = sandbox.jj_step(&folder);
		let Ok(Done::SteppedBack(back)) = sandbox.jj_apply(&folder, Action::Undo(step)) else { panic!("not undone") };
		assert!(!folder.join("edit").exists());
		let Ok(Done::SteppedForward(again)) = sandbox.jj_apply(&folder, Action::Redo(back.clone())) else {
			panic!("not redone")
		};
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		// the button names the edit again, and the card takes the same one back
		assert_eq!(sandbox.jj_step(&folder).title, "File edits");
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(again)), Ok(Done::SteppedBack(_))));
		assert!(!folder.join("edit").exists());
		// a card that was overtaken does nothing
		assert_eq!(sandbox.jj_apply(&folder, Action::Redo(back)), Err(Failure::NotTheLastAction));
	}

	#[test]
	fn apply_test_undo_gets_past_a_remote_that_stays_in_the_config_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("remote");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["git", "remote", "add", "origin", "../nowhere"]);
		let mut said = Vec::new();
		while let Some(step) = smol::block_on(sandbox.open_jj(&folder).reading(false)).undoable.step {
			assert!(said.len() < 10, "it goes round in circles: {said:?}");
			said.push(sandbox.jj_apply(&folder, Action::Undo(step)).expect("undone").to_string());
		}
		let remote = "Undone in jj: Add git remote origin. The remotes in Git's config are still the same";
		assert_eq!(said[..2], [remote, "Undone: Import git refs"]);
		assert!(said[2].starts_with("Undone: Commit "), "{said:?}");
		assert_eq!(said[3..], ["Undone: File edits"]);
		assert!(!folder.join("one.txt").exists());
	}

	#[test]
	fn apply_test_file_written_while_an_undo_runs_comes_back_with_its_card() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("late");
		sandbox.jj_commit(&folder, "one");
		fs::write(folder.join("edit"), "1").expect("a file");
		let step = sandbox.jj_step(&folder);
		let (jj, late) = (sandbox.runner().jj(), folder.join("late"));
		let script =
			format!("case \"$*\" in *restore*) echo 1 > '{}' ;; esac\nexec '{}' \"$@\"", late.display(), jj.display());
		sandbox.runner().use_jj(sandbox.program_at("program/jj", &script));
		let done = sandbox.jj_apply(&folder, Action::Undo(step));
		sandbox.runner().use_jj(jj);
		let Ok(Done::SteppedBack(back)) = done else { panic!("not undone: {done:?}") };
		assert!(!late.exists() && !folder.join("edit").exists());
		assert!(matches!(sandbox.jj_apply(&folder, Action::Redo(back)), Ok(Done::SteppedForward(_))));
		assert!(late.exists() && folder.join("edit").exists());
	}

	#[test]
	fn apply_test_undo_goes_past_a_push_and_leaves_what_is_known_of_the_remote() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let main = sandbox.jj_id(&folder, "main");
		sandbox.jj_commit(&folder, "pushed");
		sandbox.jj(&folder, &["bookmark", "set", "main", "--revision=@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=main"]);
		let pushed = sandbox.jj_id(&folder, "main@origin");
		// the remote has it, so what goes back is the bookmark here
		let done = sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		assert!(done.to_string().starts_with("Undone: Point bookmark main to commit "), "{done}");
		assert_eq!((sandbox.jj_id(&folder, "main"), sandbox.jj_id(&folder, "main@origin")), (main, pushed.clone()));
		let Done::SteppedBack(back) = done else { panic!("{done:?}") };
		sandbox.jj_apply(&folder, Action::Redo(back)).expect("done again");
		assert_eq!((sandbox.jj_id(&folder, "main"), sandbox.jj_id(&folder, "main@origin")), (pushed.clone(), pushed));
	}

	#[test]
	fn apply_test_bookmark_whose_deletion_was_pushed_is_still_there_after_an_undo_and_a_fetch() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "work");
		sandbox.jj(&folder, &["bookmark", "create", "work", "--revision=@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=work"]);
		let work = sandbox.jj_id(&folder, "work");
		sandbox.jj(&folder, &["new", "main"]);
		sandbox.jj(&folder, &["bookmark", "delete", "work"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=work"]);
		let done = sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		assert_eq!(done.to_string(), "Undone: Delete bookmark work");
		// jj would take the bookmark for one that somebody deleted on the remote, and its commits with it
		sandbox.jj(&folder, &["git", "fetch"]);
		assert_eq!(sandbox.jj_id(&folder, "work"), work);
		sandbox.jj(&folder, &["git", "push", "--bookmark=work"]);
		assert_eq!(sandbox.on_remote("work"), work);
	}

	#[test]
	fn apply_test_no_undo_on_the_far_side_of_a_pushed_deletion_has_a_fetch_take_the_commits() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "work");
		// jj's own words for its deletion say "remote" as well
		sandbox.jj(&folder, &["bookmark", "create", "remote-work", "--revision=@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=remote-work"]);
		let work = sandbox.jj_id(&folder, "remote-work");
		sandbox.jj(&folder, &["new", "main"]);
		sandbox.jj(&folder, &["bookmark", "untrack", "main", "--remote=origin"]);
		sandbox.jj(&folder, &["bookmark", "delete", "remote-work"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=remote-work"]);
		// what is tracked stays as it is below a push, so that the button goes on to what is under it
		for title in ["Delete bookmark remote-work", "New empty commit"] {
			let step = sandbox.jj_step(&folder);
			assert!(step.title == title && step.keeps_remotes, "{step:?}");
			sandbox.jj_apply(&folder, Action::Undo(step)).expect("undone");
		}
		sandbox.jj(&folder, &["git", "fetch"]);
		assert_eq!(sandbox.jj_id(&folder, "remote-work"), work);
	}

	#[test]
	fn apply_test_undo_of_a_forgotten_bookmark_has_it_tracked_again() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let before = sandbox.jj_references(&folder);
		sandbox.jj(&folder, &["bookmark", "forget", "main"]);
		sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		let after = sandbox.jj_references(&folder);
		assert_eq!((after.branches, after.remote_branches), (before.branches, before.remote_branches));
	}

	#[test]
	fn apply_test_undo_of_a_push_that_made_its_bookmark_takes_that_back_and_says_what_stays() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "pushed");
		// one that jj names itself goes the same way, whatever way it was typed
		sandbox.jj(&folder, &["git", "push", "-c@-"]);
		assert!(sandbox.jj_step(&folder).title.starts_with("Push bookmark push-"));
		sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		sandbox.jj(&folder, &["git", "push", "--named=fresh=@-"]);
		let done = sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		assert_eq!(done.to_string(), "Undone in jj: Push bookmark fresh to git remote origin. The remote still has it");
		let references = sandbox.jj_references(&folder);
		assert!(!references.branches.iter().any(|bookmark| bookmark.name == "fresh"));
		assert!(!references.remote_branches.iter().any(|bookmark| bookmark.name == "origin/fresh"));
		assert!(!sandbox.on_remote("fresh").is_empty());
	}

	impl Sandbox {
		/// a sandbox whose git goes its own way for a fetch, with a clone of jj in it
		fn with_fetch(script: &str) -> (Self, PathBuf, PathBuf) {
			let sandbox = Self::with_program(&format!("case \"$*\" in *fetch*) {script};; esac\nexec git \"$@\""));
			let (folder, elsewhere) = sandbox.jj_clone();
			(sandbox, folder, elsewhere)
		}

		fn jj_fetch(&self, folder: &Path, remotes: &[&str]) -> Result<Done, Failure> {
			self.jj_apply(folder, Action::Fetch(remotes.iter().map(OsString::from).collect()))
		}
	}

	#[test]
	fn fetch_test_bookmark_moves_along_and_each_remote_is_an_operation() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		let (before, states) = (sandbox.jj_id(&folder, "main"), sandbox.jj_states(&folder));
		assert_eq!(sandbox.jj_fetch(&folder, &["origin"]), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_id(&folder, "main-"), before);
		assert_eq!(sandbox.jj_id(&folder, "main"), sandbox.jj_id(&folder, "main@origin"));
		assert_eq!(sandbox.jj_states(&folder), states + 1);
		// with nothing new there is nothing to undo
		assert_eq!(sandbox.jj_fetch(&folder, &["origin"]), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_states(&folder), states + 1);
	}

	#[test]
	fn fetch_test_remote_that_is_gone_keeps_no_other_one_from_being_fetched() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj(&folder, &["git", "remote", "add", "gone", "../gone.git"]);
		sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		let before = sandbox.jj_id(&folder, "main");
		let refused = sandbox.jj_fetch(&folder, &["gone", "origin"]).expect_err("one is gone");
		assert!(refused.is_from_tool() && refused.to_string().contains("gone.git"), "{refused}");
		assert_eq!(sandbox.jj_id(&folder, "main-"), before);
	}

	#[test]
	fn fetch_test_name_that_is_a_pattern_means_only_itself() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		for name in ["*", "~origin", "a:b"] {
			let refused = sandbox.jj_fetch(&folder, &[name]).expect_err("no remote has that name");
			assert!(refused.is_from_tool(), "{refused:?}");
		}
	}

	#[test]
	fn fetch_test_stop_ends_jj_and_its_git_and_leaves_no_lock() {
		let hangs = "[ ! -e ../hangs ] || { echo $$ > ../pid; exec sleep 600; }";
		let (sandbox, folder, elsewhere) = Sandbox::with_fetch(hangs);
		sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		let (hangs, pid) = (sandbox.root().join("hangs"), sandbox.root().join("pid"));
		fs::write(&hangs, "").expect("a file");
		let (before, states) = (sandbox.jj_id(&folder, "main"), sandbox.jj_states(&folder));
		let (stop, stopped) = channel::bounded(1);
		let repository = sandbox.open_jj(&folder);
		thread::scope(|threads| {
			let fetch = Action::Fetch(vec![OsString::from("origin"), OsString::from("never")]);
			let fetching = threads.spawn(|| smol::block_on(repository.apply(fetch, &stopped)));
			let began = Instant::now();
			while !fs::read_to_string(&pid).is_ok_and(|pid| pid.ends_with('\n')) {
				assert!(began.elapsed() < Duration::from_secs(120), "never fetched");
				thread::sleep(Duration::from_millis(20));
			}
			stop.try_send(()).expect("room for one");
			// the one behind it, which there is none of, is not asked anymore
			assert_eq!(fetching.join().expect("an end"), Err(Failure::Stopped));
		});
		let pid = fs::read_to_string(&pid).expect("a number");
		let asked = process::Command::new("/bin/ps").args(["-p", pid.trim()]).output().expect("the list");
		assert!(!asked.status.success(), "{}", String::from_utf8_lossy(&asked.stdout));
		fs::remove_file(&hangs).expect("removed");
		assert_eq!((sandbox.jj_id(&folder, "main"), sandbox.jj_states(&folder)), (before.clone(), states));
		assert_eq!(sandbox.jj_fetch(&folder, &["origin"]), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_id(&folder, "main-"), before);
	}

	#[test]
	fn fetch_test_git_that_i_chose_is_the_one_that_runs() {
		let (sandbox, folder, _) = Sandbox::with_fetch("echo mine >> ../ran");
		let ran = sandbox.root().join("ran");
		// the clone was made by jj alone, which knows nothing of my choice
		assert!(!ran.exists());
		assert_eq!(sandbox.jj_fetch(&folder, &["origin"]), Ok(Done::Quietly));
		assert_eq!(fs::read_to_string(ran).expect("it ran"), "mine\n");
	}

	#[test]
	fn fetch_test_login_that_would_ask_fails_with_the_words_of_git() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let address = Sandbox::asks_for_a_login();
		sandbox.git(&folder, &["config", "remote.origin.url", format!("http://{address}/repository").leak()]);
		let refused = sandbox.jj_fetch(&folder, &["origin"]).expect_err("nobody can answer");
		assert!(refused.is_from_tool() && refused.to_string().contains("could not read Username"), "{refused}");
	}

	#[test]
	fn track_test_large_file_is_in_the_change_afterwards_and_every_other_one_stays_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("large");
		sandbox.jj(&folder, &["config", "set", "--repo", "snapshot.max-new-file-size", "10"]);
		let names = ["a*", "a\"b", "ab"];
		for name in names {
			fs::write(folder.join(name), "12345678901").expect("a file");
		}
		let repository = sandbox.open_jj(&folder);
		let left_out = || {
			let saved = smol::block_on(repository.reading(false)).saved.expect("saved");
			saved.left_out.into_iter().map(|file| file.path).collect::<Vec<_>>()
		};
		assert_eq!(left_out().len(), 3);
		let (_stop, stopped) = channel::bounded(1);
		for (place, name) in names.into_iter().enumerate() {
			let track = Action::Track(PathBuf::from(name));
			assert_eq!(smol::block_on(repository.apply(track, &stopped)), Ok(Done::Quietly));
			assert_eq!(left_out(), names[place + 1..].iter().map(PathBuf::from).collect::<Vec<_>>());
			// also where nothing is saved without a click, which shows what the last save found
			sandbox.runner().save_when_asked(true);
			assert_eq!(left_out().len(), 2 - place);
			sandbox.runner().save_when_asked(false);
		}
		// from then on an edit of it is saved like every other
		fs::write(folder.join("ab"), "123456789012").expect("a file");
		assert_eq!(left_out(), [""; 0].map(PathBuf::from));
	}

	#[test]
	fn abandon_older_test_row_itself_can_still_be_undone_and_nothing_goes_past_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("older");
		for name in ["one", "two", "three"] {
			sandbox.jj_commit(&folder, name);
		}
		let repository = sandbox.open_jj(&folder);
		let past = || smol::block_on(repository.past(200)).expect("a log").0;
		let before = past();
		let second = before.iter().filter(|past| past.title.starts_with("Commit")).nth(1).expect("a second one");
		let (row, step) = (second.title.clone(), second.step.clone().expect("a step"));
		assert_eq!(sandbox.jj_apply(&folder, Action::AbandonOlder(step.to)), Ok(Done::Quietly));
		let after = past();
		assert!(after.len() < before.len());
		let known = after.iter().position(|past| past.title == row).expect("the row is there");
		assert!(after[known].step.is_some() && after[known + 1..].iter().all(|past| past.step.is_none()), "{after:?}");
		// one undo after the other ends before what is gone
		let step = after[known].step.clone().expect("a step");
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(step)), Ok(Done::SteppedBack(_))));
		assert_eq!(smol::block_on(repository.reading(false)).undoable.step, None);
		let files = ["one.txt", "two.txt", "three.txt"].map(|name| folder.join(name).exists());
		assert_eq!(files, [true, true, false]);
	}
}
