use {
	super::RemoteTask,
	crate::{
		git::{GoesWithRemote, Remote, SharedBranch},
		ui::question::Question,
	},
};

impl Question {
	/// the question that the menu of a remote or of one of its branches asks, about made up ones
	pub fn pretend_about_remote(task: RemoteTask, remote: Remote, goes: &GoesWithRemote, shown: SharedBranch) -> Self {
		match task {
			RemoteTask::Edit => Self::edit_remote(remote, Self::WITHOUT_PUSH),
			RemoteTask::Rename => Self::rename_remote(&remote.name, goes.no_undo_of_a_rename.as_ref()),
			RemoteTask::Delete => Self::delete_remote(&remote.name, goes),
			RemoteTask::RenameBranch => Self::rename_remote_branch(shown),
			RemoteTask::DeleteBranch => Self::delete_remote_branch(shown),
		}
	}
}
