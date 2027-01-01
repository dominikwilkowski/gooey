use crate::vcs::{Consequences, Described};

/// one change of a repository that the app makes with jj, which is none so far, so that none can be asked for
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {}

impl Action {
	/// a change in words, as far as it can be told before jj is asked
	pub fn described(&self) -> Described {
		match *self {}
	}

	/// what it can bring with it
	pub fn consequences(&self) -> Consequences {
		match *self {}
	}
}
