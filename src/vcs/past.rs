use {
	crate::jj::Step,
	std::{path::PathBuf, time::SystemTime},
};

/// one thing that an undo brings back, or that there is to say about it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Back {
	Words(String),
	/// what was run, which only jj keeps
	Command(String),
	/// a file by its path from the top of the repository, below the words that say what becomes of it
	File(PathBuf),
}

/// one action that can be undone, for the list of them
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Past {
	/// the number of the action, or that of the newest step of a change with several
	/// in jj it is the start of the id of the operation, and of the oldest one where several saves are one action, so
	/// that the next save leaves it as it is
	pub id: u64,
	pub began: SystemTime,
	/// what was done, in the words of the undo menu
	pub title: String,
	/// whether an undo can be expected to work, which it can't for an action that has no end, and in jj for one without
	/// a step
	pub has_ended: bool,
	/// whether its entry can be read, without which no undo can even clear it away
	pub is_readable: bool,
	pub back: Vec<Back>,
	/// what takes this action and all the newer ones back at once, which only jj can
	pub step: Option<Step>,
}
