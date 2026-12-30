use {
	super::{
		ActiveIdentity, Field, GitError, GpgKey, HostName, Login, PublicKey, Repository, Setting, Signing, SigningKey,
		Unreadable,
		signing::{ConfigFile, Wanted},
	},
	crate::command::{Effect, Invocation, Runner},
	smol::future,
	std::{
		ffi::OsStr,
		fs,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// the file that a value which counts is from
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
	/// the config of the repository, which the app writes for one repository
	Repository,
	/// the config in my home, which the app writes for all of them
	MyOwn,
	/// one that the app never writes and that can win over what it writes for one repository: a file that the config of
	/// the repository includes, or the config of one working tree
	Another(PathBuf),
	/// one that the app never writes and that is read before every config of a repository: a file that my own config
	/// includes, the second config in my home, or the one of this mac
	Beneath(PathBuf),
	/// the small file that the app writes for the key of a host, which my own config reads for every repository
	/// with a remote there
	Host(HostName),
}

/// what git signs with, where the settings name a key or say that something is signed
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignsWith<'committer> {
	/// the file of a key of openssh
	SshFile(&'committer Path),
	/// a key of openssh that stands in the settings itself, whose private half the agent has
	SshKey(&'committer [u8]),
	/// a key of openssh that a command of the settings names whenever git signs
	SshFromCommand,
	/// openssh without a key, which git refuses
	SshWithoutKey,
	/// a key of gpg, which without a name is the one for the name and email of the commit
	Gpg(Option<&'committer [u8]>),
	/// a certificate, which is found as a key of gpg is
	X509(Option<&'committer [u8]>),
}

impl SignsWith<'_> {
	/// whether this is the key, which the settings can name by either of its two files or hold as text
	pub fn is(&self, key: &PublicKey) -> bool {
		match self {
			Self::SshFile(file) => *file == key.file || *file == key.file.with_extension(""),
			Self::SshKey(text) => key.text.is_in(text),
			_ => false,
		}
	}

	/// the key as a host or an identity holds it, and none for what is no file of openssh and no named key of gpg
	pub fn key(&self) -> Option<SigningKey> {
		match self {
			Self::SshFile(file) => Some(SigningKey::from(file)),
			Self::Gpg(Some(key)) => Some(SigningKey::Gpg { gpg: String::from_utf8_lossy(key).into_owned() }),
			_ => None,
		}
	}
}

/// under which name the next commit is made and what signs it, each with the file that says so
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committer {
	pub identity: ActiveIdentity,
	/// the last value of each setting, which is the one that git uses
	decided: Vec<(Wanted, Origin)>,
	/// what the repository says about logging in to a host, and nothing for a place that is none
	pub login: Login,
}

impl Committer {
	const SETTINGS: [Setting; 7] = [
		Setting::Name,
		Setting::Email,
		Setting::Format,
		Setting::SigningKey,
		Setting::KeyCommand,
		Setting::SignCommits,
		Setting::SignTags,
	];
	const ASKED: [&'static str; 5] = ["config", "--show-scope", "--show-origin", "--null", "--get-regexp"];
	/// a remote that no repository has, to ask what holds where one has a remote on a host
	const REMOTE: &'static str = "remote.gooey.url";

	pub fn origin(&self, setting: Setting) -> Option<&Origin> {
		self.decided(setting).map(|(_, origin)| origin)
	}

	/// the value of a setting that git uses, with the file it is from
	pub(super) fn decided(&self, setting: Setting) -> Option<&(Wanted, Origin)> {
		let mut decided = self.decided.iter();
		decided.find(|((decided, _), _)| *decided == setting)
	}

	/// who commits and what signs by some settings alone, without the key as a name of a file, which a `~` in front
	/// of it needs
	fn of(decided: Vec<(Wanted, Origin)>) -> Self {
		let mut committer = Self { identity: ActiveIdentity::default(), decided, login: Login::Default };
		let value = |setting: Setting| {
			let decided = committer.decided(setting);
			decided.and_then(|((_, value), _)| value.clone())
		};
		committer.identity = ActiveIdentity {
			name: value(Setting::Name),
			email: value(Setting::Email),
			signing_key: value(Setting::SigningKey),
		};
		committer
	}

	/// whether one of the switches is on
	pub fn is_on(&self, switch: Setting) -> bool {
		let decided = self.decided(switch);
		// a switch without a value is a yes
		decided.is_some_and(|((_, value), _)| value.as_deref().is_none_or(Setting::is_yes))
	}

	/// what signs whenever git is told to sign, and nothing where no setting speaks of it
	pub fn signs_with(&self) -> Option<SignsWith<'_>> {
		let is_told = [Setting::SignCommits, Setting::SignTags].map(|switch| self.is_on(switch));
		let signs_with = self.would_sign_with();
		let is_named = self.identity.signing_key.is_some() || signs_with == SignsWith::SshFromCommand;
		(is_named || is_told.contains(&true)).then_some(signs_with)
	}

	/// what git takes as soon as it is told to sign
	pub(super) fn would_sign_with(&self) -> SignsWith<'_> {
		let format = self.decided(Setting::Format);
		let format = format.and_then(|((_, value), _)| value.as_deref());
		let key = self.identity.signing_key.as_deref();
		match (format, key) {
			(Some(b"x509"), key) => SignsWith::X509(key),
			(Some(b"ssh"), None) if self.origin(Setting::KeyCommand).is_some() => SignsWith::SshFromCommand,
			(Some(b"ssh"), None) => SignsWith::SshWithoutKey,
			// git reads a value that starts like a key as the key and any other one as the name of a file
			(Some(b"ssh"), Some(key)) if key.starts_with(b"key::") || key.starts_with(b"ssh-") => {
				SignsWith::SshKey(key.strip_prefix(b"key::").unwrap_or(key))
			}
			(Some(b"ssh"), Some(key)) => SignsWith::SshFile(Path::new(OsStr::from_bytes(key))),
			// git signs with gpg where nothing says otherwise
			(_, key) => SignsWith::Gpg(key),
		}
	}

	/// which of some keys of gpg signs once git is told to, where git leaves it to gpg to find the one that is meant
	pub fn gpg_key<'keys>(&self, keys: &'keys [GpgKey]) -> Option<&'keys GpgKey> {
		let SignsWith::Gpg(named) = self.would_sign_with() else {
			return None;
		};
		let person = || {
			let (name, email) = (self.identity.name.as_ref()?, self.identity.email.as_ref()?);
			Some([name, &b" <"[..], email, b">"].concat())
		};
		let named = named.map_or_else(person, |named| Some(named.to_vec()))?;
		keys.iter().find(|key| key.is_named(&named))
	}

	/// the file of the key that signs, and nothing where no file of openssh does
	pub fn signing_key(&self) -> Option<&Path> {
		match self.signs_with()? {
			SignsWith::SshFile(file) => Some(file),
			_ => None,
		}
	}

	/// whether git signs with gpg, asked without the name and the email, which no setup needs to know
	pub(super) async fn signs_with_gpg(runner: &Runner, folder: &Path, apart: &[&'static str]) -> Result<bool, GitError> {
		let decided = Self::read(runner, folder, apart, None, &Setting::OF_A_KEY, None).await?;
		let now = Self::of(decided);
		Ok(matches!(now.signs_with(), Some(SignsWith::Gpg(_))))
	}

	async fn read(
		runner: &Runner,
		folder: &Path,
		apart: &[&'static str],
		config: Option<PathBuf>,
		settings: &[Setting],
		host: Option<&HostName>,
	) -> Result<Vec<(Wanted, Origin)>, GitError> {
		let asked =
			Invocation::git(Effect::Reads, folder, &[apart, &Self::ASKED].concat()).operand(Setting::pattern(settings))?;
		// git needs no repository to read what my own config says for one with a remote on a host, and the short
		// form of the address is the one that conditions of my own would most likely name
		let asked = match host {
			Some(host) => asked.setting(Self::REMOTE, format!("git@{host}:a/b")),
			None => asked,
		};
		let listed = Repository::answer(runner, asked).await?.unwrap_or_default();
		let words = listed.split(|byte| *byte == 0).collect::<Vec<_>>();
		let (entries, _) = words.as_chunks::<3>();
		let mine = runner.home().map(ConfigFile::of_home);
		let origin = |scope: &[u8], file: &[u8]| {
			let named = PathBuf::from(OsStr::from_bytes(file.strip_prefix(b"file:").unwrap_or(file)));
			// git names the config of a repository from the folder that it runs in
			let whole = folder.join(&named);
			let real = fs::canonicalize(&whole).ok();
			let is = |file: &Option<PathBuf>| {
				let file = file.as_ref().and_then(|file| fs::canonicalize(file).ok());
				real.is_some() && real == file
			};
			// an included file counts where the config that includes it does
			let host = || Origin::of_host(runner, real.as_deref()?);
			match scope {
				b"local" | b"worktree" if is(&config) => Origin::Repository,
				b"local" | b"worktree" => Origin::Another(whole),
				_ if is(&mine) => Origin::MyOwn,
				_ => host().map_or(Origin::Beneath(whole), Origin::Host),
			}
		};
		let mut decided = Vec::<(Wanted, Origin)>::new();
		for [scope, file, entry] in entries {
			let (name, value) = match Field::split_once(entry, b"\n") {
				Some((name, value)) => (name, Some(value.to_vec())),
				None => (*entry, None),
			};
			let mut settings = settings.iter().copied();
			let setting = settings.find(|setting| setting.listed().as_bytes() == name);
			let setting = setting.ok_or(GitError::Unreadable(Unreadable::Config))?;
			decided.retain(|((decided, _), _)| *decided != setting);
			decided.push(((setting, value), origin(scope, file)));
		}
		Ok(decided)
	}
}

impl Repository {
	/// under which name the next commit here is made, and what signs it
	pub async fn committer(&self) -> Result<Committer, GitError> {
		let config = Some(self.shared_directory().await?.join("config"));
		let read = Committer::read(&self.runner, &self.folder, &[], config, &Committer::SETTINGS, None);
		let ((identity, decided), login) = future::try_zip(future::try_zip(self.identity(), read), self.login()).await?;
		Ok(Committer { identity, decided, login })
	}
}

impl Signing {
	/// under which name a commit is made in every repository that says nothing of its own, and what signs it
	pub async fn committer(&self) -> Result<Committer, GitError> {
		let read = Committer::read(&self.runner, &self.folder, &Self::NO_REPOSITORY, None, &Committer::SETTINGS, None);
		let (identity, decided) = future::try_zip(self.identity(), read).await?;
		Ok(Committer { identity, decided, login: Login::Default })
	}

	/// what signs in a repository that has a remote on a host and says nothing of its own
	pub(super) async fn host_committer(&self, host: &HostName) -> Result<Committer, GitError> {
		let (apart, settings) = (&Self::NO_REPOSITORY, &Committer::SETTINGS);
		let decided = Committer::read(&self.runner, &self.folder, apart, None, settings, Some(host));
		Ok(Committer::of(decided.await?))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Committer, Origin, SignsWith},
		crate::{
			git::{Action, Identity, Repository, Setting},
			sandbox::Sandbox,
		},
		std::{fs, path::Path, sync::Arc},
	};

	impl Sandbox {
		fn committer_in(&self, folder: &Path) -> Committer {
			let open = Repository::open(folder, Arc::clone(self.runner()), &[]);
			let repository = smol::block_on(open).expect("opens");
			smol::block_on(repository.committer()).expect("a committer")
		}
	}

	#[test]
	fn origin_test_file_that_wins_is_named_also_where_the_app_wrote_another_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("here", &[("file", b"1\n")]);
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		let from = |folder: &Path, setting: Setting| {
			let committer = sandbox.committer_in(folder);
			committer.origin(setting).cloned()
		};
		assert_eq!(from(&folder, Setting::Name), Some(Origin::MyOwn));
		assert_eq!(from(&folder, Setting::SigningKey), None);
		let included = sandbox.root().join("included.inc");
		fs::write(&included, "[user]\n\temail = included@example.invalid\n").expect("written");
		sandbox.set(&folder, "include.path", &included);
		let work = Identity { name: String::from("Work"), email: String::from("work@example.invalid"), signing_key: None };
		let setup = smol::block_on(sandbox.open(&folder).identity_setup(Some(&work)));
		sandbox.apply(&folder, Action::Configure(setup.expect("a setup"))).expect("written");
		// the line that includes the other file stands behind what the pick wrote, so that file wins
		sandbox.git(&folder, &["config", "--unset", "include.path"]);
		sandbox.set(&folder, "include.path", &included);
		let committer = sandbox.committer_in(&folder);
		assert_eq!(committer.origin(Setting::Name), Some(&Origin::Repository));
		assert_eq!(committer.origin(Setting::Email), Some(&Origin::Another(included)));
		assert_eq!(committer.identity.email.as_deref(), Some(&b"included@example.invalid"[..]));
		// in a linked working tree the config of the repository is the one of the main one
		let linked = sandbox.linked_tree(&folder, "linked tree", "main~0");
		assert_eq!(from(&linked, Setting::Name), Some(Origin::Repository));
		sandbox.set(&folder, "extensions.worktreeConfig", "true");
		sandbox.git(&linked, &["config", "--worktree", "user.name", "Tree"]);
		assert!(matches!(from(&linked, Setting::Name), Some(Origin::Another(_))));
	}

	#[test]
	fn origin_test_second_config_of_my_home_is_my_own_only_where_git_writes_it() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing_by_my_home();
		let second = sandbox.root().join("home/.config/git/config");
		fs::create_dir_all(second.parent().expect("a folder")).expect("a folder");
		fs::write(&second, "[user]\n\tsigningKey = /k.pub\n").expect("written");
		let origin = || {
			let committer = smol::block_on(signing.committer()).expect("a committer");
			committer.origin(Setting::SigningKey).cloned()
		};
		assert_eq!(origin(), Some(Origin::MyOwn));
		// with the first one beside it git writes that one, and the second is read and never written
		fs::write(sandbox.root().join("home/.gitconfig"), "").expect("written");
		assert_eq!(origin(), Some(Origin::Beneath(second)));
	}

	#[test]
	fn is_on_test_every_way_that_git_writes_a_yes_and_a_no_means_the_same_here() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("switch");
		let config = folder.join(".git/config");
		let start = fs::read_to_string(&config).expect("readable");
		for line in [
			"gpgSign",
			"gpgSign = true",
			"gpgSign = YES",
			"gpgSign = on",
			"gpgSign = 1",
			"gpgSign = 2",
			"gpgSign =",
			"gpgSign = False",
			"gpgSign = no",
			"gpgSign = OFF",
			"gpgSign = 0",
			"gpgSign = true\n\tgpgSign = false",
		] {
			fs::write(&config, format!("{start}[commit]\n\t{line}\n")).expect("written");
			let git = sandbox.text(&folder, &["config", "--type=bool", "--get", "commit.gpgSign"]);
			let committer = sandbox.committer_in(&folder);
			assert_eq!(committer.is_on(Setting::SignCommits).to_string(), git, "{line:?}");
			assert!(!committer.is_on(Setting::SignTags), "{line:?}");
		}
	}

	#[test]
	fn signing_key_test_key_of_another_program_is_not_one_of_openssh() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("format");
		sandbox.set(&folder, "user.signingKey", "~/.ssh/id.pub");
		assert_eq!(sandbox.committer_in(&folder).signing_key(), None);
		sandbox.set(&folder, "gpg.format", "openpgp");
		assert_eq!(sandbox.committer_in(&folder).signing_key(), None);
		sandbox.set(&folder, "gpg.format", "ssh");
		assert_eq!(sandbox.committer_in(&folder).signing_key(), Some(sandbox.root().join("home/.ssh/id.pub").as_path()));
	}

	#[test]
	fn signs_with_test_each_thing_that_can_sign_is_told_apart_and_nothing_is_nothing() {
		for (config, expected) in [
			("", None),
			("[gpg]\n\tformat = ssh\n", None),
			("[commit]\n\tgpgSign = false\n", None),
			("[commit]\n\tgpgSign = true\n", Some(SignsWith::Gpg(None))),
			("[tag]\n\tgpgSign\n", Some(SignsWith::Gpg(None))),
			("[user]\n\tsigningKey = E8E8E8E8\n", Some(SignsWith::Gpg(Some(b"E8E8E8E8")))),
			("[user]\n\tsigningKey = /k\n[gpg]\n\tformat = openpgp\n", Some(SignsWith::Gpg(Some(b"/k")))),
			("[user]\n\tsigningKey = 0x1\n[gpg]\n\tformat = x509\n", Some(SignsWith::X509(Some(b"0x1")))),
			("[commit]\n\tgpgSign = true\n[gpg]\n\tformat = ssh\n", Some(SignsWith::SshWithoutKey)),
			(
				"[user]\n\tsigningKey = key::ssh-ed25519 AAAA me\n[gpg]\n\tformat = ssh\n",
				Some(SignsWith::SshKey(b"ssh-ed25519 AAAA me")),
			),
			(
				"[user]\n\tsigningKey = ssh-ed25519 AAAA\n[gpg]\n\tformat = ssh\n",
				Some(SignsWith::SshKey(b"ssh-ed25519 AAAA")),
			),
			("[user]\n\tsigningKey = /k.pub\n[gpg]\n\tformat = ssh\n", Some(SignsWith::SshFile(Path::new("/k.pub")))),
		] {
			let sandbox = Sandbox::new();
			// the second file of my own config says it, and the first one is there and silent
			let other = sandbox.root().join("home/also");
			fs::write(&other, config).expect("written");
			sandbox.configured_for_me("include.path", &other);
			let committer = smol::block_on(sandbox.signing().committer()).expect("a committer");
			assert_eq!(committer.signs_with(), expected, "{config}");
		}
	}

	#[test]
	fn signs_with_test_command_that_names_the_key_counts_for_openssh_alone_and_only_without_a_key() {
		let sandbox = Sandbox::new();
		let config = sandbox.root().join("home/.gitconfig");
		let command = "[gpg \"ssh\"]\n\tdefaultKeyCommand = /k/names\n";
		for (rest, expected) in [
			("", None),
			("[commit]\n\tgpgSign\n", Some(SignsWith::Gpg(None))),
			("[gpg]\n\tformat = ssh\n", Some(SignsWith::SshFromCommand)),
			("[gpg]\n\tformat = ssh\n[user]\n\tsigningKey = /k.pub\n", Some(SignsWith::SshFile(Path::new("/k.pub")))),
		] {
			fs::write(&config, format!("{command}{rest}")).expect("written");
			let committer = smol::block_on(sandbox.signing().committer()).expect("a committer");
			assert_eq!(committer.signs_with(), expected, "{rest}");
		}
	}

	#[test]
	fn origin_test_file_that_loses_against_the_repository_is_told_apart_from_one_that_can_win() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("beneath", &[("file", b"1\n")]);
		let included = sandbox.root().join("home/personal");
		fs::write(&included, "[user]\n\temail = personal@example.invalid\n").expect("written");
		sandbox.configured_for_me("include.path", &included);
		let from = || {
			let committer = sandbox.committer_in(&folder);
			committer.origin(Setting::Email).cloned()
		};
		assert_eq!(from(), Some(Origin::Beneath(included.clone())));
		// the same file is read later once the repository itself includes it
		sandbox.set(&folder, "include.path", &included);
		assert_eq!(from(), Some(Origin::Another(included)));
	}
}
