use {
	super::{BinaryError, Effect, Invocation, Program, Runner, ShellWord},
	rustix::fs::{Access, access},
	std::{
		collections::BTreeSet,
		env,
		ffi::OsString,
		fmt::{self, Display, Formatter},
		fs::{self, DirBuilder, Permissions},
		io,
		os::unix::{
			ffi::OsStrExt,
			fs::{DirBuilderExt, PermissionsExt},
		},
		path::{Path, PathBuf},
		sync::PoisonError,
	},
};

/// what an openssh says about itself, as in `OpenSSH_10.6p1`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenSshVersion(String);

impl OpenSshVersion {
	fn parse(said: &[u8]) -> Option<Self> {
		let rest = str::from_utf8(said).ok()?.strip_prefix("OpenSSH_")?;
		let ends = |sign: char| sign == ',' || sign.is_whitespace();
		let version = rest.split(ends).next()?;
		let is_version = version.starts_with(|sign: char| sign.is_ascii_digit())
			&& version.len() < 40
			&& version.bytes().all(|byte| byte.is_ascii_graphic());
		is_version.then(|| Self(String::from(version)))
	}
}

impl Display for OpenSshVersion {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		write!(formatter, "OpenSSH {}", self.0)
	}
}

/// finding the openssh that the app uses, and having git use the same one
impl Runner {
	/// the one of macos, and where homebrew puts its own, which can be there without a link among its other programs
	pub const APPLE_OPENSSH: &'static str = "/usr/bin";
	const OPENSSH_FOLDERS: [&'static str; 5] = [
		Self::APPLE_OPENSSH,
		"/opt/homebrew/bin",
		"/usr/local/bin",
		"/opt/homebrew/opt/openssh/bin",
		"/usr/local/opt/openssh/bin",
	];
	/// the programs that git and the app start, which always come from the same folder
	const OF_OPENSSH: [&'static str; 2] = ["ssh", "ssh-keygen"];

	fn holds_openssh(folder: &Path) -> bool {
		let mut programs = Self::OF_OPENSSH.iter();
		programs.all(|program| folder.join(program).is_file())
	}

	/// the folders on this mac with an openssh in them, the one that is used without a choice first, and none is started
	pub fn openssh_candidates(&self) -> Vec<PathBuf> {
		let usual = Self::OPENSSH_FOLDERS.map(PathBuf::from);
		Self::openssh_in(env::split_paths(self.search_path()).chain(usual))
	}

	/// one that is there under two names is listed once, under the first of them, as every git is
	fn openssh_in(folders: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
		let mut seen = BTreeSet::new();
		folders
			.filter(|folder| folder.is_absolute())
			.filter(|folder| Self::holds_openssh(folder))
			.filter(|folder| {
				let file = folder.join("ssh").canonicalize();
				file.is_ok_and(|file| seen.insert(file))
			})
			.collect()
	}

	/// the folder that was chosen, and none where the first openssh on the search path is used
	pub fn openssh(&self) -> Option<PathBuf> {
		let openssh = self.openssh.read();
		openssh.unwrap_or_else(PoisonError::into_inner).clone()
	}

	/// whether an openssh was chosen whose program for signatures can't be run, as the script for it finds out too
	pub fn has_lost_openssh(&self) -> bool {
		let chosen = self.openssh();
		chosen.is_some_and(|chosen| access(chosen.join("ssh-keygen"), Access::EXEC_OK).is_err())
	}

	/// uses the openssh of this folder from the next command on, for every repository that is open
	pub fn use_openssh(&self, folder: Option<PathBuf>) -> io::Result<()> {
		let handed_on = folder.as_deref().map(|folder| self.hand_on(folder));
		*self.openssh.write().unwrap_or_else(PoisonError::into_inner) = folder;
		handed_on.unwrap_or(Ok(()))
	}

	/// the folder of the app that stands in front of the search path of git
	fn handed_on(&self) -> PathBuf {
		self.log.folder.with_file_name("openssh")
	}

	/// writes a script for each program that starts the one of the chosen openssh
	/// git looks for them by their names, also where a setting says `ssh` with options, and the folder of the chosen
	/// ones can't stand on its search path itself, because the other programs in it would then be used too
	/// a link would do as long as the program is there, but once it is gone git would go on to the next one without a word
	fn hand_on(&self, openssh: &Path) -> io::Result<()> {
		let folder = self.handed_on();
		DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
		for name in Self::OF_OPENSSH {
			let program = openssh.join(name);
			let program = ShellWord(program.as_os_str().as_bytes());
			let script = format!(
				"#!/bin/sh\n[ -x {program} ] || {{ echo 'The OpenSSH that Gooey uses is gone. Choose another one in the Signing tab of Preferences.' >&2; exit 127; }}\nexec {program} \"$@\"\n"
			);
			let unfinished = folder.join(format!("{name}.unfinished"));
			fs::write(&unfinished, script)?;
			fs::set_permissions(&unfinished, Permissions::from_mode(0o700))?;
			fs::rename(&unfinished, folder.join(name))?;
		}
		Ok(())
	}

	/// the search path of git, with the openssh in front of it that was chosen
	pub(super) fn git_search_path(&self) -> OsString {
		if self.openssh().is_none() {
			return self.with_homebrew.clone();
		}
		let folders = env::split_paths(&self.with_homebrew);
		let folders = [self.handed_on()].into_iter().chain(folders);
		// a home with a colon in its name can't stand on a search path, and in the folder that macos keeps empty git
		// finds no openssh and says so, while an empty path would be the folder of the repository
		env::join_paths(folders).unwrap_or_else(|_| OsString::from("/var/empty"))
	}

	/// the version of the openssh in a folder, once it is sure that both of its programs are there
	pub async fn openssh_version(&self, folder: &Path) -> Result<OpenSshVersion, BinaryError> {
		if !Self::holds_openssh(folder) {
			return Err(BinaryError::NoOpenSsh);
		}
		let program = Program::Candidate(folder.join("ssh").into());
		let asked = Invocation::tool(program, Effect::Reads, &self.log.folder, &["-V"]);
		let outcome = self.answer_in_time(asked).await?;
		// it answers on its error output
		let version = OpenSshVersion::parse(&outcome.errors).filter(|_| outcome.succeeded());
		version.ok_or(BinaryError::NoOpenSsh)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::OpenSshVersion,
		crate::{
			command::{ActivityLog, BinaryError, Effect, Invocation, Program, Runner},
			git::Signing,
			sandbox::{Random, Sandbox},
			vcs::Failure,
		},
		std::{
			env, fs,
			io::ErrorKind,
			path::{Path, PathBuf},
			sync::Arc,
			time::{Duration, Instant},
		},
	};

	impl Sandbox {
		/// a folder with a script for each program of openssh, where the one for keys is the installed one unless a
		/// test needs another
		pub(crate) fn openssh(&self, name: &str, ssh: &str, ssh_keygen: Option<&str>) -> PathBuf {
			let folder = self.root().join(name);
			fs::create_dir_all(&folder).expect("a folder");
			let installed = "exec /usr/bin/ssh-keygen \"$@\"";
			let programs = [("ssh", ssh), ("ssh-keygen", ssh_keygen.unwrap_or(installed))];
			for (program, script) in programs {
				let file = folder.join(program);
				fs::write(&file, format!("#!/bin/sh\n{script}\n")).expect("written");
				Self::make_executable(&file);
			}
			folder
		}

		/// a runner whose git finds the ssh of this folder and no other one
		pub(crate) fn logging_in_with(&self, openssh: &Path) -> Arc<Runner> {
			let log = ActivityLog::open(&self.root().join("log")).expect("the log opens");
			let path = Self::search_path(self.root());
			let mut runner = Runner::confined(PathBuf::from("git"), log, self.root(), path);
			// what keeps git from the real ssh would keep it from this one too
			runner.environment.retain(|(name, _)| name != "GIT_SSH");
			runner.use_openssh(Some(openssh.to_path_buf())).expect("chosen");
			Arc::new(runner)
		}
	}

	#[test]
	fn parse_test_only_what_openssh_says_about_itself_is_a_version() {
		for (said, expected) in [
			("OpenSSH_10.6p1, LibreSSL 3.3.6\n", Some("OpenSSH 10.6p1")),
			("OpenSSH_9.8p1 Homebrew, OpenSSL 3.3.1\n", Some("OpenSSH 9.8p1")),
			("OpenSSH_11.0\n", Some("OpenSSH 11.0")),
			("", None),
			("OpenSSH_", None),
			("OpenSSH_, LibreSSL", None),
			("OpenSSH_beta", None),
			("OpenSSH_9.8\x1b[31m, x", None),
			("Dropbear v2024.86", None),
			("warning\nOpenSSH_9.8p1", None),
		] {
			let version = OpenSshVersion::parse(said.as_bytes());
			let version = version.map(|version| version.to_string());
			assert_eq!(version.as_deref(), expected, "{said:?}");
		}
		let mut random = Random(87);
		for _ in 0..2000 {
			let said = random.bytes(b"OpenSSH_10.6p, \n\0\xFF", 24);
			OpenSshVersion::parse(&said);
		}
	}

	#[test]
	fn openssh_version_test_folder_that_is_none_is_refused_in_time() {
		let sandbox = Sandbox::new();
		let version = |folder: &Path| smol::block_on(sandbox.runner().openssh_version(folder));
		let good = sandbox.openssh("good", "echo 'OpenSSH_10.6p1, LibreSSL' >&2", None);
		let words = version(&good).expect("a version").to_string();
		assert_eq!(words, "OpenSSH 10.6p1");
		// both programs have to come from one place
		let half = sandbox.openssh("half", "echo OpenSSH_10.6p1 >&2", None);
		fs::remove_file(half.join("ssh-keygen")).expect("removed");
		assert_eq!(version(&half), Err(BinaryError::NoOpenSsh));
		let garbage = sandbox.openssh("garbage", "head -c 100000 /dev/zero >&2", None);
		assert_eq!(version(&garbage), Err(BinaryError::NoOpenSsh));
		assert_eq!(version(&sandbox.root().join("nowhere")), Err(BinaryError::NoOpenSsh));
		let hangs = sandbox.openssh("hangs", "sleep 600", None);
		let start = Instant::now();
		assert_eq!(version(&hangs), Err(BinaryError::Hangs));
		assert!(start.elapsed() < Duration::from_secs(60));
	}

	#[test]
	fn openssh_in_test_one_that_is_there_under_two_names_is_listed_once() {
		let sandbox = Sandbox::new();
		let real = sandbox.openssh("cellar", "", None);
		let linked = sandbox.root().join("bin");
		fs::create_dir(&linked).expect("a folder");
		for program in ["ssh", "ssh-keygen"] {
			std::os::unix::fs::symlink(real.join(program), linked.join(program)).expect("a link");
		}
		let half = sandbox.openssh("half", "", None);
		fs::remove_file(half.join("ssh-keygen")).expect("removed");
		let folders = [half, linked.clone(), real];
		assert_eq!(Runner::openssh_in(folders.into_iter()), [linked]);
	}

	#[test]
	fn openssh_in_test_folder_that_is_not_named_in_full_is_never_searched() {
		let sandbox = Sandbox::new();
		let real = sandbox.openssh("real", "", None);
		// found first by the way from the folder the app was started in, it hides the same folder under its whole name
		let folders = [PathBuf::new(), sandbox.the_way_to("real"), real.clone()];
		assert_eq!(Runner::openssh_in(folders.into_iter()), [real]);
	}

	#[test]
	fn use_openssh_test_git_the_app_and_a_command_that_says_ssh_all_start_the_chosen_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("chosen", &[("file", b"1\n")]);
		// a folder that a careless script would take for several words or run a part of
		let name = "it's $(touch ran) \"mine\"";
		let marks = "echo \"$@\" >> \"$HOME/logins\"; exit 255";
		let openssh = sandbox.openssh(name, marks, None);
		let runner = sandbox.logging_in_with(&openssh);
		let logins = || {
			let file = sandbox.root().join("home/logins");
			fs::read_to_string(file).unwrap_or_default().lines().count()
		};
		let ask = || {
			let asked = Invocation::git(Effect::Reads, &folder, &["ls-remote"]);
			let asked = asked.operand("me@host.invalid:repository.git").expect("an address");
			smol::block_on(runner.run(asked)).expect("git starts")
		};
		ask();
		assert_eq!(logins(), 1);
		sandbox.set(&folder, "core.sshCommand", "ssh -i /some/key");
		ask();
		assert_eq!(logins(), 2);
		let asked = Invocation::tool(Program::Ssh, Effect::Reads, sandbox.root(), &["-Q", "key"]);
		smol::block_on(runner.run(asked)).expect("it starts");
		assert_eq!(logins(), 3);
		// nothing else in the folder of the chosen one takes the place of another program
		fs::write(openssh.join("git"), "").expect("written");
		let handed_on = fs::read_dir(runner.handed_on()).expect("a folder");
		assert_eq!(handed_on.count(), 2);
	}

	#[test]
	fn git_search_path_test_home_with_a_colon_never_makes_git_look_into_the_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("a:b");
		fs::create_dir(&folder).expect("a folder");
		let log = ActivityLog::open(&folder.join("log")).expect("the log opens");
		let git = PathBuf::from("git");
		let runner = Runner::confined(git, log, sandbox.root(), "/usr/bin".into());
		let openssh = sandbox.openssh("openssh", "", None);
		runner.use_openssh(Some(openssh)).expect("chosen");
		let path = runner.git_search_path();
		let folders = env::split_paths(&path).collect::<Vec<_>>();
		assert!(folders.iter().all(|folder| folder.is_absolute()), "{path:?}");
	}

	#[test]
	fn use_openssh_test_one_that_is_gone_is_said_and_no_other_one_takes_its_place() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gone", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let openssh = sandbox.openssh("brewed", "exit 255", None);
		let runner = sandbox.logging_in_with(&openssh);
		fs::remove_dir_all(&openssh).expect("removed");
		let asked = Invocation::git(Effect::Reads, &folder, &["ls-remote"]);
		let asked = asked.operand("me@host.invalid:repository.git").expect("an address");
		let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--allow-empty", "-m", "x"])
			.setting("gpg.format", "ssh")
			.setting("user.signingKey", &key)
			.setting("commit.gpgSign", "true");
		for asked in [asked, commit] {
			let outcome = smol::block_on(runner.run(asked)).expect("git starts");
			let words = String::from_utf8_lossy(&outcome.errors);
			let is_said = words.contains("The OpenSSH that Gooey uses is gone");
			assert!(!outcome.succeeded() && is_said, "{words}");
		}
		let signing = Signing::new(runner, sandbox.root().to_path_buf());
		let kinds = smol::block_on(signing.key_types());
		assert_eq!(kinds, Err(Failure::NoOpenSsh(ErrorKind::NotFound)));
	}
}
