use {
	crate::{
		command::Runner,
		git::{Allowed, Repository},
		jj,
		ui::sidebar::Mark,
		vcs::{Failure, Status, Tool, Waiting},
	},
	std::{path::PathBuf, sync::Arc},
};

/// what the list says about a repository without opening it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Details {
	pub tool: Tool,
	/// what is checked out, which is a change in a repository of jj
	pub head: String,
	/// the commits that wait to be pushed or to be pulled
	pub waiting: Vec<Mark>,
	pub changed_files: usize,
	/// the address of its remote without any password in it, or the names of several where none comes first
	pub address: Option<String>,
}

impl Details {
	pub async fn read(folder: PathBuf, runner: Arc<Runner>, allowed: Vec<Allowed>) -> Result<Self, Failure> {
		let tool = Tool::of(&folder).await.unwrap_or_default();
		let (status, address) = match tool {
			Tool::Git => {
				let repository = Repository::open(&folder, runner, &allowed).await?;
				(repository.status().await?, repository.address().await)
			}
			Tool::Jj => {
				let repository = jj::Repository::open(&folder, runner, &allowed).await?;
				(repository.last_status().await?, repository.git().address().await)
			}
		};
		Ok(Self::of(tool, &status, address))
	}

	fn of(tool: Tool, status: &Status, address: Option<String>) -> Self {
		let upstream = status.upstream.as_ref();
		let counts = upstream.and_then(|upstream| upstream.ahead_behind);
		let (ahead, behind) = counts.unwrap_or_default();
		let waiting = [(Waiting::ToPush, ahead), (Waiting::ToPull, behind)].into_iter();
		// a zero says nothing, as in the sidebar
		let waiting = waiting.filter(|(_, count)| *count > 0);
		Self {
			tool,
			head: status.head.to_string(),
			waiting: waiting.map(|(waiting, count)| Mark::Commits(waiting, count)).collect(),
			changed_files: status.files.len(),
			address,
		}
	}
}
