use {
	super::Commit,
	smol::fs,
	std::{
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		path::{Path, PathBuf},
	},
};

/// what a repository is worked on with
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
	#[default]
	Git,
	Jj,
}

impl Tool {
	/// the file which says that a repository that has both is worked on with git, in the folder that the app has inside
	/// of git's own, so that it is there wherever the repository goes
	pub(super) const USES_GIT: &'static str = ".git/gooey/uses-git";

	/// the tool of the repository that a folder is in, and nothing where it is in none
	pub async fn of(folder: &Path) -> Option<Self> {
		Some(Self::found_at(folder).await?.0)
	}

	/// the tool of the repository that a folder is in with the top of that repository, which takes neither tool to find
	/// the nearest one counts, as it does for both tools, and one that has both is a repository of jj, which keeps its
	/// commits in that git, unless i chose git for it
	pub async fn found_at(folder: &Path) -> Option<(Self, PathBuf)> {
		// the name of a link goes through other folders than the ones it leads to
		let real = fs::canonicalize(folder).await.ok()?;
		for folder in real.ancestors() {
			let tool = match Self::has_jj(folder).await {
				true if Self::has(folder, Self::USES_GIT).await => Self::Git,
				true => Self::Jj,
				false if Self::has(folder, ".git").await => Self::Git,
				false => continue,
			};
			return Some((tool, folder.to_path_buf()));
		}
		None
	}

	/// whether a folder is the top of a repository that jj knows, also where i chose git for it
	pub async fn has_jj(folder: &Path) -> bool {
		Self::has(folder, ".jj").await
	}

	async fn has(folder: &Path, name: &str) -> bool {
		fs::symlink_metadata(folder.join(name)).await.is_ok()
	}

	/// the short name of a branch or a tag, where jj puts the remote behind a bookmark
	pub fn short_name(self, full: &OsStr) -> String {
		let named = full.to_str().and_then(|full| full.strip_prefix("refs/remotes/"));
		match (self, named.and_then(|named| named.split_once('/'))) {
			(Self::Jj, Some((remote, bookmark))) => format!("{bookmark}@{remote}"),
			_ => Commit::short_name(full),
		}
	}

	/// what it calls the lines of who changed what
	pub fn blame(self) -> &'static str {
		match self {
			Self::Git => "Blame",
			Self::Jj => "Annotate",
		}
	}

	/// the entry of the menu that leads to the message
	pub fn names_a_commit(self) -> &'static str {
		match self {
			Self::Git => "Commit\u{2026}",
			Self::Jj => "Describe\u{2026}",
		}
	}

	/// the entry of the menu that has the picked files go back
	pub fn discards(self) -> &'static str {
		match self {
			Self::Git => "Discard Local Changes\u{2026}",
			Self::Jj => "Restore Files\u{2026}",
		}
	}

	/// the same for every file
	pub fn discards_all(self) -> &'static str {
		match self {
			Self::Git => "Discard All Local Changes\u{2026}",
			Self::Jj => "Restore All Files\u{2026}",
		}
	}

	/// what it calls the list of what was done
	pub fn past(self) -> &'static str {
		match self {
			Self::Git => "Undo History",
			Self::Jj => "Operation Log",
		}
	}

	/// the name of its file, and what i type for it
	pub fn program(self) -> &'static str {
		match self {
			Self::Git => "git",
			Self::Jj => "jj",
		}
	}
}

impl Display for Tool {
	/// jj writes its own name small, also at the start of a line
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Git => "Git",
			Self::Jj => "jj",
		})
	}
}
