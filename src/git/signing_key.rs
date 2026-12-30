use {
	super::{Field, GitError, Login, Repository, Setting, Signing, Unreadable, signing::Wanted},
	crate::command::{Effect, Invocation, Program, Runner},
	serde::{Deserialize, Serialize},
	std::{
		ffi::OsStr,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// a key to sign with, as an identity or a config file holds it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SigningKey {
	/// the file of a key of openssh, which stands in the settings of the app as nothing but its name, because that is
	/// how it was saved before gpg was a choice
	Ssh(PathBuf),
	/// the fingerprint of a key of gpg
	Gpg { gpg: String },
}

impl<File: AsRef<Path>> From<File> for SigningKey {
	fn from(file: File) -> Self {
		Self::Ssh(file.as_ref().to_path_buf())
	}
}

impl SigningKey {
	/// what makes git sign every commit and every tag with this key, once it stands in one config file
	/// the format is always said, because a key of gpg would otherwise get the format of a file that git reads
	/// before, such as the one of a host
	pub(super) fn wanted(&self) -> Result<Vec<Wanted>, GitError> {
		let (format, key) = match self {
			Self::Ssh(key) => (&b"ssh"[..], Setting::whole(key)?),
			Self::Gpg { gpg } => (&b"openpgp"[..], gpg.clone().into_bytes()),
		};
		Ok(vec![
			(Setting::Format, Some(format.to_vec())),
			(Setting::SigningKey, Some(key)),
			(Setting::SignCommits, Some(b"true".to_vec())),
			(Setting::SignTags, Some(b"true".to_vec())),
		])
	}

	/// what tells the key from the others in a few signs: the name of its file, or the end of its number
	pub fn short(&self) -> String {
		match self {
			Self::Ssh(file) => {
				let name = file.file_name().unwrap_or_default().to_string_lossy();
				String::from(name.strip_suffix(".pub").unwrap_or(&name))
			}
			Self::Gpg { gpg } => {
				let start = gpg.char_indices().rev().nth(7).map_or(0, |(start, _)| start);
				String::from(&gpg[start..])
			}
		}
	}

	/// whether git's settings name this key
	pub fn is_named(&self, named: &[u8]) -> bool {
		match self {
			Self::Ssh(file) => file.as_os_str().as_bytes() == named,
			Self::Gpg { gpg } => GpgKey::ends_in(gpg, named),
		}
	}
}

/// a secret key of gpg that can sign
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpgKey {
	pub fingerprint: String,
	/// whose key it is, as a name with an address behind it
	pub person: String,
	/// the numbers of the key and of its subkeys, by each of which git's settings can name it
	numbers: Vec<String>,
}

impl GpgKey {
	const LIST: [&'static str; 4] = ["--batch", "--no-tty", "--with-colons", "--list-secret-keys"];

	/// what tells keys apart on screen, which is what gpg calls the long number of a key
	pub fn id(&self) -> &str {
		let start = self.fingerprint.len().saturating_sub(16);
		self.fingerprint.get(start..).unwrap_or(&self.fingerprint)
	}

	/// whether git's settings name this key, by a number of it or by a part of the name and address
	pub fn is_named(&self, named: &[u8]) -> bool {
		let mut numbers = self.numbers.iter();
		numbers.any(|number| Self::ends_in(number, named)) || {
			let named = String::from_utf8_lossy(named).to_lowercase();
			!named.is_empty() && self.person.to_lowercase().contains(&named)
		}
	}

	/// gpg takes a key by the end of its number, where `0x` can stand in front, and behind it a sign for exactly this one
	fn ends_in(number: &str, named: &[u8]) -> bool {
		let named = String::from_utf8_lossy(named).to_ascii_uppercase();
		let named = named.strip_suffix('!').unwrap_or(&named);
		let named = named.strip_prefix("0X").unwrap_or(named);
		named.len() >= 8 && number.ends_with(named)
	}

	/// the keys that can sign now, in the order of gpg
	/// a line is a record of fields between colons, and what follows the line of a key belongs to that key
	fn parse(listed: &[u8]) -> Option<Vec<Self>> {
		let mut keys = Vec::<(Self, bool)>::new();
		let mut is_usable = false;
		for line in listed.split(|byte| *byte == b'\n') {
			let fields = line.split(|byte| *byte == b':').collect::<Vec<_>>();
			let field = |place: usize| fields.get(place).copied().unwrap_or_default();
			let text = |place: usize| String::from_utf8_lossy(&Self::unescaped(field(place))).into_owned();
			let is_over = matches!(field(1), b"r" | b"e" | b"d" | b"i");
			if field(0) == b"sec" {
				is_usable = !is_over && !field(11).contains(&b'D');
				let key = Self { fingerprint: String::new(), person: String::new(), numbers: Vec::new() };
				keys.push((key, false));
			}
			// whatever stands in front of the first key belongs to none
			let Some((key, can_sign)) = keys.last_mut() else {
				continue;
			};
			match field(0) {
				b"sec" | b"ssb" => {
					key.numbers.push(text(4));
					// a number sign says that the secret half is not on this mac
					*can_sign |= is_usable && !is_over && field(11).contains(&b's') && field(14) != b"#";
				}
				b"fpr" => {
					let fingerprint = text(9);
					if key.fingerprint.is_empty() {
						key.fingerprint.clone_from(&fingerprint);
					}
					key.numbers.push(fingerprint);
				}
				b"uid" if key.person.is_empty() && !is_over => key.person = text(9),
				_ => {}
			}
		}
		let keys = keys.into_iter().filter(|(_, can_sign)| *can_sign);
		let is_number = |number: &str| number.len() >= 16 && number.bytes().all(|byte| byte.is_ascii_hexdigit());
		// the fingerprint goes into git's settings, so a key without a real one spoils the answer
		keys.map(|(key, _)| is_number(&key.fingerprint).then_some(key)).collect()
	}

	/// a colon or a line feed in a name stands there as a backslash, an x and its number
	fn unescaped(mut field: &[u8]) -> Vec<u8> {
		let mut plain = Vec::new();
		while let Some((first, rest)) = field.split_first() {
			let number = field.strip_prefix(br"\x").and_then(|rest| rest.get(..2));
			let number = number.and_then(|number| str::from_utf8(number).ok());
			let sign = number.and_then(|number| u8::from_str_radix(number, 16).ok());
			plain.push(sign.unwrap_or(*first));
			field = if sign.is_some() { &field[4..] } else { rest };
		}
		plain
	}
}

/// the programs of signing and of logging in that my own config names, which git then uses whatever the app chose
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnPrograms {
	/// the gpg, by its file or by a name to look for
	pub gpg: Option<PathBuf>,
	pub ssh_keygen: Option<PathBuf>,
	/// whether a command of my own logs in, which is not read, because it can hold a password
	pub logs_in: bool,
}

impl OwnPrograms {
	/// the programs that sign and check, as my own config names them for a folder that is no repository, without
	/// a word about what logs in
	pub(super) async fn of_signing(runner: &Runner, folder: &Path) -> Result<Self, GitError> {
		let options = [&Signing::NO_REPOSITORY[..], &Signing::PROGRAMS].concat();
		let asked = Invocation::git(Effect::Reads, folder, &options);
		let listed = Repository::answer(runner, asked).await?;
		let listed = listed.unwrap_or_default();
		let words = listed.split(|byte| *byte == 0).collect::<Vec<_>>();
		let mut programs = Self::default();
		let (entries, _) = words.as_chunks::<2>();
		for [_, entry] in entries {
			let (name, program) = Field::split_once(entry, b"\n").ok_or(GitError::Unreadable(Unreadable::Config))?;
			let program = Some(PathBuf::from(OsStr::from_bytes(program)));
			// of two names for one program git goes by the one that it reads last
			match name {
				b"gpg.ssh.program" => programs.ssh_keygen = program,
				_ => programs.gpg = program,
			}
		}
		Ok(programs)
	}
}

impl Signing {
	/// asks for the programs as the names of files, which is how git reads them
	const PROGRAMS: [&'static str; 6] = [
		"config",
		"--show-scope",
		"--null",
		"--type=path",
		"--get-regexp",
		r"^gpg\.(program|openpgp\.program|ssh\.program)$",
	];

	/// the programs that my own config names, and never the ones of a repository
	pub async fn own_programs(&self) -> Result<OwnPrograms, GitError> {
		let programs = OwnPrograms::of_signing(&self.runner, &self.folder).await?;
		let login = Login::scope(&self.runner, &self.folder, &Self::NO_REPOSITORY).await?;
		Ok(OwnPrograms { logs_in: login.is_some(), ..programs })
	}

	/// the secret keys that can sign, from the gpg that git uses, and none where that one is not installed
	pub async fn gpg_keys(&self, programs: &OwnPrograms) -> Result<Option<Vec<GpgKey>>, GitError> {
		let gpg = programs.gpg.as_deref().unwrap_or(Path::new("gpg"));
		if self.runner.gpg(gpg).is_none() {
			return Ok(None);
		}
		let program = Program::Gpg(gpg.into());
		let asked = Invocation::tool(program, Effect::Reads, &self.folder, &GpgKey::LIST);
		let listed = self.runner.answer_in_time(asked).await.map_err(GitError::Gpg)?;
		if !listed.succeeded() {
			return Err(GitError::Refused(listed));
		}
		let keys = GpgKey::parse(&listed.output);
		keys.map(Some).ok_or(GitError::Unreadable(Unreadable::GpgKeys))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{GpgKey, OwnPrograms, SigningKey},
		crate::{
			command::BinaryError,
			git::{Action, Done, GitError, Repository, Setting, SignsWith, Switch},
			sandbox::{Random, Sandbox},
		},
		std::{
			fs,
			path::{Path, PathBuf},
			time::{Duration, Instant},
		},
	};

	impl Sandbox {
		/// a script in the place of the gpg that my own config names
		pub(crate) fn gpg(&self, script: &str) -> PathBuf {
			let gpg = self.root().join("my gpg");
			fs::write(&gpg, format!("#!/bin/sh\n{script}\n")).expect("written");
			Self::make_executable(&gpg);
			self.configured_for_me("gpg.program", &gpg);
			gpg
		}

		/// one that lists these lines, signs with whatever it is told to, and writes down with what
		pub(crate) fn gpg_with(&self, listed: &str) -> PathBuf {
			fs::write(self.root().join("listed"), listed).expect("written");
			self.gpg(
				"case \"$*\" in\n*--list-secret-keys*) cat \"$HOME/../listed\";;\n*) echo \"$@\" >> \"$HOME/../signed\"; cat > /dev/null; echo '[GNUPG:] SIG_CREATED D 22 8 00 1700000000 X' >&2; echo '-----BEGIN PGP SIGNATURE-----'; echo; echo aaaa; echo '-----END PGP SIGNATURE-----';;\nesac",
			)
		}

		/// one that answers with these lines once the file that this returns is there
		pub(crate) fn gpg_that_waits(&self, listed: &str) -> PathBuf {
			fs::write(self.root().join("listed"), listed).expect("written");
			self.gpg(&format!("{}; cat \"$HOME/../listed\"", Self::waits_while("[ ! -e \"$HOME/../answer\" ]")));
			self.root().join("answer")
		}
	}

	impl GpgKey {
		pub(crate) const FINGERPRINT: &'static str = "0123456789ABCDEF0123456789ABCDEFE8E8E8E8E8E8E8E8";

		/// what gpg says about a key with only a subkey to sign with
		pub(crate) fn listed(fingerprint: &str, person: &str) -> String {
			let id = &fingerprint[fingerprint.len() - 16..];
			format!(
				"sec:u:255:22:{id}:1700000000:::u:::cSC:::+::ed25519:::0:\nfpr:::::::::{fingerprint}:\ngrp:::::::::AAAA:\nuid:u::::1700000000::BBBB::{person}::::::::::0:\nssb:u:255:22:1111222233334444:1700000000::::::s:::+::ed25519::\nfpr:::::::::99999999999999999999999999999999111122223333444A:\n"
			)
		}
	}

	#[test]
	fn parse_test_only_keys_that_can_sign_now_are_listed_with_their_real_names() {
		let line = |validity: &str, abilities: &str, secret: &str, number: usize| {
			let fingerprint = format!("{number:040X}");
			format!(
				"sec:{validity}:255:22:{number:016X}:1700000000:::u:::{abilities}:::{secret}::ed25519:::0:\nfpr:::::::::{fingerprint}:\nuid:{validity}::::1::B::Number {number}::::::::::0:\n"
			)
		};
		let listed = [
			String::from("tru::1:1700000000:0:3:1:5\n"),
			line("u", "scSC", "+", 1),
			line("e", "scSC", "+", 2),
			line("r", "scSC", "+", 3),
			line("u", "scSCD", "+", 4),
			// its secret half is somewhere else, and so is that of the next one, whose subkey is here
			line("u", "scSC", "#", 5),
			line("u", "cSC", "#", 6),
			String::from("ssb:u:255:22:00000000000000AA:1::::::s:::+::ed25519::\n"),
			// a subkey that expired is no help
			line("u", "cC", "+", 7),
			String::from("ssb:e:255:22:00000000000000BB:1::::::s:::+::ed25519::\n"),
			line("u", "ceCE", "+", 8),
			line("-", "sc", "+", 9),
		];
		let keys = GpgKey::parse(listed.concat().as_bytes()).expect("a list");
		let people = keys.iter().map(|key| &*key.person).collect::<Vec<_>>();
		assert_eq!(people, ["Number 1", "Number 6", "Number 9"]);
		let strange = "Ann\\x3a B\\x0a\\xzz \u{e9} \\";
		let listed = GpgKey::listed(GpgKey::FINGERPRINT, strange);
		let keys = GpgKey::parse(listed.as_bytes()).expect("a list");
		assert_eq!(keys[0].person, "Ann: B\n\\xzz \u{e9} \\");
		assert_eq!(keys[0].id(), "E8E8E8E8E8E8E8E8");
		assert_eq!(GpgKey::parse(b""), Some(Vec::new()));
		// a fingerprint that is none would go into git's settings
		let broken = listed.replace(GpgKey::FINGERPRINT, "--output=/x");
		assert_eq!(GpgKey::parse(broken.as_bytes()), None);
	}

	#[test]
	fn parse_test_no_input_makes_it_stumble() {
		let mut random = Random(87);
		let whole = GpgKey::listed(GpgKey::FINGERPRINT, "A <a@b>").into_bytes();
		for round in 0..3000 {
			let mut listed = whole.clone();
			listed.truncate(whole.len() * (round % 100) / 100);
			listed.extend(random.bytes(b"secfprssbuid:\\x3a\n#+\xFF\0", 60));
			GpgKey::parse(&listed);
		}
	}

	#[test]
	fn is_named_test_every_way_to_name_a_key_means_this_one_and_no_other() {
		let listed = GpgKey::listed(GpgKey::FINGERPRINT, "Me <me@example.invalid>");
		let key = GpgKey::parse(listed.as_bytes()).expect("a list").remove(0);
		for named in [
			GpgKey::FINGERPRINT,
			"E8E8E8E8E8E8E8E8",
			"0xe8e8e8e8",
			"E8E8E8E8!",
			"1111222233334444",
			"me@example.invalid",
			"<ME@example.invalid>",
			"Me <me@example.invalid>",
		] {
			assert!(key.is_named(named.as_bytes()), "{named}");
		}
		for named in ["", "E8", "D8E8E8E8", "you@example.invalid", "/keys/id.pub", "!"] {
			assert!(!key.is_named(named.as_bytes()), "{named}");
		}
	}

	#[test]
	fn gpg_keys_test_one_that_is_missing_hangs_or_is_named_by_a_repository_is_no_way_in() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let programs = || smol::block_on(signing.own_programs()).expect("programs");
		let keys = |programs: &OwnPrograms| smol::block_on(signing.gpg_keys(programs));
		assert_eq!((programs(), keys(&programs())), (OwnPrograms::default(), Ok(None)));
		// the folder of the app can lie in a repository
		let planted = sandbox.root().join("planted");
		fs::write(&planted, "#!/bin/sh\ntouch \"$HOME/ran\"\n").expect("written");
		Sandbox::make_executable(&planted);
		sandbox.git(sandbox.root(), &["init", "--quiet"]);
		sandbox.set(sandbox.root(), "gpg.program", &planted);
		assert_eq!(keys(&programs()), Ok(None));
		assert!(!sandbox.root().join("home/ran").exists());
		sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Me"));
		assert_eq!(keys(&programs()).map(|keys| keys.map(|keys| keys.len())), Ok(Some(1)));
		sandbox.gpg("exit 2");
		assert!(matches!(keys(&programs()), Err(GitError::Refused(_))));
		sandbox.gpg("sleep 600");
		let start = Instant::now();
		assert_eq!(keys(&programs()), Err(GitError::Gpg(BinaryError::Hangs)));
		assert!(start.elapsed() < Duration::from_secs(60));
	}

	#[test]
	fn own_programs_test_command_that_logs_in_is_noticed_and_never_written_into_the_log() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("core.sshCommand", "sshpass -p HUNTER2 ssh");
		sandbox.empty_the_log();
		let programs = smol::block_on(sandbox.signing().own_programs()).expect("programs");
		assert!(programs.logs_in);
		assert!(!sandbox.log_holds(b"HUNTER2"));
	}

	#[test]
	fn setup_test_from_gpg_to_ssh_and_back_leaves_my_config_as_it_was_to_the_byte() {
		let sandbox = Sandbox::new();
		let gpg = sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Me"));
		let config = sandbox.root().join("home/.gitconfig");
		let start = format!(
			"# mine\n[user]\n\tname = Me\n\temail = me@example.invalid\n\tsigningkey = E8E8E8E8E8E8E8E8\n[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = {}\n[pull]\n\trebase = false\n",
			gpg.display()
		);
		fs::write(&config, &start).expect("written");
		let folder = sandbox.committed("signs", &[("file", b"1\n")]);
		let signing = sandbox.signing();
		let committer = || smol::block_on(signing.committer()).expect("a committer");
		assert_eq!(committer().signs_with(), Some(SignsWith::Gpg(Some(b"E8E8E8E8E8E8E8E8"))));
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let signers = sandbox.root().join("signers");
		let setup = smol::block_on(signing.setup(&key, &signers)).expect("a setup");
		assert!(setup.leaves_gpg);
		let done = smol::block_on(signing.set_up(&setup)).expect("written");
		assert!(matches!(done, Done::Configured(_)));
		assert_eq!(committer().signs_with(), Some(SignsWith::SshFile(&key)));
		assert!(committer().is_on(Setting::SignTags));
		let kept = fs::read_to_string(&config).expect("readable");
		assert!(kept.contains(&format!("program = {}\n", gpg.display())), "{kept}");
		smol::block_on(signing.undo(None)).expect("undone");
		assert_eq!(fs::read_to_string(&config).expect("readable"), start);
		// and what was there signs again, without anything of openssh
		sandbox.commit(&folder, "file", "2\n");
		let signed = fs::read_to_string(sandbox.root().join("signed")).expect("gpg signed");
		assert!(signed.contains("E8E8E8E8E8E8E8E8"), "{signed}");
	}

	#[test]
	fn setup_test_key_of_gpg_signs_also_where_another_file_says_ssh() {
		let sandbox = Sandbox::new();
		sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Me"));
		let signing = sandbox.signing();
		let gpg = SigningKey::Gpg { gpg: String::from(GpgKey::FINGERPRINT) };
		let signers = Path::new("/signers");
		let set_up = || {
			let setup = smol::block_on(signing.setup(gpg.clone(), signers)).expect("a setup");
			smol::block_on(signing.set_up(&setup)).expect("written");
		};
		let format = || sandbox.values_in(sandbox.root(), "--global", "gpg.format");
		sandbox.configured_for_me("gpg.format", "ssh");
		set_up();
		// the format is always said, because a file that git reads beside this one, such as the one of a host,
		// would otherwise lend its own to the key, and nobody needs the list of allowed signers for gpg
		assert_eq!(format(), [b"openpgp"]);
		assert!(!sandbox.settings_of_mine().iter().any(|set| set.contains("allowedsigners")));
		let folder = sandbox.repository("says ssh");
		sandbox.set(&folder, "gpg.format", "ssh");
		let repository = sandbox.open(&folder);
		let setup = smol::block_on(repository.signing_setup(gpg.clone())).expect("a setup");
		sandbox.apply(&folder, Action::Configure(setup)).expect("written");
		let committer = |repository: &Repository| {
			let committer = smol::block_on(repository.committer()).expect("a committer");
			committer.signs_with() == Some(SignsWith::Gpg(Some(GpgKey::FINGERPRINT.as_bytes())))
		};
		assert!(committer(&repository));
		sandbox.configured_for_me("gpg.format", "ssh");
		let other = sandbox.open(&sandbox.repository("says nothing"));
		let setup = smol::block_on(other.signing_setup(gpg.clone())).expect("a setup");
		sandbox.apply(other.folder(), Action::Configure(setup)).expect("written");
		assert!(committer(&other));
	}

	#[test]
	fn switch_test_what_gpg_signs_by_itself_is_switched_without_any_key_in_the_settings() {
		let sandbox = Sandbox::new();
		sandbox.gpg_with("");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.switch(Switch::Tags, true)).expect("a setup");
		smol::block_on(signing.set_up(&setup)).expect("written");
		let committer = smol::block_on(signing.committer()).expect("a committer");
		assert_eq!(committer.signs_with(), Some(SignsWith::Gpg(None)));
		assert!(committer.is_on(Setting::SignTags));
	}

	#[test]
	fn signing_key_test_settings_from_before_gpg_was_a_choice_are_still_read() {
		let old = serde_json::from_str::<SigningKey>("\"/keys/id.pub\"");
		let ssh = SigningKey::from("/keys/id.pub");
		assert_eq!(old.expect("readable"), ssh);
		let gpg = SigningKey::Gpg { gpg: String::from(GpgKey::FINGERPRINT) };
		for key in [ssh, gpg] {
			let written = serde_json::to_string(&key).expect("written");
			assert_eq!(serde_json::from_str::<SigningKey>(&written).expect("read"), key);
		}
	}

	/// what my own config holds after a key of openssh took the place of the one of gpg and an undo
	fn after_ssh_and_undo(start: &str) -> String {
		let sandbox = Sandbox::new();
		let config = sandbox.root().join("home/.gitconfig");
		fs::write(&config, start).expect("written");
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.setup(&key, Path::new("/signers"))).expect("a setup");
		smol::block_on(signing.set_up(&setup)).expect("written");
		smol::block_on(signing.undo(None)).expect("undone");
		fs::read_to_string(&config).expect("readable")
	}

	#[test]
	fn undo_test_what_i_wrote_beside_the_gpg_key_comes_back_with_it() {
		let start = "[user]\n\tsigningkey = E8E8E8E8E8E8E8E8 # the one on the yubikey\n[commit]\n\tgpgsign = true\n";
		assert_eq!(after_ssh_and_undo(start), start);
	}

	#[test]
	fn undo_test_two_switches_that_are_spelled_differently_both_come_back_as_they_were() {
		let start = "[user]\n\tsigningkey = E8E8E8E8E8E8E8E8\n[commit]\n\tgpgsign = true\n[tag]\n\tgpgSign = false\n";
		assert_eq!(after_ssh_and_undo(start), start);
	}

	#[test]
	fn signing_setup_test_gpg_key_of_one_repository_signs_on_after_my_own_config_moves_to_ssh() {
		let sandbox = Sandbox::new();
		sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Me"));
		let folder = sandbox.committed("keeps gpg", &[("file", b"1\n")]);
		let repository = sandbox.open(&folder);
		let gpg = SigningKey::Gpg { gpg: String::from(GpgKey::FINGERPRINT) };
		let setup = smol::block_on(repository.signing_setup(gpg)).expect("a setup");
		sandbox.apply(&folder, Action::Configure(setup)).expect("written");
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.setup(&key, Path::new("/signers"))).expect("a setup");
		smol::block_on(signing.set_up(&setup)).expect("written");
		let committer = smol::block_on(repository.committer()).expect("a committer");
		assert_eq!(committer.signs_with(), Some(SignsWith::Gpg(Some(GpgKey::FINGERPRINT.as_bytes()))));
	}
}
