use {
	super::{GitError, Repository},
	crate::command::Invocation,
	std::path::PathBuf,
};

impl Repository {
	/// opens files in the default text editor
	pub async fn open_in_editor(&self, files: Vec<PathBuf>) -> Result<(), GitError> {
		let editor = Invocation::editor(&self.folder, &files);
		match self.runner.run(editor).await.map_err(GitError::Run)? {
			outcome if outcome.succeeded() => Ok(()),
			_ => Err(GitError::NotOpened(files)),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{git::GitError, sandbox::Sandbox},
		std::path::PathBuf,
	};

	#[test]
	fn open_in_editor_test_editor_that_does_not_open_is_no_refusal_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("edited", &[("file", b"1\n")]);
		sandbox.set_open("echo 'no application' >&2\nexit 1");
		let files = vec![PathBuf::from("file")];
		let opened = smol::block_on(sandbox.open(&folder).open_in_editor(files.clone()));
		assert_eq!(opened, Err(GitError::NotOpened(files)));
	}
}
