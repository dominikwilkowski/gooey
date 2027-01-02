use {
	super::{
		Action, Blame, Commit, Content, Details, Done, Failure, FileDiff, FileStatus, LineCounts, References, Search,
		Signature, SignedBy, Tool, Undoable, Version, VersionContent, Waiting,
	},
	crate::{
		command::Runner,
		git::{self, Allowed, InProgress, NamedProgram, Remote, Side},
		jj,
		query::Query,
	},
	smol::channel::{Receiver, Sender},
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
	Jj(jj::Repository),
}

impl From<git::Repository> for Repository {
	fn from(repository: git::Repository) -> Self {
		Self::Git(repository)
	}
}

impl From<jj::Repository> for Repository {
	fn from(repository: jj::Repository) -> Self {
		Self::Jj(repository)
	}
}

impl Repository {
	/// finds the repository that holds a folder, with the tool that it is worked on with
	pub async fn open(folder: &Path, runner: Arc<Runner>, allowed: &[Allowed]) -> Result<Self, Failure> {
		match Tool::of(folder).await {
			Some(Tool::Jj) => jj::Repository::open(folder, runner, allowed).await.map(Self::Jj),
			// git also knows repositories without a folder of that name, and says what is wrong where there is none
			Some(Tool::Git) | None => git::Repository::open(folder, runner, allowed).await.map(Self::Git),
		}
	}

	pub fn tool(&self) -> Tool {
		match self {
			Self::Git(_) => Tool::Git,
			Self::Jj(_) => Tool::Jj,
		}
	}

	/// for what only a repository of git has, such as what is staged, and nothing in one of jj
	pub fn git(&self) -> Option<&git::Repository> {
		match self {
			Self::Git(repository) => Some(repository),
			Self::Jj(_) => None,
		}
	}

	/// for what only a repository of jj has, such as the description of a change
	pub fn jj(&self) -> Option<&jj::Repository> {
		match self {
			Self::Git(_) => None,
			Self::Jj(repository) => Some(repository),
		}
	}

	/// the git that keeps the commits, for what holds whatever they are made with
	fn kept_by(&self) -> &git::Repository {
		match self {
			Self::Git(repository) => repository,
			Self::Jj(repository) => repository.git(),
		}
	}

	pub fn folder(&self) -> &Path {
		self.kept_by().folder()
	}

	/// what runs the commands of this repository, for a question that goes to another program than its tool
	pub fn runner(&self) -> &Arc<Runner> {
		self.kept_by().runner()
	}

	/// whether the commits are kept somewhere in a folder, which for a linked worktree and for another workspace is the
	/// folder of the first one
	pub fn is_kept_in(&self, folder: &Path) -> bool {
		self.kept_by().git_directory().starts_with(folder)
	}

	/// the programs that may run here, although the config of the repository names them
	pub fn allowed_here(&self) -> Vec<NamedProgram> {
		self.kept_by().allowed_here()
	}

	/// the remotes with their addresses, which are settings of the git that keeps the commits
	pub async fn remotes(&self) -> Result<Vec<Remote>, Failure> {
		self.kept_by().remotes().await
	}

	/// takes over what i allowed or took back since this repository was opened
	pub fn allow(&self, allowed: Vec<Allowed>) {
		self.kept_by().allow(allowed);
	}

	/// the same repository, for something that shows already for as long as it goes on
	pub(crate) fn told_elsewhere(&self) -> Self {
		match self {
			Self::Git(repository) => Self::Git(repository.told_elsewhere()),
			Self::Jj(repository) => Self::Jj(repository.told_elsewhere()),
		}
	}

	/// the same repository, for what shows of one of its commits, which counts as one thing wherever it comes from
	pub(crate) fn for_details(&self) -> Self {
		match self {
			Self::Git(repository) => Self::Git(repository.for_details()),
			Self::Jj(repository) => Self::Jj(repository.for_details()),
		}
	}

	/// carries an action out, and where i stop it says what is left of it
	/// `seen` is what the remotes had before a fetch in the background, and `undoable` what there was to take back
	/// before the action
	pub async fn apply_until(
		&self,
		action: Action,
		seen: Option<References>,
		undoable: &Undoable,
		stopped: &Receiver<()>,
	) -> Result<Done, Failure> {
		match (self, action) {
			(Self::Git(repository), Action::Git(action)) => repository.apply_until(action, seen, undoable, stopped).await,
			(Self::Jj(repository), Action::Jj(action)) => repository.apply(action, stopped).await,
			(Self::Git(_) | Self::Jj(_), action) => Err(Failure::OnlyIn(action.tool())),
		}
	}

	/// what there is to take back
	pub async fn undoable(&self) -> Undoable {
		match self {
			Self::Git(repository) => repository.undoable(),
			Self::Jj(_) => Undoable::default(),
		}
	}

	/// what waits for me halfway, which nothing of jj does
	pub async fn in_progress_now(&self) -> Result<Option<InProgress>, Failure> {
		match self {
			Self::Git(repository) => repository.in_progress_now().await,
			Self::Jj(_) => Ok(None),
		}
	}

	/// says each time when something was written that can change what shows, for as long as somebody listens
	pub async fn watch(self, changed: Sender<()>) -> Option<()> {
		match self {
			Self::Git(repository) => repository.watch(changed).await,
			Self::Jj(repository) => repository.watch(changed).await,
		}
	}

	/// a part of the history, newest first and children before their parents
	pub async fn history(&self, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.history(skip, count).await,
			Self::Jj(repository) => repository.history(skip, count).await,
		}
	}

	/// a part of the history that leads to some branches or tags alone, each named in full
	pub async fn history_of(&self, names: &[&OsStr], skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.history_of(names, skip, count).await,
			Self::Jj(repository) => repository.history_of(names, skip, count).await,
		}
	}

	/// a part of the commits whose hash begins with these digits, in the order of the history
	pub async fn beginning_with(&self, digits: &str, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.beginning_with(digits, skip, count).await,
			Self::Jj(repository) => repository.beginning_with(digits, skip, count).await,
		}
	}

	/// a part of the commits that a search finds, in the order of the history
	pub async fn search(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.search(search, skip, count).await,
			Self::Jj(repository) => repository.search(search, skip, count).await,
		}
	}

	/// a part of the commits that come near a search, for one that finds nothing
	pub async fn similar(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Git(repository) => repository.similar(search, skip, count).await,
			Self::Jj(repository) => repository.similar(search, skip, count).await,
		}
	}

	/// every commit that waits to be pushed or to be pulled
	pub async fn waiting(&self) -> Result<HashMap<String, Waiting>, Failure> {
		match self {
			Self::Git(repository) => repository.waiting().await,
			Self::Jj(repository) => repository.waiting().await,
		}
	}

	pub async fn details(&self, commit: &OsStr) -> Result<Details, Failure> {
		match self {
			Self::Git(repository) => repository.details(commit).await,
			Self::Jj(repository) => repository.details(commit).await,
		}
	}

	/// what a commit changed in the given files, or in every file when none is given
	pub async fn changes_of(&self, commit: &OsStr, paths: &[&Path]) -> Result<Vec<FileDiff>, Failure> {
		match self {
			Self::Git(repository) => repository.changes_of(commit, paths).await,
			Self::Jj(repository) => repository.changes_of(commit, paths).await,
		}
	}

	/// what changed in one file of the status, where only git knows two sides of it
	pub async fn changes_in(&self, file: &FileStatus, side: Side) -> Result<Vec<FileDiff>, Failure> {
		match self {
			Self::Git(repository) => repository.changes_in(file, side).await,
			Self::Jj(repository) => repository.changes_in(file).await,
		}
	}

	/// how many lines go into the next commit, or are in the current change of jj
	pub async fn working_lines(&self) -> Result<LineCounts, Failure> {
		match self {
			Self::Git(repository) => repository.staged_lines().await,
			Self::Jj(repository) => repository.changed_lines().await,
		}
	}

	/// what the signature of each of some commits is worth, in the order they are named
	pub async fn signatures(&self, commits: &[String]) -> Result<Vec<(String, Signature)>, Failure> {
		match self {
			Self::Git(repository) => repository.signatures(commits).await,
			Self::Jj(repository) => repository.signatures(commits).await,
		}
	}

	/// what the signature of one commit is worth, with the words that say why
	pub async fn signed_by(&self, commit: &str) -> Result<SignedBy, Failure> {
		match self {
			Self::Git(repository) => repository.signed_by(commit).await,
			Self::Jj(repository) => repository.signed_by(commit).await,
		}
	}

	/// every file of a commit, or without one every file that is tracked in the working copy
	pub async fn files_of(&self, commit: Option<&str>) -> Result<Vec<PathBuf>, Failure> {
		match self {
			Self::Git(repository) => repository.files_of(commit).await,
			Self::Jj(repository) => repository.files_of(commit).await,
		}
	}

	/// the files that have every one of some words somewhere in them, in a commit, or without one in the working copy
	pub async fn files_holding(&self, words: &Query, commit: Option<&str>) -> Result<Vec<PathBuf>, Failure> {
		match self {
			Self::Git(repository) => repository.files_holding(words, commit).await,
			Self::Jj(repository) => repository.files_holding(words, commit).await,
		}
	}

	/// what one of these files holds, in the commit it was listed in or on the disk
	pub async fn file_content(&self, path: &Path, commit: Option<&str>) -> Result<Content, Failure> {
		match self {
			Self::Git(repository) => repository.file_content(path, commit).await,
			Self::Jj(repository) => repository.file_content(path, commit).await,
		}
	}

	/// a text of the working copy in the form that a diff or a blame has its lines in
	pub async fn converted(&self, path: &Path) -> Result<Vec<u8>, Failure> {
		match self {
			Self::Git(repository) => repository.converted(path).await,
			Self::Jj(repository) => repository.converted(path).await,
		}
	}

	/// one version of a file, byte for byte
	pub async fn content(&self, version: &Version) -> Result<VersionContent, Failure> {
		self.kept_by().content(version).await
	}

	/// the same, where a larger one is only measured
	pub async fn content_up_to(&self, version: &Version, limit: usize) -> Result<VersionContent, Failure> {
		self.kept_by().content_up_to(version, limit).await
	}

	/// who last changed each line of a file, as it is in the working copy or as it was in a commit
	pub async fn blame(&self, path: &Path, commit: Option<&OsStr>) -> Result<Blame, Failure> {
		match self {
			Self::Git(repository) => repository.blame(path, commit).await,
			Self::Jj(repository) => repository.blame(path, commit).await,
		}
	}

	/// opens files in the default text editor
	pub async fn open_in_editor(&self, files: Vec<PathBuf>) -> Result<(), Failure> {
		self.kept_by().open_in_editor(files).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Repository,
		crate::{
			git::{Action, FetchFrom},
			jj::{self, Target},
			sandbox::Sandbox,
			vcs::{Failure, Tool, Undoable},
		},
		smol::channel,
	};

	#[test]
	fn apply_until_test_action_of_the_other_tool_runs_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let repository = Repository::from(sandbox.open_jj(&folder));
		let ((_stop, stopped), nothing) = (channel::bounded(1), Undoable::default());
		let commands = sandbox.entries().len();
		for action in [Action::StageAll, Action::Fetch(FetchFrom::default()), Action::Undo(None)] {
			let words = format!("{action:?}");
			let applied = repository.apply_until(action.into(), None, &nothing, &stopped);
			assert_eq!(smol::block_on(applied), Err(Failure::OnlyIn(Tool::Git)), "{words}");
		}
		assert_eq!(sandbox.entries().len(), commands);
		let of_git = Repository::from(sandbox.open(&sandbox.repository("git")));
		let opened = sandbox.entries().len();
		let new = jj::Action::New(Target::Current).into();
		let applied = smol::block_on(of_git.apply_until(new, None, &nothing, &stopped));
		assert_eq!(applied, Err(Failure::OnlyIn(Tool::Jj)));
		assert_eq!(sandbox.entries().len(), opened);
	}

	#[test]
	fn is_kept_in_test_workspace_that_was_added_is_kept_where_the_first_one_is() {
		let sandbox = Sandbox::new();
		let first = sandbox.jj_repository("first");
		sandbox.jj(&first, &["workspace", "add", "../second"]);
		let second = sandbox.root().join("second");
		let [first, second] = [first, second].map(|folder| folder.canonicalize().expect("a folder"));
		for folder in [&first, &second] {
			let repository = Repository::from(sandbox.open_jj(folder));
			assert_eq!(repository.folder(), folder);
			assert_eq!((repository.is_kept_in(&first), repository.is_kept_in(&second)), (true, false));
		}
	}
}
