use std::ffi::OsString;

/// who wrote or committed a change, and when
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Person {
	pub name: OsString,
	pub email: OsString,
	/// in seconds since 1970, and nothing when the commit holds no readable date
	pub when: Option<i64>,
}

/// everything about one commit that the history shows beside the list
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
	pub hash: String,
	pub tree: String,
	pub parents: Vec<String>,
	pub author: Person,
	pub committer: Person,
	/// the whole message as git shows it, which can be in any encoding and ends at a zero byte if it holds one
	pub message: Vec<u8>,
}
