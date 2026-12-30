use {
	super::GitError,
	crate::command::ShellWord,
	std::fmt::{self, Display, Formatter},
};

/// why git could not sign, as far as the words of openssh in its refusal tell it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SigningFailure {
	/// the key in this file has a passphrase, which only a terminal can ask for
	Locked(String),
	/// others can read this private key, and openssh uses none like that
	OpenToOthers(String),
	/// this private key is there, but it is damaged or closed for me
	PrivateKeyUnreadable(String),
	/// neither a file beside this public key nor the agent has the private half of it
	NoPrivateKey(String),
	/// the file that the settings name as the key can't be read
	KeyUnreadable(String),
	/// the settings hold the key itself, and the agent does not have its private half
	NotInAgent,
	NoKeyChosen,
	/// this gpg, which the settings name, is not there or can't be started
	NoGpg(String),
	/// gpg has no secret key under this name
	NoGpgKey(String),
	/// gpg has the key, but it has expired, was revoked or is no key to sign with
	GpgKeyUnusable(String),
	/// nobody typed the passphrase of the key, or nothing could ask for it
	GpgLocked,
}

impl SigningFailure {
	/// what stands in git's refusal of a commit or a tag that it could not sign
	const REFUSALS: [&'static str; 2] = ["failed to write commit object", "unable to sign the tag"];

	pub fn of(error: &GitError) -> Option<Self> {
		let GitError::Refused(outcome) = error.cause() else {
			return None;
		};
		let words = String::from_utf8_lossy(&outcome.errors);
		if words.contains("user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured") {
			return Some(Self::NoKeyChosen);
		}
		if !Self::REFUSALS.iter().any(|refusal| words.contains(refusal)) {
			return None;
		}
		let between = |start: &str, end: &str| {
			let (_, rest) = words.split_once(start)?;
			let (file, _) = rest.split_once(end)?;
			Some(String::from(file))
		};
		if words.contains("gpg failed to sign the data") {
			let skipped = |why: &str| {
				let line = words.lines().find(|line| line.trim_end().ends_with(why))?;
				let (_, rest) = line.split_once("skipped \"")?;
				Some(String::from(rest.rsplit_once('"')?.0))
			};
			let asked = ["cancelled", "canceled", "Timeout", "pinentry", "ioctl for device", "Bad passphrase"];
			let is_locked = asked.iter().any(|complaint| words.contains(complaint));
			return between("cannot exec '", "': ")
				.or_else(|| between("cannot run ", ": "))
				.map(Self::NoGpg)
				.or_else(|| skipped("No secret key").map(Self::NoGpgKey))
				.or_else(|| skipped("Unusable secret key").map(Self::GpgKeyUnusable))
				.or(is_locked.then_some(Self::GpgLocked));
		}
		let locked = between("Load key \"", "\": incorrect passphrase supplied");
		let unusable = || {
			let file = between("No private key found for \"", "\"")?;
			Some(match words.contains("' are too open") {
				true => Self::OpenToOthers(file),
				false => Self::PrivateKeyUnreadable(file),
			})
		};
		let no_private_key = || between("No private key found for public key \"", "\"");
		let unreadable = || between("Couldn't load public key ", ": ");
		let is_not_in_agent =
			["Couldn't find key in agent", "Couldn't get agent socket"].iter().any(|complaint| words.contains(complaint));
		locked
			.map(Self::Locked)
			.or_else(unusable)
			.or_else(|| no_private_key().map(Self::NoPrivateKey))
			.or_else(|| unreadable().map(Self::KeyUnreadable))
			.or(is_not_in_agent.then_some(Self::NotInAgent))
	}

	/// the command that helps, where one does
	pub fn command(&self) -> Option<String> {
		match self {
			// the config of a repository can name the file, also one that would be read as an option
			Self::Locked(file) => Some(format!("ssh-add -- {}", ShellWord(file.as_bytes()))),
			Self::OpenToOthers(file) => Some(format!("chmod 600 {}", ShellWord(file.as_bytes()))),
			Self::NoPrivateKey(_) | Self::NotInAgent => Some(String::from("ssh-add -l")),
			Self::NoGpgKey(_) | Self::GpgKeyUnusable(_) => Some(String::from("gpg --list-secret-keys")),
			Self::PrivateKeyUnreadable(_) | Self::KeyUnreadable(_) | Self::NoKeyChosen | Self::NoGpg(_) | Self::GpgLocked => {
				None
			}
		}
	}
}

impl Display for SigningFailure {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Locked(file) => write!(
				formatter,
				"Git couldn't sign because the key \u{201c}{file}\u{201d} is locked with a passphrase. Run this in Terminal, type the passphrase, and try again."
			),
			Self::OpenToOthers(file) => write!(
				formatter,
				"Git couldn't sign. Others can read the private key \u{201c}{file}\u{201d}, and SSH won't use a key like that. Run this in Terminal so only you can read it, then try again."
			),
			Self::PrivateKeyUnreadable(file) => write!(
				formatter,
				"Git couldn't sign because the private key \u{201c}{file}\u{201d} can't be read. The file is damaged, or you're not allowed to read it."
			),
			Self::NoPrivateKey(file) => write!(
				formatter,
				"Git couldn't sign. The private key for \u{201c}{file}\u{201d} isn't next to it, and the SSH agent doesn't have it either. Run this in Terminal to see which keys the agent has."
			),
			Self::KeyUnreadable(file) => write!(
				formatter,
				"Git couldn't sign because the key \u{201c}{file}\u{201d} can't be read. Choose another key in the repository's Settings, or in the Hosts or Signing tab of Preferences."
			),
			Self::NotInAgent => formatter.write_str(
				"Git couldn't sign. The SSH agent doesn't have the signing key. Run this in Terminal to see which keys it has.",
			),
			Self::NoGpg(program) => write!(
				formatter,
				"Git is set to sign with GPG, but \u{201c}{program}\u{201d} won't start. Install GPG, or choose an SSH key instead, in the Hosts or Signing tab of Preferences."
			),
			Self::NoGpgKey(key) => write!(
				formatter,
				"Git couldn't sign. GPG has no secret key \u{201c}{key}\u{201d}. Run this in Terminal to see the ones it has."
			),
			Self::GpgKeyUnusable(key) => write!(
				formatter,
				"Git couldn't sign. The GPG key \u{201c}{key}\u{201d} has expired, was revoked or can't sign. Run this in Terminal to see the keys GPG has."
			),
			Self::GpgLocked => formatter.write_str(
				"Git couldn't sign because GPG didn't get the key's passphrase. Try again and type it into GPG's window.",
			),
			Self::NoKeyChosen => {
				formatter.write_str("Git is set to sign, but no key is chosen. Choose one in the Signing tab of Preferences.")
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::SigningFailure,
		crate::{
			command::{Effect, Invocation, Program},
			git::{Action, GitError, Hooks, Identity, Lands, MergeCommit, NewTag, Risk, SignOff, SigningKey},
			sandbox::Sandbox,
		},
		std::{
			ffi::OsString,
			fs::{self, Permissions},
			os::unix::fs::PermissionsExt,
			path::Path,
		},
	};

	impl Sandbox {
		/// a key that asks for a passphrase, as a file that nobody can open without it
		pub fn locked_key(&self, name: &str) {
			let options = ["-q", "-N", "a passphrase", "-t", "ed25519", "-C", ""];
			let make = Invocation::tool(Program::SshKeygen, Effect::Writes, self.root(), &options);
			assert!(self.run(make.option("-f", name)).succeeded());
		}

		/// what is said when a commit is made that this key has to sign
		fn refusal_with(&self, folder: &Path, key: &str) -> (GitError, Option<SigningFailure>) {
			self.set(folder, "user.signingKey", key);
			let commit = Action::Commit(String::from("words\n"), SignOff::No, Hooks::Run);
			let refusal = self.apply(folder, commit).expect_err("nothing can sign");
			let failure = SigningFailure::of(&refusal);
			(refusal, failure)
		}
	}

	#[test]
	fn of_test_each_reason_that_the_installed_git_and_openssh_give_is_understood() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signs", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "commit.gpgSign", "true");
		sandbox.locked_key("it's locked");
		let locked = sandbox.root().join("it's locked");
		let public = format!("{}.pub", locked.display());
		let (refusal, failure) = sandbox.refusal_with(&folder, &public);
		let named = locked.display().to_string();
		assert_eq!(failure, Some(SigningFailure::Locked(named)), "{refusal}");
		let command = failure.and_then(|failure| failure.command());
		let quoted = locked.display().to_string().replace('\'', r"'\''");
		assert_eq!(command, Some(format!("ssh-add -- '{quoted}'")));
		let key = fs::read_to_string(&public).expect("a key");
		fs::remove_file(&locked).expect("removed");
		let (refusal, failure) = sandbox.refusal_with(&folder, &public);
		let half = SigningFailure::NoPrivateKey(public);
		assert_eq!(failure, Some(half), "{refusal}");
		let (refusal, failure) = sandbox.refusal_with(&folder, &format!("key::{key}"));
		assert_eq!(failure, Some(SigningFailure::NotInAgent), "{refusal}");
		let (refusal, failure) = sandbox.refusal_with(&folder, "/no/such/key.pub");
		let gone = SigningFailure::KeyUnreadable(String::from("/no/such/key.pub"));
		assert_eq!(failure, Some(gone), "{refusal}");
		sandbox.git(&folder, &["config", "--unset", "user.signingKey"]);
		let commit = Action::Commit(String::from("words\n"), SignOff::No, Hooks::Run);
		let refusal = sandbox.apply(&folder, commit).expect_err("no key");
		let failure = SigningFailure::of(&refusal);
		assert_eq!(failure, Some(SigningFailure::NoKeyChosen), "{refusal}");
	}

	#[test]
	fn of_test_refusal_that_has_nothing_to_do_with_signing_gets_no_advice_about_keys() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refuses", &[("file", b"1\n")]);
		Sandbox::with_hook(&folder, "pre-commit", "echo 'Load key \"/x\": incorrect passphrase supplied' >&2; exit 1");
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let commit = Action::Commit(String::from("words\n"), SignOff::No, Hooks::Run);
		let refusal = sandbox.apply(&folder, commit).expect_err("the hook says no");
		assert!(refusal.is_from_git());
		assert_eq!(SigningFailure::of(&refusal), None);
		assert_eq!(SigningFailure::of(&GitError::Stopped), None);
	}

	#[test]
	fn of_test_pick_and_revert_that_a_locked_key_stops_name_the_passphrase_like_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("picks", &[("file", b"1\n")]);
		sandbox.git(&folder, &["switch", "--quiet", "--create", "side"]);
		sandbox.commit(&folder, "side", "side\n");
		let theirs = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "mine\n");
		let mine = OsString::from(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		sandbox.locked_key("locked");
		let locked = sandbox.root().join("locked").display().to_string();
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "commit.gpgSign", "true");
		sandbox.set(&folder, "user.signingKey", format!("{locked}.pub"));
		let before = [
			Action::Revert(mine, Lands::Committed),
			Action::CherryPick(vec![theirs], Lands::Committed),
			Action::Merge(OsString::from("refs/heads/side"), MergeCommit::Always),
		];
		let found = before.map(|action| {
			let named = format!("{action:?}");
			let name = String::from(named.split('(').next().unwrap_or_default());
			let refusal = sandbox.apply(&folder, action).expect_err("nothing can sign");
			for started in ["cherry-pick", "revert", "merge"] {
				let abort = Invocation::git(Effect::Writes, &folder, &[started, "--abort"]);
				sandbox.run(abort);
			}
			sandbox.git(&folder, &["reset", "--quiet", "--hard"]);
			(name, SigningFailure::of(&refusal))
		});
		let locked = || Some(SigningFailure::Locked(locked.clone()));
		let wanted = ["Revert", "CherryPick", "Merge"].map(|name| (String::from(name), locked()));
		assert_eq!(found, wanted);
	}

	#[test]
	fn of_test_rebase_and_tag_that_a_locked_key_stops_name_the_passphrase_like_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("others", &[("file", b"1\n")]);
		sandbox.git(&folder, &["switch", "--quiet", "--create", "side"]);
		sandbox.commit(&folder, "side", "side\n");
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.locked_key("locked");
		let locked = sandbox.root().join("locked").display().to_string();
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "commit.gpgSign", "true");
		sandbox.set(&folder, "tag.gpgSign", "true");
		sandbox.set(&folder, "user.signingKey", format!("{locked}.pub"));
		let start = sandbox.snapshot(&folder);
		let tag =
			NewTag { name: OsString::from("v1"), revision: OsString::from("HEAD"), message: Some(String::from("words")) };
		let refused = sandbox.apply(&folder, Action::CreateTag(tag));
		let refused = refused.expect_err("nothing can sign");
		let locked = Some(SigningFailure::Locked(locked));
		assert_eq!(SigningFailure::of(&refused), locked, "{refused}");
		let rebase = Action::Rebase(OsString::from("refs/heads/side"), Risk::Main);
		let stopped = sandbox.apply(&folder, rebase).expect_err("nothing can sign");
		assert!(matches!(stopped, GitError::RebaseStopped(_)), "{stopped}");
		assert_eq!(SigningFailure::of(&stopped), locked, "{stopped}");
		// the way out makes no commit, so it needs no key
		let back = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert!(back.is_ok(), "{back:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn fmt_test_advice_about_a_key_that_the_repository_names_makes_the_next_commit_go_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("own key", &[("file", b"1\n")]);
		let keys = sandbox.root().join("home/.ssh");
		let mine = sandbox.key(&keys, "id_mine", "ed25519", "");
		let work = Identity {
			name: String::from("Work"),
			email: String::from("work@example.invalid"),
			signing_key: Some(sandbox.key(&keys, "id_work", "ed25519", "").into()),
		};
		let setup = smol::block_on(sandbox.open(&folder).identity_setup(Some(&work)));
		sandbox.apply(&folder, Action::Configure(setup.expect("a setup"))).expect("picked");
		for half in ["id_work", "id_work.pub"] {
			fs::remove_file(keys.join(half)).expect("removed");
		}
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let commit = || Action::Commit(String::from("words\n"), SignOff::No, Hooks::Run);
		let refusal = sandbox.apply(&folder, commit()).expect_err("no key");
		let advice = SigningFailure::of(&refusal).expect("a reason").to_string();
		assert!(advice.contains("Choose another key in the repository's Settings"), "{advice}");
		// what the sheet says is done to the letter
		let setup = smol::block_on(sandbox.open(&folder).signing_setup(&*mine));
		let setup = setup.expect("a setup");
		sandbox.apply(&folder, Action::Configure(setup)).expect("chosen");
		let again = sandbox.apply(&folder, commit());
		assert!(again.is_ok(), "{advice}\nand then: {again:?}");
	}

	#[test]
	fn fmt_test_advice_about_the_gone_key_of_a_host_names_the_place_where_another_one_counts() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("on a host", &[("file", b"1\n")]);
		sandbox.set(&folder, "remote.origin.url", "git@github.com:me/signed.git");
		let keys = sandbox.root().join("home/.ssh");
		let [usual, other, host] = ["id_usual", "id_other", "id_host"].map(|name| sandbox.key(&keys, name, "ed25519", ""));
		let signing = sandbox.signing();
		let choose_usual = |key: &Path| {
			let signers = keys.join("allowed_signers");
			let setup = smol::block_on(signing.setup(key, &signers)).expect("a setup");
			smol::block_on(signing.set_up(&setup)).expect("chosen");
		};
		choose_usual(&usual);
		sandbox.sign_on("github.com", Some(SigningKey::from(&host))).expect("written");
		for half in ["id_host", "id_host.pub"] {
			fs::remove_file(keys.join(half)).expect("removed");
		}
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let commit = || Action::Commit(String::from("words\n"), SignOff::No, Hooks::Run);
		let refusal = sandbox.apply(&folder, commit()).expect_err("no key");
		let failure = SigningFailure::of(&refusal).expect("a reason");
		let advice = failure.to_string();
		assert!(advice.contains("id_host"), "{advice}");
		// the key of a host wins over the usual one, so another usual key leaves the refusal as it was
		choose_usual(&other);
		let again = sandbox.apply(&folder, commit()).expect_err("no key");
		assert_eq!(SigningFailure::of(&again), Some(failure));
		assert!(advice.ends_with("or in the Hosts or Signing tab of Preferences."), "{advice}");
		sandbox.sign_on("github.com", Some(SigningKey::from(&other))).expect("written");
		let done = sandbox.apply(&folder, commit());
		assert!(done.is_ok(), "{advice}\nand then: {done:?}");
	}

	#[test]
	fn of_test_private_key_that_is_there_and_can_not_be_used_is_told_apart_from_one_that_is_gone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unusable", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "commit.gpgSign", "true");
		let key = sandbox.key(&sandbox.root().join("my keys"), "id", "ed25519", "");
		let private = key.with_extension("");
		let named = private.display().to_string();
		let content = fs::read(&private).expect("readable");
		// git can be told either half of a key
		for told in [key.display().to_string(), named.clone()] {
			let failure_with = |mode: u32, content: &[u8]| {
				fs::set_permissions(&private, Permissions::from_mode(0o600)).expect("mine");
				fs::write(&private, content).expect("written");
				fs::set_permissions(&private, Permissions::from_mode(mode)).expect("set");
				let (refusal, failure) = sandbox.refusal_with(&folder, &told);
				failure.unwrap_or_else(|| panic!("no plain words for: {refusal}"))
			};
			let open = failure_with(0o644, &content);
			assert_eq!(open, SigningFailure::OpenToOthers(named.clone()));
			assert_eq!(open.command(), Some(format!("chmod 600 '{named}'")));
			let closed = failure_with(0o000, &content);
			assert_eq!(closed, SigningFailure::PrivateKeyUnreadable(named.clone()));
			let damaged = failure_with(0o600, b"nothing like a key\n");
			assert_eq!(damaged, SigningFailure::PrivateKeyUnreadable(named.clone()));
			assert_eq!(damaged.command(), None);
		}
	}

	#[test]
	fn of_test_each_reason_of_gpg_is_said_plainly_and_nothing_is_made_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gpg", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.set(&folder, "commit.gpgSign", "true");
		let id = "E8E8E8E8E8E8E8E8";
		for (words, expected) in [
			("gpg: skipped \\\"E8E8E8E8E8E8E8E8\\\": No secret key", Some(SigningFailure::NoGpgKey(String::from(id)))),
			(
				"gpg: skipped \\\"E8E8E8E8E8E8E8E8\\\": Unusable secret key",
				Some(SigningFailure::GpgKeyUnusable(String::from(id))),
			),
			("gpg: signing failed: Operation cancelled", Some(SigningFailure::GpgLocked)),
			("gpg: signing failed: Inappropriate ioctl for device", Some(SigningFailure::GpgLocked)),
			("gpg: signing failed: No space left on device", None),
		] {
			sandbox.gpg(&format!("cat > /dev/null; echo \"{words}\" >&2; exit 2"));
			let (refusal, failure) = sandbox.refusal_with(&folder, id);
			assert_eq!(failure, expected, "{refusal}");
		}
		sandbox.configured_for_me("gpg.program", "/no/such/gpg");
		let (refusal, failure) = sandbox.refusal_with(&folder, id);
		let missing = SigningFailure::NoGpg(String::from("/no/such/gpg"));
		assert_eq!(failure, Some(missing), "{refusal}");
	}
}
