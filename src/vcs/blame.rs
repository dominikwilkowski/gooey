use {
	super::{Person, Revision},
	std::ffi::OsString,
};

/// a commit that some lines of a file come from
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlamedCommit {
	pub hash: String,
	pub author: Person,
	pub summary: OsString,
	/// the name the file had in that commit, which differs after a rename
	pub path: Vec<u8>,
	/// the commit that had the file before this one changed it, with the name it had there, and nothing where the
	/// file began
	pub previous: Option<(String, Vec<u8>)>,
	/// whether git was told not to look behind it, so that its lines can be older
	pub is_boundary: bool,
	/// what only jj knows of it, and nothing in a repository of git
	pub revision: Option<Box<Revision>>,
}

impl BlamedCommit {
	/// the first line of its message, where jj also says that one is missing
	pub fn words(&self) -> String {
		match &self.revision {
			Some(revision) => revision.change.described(&self.summary),
			None => self.summary.to_string_lossy().into_owned(),
		}
	}

	/// whether this stands for a change that is in no commit yet, which git writes as a hash of zeros
	pub fn is_uncommitted(&self) -> bool {
		self.hash.bytes().all(|digit| digit == b'0')
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlamedLine {
	/// the place of the commit in the list of commits
	pub commit: usize,
	/// the number of the line in the file as that commit had it, counted from one
	pub original: usize,
	/// without its line feed, and with a carriage return when the file has those
	pub content: Vec<u8>,
}

/// who last changed each line of a file
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blame {
	/// in the order in which their lines first show up
	pub commits: Vec<BlamedCommit>,
	pub lines: Vec<BlamedLine>,
}
