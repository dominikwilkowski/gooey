use std::{
	ffi::{OsStr, OsString},
	path::PathBuf,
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

/// one commit as the history list shows it
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Commit {
	pub hash: String,
	pub parents: Vec<String>,
	pub author: OsString,
	pub email: OsString,
	/// the first line of the message
	pub subject: OsString,
	/// when the author made the change, in seconds since 1970, and nothing when the commit holds no readable date
	pub authored: Option<i64>,
}

impl Commit {
	/// the start of a hash, which is all that a row and a menu have room for
	pub fn short(hash: &str) -> &str {
		// a hash holds plain digits only, so any place in it is the end of a letter
		hash.get(..8).unwrap_or(hash)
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
	use super::Commit;

	#[test]
	fn short_test_hash_of_any_length_and_none() {
		assert_eq!(Commit::short(&"0123456789abcdef".repeat(4)), "01234567");
		assert_eq!(Commit::short("0123456789abcdef0123456789abcdef01234567"), "01234567");
		// git never gives one this short, and a row must not panic over it
		assert_eq!(Commit::short("abc"), "abc");
		assert_eq!(Commit::short(""), "");
	}
}
