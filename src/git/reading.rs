use {
	super::{Committer, Failure, InProgress, Repository, Resolved, Undoable},
	crate::vcs::{References, Status, Tool},
	smol::future,
};

/// everything that the views of a repository show, read at one time
pub struct Reading {
	pub status: Result<Status, Failure>,
	pub references: Result<References, Failure>,
	pub committer: Result<Committer, Failure>,
	pub undoable: Undoable,
	pub in_progress: Result<Option<InProgress>, Failure>,
	/// the files whose conflict is solved and not committed yet
	pub solved: Vec<Resolved>,
	/// the message that git has ready for the next commit, whatever that is from
	pub prepared: Option<String>,
}

impl Reading {
	/// what another tool says about its repository, where nothing waits of what only git has
	pub fn of_another_tool(
		status: Result<Status, Failure>,
		references: Result<References, Failure>,
		undoable: Undoable,
	) -> Self {
		Self {
			status,
			references,
			committer: Err(Failure::OnlyIn(Tool::Git)),
			undoable,
			in_progress: Ok(None),
			solved: Vec::new(),
			prepared: None,
		}
	}
}

impl Repository {
	pub async fn reading(&self) -> Reading {
		let undoable = self.undoable();
		// the permission is checked first, and without it git is asked for nothing but the config,
		// which it reads without a program that the config names
		let shown = async {
			let (status, references) = match self.check_programs().await {
				Ok(()) => future::zip(self.status(), self.references()).await,
				Err(refusal) => (Err(refusal.clone()), Err(refusal)),
			};
			let in_progress = match &status {
				Ok(status) => self.in_progress(status).await,
				Err(_) => Ok(None),
			};
			// a failure takes only the way back to a conflict away, which undo and the terminal still have
			let solved = match &status {
				Ok(_) => self.solved_files().await.unwrap_or_default(),
				Err(_) => Vec::new(),
			};
			// words that can't be read are written by hand
			let prepared = self.prepared_message().await.ok().flatten();
			(status, references, in_progress, solved, prepared)
		};
		let ((status, references, in_progress, solved, prepared), committer) = future::zip(shown, self.committer()).await;
		Reading { status, references, committer, undoable, in_progress, solved, prepared }
	}

	/// what git waits with, once the programs are known to be allowed
	pub async fn in_progress_now(&self) -> Result<Option<InProgress>, Failure> {
		// a change can have been refused because of a program that the status would run
		self.check_programs().await?;
		self.in_progress(&self.status().await?).await
	}
}
