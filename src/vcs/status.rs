use {
	super::Commit,
	std::{
		ffi::OsString,
		fmt::{self, Display, Formatter},
		path::{Path, PathBuf},
	},
};

/// how one side of a file, staged or not staged, differs from what it is compared with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
	Modified,
	TypeChanged,
	Added,
	Deleted,
	Renamed,
	Copied,
}

/// why git could not merge a file by itself
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
	BothModified,
	BothAdded,
	BothDeleted,
	AddedByUs,
	AddedByThem,
	DeletedByUs,
	DeletedByThem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
	Changed {
		staged: Option<Change>,
		unstaged: Option<Change>,
	},
	Conflicted(Conflict),
	Untracked,
	/// a file of the current change of jj, which has nothing like an index
	/// nothing changed in one that is in conflict just as it is in the parent
	InChange {
		change: Option<Change>,
		is_conflicted: bool,
	},
}

impl FileState {
	/// what a file has whose conflict was solved with what the commit holds, which git has nothing to say about
	pub const UNCHANGED: Self = Self::Changed { staged: None, unstaged: None };

	/// whether the index holds a change of the file that the next commit would take
	pub fn has_staged(self) -> bool {
		matches!(self, Self::Changed { staged: Some(_), .. })
	}

	/// whether the file can be staged without saying more than that: a file in conflict is left out,
	/// because staging it tells git that the conflict is solved
	pub fn has_unstaged(self) -> bool {
		matches!(self, Self::Untracked | Self::Changed { unstaged: Some(_), .. })
	}

	/// whether the commit that is checked out has no such file, also where only the name is staged so far
	/// a new name that is staged is told by where the file came from, and the sides of a conflict have commits of it
	pub fn is_new(self) -> bool {
		matches!(
			self,
			Self::Untracked
				| Self::Changed { staged: Some(Change::Added | Change::Copied), .. }
				| Self::Changed { staged: None, unstaged: Some(Change::Added | Change::Copied | Change::Renamed) }
				| Self::InChange { change: Some(Change::Added | Change::Copied | Change::Renamed), .. }
		)
	}

	/// whether the next commit takes the file as it is in the folder, which is when its box is ticked
	pub fn is_staged_whole(self) -> bool {
		self.has_staged() && !self.has_unstaged()
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
	pub path: PathBuf,
	/// where a renamed or copied file came from
	pub original: Option<PathBuf>,
	pub state: FileState,
	/// whether a repository of its own stands there, or stood there, whose files are not files of this one
	pub submodule: bool,
	/// whether git found no file on the disk, which for one in conflict its state doesn't say
	pub is_gone: bool,
}

impl FileStatus {
	/// what lists of files are sorted by: the name, whatever the case
	pub fn by_name(path: &Path) -> String {
		path.to_string_lossy().to_lowercase()
	}

	/// the names under which the staged change of the file is in the index, or its change in the one of jj: a renamed file has two of them,
	/// while the source of a copy is a file of its own with changes of its own
	pub fn staged_names(&self) -> impl Iterator<Item = &PathBuf> {
		let renamed = matches!(
			self.state,
			FileState::Changed { staged: Some(Change::Renamed), .. }
				| FileState::InChange { change: Some(Change::Renamed), .. }
		);
		self.original.iter().filter(move |_| renamed).chain([&self.path])
	}

	/// the name under which the commits have the file, which is still the old one while a new name is only
	/// staged, so that is where its history is
	pub fn committed_name(&self) -> &PathBuf {
		self.staged_names().next().unwrap_or(&self.path)
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Head {
	/// a branch without a commit yet, as in a new repository
	Unborn {
		branch: OsString,
	},
	Branch {
		branch: OsString,
		commit: String,
	},
	Detached {
		commit: String,
	},
	/// the current change of jj, which every edit goes into
	Change {
		commit: String,
		change: String,
		/// how many letters of the change id no other change begins with
		unique: usize,
	},
}

/// what is checked out in words: the name of the branch, or the start of the hash without one
impl Status {
	/// whether the current change of jj has a file in conflict
	pub fn has_conflict_in_change(&self) -> bool {
		self.files.iter().any(|file| matches!(file.state, FileState::InChange { is_conflicted: true, .. }))
	}
}

impl Display for Head {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Unborn { branch } | Self::Branch { branch, .. } => {
				write!(formatter, "{}", branch.display())
			}
			Self::Detached { commit } => write!(formatter, "{} (detached)", Commit::short(commit)),
			Self::Change { change, .. } => formatter.write_str(Commit::short(change)),
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
	pub name: OsString,
	/// commits to push and to pull, missing when the upstream branch no longer exists
	pub ahead_behind: Option<(usize, usize)>,
}

/// what is checked out and which files differ from it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
	pub head: Head,
	pub upstream: Option<Upstream>,
	pub stashes: usize,
	pub files: Vec<FileStatus>,
}
