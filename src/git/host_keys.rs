use {
	super::{
		Committer, Done, Field, GitError, LoginFailure, LoginKey, OfferedKey, Origin, Repository, Setting, Signing,
		SigningKey, SignsWith, Unreadable,
		signing::ConfigFile,
		whole_file::{Draft, WholeFile},
	},
	crate::{
		command::{Effect, Invocation, Outcome, Program, Runner},
		undo::{Entry, JournalError, Kind, State},
	},
	serde::{Deserialize, Serialize},
	std::{
		collections::BTreeSet,
		fmt::{self, Display, Formatter},
		fs,
		io::ErrorKind,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// the name of a host that has keys of its own
/// it becomes the name of a file and stands in a pattern, so it holds nothing that means more than itself to a disk,
/// to openssh or to git
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostName(String);

impl HostName {
	/// the host that a small file is for, by its name, and none for any other file
	fn of_file(file: &Path) -> Option<Self> {
		let name = file.file_name()?.to_str()?.strip_suffix(HostFiles::ENDING)?;
		let host = Self::try_from(String::from(name)).ok()?;
		// a name in capitals is another file than the one the app writes
		(host.0 == name).then_some(host)
	}
}

impl TryFrom<String> for HostName {
	type Error = GitError;

	fn try_from(name: String) -> Result<Self, GitError> {
		let name = name.to_ascii_lowercase();
		let is_sign = |byte: u8| byte.is_ascii_alphanumeric() || b".-_".contains(&byte);
		let first = name.bytes().next();
		let is_host = first.is_some_and(|first| first.is_ascii_alphanumeric()) && name.bytes().all(is_sign);
		is_host.then_some(Self(name)).ok_or(GitError::NotAHost)
	}
}

impl From<HostName> for String {
	fn from(host: HostName) -> Self {
		host.0
	}
}

impl Display for HostName {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.0)
	}
}

/// the key that a host gets for one of its two uses, or none where it goes back to what holds without the app
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostKey {
	LogsIn(Option<LoginKey>),
	Signs(Option<SigningKey>),
}

/// which of its two uses a key of a host has
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostUse {
	LogsIn,
	Signs,
}

impl HostKey {
	fn used(&self) -> HostUse {
		match self {
			Self::LogsIn(_) => HostUse::LogsIn,
			Self::Signs(_) => HostUse::Signs,
		}
	}

	/// the whole small file that gives a host this key, and none where the host is to have no file
	fn content(&self, host: &HostName) -> Result<Option<Vec<u8>>, GitError> {
		let content = match self {
			Self::LogsIn(None) | Self::Signs(None) => return Ok(None),
			Self::LogsIn(Some(key)) => {
				let file = HostFiles::quoted(key.file().as_os_str().as_bytes())?;
				format!(
					"{}Match originalhost {host} !tagged {}\n\tIdentityFile {file}\n\tIdentitiesOnly yes\n",
					HostFiles::NOTE,
					LoginKey::TAG
				)
			}
			Self::Signs(Some(key)) => {
				let (key, format) = match key {
					SigningKey::Ssh(file) => (Setting::whole(file)?, "ssh"),
					SigningKey::Gpg { gpg } => (gpg.clone().into_bytes(), "openpgp"),
				};
				// the two belong together, so they stand in one file that is swapped in one step
				format!("{}[user]\n\tsigningKey = {}\n[gpg]\n\tformat = {format}\n", HostFiles::NOTE, HostFiles::quoted(&key)?)
			}
		};
		Ok(Some(content.into_bytes()))
	}
}

/// where the keys of the hosts are kept in my home, in files that openssh and git read themselves
#[derive(Clone, Debug)]
pub(super) struct HostFiles {
	home: PathBuf,
}

impl HostFiles {
	const ENDING: &'static str = ".conf";
	const NOTE: &'static str = "# chosen in Gooey\n";
	/// the condition in my own git config that holds wherever a repository has a remote, and reads the conditions
	/// of the hosts
	/// it is no plain include, because git would put that into a section of this name that i have already, and
	/// what follows there would win over every host
	const LEAD: &'static str = "includeIf.hasconfig:remote.*.url:**.path";
	const CONDITIONS: &'static str = "~/.config/git/gooey.conf";
	/// the lead as the sheet shows it
	const SECTION: &'static str = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n";
	/// asks my own config for the lead and for the two settings that must not stand behind it
	const ORDER: &'static str = r"^(user\.signingkey|gpg\.format|includeif\.hasconfig:remote\.\*\.url:\*\*\.path)$";
	/// the line of my config of openssh behind which every line holds for every host
	const EVERY_HOST: &'static str = "Match all";
	/// a host that is none, to ask openssh what it says about every other one
	const NOWHERE: &'static str = "gooey.invalid";

	pub(super) fn new(runner: &Runner) -> Result<Self, GitError> {
		let home = runner.home().map(Path::to_path_buf);
		let home = home.ok_or(GitError::FileUnreadable(ErrorKind::NotFound))?;
		Ok(Self { home })
	}

	fn ssh_config(&self) -> PathBuf {
		self.home.join(".ssh/config")
	}

	fn login_folder(&self) -> PathBuf {
		self.home.join(".ssh/gooey")
	}

	pub(super) fn signing_folder(&self) -> PathBuf {
		self.home.join(".config/git/gooey")
	}

	fn conditions(&self) -> PathBuf {
		self.home.join(".config/git/gooey.conf")
	}

	/// the small file of a host for one of the two uses
	fn small(&self, host: &HostName, used: HostUse) -> WholeFile {
		let folder = match used {
			HostUse::Signs => self.signing_folder(),
			HostUse::LogsIn => self.login_folder(),
		};
		WholeFile::mine_alone(folder.join(format!("{host}{}", Self::ENDING)))
	}

	/// the hosts that a folder has a small file for
	fn hosts_in(folder: &Path) -> Result<BTreeSet<HostName>, GitError> {
		let entries = match fs::read_dir(folder) {
			Ok(entries) => entries,
			Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
			Err(error) => return Err(GitError::FileUnreadable(error.kind())),
		};
		let hosts = entries.filter_map(|entry| match entry {
			Ok(entry) => HostName::of_file(&entry.path()).map(Ok),
			Err(error) => Some(Err(GitError::FileUnreadable(error.kind()))),
		});
		hosts.collect()
	}

	/// a value between quotes, as the config of openssh and the one of git both read it back whole
	fn quoted(value: &[u8]) -> Result<String, GitError> {
		let value = str::from_utf8(value).ok();
		// a line feed would start a line of its own
		let value = value.filter(|value| !value.contains(char::is_control));
		let value = value.ok_or(GitError::FileUnreadable(ErrorKind::InvalidFilename))?;
		Ok(format!("\"{}\"", value.replace('\\', r"\\").replace('"', "\\\"")))
	}

	/// the line of my config of openssh that reads the small files, with the whole path, because openssh looks for
	/// any other one in the home of the account, whatever the app calls my home
	fn include(&self) -> Result<String, GitError> {
		let pattern = self.login_folder().join(format!("*{}", Self::ENDING));
		Ok(format!("Include {}", Self::quoted(pattern.as_os_str().as_bytes())?))
	}

	/// what stands at the top of my config of openssh once
	/// the include holds for every host whatever i write above it later, and never reaches into what follows
	fn ssh_lines(&self) -> Result<String, GitError> {
		Ok(format!(
			"# Gooey: a key for each host, chosen in its preferences\n{}\n{}\n\n",
			Self::EVERY_HOST,
			self.include()?
		))
	}

	/// whether a config of openssh reads the small files already for every host, which is where that very line
	/// stands right behind the one that opens it to all of them, because in a block of mine it holds for the
	/// hosts of that block alone
	fn reads_hosts(&self, config: &[u8]) -> Result<bool, GitError> {
		let include = self.include()?;
		let lines = config.split(|byte| *byte == b'\n').collect::<Vec<_>>();
		let ours = [Self::EVERY_HOST.as_bytes(), include.as_bytes()];
		Ok(lines.windows(2).any(|pair| pair == ours))
	}

	/// the addresses of a host as conditions of git: the short form, and with a scheme in front each of with a
	/// user, with a user and a port, and with neither
	fn patterns(host: &HostName) -> [String; 4] {
		[format!("git@{host}:*/**"), format!("*://*@{host}/**"), format!("*://*@{host}:*/**"), format!("*://{host}/**")]
	}

	/// the settings that a list of git holds, each by its name and its value
	pub(super) fn listed(listed: &[u8]) -> Vec<(String, String)> {
		let entries = listed.split(|byte| *byte == 0).filter(|entry| !entry.is_empty());
		let entries = entries.map(|entry| {
			let (name, value) = Field::split_once(entry, b"\n").unwrap_or((entry, b""));
			let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
			(text(name), text(value))
		});
		entries.collect()
	}

	/// whether a setting is the lead, which reads nothing but the keys that sign for the hosts
	pub(super) fn is_lead((name, value): &(String, String)) -> bool {
		name.eq_ignore_ascii_case(Self::LEAD) && value == Self::CONDITIONS
	}

	/// whether the lead stands behind everything that my own git config says itself about the key that signs,
	/// and nothing where it has no lead
	async fn lead_is_last(runner: &Runner, folder: &Path) -> Result<Option<bool>, GitError> {
		let options = ["config", "--global", "--null", "--get-regexp"];
		let asked = Invocation::git(Effect::Reads, folder, &options).operand(Self::ORDER)?;
		let listed = Repository::answer(runner, asked).await?.unwrap_or_default();
		let listed = Self::listed(&listed);
		// git goes by the last lead where i have two, and one that counts has nowhere to move
		let place = listed.iter().rposition(Self::is_lead);
		Ok(place.map(|place| listed.len() == place + 1))
	}

	/// has my own git config read the conditions of the hosts behind everything it says itself about the key
	/// that signs, because a key or a format that stands behind the lead wins over every host
	pub(super) async fn lead_last(runner: &Runner, folder: &Path, missing: Lead) -> Result<(), GitError> {
		let is_last = Self::lead_is_last(runner, folder).await?;
		let git = |mode: &[&'static str]| {
			let write = Invocation::git(Effect::Writes, folder, mode).operand(Self::LEAD)?;
			Ok::<_, GitError>(write.value(Self::CONDITIONS))
		};
		let mut commands = Vec::new();
		if is_last == Some(false) {
			let unset = ["config", "--global", "--fixed-value", "--unset-all"];
			commands.push(git(&unset)?);
		}
		if is_last == Some(false) || is_last.is_none() && missing == Lead::Laid {
			commands.push(git(&["config", "--global", "--add"])?);
		}
		let is_moved = !commands.is_empty();
		for command in commands {
			Repository::write(runner, command).await?;
		}
		// git puts the line back into a section of this name that is still there, which a comment or a path of
		// mine keeps in its place
		match is_moved && Self::lead_is_last(runner, folder).await? != Some(true) {
			true => Err(GitError::LeadNotLast),
			false => Ok(()),
		}
	}
}

/// what is done where my own git config does not lead to the conditions of the hosts: the lead is laid for a host
/// that gets a key, and left out where only a setting of mine was written
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lead {
	Laid,
	LeftOut,
}

/// what openssh says it logs in to a host with
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Identities {
	/// the files of the keys, as openssh writes them
	files: Vec<String>,
	/// whether no key beside them is tried
	only: bool,
}

impl Identities {
	/// every value that an answer of openssh gives one name
	pub(super) fn said(said: &str, name: &str) -> Vec<String> {
		let lines = said.lines().filter_map(|line| line.split_once(' '));
		let lines = lines.filter(|(found, _)| *found == name);
		lines.map(|(_, value)| String::from(value)).collect()
	}

	fn parse(said: &[u8]) -> Self {
		let said = String::from_utf8_lossy(said);
		Self { files: Self::said(&said, "identityfile"), only: Self::said(&said, "identitiesonly") == ["yes"] }
	}
}

/// what a host logs in with, as openssh answers and never as the app wrote it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostLogin {
	/// the keys that openssh finds by itself
	Any,
	/// the same, while a small file of the app lies there and does not count, so that it can still be taken away
	Idle,
	/// the one key that the small file of the app names, and whether a half of it is there
	Key { file: PathBuf, is_there: bool },
	/// every key that openssh would try, as it writes them, because lines of my own name some, and among them
	/// the ones from the small file of the app
	Own { keys: Vec<String>, ours: Vec<String> },
}

/// what signs in a repository with a remote on a host, as git answers
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostSigning {
	/// what signs everywhere else
	Usual,
	/// the same, while a small file of the app lies there and does not count, so that it can still be taken away
	Idle,
	/// the key that the small file of the app names, and whether the file of a key of openssh is there
	Key { key: SigningKey, is_there: bool },
	/// something else, with the file that decides it
	Other(Box<Committer>, Option<Origin>),
}

/// one host with what it logs in and signs with
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKeys {
	pub host: HostName,
	pub login: Result<HostLogin, GitError>,
	pub signing: Result<HostSigning, GitError>,
}

/// a change of the key of one host, as it is shown before it is made
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostChange {
	pub host: HostName,
	pub key: HostKey,
	/// the small file of the host
	file: PathBuf,
	/// what the small file held when the change was shown, and what it is to hold
	found: Option<Vec<u8>>,
	wanted: Option<Vec<u8>>,
	/// the file of my own that gets lines once, and these lines, where they are not there yet or not where they
	/// count
	pub leads: Option<(PathBuf, String)>,
	/// whether my git config has these lines already, in front of a key or a format that wins over every host, so
	/// that they move behind it and the hosts that have a key get it back
	pub lead_moves: bool,
	/// whether commits there were signed with gpg and will be signed with openssh
	pub leaves_gpg: bool,
	/// whether nothing tells git to sign commits by itself
	pub signs_nothing: bool,
	/// whether my own git config has conditions of its own, which lose against the host where they stand above
	/// the lead
	pub has_conditions: bool,
	/// whether lines of my own name a key for the host, which openssh keeps to without the small file
	pub own_decides: bool,
}

impl HostChange {
	/// what the undo menu calls the change
	pub fn title(&self) -> String {
		let host = &self.host;
		match &self.key {
			HostKey::LogsIn(Some(key)) => {
				let key = SigningKey::from(key.file()).short();
				format!("Log in to {host} with {key}")
			}
			HostKey::LogsIn(None) => format!("Log in to {host} with any key"),
			HostKey::Signs(Some(key)) => format!("Sign for {host} with {}", key.short()),
			HostKey::Signs(None) => format!("Sign for {host} with your usual key"),
		}
	}

	pub fn file(&self) -> &Path {
		&self.file
	}

	/// whether the host has a small file that the change takes away
	pub fn takes_away(&self) -> bool {
		self.found.is_some() && self.wanted.is_none()
	}
}

/// the keys of the hosts, which go where openssh and git look themselves
impl Signing {
	/// the hosts that have a key of their own: those that git knows in its order, which decides between two of them,
	/// then the others by name
	pub async fn hosts(&self) -> Result<Vec<HostName>, GitError> {
		let files = HostFiles::new(&self.runner)?;
		let known = self.conditions(&files).await?;
		let folders = [files.signing_folder(), files.login_folder()];
		let [signing, login] = smol::unblock(move || folders.map(|folder| HostFiles::hosts_in(&folder))).await;
		let (signing, mut login) = (signing?, login?);
		let mut hosts = Vec::new();
		for (_, file) in known {
			let host = HostName::of_file(Path::new(&file));
			let host = host.filter(|host| signing.contains(host) || login.contains(host));
			hosts.extend(host.filter(|host| !hosts.contains(host)));
		}
		login.retain(|host| !hosts.contains(host));
		hosts.extend(login);
		Ok(hosts)
	}

	/// whether a host signs with a key of its own
	pub(super) async fn has_signing_hosts(&self) -> Result<bool, GitError> {
		let folder = HostFiles::new(&self.runner)?.signing_folder();
		let hosts = smol::unblock(move || HostFiles::hosts_in(&folder)).await?;
		Ok(!hosts.is_empty())
	}

	/// what each of some hosts logs in and signs with, where one answer can fail without the others
	pub async fn host_keys(&self, hosts: Vec<HostName>) -> Vec<HostKeys> {
		let usual = self.committer().await;
		let files = HostFiles::new(&self.runner);
		let mut keys = Vec::new();
		for host in hosts {
			let login = match &files {
				Ok(files) => self.host_login(&host, files).await,
				Err(error) => Err(error.clone()),
			};
			let signing = match &usual {
				Ok(usual) => self.host_signing(&host, usual).await,
				Err(error) => Err(error.clone()),
			};
			keys.push(HostKeys { host, login, signing });
		}
		keys
	}

	/// what an openssh says about logging in to a host, by my own config, or by one file alone
	async fn ssh_says(&self, program: Program, config: Option<&Path>, host: &str) -> Result<Outcome, GitError> {
		let asked = Invocation::tool(program, Effect::Reads, &self.folder, &["-G"]);
		let asked = match config {
			Some(config) => asked.option("-F", config),
			None => asked,
		};
		self.ssh_answers(asked, host).await
	}

	async fn ssh_answers(&self, asked: Invocation, host: &str) -> Result<Outcome, GitError> {
		// the name of a host holds nothing that could be an option
		let asked = asked.option("--", format!("git@{host}"));
		let answer = self.runner.answer_in_time(asked).await;
		let answer = answer.map_err(GitError::OpenSsh)?;
		if answer.succeeded() {
			return Ok(answer);
		}
		let refused = GitError::Refused(answer);
		Err(LoginFailure::explain(refused, &[], async { None }, &self.folder, &self.runner).await)
	}

	/// the chosen openssh, and the one of apple too where another one is chosen, because a terminal reads the
	/// same files with it
	fn ssh_programs(&self) -> Vec<Program> {
		let apple = Path::new(Runner::APPLE_OPENSSH);
		let other = self.runner.openssh().filter(|chosen| chosen != apple);
		let apple = other.map(|_| Program::Candidate(apple.join("ssh").into()));
		[Program::Ssh].into_iter().chain(apple).collect()
	}

	/// whether a half of a key is there, where the public one alone is enough for a key that the agent holds
	async fn is_there(file: &Path) -> bool {
		let file = file.to_path_buf();
		smol::unblock(move || OfferedKey::in_file(file).is_some()).await
	}

	/// the keys that the chosen openssh would try for a host
	async fn keys_for(&self, host: &HostName, config: Option<&Path>) -> Result<Identities, GitError> {
		let said = self.ssh_says(Program::Ssh, config, &host.0).await?;
		Ok(Identities::parse(&said.output))
	}

	async fn host_login(&self, host: &HostName, files: &HostFiles) -> Result<HostLogin, GitError> {
		let now = self.keys_for(host, None).await?;
		// without any config openssh names the keys that it looks for by itself
		let usual = self.keys_for(host, Some(Path::new("/dev/null"))).await?;
		let small = files.small(host, HostUse::LogsIn);
		let has_file = small.read()?.is_some();
		if now.files == usual.files {
			return Ok(match has_file {
				true => HostLogin::Idle,
				false => HostLogin::Any,
			});
		}
		let ours = match has_file {
			true => self.keys_for(host, Some(small.file())).await?.files,
			false => Vec::new(),
		};
		Ok(match &ours[..] {
			// a line of mine that lets openssh try other keys beside it decides, like a key of mine does
			[file] if now.files == ours && now.only => {
				HostLogin::Key { file: PathBuf::from(file), is_there: Self::is_there(Path::new(file)).await }
			}
			_ => HostLogin::Own { keys: now.files, ours },
		})
	}

	async fn host_signing(&self, host: &HostName, usual: &Committer) -> Result<HostSigning, GitError> {
		let there = self.host_committer(host).await?;
		let settings = Setting::OF_A_HOST;
		let from_host = Some(&Origin::Host(host.clone()));
		let key = there.would_sign_with().key();
		let is_ours = settings.iter().all(|setting| there.origin(*setting) == from_host);
		if let (true, Some(key)) = (is_ours, key) {
			let is_there = match &key {
				SigningKey::Ssh(file) => {
					let file = file.clone();
					smol::unblock(move || file.is_file()).await
				}
				SigningKey::Gpg { .. } => true,
			};
			return Ok(HostSigning::Key { key, is_there });
		}
		let differs = settings.iter().filter(|setting| there.decided(**setting) != usual.decided(**setting));
		let mut origins = differs.map(|setting| there.origin(*setting));
		let Some(first) = origins.next() else {
			let small = HostFiles::new(&self.runner)?.small(host, HostUse::Signs);
			return Ok(match small.read()? {
				Some(_) => HostSigning::Idle,
				None => HostSigning::Usual,
			});
		};
		// where the small file says one of the two, the file that says the other one is what explains it
		let other = origins.find(|origin| *origin != from_host);
		let origin = if first == from_host { other } else { None };
		let origin = origin.unwrap_or(first).cloned();
		Ok(HostSigning::Other(Box::new(there), origin))
	}

	/// what giving a host a key, or none, would write, to show before it is written
	/// a key to log in with is refused here already where openssh would not use it alone
	pub async fn host_change(&self, host: &HostName, key: HostKey) -> Result<HostChange, GitError> {
		let files = HostFiles::new(&self.runner)?;
		let small = files.small(host, key.used());
		let mut change = HostChange {
			host: host.clone(),
			file: small.file().to_path_buf(),
			found: small.read()?,
			wanted: key.content(host)?,
			key,
			leads: None,
			lead_moves: false,
			leaves_gpg: false,
			signs_nothing: false,
			has_conditions: false,
			own_decides: false,
		};
		match &change.key {
			HostKey::LogsIn(Some(key)) => {
				if !Self::is_there(key.file()).await {
					return Err(GitError::HostKeyGone(key.file().to_path_buf()));
				}
				let small = change.wanted.as_deref().unwrap_or_default();
				self.names_no_key(host, small, &files).await?;
				let config = WholeFile::new(files.ssh_config());
				if !files.reads_hosts(&config.read()?.unwrap_or_default())? {
					change.leads = Some((files.ssh_config(), files.ssh_lines()?));
				}
			}
			HostKey::Signs(Some(key)) => {
				let usual = self.committer().await?;
				let signs_with_gpg = matches!(usual.signs_with(), Some(SignsWith::Gpg(_)));
				change.leaves_gpg = signs_with_gpg && matches!(key, SigningKey::Ssh(_));
				change.signs_nothing = !usual.is_on(Setting::SignCommits);
				let options = ["config", "--global", "--null", "--get-regexp"];
				let asked = Invocation::git(Effect::Reads, &self.folder, &options).operand(r"^includeif\.")?;
				let own = Repository::answer(&self.runner, asked).await?;
				let own = HostFiles::listed(&own.unwrap_or_default());
				change.has_conditions = !own.iter().all(HostFiles::is_lead);
				// what the first key of a host does to my own config, and a later one where the lead has to move
				let is_last = HostFiles::lead_is_last(&self.runner, &self.folder).await?;
				if is_last != Some(true) {
					let section = String::from(HostFiles::SECTION);
					change.leads = Some((ConfigFile::of_home(&files.home), section));
					change.lead_moves = is_last.is_some();
				}
			}
			HostKey::LogsIn(None) => {
				// a login that can't be read still lets go of its small file
				let login = self.host_login(host, &files).await;
				change.own_decides = matches!(
					login,
					Ok(HostLogin::Own { keys, ours }) if keys.iter().any(|key| !ours.contains(key))
				);
			}
			HostKey::Signs(None) => {}
		}
		Ok(change)
	}

	/// refuses where lines of my own name a key for a host, or have openssh try others beside the one of a small
	/// file, because openssh would try those too, and the wrong account could log in
	async fn names_no_key(&self, host: &HostName, small: &[u8], files: &HostFiles) -> Result<(), GitError> {
		if let HostLogin::Own { mut keys, ours } = self.host_login(host, files).await? {
			// what the small file of the app names goes with that file
			keys.retain(|key| !ours.contains(key));
			if !keys.is_empty() {
				return Err(GitError::HostHasAKey { host: host.clone(), keys });
			}
		}
		self.tries_no_others(host, small, files).await
	}

	/// refuses where a line of my own above the ones of the app has openssh try other keys for a host
	/// openssh is asked about my config with the small file in the place of the line that reads the small files,
	/// which it gets from the app and from no file, because without the small file it says no on every mac, and
	/// once more for each line of mine that could be the one, on the way to a refusal alone
	async fn tries_no_others(&self, host: &HostName, small: &[u8], files: &HostFiles) -> Result<(), GitError> {
		let config = WholeFile::new(files.ssh_config()).read()?;
		let config = config.unwrap_or_default();
		let lines = config.split(|byte| *byte == b'\n').collect::<Vec<_>>();
		let include = files.include()?;
		let ours = [HostFiles::EVERY_HOST.as_bytes(), include.as_bytes()];
		// lines that are still to come go to the top, where nothing of mine stands above them
		let Some(place) = lines.windows(2).position(|pair| pair == ours) else {
			return Ok(());
		};
		let together = [&lines[..=place], &[small][..], &lines[place + 2..]].concat();
		let is_alone = async |lines: &[&[u8]]| {
			let asked = Invocation::tool(Program::Ssh, Effect::Reads, &self.folder, &["-G"])
				.option("-F", "/dev/stdin")
				.input(lines.join(&b'\n'));
			let said = self.ssh_answers(asked, &host.0).await?;
			Ok::<_, GitError>(Identities::parse(&said.output).only)
		};
		if is_alone(&together).await? {
			return Ok(());
		}
		let mine = lines[..place].iter().enumerate();
		let mine = mine.filter_map(|(place, line)| {
			let line = String::from_utf8_lossy(line);
			let words = line.split(|sign: char| sign.is_whitespace() || sign == '=');
			let mut words = words.filter(|word| !word.is_empty());
			// openssh takes the keyword between quotes too
			let mut word = || Some(words.next()?.trim_matches('"'));
			let is_it = word()?.eq_ignore_ascii_case("identitiesonly") && !["yes", "true"].contains(&word()?);
			is_it.then(|| (place, String::from(line.trim())))
		});
		// openssh takes the first word that it finds for a host, so the line to name is the one that turns the
		// answer once it says yes, and a line for another host or one that an included file overrules is not it
		let mut line = None;
		for (place, words) in mine {
			let mut turned = together.clone();
			turned[place] = b"IdentitiesOnly yes";
			if is_alone(&turned).await? {
				line = Some(Box::new((place + 1, words)));
				break;
			}
		}
		Err(GitError::HostTriesOthers { host: host.clone(), file: files.ssh_config(), line })
	}

	/// asks every openssh that reads the small file of a host whether it names exactly one key and no other one,
	/// which is this one where one is given, and whether openssh would then use it alone
	async fn check_login(
		&self,
		host: &HostName,
		draft: &Path,
		small: &[u8],
		key: Option<&Path>,
		files: &HostFiles,
	) -> Result<(), GitError> {
		let unreadable = GitError::Unreadable(Unreadable::Login);
		let mut named = None;
		for program in self.ssh_programs() {
			let said = self.ssh_says(program, Some(draft), &host.0).await?;
			let said = Identities::parse(&said.output);
			let [file] = &said.files[..] else {
				return Err(unreadable);
			};
			let file = PathBuf::from(file);
			if !said.only || key.is_some_and(|key| key != file) {
				return Err(unreadable);
			}
			named = Some(file);
		}
		let file = named.ok_or(unreadable)?;
		// openssh takes a key that is gone without a word, and then keeps to it alone
		if !Self::is_there(&file).await {
			return Err(GitError::HostKeyGone(file));
		}
		self.names_no_key(host, small, files).await
	}

	/// every condition of the file that leads git to the small files, each with the file it reads, in its order
	async fn conditions(&self, files: &HostFiles) -> Result<Vec<(String, String)>, GitError> {
		let options = ["config", "--null", "--get-regexp"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &options)
			.option("--file", files.conditions())
			.operand(r"^includeif\.")?;
		let listed = Repository::answer(&self.runner, asked).await?;
		Ok(HostFiles::listed(&listed.unwrap_or_default()))
	}

	/// lays the way from my own git config to the small file of a host, where a part of it is missing
	async fn lead_git(&self, host: &HostName, files: &HostFiles) -> Result<(), GitError> {
		let known = self.conditions(files).await?;
		let file = format!("~/.config/git/gooey/{host}{}", HostFiles::ENDING);
		for pattern in HostFiles::patterns(host) {
			let name = format!("includeIf.hasconfig:remote.*.url:{pattern}.path");
			let is_known = |(known, read): &(String, String)| known.eq_ignore_ascii_case(&name) && *read == file;
			if known.iter().any(is_known) {
				continue;
			}
			let add = Invocation::git(Effect::Writes, &self.folder, &["config", "--add"])
				.option("--file", files.conditions())
				.operand(name)?;
			Repository::write(&self.runner, add.value(&file)).await?;
		}
		HostFiles::lead_last(&self.runner, &self.folder, Lead::Laid).await
	}

	/// puts the lines that read the small files at the top of my config of openssh, where they are missing
	/// every openssh that reads the file must answer for another host exactly as before, or nothing is written
	async fn lead_openssh(&self, files: &HostFiles) -> Result<(), GitError> {
		let config = WholeFile::new(files.ssh_config());
		let read = config.read()?;
		let old = read.clone().unwrap_or_default();
		if files.reads_hosts(&old)? {
			return Ok(());
		}
		let draft = config.draft(&[files.ssh_lines()?.as_bytes(), &old].concat())?;
		let his = match &read {
			Some(_) => config.file(),
			None => Path::new("/dev/null"),
		};
		for program in self.ssh_programs() {
			// where my own file stops openssh already, its words say why
			let before = self.ssh_says(program.clone(), Some(his), HostFiles::NOWHERE);
			let before = before.await?;
			let after = self.ssh_says(program, Some(draft.place()), HostFiles::NOWHERE);
			if after.await?.output != before.output {
				return Err(GitError::Unreadable(Unreadable::Login));
			}
		}
		draft.swap(|now| now == read.as_deref())
	}

	/// gives a host the key of a change, or takes its key away, if its small file still holds what was shown
	pub async fn set_host_key(&self, change: &HostChange) -> Result<Done, GitError> {
		let journal = self.journal();
		let _alone = smol::unblock(move || journal.lock()).await?;
		self.forget_the_expired()?;
		let files = HostFiles::new(&self.runner)?;
		let (host, used) = (&change.host, change.key.used());
		let small = files.small(host, used);
		if small.read()? != change.found {
			return Err(GitError::SettingsChangedSince);
		}
		let draft = match &change.wanted {
			Some(wanted) => {
				small.make_folder()?;
				Some(small.draft(wanted)?)
			}
			None => None,
		};
		if let (HostKey::LogsIn(Some(key)), Some(draft), Some(wanted)) = (&change.key, &draft, &change.wanted) {
			self.check_login(host, draft.place(), wanted, Some(key.file()), &files).await?;
		}
		let before = State::HostKey { host: host.clone(), used, content: change.found.clone() };
		// written down before anything is written, so that a crash leaves the old key behind
		let entry = self.journal().begin(Kind::Configured, change.title(), before)?;
		let found = change.found.as_deref();
		let written = self.write_host_key(host, used, &files, draft, found);
		let written = written.await;
		let after = self.current(&entry.before).await?;
		let entry = self.record(entry, after, written)?;
		Ok(entry.map_or(Done::Quietly, Done::Configured))
	}

	/// swaps the small file of a host for a draft, behind the way that leads to it, or takes the file away
	/// the way stays whatever happens later, because without small files it does nothing, and taking it out and
	/// putting it back would move one host behind another
	async fn write_host_key(
		&self,
		host: &HostName,
		used: HostUse,
		files: &HostFiles,
		draft: Option<Draft>,
		found: Option<&[u8]>,
	) -> Result<(), GitError> {
		let Some(draft) = draft else {
			return files.small(host, used).remove(|now| now == found);
		};
		match used {
			HostUse::Signs => self.lead_git(host, files).await?,
			HostUse::LogsIn => self.lead_openssh(files).await?,
		}
		draft.swap(|now| now == found)
	}

	/// what the small file of a host holds, in the form the undo journal compares
	pub(super) fn host_key(&self, host: &HostName, used: HostUse) -> Result<State, GitError> {
		let small = HostFiles::new(&self.runner)?.small(host, used);
		Ok(State::HostKey { host: host.clone(), used, content: small.read()? })
	}

	/// gives a host back the small file that a change found, or takes away the one that the change made
	/// a key to log in with that the app wrote comes back only where openssh would use it alone
	pub(super) async fn put_host_key_back(&self, entry: &Entry, now: &State) -> Result<(), GitError> {
		let (State::HostKey { host, used, content }, State::HostKey { content: now, .. }) = (&entry.before, now) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let files = HostFiles::new(&self.runner)?;
		let small = files.small(host, *used);
		let draft = match content {
			Some(content) => {
				small.make_folder()?;
				Some(small.draft(content)?)
			}
			None => None,
		};
		if let (HostUse::LogsIn, Some(draft), Some(content)) = (used, &draft, content) {
			let checked = self.check_login(host, draft.place(), content, None, &files);
			let checked = checked.await;
			// what names no single key to use alone is nothing that the app writes, so i wrote it, and an undo that
			// kept it back would lose it and stand in the way of every older one
			if checked != Err(GitError::Unreadable(Unreadable::Login)) {
				checked?;
			}
		}
		self.write_host_key(host, *used, &files, draft, now.as_deref()).await
	}
}

impl Origin {
	/// the host whose small file a setting is from, where it is one of those that the app writes
	pub(super) fn of_host(runner: &Runner, file: &Path) -> Option<HostName> {
		let folder = HostFiles::new(runner).ok()?.signing_folder();
		let folder = fs::canonicalize(folder).ok()?;
		let is_ours = file.parent() == Some(&folder);
		is_ours.then(|| HostName::of_file(file)).flatten()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{HostFiles, HostKey, HostKeys, HostLogin, HostName, HostSigning, HostUse, Identities},
		crate::{
			command::{BinaryError, Effect, Invocation, Program},
			git::{
				Action, AllowedSigners, Done, GitError, GpgKey, LoginFailure, LoginKey, Origin, Setting, Signature, SigningKey,
				SignsWith, Undoable, Unreadable,
			},
			sandbox::Sandbox,
			undo::{JournalError, Kind, State},
		},
		std::{
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			process::Command,
			time::{Duration, Instant},
		},
	};

	impl HostName {
		pub(crate) fn named(name: &str) -> Self {
			Self::try_from(String::from(name)).expect("a host")
		}
	}

	impl Sandbox {
		/// what stands in for ssh where a test asks it about a login: the real one finds the config in the home of
		/// the account whatever the home of a test is, so it is told to read the one of the sandbox, or none where
		/// there is none, and a call that names a file already goes on as it is
		const OWN_CONFIG: &'static str = "for word; do [ \"$word\" = -F ] && exec /usr/bin/ssh \"$@\"; done\nconfig=\"$HOME/.ssh/config\"; [ -f \"$config\" ] || config=/dev/null\nexec /usr/bin/ssh -F \"$config\" \"$@\"";

		/// a sandbox whose openssh reads the config of the sandbox
		pub(crate) fn with_own_ssh() -> Self {
			let sandbox = Self::new();
			sandbox.choose_ssh(Self::OWN_CONFIG);
			sandbox
		}

		/// makes a script the ssh that is chosen in the preferences
		fn choose_ssh(&self, script: &str) {
			let openssh = self.openssh("chosen", script, None);
			self.runner().use_openssh(Some(openssh)).expect("chosen");
		}

		fn home(&self) -> PathBuf {
			self.root().join("home")
		}

		fn ssh_config(&self) -> PathBuf {
			self.home().join(".ssh/config")
		}

		fn writes_ssh_config(&self, content: &[u8]) {
			fs::create_dir_all(self.home().join(".ssh")).expect("a folder");
			fs::write(self.ssh_config(), content).expect("written");
		}

		/// the two halves of a key as files without a key in them, which is all that is asked of a key to log in
		/// with, and the public one
		pub(crate) fn key_file(&self, name: &str) -> PathBuf {
			let keys = self.home().join(".ssh");
			fs::create_dir_all(&keys).expect("a folder");
			fs::write(keys.join(name), b"").expect("written");
			let public = keys.join(format!("{name}.pub"));
			fs::write(&public, b"").expect("written");
			public
		}

		/// has a host log in with a key, or with any, the way the tab does
		pub(crate) fn log_in(&self, host: &str, public: Option<&Path>) -> Result<Done, GitError> {
			let key = public.map(LoginKey::beside).transpose()?;
			self.change_host(host, HostKey::LogsIn(key))
		}

		/// has a host sign with a key, or with the usual one, the way the tab does
		pub(crate) fn sign_on(&self, host: &str, key: Option<SigningKey>) -> Result<Done, GitError> {
			self.change_host(host, HostKey::Signs(key))
		}

		fn change_host(&self, host: &str, key: HostKey) -> Result<Done, GitError> {
			let signing = self.signing();
			let change = smol::block_on(signing.host_change(&HostName::named(host), key))?;
			smol::block_on(signing.set_host_key(&change))
		}

		/// everything that openssh says about a login to a host, by the config of the sandbox
		fn ssh_says(&self, host: &str) -> String {
			let asked = Invocation::tool(Program::Ssh, Effect::Reads, self.root(), &["-G"]);
			let said = self.run(asked.option("--", format!("git@{host}")));
			assert!(said.succeeded(), "{said:?}");
			String::from_utf8(said.output).expect("text")
		}

		fn logs_in_with(&self, host: &str) -> Identities {
			Identities::parse(self.ssh_says(host).as_bytes())
		}

		/// the key and the format that git signs with in a repository with remotes at these addresses and nothing of
		/// its own
		pub(crate) fn signs_with(&self, addresses: &[&str]) -> (String, String) {
			let options = ["--git-dir=/dev/null", "config", "--null", "--get-regexp", r"^(user\.signingkey|gpg\.format)$"];
			let mut asked = Invocation::git(Effect::Reads, self.root(), &options);
			for (number, address) in addresses.iter().enumerate() {
				asked = asked.setting(format!("remote.r{number}.url"), *address);
			}
			let listed = HostFiles::listed(&self.run(asked).output);
			let last = |name: &str| {
				let mut values = listed.iter().rev().filter(|(found, _)| found == name);
				values.next().map(|(_, value)| value.clone()).unwrap_or_default()
			};
			(last("user.signingkey"), last("gpg.format"))
		}

		fn files(&self) -> HostFiles {
			HostFiles::new(self.runner()).expect("a home")
		}

		fn small(&self, host: &str, used: HostUse) -> PathBuf {
			let small = self.files().small(&HostName::named(host), used);
			small.file().to_path_buf()
		}

		/// the lines that the config of openssh gets once
		fn lines(&self) -> String {
			format!(
				"# Gooey: a key for each host, chosen in its preferences\nMatch all\nInclude \"{}/.ssh/gooey/*.conf\"\n\n",
				self.home().display()
			)
		}

		fn mode(file: &Path) -> u32 {
			fs::metadata(file).expect("there").permissions().mode() & 0o7777
		}

		fn gpg_key() -> SigningKey {
			SigningKey::Gpg { gpg: String::from(GpgKey::FINGERPRINT) }
		}
	}

	#[test]
	fn try_from_test_only_a_plain_name_is_a_host_and_capitals_are_one_host_with_small_letters() {
		for name in [
			"*",
			"..",
			".",
			"-x",
			"a,b",
			"!a",
			"a/b",
			"a\nb",
			"github.com\n",
			"",
			" ",
			"a b",
			"git@github.com",
			"github.com:22",
			"~",
			"%h",
			"a\0b",
			".hidden",
			"_x",
			"caf\u{e9}.fr",
		] {
			let host = HostName::try_from(String::from(name));
			assert_eq!(host, Err(GitError::NotAHost), "{name:?}");
			let read = serde_json::from_value::<HostName>(serde_json::Value::from(name));
			assert!(read.is_err(), "{name:?}");
		}
		for (name, host) in [
			("github.com", "github.com"),
			("GitHub.COM", "github.com"),
			("tangled.org", "tangled.org"),
			("my-host_1", "my-host_1"),
			("10.0.0.7", "10.0.0.7"),
			("x", "x"),
		] {
			let named = HostName::try_from(String::from(name)).expect(name);
			assert_eq!(named.to_string(), host);
			let written = serde_json::to_string(&named).expect("written");
			assert_eq!(written, format!("\"{host}\""));
			assert_eq!(serde_json::from_str::<HostName>(&written).ok(), Some(named));
		}
		assert_eq!(GitError::NotAHost.to_string(), "Type just the host name, like github.com");
	}

	#[test]
	fn of_file_test_file_whose_name_is_no_host_is_passed_over() {
		for (file, host) in [
			("/h/github.com.conf", Some("github.com")),
			("/h/GitHub.com.conf", None),
			("/h/github.com.conf.bak", None),
			("/h/.github.com.conf.gooey-unfinished", None),
			("/h/.conf", None),
			("/h/a b.conf", None),
			("/h/github.com", None),
		] {
			let found = HostName::of_file(Path::new(file));
			assert_eq!(found, host.map(HostName::named), "{file}");
		}
	}

	#[test]
	fn set_host_key_test_first_login_key_leaves_every_old_byte_and_every_other_host_as_they_were() {
		let shapes: [Option<&[u8]>; 10] = [
			Some(b"Host *\n  UseKeychain yes\n  AddKeysToAgent yes\n"),
			Some(b"ServerAliveInterval 60\nHost x.org\n User u\n"),
			Some(b"IgnoreUnknown Foo\nFoo bar\nHost *\n ServerAliveCountMax 4\n"),
			Some(b"Host x.org\n Port 5\n"),
			Some(b"Host *\r\n  UseKeychain yes\r\n"),
			Some(b"Host x.org\n  Port 5"),
			Some(b""),
			Some(b"# only a comment\n"),
			Some(b"Host x.org\n Port 5\nMatch final\n ServerAliveCountMax 9\n"),
			None,
		];
		for shape in shapes {
			let sandbox = Sandbox::with_own_ssh();
			if let Some(shape) = shape {
				sandbox.writes_ssh_config(shape);
			}
			let key = sandbox.key_file("id_github");
			let others = ["x.org", "other.net", "tangled.org"];
			let before = others.map(|host| sandbox.ssh_says(host));
			let done = sandbox.log_in("github.com", Some(&key));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			// the new lines stand in no block of mine, and reach into none
			assert_eq!(others.map(|host| sandbox.ssh_says(host)), before);
			let expected = [sandbox.lines().as_bytes(), shape.unwrap_or_default()].concat();
			assert_eq!(fs::read(sandbox.ssh_config()).expect("readable"), expected);
			let private = key.with_extension("");
			let named = Identities { files: vec![String::from(private.to_str().expect("text"))], only: true };
			assert_eq!(sandbox.logs_in_with("github.com"), named);
			let small = sandbox.small("github.com", HostUse::LogsIn);
			assert_eq!(
				fs::read_to_string(&small).expect("readable"),
				format!(
					"# chosen in Gooey\nMatch originalhost github.com !tagged gooey-repository\n\tIdentityFile \"{}\"\n\tIdentitiesOnly yes\n",
					private.display()
				)
			);
			// openssh stops for every host at a file that others can write
			assert_eq!(Sandbox::mode(&small), 0o600);
			assert_eq!(Sandbox::mode(small.parent().expect("a folder")), 0o700);
		}
	}

	#[test]
	fn set_host_key_test_first_signing_key_writes_exactly_the_bytes_that_git_reads_for_the_host() {
		let sandbox = Sandbox::new();
		let mine = "# mine\n[user]\n\tname = Me\n[include]\n\tpath = ~/.nothing\n";
		let config = sandbox.home().join(".gitconfig");
		fs::write(&config, mine).expect("written");
		let key = sandbox.key_file("id_p384");
		let done = sandbox.sign_on("github.com", Some(SigningKey::from(&key)));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		// no plain include, which git would have put into the section that i have already
		assert_eq!(
			fs::read_to_string(&config).expect("readable"),
			format!("{mine}[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n")
		);
		let conditions =
			["git@github.com:*/**", "*://*@github.com/**", "*://*@github.com:*/**", "*://github.com/**"].map(|pattern| {
				format!("[includeIf \"hasconfig:remote.*.url:{pattern}\"]\n\tpath = ~/.config/git/gooey/github.com.conf\n")
			});
		assert_eq!(
			fs::read_to_string(sandbox.home().join(".config/git/gooey.conf")).expect("readable"),
			conditions.concat()
		);
		let small = sandbox.small("github.com", HostUse::Signs);
		assert_eq!(
			fs::read_to_string(&small).expect("readable"),
			format!("# chosen in Gooey\n[user]\n\tsigningKey = \"{}\"\n[gpg]\n\tformat = ssh\n", key.display())
		);
		assert_eq!(Sandbox::mode(&small), 0o600);
		// a key of gpg stands there with its own format
		sandbox.sign_on("tangled.org", Some(Sandbox::gpg_key())).expect("written");
		assert_eq!(
			fs::read_to_string(sandbox.small("tangled.org", HostUse::Signs)).expect("readable"),
			format!("# chosen in Gooey\n[user]\n\tsigningKey = \"{}\"\n[gpg]\n\tformat = openpgp\n", GpgKey::FINGERPRINT)
		);
		let key = String::from(key.to_str().expect("text"));
		assert_eq!(sandbox.signs_with(&["git@github.com:o/r"]), (key, String::from("ssh")));
		assert_eq!(
			sandbox.signs_with(&["git@tangled.org:o/r"]),
			(String::from(GpgKey::FINGERPRINT), String::from("openpgp"))
		);
		assert_eq!(sandbox.signs_with(&["git@other.net:o/r"]), Default::default());
	}

	#[test]
	fn undo_test_second_key_and_its_undo_leave_my_own_files_and_the_conditions_to_the_byte() {
		let sandbox = Sandbox::with_own_ssh();
		sandbox.writes_ssh_config(b"Host *\n  UseKeychain yes\n");
		fs::write(sandbox.home().join(".gitconfig"), "[user]\n\tname = Me\n").expect("written");
		let (first, second) = (sandbox.key_file("id_first"), sandbox.key_file("id_second"));
		sandbox.log_in("github.com", Some(&first)).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&first))).expect("written");
		let mine = [sandbox.ssh_config(), sandbox.home().join(".gitconfig"), sandbox.home().join(".config/git/gooey.conf")];
		let read = || mine.clone().map(|file| fs::read(file).expect("readable"));
		let small = [HostUse::LogsIn, HostUse::Signs].map(|used| sandbox.small("github.com", used));
		let keys = || small.clone().map(|file| fs::read(file).expect("readable"));
		let (start, first_keys) = (read(), keys());
		sandbox.log_in("github.com", Some(&second)).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&second))).expect("written");
		assert_eq!(read(), start);
		assert_ne!(keys(), first_keys);
		let signing = sandbox.signing();
		let undo = || smol::block_on(signing.undo(None));
		let title = |title: &str| Ok(Done::Undone(String::from(title)));
		assert_eq!(undo(), title("Sign for github.com with id_second"));
		assert_eq!(undo(), title("Log in to github.com with id_second"));
		assert_eq!((read(), keys()), (start.clone(), first_keys));
		// the first keys go too, and what leads to them stays, where it does nothing
		let before = ["github.com", "other.net"].map(|host| sandbox.ssh_says(host));
		assert_eq!(undo(), title("Sign for github.com with id_first"));
		assert_eq!(undo(), title("Log in to github.com with id_first"));
		assert_eq!(undo(), Ok(Done::NothingToUndo));
		assert_eq!(read(), start);
		assert!(small.iter().all(|file| !file.exists()));
		let usual = sandbox.logs_in_with("other.net");
		assert_eq!(sandbox.logs_in_with("github.com"), usual);
		assert_ne!(sandbox.ssh_says("github.com"), before[0]);
		assert_eq!(sandbox.ssh_says("other.net"), before[1]);
		assert_eq!(sandbox.signs_with(&["git@github.com:o/r"]), Default::default());
	}

	#[test]
	fn undo_test_host_that_went_back_to_the_default_and_came_back_signs_behind_the_other_as_before() {
		let sandbox = Sandbox::with_own_ssh();
		let (github, tangled) = (sandbox.key_file("id_github"), sandbox.key_file("id_tangled"));
		let text = |key: &Path| String::from(key.to_str().expect("text"));
		let both = ["git@github.com:o/r", "https://tangled.org/o/r"];
		let answers = || {
			let hosts = ["github.com", "tangled.org", "other.net"];
			let addresses = [&both[..1], &both[1..], &both[..]];
			(hosts.map(|host| sandbox.ssh_says(host)), addresses.map(|addresses| sandbox.signs_with(addresses)))
		};
		let files = || {
			let home = sandbox.home();
			let files = [".ssh/config", ".gitconfig", ".config/git/gooey.conf"];
			files.map(|file| fs::read(home.join(file)).ok())
		};
		let start = (answers(), files());
		sandbox.log_in("github.com", Some(&github)).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&github))).expect("written");
		sandbox.sign_on("tangled.org", Some(SigningKey::from(&tangled))).expect("written");
		// the lower one of two hosts signs
		assert_eq!(sandbox.signs_with(&both), (text(&tangled), String::from("ssh")));
		let hosts = smol::block_on(sandbox.signing().hosts()).expect("hosts");
		assert_eq!(hosts, ["github.com", "tangled.org"].map(HostName::named));
		let with_both = (answers(), files());
		sandbox.sign_on("github.com", None).expect("removed");
		assert_eq!(sandbox.signs_with(&both[..1]), Default::default());
		assert_eq!(sandbox.signs_with(&both), (text(&tangled), String::from("ssh")));
		let signing = sandbox.signing();
		let undo = || smol::block_on(signing.undo(None)).expect("undone");
		undo();
		// taken out and put back, github.com would stand behind tangled.org now, and sign
		assert_eq!((answers(), files()), with_both);
		for _ in 0..3 {
			undo();
		}
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(answers(), start.0);
		assert_eq!(smol::block_on(signing.hosts()), Ok(Vec::new()));
	}

	#[test]
	fn write_test_usual_key_that_is_chosen_later_never_wins_over_the_key_of_a_host() {
		let sandbox = Sandbox::new();
		let (host, usual) = (sandbox.key_file("id_host"), sandbox.key_file("id_usual"));
		let text = |key: &Path| String::from(key.to_str().expect("text"));
		let gpg = String::from(GpgKey::FINGERPRINT);
		// on a new mac, where my own config says nothing about signing yet
		sandbox.sign_on("github.com", Some(SigningKey::from(&host))).expect("written");
		sandbox.sign_on("tangled.org", Some(Sandbox::gpg_key())).expect("written");
		let signing = sandbox.signing();
		let choose = |key: SigningKey| {
			let setup = smol::block_on(signing.setup(key, Path::new("/signers")));
			let setup = setup.expect("a setup");
			assert!(setup.keeps_hosts);
			smol::block_on(signing.set_up(&setup)).expect("written");
		};
		let signs = |host: &str| sandbox.signs_with(&[&format!("git@{host}:o/r")]);
		for round in 0..2 {
			choose(SigningKey::from(&usual));
			assert_eq!(signs("other.net"), (text(&usual), String::from("ssh")), "{round}");
			assert_eq!(signs("github.com"), (text(&host), String::from("ssh")), "{round}");
			assert_eq!(signs("tangled.org"), (gpg.clone(), String::from("openpgp")), "{round}");
			choose(Sandbox::gpg_key());
			assert_eq!(signs("other.net"), (gpg.clone(), String::from("openpgp")), "{round}");
			assert_eq!(signs("github.com"), (text(&host), String::from("ssh")), "{round}");
			assert_eq!(signs("tangled.org"), (gpg.clone(), String::from("openpgp")), "{round}");
		}
		// and an undo of the usual key leaves the hosts their keys too
		smol::block_on(signing.undo(None)).expect("undone");
		assert_eq!(signs("other.net"), (text(&usual), String::from("ssh")));
		assert_eq!(signs("github.com"), (text(&host), String::from("ssh")));
		assert_eq!(signs("tangled.org"), (gpg, String::from("openpgp")));
	}

	#[test]
	fn set_host_key_test_key_that_a_usual_key_behind_the_lead_overrules_signs_again_once_it_is_picked_again() {
		let sandbox = Sandbox::with_own_ssh();
		let (host, usual) = (sandbox.key_file("id_host"), sandbox.key_file("id_usual"));
		let text = |key: &Path| String::from(key.to_str().expect("text"));
		let chosen = Some(SigningKey::from(&host));
		sandbox.sign_on("github.com", chosen.clone()).expect("written");
		// as an editor leaves it, or a terminal on a new mac, where git puts both behind everything else
		let config = sandbox.home().join(".gitconfig");
		let led = fs::read_to_string(&config).expect("readable");
		let behind = format!("{led}[user]\n\tsigningKey = {}\n[gpg]\n\tformat = ssh\n", usual.display());
		fs::write(&config, behind).expect("written");
		let signs = |host: &str| sandbox.signs_with(&[&format!("git@{host}:o/r")]);
		let by_usual = (text(&usual), String::from("ssh"));
		assert_eq!(signs("github.com"), by_usual);
		let signing = sandbox.signing();
		let github = HostName::named("github.com");
		let cell = || smol::block_on(signing.host_keys(vec![github.clone()])).remove(0);
		assert_eq!(cell().signing, Ok(HostSigning::Idle));
		// the small file holds the key already and the lead is there, and it is a change all the same
		assert_eq!(sandbox.sign_on("github.com", chosen), Ok(Done::Quietly));
		assert_eq!(signs("github.com"), (text(&host), String::from("ssh")));
		assert_eq!(signs("other.net"), by_usual);
		let by_host = HostSigning::Key { key: SigningKey::from(&host), is_there: true };
		assert_eq!(cell().signing, Ok(by_host));
		// what gave the host its key the first time still takes it away
		let undone = String::from("Sign for github.com with id_host");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(undone)));
		assert_eq!(signs("github.com"), by_usual);
	}

	#[test]
	fn lead_last_test_killed_between_its_two_commands_my_usual_key_signs_until_a_host_gets_its_key_again() {
		let sandbox = Sandbox::with_own_ssh();
		let (host, usual) = (sandbox.key_file("id_host"), sandbox.key_file("id_usual"));
		let text = |key: &Path| String::from(key.to_str().expect("text"));
		let chosen = Some(SigningKey::from(&host));
		sandbox.sign_on("github.com", chosen.clone()).expect("written");
		let signing = sandbox.signing();
		// the usual key comes later, and git puts it behind the lead, which then has to move
		let setup = smol::block_on(signing.setup(&usual, Path::new("/signers")));
		smol::block_on(signing.set_up(&setup.expect("a setup"))).expect("written");
		let signs = |host: &str| sandbox.signs_with(&[&format!("git@{host}:o/r")]);
		assert_eq!(signs("github.com"), (text(&host), String::from("ssh")));
		// what the first of the two commands leaves where the second one never ran
		let unset = ["config", "--global", "--fixed-value", "--unset-all", HostFiles::LEAD, HostFiles::CONDITIONS];
		sandbox.git(sandbox.root(), &unset);
		// no host has a key and a format that do not belong together, and the tab says what counts
		let by_usual = (text(&usual), String::from("ssh"));
		assert_eq!(signs("github.com"), by_usual);
		let github = HostName::named("github.com");
		let cell = || smol::block_on(signing.host_keys(vec![github.clone()])).remove(0);
		assert_eq!(cell().signing, Ok(HostSigning::Idle));
		// the sheet shows the lines that my config gets again, and with them the host has its key back
		let again = HostKey::Signs(chosen);
		let change = smol::block_on(signing.host_change(&github, again)).expect("shown");
		let lead = (sandbox.home().join(".gitconfig"), String::from(HostFiles::SECTION));
		assert_eq!(change.leads, Some(lead));
		assert_eq!(smol::block_on(signing.set_host_key(&change)), Ok(Done::Quietly));
		assert_eq!(signs("github.com"), (text(&host), String::from("ssh")));
		assert_eq!(signs("other.net"), by_usual);
	}

	#[test]
	fn write_test_config_that_names_a_key_already_keeps_its_order_and_comes_back_to_the_byte() {
		let sandbox = Sandbox::new();
		let config = sandbox.home().join(".gitconfig");
		let mine = "# mine\n[user]\n\tname = Me\n\temail = me@example.invalid\n\tsigningkey = E8E8E8E8E8E8E8E8\n[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = /nowhere/gpg\n";
		fs::write(&config, mine).expect("written");
		let (host, usual) = (sandbox.key_file("id_host"), sandbox.key_file("id_usual"));
		sandbox.sign_on("github.com", Some(SigningKey::from(&host))).expect("written");
		let lead = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n";
		let with_host = format!("{mine}{lead}");
		assert_eq!(fs::read_to_string(&config).expect("readable"), with_host);
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.setup(&usual, Path::new("/signers")));
		let setup = setup.expect("a setup");
		assert!(setup.leaves_gpg);
		smol::block_on(signing.set_up(&setup)).expect("written");
		// both sections were there in front of the lead, so git wrote into them and nothing had to move
		let written = fs::read_to_string(&config).expect("readable");
		assert!(written.starts_with(&format!(
			"# mine\n[user]\n\tname = Me\n\temail = me@example.invalid\n\tsigningKey = {}\n[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = /nowhere/gpg\n\tformat = ssh\n{lead}",
			usual.display()
		)), "{written}");
		let host = String::from(host.to_str().expect("text"));
		assert_eq!(sandbox.signs_with(&["git@github.com:o/r"]), (host, String::from("ssh")));
		smol::block_on(signing.undo(None)).expect("undone");
		assert_eq!(fs::read_to_string(&config).expect("readable"), with_host);
	}

	#[test]
	fn host_change_test_host_with_a_key_in_my_own_lines_never_gets_a_second_one() {
		for own in [
			"Host github.com\n IdentityFile /k/own\n",
			"Host *\n IdentityFile /k/own\n",
			"Host gh github.com\n IdentityFile /k/own\n IdentityFile /k/other\n",
		] {
			let sandbox = Sandbox::with_own_ssh();
			sandbox.writes_ssh_config(own.as_bytes());
			let key = sandbox.key_file("id_github");
			let refused = sandbox.log_in("github.com", Some(&key));
			let Err(GitError::HostHasAKey { host, keys }) = &refused else {
				panic!("{own}: {refused:?}");
			};
			assert_eq!((host.to_string().as_str(), &keys[0][..]), ("github.com", "/k/own"));
			let untouched = |sandbox: &Sandbox| {
				assert_eq!(fs::read(sandbox.ssh_config()).expect("readable"), own.as_bytes());
				assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
				let drafts = fs::read_dir(sandbox.home().join(".ssh/gooey"));
				assert_eq!(drafts.map_or(0, Iterator::count), 0);
				assert_eq!(sandbox.signing().undoable(), Undoable::default());
			};
			untouched(&sandbox);
			// and where i write the line while the sheet is open
			sandbox.writes_ssh_config(b"");
			let signing = sandbox.signing();
			let host = HostName::named("github.com");
			let key = HostKey::LogsIn(Some(LoginKey::beside(&key).expect("a key")));
			let change = smol::block_on(signing.host_change(&host, key)).expect("shown");
			sandbox.writes_ssh_config(own.as_bytes());
			let refused = smol::block_on(signing.set_host_key(&change));
			assert!(matches!(refused, Err(GitError::HostHasAKey { .. })), "{refused:?}");
			untouched(&sandbox);
		}
		// a small file that i gave a second key by hand is still the app's own, and goes whole for the next key
		let sandbox = Sandbox::with_own_ssh();
		let (key, other) = (sandbox.key_file("id_github"), sandbox.key_file("id_other"));
		sandbox.log_in("github.com", Some(&key)).expect("written");
		let small = sandbox.small("github.com", HostUse::LogsIn);
		let one = fs::read_to_string(&small).expect("readable");
		let two = one.replace("\tIdentitiesOnly", "\tIdentityFile /k/second\n\tIdentitiesOnly");
		assert_ne!(two, one);
		fs::write(&small, two).expect("written");
		let done = sandbox.log_in("github.com", Some(&other));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let named = String::from(other.with_extension("").to_str().expect("text"));
		assert_eq!(sandbox.logs_in_with("github.com").files, [named]);
		let refused = GitError::HostHasAKey {
			host: HostName::named("github.com"),
			keys: vec![String::from("/k/own"), String::from("~/.ssh/id_work")],
		};
		assert_eq!(
			refused.to_string(),
			"Your ~/.ssh/config already names /k/own, ~/.ssh/id_work for github.com, and SSH would try both. Remove that line first, or change the key there"
		);
	}

	#[test]
	fn content_test_key_of_a_repository_is_the_only_one_that_openssh_names_on_a_host_with_a_key() {
		let sandbox = Sandbox::with_own_ssh();
		sandbox.writes_ssh_config(b"Host *\n  AddKeysToAgent yes\n");
		let host = sandbox.key_file("id_host");
		sandbox.log_in("github.com", Some(&host)).expect("written");
		let key = LoginKey::beside(&sandbox.key_file("it's the repository's")).expect("a key");
		let named = || {
			// the command as git hands it to a shell, with the file of the sandbox as the only config
			let command = key.to_string().replacen("ssh", "/usr/bin/ssh", 1);
			let command = format!("{command} -F \"$CONFIG\" -G git@github.com");
			let said = Command::new("/bin/sh")
				.args(["-c", &command])
				.env("CONFIG", sandbox.ssh_config())
				.output()
				.expect("ssh answers");
			assert!(said.status.success(), "{said:?}");
			Identities::parse(&said.stdout)
		};
		// the second one is how openssh writes that it is told of no other file
		let file = String::from(key.file().to_str().expect("text"));
		let alone = Identities { files: vec![file, String::from("none")], only: true };
		assert_eq!(named(), alone);
		// also once its file is gone, which openssh leaves out, where it would otherwise go on with the key of
		// the host
		fs::remove_file(key.file()).expect("removed");
		let nothing = Identities { files: vec![String::from("none")], only: true };
		assert_eq!(named(), nothing);
	}

	#[test]
	fn host_committer_test_key_of_a_repository_wins_over_the_host_and_the_host_over_the_usual_key() {
		let sandbox = Sandbox::new();
		let (host, usual) = (sandbox.key_file("id_host"), sandbox.key_file("id_usual"));
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.setup(&usual, Path::new("/signers")));
		smol::block_on(signing.set_up(&setup.expect("a setup"))).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&host))).expect("written");
		let folder = sandbox.repository("on the host");
		let repository = sandbox.open(&folder);
		let setup = smol::block_on(repository.signing_setup(Sandbox::gpg_key()));
		sandbox.apply(&folder, Action::Configure(setup.expect("a setup"))).expect("written");
		// the remote comes later, and the format of the host must not get to the key of gpg
		sandbox.set(&folder, "remote.origin.url", "git@github.com:me/r.git");
		let committer = || smol::block_on(repository.committer()).expect("a committer");
		assert_eq!(committer().signs_with(), Some(SignsWith::Gpg(Some(GpgKey::FINGERPRINT.as_bytes()))));
		assert_eq!(committer().origin(Setting::Format), Some(&Origin::Repository));
		let setup = smol::block_on(repository.default_signing_setup());
		sandbox.apply(&folder, Action::Configure(setup.expect("a setup"))).expect("written");
		let from_host = Origin::Host(HostName::named("github.com"));
		assert_eq!(committer().signs_with(), Some(SignsWith::SshFile(&host)));
		for setting in [Setting::SigningKey, Setting::Format] {
			assert_eq!(committer().origin(setting), Some(&from_host));
		}
		// what tells git to sign at all is still from my own config
		assert_eq!(committer().origin(Setting::SignCommits), Some(&Origin::MyOwn));
		sandbox.set(&folder, "remote.origin.url", "git@other.net:me/r.git");
		assert_eq!(committer().signs_with(), Some(SignsWith::SshFile(&usual)));
		assert_eq!(committer().origin(Setting::SigningKey), Some(&Origin::MyOwn));
	}

	#[test]
	fn set_host_key_test_key_whose_file_is_gone_is_neither_written_nor_brought_back() {
		let sandbox = Sandbox::with_own_ssh();
		let signing = sandbox.signing();
		let keys = sandbox.home().join(".ssh");
		// when it is picked
		let gone = keys.join("id_gone.pub");
		assert_eq!(sandbox.log_in("github.com", Some(&gone)), Err(GitError::HostKeyGone(gone)));
		// between the sheet and the yes
		let first = sandbox.key_file("id_first");
		let remove = |public: &Path| {
			fs::remove_file(public).expect("removed");
			fs::remove_file(public.with_extension("")).expect("removed");
		};
		let host = HostName::named("github.com");
		let key = HostKey::LogsIn(Some(LoginKey::beside(&first).expect("a key")));
		let change = smol::block_on(signing.host_change(&host, key)).expect("shown");
		remove(&first);
		assert_eq!(smol::block_on(signing.set_host_key(&change)), Err(GitError::HostKeyGone(first.with_extension(""))));
		assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
		assert!(!sandbox.ssh_config().exists());
		assert_eq!(signing.undoable(), Undoable::default());
		// and for an undo, which must not stand in the way of what was done before
		let (first, older) = (sandbox.key_file("id_first"), sandbox.key_file("id_older"));
		sandbox.log_in("tangled.org", Some(&older)).expect("written");
		sandbox.log_in("github.com", Some(&first)).expect("written");
		sandbox.log_in("github.com", None).expect("removed");
		remove(&first);
		let undo = || smol::block_on(signing.undo(None));
		assert_eq!(undo(), Err(GitError::HostKeyGone(first.with_extension(""))));
		assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
		assert_eq!(sandbox.logs_in_with("github.com"), sandbox.logs_in_with("other.net"));
		let stale = String::from("Log in to github.com with id_first");
		assert_eq!(undo(), Err(GitError::UndoStale(stale)));
		let title = String::from("Log in to tangled.org with id_older");
		assert_eq!(undo(), Ok(Done::Undone(title)));
		assert!(!sandbox.small("tangled.org", HostUse::LogsIn).exists());
		// half a key is one that the agent can hold, and counts
		let half = sandbox.key_file("id_half");
		fs::remove_file(half.with_extension("")).expect("removed");
		assert!(matches!(sandbox.log_in("github.com", Some(&half)), Ok(Done::Configured(_))));
		let named = String::from(half.to_str().expect("text"));
		assert_eq!(sandbox.logs_in_with("github.com").files, [named]);
	}

	#[test]
	fn lead_git_test_only_an_address_on_the_host_gets_its_key() {
		let sandbox = Sandbox::new();
		let (host, usual) = (sandbox.key_file("id_host"), sandbox.key_file("id_usual"));
		sandbox.configured_for_me("user.signingKey", &usual);
		sandbox.configured_for_me("gpg.format", "ssh");
		sandbox.sign_on("github.com", Some(SigningKey::from(&host))).expect("written");
		let text = |key: &Path| String::from(key.to_str().expect("text"));
		for address in [
			"git@github.com:o/r",
			"git@github.com:o/r.git",
			"https://github.com/o/r",
			"https://me@github.com/o/r",
			"https://me:token@github.com/o/r.git",
			"ssh://git@github.com/o/r",
			"ssh://git@github.com:22/o/r",
		] {
			let signs = sandbox.signs_with(&[address]);
			assert_eq!(signs, (text(&host), String::from("ssh")), "{address}");
		}
		for address in [
			"https://evil.org/x@github.com/y",
			"https://evil.org/a@github.com:b/c",
			"git@evil.org:x@github.com:y/z",
			"/Users/d/x@github.com/r",
			"/Users/d/git@github.com:x/y",
			"git@notgithub.com:o/r",
			"https://github.com.evil.org/a/b",
			"https://github.com@evil.org/a/b",
			"https://evil.org/github.com/r",
			"evil.org:github.com/r",
		] {
			let signs = sandbox.signs_with(&[address]);
			assert_eq!(signs, (text(&usual), String::from("ssh")), "{address}");
		}
		// an address to push to is none that git looks at
		let options = ["--git-dir=/dev/null", "config", "--get", "user.signingkey"];
		let asked = Invocation::git(Effect::Reads, sandbox.root(), &options)
			.setting("remote.r.url", "git@other.net:o/r")
			.setting("remote.r.pushurl", "git@github.com:o/r");
		let signs = String::from_utf8(sandbox.run(asked).output).expect("text");
		assert_eq!(signs.trim_end(), text(&usual));
	}

	#[test]
	fn content_test_name_of_a_key_file_comes_out_whole_or_is_refused() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.home().join(".ssh");
		for name in
			["with space", "a\"b", "a\\b", "a#b", "a;b", "it's", "caf\u{e9}", "-dash", "a=b", "a,b", "\\", "\"", " lead"]
		{
			let key = sandbox.key_file(name);
			let done = sandbox.log_in("github.com", Some(&key));
			assert!(matches!(done, Ok(Done::Configured(_))), "{name}: {done:?}");
			let named = keys.join(name);
			let named = [String::from(named.to_str().expect("text"))];
			assert_eq!(sandbox.logs_in_with("github.com").files, named, "{name}");
		}
		for name in ["a%hb", "${HOME}", "line\nfeed", "a\tb", "a\u{7f}b"] {
			let key = sandbox.key_file(name);
			let before = fs::read(sandbox.small("github.com", HostUse::LogsIn)).expect("readable");
			let refused = sandbox.log_in("github.com", Some(&key));
			let expected = Err(GitError::FileUnreadable(ErrorKind::InvalidFilename));
			assert_eq!(refused, expected, "{name}");
			let after = fs::read(sandbox.small("github.com", HostUse::LogsIn)).expect("readable");
			assert_eq!(after, before);
		}
		// git reads a percent sign and a dollar as themselves
		for name in [
			"with space.pub",
			"a\"b.pub",
			"a\\b.pub",
			"a#b.pub",
			"a;b.pub",
			"a%hb.pub",
			"${HOME}.pub",
			"it's.pub",
			"caf\u{e9}.pub",
			" lead.pub",
			"trail .pub",
		] {
			let key = keys.join(name);
			let done = sandbox.sign_on("github.com", Some(SigningKey::from(&key)));
			assert!(matches!(done, Ok(Done::Configured(_))), "{name}: {done:?}");
			let signs = sandbox.signs_with(&["git@github.com:o/r"]);
			let named = String::from(key.to_str().expect("text"));
			assert_eq!(signs, (named, String::from("ssh")), "{name}");
		}
		for name in ["line\nfeed.pub", "a\tb.pub", "a\0b.pub", "relative.pub"] {
			let key = match name {
				"relative.pub" => PathBuf::from(name),
				name => keys.join(name),
			};
			let before = fs::read(sandbox.small("github.com", HostUse::Signs)).expect("readable");
			let refused = sandbox.sign_on("github.com", Some(SigningKey::from(&key)));
			let expected = Err(GitError::FileUnreadable(ErrorKind::InvalidFilename));
			assert_eq!(refused, expected, "{name:?}");
			let after = fs::read(sandbox.small("github.com", HostUse::Signs)).expect("readable");
			assert_eq!(after, before);
		}
	}

	#[test]
	fn lead_openssh_test_link_is_written_through_and_what_can_not_be_written_changes_nothing() {
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		let kept = sandbox.root().join("dotfiles");
		fs::create_dir(&kept).expect("a folder");
		fs::write(kept.join("ssh"), b"Host x.org\n Port 5\n").expect("written");
		fs::write(kept.join("git"), b"[user]\n\tname = Me\n").expect("written");
		symlink(kept.join("ssh"), sandbox.ssh_config()).expect("a link");
		let gitconfig = sandbox.home().join(".gitconfig");
		symlink(kept.join("git"), &gitconfig).expect("a link");
		sandbox.log_in("github.com", Some(&key)).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&key))).expect("written");
		for link in [sandbox.ssh_config(), gitconfig.clone()] {
			assert!(fs::symlink_metadata(link).expect("there").is_symlink());
		}
		assert_eq!(
			fs::read_to_string(kept.join("ssh")).expect("readable"),
			format!("{}Host x.org\n Port 5\n", sandbox.lines())
		);
		let lead = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n";
		assert_eq!(fs::read_to_string(kept.join("git")).expect("readable"), format!("[user]\n\tname = Me\n{lead}"));
		assert_eq!(Sandbox::names_in(&kept), ["git", "ssh"]);
		// a link that leads nowhere is no file to make
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		symlink(sandbox.root().join("not there"), sandbox.ssh_config()).expect("a link");
		let refused = sandbox.log_in("github.com", Some(&key));
		assert_eq!(refused, Err(GitError::FileUnwritable(ErrorKind::NotFound)));
		assert!(!sandbox.root().join("not there").exists());
		assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
		assert_eq!(sandbox.signing().undoable(), Undoable::default());
		// and neither is a folder that is closed for me
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		sandbox.writes_ssh_config(b"Host x.org\n Port 5\n");
		let keys = sandbox.home().join(".ssh");
		fs::create_dir(keys.join("gooey")).expect("a folder");
		fs::set_permissions(&keys, Permissions::from_mode(0o500)).expect("closed");
		let refused = sandbox.log_in("github.com", Some(&key));
		fs::set_permissions(&keys, Permissions::from_mode(0o700)).expect("open for cleanup");
		assert_eq!(refused, Err(GitError::FileUnwritable(ErrorKind::PermissionDenied)));
		assert_eq!(fs::read(sandbox.ssh_config()).expect("readable"), b"Host x.org\n Port 5\n");
		assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
		assert_eq!(Sandbox::names_in(&keys.join("gooey")), [""; 0]);
		assert_eq!(sandbox.signing().undoable(), Undoable::default());
	}

	#[test]
	fn lead_git_test_config_that_git_can_not_write_leaves_the_host_without_a_key_and_says_why() {
		let sandbox = Sandbox::new();
		let key = sandbox.key_file("id_github");
		let lock = sandbox.home().join(".gitconfig.lock");
		fs::write(&lock, b"").expect("written");
		let refused = sandbox.sign_on("github.com", Some(SigningKey::from(&key)));
		let Err(GitError::Refused(outcome)) = &refused else {
			panic!("{refused:?}");
		};
		let words = String::from_utf8_lossy(&outcome.errors);
		assert!(words.contains("could not lock config file"), "{words}");
		assert!(!sandbox.small("github.com", HostUse::Signs).exists());
		assert!(!sandbox.home().join(".gitconfig").exists());
		assert_eq!(sandbox.signs_with(&["git@github.com:o/r"]), Default::default());
		assert_eq!(sandbox.signing().undoable(), Undoable::default());
		// the lock is never taken away, and once it is gone the same change goes through
		assert!(lock.exists());
		fs::remove_file(&lock).expect("removed");
		sandbox.sign_on("github.com", Some(SigningKey::from(&key))).expect("written");
		let key = String::from(key.to_str().expect("text"));
		assert_eq!(sandbox.signs_with(&["git@github.com:o/r"]), (key, String::from("ssh")));
	}

	#[test]
	fn lead_git_test_second_config_of_my_home_gets_the_lead_where_it_is_the_only_one() {
		let sandbox = Sandbox::new();
		let second = sandbox.home().join(".config/git/config");
		fs::create_dir_all(second.parent().expect("a folder")).expect("a folder");
		fs::write(&second, "[user]\n\temail = me@example.invalid\n").expect("written");
		let signing = sandbox.signing_by_my_home();
		let key = sandbox.key_file("id_github");
		let host = HostName::named("github.com");
		let key = HostKey::Signs(Some(SigningKey::from(&key)));
		let change = smol::block_on(signing.host_change(&host, key)).expect("shown");
		let lead = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n";
		assert_eq!(change.leads, Some((second.clone(), String::from(lead))));
		smol::block_on(signing.set_host_key(&change)).expect("written");
		assert_eq!(fs::read_to_string(&second).expect("readable"), format!("[user]\n\temail = me@example.invalid\n{lead}"));
		assert!(!sandbox.home().join(".gitconfig").exists());
		let usual = smol::block_on(signing.committer()).expect("a committer");
		let signs = smol::block_on(signing.host_signing(&host, &usual));
		assert!(matches!(signs, Ok(HostSigning::Key { is_there: true, .. })), "{signs:?}");
	}

	#[test]
	fn draft_test_unfinished_file_beside_my_config_or_among_the_hosts_is_read_by_no_openssh() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.home().join(".ssh");
		// a config that reads every file beside it whose name starts like its own
		let own = format!("Include \"{}/config.*\"\nHost *\n  AddKeysToAgent yes\n", keys.display());
		sandbox.writes_ssh_config(own.as_bytes());
		let key = sandbox.key_file("id_github");
		sandbox.log_in("github.com", Some(&key)).expect("written");
		let before = ["github.com", "other.net"].map(|host| sandbox.ssh_says(host));
		fs::write(keys.join(".config.gooey-unfinished"), "garbage here\n").expect("written");
		let draft = keys.join("gooey/.tangled.org.conf.gooey-unfinished");
		fs::write(&draft, "garbage here\n").expect("written");
		assert_eq!(["github.com", "other.net"].map(|host| sandbox.ssh_says(host)), before);
		// and the next write takes away what a crash left
		let other = sandbox.key_file("id_tangled");
		sandbox.log_in("tangled.org", Some(&other)).expect("written");
		assert_eq!(Sandbox::names_in(&keys.join("gooey")), ["github.com.conf", "tangled.org.conf"]);
	}

	#[test]
	fn set_host_key_test_killed_at_any_step_every_host_has_its_old_key_or_the_new_one() {
		let sandbox = Sandbox::with_own_ssh();
		sandbox.writes_ssh_config(b"Host x.org\n Port 5\n");
		let key = sandbox.key_file("id_github");
		let signing = sandbox.signing();
		let hosts = ["github.com", "x.org", "other.net"];
		let answers = || {
			(hosts.map(|host| sandbox.ssh_says(host)), hosts.map(|host| sandbox.signs_with(&[&format!("git@{host}:o/r")])))
		};
		let start = answers();
		let host = HostName::named("github.com");
		let state = |used: HostUse| State::HostKey { host: host.clone(), used, content: None };
		// killed with the entry written, and then with the way laid, and nothing at its end
		for used in [HostUse::LogsIn, HostUse::Signs] {
			let title = String::from("Killed");
			signing.journal().begin(Kind::Configured, title, state(used)).expect("begun");
			assert_eq!(answers(), start);
		}
		let files = sandbox.files();
		smol::block_on(signing.lead_openssh(&files)).expect("led");
		fs::create_dir_all(files.signing_folder()).expect("a folder");
		smol::block_on(signing.lead_git(&host, &files)).expect("led");
		assert_eq!(answers(), start);
		// nothing was written for either entry, so both go without a word
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(signing.undoable(), Undoable::default());
		// killed after the swap, where the new key counts and nobody wrote down that it does
		let login = HostKey::LogsIn(Some(LoginKey::beside(&key).expect("a key")));
		let change = smol::block_on(signing.host_change(&host, login)).expect("shown");
		let title = change.title();
		signing.journal().begin(Kind::Configured, title.clone(), state(HostUse::LogsIn)).expect("begun");
		let small = sandbox.small("github.com", HostUse::LogsIn);
		fs::create_dir_all(small.parent().expect("a folder")).expect("a folder");
		fs::write(&small, change.wanted.as_deref().expect("a file")).expect("written");
		fs::set_permissions(&small, Permissions::from_mode(0o600)).expect("mine alone");
		let private = String::from(key.with_extension("").to_str().expect("text"));
		assert_eq!(sandbox.logs_in_with("github.com").files, [private]);
		for other in ["x.org", "other.net"] {
			let place = hosts.iter().position(|host| *host == other).expect("a host");
			assert_eq!(sandbox.ssh_says(other), start.0[place]);
		}
		assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::UndoInterrupted(title)));
		// the tab offers the way back
		assert!(matches!(sandbox.log_in("github.com", None), Ok(Done::Configured(_))));
		assert_eq!(answers(), start);
	}

	#[test]
	fn check_login_test_openssh_that_hangs_or_answers_with_garbage_writes_nothing() {
		let sandbox = Sandbox::with_own_ssh();
		sandbox.writes_ssh_config(b"Host x.org\n Port 5\n");
		let key = sandbox.key_file("id_github");
		let signing = sandbox.signing();
		let host = HostName::named("github.com");
		let login = HostKey::LogsIn(Some(LoginKey::beside(&key).expect("a key")));
		let change = smol::block_on(signing.host_change(&host, login.clone())).expect("shown");
		let untouched = || {
			assert_eq!(fs::read(sandbox.ssh_config()).expect("readable"), b"Host x.org\n Port 5\n");
			assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
			assert_eq!(signing.undoable(), Undoable::default());
		};
		sandbox.choose_ssh("echo 'identityfile of nobody'; echo garbage; printf '\\377\\000'");
		assert_eq!(smol::block_on(signing.set_host_key(&change)), Err(GitError::Unreadable(Unreadable::Login)));
		untouched();
		sandbox.choose_ssh("exit 0");
		assert_eq!(smol::block_on(signing.set_host_key(&change)), Err(GitError::Unreadable(Unreadable::Login)));
		untouched();
		sandbox.choose_ssh("sleep 600");
		let began = Instant::now();
		let hangs = GitError::OpenSsh(BinaryError::Hangs);
		assert_eq!(smol::block_on(signing.set_host_key(&change)), Err(hangs.clone()));
		assert_eq!(smol::block_on(signing.host_change(&host, login)), Err(hangs));
		assert!(began.elapsed() < Duration::from_secs(60));
		untouched();
		// the default needs no openssh at all, so a host can always go back to it
		let default = smol::block_on(signing.host_change(&host, HostKey::LogsIn(None)));
		let done = smol::block_on(signing.set_host_key(&default.expect("shown")));
		assert_eq!(done, Ok(Done::Quietly));
	}

	#[test]
	fn lead_openssh_test_config_that_one_of_the_two_openssh_refuses_is_left_alone() {
		// the chosen one is fine with everything, and names the key where it is asked about the small file
		let sandbox = Sandbox::new();
		let key = sandbox.key_file("id_github");
		let private = key.with_extension("");
		sandbox.choose_ssh(&format!(
			"case \"$*\" in *github.com.conf.gooey-unfinished*) echo 'identityfile {}'; echo 'identitiesonly yes';; esac",
			private.display()
		));
		let own = b"FutureOption yes\nHost x.org\n Port 5\n";
		sandbox.writes_ssh_config(own);
		let refused = sandbox.log_in("github.com", Some(&key));
		let Err(GitError::Refused(outcome)) = &refused else {
			panic!("{refused:?}");
		};
		// the words of the one of apple, which a terminal would have stopped at too
		let words = String::from_utf8_lossy(&outcome.errors);
		assert!(words.contains("Bad configuration option: futureoption"), "{words}");
		assert_eq!(fs::read(sandbox.ssh_config()).expect("readable"), own);
		assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
		assert_eq!(sandbox.signing().undoable(), Undoable::default());
		// an option of apple that the chosen one does not know is explained
		let sandbox = Sandbox::new();
		let key = sandbox.key_file("id_github");
		sandbox.choose_ssh("echo \"$HOME/.ssh/config: line 2: Bad configuration option: usekeychain\" >&2; exit 255");
		sandbox.writes_ssh_config(b"Host *\n  UseKeychain yes\n");
		let refused = sandbox.log_in("github.com", Some(&key));
		let config = sandbox.ssh_config().display().to_string();
		let expected = LoginFailure::OnlyAtApple { file: config };
		assert_eq!(refused.as_ref().err().and_then(GitError::login_failure), Some(&expected));
		assert_eq!(fs::read(sandbox.ssh_config()).expect("readable"), b"Host *\n  UseKeychain yes\n");
		// and a config that every openssh stops at says so in the words of openssh
		for broken in [&b"\xEF\xBB\xBFHost *\n  Port 5\n"[..], b"Port \"12\n"] {
			let sandbox = Sandbox::with_own_ssh();
			let key = sandbox.key_file("id_github");
			sandbox.writes_ssh_config(broken);
			let refused = sandbox.log_in("github.com", Some(&key));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			assert_eq!(fs::read(sandbox.ssh_config()).expect("readable"), broken);
			assert!(!sandbox.small("github.com", HostUse::LogsIn).exists());
		}
	}

	#[test]
	fn host_key_test_entry_about_a_host_is_no_entry_of_a_repository_and_none_with_a_host_that_is_no_name() {
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		sandbox.log_in("github.com", Some(&key)).expect("written");
		let signing = sandbox.signing();
		let journal = signing.journal();
		let id = journal.ids().expect("entries")[0];
		let file = sandbox.root().join(format!("support/gooey/undo/{id:020}.json"));
		let written = fs::read_to_string(&file).expect("readable");
		// an entry that came along with a repository must never write into my home
		let folder = sandbox.committed("brings an entry", &[("file", b"1\n")]);
		let planted = folder.join(".git/gooey/undo");
		fs::create_dir_all(&planted).expect("a folder");
		fs::write(planted.join(format!("{id:020}.json")), &written).expect("written");
		let small = sandbox.small("github.com", HostUse::LogsIn);
		let before = fs::read(&small).expect("readable");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::Journal(JournalError::Damaged)));
		assert_eq!(fs::read(&small).expect("readable"), before);
		// which of the two small files is meant is a word of its own, and an entry without it is none
		assert!(written.contains("\"used\":\"logs_in\""), "{written}");
		let planted = written.replace("\"used\":\"logs_in\"", "\"used\":true");
		fs::write(&file, planted).expect("written");
		assert_eq!(journal.read(id), Err(JournalError::Damaged));
		// and a host that would be a way out of the folder is no host
		assert!(written.contains("\"host\":\"github.com\""), "{written}");
		for host in ["../x", "*", "a/b", ""] {
			let planted = written.replace("\"host\":\"github.com\"", &format!("\"host\":\"{host}\""));
			fs::write(&file, planted).expect("written");
			assert_eq!(journal.read(id), Err(JournalError::Damaged), "{host}");
			let undone = smol::block_on(signing.undo(None));
			assert_eq!(undone, Err(GitError::Journal(JournalError::Damaged)));
		}
		assert_eq!(fs::read(&small).expect("readable"), before);
	}

	#[test]
	fn set_host_key_test_commit_on_a_host_is_signed_with_its_key_and_after_an_undo_with_the_usual_one() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.home().join(".ssh");
		let usual = sandbox.key(&keys, "id_usual", "ed25519", "usual");
		let host = sandbox.key(&keys, "id_host", "ed25519", "host");
		let signing = sandbox.signing();
		let signers = keys.join("allowed_signers");
		let setup = smol::block_on(signing.setup(&usual, &signers)).expect("a setup");
		smol::block_on(signing.set_up(&setup)).expect("written");
		let list = AllowedSigners::new(signers);
		for key in [&usual, &host] {
			list.add("me@example.invalid", &sandbox.key_text(key)).expect("added");
		}
		let folder = sandbox.committed("signed", &[("file", b"1\n")]);
		sandbox.set(&folder, "remote.origin.url", "git@github.com:me/signed.git");
		sandbox.sign_on("github.com", Some(SigningKey::from(&host))).expect("written");
		let listed = smol::block_on(signing.public_keys(&keys)).expect("keys");
		let fingerprint = |key: &Path| {
			let mut listed = listed.iter();
			let found = listed.find(|listed| listed.file == key).expect("listed");
			found.fingerprint.clone()
		};
		let repository = sandbox.open(&folder);
		let signed = || {
			let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let signed = smol::block_on(repository.signed_by(&head)).expect("checked");
			(signed.signature, signed.key)
		};
		sandbox.commit(&folder, "file", "2\n");
		assert_eq!(signed(), (Signature::Verified, fingerprint(&host)));
		smol::block_on(signing.undo(None)).expect("undone");
		sandbox.commit(&folder, "file", "3\n");
		assert_eq!(signed(), (Signature::Verified, fingerprint(&usual)));
	}

	#[test]
	fn host_keys_test_cell_says_what_the_programs_answer_and_never_what_the_app_wrote() {
		let sandbox = Sandbox::with_own_ssh();
		let (github, usual) = (sandbox.key_file("id_github"), sandbox.key_file("id_usual"));
		sandbox.configured_for_me("user.signingKey", &usual);
		sandbox.configured_for_me("gpg.format", "ssh");
		let signing = sandbox.signing();
		let hosts = || ["github.com", "tangled.org"].map(HostName::named).to_vec();
		let keys = || smol::block_on(signing.host_keys(hosts()));
		let row = |host: &str, login: HostLogin, signing: HostSigning| HostKeys {
			host: HostName::named(host),
			login: Ok(login),
			signing: Ok(signing),
		};
		let untouched = row("tangled.org", HostLogin::Any, HostSigning::Usual);
		assert_eq!(keys(), [row("github.com", HostLogin::Any, HostSigning::Usual), untouched.clone()]);
		sandbox.log_in("github.com", Some(&github)).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&github))).expect("written");
		let ours = (
			HostLogin::Key { file: github.with_extension(""), is_there: true },
			HostSigning::Key { key: SigningKey::from(&github), is_there: true },
		);
		assert_eq!(keys(), [row("github.com", ours.0.clone(), ours.1.clone()), untouched.clone()]);
		// a key file that went away is said, where openssh and git still name it
		fs::remove_file(&github).expect("removed");
		fs::remove_file(github.with_extension("")).expect("removed");
		let gone = (
			HostLogin::Key { file: github.with_extension(""), is_there: false },
			HostSigning::Key { key: SigningKey::from(&github), is_there: false },
		);
		assert_eq!(keys()[0], row("github.com", gone.0, gone.1));
		sandbox.key_file("id_github");
		// the lines taken out of my config by hand: the small file is there and does nothing
		let config = fs::read_to_string(sandbox.ssh_config()).expect("readable");
		sandbox.writes_ssh_config(config.replace(&sandbox.lines(), "").as_bytes());
		assert_eq!(keys()[0].login, Ok(HostLogin::Idle));
		sandbox.writes_ssh_config(config.as_bytes());
		assert_eq!(keys()[0].login, Ok(ours.0.clone()));
		// a line of my own beside the key of the app, which openssh would try too
		sandbox.writes_ssh_config(format!("{config}Host github.com\n IdentityFile /k/own\n").as_bytes());
		let private = String::from(github.with_extension("").to_str().expect("text"));
		assert_eq!(
			keys()[0].login,
			Ok(HostLogin::Own { keys: vec![private.clone(), String::from("/k/own")], ours: vec![private] })
		);
		// a condition of my own behind the lead, which wins over the small file
		let work = sandbox.home().join(".gitconfig-work");
		fs::write(&work, "[user]\n\tsigningKey = /k/work.pub\n").expect("written");
		let mine = sandbox.home().join(".gitconfig");
		let before = fs::read_to_string(&mine).expect("readable");
		let own =
			format!("{before}[includeIf \"hasconfig:remote.*.url:git@github.com:*/**\"]\n\tpath = {}\n", work.display());
		fs::write(&mine, own).expect("written");
		let Ok(HostSigning::Other(committer, origin)) = &keys()[0].signing else {
			panic!("{:?}", keys()[0].signing);
		};
		assert_eq!(committer.signs_with(), Some(SignsWith::SshFile(Path::new("/k/work.pub"))));
		assert_eq!(origin, &Some(Origin::Beneath(work.clone())));
		// and one that only says another format, with the key of the host
		fs::write(&work, "[gpg]\n\tformat = x509\n").expect("written");
		let Ok(HostSigning::Other(committer, origin)) = &keys()[0].signing else {
			panic!("{:?}", keys()[0].signing);
		};
		let named = github.to_str().expect("text").as_bytes();
		assert_eq!(committer.signs_with(), Some(SignsWith::X509(Some(named))));
		assert_eq!(origin, &Some(Origin::Beneath(work)));
		assert_eq!(keys()[1], untouched);
	}

	#[test]
	fn hosts_test_hosts_that_git_knows_come_in_its_order_and_the_others_by_name() {
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id");
		let hosts = || smol::block_on(sandbox.signing().hosts()).expect("hosts");
		assert_eq!(hosts(), []);
		for host in ["zeta.org", "alpha.org"] {
			sandbox.sign_on(host, Some(SigningKey::from(&key))).expect("written");
		}
		for host in ["mid.org", "beta.org", "zeta.org"] {
			sandbox.log_in(host, Some(&key)).expect("written");
		}
		let named = |hosts: &[&str]| hosts.iter().map(|host| HostName::named(host)).collect::<Vec<_>>();
		assert_eq!(hosts(), named(&["zeta.org", "alpha.org", "beta.org", "mid.org"]));
		// a host without any key has no row, and what is no file of a host is passed over
		sandbox.sign_on("alpha.org", None).expect("removed");
		fs::write(sandbox.home().join(".ssh/gooey/notes.txt"), "").expect("written");
		fs::write(sandbox.home().join(".ssh/gooey/UPPER.org.conf"), "").expect("written");
		fs::write(sandbox.home().join(".config/git/gooey/a b.conf"), "").expect("written");
		assert_eq!(hosts(), named(&["zeta.org", "beta.org", "mid.org"]));
		// it keeps its place for when it gets a key again
		sandbox.sign_on("alpha.org", Some(SigningKey::from(&key))).expect("written");
		assert_eq!(hosts(), named(&["zeta.org", "alpha.org", "beta.org", "mid.org"]));
	}

	#[test]
	fn host_change_test_sheet_is_told_what_my_own_files_get_once_and_what_else_holds() {
		let sandbox = Sandbox::with_own_ssh();
		let signing = sandbox.signing();
		let (key, other) = (sandbox.key_file("id_github"), sandbox.key_file("id_other"));
		let host = HostName::named("github.com");
		let shown = |key: HostKey| smol::block_on(signing.host_change(&host, key)).expect("shown");
		let login = |key: &Path| HostKey::LogsIn(Some(LoginKey::beside(key).expect("a key")));
		let first = shown(login(&key));
		assert_eq!(first.title(), "Log in to github.com with id_github");
		assert_eq!(first.leads, Some((sandbox.ssh_config(), sandbox.lines())));
		assert_eq!(first.file(), sandbox.small("github.com", HostUse::LogsIn));
		smol::block_on(signing.set_host_key(&first)).expect("written");
		let second = shown(login(&other));
		assert_eq!(second.leads, None);
		// the key that the host has already changes nothing, and leaves nothing to undo
		let same = shown(login(&key));
		assert_eq!(smol::block_on(signing.set_host_key(&same)), Ok(Done::Quietly));
		assert_eq!(signing.undoable().entries.len(), 1);
		let default = shown(HostKey::LogsIn(None));
		assert_eq!(default.title(), "Log in to github.com with any key");
		assert_eq!(default.leads, None);
		// what was shown is what is written, or nothing is
		smol::block_on(signing.set_host_key(&second)).expect("written");
		assert_eq!(smol::block_on(signing.set_host_key(&default)), Err(GitError::SettingsChangedSince));
		assert!(sandbox.small("github.com", HostUse::LogsIn).exists());
		// signing, where gpg is the usual key and nothing is signed by itself yet
		sandbox.configured_for_me("user.signingKey", GpgKey::FINGERPRINT);
		let signs = shown(HostKey::Signs(Some(SigningKey::from(&key))));
		assert_eq!(signs.title(), "Sign for github.com with id_github");
		let lead = "[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n";
		let mine = sandbox.home().join(".gitconfig");
		assert_eq!(signs.leads, Some((mine.clone(), String::from(lead))));
		assert_eq!((signs.leaves_gpg, signs.signs_nothing, signs.has_conditions), (true, true, false));
		let gpg = shown(HostKey::Signs(Some(Sandbox::gpg_key())));
		assert_eq!(gpg.title(), "Sign for github.com with E8E8E8E8");
		assert!(!gpg.leaves_gpg);
		smol::block_on(signing.set_host_key(&signs)).expect("written");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let work = "[includeIf \"gitdir:~/work/\"]\n\tpath = ~/.gitconfig-work\n";
		let before = fs::read_to_string(&mine).expect("readable");
		fs::write(&mine, format!("{work}{before}")).expect("written");
		let again = shown(HostKey::Signs(Some(SigningKey::from(&other))));
		assert_eq!((again.leads.clone(), again.signs_nothing, again.has_conditions), (None, false, true));
		let default = shown(HostKey::Signs(None));
		assert_eq!(default.title(), "Sign for github.com with your usual key");
		assert_eq!((default.leaves_gpg, default.signs_nothing, default.has_conditions), (false, false, false));
	}

	#[test]
	fn set_host_key_test_every_file_that_is_read_or_written_lies_in_the_home_of_the_runner() {
		let sandbox = Sandbox::with_own_ssh();
		sandbox.writes_ssh_config(b"Host x.org\n Port 5\n");
		let key = sandbox.key_file("id_github");
		let outside = || {
			let mut names = Sandbox::names_in(sandbox.root());
			names.retain(|name| !["home", "log", "support", "openssh", "chosen"].iter().any(|own| name == own));
			names
		};
		let before = outside();
		sandbox.log_in("github.com", Some(&key)).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&key))).expect("written");
		let signing = sandbox.signing();
		smol::block_on(signing.host_keys(vec![HostName::named("github.com")]));
		smol::block_on(signing.hosts()).expect("hosts");
		sandbox.log_in("github.com", None).expect("removed");
		for _ in 0..3 {
			smol::block_on(signing.undo(None)).expect("undone");
		}
		assert_eq!(outside(), before);
		let home = sandbox.home().display().to_string();
		let mut asked = 0;
		for entry in sandbox.entries() {
			let words = entry.command.split(' ').collect::<Vec<_>>();
			for (place, word) in words.iter().enumerate() {
				if ["-F", "--file"].contains(word) {
					let file = words[place + 1].trim_matches('\'');
					// what comes from the app itself, with the config of the sandbox in it, is no file of the disk
					assert!(file.starts_with(&home) || ["/dev/null", "/dev/stdin"].contains(&file), "{}", entry.command);
					asked += 1;
				}
			}
			// what git and openssh are asked about my own settings names no file, and they find it by the home
			// that the runner gives them, which the stand-in hands to openssh as a file
			assert!(!entry.command.contains("/Users/"), "{}", entry.command);
		}
		assert!(asked > 10, "{asked}");
	}

	#[test]
	fn undo_test_small_file_with_a_second_key_written_by_hand_never_blocks_what_was_done_before() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = ["id_tangled", "id_first", "id_second"].map(|name| sandbox.key_file(name));
		sandbox.log_in("tangled.org", Some(&keys[0])).expect("written");
		sandbox.log_in("github.com", Some(&keys[1])).expect("written");
		let small = sandbox.small("github.com", HostUse::LogsIn);
		let one = fs::read_to_string(&small).expect("readable");
		let by_hand = one.replace("\tIdentitiesOnly", "\tIdentityFile /k/second\n\tIdentitiesOnly");
		fs::write(&small, &by_hand).expect("written");
		// the app writes over what i wrote there, so its undo is all that is left of that
		sandbox.log_in("github.com", Some(&keys[2])).expect("written");
		let signing = sandbox.signing();
		let undo = || smol::block_on(signing.undo(None));
		let first = undo();
		// whether it comes back or is refused for good, the entries before it can still be undone
		let title = |title: &str| Ok(Done::Undone(String::from(title)));
		let next = (0..3).map(|_| undo()).collect::<Vec<_>>();
		assert!(next.contains(&title("Log in to tangled.org with id_tangled")), "{first:?}, then {next:?}");
	}

	#[test]
	fn put_host_key_back_test_lines_that_i_wrote_by_hand_come_back_to_the_byte() {
		let sandbox = Sandbox::with_own_ssh();
		let (first, second) = (sandbox.key_file("id_first"), sandbox.key_file("id_second"));
		sandbox.log_in("github.com", Some(&first)).expect("written");
		let small = sandbox.small("github.com", HostUse::LogsIn);
		let one = fs::read_to_string(&small).expect("readable");
		let signing = sandbox.signing();
		// a second key beside the one of the app, and a key beside which openssh may try others
		for by_hand in [
			one.replace("\tIdentitiesOnly", "\tIdentityFile /k/second\n\tIdentitiesOnly"),
			one.replace("\tIdentitiesOnly yes\n", ""),
		] {
			assert_ne!(by_hand, one);
			fs::write(&small, &by_hand).expect("written");
			let before = sandbox.ssh_says("github.com");
			sandbox.log_in("github.com", Some(&second)).expect("written");
			assert_ne!(sandbox.ssh_says("github.com"), before);
			assert_eq!(
				smol::block_on(signing.undo(None)),
				Ok(Done::Undone(String::from("Log in to github.com with id_second")))
			);
			assert_eq!(fs::read_to_string(&small).expect("readable"), by_hand);
			assert_eq!(sandbox.ssh_says("github.com"), before);
			assert_eq!(Sandbox::mode(&small), 0o600);
		}
	}

	#[test]
	fn set_host_key_test_include_that_i_moved_into_a_block_of_mine_is_never_taken_for_the_way() {
		let sandbox = Sandbox::with_own_ssh();
		let include = sandbox.files().include().expect("a line");
		// the very line is there, and openssh reads it for another host alone
		sandbox.writes_ssh_config(format!("Host x.org\n Port 5\n{include}\n").as_bytes());
		let key = sandbox.key_file("id_github");
		let done = sandbox.log_in("github.com", Some(&key));
		let private = String::from(key.with_extension("").to_str().expect("text"));
		let used = sandbox.logs_in_with("github.com").files == [private];
		assert!(used || done.is_err(), "{done:?}, and openssh logs in with {:?}", sandbox.logs_in_with("github.com"));
	}

	#[test]
	fn host_keys_test_key_beside_which_openssh_tries_others_is_not_shown_as_the_only_one() {
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		sandbox.log_in("github.com", Some(&key)).expect("written");
		let led = fs::read_to_string(sandbox.ssh_config()).expect("readable");
		// openssh takes the first word that it finds, and offers every key of the agent then
		sandbox.writes_ssh_config(format!("Host *\n  IdentitiesOnly no\n\n{led}").as_bytes());
		assert!(!sandbox.logs_in_with("github.com").only);
		let host = HostName::named("github.com");
		let row = smol::block_on(sandbox.signing().host_keys(vec![host])).remove(0);
		assert!(!matches!(row.login, Ok(HostLogin::Key { .. })), "{:?}", row.login);
	}

	#[test]
	fn names_no_key_test_line_of_mine_that_has_openssh_try_other_keys_refuses_the_key_and_is_named() {
		let sandbox = Sandbox::with_own_ssh();
		let (key, other) = (sandbox.key_file("id_github"), sandbox.key_file("id_other"));
		// the lines of the app are there since another host got its key
		sandbox.log_in("tangled.org", Some(&other)).expect("written");
		let led = fs::read_to_string(sandbox.ssh_config()).expect("readable");
		let own = format!("# mine\nHost *\n  identitiesonly=no\n\n{led}");
		sandbox.writes_ssh_config(own.as_bytes());
		let untouched = || {
			assert_eq!(fs::read_to_string(sandbox.ssh_config()).expect("readable"), own);
			assert_eq!(Sandbox::names_in(&sandbox.home().join(".ssh/gooey")), ["tangled.org.conf"]);
			assert_eq!(sandbox.signing().undoable().entries.len(), 1);
		};
		let refused = |host: &str| GitError::HostTriesOthers {
			host: HostName::named(host),
			file: sandbox.ssh_config(),
			line: Some(Box::new((3, String::from("identitiesonly=no")))),
		};
		assert_eq!(sandbox.log_in("github.com", Some(&key)), Err(refused("github.com")));
		untouched();
		// the host that has a key gets no other one either, which openssh would not use alone
		assert_eq!(sandbox.log_in("tangled.org", Some(&key)), Err(refused("tangled.org")));
		untouched();
		// and where i write the line while the sheet is open
		sandbox.writes_ssh_config(led.as_bytes());
		let signing = sandbox.signing();
		let host = HostName::named("github.com");
		let login = HostKey::LogsIn(Some(LoginKey::beside(&key).expect("a key")));
		let change = smol::block_on(signing.host_change(&host, login)).expect("shown");
		sandbox.writes_ssh_config(own.as_bytes());
		assert_eq!(smol::block_on(signing.set_host_key(&change)), Err(refused("github.com")));
		untouched();
		assert_eq!(
			refused("github.com").to_string(),
			format!(
				"Line 3 of {}, \u{201c}identitiesonly=no\u{201d}, lets SSH try other keys for github.com too, so nothing was written. Remove it or move it below Gooey's lines",
				sandbox.ssh_config().display()
			)
		);
		// in a file that mine reads above the lines of the app the line has no number
		let more = sandbox.home().join(".ssh/more");
		fs::write(&more, "Host *\n  IdentitiesOnly no\n").expect("written");
		let reads = format!("Include \"{}\"\n\n{led}", more.display());
		sandbox.writes_ssh_config(reads.as_bytes());
		let unnamed = GitError::HostTriesOthers { host: host.clone(), file: sandbox.ssh_config(), line: None };
		assert_eq!(sandbox.log_in("github.com", Some(&key)), Err(unnamed.clone()));
		assert_eq!(
			unnamed.to_string(),
			format!(
				"A file included above Gooey's lines in {} sets IdentitiesOnly to no for github.com, so SSH would try other keys too. Nothing was written",
				sandbox.ssh_config().display()
			)
		);
		// a line for another host, one that says yes, and one below the lines of the app, which loses against
		// the small file, refuse nothing
		let private = String::from(key.with_extension("").to_str().expect("text"));
		for mine in [
			format!("Host x.org\n  IdentitiesOnly no\n\n{led}"),
			format!("Host *\n  IdentitiesOnly yes\n\n{led}"),
			format!("{led}Host *\n  IdentitiesOnly no\n"),
		] {
			sandbox.writes_ssh_config(mine.as_bytes());
			let done = sandbox.log_in("github.com", Some(&key));
			assert!(matches!(done, Ok(Done::Configured(_))), "{mine}: {done:?}");
			let alone = Identities { files: vec![private.clone()], only: true };
			assert_eq!(sandbox.logs_in_with("github.com"), alone, "{mine}");
			sandbox.log_in("github.com", None).expect("removed");
		}
	}

	#[test]
	fn names_no_key_test_first_key_ever_goes_above_a_line_of_mine_that_has_openssh_try_others() {
		let sandbox = Sandbox::with_own_ssh();
		sandbox.writes_ssh_config(b"Host *\n  IdentitiesOnly no\n");
		let key = sandbox.key_file("id_github");
		let done = sandbox.log_in("github.com", Some(&key));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let alone = Identities { files: vec![String::from(key.with_extension("").to_str().expect("text"))], only: true };
		assert_eq!(sandbox.logs_in_with("github.com"), alone);
	}

	#[test]
	fn tries_no_others_test_line_for_another_host_is_never_named_in_place_of_the_one_that_decides() {
		let sandbox = Sandbox::with_own_ssh();
		let (key, other) = (sandbox.key_file("id_github"), sandbox.key_file("id_other"));
		sandbox.log_in("tangled.org", Some(&other)).expect("written");
		let led = fs::read_to_string(sandbox.ssh_config()).expect("readable");
		let refused = |line: Option<(usize, String)>| GitError::HostTriesOthers {
			host: HostName::named("github.com"),
			file: sandbox.ssh_config(),
			line: line.map(Box::new),
		};
		let innocent = "Host x.org\n  IdentitiesOnly no\n";
		// the block of another host stands first, and taking its line out would change nothing for github.com
		let own = format!("{innocent}Host *\n  IdentitiesOnly no\n\n{led}");
		sandbox.writes_ssh_config(own.as_bytes());
		assert_eq!(sandbox.log_in("github.com", Some(&key)), Err(refused(Some((4, String::from("IdentitiesOnly no"))))));
		// two lines that both count: the first one is what openssh reads
		let twice = format!("Host *\n  IdentitiesOnly no\nHost github.com\n  IdentitiesOnly no\n\n{led}");
		sandbox.writes_ssh_config(twice.as_bytes());
		assert_eq!(sandbox.log_in("github.com", Some(&key)), Err(refused(Some((2, String::from("IdentitiesOnly no"))))));
		// a file that mine reads says it for every host, and the line for another host has no part in it
		let more = sandbox.home().join(".ssh/more");
		fs::write(&more, "Host *\n  IdentitiesOnly no\n").expect("written");
		let own = format!("Include \"{}\"\n{innocent}\n{led}", more.display());
		sandbox.writes_ssh_config(own.as_bytes());
		assert_eq!(sandbox.log_in("github.com", Some(&key)), Err(refused(None)));
		assert_eq!(fs::read_to_string(sandbox.ssh_config()).expect("readable"), own);
		assert_eq!(Sandbox::names_in(&sandbox.home().join(".ssh/gooey")), ["tangled.org.conf"]);
	}

	#[test]
	fn tries_no_others_test_keyword_between_quotes_is_named_with_its_line() {
		let sandbox = Sandbox::with_own_ssh();
		let (key, other) = (sandbox.key_file("id_github"), sandbox.key_file("id_other"));
		sandbox.log_in("tangled.org", Some(&other)).expect("written");
		let led = fs::read_to_string(sandbox.ssh_config()).expect("readable");
		// openssh reads a keyword between quotes as it reads a value between them
		let own = format!("Host *\n  \"IdentitiesOnly\" no\n\n{led}");
		sandbox.writes_ssh_config(own.as_bytes());
		let refused = GitError::HostTriesOthers {
			host: HostName::named("github.com"),
			file: sandbox.ssh_config(),
			line: Some(Box::new((2, String::from("\"IdentitiesOnly\" no")))),
		};
		assert_eq!(sandbox.log_in("github.com", Some(&key)), Err(refused));
	}

	#[test]
	fn host_keys_test_small_file_that_does_not_count_is_told_apart_and_the_default_takes_it_away() {
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		sandbox.log_in("github.com", Some(&key)).expect("written");
		sandbox.sign_on("github.com", Some(SigningKey::from(&key))).expect("written");
		// the lines of the app taken out of both of my files by hand
		let config = fs::read_to_string(sandbox.ssh_config()).expect("readable");
		sandbox.writes_ssh_config(config.replace(&sandbox.lines(), "").as_bytes());
		let mine = sandbox.home().join(".gitconfig");
		let led = fs::read_to_string(&mine).expect("readable");
		fs::write(&mine, led.replace(HostFiles::SECTION, "")).expect("written");
		let signing = sandbox.signing();
		let row = || {
			let host = HostName::named("github.com");
			smol::block_on(signing.host_keys(vec![host])).remove(0)
		};
		assert_eq!((row().login, row().signing), (Ok(HostLogin::Idle), Ok(HostSigning::Idle)));
		for used in [HostUse::LogsIn, HostUse::Signs] {
			let small = sandbox.small("github.com", used);
			assert!(small.exists());
			let done = match used {
				HostUse::LogsIn => sandbox.log_in("github.com", None),
				HostUse::Signs => sandbox.sign_on("github.com", None),
			};
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert!(!small.exists());
		}
		assert_eq!((row().login, row().signing), (Ok(HostLogin::Any), Ok(HostSigning::Usual)));
	}

	#[test]
	fn lead_last_test_section_that_git_keeps_in_its_place_is_said_and_never_taken_for_moved() {
		let sandbox = Sandbox::new();
		let (first, second) = (sandbox.key_file("id_first"), sandbox.key_file("id_second"));
		sandbox.sign_on("github.com", Some(SigningKey::from(&first))).expect("written");
		// a comment of mine keeps the section where it is, and a terminal put my usual key behind it
		let config = sandbox.home().join(".gitconfig");
		let led = fs::read_to_string(&config).expect("readable");
		let kept = led.replace("\tpath = ", "\t# mine\n\tpath = ");
		assert_ne!(kept, led);
		let usual = "[user]\n\tsigningKey = /k/usual.pub\n[gpg]\n\tformat = ssh\n";
		fs::write(&config, format!("{kept}{usual}")).expect("written");
		let refused = sandbox.sign_on("tangled.org", Some(SigningKey::from(&second)));
		assert_eq!(refused, Err(GitError::LeadNotLast));
		// the usual key still signs everywhere, and the host got no key that would not count
		let by_usual = (String::from("/k/usual.pub"), String::from("ssh"));
		assert_eq!(sandbox.signs_with(&["git@github.com:o/r"]), by_usual);
		assert_eq!(sandbox.signs_with(&["git@tangled.org:o/r"]), by_usual);
		assert!(!sandbox.small("tangled.org", HostUse::Signs).exists());
		assert_eq!(
			GitError::LeadNotLast.to_string(),
			"Git couldn't move [includeIf \"hasconfig:remote.*.url:**\"] to the end of your Git config, so a signing key or format below it overrides every host's key. Move that section to the end of the file yourself"
		);
		// once the section stands at the end, the same pick goes through
		fs::write(&config, format!("{usual}{kept}")).expect("written");
		let done = sandbox.sign_on("tangled.org", Some(SigningKey::from(&second)));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let second = String::from(second.to_str().expect("text"));
		assert_eq!(sandbox.signs_with(&["git@tangled.org:o/r"]), (second, String::from("ssh")));
	}

	#[test]
	fn write_test_usual_key_behind_a_section_that_git_keeps_in_its_place_is_written_and_can_be_undone() {
		let sandbox = Sandbox::new();
		let (host, usual) = (sandbox.key_file("id_host"), sandbox.key_file("id_usual"));
		let text = |key: &Path| String::from(key.to_str().expect("text"));
		sandbox.sign_on("github.com", Some(SigningKey::from(&host))).expect("written");
		// a comment of mine keeps the section where it is, and a terminal put a key and a format behind it
		let config = sandbox.home().join(".gitconfig");
		let led = fs::read_to_string(&config).expect("readable");
		let kept = led.replace("\tpath = ", "\t# mine\n\tpath = ");
		assert_ne!(kept, led);
		let before = format!("{kept}[user]\n\tsigningKey = /k/old.pub\n[gpg]\n\tformat = ssh\n");
		fs::write(&config, &before).expect("written");
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.setup(&usual, Path::new("/signers")));
		let set_up = smol::block_on(signing.set_up(&setup.expect("a setup")));
		// the usual key is written, and it signs for the host too, which is what the words say
		assert_eq!(set_up, Err(GitError::LeadNotLast));
		let signs = |host: &str| sandbox.signs_with(&[&format!("git@{host}:o/r")]);
		let by_usual = (text(&usual), String::from("ssh"));
		assert_eq!(signs("other.net"), by_usual);
		assert_eq!(signs("github.com"), by_usual);
		let entries = signing.undoable().entries;
		assert_eq!(entries.len(), 2);
		// the undo puts the old key back, says the same, and is kept, so that the second try takes the rest away
		let by_old = (String::from("/k/old.pub"), String::from("ssh"));
		assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::LeadNotLast));
		assert_eq!(signs("other.net"), by_old);
		assert_eq!(signing.undoable().entries, entries);
		let undone = String::from("Set up signing");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(undone)));
		// every line of mine is there again, and the one that git took out and put back stands below my comment
		let path = "\tpath = ~/.config/git/gooey.conf\n";
		let moved = before.replace(&format!("\t# mine\n{path}"), &format!("{path}\t# mine\n"));
		assert_ne!(moved, before);
		assert_eq!(fs::read_to_string(&config).expect("readable"), moved);
		assert_eq!(signing.undoable().entries, entries[1..]);
	}

	#[test]
	fn host_change_test_sheet_for_one_host_shows_the_lines_that_move_and_give_another_host_its_key() {
		let sandbox = Sandbox::with_own_ssh();
		let (first, second) = (sandbox.key_file("id_first"), sandbox.key_file("id_second"));
		sandbox.sign_on("github.com", Some(SigningKey::from(&first))).expect("written");
		// a terminal on a new mac puts the usual key behind the lead, and it signs everywhere from then on
		let config = sandbox.home().join(".gitconfig");
		let led = fs::read_to_string(&config).expect("readable");
		let usual = "[user]\n\tsigningKey = /k/usual.pub\n[gpg]\n\tformat = ssh\n";
		fs::write(&config, format!("{led}{usual}")).expect("written");
		let signs = || sandbox.signs_with(&["git@github.com:o/r"]);
		let before = (fs::read(&config).expect("readable"), signs());
		let signing = sandbox.signing();
		let key = HostKey::Signs(Some(SigningKey::from(&second)));
		let change = smol::block_on(signing.host_change(&HostName::named("tangled.org"), key));
		let change = change.expect("shown");
		smol::block_on(signing.set_host_key(&change)).expect("written");
		let after = (fs::read(&config).expect("readable"), signs());
		assert!(
			change.leads.is_some() || after == before,
			"the sheet named no change of my config, and github.com went from {:?} to {:?}",
			before.1,
			after.1
		);
	}

	#[test]
	fn set_host_key_test_entry_about_a_host_is_kept_for_as_long_as_i_chose_and_no_longer() {
		let sandbox = Sandbox::new();
		let (first, second) = (sandbox.key_file("id_first"), sandbox.key_file("id_second"));
		let day = Duration::from_secs(24 * 60 * 60);
		sandbox.runner().keep_undo_for(day * 30);
		let chosen = sandbox.sign_on("github.com", Some(SigningKey::from(&first)));
		let Ok(Done::Configured(young)) = chosen else {
			panic!("{chosen:?}");
		};
		// the same entry, as if the key had been chosen twenty days ago
		let undo = sandbox.root().join("support/gooey/undo");
		let old = young - 20 * 24 * 60 * 60 * 1_000_000;
		let [from, to] = [young, old].map(|id| undo.join(format!("{id:020}.json")));
		let json = fs::read(&from).expect("readable");
		let mut json = serde_json::from_slice::<serde_json::Value>(&json).expect("json");
		json["id"] = serde_json::Value::from(old);
		fs::write(&to, serde_json::to_vec(&json).expect("json")).expect("written");
		fs::remove_file(&from).expect("removed");
		// within the thirty days that i chose it can still be undone, which the two weeks of a start would not allow
		let signing = sandbox.signing();
		assert_eq!(signing.undoable().entries, [old]);
		// and the next change of a host, which lets go of what is too old, keeps it
		let next = sandbox.sign_on("tangled.org", Some(SigningKey::from(&second)));
		let Ok(Done::Configured(next)) = next else {
			panic!("{next:?}");
		};
		assert_eq!(signing.undoable().entries, [next, old]);
		assert!(to.exists());
		// with two weeks chosen it is too old at once, and the change after that lets go of it
		sandbox.runner().keep_undo_for(day * 14);
		assert_eq!(signing.undoable().entries, [next]);
		sandbox.sign_on("tangled.org", None).expect("written");
		assert!(!to.exists());
		// the key that the old entry would have taken away is still the one of its host
		let first = String::from(first.to_str().expect("text"));
		assert_eq!(sandbox.signs_with(&["git@github.com:o/r"]), (first, String::from("ssh")));
	}

	#[test]
	fn lead_last_test_refused_pick_never_takes_the_key_from_a_host_whose_second_lead_counted() {
		let sandbox = Sandbox::new();
		let (first, second) = (sandbox.key_file("id_first"), sandbox.key_file("id_second"));
		sandbox.sign_on("github.com", Some(SigningKey::from(&first))).expect("written");
		// the section twice, an old one with a comment of mine and the one at the end, which is the one that counts
		let config = sandbox.home().join(".gitconfig");
		let led = fs::read_to_string(&config).expect("readable");
		let old = HostFiles::SECTION.replace("\tpath", "\t# mine\n\tpath");
		let usual = "[user]\n\tsigningKey = /k/usual.pub\n[gpg]\n\tformat = ssh\n";
		fs::write(&config, format!("{old}{usual}{led}")).expect("written");
		let signs = || sandbox.signs_with(&["git@github.com:o/r"]);
		let by_host = (String::from(first.to_str().expect("text")), String::from("ssh"));
		assert_eq!(signs(), by_host);
		let done = sandbox.sign_on("tangled.org", Some(SigningKey::from(&second)));
		assert_eq!(signs(), by_host, "{done:?}");
	}
}
