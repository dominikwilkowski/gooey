use {
	super::{Folder, Unusable},
	crate::{
		command::{Effect, Invocation, Runner},
		git::{Repository, Warnings},
		vcs::{Failure, Tool},
	},
	smol::fs,
	std::{
		ffi::OsString,
		fmt::{self, Display, Formatter},
		io::ErrorKind,
	},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateError {
	/// the name is not the name of one folder, so the repository could land somewhere else
	NotAFolderName,
	/// the folder that the new one goes into can't take it
	In(Unusable),
	/// something has the name already, and it is left exactly as it is
	Exists,
	NotMade(ErrorKind),
	/// the folder was made and git did not make a repository of it
	Git(Failure),
}

impl Display for CreateError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::NotAFolderName => formatter.write_str("The name has to be a single folder name, without a slash"),
			Self::In(unusable) => {
				write!(formatter, "Can't put the new repository there. {unusable}")
			}
			Self::Exists => formatter
				.write_str("Something with this name is already there. Gooey only creates a repository in a new folder"),
			Self::NotMade(kind) => write!(formatter, "Couldn't create the folder for the new repository: {kind}"),
			Self::Git(error) => error.fmt(formatter),
		}
	}
}

impl std::error::Error for CreateError {}

/// an empty repository that is about to be made
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRepository {
	/// the default folder, or the one i picked
	pub parent: Folder,
	/// the name of the folder that is made for it
	pub name: OsString,
	/// the name of the first branch, where it is not the one that my own settings say
	pub branch: Option<OsString>,
	pub tool: Tool,
}

impl NewRepository {
	/// makes the folder and has git or jj make an empty repository of it, with what my own settings say about new
	/// repositories
	pub async fn create(&self, runner: &Runner) -> Result<Folder, CreateError> {
		let folder = self.parent.child(&self.name);
		let folder = folder.ok_or(CreateError::NotAFolderName)?;
		// a folder that is missing is said to be missing, and never made anew or replaced by another one
		self.parent.usable().map_err(CreateError::In)?;
		// git starts to write before it looks at the name of the branch, and would leave a broken repository behind
		if let Some(branch) = &self.branch {
			// inside a repository `@{-1}` is a way to say "the branch before this one", and would pass
			let check = ["--git-dir=/dev/null", "check-ref-format"];
			let check = Invocation::git(Effect::Reads, self.parent.as_ref(), &check);
			let check = check.option("--branch", branch);
			let checked = Repository::read(runner, check, Warnings::SpoilTheAnswer).await;
			checked.map_err(CreateError::Git)?;
		}
		// git only ever gets a folder that this made itself a moment ago, and making it fails where anything has
		// the name, also an empty folder or a link
		fs::create_dir(&folder).await.map_err(|error| match error.kind() {
			ErrorKind::AlreadyExists => CreateError::Exists,
			kind => CreateError::NotMade(kind),
		})?;
		// the name is not passed on, both work in the folder they are started in
		let init = match self.tool {
			Tool::Git => Invocation::git(Effect::Writes, folder.as_ref(), &["init", "--quiet"]),
			Tool::Jj => Invocation::jj(Effect::Writes, folder.as_ref(), &["git", "init", "--colocate"]),
		};
		let init = match &self.branch {
			Some(branch) => init.option("--initial-branch", branch),
			None => init,
		};
		let Err(refusal) = Repository::write(runner, init).await else {
			return Ok(folder);
		};
		// the name is free again for the next try, unless git left something behind: only an empty folder is
		// ever removed
		fs::remove_dir(&folder).await.ok();
		Err(CreateError::Git(refusal))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{CreateError, NewRepository},
		crate::{
			command::{Effect, RunError},
			git::Repository,
			repository::{Folder, Unusable},
			sandbox::Sandbox,
			vcs::{Failure, Head, Tool},
		},
		std::{
			ffi::OsString,
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	impl Sandbox {
		fn new_repository(&self, parent: &Path, name: &str) -> Result<Folder, CreateError> {
			let new = NewRepository { parent: Folder::of(parent), name: OsString::from(name), branch: None, tool: Tool::Git };
			smol::block_on(new.create(self.runner()))
		}

		/// a folder for new repositories
		fn default_folder(&self) -> PathBuf {
			let parent = self.root().join("default folder");
			fs::create_dir(&parent).expect("a new folder");
			parent
		}

		/// the branch that a repository without a commit waits on
		fn unborn(&self, folder: &Path) -> Option<OsString> {
			let opened = Repository::open(folder, Arc::clone(self.runner()), &[]);
			let repository = smol::block_on(opened).expect("a repository that opens");
			assert_eq!(repository.folder(), folder);
			let status = smol::block_on(repository.status()).expect("a status");
			assert_eq!(status.files, []);
			match status.head {
				Head::Unborn { branch } => Some(branch),
				_ => None,
			}
		}
	}

	#[test]
	fn create_test_repository_of_jj_has_both_and_a_name_that_is_taken_is_left_alone() {
		let sandbox = Sandbox::new();
		let parent = sandbox.default_folder();
		let create = |name: &str| {
			let (parent, name) = (Folder::of(&parent), OsString::from(name));
			smol::block_on(NewRepository { parent, name, branch: None, tool: Tool::Jj }.create(sandbox.runner()))
		};
		let folder = create("my project").expect("made");
		let folder = AsRef::<Path>::as_ref(&folder);
		assert!(folder.join(".jj").is_dir() && folder.join(".git").is_dir());
		assert_eq!(smol::block_on(Tool::of(folder)), Some(Tool::Jj));
		assert_eq!(create("my project"), Err(CreateError::Exists));
	}

	#[test]
	fn create_test_new_folder_is_an_empty_repository_and_the_activity_log_has_the_command() {
		let sandbox = Sandbox::new();
		let parent = sandbox.default_folder();
		let made = sandbox.new_repository(&parent, "project");
		assert_eq!(made, Ok(Folder::of(parent.join("project"))));
		assert!(sandbox.unborn(&parent.join("project")).is_some());
		assert_eq!(Sandbox::names_in(&parent), ["project"]);
		assert_eq!(Sandbox::names_in(&parent.join("project")), [".git"]);
		let logged = sandbox.entries();
		let init = logged.iter().find(|entry| entry.command == "git init --quiet").expect("the command is in the log");
		assert_eq!(Path::new(&init.folder), parent.join("project"));
		assert_eq!(init.effect, Effect::Writes);
		// a second one of the same name is refused, and the first one is not made anew
		fs::write(parent.join("project/.git/description"), "mine\n").expect("written");
		assert_eq!(sandbox.new_repository(&parent, "project"), Err(CreateError::Exists));
		assert_eq!(fs::read(parent.join("project/.git/description")).expect("readable"), b"mine\n");
	}

	#[test]
	fn create_test_my_own_settings_decide_the_first_branch_and_the_kind_of_hash() {
		let sandbox = Sandbox::new();
		let parent = sandbox.default_folder();
		assert_eq!(sandbox.new_repository(&parent, "plain"), Ok(Folder::of(parent.join("plain"))));
		let format = ["rev-parse", "--show-object-format"];
		assert_eq!(sandbox.text(&parent.join("plain"), &format), "sha1");
		for setting in [["init.defaultObjectFormat", "sha256"], ["init.defaultBranch", "trunk"]] {
			let [name, value] = setting;
			sandbox.git(&parent, &["config", "--global", name, value]);
		}
		assert_eq!(sandbox.new_repository(&parent, "long hashes"), Ok(Folder::of(parent.join("long hashes"))));
		assert_eq!(sandbox.text(&parent.join("long hashes"), &format), "sha256");
		assert_eq!(sandbox.unborn(&parent.join("long hashes")), Some(OsString::from("trunk")));
		// and such a repository takes a commit like any other
		sandbox.commit(&parent.join("long hashes"), "file", "one\n");
		let commit = sandbox.text(&parent.join("long hashes"), &["rev-parse", "HEAD"]);
		assert_eq!(commit.len(), 64, "{commit}");
	}

	#[test]
	fn create_test_name_that_looks_like_an_option_or_holds_odd_signs_is_the_name_of_the_folder() {
		let sandbox = Sandbox::new();
		let parent = sandbox.default_folder();
		let names = [
			"--bare",
			"-q",
			"--template=elsewhere",
			" space at both ends ",
			"line\nfeed",
			"\u{fc}n\u{ef} c\u{f6}d\u{e9}",
			"~",
			".hidden",
		];
		for name in names {
			assert_eq!(sandbox.new_repository(&parent, name), Ok(Folder::of(parent.join(name))), "{name:?}");
			// a repository with files has its own folder for what git keeps, where one without has it all on top
			assert_eq!(Sandbox::names_in(&parent.join(name)), [".git"], "{name:?}");
			assert!(sandbox.unborn(&parent.join(name)).is_some(), "{name:?}");
		}
		assert_eq!(Sandbox::names_in(&parent).len(), names.len());
		assert_eq!(Sandbox::names_in(sandbox.root()), ["default folder", "home", "log"]);
	}

	#[test]
	fn create_test_name_that_is_not_one_folder_right_inside_makes_nothing_anywhere() {
		let sandbox = Sandbox::new();
		let parent = sandbox.default_folder();
		let outside = sandbox.root().join("outside");
		let before = Sandbox::names_in(sandbox.root());
		for name in [
			"",
			".",
			"..",
			"../outside",
			"inside/deeper",
			"inside/",
			"./inside",
			outside.to_str().expect("a name in letters"),
		] {
			assert_eq!(sandbox.new_repository(&parent, name), Err(CreateError::NotAFolderName), "{name:?}");
		}
		// a name that the disk can't hold is refused by the disk, and git is never asked
		assert_eq!(sandbox.new_repository(&parent, "zero\0byte"), Err(CreateError::NotMade(ErrorKind::InvalidInput)));
		assert_eq!(sandbox.entries(), []);
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::names_in(sandbox.root()), before);
		assert!(!parent.join(".git").exists(), "the parent became a repository");
	}

	#[test]
	fn create_test_nothing_that_is_there_already_is_made_into_a_repository_or_changed() {
		let sandbox = Sandbox::new();
		let parent = sandbox.default_folder();
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		fs::create_dir(parent.join("with work")).expect("a new folder");
		fs::write(parent.join("with work/notes"), "work\n").expect("written");
		// what the app leaves behind when it is killed between making the folder and starting git
		fs::create_dir(parent.join("empty")).expect("a new folder");
		fs::write(parent.join("a file"), "content\n").expect("written");
		symlink(&elsewhere, parent.join("link to a folder")).expect("linked");
		symlink(parent.join("nowhere"), parent.join("link to nothing")).expect("linked");
		let repository = sandbox.committed("default folder/repository", &[("file", b"1\n")]);
		let config = fs::read(repository.join(".git/config")).expect("readable");
		let commit = sandbox.text(&repository, &["rev-parse", "HEAD"]);
		let before = Sandbox::names_in(&parent);
		for name in ["with work", "empty", "a file", "link to a folder", "link to nothing", "repository"] {
			assert_eq!(sandbox.new_repository(&parent, name), Err(CreateError::Exists), "{name:?}");
		}
		assert_eq!(Sandbox::names_in(&parent), before);
		assert_eq!(Sandbox::names_in(&parent.join("with work")), ["notes"]);
		assert_eq!(Sandbox::names_in(&parent.join("empty")), [""; 0]);
		assert_eq!(Sandbox::names_in(&elsewhere), [""; 0]);
		assert_eq!(fs::read(parent.join("a file")).expect("readable"), b"content\n");
		assert!(parent.join("link to nothing").is_symlink());
		assert!(!parent.join("nowhere").exists());
		assert_eq!(fs::read(repository.join(".git/config")).expect("readable"), config);
		assert_eq!(sandbox.text(&repository, &["rev-parse", "HEAD"]), commit);
		assert!(
			sandbox.entries().iter().all(|entry| entry.command != "git init --quiet"),
			"git was started for something that was there already"
		);
	}

	#[test]
	fn create_test_folder_to_put_it_in_that_is_missing_a_file_or_closed_is_said_so_and_stays_so() {
		let sandbox = Sandbox::new();
		let missing = sandbox.root().join("missing");
		assert_eq!(sandbox.new_repository(&missing, "project"), Err(CreateError::In(Unusable::Missing)));
		assert!(missing.symlink_metadata().is_err(), "the missing folder was made anew without a word");
		let file = sandbox.root().join("file");
		fs::write(&file, "content\n").expect("written");
		assert_eq!(sandbox.new_repository(&file, "project"), Err(CreateError::In(Unusable::NotAFolder)));
		assert_eq!(fs::read(&file).expect("readable"), b"content\n");
		let closed = sandbox.default_folder();
		fs::set_permissions(&closed, Permissions::from_mode(0o500)).expect("a mode that can be set");
		let refused = sandbox.new_repository(&closed, "project");
		fs::set_permissions(&closed, Permissions::from_mode(0o700)).expect("open again for cleanup");
		assert_eq!(refused, Err(CreateError::In(Unusable::NotWritable)));
		assert_eq!(Sandbox::names_in(&closed), [""; 0]);
		// nothing was put into my home or anywhere else instead
		assert_eq!(Sandbox::names_in(&sandbox.root().join("home")), [""; 0]);
		assert_eq!(Sandbox::names_in(sandbox.root()), ["default folder", "file", "home", "log"]);
	}

	#[test]
	fn create_test_git_that_fails_leaves_the_name_free_and_removes_nothing_but_an_empty_folder() {
		let refused = |sandbox: &Sandbox| {
			let parent = sandbox.default_folder();
			let made = sandbox.new_repository(&parent, "project");
			(made, Sandbox::names_in(&parent))
		};
		let (made, left) = refused(&Sandbox::with_program("echo 'fatal: no' >&2; exit 128"));
		let Err(CreateError::Git(Failure::Refused(outcome))) = made else { panic!("{made:?}") };
		assert_eq!(outcome.errors, b"fatal: no\n");
		assert_eq!(left, [""; 0]);
		let (made, left) = refused(&Sandbox::with_program("kill -9 $$"));
		let Err(CreateError::Git(Failure::Refused(outcome))) = made else { panic!("{made:?}") };
		assert_eq!(outcome.exit, None);
		assert_eq!(left, [""; 0]);
		let (made, left) = refused(&Sandbox::with_git(PathBuf::from("/no such program")));
		assert_eq!(made, Err(CreateError::Git(Failure::Run(RunError::Start(ErrorKind::NotFound)))));
		assert_eq!(left, [""; 0]);
		// what git has started to write is for me to look at, and is never cleared away
		let half = Sandbox::with_program("mkdir .git && echo half > .git/HEAD && exit 1");
		let (made, left) = refused(&half);
		let Err(CreateError::Git(Failure::Refused(outcome))) = made else { panic!("{made:?}") };
		assert_eq!(outcome.exit, Some(1));
		assert_eq!(left, ["project"]);
		assert_eq!(fs::read(half.root().join("default folder/project/.git/HEAD")).expect("readable"), b"half\n");
	}

	#[test]
	fn create_test_first_branch_has_the_name_i_gave_and_a_bad_name_leaves_nothing() {
		let sandbox = Sandbox::new();
		// a folder inside a repository that has a branch before the one that is checked out
		let parent = sandbox.with_other_branch("outer");
		for branch in ["other", "main"] {
			sandbox.git(&parent, &["checkout", "--quiet", branch]);
		}
		let create = |name: &str, branch: &str| {
			let new = NewRepository {
				parent: Folder::of(&parent),
				name: OsString::from(name),
				branch: Some(OsString::from(branch)),
				tool: Tool::Git,
			};
			smol::block_on(new.create(sandbox.runner()))
		};
		assert!(create("project", "trunk/one").is_ok());
		assert_eq!(sandbox.unborn(&parent.join("project")), Some(OsString::from("trunk/one")));
		for branch in ["two words", "--bare", "a..b", "@{-1}"] {
			let made = create("other", branch);
			assert!(matches!(made, Err(CreateError::Git(Failure::Refused(_)))), "{made:?}");
			assert!(!parent.join("other").exists(), "{branch}");
		}
	}
}
