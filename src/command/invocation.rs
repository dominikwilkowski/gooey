use {
	serde::{Deserialize, Serialize},
	std::{
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		path::{Path, PathBuf},
	},
};

/// whether a command can change anything, which decides locking and what the activity window hides
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
	Reads,
	Writes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvocationError {
	EmptyOperand,
	OperandLooksLikeOption,
	NotAHash,
	OperandForces,
	NotOneReference,
}

impl Display for InvocationError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::EmptyOperand => "A name passed to Git is empty",
			Self::OperandLooksLikeOption => "A name passed to Git starts with a dash",
			Self::NotAHash => "What was passed to Git as a hash isn't one",
			Self::OperandForces => "A name passed to Git starts with a plus, which would force a push",
			Self::NotOneReference => "The branch name for --force-with-lease is empty or has a colon in it",
		})
	}
}

impl std::error::Error for InvocationError {}

/// the programs that the app starts
/// the files are in a box, because every step on the way to a command makes room for it on the stack
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Program {
	Git,
	Jj,
	/// a file that is asked for its version before it becomes a program of the app
	Candidate(Box<Path>),
	Ssh,
	SshKeygen,
	/// the gpg that git signs with, by its file or by a name to look for
	Gpg(Box<Path>),
	Gh,
	Curl,
	Sips,
	/// the one of macos that opens something in another app
	Open,
	/// the one of macos that moves files to the trash
	Trash,
	Codesign,
	/// the one of macos that unpacks an app without breaking its signature
	Ditto,
	/// the one of macos that says which folder a program works in
	Lsof,
}

impl Display for Program {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Git => "git",
			Self::Jj => "jj",
			Self::Candidate(file) | Self::Gpg(file) => return file.display().fmt(formatter),
			Self::Ssh => "ssh",
			Self::SshKeygen => "ssh-keygen",
			Self::Gh => "gh",
			Self::Curl => "curl",
			Self::Sips => "sips",
			Self::Open => "open",
			Self::Trash => "trash",
			Self::Codesign => "codesign",
			Self::Ditto => "ditto",
			Self::Lsof => "lsof",
		})
	}
}

/// one command, kept in three lists so a name or a path can never land where git reads options
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
	pub(super) program: Program,
	pub(super) effect: Effect,
	pub(super) folder: PathBuf,
	pub(super) input: Vec<u8>,
	/// settings that hold for this command alone and win over every config file
	pub(super) settings: Vec<(OsString, OsString)>,
	/// what this one command finds in its environment, in place of what every command finds there
	pub(super) environment: Vec<(&'static str, OsString)>,
	options: Vec<OsString>,
	operands: Vec<OsString>,
	paths: Vec<OsString>,
	/// which of the operands is a value that the activity log keeps and must not show
	/// a small number, so that no command grows by it: every change holds many of them on a small stack
	secret: Option<u16>,
	/// whether a stop ends a jj as well, and not only the git that it started
	pub(super) ends_whole: bool,
}

impl Invocation {
	/// options are static on purpose: text from a repository only gets in as a value, a name or a path
	pub fn git(effect: Effect, folder: &Path, options: &[&'static str]) -> Self {
		Self {
			program: Program::Git,
			effect,
			folder: folder.to_path_buf(),
			input: Vec::new(),
			settings: Vec::new(),
			environment: Vec::new(),
			options: options.iter().map(OsString::from).collect(),
			operands: Vec::new(),
			paths: Vec::new(),
			secret: None,
			ends_whole: false,
		}
	}

	/// has a stop end jj with everything that it started, for what works in a folder that is thrown away then
	pub fn ending_whole(self) -> Self {
		Self { ends_whole: true, ..self }
	}

	/// a command of jj, whose options go by the same rule
	/// one that only reads leaves the files on disk alone, which jj otherwise saves first, whatever it is asked
	pub fn jj(effect: Effect, folder: &Path, options: &[&'static str]) -> Self {
		let mut jj = Self::tool(Program::Jj, effect, folder, &["--no-pager", "--color=never"]);
		jj.options.extend((effect == Effect::Reads).then(|| OsString::from("--ignore-working-copy")));
		jj.options.extend(options.iter().map(OsString::from));
		jj
	}

	/// a command of another program, which gets options and their values only, because the words that end the
	/// options are git's own
	pub fn tool(program: Program, effect: Effect, folder: &Path, options: &[&'static str]) -> Self {
		Self { program, ..Self::git(effect, folder, options) }
	}

	/// a question for the github tool, which knows no word that ends its options, so whatever is added to it has to
	/// begin with a word of the app
	/// it looks at no folder, so it runs in the one that is always there, because a folder that is gone fails
	/// just like a gh that is not installed
	pub(super) fn gh(options: &[&'static str]) -> Self {
		Self::tool(Program::Gh, Effect::Reads, Path::new("/"), options)
	}

	/// reads one address of the api of github, and has gh hand over only what a filter leaves of the answer
	/// the address begins with a word of the app, so gh takes it for no option
	pub fn github(filter: &'static str, address: &str) -> Self {
		let read = ["api", "--hostname", "github.com", "--method", "GET", "--jq", filter];
		let mut read = Self::gh(&read);
		read.options.push(address.into());
		read
	}

	/// a command that draws an svg as a png
	/// sips knows no word that ends the options, so it only gets paths that the app made itself
	pub(super) fn sips(folder: &Path, svg: &Path, png: &Path) -> Self {
		let mut draw = Self::tool(Program::Sips, Effect::Reads, folder, &["-s", "format", "png"]);
		draw.options.push(svg.into());
		draw.option("--out", png)
	}

	/// a command that opens a folder in a terminal, which gets the folder as the one that it runs in
	pub fn terminal(folder: &Path) -> Self {
		Self::tool(Program::Open, Effect::Reads, folder, &["-a", "Terminal", "."])
	}

	/// a command that shows files in the default text editor
	/// the word for that keeps macos from running a script that a strange repository brings along
	pub fn editor(folder: &Path, files: &[PathBuf]) -> Self {
		let mut editor = Self::tool(Program::Open, Effect::Reads, folder, &["-t"]);
		// a whole path starts with no dash and is no address
		let whole = files.iter().map(|file| folder.join(file).into());
		editor.options.extend(whole);
		editor
	}

	/// a command that moves files to the trash of macos and ends at the first one that it can't move
	/// trash knows no word that ends the options, so each file goes by its whole path, which starts with no dash
	pub fn trash(folder: &Path, files: &[PathBuf]) -> Self {
		let mut trash = Self::tool(Program::Trash, Effect::Writes, folder, &["--stopOnError"]);
		let whole = files.iter().map(|file| folder.join(file).into());
		trash.options.extend(whole);
		trash
	}

	/// asks what an app has to be signed as to count as the same one, by its whole path
	pub fn signature_of(folder: &Path, app: &Path) -> Self {
		let mut asked = Self::tool(Program::Codesign, Effect::Reads, folder, &["-d", "-r-"]);
		asked.options.push(app.into());
		asked
	}

	/// a command that only ends well where an app is signed as it should be and nothing in it was changed since
	pub fn is_signed_as(folder: &Path, app: &Path, wanted: &str) -> Self {
		let mut check = Self::tool(Program::Codesign, Effect::Reads, folder, &["--verify", "--deep", "--strict"]);
		check = check.option("-R", wanted);
		check.options.push(app.into());
		check
	}

	/// a command that unpacks an archive into a folder, both by their whole path
	pub fn unzip(folder: &Path, archive: &Path, into: &Path) -> Self {
		let mut unzip = Self::tool(Program::Ditto, Effect::Writes, folder, &["-x", "-k"]);
		unzip.options.extend([archive.into(), into.into()]);
		unzip
	}

	/// asks in which folder every jj works that runs right now, and who started it
	pub(super) fn running_jj(folder: &Path) -> Self {
		let options = ["-w", "-a", "-c", "/^jj$/", "-d", "cwd", "-F", "pRn"];
		Self::tool(Program::Lsof, Effect::Reads, folder, &options)
	}

	/// asks a program that may be a git which git it is, in a folder that has no say in the answer
	pub(super) fn version_of(program: &Path, folder: &Path) -> Self {
		let program = Program::Candidate(program.into());
		Self::tool(program, Effect::Reads, folder, &["--version"])
	}

	/// a command that writes what git stores under a hash into a new file in a folder of the app, and prints the
	/// name of that file only
	/// git writes at the top of the working tree, which is therefore said to be that folder, or the file would land
	/// among mine where the config names a working tree that the folder is in
	/// git knows no word that ends the options here, so it gets nothing but the digits of the hash
	pub fn unpack(folder: &Path, git_directory: &Path, into: &Path, hash: &str) -> Result<Self, InvocationError> {
		let mut unpack = Self::git(Effect::Reads, folder, &[])
			.option("-C", into)
			.option("--git-dir", git_directory)
			.option("--work-tree", into);
		unpack.options.push(OsString::from("unpack-file"));
		unpack.hash(hash)
	}

	/// a command that writes a file in conflict into a folder of the app, with the marks as git wrote them
	/// nothing is checked out here, so no hook may run, neither one of a folder nor one that the settings name
	pub fn conflict_into(folder: &Path, into: &Path) -> Self {
		let mut write = Self::git(Effect::Reads, folder, &[]).option("--work-tree", into);
		let words = ["checkout", "--quiet", "--merge"].map(OsString::from);
		write.options.extend(words);
		write.setting("hook.post-checkout.enabled", "false").setting("hook.post-index-change.enabled", "false")
	}

	/// a command that checks what comes on its input against one signature and the keys of one file
	/// gpgv reads no settings, opens no keyring that it is not given and has no option that reaches a network,
	/// which a gpg has, so these words are all that it ever gets, and both files are ones that the app wrote
	pub fn gpgv(gpgv: &Path, folder: &Path, keys: &Path, signature: &Path) -> Self {
		let program = Program::Gpg(gpgv.into());
		let mut check = Self::tool(program, Effect::Reads, folder, &["--status-fd", "1"]).option("--keyring", keys);
		check.options.extend([signature.into(), "-".into()]);
		check
	}

	/// a command that has a terminal run a script
	/// open knows no word that ends the options, so it only gets a path that the app made itself
	pub fn script_in_terminal(script: &Path) -> Self {
		let folder = script.parent().unwrap_or(script);
		let options = ["-a", "Terminal"];
		let mut open = Self::tool(Program::Open, Effect::Writes, folder, &options);
		open.options.push(script.into());
		open
	}

	/// what i would type for it, without anything behind that, such as `git log`
	pub(super) fn name(&self) -> String {
		if self.program == Program::Jj {
			// many commands of jj have a second word, as in `jj git fetch`, and no option of it stands alone
			let words = self.options.iter().map(|word| word.to_string_lossy());
			let words = words.skip_while(|word| word.starts_with('-')).take_while(|word| !word.starts_with('-'));
			return words.take(2).fold(String::from("jj"), |name, word| format!("{name} {word}"));
		}
		if self.program != Program::Git {
			let program = self.program.to_string();
			let name = Path::new(&program).file_name().unwrap_or_default();
			return name.to_string_lossy().into_owned();
		}
		let mut words = self.options.iter().map(|word| word.as_encoded_bytes());
		while let Some(word) = words.next() {
			match word {
				// what git itself is told stands in front of the command, and these have their value as the next word
				b"-C" | b"-c" | b"--git-dir" | b"--work-tree" => {
					words.next();
				}
				word if word.starts_with(b"-") => {}
				word => return format!("git {}", String::from_utf8_lossy(word)),
			}
		}
		String::from("git")
	}

	/// a setting for this command alone, which wins over what any config file says
	/// it goes to git beside the command and not as one of its words, so its name can hold any sign
	pub fn setting(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
		self.settings.push((name.into(), value.into()));
		self
	}

	/// has git take the words of this command as they are written
	/// on a mac it otherwise turns an accent that is written as two signs, as other systems write it, into one sign,
	/// and the command then goes for another name, or stores another value, that looks just the same
	pub fn as_spelled(self) -> Self {
		self.setting("core.precomposeUnicode", "false")
	}

	/// the same for a command that names something and also writes the files, and only where the name has an accent,
	/// because the setting counts for the names on disk too: a folder there can have a file under two signs that git
	/// knows under one, and git would take that file for one it doesn't track and refuse
	pub fn as_spelled_in(self, name: &OsStr) -> Self {
		match name.is_ascii() {
			true => self,
			false => self.as_spelled(),
		}
	}

	/// leaves my own config and the one of the system out of this command, for a list of settings that must hold
	/// nothing but what the repository says, because everything a command prints goes into the activity log
	pub fn without_my_config(mut self) -> Self {
		// git then reads an empty file in place of my config and none at all for the system
		self
			.environment
			.extend([("GIT_CONFIG_GLOBAL", OsString::from("/dev/null")), ("GIT_CONFIG_NOSYSTEM", OsString::from("1"))]);
		self
	}

	/// has git match the pattern of this command against bytes, because where it reads text, as every other
	/// command does, a pattern finds no name that holds a byte which is no text
	pub fn matching_bytes(mut self) -> Self {
		self.environment.push(("LC_ALL", OsString::from("C")));
		self
	}

	/// an option together with its value, such as `-m` and the message, so the value can't be read as an option
	/// jj takes a value that starts with a dash for an option all the same, unless the two are one word, and so its
	/// options go by their long names here
	pub fn option(mut self, name: &'static str, value: impl Into<OsString>) -> Self {
		match self.program {
			Program::Jj => {
				let mut word = OsString::from(name);
				word.push("=");
				word.push(value.into());
				self.options.push(word);
			}
			_ => self.options.extend([OsString::from(name), value.into()]),
		}
		self
	}

	/// a revision, branch, remote or other name that git takes by position
	pub fn operand(mut self, operand: impl Into<OsString>) -> Result<Self, InvocationError> {
		let operand = operand.into();
		match operand.as_encoded_bytes().first() {
			None => Err(InvocationError::EmptyOperand),
			Some(b'-') => Err(InvocationError::OperandLooksLikeOption),
			// in a push a leading plus means force, and force is only ever given with a lease
			Some(b'+') if self.options.iter().any(|option| option == "push") => Err(InvocationError::OperandForces),
			Some(_) => {
				self.operands.push(operand);
				Ok(self)
			}
		}
	}

	/// the hash of a commit, for the few commands that go wrong when the word that ends the options stands
	/// before it
	/// only the digits of a hash get in, which no command takes for an option
	pub fn hash(mut self, hash: &str) -> Result<Self, InvocationError> {
		self.options.push(OsString::from(Self::digits(hash)?));
		Ok(self)
	}

	/// a commit whose own commits a command leaves out, which goes by the same rule
	pub fn without(mut self, hash: &str) -> Result<Self, InvocationError> {
		let hash = format!("^{}", Self::digits(hash)?);
		self.options.push(OsString::from(hash));
		Ok(self)
	}

	/// the one way to have a push replace commits on a remote: one branch there, named in full, and only while it
	/// is still at the one commit that is expected of it
	/// git reads the two as one word with a colon between them, and takes a word without a commit for leave to
	/// replace whatever it believes the remote to hold
	pub fn lease(mut self, reference: impl AsRef<OsStr>, expected: &str) -> Result<Self, InvocationError> {
		self = self.as_spelled();
		let mut lease = Self::lease_on(reference.as_ref())?;
		lease.push(Self::digits(expected)?);
		self.options.push(lease);
		Ok(self)
	}

	/// has a push refuse to write to one branch of a remote, named in full, that is there already
	/// git reads the word as a lease with no commit behind its colon, which stands for a branch that is expected
	/// not to be there, so it gives leave to replace nothing
	pub fn absent(mut self, reference: impl AsRef<OsStr>) -> Result<Self, InvocationError> {
		self.options.push(Self::lease_on(reference.as_ref())?);
		Ok(self)
	}

	/// the word for a lease on one branch up to its colon, behind which the commit that is expected there follows
	/// a colon in the name would end the name early and make the rest of it the commit
	fn lease_on(reference: &OsStr) -> Result<OsString, InvocationError> {
		if reference.is_empty() || reference.as_encoded_bytes().contains(&b':') {
			return Err(InvocationError::NotOneReference);
		}
		let mut lease = OsString::from("--force-with-lease=");
		lease.push(reference);
		lease.push(":");
		Ok(lease)
	}

	/// the first digits of a hash, for the command that lists every object whose hash begins with them
	/// git takes them in one word with the option, so only digits get in here too
	pub fn hash_prefix(mut self, digits: &str) -> Result<Self, InvocationError> {
		let listing = format!("--disambiguate={}", Self::digits(digits)?);
		self.options.push(OsString::from(listing));
		Ok(self)
	}

	fn digits(hash: &str) -> Result<&str, InvocationError> {
		let is_hash = !hash.is_empty() && hash.bytes().all(|digit| digit.is_ascii_hexdigit());
		is_hash.then_some(hash).ok_or(InvocationError::NotAHash)
	}

	/// a value that git takes by position behind a name, such as the value of a setting
	/// it may be empty or start with a dash, because it stands where git reads no options anymore
	pub fn value(mut self, value: impl Into<OsString>) -> Self {
		self.operands.push(value.into());
		self
	}

	/// the same for the value of a setting that a window shows with a mark for a password or a token, as where only
	/// the name of the setting says that it is one, which nothing in the value tells the activity log
	/// the log keeps the value and notes that beside the command, and a window hides all of it, unless it finds the
	/// password in it by its own rules
	pub fn secret(mut self, value: impl Into<OsString>) -> Self {
		self.secret = u16::try_from(self.operands.len()).ok();
		self.value(value)
	}

	/// where among the arguments a value stands that the activity log must not show
	pub(super) fn secret_argument(&self) -> Option<usize> {
		// the options and the word that ends them stand in front of the operands
		self.secret.map(|operand| self.options.len() + 1 + usize::from(operand))
	}

	/// file names that git and jj take by position, after everything else
	pub fn paths<Name: AsRef<OsStr>>(mut self, paths: impl IntoIterator<Item = Name>) -> Self {
		if self.program == Program::Jj {
			self.operands.extend(paths.into_iter().map(|path| Self::fileset(path.as_ref()).into()));
			return self;
		}
		if self.paths.is_empty() {
			self = self.as_spelled();
		}
		self.plain_paths(paths)
	}

	/// the same for names without an accent, for the command that writes down in a new clone how this disk spells
	/// accents, which git leaves out where the command is told
	pub fn plain_paths<Name: AsRef<OsStr>>(mut self, paths: impl IntoIterator<Item = Name>) -> Self {
		self.paths.extend(paths.into_iter().map(|path| path.as_ref().to_os_string()));
		self
	}

	/// a text as jj reads it in its languages for paths, for revisions and for templates, where a bare one with a
	/// bracket or a bar in it would mean something else
	pub(crate) fn quoted(text: &str) -> String {
		let mut quoted = String::from("\"");
		for sign in text.chars() {
			if matches!(sign, '"' | '\\') {
				quoted.push('\\');
			}
			quoted.push(sign);
		}
		quoted.push('"');
		quoted
	}

	/// a path from the top of the repository, whatever it is named
	/// a name that is no text is in no repository of jj, so it is none that this has to find
	fn fileset(path: &OsStr) -> String {
		format!("root:{}", Self::quoted(&path.to_string_lossy()))
	}

	pub fn input(mut self, input: Vec<u8>) -> Self {
		self.input = input;
		self
	}

	pub(super) fn takes_paths(&self) -> bool {
		// file names can also arrive on the input of the command
		!self.paths.is_empty() || self.options.iter().any(|option| option == "--pathspec-from-file=-")
	}

	pub fn arguments(&self) -> Vec<&OsStr> {
		let end = match self.program {
			Program::Jj => "--",
			_ => "--end-of-options",
		};
		let operands = (!self.operands.is_empty())
			.then(|| std::iter::once(OsStr::new(end)).chain(self.operands.iter().map(OsString::as_os_str)));
		let paths = (!self.paths.is_empty())
			.then(|| std::iter::once(OsStr::new("--")).chain(self.paths.iter().map(OsString::as_os_str)));
		self
			.options
			.iter()
			.map(OsString::as_os_str)
			.chain(operands.into_iter().flatten())
			.chain(paths.into_iter().flatten())
			.collect()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Effect, Invocation, InvocationError, Program},
		crate::sandbox::Sandbox,
		std::{fs, path::Path},
	};

	impl Invocation {
		fn sample() -> Self {
			Self::git(Effect::Reads, Path::new("/tmp"), &["log", "-z"])
		}
	}

	#[test]
	fn operand_test_refuses_a_branch_named_like_an_option() {
		for name in ["-", "-D", "--force", "--upload-pack=evil"] {
			assert_eq!(Invocation::sample().operand(name), Err(InvocationError::OperandLooksLikeOption), "{name}");
		}
	}

	#[test]
	fn operand_test_refuses_an_empty_name() {
		assert_eq!(Invocation::sample().operand(""), Err(InvocationError::EmptyOperand));
	}

	#[test]
	fn arguments_test_names_come_after_end_of_options_whatever_the_call_order() {
		let invocation =
			Invocation::sample().paths(["-rf"]).operand("main").map(|invocation| invocation.option("--format", "%H"));
		let invocation = invocation.expect("main is a harmless name");
		assert_eq!(invocation.arguments(), ["log", "-z", "--format", "%H", "--end-of-options", "main", "--", "-rf"]);
	}

	#[test]
	fn arguments_test_a_path_named_like_an_option_stays_behind_the_separator() {
		let invocation = Invocation::sample().paths(["--cached", "-", "normal file"]);
		assert_eq!(invocation.arguments(), ["log", "-z", "--", "--cached", "-", "normal file"]);
	}

	#[test]
	fn name_test_command_is_found_behind_what_git_itself_is_told_and_nothing_of_mine_is_in_it() {
		let folder = Path::new("/repository");
		let hash = "1234567890123456789012345678901234567890";
		let unpack = Invocation::unpack(folder, &folder.join(".git"), Path::new("/log"), hash).expect("a hash");
		let login = Invocation::git(Effect::Reads, folder, &["--git-dir=/dev/null", "config", "--list"]);
		let commit = Invocation::git(Effect::Writes, folder, &["commit"]).option("-m", "my words");
		for (invocation, name) in [
			(unpack, "git unpack-file"),
			(login, "git config"),
			(commit, "git commit"),
			(Invocation::conflict_into(folder, Path::new("/log")), "git checkout"),
			(Invocation::version_of(Path::new("/opt/homebrew/bin/git"), folder), "git"),
			(Invocation::tool(Program::SshKeygen, Effect::Reads, folder, &["-l"]), "ssh-keygen"),
		] {
			assert_eq!(invocation.name(), name);
		}
	}

	#[test]
	fn value_test_value_that_looks_like_an_option_is_stored_and_not_obeyed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("values");
		for value in ["--unset-all", "--global", "-z", ""] {
			let add = Invocation::git(Effect::Writes, &folder, &["config", "--local", "--add"]);
			let add = add.operand("branch.topic.note").expect("a name").value(value);
			assert!(sandbox.run(add).succeeded(), "{value:?}");
		}
		let stored = sandbox.text(&folder, &["config", "--local", "--null", "--get-all", "branch.topic.note"]);
		assert_eq!(stored, "--unset-all\0--global\0-z\0\0");
	}

	#[test]
	fn hash_test_only_the_digits_of_a_hash_stand_where_git_reads_options() {
		let blame = || Invocation::git(Effect::Reads, Path::new("/repository"), &["blame"]);
		for word in ["", "-x", "--output=stolen", "abc xyz", "HEAD", "abc\n", "abc "] {
			assert_eq!(blame().hash(word), Err(InvocationError::NotAHash), "{word:?}");
		}
		let with_hash = blame().hash("0123abcDEF").expect("a hash").paths(["file"]);
		assert_eq!(with_hash.arguments(), ["blame", "0123abcDEF", "--", "file"]);
	}

	#[test]
	fn unpack_test_file_is_written_into_the_folder_of_the_app_and_the_log_names_the_repository() {
		let [folder, git, into] = ["/repository", "/repository/.git", "/app/1"].map(Path::new);
		let unpack = |hash| Invocation::unpack(folder, git, into, hash);
		let wanted = unpack("12ab").expect("a hash");
		assert_eq!(
			wanted.arguments(),
			["-C", "/app/1", "--git-dir", "/repository/.git", "--work-tree", "/app/1", "unpack-file", "12ab"]
		);
		assert_eq!(wanted.folder, folder);
		assert_eq!(unpack("HEAD:file").err(), Some(InvocationError::NotAHash));
		assert_eq!(unpack("--help").err(), Some(InvocationError::NotAHash));
	}

	#[test]
	fn gpgv_test_command_names_one_file_of_keys_and_no_word_that_reaches_a_network() {
		let [gpgv, folder, keys, signature] =
			["/gnupg/gpgv", "/repository", "/app/1/keys", "/app/1/signature"].map(Path::new);
		let check = Invocation::gpgv(gpgv, folder, keys, signature);
		// a word more would be an option that nobody looked at, as the ones that ask a key server are
		assert_eq!(check.arguments(), ["--status-fd", "1", "--keyring", "/app/1/keys", "/app/1/signature", "-"]);
		assert_eq!(check.program.to_string(), "/gnupg/gpgv");
		assert_eq!((check.effect, &*check.folder), (Effect::Reads, folder));
		assert_eq!((check.settings, check.environment), (vec![], vec![]));
	}

	#[test]
	fn lease_test_push_may_only_replace_one_named_branch_at_one_named_commit() {
		let push = || Invocation::git(Effect::Writes, Path::new("/repository"), &["push"]);
		// without a commit git would go by what it believes the remote to hold, or by nothing at all
		for expected in ["", "main", "abc123:", "abc 123", "-abc123", "abc123\n", "@"] {
			assert_eq!(push().lease("refs/heads/main", expected), Err(InvocationError::NotAHash), "{expected:?}");
		}
		// git cuts the word in two at its first colon, so a colon in the name would make the commit a part of it
		for reference in ["", "refs/heads/main:abc123", ":"] {
			assert_eq!(push().lease(reference, "abc123"), Err(InvocationError::NotOneReference), "{reference:?}");
		}
		let leased = push().lease("refs/heads/+main", "0123abcDEF").and_then(|push| push.operand("origin"));
		assert_eq!(
			leased.expect("a lease").arguments(),
			["push", "--force-with-lease=refs/heads/+main:0123abcDEF", "--end-of-options", "origin"]
		);
	}

	#[test]
	fn lease_test_branch_whose_accent_is_written_as_two_signs_goes_and_its_twin_with_one_sign_stays() {
		let sandbox = Sandbox::new();
		let remote = sandbox.root().join("remote.git");
		fs::create_dir(&remote).expect("folder");
		sandbox.git(&remote, &["init", "--quiet", "--bare", "--initial-branch=main"]);
		// a server that is no mac keeps every name the way it was sent
		sandbox.git(&remote, &["config", "core.precomposeUnicode", "false"]);
		let local = sandbox.repository("local");
		sandbox.git(&local, &["config", "core.precomposeUnicode", "true"]);
		sandbox.commit(&local, "file", "one");
		sandbox.git(&local, &["push", "--quiet", "../remote.git", "main"]);
		let [two_signs, one_sign] = ["refs/heads/cafe\u{301}", "refs/heads/caf\u{e9}"];
		// the disk of a mac takes the two names for one file, so each is packed before the next one is written
		for name in [two_signs, one_sign] {
			sandbox.git(&remote, &["update-ref", name, "main"]);
			sandbox.git(&remote, &["pack-refs", "--all"]);
		}
		let there = || sandbox.text(&remote, &["for-each-ref", "--format=%(refname)"]);
		assert_eq!(there(), [two_signs, one_sign, "refs/heads/main"].join("\n"));
		// both are at the commit that the lease expects, so git would take either of them
		let commit = sandbox.text(&remote, &["rev-parse", "main"]);
		let delete = Invocation::git(Effect::Writes, &local, &["push", "--quiet", "--delete"])
			.lease(two_signs, &commit)
			.and_then(|delete| delete.operand("../remote.git"))
			.and_then(|delete| delete.operand(two_signs));
		sandbox.run(delete.expect("names"));
		assert_eq!(there(), [one_sign, "refs/heads/main"].join("\n"));
	}

	#[test]
	fn absent_test_word_names_one_branch_and_never_a_commit_that_may_be_replaced() {
		let push = || Invocation::git(Effect::Writes, Path::new("/repository"), &["push"]);
		// git cuts the word in two at its first colon, so a colon in the name would make the rest of it a commit
		// that may be replaced, and a word without a name names no branch at all
		for reference in ["", ":", "refs/heads/main:abc123", "refs/heads/main:"] {
			assert_eq!(push().absent(reference), Err(InvocationError::NotOneReference), "{reference:?}");
		}
		let absent = push().absent("refs/heads/refs/heads/+main").and_then(|push| push.operand("origin"));
		assert_eq!(
			absent.expect("a name").arguments(),
			["push", "--force-with-lease=refs/heads/refs/heads/+main:", "--end-of-options", "origin"]
		);
	}

	#[test]
	fn without_test_only_the_digits_of_a_hash_stand_behind_the_sign_that_leaves_out() {
		let list = || Invocation::git(Effect::Reads, Path::new("/repository"), &["rev-list"]);
		for word in ["", "-x", "^abc", "HEAD", "abc\n", "abc --all"] {
			assert_eq!(list().without(word), Err(InvocationError::NotAHash), "{word:?}");
		}
		let left_out = list().hash("0a").and_then(|list| list.without("01aF"));
		let left_out = left_out.expect("digits");
		assert_eq!(left_out.arguments(), ["rev-list", "0a", "^01aF"]);
	}

	#[test]
	fn hash_prefix_test_only_digits_stand_behind_the_option_in_its_one_word() {
		let parse = || Invocation::git(Effect::Reads, Path::new("/repository"), &["rev-parse"]);
		for word in ["", "-x", "abc --all", "HEAD", "abc\n", "ab=c", "abcg"] {
			assert_eq!(parse().hash_prefix(word), Err(InvocationError::NotAHash), "{word:?}");
		}
		let listing = parse().hash_prefix("01aF").expect("digits");
		assert_eq!(listing.arguments(), ["rev-parse", "--disambiguate=01aF"]);
	}

	#[test]
	fn arguments_test_no_separators_without_names_or_paths() {
		assert_eq!(Invocation::sample().arguments(), ["log", "-z"]);
	}

	#[test]
	fn operand_test_branch_named_with_a_plus_never_forces_a_push() {
		let sandbox = Sandbox::new();
		let remote = sandbox.root().join("remote.git");
		fs::create_dir(&remote).expect("folder");
		sandbox.git(&remote, &["init", "--quiet", "--bare", "--initial-branch=main"]);
		let local = sandbox.repository("local");
		sandbox.commit(&local, "file", "one");
		sandbox.commit(&local, "file", "work of somebody else");
		sandbox.git(&local, &["push", "--quiet", "../remote.git", "main"]);
		let published = sandbox.text(&remote, &["rev-parse", "main"]);
		sandbox.git(&local, &["reset", "--quiet", "--hard", "HEAD~1"]);
		sandbox.commit(&local, "file", "diverged");
		sandbox.git(&local, &["branch", "+main"]);
		let push = Invocation::git(Effect::Writes, &local, &["push"])
			.operand("../remote.git")
			.and_then(|push| push.operand("+main"));
		// refusing the name is as good as a push that git rejects
		if let Ok(push) = push {
			sandbox.run(push);
		}
		assert_eq!(
			sandbox.text(&remote, &["rev-parse", "main"]),
			published,
			"the plus in the name of a branch forced the push"
		);
	}

	#[test]
	fn paths_test_names_go_to_git_with_the_signs_they_are_written_with() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("accent");
		let name = "cafe\u{301}";
		// the index has the two signs, and the repository tells git to join them
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "false"]);
		sandbox.commit(&folder, name, "one");
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let listed = Invocation::git(Effect::Reads, &folder, &["ls-files", "-z"]).paths([name]);
		assert_eq!(sandbox.run(listed).output, format!("{name}\0").into_bytes());
	}

	impl Sandbox {
		/// the files of a repository of jj that one name stands for
		fn named(&self, folder: &Path, name: &str) -> String {
			let list = Invocation::jj(Effect::Reads, folder, &["file", "list"]);
			let listed = self.run(list.option("--template", "path ++ \"\\0\"").paths([name]));
			assert!(listed.succeeded(), "{name:?}: {}", String::from_utf8_lossy(&listed.errors));
			String::from_utf8(listed.output).expect("names")
		}
	}

	#[test]
	fn jj_test_only_a_command_that_writes_saves_the_edited_files() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("edited");
		fs::write(folder.join("a.txt"), "a").expect("written");
		assert_eq!(sandbox.named(&folder, "a.txt"), "");
		sandbox.jj(&folder, &["util", "snapshot"]);
		assert_eq!(sandbox.named(&folder, "a.txt"), "a.txt\0");
	}

	#[test]
	fn paths_test_name_is_never_a_pattern_for_jj() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("names");
		let names = [
			"a (1).txt",
			"q|r~.txt",
			"q",
			"r~.txt",
			"*.txt",
			"-dash",
			"--help",
			"it's \"quoted\"",
			"back\\slash",
			"back\\nslash",
			"line\nfeed",
			"tab\tstop",
			"root:x",
			"~",
			"all()",
			"\u{fc}n\u{ef}",
		];
		for name in names {
			fs::write(folder.join(name), name).expect("written");
		}
		sandbox.jj(&folder, &["util", "snapshot"]);
		for name in names {
			assert_eq!(sandbox.named(&folder, name), format!("{name}\0"));
		}
	}

	#[test]
	fn option_test_value_with_a_dash_in_front_is_no_option_for_jj() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("dashes");
		for words in ["--help", "-m", "", "two\nlines"] {
			let describe = Invocation::jj(Effect::Writes, &folder, &["describe"]).option("--message", words);
			let described = sandbox.run(describe);
			assert!(described.succeeded(), "{words:?}: {}", String::from_utf8_lossy(&described.errors));
			let asked = Invocation::jj(Effect::Reads, &folder, &["log", "--no-graph"]).option("--revisions", "@");
			let said = sandbox.run(asked.option("--template", "description")).output;
			assert_eq!(String::from_utf8_lossy(&said).trim_end(), words);
		}
	}

	#[test]
	fn name_test_command_of_jj_goes_by_its_words_and_by_nothing_that_was_given_to_it() {
		let named = |options: &[&'static str]| Invocation::jj(Effect::Reads, Path::new("/"), options);
		assert_eq!(named(&["log", "--no-graph"]).option("--revisions", "secret").name(), "jj log");
		assert_eq!(named(&["util", "snapshot"]).name(), "jj util snapshot");
		assert_eq!(named(&["diff", "--git"]).paths(["a file"]).name(), "jj diff");
		assert_eq!(named(&["config", "get", "revsets.log"]).name(), "jj config get");
	}
}
