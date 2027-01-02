mod action;
mod beginning;
mod blame;
mod browsing;
mod committer;
mod details;
mod dropping;
mod evolution;
mod files;
mod history;
mod names;
mod naming;
mod operations;
mod parts;
mod pushing;
mod reading;
mod repairing;
mod resolving;
mod revsets;
mod rewriting;
mod stranded;
mod workspaces;

use {
	crate::{
		command::{Effect, Invocation, Runner},
		git::{self, Allowed, Warnings},
		vcs::{DraftFile, Failure, Field, Tool},
	},
	history::Listed,
	operations::Moves,
	reading::LastSave,
	smol::{fs, future},
	std::{
		collections::BTreeMap,
		ffi::OsStr,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		sync::{Arc, Mutex},
	},
};
pub use {
	action::{Action, Moved, Target},
	committer::{Committer, Configured},
	dropping::{Dropped, Landing, Place, Way},
	evolution::Evolved,
	files::Restored,
	naming::{Named, Naming, Remoting},
	operations::{Operation, Step},
	parts::{Part, Parts},
	pushing::{How, Offer, Outgoing, Push},
	reading::{HeldBack, LeftOut, Reading, Saved},
	repairing::{About, Fix, Onto, Trouble, Version},
	resolving::{Above, Choices, Conflicts, InConflict, Label, Opened, Resolution, Solved},
	revsets::{Revset, Revsets},
	rewriting::{Rewriting, Seen},
	stranded::{Cause, Found, Stranded},
	workspaces::{Leaving, NewWorkspace},
};

/// one repository of jj on disk and everything the app asks jj about it
#[derive(Clone, Debug)]
pub struct Repository {
	/// the same repository for git, which jj keeps its commits in
	git: git::Repository,
	/// the list of commits that is being read, shared by every copy of this repository, because each part of a list is
	/// read by a copy of its own
	listed: Arc<Mutex<Option<Listed>>>,
	last_save: Arc<Mutex<Option<LastSave>>>,
	/// the ways back of what was done here, because jj knows the commands of an action only one by one
	made: Arc<Mutex<Vec<Step>>>,
	/// what operations moved, as far as jj had to be asked
	moves: Arc<Mutex<BTreeMap<String, Moves>>>,
}

impl Repository {
	/// the setting for how large a new file may be
	const NEW_FILES: &'static str = "snapshot.max-new-file-size";
	/// the setting for which new files get into a change by themselves, and what it says for every one
	const AUTO_TRACK: &'static str = "snapshot.auto-track";
	const ALL_FILES: &'static str = "all()";

	/// finds the repository that holds a folder, and refuses one that git can't be asked about too
	pub async fn open(folder: &Path, runner: Arc<Runner>, allowed: &[Allowed]) -> Result<Self, Failure> {
		let jj = runner.jj();
		// a bare name is what is left where none was found
		if !jj.is_absolute() {
			return Err(Failure::NoJj(folder.to_path_buf()));
		}
		runner.release_of(Tool::Jj, &jj).await.map_err(Failure::Jj)?;
		let root = Self::read(&runner, Invocation::jj(Effect::Reads, folder, &["root"])).await?;
		// only the line feed jj adds is removed, because a folder name may end in white space
		let root = PathBuf::from(OsStr::from_bytes(root.strip_suffix(b"\n").unwrap_or(&root)));
		// git would go on looking further up, and find another repository there
		if fs::symlink_metadata(root.join(".git")).await.is_err() {
			return Err(Failure::NotColocated(root));
		}
		Ok(Self {
			git: git::Repository::open(&root, runner, allowed).await?,
			listed: Arc::default(),
			last_save: Arc::default(),
			made: Arc::default(),
			moves: Arc::default(),
		})
	}

	/// has jj put the git that a repository keeps inside of its own folder beside that one, where git finds it
	/// jj saves the edited files into the current change first, as it does with every command of mine
	pub async fn colocate(folder: &Path, runner: &Arc<Runner>) -> Result<(), Failure> {
		let asked = Invocation::jj(Effect::Writes, folder, &["git", "colocation", "enable"]);
		// the app opens no repository like that, so nothing else of it can be at work there
		let outcome = Self::run_to_the_end(runner, asked, future::pending(), ()).await?;
		if outcome.succeeded() { Ok(()) } else { Err(Failure::Refused(outcome)) }
	}

	/// for what only git can answer, such as what a signature is worth
	pub fn git(&self) -> &git::Repository {
		&self.git
	}

	/// the description of a change that jj doesn't have yet, by all of its letters, or of one version by its hash where
	/// the change has several
	pub fn draft(&self, change: &str) -> DraftFile {
		DraftFile::new(self.git.git_directory(), &format!("draft-{change}"))
	}

	pub fn folder(&self) -> &Path {
		self.git.folder()
	}

	/// the same repository, for something that shows already for as long as it goes on
	pub(crate) fn told_elsewhere(&self) -> Self {
		Self { git: self.git.told_elsewhere(), ..self.clone() }
	}

	/// the same repository, for what shows of one of its commits, which counts as one thing wherever it comes from
	pub(crate) fn for_details(&self) -> Self {
		Self { git: self.git.for_details(), ..self.clone() }
	}

	/// what a command of jj answers, which also says things that are no part of the answer, such as a hint
	async fn read(runner: &Runner, asked: Invocation) -> Result<Vec<u8>, Failure> {
		git::Repository::read(runner, asked, Warnings::AreBesideThePoint).await
	}

	/// a command that only reads, in this repository
	async fn ask(&self, asked: impl FnOnce(&Path) -> Invocation) -> Result<Vec<u8>, Failure> {
		Self::read(self.git.runner(), asked(self.folder())).await
	}

	/// what stands for one commit in a revset, which is only ever named by its hash, and for the current change
	/// without one
	fn revset(commit: Option<&OsStr>) -> Result<String, Failure> {
		let Some(commit) = commit else {
			return Ok(String::from("@"));
		};
		let hash = Field::hash(commit.as_bytes()).ok_or(Failure::NoSuchCommit)?;
		Ok(format!("commit_id({hash})"))
	}

	/// whether this is the first commit of all, which every repository of jj has and which git has never heard of
	fn is_root(commit: &str) -> bool {
		commit.bytes().all(|digit| digit == b'0')
	}

	/// what a setting of jj is in this repository
	async fn configured(&self, name: &'static str) -> Result<String, Failure> {
		let asked = |folder: &Path| Invocation::jj(Effect::Reads, folder, &["config", "get", name]);
		Ok(String::from(String::from_utf8_lossy(&self.ask(asked).await?).trim()))
	}

	/// how large a new file may be to get into a change by itself, as the config of jj says it
	pub async fn new_file_size(runner: &Runner) -> Result<String, Failure> {
		let size = Invocation::jj(Effect::Reads, runner.log().folder(), &["config", "get", Self::NEW_FILES]);
		Ok(String::from(String::from_utf8_lossy(&Self::read(runner, size).await?).trim()))
	}

	/// writes another size into my own config of jj, which counts for every repository and in the terminal too
	pub async fn set_new_file_size(runner: &Runner, size: &'static str) -> Result<(), Failure> {
		let set = ["config", "set", "--user", Self::NEW_FILES, size];
		Self::read(runner, Invocation::jj(Effect::Writes, runner.log().folder(), &set)).await.map(drop)
	}

	/// one file as it is named from the top of the repository, in the language of jj for files
	fn fileset(file: &Path) -> String {
		format!("root-file:{}", Invocation::quoted(&file.to_string_lossy()))
	}

	/// a template of some parts with a zero byte between them, which no name and no message can hold
	fn template(parts: &[&str]) -> String {
		parts.join(" ++ \"\\0\" ++ ")
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Repository,
		crate::{
			sandbox::Sandbox,
			vcs::{Failure, Tool},
		},
		std::{
			fs,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	impl Sandbox {
		fn opened_jj(&self, folder: &Path) -> Result<PathBuf, Failure> {
			let opened = smol::block_on(Repository::open(folder, self.runner().clone(), &[]));
			opened.map(|repository| repository.folder().to_path_buf())
		}
	}

	#[test]
	fn open_test_folder_inside_and_second_workspace_open_as_what_they_are_in() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj_commit(&folder, "a");
		sandbox.jj(&folder, &["workspace", "add", "../second"]);
		let second = sandbox.root().join("second");
		let inside = folder.join("deep/er");
		fs::create_dir_all(&inside).expect("a folder");
		let link = sandbox.root().join("link");
		symlink(&inside, &link).expect("a link");
		let real = |folder: &Path| fs::canonicalize(folder).expect("a folder");
		for (asked, expected) in [(&folder, &folder), (&inside, &folder), (&link, &folder), (&second, &second)] {
			assert_eq!(sandbox.opened_jj(asked), Ok(real(expected)), "{}", asked.display());
			assert_eq!(smol::block_on(Tool::of(asked)), Some(Tool::Jj), "{}", asked.display());
		}
	}

	#[test]
	fn of_test_nearest_repository_says_which_tool_it_is() {
		let sandbox = Sandbox::new();
		let of = |folder: &Path| smol::block_on(Tool::of(folder));
		let outer = sandbox.jj_repository("outer");
		let inner = sandbox.repository("outer/inner");
		fs::create_dir(inner.join("deep")).expect("a folder");
		assert_eq!((of(&outer), of(&inner), of(&inner.join("deep"))), (Some(Tool::Jj), Some(Tool::Git), Some(Tool::Git)));
		assert_eq!(of(sandbox.root()), None);
		assert_eq!(of(&sandbox.root().join("gone")), None);
	}

	#[test]
	fn open_test_repository_that_keeps_its_git_to_itself_is_refused_also_inside_of_one_of_git() {
		let sandbox = Sandbox::new();
		sandbox.jj_repository("config");
		let outer = sandbox.repository("outer");
		let folder = outer.join("apart");
		fs::create_dir(&folder).expect("a folder");
		sandbox.jj(&folder, &["git", "init", "--no-colocate"]);
		let refused = sandbox.opened_jj(&folder);
		assert!(matches!(&refused, Err(Failure::NotColocated(root)) if root.ends_with("outer/apart")), "{refused:?}");
	}

	#[test]
	fn open_test_without_a_jj_that_can_be_used_it_says_why() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("alone");
		let none = Arc::new(sandbox.runner_with_search_path(""));
		let refused = smol::block_on(Repository::open(&folder, none.clone(), &[])).expect_err("no jj");
		assert_eq!(refused, Failure::NoJj(folder.clone()));
		none.use_jj(sandbox.program_at("old/jj", "echo 'jj 0.47.0'"));
		let refused = smol::block_on(Repository::open(&folder, none, &[])).expect_err("an old jj");
		assert_eq!(refused.to_string(), "This is jj 0.47.0, and Gooey needs 0.48.0 or newer");
	}

	#[test]
	fn open_test_programs_that_the_config_of_git_names_need_a_yes_here_too() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("programs");
		sandbox.git(&folder, &["config", "filter.odd.clean", "touch ran"]);
		let refused = sandbox.opened_jj(&folder);
		let Err(Failure::NamesPrograms(asked)) = refused else { panic!("{refused:?}") };
		let allowed = smol::block_on(Repository::open(&folder, sandbox.runner().clone(), &[asked]));
		assert!(allowed.is_ok(), "{allowed:?}");
	}
}
