use {
	super::{Invocation, Outcome, RunError, Runner},
	crate::vcs::Tool,
	smol::Timer,
	std::{
		collections::BTreeSet,
		env,
		fmt::{self, Display, Formatter},
		path::{Path, PathBuf},
		time::Duration,
	},
};

/// the three numbers of a release of git or of jj
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Release([u32; 3]);

impl Release {
	/// the oldest one that has everything the app uses
	pub fn oldest(tool: Tool) -> Self {
		Self(match tool {
			// 2.98 writes `MERGE_LABELS`, without which a conflict can show the lines of one side under the name of
			// another, and 2.54 refuses to bring a staged file back from a stash beside another staged one, and takes
			// that one out of the index all the same
			Tool::Git => [2, 98, 0],
			// the one that everything was tried with, because jj still changes its commands between releases
			Tool::Jj => [0, 48, 0],
		})
	}

	/// what a program says about itself, as in `git version 2.54.0 (Apple Git-157)` or `jj 0.48.0`
	fn parse(tool: Tool, output: &[u8]) -> Option<Self> {
		let name = match tool {
			Tool::Git => "git version ",
			Tool::Jj => "jj ",
		};
		let words = str::from_utf8(output).ok()?.strip_prefix(name)?;
		let mut numbers = words.split_whitespace().next()?.split('.');
		let mut number = || numbers.next()?.parse::<u32>().ok();
		// one that somebody built can have a word in the place of the last number
		Some(Self([number()?, number()?, number().unwrap_or_default()]))
	}
}

impl Display for Release {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let Self([major, minor, patch]) = self;
		write!(formatter, "{major}.{minor}.{patch}")
	}
}

/// why a file can't be the git or the jj that the app uses
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryError {
	Run(RunError),
	/// the program was started and did not come to an end
	Hangs,
	NoVersion(Tool),
	TooOld(Tool, Release),
	/// a folder without both programs of openssh, or with one that does not say its version
	NoOpenSsh,
}

impl Display for BinaryError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Run(error) => error.fmt(formatter),
			Self::Hangs => formatter.write_str("This program started but didn't answer in time"),
			Self::NoVersion(tool) => {
				write!(formatter, "This program didn't answer with a {tool} version. The activity log shows what it said")
			}
			Self::TooOld(tool, version) => {
				write!(formatter, "This is {tool} {version}, and Gooey needs {} or newer", Release::oldest(*tool))
			}
			Self::NoOpenSsh => formatter
				.write_str("There's no working OpenSSH in this folder. Gooey needs ssh and ssh-keygen from the same folder"),
		}
	}
}

impl std::error::Error for BinaryError {}

/// finding and checking the git and the jj that the app uses
impl Runner {
	/// where homebrew and xcode put git, because an app that was started from the finder has a short search path
	const USUAL_FOLDERS: [&'static str; 5] = [
		"/opt/homebrew/bin",
		"/usr/local/bin",
		"/usr/bin",
		"/Library/Developer/CommandLineTools/usr/bin",
		"/Applications/Xcode.app/Contents/Developer/usr/bin",
	];
	/// long enough for the first start of a program, which the system checks for harm
	const PATIENCE: Duration = Duration::from_secs(10);

	/// the files on this mac that may be a git or a jj, the ones on the search path first, and none of them is started
	pub fn candidates(&self, tool: Tool) -> Vec<PathBuf> {
		match tool {
			// the git of macos is an old one and all that the short search path of the finder has, so it waits for its
			// turn among the usual places, behind the one of homebrew
			Tool::Git => {
				let usual = Self::USUAL_FOLDERS.map(PathBuf::from);
				let mine = env::split_paths(self.search_path()).filter(|folder| folder != "/usr/bin");
				Self::candidates_in(tool, mine.chain(usual))
			}
			// jj also comes from cargo, which puts it into a folder of my home
			Tool::Jj => {
				let cargo = self.home().map(|home| home.join(".cargo/bin"));
				Self::candidates_in(tool, env::split_paths(&self.with_homebrew).chain(cargo))
			}
		}
	}

	/// the git or the jj that runs, which is only a name where none was found
	pub fn used(&self, tool: Tool) -> PathBuf {
		match tool {
			Tool::Git => self.git(),
			Tool::Jj => self.jj(),
		}
	}

	/// a program that is there under two names is listed once, under the first of them and not as the file behind a
	/// link, because homebrew removes that file with every update
	fn candidates_in(tool: Tool, folders: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
		let mut seen = BTreeSet::new();
		folders
			// an empty entry of a search path is the folder the app was started in, where the runner starts nothing
			.filter(|folder| folder.is_absolute())
			.map(|folder| folder.join(tool.program()))
			.filter(|program| program.is_file())
			.filter(|program| program.canonicalize().is_ok_and(|file| seen.insert(file)))
			.collect()
	}

	/// the version of a git or a jj, once it is sure that the file is one and that it is new enough
	pub async fn release_of(&self, tool: Tool, program: &Path) -> Result<Release, BinaryError> {
		let asked = Invocation::version_of(program, &self.log.folder);
		let outcome = self.answer_in_time(asked).await?;
		let version = outcome.succeeded().then(|| Release::parse(tool, &outcome.output));
		match version.flatten() {
			None => Err(BinaryError::NoVersion(tool)),
			Some(version) if version < Release::oldest(tool) => Err(BinaryError::TooOld(tool, version)),
			Some(version) => Ok(version),
		}
	}

	/// what a program answers that may never come to an end, and is ended then
	/// the answer waits until nothing of the program runs anymore, so the log has what it said and how it ended
	/// gh is the exception: nothing tells it to end, so the answer waits until it does so by itself
	pub async fn answer_in_time(&self, asked: Invocation) -> Result<Outcome, BinaryError> {
		let mut late = false;
		let patience = async {
			Timer::after(Self::PATIENCE).await;
			late = true;
		};
		let outcome = self.run_until(asked, patience).await;
		match late {
			true => Err(BinaryError::Hangs),
			false => outcome.map_err(BinaryError::Run),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{BinaryError, Release},
		crate::{
			command::{ActivityLog, Effect, Invocation, RunError, Runner},
			sandbox::{Random, Sandbox},
			vcs::Tool,
		},
		smol::future,
		std::{
			env,
			ffi::OsString,
			fs,
			io::ErrorKind,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
			time::{Duration, Instant},
		},
	};

	impl Sandbox {
		/// a program in a folder of its own, which is made if it is not there
		pub(crate) fn program_at(&self, place: &str, script: &str) -> PathBuf {
			let program = self.root().join(place);
			fs::create_dir_all(program.parent().expect("a folder")).expect("folders");
			fs::write(&program, format!("#!/bin/sh\n{script}\n")).expect("written");
			Self::make_executable(&program);
			program
		}

		fn version_of(&self, program: &Path) -> Result<Release, BinaryError> {
			smol::block_on(self.runner().release_of(Tool::Git, program))
		}

		pub(crate) fn runner_with_search_path(&self, path: &str) -> Runner {
			let log = ActivityLog::open(&self.root().join("log")).expect("the log opens");
			Runner::confined(PathBuf::from("git"), log, self.root(), OsString::from(path))
		}

		/// a folder of the sandbox by the way that leads to it from the folder the tests run in, which is not its
		/// whole path, and going up from the top of the disk stays there
		pub(crate) fn the_way_to(&self, name: &str) -> PathBuf {
			let here = env::current_dir().expect("the folder of the tests");
			let up = here.components().map(|_| "..").collect::<PathBuf>();
			let folder = self.root().join(name);
			up.join(folder.strip_prefix("/").expect("a whole path"))
		}
	}

	#[test]
	fn parse_test_every_way_git_writes_its_version_and_nothing_else() {
		for (output, expected) in [
			("git version 2.98.0\n", Some([2, 98, 0])),
			("git version 2.54.0 (Apple Git-157)\n", Some([2, 54, 0])),
			("git version 2.45.1.windows.1\n", Some([2, 45, 1])),
			("git version 2.46.0-rc1\n", Some([2, 46, 0])),
			("git version 2.47.GIT\n", Some([2, 47, 0])),
			("git version 2.51.2.541.gabcdef0\n", Some([2, 51, 2])),
			("git version 10.0.12\n", Some([10, 0, 12])),
			("", None),
			("git version", None),
			("git version \n", None),
			("git version 3\n", None),
			("git version two.45.0\n", None),
			("git version 2.99999999999999999999.0\n", None),
			("git-lfs/3.4.0 (GitHub; darwin arm64; go 1.21.1)\n", None),
			("gh version 2.62.0 (2026-11-14)\n", None),
			("usage: git version 2.98.0\n", None),
		] {
			assert_eq!(Release::parse(Tool::Git, output.as_bytes()), expected.map(Release), "{output:?}");
		}
		assert_eq!(Release::parse(Tool::Git, b"git version 2.98.0 \xFF"), None);
	}

	#[test]
	fn parse_test_jj_says_its_version_also_where_it_was_built_from_its_source() {
		for (output, expected) in [
			("jj 0.48.0\n", Some([0, 48, 0])),
			("jj 0.49.0-dev-abc123\n", Some([0, 49, 0])),
			("jj 1.0.0-0123456789abcdef\n", Some([1, 0, 0])),
			("jj\n", None),
			("jjui 0.9.1\n", None),
			("git version 2.98.0\n", None),
		] {
			assert_eq!(Release::parse(Tool::Jj, output.as_bytes()), expected.map(Release), "{output:?}");
		}
		assert_eq!(Release::parse(Tool::Git, b"jj 0.48.0"), None);
	}

	#[test]
	fn candidates_test_jj_of_cargo_comes_behind_the_others_and_is_the_one_that_runs_where_it_is_alone() {
		let sandbox = Sandbox::new();
		let cargo = sandbox.program_at("home/.cargo/bin/jj", "true");
		let alone = sandbox.runner_with_search_path("");
		assert_eq!(alone.candidates(Tool::Jj), std::slice::from_ref(&cargo));
		assert_eq!(alone.jj(), cargo);
		let mine = sandbox.program_at("mine/jj", "true");
		let runner = sandbox.runner_with_search_path(&mine.with_file_name("").to_string_lossy());
		assert_eq!(runner.candidates(Tool::Jj), [mine.clone(), cargo.clone()]);
		assert_eq!(runner.jj(), mine);
		// a choice stays one, also while its file is gone
		let gone = sandbox.root().join("gone/jj");
		runner.use_jj(gone.clone());
		assert_eq!(runner.used(Tool::Jj), gone);
		fs::remove_file(cargo).expect("removed");
		assert_eq!(alone.jj(), PathBuf::from("jj"));
	}

	#[test]
	fn release_of_test_installed_jj_is_new_enough_and_one_before_it_is_not() {
		let sandbox = Sandbox::new();
		let runner = sandbox.runner();
		let installed = smol::block_on(runner.release_of(Tool::Jj, &runner.jj()));
		assert!(installed.is_ok(), "the tests need jj: {installed:?}");
		let old = sandbox.program_at("old/jj", "echo 'jj 0.47.0'");
		let refused = smol::block_on(runner.release_of(Tool::Jj, &old)).expect_err("too old");
		assert_eq!(refused.to_string(), "This is jj 0.47.0, and Gooey needs 0.48.0 or newer");
	}

	#[test]
	fn parse_test_random_output_never_panics() {
		let mut random = Random(45);
		for length in 0..2000 {
			let noise = random.bytes(b"0129. \n-\xFFg", length % 40);
			Release::parse(Tool::Git, &[b"git version ", noise.as_slice()].concat());
			Release::parse(Tool::Git, &noise);
		}
	}

	#[test]
	fn candidates_in_test_only_files_named_git_each_once_and_under_the_name_that_an_update_keeps() {
		let sandbox = Sandbox::new();
		let trace = sandbox.root().join("ran");
		let leaves_a_trace = format!("touch '{}'", trace.display());
		let cellar = sandbox.program_at("Cellar/git/2.98.0/bin/git", &leaves_a_trace);
		let spaced = sandbox.program_at("my own tools/git", &leaves_a_trace);
		let folder = |name: &str| sandbox.root().join(name);
		for name in ["bin", "again", "dangling", "empty", "holds a folder/git"] {
			fs::create_dir_all(folder(name)).expect("a folder");
		}
		symlink(&cellar, folder("bin/git")).expect("a link");
		symlink(&cellar, folder("again/git")).expect("a link");
		symlink(folder("gone"), folder("dangling/git")).expect("a link");
		let names = ["empty", "missing", "dangling", "holds a folder", "bin", "again", "my own tools", "bin"];
		assert_eq!(Runner::candidates_in(Tool::Git, names.into_iter().map(folder)), [folder("bin/git"), spaced]);
		assert!(!trace.exists(), "a file was started just to be listed");
	}

	#[test]
	fn candidates_in_test_folder_that_is_not_named_in_full_is_never_searched() {
		let sandbox = Sandbox::new();
		let mine = sandbox.program_at("mine/git", "true");
		// an empty entry of a search path is the folder the app was started in, where the runner starts nothing,
		// and a git that is found there first hides the same file under its whole name
		let folders = [PathBuf::new(), sandbox.the_way_to("mine"), sandbox.root().join("mine")];
		assert_eq!(Runner::candidates_in(Tool::Git, folders.into_iter()), [mine]);
	}

	#[test]
	fn candidates_test_usual_places_are_searched_behind_the_search_path_and_relative_ones_never() {
		let sandbox = Sandbox::new();
		let mine = sandbox.program_at("mine/git", "true");
		let path = format!(".:src::{}", sandbox.root().join("mine").display());
		let runner = sandbox.runner_with_search_path(&path);
		assert_eq!(runner.search_path(), sandbox.root().join("mine"));
		let found = runner.candidates(Tool::Git);
		assert_eq!(found[0], mine);
		// every mac has this one
		assert!(found.contains(&PathBuf::from("/usr/bin/git")), "{found:?}");
		let nothing = sandbox.runner_with_search_path("").candidates(Tool::Git);
		assert_eq!(nothing, found[1..]);
	}

	#[test]
	fn candidates_test_git_of_macos_comes_behind_every_other_one_of_the_search_path() {
		let sandbox = Sandbox::new();
		let mine = sandbox.program_at("mine/git", "true");
		let path = format!("/usr/bin:{}", sandbox.root().join("mine").display());
		let found = sandbox.runner_with_search_path(&path).candidates(Tool::Git);
		assert_eq!(found[0], mine);
		let folders = found.iter().filter_map(|git| git.parent());
		let folders = folders.collect::<Vec<_>>();
		let place = |name: &str| folders.iter().position(|folder| *folder == Path::new(name));
		let macos = place("/usr/bin").expect("every mac has this one");
		assert!(place("/opt/homebrew/bin").is_none_or(|homebrew| homebrew < macos));
	}

	#[test]
	fn release_of_test_oldest_that_works_is_taken_and_the_one_before_it_is_not() {
		let sandbox = Sandbox::new();
		let answers = |version: &str| {
			let script = format!("echo 'git version {version}'");
			sandbox.version_of(&sandbox.program_at("with spaces/ünï git", &script))
		};
		assert_eq!(answers("2.98.0"), Ok(Release([2, 98, 0])));
		assert_eq!(answers("3.0.0"), Ok(Release([3, 0, 0])));
		let too_old = BinaryError::TooOld(Tool::Git, Release([2, 97, 9]));
		assert_eq!(answers("2.97.9"), Err(too_old));
		assert_eq!(too_old.to_string(), "This is Git 2.97.9, and Gooey needs 2.98.0 or newer");
	}

	#[test]
	fn release_of_test_files_that_are_no_git_are_told_apart() {
		let sandbox = Sandbox::new();
		let plain = sandbox.root().join("plain");
		fs::write(&plain, "git version 2.98.0\n").expect("written");
		let folder = sandbox.root().join("folder");
		fs::create_dir(&folder).expect("a folder");
		let start = |kind| Err(BinaryError::Run(RunError::Start(kind)));
		assert_eq!(sandbox.version_of(&sandbox.root().join("gone")), start(ErrorKind::NotFound));
		assert_eq!(sandbox.version_of(&plain), start(ErrorKind::PermissionDenied));
		assert_eq!(sandbox.version_of(&folder), start(ErrorKind::PermissionDenied));
		for script in [
			"true",
			"head -c 100000 /dev/urandom",
			"echo 'gh version 2.62.0'",
			// says the right words and that something went wrong
			"echo 'git version 2.98.0'; exit 1",
			"echo 'git version 2.98.0' >&2",
			"kill -9 $$",
		] {
			let program = sandbox.program_at("other program", script);
			assert_eq!(sandbox.version_of(&program), Err(BinaryError::NoVersion(Tool::Git)), "{script}");
		}
	}

	#[test]
	fn release_of_test_relative_path_is_never_looked_up_anywhere() {
		let sandbox = Sandbox::new();
		let trace = sandbox.root().join("ran");
		// in the folder that the question is asked in, and one that the tests themselves run in
		let script = format!("touch '{}'; echo 'git version 2.98.0'", trace.display());
		sandbox.program_at("log/tools/git", &script);
		sandbox.program_at("log/git", &script);
		for path in ["tools/git", "./git", "git", ""] {
			assert_eq!(
				sandbox.version_of(Path::new(path)),
				Err(BinaryError::Run(RunError::Start(ErrorKind::NotFound))),
				"{path:?}"
			);
		}
		assert!(!trace.exists());
	}

	#[test]
	fn release_of_test_program_that_never_answers_is_given_up_on_and_ended() {
		let sandbox = Sandbox::new();
		let beat = sandbox.root().join("beat");
		let script = Sandbox::beats(&format!("'{}'", beat.display()));
		let endless = sandbox.program_at("endless", &script);
		// ends by itself and leaves somebody behind who holds on to its output
		let script = "sleep 60 & echo 'git version 2.98.0'";
		let left_behind = sandbox.program_at("left behind", script);
		let runner = sandbox.runner();
		let started = Instant::now();
		let answers =
			smol::block_on(future::zip(runner.release_of(Tool::Git, &endless), runner.release_of(Tool::Git, &left_behind)));
		assert_eq!(answers, (Err(BinaryError::Hangs), Err(BinaryError::Hangs)));
		assert!(started.elapsed() < Duration::from_secs(30));
		let beats = || fs::read(&beat).expect("it ran").len();
		let before = beats();
		std::thread::sleep(Duration::from_millis(500));
		assert_eq!(beats(), before, "the program is still running");
		// what the one that ended by itself said is in the log with its exit, whoever held on to its output
		let entries = sandbox.entries();
		let mut asked = entries.iter();
		let entry = asked.find(|entry| entry.command.contains("left behind"));
		let entry = entry.expect("an entry");
		let end = entry.end.expect("the end is in the log");
		assert_eq!(end.exit, Some(0));
		assert_eq!(runner.log().bytes(entry.day, end.output), Ok(Vec::from(b"git version 2.98.0\n")));
	}

	#[test]
	fn release_of_test_log_says_which_file_was_asked() {
		let sandbox = Sandbox::new();
		let program = sandbox.program_at("my tools/git", "echo 'git version 2.98.0'");
		assert_eq!(sandbox.version_of(&program), Ok(Release([2, 98, 0])));
		let entry = sandbox.entries().pop().expect("an entry");
		assert_eq!(entry.command, format!("'{}' --version", program.display()));
		assert_eq!(entry.effect, Effect::Reads);
		assert!(!entry.removed);
		// a folder can be named after an address with a token in it
		let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
		let program = sandbox.program_at(&format!("{secret}/git"), "echo 'git version 2.98.0'");
		assert_eq!(sandbox.version_of(&program), Ok(Release([2, 98, 0])));
		assert!(!sandbox.log_shows(secret.as_bytes()));
		assert!(sandbox.entries().pop().expect("an entry").removed);
	}

	#[test]
	fn use_git_test_next_command_runs_the_new_one_and_an_unusable_one_fails_plainly() {
		let sandbox = Sandbox::with_program("echo first");
		let ask = || {
			let invocation = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
			smol::block_on(sandbox.runner().run(invocation)).map(|outcome| outcome.output)
		};
		assert_eq!(ask(), Ok(b"first\n".to_vec()));
		let second = sandbox.program_at("my tools/git", "echo second");
		sandbox.runner().use_git(second.clone());
		assert_eq!(ask(), Ok(b"second\n".to_vec()));
		// an update takes the file away for a moment and brings another one
		fs::remove_file(&second).expect("removed");
		let gone = ask().expect_err("nothing is there");
		assert_eq!(gone, RunError::Start(ErrorKind::NotFound));
		assert_eq!(gone.to_string(), "Couldn't start the command: the program, or the folder it runs in, doesn't exist");
		sandbox.program_at("my tools/git", "echo third");
		assert_eq!(ask(), Ok(b"third\n".to_vec()));
	}

	#[test]
	fn release_of_test_program_for_another_processor_is_said_plainly() {
		// a mac that took over the programs of an older one can have a git that this processor can't run
		let sandbox = Sandbox::new();
		let program = sandbox.program_at("bin/git", "");
		let for_powerpc = [0xFEED_FACE_u32, 18, 0, 2, 0, 0, 0].map(u32::to_le_bytes);
		let mut content = for_powerpc.concat();
		content.resize(8192, 0);
		fs::write(&program, content).expect("written");
		let refusal = sandbox.version_of(&program).expect_err("it can't run here");
		let words = refusal.to_string();
		assert!(!words.contains("uncategorized"), "{words}");
	}

	#[test]
	fn release_of_test_program_that_was_cut_off_is_said_to_be_damaged() {
		let sandbox = Sandbox::new();
		let whole = fs::read("/bin/ls").expect("every mac has this one");
		let program = sandbox.program_at("bin/git", "");
		fs::write(&program, &whole[..5000]).expect("written");
		let refusal = sandbox.version_of(&program);
		assert_eq!(refusal, Err(BinaryError::Run(RunError::NotForThisMac)));
		assert_eq!(
			RunError::NotForThisMac.to_string(),
			"Couldn't start the command: the program is damaged or was built for another processor"
		);
	}
}
