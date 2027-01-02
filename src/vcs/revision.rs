use {
	crate::jj::Target,
	std::{
		ffi::OsStr,
		fmt::{self, Display, Formatter},
	},
};

/// why jj refuses to change a commit, by the rules that it comes with
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Immutable {
	/// the trunk, which is mostly the main bookmark of a remote, has it already
	InTrunk,
	/// it is on a bookmark of a remote that none here follows
	Theirs,
	/// for anything else that the settings say, such as a tag
	BySettings,
}

impl Immutable {
	/// the reason in words, with the name of the trunk as far as one is known
	pub fn reason(self, trunk: Option<&str>) -> String {
		match self {
			Self::InTrunk => format!("Already in {}, so it's immutable", trunk.unwrap_or("trunk()")),
			Self::Theirs => String::from("Someone else's, so it's immutable"),
			Self::BySettings => String::from("Immutable by your jj settings"),
		}
	}
}

/// the change id, which stays the same when the commit is written anew
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeId {
	pub letters: String,
	/// how many of them are enough to name it
	pub unique: usize,
	/// the number behind an id that stands for several commits, and for a commit that was replaced
	pub offset: Option<usize>,
}

impl ChangeId {
	/// whether this is the first change of all, which every repository has and nobody made
	pub fn is_root(&self) -> bool {
		self.letters.bytes().all(|letter| letter == b'z')
	}

	/// the first line of what the change says, or what jj writes in its place
	pub fn described(&self, subject: &OsStr) -> String {
		if self.is_root() {
			return String::from("root()");
		}
		match subject.is_empty() {
			true => String::from("(no description set)"),
			false => subject.to_string_lossy().into_owned(),
		}
	}

	/// what an action on the version with this hash is about
	/// the letters alone name all versions of a change, or the one that took the place of this one
	pub fn target(&self, hash: &str) -> Target {
		match self.offset {
			Some(_) => Target::Commit(String::from(hash)),
			None => Target::Change(self.letters.clone()),
		}
	}

	/// the start of it, which is all that a row has room for, and never less than what names it
	pub fn short(&self) -> Self {
		let length = self.unique.max(8);
		let letters = self.letters.get(..length).unwrap_or(&self.letters);
		Self { letters: String::from(letters), ..*self }
	}
}

impl Display for ChangeId {
	/// as jj writes it and takes it
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.letters)?;
		match self.offset {
			Some(offset) => write!(formatter, "/{offset}"),
			None => Ok(()),
		}
	}
}

/// what only jj knows of a commit
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
	pub change: ChangeId,
	/// nothing where jj lets me change it
	pub immutable: Option<Immutable>,
	pub is_empty: bool,
	pub is_conflicted: bool,
	/// whether it was replaced or abandoned, so that only its id still leads to it
	pub is_hidden: bool,
	/// whether the current change stands on top of it, or is it
	pub is_below: bool,
}

impl Revision {
	/// whether the change has more than one version, which is not so for one that was replaced
	pub fn is_divergent(&self) -> bool {
		self.change.offset.is_some() && !self.is_hidden
	}
}
