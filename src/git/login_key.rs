use {
	super::{GitError, Repository, Setting, Setup, Signing, host_keys::HostFiles, signing::ConfigFile},
	crate::command::{Effect, Invocation, Runner, ShellWord},
	std::{
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		io::ErrorKind,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// a key of openssh that one repository logs in with, in the form of the command that makes git use it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginKey(PathBuf);

impl LoginKey {
	const START: &'static str = "ssh -i ";
	/// openssh passes over a key that is not there and goes on with the usual ones, unless it is told of none
	const ONLY: &'static str = " -o IdentitiesOnly=yes -o IdentityFile=none -o Tag=";
	/// what the key of a host is told to stay away from, or openssh would try it beside the key of the repository,
	/// and the wrong account could log in
	pub(super) const TAG: &'static str = "gooey-repository";

	/// the key behind a public one, and the public one itself where only the agent has the other half
	pub fn beside(public: &Path) -> Result<Self, GitError> {
		let private = public.with_extension("");
		let file = if private.is_file() { &private } else { public };
		Self::in_file(file).ok_or(GitError::FileUnreadable(ErrorKind::InvalidFilename))
	}

	/// openssh reads a percent sign and a dollar with a brace in the name of a file as a part that it fills in
	fn in_file(file: &Path) -> Option<Self> {
		let name = file.to_str()?;
		let is_read_otherwise =
			name.contains(['%', char::REPLACEMENT_CHARACTER]) || name.contains("${") || name.contains(char::is_control);
		(file.is_absolute() && !is_read_otherwise).then(|| Self(file.to_path_buf()))
	}

	/// the key of a command that is exactly what the app writes, and none for anything that only looks like it
	pub fn parse(command: &str) -> Option<Self> {
		let word = command.strip_prefix(Self::START)?.strip_suffix(Self::TAG)?.strip_suffix(Self::ONLY)?;
		let quoted = word.strip_prefix('\'').and_then(|word| word.strip_suffix('\''));
		let name = quoted.map_or(String::from(word), |word| word.replace(r"'\''", "'"));
		// written again it is the same command, or the word was more than one
		Self::in_file(Path::new(&name)).filter(|key| key.to_string() == command)
	}

	pub fn file(&self) -> &Path {
		&self.0
	}
}

/// git hands this to a shell, and plain `ssh` is the one that every other login uses
impl Display for LoginKey {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let file = ShellWord(self.0.as_os_str().as_bytes());
		write!(formatter, "{}{file}{}{}", Self::START, Self::ONLY, Self::TAG)
	}
}

/// what a repository says about the key that it logs in with
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Login {
	/// nothing, so my own settings and the config of openssh decide
	Default,
	Key(LoginKey),
	/// a command that somebody else wrote
	Other(String),
}

impl Login {
	const ASKED: [&'static str; 5] = ["config", "--show-scope", "--null", "--name-only", "--get-regexp"];

	/// what git calls the place of the command that it logs in with in a folder, and nothing where there is none
	/// the command itself is not asked for, because one of my own can hold a password
	pub(super) async fn scope(
		runner: &Runner,
		folder: &Path,
		apart: &[&'static str],
	) -> Result<Option<Vec<u8>>, GitError> {
		let asked = Invocation::git(Effect::Reads, folder, &[apart, &Self::ASKED].concat())
			.operand(Setting::pattern(&[Setting::LogIn]))?;
		let listed = Repository::answer(runner, asked).await?.unwrap_or_default();
		let words = listed.split(|byte| *byte == 0).collect::<Vec<_>>();
		// git uses the one that it reads last
		let (found, _) = words.as_chunks::<2>();
		Ok(found.last().map(|[scope, _]| scope.to_vec()))
	}

	/// what a clone logged in with, and nothing where my own config has conditions, because one of them can name a
	/// command for that folder alone, and git can't be asked about a repository that is gone
	/// the condition that the app writes itself for the keys of the hosts names no command, so it does not count
	pub(super) async fn of_a_clone(runner: &Runner, parent: &Path) -> Option<Self> {
		let options = [&Signing::NO_REPOSITORY[..], &["config", "--null", "--get-regexp", r"^includeif\."]];
		let asked = Invocation::git(Effect::Reads, parent, &options.concat());
		let conditions = Repository::answer(runner, asked).await.ok()?;
		let conditions = HostFiles::listed(&conditions.unwrap_or_default());
		let are_ours = conditions.iter().all(HostFiles::is_lead);
		are_ours.then_some(Self::Default)
	}
}

impl Repository {
	/// what the config of this repository says about logging in, with the files that it includes
	pub async fn login(&self) -> Result<Login, GitError> {
		let scope = Login::scope(&self.runner, &self.folder, &[]).await?;
		if !matches!(scope.as_deref(), Some(b"local" | b"worktree")) {
			return Ok(Login::Default);
		}
		let options = ["config", "--null", "--get"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &options).operand(Setting::LogIn.to_string())?;
		let command = Self::answer(&self.runner, asked).await?.unwrap_or_default();
		let command = command.strip_suffix(b"\0").unwrap_or(&command);
		let command = String::from_utf8_lossy(command);
		let key = LoginKey::parse(&command);
		Ok(key.map_or_else(|| Login::Other(command.into_owned()), Login::Key))
	}

	/// what logging in with a key, or as every other repository does, would write into the config of this one
	pub async fn login_setup(&self, key: Option<&LoginKey>) -> Result<Setup, GitError> {
		let title = match key {
			Some(key) => {
				let name = key.file().file_name().unwrap_or(OsStr::new("a key"));
				format!("Log in with {}", name.display())
			}
			None => String::from("Log in the default way"),
		};
		let command = key.map(|key| key.to_string().into_bytes());
		let (file, wanted) = (ConfigFile::OfTheRepository, vec![(Setting::LogIn, command)]);
		Setup::shown(&self.runner, &self.folder, file, title, wanted).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Login, LoginKey},
		crate::{
			git::{Action, Done, GitError, NamedProgram, Repository},
			sandbox::{Random, Sandbox},
		},
		std::{
			fs,
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	impl Sandbox {
		/// makes a repository log in with a key the way the screen does
		pub(crate) fn log_in_with(&self, folder: &Path, public: &Path) -> Result<Done, GitError> {
			let key = LoginKey::beside(public)?;
			let setup = smol::block_on(self.open(folder).login_setup(Some(&key)))?;
			self.apply(folder, Action::Configure(setup))
		}
	}

	#[test]
	fn parse_test_only_the_very_command_that_the_app_writes_is_a_key() {
		for name in ["/k/id", "/k/it's mine", "/k/$HOME `x` $(x)", "/k/-id", "/k/\u{e9}", "/k/a'b\"c;d", "/k/'"] {
			let key = LoginKey::in_file(Path::new(name)).expect(name);
			assert_eq!(LoginKey::parse(&key.to_string()), Some(key), "{name}");
		}
		let end = "-o IdentitiesOnly=yes -o IdentityFile=none -o Tag=gooey-repository";
		for command in [
			String::from("ssh"),
			// without the tag the key of a host would be tried too, so that form is none of the app's
			String::from("ssh -i /k/id -o IdentitiesOnly=yes -o IdentityFile=none"),
			String::from("ssh -i /k/id -o IdentitiesOnly=yes -o IdentityFile=none -o Tag=other"),
			format!("ssh -i /k/id {end}{end}"),
			format!("ssh -i id {end}"),
			format!("ssh -i  /k/id {end}"),
			format!("ssh -i '/k/id' {end}"),
			format!("ssh -i /k/id; evil {end}"),
			format!("ssh -i '/k/id'; evil '' {end}"),
			format!("ssh -i '/k/a b';evil 'c' {end}"),
			format!("ssh -i $(evil) {end}"),
			format!("ssh -i /k/$(evil) {end}"),
			format!("ssh -i \"/k/`evil`\" {end}"),
			format!("ssh -i /k/id -o ProxyCommand=evil {end}"),
			format!("ssh -i '/k/id' -o 'ProxyCommand=evil' {end}"),
			format!("ssh -i /k/id {end} -o ProxyCommand=evil"),
			format!("ssh -i /k/id {end}; evil"),
			format!("ssh -i /k/id {end}\nevil"),
			format!("ssh -i '/k/id\nevil' {end}"),
			format!("evil; ssh -i /k/id {end}"),
			format!("/tmp/ssh -i /k/id {end}"),
			format!(" ssh -i /k/id {end}"),
			format!("ssh -i '/k/%d' {end}"),
			format!("ssh -i '/k/${{HOME}}' {end}"),
			format!("ssh -i ' {end}"),
		] {
			assert_eq!(LoginKey::parse(&command), None, "{command}");
			assert!(NamedProgram::runs_a_program("core.sshcommand", &command), "{command}");
		}
		let mut random = Random(87);
		for _ in 0..5000 {
			let word = random.bytes(b"/k'\\ ;$(){}%-o\n", 12);
			let word = String::from_utf8(word).expect("letters");
			let command = format!("ssh -i {word} {end}");
			// whatever is taken for a key, a shell reads as one word, which is the name of the file
			if let Some(key) = LoginKey::parse(&command) {
				assert_eq!(LoginKey::read_by_a_shell(&word).as_deref(), key.file().to_str(), "{word}");
			}
		}
	}

	#[test]
	fn of_a_clone_test_only_the_condition_that_the_app_wrote_itself_is_passed_over() {
		let sandbox = Sandbox::new();
		let config = sandbox.root().join("home/.gitconfig");
		let asked = || smol::block_on(Login::of_a_clone(sandbox.runner(), sandbox.root()));
		assert_eq!(asked(), Some(Login::Default));
		let lead = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n";
		fs::write(&config, lead).expect("written");
		assert_eq!(asked(), Some(Login::Default));
		// a condition of mine beside it, and two under its name that read a file of mine
		for mine in [
			format!("{lead}[includeIf \"gitdir:~/work/\"]\n\tpath = ~/.gitconfig-work\n"),
			lead.replace("~/.config/git/gooey.conf", "~/.gitconfig-work"),
			format!("{lead}\tpath = ~/.gitconfig-work\n"),
		] {
			fs::write(&config, &mine).expect("written");
			assert_eq!(asked(), None, "{mine}");
		}
	}

	impl LoginKey {
		/// how a shell reads a word, apart from the code that is tested
		fn read_by_a_shell(word: &str) -> Option<String> {
			let (mut read, mut is_quoted) = (String::new(), false);
			let mut signs = word.chars();
			while let Some(sign) = signs.next() {
				match sign {
					'\'' => is_quoted = !is_quoted,
					'\\' if !is_quoted => read.push(signs.next()?),
					' ' | '\n' | ';' | '$' | '(' | ')' if !is_quoted => return None,
					sign => read.push(sign),
				}
			}
			(!is_quoted).then_some(read)
		}
	}

	#[test]
	fn login_setup_test_only_this_key_reaches_openssh_and_undo_and_opening_ask_nothing() {
		for name in ["id", "it's $(touch ran) mine", "\u{e9}t\u{e9}"] {
			let sandbox = Sandbox::new();
			let openssh = sandbox.openssh("mine", "for word; do echo \"[$word]\"; done > \"$HOME/words\"; exit 255", None);
			let folder = sandbox.committed("logs in", &[("file", b"1\n")]);
			let config = folder.join(".git/config");
			let start = fs::read(&config).expect("readable");
			let keys = sandbox.root().join("home/.ssh");
			let key = sandbox.key(&keys, name, "ed25519", "");
			assert!(matches!(sandbox.log_in_with(&folder, &key), Ok(Done::Configured(_))));
			let runner = sandbox.logging_in_with(&openssh);
			// a repository that says so opens without a question
			let opened = smol::block_on(Repository::open(&folder, Arc::clone(&runner), &[]));
			let opened = opened.expect("no question");
			let expected = LoginKey(keys.join(name));
			assert_eq!(smol::block_on(opened.login()), Ok(Login::Key(expected)));
			sandbox.set(&folder, "remote.origin.url", "me@host.invalid:repository.git");
			smol::block_on(opened.apply(Action::Fetch(Default::default()))).expect_err("refused");
			let words = fs::read_to_string(sandbox.root().join("home/words")).expect("ssh ran");
			let words = words.lines().collect::<Vec<_>>();
			let file = format!("[{}]", keys.join(name).display());
			assert_eq!(
				words[..8],
				[
					"[-i]",
					&*file,
					"[-o]",
					"[IdentitiesOnly=yes]",
					"[-o]",
					"[IdentityFile=none]",
					"[-o]",
					"[Tag=gooey-repository]"
				]
			);
			sandbox.git(&folder, &["config", "--unset", "remote.origin.url"]);
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
			assert_eq!(fs::read(&config).expect("readable"), start);
		}
	}

	#[test]
	fn login_test_command_of_somebody_else_is_shown_asked_about_and_comes_back_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("another", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let evil = "ssh -i /k/id -o IdentitiesOnly=yes -o ProxyCommand=evil";
		sandbox.set(&folder, "core.sshCommand", evil);
		let open = || smol::block_on(Repository::open(&folder, sandbox.runner().clone(), &[]));
		let Err(GitError::NamesPrograms(asked)) = open() else {
			panic!("nobody was asked");
		};
		let allowed = [asked];
		let repository = smol::block_on(Repository::open(&folder, sandbox.runner().clone(), &allowed));
		let repository = repository.expect("allowed");
		assert_eq!(smol::block_on(repository.login()), Ok(Login::Other(String::from(evil))));
		let login = LoginKey::beside(&key).expect("a key");
		let setup = smol::block_on(repository.login_setup(Some(&login))).expect("a setup");
		smol::block_on(repository.apply(Action::Configure(setup))).expect("written");
		assert!(open().is_ok());
		smol::block_on(repository.apply(Action::Undo(None))).expect("undone");
		assert_eq!(smol::block_on(repository.login()), Ok(Login::Other(String::from(evil))));
		// what an undo brings back is asked about like anything else
		assert!(matches!(open(), Err(GitError::NamesPrograms(_))));
	}

	#[test]
	fn login_setup_test_password_in_the_command_that_goes_comes_back_with_undo_and_is_in_no_list() {
		let commands =
			["ssh -o 'ProxyCommand=curl --proxy https://me:HUNTER2@example.com/ %h'", "GIT_PASSWORD=HUNTER2 ssh"];
		// a key takes the place of the command, and the default takes it out
		let cases = commands.into_iter().flat_map(|command| [(command, true), (command, false)]);
		for (command, picks_a_key) in cases {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("secret", &[("file", b"1\n")]);
			let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
			sandbox.set(&folder, "core.sshCommand", command);
			sandbox.empty_the_log();
			let open = |allowed: &[_]| smol::block_on(Repository::open(&folder, sandbox.runner().clone(), allowed));
			let Err(GitError::NamesPrograms(asked)) = open(&[]) else {
				panic!("nobody was asked");
			};
			let repository = open(&[asked]).expect("allowed");
			let login = LoginKey::beside(&key).expect("a key");
			let picked = picks_a_key.then_some(&login);
			let setup = smol::block_on(repository.login_setup(picked)).expect("a setup");
			let title = String::from(setup.title());
			let done = smol::block_on(repository.apply(Action::Configure(setup)));
			assert!(matches!(done, Ok(Done::Configured(_))), "{command}: {done:?}");
			let left = picked.map_or(Login::Default, |key| Login::Key(key.clone()));
			assert_eq!(smol::block_on(repository.login()), Ok(left), "{command}");
			// the undo notes keep the command, and the list of what can be undone shows the mark in its place
			assert!(Sandbox::journal_holds(&folder, command.as_bytes()), "{command}");
			let past = format!("{:?}", repository.past());
			assert!(past.contains("[removed]") && !past.contains("HUNTER2"), "{past}");
			assert_eq!(smol::block_on(repository.apply(Action::Undo(None))), Ok(Done::Undone(title)), "{command}");
			let back = Login::Other(String::from(command));
			assert_eq!(smol::block_on(repository.login()), Ok(back), "{command}");
			assert_eq!(sandbox.undoable(&folder), Ok(None));
			assert!(!sandbox.log_shows(b"HUNTER2"), "{command}");
		}
	}

	#[test]
	fn login_test_command_that_the_repository_includes_is_shown_and_one_of_my_own_is_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("includes", &[("file", b"1\n")]);
		let repository = sandbox.open(&folder);
		let login = || smol::block_on(repository.login());
		sandbox.configured_for_me("core.sshCommand", "sshpass -p HUNTER2 ssh");
		sandbox.empty_the_log();
		assert_eq!(login(), Ok(Login::Default));
		assert!(!sandbox.log_holds(b"HUNTER2"));
		let included = sandbox.root().join("included");
		fs::write(&included, "[core]\n\tsshCommand = ssh -i /k/work\n").expect("written");
		sandbox.set(&folder, "include.path", &included);
		let work = Login::Other(String::from("ssh -i /k/work"));
		assert_eq!(login(), Ok(work));
	}

	#[test]
	fn beside_test_name_that_openssh_would_read_as_another_file_is_refused() {
		for name in ["/k/100%.pub", "/k/${HOME}.pub", "/k/a\nb.pub", "k/id.pub"] {
			assert!(LoginKey::beside(Path::new(name)).is_err(), "{name}");
		}
		// where only the agent has the private half, the public one says which key is meant
		let key = LoginKey::beside(Path::new("/k/id.pub"));
		assert_eq!(key, Ok(LoginKey(PathBuf::from("/k/id.pub"))));
	}
}
