use {
	super::{
		Field, GitError, Repository, Setting, Setup, Signing, SigningKey, Unreadable,
		signing::{ConfigFile, Wanted},
	},
	crate::command::{Effect, Invocation, Runner},
	serde::{Deserialize, Serialize},
	std::path::Path,
};

/// a name and an email to commit under, as the app saves them
/// which one a repository uses, and which one is the default, is nowhere but in git's own settings
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
	pub name: String,
	pub email: String,
	/// the key that signs for this identity, where it has one of its own
	pub signing_key: Option<SigningKey>,
}

impl Identity {
	/// the settings that make git commit under this identity, and sign with its key where it has one
	fn settings(&self) -> Result<Vec<Wanted>, GitError> {
		// a zero byte would cut short the word that carries a value to git
		let is_cut = [&self.name, &self.email].iter().any(|text| text.contains('\0'));
		if is_cut {
			return Err(GitError::NotAnIdentity);
		}
		let mut settings = vec![
			(Setting::Name, Some(self.name.clone().into_bytes())),
			(Setting::Email, Some(self.email.clone().into_bytes())),
		];
		if let Some(key) = &self.signing_key {
			settings.extend(key.wanted()?);
		}
		Ok(settings)
	}
}

/// the name, the email and the key that git's settings give to the commits of one place: a repository, or
/// every repository that says nothing of its own
/// each is as the config files hold it, where a later file wins, and none where no file sets it, which leaves
/// git to guess a name and an email from the account of this mac, or to refuse the commit
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveIdentity {
	pub name: Option<Vec<u8>>,
	pub email: Option<Vec<u8>>,
	/// the key, where a `~` in front of the name of its file is written out as the folder it stands for
	pub signing_key: Option<Vec<u8>>,
}

impl ActiveIdentity {
	/// asks every config file that git reads in a folder at once, and only for these names, so that nothing
	/// else of my own config ends up in the activity log
	const ASKED: [&'static str; 4] =
		["config", "--null", "--get-regexp", r"^(user\.(name|email|signingkey)|(author|committer)\.(name|email))$"];

	/// asks for the key as the name of a file, which is how git reads it before it signs
	const KEY: [&'static str; 5] = ["config", "--null", "--type=path", "--get", "user.signingkey"];

	/// what git's settings say in a folder, where some words can stand in front that say which files count
	async fn read(runner: &Runner, folder: &Path, apart: &[&'static str]) -> Result<Self, GitError> {
		let asked = Invocation::git(Effect::Reads, folder, &[apart, &Self::ASKED].concat());
		let listed = Repository::answer(runner, asked).await?.unwrap_or_default();
		let mut active = Self::parse(&listed)?;
		let is_short = |key: &Vec<u8>| key.starts_with(b"~");
		// only git knows what a `~` in front stands for, and a saved identity has the name of the file in full
		if active.signing_key.as_ref().is_some_and(is_short) {
			let asked = Invocation::git(Effect::Reads, folder, &[apart, &Self::KEY].concat());
			let key = Repository::answer(runner, asked).await?.unwrap_or_default();
			let key = key.strip_suffix(b"\0");
			let key = key.ok_or(GitError::Unreadable(Unreadable::Config))?;
			active.signing_key = Some(key.to_vec());
		}
		Ok(active)
	}

	fn parse(listed: &[u8]) -> Result<Self, GitError> {
		let mut active = Self::default();
		let entries = listed.split(|byte| *byte == 0);
		for entry in entries.filter(|entry| !entry.is_empty()) {
			// git stops at one of these names without a value, so there is nothing that it would commit under
			let (name, value) = Field::split_once(entry, b"\n").ok_or(GitError::Unreadable(Unreadable::Config))?;
			let setting = match name {
				b"user.name" => &mut active.name,
				b"user.email" => &mut active.email,
				b"user.signingkey" => &mut active.signing_key,
				// git puts these in the place of the name and the email, each for one half of a commit
				b"author.name" | b"author.email" | b"committer.name" | b"committer.email" => {
					return Err(GitError::AuthorSetApart);
				}
				_ => return Err(GitError::Unreadable(Unreadable::Config)),
			};
			// git lists the files in the order it reads them, and what it reads last is what it uses
			*setting = Some(value.to_vec());
		}
		Ok(active)
	}

	/// the saved identity that git commits under here, and none where its settings say what no saved one says
	/// an identity with a key of its own is only this one while git's settings name that key, whether or not
	/// they tell git to sign, and one without a key is this one whatever key they name
	pub fn saved<'saved>(&self, identities: &'saved [Identity]) -> Option<&'saved Identity> {
		let mut same = identities.iter().filter(|identity| {
			let person = [&identity.name, &identity.email].map(|text| Some(text.as_bytes()));
			person == [self.name.as_deref(), self.email.as_deref()]
		});
		let with_this_key = same.clone().find(|identity| {
			let named = identity.signing_key.as_ref().zip(self.signing_key.as_deref());
			named.is_some_and(|(key, named)| key.is_named(named))
		});
		with_this_key.or_else(|| same.find(|identity| identity.signing_key.is_none()))
	}
}

impl Repository {
	/// what git's settings give to the commits of this repository
	pub async fn identity(&self) -> Result<ActiveIdentity, GitError> {
		ActiveIdentity::read(&self.runner, &self.folder, &[]).await
	}

	/// what picking an identity for this repository would write into its config, to show before it is written
	/// without an identity the repository gets no name and email of its own, and commits under the default one
	/// again
	pub async fn identity_setup(&self, identity: Option<&Identity>) -> Result<Setup, GitError> {
		let file = ConfigFile::OfTheRepository;
		let (title, mut wanted) = match identity {
			Some(identity) => (format!("Commit as {}", identity.name), identity.settings()?),
			None => (String::from("Commit as the default identity"), vec![(Setting::Name, None), (Setting::Email, None)]),
		};
		// the key of an identity that was picked before would go on signing for this one, and what told git to
		// sign with it would make git refuse every commit once the key is gone, so without a key of its own the
		// repository says nothing about signing and my own config decides again
		if identity.is_none_or(|identity| identity.signing_key.is_none()) {
			wanted.extend(Setting::OF_A_KEY.map(|setting| (setting, None)));
		}
		Setup::shown(&self.runner, &self.folder, file, title, wanted).await
	}
}

impl Signing {
	/// what git's settings give to the commits of every repository that says nothing of its own
	pub async fn identity(&self) -> Result<ActiveIdentity, GitError> {
		ActiveIdentity::read(&self.runner, &self.folder, &Self::NO_REPOSITORY).await
	}

	/// what making an identity the default would write into my own config, to show before it is written
	/// one without a key of its own leaves the key alone that my own config names
	pub async fn identity_setup(&self, identity: &Identity) -> Result<Setup, GitError> {
		let title = format!("Commit as {} by default", identity.name);
		let file = ConfigFile::MyOwn;
		let wanted = identity.settings()?;
		Setup::shown(&self.runner, &self.folder, file, title, wanted).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ActiveIdentity, Identity},
		crate::{
			command::{Effect, Invocation},
			git::{Action, AllowedSigners, Done, GitError, Repository, Setting, Setup, Signature, SigningKey, Unreadable},
			sandbox::{Random, Sandbox},
			undo::{Journal, Kind},
		},
		std::{
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::{ffi::OsStrExt, fs::PermissionsExt},
			path::{Path, PathBuf},
			slice,
			sync::Arc,
		},
	};

	impl Identity {
		fn sample(name: &str, email: &str, key: Option<&Path>) -> Self {
			Self { name: String::from(name), email: String::from(email), signing_key: key.map(SigningKey::from) }
		}

		/// what git's settings say once this identity is the only one that says anything
		fn active(&self) -> ActiveIdentity {
			let key = self.signing_key.as_ref();
			ActiveIdentity {
				name: Some(self.name.clone().into_bytes()),
				email: Some(self.email.clone().into_bytes()),
				signing_key: key.map(|key| match key {
					SigningKey::Ssh(file) => file.as_os_str().as_bytes().to_vec(),
					SigningKey::Gpg { gpg } => gpg.clone().into_bytes(),
				}),
			}
		}
	}

	impl ActiveIdentity {
		fn of(name: Option<&[u8]>, email: Option<&[u8]>, key: Option<&[u8]>) -> Self {
			let [name, email, signing_key] = [name, email, key].map(|text| text.map(<[u8]>::to_vec));
			Self { name, email, signing_key }
		}
	}

	impl Setup {
		/// each change as words: the setting, its old values, and its new one
		fn in_words(&self) -> Vec<(String, Vec<String>, Option<String>)> {
			let text = |value: &Vec<u8>| String::from_utf8_lossy(value).into_owned();
			let changes = self.changes().map(|change| {
				let old = change.old.iter().map(text).collect();
				(change.setting.to_string(), old, change.new.as_ref().map(text))
			});
			changes.collect()
		}

		fn words(name: &str, old: &[&str], new: Option<&str>) -> (String, Vec<String>, Option<String>) {
			let old = old.iter().map(|old| String::from(*old)).collect();
			(String::from(name), old, new.map(String::from))
		}
	}

	impl Sandbox {
		fn identity_in(&self, folder: &Path) -> Result<ActiveIdentity, GitError> {
			smol::block_on(self.open(folder).identity())
		}

		/// picks an identity for a repository the way a screen does: the changes are read first, then written
		fn pick(&self, folder: &Path, identity: Option<&Identity>) -> Result<Done, GitError> {
			let setup = smol::block_on(self.open(folder).identity_setup(identity))?;
			self.apply(folder, Action::Configure(setup))
		}

		fn my_own_config(&self) -> PathBuf {
			self.root().join("home/.gitconfig")
		}

		/// adds lines to the config of a repository as they are, also such that git itself never writes
		fn config_with(folder: &Path, more: &[u8]) -> Vec<u8> {
			let file = folder.join(".git/config");
			let config = [&fs::read(&file).expect("readable")[..], more].concat();
			fs::write(&file, &config).expect("written");
			config
		}

		fn config_of(folder: &Path) -> Vec<u8> {
			fs::read(folder.join(".git/config")).expect("readable")
		}
	}

	#[test]
	fn identity_test_repository_wins_over_my_own_config_one_setting_at_a_time() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("layers");
		fs::write(
			sandbox.my_own_config(),
			"[user]\n\tname = Mine\n\temail = mine@example.invalid\n\tsigningKey = /keys/mine.pub\n",
		)
		.expect("written");
		let mine = ActiveIdentity::of(Some(b"Mine"), Some(b"mine@example.invalid"), Some(b"/keys/mine.pub"));
		assert_eq!(sandbox.identity_in(&folder), Ok(mine.clone()));
		sandbox.set(&folder, "user.email", "work@example.invalid");
		assert_eq!(
			sandbox.identity_in(&folder),
			Ok(ActiveIdentity::of(Some(b"Mine"), Some(b"work@example.invalid"), Some(b"/keys/mine.pub")))
		);
		// where no repository says anything, my own config is all there is
		assert_eq!(smol::block_on(sandbox.signing().identity()), Ok(mine));
	}

	#[test]
	fn identity_test_repository_that_the_folder_of_the_app_lies_in_has_no_say_in_my_default_identity() {
		// my home can be a repository, as for dotfiles, and the folder of the app lies somewhere inside it
		for around in ["", "support"] {
			let sandbox = Sandbox::new();
			let signing = sandbox.signing();
			sandbox.configured_for_me("user.name", "Mine");
			let folder = sandbox.root().join(around);
			sandbox.git(&folder, &["init", "--quiet"]);
			sandbox.set(&folder, "user.name", "HomeRepo");
			sandbox.set(&folder, "user.signingKey", "/keys/of the home.pub");
			sandbox.set(&folder, "author.email", "apart@example.invalid");
			assert_eq!(smol::block_on(signing.identity()), Ok(ActiveIdentity::of(Some(b"Mine"), None, None)), "{around:?}");
		}
	}

	#[test]
	fn identity_test_nothing_set_is_none_and_never_a_name_from_somewhere_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("unset");
		// the sandbox names an author in the environment of every command, which is no setting
		assert_eq!(sandbox.identity_in(&folder), Ok(ActiveIdentity::default()));
		assert_eq!(smol::block_on(sandbox.signing().identity()), Ok(ActiveIdentity::default()));
		// and an identity of empty words is not the same as none
		let empty = Identity::sample("", "", None);
		assert_eq!(ActiveIdentity::default().saved(&[empty]), None);
	}

	#[test]
	fn identity_test_values_with_any_bytes_come_back_as_they_are_and_the_last_one_counts() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("odd values");
		Sandbox::config_with(
			&folder,
			b"[USER]\n\tNAME = first\n\tname = \"line\\nfeed <a@b> \"\n\temail = -n\n\tEMail = caf\xFF \xC3\xA9\n[user]\n\tSigningKey = --global\n",
		);
		assert_eq!(
			sandbox.identity_in(&folder),
			Ok(ActiveIdentity::of(Some(b"line\nfeed <a@b> "), Some(b"caf\xFF \xC3\xA9"), Some(b"--global")))
		);
		// a value that is empty is a value, which git takes as it is
		Sandbox::config_with(&folder, b"[user]\n\temail =\n\tname = \"\"\n");
		assert_eq!(sandbox.identity_in(&folder), Ok(ActiveIdentity::of(Some(b""), Some(b""), Some(b"--global"))));
	}

	#[test]
	fn identity_test_setting_without_a_value_is_no_identity_as_git_stops_at_it() {
		for name in ["name", "email", "signingKey"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("no value");
			sandbox.set(&folder, "user.name", "Somebody");
			Sandbox::config_with(&folder, format!("[user]\n\t{name}\n").as_bytes());
			assert_eq!(sandbox.identity_in(&folder), Err(GitError::Unreadable(Unreadable::Config)), "{name}");
		}
	}

	#[test]
	fn identity_test_file_that_my_own_config_includes_counts_where_git_counts_it() {
		let sandbox = Sandbox::new();
		let work = sandbox.repository("work");
		let other = sandbox.repository("other");
		fs::write(
			sandbox.my_own_config(),
			format!(
				"[user]\n\tname = Mine\n\temail = mine@example.invalid\n[include]\n\tpath = always\n[includeIf \"gitdir:{}/\"]\n\tpath = at-work\n",
				work.display()
			),
		)
		.expect("written");
		fs::write(sandbox.root().join("home/always"), "[user]\n\tsigningKey = /keys/included.pub\n").expect("written");
		fs::write(sandbox.root().join("home/at-work"), "[user]\n\temail = work@example.invalid\n").expect("written");
		let with_email = |email: &'static [u8]| ActiveIdentity::of(Some(b"Mine"), Some(email), Some(b"/keys/included.pub"));
		assert_eq!(sandbox.identity_in(&work), Ok(with_email(b"work@example.invalid")));
		assert_eq!(sandbox.identity_in(&other), Ok(with_email(b"mine@example.invalid")));
	}

	#[test]
	fn identity_test_setting_of_one_working_tree_wins_over_the_config_of_the_repository() {
		let sandbox = Sandbox::new();
		let main = sandbox.committed("main tree", &[("file", b"1\n")]);
		let linked = sandbox.linked_tree(&main, "linked tree", "main~0");
		sandbox.set(&main, "user.name", "Shared");
		sandbox.set(&main, "extensions.worktreeConfig", "true");
		sandbox.git(&linked, &["config", "--worktree", "user.name", "Tree"]);
		let open = |folder: &Path| {
			let open = Repository::open(folder, Arc::clone(sandbox.runner()), &[]);
			smol::block_on(open).expect("opens")
		};
		let named = |name: &'static [u8]| ActiveIdentity::of(Some(name), None, None);
		assert_eq!(smol::block_on(open(&main).identity()), Ok(named(b"Shared")));
		assert_eq!(smol::block_on(open(&linked).identity()), Ok(named(b"Tree")));
		// a pick writes the config that both trees share, and the tree that says a name of its own goes on
		// saying it, as with git itself
		let work = Identity::sample("Work", "work@example.invalid", None);
		let repository = open(&linked);
		let setup = smol::block_on(repository.identity_setup(Some(&work))).expect("a setup");
		let done = smol::block_on(repository.apply(Action::Configure(setup)));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(smol::block_on(open(&main).identity()), Ok(work.active()));
		let in_tree = smol::block_on(open(&linked).identity()).expect("an identity");
		assert_eq!(in_tree, ActiveIdentity::of(Some(b"Tree"), Some(b"work@example.invalid"), None));
		assert_eq!(in_tree.saved(&[work]), None);
	}

	#[test]
	fn identity_setup_test_undo_is_never_refused_for_a_name_that_only_one_working_tree_has() {
		let sandbox = Sandbox::new();
		let main = sandbox.committed("main tree", &[("file", b"1\n")]);
		let linked = sandbox.linked_tree(&main, "linked tree", "main~0");
		sandbox.set(&main, "user.name", "Shared");
		sandbox.set(&main, "extensions.worktreeConfig", "true");
		let work = Identity::sample("Work", "work@example.invalid", None);
		for folder in [&main, &linked] {
			sandbox.git(folder, &["config", "--worktree", "user.name", "Tree"]);
			let open = Repository::open(folder, Arc::clone(sandbox.runner()), &[]);
			let repository = smol::block_on(open).expect("opens");
			let start = Sandbox::config_of(&main);
			let before = smol::block_on(repository.identity());
			let setup = smol::block_on(repository.identity_setup(Some(&work))).expect("a setup");
			let done = smol::block_on(repository.apply(Action::Configure(setup)));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert_ne!(Sandbox::config_of(&main), start);
			// git reads the config of the working tree behind the one of the repository, wherever a value stands
			// in that one, so nothing keeps the old values from being back exactly as they were
			assert_eq!(
				smol::block_on(repository.apply(Action::Undo(None))),
				Ok(Done::Undone(String::from("Commit as Work"))),
				"{}",
				folder.display()
			);
			assert_eq!(Sandbox::config_of(&main), start);
			assert_eq!(smol::block_on(repository.identity()), before);
		}
	}

	#[test]
	fn identity_test_author_or_committer_set_apart_is_said_and_no_identity_is_shown_for_it() {
		for apart in ["author.name", "author.email", "committer.name", "committer.email"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("apart");
			sandbox.set(&folder, "user.name", "Somebody");
			sandbox.set(&folder, "user.email", "somebody@example.invalid");
			sandbox.set(&folder, apart, "somebody else");
			assert_eq!(sandbox.identity_in(&folder), Err(GitError::AuthorSetApart), "{apart}");
			// in my own config it holds for every repository
			sandbox.git(&folder, &["config", "--unset", apart]);
			assert!(sandbox.identity_in(&folder).is_ok(), "{apart}");
			let mine = Invocation::git(Effect::Writes, &folder, &["config", "--global"]);
			assert!(sandbox.run(mine.option(apart, "somebody else")).succeeded());
			assert_eq!(sandbox.identity_in(&folder), Err(GitError::AuthorSetApart), "{apart}");
			assert_eq!(smol::block_on(sandbox.signing().identity()), Err(GitError::AuthorSetApart), "{apart}");
		}
	}

	#[test]
	fn identity_test_what_else_my_own_config_holds_is_no_identity_and_stays_out_of_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("logged");
		fs::write(
			sandbox.my_own_config(),
			"[user]\n\tname = Somebody\n\ttoken = MYOWNHUNTER2\n\tnames = a name that only starts like the setting\n\tuseConfigOnly = true\n[other \"user\"]\n\temail = a name that only ends like the setting\n[user \"name\"]\n\temail = a name with a part in the middle\n[authors]\n\tname = a name of another section\n",
		)
		.expect("written");
		assert_eq!(sandbox.identity_in(&folder), Ok(ActiveIdentity::of(Some(b"Somebody"), None, None)));
		assert!(sandbox.log_holds(b"Somebody"), "the answer itself is logged");
		for other in ["MYOWNHUNTER2", "only starts like", "only ends like", "a part in the middle", "another section"] {
			assert!(
				!sandbox.log_holds(other.as_bytes()),
				"{other} reached the activity log, and no identity needs to know it"
			);
		}
	}

	#[test]
	fn identity_test_config_that_git_can_not_read_is_an_error_and_never_an_identity_of_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("broken");
		sandbox.set(&folder, "user.name", "Somebody");
		Sandbox::config_with(&folder, b"[user\n");
		let identity = sandbox.identity_in(&folder);
		assert!(matches!(identity, Err(GitError::Refused(_))), "{identity:?}");
	}

	#[test]
	fn identity_test_answer_is_not_used_when_its_entry_in_the_activity_log_is_incomplete() {
		// a git that answers, and takes away the log before its end can be written there
		let spoiling = "cd \"$(dirname \"$0\")\" && rm -f log/* && chmod 500 log; printf 'user.name\\nMine\\0'";
		let sandbox = Sandbox::with_program(spoiling);
		let identity = sandbox.identity_in(sandbox.root());
		fs::set_permissions(sandbox.root().join("log"), Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert!(matches!(identity, Err(GitError::Unlogged(_))), "{identity:?}");
	}

	#[test]
	fn parse_test_answers_that_git_never_gives_are_refused_and_none_panics() {
		let unreadable = Err(GitError::Unreadable(Unreadable::Config));
		for answer in [
			&b"user.name"[..],
			b"user.name\0",
			b"user.name\nMine\0user.email",
			b"user.names\nMine\0",
			b"USER.NAME\nMine\0",
			b"core.sshcommand\nevil\0",
			b"\nMine\0",
			b"author.name\0",
		] {
			assert_eq!(ActiveIdentity::parse(answer), unreadable, "{}", String::from_utf8_lossy(answer));
		}
		assert_eq!(ActiveIdentity::parse(b""), Ok(ActiveIdentity::default()));
		// a value keeps every line feed but the one that ends the name of its setting
		assert_eq!(
			ActiveIdentity::parse(b"user.name\n\n\nMine\n\0user.email\n\0"),
			Ok(ActiveIdentity::of(Some(b"\n\nMine\n"), Some(b""), None))
		);
		let mut random = Random(42);
		for _ in 0..5000 {
			let length = random.next() as usize % 40;
			let answer = random.bytes(b"user.namesigkyautho\n\0\xFF", length);
			if let Ok(active) = ActiveIdentity::parse(&answer) {
				// whatever else an answer holds, a value is the one behind the last mention of its name
				let last = |name: &[u8]| {
					let entries = answer.split(|byte| *byte == 0);
					let mut values = entries.filter_map(|entry| entry.strip_prefix(name));
					values.next_back().map(<[u8]>::to_vec)
				};
				let expected = ActiveIdentity {
					name: last(b"user.name\n"),
					email: last(b"user.email\n"),
					signing_key: last(b"user.signingkey\n"),
				};
				assert_eq!(active, expected, "{answer:?}");
			}
		}
	}

	#[test]
	fn saved_test_identity_is_found_by_its_name_its_email_and_the_key_git_signs_with() {
		let key = Path::new("/keys/work.pub");
		let plain = Identity::sample("Work", "work@example.invalid", None);
		let keyed = Identity::sample("Work", "work@example.invalid", Some(key));
		let other_key = Identity::sample("Work", "work@example.invalid", Some(Path::new("/keys/other.pub")));
		let private = Identity::sample("Work", "private@example.invalid", None);
		let other_name = Identity::sample("work", "work@example.invalid", None);
		let all = [private.clone(), other_name.clone(), other_key.clone(), plain.clone(), keyed.clone()];
		let active = |key: Option<&[u8]>| ActiveIdentity::of(Some(b"Work"), Some(b"work@example.invalid"), key);
		// the key decides between two identities of one name and email, in whatever order they are saved
		assert_eq!(active(Some(b"/keys/work.pub")).saved(&all), Some(&keyed));
		assert_eq!(active(None).saved(&all), Some(&plain));
		// one without a key of its own signs with the default key, whatever that is
		assert_eq!(active(Some(b"/keys/mine.pub")).saved(&all), Some(&plain));
		// one with a key of its own is not the one that commits while another key signs, or none
		let keyed_only = [private, other_name, other_key, keyed];
		assert_eq!(active(Some(b"/keys/mine.pub")).saved(&keyed_only), None);
		assert_eq!(active(None).saved(&keyed_only), None);
		assert_eq!(active(Some(b"/keys/work.pu")).saved(&keyed_only), None);
		// a name or an email that only looks the same is another one
		for (name, email) in [
			(&b"Work "[..], &b"work@example.invalid"[..]),
			(b"Work", b"work@example.invalid\n"),
			(b"Work\xFF", b"work@example.invalid"),
			(b"WORK", b"work@example.invalid"),
			(b"work@example.invalid", b"Work"),
		] {
			let active = ActiveIdentity::of(Some(name), Some(email), None);
			assert_eq!(active.saved(&all), None, "{active:?}");
		}
		let half = ActiveIdentity::of(Some(b"Work"), None, None);
		assert_eq!(half.saved(&all), None);
		assert_eq!(active(None).saved(&[]), None);
	}

	#[test]
	fn identity_setup_test_each_change_is_shown_with_old_and_new_values_and_showing_writes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("shown");
		let written = Sandbox::config_with(
			&folder,
			b"[USER]\n\tNAME = first\n\tname = second\n\temail = work@example.invalid\n\tsigningKey = /old/key\n[commit]\n\tgpgSign = false\n[gpg \"ssh\"]\n\tallowedSignersFile = /old/signers\n",
		);
		let key = Path::new("/keys/work.pub");
		let plain = Identity::sample("Work", "work@example.invalid", None);
		let keyed = Identity::sample("Work", "work@example.invalid", Some(key));
		let shown = |identity: Option<&Identity>| {
			let setup = smol::block_on(sandbox.open(&folder).identity_setup(identity));
			setup.expect("a setup").in_words()
		};
		let name = Setup::words("user.name", &["first", "second"], Some("Work"));
		// without a key of its own, everything that the repository says about signing goes
		assert_eq!(
			shown(Some(&plain)),
			[
				name.clone(),
				Setup::words("user.signingKey", &["/old/key"], None),
				Setup::words("commit.gpgSign", &["false"], None),
			]
		);
		assert_eq!(
			shown(Some(&keyed)),
			[
				name,
				Setup::words("gpg.format", &[], Some("ssh")),
				Setup::words("user.signingKey", &["/old/key"], Some("/keys/work.pub")),
				Setup::words("commit.gpgSign", &["false"], Some("true")),
				Setup::words("tag.gpgSign", &[], Some("true")),
			]
		);
		let default = [
			Setup::words("user.name", &["first", "second"], None),
			Setup::words("user.email", &["work@example.invalid"], None),
			Setup::words("user.signingKey", &["/old/key"], None),
			Setup::words("commit.gpgSign", &["false"], None),
		];
		assert_eq!(shown(None), default);
		assert_eq!(Sandbox::config_of(&folder), written);
		// my own settings are no part of what the repository holds
		sandbox.git(&folder, &["config", "--global", "user.name", "Work"]);
		assert_eq!(shown(None), default);
	}

	#[test]
	fn identity_setup_test_pick_is_what_git_uses_afterwards_and_undo_brings_every_value_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("picked", &[("file", b"1\n")]);
		fs::write(sandbox.my_own_config(), "[user]\n\tname = Mine\n\temail = mine@example.invalid\n").expect("written");
		let mine = fs::read(sandbox.my_own_config()).expect("readable");
		Sandbox::config_with(
			&folder,
			b"[user]\n\tname = first\n\tname = --second\n\tsigningKey = /old/key\n[tag]\n\tgpgSign\n",
		);
		let start = sandbox.settings_in(&folder, "--local");
		let files = sandbox.snapshot(&folder);
		let key = Path::new("/keys/work.pub");
		let plain = Identity::sample("Work", "work@example.invalid", None);
		let keyed = Identity::sample("Work", "work@example.invalid", Some(key));
		let saved = [plain.clone(), keyed.clone()];
		// a pick with a key leaves the switch without a value as it is, and a pick without one takes it out, from
		// where it comes back without a value too, although git itself can only write one with a value
		for (picked, title) in
			[(Some(&keyed), "Commit as Work"), (Some(&plain), "Commit as Work"), (None, "Commit as the default identity")]
		{
			let done = sandbox.pick(&folder, picked);
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			let active = sandbox.identity_in(&folder).expect("an identity");
			match picked {
				Some(picked) => {
					assert_eq!(active, picked.active());
					assert_eq!(active.saved(&saved), Some(picked));
				}
				None => {
					let mine = Identity::sample("Mine", "mine@example.invalid", None);
					assert_eq!(active, mine.active());
					assert_eq!(active.saved(&saved), None);
				}
			}
			// a second pick of the same one has nothing to write, and leaves nothing to take back
			let config = Sandbox::config_of(&folder);
			assert_eq!(sandbox.pick(&folder, picked), Ok(Done::Quietly));
			assert_eq!(Sandbox::config_of(&folder), config);
			assert_eq!(sandbox.snapshot(&folder), files);
			assert_eq!(fs::read(sandbox.my_own_config()).expect("readable"), mine);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.settings_in(&folder, "--local"), start);
			assert_eq!(sandbox.values_in(&folder, "--local", "user.name"), [&b"first"[..], b"--second"]);
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn identity_setup_test_names_and_emails_of_any_text_are_stored_as_they_are_and_never_obeyed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("odd text");
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let start = sandbox.settings_in(&folder, "--local");
		for (name, email) in [
			("--global", "--unset-all"),
			("-n", "-"),
			("--file=/tmp/planted", "--add"),
			("line\nfeed", "a@b\n[core]\n\tsshCommand = touch ran"),
			("Name <with@brackets>", "<a@b>"),
			(">a<", "<"),
			("  spaces  ", " "),
			("\"quoted\" #not a comment; \\", "tab\there"),
			("Zo\u{eb} \u{1F600} \u{202E}", ""),
			// an accent that is written as two signs
			("Jose\u{301}", "a@b"),
			("user.name", "user.email"),
		] {
			let identity = Identity::sample(name, email, None);
			let done = sandbox.pick(&folder, Some(&identity));
			assert!(matches!(done, Ok(Done::Configured(_))), "{name:?} {done:?}");
			assert_eq!(
				sandbox.settings_in(&folder, "--local"),
				{
					let mut settings = start.clone();
					settings.push(format!("user.email\n{email}"));
					settings.push(format!("user.name\n{name}"));
					settings.sort();
					settings
				},
				"{name:?}"
			);
			let active = sandbox.identity_in(&folder).expect("an identity");
			assert_eq!(active, identity.active(), "{name:?}");
			assert_eq!(active.saved(slice::from_ref(&identity)), Some(&identity));
			assert!(!sandbox.my_own_config().exists(), "{name:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(format!("Commit as {name}"))), "{name:?}");
			assert_eq!(sandbox.settings_in(&folder, "--local"), start, "{name:?}");
		}
	}

	#[test]
	fn identity_setup_test_identity_with_a_key_signs_with_it_and_the_next_one_never_signs_with_that_key() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signed", &[("file", b"1\n")]);
		let keys = sandbox.root().join("home/.ssh");
		let mine = sandbox.key(&keys, "mine", "ed25519", "mine");
		let work = sandbox.key(&keys, "work", "ed25519", "work");
		// only the key of the work identity is trusted, so a verified commit is one that this key signed
		let signers = AllowedSigners::new(keys.join("allowed_signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&work)).expect("added");
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.setup(&mine, signers.file())).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let signed = |content: &str| {
			sandbox.commit(&folder, "file", content);
			let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.signatures_of(&folder, &[&commit])
		};
		assert_eq!(signed("2\n"), [Signature::Unverified]);
		let keyed = Identity::sample("Work", "work@example.invalid", Some(&work));
		let done = sandbox.pick(&folder, Some(&keyed));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(signed("3\n"), [Signature::Verified]);
		// the next identity has no key of its own, and the key of the work identity must not sign for it
		let private = Identity::sample("Private", "private@example.invalid", None);
		let done = sandbox.pick(&folder, Some(&private));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(signed("4\n"), [Signature::Unverified]);
		let active = sandbox.identity_in(&folder).expect("an identity");
		let default_key = Identity::sample("Private", "private@example.invalid", Some(&mine));
		assert_eq!(active, default_key.active());
		assert_eq!(active.saved(&[keyed.clone(), private.clone()]), Some(&private));
		// and with no identity of its own the repository signs with the default key as well
		let done = sandbox.pick(&folder, Some(&keyed));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let done = sandbox.pick(&folder, None);
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(signed("5\n"), [Signature::Unverified]);
		assert_eq!(sandbox.identity_in(&folder), Ok(ActiveIdentity::of(None, None, Some(mine.as_os_str().as_bytes()))));
	}

	#[test]
	fn identity_setup_test_commit_goes_through_once_an_identity_with_a_key_made_way_for_one_without() {
		let sandbox = Sandbox::new();
		let work = sandbox.key(&sandbox.root().join("keys"), "work", "ed25519", "work");
		let keyed = Identity::sample("Work", "work@example.invalid", Some(&work));
		let private = Identity::sample("Private", "private@example.invalid", None);
		// no key signs by default here, so git has nothing to sign with once the key of the work identity is gone
		for (name, next, of_its_own) in [
			("then without a key", Some(&private), &["user.email\nprivate@example.invalid", "user.name\nPrivate"][..]),
			("then none", None, &[]),
		] {
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			let mut left = sandbox.settings_in(&folder, "--local");
			let signed = |content: &str| {
				sandbox.commit(&folder, "file", content);
				let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
				sandbox.signatures_of(&folder, &[&commit])
			};
			let done = sandbox.pick(&folder, Some(&keyed));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert_eq!(signed("2\n"), [Signature::Unverified], "{name}");
			let done = sandbox.pick(&folder, next);
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert_eq!(signed("3\n"), [Signature::Unsigned], "{name}");
			// nothing that told git to sign is left in the repository
			left.extend(of_its_own.iter().map(|setting| String::from(*setting)));
			left.sort();
			assert_eq!(sandbox.settings_in(&folder, "--local"), left, "{name}");
		}
	}

	#[test]
	fn identity_setup_test_name_email_or_key_without_a_value_is_never_picked_over_as_a_yes() {
		let work = Identity::sample("Work", "work@example.invalid", None);
		let key = Path::new("/keys/work.pub");
		let keyed = Identity::sample("Work", "work@example.invalid", Some(key));
		let unreadable = GitError::Unreadable(Unreadable::Config);
		for name in ["name", "email", "signingKey"] {
			let without_a_value = format!("[user]\n\t{name}\n");
			for picked in [Some(&work), None] {
				let sandbox = Sandbox::new();
				let folder = sandbox.repository("no value");
				let config = Sandbox::config_with(&folder, without_a_value.as_bytes());
				assert_eq!(sandbox.pick(&folder, picked), Err(unreadable.clone()), "{name}");
				assert_eq!(Sandbox::config_of(&folder), config, "{name}");
				assert_eq!(sandbox.undoable(&folder), Ok(None));
				// and the same where my own config has the line, for an identity that writes all three there
				fs::write(sandbox.my_own_config(), &without_a_value).expect("written");
				assert_eq!(smol::block_on(sandbox.signing().identity_setup(&keyed)), Err(unreadable.clone()), "{name}");
			}
		}
	}

	#[test]
	fn identity_setup_test_key_that_is_no_whole_name_of_a_file_is_refused_and_nothing_is_written() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("keys");
		let config = Sandbox::config_of(&folder);
		// git looks for these in the folder of each repository, or takes them for the key itself
		for key in ["keys/id.pub", "key::ssh-ed25519 AAAA", "", "~/.ssh/id.pub", "/keys/zero\0byte"] {
			let identity = Identity::sample("Work", "work@example.invalid", Some(Path::new(key)));
			let refused = GitError::FileUnreadable(ErrorKind::InvalidFilename);
			assert_eq!(sandbox.pick(&folder, Some(&identity)), Err(refused.clone()), "{key:?}");
			assert_eq!(smol::block_on(sandbox.signing().identity_setup(&identity)), Err(refused), "{key:?}");
		}
		assert_eq!(Sandbox::config_of(&folder), config);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert!(!sandbox.my_own_config().exists());
	}

	#[test]
	fn identity_setup_test_identity_that_no_word_of_a_command_can_carry_is_refused_and_nothing_is_written() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("no name");
		sandbox.set(&folder, "user.name", "Somebody");
		let config = Sandbox::config_of(&folder);
		for (name, email) in [("zero\0byte", "work@example.invalid"), ("Work", "zero\0byte")] {
			let identity = Identity::sample(name, email, None);
			assert_eq!(sandbox.pick(&folder, Some(&identity)), Err(GitError::NotAnIdentity), "{name:?} {email:?}");
			assert_eq!(
				smol::block_on(sandbox.signing().identity_setup(&identity)),
				Err(GitError::NotAnIdentity),
				"{name:?} {email:?}"
			);
		}
		assert_eq!(Sandbox::config_of(&folder), config);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn identity_setup_test_setting_that_changed_since_it_was_shown_stops_the_whole_pick() {
		let key = Path::new("/keys/work.pub");
		let plain = Identity::sample("Work", "work@example.invalid", None);
		let keyed = Identity::sample("Work", "work@example.invalid", Some(key));
		let names = ["user.name", "user.email", "gpg.format", "user.signingKey", "commit.gpgSign", "tag.gpgSign"];
		let picks = [Some(&plain), Some(&keyed), None];
		for (picked, name) in picks.iter().flat_map(|picked| names.map(|name| (*picked, name))) {
			for was_set in [false, true] {
				let sandbox = Sandbox::new();
				let folder = sandbox.repository("changed");
				if was_set {
					sandbox.set(&folder, name, "true");
				}
				let setup = smol::block_on(sandbox.open(&folder).identity_setup(picked));
				// somebody decides otherwise in a terminal, while the changes are on screen
				if was_set {
					sandbox.git(&folder, &["config", "--unset", name]);
				} else {
					sandbox.set(&folder, name, "false");
				}
				let decided = Sandbox::config_of(&folder);
				assert_eq!(
					sandbox.apply(&folder, Action::Configure(setup.expect("a setup"))),
					Err(GitError::SettingsChangedSince),
					"{name} {was_set}"
				);
				assert_eq!(Sandbox::config_of(&folder), decided, "{name} {was_set}");
				assert_eq!(sandbox.undoable(&folder), Ok(None));
			}
		}
	}

	#[test]
	fn identity_setup_test_undo_never_overwrites_a_value_written_since_and_never_minds_a_setting_that_no_pick_wrote() {
		let key = Path::new("/keys/work.pub");
		let plain = Identity::sample("Work", "work@example.invalid", None);
		let keyed = Identity::sample("Work", "work@example.invalid", Some(key));
		// every pick says who commits and what signs, and none says whose keys count
		let is_part = |name: &str| name != "gpg.ssh.allowedSignersFile";
		for picked in [Some(&plain), Some(&keyed), None] {
			for name in [
				"user.name",
				"user.email",
				"user.signingKey",
				"gpg.format",
				"commit.gpgSign",
				"tag.gpgSign",
				"gpg.ssh.allowedSignersFile",
			] {
				let sandbox = Sandbox::new();
				let folder = sandbox.repository("since");
				sandbox.set(&folder, "user.name", "Somebody");
				let start = sandbox.settings_in(&folder, "--local");
				let done = sandbox.pick(&folder, picked);
				assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
				let title = sandbox.undoable(&folder).expect("an entry");
				let title = title.expect("the pick can be taken back");
				// a value of its own in a terminal, or a second one beside the first
				let add = Invocation::git(Effect::Writes, &folder, &["config", "--add"]);
				assert!(sandbox.run(add.option(name, "mine")).succeeded());
				let decided = Sandbox::config_of(&folder);
				let undone = sandbox.apply(&folder, Action::Undo(None));
				if is_part(name) {
					assert_eq!(undone, Err(GitError::UndoStale(title)), "{name}");
					assert_eq!(Sandbox::config_of(&folder), decided, "{name}");
				} else {
					assert_eq!(undone, Ok(Done::Undone(title)), "{name}");
					// git lists the names of settings in small letters
					let mut settings = start.clone();
					settings.push(format!("{}\nmine", name.to_ascii_lowercase()));
					settings.sort();
					assert_eq!(sandbox.settings_in(&folder, "--local"), settings, "{name}");
				}
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
			}
		}
	}

	#[test]
	fn identity_setup_test_repository_without_a_commit_without_a_branch_with_long_hashes_in_a_merge_or_in_a_linked_tree()
	{
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		let detached = sandbox.committed("detached", &[("file", b"1\n")]);
		sandbox.git(&detached, &["checkout", "--quiet", "--detach"]);
		let long = sandbox.root().join("long hashes");
		fs::create_dir(&long).expect("a folder");
		sandbox.git(&long, &["init", "--quiet", "--object-format=sha256"]);
		let merging = sandbox.with_other_branch("merging");
		sandbox.commit(&merging, "file", "3\n");
		let merge = Invocation::git(Effect::Writes, &merging, &["merge", "other"]);
		assert_eq!(sandbox.run(merge).exit, Some(1), "the merge stops in a conflict");
		let main = sandbox.committed("main tree", &[("file", b"1\n")]);
		let linked = sandbox.linked_tree(&main, "linked tree", "main~0");
		let work = Identity::sample("Work", "work@example.invalid", None);
		for folder in [empty, detached, long, merging.clone(), linked] {
			let open = Repository::open(&folder, Arc::clone(sandbox.runner()), &[]);
			let repository = smol::block_on(open).expect("opens");
			let start = sandbox.settings_in(&folder, "--local");
			let files = sandbox.snapshot(&folder);
			let setup = smol::block_on(repository.identity_setup(Some(&work))).expect("a setup");
			let done = smol::block_on(repository.apply(Action::Configure(setup)));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert_eq!(smol::block_on(repository.identity()), Ok(work.active()), "{}", folder.display());
			assert_eq!(sandbox.snapshot(&folder), files, "{}", folder.display());
			assert_eq!(
				smol::block_on(repository.apply(Action::Undo(None))),
				Ok(Done::Undone(String::from("Commit as Work"))),
				"{}",
				folder.display()
			);
			assert_eq!(sandbox.settings_in(&folder, "--local"), start);
			assert_eq!(sandbox.snapshot(&folder), files, "{}", folder.display());
		}
		assert!(merging.join(".git/MERGE_HEAD").exists(), "the merge still waits for its end");
	}

	#[test]
	fn identity_setup_test_pick_that_the_app_never_finished_is_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("killed");
		sandbox.set(&folder, "user.name", "Somebody");
		// what the repository says about signing is part of what a pick writes down
		sandbox.set(&folder, "gpg.format", "ssh");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let begin = || {
			let written =
				[Setting::Name, Setting::Email, Setting::Format, Setting::SigningKey, Setting::SignCommits, Setting::SignTags];
			let before = smol::block_on(repository.settings(&written)).expect("a state");
			let title = String::from("Commit as Work");
			journal.begin(Kind::Configured, title, before).expect("written");
		};
		// the app is killed before git wrote anything, which leaves an entry and no change
		begin();
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::never_happened("Commit as Work")));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// the app is killed when the name was written and the email was not
		begin();
		sandbox.set(&folder, "user.name", "Work");
		let left = Sandbox::config_of(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoInterrupted(String::from("Commit as Work")))
		);
		assert_eq!(Sandbox::config_of(&folder), left);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn identity_setup_test_pick_that_git_refuses_halfway_says_so_and_what_it_wrote_can_be_taken_back() {
		// a git that writes the name and then fails, as it does when the disk fills up between the two
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *--replace-all*user.email*) echo 'no space left' >&2; exit 1;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.repository("halfway");
		sandbox.set(&folder, "user.name", "Somebody");
		sandbox.set(&folder, "user.email", "somebody@example.invalid");
		let start = sandbox.settings_in(&folder, "--local");
		let work = Identity::sample("Work", "work@example.invalid", None);
		let refused = sandbox.pick(&folder, Some(&work));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// what git will commit under is half of each, which is no saved identity, and the app says so
		let active = sandbox.identity_in(&folder).expect("an identity");
		assert_eq!(active, ActiveIdentity::of(Some(b"Work"), Some(b"somebody@example.invalid"), None));
		assert_eq!(active.saved(&[work]), None);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Commit as Work"))));
		assert_eq!(sandbox.settings_in(&folder, "--local"), start);
	}

	#[test]
	fn identity_setup_test_locked_config_stays_locked_and_no_setting_is_written_around_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("locked");
		sandbox.set(&folder, "user.name", "Somebody");
		let work = Identity::sample("Work", "work@example.invalid", None);
		let lock = folder.join(".git/config.lock");
		let start = Sandbox::config_of(&folder);
		let setup = smol::block_on(sandbox.open(&folder).identity_setup(Some(&work)));
		// somebody else is writing the config, or left the lock behind
		fs::write(&lock, b"held").expect("written");
		let refused = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(Sandbox::config_of(&folder), start);
		assert_eq!(fs::read(&lock).expect("the lock is still there"), b"held");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn identity_setup_test_pick_and_signing_setup_are_taken_back_one_after_the_other_each_with_its_own_settings() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("both");
		sandbox.set(&folder, "user.name", "Somebody");
		sandbox.set(&folder, "tag.gpgSign", "false");
		let start = sandbox.settings_in(&folder, "--local");
		let key = Path::new("/keys/id.pub");
		let work = Identity::sample("Work", "work@example.invalid", Some(Path::new("/keys/work.pub")));
		let set_up_signing = || {
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
			sandbox.apply(&folder, Action::Configure(setup.expect("a setup")))
		};
		let signing = set_up_signing();
		assert!(matches!(signing, Ok(Done::Configured(_))), "{signing:?}");
		let set_up = sandbox.settings_in(&folder, "--local");
		let done = sandbox.pick(&folder, Some(&work));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(sandbox.values_in(&folder, "--local", "user.signingKey"), [b"/keys/work.pub"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Commit as Work"))));
		assert_eq!(sandbox.settings_in(&folder, "--local"), set_up);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(&folder, "--local"), start);
		// and the other way around, where the setup writes the key that the pick wrote before it
		let done = sandbox.pick(&folder, Some(&work));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let picked = sandbox.settings_in(&folder, "--local");
		let signing = set_up_signing();
		assert!(matches!(signing, Ok(Done::Configured(_))), "{signing:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(&folder, "--local"), picked);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Commit as Work"))));
		assert_eq!(sandbox.settings_in(&folder, "--local"), start);
	}

	#[test]
	fn identity_setup_test_default_identity_goes_into_my_own_config_and_into_no_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("default");
		let local = Sandbox::config_of(&folder);
		fs::write(
			sandbox.my_own_config(),
			"[user]\n\tname = Somebody\n\tsigningKey = /old/key\n[commit]\n\tgpgSign = false\n[alias]\n\tst = status\n",
		)
		.expect("written");
		let start = sandbox.settings_in(&folder, "--global");
		let signing = sandbox.signing();
		let key = Path::new("/keys/work.pub");
		let plain = Identity::sample("Work", "work@example.invalid", None);
		let keyed = Identity::sample("Work", "work@example.invalid", Some(key));
		let saved = [keyed.clone(), plain.clone()];
		let name = Setup::words("user.name", &["Somebody"], Some("Work"));
		let email = Setup::words("user.email", &[], Some("work@example.invalid"));
		// an identity without a key of its own leaves the key that signs by default where it is
		let old_key = Identity::sample("Work", "work@example.invalid", Some(Path::new("/old/key")));
		let more = [
			Setup::words("gpg.format", &[], Some("ssh")),
			Setup::words("user.signingKey", &["/old/key"], Some("/keys/work.pub")),
			Setup::words("commit.gpgSign", &["false"], Some("true")),
			Setup::words("tag.gpgSign", &[], Some("true")),
		];
		for (identity, more, active) in [(&plain, &more[..0], &old_key), (&keyed, &more[..], &keyed)] {
			let setup = smol::block_on(signing.identity_setup(identity)).expect("a setup");
			let shown = [&[name.clone(), email.clone()][..], more].concat();
			assert_eq!(setup.in_words(), shown);
			// the setup is for my own config and for no other file
			assert_eq!(sandbox.apply(&folder, Action::Configure(setup.clone())), Err(GitError::SettingsChangedSince));
			let done = smol::block_on(signing.set_up(&setup));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert_eq!(Sandbox::config_of(&folder), local);
			for place in [smol::block_on(signing.identity()), sandbox.identity_in(&folder)] {
				let place = place.expect("an identity");
				assert_eq!(place, active.active());
				assert_eq!(place.saved(&saved), Some(identity));
			}
			// the old values are kept by the app and by no repository
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
			assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Commit as Work by default"))));
			assert_eq!(sandbox.settings_in(&folder, "--global"), start);
			assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		}
	}

	#[test]
	fn saved_test_key_that_my_config_names_behind_a_tilde_is_the_key_of_the_identity_that_has_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("tilde", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("home/keys"), "work", "ed25519", "");
		fs::write(
			sandbox.my_own_config(),
			"[user]\n\tname = Work\n\temail = work@example.invalid\n\tsigningKey = ~/keys/work.pub\n[gpg]\n\tformat = ssh\n[commit]\n\tgpgSign = true\n",
		)
		.expect("written");
		// git signs with the key behind the tilde, or this commit fails
		sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=signed"]);
		let saved = [Identity::sample("Work", "work@example.invalid", Some(&key))];
		let active = sandbox.identity_in(&folder).expect("an identity");
		assert_eq!(active.saved(&saved), Some(&saved[0]));
	}

	#[test]
	fn identity_setup_test_undo_that_would_overrule_a_later_included_file_is_refused_and_says_why() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("included");
		let included = sandbox.root().join("included.inc");
		fs::write(&included, "[user]\n\tname = Included\n\temail = included@example.invalid\n").expect("written");
		let more = format!(
			"[user]\n\tname = Before\n\temail = before@example.invalid\n[include]\n\tpath = {}\n",
			included.display()
		);
		Sandbox::config_with(&folder, more.as_bytes());
		let start = sandbox.identity_in(&folder);
		assert_eq!(start, Ok(ActiveIdentity::of(Some(b"Included"), Some(b"included@example.invalid"), None)));
		let done = sandbox.pick(&folder, None);
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let picked = Sandbox::config_of(&folder);
		assert_eq!(sandbox.identity_in(&folder), start);
		// git has no way to write the old values back in front of the line that includes the file, where they
		// lost, and behind it they would win, so an undo would not bring back what was there
		let title = String::from("Commit as the default identity");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::DecidedElsewhere(title)));
		assert_eq!(Sandbox::config_of(&folder), picked);
		// and it does not stand in the way of what was done before it
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(sandbox.identity_in(&folder), start);
	}

	#[test]
	fn identity_setup_test_undo_never_overrules_the_identity_that_an_included_file_decided_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("included since");
		sandbox.set(&folder, "user.name", "Before");
		sandbox.set(&folder, "user.email", "before@example.invalid");
		let done = sandbox.pick(&folder, None);
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		// i decide in a terminal that a file of mine says who commits here
		let included = sandbox.root().join("included.inc");
		fs::write(&included, "[user]\n\tname = Included\n\temail = included@example.invalid\n").expect("written");
		sandbox.set(&folder, "include.path", &included);
		let decided = Sandbox::config_of(&folder);
		// the old values would land behind the line that includes the file, and win over it
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::DecidedElsewhere(String::from("Commit as the default identity")))
		);
		assert_eq!(Sandbox::config_of(&folder), decided);
		assert_eq!(
			sandbox.identity_in(&folder),
			Ok(ActiveIdentity::of(Some(b"Included"), Some(b"included@example.invalid"), None))
		);
	}

	#[test]
	fn identity_setup_test_undo_never_overwrites_the_first_of_two_old_emails_that_i_chose_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("chosen");
		Sandbox::config_with(&folder, b"[user]\n\temail = first@example.invalid\n\temail = second@example.invalid\n");
		let work = Identity::sample("Work", "work@example.invalid", None);
		let done = sandbox.pick(&folder, Some(&work));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		// a terminal gives the email a value of its own after the pick, and no undo was ever tried
		sandbox.set(&folder, "user.email", "first@example.invalid");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			(undone, sandbox.values_in(&folder, "--local", "user.email")),
			(Err(GitError::UndoStale(String::from("Commit as Work"))), vec![b"first@example.invalid".to_vec()])
		);
	}
}
