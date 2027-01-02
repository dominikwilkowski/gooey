use {
	super::{Failure, Place, References, Tool},
	crate::{
		activities::Stops,
		git::{self, News},
		jj::{self, Step},
		undo::Entry,
	},
	std::{
		ffi::OsString,
		fmt::{self, Display, Formatter},
		path::PathBuf,
	},
};

/// one change of a repository that the app makes, with the tool that only one of them belongs to
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
	Git(git::Action),
	Jj(jj::Action),
}

impl From<git::Action> for Action {
	fn from(action: git::Action) -> Self {
		Self::Git(action)
	}
}

impl From<jj::Action> for Action {
	fn from(action: jj::Action) -> Self {
		Self::Jj(action)
	}
}

impl Action {
	/// the action of git, where it is one
	pub fn git(&self) -> Option<&git::Action> {
		match self {
			Self::Git(action) => Some(action),
			Self::Jj(_) => None,
		}
	}

	pub fn tool(&self) -> Tool {
		match self {
			Self::Git(_) => Tool::Git,
			Self::Jj(_) => Tool::Jj,
		}
	}

	/// a change in words, as far as it can be told before the tool is asked
	pub fn described(&self, references: &References, undoing: &str) -> Described {
		match self {
			Self::Git(action) => action.described(references, undoing),
			Self::Jj(action) => action.described(),
		}
	}

	/// what it can bring with it
	pub fn consequences(&self) -> Consequences {
		match self {
			Self::Git(action) => action.consequences(),
			Self::Jj(action) => action.consequences(),
		}
	}
}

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
	/// how it ends once it runs and i call it off, while one that still waits never begins then
	pub stops: Stops,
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
	/// a step of jj was taken back, with the one that leads forward again
	SteppedBack(Step),
	/// an undo of jj was taken back, with the step that is there again
	SteppedForward(Step),
	/// something that jj did, with the step that takes it back and what else went with it
	Made {
		back: Step,
		note: String,
	},
	/// jj had nothing to do
	NothingChanged,
	/// git did it and had something to say about it, as when an abort leaves a commit of mine where it is
	GitSays(String),
}

/// what an undo has to take back
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Undoable {
	/// the numbers of the actions, the newest first, which only git has
	pub entries: Vec<u64>,
	/// the newest one in the words of the undo menu, which are empty where it can't be read, and nothing where there
	/// is none to take back
	pub title: Option<String>,
	/// the state that it goes back to, which only jj has
	pub step: Option<Step>,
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
			| Self::Updated(_)
			| Self::Made { .. } => Ok(()),
			Self::Widened => formatter
				.write_str("Also staged the newline added to the old last line. The lines after it can't be staged without it"),
			Self::Found(news) => news.fmt(formatter),
			Self::Pruned(_) => formatter.write_str("Pruned what's gone on the remote"),
			Self::Stashed(_) => formatter.write_str("Stashed"),
			Self::NothingStashed => formatter.write_str("Nothing to stash"),
			Self::NothingChanged => formatter.write_str("Nothing changed"),
			Self::AppliedWithConflicts { files, left, skipped, .. } => {
				formatter.write_str(
					"Applied, but some changes conflict. The files in conflict have both versions, and the stash stays in the list",
				)?;
				if !left.is_empty() {
					write!(formatter, ". Git didn't restore {} because something's already there", Failure::named(left))?;
				}
				if !skipped.is_empty() {
					write!(formatter, ". Git also skipped {}", Failure::named(skipped))?;
				}
				match &files[..] {
					[] => Ok(()),
					files => write!(formatter, ". Git overwrote {}. Undo brings the old content back", Failure::listed(files)),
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
				Failure::listed(files),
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
				match next.title.as_deref() {
					None | Some("") => Ok(()),
					Some(next) => write!(formatter, ". Undo now takes back \u{201c}{next}\u{201d}"),
				}
			}
			Self::NothingToUndo => formatter.write_str("Nothing to undo"),
			Self::SteppedBack(step) => match step.leaves {
				Some(still_there) => write!(formatter, "Undone in jj: {}. {still_there}", step.title),
				None => write!(formatter, "Undone: {}", step.title),
			},
			Self::SteppedForward(step) => write!(formatter, "Redone: {}", step.title),
		}
	}
}
