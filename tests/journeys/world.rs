use {
	gooey::settings::{FetchInterval, Notification, Settings},
	serde_json::json,
	std::{
		cell::RefCell,
		collections::{BTreeMap, BTreeSet},
		env,
		error::Error,
		ffi::OsString,
		fmt::{self, Debug, Display, Formatter},
		fs::{self, DirBuilder, OpenOptions, Permissions},
		io::{self, BufRead, BufReader, ErrorKind, Write},
		os::unix::{
			fs::{DirBuilderExt, PermissionsExt, symlink},
			process::CommandExt,
		},
		path::{Path, PathBuf},
		process::{self, Child, Command, Stdio},
		thread,
		time::{Duration, Instant},
	},
};

/// why a step of a journey did not go as it should
pub struct Failure(pub String);

impl Failure {
	pub fn because<Value>(words: impl Into<String>) -> Result<Value, Self> {
		Err(Self(words.into()))
	}
}

impl Debug for Failure {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.0)
	}
}

impl<Any: Error> From<Any> for Failure {
	fn from(error: Any) -> Self {
		Self(error.to_string())
	}
}

pub type Outcome<Value = ()> = Result<Value, Failure>;

/// how long the names of commits are, which a repository is made with
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hash {
	Sha1,
	Sha256,
}

impl Display for Hash {
	/// as git calls it
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Sha1 => "sha1",
			Self::Sha256 => "sha256",
		})
	}
}

/// a temporary folder with a home and programs of its own, removed when the journey ends
pub struct World {
	root: PathBuf,
	/// what has to run for as long as the journey does, each until its input ends, which the end of the harness is
	/// too, however that comes
	helpers: RefCell<Vec<Child>>,
}

impl World {
	/// when every commit of a test is made, so that the app and plain git make the very same commits
	const DATE: &str = "2026-01-02T03:04:05Z";

	/// a password in the address of a remote, which no window may show, while the config, the undo notes and the
	/// activity log hold it
	pub const SECRET: &str = "hunter2hunter2";

	/// whose the gpg key is
	pub const GPG_NAME: &str = "Ada <ada@example.com>";

	/// how the names of old days of the activity log begin, which only the start of a journey writes
	pub const OLD_DAYS: &str = "2020-";

	/// how the git and the trash of the app begin: while a test asks for that, they count the points they get to,
	/// and stop at one of them until the app is gone
	const POINT: &str = r#"#!/bin/sh
run='@RUN@'
point() {
	[ -f "$run/stop" ] || return
	echo "$1" >> "$run/points"
	[ "$(wc -l < "$run/points")" -eq "$(cat "$run/stop")" ] || return
	touch "$run/stopped"
	while kill -0 $PPID 2>/dev/null; do sleep 0.1; done
	exit 1
}
"#;

	/// the git that the app runs: the real one, with a point right before and right after each command that changes
	/// something
	const GIT: &str = r#"
export GIT_CONFIG_NOSYSTEM=1 GIT_AUTHOR_DATE='@DATE@' GIT_COMMITTER_DATE='@DATE@'
if [ "$GIT_OPTIONAL_LOCKS" = 0 ] || [ ! -f "$run/stop" ]; then
	exec '@GIT@' "$@"
fi
point "before git $*"
'@GIT@' "$@"
status=$?
point "after git $*"
exit $status
"#;

	/// a trash in the temporary folder, which stops where the git does
	const MOVER: &str = r#"
[ "$1" = --stopOnError ] || exit 9
shift
point "before trash $*"
mv "$@" "$run/../trashed" || exit 1
point "after trash $*"
"#;

	/// a hook that stands still until it is let go, or until the harness is gone, however that ended
	const SLOW: &str = r#"#!/bin/sh
touch '@HELD@'
while [ -e '@HELD@' ] && kill -0 @PID@ 2>/dev/null; do sleep 0.1; done
"#;

	/// a hook that goes on for a minute by itself, and says which processes run then: its own and that of git
	const SLEEPS: &str = r#"#!/bin/sh
echo $$,$PPID > '@PIDS@'
touch '@HELD@'
exec sleep 60
"#;

	/// makes a small disk that nobody sees, and takes it away again, also when nobody is left to hear that it is ready
	const DISK: &str = r#"
trap '' PIPE
hdiutil create -quiet -size "$3" -type SPARSE -layout NONE -fs HFS+ -volname "$2" "$1" &&
	hdiutil attach -quiet -nobrowse -owners on -mountpoint "$2" "$1.sparseimage" &&
	echo ready && read -r _
hdiutil detach -quiet -force "$2"
rm -f "$1.sparseimage"
"#;

	/// where the disk of a journey is
	const DISK_FOLDER: &str = "disk";

	/// where the trash and the sign of a hook that stands still are
	pub const TRASH: &str = "bin/trash";
	pub const HELD: &str = "run/held";

	/// a github tool with a login and not one repository, so that the app has nothing to say about it
	const GH: &str = r#"#!/bin/sh
case "$*" in
*orgs* | *repos*) echo '[]' ;;
*) echo '{"login":"ada","avatar_url":null}' ;;
esac
"#;

	/// openssh finds its config in the home of the account whatever the home of a journey is, so it is told to read
	/// the one of the journey, or none where there is none, and a call that names a file already goes on as it is
	const SSH: &str = r#"#!/bin/sh
for word; do [ "$word" = -F ] && exec /usr/bin/ssh "$@"; done
config="$HOME/.ssh/config"; [ -f "$config" ] || config=/dev/null
exec /usr/bin/ssh -F "$config" "$@"
"#;

	/// what macos keeps every program of a journey from, whatever a click in the app may start: the network, the
	/// real trash, the real gh and the real gpg, which leaves files in the home as soon as it is asked for its keys,
	/// other apps, what is mine on this mac, and every place to write but its own
	const LIMITS: &str = r#"
(version 1)
(allow default)
(deny network-outbound (remote ip))
(deny process-exec (literal "/usr/bin/open") (literal "/usr/bin/trash"))
(deny process-exec file-read*
	(literal "/opt/homebrew/bin/gh")
	(literal "/usr/local/bin/gh")
	(subpath "/opt/homebrew/Cellar/gh")
	(subpath "/usr/local/Cellar/gh"))
(deny process-exec file-read*
	(literal "/opt/homebrew/bin/gpg")
	(literal "/usr/local/bin/gpg"))
(deny file-write*)
(allow file-write* (subpath (param "ROOT")) (subpath "/dev"))
(deny file-read*
	(literal (string-append (param "MINE") "/.gitconfig"))
	(subpath (string-append (param "MINE") "/.config"))
	(subpath (string-append (param "MINE") "/.gnupg"))
	(subpath (string-append (param "MINE") "/.ssh"))
	(subpath (string-append (param "MINE") "/Library/Application Support/Gooey")))
"#;

	pub fn new(name: &str, hash: Hash) -> Outcome<Self> {
		// the folder stands in a script, where only letters mean nothing more than themselves
		let name = name.replace(|letter: char| !letter.is_ascii_alphanumeric(), "-");
		let folder = format!("gooey-journey-{}-{name}", process::id());
		let root = env::temp_dir().canonicalize()?.join(folder);
		DirBuilder::new().mode(0o700).create(&root)?;
		let world = Self { root, helpers: RefCell::default() };
		for folder in ["bin", "run", "tmp", "now/place", "trashed"] {
			fs::create_dir_all(world.root.join(folder))?;
		}
		let point = Self::POINT.replace("@RUN@", &world.run().display().to_string());
		let git = Self::GIT.replace("@DATE@", Self::DATE).replace("@GIT@", &Self::installed("git")?.display().to_string());
		let (git, trash) = (point.clone() + &git, point + Self::MOVER);
		for (program, script) in
			[("bin/git", &git[..]), ("bin/gh", Self::GH), ("bin/ssh", Self::SSH), (Self::TRASH, &trash)]
		{
			Self::script(&world.root.join(program), script)?;
		}
		symlink("/usr/bin/ssh-keygen", world.root.join("bin/ssh-keygen"))?;
		world.make_home(hash)?;
		Ok(world)
	}

	/// writes a program that only i can run
	pub fn script(file: &Path, script: &str) -> Outcome {
		if let Some(folder) = file.parent() {
			fs::create_dir_all(folder)?;
		}
		fs::write(file, script)?;
		Ok(fs::set_permissions(file, Permissions::from_mode(0o700))?)
	}

	/// a program of this mac by its name
	pub fn installed(name: &str) -> Outcome<PathBuf> {
		let path = env::var_os("PATH").unwrap_or_default();
		let mut programs = env::split_paths(&path).map(|folder| folder.join(name));
		let found = programs.find(|program| program.is_file());
		found.ok_or_else(|| Failure(format!("there is no {name} on this mac")))
	}

	/// starts something that says when it is ready and then runs until its input ends
	fn hold(&self, mut command: Command) -> Outcome {
		let mut helper = command
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			// a control-c that ends the harness must not end what still has to clean up
			.process_group(0)
			.spawn()?;
		let mut said = String::new();
		if let Some(output) = helper.stdout.take() {
			BufReader::new(output).read_line(&mut said)?;
		}
		self.helpers.borrow_mut().push(helper);
		match said.trim() == "ready" {
			true => Ok(()),
			false => Failure::because(format!("{command:?} did not start")),
		}
	}

	/// a disk of its own with so much room, which is empty in every place
	pub fn add_disk(&self, size: &str) -> Outcome {
		let disk = self.root.join(Self::DISK_FOLDER);
		fs::create_dir(&disk)?;
		let mut maker = Command::new("/bin/sh");
		maker
			.args(["-c", Self::DISK, "disk"])
			.args([&self.root.join("image"), &disk])
			.arg(size)
			.env_clear()
			.env("HOME", self.home())
			.env("PATH", "/usr/bin:/bin");
		self.hold(maker)?;
		self.empty_disk()
	}

	/// the folder on the disk that a journey uses, without what macos writes beside it
	fn empty_disk(&self) -> Outcome {
		let disk = self.root.join(Self::DISK_FOLDER);
		if disk.exists() {
			let place = disk.join("place");
			Self::remove(&place)?;
			fs::create_dir(place)?;
		}
		Ok(())
	}

	/// the gpg of this mac with a key that only this journey ever knows
	/// the time stands still for it, or no signature would come out as the one that plain git makes
	/// the agent has a folder of its own beside the home, because it ends as soon as it finds its folder gone, and the
	/// home is gone for a moment before every step
	pub fn add_gpg(&self) -> Outcome {
		let gpg = Self::installed("gpg")?.canonicalize()?;
		symlink(&gpg, self.root.join("bin/gpg"))?;
		let (folder, agents) = (self.home().join(".gnupg"), self.root.join("agent"));
		for folder in [&folder, &agents] {
			DirBuilder::new().mode(0o700).create(folder)?;
			// the way to this folder is longer than the name of a socket may be
			for (name, socket) in [("S.gpg-agent", "s"), ("S.gpg-agent.ssh", "t")] {
				let socket = self.root.join(socket);
				let leads_there = format!("%Assuan%\nsocket={}\n", socket.display());
				fs::write(folder.join(name), leads_there)?;
			}
		}
		fs::write(agents.join("gpg-agent.conf"), "extra-socket none\nbrowser-socket none\ndisable-scdaemon\n")?;
		let now = Self::DATE.replace(['-', ':', 'Z'], "");
		let options =
			[&format!("faked-system-time {now}!"), "no-autostart", "no-random-seed-file", "no-auto-check-trustdb", ""];
		fs::write(folder.join("gpg.conf"), options.join("\n"))?;
		let mut agent = self.command(&gpg.with_file_name("gpg-agent"));
		agent.arg("--homedir").arg(agents);
		agent.args(["--quiet", "--daemon", "/bin/sh", "-c"]);
		agent.arg("echo ready; read -r _");
		self.hold(agent)?;
		let made = self
			.command(&gpg)
			.args(["--batch", "--quiet", "--passphrase", ""])
			.args(["--quick-generate-key", Self::GPG_NAME])
			.args(["ed25519", "sign", "never"])
			.stderr(Stdio::null())
			.status()?;
		// gpg looks at whom it trusts now, and not in the middle of a journey
		let trusted = self.command(&gpg).args(["--batch", "--quiet", "--check-trustdb"]).stderr(Stdio::null()).status()?;
		match made.success() && trusted.success() {
			true => Ok(()),
			false => Failure::because("the gpg key could not be made"),
		}
	}

	/// what tells the gpg key from every other one
	pub fn gpg_key(&self) -> Outcome<String> {
		let listed = self
			.command(&self.root.join("bin/gpg"))
			.args(["--batch", "--with-colons", "--list-secret-keys"])
			.stderr(Stdio::piped())
			.output()?;
		let listed = String::from_utf8_lossy(&listed.stdout);
		let key = listed.lines().find_map(|line| line.strip_prefix("fpr:"));
		let key = key.map(|key| String::from(key.trim_matches(':')));
		key.ok_or(Failure(String::from("there is no gpg key")))
	}

	pub fn root(&self) -> &Path {
		&self.root
	}

	/// where the app and the git around it say how far they are
	pub fn run(&self) -> PathBuf {
		self.root.join("run")
	}

	pub fn home(&self) -> PathBuf {
		self.now().join("home")
	}

	/// the folder with the home and the repositories that the app is used with now
	fn now(&self) -> PathBuf {
		self.root.join("now")
	}

	pub fn support(&self) -> PathBuf {
		self.home().join("Library/Application Support/Gooey")
	}

	/// the folder of the activity log, which is not there before the app has run
	pub fn log(&self) -> PathBuf {
		self.support().join("activity")
	}

	/// an app that was never started before, on a mac with nothing but a name for commits
	fn make_home(&self, hash: Hash) -> Outcome {
		fs::create_dir_all(self.support())?;
		fs::write(
			self.home().join(".gitconfig"),
			format!(
				"[user]\n\tname = Ada\n\temail = ada@example.com\n[init]\n\tdefaultBranch = main\n\
				\tdefaultObjectFormat = {hash}\n[maintenance]\n\tauto = false\n[gc]\n\tauto = 0\n"
			),
		)?;
		let settings = Settings {
			silenced: Notification::ALL.into_iter().collect(),
			fetches: FetchInterval::Never,
			..Settings::default()
		};
		settings.save(&self.support().join("settings.json")).map_err(|error| Failure(error.to_string()))
	}

	fn remove(folder: &Path) -> io::Result<()> {
		match fs::remove_dir_all(folder) {
			Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
			_ => Ok(()),
		}
	}

	/// the place that a journey is set up in once, and that every step starts from
	pub fn start(&self) -> Place<'_> {
		Place { world: self, root: self.now().join("place") }
	}

	/// the start as it was, in the very folder it was made in, because git writes some paths down whole
	/// whatever was there before is gone
	pub fn fresh(&self) -> Outcome<Place<'_>> {
		let start = self.root.join("start");
		// nothing has touched the start before the first copy of it is asked for
		if !start.exists() {
			fs::rename(self.now(), &start)?;
		}
		Self::remove(&self.now())?;
		let copied = Command::new("/bin/cp").arg("-Rpc").args([start, self.now()]).status()?;
		if !copied.success() {
			return Failure::because("the start could not be copied");
		}
		self.empty_disk()?;
		// a step that failed can have left one behind
		self.never_stop()?;
		Ok(self.start())
	}

	/// what stands in for the github tool from now on, which is none at all without a script
	pub fn use_gh(&self, script: Option<&str>) -> Outcome {
		let gh = self.root.join("bin/gh");
		match script {
			Some(script) => Self::script(&gh, script),
			None => Ok(Self::forget(&gh)?),
		}
	}

	/// a command that knows nothing of the person whose mac this is
	pub fn command(&self, program: &Path) -> Command {
		let mut mine = OsString::from("MINE=");
		// a mac where nobody has a home has nothing in it to keep away from
		mine.push(env::home_dir().unwrap_or_else(|| PathBuf::from("/var/empty")));
		let mut root = OsString::from("ROOT=");
		root.push(&self.root);
		let mut command = Command::new("/usr/bin/sandbox-exec");
		command
			.arg("-D")
			.arg(mine)
			.arg("-D")
			.arg(root)
			.args(["-p", Self::LIMITS])
			.arg(program)
			.env_clear()
			.env("HOME", self.home())
			.env("TMPDIR", self.root.join("tmp"))
			.env("PATH", format!("{}/bin:/usr/bin:/bin", self.root.display()))
			.env("LANG", "en_US.UTF-8")
			.env("TZ", "UTC");
		command
	}

	/// makes the git of the app stop at the nth point from now on, where every command that changes something has
	/// one before it and one after it
	pub fn stop_at(&self, point: usize) -> Outcome {
		self.never_stop()?;
		Ok(fs::write(self.run().join("stop"), point.to_string())?)
	}

	pub fn never_stop(&self) -> Outcome {
		for file in ["stop", "stopped", "points"] {
			Self::forget(&self.run().join(file))?;
		}
		Ok(())
	}

	/// lets a hook that stands still go on
	pub fn let_go(&self) -> Outcome {
		Ok(Self::forget(&self.root.join(Self::HELD))?)
	}

	fn forget(file: &Path) -> io::Result<()> {
		match fs::remove_file(file) {
			Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
			_ => Ok(()),
		}
	}

	pub fn has_stopped(&self) -> bool {
		self.run().join("stopped").exists()
	}

	/// the last point that was counted, in words
	pub fn last_point(&self) -> String {
		let points = fs::read_to_string(self.run().join("points")).unwrap_or_default();
		String::from(points.lines().last().unwrap_or("before anything ran"))
	}
}

impl Drop for World {
	fn drop(&mut self) {
		self.let_go().ok();
		for helper in self.helpers.get_mut() {
			drop(helper.stdin.take());
			helper.wait().ok();
		}
		// with KEEP the folder stays, to look at what a journey left in it
		if env::var_os("KEEP").is_none() {
			Self::remove(&self.root).ok();
		}
	}
}

/// a folder with the repositories of a journey: `repo`, and what else its start puts beside it
pub struct Place<'world> {
	pub world: &'world World,
	pub root: PathBuf,
}

impl Place<'_> {
	/// the repository, wherever a journey moved it
	pub fn repo(&self) -> PathBuf {
		let moved = self.root.join("elsewhere/repo");
		match moved.exists() {
			true => moved,
			false => self.root.join("repo"),
		}
	}

	/// writes a file of the repository
	pub fn write(&self, file: &str, content: &str) -> Outcome {
		let file = self.repo().join(file);
		if let Some(folder) = file.parent() {
			fs::create_dir_all(folder)?;
		}
		Ok(fs::write(file, content)?)
	}

	/// makes a key without a passphrase, which only this journey ever knows
	pub fn make_key(&self, name: &str) -> Outcome {
		let folder = self.world.home().join(".ssh");
		DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
		let made = self
			.world
			.command(Path::new("/usr/bin/ssh-keygen"))
			.args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f"])
			.arg(folder.join(name))
			.status()?;
		match made.success() {
			true => Ok(()),
			false => Failure::because("the key could not be made"),
		}
	}

	/// writes a file that only i can read, as programs keep what is about keys
	pub fn write_private(&self, file: &Path, content: &str) -> Outcome {
		if let Some(folder) = file.parent() {
			fs::create_dir_all(folder)?;
		}
		fs::write(file, content)?;
		Ok(fs::set_permissions(file, Permissions::from_mode(0o600))?)
	}

	/// writes something at the end of my own git config
	pub fn add_to_config(&self, lines: &str) -> Outcome {
		let mut config = OpenOptions::new().append(true).open(self.world.home().join(".gitconfig"))?;
		Ok(config.write_all(lines.as_bytes())?)
	}

	/// gives a setting of the app another value, as when i chose it earlier
	pub fn set(&self, setting: &str, value: &str) -> Outcome {
		let file = self.world.support().join("settings.json");
		let mut settings = serde_json::from_slice::<serde_json::Value>(&fs::read(&file)?)?;
		settings[setting] = serde_json::from_str(value)?;
		Ok(fs::write(file, settings.to_string())?)
	}

	/// what the list of repositories holds, each under a name of its own and all of them in one folder of the list
	pub fn list(&self, listed: &[(&str, &str)]) -> Outcome {
		let listed =
			listed.iter().map(|(name, folder)| json!({ "folder": self.root.join(folder), "name": name, "group": "Work" }));
		let listed = listed.collect::<Vec<_>>();
		let list = json!({ "listed": listed, "groups": ["Work"], "default_folder": null });
		self.set("repositories", &list.to_string())
	}

	/// writes a file and commits everything, with the name of the file as the words of the commit
	pub fn commit(&self, file: &str, content: &str) -> Outcome {
		self.write(file, content)?;
		self.git("add --all")?;
		self.git(&format!("commit --quiet --message={file}"))
	}

	/// runs git in the repository, as a person does in a terminal
	pub fn git(&self, options: &str) -> Outcome {
		self.git_in(&self.repo().to_string_lossy(), options)
	}

	pub fn git_in(&self, folder: &str, options: &str) -> Outcome {
		self.ask(&self.root.join(folder), &options.split_whitespace().collect::<Vec<_>>())?;
		Ok(())
	}

	/// puts another content of a file into the index, whatever the file itself holds
	pub fn stage(&self, file: &str, content: &str) -> Outcome {
		let options = ["hash-object", "-w", "--stdin"];
		let hash = self.tell(&self.repo(), &options, content.as_bytes())?;
		let hash = String::from_utf8_lossy(&hash);
		let hash = hash.trim();
		self.git(&format!("update-index --add --cacheinfo 100644,{hash},{file}"))
	}

	/// the commit that is checked out
	pub fn head(&self) -> Outcome<String> {
		let commit = self.ask(&self.repo(), &["rev-parse", "HEAD"])?;
		Ok(String::from(String::from_utf8_lossy(&commit).trim()))
	}

	/// runs git as a person does who is told no, or that there is a conflict
	pub fn git_stops(&self, options: &str) -> Outcome {
		match self.git(options) {
			Ok(()) => Failure::because(format!("git {options} should have stopped")),
			Err(_) => Ok(()),
		}
	}

	/// the output of a git command, which must succeed
	pub fn ask(&self, folder: &Path, options: &[&str]) -> Outcome<Vec<u8>> {
		self.tell(folder, options, &[])
	}

	/// the output of a git command that reads something
	pub fn tell(&self, folder: &Path, options: &[&str], input: &[u8]) -> Outcome<Vec<u8>> {
		let mut git = self
			.world
			.command(&World::installed("git")?)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("GIT_AUTHOR_DATE", World::DATE)
			.env("GIT_COMMITTER_DATE", World::DATE)
			.env("GIT_EDITOR", "true")
			.current_dir(folder)
			.args(options)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()?;
		if let Some(mut pipe) = git.stdin.take() {
			pipe.write_all(input)?;
		}
		let output = git.wait_with_output()?;
		if !output.status.success() {
			let words = String::from_utf8_lossy(&output.stderr);
			return Failure::because(format!("git {}: {words}", options.join(" ")));
		}
		Ok(output.stdout)
	}

	/// makes every commit, push and rebase of the repository fail in one of its hooks
	pub fn fail_hook(&self, name: &str) -> Outcome {
		self.hook(name, "#!/bin/sh\necho 'the hook says no' >&2\nexit 1\n")
	}

	/// makes it wait in one of its hooks until it is let go
	pub fn slow_hook(&self, name: &str) -> Outcome {
		let held = self.world.root.join(World::HELD);
		let script =
			World::SLOW.replace("@HELD@", &held.display().to_string()).replace("@PID@", &process::id().to_string());
		self.hook(name, &script)
	}

	/// makes it take a minute in one of its hooks, whatever is let go
	pub fn sleeping_hook(&self, name: &str) -> Outcome {
		let held = self.world.root.join(World::HELD);
		let script = World::SLEEPS
			.replace("@HELD@", &held.display().to_string())
			.replace("@PIDS@", &self.world.run().join("pids").display().to_string());
		self.hook(name, &script)
	}

	/// whether the sleeping hook or the git that waits for it still runs, where an end that was asked for gets a moment
	pub fn still_sleeps(&self) -> Outcome<bool> {
		let pids = fs::read_to_string(self.world.run().join("pids"))?;
		let began = Instant::now();
		loop {
			let mut runs = Command::new("/bin/ps");
			runs.args(["-p", pids.trim()]).stdout(Stdio::null());
			if !runs.status()?.success() {
				return Ok(false);
			}
			if began.elapsed() > Duration::from_secs(10) {
				return Ok(true);
			}
			thread::sleep(Duration::from_millis(50));
		}
	}

	fn hook(&self, name: &str, script: &str) -> Outcome {
		World::script(&self.repo().join(".git/hooks").join(name), script)
	}

	pub fn picture(&self) -> Outcome<Picture> {
		let mut picture = Picture::default();
		self.look_at(&self.root, &mut picture)?;
		self.look_at(&self.world.home(), &mut picture)?;
		self.look_at_the_app(&mut picture)?;
		Ok(picture)
	}

	/// what the app keeps for itself and somebody would miss
	fn look_at_the_app(&self, picture: &mut Picture) -> Outcome {
		let settings = fs::read(self.world.support().join("settings.json"))?;
		let settings = serde_json::from_slice::<serde_json::Value>(&settings)?;
		for name in ["identities", "log_kept", "git"] {
			picture.see(format!("settings {name}"), settings[name].to_string());
		}
		// one without a group is there because the app was opened with it
		let listed = settings["repositories"]["listed"].as_array();
		for (at, listed) in listed.into_iter().flatten().enumerate() {
			if listed["group"].is_string() {
				picture.see(format!("list {at}"), listed.to_string());
			}
		}
		let log = self.world.log();
		if !log.is_dir() {
			return Ok(());
		}
		for file in fs::read_dir(log)? {
			let file = file?;
			let name = file.file_name().to_string_lossy().into_owned();
			let content = String::from_utf8_lossy(&fs::read(file.path())?).into_owned();
			if name.starts_with(World::OLD_DAYS) {
				picture.see(format!("log {name}"), content);
			}
		}
		Ok(())
	}

	fn look_at(&self, folder: &Path, picture: &mut Picture) -> Outcome {
		for found in fs::read_dir(folder)? {
			let path = found?.path();
			let name = path.strip_prefix(&self.root);
			let name = name.or_else(|_| path.strip_prefix(self.world.now()))?;
			let name = name.to_string_lossy();
			// what is on another disk is looked at as if it stood here
			let kind = match path == self.root.join("elsewhere") {
				true => path.metadata()?,
				false => path.symlink_metadata()?,
			};
			if path.join("HEAD").is_file() && path.join("objects").is_dir() {
				let is_bare = !path.ends_with(".git");
				let tree = if is_bare { &path } else { folder };
				self.look_at_repository(tree, &path, name.trim_end_matches("/.git"), picture)?;
			} else if name.ends_with("/.git") {
				// a linked worktree or a submodule, which only names the folder that its repository keeps for it
				let git = fs::read_to_string(&path)?;
				let git = folder.join(git.trim_start_matches("gitdir:").trim());
				if git.is_dir() {
					self.look_at_repository(folder, &git, name.trim_end_matches("/.git"), picture)?;
				}
			} else if path == self.world.home().join("Library") {
				// the app and macos write there all the time
			} else if kind.is_dir() {
				self.look_at(&path, picture)?;
			} else {
				let content = match kind.is_symlink() {
					true => fs::read_link(&path)?.to_string_lossy().into_owned(),
					false => String::from_utf8_lossy(&fs::read(&path)?).into_owned(),
				};
				let mode = kind.permissions().mode();
				picture.see(format!("file {name}"), format!("{mode:o} {content}"));
			}
		}
		Ok(())
	}

	/// everything a repository knows apart from its objects, its reflogs and what gooey keeps for itself
	fn look_at_repository(&self, folder: &Path, git: &Path, name: &str, picture: &mut Picture) -> Outcome {
		let ask =
			|options: &[&str]| -> Outcome<String> { Ok(String::from_utf8_lossy(&self.ask(folder, options)?).into_owned()) };
		picture.see(format!("{name} HEAD"), fs::read_to_string(git.join("HEAD"))?);
		let references = ask(&["for-each-ref", "--format=%(refname) %(objectname) %(symref)"])?;
		for reference in references.lines().filter(|line| !line.starts_with("refs/gooey/")) {
			let (reference, object) = reference.split_once(' ').unwrap_or((reference, ""));
			picture.see(format!("{name} {reference}"), object);
		}
		// the order of two settings means nothing, but the one among the values of a single setting does
		let settings = ask(&["config", "--local", "--list"])?;
		let mut settings = settings.lines().collect::<Vec<_>>();
		settings.sort_by_key(|setting| setting.split_once('=').map(|(name, _)| name));
		picture.see(format!("{name} config"), settings.join("\n"));
		if git.join("config").is_file() {
			picture.see(format!("{name} file with the config"), fs::read_to_string(git.join("config"))?);
		}
		if git.join("info/exclude").is_file() {
			picture.see(format!("{name} file with the excludes"), fs::read_to_string(git.join("info/exclude"))?);
		}
		if git.join("worktrees").is_dir() {
			picture.see(format!("{name} worktrees"), ask(&["worktree", "list", "--porcelain"])?);
		}
		if folder == git {
			return Ok(());
		}
		for line in ask(&["ls-files", "--stage", "-v", "-z"])?.split_terminator('\0') {
			let (what, file) = line.split_once('\t').unwrap_or((line, ""));
			let stage = what.chars().last().unwrap_or_default();
			picture.see(format!("{name} index {stage} {file}"), what);
		}
		let stashes = ask(&["stash", "list", "--format=%H %gs"])?;
		for (at, stash) in stashes.lines().enumerate() {
			picture.see(format!("{name} stash {at}"), stash);
		}
		for waits in [
			"MERGE_HEAD",
			"MERGE_MSG",
			"MERGE_MODE",
			"SQUASH_MSG",
			"CHERRY_PICK_HEAD",
			"REVERT_HEAD",
			"rebase-merge",
			"rebase-apply",
			"sequencer",
			"index.lock",
			"HEAD.lock",
		] {
			let waits = git.join(waits);
			if waits.exists() {
				let content = fs::read_to_string(&waits).unwrap_or_default();
				let file = waits.file_name().unwrap_or_default().to_string_lossy();
				// git drops empty lines at the end of a message when it is used
				picture.see(format!("{name} waits {file}"), content.trim_end());
			}
		}
		Ok(())
	}

	/// what of an earlier picture is neither where it was nor anywhere in the repository, by its names
	/// something that only an undo entry, a stash or the reflog still has is not lost
	/// what is never kept there, such as a setting or a key, has to be as it was unless the action itself changes it,
	/// which the picture of what is done says, or none while the action is only halfway
	pub fn lost(&self, before: &Picture, done: Option<&Picture>) -> Outcome<Vec<String>> {
		let repo = self.repo();
		let now = self.picture()?;
		let options = ["rev-list", "--objects", "--all", "--reflog", "--indexed-objects"];
		let mut all = self.ask(&repo, &options)?;
		// a submodule keeps the content of its files itself
		for name in now.0.keys() {
			let folder = name.strip_suffix(" HEAD").map(|name| self.root.join(name));
			if let Some(inside) = folder.filter(|folder| folder.starts_with(&repo) && *folder != repo) {
				all.extend(self.ask(&inside, &options)?);
			}
		}
		let all = String::from_utf8_lossy(&all).into_owned();
		let kept = all.lines().filter_map(|line| line.split(' ').next()).collect::<BTreeSet<_>>();
		let mut copies = Vec::new();
		Self::contents(&repo.join(".git/gooey"), &mut copies)?;
		let mut lost = Vec::new();
		for (name, was) in &before.0 {
			let moved = name.replacen("repo", "elsewhere/repo", 1);
			let is_meant = || done.is_none_or(|done| done.0.get(name) != Some(was));
			let is_kept = if [name, &moved].into_iter().any(|name| now.0.get(name) == Some(was)) {
				true
			} else if name.starts_with("file ") && !name.starts_with("file home/") {
				let content = was.split_once(' ').map_or("", |(_, content)| content);
				let hash = self.tell(&repo, &["hash-object", "--stdin"], content.as_bytes())?;
				let hash = String::from_utf8_lossy(&hash);
				kept.contains(hash.trim()) || copies.iter().any(|copy| copy == content.as_bytes())
			} else if let Some(name) = name.strip_prefix("repo ") {
				let hash = match name.split(' ').next() {
					Some("index") => was.split(' ').nth(2),
					Some("stash") => was.split(' ').next(),
					_ if name.starts_with("refs/") => was.split(' ').next(),
					_ => None,
				};
				hash.map_or_else(is_meant, |hash| hash.is_empty() || kept.contains(hash))
			} else {
				// a day of the log is nowhere else
				!name.starts_with("log ") && is_meant()
			};
			if !is_kept {
				lost.push(name.clone());
			}
		}
		Ok(lost)
	}

	fn contents(folder: &Path, contents: &mut Vec<Vec<u8>>) -> Outcome {
		if folder.is_dir() {
			for found in fs::read_dir(folder)? {
				let path = found?.path();
				match path.is_dir() {
					true => Self::contents(&path, contents)?,
					false => contents.push(fs::read(&path)?),
				}
			}
		}
		Ok(())
	}
}

/// everything that a person could miss in the repositories of a place, each thing by a name
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Picture(pub BTreeMap<String, String>);

impl Picture {
	fn see(&mut self, name: String, content: impl Into<String>) {
		self.0.insert(name, content.into());
	}

	/// the picture without the things that have one of these words in their names
	pub fn without(&self, words: &[&str]) -> Self {
		let mut picture = self.clone();
		picture.0.retain(|name, _| !words.iter().any(|words| name.contains(words)));
		picture
	}

	/// fails with every difference to the picture that should be there
	pub fn must_be(&self, wanted: &Self, what: &str) -> Outcome {
		if self == wanted {
			return Ok(());
		}
		let mut words = format!("{what}, but");
		for name in BTreeSet::from_iter(self.0.keys().chain(wanted.0.keys())) {
			let (is, should_be) = (self.0.get(name), wanted.0.get(name));
			if is != should_be {
				words += &format!("\n      {name}\n        is        {is:?}\n        should be {should_be:?}");
			}
		}
		Failure::because(words)
	}
}

impl Display for Picture {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		for (name, content) in &self.0 {
			writeln!(formatter, "      {name}: {content:?}")?;
		}
		Ok(())
	}
}
