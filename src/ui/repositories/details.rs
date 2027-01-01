use {
	crate::{
		command::Runner,
		git::{Allowed, GitError, Repository},
		ui::sidebar::Mark,
		vcs::{Status, Waiting},
	},
	std::{path::PathBuf, sync::Arc},
};

/// what the list says about a repository without opening it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Details {
	/// what is checked out
	pub head: String,
	/// the commits that wait to be pushed or to be pulled
	pub waiting: Vec<Mark>,
	pub changed_files: usize,
	/// the address of its remote without any password in it, or the names of several where none comes first
	pub address: Option<String>,
}

impl Details {
	pub async fn read(folder: PathBuf, runner: Arc<Runner>, allowed: Vec<Allowed>) -> Result<Self, GitError> {
		let repository = Repository::open(&folder, runner, &allowed).await?;
		let status = repository.status().await?;
		Ok(Self::of(&status, repository.address().await))
	}

	fn of(status: &Status, address: Option<String>) -> Self {
		let upstream = status.upstream.as_ref();
		let counts = upstream.and_then(|upstream| upstream.ahead_behind);
		let (ahead, behind) = counts.unwrap_or_default();
		let waiting = [(Waiting::ToPush, ahead), (Waiting::ToPull, behind)].into_iter();
		// a zero says nothing, as in the sidebar
		let waiting = waiting.filter(|(_, count)| *count > 0);
		Self {
			head: status.head.to_string(),
			waiting: waiting.map(|(waiting, count)| Mark::Commits(waiting, count)).collect(),
			changed_files: status.files.len(),
			address,
		}
	}
}
