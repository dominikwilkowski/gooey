use {
	super::{
		Blame, Commit, Content, Details, Failure, FileDiff, Search, Signature, SignedBy, Tool, Version, VersionContent,
		Waiting,
	},
	crate::{command::Runner, git, query::Query},
	smol::channel::Sender,
	std::{
		collections::HashMap,
		ffi::OsStr,
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// one repository on disk, with the tool that answers for it
/// it has only the questions of the views that show a repository whatever tool it belongs to, and each tool says
/// beside its own answer how it comes to it
#[derive(Clone, Debug)]
pub enum Repository {
	Git(git::Repository),
}

impl From<git::Repository> for Repository {
	fn from(repository: git::Repository) -> Self {
		Self::Git(repository)
	}
}

impl Repository {
	pub fn tool(&self) -> Tool {
		match self {
			Self::Git(_) => Tool::Git,
		}
	}

	/// for what only git can answer
	pub fn git(&self) -> &git::Repository {
		match self {
			Self::Git(repository) => repository,
		}
	}

	pub fn folder(&self) -> &Path {
		match self {
			Self::Git(repository) => repository.folder(),
		}
	}

	/// what runs the commands of this repository, for a question that goes to another program than its tool
	pub fn runner(&self) -> &Arc<Runner> {
		match self {
			Self::Git(repository) => repository.runner(),
		}
	}

	/// the same repository, for what shows of one of its commits, which counts as one thing wherever it comes from
	pub(crate) fn for_details(&self) -> Self {
		match self {
			Self::Git(repository) => Self::Git(repository.for_details()),
		}
	}

	/// says each time when something was written that can change what shows, for as long as somebody listens
	pub async fn watch(self, changed: Sender<()>) -> Option<()> {
		match self {
			Self::Git(repository) => repository.watch(changed).await,
		}
	}

	/// a part of the history, newest first and children before their parents
	pub async fn history(&self, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.history(skip, count).await,
		}
	}

	/// a part of the history that leads to some branches or tags alone, each named in full
	pub async fn history_of(&self, names: &[&OsStr], skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.history_of(names, skip, count).await,
		}
	}

	/// a part of the commits whose hash begins with these digits, in the order of the history
	pub async fn beginning_with(&self, digits: &str, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.beginning_with(digits, skip, count).await,
		}
	}

	/// a part of the commits that a search finds, in the order of the history
	pub async fn search(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.search(search, skip, count).await,
		}
	}

	/// a part of the commits that come near a search, for one that finds nothing
	pub async fn similar(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.similar(search, skip, count).await,
		}
	}

	/// every commit that waits to be pushed or to be pulled
	pub async fn waiting(&self) -> Result<HashMap<String, Waiting>, Failure> {
		match self {
			Self::Git(repository) => repository.waiting().await,
		}
	}

	pub async fn details(&self, commit: &OsStr) -> Result<Details, Failure> {
		match self {
			Self::Git(repository) => repository.details(commit).await,
		}
	}

	/// what a commit changed in the given files, or in every file when none is given
	pub async fn changes_of(&self, commit: &OsStr, paths: &[&Path]) -> Result<Vec<FileDiff>, Failure> {
		match self {
			Self::Git(repository) => repository.changes_of(commit, paths).await,
		}
	}

	/// what the signature of each of some commits is worth, in the order they are named
	pub async fn signatures(&self, commits: &[String]) -> Result<Vec<(String, Signature)>, Failure> {
		match self {
			Self::Git(repository) => repository.signatures(commits).await,
		}
	}

	/// what the signature of one commit is worth, with the words that say why
	pub async fn signed_by(&self, commit: &str) -> Result<SignedBy, Failure> {
		match self {
			Self::Git(repository) => repository.signed_by(commit).await,
		}
	}

	/// every file of a commit, or without one every file that is tracked in the working copy
	pub async fn files_of(&self, commit: Option<&str>) -> Result<Vec<PathBuf>, Failure> {
		match self {
			Self::Git(repository) => repository.files_of(commit).await,
		}
	}

	/// the files that have every one of some words somewhere in them, in a commit, or without one in the working copy
	pub async fn files_holding(&self, words: &Query, commit: Option<&str>) -> Result<Vec<PathBuf>, Failure> {
		match self {
			Self::Git(repository) => repository.files_holding(words, commit).await,
		}
	}

	/// what one of these files holds, in the commit it was listed in or on the disk
	pub async fn file_content(&self, path: &Path, commit: Option<&str>) -> Result<Content, Failure> {
		match self {
			Self::Git(repository) => repository.file_content(path, commit).await,
		}
	}

	/// a text of the working copy in the form that a diff or a blame has its lines in
	pub async fn converted(&self, path: &Path) -> Result<Vec<u8>, Failure> {
		match self {
			Self::Git(repository) => repository.converted(path).await,
		}
	}

	/// one version of a file, byte for byte
	pub async fn content(&self, version: &Version) -> Result<VersionContent, Failure> {
		match self {
			Self::Git(repository) => repository.content(version).await,
		}
	}

	/// the same, where a larger one is only measured
	pub async fn content_up_to(&self, version: &Version, limit: usize) -> Result<VersionContent, Failure> {
		match self {
			Self::Git(repository) => repository.content_up_to(version, limit).await,
		}
	}

	/// who last changed each line of a file, as it is in the working copy or as it was in a commit
	pub async fn blame(&self, path: &Path, commit: Option<&OsStr>) -> Result<Blame, Failure> {
		match self {
			Self::Git(repository) => repository.blame(path, commit).await,
		}
	}

	/// opens files in the default text editor
	pub async fn open_in_editor(&self, files: Vec<PathBuf>) -> Result<(), Failure> {
		match self {
			Self::Git(repository) => repository.open_in_editor(files).await,
		}
	}
}
