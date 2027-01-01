/// what only jj knows of a commit
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
	/// the change id, which stays the same when the commit is written anew
	pub change: String,
	/// how many letters of it are enough to name it
	pub unique: usize,
	/// the number behind a change id that stands for several commits, and for one that was replaced
	pub offset: Option<usize>,
	pub is_immutable: bool,
	pub is_empty: bool,
	pub is_conflicted: bool,
}
