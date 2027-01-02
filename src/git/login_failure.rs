use {
	super::{Failure, KeyText, Login, Repository, host_keys::Identities},
	crate::command::{Effect, Invocation, Outcome, Program, Runner, ShellWord},
	std::{
		fmt::{self, Display, Formatter},
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// a key that openssh offers to a host, with its kind where the public half lies beside it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferedKey {
	pub file: PathBuf,
	pub kind: Option<String>,
}

impl OfferedKey {
	/// nothing where neither half is there, which openssh then passes over
	pub(super) fn in_file(file: PathBuf) -> Option<Self> {
		let mut public = file.clone().into_os_string();
		public.push(".pub");
		let text = [Path::new(&public), &file].into_iter().find_map(KeyText::in_file);
		let is_there = file.is_file() || Path::new(&public).is_file();
		is_there.then(|| Self { kind: text.map(|text| String::from(text.key_type())), file })
	}

	/// whether the private half has a passphrase, which openssh says nothing about where it can't ask for it
	async fn is_locked(&self, folder: &Path, runner: &Runner) -> bool {
		let options = ["-y", "-P", ""];
		let asked = Invocation::tool(Program::SshKeygen, Effect::Reads, folder, &options);
		let answer = runner.answer_in_time(asked.option("-f", &self.file)).await;
		answer.is_ok_and(|answer| {
			let words = String::from_utf8_lossy(&answer.errors);
			matches!(Unusable::parse(&words), Some((_, Unusable::Locked)))
		})
	}
}

impl Display for OfferedKey {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		write!(formatter, "\u{201c}{}\u{201d}", self.file.display())?;
		match &self.kind {
			Some(kind) => write!(formatter, " ({kind})"),
			None => Ok(()),
		}
	}
}

/// why openssh can't use a key that is there
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unusable {
	/// it has a passphrase, which only a terminal can ask for
	Locked,
	/// others can read it, and openssh uses none like that
	OpenToOthers,
	/// it is damaged, closed for me or only the public half
	Unreadable,
}

impl Unusable {
	/// the first key that openssh complains about, by its file
	fn parse(words: &str) -> Option<(PathBuf, Self)> {
		words.lines().find_map(|line| {
			let line = line.trim_end().strip_prefix("Load key \"")?;
			let (file, why) = line.rsplit_once("\": ")?;
			let why = match why {
				"bad permissions" => Self::OpenToOthers,
				why if why.starts_with("incorrect passphrase") => Self::Locked,
				_ => Self::Unreadable,
			};
			Some((PathBuf::from(file), why))
		})
	}
}

/// why a login with ssh failed, as far as the words of openssh tell it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginFailure {
	/// the host let nobody in with a key
	Refused {
		host: String,
		/// the keys that openssh has for this host, and nothing where that can't be said
		keys: Option<Vec<OfferedKey>>,
		/// whether openssh said that the host takes no key of this kind
		is_kind: bool,
	},
	/// the one key that the repository or the host is to log in with is not there
	KeyGone { host: String, file: PathBuf },
	/// openssh could not use this key by itself, and the host may well know it
	KeyUnusable { host: String, file: PathBuf, why: Unusable },
	/// the config of openssh, in this file, holds an option that only the one of apple knows
	OnlyAtApple { file: String },
}

/// who said no, as openssh writes it in front of its refusal
#[derive(Clone, Debug, PartialEq, Eq)]
struct Refusal {
	/// the host with the name of the login in front, where openssh says it
	login: String,
	is_kind: bool,
}

impl Refusal {
	/// only a line of openssh itself counts, and what a server says about itself has another start
	fn parse(words: &str) -> Option<Self> {
		let login = words.lines().find_map(|line| {
			let (login, why) = line.trim_end().split_once(": Permission denied (")?;
			let methods = why.strip_suffix(").")?;
			let mut methods = methods.split(',');
			(LoginFailure::is_login(login) && methods.any(|method| method == "publickey")).then(|| String::from(login))
		})?;
		let is_kind = ["no mutual signature algorithm", "no mutual signature supported"]
			.iter()
			.any(|complaint| words.contains(complaint));
		Some(Self { login, is_kind })
	}

	fn host(&self) -> &str {
		self.login.rsplit_once('@').map_or(&self.login, |(_, host)| host)
	}
}

impl LoginFailure {
	/// what helps where the option of apple is in the way
	const IGNORES: &'static str = "IgnoreUnknown UseKeychain";
	/// how many places a repository can speak to before the search for the one that refused ends
	const PLACES: usize = 10;

	/// letters, digits and the few signs of a host, a name in front of it and a port
	fn is_login(login: &str) -> bool {
		let is_sign = |byte: u8| byte.is_ascii_alphanumeric() || b".-_@:[]".contains(&byte);
		!login.is_empty() && !login.starts_with('-') && login.bytes().all(is_sign)
	}

	/// what an address says to openssh, and nothing for one that is no address of ssh
	fn place(address: &str) -> Option<String> {
		let place = match address.split_once("://") {
			Some(("ssh" | "git+ssh" | "ssh+git", rest)) => {
				format!("ssh://{}", rest.split('/').next().unwrap_or_default())
			}
			Some(_) => return None,
			None => {
				// an address in brackets has colons of its own
				let end = address.find("]:").map(|end| end + 1);
				let (login, _) = address.split_at(end.or_else(|| address.find(':'))?);
				login.replace(['[', ']'], "")
			}
		};
		Self::is_login(place.strip_prefix("ssh://").unwrap_or(&place)).then_some(place)
	}

	/// what a refused command of git says about the login, where the addresses are the ones it can have spoken to
	/// what git logged in with is only asked for where a login failed, and it can be that nobody can say
	async fn of(
		outcome: &Outcome,
		addresses: &[String],
		login: impl Future<Output = Option<Login>>,
		folder: &Path,
		runner: &Runner,
	) -> Option<Self> {
		let words = Self::words(outcome);
		if let Some(file) = Self::only_at_apple(&words) {
			return Some(Self::OnlyAtApple { file });
		}
		let refusal = Refusal::parse(&words)?;
		let host = String::from(refusal.host());
		if let Some((file, why)) = Unusable::parse(&words) {
			return Some(Self::KeyUnusable { host, file, why });
		}
		let keys = match login.await {
			Some(Login::Key(key)) => match OfferedKey::in_file(key.file().to_path_buf()) {
				Some(key) => Some(vec![key]),
				None => {
					let file = key.file().to_path_buf();
					return Some(Self::KeyGone { host, file });
				}
			},
			Some(Login::Default) if Login::scope(runner, folder, &[]).await == Ok(None) => {
				match Self::offered(&refusal, addresses, folder, runner).await {
					Some(Err(file)) => return Some(Self::KeyGone { host, file }),
					offered => offered.and_then(Result::ok),
				}
			}
			// what a command that the app did not write logs in with can't be said
			_ => None,
		};
		// where the host does not take keys of this kind, a passphrase would not help
		for key in keys.iter().flatten().filter(|_| !refusal.is_kind) {
			if key.is_locked(folder, runner).await {
				let (file, why) = (key.file.clone(), Unusable::Locked);
				return Some(Self::KeyUnusable { host, file, why });
			}
		}
		Some(Self::Refused { host, keys, is_kind: refusal.is_kind })
	}

	/// what openssh said, where jj puts a word of its own in front of every line of git, and more than one into a line
	fn words(outcome: &Outcome) -> String {
		let words = String::from_utf8_lossy(&outcome.errors);
		words.replace("\rgit: ", "\n").replace("\ngit: ", "\n")
	}

	fn only_at_apple(words: &str) -> Option<String> {
		words.lines().find_map(|line| {
			let (place, option) = line.trim_end().split_once(": Bad configuration option: ")?;
			let (file, _) = place.rsplit_once(": line ")?;
			option.eq_ignore_ascii_case("UseKeychain").then(|| String::from(file))
		})
	}

	/// the keys that the chosen openssh has for the host that refused, or the file of the one key that it is to use
	/// alone and that is gone, as the key of a host can be
	/// the refusal names the host as it is called on the network, and what the config of openssh says about it can
	/// stand under another name, so the addresses are asked about first
	async fn offered(
		refusal: &Refusal,
		addresses: &[String],
		folder: &Path,
		runner: &Runner,
	) -> Option<Result<Vec<OfferedKey>, PathBuf>> {
		let mut places = addresses.iter().filter_map(|address| Self::place(address)).collect::<Vec<_>>();
		places.sort();
		places.dedup();
		places.truncate(Self::PLACES);
		places.push(refusal.login.clone());
		for place in places {
			let options = ["-G"];
			let asked = Invocation::tool(Program::Ssh, Effect::Reads, folder, &options);
			// nothing in it can look like an option
			let answer = runner.answer_in_time(asked.option("--", &place)).await.ok()?;
			let answer = String::from_utf8_lossy(&answer.output);
			let said = |name: &str| Identities::said(&answer, name);
			let (user, host) = (said("user").concat(), said("hostname").concat());
			let is_this = [&host, &format!("{user}@{host}")].contains(&&refusal.login);
			if !is_this && place != refusal.login {
				continue;
			}
			let files = said("identityfile");
			// openssh fills in these parts itself and tells only how they were written
			let is_filled_in = |file: &String| file.contains('%') || file.contains("${");
			if files.iter().any(is_filled_in) {
				return None;
			}
			let files = files.into_iter().filter_map(|file| {
				Some(match file.strip_prefix("~/") {
					Some(inside) => runner.home()?.join(inside),
					None => PathBuf::from(file),
				})
			});
			let files = files.collect::<Vec<_>>();
			let keys = files.iter().cloned().filter_map(OfferedKey::in_file);
			let keys = keys.collect::<Vec<_>>();
			// openssh passes over a key that is gone, and with nothing else to try it has none at all
			return Some(match (&files[..], said("identitiesonly").concat() == "yes") {
				([file], true) if keys.is_empty() => Err(file.clone()),
				_ => Ok(keys),
			});
		}
		None
	}

	/// the line that helps, where one does
	pub fn command(&self) -> Option<String> {
		match self {
			Self::OnlyAtApple { .. } => Some(String::from(Self::IGNORES)),
			Self::KeyUnusable { file, why, .. } => {
				let file = ShellWord(file.as_os_str().as_bytes());
				match why {
					Unusable::Locked => Some(format!("ssh-add -- {file}")),
					Unusable::OpenToOthers => Some(format!("chmod 600 {file}")),
					Unusable::Unreadable => None,
				}
			}
			Self::Refused { .. } | Self::KeyGone { .. } => None,
		}
	}

	/// a refusal of git with what it says about the login, and any other error as it is
	pub(super) async fn explain(
		error: Failure,
		addresses: &[String],
		login: impl Future<Output = Option<Login>>,
		folder: &Path,
		runner: &Runner,
	) -> Failure {
		let Failure::Refused(outcome) = &error else {
			return error;
		};
		match Self::of(outcome, addresses, login, folder, runner).await {
			Some(failure) => Failure::LoginFailed { failure, refusal: Box::new(error) },
			None => error,
		}
	}

	/// whether the words are worth a look, which costs nothing for all the refusals that have another reason
	pub(super) fn is_in(outcome: &Outcome) -> bool {
		let words = Self::words(outcome);
		Refusal::parse(&words).is_some() || Self::only_at_apple(&words).is_some()
	}
}

impl Display for LoginFailure {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let (host, keys, is_kind) = match self {
			Self::Refused { host, keys, is_kind } => (host, keys, is_kind),
			Self::KeyGone { host, file } => {
				return write!(
					formatter,
					"The key \u{201c}{}\u{201d} for {host} is gone. Choose another one in the repository's Settings or in the Hosts tab of Preferences. Gooey won't try another key on its own.",
					file.display()
				);
			}
			Self::KeyUnusable { host, file, why } => {
				let file = file.display();
				return match why {
					Unusable::Locked => write!(
						formatter,
						"{host} didn't let you in. The key \u{201c}{file}\u{201d} has a passphrase, and you can't type it here, so the key has to be in the SSH agent. Run this in Terminal, type the passphrase, and try again. If {host} still refuses, add the public key to your account there."
					),
					Unusable::OpenToOthers => write!(
						formatter,
						"SSH couldn't log in to {host} with the key \u{201c}{file}\u{201d}. Others can read this private key, and SSH won't use a key like that. Run this in Terminal so only you can read it, then try again."
					),
					Unusable::Unreadable => write!(
						formatter,
						"SSH couldn't log in to {host} with the key \u{201c}{file}\u{201d} because it can't read a private key from that file. Either the file is damaged, it only has the public key, or you're not allowed to read it."
					),
				};
			}
			Self::OnlyAtApple { file } => {
				return write!(
					formatter,
					"The OpenSSH chosen in Preferences fails on UseKeychain in \u{201c}{file}\u{201d}. Only Apple's OpenSSH knows that option. Add this line at the top of that file and the others skip it."
				);
			}
		};
		match keys.as_deref() {
			None => write!(formatter, "{host} didn't let you in with the SSH key for this login.")?,
			Some([]) => write!(formatter, "{host} asks for an SSH key, but there's none where SSH looks for one.")?,
			Some([key]) => write!(formatter, "{host} didn't accept the key {key}.")?,
			Some(keys) => {
				let keys = keys.iter().map(OfferedKey::to_string).collect::<Vec<_>>();
				write!(formatter, "{host} didn't accept any of the keys SSH has for it: {}.", keys.join(", "))?;
			}
		}
		formatter.write_str(if *is_kind {
			" SSH says this host doesn't take keys of this type. Choose one of another type"
		} else {
			" Add the public key to your account there, or choose another one"
		})?;
		formatter.write_str(
			" in the repository's Settings, in the Hosts tab of Preferences or in ~/.ssh/config. Gooey won't try another key on its own.",
		)
	}
}

impl Repository {
	/// a refusal of git, with the host and the key in plain words where a login failed
	pub(super) async fn explained(&self, outcome: Outcome) -> Failure {
		if !LoginFailure::is_in(&outcome) {
			return Failure::Refused(outcome);
		}
		// with the names that my own settings give to addresses already put in
		let listed = Invocation::git(Effect::Reads, &self.folder, &["remote", "--verbose"]);
		let listed = self.runner.run(listed).await.map(|listed| listed.output);
		let listed = listed.unwrap_or_default();
		let listed = String::from_utf8_lossy(&listed);
		let addresses = listed.lines().filter_map(|line| {
			let (_, address) = line.split_once('\t')?;
			let (address, _) = address.rsplit_once(" (")?;
			Some(String::from(address))
		});
		let addresses = addresses.collect::<Vec<_>>();
		let login = async { self.login().await.ok() };
		let error = Failure::Refused(outcome);
		LoginFailure::explain(error, &addresses, login, &self.folder, &self.runner).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{LoginFailure, OfferedKey, Refusal, Unusable},
		crate::{
			command::{Effect, Invocation, Program},
			git::{Action, Failure, Repository, SigningKey},
			sandbox::Sandbox,
			vcs::Tool,
		},
		smol::future,
		std::{fs, path::PathBuf},
	};

	impl Sandbox {
		/// a script in the place of ssh, which refuses every login in these words and answers what it would use
		fn refusing(&self, words: &str, uses: &str) -> PathBuf {
			fs::write(self.root().join("words"), words).expect("written");
			fs::write(self.root().join("uses"), uses).expect("written");
			self.openssh(
				"refusing",
				"echo \"$@\" >> \"$HOME/../asked\"\ncase \"$1\" in -G) cat \"$HOME/../uses\";; *) cat \"$HOME/../words\" >&2; exit 255;; esac",
				None,
			)
		}

		/// what comes of a fetch from this address
		fn refused_at(&self, address: &str, words: &str, uses: &str) -> Failure {
			let folder = self.root().join("refused");
			if !folder.exists() {
				self.committed("refused", &[("file", b"1\n")]);
			}
			self.set(&folder, "remote.origin.url", address);
			let runner = self.logging_in_with(&self.refusing(words, uses));
			let repository = smol::block_on(Repository::open(&folder, runner, &[])).expect("opens");
			let fetched = smol::block_on(repository.apply(Action::Fetch(Default::default())));
			fetched.expect_err("nobody gets in")
		}
	}

	const REFUSED: &str = "git@github.example: Permission denied (publickey).\r\n";

	#[test]
	fn explained_test_host_and_key_are_named_for_every_way_to_write_an_address() {
		for address in [
			"git@github.example:me/repository.git",
			"ssh://git@github.example:2222/me/repository.git",
			"work:me/repository.git",
		] {
			let sandbox = Sandbox::new();
			let keys = sandbox.root().join("home/.ssh");
			sandbox.key(&keys, "id_ed25519", "ed25519", "");
			let uses = "host x\nuser git\nhostname github.example\nport 22\nidentityfile ~/.ssh/id_rsa\nidentityfile ~/.ssh/id_ed25519\n";
			let refusal = sandbox.refused_at(address, REFUSED, uses);
			let key = OfferedKey { file: keys.join("id_ed25519"), kind: Some(String::from("ssh-ed25519")) };
			let expected =
				LoginFailure::Refused { host: String::from("github.example"), keys: Some(vec![key]), is_kind: false };
			assert_eq!(refusal.login_failure(), Some(&expected), "{address}");
			let (said, _) = refusal.remark().expect("words");
			let file = keys.join("id_ed25519");
			let named = format!("github.example didn't accept the key \u{201c}{}\u{201d} (ssh-ed25519).", file.display());
			assert!(
				said.starts_with(&named)
					&& said.contains("Add the public key to your account there")
					&& !said.contains("this type"),
				"{said}"
			);
			// git's own words are still there, and the address that git was given is the one that was asked about
			assert!(refusal.is_from_tool());
			let asked = fs::read_to_string(sandbox.root().join("asked")).expect("asked");
			let place = address.trim_end_matches("/me/repository.git");
			let place = place.trim_end_matches(":me/repository.git");
			assert!(asked.contains(&format!("-G -- {place}\n")), "{asked}");
		}
	}

	#[test]
	fn explained_test_refusal_for_another_reason_is_never_called_a_refused_key() {
		for words in [
			"ERROR: Repository not found.\nfatal: Could not read from remote repository.\n",
			"Host key verification failed.\r\n",
			"@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@\nHost key verification failed.\n",
			"ssh: connect to host github.example port 22: Network is unreachable\r\n",
			"ssh: Could not resolve hostname github.example: nodename nor servname provided\r\n",
			"git@github.example: Permission denied (password,keyboard-interactive).\r\n",
			"remote: git@github.example: Permission denied (publickey).\n",
			"\x1b[31mgit@evil: Permission denied (publickey).\n",
			"a b: Permission denied (publickey).\n",
			"-oProxyCommand=evil: Permission denied (publickey).\n",
			"/home/x/file: Permission denied\n",
			"config: line 3: Bad configuration option: other\r\n",
		] {
			let sandbox = Sandbox::new();
			let refusal = sandbox.refused_at("git@github.example:me/r.git", words, "");
			assert!(matches!(refusal, Failure::Refused(_)), "{words:?}: {refusal:?}");
		}
	}

	#[test]
	fn explained_test_kind_is_only_blamed_where_openssh_blames_it_and_a_missing_key_is_named() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id_work", "ed25519", "");
		let words = format!("sign_and_send_pubkey: no mutual signature supported\r\n{REFUSED}");
		let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/nothing\n";
		let address = "git@github.example:me/r.git";
		let (said, _) =
			sandbox.refused_at(address, &words, uses).remark().map(|(said, cause)| (said, cause.clone())).expect("words");
		assert!(said.contains("SSH says this host doesn't take keys of this type"), "{said}");
		// adding a key that the host does not take would not help
		assert!(!said.contains("Add the public key"), "{said}");
		assert!(said.contains("there's none where SSH looks for one"), "{said}");
		// the key of the repository counts before anything that the config of openssh says
		let folder = sandbox.root().join("refused");
		sandbox.log_in_with(&folder, &key).expect("written");
		let refusal = sandbox.refused_at(address, REFUSED, uses);
		let Some(LoginFailure::Refused { keys: Some(offered), .. }) = refusal.login_failure() else {
			panic!("{refusal:?}");
		};
		assert_eq!(offered[0].file, keys.join("id_work"));
		fs::remove_file(keys.join("id_work")).expect("removed");
		fs::remove_file(&key).expect("removed");
		let refusal = sandbox.refused_at(address, REFUSED, uses);
		assert!(matches!(refusal.login_failure(), Some(LoginFailure::KeyGone { .. })), "{refusal:?}");
	}

	#[test]
	fn explained_test_one_key_that_openssh_is_to_use_alone_and_that_is_gone_is_named() {
		let sandbox = Sandbox::new();
		let address = "git@github.example:me/r.git";
		let named = "user git\nhostname github.example\nidentityfile /keys/id_host\n";
		// the key of a host, which openssh keeps to whatever else it could find
		let alone = format!("{named}identitiesonly yes\n");
		let refusal = sandbox.refused_at(address, REFUSED, &alone);
		let expected = LoginFailure::KeyGone { host: String::from("github.example"), file: PathBuf::from("/keys/id_host") };
		assert_eq!(refusal.login_failure(), Some(&expected));
		assert_eq!(
			expected.to_string(),
			"The key \u{201c}/keys/id_host\u{201d} for github.example is gone. Choose another one in the repository's Settings or in the Hosts tab of Preferences. Gooey won't try another key on its own."
		);
		// without that word openssh goes on to the agent, and with two keys named it is not one key that is gone
		for uses in [format!("{named}identitiesonly no\n"), format!("{alone}identityfile /keys/other\n")] {
			let refusal = sandbox.refused_at(address, REFUSED, &uses);
			let Some(LoginFailure::Refused { keys, .. }) = refusal.login_failure() else {
				panic!("{refusal:?}");
			};
			assert_eq!(keys.as_deref(), Some(&[][..]), "{uses}");
			let (said, _) = refusal.remark().expect("words");
			assert!(
				said.ends_with("in the repository's Settings, in the Hosts tab of Preferences or in ~/.ssh/config. Gooey won't try another key on its own."),
				"{said}"
			);
		}
	}

	#[test]
	fn explained_test_key_of_a_command_that_somebody_else_wrote_is_not_guessed() {
		let sandbox = Sandbox::new();
		sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		sandbox.configured_for_me("core.sshCommand", "ssh -v");
		let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/id\n";
		let refusal = sandbox.refused_at("git@github.example:me/r.git", REFUSED, uses);
		assert!(matches!(refusal.login_failure(), Some(LoginFailure::Refused { keys: None, .. })), "{refusal:?}");
	}

	#[test]
	fn explained_test_option_of_apple_is_explained_with_the_line_that_helps() {
		let sandbox = Sandbox::new();
		let words = "/Users/me/.ssh/config: line 3: Bad configuration option: usekeychain\r\n/Users/me/.ssh/config: terminating, 1 bad configuration options\r\n";
		let refusal = sandbox.refused_at("git@github.example:me/r.git", words, "");
		let failure = refusal.login_failure().expect("a reason");
		assert!(failure.to_string().contains("/Users/me/.ssh/config"));
		assert_eq!(failure.command().as_deref(), Some("IgnoreUnknown UseKeychain"));
	}

	#[test]
	fn clone_to_test_refused_key_is_named_for_a_clone_too() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		sandbox.key(&keys, "id", "ed25519", "");
		let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/id\n";
		let runner = sandbox.logging_in_with(&sandbox.refusing(REFUSED, uses));
		let target = sandbox.root().join("clone");
		for tool in [Tool::Git, Tool::Jj] {
			let clone = Repository::clone_to("work:me/r.git", &target, tool, &runner, future::pending());
			let refusal = smol::block_on(clone).expect_err("refused");
			let Some(LoginFailure::Refused { keys: Some(offered), .. }) = refusal.login_failure() else {
				panic!("{refusal:?}");
			};
			assert_eq!(offered[0].file, keys.join("id"));
			assert!(!target.exists());
		}
	}

	#[test]
	fn clone_to_test_refused_key_is_still_named_once_a_host_signs_with_a_key_of_its_own() {
		let sandbox = Sandbox::with_own_ssh();
		// the condition that this puts into my own config is the app's own, and names no command that logs in
		let signs = SigningKey::from(sandbox.root().join("home/.ssh/id_signs.pub"));
		sandbox.sign_on("tangled.org", Some(signs)).expect("written");
		let uses = "user git\nhostname github.example\nidentityfile /keys/id_host\nidentitiesonly yes\n";
		let runner = sandbox.logging_in_with(&sandbox.refusing(REFUSED, uses));
		let target = sandbox.root().join("clone");
		let address = "git@github.example:me/r.git";
		let clone = Repository::clone_to(address, &target, Tool::Git, &runner, future::pending());
		let refusal = smol::block_on(clone).expect_err("refused");
		let expected = LoginFailure::KeyGone { host: String::from("github.example"), file: PathBuf::from("/keys/id_host") };
		assert_eq!(refusal.login_failure(), Some(&expected));
	}

	#[test]
	fn clone_to_test_command_that_my_config_has_for_that_folder_is_not_mistaken_for_the_usual_key() {
		let sandbox = Sandbox::new();
		sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let command = sandbox.root().join("work settings");
		fs::write(&command, "[core]\n\tsshCommand = ssh -i /keys/id_work\n").expect("written");
		let work = sandbox.root().canonicalize().expect("a folder");
		let config = format!("[includeIf \"gitdir:{}/work/\"]\n\tpath = {}\n", work.display(), command.display());
		fs::write(sandbox.root().join("home/.gitconfig"), config).expect("written");
		fs::create_dir(work.join("work")).expect("a folder");
		let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/id\n";
		let runner = sandbox.logging_in_with(&sandbox.refusing(REFUSED, uses));
		let target = work.join("work/clone");
		let address = "git@github.example:me/r.git";
		let clone = Repository::clone_to(address, &target, Tool::Git, &runner, future::pending());
		let refusal = smol::block_on(clone).expect_err("refused");
		let asked = fs::read_to_string(sandbox.root().join("asked")).expect("asked");
		assert!(asked.contains("-i /keys/id_work"), "{asked}");
		assert!(matches!(refusal.login_failure(), Some(LoginFailure::Refused { keys: None, .. })), "{refusal:?}");
	}

	#[test]
	fn command_test_key_that_openssh_could_not_use_comes_with_what_helps() {
		for (why, helps) in [
			("incorrect passphrase supplied to decrypt private key", Some("ssh-add -- '/k/it'\\''s mine'")),
			("bad permissions", Some("chmod 600 '/k/it'\\''s mine'")),
			("invalid format", None),
			("error in libcrypto", None),
		] {
			let sandbox = Sandbox::new();
			let words = format!("Load key \"/k/it's mine\": {why}\r\n{REFUSED}");
			let refusal = sandbox.refused_at("git@github.example:me/r.git", &words, "");
			let failure = refusal.login_failure().expect("a reason");
			assert_eq!(failure.command().as_deref(), helps, "{why}");
			let said = failure.to_string();
			assert!(said.contains("github.example") && said.contains("/k/it's mine"), "{said}");
		}
	}

	#[test]
	fn place_test_only_addresses_of_ssh_name_a_host() {
		for (address, place) in [
			("git@h.example:a/b", Some("git@h.example")),
			("h:a:b", Some("h")),
			("me@[::1]:a", Some("me@::1")),
			("ssh://me@h:22/a", Some("ssh://me@h:22")),
			("git+ssh://h/a", Some("ssh://h")),
			("https://h.example/a", None),
			("file:///a:b", None),
			("/a/b", None),
			("-oProxyCommand=x:a", None),
			("h;x:a", None),
			("ssh://-oProxyCommand=x/a", None),
			("", None),
		] {
			assert_eq!(LoginFailure::place(address).as_deref(), place, "{address}");
		}
		assert_eq!(Refusal::parse(""), None);
	}

	/// what is said to somebody whose usual key is refused while another command logs in
	fn said_with_a_command_from(sandbox: &Sandbox, configure: impl FnOnce(&PathBuf)) -> String {
		let keys = sandbox.root().join("home/.ssh");
		sandbox.key(&keys, "id_usual", "ed25519", "");
		let command = sandbox.root().join("work settings");
		fs::write(&command, "[core]\n\tsshCommand = ssh -i /keys/id_work\n").expect("written");
		configure(&command);
		let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/id_usual\n";
		let folder = sandbox.root().join("refused");
		sandbox.set(&folder, "remote.origin.url", "git@github.example:me/r.git");
		let runner = sandbox.logging_in_with(&sandbox.refusing(REFUSED, uses));
		let open = |allowed: &[_]| smol::block_on(Repository::open(&folder, runner.clone(), allowed));
		let repository = match open(&[]) {
			Err(Failure::NamesPrograms(asked)) => open(&[asked]),
			opened => opened,
		};
		let repository = repository.expect("opens");
		let fetched = smol::block_on(repository.apply(Action::Fetch(Default::default())));
		let refusal = fetched.expect_err("nobody gets in");
		// the command of the settings is the one that was refused
		let asked = fs::read_to_string(sandbox.root().join("asked")).expect("asked");
		assert!(asked.contains("-i /keys/id_work"), "{asked}");
		refusal.to_string()
	}

	#[test]
	fn explained_test_my_own_command_for_one_folder_is_not_mistaken_for_the_usual_key() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused", &[("file", b"1\n")]);
		let said = said_with_a_command_from(&sandbox, |command| {
			// the usual way to have another key for everything under one folder
			let folder = folder.canonicalize().expect("a folder");
			let config = format!("[includeIf \"gitdir:{}/\"]\n\tpath = {}\n", folder.display(), command.display());
			fs::write(sandbox.root().join("home/.gitconfig"), config).expect("written");
		});
		assert!(!said.contains("id_usual"), "this key was never offered: {said}");
	}

	#[test]
	fn explained_test_command_that_the_repository_includes_is_not_mistaken_for_the_usual_key() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused", &[("file", b"1\n")]);
		let said = said_with_a_command_from(&sandbox, |command| {
			sandbox.set(&folder, "include.path", command);
		});
		assert!(!said.contains("id_usual"), "this key was never offered: {said}");
	}

	#[test]
	fn explained_test_key_with_a_passphrase_is_not_said_to_be_refused_by_the_host() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		fs::create_dir_all(&keys).expect("a folder");
		let options = ["-q", "-N", "secret words", "-t", "ed25519", "-f", "id_locked"];
		let make = Invocation::tool(Program::SshKeygen, Effect::Writes, &keys, &options);
		assert!(sandbox.run(make).succeeded());
		let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/id_locked\n";
		// a host that knows the key says yes to it, and then openssh can't open it without a terminal and prints
		// these very words, without another one
		let refusal = sandbox.refused_at("git@github.example:me/r.git", REFUSED, uses);
		let said = refusal.to_string();
		assert!(!said.contains("didn't accept the key"), "{said}");
		assert!(said.contains("passphrase"), "{said}");
	}

	#[test]
	fn explained_test_private_key_that_openssh_does_not_read_is_not_blamed_on_the_host() {
		for (why, unusable) in [
			("bad permissions", Unusable::OpenToOthers),
			("invalid format", Unusable::Unreadable),
			("Permission denied", Unusable::Unreadable),
		] {
			let sandbox = Sandbox::new();
			let keys = sandbox.root().join("home/.ssh");
			sandbox.key(&keys, "id", "ed25519", "");
			let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/id\n";
			let file = keys.join("id");
			let words = format!("Load key \"{}\": {why}\r\n{REFUSED}", file.display());
			let refusal = sandbox.refused_at("git@github.example:me/r.git", &words, uses);
			let expected = LoginFailure::KeyUnusable { host: String::from("github.example"), file, why: unusable };
			assert_eq!(refusal.login_failure(), Some(&expected), "{why}");
		}
	}

	#[test]
	fn explained_test_key_that_the_config_names_by_the_host_is_not_said_to_be_missing() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh/keys");
		sandbox.key(&keys, "github.example", "ed25519", "");
		// `IdentityFile ~/.ssh/keys/%h` comes out of `ssh -G` as it was written
		let uses = "user git\nhostname github.example\nidentityfile ~/.ssh/keys/%h\n";
		let refusal = sandbox.refused_at("git@github.example:me/r.git", REFUSED, uses);
		let (said, _) = refusal.remark().expect("words");
		assert!(!said.contains("there's none"), "{said}");
	}
}
