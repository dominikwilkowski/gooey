use {
	super::{ChangeId, Field, Revision},
	std::{ffi::OsString, os::unix::ffi::OsStringExt},
};

/// who wrote or committed a change, and when
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Person {
	pub name: OsString,
	pub email: OsString,
	/// in seconds since 1970, and nothing when the commit holds no readable date
	pub when: Option<i64>,
}

impl Person {
	pub(crate) fn parse([name, email, when]: [&[u8]; 3]) -> Self {
		let text = |bytes: &[u8]| OsString::from_vec(bytes.to_vec());
		Self { name: text(name), email: text(email), when: Field::seconds(when) }
	}
}

/// a commit that another one was made on
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parent {
	pub hash: String,
	/// its change and the first line of what it says, which only jj tells
	pub change: Option<(ChangeId, OsString)>,
}

/// everything about one commit that the history shows beside the list
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
	pub hash: String,
	/// empty in a repository of jj, which never names one
	pub tree: String,
	pub parents: Vec<Parent>,
	pub author: Person,
	pub committer: Person,
	/// the whole message as git shows it, which can be in any encoding and ends at a zero byte if it holds one
	pub message: Vec<u8>,
	/// what only jj knows of it, and nothing in a repository of git
	pub revision: Option<Box<Revision>>,
}
