use {
	crate::{
		command::{ActivityLog, Effect, Entry, Invocation, Outcome, Runner},
		git::{Action, Done, Repository, Side},
		undo::{Journal, JournalError},
		vcs::{self, Body, Failure, FileDiff, FileState, LineId, LineKind},
	},
	smol::{Timer, future},
	std::{
		collections::{BTreeMap, BTreeSet},
		env,
		ffi::OsString,
		fs::{self, DirBuilder, File, Permissions},
		io::ErrorKind,
		os::unix::fs::{DirBuilderExt, PermissionsExt},
		path::{Path, PathBuf},
		process,
		sync::{
			Arc,
			atomic::{AtomicU64, Ordering},
		},
		thread,
		time::{Duration, UNIX_EPOCH},
	},
};

/// a small deterministic generator, so a failing case can be replayed from its seed
pub struct Random(pub u64);

impl Random {
	pub fn next(&mut self) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		self.0
	}

	pub fn bytes(&mut self, alphabet: &[u8], length: usize) -> Vec<u8> {
		(0..length).map(|_| alphabet[self.next() as usize % alphabet.len()]).collect()
	}
}

/// a temporary folder with its own home, git config and activity log, removed when the test ends, and beside it
/// what git copies into each of its new repositories
pub struct Sandbox {
	root: PathBuf,
	runner: Arc<Runner>,
}

impl Sandbox {
	/// a sandbox that runs the real git
	pub fn new() -> Self {
		Self::with_git(PathBuf::from("git"))
	}

	/// a sandbox whose "git" is a shell script, for failures that the real git can't be made to produce
	pub fn with_program(script: &str) -> Self {
		let root = Self::create_root();
		let program = root.join("program");
		Self::write_script(&program, script);
		Self::in_root(root, program)
	}

	/// a loop of shell for the hooks and programs of a test, which ends by itself after three minutes, because a run of
	/// the tests that is killed ends none of its programs and leaves its folders where they are
	pub fn repeats(condition: &str, body: &str) -> String {
		format!("while {condition} && [ $SECONDS -lt 180 ]; do {body}; done")
	}

	/// one that waits while a condition of shell holds
	pub fn waits_while(condition: &str) -> String {
		Self::repeats(condition, "sleep 0.02")
	}

	/// one that waits for a file
	pub fn waits_for(file: &Path) -> String {
		Self::waits_while(&format!("[ ! -e '{}' ]", file.display()))
	}

	/// one that never waits for anything, and writes into a file as long as it runs
	pub fn beats(file: &str) -> String {
		Self::repeats(":", &format!("echo beat >> {file}; sleep 0.02"))
	}

	/// makes a shell script the curl of this sandbox, which has none until then
	pub fn set_curl(&self, script: &str) {
		Self::write_script(&self.root.join("curl"), script);
	}

	/// a shell script that a command of a test starts as its editor
	pub fn set_editor(&self, script: &str) -> PathBuf {
		let editor = self.root.join("editor");
		Self::write_script(&editor, script);
		editor
	}

	/// makes a shell script what opens things in other apps, which nothing does until then
	pub fn set_open(&self, script: &str) {
		Self::write_script(&self.root.join("open"), script);
	}

	/// makes a shell script what moves files to the trash, which nothing does until then
	pub fn set_trash(&self, script: &str) {
		Self::write_script(&self.root.join("trash"), script);
	}

	/// a trash in the sandbox, which takes what it is given one by one, as far as the disk lets it
	pub fn with_trash() -> Self {
		let sandbox = Self::new();
		fs::create_dir(sandbox.root.join("trashed")).expect("a new folder");
		sandbox.set_trash(
			"[ \"$1\" = --stopOnError ] || exit 9\nshift\nfor file in \"$@\"; do mv \"$file\" \"$(dirname \"$0\")/trashed/\" || exit 1; done",
		);
		sandbox
	}

	pub fn write_script(file: &Path, script: &str) {
		fs::write(file, format!("#!/bin/sh\n{script}\n")).expect("the fake program is written");
		Self::make_executable(file);
	}

	pub fn with_git(git: PathBuf) -> Self {
		Self::in_root(Self::create_root(), git)
	}

	pub fn root(&self) -> &Path {
		&self.root
	}

	pub fn runner(&self) -> &Arc<Runner> {
		&self.runner
	}

	pub fn run(&self, invocation: Invocation) -> Outcome {
		smol::block_on(self.runner.run(invocation)).expect("the command starts")
	}

	/// runs a git command that the test needs to succeed
	pub fn git(&self, folder: &Path, options: &[&'static str]) -> Outcome {
		// git would tidy up in the background after a commit, and a lock of its own could come and go between
		// two looks of a test at the same folder
		let run = Invocation::git(Effect::Writes, folder, options);
		let outcome = self.run(run.setting("maintenance.auto", "false"));
		assert!(outcome.succeeded(), "git {options:?} failed: {}", String::from_utf8_lossy(&outcome.errors));
		outcome
	}

	/// a new empty repository in the sandbox
	pub fn repository(&self, name: &str) -> PathBuf {
		let folder = self.root.join(name);
		fs::create_dir(&folder).expect("the repository folder is new");
		self.git(&folder, &["init", "--quiet", "--initial-branch=main"]);
		folder
	}

	pub fn open(&self, folder: &Path) -> Repository {
		Repository::new(folder.to_path_buf(), Arc::clone(&self.runner))
	}

	/// the config that every jj of a sandbox reads in place of mine
	pub fn jj_config(root: &Path) -> PathBuf {
		root.join("home/jj.toml")
	}

	/// runs the real jj, which saves the edited files first
	pub fn jj(&self, folder: &Path, options: &[&'static str]) -> Outcome {
		let outcome = self.run(Invocation::jj(Effect::Writes, folder, options));
		let errors = String::from_utf8_lossy(&outcome.errors);
		assert!(outcome.succeeded(), "jj {options:?} failed: {errors}");
		outcome
	}

	/// a new repository in the sandbox that jj and git share
	pub fn jj_repository(&self, name: &str) -> PathBuf {
		let config = "[user]\nname = \"Test Author\"\nemail = \"author@example.invalid\"\n";
		fs::write(Self::jj_config(&self.root), config).expect("the config of jj is written");
		let folder = self.root.join(name);
		fs::create_dir(&folder).expect("the repository folder is new");
		self.jj(&folder, &["git", "init", "--colocate"]);
		folder
	}

	/// writes a file named like a commit of jj and makes that commit
	pub fn jj_commit(&self, folder: &Path, message: &str) {
		fs::write(folder.join(format!("{message}.txt")), message).expect("the file is written");
		let commit = Invocation::jj(Effect::Writes, folder, &["commit"]).option("--message", message);
		assert!(self.run(commit).succeeded());
	}

	/// the one commit that a revset stands for
	pub fn jj_id(&self, folder: &Path, revset: &str) -> String {
		let asked = Invocation::jj(Effect::Reads, folder, &["log", "--no-graph", "--template=commit_id"]);
		let id = String::from_utf8(self.run(asked.option("--revisions", revset)).output).expect("an id");
		assert_eq!(id.len(), 40, "{revset}");
		id
	}

	/// the change id of the one commit that a revset stands for
	pub fn jj_change(&self, folder: &Path, revset: &str) -> String {
		let asked = Invocation::jj(Effect::Reads, folder, &["log", "--no-graph", "--template=change_id"]);
		String::from_utf8(self.run(asked.option("--revisions", revset)).output).expect("an id")
	}

	/// writes a file and commits everything, for tests that need history
	pub fn commit(&self, folder: &Path, file: &str, content: &str) {
		fs::write(folder.join(file), content).expect("the file is written");
		self.git(folder, &["add", "--all"]);
		self.git(folder, &["commit", "--quiet", "--message=commit"]);
	}

	pub fn text(&self, folder: &Path, options: &[&'static str]) -> String {
		String::from(String::from_utf8_lossy(&self.git(folder, options).output).trim_end())
	}

	/// every command of the log in the order they started
	pub fn entries(&self) -> Vec<Entry> {
		let log = self.runner.log();
		let days = log.days().expect("the log lists its days");
		let mut entries =
			days.into_iter().flat_map(|day| log.entries(day).expect("the log reads a day")).collect::<Vec<_>>();
		entries.reverse();
		entries
	}

	fn create_root() -> PathBuf {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		loop {
			let name = format!("gooey-test-{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
			let root = env::temp_dir().join(name);
			// only a folder this test made itself is ever used and later removed, never one that was already there,
			// which could be a link to something that must not be touched
			match DirBuilder::new().mode(0o700).create(&root) {
				Ok(()) => {
					fs::create_dir(root.join("home")).expect("the home of the sandbox is created");
					// macos reaches its temporary folder through a symlink, and git reports the real path
					let root = root.canonicalize().expect("the sandbox has a real path");
					Self::write_template(&root);
					Self::write_trap(&root);
					return root;
				}
				Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
				Err(error) => panic!("the sandbox can't be created: {error}"),
			}
		}
	}

	/// where the template of a sandbox is: beside it, so that a test finds nothing in its sandbox that it did not
	/// put there
	pub fn template(root: &Path) -> PathBuf {
		root.with_extension("template")
	}

	/// a folder beside the sandbox that comes first on the search path of its git, with a gpg and a gpgsm that only
	/// fail
	/// git starts them by their names for a signed commit where no setting names a program, and the real ones would
	/// start their agent
	fn trap(root: &Path) -> PathBuf {
		root.with_extension("trap")
	}

	fn write_trap(root: &Path) {
		let trap = Self::trap(root);
		let made = DirBuilder::new().mode(0o700).create(&trap);
		made.expect("the trap of the sandbox is new");
		for name in ["gpg", "gpgsm"] {
			let script = format!("echo 'A test tried to run the real {name}' >&2\nexit 1");
			Self::write_script(&trap.join(name), &script);
		}
	}

	/// git's own template without its sample hooks and its description, which are 70 kb of the 100 kb that git
	/// writes for each of the thousands of repositories of the tests
	fn write_template(root: &Path) {
		let template = Self::template(root);
		// as with the sandbox itself, only a folder that was not there is ever used and later removed
		let made = DirBuilder::new().mode(0o700).create(&template);
		made.expect("the template of the sandbox is new");
		for folder in ["hooks", "info"] {
			fs::create_dir(template.join(folder)).expect("a folder of the template");
		}
		// the lines of git's own, so that a test still adds its patterns to a file that holds something
		let exclude = "# git ls-files --others --exclude-from=.git/info/exclude\n# Lines that start with '#' are comments.\n# For a project mostly in C, the following would be a good set of\n# exclude patterns (uncomment them if you want to use them):\n# *.[oa]\n# *~\n";
		fs::write(template.join("info/exclude"), exclude).expect("a file of the template");
		// in the repository itself, because the other side of a push doesn't get the settings of the command, and a
		// clone from a folder fails when a lock of the cleanup in there comes and goes meanwhile
		let settled = "[maintenance]\n\tauto = false\n[gc]\n\tauto = 0\n";
		fs::write(template.join("config"), settled).expect("a file of the template");
	}

	/// the search path of this mac behind the trap, for every runner of a test that has to find installed programs
	pub fn search_path(root: &Path) -> OsString {
		let path = env::var_os("PATH").expect("tests need a PATH to find Git");
		let folders = [Self::trap(root)].into_iter().chain(env::split_paths(&path));
		env::join_paths(folders).expect("a search path")
	}

	fn in_root(root: PathBuf, git: PathBuf) -> Self {
		let log = ActivityLog::open(&root.join("log")).expect("the sandbox log opens");
		let path = Self::search_path(&root);
		Self { runner: Arc::new(Runner::confined(git, log, &root, path)), root }
	}
}

impl Drop for Sandbox {
	fn drop(&mut self) {
		// what is beside it goes first, because one that a killed run left without its sandbox would fail the test of
		// a later run that gets the same name
		for beside in [Self::template(&self.root), Self::trap(&self.root)] {
			fs::remove_dir_all(beside).ok();
		}
		if fs::remove_dir_all(&self.root).is_err() {
			// a rule, a mode or a flag, which a test put on something of its own, would keep the whole sandbox on
			// the disk, run after run
			Self::lift_rules(&self.root);
			// what still stays is harmless, and a panic here would hide the test's own failure
			fs::remove_dir_all(&self.root).ok();
		}
	}
}

/// everything that staging, committing and undoing may or may not change
#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
	pub index: String,
	pub head: String,
	pub branch: String,
	pub files: BTreeMap<PathBuf, Vec<u8>>,
}

impl Sandbox {
	pub fn snapshot(&self, folder: &Path) -> Snapshot {
		let answer = |options: &[&'static str]| {
			let outcome = self.run(Invocation::git(Effect::Reads, folder, options));
			String::from_utf8_lossy(&outcome.output).into_owned()
		};
		let mut files = BTreeMap::new();
		Self::collect(folder, folder, &mut files);
		Snapshot {
			index: answer(&["ls-files", "--stage", "-z"]),
			head: answer(&["rev-parse", "--verify", "--quiet", "HEAD"]),
			branch: answer(&["symbolic-ref", "--quiet", "HEAD"]),
			files,
		}
	}

	/// every working file with its content and mode, where a link counts as the path it points to
	fn collect(top: &Path, folder: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
		for file in fs::read_dir(folder).expect("a readable folder") {
			let path = file.expect("a readable folder entry").path();
			let name = path.strip_prefix(top).expect("inside the repository").to_path_buf();
			let metadata = path.symlink_metadata().expect("a file that exists");
			if metadata.is_symlink() {
				let target = path.read_link().expect("a readable link");
				files.insert(name, target.into_os_string().into_encoded_bytes());
			} else if metadata.is_file() {
				let mut content = fs::read(&path).expect("a readable file");
				content.extend_from_slice(format!(" mode {:o}", metadata.permissions().mode()).as_bytes());
				files.insert(name, content);
			} else if !name.ends_with(".git") {
				// a submodule has a git folder of its own, which git may touch whenever it looks at it
				Self::collect(top, &path, files);
			}
		}
	}

	/// what the index holds as the content of a path
	pub fn staged(&self, folder: &Path, path: &str) -> Vec<u8> {
		let show = Invocation::git(Effect::Reads, folder, &["cat-file", "blob"]);
		let outcome = self.run(show.operand(format!(":{path}")).expect("a name"));
		assert!(outcome.succeeded(), "{}", String::from_utf8_lossy(&outcome.errors));
		outcome.output
	}

	pub fn shown(repository: &Repository, side: Side, path: &str) -> FileDiff {
		let mut files = smol::block_on(repository.diff(side, &[Path::new(path)])).expect("a diff");
		assert_eq!(files.len(), 1, "one file was asked for: {files:?}");
		files.remove(0)
	}

	pub fn state_in(repository: &Repository, path: &str) -> FileState {
		let status = smol::block_on(repository.status()).expect("a status");
		let file = status.files.into_iter().find(|file| file.path == Path::new(path));
		file.unwrap_or_else(|| panic!("{path:?} has no change")).state
	}

	/// a repository with one commit that holds these files
	pub fn committed(&self, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
		let folder = self.repository(name);
		for (file, content) in files {
			fs::write(folder.join(file), content).expect("the file is written");
		}
		self.git(&folder, &["add", "--all"]);
		self.git(&folder, &["commit", "--quiet", "--message=start"]);
		folder
	}

	/// whether some bytes stand anywhere in the files of the activity log
	pub fn log_holds(&self, wanted: &[u8]) -> bool {
		let files = fs::read_dir(self.root.join("log")).expect("the log folder");
		let mut contents = files.map(|file| fs::read(file.expect("a log file").path()).expect("readable"));
		contents.any(|content| content.windows(wanted.len()).any(|window| window == wanted))
	}

	/// whether some bytes can be seen or copied anywhere in the activity log, with every command opened
	pub fn log_shows(&self, wanted: &[u8]) -> bool {
		let log = self.runner.log();
		self.entries().iter().any(|entry| {
			let ends = entry.end.iter().flat_map(|end| [end.output, end.errors]);
			let texts = ends.chain([entry.input]).map(|span| {
				let text = log.masked(entry.day, span).expect("a text of the log");
				text.piece(log, 0, text.length()).expect("readable")
			});
			let words = [entry.shown().command, entry.shown().folder];
			let mut texts = texts.chain(words.map(Vec::from));
			texts.any(|text| text.windows(wanted.len()).any(|window| window == wanted))
		})
	}

	/// how many files are left in the folder of the app that files pass through
	pub fn left_behind(&self) -> usize {
		let left = fs::read_dir(self.root.join("downloads"));
		left.map(Iterator::count).unwrap_or_default()
	}

	/// what the next undo in a repository would take back
	pub fn undoable(&self, folder: &Path) -> Result<Option<String>, JournalError> {
		let journal = Journal::new(&folder.join(".git"));
		let newest = journal.ids()?.first().map(|id| journal.read(*id)).transpose()?;
		Ok(newest.map(|entry| entry.title))
	}

	/// gives a file a new timestamp and nothing else, which makes git compare its content
	pub fn touch(&self, file: &Path) {
		File::options()
			.write(true)
			.open(file)
			.and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000)))
			.expect("new timestamp");
	}

	pub fn make_executable(file: &Path) {
		fs::set_permissions(file, Permissions::from_mode(0o755)).expect("a mode that can be set");
	}
}

/// repositories and steps that the tests of more than one file build on
impl Sandbox {
	/// a repository whose one commit is pushed to a bare repository it follows, and a second clone of that
	/// bare repository, from which the remote side can be changed
	pub fn with_remote(&self, name: &str) -> (PathBuf, PathBuf) {
		let remote = self.root().join(format!("{name}.git"));
		fs::create_dir(&remote).expect("a new folder");
		self.git(&remote, &["init", "--quiet", "--bare", "--initial-branch=main"]);
		let folder = self.committed(name, &[("file", b"1\n"), ("untouched", b"1\n")]);
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add", "origin"]).operand(&remote);
		assert!(self.run(add.expect("a name")).succeeded());
		self.git(&folder, &["push", "--quiet", "--set-upstream", "origin", "main"]);
		let elsewhere = self.root().join(format!("{name} elsewhere"));
		let clone = Invocation::git(Effect::Writes, self.root(), &["clone", "--quiet"]).operand(&remote);
		let clone = clone.and_then(|clone| clone.operand(&elsewhere));
		let cloned = self.run(clone.expect("names"));
		assert!(cloned.succeeded(), "the clone failed: {cloned:?}");
		(folder, elsewhere)
	}

	/// a runner of this sandbox that looks for programs in one folder only, where a test puts a script named
	/// gh or leaves it out, with the real git beside it
	pub fn searching(&self, programs: &Path) -> Arc<Runner> {
		let path = env::var_os("PATH").expect("tests need a PATH to find Git");
		let git =
			env::split_paths(&path).map(|folder| folder.join("git")).find(|git| git.is_file()).expect("tests need Git");
		let log = ActivityLog::open(&self.root.join("log")).expect("the sandbox log opens");
		Arc::new(Runner::confined(git, log, &self.root, programs.into()))
	}

	/// a folder of programs in the sandbox, with a script as its gh unless there is to be none
	pub fn programs(&self, gh: Option<&str>) -> PathBuf {
		let programs = self.root.join("programs");
		fs::create_dir(&programs).expect("a new folder");
		if let Some(script) = gh {
			let gh = programs.join("gh");
			// a script finds nothing but gh on the search path it is given, and gh does not start in the sandbox
			let script = format!("#!/bin/sh\nPATH=/bin:/usr/bin\ncd \"$(dirname \"$0\")/..\" || exit\n{script}\n");
			fs::write(&gh, script).expect("the fake gh is written");
			Self::make_executable(&gh);
		}
		programs
	}

	/// how many fetches the log knows of
	pub fn fetches(&self) -> usize {
		let entries = self.entries().into_iter();
		// a command that reads can have the name of a setting for fetches in it
		entries.filter(|entry| entry.effect == Effect::Writes && entry.command.contains(" fetch ")).count()
	}

	/// a commit that somebody else pushed
	pub fn pushed_from(&self, elsewhere: &Path, file: &str, content: &str) -> String {
		self.commit(elsewhere, file, content);
		self.git(elsewhere, &["push", "--quiet"]);
		self.text(elsewhere, &["rev-parse", "HEAD"])
	}

	/// on a stack of half the size that the threads behind the interface have, because a change that needs more
	/// ends the whole app
	pub fn apply(&self, folder: &Path, action: impl Into<vcs::Action>) -> Result<Done, Failure> {
		let vcs::Action::Git(action) = action.into() else { panic!("only a repository of git is opened here") };
		let repository = self.open(folder);
		thread::scope(|scope| {
			let small = thread::Builder::new().stack_size(384 * 1024);
			let running = small.spawn_scoped(scope, || smol::block_on(repository.apply(action)));
			running.expect("a thread").join().expect("no panic")
		})
	}

	/// starts an action and drops it as soon as the fake git of a test has made the file `dead`, as when the app is
	/// killed in the middle of it, and says whether that came before the end of the action
	pub fn is_cut_off(&self, folder: &Path, action: Action) -> bool {
		let dead = self.root.join("dead");
		let repository = self.open(folder);
		let was_cut_off = smol::block_on(future::or(
			async {
				drop(repository.apply(action).await);
				false
			},
			async {
				while !dead.exists() {
					Timer::after(Duration::from_millis(5)).await;
				}
				true
			},
		));
		if was_cut_off {
			fs::remove_file(dead).expect("removed");
		}
		was_cut_off
	}

	/// the same where the action must not come to its end
	pub fn cut_off(&self, folder: &Path, action: Action) {
		assert!(self.is_cut_off(folder, action), "the action came to its end");
	}

	/// has an action go ahead over files of mine that git says nothing about, ends what it left waiting in a
	/// terminal, and takes it back, which must leave every commit, branch, tag, stash, staged file and byte as it was
	pub fn goes_over_and_back(&self, folder: &Path, action: Action, files: &[&str], ended: &[&'static str]) {
		let said = format!("{action:?}");
		let names = ["for-each-ref", "refs/heads", "refs/tags", "refs/stash"];
		let start = (self.snapshot(folder), self.text(folder, &names));
		let done = self.apply(folder, action);
		let named = match &done {
			Ok(Done::WroteOver { files, .. }) if ended.is_empty() => files,
			Err(Failure::WroteOver { files, .. }) if !ended.is_empty() => files,
			_ => panic!("{said}: {done:?}"),
		};
		assert_eq!(*named, files.iter().map(PathBuf::from).collect::<Vec<_>>());
		if !ended.is_empty() {
			self.git(folder, ended);
		}
		let undone = self.apply(folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{said}: {undone:?}");
		assert_eq!((self.snapshot(folder), self.text(folder, &names)), start, "{said}");
	}

	pub fn with_hook(folder: &Path, name: &str, script: &str) {
		let hook = folder.join(".git/hooks").join(name);
		fs::write(&hook, format!("#!/bin/sh\n{script}\n")).expect("the hook is written");
		Self::make_executable(&hook);
	}

	/// writes references with three names that are no text, where the first two look alike on screen, each between two
	/// words
	pub fn look_alikes(&self, folder: &Path, around: &[(&str, &str)]) {
		let commit = self.text(folder, &["rev-parse", "HEAD"]);
		let names = [&b"caf\xe8"[..], b"caf\xe9", b"th\xe9"];
		let packed = around.iter().flat_map(|(before, after)| {
			let line = [commit.as_bytes(), b" refs/", before.as_bytes()].concat();
			names.map(|name| [&line, name, after.as_bytes(), b"\n"].concat())
		});
		let packed = packed.collect::<Vec<_>>().concat();
		fs::write(folder.join(".git/packed-refs"), packed).expect("written");
	}

	/// every name in a folder, to see what was made there and what was not
	pub fn names_in(folder: &Path) -> Vec<OsString> {
		let entries = fs::read_dir(folder).expect("a readable folder");
		let mut names = entries.map(|entry| entry.expect("a readable entry").file_name()).collect::<Vec<_>>();
		names.sort_unstable();
		names
	}

	/// gives a setting of a repository one value
	pub fn set(&self, folder: &Path, setting: &'static str, value: impl Into<OsString>) {
		let set = Invocation::git(Effect::Writes, folder, &["config"]).option(setting, value);
		let outcome = self.run(set);
		assert!(outcome.succeeded(), "{setting}: {}", String::from_utf8_lossy(&outcome.errors));
	}

	/// makes git leave paths alone without saying so in a file of the repository
	pub fn ignoring(folder: &Path, patterns: &str) {
		fs::write(folder.join(".git/info/exclude"), patterns).expect("written");
	}

	/// a second working tree beside a repository, with one of its branches checked out
	pub fn linked_tree(&self, repository: &Path, name: &str, branch: &str) -> PathBuf {
		let folder = self.root().join(name);
		let add = Invocation::git(Effect::Writes, repository, &["worktree", "add", "--quiet"]);
		let add = add.operand(&folder).and_then(|add| add.operand(branch));
		assert!(self.run(add.expect("names")).succeeded(), "{name:?}");
		folder
	}

	/// where git has the working trees of a repository: the one it was made with, and after it the others by
	/// their paths, because git lists those in whatever order the disk gives their names
	pub fn trees_of(&self, repository: &Path) -> Vec<PathBuf> {
		let listed = smol::block_on(self.open(repository).worktrees()).expect("a list");
		let mut paths = listed.into_iter().map(|worktree| worktree.path);
		let main = paths.next().expect("a repository has a working tree");
		let mut others = paths.collect::<Vec<_>>();
		others.sort_unstable();
		[vec![main], others].concat()
	}

	/// a repository that holds another one as a submodule in its folder named inner, where git keeps the
	/// history of the submodule inside the outer repository
	pub fn holding_a_submodule(&self, name: &str) -> PathBuf {
		// git refuses to clone a submodule from this disk unless my settings allow it
		let allowing = "[protocol \"file\"]\n\tallow = always\n";
		fs::write(self.root().join("home/.gitconfig"), allowing).expect("written");
		self.committed("submodule source", &[("file", b"inner\n")]);
		let folder = self.committed(name, &[("file", b"outer\n")]);
		let add = ["submodule", "--quiet", "add", "../submodule source", "inner"];
		self.git(&folder, &add);
		self.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		folder
	}

	/// has the config name a program that a status runs, as a pull can bring one, and gives back the file that is
	/// there once it ran
	pub fn plants_a_program(&self, folder: &Path) -> PathBuf {
		let ran = self.root().join("ran");
		let program = format!("touch '{}'; cat", ran.display());
		self.set(folder, "filter.planted.clean", program);
		fs::write(folder.join(".gitattributes"), "* filter=planted\n").expect("written");
		fs::write(folder.join("file"), "changed since\n").expect("written");
		ran
	}

	/// a repository on main, with a branch named other where the content of the file is "2"
	pub fn with_other_branch(&self, name: &str) -> PathBuf {
		let folder = self.committed(name, &[("file", b"1\n")]);
		self.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		self.commit(&folder, "file", "2\n");
		self.git(&folder, &["checkout", "--quiet", "main"]);
		folder
	}
}

impl FileDiff {
	/// the changed lines with exactly this content, of which there must be one each
	pub fn lines(&self, wanted: &[(LineKind, &[u8])]) -> BTreeSet<LineId> {
		let Body::Text(hunks) = &self.body else { panic!("a text diff: {self:?}") };
		let picked = wanted.iter().map(|(kind, content)| {
			let mut found = LineId::changes(hunks).filter(|(_, line)| line.kind == *kind && line.content == *content);
			let (line, _) = found.next().unwrap_or_else(|| panic!("no line {:?}", String::from_utf8_lossy(content)));
			assert!(found.next().is_none(), "the line is there twice");
			line
		});
		picked.collect()
	}

	pub fn changes(&self) -> BTreeSet<LineId> {
		let Body::Text(hunks) = &self.body else { panic!("a text diff: {self:?}") };
		LineId::changes(hunks).map(|(line, _)| line).collect()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Sandbox,
		crate::command::{Effect, Invocation},
		std::{
			env,
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			process::Command,
			sync::Arc,
			thread,
			time::Duration,
		},
	};

	impl Sandbox {
		/// takes away what keeps the files of a sandbox from being removed, which is a flag, a mode or a list of who
		/// may do what, and never from what a link in it leads to
		/// it stands among the tests because it starts a tool of the system, which only a test may do past the runner
		pub(super) fn lift_rules(root: &Path) {
			let lift = |tool: &str, options: &[&str], files: &[PathBuf]| {
				// no more names at a time than a program takes
				for names in files.chunks(1000) {
					Command::new(tool).args(options).args(names).output().ok();
				}
			};
			// level by level and each file by its name, because a tool that goes through the folders itself opens
			// what it changes, which stops it at what may not be read and has it wait forever at a pipe
			let mut level = vec![root.to_path_buf()];
			while !level.is_empty() {
				// the flag first, because it keeps the mode and the list as they are
				lift("/usr/bin/chflags", &["nouchg"], &level);
				lift("/bin/chmod", &["u+rwX"], &level);
				lift("/bin/chmod", &["-N"], &level);
				let inside = level.iter().flat_map(fs::read_dir).flatten().flatten();
				let (links, others) = inside.map(|entry| entry.path()).partition::<Vec<_>, _>(|path| path.is_symlink());
				// -h is for the link itself and never for what it leads to, and no test gives a link a flag
				lift("/bin/chmod", &["-h", "-N"], &links);
				level = others;
			}
		}

		fn forbid_deleting(path: &Path) {
			let rule = ["-h", "+a", "everyone deny delete"];
			let set = Command::new("/bin/chmod").args(rule).arg(path).status();
			assert!(set.expect("the tool runs").success(), "{path:?}");
		}

		/// what the temporary folder holds of a sandbox and of what is beside it
		fn left_in_the_temporary_folder(root: &Path) -> Vec<PathBuf> {
			let wanted = [root.to_path_buf(), Self::template(root), Self::trap(root)];
			let temporary = env::temp_dir().canonicalize().expect("a temporary folder");
			let entries = fs::read_dir(temporary).expect("a readable folder");
			let paths = entries.map(|entry| entry.expect("an entry").path());
			let mut left = paths.filter(|path| wanted.contains(path)).collect::<Vec<_>>();
			left.sort_unstable();
			left
		}
	}

	#[test]
	fn new_test_signed_commit_that_names_no_gpg_never_starts_the_real_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("signed");
		let options = ["commit", "--quiet", "--allow-empty", "--message=signed"];
		let commit = Invocation::git(Effect::Writes, &folder, &options);
		let refused = sandbox.run(commit.setting("commit.gpgSign", "true"));
		let words = String::from_utf8_lossy(&refused.errors);
		assert!(!refused.succeeded() && words.contains("A test tried to run the real gpg"), "{words}");
	}

	#[test]
	fn new_test_no_git_of_a_test_finds_a_real_gpg_by_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("signed");
		let openssh = sandbox.openssh("openssh", "exit 255", None);
		let runners = [("plain", Arc::clone(sandbox.runner())), ("with an openssh", sandbox.logging_in_with(&openssh))];
		let trap = Sandbox::trap(sandbox.root());
		let mut real = Vec::new();
		// git starts gpgsm by its name where the format of the signatures is x509
		for name in ["gpg", "gpgsm"] {
			for (kind, runner) in &runners {
				// this only looks up what git would start
				let find = Invocation::git(Effect::Reads, &folder, &["find"]);
				let find = find.setting("alias.find", format!("!command -v {name}"));
				let found = smol::block_on(runner.run(find)).expect("git starts");
				let found = String::from_utf8_lossy(&found.output).into_owned();
				if !found.is_empty() && !Path::new(&found).starts_with(&trap) {
					real.push((*kind, found));
				}
			}
		}
		assert_eq!(real, []);
	}

	#[test]
	fn drop_test_sandbox_with_a_rule_against_deleting_leaves_nothing_in_the_temporary_folder() {
		let (sandbox, other) = (Sandbox::with_program("true"), Sandbox::with_program("true"));
		let (root, other_root) = (sandbox.root().to_path_buf(), other.root().to_path_buf());
		let folder = root.join("folder");
		fs::create_dir(&folder).expect("a new folder");
		fs::write(folder.join("file"), "1\n").expect("written");
		symlink("file", folder.join("link")).expect("linked");
		// a link out of the sandbox, to a file with a rule of its own that is not the sandbox's to take off
		let outside = other_root.join("outside");
		fs::write(&outside, "1\n").expect("written");
		symlink(&outside, folder.join("link out")).expect("linked");
		for path in ["link", "link out", "file", ""] {
			Sandbox::forbid_deleting(&folder.join(path));
		}
		Sandbox::forbid_deleting(&outside);
		let stays = fs::remove_dir_all(&root).map_err(|refusal| refusal.kind());
		assert_eq!(stays, Err(ErrorKind::PermissionDenied));
		assert_eq!(
			Sandbox::left_in_the_temporary_folder(&root),
			[root.clone(), Sandbox::template(&root), Sandbox::trap(&root)]
		);
		drop(sandbox);
		assert_eq!(Sandbox::left_in_the_temporary_folder(&root), Vec::<PathBuf>::new());
		let kept = fs::remove_file(&outside).map_err(|refusal| refusal.kind());
		assert_eq!(kept, Err(ErrorKind::PermissionDenied));
		assert_eq!(fs::read(&outside).expect("readable"), b"1\n");
		drop(other);
		assert_eq!(Sandbox::left_in_the_temporary_folder(&other_root), Vec::<PathBuf>::new());
	}

	#[test]
	fn write_template_test_git_cleans_up_by_itself_in_no_repository_of_a_test() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("settled");
		for repository in [&folder, &elsewhere, &sandbox.root().join("settled.git")] {
			// read from the file, because the command itself brings one of them along
			for (setting, value) in [("maintenance.auto", "false"), ("gc.auto", "0")] {
				let read = ["config", "--local", "--get", setting];
				assert_eq!(sandbox.text(repository, &read), value, "{repository:?}");
			}
		}
	}

	#[test]
	fn drop_test_sandbox_that_is_closed_at_every_level_leaves_nothing_in_the_temporary_folder() {
		let other = Sandbox::with_program("true");
		let other_root = other.root().to_path_buf();
		// a closed folder outside of the sandboxes, which a link in each one leads to and which is not theirs to open
		let outside = other_root.join("outside");
		fs::create_dir(&outside).expect("a new folder");
		fs::write(outside.join("file"), "1\n").expect("written");
		fs::set_permissions(&outside, Permissions::from_mode(0o500)).expect("a mode");
		let locks = [
			&["/bin/chmod", "+a", "everyone deny list,search,delete"][..],
			&["/bin/chmod", "500"],
			&["/bin/chmod", "000"],
			&["/usr/bin/chflags", "uchg"],
		];
		// each lock alone on every level, and all of them over the levels in each order, because one can keep
		// another from being taken off
		let alone = locks.map(|lock| [lock; 4]);
		let mixed = [0, 1, 2, 3].map(|first| {
			let mut turned = locks;
			turned.rotate_left(first);
			turned
		});
		for case in alone.into_iter().chain(mixed) {
			let sandbox = Sandbox::with_program("true");
			let root = sandbox.root().to_path_buf();
			let levels = ["folder/deep/er/file", "folder/deep/er", "folder/deep", "folder"].map(|level| root.join(level));
			fs::create_dir_all(&levels[1]).expect("new folders");
			fs::write(&levels[0], "1\n").expect("written");
			symlink(&outside, levels[1].join("link out")).expect("linked");
			// a pipe, which nobody writes to, so whoever opens it to read waits forever
			let piped = Command::new("mkfifo").arg(levels[1].join("pipe")).status();
			assert!(piped.expect("mkfifo runs").success());
			for (level, lock) in levels.iter().zip(case) {
				let set = Command::new(lock[0]).args(&lock[1..]).arg(level).status();
				assert!(set.expect("the tool runs").success(), "{lock:?} {level:?}");
			}
			let stays = fs::remove_dir_all(&root).map_err(|refusal| refusal.kind());
			assert_eq!(stays, Err(ErrorKind::PermissionDenied), "{case:?}");
			drop(sandbox);
			assert_eq!(Sandbox::left_in_the_temporary_folder(&root), Vec::<PathBuf>::new(), "{case:?}");
		}
		let mode = fs::metadata(&outside).expect("a folder").permissions().mode();
		assert_eq!(mode & 0o777, 0o500);
		assert_eq!(fs::read(outside.join("file")).expect("readable"), b"1\n");
		drop(other);
		assert_eq!(Sandbox::left_in_the_temporary_folder(&other_root), Vec::<PathBuf>::new());
	}

	#[test]
	fn repeats_test_loop_that_waits_for_nothing_ends_by_itself() {
		let sandbox = Sandbox::new();
		let never = sandbox.root().join("never");
		for script in [Sandbox::waits_for(&never), Sandbox::beats("/dev/null")] {
			// the clock of the shell stands where the loop has run for as long as it may, and right before that
			for (seconds, ends) in [(180, true), (100, false)] {
				let mut shell = Command::new("/bin/sh");
				let script = format!("SECONDS={seconds}\n{script}");
				let mut shell = shell.args(["-c", &script]).spawn().expect("a shell");
				thread::sleep(Duration::from_secs(1));
				let ended = shell.try_wait().expect("an answer").is_some();
				shell.kill().ok();
				shell.wait().expect("ended");
				assert_eq!(ended, ends, "{script}");
			}
		}
	}
}
