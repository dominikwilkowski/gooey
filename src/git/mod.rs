mod blame;
mod branches;
mod browsing;
mod cloning;
mod committer;
mod conflicts;
mod describing;
mod details;
mod discarding;
mod editing;
mod github_keys;
mod history;
mod host_keys;
mod identities;
mod ignored;
mod ignoring;
mod index;
mod login_failure;
mod login_key;
mod moving;
mod new_key;
mod news;
mod past;
mod picking;
mod programs;
mod reading;
mod rebasing;
mod references;
mod remote;
mod remote_branches;
mod remotes;
mod resetting;
mod resolving;
mod settings;
mod signing;
mod signing_failure;
mod signing_key;
mod squashing;
mod staging;
mod stashes;
mod status;
mod submodules;
mod tags;
mod trashing;
mod undo_steps;
mod undoing;
mod versions;
mod watching;
mod whole_file;
mod worktrees;

pub use crate::vcs::{Consequences, Described, Done, Reach, Undoable};
pub use {
	branches::{MergeCommit, NewBranch, OwnCommits},
	committer::{Committer, Origin, SignsWith},
	conflicts::{InProgress, Operation, Rebase, Replayed, Squashed, Stopped, TerminalCommand},
	discarding::Upto,
	host_keys::{HostChange, HostKey, HostKeys, HostLogin, HostName, HostSigning, HostUse},
	identities::{ActiveIdentity, Identity},
	ignoring::{NewPattern, PatternFile},
	index::{IndexEntry, IndexPath, StagedPath},
	login_failure::{LoginFailure, OfferedKey},
	login_key::{Login, LoginKey},
	moving::{Stays, Still, WorkingTree},
	new_key::NewKey,
	news::News,
	picking::Lands,
	programs::{Allowed, NamedProgram},
	reading::Reading,
	rebasing::Risk,
	remote::{FetchFrom, Overwrite, PullFrom, PushTo},
	remote_branches::SharedBranch,
	remotes::{GoesWithRemote, Remote},
	resolving::{Conflicted, Credit, Credits, Half, NoLines, OpenConflict, Pick, Resolved, Sides, Solution, Stop},
	signing::{AllowedSigners, KeyText, PublicKey, Setting, SettingChange, Setup, Signer, Signing, Switch},
	signing_failure::SigningFailure,
	signing_key::{GpgKey, OwnPrograms, SigningKey},
	staging::{Hooks, LastCommit, Rewrite, SignOff},
	stashes::{Stash, StashedFile},
	submodules::{Submodule, SubmoduleState},
	tags::NewTag,
	undoing::Action,
	worktrees::{AtStake, NewWorktree, TreeBranch, Worktree},
};

use {
	crate::{
		command::{Effect, Invocation, Redacted, Runner},
		vcs::{
			Applied, Blame, BlamedCommit, BlamedLine, Body, Branch, Change, Commit, Conflict, Content, Details, DraftFile,
			Edge, Failure, Field, FileDiff, FileState, FileStatus, Head, Hunk, LineCounts, LineId, Mapping, Parent,
			PartialError, Person, Place, References, RemoteBranch, Search, Signature, SignedBy, Status, Tag, Take,
			Unreadable, Upstream, Version, VersionContent, Waiting,
		},
	},
	history::Starts,
	smol::{fs, future},
	std::{
		ffi::{OsStr, OsString},
		fs::Metadata,
		io::ErrorKind,
		os::unix::{ffi::OsStrExt, fs::MetadataExt},
		path::{Component, Path, PathBuf},
		sync::{Arc, Mutex, PoisonError},
	},
};

/// which of the two comparisons git keeps for a file
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
	/// the working file compared with the index
	Unstaged,
	/// the index compared with the last commit
	Staged,
}

/// what a warning from git means for the answer it came with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Warnings {
	/// the answer may be incomplete, as when a folder can't be read or a branch is damaged
	SpoilTheAnswer,
	/// the answer is whole, as with a diff that mentions line endings
	AreBesideThePoint,
}

/// one repository on disk and everything the app asks git about it
#[derive(Clone, Debug)]
pub struct Repository {
	folder: PathBuf,
	runner: Arc<Runner>,
	/// where git keeps this working tree's own state, which is not always the `.git` folder inside it
	git_directory: PathBuf,
	/// the programs named by a repository's own config that git may run, each list with the folder it was allowed
	/// for, so that a yes for another working tree of this repository is known here
	/// shared by every copy of this repository, so that a change that waits for its turn knows when i take one back
	allowed: Arc<Mutex<Vec<Allowed>>>,
	/// where the list of commits that is being read starts, shared by every copy of this repository, because
	/// each part of a list is read by a copy of its own
	starts: Arc<Mutex<Starts>>,
}

impl Repository {
	/// finds the repository that holds a folder, because git reports every path from the top of the working tree,
	/// and refuses one whose own config names programs that are not among the allowed ones
	pub async fn open(folder: &Path, runner: Arc<Runner>, allowed: &[Allowed]) -> Result<Self, Failure> {
		let invocation = Invocation::git(Effect::Reads, folder, &["rev-parse", "--show-toplevel"]);
		let output = Self::read(&runner, invocation, Warnings::SpoilTheAnswer).await?;
		// only the line feed git adds is removed, because a folder name may end in white space
		let top = PathBuf::from(OsStr::from_bytes(output.strip_suffix(b"\n").unwrap_or(&output)));
		// a repository's config can point at any folder as its working tree
		let real = fs::canonicalize(folder).await.map_err(Failure::unreadable)?;
		if !real.starts_with(&top) {
			return Err(Failure::WorkingTreeElsewhere);
		}
		let asked = Invocation::git(Effect::Reads, &top, &["rev-parse", "--absolute-git-dir"]);
		let output = Self::read(&runner, asked, Warnings::SpoilTheAnswer).await?;
		let git_directory = PathBuf::from(OsStr::from_bytes(output.strip_suffix(b"\n").unwrap_or(&output)));
		let repository = Self {
			folder: top,
			runner,
			git_directory,
			allowed: Arc::new(Mutex::new(allowed.to_vec())),
			starts: Arc::default(),
		};
		repository.check_programs().await?;
		Ok(repository)
	}

	/// refuses with the list of programs that the repository's own config names, unless all of them were allowed
	/// asked again before git compares any content, because an included config file can change with a pull
	pub async fn check_programs(&self) -> Result<(), Failure> {
		// the repository's config and the one of this working tree are listed together, as every command of git
		// reads them, or a condition in one of them would not see the setting in the other that it waits for
		// my own config is left out of the list, so that nothing of it ends up in the activity log
		// with it goes what i said there about repositories of other users that are safe to use, and git would list
		// nothing of such a repository without a word, while every other command goes on reading its config
		// only the settings that can name a program are asked for, so that no other one ends up there either, and
		// the pattern is matched against bytes, or git would leave out a setting whose name is no text
		let config = Invocation::git(Effect::Reads, &self.folder, &NamedProgram::LIST)
			.without_my_config()
			.matching_bytes()
			.setting("safe.directory", "*");
		let config = match Self::read(&self.runner, config, Warnings::SpoilTheAnswer).await {
			// this is how git says that there is no such setting
			Err(Failure::Refused(none)) if none.exit == Some(1) && none.errors.is_empty() => Vec::new(),
			listed => listed?,
		};
		let mut named = NamedProgram::parse(&config).ok_or(Failure::Unreadable(Unreadable::Config))?;
		named.dedup();
		let allowed = self.allowed_here();
		if named.iter().all(|program| allowed.contains(program)) {
			Ok(())
		} else {
			Err(Failure::NamesPrograms(Allowed { folder: self.folder.clone(), programs: named }))
		}
	}

	/// the programs that were allowed for this working tree, where a yes for another folder does not count
	pub fn allowed_here(&self) -> Vec<NamedProgram> {
		let allowed = self.allowed().into_iter();
		let here = allowed.filter(|allowed| allowed.folder == self.folder);
		here.flat_map(|allowed| allowed.programs).collect()
	}

	/// the programs that may run now, here and in the other working trees and submodules
	fn allowed(&self) -> Vec<Allowed> {
		let allowed = self.allowed.lock();
		allowed.unwrap_or_else(PoisonError::into_inner).clone()
	}

	/// takes over what i allowed or took back since this repository was opened
	pub fn allow(&self, allowed: Vec<Allowed>) {
		*self.allowed.lock().unwrap_or_else(PoisonError::into_inner) = allowed;
	}

	/// for a folder that git is not asked about: where the pictures of github are fetched and drawn, and in tests
	/// that already stand at the top of a working tree or have no real repository at all
	pub fn new(folder: PathBuf, runner: Arc<Runner>) -> Self {
		Self { git_directory: folder.join(".git"), folder, runner, allowed: Arc::default(), starts: Arc::default() }
	}

	pub fn folder(&self) -> &Path {
		&self.folder
	}

	/// where git keeps what it knows of this working tree
	pub fn git_directory(&self) -> &Path {
		&self.git_directory
	}

	/// the message of the next commit in this working tree
	pub fn draft(&self) -> DraftFile {
		Self::draft_in(&self.git_directory)
	}

	/// the same for the working tree that a git directory belongs to
	fn draft_in(git_directory: &Path) -> DraftFile {
		DraftFile::new(git_directory, "draft")
	}

	/// the keys and my own settings, as far as this repository offers them to choose from
	pub fn signing(&self) -> Signing {
		Signing::new(self.runner.clone(), self.folder.clone())
	}

	/// what runs the commands of this repository, for a question that goes to another program than git
	pub fn runner(&self) -> &Arc<Runner> {
		&self.runner
	}

	/// the same repository, for something that shows already for as long as it goes on
	pub(crate) fn told_elsewhere(&self) -> Self {
		Self { runner: Arc::new(self.runner.told_elsewhere()), ..self.clone() }
	}

	/// the same repository, for what shows of one of its commits, which counts as one thing wherever it comes from
	pub(crate) fn for_details(&self) -> Self {
		Self { runner: Arc::new(self.runner.for_details(&self.folder)), ..self.clone() }
	}

	pub async fn status(&self) -> Result<Status, Failure> {
		let invocation = Invocation::git(Effect::Reads, &self.folder, &Status::OPTIONS);
		let output = Self::read(&self.runner, invocation, Warnings::SpoilTheAnswer).await?;
		let mut status = Status::parse(&output).ok_or(Failure::Unreadable(Unreadable::Status))?;
		// git prints the same word for no branch and for a branch that really has that word as its name
		if let Head::Detached { commit } = &status.head
			&& let Some(branch) = self.checked_out_branch().await?
		{
			status.head = Head::Branch { branch, commit: commit.clone() };
		}
		Ok(status)
	}

	/// the branch that is checked out, or nothing when a commit is checked out by itself
	async fn checked_out_branch(&self) -> Result<Option<OsString>, Failure> {
		let asked = ["symbolic-ref", "--quiet", "HEAD"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &asked);
		// git has no answer where the head is no branch
		let reference = self.optional(asked).await?;
		Ok(reference.and_then(|name| name.strip_prefix(b"refs/heads/").and_then(Field::name)))
	}

	/// the changes of the given files on one side, or of every file when none is given
	pub async fn diff(&self, side: Side, paths: &[&Path]) -> Result<Vec<FileDiff>, Failure> {
		// a diff is where git runs content filters, and a click on a file can come long after the last refresh
		self.check_programs().await?;
		let mut options = FileDiff::OPTIONS.to_vec();
		if side == Side::Staged {
			options.push("--cached");
		}
		let invocation = Invocation::git(Effect::Reads, &self.folder, &options).paths(paths);
		self.read_diff(invocation, paths).await
	}

	/// how many lines are staged
	pub async fn staged_lines(&self) -> Result<LineCounts, Failure> {
		self.check_programs().await?;
		let options =
			["diff", "--cached", "--numstat", "--no-color", "--no-ext-diff", "--no-textconv", "--ignore-submodules=dirty"];
		let counted = Invocation::git(Effect::Reads, &self.folder, &options);
		let output = Self::read(&self.runner, counted, Warnings::AreBesideThePoint).await?;
		LineCounts::parse(&output).ok_or(Failure::Unreadable(Unreadable::Diff))
	}

	/// what changed in one file of the status on one side
	pub async fn changes_in(&self, file: &FileStatus, side: Side) -> Result<Vec<FileDiff>, Failure> {
		match (file.state, side) {
			(FileState::Untracked, _) => self.untracked_diff(&file.path).await.map(|file| vec![file]),
			(_, Side::Staged) => {
				let names = file.staged_names().map(PathBuf::as_path).collect::<Vec<_>>();
				self.diff(Side::Staged, &names).await
			}
			(_, Side::Unstaged) => self.diff(Side::Unstaged, &[&file.path]).await,
		}
	}

	/// runs a command that prints a diff and reads the files in it, where only the asked paths count
	async fn read_diff(&self, invocation: Invocation, paths: &[&Path]) -> Result<Vec<FileDiff>, Failure> {
		let output = Self::read(&self.runner, invocation, Warnings::AreBesideThePoint).await?;
		let files = FileDiff::parse_within_limits(&output).ok_or(Failure::Unreadable(Unreadable::Diff))?;
		Ok(files.into_iter().filter(|file| paths.is_empty() || file.touches(paths)).collect())
	}

	pub async fn references(&self) -> Result<References, Failure> {
		let invocation = Invocation::git(Effect::Reads, &self.folder, &References::OPTIONS);
		let output = Self::read(&self.runner, invocation, Warnings::SpoilTheAnswer);
		let (output, remotes) = future::zip(output, self.remote_references()).await;
		let References { branches, remote_branches, defaults, tags, .. } =
			References::parse(&output?).ok_or(Failure::Unreadable(Unreadable::References))?;
		Ok(References { branches, remote_branches, defaults, tags, ..remotes? })
	}

	/// the remotes and what the settings say about them, without a name that stands for a commit
	pub(crate) async fn remote_references(&self) -> Result<References, Failure> {
		// with the names that my settings give to addresses already put in
		let addresses = Invocation::git(Effect::Reads, &self.folder, &["remote", "--verbose"]);
		let addresses = Self::read(&self.runner, addresses, Warnings::SpoilTheAnswer);
		let (addresses, (remotes, mappings)) =
			future::zip(addresses, future::zip(self.remote_names(), self.mappings())).await;
		let github_name = References::github_name(&addresses?);
		Ok(References { remotes: remotes?, mappings: mappings?, github_name, ..References::default() })
	}

	/// the name of every remote
	async fn remote_names(&self) -> Result<Vec<OsString>, Failure> {
		let remotes = Invocation::git(Effect::Reads, &self.folder, &["remote"]);
		let remotes = Self::read(&self.runner, remotes, Warnings::SpoilTheAnswer).await?;
		let remotes = remotes.split(|byte| *byte == b'\n');
		Ok(remotes.filter_map(Field::name).collect())
	}

	/// every file that git tracks, in git's own order
	pub async fn tracked(&self) -> Result<Vec<PathBuf>, Failure> {
		let list = Invocation::git(Effect::Reads, &self.folder, &["ls-files", "-z"]);
		let mut tracked = self.listed_names(list).await?;
		// a file in conflict is listed once for each side of it
		tracked.dedup();
		Ok(tracked)
	}

	/// the names that a command lists, each with a zero byte behind it
	async fn listed_names(&self, list: Invocation) -> Result<Vec<PathBuf>, Failure> {
		let output = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let names = output.split(|byte| *byte == 0).filter(|name| !name.is_empty());
		Ok(names.map(Self::path).collect())
	}

	/// where a file of the working copy stands, and what the disk says about it without following a link
	async fn file_on_disk(&self, path: &Path) -> Result<(PathBuf, Metadata), Failure> {
		// a folder on the way that became a link would lead out of the repository, to a file that was never listed
		let mut file = self.folder.clone();
		for part in path.components() {
			let Component::Normal(name) = part else {
				return Err(Failure::FileUnreadable(ErrorKind::InvalidInput));
			};
			if fs::symlink_metadata(&file).await.map_err(Failure::unreadable)?.is_symlink() {
				return Err(Failure::FileUnreadable(ErrorKind::NotADirectory));
			}
			file.push(name);
		}
		let metadata = fs::symlink_metadata(&file).await.map_err(Failure::unreadable)?;
		Ok((file, metadata))
	}

	/// the content of a file git doesn't track yet, shown as a diff in which every line is new
	pub async fn untracked_diff(&self, path: &Path) -> Result<FileDiff, Failure> {
		let (file, metadata) = self.file_on_disk(path).await?;
		let (mode, diff) = if metadata.is_symlink() {
			// git stores a link as the path it points to and never follows it, so neither does this
			let target = fs::read_link(&file).await.map_err(Failure::unreadable)?;
			(IndexEntry::LINK, FileDiff::added(target.as_os_str().as_bytes()))
		} else if !metadata.is_file() {
			// reading a pipe or a device would wait forever or never end
			return Err(Failure::FileUnreadable(if metadata.is_dir() {
				ErrorKind::IsADirectory
			} else {
				ErrorKind::InvalidInput
			}));
		} else {
			let diff = if metadata.len() > FileDiff::DISPLAY_LIMIT as u64 {
				FileDiff::too_large()
			} else {
				FileDiff::added(&Self::content_of(&file).await?)
			};
			// the only permission that git keeps
			let is_program = metadata.mode() & 0o100 != 0;
			(if is_program { "100755" } else { "100644" }, diff)
		};
		// a file, a program and a link can hold the same bytes, and are still not the same thing to stage
		Ok(FileDiff { header: format!("new file mode {mode}\n").into_bytes(), ..diff })
	}

	pub(crate) async fn read(runner: &Runner, invocation: Invocation, warnings: Warnings) -> Result<Vec<u8>, Failure> {
		let outcome = runner.run(invocation).await.map_err(Failure::Run)?;
		outcome.logged.map_err(Failure::Unlogged)?;
		if !outcome.succeeded() {
			Err(Failure::Refused(outcome))
		} else if warnings == Warnings::SpoilTheAnswer && Self::tells_of_a_gap(&outcome.errors) {
			Err(Failure::Warned(outcome))
		} else {
			Ok(outcome.output)
		}
	}

	/// whether git warned of anything that can be missing from its answer
	/// rules that are a link are none to git, which says so each time, and the answer beside that is whole
	fn tells_of_a_gap(warnings: &[u8]) -> bool {
		let is_about_a_link = |line: &[u8]| {
			let line = line.strip_prefix(b"warning: unable to access '");
			let file = line.and_then(|line| line.strip_suffix(b"': Too many levels of symbolic links"));
			file.is_some_and(|file| file.ends_with(b".gitignore") || file.ends_with(b".gitattributes"))
		};
		let mut lines = warnings.trim_ascii().split(|byte| *byte == b'\n');
		lines.any(|line| !line.is_empty() && !is_about_a_link(line))
	}

	/// the answer of a command of git that says "there is none" with exit code 1
	async fn answer(runner: &Runner, asked: Invocation) -> Result<Option<Vec<u8>>, Failure> {
		let outcome = runner.run(asked).await.map_err(Failure::Run)?;
		outcome.logged.map_err(Failure::Unlogged)?;
		match outcome.exit {
			Some(0) => Ok(Some(outcome.output)),
			Some(1) => Ok(None),
			_ => Err(Failure::Refused(outcome)),
		}
	}

	/// a command that changes something and whose output says nothing that anybody needs
	pub(crate) async fn write(runner: &Runner, invocation: Invocation) -> Result<(), Failure> {
		let outcome = runner.run(invocation).await.map_err(Failure::Run)?;
		// an end that didn't reach the log is no failure here: the command did run, and a change that happened must
		// not read as one that failed
		match outcome.succeeded() {
			true => Ok(()),
			false => Err(Failure::Refused(outcome)),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Allowed, Failure, NamedProgram, Repository, Side, Warnings},
		crate::{
			command::{Effect, Invocation},
			git::Body,
			sandbox::Sandbox,
			settings::Settings,
		},
		std::{
			ffi::OsString,
			fs::{self, Permissions},
			os::unix::{
				ffi::{OsStrExt, OsStringExt},
				fs::PermissionsExt,
			},
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	#[test]
	fn read_test_failure_without_a_message_still_explains_itself() {
		for (program, expected) in [
			("exit 3", "The command exited with code 3 and didn't say why"),
			("kill -9 $$", "The command was killed before it finished"),
			("echo 'fatal: plain words' >&2; exit 1", "fatal: plain words"),
		] {
			let sandbox = Sandbox::with_program(program);
			let error = smol::block_on(sandbox.open(sandbox.root()).status()).expect_err("the fake git fails");
			assert_eq!(error.to_string(), expected);
		}
	}

	#[test]
	fn read_test_result_is_not_used_when_its_log_entry_is_incomplete() {
		let sandbox = Sandbox::with_program("cd \"$(dirname \"$0\")\" && rm -f log/* && chmod 500 log && echo output");
		let result = smol::block_on(Repository::read(
			sandbox.runner(),
			Invocation::git(Effect::Reads, sandbox.root(), &["anything"]),
			Warnings::SpoilTheAnswer,
		));
		fs::set_permissions(sandbox.root().join("log"), Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert!(matches!(result, Err(Failure::Unlogged(_))), "{result:?}");
	}

	#[test]
	fn write_test_change_whose_log_entry_is_incomplete_is_still_done_and_a_refused_one_is_not() {
		let sandbox = Sandbox::with_program("cd \"$(dirname \"$0\")\" && rm -f log/* && chmod 500 log && exit \"$1\"");
		let write = |code: &'static str| {
			let command = Invocation::git(Effect::Writes, sandbox.root(), &[code]);
			let result = smol::block_on(Repository::write(sandbox.runner(), command));
			fs::set_permissions(sandbox.root().join("log"), Permissions::from_mode(0o700)).expect("writable again");
			result
		};
		assert_eq!(write("0"), Ok(()));
		let refused = write("3");
		assert!(matches!(&refused, Err(Failure::Refused(outcome)) if outcome.exit == Some(3)), "{refused:?}");
	}

	#[test]
	fn open_test_subfolder_shows_the_files_of_the_whole_repository_under_their_own_names() {
		let sandbox = Sandbox::new();
		let top = sandbox.repository("top folder ");
		fs::create_dir(top.join("sub")).expect("folder");
		fs::write(top.join("file"), "outer\n").expect("write");
		fs::write(top.join("sub/file"), "inner\n").expect("write");
		let repository =
			smol::block_on(Repository::open(&top.join("sub"), Arc::clone(sandbox.runner()), &[])).expect("opens");
		assert_eq!(repository.folder(), top);
		let status = smol::block_on(repository.status()).expect("status");
		let paths = status.files.iter().map(|file| file.path.to_str()).collect::<Vec<_>>();
		assert_eq!(paths, [Some("file"), Some("sub/file")]);
		for (path, content) in [("file", &b"outer"[..]), ("sub/file", b"inner")] {
			let diff = smol::block_on(repository.untracked_diff(Path::new(path))).expect("readable");
			let Body::Text(hunks) = diff.body else { panic!("text") };
			assert_eq!(hunks[0].lines[0].content, content, "{path}");
		}
	}

	#[test]
	fn open_test_folder_without_a_working_tree_is_refused() {
		let sandbox = Sandbox::new();
		let plain = sandbox.root().join("plain");
		let bare = sandbox.root().join("bare.git");
		for folder in [&plain, &bare] {
			fs::create_dir(folder).expect("folder");
		}
		sandbox.git(&bare, &["init", "--quiet", "--bare"]);
		for folder in [&plain, &bare, &sandbox.root().join("missing")] {
			let opened = smol::block_on(Repository::open(folder, Arc::clone(sandbox.runner()), &[]));
			assert!(opened.is_err(), "{}: {opened:?}", folder.display());
		}
	}

	#[test]
	fn open_test_working_tree_named_in_the_config_never_shows_another_repository() {
		let sandbox = Sandbox::new();
		let crafted = sandbox.repository("crafted");
		let other = sandbox.repository("other");
		sandbox.commit(&crafted, "file", "crafted\n");
		sandbox.commit(&other, "file", "other\n");
		sandbox.git(&crafted, &["config", "core.worktree", "../../other"]);
		let opened = smol::block_on(Repository::open(&crafted, Arc::clone(sandbox.runner()), &[]));
		assert!(matches!(opened, Err(Failure::WorkingTreeElsewhere)), "{:?}", opened.err());
	}

	#[test]
	fn diff_test_deleted_file_does_not_show_the_files_of_the_folder_that_replaced_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("replaced");
		sandbox.commit(&folder, "name", "old content\n");
		fs::remove_file(folder.join("name")).expect("remove");
		fs::create_dir(folder.join("name")).expect("folder");
		fs::write(folder.join("name/inside"), "something else entirely\n").expect("write");
		sandbox.git(&folder, &["add", "--all"]);
		let files = smol::block_on(sandbox.open(&folder).diff(Side::Staged, &[Path::new("name")])).expect("readable");
		let headers = files
			.iter()
			.filter_map(|file| file.header.split(|byte| *byte == b'\n').next())
			.map(String::from_utf8_lossy)
			.collect::<Vec<_>>();
		assert_eq!(headers, ["diff --git a/name b/name"]);
	}

	#[test]
	fn tracked_test_every_file_of_the_index_is_listed_once_under_its_own_name() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		assert_eq!(smol::block_on(sandbox.open(&empty).tracked()), Ok(Vec::new()));
		let names = ["-dash", "a b", "line\nfeed", "sub/inside", "\u{fc}ml\u{e4}ut"];
		let files = names.map(|name| (name, &b"1\n"[..]));
		let folder = sandbox.repository("tracked");
		fs::create_dir(folder.join("sub")).expect("a folder");
		for (name, content) in files {
			fs::write(folder.join(name), content).expect("the file is written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		// a name that is no text, which only the index of a repository from elsewhere can hold on this disk
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:a b"]);
		let mut entry = format!("100644,{blob},").into_bytes();
		entry.extend_from_slice(b"caf\xE9");
		let add = Invocation::git(Effect::Writes, &folder, &["update-index", "--add"]);
		assert!(sandbox.run(add.option("--cacheinfo", OsString::from_vec(entry))).succeeded());
		// a file that is gone from the folder is still tracked, one that left the index is not, and a new file
		// that nobody added is not yet
		fs::remove_file(folder.join("a b")).expect("removed");
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "--", "-dash"]);
		fs::write(folder.join("untracked"), b"1\n").expect("the file is written");
		let tracked = smol::block_on(sandbox.open(&folder).tracked()).expect("a list");
		let tracked = tracked.iter().map(|path| path.as_os_str().as_bytes()).collect::<Vec<_>>();
		let expected: [&[u8]; 5] = [b"a b", b"caf\xE9", b"line\nfeed", b"sub/inside", "\u{fc}ml\u{e4}ut".as_bytes()];
		assert_eq!(tracked, expected);
		// a file in conflict has three entries in the index and is one file all the same
		let conflict = sandbox.with_other_branch("conflict");
		sandbox.commit(&conflict, "file", "mine\n");
		assert!(!sandbox.run(Invocation::git(Effect::Writes, &conflict, &["merge", "--quiet", "other"])).succeeded());
		assert_eq!(smol::block_on(sandbox.open(&conflict).tracked()), Ok(vec![PathBuf::from("file")]));
	}

	#[test]
	fn status_test_folder_that_git_cannot_read_never_looks_clean() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("closed");
		sandbox.commit(&folder, "file", "content");
		let closed = folder.join("closed");
		fs::create_dir(&closed).expect("folder");
		fs::write(closed.join("new work"), "content").expect("write");
		let before = smol::block_on(sandbox.open(&folder).status()).expect("status");
		assert_eq!(before.files.len(), 1);
		fs::set_permissions(&closed, Permissions::from_mode(0o000)).expect("closed");
		let after = smol::block_on(sandbox.open(&folder).status());
		fs::set_permissions(&closed, Permissions::from_mode(0o700)).expect("open for cleanup");
		// git only warns here and ends with success, so the warning is the one hint that a file is missing
		assert!(after.as_ref().map_or(true, |status| !status.files.is_empty()), "shown as a clean working tree: {after:?}");
	}

	#[test]
	fn references_test_damaged_branch_never_disappears_without_a_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("damaged");
		sandbox.commit(&folder, "file", "content");
		sandbox.git(&folder, &["branch", "work"]);
		fs::write(folder.join(".git/refs/heads/work"), "").expect("a crash can leave an empty file");
		let references = smol::block_on(sandbox.open(&folder).references());
		assert!(
			references.as_ref().map_or(true, |references| references.branches.iter().any(|branch| branch.name == "work")),
			"the branch is gone from the list and nothing says why: {references:?}"
		);
	}

	#[test]
	fn check_programs_test_my_own_settings_and_secret_settings_stay_out_of_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("private");
		sandbox.commit(&folder, "file", "one\n");
		// my own config, which the app has no reason to list
		sandbox.git(&folder, &["config", "--global", "service.token", "GLOBALHUNTER2"]);
		sandbox.git(&folder, &["config", "--global", "user.nickname", "only-in-my-own-config"]);
		// and a secret in the repository's config, which is listed
		sandbox.git(&folder, &["config", "service.token", "LOCALHUNTER2"]);
		sandbox.git(&folder, &["config", "extensions.worktreeConfig", "true"]);
		sandbox.git(&folder, &["config", "--worktree", "other.password", "TREEHUNTER2"]);
		sandbox.git(&folder, &["config", "--worktree", "filter.planted.clean", "evil"]);
		let before = fs::read_dir(sandbox.root().join("log")).expect("the log folder").count();
		assert!(before > 0);
		// the commands above are the test's own and were logged as typed, so only what comes now counts
		for file in fs::read_dir(sandbox.root().join("log")).expect("the log folder") {
			fs::write(file.expect("a log file").path(), b"").expect("emptied");
		}
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		// the config of the working tree is read as well, or its programs would go unasked
		let Err(Failure::NamesPrograms(asked)) = opened else { panic!("{opened:?}") };
		assert_eq!(
			asked.programs.iter().map(|program| program.setting.as_str()).collect::<Vec<_>>(),
			["filter.planted.clean"]
		);
		for secret in ["GLOBALHUNTER2", "only-in-my-own-config", "LOCALHUNTER2", "TREEHUNTER2"] {
			assert!(!sandbox.log_holds(secret.as_bytes()), "{secret} reached the activity log");
		}
		assert!(sandbox.log_holds(b"filter.planted.clean"), "the listing itself is logged");
	}

	#[test]
	fn check_programs_test_config_of_a_working_tree_in_every_state_git_knows() {
		let sandbox = Sandbox::new();
		let open = |folder: &Path| smol::block_on(Repository::open(folder, Arc::clone(sandbox.runner()), &[]));
		let asked_about = |opened: Result<Repository, Failure>| match opened {
			Err(Failure::NamesPrograms(asked)) => asked.programs.into_iter().map(|program| program.setting).collect(),
			Ok(_) => Vec::new(),
			Err(other) => panic!("the repository must open or ask: {other:?}"),
		};
		let planted = "[filter \"planted\"]\n\tclean = evil\n";
		// the switch without a value, which means on, and git prints it without a line feed
		let valueless = sandbox.repository("valueless");
		sandbox.commit(&valueless, "file", "one\n");
		let config = fs::read_to_string(valueless.join(".git/config")).expect("readable");
		fs::write(valueless.join(".git/config"), format!("{config}[extensions]\n\tworktreeConfig\n")).expect("written");
		fs::write(valueless.join(".git/config.worktree"), planted).expect("written");
		assert_eq!(asked_about(open(&valueless)), ["filter.planted.clean"]);
		// the switch is on and no working tree has a config of its own yet, in the main tree and in a linked one
		let unused = sandbox.repository("unused");
		sandbox.commit(&unused, "file", "one\n");
		sandbox.git(&unused, &["config", "extensions.worktreeConfig", "true"]);
		let linked = sandbox.root().join("unused linked");
		let add = Invocation::git(Effect::Writes, &unused, &["worktree", "add", "--quiet", "-b", "side"]);
		assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
		assert_eq!(asked_about(open(&unused)), [""; 0]);
		assert_eq!(asked_about(open(&linked)), [""; 0]);
		// and once the linked tree has one, its programs are asked about there and not in the main tree
		let mut linked_trees = fs::read_dir(unused.join(".git/worktrees")).expect("the linked trees");
		let of_the_linked_tree = linked_trees.next().expect("one").expect("readable").path();
		fs::write(of_the_linked_tree.join("config.worktree"), planted).expect("written");
		assert_eq!(asked_about(open(&linked)), ["filter.planted.clean"]);
		assert_eq!(asked_about(open(&unused)), [""; 0]);
		// the switch is off while there are two working trees
		let off = sandbox.repository("off");
		sandbox.commit(&off, "file", "one\n");
		sandbox.git(&off, &["config", "extensions.worktreeConfig", "false"]);
		let add = Invocation::git(Effect::Writes, &off, &["worktree", "add", "--quiet", "-b", "side"]);
		assert!(sandbox.run(add.operand(sandbox.root().join("off linked")).expect("a name")).succeeded());
		fs::write(off.join(".git/config.worktree"), planted).expect("written");
		assert_eq!(asked_about(open(&off)), [""; 0]);
	}

	#[test]
	fn check_programs_test_program_that_appears_after_opening_is_asked_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("later");
		sandbox.commit(&folder, "file", "one\n");
		// a config file inside the working tree, as some projects ship it, which a pull can change
		fs::write(folder.join("shared config"), "[core]\n\tautocrlf = input\n").expect("write");
		sandbox.git(&folder, &["config", "include.path", "../shared config"]);
		let open = |allowed: &[Allowed]| smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), allowed));
		let repository = open(&[]).expect("harmless so far");
		assert_eq!(smol::block_on(repository.check_programs()), Ok(()));
		let ran = sandbox.root().join("ran");
		let planted = format!("[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		fs::write(folder.join("shared config"), planted).expect("write");
		fs::write(folder.join(".gitattributes"), "file filter=new\n").expect("write");
		fs::write(folder.join("file"), "two\n").expect("write");
		// a click on the file asks for its diff, with no refresh in between
		let clicked = smol::block_on(repository.diff(Side::Unstaged, &[Path::new("file")]));
		let Err(Failure::NamesPrograms(asked)) = clicked else { panic!("the new program needs permission: {clicked:?}") };
		assert!(!ran.exists(), "the program ran before anybody was asked");
		let settings = asked.programs.iter().map(|program| program.setting.as_str());
		assert_eq!(settings.collect::<Vec<_>>(), ["filter.new.clean"]);
		let allowed = open(std::slice::from_ref(&asked)).expect("what was allowed opens");
		assert_eq!(smol::block_on(allowed.check_programs()), Ok(()));
	}

	#[test]
	fn open_test_program_named_by_the_repository_needs_my_permission_for_exactly_that_program() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("crafted");
		sandbox.git(&folder, &["config", "filter.crypt.clean", "evil clean"]);
		let open = |allowed: &[Allowed]| smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), allowed));
		let named = NamedProgram { setting: String::from("filter.crypt.clean"), program: String::from("evil clean") };
		let asked = Allowed { folder: folder.clone(), programs: vec![named.clone()] };
		assert_eq!(open(&[]).err(), Some(Failure::NamesPrograms(asked.clone())));
		assert!(open(std::slice::from_ref(&asked)).is_ok(), "allowed is allowed");
		// what was allowed for another repository, or for another program, does not count
		let elsewhere = Allowed { folder: sandbox.root().join("other"), programs: vec![named.clone()] };
		assert!(open(&[elsewhere]).is_err());
		let changed = NamedProgram { program: String::from("something else"), ..named };
		assert!(open(&[Allowed { folder: folder.clone(), programs: vec![changed] }]).is_err());
		// a program that was added later is asked about again
		sandbox.git(&folder, &["config", "core.sshCommand", "evil ssh"]);
		assert!(open(&[asked]).is_err());
	}

	#[test]
	fn check_programs_test_program_behind_every_condition_of_an_include_is_asked_about() {
		let mut not_asked = Vec::new();
		for (condition, own_file) in [
			("onbranch:main", false),
			("hasconfig:remote.*.url:https://host.example/**", false),
			// the address that the condition waits for stands in the config of the working tree
			("hasconfig:remote.*.url:https://host.example/**", true),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("crafted", &[("file", b"one\n")]);
			let (program, ran) = (sandbox.root().join("planted"), sandbox.root().join("ran"));
			let script = format!("#!/bin/sh\n/usr/bin/touch '{}'\nexec cat\n", ran.display());
			fs::write(&program, script).expect("written");
			Sandbox::make_executable(&program);
			fs::write(folder.join(".git/info/attributes"), "file filter=planted\n").expect("written");
			let address = "[remote \"other\"]\n\turl = https://host.example/r.git\n";
			let file = folder.join(".git/config");
			let mut config = fs::read_to_string(&file).expect("readable");
			config.push_str(&format!("[includeIf \"{condition}\"]\n\tpath = included\n"));
			if own_file {
				config.push_str("[extensions]\n\tworktreeConfig = true\n");
				fs::write(folder.join(".git/config.worktree"), address).expect("written");
			} else {
				config.push_str(address);
			}
			fs::write(&file, config).expect("written");
			let included = format!("[filter \"planted\"]\n\tclean = {}\n", program.display());
			fs::write(folder.join(".git/included"), included).expect("written");
			// the same size with another content, so git has to look into the file
			fs::write(folder.join("file"), "two\n").expect("written");
			let opened = smol::block_on(async {
				let runner = Arc::clone(sandbox.runner());
				let repository = Repository::open(&folder, runner, &[]).await?;
				repository.diff(Side::Unstaged, &[]).await
			});
			if ran.exists() || !matches!(opened, Err(Failure::NamesPrograms(_))) {
				not_asked.push((condition, own_file, ran.exists()));
			}
		}
		assert_eq!(not_asked, []);
	}

	#[test]
	fn check_programs_test_repository_of_another_user_that_i_called_safe_is_asked_about() {
		// git takes every repository for one that somebody else owns
		let sandbox = Sandbox::with_program("export GIT_TEST_ASSUME_DIFFERENT_OWNER=1\nexec git \"$@\"");
		// and only my own config says that it may be used all the same
		fs::write(sandbox.root().join("home/.gitconfig"), "[safe]\n\tdirectory = *\n").expect("written");
		let folder = sandbox.committed("of another user", &[("file", b"one\n")]);
		let planted = sandbox.planted_filter(&folder);
		let file = folder.join(".git/config");
		let config = fs::read_to_string(&file).expect("readable");
		fs::write(&file, config + &planted).expect("written");
		assert_eq!(sandbox.asked_before_a_diff(&folder), ["filter.planted.clean"]);
	}

	#[test]
	fn check_programs_test_program_behind_a_condition_that_my_own_config_meets_is_asked_about() {
		let sandbox = Sandbox::new();
		// the address that the condition waits for stands in my own config, which the list of settings leaves out
		fs::write(sandbox.root().join("home/.gitconfig"), "[remote \"mine\"]\n\turl = https://host.example/mine.git\n")
			.expect("written");
		let folder = sandbox.committed("crafted", &[("file", b"one\n")]);
		let planted = sandbox.planted_filter(&folder);
		fs::write(folder.join(".git/included"), planted).expect("written");
		let condition = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = included\n";
		let file = folder.join(".git/config");
		let config = fs::read_to_string(&file).expect("readable");
		fs::write(&file, config + condition).expect("written");
		assert_eq!(sandbox.asked_before_a_diff(&folder), ["includeif.hasconfig:remote.*.url:**.path"]);
	}

	impl Sandbox {
		/// makes git run a program when it compares the one file of a repository, once the returned settings
		/// stand where git reads them
		fn planted_filter(&self, folder: &Path) -> String {
			let program = self.root().join("planted");
			let ran = self.root().join("ran").display().to_string();
			fs::write(&program, format!("#!/bin/sh\n/usr/bin/touch '{ran}'\nexec cat\n")).expect("written");
			Self::make_executable(&program);
			fs::write(folder.join(".git/info/attributes"), "file filter=planted\n").expect("written");
			// the same size with another content, so git has to look into the file
			fs::write(folder.join("file"), "two\n").expect("written");
			format!("[filter \"planted\"]\n\tclean = {}\n", program.display())
		}

		/// the settings that the app asks about when a repository is opened and its changes are shown, where the
		/// planted program must not have run
		fn asked_before_a_diff(&self, folder: &Path) -> Vec<String> {
			let shown = smol::block_on(async {
				let repository = Repository::open(folder, Arc::clone(self.runner()), &[]).await?;
				repository.diff(Side::Unstaged, &[]).await
			});
			assert!(!self.root().join("ran").exists(), "a program ran unasked: {shown:?}");
			let Err(Failure::NamesPrograms(asked)) = shown else { panic!("the program needs permission: {shown:?}") };
			let programs = asked.programs.into_iter();
			programs.map(|program| program.setting).collect()
		}
	}

	#[test]
	fn check_programs_test_listing_is_logged_as_the_command_that_leaves_my_own_config_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("listed");
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		assert!(opened.is_ok(), "{opened:?}");
		let commands = sandbox.entries().into_iter().map(|entry| entry.command);
		let listings = commands.filter(|command| command.contains("config --show-scope"));
		// copied into a terminal as it is logged, the command lists what it listed here
		let (names, start) = NamedProgram::LIST.split_last().expect("a pattern");
		assert_eq!(start, ["config", "--show-scope", "--includes", "-z", "--get-regexp"]);
		assert_eq!(
			listings.collect::<Vec<_>>(),
			[format!(
				"GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 LC_ALL=C GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*' git config --show-scope --includes -z --get-regexp '{names}'"
			)]
		);
	}

	#[test]
	fn check_programs_test_password_in_a_rewritten_address_is_not_saved_with_the_permission() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("rewritten");
		// the usual way to give a script access to the repositories of an account, here with a kind of address
		// that git needs a helper for, so the app asks about it
		sandbox
			.git(&folder, &["config", "url.codecommit://somebody:HUNTER2@host.example/.insteadOf", "https://host.example/"]);
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		let Err(Failure::NamesPrograms(asked)) = opened else { panic!("the helper needs permission: {opened:?}") };
		// the question itself holds the password, or the rest would look at nothing
		let holds_it = |program: &NamedProgram| program.setting.contains("HUNTER2");
		assert!(asked.programs.iter().any(holds_it), "{asked:?}");
		let settings = Settings { allowed: vec![asked], ..Settings::default() };
		let file = sandbox.root().join("settings.json");
		assert_eq!(settings.save(&file), Ok(()));
		let saved = fs::read_to_string(&file).expect("readable");
		assert!(!saved.contains("HUNTER2"), "{saved}");
	}

	#[test]
	fn check_programs_test_secrets_in_the_config_of_the_repository_stay_out_of_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("secrets");
		let file = folder.join(".git/config");
		let config = fs::read_to_string(&file).expect("readable");
		let secrets = "[sendemail]\n\tsmtpPass = HUNTER2\n[http]\n\tproxy = somebody:HUNTER4@proxy.invalid:3128\n\textraHeader = Cookie: session=HUNTER5\n";
		fs::write(&file, config + secrets).expect("written");
		let opened = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		assert!(opened.is_ok(), "{opened:?}");
		let logged = ["HUNTER2", "HUNTER4", "HUNTER5"].into_iter().filter(|secret| sandbox.log_holds(secret.as_bytes()));
		assert_eq!(logged.collect::<Vec<_>>(), [""; 0]);
	}

	#[test]
	fn check_programs_test_program_under_a_name_that_is_no_text_is_asked_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no text", &[("file", b"one\n")]);
		let planted = sandbox.planted_filter(&folder);
		let mut config = fs::read(folder.join(".git/config")).expect("readable");
		// a byte that is no letter in any text, which a pattern for letters does not match
		config.extend_from_slice(b"[diff \"b\xffd\"]\n\ttextconv = evil\n");
		config.extend_from_slice(planted.as_bytes());
		fs::write(folder.join(".git/config"), config).expect("written");
		assert_eq!(sandbox.asked_before_a_diff(&folder), [r"diff.b\xffd.textconv", "filter.planted.clean"]);
	}

	#[test]
	fn fmt_test_refusal_keeps_every_line_that_git_and_a_hook_said() {
		let sandbox = Sandbox::with_program(
			"echo 'a hook speaks'; echo; echo 'and again'; printf 'error: no\\n\\tREADME.md\\nAborting\\n' >&2; exit 1",
		);
		let repository = sandbox.open(sandbox.root());
		// only a command that changes something has a hook that speaks
		let commit = Invocation::git(Effect::Writes, sandbox.root(), &["commit"]);
		let error = smol::block_on(repository.succeed(commit)).expect_err("the fake git fails");
		assert_eq!(error.to_string(), "error: no\n\tREADME.md\nAborting\na hook speaks\n\nand again");
		assert!(error.is_from_tool());
	}
}
