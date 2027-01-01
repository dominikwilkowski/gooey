use std::fmt::{self, Display, Formatter};

/// what a repository is worked on with
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
	#[default]
	Git,
	Jj,
}

impl Tool {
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
