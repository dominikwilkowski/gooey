use {
	super::Revision,
	std::{
		ffi::{OsStr, OsString},
		path::PathBuf,
	},
};

/// what a search of the history looks for
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Search {
	/// commits whose message holds each of these words
	Message(String),
	/// commits whose author has each of these words in the name or in the address
	Author(String),
	/// commits whose committer has each of these words there, who is somebody else after a rebase or a cherry-pick
	Committer(String),
	/// the commits of what is checked out that changed this file, also under the names git finds it had before,
	/// and git takes a file for an earlier name too when the new one began as a copy of it
	File(PathBuf),
	/// commits that changed a file whose path holds these words, whatever their case
	/// words that are the whole path of a file that is checked out ask for that file as above
	Path(String),
}

impl Search {
	/// what was typed, and nothing for a file that was picked
	pub fn words(&self) -> Option<&str> {
		match self {
			Self::Message(words) | Self::Author(words) | Self::Committer(words) | Self::Path(words) => Some(words),
			Self::File(_) => None,
		}
	}
}

/// where a line of the graph leads from a commit, in the words of the graph that jj draws
/// git lists every parent, so there each one is direct
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edge {
	/// to a parent that is in the list
	Direct(String),
	/// the same from a commit that no remote has
	Unpushed(String),
	/// over commits that the list leaves out, to the next one that is in it
	Indirect(String),
	/// to commits that the list leaves out, with nothing in it that no other line leads to
	Missing,
}

impl Edge {
	/// the commit of the list that the line ends at
	pub fn target(&self) -> Option<&str> {
		match self {
			Self::Direct(hash) | Self::Unpushed(hash) | Self::Indirect(hash) => Some(hash),
			Self::Missing => None,
		}
	}
}

/// one commit as the history list shows it
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Commit {
	pub hash: String,
	/// one for each parent, and none where the list is the answer to a search of jj, which has no graph
	pub edges: Vec<Edge>,
	pub author: OsString,
	pub email: OsString,
	/// the first line of the message
	pub subject: OsString,
	/// when the author made the change, in seconds since 1970, and nothing when the commit holds no readable date
	pub authored: Option<i64>,
	/// boxed, because git has none and a list can hold many commits
	pub revision: Option<Box<Revision>>,
}

impl Commit {
	/// the start of a hash, which is all that a row and a menu have room for
	pub fn short(hash: &str) -> &str {
		// a hash holds plain digits only, so any place in it is the end of a letter
		hash.get(..8).unwrap_or(hash)
	}

	/// the first line of the message, where jj also says that one is missing or that no file changed
	pub fn words(&self) -> String {
		let Some(revision) = &self.revision else {
			return self.subject.to_string_lossy().into_owned();
		};
		let words = revision.change.described(&self.subject);
		if revision.is_empty && !revision.change.is_root() { format!("(empty) {words}") } else { words }
	}

	/// the change of jj that this is a version of, by all of its letters
	pub fn change(&self) -> Option<&str> {
		Some(&self.revision.as_ref()?.change.letters)
	}

	/// a branch or a tag by its short name, and a commit by the start of its hash
	pub fn short_name(name: &OsStr) -> String {
		let name = name.to_string_lossy();
		let is_hash = name.len() >= 40 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
		let mut kinds = ["refs/heads/", "refs/remotes/", "refs/tags/"].into_iter();
		let short = kinds.find_map(|kind| name.strip_prefix(kind));
		String::from(match is_hash {
			true => Self::short(&name),
			false => short.unwrap_or(&name),
		})
	}
}

/// what a commit waits for that only one side has, of the branch that is checked out and the one it follows
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
	ToPush,
	ToPull,
}

#[cfg(test)]
mod tests {
	use super::{super::ChangeId, Commit, Revision};

	#[test]
	fn words_test_change_without_words_or_files_says_so_as_jj_writes_it() {
		let commit = |letters: &str, subject: &str, is_empty| Commit {
			subject: subject.into(),
			revision: Some(Box::new(Revision {
				change: ChangeId { letters: letters.repeat(32), unique: 1, offset: None },
				immutable: None,
				is_empty,
				is_conflicted: false,
				is_hidden: false,
				is_below: false,
			})),
			..Commit::default()
		};
		assert_eq!(commit("k", "Fix it", false).words(), "Fix it");
		assert_eq!(commit("k", "", false).words(), "(no description set)");
		assert_eq!(commit("k", "Fix it", true).words(), "(empty) Fix it");
		assert_eq!(commit("k", "", true).words(), "(empty) (no description set)");
		assert_eq!(commit("z", "", true).words(), "root()");
		// git has commits without a message too, and says nothing of them
		assert_eq!(Commit { revision: None, ..commit("k", "", true) }.words(), "");
	}

	#[test]
	fn short_test_hash_of_any_length_and_none() {
		assert_eq!(Commit::short(&"0123456789abcdef".repeat(4)), "01234567");
		assert_eq!(Commit::short("0123456789abcdef0123456789abcdef01234567"), "01234567");
		// git never gives one this short, and a row must not panic over it
		assert_eq!(Commit::short("abc"), "abc");
		assert_eq!(Commit::short(""), "");
	}
}
