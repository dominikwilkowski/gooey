use {
	smol::fs,
	std::{
		fmt::{self, Display, Formatter},
		path::Path,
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
	/// the tool of the repository that a folder is in, and nothing where it is in none
	/// the nearest one counts, as it does for both tools, and one that has both is a repository of jj, which keeps its
	/// commits in that git
	pub async fn of(folder: &Path) -> Option<Self> {
		// the name of a link goes through other folders than the ones it leads to
		let real = fs::canonicalize(folder).await.ok()?;
		for folder in real.ancestors() {
			for (name, tool) in [(".jj", Self::Jj), (".git", Self::Git)] {
				if fs::symlink_metadata(folder.join(name)).await.is_ok() {
					return Some(tool);
				}
			}
		}
		None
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
