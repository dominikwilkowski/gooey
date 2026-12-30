use {
	super::{GitError, Signing},
	crate::command::{Invocation, ShellWord},
	std::{
		fmt::{self, Display, Formatter},
		fs::{self, OpenOptions},
		io::{self, ErrorKind, Write},
		os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
		path::{Path, PathBuf},
	},
};

/// a key for signing that is still to be made, by a command that asks for its passphrase in a terminal, because the
/// app never sees one
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewKey {
	/// one of the names that openssh has for its kinds of keys
	pub kind: String,
	pub comment: String,
	/// the file of the private half, beside which openssh writes the public one
	pub file: PathBuf,
	/// what makes the key, by its file where an openssh was chosen
	pub program: PathBuf,
}

impl NewKey {
	/// a key under a name in a folder, and none for a name that is no plain name of one file
	pub fn named(folder: &Path, name: &str, kind: &str, comment: &str) -> Option<Self> {
		let is_plain = !["", ".", ".."].contains(&name) && !name.contains(['/', '\0']);
		is_plain.then(|| Self {
			kind: String::from(kind),
			comment: String::from(comment),
			file: folder.join(name),
			program: PathBuf::from("ssh-keygen"),
		})
	}

	/// the same key, made by the openssh in a folder where one was chosen
	pub fn made_in(mut self, openssh: Option<&Path>) -> Self {
		if let Some(folder) = openssh {
			self.program = folder.join("ssh-keygen");
		}
		self
	}

	/// the file of the public half
	pub fn public_half(&self) -> PathBuf {
		let mut file = self.file.clone().into_os_string();
		file.push(".pub");
		PathBuf::from(file)
	}

	/// whether something stands under one of the two names, which is also a link that leads nowhere
	pub fn is_taken(&self) -> bool {
		let mut halves = [self.file.clone(), self.public_half()].into_iter();
		halves.any(|half| !matches!(half.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound))
	}
}

/// the command that makes the key, as a terminal takes it
impl Display for NewKey {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		write!(
			formatter,
			"{} -t {} -C {} -f {}",
			ShellWord(self.program.as_os_str().as_bytes()),
			ShellWord(self.kind.as_bytes()),
			ShellWord(self.comment.as_bytes()),
			ShellWord(self.file.as_os_str().as_bytes())
		)
	}
}

impl Signing {
	/// what the file with the command is called, which a terminal runs when it opens it
	const SCRIPT: &'static str = "create-key.command";

	/// has a terminal run the command that makes a key
	/// openssh itself asks before it writes over a file, and one that is there already never gets this far
	pub async fn create_key(&self, key: &NewKey) -> Result<(), GitError> {
		let (key, script) = (key.clone(), self.folder.join(Self::SCRIPT));
		let write = move || match key.is_taken() {
			true => Err(io::Error::from(ErrorKind::AlreadyExists)),
			false => Self::write_script(&script, &key).map(|()| script),
		};
		let script = smol::unblock(write).await;
		let script = script.map_err(GitError::unwritable)?;
		let open = Invocation::script_in_terminal(&script);
		let opened = self.runner.run(open).await.map_err(GitError::Run)?;
		match opened.succeeded() {
			true => Ok(()),
			false => Err(GitError::Refused(opened)),
		}
	}

	fn write_script(script: &Path, key: &NewKey) -> io::Result<()> {
		// the one from last time goes, so that a link in its place is never written through
		match fs::remove_file(script) {
			Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
			_ => {}
		}
		let mut file = OpenOptions::new().write(true).create_new(true).mode(0o700).open(script)?;
		write!(file, "#!/bin/sh\nexec {key}\n")
	}
}

#[cfg(test)]
mod tests {
	use {
		super::NewKey,
		crate::{git::GitError, sandbox::Sandbox},
		std::{
			fs,
			io::ErrorKind,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
		},
	};

	#[test]
	fn named_test_name_that_leads_to_another_folder_or_to_no_file_is_no_key() {
		for name in ["", ".", "..", "a/b", "/etc/id", "../id", "zero\0byte"] {
			assert_eq!(NewKey::named(Path::new("/keys"), name, "kind", ""), None);
		}
		let key = NewKey::named(Path::new("/keys"), "id.work", "kind", "").expect("a key");
		// openssh puts its ending behind the whole name, also behind one with a dot in it
		assert_eq!(key.public_half(), PathBuf::from("/keys/id.work.pub"));
	}

	#[test]
	fn create_key_test_terminal_gets_a_script_that_makes_exactly_the_key_that_was_shown() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("it's my keys");
		fs::create_dir(&keys).expect("a folder");
		// in the place of a terminal, a shell runs the script, and nobody is there to type a passphrase
		sandbox.set_open(
			"[ \"$1 $2\" = '-a Terminal' ] && [ -x \"$3\" ] && sed 's/ssh-keygen/ssh-keygen -q -N \"\"/' \"$3\" | sh",
		);
		let signing = sandbox.signing();
		let kinds = smol::block_on(signing.key_types()).expect("kinds");
		let comment = "$(touch ran) `x` \"me\" 'you' -n";
		let key = NewKey::named(&keys, "-id; echo", &kinds[0], comment).expect("a key");
		assert_eq!(smol::block_on(signing.create_key(&key)), Ok(()));
		let made = smol::block_on(signing.public_keys(&keys)).expect("keys");
		assert_eq!(made.len(), 1);
		assert_eq!(
			(&made[0].file, made[0].text.key_type(), made[0].text.comment()),
			(&key.public_half(), &kinds[0][..], comment)
		);
		// and now that it is there, the same name never reaches a terminal again
		let before = fs::read(&key.file).expect("a private key");
		let runs = sandbox.entries().len();
		let refused = GitError::FileUnwritable(ErrorKind::AlreadyExists);
		assert_eq!(smol::block_on(signing.create_key(&key)), Err(refused));
		assert_eq!(fs::read(&key.file).expect("a private key"), before);
		assert_eq!(sandbox.entries().len(), runs);
	}

	#[test]
	fn is_taken_test_either_half_and_a_link_that_leads_nowhere_keep_the_name() {
		let sandbox = Sandbox::new();
		let key = |name: &str| NewKey::named(sandbox.root(), name, "kind", "").expect("a key");
		fs::write(sandbox.root().join("private"), "").expect("written");
		fs::write(sandbox.root().join("public.pub"), "").expect("written");
		symlink("nowhere", sandbox.root().join("link")).expect("a link");
		for name in ["private", "public", "link"] {
			assert!(key(name).is_taken(), "{name}");
		}
		assert!(!key("free").is_taken());
		assert!(!NewKey::named(&sandbox.root().join("no folder"), "id", "kind", "").expect("a key").is_taken());
	}
}
