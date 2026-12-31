use {
	super::{
		Committer, Done, Field, GitError, Repository, SigningKey, Undoable, Unreadable, Warnings,
		host_keys::{HostFiles, Lead},
		whole_file::WholeFile,
	},
	crate::{
		command::{Effect, Invocation, Outcome, Program, RunError, Runner},
		undo::{Entry, Journal, JournalError, Kind, State},
	},
	serde::{Deserialize, Serialize},
	std::{
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		fs,
		io::{self, ErrorKind},
		iter,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// a setting with the one value that a setup gives it, or with none where the setup takes it out of the
/// config file
pub(super) type Wanted = (Setting, Option<Vec<u8>>);

/// a setting of git that a setup writes, for signing or for the name and email of commits
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
	Name,
	Email,
	Format,
	SigningKey,
	SignCommits,
	SignTags,
	AllowedSigners,
	/// the command that logs in to a host
	LogIn,
	/// the command that names a key of openssh where no setting does, which the app only reads, so that no undo entry
	/// can bring one along
	#[serde(skip)]
	KeyCommand,
}

impl Display for Setting {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Name => "user.name",
			Self::Email => "user.email",
			Self::Format => "gpg.format",
			Self::SigningKey => "user.signingKey",
			Self::SignCommits => "commit.gpgSign",
			Self::SignTags => "tag.gpgSign",
			Self::AllowedSigners => Signature::TRUSTED,
			Self::LogIn => "core.sshCommand",
			Self::KeyCommand => "gpg.ssh.defaultKeyCommand",
		})
	}
}

/// what git signs by itself, each with a setting that can only be on or off
#[derive(Clone, Copy)]
pub enum Switch {
	Commits,
	Tags,
}

impl From<Switch> for Setting {
	fn from(switch: Switch) -> Self {
		match switch {
			Switch::Commits => Self::SignCommits,
			Switch::Tags => Self::SignTags,
		}
	}
}

/// the config files that the app writes settings into
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConfigFile {
	OfTheRepository,
	/// the one in my home, which holds for every repository
	MyOwn,
}

impl ConfigFile {
	fn option(self) -> &'static str {
		match self {
			Self::OfTheRepository => "--local",
			Self::MyOwn => "--global",
		}
	}

	/// what stands in front of a question about every file that git reads where this one counts
	fn apart(self) -> &'static [&'static str] {
		match self {
			Self::OfTheRepository => &[],
			Self::MyOwn => &Signing::NO_REPOSITORY,
		}
	}

	/// the file of my own config that git writes, which is the second one only where the first is not there
	pub(super) fn of_home(home: &Path) -> PathBuf {
		let (first, second) = (home.join(".gitconfig"), home.join(".config/git/config"));
		match !first.exists() && second.exists() {
			true => second,
			false => first,
		}
	}

	/// where the file is, and nothing where that can't be said
	async fn path(self, runner: &Runner, folder: &Path) -> Option<PathBuf> {
		match self {
			Self::OfTheRepository => {
				let options = ["rev-parse", "--git-path", "config"];
				let asked = Invocation::git(Effect::Reads, folder, &options);
				let answer = Repository::answer(runner, asked).await.ok()??;
				let file = answer.strip_suffix(b"\n")?;
				Some(folder.join(OsStr::from_bytes(file)))
			}
			Self::MyOwn => Some(Self::of_home(runner.home()?)),
		}
	}
}

impl Setting {
	/// everything that says what signs, and whether it does
	pub const OF_A_KEY: [Self; 4] = [Self::Format, Self::SigningKey, Self::SignCommits, Self::SignTags];

	/// what the small file of a host says in the place of my own config
	pub(super) const OF_A_HOST: [Self; 2] = [Self::SigningKey, Self::Format];

	/// the name of a file as a setting holds it
	/// git reads a name that is not whole from the folder of each repository, and where it starts like a key,
	/// as the key itself, and a zero byte would cut short the word that carries the name to git
	pub(super) fn whole(file: &Path) -> Result<Vec<u8>, GitError> {
		let name = file.as_os_str().as_bytes();
		if file.is_absolute() && !name.contains(&0) {
			Ok(name.to_vec())
		} else {
			Err(GitError::FileUnreadable(ErrorKind::InvalidFilename))
		}
	}

	/// whether a value turns a switch on, by the words that git takes for a no
	pub fn is_yes(value: &[u8]) -> bool {
		let value = value.to_ascii_lowercase();
		![&b""[..], b"false", b"no", b"off", b"0"].contains(&&value[..])
	}

	/// the settings that some recorded values belong to
	pub(super) fn named(recorded: &[(Self, Vec<Vec<u8>>)]) -> Vec<Self> {
		recorded.iter().map(|(setting, _)| *setting).collect()
	}

	/// the name as git lists it, which is in small letters
	pub(super) fn listed(self) -> String {
		self.to_string().to_ascii_lowercase()
	}

	/// what git is asked for to hear of some settings and of no other one, so that nothing else of my own
	/// config ends up in the activity log
	pub(super) fn pattern(settings: &[Self]) -> String {
		let names = settings.iter();
		let names = names.map(|setting| setting.listed().replace('.', r"\."));
		format!("^({})$", names.collect::<Vec<_>>().join("|"))
	}

	/// every value that each of some settings has in one config file, in the order of the file
	pub(super) async fn read(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		settings: &[Self],
	) -> Result<Vec<(Self, Vec<Vec<u8>>)>, GitError> {
		let options = ["config", file.option(), "--null", "--get-regexp"];
		let asked = Invocation::git(Effect::Reads, folder, &options).operand(Self::pattern(settings))?;
		let listed = Repository::answer(runner, asked).await?.unwrap_or_default();
		let values_of = |setting: &Self| {
			let name = setting.listed();
			let is_switch = matches!(setting, Self::SignCommits | Self::SignTags);
			let entries = listed.split(|byte| *byte == 0);
			let values = entries.filter_map(|entry| match Field::split_once(entry, b"\n") {
				Some((found, value)) => (found == name.as_bytes()).then(|| Ok(value.to_vec())),
				None if entry != name.as_bytes() => None,
				// a switch without a value means yes, and git can only write it back with a value
				None if is_switch => Some(Ok(b"true".to_vec())),
				// git stops at any other setting without a value, and written back it would be a value that
				// nobody gave it
				None => Some(Err(GitError::Unreadable(Unreadable::Config))),
			});
			Ok((*setting, values.collect::<Result<_, _>>()?))
		};
		settings.iter().map(values_of).collect()
	}

	/// whether one config file is the only file of its place that has any of the settings it was read for
	/// beside the config of a repository git reads the files that it includes, and beside my own config the files
	/// that it includes and a second file in my home, and of all of them the value that git reads last is the
	/// one it uses
	/// where git writes a value in a file is not for the app to say, so beside another file an undo could bring
	/// a value back to a place where it wins as it never did, or where it is never used
	/// the config of a working tree does not count, because git reads all of it behind that of the repository
	async fn are_only_in(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		found: &[(Self, Vec<Vec<u8>>)],
	) -> Result<bool, GitError> {
		// git names the kind of a file as the option for it does
		let place = file.option().trim_start_matches('-').as_bytes();
		let options = [file.apart(), &["config", "--show-scope", "--null", "--get-regexp"]];
		let asked =
			Invocation::git(Effect::Reads, folder, &options.concat()).operand(Self::pattern(&Self::named(found)))?;
		let listed = Repository::answer(runner, asked).await?.unwrap_or_default();
		let words = listed.split(|byte| *byte == 0).collect::<Vec<_>>();
		// each setting stands behind the kind of file it is from, and those of the place hold the values of the
		// one file among them, so one more is one of another file
		let (said, _) = words.as_chunks::<2>();
		let said = said.iter().filter(|[kind, _]| *kind == place);
		let own = found.iter().map(|(_, values)| values.len());
		Ok(said.count() == own.sum::<usize>())
	}

	/// takes back what a setup wrote into one config file, if every setting still has what the setup gave it
	/// or what the setup found, which is what an undo leaves that git refused between two settings
	async fn put_back(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		journal: &Journal,
		entry: &Entry,
		after: &State,
		now: &State,
	) -> Result<(), GitError> {
		let (State::Settings(before), State::Settings(after), State::Settings(now)) = (&entry.before, after, now) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// a value that was written since is somebody's decision, and this would overwrite it
		let mut settings = now.iter();
		let is_as_left = settings.all(|setting| after.contains(setting) || before.contains(setting));
		if !is_as_left {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		if !Self::are_only_in(runner, folder, file, now).await? {
			return Err(GitError::DecidedElsewhere(entry.title.clone()));
		}
		let Err(refusal) = Self::write(runner, folder, file, now, before).await else {
			return Self::put_lines_back(runner, folder, file, &entry.lines).await;
		};
		// the old values of one setting go back one by one, and the first of them alone could as well be a
		// value that somebody chose since, so what a refusal left is written down as what the entry left
		let left = Self::read(runner, folder, file, &Self::named(before)).await?;
		journal.finish(entry.clone(), State::Settings(left))?;
		Err(refusal)
	}

	/// whether a line gives the setting a value once it stands in the right section, and says nothing else
	fn is_in(self, line: &[u8]) -> bool {
		let name = self.to_string();
		let last = name.rsplit('.').next().unwrap_or(&name);
		let line = line.trim_ascii();
		let is_end = |byte: &u8| *byte == b'=' || byte.is_ascii_whitespace();
		let end = line.iter().position(is_end).unwrap_or(line.len());
		// a value can go on in the next line, which would then be taken along
		line[..end].eq_ignore_ascii_case(last.as_bytes()) && !line.contains(&b'\n') && !line.ends_with(b"\\")
	}

	/// which lines of a config file give the setting a value, as far as that can be told without git
	fn places(self, lines: &[&[u8]]) -> Vec<usize> {
		let name = self.to_string();
		let (section, _) = name.rsplit_once('.').unwrap_or_default();
		let section = match section.split_once('.') {
			Some((section, part)) => format!("{section} \"{part}\""),
			None => String::from(section),
		};
		let mut is_here = false;
		let mut places = Vec::new();
		for (place, line) in lines.iter().enumerate() {
			if let Some(header) = line.trim_ascii_start().strip_prefix(b"[") {
				let header = header.split(|byte| *byte == b']').next().unwrap_or(header);
				is_here = header.eq_ignore_ascii_case(section.as_bytes());
			} else if is_here && self.is_in(line) {
				places.push(place);
			}
		}
		places
	}

	/// the very lines that gave some settings their values, because git writes a line anew and leaves out how it was
	/// spelled and the comment behind the value
	/// a setting is passed over where git has found more or fewer values than these lines have
	pub(super) async fn lines(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		found: &[(Self, Vec<Vec<u8>>)],
	) -> Vec<(Self, Vec<Vec<u8>>)> {
		if found.iter().all(|(_, values)| values.is_empty()) {
			return Vec::new();
		}
		let config = file.path(runner, folder).await.map(WholeFile::new);
		let config = config.and_then(|config| config.read().ok().flatten());
		let config = config.unwrap_or_default();
		let config = config.split(|byte| *byte == b'\n').collect::<Vec<_>>();
		let found = found.iter().filter_map(|(setting, values)| {
			let places = setting.places(&config).into_iter();
			let lines = places.map(|place| config[place].to_vec()).collect::<Vec<_>>();
			(!lines.is_empty() && lines.len() == values.len()).then_some((*setting, lines))
		});
		found.collect()
	}

	/// puts such lines in the place of the ones that git wrote for the same values
	async fn put_lines_back(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		lines: &[(Self, Vec<Vec<u8>>)],
	) -> Result<(), GitError> {
		if lines.is_empty() {
			return Ok(());
		}
		let Some(config) = file.path(runner, folder).await else {
			return Ok(());
		};
		let config = WholeFile::new(config);
		// a config that is gone has no line to put anything back into
		let Some(read) = config.read()? else {
			return Ok(());
		};
		let mut content = read.split(|byte| *byte == b'\n').collect::<Vec<_>>();
		for (setting, lines) in lines {
			let places = setting.places(&content);
			// an entry that came along with a repository could hold lines that say something else
			if places.len() == lines.len() && lines.iter().all(|line| setting.is_in(line)) {
				for (place, line) in places.into_iter().zip(lines) {
					content[place] = line;
				}
			}
		}
		let content = content.join(&b'\n');
		if content == read {
			return Ok(());
		}
		// the values are back by now, and the undo can be tried again for the lines
		let draft = config.draft(&content)?;
		let swapped = draft.swap(|now| now == Some(&read[..]));
		swapped.map_err(|error| match error {
			GitError::FileChangedSince(_) => GitError::FileUnwritable(ErrorKind::ResourceBusy),
			error => error,
		})
	}

	/// gives some settings exactly these values in one config file, and leaves alone what has them already
	async fn write(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		now: &[(Self, Vec<Vec<u8>>)],
		wanted: &[(Self, Vec<Vec<u8>>)],
	) -> Result<(), GitError> {
		let changed = wanted.iter().filter(|wanted| !now.contains(wanted));
		let written = Self::write_each(runner, folder, file, changed.clone()).await;
		// git puts a key or a format that my own config did not have at its end, behind what reads the keys of the
		// hosts, and every host would sign with it
		let mut decide = changed.map(|(setting, _)| setting);
		let led = match file == ConfigFile::MyOwn && decide.any(|setting| Self::OF_A_HOST.contains(setting)) {
			true => HostFiles::lead_last(runner, folder, Lead::LeftOut).await,
			false => Ok(()),
		};
		// where both are refused, what git said about the setting itself explains more
		written.and(led)
	}

	async fn write_each(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		changed: impl Iterator<Item = &(Self, Vec<Vec<u8>>)>,
	) -> Result<(), GitError> {
		for (setting, values) in changed {
			let git = |mode: &'static str| {
				Invocation::git(Effect::Writes, folder, &["config", file.option(), mode])
					.as_spelled()
					.operand(setting.to_string())
			};
			// the first value takes the place of every value there is, and the others follow it
			let modes = iter::once("--replace-all").chain(iter::repeat("--add"));
			let mut commands = Vec::new();
			for (mode, value) in modes.zip(values) {
				commands.push(git(mode)?.value(OsStr::from_bytes(value)));
			}
			if values.is_empty() {
				commands.push(git("--unset-all")?);
			}
			for command in commands {
				Repository::write(runner, command).await?;
			}
		}
		Ok(())
	}
}

/// one setting as a setup found it and as it will leave it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingChange {
	pub setting: Setting,
	/// every value that the config file has for the setting, and none where it is not set
	pub old: Vec<Vec<u8>>,
	/// the one value that the setting gets, and none where it is taken out of the config file
	pub new: Option<Vec<u8>>,
}

/// some settings as they are shown before they are written: each one with what the config file held when it
/// was read
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
	/// the config file that was read, which is the only one the setup is ever written into
	file: ConfigFile,
	/// what the undo menu calls the change
	title: String,
	settings: Vec<SettingChange>,
	/// whether git signs with gpg now and will not any more
	pub leaves_gpg: bool,
	/// whether hosts have a key of their own to sign with, which they keep
	pub keeps_hosts: bool,
}

impl Setup {
	pub(super) const OF_SIGNING: &'static str = "Set up signing";

	/// what one config file holds for some settings, beside what each of them is to hold
	pub(super) async fn shown(
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
		title: String,
		wanted: Vec<Wanted>,
	) -> Result<Self, GitError> {
		let asked = wanted.iter().map(|(setting, _)| *setting);
		let found = Setting::read(runner, folder, file, &asked.collect::<Vec<_>>()).await?;
		let settings = found.into_iter().zip(wanted);
		let settings = settings.map(|((setting, old), (_, new))| SettingChange { setting, old, new });
		let mut setup = Self { file, title, settings: settings.collect(), leaves_gpg: false, keeps_hosts: false };
		let becomes_ssh =
			setup.changes().any(|change| change.setting == Setting::Format && change.new.as_deref() == Some(b"ssh"));
		setup.leaves_gpg = becomes_ssh && Committer::signs_with_gpg(runner, folder, file.apart()).await?;
		Ok(setup)
	}

	pub fn title(&self) -> &str {
		&self.title
	}

	/// whether it goes into my own config, which counts in every repository
	pub fn is_my_own(&self) -> bool {
		self.file == ConfigFile::MyOwn
	}

	/// each change that the setup will make, where a setting that has its value already is none
	pub fn changes(&self) -> impl Iterator<Item = &SettingChange> {
		self.settings.iter().filter(|change| change.old != change.new.as_slice())
	}

	/// what a config file held when the setup was shown, and none where it was shown for another file
	fn found_in(&self, file: ConfigFile) -> Option<Vec<(Setting, Vec<Vec<u8>>)>> {
		let found = self.settings.iter();
		let found = found.map(|change| (change.setting, change.old.clone()));
		(self.file == file).then(|| found.collect())
	}

	/// what a config file holds for the settings of the setup, if the setup can be written into it
	async fn found_again(
		&self,
		runner: &Runner,
		folder: &Path,
		file: ConfigFile,
	) -> Result<Vec<(Setting, Vec<Vec<u8>>)>, GitError> {
		let asked = Setting::named(&self.wanted());
		let found = Setting::read(runner, folder, file, &asked).await?;
		// either what was shown is written, into the file it was shown for, or nothing is
		if self.found_in(file).as_ref() == Some(&found) { Ok(found) } else { Err(GitError::SettingsChangedSince) }
	}

	fn wanted(&self) -> Vec<(Setting, Vec<Vec<u8>>)> {
		let wanted = self.settings.iter();
		wanted.map(|change| (change.setting, Vec::from_iter(change.new.clone()))).collect()
	}
}

/// what the signature of a commit is worth
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signature {
	/// good, and made with a key that the allowed signers name or that gpg trusts
	Verified,
	/// good, and made with the key that github signs the commits with that it makes itself, which the app holds
	GitHub,
	/// good, and made with the key that github signed with until it replaced it in 2024
	OldGitHub,
	/// there, but its key is in no keyring of mine, or gpg can't check its kind, so nothing is known about it
	KeyMissing,
	/// good, but it or its key has expired
	Expired,
	/// there, and good as far as it could be checked, but nothing says whose key made it, or nothing could
	/// check it at all
	Unverified,
	/// there, but the repository shows another commit in the place of the one that is signed
	Replaced,
	/// not made over this commit, or made with a key that was revoked
	Bad,
	Unsigned,
}

impl Signature {
	const LIST: [&'static str; 6] = [
		"log",
		// exactly the commits that are named, in the order they are named
		"--no-walk=unsorted",
		// whose signature it is and which key made it, and on a line of its own the whole fingerprint of that
		// key, which git has where the key is in a keyring of mine
		"--format=%H%x00%G?%x00%GS%x00%GK%n%GF",
		// my own settings can add what a check printed to the output, and those of a repository can change its
		// encoding
		"--no-show-signature",
		"--encoding=UTF-8",
		// which commits are meant is said on the input, where git never takes a name for a file
		"--stdin",
	];
	/// prints objects as they are stored, each behind a line with its hash, its kind and its length
	const STORED: [&'static str; 2] = ["cat-file", "--batch"];
	/// the setting that names the file of the keys that count, and the one for the keys that were revoked
	const TRUSTED: &'static str = "gpg.ssh.allowedSignersFile";
	const REVOKED: &'static str = "gpg.ssh.revocationFile";
	/// the setting that lets a reference of the repository put another commit under a hash, where a tick is
	/// about the commit that the hash is of
	const REPLACING: &'static str = "core.useReplaceRefs";
	/// a file without a line, which trusts nobody and revokes nothing
	const NOBODY: &'static str = "/dev/null";

	/// what one line of git says about one commit
	fn parse(line: &[u8]) -> Option<(String, SignedBy)> {
		let [hash, letter, person, key] = line.split(|byte| *byte == 0).collect::<Vec<_>>()[..] else {
			return None;
		};
		let signature = match letter {
			b"G" => Self::Verified,
			b"U" => Self::Unverified,
			b"X" | b"Y" => Self::Expired,
			b"E" => Self::KeyMissing,
			b"B" | b"R" => Self::Bad,
			b"N" => Self::Unsigned,
			_ => return None,
		};
		let signed = SignedBy {
			signature,
			person: String::from_utf8_lossy(person).into_owned(),
			key: String::from_utf8_lossy(key).into_owned(),
		};
		Some((Field::hash(hash)?, signed))
	}

	/// what git lists about each commit, with the whole fingerprint of its key, which is empty where git found
	/// the key in no keyring
	/// a line for a commit has fields, and one without any is the fingerprint for the commit above it
	fn listed(listed: &[u8]) -> Option<Vec<(String, SignedBy, String)>> {
		let lines = listed.split(|byte| *byte == b'\n');
		let mut commits = Vec::new();
		for line in lines.filter(|line| !line.is_empty()) {
			if line.contains(&0) {
				let (commit, signed) = Self::parse(line)?;
				commits.push((commit, signed, String::new()));
			} else {
				commits.last_mut()?.2 = String::from_utf8_lossy(line).into_owned();
			}
		}
		Some(commits)
	}

	/// each commit that git has stored, with everything it holds
	/// anything that is no commit makes the whole answer none
	fn commits(mut stored: &[u8]) -> Option<Vec<(String, &[u8])>> {
		let mut commits = Vec::new();
		while !stored.is_empty() {
			let (title, rest) = Field::split_once(stored, b"\n")?;
			let [hash, b"commit", length] = title.split(|byte| *byte == b' ').collect::<Vec<_>>()[..] else {
				return None;
			};
			// the length says where the commit ends, because its words can hold anything, also such a title
			let (commit, rest) = rest.split_at_checked(Field::number(length)?)?;
			commits.push((Field::hash(hash)?, commit));
			stored = rest.strip_prefix(b"\n")?;
		}
		Some(commits)
	}

	/// what git has stored for some commits says which of them carry a signature: one that does starts out
	/// as unverified, because nothing has checked it yet
	fn stored(stored: &[u8]) -> Option<Vec<(String, Self)>> {
		let commits = Self::commits(stored)?.into_iter();
		let signatures = commits.map(|(hash, commit)| {
			// what a commit says about itself ends at the first empty line, and its message follows
			let (headers, _) = Field::split_once(commit, b"\n\n").unwrap_or((commit, b""));
			let mut headers = headers.split(|byte| *byte == b'\n');
			let is_signed = headers.any(|header| header.starts_with(b"gpgsig ") || header.starts_with(b"gpgsig-sha256 "));
			let signature = if is_signed { Self::Unverified } else { Self::Unsigned };
			(hash, signature)
		});
		Some(signatures.collect())
	}
}

/// what the signature of a commit is worth, and who made it with which key as far as git can say it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedBy {
	pub signature: Signature,
	/// whose key it is as the allowed signers or gpg say it, and empty where they name nobody
	pub person: String,
	/// what openssh shows to tell keys apart, and empty where the check did not get as far as the key
	pub key: String,
}

impl Display for SignedBy {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		// where nothing vouches for a key, its name is only what it calls itself, which anybody can call a key of
		// their own, so the words never say that this person signed
		let person = &self.person;
		match self.signature {
			Signature::Verified => write!(formatter, "Verified, signed by {person}"),
			// never the name of the author, who may be anybody that pressed a button there
			Signature::GitHub => formatter.write_str("Verified, signed by GitHub"),
			Signature::OldGitHub => formatter.write_str(
				"Not verified. Signed with the key GitHub used until January 2024. GitHub replaced it because the private key may have leaked",
			),
			Signature::Replaced => formatter.write_str(
				"Not verified. A replace ref shows another commit here, not the one that was signed",
			),
			Signature::KeyMissing => formatter.write_str(
				"Not verified. The key that signed this isn't on this Mac, or GPG can't check this kind of signature",
			),
			Signature::Expired => write!(
				formatter,
				"Not verified. The signature checks out, but it or its key has expired. The key claims to be {person}"
			),
			Signature::Unverified if self.key.is_empty() => {
				formatter.write_str("Not verified. Git couldn't check this signature")
			}
			// openssh knows a key that nobody named by nothing but its fingerprint
			Signature::Unverified if person.is_empty() => formatter.write_str(
				"Not verified. This key isn't in your allowed signers, or isn't allowed for this commit's date",
			),
			Signature::Unverified => write!(
				formatter,
				"Not verified. The signature checks out, but you haven't confirmed whose key this is. It claims to be {person}"
			),
			Signature::Bad => formatter.write_str(
				"Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git",
			),
			Signature::Unsigned => formatter.write_str("Not signed"),
		}
	}
}

impl Repository {
	/// what a signing setup would write into the config of this repository, to show before it is written
	/// whose keys count is no part of it, because only my own config says that
	pub async fn signing_setup(&self, key: impl Into<SigningKey>) -> Result<Setup, GitError> {
		let (file, title) = (ConfigFile::OfTheRepository, String::from(Setup::OF_SIGNING));
		let wanted = key.into().wanted()?;
		Setup::shown(&self.runner, &self.folder, file, title, wanted).await
	}

	/// what leaving it to my own config to say what signs here would write, to show before it is written
	pub async fn default_signing_setup(&self) -> Result<Setup, GitError> {
		let (file, title) = (ConfigFile::OfTheRepository, String::from("Sign the default way"));
		let wanted = Setting::OF_A_KEY.map(|setting| (setting, None));
		Setup::shown(&self.runner, &self.folder, file, title, wanted.to_vec()).await
	}

	/// what the config of the repository holds for some settings, in the form the undo journal compares
	pub(super) async fn settings(&self, settings: &[Setting]) -> Result<State, GitError> {
		let file = ConfigFile::OfTheRepository;
		let found = Setting::read(&self.runner, &self.folder, file, settings).await?;
		Ok(State::Settings(found))
	}

	/// writes a setup into the config of the repository, if its settings are still as the setup was shown
	pub(super) async fn configure(&self, setup: &Setup) -> Result<Done, GitError> {
		let (file, wanted) = (ConfigFile::OfTheRepository, setup.wanted());
		let found = setup.found_again(&self.runner, &self.folder, file).await?;
		let write = Setting::write(&self.runner, &self.folder, file, &found, &wanted);
		let (title, before) = (setup.title.clone(), State::Settings(found.clone()));
		let entry = self.change(Kind::Configured, title, before, write).await?;
		Ok(entry.map_or(Done::Quietly, Done::Configured))
	}

	/// takes back a setup, if every setting still has the value that the setup gave it
	pub(super) async fn put_settings_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let (file, journal) = (ConfigFile::OfTheRepository, self.journal());
		Setting::put_back(&self.runner, &self.folder, file, &journal, entry, after, now).await?;
		journal.retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// what the signature of each of some commits is worth, in the order they are named
	pub async fn signatures(&self, commits: &[String]) -> Result<Vec<(String, Signature)>, GitError> {
		let checked = self.checked(commits).await?.into_iter();
		Ok(checked.map(|(commit, signed)| (commit, signed.signature)).collect())
	}

	/// what the signature of one commit is worth, with the words that say why
	pub async fn signed_by(&self, commit: &str) -> Result<SignedBy, GitError> {
		let mut checked = self.checked(&[String::from(commit)]).await?;
		let (_, signed) = checked.pop().ok_or(GitError::NoSuchCommit)?;
		Ok(signed)
	}

	/// the commits that carry a signature are checked by one command for all of them, and the others by none
	async fn checked(&self, commits: &[String]) -> Result<Vec<(String, SignedBy)>, GitError> {
		// git starts the program that the settings name for the check
		self.check_programs().await?;
		let line = |commit: &String| [commit.as_bytes(), b"\n"].concat();
		let shown =
			Invocation::git(Effect::Reads, &self.folder, &Signature::STORED).input(commits.iter().flat_map(line).collect());
		let stored = shown.clone().setting(Signature::REPLACING, "false");
		let stored = Self::read(&self.runner, stored, Warnings::SpoilTheAnswer).await?;
		// git itself calls a commit unsigned when it could not even start to check its signature, as it is
		// without a file of allowed signers, so what the commit holds says whether it is signed
		// each line of the input is one name to this command and never an option, and the hashes it answers with
		// are all that the check below is given
		let unknown = Signature::stored(&stored).ok_or(GitError::NoSuchCommit)?;
		let unknown = unknown.into_iter().map(|(commit, signature)| {
			let signed = SignedBy { signature, person: String::new(), key: String::new() };
			(commit, signed)
		});
		let mut signatures = unknown.collect::<Vec<_>>();
		let mut fingerprints = vec![String::new(); signatures.len()];
		let signed = signatures.iter().filter(|(_, signed)| signed.signature == Signature::Unverified);
		let mut unchecked = signed.map(|(commit, _)| commit.clone()).collect::<Vec<_>>();
		if unchecked.is_empty() {
			return Ok(signatures);
		}
		let check = self.check(&Signature::LIST).await?;
		while !unchecked.is_empty() {
			let list = check.clone().input(unchecked.iter().flat_map(line).collect());
			// git says on its error output what a check ran into, which is no part of the list
			let outcome = self.runner.run(list).await.map_err(GitError::Run)?;
			outcome.logged.map_err(GitError::Unlogged)?;
			let listed = Signature::listed(&outcome.output).ok_or(GitError::Unreadable(Unreadable::Signatures))?;
			for ((commit, signed), fingerprint) in signatures.iter_mut().zip(&mut fingerprints) {
				let checked = listed.iter().find(|(listed, ..)| listed == commit);
				let checked = checked.filter(|(_, checked, _)| checked.signature != Signature::Unsigned);
				if let Some((_, checked, found)) = checked {
					signed.clone_from(checked);
					fingerprint.clone_from(found);
				}
			}
			if outcome.succeeded() {
				break;
			}
			// at a signature of a kind that git does not know, git gives up on every commit that follows, so
			// that one stays unverified and the ones behind it are asked about again
			if outcome.exit.is_none() || listed.len() >= unchecked.len() {
				return Err(GitError::Refused(outcome));
			}
			unchecked.drain(..=listed.len());
		}
		// git calls a signature bad where the program that checks it could not run, and names no key then, which gpg
		// always does for one that is bad
		let is_unchecked = |signed: &SignedBy| signed.signature == Signature::Bad && signed.key.is_empty();
		if signatures.iter().any(|(_, signed)| is_unchecked(signed)) && self.runner.has_lost_openssh() {
			let unchecked = signatures.iter_mut().map(|(_, signed)| signed);
			for signed in unchecked.filter(|signed| is_unchecked(signed)) {
				signed.signature = Signature::Unverified;
			}
		}
		// the history shows what a reference of the repository puts in the place of a commit, and neither a tick
		// nor words that say that a signature fits may stand beside words that nobody signed
		let is_signed = |signed: &SignedBy| !matches!(signed.signature, Signature::Unsigned | Signature::Bad);
		let stored = Signature::commits(&stored).ok_or(GitError::NoSuchCommit)?;
		if signatures.iter().any(|(_, signed)| is_signed(signed)) {
			let shown = Self::read(&self.runner, shown, Warnings::SpoilTheAnswer).await?;
			let shown = Signature::commits(&shown).ok_or(GitError::NoSuchCommit)?;
			let shown = stored.iter().zip(&shown);
			for ((_, signed), (stored, shown)) in signatures.iter_mut().zip(shown) {
				if is_signed(signed) && stored != shown {
					signed.signature = Signature::Replaced;
				}
			}
		}
		self.check_against_github(&mut signatures, &fingerprints, &stored).await?;
		Ok(signatures)
	}

	/// a command that checks signatures, where my own config alone says whose keys count and which are revoked: the
	/// config of a repository comes from whoever made the repository, who would otherwise name a file of their own
	async fn check(&self, options: &[&'static str]) -> Result<Invocation, GitError> {
		let mut check = Invocation::git(Effect::Reads, &self.folder, options).setting(Signature::REPLACING, "false");
		for setting in [Signature::TRUSTED, Signature::REVOKED] {
			let file = Signing::named_by_me(&self.runner, &self.folder, &[], setting).await?;
			check = check.setting(setting, file.unwrap_or_else(|| PathBuf::from(Signature::NOBODY)));
		}
		Ok(check)
	}
}

/// a public key as openssh writes it on one line: its kind, its bytes, and words about it
/// nothing outside can change a part of it, because it is written into the file of allowed signers as it is,
/// where a line feed would start a line of its own
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyText {
	key_type: String,
	/// the bytes of the key in base64
	blob: String,
	comment: String,
}

impl KeyText {
	/// the bytes of every key start with the length of the name of its kind, three zero bytes first, which base64
	/// writes as these letters
	const START: &'static str = "AAAA";
	/// far more than the longest key, so that a file which only has the name of one never fills the memory
	const LARGEST: u64 = 64 * 1024;

	/// the first line of a file that is no comment, where it looks like a public key
	pub(super) fn in_file(file: &Path) -> Option<Self> {
		// a link is followed, as openssh follows it, but what is no file is never opened, because reading
		// a pipe or a device would wait forever or never end
		let metadata = fs::metadata(file).ok()?;
		if !metadata.is_file() || metadata.len() > Self::LARGEST {
			return None;
		}
		let content = fs::read(file).ok()?;
		let mut lines = content.split(|byte| *byte == b'\n').map(<[u8]>::trim_ascii);
		let line = lines.find(|line| !line.is_empty() && !line.starts_with(b"#"))?;
		let line = String::from_utf8_lossy(line);
		Self::from_words(&line.split_ascii_whitespace().collect::<Vec<_>>())
	}

	pub fn key_type(&self) -> &str {
		&self.key_type
	}

	/// whether both are one key, whatever stands behind them
	pub fn is_same(&self, other: &Self) -> bool {
		self.blob == other.blob
	}

	/// whether some text holds this key
	pub(super) fn is_in(&self, text: &[u8]) -> bool {
		let mut words = text.split(u8::is_ascii_whitespace);
		words.any(|word| word == self.blob.as_bytes())
	}

	pub fn comment(&self) -> &str {
		&self.comment
	}

	/// a key from text that somebody pasted: one line with a kind and bytes that belong to a key
	/// the half of a key that is a secret has another form, and must never get as far as a command or the log
	fn pasted(text: &str) -> Option<Self> {
		let words = text.trim().lines().collect::<Vec<_>>();
		let [line] = words[..] else {
			return None;
		};
		let words = line.split_ascii_whitespace().collect::<Vec<_>>();
		let is_key = |blob: &&str| blob.starts_with(Self::START);
		words.get(1).filter(|blob| is_key(blob))?;
		// everything behind the key counts as words about it, which are written into the file of allowed signers
		if line.contains("PRIVATE KEY") {
			return None;
		}
		Self::from_words(&words)
	}

	fn from_words(words: &[&str]) -> Option<Self> {
		let [key_type, blob, comment @ ..] = words else {
			return None;
		};
		Some(Self { key_type: String::from(*key_type), blob: String::from(*blob), comment: comment.join(" ") })
	}
}

/// the text to copy to where a public key is asked for, such as github or tangled
impl Display for KeyText {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		write!(formatter, "{} {}", self.key_type, self.blob)?;
		if self.comment.is_empty() { Ok(()) } else { write!(formatter, " {}", self.comment) }
	}
}

/// a public key in a file, which openssh took for a key
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
	pub file: PathBuf,
	pub text: KeyText,
	/// what openssh shows to tell keys apart, as in `SHA256:…`
	pub fingerprint: String,
}

impl PublicKey {
	/// prints one line per key on its input, and leaves out the lines that are no key
	const FINGERPRINTS: [&'static str; 5] = ["-l", "-E", "sha256", "-f", "-"];

	/// what the files of a folder hold whose names end in `.pub`, ordered by name
	fn candidates(folder: &Path) -> io::Result<Vec<(PathBuf, KeyText)>> {
		let entries = match fs::read_dir(folder) {
			Ok(entries) => entries,
			// a new mac has no folder of keys yet
			Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
			Err(error) => return Err(error),
		};
		let mut files = entries.map(|entry| entry.map(|entry| entry.path())).collect::<io::Result<Vec<_>>>()?;
		files.retain(|file| file.extension().is_some_and(|extension| extension == "pub"));
		files.sort();
		let keys = files.into_iter().filter_map(|file| {
			let text = KeyText::in_file(&file)?;
			Some((file, text))
		});
		Ok(keys.collect())
	}

	/// the fingerprint that openssh printed for each of some keys, by the numbers they went in under
	fn fingerprints(printed: &[u8], keys: usize) -> Option<Vec<Option<String>>> {
		let mut fingerprints = vec![None; keys];
		let lines = printed.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
		for line in lines {
			let [_bits, fingerprint, number, _kind] = line.split(|byte| *byte == b' ').collect::<Vec<_>>()[..] else {
				return None;
			};
			let place = fingerprints.get_mut(Field::number(number)?)?;
			if place.is_some() || !fingerprint.starts_with(b"SHA256:") {
				return None;
			}
			*place = Some(String::from_utf8(fingerprint.to_vec()).ok()?);
		}
		Some(fingerprints)
	}
}

/// signing as far as it belongs to this mac and to no repository: the installed openssh, its keys, and my own
/// git settings
#[derive(Clone, Debug)]
pub struct Signing {
	pub(crate) runner: Arc<Runner>,
	/// the folder of the app, where these commands run and where it keeps the old values of my own settings
	/// and the lines it took out of my allowed signers
	/// a repository never keeps them, because an undo entry that came along with one could then write whatever it
	/// says into my own config, or among the keys that i trust
	pub(super) folder: PathBuf,
}

impl Signing {
	/// stands in front of what is asked about my own settings
	/// the folder of the app can lie in a repository, as it does where my home is one for its dotfiles, and git
	/// would answer with the config of that repository, or with what my own config says for that one alone
	pub(super) const NO_REPOSITORY: [&'static str; 1] = ["--git-dir=/dev/null"];

	pub fn new(runner: Arc<Runner>, folder: PathBuf) -> Self {
		Self { runner, folder }
	}

	/// the same settings, whose commands run as a part of something that shows
	pub(crate) fn through(self, runner: &Arc<Runner>) -> Self {
		Self { runner: Arc::clone(runner), ..self }
	}

	/// what the names of the kinds begin with that are kept in a device of their own
	const IN_HARDWARE: &'static str = "sk-";

	/// the kinds of keys that the installed openssh can make, by the names it has for them and in its order, with the
	/// ones that need a device at the end
	/// certificates are no kind for a new key, so openssh is asked for the plain ones
	pub async fn key_types(&self) -> Result<Vec<String>, GitError> {
		let options = ["-Q", "key-plain"];
		let asked = Invocation::tool(Program::Ssh, Effect::Reads, &self.folder, &options);
		let answer = self.openssh(asked).await?;
		if !answer.succeeded() {
			return Err(GitError::Refused(answer));
		}
		let types = Self::types(&answer.output);
		let mut types = types.ok_or(GitError::Unreadable(Unreadable::KeyTypes))?;
		types.sort_by_key(|kind| Self::is_in_hardware(kind));
		Ok(types)
	}

	pub fn is_in_hardware(kind: &str) -> bool {
		kind.starts_with(Self::IN_HARDWARE)
	}

	/// one name per line, where an openssh that knows no kind of key has not answered the question
	fn types(answer: &[u8]) -> Option<Vec<String>> {
		let lines = answer.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
		let types = lines.map(|line| {
			let is_name = line.iter().all(u8::is_ascii_graphic);
			is_name.then(|| String::from_utf8_lossy(line).into_owned())
		});
		types.collect::<Option<Vec<_>>>().filter(|types| !types.is_empty())
	}

	/// the folder in my home where openssh keeps keys
	pub fn keys_folder(&self) -> Option<PathBuf> {
		Some(self.runner.home()?.join(".ssh"))
	}

	/// the public keys in a folder, normally `~/.ssh`, which is every file with a name that ends in `.pub` and
	/// a first line that openssh takes for a key
	pub async fn public_keys(&self, folder: &Path) -> Result<Vec<PublicKey>, GitError> {
		let folder = folder.to_path_buf();
		let found = smol::unblock(move || PublicKey::candidates(&folder)).await;
		let found = found.map_err(GitError::unreadable)?;
		let texts = found.iter().map(|(_, text)| text).collect::<Vec<_>>();
		let fingerprints = self.fingerprints(&texts).await?;
		let keys = found.into_iter().zip(fingerprints);
		Ok(
			keys
				.filter_map(|((file, text), fingerprint)| Some(PublicKey { file, text, fingerprint: fingerprint? }))
				.collect(),
		)
	}

	/// what openssh shows to tell each of some keys apart, and nothing for a text that it takes for no key
	pub async fn fingerprints(&self, keys: &[&KeyText]) -> Result<Vec<Option<String>>, GitError> {
		if keys.is_empty() {
			return Ok(Vec::new());
		}
		// each key goes in with its number in the place of its comment, by which its line of the answer is found
		let numbered = keys.iter().enumerate();
		let numbered =
			numbered.map(|(number, key)| format!("{} {} {number}\n", key.key_type, key.blob)).collect::<String>();
		let options = PublicKey::FINGERPRINTS;
		let asked =
			Invocation::tool(Program::SshKeygen, Effect::Reads, &self.folder, &options).input(numbered.into_bytes());
		// openssh ends with a failure when none of the lines is a key, which is an answer like any other
		let printed = self.openssh(asked).await?.output;
		PublicKey::fingerprints(&printed, keys.len()).ok_or(GitError::Unreadable(Unreadable::Fingerprints))
	}

	/// the public key that somebody pasted, if openssh takes it for one
	pub async fn pasted_key(&self, text: &str) -> Result<KeyText, GitError> {
		let key = KeyText::pasted(text).ok_or(GitError::NotAPublicKey)?;
		let fingerprints = self.fingerprints(&[&key]).await?;
		let is_key = fingerprints.iter().any(Option::is_some);
		is_key.then_some(key).ok_or(GitError::NotAPublicKey)
	}

	/// what a signing setup would write into my own config, to show before it is written
	/// the list of allowed signers is about keys of openssh alone, so with a key of gpg it stays as it is
	pub async fn setup(&self, key: impl Into<SigningKey>, signers: &Path) -> Result<Setup, GitError> {
		let (file, title) = (ConfigFile::MyOwn, String::from(Setup::OF_SIGNING));
		let key = key.into();
		let mut wanted = key.wanted()?;
		if let SigningKey::Ssh(_) = key {
			wanted.push((Setting::AllowedSigners, Some(Setting::whole(signers)?)));
		}
		let mut setup = Setup::shown(&self.runner, &self.folder, file, title, wanted).await?;
		setup.keeps_hosts = self.has_signing_hosts().await?;
		Ok(setup)
	}

	/// what switching the signing of every commit or of every tag on or off would write
	pub async fn switch(&self, switch: Switch, is_on: bool) -> Result<Setup, GitError> {
		let things = match switch {
			Switch::Commits => "commits",
			Switch::Tags => "tags",
		};
		let title = match is_on {
			true => format!("Sign {things}"),
			false => format!("Stop signing {things}"),
		};
		let wanted = vec![(switch.into(), Some(is_on.to_string().into_bytes()))];
		Setup::shown(&self.runner, &self.folder, ConfigFile::MyOwn, title, wanted).await
	}

	/// what naming a file of allowed signers would write, for a config that signs and names none
	pub async fn signers_setup(&self, signers: &Path) -> Result<Setup, GitError> {
		let title = String::from("Set the allowed signers file");
		let wanted = vec![(Setting::AllowedSigners, Some(Setting::whole(signers)?))];
		Setup::shown(&self.runner, &self.folder, ConfigFile::MyOwn, title, wanted).await
	}

	/// writes a setup into my own config, if its settings are still as the setup was shown
	pub async fn set_up(&self, setup: &Setup) -> Result<Done, GitError> {
		let journal = self.journal();
		let _alone = smol::unblock(move || journal.lock()).await?;
		self.forget_the_expired()?;
		let wanted = setup.wanted();
		let asked = Setting::named(&wanted);
		let before = setup.found_again(&self.runner, &self.folder, ConfigFile::MyOwn).await?;
		let title = setup.title.clone();
		// written down before anything is written, so that a crash leaves the old values behind
		let mut entry = self.journal().begin(Kind::Configured, title, State::Settings(before.clone()))?;
		let file = ConfigFile::MyOwn;
		entry.lines = Setting::lines(&self.runner, &self.folder, file, &before).await;
		let written = self.write(&before, &wanted).await;
		let after = State::Settings(self.settings(&asked).await?);
		let entry = self.record(entry, after, written)?;
		Ok(entry.map_or(Done::Quietly, Done::Configured))
	}

	/// takes the line of a signer out of the file of allowed signers
	/// the line is written down in the folder of the app before it goes, so that an undo can put it back, also
	/// after a crash or on another day
	pub async fn remove_signer(&self, signers: &AllowedSigners, signer: &Signer) -> Result<Done, GitError> {
		let journal = self.journal();
		let _alone = smol::unblock(move || journal.lock()).await?;
		self.forget_the_expired()?;
		let before = signers.times(&signer.line)?;
		let title = format!("Remove {} from the allowed signers", signer.principals);
		let entry = self.journal().begin(Kind::Deleted, title, before)?;
		let removed = signers.remove(signer);
		let after = signers.times(&signer.line)?;
		let entry = self.record(entry, after, removed)?;
		Ok(entry.map_or(Done::Quietly, Done::Deleted))
	}

	/// writes down what a change left behind, or forgets the entry of a change that changed nothing
	/// gives back the number of the entry, and none where nothing changed
	pub(super) fn record(
		&self,
		entry: Entry,
		after: State,
		changed: Result<(), GitError>,
	) -> Result<Option<u64>, GitError> {
		let id = entry.id;
		let recorded = if after == entry.before {
			self.journal().remove(id).map(|()| None)
		} else {
			self.journal().finish(entry, after).map(|()| Some(id))
		};
		match (changed, recorded) {
			// the refusal itself explains more than a failure to write down what it left behind
			(Err(refusal), _) => Err(refusal),
			(Ok(()), Err(unrecorded)) => Err(GitError::NotRecorded(Box::new(unrecorded.into()))),
			(Ok(()), Ok(entry)) => Ok(entry),
		}
	}

	/// what an undo would take back, which is read without git and changes nothing
	pub fn undoable(&self) -> Undoable {
		Undoable::of(&self.journal())
	}

	/// takes back the newest setup of my own config or removal of an allowed signer, if what it changed is
	/// still as it left it, and if it is the one with the number that is meant, where one is
	pub async fn undo(&self, only: Option<u64>) -> Result<Done, GitError> {
		let journal = self.journal();
		let _alone = smol::unblock(move || journal.lock()).await?;
		self.forget_the_expired()?;
		let is_meant = |id: u64| match only {
			Some(only) if only != id => Err(GitError::NotTheLastAction),
			_ => Ok(()),
		};
		for id in self.journal().ids()? {
			let entry = self.journal().read(id)?;
			let now = self.current(&entry.before).await?;
			let Some(after) = &entry.after else {
				if now == entry.before {
					// the app stopped before anything was written, so nothing is left to say or to keep
					self.journal().remove(id)?;
					// the button that meant it must not say that something else was done, nor take that back
					if only == Some(id) {
						return Ok(Done::NothingToUndo);
					}
					continue;
				}
				is_meant(id)?;
				self.journal().retire(id)?;
				return Err(GitError::UndoInterrupted(entry.title));
			};
			is_meant(id)?;
			let put_back = self.put_back(&entry, after, &now).await;
			// an entry that can never be undone again must not stand in the way of the ones before it, while
			// one that was refused halfway is tried again
			let is_over = matches!(
				put_back,
				Ok(())
					| Err(
						GitError::UndoStale(_)
							| GitError::DecidedElsewhere(_)
							| GitError::HostKeyGone(_)
							| GitError::HostHasAKey { .. }
							| GitError::HostTriesOthers { .. }
					)
			);
			if is_over {
				self.journal().retire(id)?;
			}
			return put_back.map(|()| Done::Undone(entry.title));
		}
		match only {
			Some(_) => Err(GitError::NotTheLastAction),
			None => Ok(Done::NothingToUndo),
		}
	}

	/// the settings or the line that a recorded state describes, as they are now
	pub(super) async fn current(&self, recorded: &State) -> Result<State, GitError> {
		match recorded {
			State::Settings(recorded) => {
				let now = self.settings(&Setting::named(recorded)).await?;
				Ok(State::Settings(now))
			}
			State::Signer { file, line, .. } => AllowedSigners::recorded(file).times(line),
			State::HostKey { host, used, .. } => self.host_key(host, *used),
			_ => Err(GitError::Journal(JournalError::Damaged)),
		}
	}

	/// puts back what an entry found, and says `UndoStale` where what the entry left is no longer as it left it
	async fn put_back(&self, entry: &Entry, after: &State, now: &State) -> Result<(), GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		match (&entry.before, after, now) {
			(State::Settings(_), State::Settings(_), State::Settings(_)) => {
				let (file, journal) = (ConfigFile::MyOwn, self.journal());
				Setting::put_back(&self.runner, &self.folder, file, &journal, entry, after, now).await
			}
			(
				State::Signer { file, line, place, .. },
				State::Signer { times: left, .. },
				State::Signer { times: now, .. },
			) => {
				// a line like this one that was added or taken out since is my decision, while the other lines
				// can have moved, which is nothing to keep this one away for
				if now != left {
					return Err(stale());
				}
				// only what the app lists as a signer goes into the file that says whose keys count
				let signer = Signer::parse(line).ok_or(GitError::Journal(JournalError::Damaged))?;
				AllowedSigners::recorded(file).put_back(&signer, *place)
			}
			(State::HostKey { .. }, left, now) => {
				// a key that was chosen since is my decision
				if now != left {
					return Err(stale());
				}
				self.put_host_key_back(entry, now).await
			}
			_ => Err(GitError::Journal(JournalError::Damaged)),
		}
	}

	/// the file of allowed signers that my own config names, and none where it names none
	pub async fn allowed_signers(&self) -> Result<Option<AllowedSigners>, GitError> {
		let (apart, setting) = (&Self::NO_REPOSITORY, Signature::TRUSTED);
		let named = Self::named_by_me(&self.runner, &self.folder, apart, setting).await?;
		Ok(named.map(AllowedSigners::new))
	}

	/// the file that my own config and the config of this mac name under a setting, with the files they
	/// include, whatever the config of the repository in a folder says
	/// some words can stand in front that say which repository counts
	async fn named_by_me(
		runner: &Runner,
		folder: &Path,
		apart: &[&'static str],
		setting: &'static str,
	) -> Result<Option<PathBuf>, GitError> {
		// git itself knows what a `~` in front stands for
		// it is asked about no single file, because my own config can be two files, of which git reads both and
		// answers a question about my own config from the first one alone
		let options = ["config", "--show-scope", "--null", "--type=path", "--get-all", setting];
		let asked = Invocation::git(Effect::Reads, folder, &[apart, &options].concat());
		let listed = Repository::answer(runner, asked).await?.unwrap_or_default();
		let words = listed.split(|byte| *byte == 0).collect::<Vec<_>>();
		// each value stands behind where it is from, and the last one counts, as it does for git
		let (values, _) = words.as_chunks::<2>();
		let named = values.iter().rev().find_map(|value| match value {
			[b"system" | b"global", file] => Some(PathBuf::from(OsStr::from_bytes(file))),
			_ => None,
		});
		// a name that is not whole is read by git from the folder of each repository, which makes it a file of
		// the repository and none of mine
		Ok(named.filter(|file| file.is_absolute()))
	}

	/// an entry lives as long as one of a repository, and these have nothing else to let go of
	pub(super) fn forget_the_expired(&self) -> Result<(), GitError> {
		for expired in self.journal().expired()? {
			self.journal().remove(expired)?;
		}
		Ok(())
	}

	async fn settings(&self, settings: &[Setting]) -> Result<Vec<(Setting, Vec<Vec<u8>>)>, GitError> {
		Setting::read(&self.runner, &self.folder, ConfigFile::MyOwn, settings).await
	}

	async fn write(&self, now: &[(Setting, Vec<Vec<u8>>)], wanted: &[(Setting, Vec<Vec<u8>>)]) -> Result<(), GitError> {
		Setting::write(&self.runner, &self.folder, ConfigFile::MyOwn, now, wanted).await
	}

	pub(super) fn journal(&self) -> Journal {
		Journal::new(&self.folder).keeping(self.runner.undo_kept())
	}

	/// what openssh answers, where an openssh that can't be started is called by its name
	async fn openssh(&self, asked: Invocation) -> Result<Outcome, GitError> {
		let outcome = match self.runner.run(asked).await {
			Err(RunError::Start(kind)) => return Err(GitError::NoOpenSsh(kind)),
			outcome => outcome.map_err(GitError::Run)?,
		};
		outcome.logged.map_err(GitError::Unlogged)?;
		Ok(outcome)
	}
}

/// one line of a file of allowed signers that names a key
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
	/// whom the key stands for, as openssh reads the line: one name, or several with commas between them, where
	/// a name can be a pattern
	pub principals: String,
	/// for what and when the key counts, as the line says it, and empty where it always does
	options: String,
	pub key: KeyText,
	/// the line as it stands in the file, by which it is found again, and put back after a removal
	line: Vec<u8>,
}

impl Signer {
	fn parse(line: &[u8]) -> Option<Self> {
		let text = String::from_utf8_lossy(line);
		let text = text.trim_ascii_start();
		if text.starts_with('#') {
			return None;
		}
		// openssh ends the names at the first white space, unless a quote comes before it: then they go on to
		// the next quote, with the spaces in between, and the two quotes are no part of them
		let end = text.find(|sign: char| sign.is_ascii_whitespace() || sign == '"')?;
		let (start, rest) = text.split_at(end);
		let (principals, rest) = match rest.strip_prefix('"') {
			Some(quoted) => {
				let (quoted, rest) = quoted.split_once('"')?;
				(format!("{start}{quoted}"), rest)
			}
			None => (String::from(start), rest),
		};
		let (first, rest) = Self::past_options(rest.trim_ascii_start());
		let words = iter::once(first).chain(rest.split_ascii_whitespace()).collect::<Vec<_>>();
		// between the names and the key a line can hold options, which are one word, so the key is found by
		// its bytes behind one word or two
		let is_key = |word: &&str| word.starts_with(KeyText::START);
		let kind = words.iter().skip(1).take(2).position(is_key)?;
		Some(Self {
			principals,
			options: String::from(if kind == 0 { "" } else { first }),
			key: KeyText::from_words(&words[kind..])?,
			line: line.to_vec(),
		})
	}

	/// whether the line says without any condition that git may take this key for the one of a person
	pub fn vouches_for(&self, principal: &str, key: &KeyText) -> bool {
		self.key.is_same(key)
			&& matches!(&*self.options, "" | "namespaces=\"git\"")
			&& self.principals.split(',').any(|person| person == principal)
	}

	/// the first word behind the names and what follows it, where the word ends as openssh ends the options of
	/// a line: at the first white space that stands in no quotes, and a quote behind a backslash is none
	fn past_options(text: &str) -> (&str, &str) {
		let mut is_quoted = false;
		let mut signs = text.char_indices().peekable();
		while let Some((place, sign)) = signs.next() {
			match sign {
				'\\' if signs.next_if(|(_, next)| *next == '"').is_some() => {}
				'"' => is_quoted = !is_quoted,
				sign if sign.is_ascii_whitespace() && !is_quoted => return text.split_at(place),
				_ => {}
			}
		}
		(text, "")
	}

	/// whether openssh reads a name as the one name of one person: for openssh white space ends the names, a
	/// comma starts another one, a quote starts one with spaces, and `*`, `?` and `!` make a pattern
	fn is_principal(name: &str) -> bool {
		let breaks = |sign: char| sign.is_whitespace() || sign.is_control() || "\",*?!".contains(sign);
		!name.is_empty() && !name.starts_with('#') && !name.contains(breaks)
	}

	/// a line of the file without the line feed that ends it, which the last line can be without
	fn without_end(line: &[u8]) -> &[u8] {
		line.strip_suffix(b"\n").unwrap_or(line)
	}
}

/// the file that names the keys git trusts and whom they stand for, one line each
/// the app adds and removes whole lines, and every other byte of the file stays as it is
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedSigners {
	file: PathBuf,
}

impl AllowedSigners {
	pub fn new(file: PathBuf) -> Self {
		Self { file }
	}

	pub fn file(&self) -> &Path {
		&self.file
	}

	/// the file that an undo entry names
	fn recorded(file: &[u8]) -> Self {
		Self::new(PathBuf::from(OsStr::from_bytes(file)))
	}

	/// how often a line stands in the file and where the first of them stands, in the form the undo journal
	/// compares
	fn times(&self, line: &[u8]) -> Result<State, GitError> {
		let content = self.read()?;
		let lines = content.split_inclusive(|byte| *byte == b'\n');
		let mut places =
			lines.enumerate().filter(|(_, found)| Signer::without_end(found) == line).map(|(place, _)| place).peekable();
		Ok(State::Signer {
			file: self.file.as_os_str().as_bytes().to_vec(),
			line: line.to_vec(),
			place: places.peek().copied(),
			times: places.count(),
		})
	}

	/// the lines that name a key, in the order of the file
	pub fn list(&self) -> Result<Vec<Signer>, GitError> {
		Ok(Self::signers(&self.read()?).collect())
	}

	fn signers(content: &[u8]) -> impl Iterator<Item = Signer> {
		let lines = content.split_inclusive(|byte| *byte == b'\n');
		lines.filter_map(|line| Signer::parse(Signer::without_end(line)))
	}

	/// adds a line that says a key stands for one person, at the end, unless a line says so already
	/// the key is trusted for what git signs and for nothing else
	pub fn add(&self, principal: &str, key: &KeyText) -> Result<(), GitError> {
		if !Signer::is_principal(principal) {
			return Err(GitError::NotAPrincipal);
		}
		let content = self.read()?;
		// a line with other options about the same person and key says something else, such as a day on which
		// the key stops to count, so only the words that this one starts with say the same
		let says = format!("{principal} namespaces=\"git\" {} {}", key.key_type, key.blob);
		let says_so = |signer: Signer| {
			let more = signer.line.strip_prefix(says.as_bytes());
			more.is_some_and(|more| more.first().is_none_or(u8::is_ascii_whitespace))
		};
		if Self::signers(&content).any(says_so) {
			return Ok(());
		}
		let line = format!("{principal} namespaces=\"git\" {key}");
		self.write_with(&content, line.as_bytes(), None)
	}

	/// removes the line of a signer as it was listed, and nothing when the line is no longer there
	/// the app removes through `Signing::remove_signer`, which writes the line down first
	fn remove(&self, signer: &Signer) -> Result<(), GitError> {
		let content = self.read()?;
		let mut lines = content.split_inclusive(|byte| *byte == b'\n').collect::<Vec<_>>();
		let place = lines.iter().position(|line| Signer::without_end(line) == signer.line).ok_or(GitError::NoSuchSigner)?;
		lines.remove(place);
		self.write(&content, &lines.concat())
	}

	/// takes a removal back: the line of the signer stands in the file again, with every option it had, at the
	/// place it had, so that it is back among the lines and under the comment it stood with
	fn put_back(&self, signer: &Signer, place: Option<usize>) -> Result<(), GitError> {
		self.write_with(&self.read()?, &signer.line, place)
	}

	/// writes the file with one more line, which gets so many lines in front of it, or stands at the end where
	/// no place is given or the file has fewer lines
	fn write_with(&self, read: &[u8], line: &[u8], place: Option<usize>) -> Result<(), GitError> {
		let lines = read.split_inclusive(|byte| *byte == b'\n').collect::<Vec<_>>();
		let (front, behind) = lines.split_at(place.map_or(lines.len(), |place| place.min(lines.len())));
		let mut content = front.concat();
		// a last line without its line feed would run into the new one
		if content.last().is_some_and(|last| *last != b'\n') {
			content.push(b'\n');
		}
		content.extend_from_slice(line);
		content.push(b'\n');
		content.extend(behind.concat());
		self.write(read, &content)
	}

	/// what the file holds, where no file yet is a list without a line
	fn read(&self) -> Result<Vec<u8>, GitError> {
		Ok(self.whole().read()?.unwrap_or_default())
	}

	/// puts new content in the place of the file in one step, only while the file still holds what the new content
	/// was made from
	fn write(&self, read: &[u8], content: &[u8]) -> Result<(), GitError> {
		let draft = self.whole().draft(content)?;
		draft.swap(|now| now.unwrap_or_default() == read)
	}

	fn whole(&self) -> WholeFile {
		WholeFile::new(self.file.clone())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{
			AllowedSigners, KeyText, PublicKey, Setting, Setup, Signature, SignedBy, Signer, Signing, Switch, WholeFile,
		},
		crate::{
			command::{ActivityLog, Effect, Invocation, Program, Runner},
			git::{Action, Done, GitError, Repository, Unreadable},
			sandbox::{Random, Sandbox},
			undo::{Entry, Journal, JournalError, Kind, State},
		},
		std::{
			env,
			ffi::{OsStr, OsString},
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::{
				ffi::OsStrExt,
				fs::{PermissionsExt, symlink},
			},
			path::{Path, PathBuf},
			process::Command,
			slice,
			sync::Arc,
			thread,
			time::Duration,
		},
	};

	impl Sandbox {
		/// a throwaway key without a passphrase, made by the installed openssh in a folder of the sandbox, and
		/// the file of its public half
		pub(crate) fn key(&self, folder: &Path, name: &str, kind: &'static str, comment: &str) -> PathBuf {
			fs::create_dir_all(folder).expect("a folder for keys");
			let options = ["-q", "-N", "", "-t", kind];
			let make =
				Invocation::tool(Program::SshKeygen, Effect::Writes, folder, &options).option("-C", comment).option("-f", name);
			let made = self.run(make);
			assert!(made.succeeded(), "{}", String::from_utf8_lossy(&made.errors));
			folder.join(format!("{name}.pub"))
		}

		/// the part of the app that belongs to no repository, with its folder inside the sandbox
		pub(crate) fn signing(&self) -> Signing {
			self.signing_through(Arc::clone(self.runner()))
		}

		/// the same part, whose git finds my own config by my home alone, and so the second config file there too
		pub(crate) fn signing_by_my_home(&self) -> Signing {
			let log = ActivityLog::open(&self.root().join("log")).expect("the log opens");
			let path = Self::search_path(self.root());
			let runner = Runner::confined(PathBuf::from("git"), log, self.root(), path);
			self.signing_through(Arc::new(runner.reading_both_configs()))
		}

		fn signing_through(&self, runner: Arc<Runner>) -> Signing {
			let support = self.root().join("support");
			fs::create_dir_all(&support).expect("the folder of the app");
			Signing::new(runner, support)
		}

		/// a runner that finds a shell script under the name of a program, before the installed one
		fn finding(&self, program: &str, script: &str) -> Arc<Runner> {
			let tools = self.root().join("tools");
			fs::create_dir_all(&tools).expect("a folder for programs");
			fs::write(tools.join(program), format!("#!/bin/sh\n{script}\n")).expect("written");
			Self::make_executable(&tools.join(program));
			let installed = Self::search_path(self.root());
			let folders = [tools].into_iter().chain(env::split_paths(&installed));
			let log = ActivityLog::open(&self.root().join("log")).expect("the log opens");
			Arc::new(Runner::confined(
				PathBuf::from("git"),
				log,
				self.root(),
				env::join_paths(folders).expect("a search path"),
			))
		}

		/// a runner on a mac without openssh: git is found, and no other program is
		fn without_openssh(&self) -> Arc<Runner> {
			let installed = env::var_os("PATH").expect("tests need a PATH");
			let mut places = env::split_paths(&installed).map(|folder| folder.join("git"));
			let git = places.find(|git| git.is_file()).expect("git is installed");
			let empty = self.root().join("no programs");
			fs::create_dir_all(&empty).expect("a folder without programs");
			let log = ActivityLog::open(&self.root().join("log")).expect("the log opens");
			let search = empty.into_os_string();
			Arc::new(Runner::confined(git, log, self.root(), search))
		}

		/// the public keys of a folder as the app reads them
		fn keys_in(&self, folder: &Path) -> Vec<PublicKey> {
			smol::block_on(self.signing().public_keys(folder)).expect("the keys of the folder")
		}

		/// the one key of a file as the app reads it
		pub(crate) fn key_text(&self, file: &Path) -> KeyText {
			let folder = file.parent().expect("a key lies in a folder");
			let mut keys = self.keys_in(folder);
			keys.retain(|key| key.file == file);
			keys.pop().expect("the file holds a key").text
		}

		/// a commit that is signed with a key, or with none, whatever the settings say, and its hash
		pub(crate) fn signed_commit(&self, folder: &Path, key: Option<&Path>, message: &str) -> String {
			let options = ["commit", "--quiet", "--allow-empty"];
			let commit = Invocation::git(Effect::Writes, folder, &options).option("--message", message);
			let commit = match key {
				Some(key) => {
					commit.setting("gpg.format", "ssh").setting("user.signingKey", key).setting("commit.gpgSign", "true")
				}
				None => commit.setting("commit.gpgSign", "false"),
			};
			let committed = self.run(commit);
			assert!(committed.succeeded(), "{}", String::from_utf8_lossy(&committed.errors));
			self.text(folder, &["rev-parse", "HEAD"])
		}

		/// a commit made of the stored bytes of another one, after they were changed
		pub(crate) fn rewritten(&self, folder: &Path, commit: &str, change: impl Fn(&str) -> String) -> String {
			let show = Invocation::git(Effect::Reads, folder, &["cat-file", "commit"]);
			let stored = self.run(show.operand(commit).expect("a hash")).output;
			let changed = change(&String::from_utf8_lossy(&stored));
			let options = ["hash-object", "-t", "commit", "-w", "--stdin"];
			let store = Invocation::git(Effect::Writes, folder, &options).input(changed.into_bytes());
			String::from(String::from_utf8_lossy(&self.run(store).output).trim_end())
		}

		/// a setting of my own config, which holds for every repository
		pub(crate) fn configured_for_me(&self, name: &'static str, value: impl Into<OsString>) {
			let options = ["config", "--global"];
			let set = Invocation::git(Effect::Writes, self.root(), &options).option(name, value);
			assert!(self.run(set).succeeded(), "{name} is not set");
		}

		/// every setting of one config file, in an order that does not depend on where each stands in the file
		pub(in crate::git) fn settings_in(&self, folder: &Path, file: &'static str) -> Vec<String> {
			let list = Invocation::git(Effect::Reads, folder, &["config", file, "--null", "--list"]);
			let listed = self.run(list).output;
			let mut settings = listed
				.split(|byte| *byte == 0)
				.filter(|setting| !setting.is_empty())
				.map(|setting| String::from_utf8_lossy(setting).into_owned())
				.collect::<Vec<_>>();
			settings.sort();
			settings
		}

		/// every setting of my own config
		pub(crate) fn settings_of_mine(&self) -> Vec<String> {
			self.settings_in(self.root(), "--global")
		}

		/// every value of one setting in one config file, in the order of the file
		pub(in crate::git) fn values_in(&self, folder: &Path, file: &'static str, name: &'static str) -> Vec<Vec<u8>> {
			let options = ["config", file, "--null", "--get-all", name];
			let listed = self.run(Invocation::git(Effect::Reads, folder, &options)).output;
			let values = listed.split(|byte| *byte == 0).map(<[u8]>::to_vec);
			let mut values = values.collect::<Vec<_>>();
			values.pop();
			values
		}

		pub(in crate::git) fn signatures_of(&self, folder: &Path, commits: &[&String]) -> Vec<Signature> {
			let commits = commits.iter().map(|commit| (*commit).clone());
			let commits = commits.collect::<Vec<_>>();
			let signatures = smol::block_on(self.open(folder).signatures(&commits));
			let signatures = signatures.expect("a list of signatures");
			assert_eq!(
				signatures.iter().map(|(commit, _)| commit).collect::<Vec<_>>(),
				commits.iter().collect::<Vec<_>>(),
				"each answer stands with its commit, in the order asked"
			);
			signatures.into_iter().map(|(_, signature)| signature).collect()
		}

		/// a git that refuses once to write the old key back, as it does at a lock or when the disk is full
		const REFUSING_THE_OLD_KEY_ONCE: &'static str = "case \"$*\" in *--replace-all*'user.signingKey /old/key')\n[ -e \"$0 refused\" ] || { : > \"$0 refused\"; echo 'no space left' >&2; exit 1; };;\nesac\nexec git \"$@\"";

		/// two old keys under the one setting, as a config file holds them
		const TWO_OLD_KEYS: &'static str = "[user]\n\tsigningKey = /old/one\n\tsigningKey = /old/two\n";

		/// a git that refuses once to add the second old key behind the first
		const REFUSING_THE_SECOND_OLD_KEY_ONCE: &'static str = "case \"$*\" in *--add*'user.signingKey /old/two')\n[ -e \"$0 refused\" ] || { : > \"$0 refused\"; echo 'no space left' >&2; exit 1; };;\nesac\nexec git \"$@\"";

		/// a git that reads my own config where it does on a real mac: in both files of my home, and in the file
		/// of the mac, which is one of the sandbox here
		const READING_EVERY_CONFIG: &'static str = "unset GIT_CONFIG_GLOBAL GIT_CONFIG_NOSYSTEM\nexport GIT_CONFIG_SYSTEM=\"$(dirname \"$0\")/system\"\nexec git \"$@\"";

		/// makes every undo entry of my own config look as if it was made fifteen days ago
		fn age_my_entries(&self) {
			let undo = self.root().join("support/gooey/undo");
			for entry in fs::read_dir(&undo).expect("the journal") {
				let entry = entry.expect("readable").path();
				let id = entry.file_stem().and_then(|stem| stem.to_str());
				let id = id.and_then(|stem| stem.parse::<u64>().ok());
				let id = id.expect("a number");
				let old = id - 15 * 24 * 60 * 60 * 1_000_000;
				let json =
					fs::read_to_string(&entry).expect("readable").replace(&format!("\"id\":{id}"), &format!("\"id\":{old}"));
				let kind = entry.extension().and_then(|kind| kind.to_str());
				let aged = format!("{old:020}.{}", kind.expect("live or retired"));
				fs::write(undo.join(aged), json).expect("written");
				fs::remove_file(&entry).expect("removed");
			}
		}

		/// how many undo entries of my own config are on disk, live or retired
		fn my_entries(&self) -> usize {
			let undo = self.root().join("support/gooey/undo");
			fs::read_dir(undo).expect("the journal").count()
		}

		/// the commands of the activity log that start with some words, behind the settings of their own that
		/// the log shows in front of them
		fn logged(&self, start: &str) -> usize {
			let behind_settings = format!(" {start}");
			let entries = self.entries();
			entries
				.iter()
				.filter(|entry| entry.command.starts_with(start) || entry.command.contains(&behind_settings))
				.count()
		}
	}

	impl Setting {
		/// the five settings of a signing setup of my own config, in the order it shows them, of which the setup
		/// of a repository has the first four
		const OF_SIGNING: [Self; 5] =
			[Self::Format, Self::SigningKey, Self::SignCommits, Self::SignTags, Self::AllowedSigners];
	}

	impl KeyText {
		/// a key as a line holds it, for where only the app reads the line and openssh never does
		const SAMPLE: &'static str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlanted";
	}

	impl AllowedSigners {
		/// a file of allowed signers in a sandbox, and the signers that the app lists there
		fn sample(sandbox: &Sandbox, content: &str) -> (Self, Vec<Signer>) {
			let signers = Self::new(sandbox.root().join("signers"));
			fs::write(signers.file(), content).expect("written");
			let listed = signers.list().expect("a list of signers");
			(signers, listed)
		}

		/// what an undo entry says where a line stands in the file once, with so many lines in front of it, or
		/// not at all
		fn counted(&self, line: &str, place: Option<usize>) -> State {
			State::Signer {
				file: self.file.as_os_str().as_bytes().to_vec(),
				line: line.as_bytes().to_vec(),
				times: place.iter().count(),
				place,
			}
		}

		fn content(&self) -> String {
			fs::read_to_string(&self.file).expect("readable")
		}
	}

	impl Signer {
		/// whom each line of a file names, with what it says about the key
		fn listed(file: &AllowedSigners) -> Vec<(String, String)> {
			let signers = file.list().expect("a list of signers");
			signers.into_iter().map(|signer| (signer.principals, signer.key.comment)).collect()
		}
	}

	#[test]
	fn types_test_names_the_app_never_heard_of_are_taken_and_what_is_no_list_of_names_is_refused() {
		// a kind of key that openssh does not make yet is a name like any other
		assert_eq!(
			Signing::types(b"ssh-mldsa87-p384\nssh-ed25519\nsk-ssh-ed25519@openssh.com\n"),
			Some(vec![
				String::from("ssh-mldsa87-p384"),
				String::from("ssh-ed25519"),
				String::from("sk-ssh-ed25519@openssh.com")
			])
		);
		for wrong in [
			&b""[..],
			b"\n\n",
			b"usage: ssh [-46AaCfGgKkMNnqsTtVvXxYy]\n",
			b"ssh-ed25519\n\xFF\xFE\n",
			b"ssh-ed25519\0ssh-rsa\n",
		] {
			assert_eq!(Signing::types(wrong), None, "{}", String::from_utf8_lossy(wrong));
		}
		let mut random = Random(7);
		for _ in 0..5000 {
			let length = random.next() as usize % 40;
			Signing::types(&random.bytes(b"ssh-ed\n \0\xFF", length));
		}
	}

	#[test]
	fn key_types_test_the_installed_openssh_is_asked_and_no_list_of_the_app_is_answered() {
		let sandbox = Sandbox::new();
		// an openssh of the future, which knows a kind of key that no list written today could hold
		let future =
			sandbox.finding("ssh", "[ \"$*\" = '-Q key-plain' ] && printf 'sk-ssh-new\\nssh-mldsa87-p384\\nssh-ed25519\\n'");
		let types = smol::block_on(sandbox.signing_through(future).key_types());
		assert_eq!(
			types,
			Ok(vec![String::from("ssh-mldsa87-p384"), String::from("ssh-ed25519"), String::from("sk-ssh-new")])
		);
		let asked = sandbox.entries().pop().expect("the question is logged");
		assert_eq!((asked.command.as_str(), asked.effect), ("ssh -Q key-plain", Effect::Reads));
		// and the one that is installed knows the kind of every key it makes
		let installed = smol::block_on(sandbox.signing().key_types()).expect("a list");
		for kind in ["ed25519", "ecdsa", "rsa"] {
			let key = sandbox.key(&sandbox.root().join("keys"), kind, kind, "");
			let made = fs::read_to_string(key).expect("a public key");
			let name = made.split(' ').next().expect("the kind comes first");
			assert!(installed.iter().any(|known| known == name), "{name}: {installed:?}");
		}
	}

	#[test]
	fn key_types_test_openssh_that_does_not_start_or_does_not_answer_is_said_plainly() {
		let sandbox = Sandbox::new();
		let missing = sandbox.signing_through(sandbox.without_openssh());
		let refused = smol::block_on(missing.key_types());
		assert_eq!(refused, Err(GitError::NoOpenSsh(ErrorKind::NotFound)));
		assert_eq!(
			refused.map_err(|refusal| refusal.to_string()),
			Err(String::from("The OpenSSH that Gooey uses is gone. Choose another one in the Signing tab of Preferences"))
		);
		let failing = sandbox.finding("ssh", "echo 'no such option' >&2; exit 255");
		let refused = smol::block_on(sandbox.signing_through(failing).key_types());
		assert_eq!(refused.map_err(|refusal| refusal.to_string()), Err(String::from("no such option")));
		let silent = sandbox.finding("ssh", "true");
		assert_eq!(
			smol::block_on(sandbox.signing_through(silent).key_types()),
			Err(GitError::Unreadable(Unreadable::KeyTypes))
		);
	}

	#[test]
	fn key_types_test_answer_is_not_used_when_its_entry_in_the_activity_log_is_incomplete() {
		let open = |root: &Path| {
			fs::set_permissions(root.join("log"), Permissions::from_mode(0o700)).expect("writable again for cleanup");
		};
		// each program answers, and takes away the log before its end can be written there
		let sandbox = Sandbox::new();
		let spoiling = format!("cd '{}' && rm -f log/* && chmod 500 log && echo ssh-ed25519", sandbox.root().display());
		let ssh = sandbox.finding("ssh", &spoiling);
		let types = smol::block_on(sandbox.signing_through(ssh).key_types());
		open(sandbox.root());
		assert!(matches!(types, Err(GitError::Unlogged(_))), "{types:?}");
		let spoiling = "cd \"$(dirname \"$0\")\" && rm -f log/* && chmod 500 log; exit 1";
		let sandbox = Sandbox::with_program(spoiling);
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(sandbox.signing().setup(key, signers));
		open(sandbox.root());
		assert!(matches!(setup, Err(GitError::Unlogged(_))), "{setup:?}");
	}

	#[test]
	fn public_keys_test_every_key_of_a_folder_with_its_type_comment_fingerprint_and_text_to_copy() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("home/.ssh");
		let work = sandbox.key(&folder, "id work", "ed25519", "work key, with spaces");
		let bare = sandbox.key(&folder, "id_ecdsa", "ecdsa", "");
		let odd = sandbox.key(&folder, "-dash\n\u{fc}", "rsa", "caf\u{e9}@example.invalid");
		let keys = sandbox.keys_in(&folder);
		let found = keys.iter().map(|key| (key.file.clone(), key.text.comment.as_str())).collect::<Vec<_>>();
		assert_eq!(found, [(odd, "caf\u{e9}@example.invalid"), (work, "work key, with spaces"), (bare, "")]);
		for key in &keys {
			let written = fs::read_to_string(&key.file).expect("a public key");
			assert_eq!(Some(key.text.key_type.as_str()), written.split(' ').next());
			// the text to copy is the line of the file, which is what github and tangled take
			assert_eq!(key.text.to_string(), written.trim_end());
			// openssh itself, asked about the file, is the judge of the fingerprint
			let options = ["-l", "-E", "sha256"];
			let asked = Invocation::tool(Program::SshKeygen, Effect::Reads, &folder, &options);
			let said = sandbox.run(asked.option("-f", &key.file)).output;
			let said = String::from_utf8_lossy(&said).into_owned();
			assert_eq!(said.split(' ').nth(1), Some(key.fingerprint.as_str()), "{said}");
		}
		let fingerprints = keys.iter().map(|key| key.fingerprint.as_str());
		let mut fingerprints = fingerprints.collect::<Vec<_>>();
		fingerprints.sort_unstable();
		fingerprints.dedup();
		assert_eq!(fingerprints.len(), 3, "each key has a fingerprint of its own");
	}

	#[test]
	fn public_keys_test_what_is_no_key_is_left_out_and_what_is_no_file_is_never_opened() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("keys");
		let real = sandbox.key(&folder, "real", "ed25519", "real");
		let line = fs::read_to_string(&real).expect("a public key");
		let line = line.trim_end();
		// a key that lives somewhere else, behind a link, as when settings are kept in a repository
		let elsewhere = sandbox.key(&sandbox.root().join("elsewhere"), "kept", "ed25519", "kept");
		symlink(&elsewhere, folder.join("a link.pub")).expect("a link");
		let write = |name: &str, content: &[u8]| {
			fs::write(folder.join(name), content).expect("written");
		};
		write("comment first.pub", format!("# words\n\n{line}\n").as_bytes());
		write("crlf.pub", format!("{line}\r\n").as_bytes());
		write("no line feed.pub", line.as_bytes());
		// none of these is a key
		write("empty.pub", b"");
		write("words.pub", b"not a key at all\n");
		write("one word.pub", b"ssh-ed25519\n");
		write("binary.pub", b"\0\x9F\x92\x96\xFF\n\0");
		write("cut short.pub", b"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 cut\n");
		write("huge.pub", format!("{line} {}\n", "x".repeat(70_000)).as_bytes());
		write("not named like one", line.as_bytes());
		// the secret half of a key under the name of a public one
		let secret = fs::read(folder.join("real")).expect("the secret half");
		write("secret.pub", &secret);
		fs::create_dir(folder.join("folder.pub")).expect("a folder");
		symlink("/dev/zero", folder.join("device.pub")).expect("a link");
		symlink(folder.join("nowhere"), folder.join("dangling.pub")).expect("a link");
		let pipe = Command::new("mkfifo").arg(folder.join("pipe.pub")).status();
		assert!(pipe.expect("mkfifo runs").success());
		let keys = sandbox.keys_in(&folder);
		let names = keys.iter().map(|key| key.file.file_name());
		assert_eq!(
			names.collect::<Vec<_>>(),
			["a link.pub", "comment first.pub", "crlf.pub", "no line feed.pub", "real.pub"]
				.map(|name| Some(OsStr::new(name)))
		);
		assert!(keys[1..].iter().all(|key| key.text.to_string() == line));
		assert_eq!(keys[0].text.comment, "kept");
		// nothing of the secret half went anywhere
		let secret = secret.split(|byte| *byte == b'\n').nth(1);
		assert!(!sandbox.log_holds(secret.expect("more than one line")));
	}

	#[test]
	fn public_keys_test_folder_that_is_missing_holds_no_keys_and_one_that_is_closed_says_so() {
		let sandbox = Sandbox::new();
		// a new mac has no folder of keys, and no openssh needs to be asked about nothing
		let missing = sandbox.root().join("home/.ssh");
		assert_eq!(smol::block_on(sandbox.signing().public_keys(&missing)), Ok(Vec::new()));
		fs::create_dir(&missing).expect("a folder");
		fs::write(missing.join("known_hosts"), b"host ssh-ed25519 AAAA\n").expect("written");
		assert_eq!(smol::block_on(sandbox.signing().public_keys(&missing)), Ok(Vec::new()));
		assert_eq!(sandbox.logged("ssh"), 0);
		sandbox.key(&missing, "id", "ed25519", "");
		fs::set_permissions(&missing, Permissions::from_mode(0o000)).expect("closed");
		let closed = smol::block_on(sandbox.signing().public_keys(&missing));
		fs::set_permissions(&missing, Permissions::from_mode(0o700)).expect("open for cleanup");
		assert_eq!(closed, Err(GitError::FileUnreadable(ErrorKind::PermissionDenied)));
	}

	#[test]
	fn public_keys_test_openssh_that_is_missing_or_answers_something_else_is_no_empty_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("keys");
		sandbox.key(&folder, "id", "ed25519", "");
		let missing = sandbox.signing_through(sandbox.without_openssh());
		assert_eq!(smol::block_on(missing.public_keys(&folder)), Err(GitError::NoOpenSsh(ErrorKind::NotFound)));
		let talkative = sandbox.finding("ssh-keygen", "echo 'usage: ssh-keygen'");
		assert_eq!(
			smol::block_on(sandbox.signing_through(talkative).public_keys(&folder)),
			Err(GitError::Unreadable(Unreadable::Fingerprints))
		);
	}

	#[test]
	fn fingerprints_test_answers_that_openssh_never_gives_are_refused_and_none_panics() {
		let answer = b"256 SHA256:abc 2 (ED25519)\n3072 SHA256:def 0 (RSA)\n";
		assert_eq!(
			PublicKey::fingerprints(answer, 3),
			Some(vec![Some(String::from("SHA256:def")), None, Some(String::from("SHA256:abc"))])
		);
		assert_eq!(PublicKey::fingerprints(b"", 2), Some(vec![None, None]));
		for wrong in [
			// a number that no key went in under, the same number twice, and no number at all
			&b"256 SHA256:abc 3 (ED25519)\n"[..],
			b"256 SHA256:abc 0 (ED25519)\n256 SHA256:def 0 (ED25519)\n",
			b"256 SHA256:abc no comment (ED25519)\n",
			b"256 SHA256:abc -1 (ED25519)\n",
			b"256 SHA256:abc +1 (ED25519)\n",
			// another kind of fingerprint than the one that was asked for
			b"256 MD5:ab:cd 0 (ED25519)\n",
			b"SHA256:abc 0\n",
			b"256 SHA256:\xFF 0 (ED25519)\n",
		] {
			assert_eq!(PublicKey::fingerprints(wrong, 3), None, "{}", String::from_utf8_lossy(wrong));
		}
		let mut random = Random(11);
		for _ in 0..5000 {
			let length = random.next() as usize % 60;
			PublicKey::fingerprints(&random.bytes(b"256 SHA:abc 01(E)\n\xFF", length), 2);
		}
	}

	#[test]
	fn signing_setup_test_each_change_is_shown_with_old_and_new_values_and_showing_writes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("shown", &[("file", b"1\n")]);
		// a setting that stands there twice, one without a value, one that is right already, in odd letters
		let config = fs::read_to_string(folder.join(".git/config")).expect("readable");
		let more = "[USER]\n\tSigningKey = /old/first\n\tsigningkey = --second\n[commit]\n\tgpgSign\n[gpg]\n\tFORMAT = ssh\n[gpg \"SSH\"]\n\tallowedSignersFile = not what git reads\n";
		fs::write(folder.join(".git/config"), format!("{config}{more}")).expect("written");
		let written = fs::read(folder.join(".git/config")).expect("readable");
		let key = Path::new("/keys/id.pub");
		let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
		let setup = setup.expect("a setup");
		let text = |value: &Vec<u8>| String::from_utf8_lossy(value).into_owned();
		let shown = setup.changes().map(|change| {
			let old = change.old.iter().map(text).collect::<Vec<_>>();
			let new = change.new.as_ref().map(text);
			(change.setting.to_string(), old, new.expect("a value"))
		});
		let change = |name: &str, old: &[&str], new: &str| {
			let old = old.iter().map(|old| String::from(*old)).collect();
			(String::from(name), old, String::from(new))
		};
		// whose keys count is no part of what a repository is given
		assert_eq!(
			shown.collect::<Vec<_>>(),
			[change("user.signingKey", &["/old/first", "--second"], "/keys/id.pub"), change("tag.gpgSign", &[], "true"),]
		);
		assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), written);
		// my own settings are no part of what the repository holds
		sandbox.git(&folder, &["config", "--global", "tag.gpgSign", "false"]);
		let again = smol::block_on(sandbox.open(&folder).signing_setup(key));
		assert_eq!(again, Ok(setup));
	}

	#[test]
	fn signing_setup_test_name_that_git_would_read_as_something_else_is_refused() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("names");
		let whole = Path::new("/keys/file");
		// git looks for these in the folder of each repository, or takes them for the key itself
		for part in ["keys/id.pub", "ssh-keys/id.pub", "key::ssh-ed25519 AAAA", "", "~/.ssh/id.pub", "/keys/zero\0byte"] {
			let refused = GitError::FileUnreadable(ErrorKind::InvalidFilename);
			assert_eq!(
				smol::block_on(sandbox.open(&folder).signing_setup(Path::new(part))),
				Err(refused.clone()),
				"{part:?}"
			);
			for (key, signers) in [(Path::new(part), whole), (whole, Path::new(part))] {
				assert_eq!(smol::block_on(sandbox.signing().setup(key, signers)), Err(refused.clone()), "{part:?}");
			}
		}
	}

	#[test]
	fn configure_test_commits_are_signed_and_verified_afterwards_and_undo_brings_every_value_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("setup", &[("file", b"1\n")]);
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id", "ed25519", "mine");
		let signers = AllowedSigners::new(keys.join("allowed_signers"));
		sandbox.set(&folder, "gpg.format", "openpgp");
		for old in ["/old/first", "--second"] {
			let add = Invocation::git(Effect::Writes, &folder, &["config", "--add"]);
			assert!(sandbox.run(add.option("user.signingKey", old)).succeeded());
		}
		// a setting that is right already, written in a way that git itself never writes
		let config = || fs::read_to_string(folder.join(".git/config")).expect("readable");
		fs::write(folder.join(".git/config"), format!("{}[commit]\n\tgpgSign\n", config())).expect("written");
		// whose keys count is said by my own config, which the setup of a repository never writes
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let mine = fs::read(sandbox.root().join("home/.gitconfig")).expect("readable");
		let start = sandbox.settings_in(&folder, "--local");
		let files = sandbox.snapshot(&folder);
		let repository = sandbox.open(&folder);
		let setup = smol::block_on(repository.signing_setup(&key));
		let setup = setup.expect("a setup");
		let done = sandbox.apply(&folder, Action::Configure(setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(sandbox.snapshot(&folder), files);
		assert!(config().contains("\tgpgSign\n"), "{}", config());
		// git is the judge of the setup: its next commit is signed with the key, and once the file of allowed
		// signers says whose key that is, the signature counts
		sandbox.commit(&folder, "file", "2\n");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Unverified]);
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Verified]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(&folder, "--local"), start);
		assert!(config().contains("\tgpgSign\n"), "{}", config());
		assert_eq!(sandbox.values_in(&folder, "--local", "user.signingKey"), [&b"/old/first"[..], b"--second"]);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// and my own settings were never part of it
		assert_eq!(fs::read(sandbox.root().join("home/.gitconfig")).expect("readable"), mine);
	}

	#[test]
	fn configure_test_setup_that_changes_nothing_leaves_nothing_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("twice");
		let key = Path::new("/keys/id.pub");
		let setup = || {
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
			setup.expect("a setup")
		};
		let first = sandbox.apply(&folder, Action::Configure(setup()));
		assert!(matches!(first, Ok(Done::Configured(_))), "{first:?}");
		let second = setup();
		assert_eq!(second.changes().count(), 0);
		let config = fs::read(folder.join(".git/config")).expect("readable");
		assert_eq!(sandbox.apply(&folder, Action::Configure(second)), Ok(Done::Quietly));
		assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), config);
		// the one entry is the first setup, and after it there is nothing
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn configure_test_setting_that_changed_since_it_was_shown_stops_the_whole_setup() {
		let names = ["gpg.format", "user.signingKey", "commit.gpgSign", "tag.gpgSign"];
		let key = Path::new("/keys/id.pub");
		for name in names {
			for was_set in [false, true] {
				let sandbox = Sandbox::new();
				let folder = sandbox.repository("changed");
				if was_set {
					sandbox.set(&folder, name, "true");
				}
				let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
				// somebody decides otherwise in a terminal, while the changes are on screen
				if was_set {
					sandbox.git(&folder, &["config", "--unset", name]);
				} else {
					sandbox.set(&folder, name, "false");
				}
				let decided = fs::read(folder.join(".git/config")).expect("readable");
				assert_eq!(
					sandbox.apply(&folder, Action::Configure(setup.expect("a setup"))),
					Err(GitError::SettingsChangedSince),
					"{name} {was_set}"
				);
				assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), decided, "{name} {was_set}");
				assert_eq!(sandbox.undoable(&folder), Ok(None));
			}
		}
	}

	#[test]
	fn put_settings_back_test_value_that_was_written_since_is_never_overwritten() {
		let names = ["gpg.format", "user.signingKey", "commit.gpgSign", "tag.gpgSign"];
		let key = Path::new("/keys/id.pub");
		for name in names {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("since");
			sandbox.set(&folder, "user.signingKey", "/old/key");
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
			let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			// a value of its own in a terminal, or a second one beside the first
			let add = Invocation::git(Effect::Writes, &folder, &["config", "--add"]);
			assert!(sandbox.run(add.option(name, "false")).succeeded());
			let decided = fs::read(folder.join(".git/config")).expect("readable");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Set up signing"))),
				"{name}"
			);
			assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), decided, "{name}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		}
	}

	#[test]
	fn configure_test_names_with_any_bytes_are_stored_as_they_are_and_never_obeyed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("odd names");
		let start = sandbox.settings_in(&folder, "--local");
		for name in [
			&b"/keys/with space/id.pub"[..],
			b"/keys/line\nfeed/\"quoted\" #not a comment;.pub",
			b"/keys/caf\xC3\xA9 \xF0\x9F\x98\x80/id.pub",
			b"/keys/not text \xFF\xFE/id.pub",
			b"/--global/--unset-all",
			b"/keys/trailing space ",
		] {
			let key = Path::new(OsStr::from_bytes(name));
			let signers = key.with_extension("signers");
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
			let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert_eq!(sandbox.values_in(&folder, "--local", "user.signingKey"), [name], "{}", key.display());
			assert_eq!(sandbox.settings_in(&folder, "--global"), [""; 0]);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
			assert_eq!(sandbox.settings_in(&folder, "--local"), start);
			// the name of the file of allowed signers goes into my own config, and is taken as it is there too
			let signing = sandbox.signing();
			let setup = smol::block_on(signing.setup(key, &signers)).expect("a setup");
			let done = smol::block_on(signing.set_up(&setup));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			for (setting, value) in
				[("user.signingKey", name), ("gpg.ssh.allowedSignersFile", signers.as_os_str().as_bytes())]
			{
				assert_eq!(sandbox.values_in(&folder, "--global", setting), [value], "{}", key.display());
			}
			assert_eq!(sandbox.settings_in(&folder, "--local"), start);
			assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
			assert_eq!(sandbox.settings_in(&folder, "--global"), [""; 0]);
		}
	}

	#[test]
	fn configure_test_repository_without_a_commit_without_a_branch_or_with_long_hashes() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		let detached = sandbox.committed("detached", &[("file", b"1\n")]);
		sandbox.git(&detached, &["checkout", "--quiet", "--detach"]);
		let long = sandbox.root().join("long hashes");
		fs::create_dir(&long).expect("a folder");
		sandbox.git(&long, &["init", "--quiet", "--object-format=sha256"]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let signers = AllowedSigners::new(sandbox.root().join("keys/signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		for folder in [empty, detached, long] {
			let start = sandbox.settings_in(&folder, "--local");
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(&key));
			let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			sandbox.commit(&folder, "file", "signed\n");
			let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Verified], "{}", folder.display());
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
			assert_eq!(sandbox.settings_in(&folder, "--local"), start);
		}
	}

	#[test]
	fn configure_test_linked_working_tree_shares_the_setup_and_takes_it_back() {
		let sandbox = Sandbox::new();
		let main = sandbox.committed("main tree", &[("file", b"1\n")]);
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &main, &["worktree", "add", "--quiet", "-b", "side"]);
		assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
		let start = sandbox.settings_in(&main, "--local");
		let open = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(open).expect("opens");
		let key = Path::new("/keys/id.pub");
		let setup = smol::block_on(repository.signing_setup(key)).expect("a setup");
		let done = smol::block_on(repository.apply(Action::Configure(setup)));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		// the two trees have one config, so the setup holds in both
		assert_eq!(sandbox.values_in(&main, "--local", "user.signingKey"), [b"/keys/id.pub"]);
		// and the tree that made it is the one that takes it back
		assert_eq!(sandbox.apply(&main, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(smol::block_on(repository.apply(Action::Undo(None))), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(&main, "--local"), start);
	}

	#[test]
	fn configure_test_locked_config_stays_locked_and_no_setting_is_written_around_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("locked");
		sandbox.set(&folder, "user.signingKey", "/old/key");
		let key = Path::new("/keys/id.pub");
		let lock = folder.join(".git/config.lock");
		let config = || fs::read(folder.join(".git/config")).expect("readable");
		let start = config();
		let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
		let setup = setup.expect("a setup");
		// somebody else is writing the config, or left the lock behind
		fs::write(&lock, b"held").expect("written");
		let refused = sandbox.apply(&folder, Action::Configure(setup.clone()));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(config(), start);
		assert_eq!(fs::read(&lock).expect("the lock is still there"), b"held");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// and the same when the lock stands in the way of the undo, which stays possible afterwards
		fs::remove_file(&lock).expect("the other one lets go");
		let done = sandbox.apply(&folder, Action::Configure(setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let set_up = config();
		fs::write(&lock, b"held").expect("written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(config(), set_up);
		assert_eq!(fs::read(&lock).expect("the lock is still there"), b"held");
		fs::remove_file(&lock).expect("the other one lets go");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.values_in(&folder, "--local", "user.signingKey"), [b"/old/key"]);
		assert_eq!(sandbox.values_in(&folder, "--local", "gpg.format"), [b""; 0]);
	}

	#[test]
	fn configure_test_merge_that_waits_for_its_end_is_left_as_it_is_by_a_setup_and_its_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("merging");
		sandbox.commit(&folder, "file", "3\n");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "other"]);
		assert_eq!(sandbox.run(merge).exit, Some(1), "the merge stops in a conflict");
		let waiting = || {
			let merged = fs::read(folder.join(".git/MERGE_HEAD")).expect("a merge is going on");
			(sandbox.snapshot(&folder), merged)
		};
		let (start, settings) = (waiting(), sandbox.settings_in(&folder, "--local"));
		let key = Path::new("/keys/id.pub");
		let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
		let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(waiting(), start);
		assert_eq!(sandbox.values_in(&folder, "--local", "user.signingKey"), [b"/keys/id.pub"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(waiting(), start);
		assert_eq!(sandbox.settings_in(&folder, "--local"), settings);
	}

	#[test]
	fn put_settings_back_test_setup_that_the_app_never_finished_is_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("killed");
		sandbox.set(&folder, "user.signingKey", "/old/key");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let begin = || {
			let before = smol::block_on(repository.settings(&Setting::OF_SIGNING[..4]));
			let before = before.expect("a state");
			let title = String::from("Set up signing");
			journal.begin(Kind::Configured, title, before).expect("written");
		};
		// the app is killed before git wrote anything, which leaves an entry and no change
		begin();
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::never_happened("Set up signing")));
		// the app is killed when two of the four settings were written
		begin();
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "user.signingKey", "/keys/id.pub");
		let left = fs::read(folder.join(".git/config")).expect("readable");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoInterrupted(String::from("Set up signing")))
		);
		assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), left);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn put_settings_back_test_entry_that_came_with_a_repository_writes_no_other_setting_and_never_my_own_config() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("planted");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let now = smol::block_on(repository.settings(&Setting::OF_SIGNING));
		let now = now.expect("a state");
		let State::Settings(unset) = now.clone() else { panic!("the settings of a signing setup") };
		let plant = |before: State, change: &dyn Fn(String) -> String| {
			let title = String::from("Stage file");
			let begun = journal.begin(Kind::Configured, title, now.clone()).expect("written");
			let entry = Entry { before, after: Some(now.clone()), ..begun };
			let json = change(serde_json::to_string(&entry).expect("json"));
			let file = format!(".git/gooey/undo/{:020}.json", entry.id);
			fs::write(folder.join(file), json).expect("planted");
		};
		// an entry that names a setting which makes git run a program
		let mut wanted = unset.clone();
		wanted[1].1 = vec![b"touch /tmp/ran".to_vec()];
		plant(State::Settings(wanted.clone()), &|json| json.replace("\"signing_key\"", "\"core.sshCommand\""));
		let config = fs::read(folder.join(".git/config")).expect("readable");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::Journal(JournalError::Damaged)));
		assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), config);
		// an entry that is sound can only give the repository's own config what its author could have written
		// there anyway, and my own config, which holds for every repository, stays out of its reach
		let damaged = fs::read_dir(folder.join(".git/gooey/undo")).expect("the entries");
		for entry in damaged {
			fs::remove_file(entry.expect("an entry").path()).expect("removed");
		}
		wanted[4].1 = vec![b"/planted/signers".to_vec()];
		plant(State::Settings(wanted), &|json| json);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))));
		assert_eq!(sandbox.values_in(&folder, "--local", "gpg.ssh.allowedSignersFile"), [b"/planted/signers"]);
		assert!(!sandbox.root().join("home/.gitconfig").exists());
		assert_eq!(smol::block_on(sandbox.signing().undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn set_up_test_my_own_config_gets_the_setup_no_repository_does_and_undo_brings_every_value_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mine", &[("file", b"1\n")]);
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id", "ed25519", "mine");
		let signers = AllowedSigners::new(keys.join("allowed_signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		let signing = sandbox.signing();
		let local = fs::read(folder.join(".git/config")).expect("readable");
		for had_settings in [false, true] {
			// a new mac has no config file at all, and an old one has settings that are nobody else's business
			if had_settings {
				fs::write(
					sandbox.root().join("home/.gitconfig"),
					"[user]\n\tname = Somebody\n\tsigningKey = /old/key\n[commit]\n\tgpgSign\n",
				)
				.expect("written");
			}
			let start = sandbox.settings_in(&folder, "--global");
			let setup = smol::block_on(signing.setup(&key, signers.file())).expect("a setup");
			let shown = setup.changes().map(|change| change.setting);
			let expected = if had_settings {
				vec![Setting::Format, Setting::SigningKey, Setting::SignTags, Setting::AllowedSigners]
			} else {
				Setting::OF_SIGNING.to_vec()
			};
			assert_eq!(shown.collect::<Vec<_>>(), expected);
			let done = smol::block_on(signing.set_up(&setup));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), local);
			// a commit in any repository is signed now, and the signature counts
			sandbox.commit(&folder, "file", if had_settings { "3\n" } else { "2\n" });
			let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Verified]);
			// the old values are kept by the app and by no repository
			assert_eq!(sandbox.undoable(&folder), Ok(None));
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
			assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
			assert_eq!(sandbox.settings_in(&folder, "--global"), start);
			assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		}
	}

	#[test]
	fn set_up_test_what_else_my_own_config_holds_stays_out_of_the_activity_log() {
		let sandbox = Sandbox::new();
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[user]\n\tname = Somebody\n\tsigningKey = /old/key\n[service]\n\ttoken = MYOWNHUNTER2\n[gpg]\n\tssh-allowedSignersFile = a name with a dash where the setting has a dot\n[other \"user\"]\n\tsigningKey = a name that only ends like the setting\n[gpg \"format\"]\n\tother = a name that only starts like the setting\n",
		)
		.expect("written");
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert!(sandbox.log_holds(b"/old/key"), "the questions themselves are logged");
		for other in ["MYOWNHUNTER2", "Somebody", "a name with a dash", "only ends like", "only starts like"] {
			assert!(!sandbox.log_holds(other.as_bytes()), "{other} reached the activity log, and no setup needs to know it");
		}
	}

	#[test]
	fn set_up_test_setting_that_changed_since_it_was_shown_stops_the_whole_setup() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		sandbox.git(sandbox.root(), &["config", "--global", "commit.gpgSign", "false"]);
		let decided = fs::read(sandbox.root().join("home/.gitconfig")).expect("readable");
		assert_eq!(smol::block_on(signing.set_up(&setup)), Err(GitError::SettingsChangedSince));
		assert_eq!(fs::read(sandbox.root().join("home/.gitconfig")).expect("readable"), decided);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn set_up_test_setup_that_was_shown_for_one_config_file_is_never_written_into_the_other() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("which file");
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		// neither file has any of the settings, so what was found is the same for both
		let signing = sandbox.signing();
		let mine = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let local = smol::block_on(sandbox.open(&folder).signing_setup(key));
		let local = local.expect("a setup");
		let config = fs::read(folder.join(".git/config")).expect("readable");
		assert_eq!(sandbox.apply(&folder, Action::Configure(mine)), Err(GitError::SettingsChangedSince));
		assert_eq!(smol::block_on(signing.set_up(&local)), Err(GitError::SettingsChangedSince));
		assert_eq!(fs::read(folder.join(".git/config")).expect("readable"), config);
		assert!(!sandbox.root().join("home/.gitconfig").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn set_up_test_config_file_that_is_a_link_stays_a_link_and_the_file_behind_it_gets_the_setup() {
		let sandbox = Sandbox::new();
		// my own config is kept somewhere else, as with settings in a repository of their own
		let kept = sandbox.root().join("kept/gitconfig");
		fs::create_dir(sandbox.root().join("kept")).expect("a folder");
		fs::write(&kept, "[user]\n\tname = Somebody\n").expect("written");
		let link = sandbox.root().join("home/.gitconfig");
		symlink(&kept, &link).expect("a link");
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let is_link = || fs::symlink_metadata(&link).expect("there").is_symlink();
		assert!(is_link(), "the link was replaced by a file");
		let written = fs::read_to_string(&kept).expect("readable");
		assert!(written.contains("signingKey = /keys/id.pub\n"), "{written}");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert!(is_link(), "the link was replaced by a file");
		assert_eq!(fs::read_to_string(&kept).expect("readable"), "[user]\n\tname = Somebody\n");
	}

	#[test]
	fn lines_test_second_config_of_my_home_gets_its_lines_back_as_i_wrote_them_where_it_is_the_only_one() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing_by_my_home();
		let second = sandbox.root().join("home/.config/git/config");
		fs::create_dir_all(second.parent().expect("a folder")).expect("a folder");
		let mine = "[user]\n\tsigningKey = /old/key ; on the yubikey\n";
		fs::write(&second, mine).expect("written");
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let written = fs::read_to_string(&second).expect("readable");
		assert!(written.contains("signingKey = /keys/id.pub\n"), "{written}");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(fs::read_to_string(&second).expect("readable"), mine);
		assert!(!sandbox.root().join("home/.gitconfig").exists());
	}

	#[test]
	fn put_settings_back_test_lines_of_a_repository_come_back_as_i_wrote_them_beside_later_changes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("my own hand");
		let file = folder.join(".git/config");
		// indented with spaces, quoted, with comments, a windows line end and names that also stand elsewhere
		let mine = "[other]\n\tsigningkey = not this one\n[User]\n  SigningKey=\"/old/key\" ; on the yubikey\r\n[commit] # all\n\tgpgsign = no # not yet\n[gpg \"ssh\"]\n\tformat = not this one\n[gpg]\n    format = openpgp # until spring";
		let git = fs::read_to_string(&file).expect("readable");
		fs::write(&file, format!("{git}{mine}")).expect("written");
		let setup = smol::block_on(sandbox.open(&folder).signing_setup(Path::new("/keys/id.pub")));
		let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		// what another program changes meanwhile moves the lines and stays
		let set_up = fs::read_to_string(&file).expect("readable");
		assert!(!set_up.contains("yubikey"), "{set_up}");
		fs::write(&file, format!("[added]\n\tline = 1\n{set_up}")).expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(fs::read_to_string(&file).expect("readable"), format!("[added]\n\tline = 1\n{git}{mine}\n"));
	}

	#[test]
	fn put_settings_back_test_planted_line_writes_nothing_but_its_own_setting() {
		for line in [
			"signingKey = /old/key\n[core]\n\tsshCommand = evil",
			"signingKey = /old/key \\",
			"[core] sshCommand = evil",
			"sshCommand = evil",
			"",
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("planted line");
			sandbox.set(&folder, "user.signingKey", "/old/key");
			let start = fs::read(folder.join(".git/config")).expect("readable");
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(Path::new("/k.pub")));
			let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			let journal = Journal::new(&folder.join(".git"));
			let id = journal.ids().expect("the journal")[0];
			let mut entry = journal.read(id).expect("an entry");
			assert_eq!(entry.lines.len(), 1);
			entry.lines = vec![(Setting::SigningKey, vec![line.as_bytes().to_vec()])];
			let after = entry.after.clone().expect("a state");
			journal.finish(entry, after).expect("planted");
			sandbox.apply(&folder, Action::Undo(None)).expect("the values are back");
			let config = fs::read(folder.join(".git/config")).expect("readable");
			assert_eq!(config, start, "{line}");
		}
	}

	#[test]
	fn undo_test_value_that_was_written_since_stays_and_the_setup_before_can_still_be_taken_back() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let config = || fs::read(sandbox.root().join("home/.gitconfig")).expect("readable");
		let set_up = |key: &str| {
			let signers = Path::new("/keys/signers");
			let setup = smol::block_on(signing.setup(Path::new(key), signers)).expect("a setup");
			let done = smol::block_on(signing.set_up(&setup));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		};
		let key = |key: &'static str| {
			sandbox.git(sandbox.root(), &["config", "--global", "user.signingKey", key]);
		};
		set_up("/keys/first.pub");
		set_up("/keys/second.pub");
		// in a terminal i pick a third key, which no undo may take away
		key("/keys/third.pub");
		let decided = config();
		assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::UndoStale(String::from("Set up signing"))));
		assert_eq!(config(), decided);
		// and once everything is as the first setup left it, that one can still be taken back
		key("/keys/first.pub");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(sandbox.root(), "--global"), [""; 0]);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn undo_test_setup_of_my_own_config_that_the_app_never_finished_is_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		assert!(matches!(smol::block_on(signing.set_up(&setup)), Ok(Done::Configured(_))));
		let journal = Journal::new(&sandbox.root().join("support"));
		let begin = || {
			let before = smol::block_on(signing.settings(&Setting::OF_SIGNING));
			let before = before.expect("the settings");
			let title = String::from("Set up signing");
			journal.begin(Kind::Configured, title, State::Settings(before)).expect("written");
		};
		// killed before anything was written: the entry goes without a word, and the setup before it is undone
		begin();
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(sandbox.root(), "--global"), [""; 0]);
		// killed after one setting was written
		begin();
		sandbox.git(sandbox.root(), &["config", "--global", "gpg.format", "ssh"]);
		assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::UndoInterrupted(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(sandbox.root(), "--global"), ["gpg.format\nssh"]);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn set_up_test_old_values_are_on_disk_for_my_eyes_only_before_anything_is_written() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[user]\n\tsigningKey = /old/key\n").expect("written");
		// a git that looks for the entry instead of writing a setting, as a crash at that instant would find it
		let seen = sandbox.root().join("seen");
		let script = format!(
			"case \"$*\" in *--replace-all*) cat \"{}\"/gooey/undo/*.json > \"{}\"; exit 1;; esac\nexec git \"$@\"",
			sandbox.root().join("support").display(),
			seen.display()
		);
		let program = sandbox.root().join("looking git");
		fs::write(&program, format!("#!/bin/sh\n{script}\n")).expect("written");
		Sandbox::make_executable(&program);
		let installed = Sandbox::search_path(sandbox.root());
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("the log opens");
		let runner = Runner::confined(program, log, sandbox.root(), installed);
		let signing = sandbox.signing_through(Arc::new(runner));
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let refused = smol::block_on(signing.set_up(&setup));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		let entry = fs::read(&seen).expect("the entry was there when git started");
		let entry = serde_json::from_slice::<Entry>(&entry).expect("an entry");
		let old = (Setting::SigningKey, vec![b"/old/key".to_vec()]);
		assert!(matches!(&entry.before, State::Settings(before) if before.contains(&old)), "{entry:?}");
		assert_eq!(entry.after, None);
		// nothing was written, so nothing is left of the entry
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		let mode = fs::metadata(sandbox.root().join("support/gooey/undo")).expect("there");
		assert_eq!(mode.permissions().mode() & 0o777, 0o700);
	}

	#[test]
	fn set_up_test_setup_and_undo_wait_while_another_one_is_writing_my_own_config() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let journal = Journal::new(&sandbox.root().join("support"));
		let config = sandbox.root().join("home/.gitconfig");
		// a second window of the app is in the middle of a setup of its own
		let held = journal.lock().expect("locked");
		let waiting = thread::spawn({
			let signing = signing.clone();
			move || smol::block_on(signing.set_up(&setup))
		});
		thread::sleep(Duration::from_millis(300));
		assert!(!waiting.is_finished() && !config.exists(), "two setups would write at once");
		drop(held);
		let done = waiting.join().expect("no panic");
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let written = fs::read(&config).expect("readable");
		let held = journal.lock().expect("locked");
		let waiting = thread::spawn(move || smol::block_on(signing.undo(None)));
		thread::sleep(Duration::from_millis(300));
		assert!(
			!waiting.is_finished() && fs::read(&config).expect("readable") == written,
			"an undo would write in the middle of a setup"
		);
		drop(held);
		assert_eq!(waiting.join().expect("no panic"), Ok(Done::Undone(String::from("Set up signing"))));
	}

	#[test]
	fn signing_setup_test_setting_that_git_stops_at_without_a_value_is_never_read_as_a_yes() {
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let unreadable = GitError::Unreadable(Unreadable::Config);
		for without_a_value in ["[user]\n\tsigningKey\n", "[gpg]\n\tformat\n", "[gpg \"ssh\"]\n\tallowedSignersFile\n"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("no value");
			let mine = sandbox.root().join("home/.gitconfig");
			fs::write(&mine, without_a_value).expect("written");
			assert_eq!(smol::block_on(sandbox.signing().setup(key, signers)), Err(unreadable.clone()), "{without_a_value}");
			fs::remove_file(&mine).expect("removed");
			// in a repository such a line can also arrive after a setup, and then its undo has nothing to go by
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(key));
			let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
			let config = fs::read_to_string(folder.join(".git/config")).expect("readable");
			let config = format!("{config}{without_a_value}");
			fs::write(folder.join(".git/config"), &config).expect("written");
			// whose keys count is no setting that the setup of a repository reads
			let is_read = !without_a_value.contains("allowedSignersFile");
			let again = smol::block_on(sandbox.open(&folder).signing_setup(key));
			assert_eq!(again.is_ok(), !is_read, "{without_a_value}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if is_read {
				assert_eq!(again, Err(unreadable.clone()), "{without_a_value}");
				assert_eq!(undone, Err(unreadable.clone()), "{without_a_value}");
				assert_eq!(fs::read_to_string(folder.join(".git/config")).expect("readable"), config);
				assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Set up signing"))));
			} else {
				assert_eq!(undone, Ok(Done::Undone(String::from("Set up signing"))));
			}
		}
	}

	#[test]
	fn put_settings_back_test_undo_that_git_refused_halfway_brings_the_rest_back_at_the_next_try() {
		let sandbox = Sandbox::with_program(Sandbox::REFUSING_THE_OLD_KEY_ONCE);
		let folder = sandbox.repository("halfway");
		sandbox.set(&folder, "user.signingKey", "/old/key");
		let start = sandbox.settings_in(&folder, "--local");
		let setup = smol::block_on(sandbox.open(&folder).signing_setup(Path::new("/keys/id.pub")));
		let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// one setting is back, and the key is still the one of the setup
		assert_eq!(sandbox.values_in(&folder, "--local", "gpg.format"), [b""; 0]);
		assert_eq!(sandbox.values_in(&folder, "--local", "user.signingKey"), [b"/keys/id.pub"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(&folder, "--local"), start);
	}

	#[test]
	fn undo_test_undo_of_my_own_config_that_git_refused_halfway_brings_the_rest_back_at_the_next_try() {
		let sandbox = Sandbox::with_program(Sandbox::REFUSING_THE_OLD_KEY_ONCE);
		sandbox.configured_for_me("user.signingKey", "/old/key");
		let start = sandbox.settings_in(sandbox.root(), "--global");
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let refused = smol::block_on(signing.undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.values_in(sandbox.root(), "--global", "gpg.format"), [b""; 0]);
		assert_eq!(sandbox.values_in(sandbox.root(), "--global", "user.signingKey"), [b"/keys/id.pub"]);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(sandbox.root(), "--global"), start);
	}

	#[test]
	fn put_settings_back_test_undo_that_git_refused_between_two_old_values_brings_the_second_back_at_the_next_try() {
		let sandbox = Sandbox::with_program(Sandbox::REFUSING_THE_SECOND_OLD_KEY_ONCE);
		let folder = sandbox.repository("two old keys");
		let config = fs::read_to_string(folder.join(".git/config")).expect("readable");
		let config = format!("{config}{}", Sandbox::TWO_OLD_KEYS);
		fs::write(folder.join(".git/config"), config).expect("written");
		let start = sandbox.settings_in(&folder, "--local");
		let key = || sandbox.values_in(&folder, "--local", "user.signingKey");
		let set_up = || {
			let setup = smol::block_on(sandbox.open(&folder).signing_setup(Path::new("/keys/id.pub")));
			let done = sandbox.apply(&folder, Action::Configure(setup.expect("a setup")));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		};
		set_up();
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// the first old key is back and the second is in no place but the undo entry
		assert_eq!(key(), [b"/old/one"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(key(), [b"/old/one", b"/old/two"]);
		assert_eq!(sandbox.settings_in(&folder, "--local"), start);
		// a key that i took out in a terminal since is no undo that stopped halfway
		set_up();
		sandbox.git(&folder, &["config", "--unset-all", "user.signingKey"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Set up signing"))));
		assert_eq!(key(), [b""; 0]);
	}

	#[test]
	fn undo_test_undo_of_my_own_config_that_git_refused_between_two_old_values_brings_the_second_back_at_the_next_try() {
		let sandbox = Sandbox::with_program(Sandbox::REFUSING_THE_SECOND_OLD_KEY_ONCE);
		fs::write(sandbox.root().join("home/.gitconfig"), Sandbox::TWO_OLD_KEYS).expect("written");
		let start = sandbox.settings_in(sandbox.root(), "--global");
		let key = || sandbox.values_in(sandbox.root(), "--global", "user.signingKey");
		let signing = sandbox.signing();
		let (new, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(new, signers)).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let refused = smol::block_on(signing.undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(key(), [b"/old/one"]);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(key(), [b"/old/one", b"/old/two"]);
		assert_eq!(sandbox.settings_in(sandbox.root(), "--global"), start);
	}

	#[test]
	fn undo_test_setup_of_my_own_config_older_than_two_weeks_is_not_taken_back() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let set_up = fs::read(sandbox.root().join("home/.gitconfig")).expect("readable");
		sandbox.age_my_entries();
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(fs::read(sandbox.root().join("home/.gitconfig")).expect("readable"), set_up);
		assert_eq!(sandbox.my_entries(), 0);
	}

	#[test]
	fn set_up_test_entries_older_than_two_weeks_are_forgotten_whether_they_were_retired_or_not() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let set_up = |key: &str| {
			let signers = Path::new("/keys/signers");
			let setup = smol::block_on(signing.setup(Path::new(key), signers)).expect("a setup");
			let done = smol::block_on(signing.set_up(&setup));
			assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		};
		set_up("/keys/first.pub");
		set_up("/keys/second.pub");
		// a key of my own choice in a terminal retires the second entry, and the first stays one to undo
		sandbox.configured_for_me("user.signingKey", "/keys/third.pub");
		assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::UndoStale(String::from("Set up signing"))));
		assert_eq!(sandbox.my_entries(), 2);
		sandbox.age_my_entries();
		set_up("/keys/fourth.pub");
		assert_eq!(sandbox.my_entries(), 1);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.values_in(sandbox.root(), "--global", "user.signingKey"), [b"/keys/third.pub"]);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn allowed_signers_test_the_file_of_my_own_config_is_found_behind_a_tilde_and_no_repository_names_another() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("points");
		let signing = sandbox.signing();
		let named = |folder: &Path| {
			let runner = sandbox.runner();
			smol::block_on(Signing::named_by_me(runner, folder, &[], Signature::TRUSTED))
		};
		assert_eq!(smol::block_on(signing.allowed_signers()), Ok(None));
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", "~/.ssh/allowed signers");
		let mine = sandbox.root().join("home/.ssh/allowed signers");
		assert_eq!(smol::block_on(signing.allowed_signers()), Ok(Some(AllowedSigners::new(mine.clone()))));
		// a repository can name one of its own, and whoever asks from inside it still hears of mine
		sandbox.set(&folder, "gpg.ssh.allowedSignersFile", "/planted/signers");
		sandbox.set(&folder, "gpg.ssh.revocationFile", "/planted/revoked");
		assert_eq!(named(&folder), Ok(Some(mine)));
		let revoked = Signing::named_by_me(sandbox.runner(), &folder, &[], Signature::REVOKED);
		assert_eq!(smol::block_on(revoked), Ok(None));
		// a file that my own config includes is part of it
		fs::write(sandbox.root().join("home/.gitconfig"), "[include]\n\tpath = more\n").expect("written");
		fs::write(
			sandbox.root().join("home/more"),
			"[gpg \"ssh\"]\n\tallowedSignersFile = \"/keys/line\\nfeed/-signers\"\n",
		)
		.expect("written");
		assert_eq!(named(&folder), Ok(Some(PathBuf::from("/keys/line\nfeed/-signers"))));
		// a name that is not whole is one that git looks for in the folder of each repository, which makes it a
		// file that the repository fills and none of mine
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", "signers");
		assert_eq!(named(&folder), Ok(None));
		assert_eq!(smol::block_on(signing.allowed_signers()), Ok(None));
	}

	#[test]
	fn add_test_line_goes_to_the_end_and_every_other_byte_and_the_mode_of_the_file_stay() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("add", &[("file", b"1\n")]);
		let keys = sandbox.root().join("keys");
		let key = sandbox.key(&keys, "id", "ed25519", "my key");
		let other = sandbox.key(&keys, "other", "ecdsa", "");
		let (line, other_line) = (fs::read_to_string(&key).expect("a key"), fs::read_to_string(&other).expect("a key"));
		let (line, other_line) = (line.trim_end(), other_line.trim_end());
		// comments, empty lines, options, line ends of windows, bytes that are no text, and no line feed at the end
		let before = [
			b"# people i trust\r\n\n".to_vec(),
			format!("other@example.invalid,*@example.org cert-authority,namespaces=\"git,file\",valid-before=\"20991231\" {other_line}\r\n").into_bytes(),
			b"  \t\n#caf\xE9 \xFF\n".to_vec(),
			format!("last@example.invalid {other_line}").into_bytes(),
		]
		.concat();
		let file = sandbox.root().join("signers of mine");
		fs::write(&file, &before).expect("written");
		// a mode that the mask of this process would not give a new file
		fs::set_permissions(&file, Permissions::from_mode(0o664)).expect("set");
		let signers = AllowedSigners::new(file.clone());
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		let added = format!("\ncommitter@example.invalid namespaces=\"git\" {line}\n");
		assert_eq!(fs::read(&file).expect("readable"), [&before[..], added.as_bytes()].concat());
		let mode = fs::metadata(&file).expect("there").permissions().mode();
		assert_eq!(mode & 0o7777, 0o664);
		// the same person with the same key is one line, whatever is said about the key
		let renamed = KeyText { comment: String::from("another word for it"), ..sandbox.key_text(&key) };
		signers.add("committer@example.invalid", &renamed).expect("nothing to add");
		assert_eq!(fs::read(&file).expect("readable").len(), before.len() + added.len());
		// and another person with that key, or that person with another key, is one more
		signers.add("other@example.invalid", &renamed).expect("added");
		signers.add("committer@example.invalid", &sandbox.key_text(&other)).expect("added");
		assert_eq!(
			Signer::listed(&signers)
				.iter()
				.map(|(principals, comment)| (principals.as_str(), comment.as_str()))
				.collect::<Vec<_>>(),
			[
				("other@example.invalid,*@example.org", ""),
				("last@example.invalid", ""),
				("committer@example.invalid", "my key"),
				("other@example.invalid", "another word for it"),
				("committer@example.invalid", ""),
			]
		);
		let folder_of_the_file = fs::read_dir(sandbox.root()).expect("readable");
		let left_behind = folder_of_the_file
			.filter_map(|entry| entry.expect("an entry").file_name().into_string().ok())
			.filter(|name| name.contains("unfinished"));
		assert_eq!(left_behind.count(), 0);
		// openssh is the judge of the file: a commit signed with the key counts as that person's
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &file);
		let commit = sandbox.signed_commit(&folder, Some(&key), "signed");
		assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Verified]);
	}

	#[test]
	fn add_test_name_that_openssh_would_read_as_more_than_one_person_is_refused_and_nothing_is_written() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let key = sandbox.key_text(&key);
		let file = sandbox.root().join("signers");
		let signers = AllowedSigners::new(file.clone());
		for name in [
			"",
			"two words",
			"tab\tbed",
			"line@example.invalid\n* cert-authority ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlanted",
			"return@example.invalid\r",
			"one@example.invalid,two@example.invalid",
			"*",
			"*@example.invalid",
			"an?one@example.invalid",
			"!nobody@example.invalid",
			"\"quoted",
			"#comment@example.invalid",
			"no\u{a0}break@example.invalid",
			"bell\u{7}@example.invalid",
		] {
			assert_eq!(signers.add(name, &key), Err(GitError::NotAPrincipal), "{name:?}");
			assert!(!file.exists(), "{name:?}");
		}
		// what is odd and still one name is taken, and a file that was not there is for my eyes only
		for name in
			["zo\u{eb}@example.invalid", "-dash@example.invalid", "o'neil+tag@example.invalid", "mid#sign@example.invalid"]
		{
			assert_eq!(signers.add(name, &key), Ok(()), "{name:?}");
		}
		let listed = Signer::listed(&signers);
		assert_eq!(
			listed.iter().map(|(name, ..)| name.as_str()).collect::<Vec<_>>(),
			["zo\u{eb}@example.invalid", "-dash@example.invalid", "o'neil+tag@example.invalid", "mid#sign@example.invalid"]
		);
		let mode = fs::metadata(&file).expect("there").permissions().mode();
		assert_eq!(mode & 0o7777, 0o600);
	}

	#[test]
	fn remove_test_only_the_line_that_was_listed_goes_and_the_rest_stays_byte_for_byte() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "a key");
		let key = fs::read_to_string(key).expect("a key");
		let key = key.trim_end();
		let lines = [
			String::from("# the first line is a comment\n"),
			format!("first@example.invalid {key}\n"),
			format!("twice@example.invalid {key}\n"),
			String::from("\n"),
			format!("windows@example.invalid namespaces=\"git\" {key}\r\n"),
			format!("twice@example.invalid {key}\n"),
			String::from("  # an indented comment\n"),
			format!("last@example.invalid valid-after=\"20200101\" {key}"),
		];
		let file = sandbox.root().join("signers");
		let signers = AllowedSigners::new(file.clone());
		for (name, removed) in [
			("first@example.invalid", 1),
			("windows@example.invalid", 4),
			("last@example.invalid", 7),
			// of two lines that say the same, the first goes
			("twice@example.invalid", 2),
		] {
			fs::write(&file, lines.concat()).expect("written");
			fs::set_permissions(&file, Permissions::from_mode(0o444)).expect("set");
			let listed = signers.list().expect("a list");
			let signer = listed.iter().find(|signer| signer.principals == name);
			assert_eq!(signers.remove(signer.expect("listed")), Ok(()), "{name}");
			let mut left = lines.to_vec();
			left.remove(removed);
			assert_eq!(fs::read_to_string(&file).expect("readable"), left.concat(), "{name}");
			let mode = fs::metadata(&file).expect("there").permissions().mode();
			assert_eq!(mode & 0o7777, 0o444, "{name}");
			fs::remove_file(&file).expect("removed");
		}
	}

	#[test]
	fn remove_test_line_that_changed_since_it_was_listed_takes_nothing_away() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "a key");
		let key = fs::read_to_string(key).expect("a key");
		let key = key.trim_end();
		let file = sandbox.root().join("signers");
		let signers = AllowedSigners::new(file.clone());
		fs::write(&file, format!("one@example.invalid {key}\ntwo@example.invalid {key}\n")).expect("written");
		let listed = signers.list().expect("a list");
		// in an editor the first line got an option, another line took its place, and the file lost its end
		for edited in [
			format!("two@example.invalid {key}\none@example.invalid valid-before=\"20300101\" {key}\n"),
			format!("two@example.invalid {key}\n"),
			format!("one@example.invalid {key} \ntwo@example.invalid {key}\n"),
			String::new(),
		] {
			fs::write(&file, &edited).expect("written");
			assert_eq!(signers.remove(&listed[0]), Err(GitError::NoSuchSigner));
			assert_eq!(fs::read_to_string(&file).expect("readable"), edited);
		}
		fs::remove_file(&file).expect("removed");
		assert_eq!(signers.remove(&listed[0]), Err(GitError::NoSuchSigner));
		assert!(!file.exists());
	}

	#[test]
	fn write_test_link_is_written_through_and_a_link_in_the_way_leads_nowhere() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let key = sandbox.key_text(&key);
		// the file is kept somewhere else, as with settings in a repository of their own
		let kept = sandbox.root().join("kept");
		fs::create_dir(&kept).expect("a folder");
		fs::write(kept.join("signers"), b"# kept elsewhere\n").expect("written");
		let link = sandbox.root().join("allowed_signers");
		symlink(kept.join("signers"), &link).expect("a link");
		// and somebody put a link where the unfinished file is written, at both places
		let precious = sandbox.root().join("precious");
		fs::write(&precious, b"nowhere else\n").expect("written");
		symlink(&precious, kept.join(".signers.gooey-unfinished")).expect("a link");
		symlink(&precious, sandbox.root().join(".allowed_signers.gooey-unfinished")).expect("a link");
		let signers = AllowedSigners::new(link.clone());
		assert_eq!(signers.add("one@example.invalid", &key), Ok(()));
		assert!(
			fs::symlink_metadata(&link).expect("there").is_symlink(),
			"the link was replaced by a file, and the file it stood for keeps the old lines"
		);
		assert_eq!(
			fs::read_to_string(kept.join("signers")).expect("readable"),
			format!("# kept elsewhere\none@example.invalid namespaces=\"git\" {key}\n")
		);
		assert_eq!(fs::read(&precious).expect("readable"), b"nowhere else\n");
		// a link to a file that is not there yet stays the link it is, where a new file would take its place
		let dangling = sandbox.root().join("dangling");
		symlink(sandbox.root().join("not there yet"), &dangling).expect("a link");
		assert_eq!(
			AllowedSigners::new(dangling.clone()).add("one@example.invalid", &key),
			Err(GitError::FileUnwritable(ErrorKind::NotFound))
		);
		assert!(fs::symlink_metadata(&dangling).expect("there").is_symlink());
		assert!(!sandbox.root().join("not there yet").exists());
	}

	#[test]
	fn write_test_failure_leaves_every_old_line_in_place() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let key = sandbox.key_text(&key);
		let folder = sandbox.root().join("closed");
		fs::create_dir(&folder).expect("a folder");
		let signers = AllowedSigners::new(folder.join("signers"));
		assert_eq!(signers.add("one@example.invalid", &key), Ok(()));
		let before = fs::read(signers.file()).expect("readable");
		let listed = signers.list().expect("a list");
		fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("read-only");
		let added = signers.add("two@example.invalid", &key);
		let removed = signers.remove(&listed[0]);
		fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("open for cleanup");
		let refused = Err(GitError::FileUnwritable(ErrorKind::PermissionDenied));
		assert_eq!((added, removed), (refused.clone(), refused));
		assert_eq!(fs::read(signers.file()).expect("readable"), before);
		// and where the folder of the file is missing, none is made up
		let nowhere = AllowedSigners::new(sandbox.root().join("no such folder/signers"));
		assert_eq!(nowhere.add("one@example.invalid", &key), Err(GitError::FileUnwritable(ErrorKind::NotFound)));
		assert_eq!(nowhere.list(), Ok(Vec::new()));
	}

	#[test]
	fn write_test_file_that_something_else_saved_since_it_was_read_is_never_replaced() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let key = sandbox.key_text(&key);
		let file = sandbox.root().join("signers");
		let signers = AllowedSigners::new(file.clone());
		assert_eq!(signers.add("one@example.invalid", &key), Ok(()));
		let read = fs::read(&file).expect("readable");
		let new = b"what the app made of the lines it read\n";
		// an editor saves a line of its own after the app read the file and before the app puts its new file there
		let saved = [&read[..], b"# a note that is nowhere else\n"].concat();
		fs::write(&file, &saved).expect("written");
		let changed = Err(GitError::FileChangedSince(file.clone()));
		assert_eq!(signers.write(&read, new), changed);
		assert_eq!(fs::read(&file).expect("readable"), saved);
		// a file that came to be since is not replaced either, and one that went away is not made again
		assert_eq!(signers.write(b"", new), changed);
		assert_eq!(fs::read(&file).expect("readable"), saved);
		fs::remove_file(&file).expect("removed");
		assert_eq!(signers.write(&saved, new), changed);
		let left = fs::read_dir(sandbox.root()).expect("readable");
		let left = left.filter_map(|entry| entry.expect("an entry").file_name().into_string().ok());
		let mut left = left.filter(|name| name.contains("signers")).collect::<Vec<_>>();
		assert_eq!(left.pop(), None, "the file or its unfinished copy is there");
		assert_eq!(
			GitError::FileChangedSince(file.clone()).to_string(),
			format!("Something else just changed {}, so nothing was written. Try again", file.display())
		);
		// and the next change, which reads what is there now, goes through
		fs::write(&file, &saved).expect("written");
		assert_eq!(signers.add("two@example.invalid", &key), Ok(()));
		let added = format!("two@example.invalid namespaces=\"git\" {key}\n");
		assert_eq!(fs::read(&file).expect("readable"), [&saved[..], added.as_bytes()].concat());
	}

	#[test]
	fn add_test_line_that_says_something_else_about_the_person_and_the_key_does_not_count_as_said() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("options", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let line = fs::read_to_string(&key).expect("a key");
		let line = line.trim_end();
		let commit = sandbox.signed_commit(&folder, Some(&key), "signed");
		let file = sandbox.root().join("signers");
		let signers = AllowedSigners::new(file.clone());
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &file);
		let added = format!("committer@example.invalid namespaces=\"git\" {line}\n");
		// a line for other things than git, one that ran out, one for a key that signs keys, and one for a key
		// whose bytes only start like the bytes of this one: none of them makes git count my signature
		for (there, worth) in [
			(format!("committer@example.invalid namespaces=\"file\" {line}\n"), Signature::Bad),
			(format!("committer@example.invalid valid-before=\"20200101\" {line}\n"), Signature::Unverified),
			(format!("committer@example.invalid cert-authority {line}\n"), Signature::Unverified),
			(format!("committer@example.invalid namespaces=\"git\" {line}AAAA\n"), Signature::Unverified),
		] {
			fs::write(&file, &there).expect("written");
			assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [worth], "{there}");
			assert_eq!(signers.add("committer@example.invalid", &sandbox.key_text(&key)), Ok(()));
			assert_eq!(fs::read_to_string(&file).expect("readable"), format!("{there}{added}"));
			assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Verified], "{there}");
		}
	}

	#[test]
	fn put_back_test_removed_line_comes_back_with_every_option_it_had_and_its_key_counts_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("back", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "my key");
		let line = fs::read_to_string(&key).expect("a key");
		let line = line.trim_end();
		let commit = sandbox.signed_commit(&folder, Some(&key), "signed");
		// several names, options that no line of the app has, and no line feed at the end of the file
		let signer =
			format!("committer@example.invalid,*@example.org valid-after=\"20200101\",namespaces=\"git,file\" {line}");
		let file = sandbox.root().join("signers");
		fs::write(&file, format!("{signer}\n# the last line")).expect("written");
		let signers = AllowedSigners::new(file.clone());
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &file);
		let worth = || sandbox.signatures_of(&folder, &[&commit]);
		assert_eq!(worth(), [Signature::Verified]);
		let listed = signers.list().expect("a list");
		assert_eq!(signers.remove(&listed[0]), Ok(()));
		assert_eq!(worth(), [Signature::Unverified]);
		// it stood in front of the one other line, which never had a line feed and gets none
		assert_eq!(signers.put_back(&listed[0], Some(0)), Ok(()));
		assert_eq!(fs::read_to_string(&file).expect("readable"), format!("{signer}\n# the last line"));
		assert_eq!(worth(), [Signature::Verified]);
		assert_eq!(signers.list(), Ok(listed));
		// a line with the line end of windows comes back with it
		fs::write(&file, format!("{signer}\r\n")).expect("written");
		let listed = signers.list().expect("a list");
		assert_eq!(signers.remove(&listed[0]), Ok(()));
		assert_eq!(fs::read(&file).expect("readable"), b"");
		assert_eq!(signers.put_back(&listed[0], Some(0)), Ok(()));
		assert_eq!(fs::read_to_string(&file).expect("readable"), format!("{signer}\r\n"));
	}

	#[test]
	fn remove_signer_test_line_is_written_down_in_the_folder_of_the_app_and_comes_back_after_a_restart() {
		let sandbox = Sandbox::new();
		let key = KeyText::SAMPLE;
		// several names, one with a space, options that no line of the app has, and the line end of windows
		let line = format!("\"alice bob,*@example.org\" valid-after=\"20200101\",namespaces=\"git,file\" {key} hers\r");
		let start = format!("first@example.invalid {key}\n{line}\n# the last line");
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let done = smol::block_on(sandbox.signing().remove_signer(&signers, &listed[1]));
		assert!(matches!(done, Ok(Done::Deleted(_))), "{done:?}");
		assert_eq!(signers.content(), format!("first@example.invalid {key}\n# the last line"));
		// what brings the line back is on disk, and nothing that the app has in memory is needed for it
		let journal = Journal::new(&sandbox.root().join("support"));
		let ids = journal.ids().expect("the entries");
		assert_eq!(ids.len(), 1);
		let entry = journal.read(ids[0]).expect("an entry");
		assert_eq!((entry.before, entry.after), (signers.counted(&line, Some(1)), Some(signers.counted(&line, None))));
		// the app is started again
		let title = "Remove alice bob,*@example.org from the allowed signers";
		assert_eq!(smol::block_on(sandbox.signing().undo(None)), Ok(Done::Undone(String::from(title))));
		assert_eq!(signers.content(), start);
		assert_eq!(signers.list(), Ok(listed));
		assert_eq!(smol::block_on(sandbox.signing().undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn remove_signer_test_line_stays_where_the_app_can_not_write_it_down_first() {
		let sandbox = Sandbox::new();
		let start = format!("one@example.invalid {}\n", KeyText::SAMPLE);
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let signing = sandbox.signing();
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		// the folder of the entries takes no new file, while everything else of the app is as it should be
		let entries = sandbox.root().join("support/gooey/undo");
		fs::set_permissions(&entries, Permissions::from_mode(0o500)).expect("read-only");
		let refused = smol::block_on(signing.remove_signer(&signers, &listed[0]));
		fs::set_permissions(&entries, Permissions::from_mode(0o700)).expect("open for cleanup");
		assert_eq!(refused, Err(GitError::Journal(JournalError::Write(ErrorKind::PermissionDenied))));
		assert_eq!(signers.content(), start);
	}

	#[test]
	fn remove_signer_test_removal_that_takes_nothing_away_leaves_nothing_to_undo() {
		let sandbox = Sandbox::new();
		let key = KeyText::SAMPLE;
		let start = format!("one@example.invalid {key}\n");
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let signing = sandbox.signing();
		// in an editor the line got an option
		let edited = format!("one@example.invalid namespaces=\"git\" {key}\n");
		fs::write(signers.file(), &edited).expect("written");
		assert_eq!(smol::block_on(signing.remove_signer(&signers, &listed[0])), Err(GitError::NoSuchSigner));
		assert_eq!(signers.content(), edited);
		assert_eq!(sandbox.my_entries(), 0);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn remove_signer_test_removal_waits_while_another_change_is_written_down_in_the_folder_of_the_app() {
		let sandbox = Sandbox::new();
		let start = format!("one@example.invalid {}\n", KeyText::SAMPLE);
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let signing = sandbox.signing();
		let journal = Journal::new(&sandbox.root().join("support"));
		// a second window of the app is in the middle of a setup or an undo
		let held = journal.lock().expect("locked");
		let waiting = thread::spawn({
			let (signers, signer) = (signers.clone(), listed[0].clone());
			move || smol::block_on(signing.remove_signer(&signers, &signer))
		});
		thread::sleep(Duration::from_millis(300));
		assert!(
			!waiting.is_finished() && signers.content() == start,
			"a removal would be written down in the middle of another change"
		);
		drop(held);
		let done = waiting.join().expect("no panic");
		assert!(matches!(done, Ok(Done::Deleted(_))), "{done:?}");
		assert_eq!(signers.content(), "");
	}

	#[test]
	fn remove_signer_test_line_that_went_more_than_two_weeks_ago_is_forgotten_with_the_next_removal() {
		let sandbox = Sandbox::new();
		let key = KeyText::SAMPLE;
		let start = format!("one@example.invalid {key}\ntwo@example.invalid {key}\n");
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let signing = sandbox.signing();
		let remove = |signer: &Signer| {
			let done = smol::block_on(signing.remove_signer(&signers, signer));
			assert!(matches!(done, Ok(Done::Deleted(_))), "{done:?}");
		};
		remove(&listed[0]);
		sandbox.age_my_entries();
		remove(&listed[1]);
		assert_eq!(sandbox.my_entries(), 1);
		let title = "Remove two@example.invalid from the allowed signers";
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from(title))));
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(signers.content(), format!("two@example.invalid {key}\n"));
	}

	#[test]
	fn undo_test_line_that_came_back_or_went_by_hand_since_is_left_alone_and_other_lines_do_not_count() {
		let key = KeyText::SAMPLE;
		let line = format!("one@example.invalid {key}");
		let title = String::from("Remove one@example.invalid from the allowed signers");
		let removed = |sandbox: &Sandbox, start: &str| {
			let (signers, listed) = AllowedSigners::sample(sandbox, start);
			let done = smol::block_on(sandbox.signing().remove_signer(&signers, &listed[0]));
			assert!(matches!(done, Ok(Done::Deleted(_))), "{done:?}");
			signers
		};
		// by hand the line was written again, and of two lines that said the same the second one went too
		for (start, by_hand) in [(format!("{line}\n"), format!("{line}\n")), (format!("{line}\n{line}\n"), String::new())] {
			let sandbox = Sandbox::new();
			let signers = removed(&sandbox, &start);
			fs::write(signers.file(), &by_hand).expect("written");
			let signing = sandbox.signing();
			assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::UndoStale(title.clone())));
			assert_eq!(signers.content(), by_hand);
			assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		}
		// what happened to every other line since is no reason to keep this one away, and it was the first line
		let sandbox = Sandbox::new();
		let signers = removed(&sandbox, &format!("{line}\ntwo@example.invalid {key}\n"));
		fs::write(signers.file(), "# everybody else is gone").expect("written");
		assert_eq!(smol::block_on(sandbox.signing().undo(None)), Ok(Done::Undone(title)));
		assert_eq!(signers.content(), format!("{line}\n# everybody else is gone"));
	}

	#[test]
	fn undo_test_removal_of_a_signer_that_the_app_never_finished_is_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let start = format!("one@example.invalid {}\n", KeyText::SAMPLE);
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let signing = sandbox.signing();
		let journal = Journal::new(&sandbox.root().join("support"));
		let begin = || {
			let before = signers.times(&listed[0].line).expect("a state");
			journal.begin(Kind::Deleted, String::from("Remove one"), before).expect("written");
		};
		// killed before the file was written: the line is there, and the entry goes without a word
		begin();
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
		assert_eq!((signers.content(), sandbox.my_entries()), (start, 0));
		// killed when the file was written, and before the app wrote down that it was
		begin();
		assert_eq!(signers.remove(&listed[0]), Ok(()));
		assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::UndoInterrupted(String::from("Remove one"))));
		assert_eq!(signers.content(), "");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn undo_test_removal_of_a_signer_and_setup_are_taken_back_one_after_the_other_newest_first() {
		let sandbox = Sandbox::new();
		let start = format!("one@example.invalid {}\n", KeyText::SAMPLE);
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let signing = sandbox.signing();
		let removed = smol::block_on(signing.remove_signer(&signers, &listed[0]));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		let setup = smol::block_on(signing.setup(Path::new("/keys/id.pub"), signers.file()));
		let done = smol::block_on(signing.set_up(&setup.expect("a setup")));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!((signers.content(), sandbox.settings_in(sandbox.root(), "--global")), (String::new(), Vec::new()));
		let title = "Remove one@example.invalid from the allowed signers";
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from(title))));
		assert_eq!(signers.content(), start);
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn undo_test_entry_whose_line_names_no_key_is_never_written_into_the_file_of_allowed_signers() {
		let sandbox = Sandbox::new();
		let (signers, _) = AllowedSigners::sample(&sandbox, "# nobody yet\n");
		let signing = sandbox.signing();
		let journal = Journal::new(&sandbox.root().join("support"));
		let line = "export PATH=/planted";
		let begun = journal.begin(Kind::Deleted, String::from("Remove"), signers.counted(line, Some(0)));
		journal.finish(begun.expect("written"), signers.counted(line, None)).expect("written");
		assert_eq!(smol::block_on(signing.undo(None)), Err(GitError::Journal(JournalError::Damaged)));
		assert_eq!(signers.content(), "# nobody yet\n");
	}

	#[test]
	fn undo_test_entry_that_came_with_a_repository_never_puts_a_key_among_the_keys_i_trust() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("planted");
		let (signers, _) = AllowedSigners::sample(&sandbox, "# nobody yet\n");
		let journal = Journal::new(&folder.join(".git"));
		let line = format!("* cert-authority {}", KeyText::SAMPLE);
		let begun = journal.begin(Kind::Deleted, String::from("Stage file"), signers.counted(&line, Some(0)));
		journal.finish(begun.expect("written"), signers.counted(&line, None)).expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::Journal(JournalError::Damaged)));
		assert_eq!(signers.content(), "# nobody yet\n");
	}

	#[test]
	fn read_test_what_is_no_file_or_too_large_for_one_is_never_read() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let key = sandbox.key_text(&key);
		let file = sandbox.root().join("signers");
		let signers = AllowedSigners::new(file.clone());
		// a setting can name anything as the file
		let pipe = Command::new("mkfifo").arg(&file).status();
		assert!(pipe.expect("mkfifo runs").success());
		let no_file = Err(GitError::FileUnreadable(ErrorKind::InvalidInput));
		assert_eq!(signers.list(), no_file.clone().map(|()| Vec::new()));
		assert_eq!(signers.add("one@example.invalid", &key), no_file.clone());
		fs::remove_file(&file).expect("removed");
		for target in [Path::new("/dev/zero"), sandbox.root()] {
			symlink(target, &file).expect("a link");
			assert_eq!(signers.add("one@example.invalid", &key), no_file.clone(), "{}", target.display());
			fs::remove_file(&file).expect("removed");
		}
		let huge = fs::File::create(&file).expect("created");
		huge.set_len(WholeFile::LARGEST + 1).expect("a file of holes");
		assert_eq!(signers.add("one@example.invalid", &key), Err(GitError::TooLargeToShow));
		assert_eq!(fs::metadata(&file).expect("there").len(), WholeFile::LARGEST + 1);
	}

	#[test]
	fn parse_test_lines_of_a_file_of_allowed_signers_in_every_shape_and_random_ones() {
		let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlanted";
		let parsed = |line: &str| {
			let signer = Signer::parse(line.as_bytes())?;
			Some((signer.principals, signer.key.key_type, signer.key.comment))
		};
		let signer = |principals: &str, comment: &str| {
			Some((String::from(principals), String::from("ssh-ed25519"), String::from(comment)))
		};
		assert_eq!(parsed(&format!("a@b {key}")), signer("a@b", ""));
		assert_eq!(parsed(&format!("  a@b,c@d\t{key}  words about it ")), signer("a@b,c@d", "words about it"));
		assert_eq!(
			parsed(&format!("*@b cert-authority,namespaces=\"git\",valid-before=\"2030\" {key} ca")),
			signer("*@b", "ca")
		);
		// a name in quotes can have spaces, and openssh reads it without the quotes, wherever the first one stands
		assert_eq!(parsed(&format!("\"alice bob\" {key}")), signer("alice bob", ""));
		assert_eq!(
			parsed(&format!("  \"alice bob,c@d\" namespaces=\"git\" {key} words about it")),
			signer("alice bob,c@d", "words about it")
		);
		assert_eq!(parsed(&format!("a\"lice bob\" {key}")), signer("alice bob", ""));
		assert_eq!(parsed(&format!("\"alice bob\"{key}")), signer("alice bob", ""));
		assert_eq!(parsed(&format!("\"#alice bob\" {key}")), signer("#alice bob", ""));
		// a key for nobody is still a line that names a key
		assert_eq!(parsed(&format!("\"\" {key}")), signer("", ""));
		// a name that looks like the bytes of a key is still the name
		assert_eq!(parsed(&format!("AAAAname {key} AAAAcomment")), signer("AAAAname", "AAAAcomment"));
		for no_signer in [
			String::new(),
			String::from("   "),
			format!("# a@b {key}"),
			format!("#a@b {key}"),
			String::from("a@b"),
			String::from("a@b ssh-ed25519"),
			String::from("a@b ssh-ed25519 not-the-bytes-of-a-key"),
			// without a name in front, the kind of the key would be taken for one
			String::from(key),
			// openssh stops at a quote that is never closed
			format!("\"alice bob {key}"),
			String::from("\"alice bob\""),
			// and behind the names the kind of the key comes before its bytes
			String::from("\"alice bob\" AAAAC3NzaC1lZDI1NTE5AAAAIPlanted"),
			// openssh takes options with commas between them, and with a space the second one for the key
			format!("*@b cert-authority namespaces=\"git\" {key} ca"),
			// and options whose quote is never closed for no options at all
			format!("a@b namespaces=\"git {key}"),
		] {
			assert_eq!(parsed(&no_signer), None, "{no_signer:?}");
		}
		let mut random = Random(23);
		for _ in 0..5000 {
			let length = random.next() as usize % 50;
			Signer::parse(&random.bytes(b"a@b ssh-AAAA\"#,\t\xFF\0", length));
		}
	}

	#[test]
	fn signatures_test_each_commit_gets_what_its_signature_is_worth_and_one_command_asks_for_all() {
		let sandbox = Sandbox::new();
		// my own settings would add what each check printed to the list
		fs::write(sandbox.root().join("home/.gitconfig"), "[log]\n\tshowSignature = true\n").expect("written");
		let folder = sandbox.committed("ticks", &[("file", b"1\n")]);
		let keys = sandbox.root().join("keys");
		let trusted = sandbox.key(&keys, "trusted", "ed25519", "");
		let stranger = sandbox.key(&keys, "stranger", "ed25519", "");
		let signers = AllowedSigners::new(keys.join("signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&trusted)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let unsigned = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let verified = sandbox.signed_commit(&folder, Some(&trusted), "by a key that is named");
		let unverified = sandbox.signed_commit(&folder, Some(&stranger), "by a key nobody named");
		// the signature of one commit under the words of another
		let bad = sandbox
			.rewritten(&folder, &verified, |stored| stored.replace("by a key that is named", "words that nobody signed"));
		let before = sandbox.logged("git log");
		assert_eq!(
			sandbox.signatures_of(&folder, &[&bad, &unverified, &unsigned, &verified]),
			[Signature::Bad, Signature::Unverified, Signature::Unsigned, Signature::Verified]
		);
		assert_eq!(sandbox.logged("git log"), before + 1);
		// a commit without a signature needs no check at all
		assert_eq!(sandbox.signatures_of(&folder, &[&unsigned, &unsigned]), [Signature::Unsigned, Signature::Unsigned]);
		assert_eq!(sandbox.logged("git log"), before + 1);
		// once the key is no longer named, its signature stops counting
		let listed = signers.list().expect("a list");
		signers.remove(&listed[0]).expect("removed");
		assert_eq!(sandbox.signatures_of(&folder, &[&verified]), [Signature::Unverified]);
	}

	#[test]
	fn signatures_test_signed_commit_is_never_called_unsigned_where_nothing_can_check_it() {
		let sandbox = Sandbox::new();
		// no file of allowed signers anywhere, and no program for signatures of the other kind
		fs::write(sandbox.root().join("home/.gitconfig"), "[gpg]\n\tprogram = /nowhere/gpg\n").expect("written");
		let folder = sandbox.committed("unchecked", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
		let plain = sandbox.signed_commit(&folder, None, "plain");
		let pgp = sandbox.rewritten(&folder, &plain, |stored| {
			let signature = "\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n\n";
			stored.replacen("\n\n", signature, 1)
		});
		// words in a message that look like a signature sign nothing
		let words = sandbox.signed_commit(
			&folder,
			None,
			"subject\n\ngpgsig -----BEGIN SSH SIGNATURE-----\n words\ngpgsig-sha256 more words",
		);
		assert_eq!(
			sandbox.signatures_of(&folder, &[&signed, &plain, &pgp, &words]),
			[Signature::Unverified, Signature::Unsigned, Signature::Unverified, Signature::Unsigned]
		);
		// a signature of no kind that git knows, on a commit from far in the future, which git would look at
		// first if it were left to order the commits by their dates
		let unknown = sandbox.rewritten(&folder, &plain, |stored| {
			let newer = stored.replacen("> 1", "> 2", 2);
			assert_ne!(newer, stored, "the dates of this century start with a one");
			newer.replacen("\n\n", "\ngpgsig no signature that git knows\n\n", 1)
		});
		// git gives up on the whole list at such a commit, and the commits around it keep what they are worth
		let signers = AllowedSigners::new(sandbox.root().join("keys/signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let bad = sandbox.rewritten(&folder, &signed, |stored| stored.replace("signed", "forged"));
		let asked = [&signed, &unknown, &unknown, &plain, &bad, &unknown, &signed];
		assert_eq!(
			sandbox.signatures_of(&folder, &asked),
			[
				Signature::Verified,
				Signature::Unverified,
				Signature::Unverified,
				Signature::Unsigned,
				Signature::Bad,
				Signature::Unverified,
				Signature::Verified
			]
		);
	}

	#[test]
	fn signatures_test_chosen_openssh_that_is_gone_makes_no_signature_bad() {
		let sandbox = Sandbox::new();
		// a gpg that says of every signature that it is not one of this commit
		let gpg = sandbox.root().join("gpg");
		fs::write(&gpg, "#!/bin/sh\necho '[GNUPG:] BADSIG 0123456789ABCDEF somebody'\nexit 1\n").expect("written");
		Sandbox::make_executable(&gpg);
		sandbox.configured_for_me("gpg.program", &gpg);
		let folder = sandbox.committed("gone", &[("file", b"1\n")]);
		let keys = sandbox.root().join("keys");
		let key = sandbox.key(&keys, "id", "ed25519", "");
		let signers = AllowedSigners::new(keys.join("signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
		let bad = sandbox.rewritten(&folder, &signed, |stored| stored.replace("signed", "words that nobody signed"));
		let plain = sandbox.signed_commit(&folder, None, "plain");
		let pgp = sandbox.rewritten(&folder, &plain, |stored| {
			let signature = "\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n\n";
			stored.replacen("\n\n", signature, 1)
		});
		let openssh = sandbox.openssh("brewed", "exit 255", None);
		sandbox.runner().use_openssh(Some(openssh.clone())).expect("chosen");
		let worth = || sandbox.signatures_of(&folder, &[&signed, &bad, &pgp]);
		assert_eq!(worth(), [Signature::Verified, Signature::Bad, Signature::Bad]);
		fs::remove_dir_all(&openssh).expect("removed");
		// nothing was checked, and what gpg found has nothing to do with it
		assert_eq!(worth(), [Signature::Unverified, Signature::Unverified, Signature::Bad]);
		let words = smol::block_on(sandbox.open(&folder).signed_by(&signed)).expect("an answer");
		assert_eq!(words.to_string(), "Not verified. Git couldn't check this signature");
	}

	#[test]
	fn signatures_test_good_commit_is_bad_only_where_the_search_path_has_no_ssh_keygen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("path", &[("file", b"1\n")]);
		let keys = sandbox.root().join("keys");
		let key = sandbox.key(&keys, "id", "ed25519", "");
		let signers = AllowedSigners::new(keys.join("signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
		let programs = sandbox.programs(None);
		let runner = sandbox.searching(&programs);
		let worth = || {
			let repository = Repository::new(folder.clone(), Arc::clone(&runner));
			let commits = [signed.clone()];
			let worth = smol::block_on(repository.signatures(&commits)).expect("an answer");
			worth[0].1
		};
		// git says so itself where it can't start the program, and no mac is without it in /usr/bin
		assert_eq!(worth(), Signature::Bad);
		symlink("/usr/bin/ssh-keygen", programs.join("ssh-keygen")).expect("linked");
		assert_eq!(worth(), Signature::Verified);
	}

	#[test]
	fn signatures_test_chosen_openssh_that_lost_one_program_is_judged_by_the_one_that_checks() {
		type Loses<'test> = &'test dyn Fn(&Path);
		let cases: [(&str, Loses, [Signature; 2]); 2] = [
			// the script of the app calls this one gone too, and then nothing was checked
			(
				"an ssh-keygen that can't be run",
				&|openssh| {
					let program = openssh.join("ssh-keygen");
					fs::set_permissions(program, Permissions::from_mode(0o600)).expect("a mode");
				},
				[Signature::Unverified, Signature::Unverified],
			),
			// the program that logs in checks no signature, and the other one is there and did
			(
				"no ssh",
				&|openssh| fs::remove_file(openssh.join("ssh")).expect("removed"),
				[Signature::Verified, Signature::Bad],
			),
		];
		let worth = cases.map(|(lost, loses, expected)| {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("one program", &[("file", b"1\n")]);
			let keys = sandbox.root().join("keys");
			let key = sandbox.key(&keys, "id", "ed25519", "");
			let signers = AllowedSigners::new(keys.join("signers"));
			signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
			sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
			let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
			let bad = sandbox.rewritten(&folder, &signed, |stored| stored.replace("signed", "words that nobody signed"));
			let openssh = sandbox.openssh("brewed", "exit 255", None);
			sandbox.runner().use_openssh(Some(openssh.clone())).expect("chosen");
			let worth = || sandbox.signatures_of(&folder, &[&signed, &bad]);
			assert_eq!(worth(), [Signature::Verified, Signature::Bad], "{lost}");
			loses(&openssh);
			((lost, worth()), (lost, Vec::from(expected)))
		});
		let (worth, expected) = worth.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();
		assert_eq!(worth, expected);
	}

	#[test]
	fn signatures_test_config_of_a_repository_never_says_whose_keys_count_or_which_are_revoked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("planted", &[("file", b"1\n")]);
		let keys = sandbox.root().join("keys");
		let mine = sandbox.key(&keys, "mine", "ed25519", "");
		let foreign = sandbox.key(&keys, "foreign", "ed25519", "");
		let by_me = sandbox.signed_commit(&folder, Some(&mine), "by me");
		let by_them = sandbox.signed_commit(&folder, Some(&foreign), "by somebody else");
		let worth = || sandbox.signatures_of(&folder, &[&by_me, &by_them]);
		// the repository comes with a file that puts the foreign key under my email, with one that revokes my
		// key, and with settings that name the two
		let planted = AllowedSigners::new(folder.join(".git/signers"));
		planted.add("committer@example.invalid", &sandbox.key_text(&foreign)).expect("added");
		fs::copy(&mine, folder.join(".git/revoked")).expect("copied");
		sandbox.set(&folder, "gpg.ssh.allowedSignersFile", ".git/signers");
		sandbox.set(&folder, "gpg.ssh.revocationFile", ".git/revoked");
		// my own config names no file, so no key counts
		assert_eq!(worth(), [Signature::Unverified, Signature::Unverified]);
		// a name that is not whole would be read from the folder of the repository, where the planted file is
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", ".git/signers");
		assert_eq!(worth(), [Signature::Unverified, Signature::Unverified]);
		// my own file names my key, and what the repository says about it being revoked is not heard
		let signers = AllowedSigners::new(keys.join("signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&mine)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		assert_eq!(worth(), [Signature::Verified, Signature::Unverified]);
		// and once i revoke my key, no repository can hide that behind a file of its own that revokes nothing
		sandbox.configured_for_me("gpg.ssh.revocationFile", &mine);
		sandbox.set(&folder, "gpg.ssh.revocationFile", "/dev/null");
		assert_eq!(worth(), [Signature::Bad, Signature::Unverified]);
	}

	#[test]
	fn signatures_test_every_file_that_git_reads_as_my_own_config_says_whose_keys_count_and_which_are_revoked() {
		let sandbox = Sandbox::with_program(Sandbox::READING_EVERY_CONFIG);
		let folder = sandbox.committed("every config", &[("file", b"1\n")]);
		let keys = sandbox.root().join("keys");
		let key = sandbox.key(&keys, "id", "ed25519", "");
		let signers = AllowedSigners::new(keys.join("signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
		let home = sandbox.root().join("home");
		fs::create_dir_all(home.join(".config/git")).expect("a folder");
		let (first, second) = (home.join(".gitconfig"), home.join(".config/git/config"));
		let names = |setting: &str, file: &Path| format!("[gpg \"ssh\"]\n\t{setting} = {}\n", file.display());
		let trusted = names("allowedSignersFile", signers.file());
		let revoked = names("revocationFile", &key);
		// git itself, asked about the commit with the same config, is the judge of what the app answers
		let worth = || (sandbox.signatures_of(&folder, &[&signed]), sandbox.text(&folder, &["log", "-1", "--format=%G?"]));
		// the first file is there and says nothing about signing, and the second names my file of signers
		fs::write(&first, "[init]\n\tdefaultBranch = main\n").expect("written");
		fs::write(&second, &trusted).expect("written");
		assert_eq!(worth(), (vec![Signature::Verified], String::from("G")));
		assert_eq!(smol::block_on(sandbox.signing().allowed_signers()), Ok(Some(signers.clone())));
		// a key that i revoked in the second file gets no tick
		fs::write(&second, format!("{trusted}{revoked}")).expect("written");
		assert_eq!(worth(), (vec![Signature::Bad], String::from("B")));
		// and none where the file of the mac revokes it
		fs::write(&second, &trusted).expect("written");
		fs::write(sandbox.root().join("system"), &revoked).expect("written");
		assert_eq!(worth(), (vec![Signature::Bad], String::from("B")));
		// what my own config says last is what counts, as it is for git
		let nothing = names("revocationFile", Path::new("/dev/null"));
		fs::write(&first, nothing).expect("written");
		assert_eq!(worth(), (vec![Signature::Verified], String::from("G")));
	}

	#[test]
	fn signatures_test_reference_that_puts_another_commit_under_a_hash_lends_it_no_signature() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("replaced", &[("file", b"1\n")]);
		let keys = sandbox.root().join("keys");
		let trusted = sandbox.key(&keys, "trusted", "ed25519", "");
		let stranger = sandbox.key(&keys, "stranger", "ed25519", "");
		let signers = AllowedSigners::new(keys.join("signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&trusted)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let unsigned = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let verified = sandbox.signed_commit(&folder, Some(&trusted), "by a key that is named");
		let unverified = sandbox.signed_commit(&folder, Some(&stranger), "by a key nobody named");
		// the repository comes with references that make git read the commit of my key under the other two hashes
		for replaced in [&unsigned, &unverified] {
			let replace = Invocation::git(Effect::Writes, &folder, &["update-ref"])
				.operand(format!("refs/replace/{replaced}"))
				.and_then(|replace| replace.operand(&verified));
			assert!(sandbox.run(replace.expect("names")).succeeded());
		}
		assert_eq!(
			sandbox.signatures_of(&folder, &[&unsigned, &unverified, &verified]),
			[Signature::Unsigned, Signature::Replaced, Signature::Verified]
		);
	}

	#[test]
	fn signed_by_test_each_answer_of_gpg_has_its_own_words_and_a_name_alone_never_signs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("reasons", &[("file", b"1\n")]);
		let unsigned = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.obedient_gnupg();
		// a key that anybody made, which calls itself what the key of github calls itself
		let key = "0123456789ABCDEF0123456789ABCDEF01234567";
		let valid = format!("VALIDSIG {key} 2026-11-01 1 0 4 0 1 8 00 {key}");
		let telling = |verdict: &str, more: &[&str]| {
			let verdict = format!("{verdict} 89ABCDEF01234567 GitHub <noreply@github.com>");
			let said = [&verdict[..], &valid].into_iter().chain(more.iter().copied());
			let said = said.map(|line| format!("gpg: [GNUPG:] {line}"));
			let lines = [String::from("subject"), String::new()].into_iter();
			let lines = lines.chain(said).collect::<Vec<_>>();
			let lines = lines.iter().map(String::as_str).collect::<Vec<_>>();
			sandbox.telling(&folder, &lines)
		};
		let says = |commit: &str| {
			let signed = smol::block_on(sandbox.open(&folder).signed_by(commit));
			let signed = signed.expect("an answer");
			(signed.signature, signed.to_string())
		};
		let unconfirmed = "Not verified. The signature checks out, but you haven't confirmed whose key this is. It claims to be GitHub <noreply@github.com>";
		let expired = "Not verified. The signature checks out, but it or its key has expired. The key claims to be GitHub <noreply@github.com>";
		let bad = "Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git";
		for (verdict, more, signature, words) in [
			("GOODSIG", &["TRUST_FULLY 0 pgp"][..], Signature::Verified, "Verified, signed by GitHub <noreply@github.com>"),
			("GOODSIG", &["TRUST_UNDEFINED 0 pgp"], Signature::Unverified, unconfirmed),
			("GOODSIG", &["TRUST_NEVER 0 pgp"], Signature::Unverified, unconfirmed),
			("GOODSIG", &[], Signature::Unverified, unconfirmed),
			("EXPKEYSIG", &[], Signature::Expired, expired),
			("EXPSIG", &[], Signature::Expired, expired),
			// trust in a key says nothing once the key or the signature has ended
			("EXPKEYSIG", &["TRUST_ULTIMATE 0 pgp"], Signature::Expired, expired),
			("REVKEYSIG", &[], Signature::Bad, bad),
			("BADSIG", &[], Signature::Bad, bad),
		] {
			let commit = telling(verdict, more);
			assert_eq!(says(&commit), (signature, String::from(words)), "{verdict} {more:?}");
			// where the repository shows other words in its place, none of that is said about them
			let replace = Invocation::git(Effect::Writes, &folder, &["update-ref"])
				.operand(format!("refs/replace/{commit}"))
				.and_then(|replace| replace.operand(&unsigned));
			assert!(sandbox.run(replace.expect("names")).succeeded());
			let replaced = "Not verified. A replace ref shows another commit here, not the one that was signed";
			let expected = match signature {
				Signature::Bad => (Signature::Bad, String::from(bad)),
				_ => (Signature::Replaced, String::from(replaced)),
			};
			assert_eq!(says(&commit), expected, "{verdict} {more:?}");
		}
		// none of them is one that git could not check, so nothing is checked again
		assert_eq!(sandbox.logged(&sandbox.root().join("gpgv").to_string_lossy()), 0);
	}

	#[test]
	fn signatures_test_words_that_name_no_commit_get_no_answer_and_none_is_ever_an_option() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		let folder = sandbox.committed("words", &[("file", b"1\n")]);
		sandbox.git(&folder, &["tag", "--annotate", "--message=words", "v1"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// no commit asks about none, where git would answer for what is checked out
		for folder in [&empty, &folder] {
			assert_eq!(smol::block_on(sandbox.open(folder).signatures(&[])), Ok(Vec::new()));
		}
		for word in [
			"--all",
			"--batch-all-objects",
			"",
			"-n1",
			"abc def",
			"abc\n--all",
			"abc..def",
			"^abc",
			// a hash that names nothing, and names for what is no commit
			"0123456789abcdef0123456789abcdef01234567",
			"HEAD^{tree}",
			"HEAD:file",
			"v1",
		] {
			let words = [commit.clone(), String::from(word)];
			assert_eq!(smol::block_on(sandbox.open(&folder).signatures(&words)), Err(GitError::NoSuchCommit), "{word:?}");
		}
		assert_eq!(sandbox.logged("git log"), 0, "what is no commit reached the check");
		// a short hash or a name for a commit is answered under the whole hash, which is all the check is given
		let named = [String::from(&commit[..12]), String::from("HEAD")];
		assert_eq!(
			smol::block_on(sandbox.open(&folder).signatures(&named)),
			Ok(vec![(commit.clone(), Signature::Unsigned), (commit, Signature::Unsigned)])
		);
	}

	#[test]
	fn signatures_test_git_that_gives_up_on_a_list_ends_in_an_answer_or_an_error_and_never_in_a_loop() {
		let object = "gpgsig x\n\nm\n";
		// a git that knows one signed commit and checks its signature in the way it is told here
		let git = |check: &str| {
			let script = format!(
				"case \"$1\" in\nconfig) [ \"$2\" = --list ] || exit 1;;\ncat-file) printf 'abc123 commit {}\\n{}\\n';;\nlog) {check};;\nesac",
				object.len(),
				object.replace('\n', "\\n")
			);
			Sandbox::with_program(&script)
		};
		let asked = |sandbox: &Sandbox| {
			let repository = sandbox.open(sandbox.root());
			smol::block_on(repository.signatures(&[String::from("abc123")]))
		};
		for (check, expected) in [
			// git gives up at the one commit, which is then all that is known about its signature
			("exit 128", Some(Signature::Unverified)),
			// git lists everything and fails all the same, or lists more than it was asked for
			("printf 'abc123\\000G\\000\\000\\n'; exit 1", None),
			("printf 'abc123\\000G\\000\\000\\nabc123\\000G\\000\\000\\nabc123\\000G\\000\\000\\n'; exit 1", None),
			("kill -9 $$", None),
			("printf 'abc123\\000G\\000\\000\\n'", Some(Signature::Verified)),
		] {
			let answer = asked(&git(check));
			match expected {
				Some(signature) => {
					assert_eq!(answer, Ok(vec![(String::from("abc123"), signature)]), "{check}");
				}
				None => assert!(matches!(answer, Err(GitError::Refused(_))), "{check}: {answer:?}"),
			}
		}
		// and a check whose end could not be written into the activity log counts for nothing
		let sandbox = git("cd \"$(dirname \"$0\")\" && rm -f log/* && chmod 500 log && printf 'abc123\\000G\\000\\000\\n'");
		let answer = asked(&sandbox);
		fs::set_permissions(sandbox.root().join("log"), Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert!(matches!(answer, Err(GitError::Unlogged(_))), "{answer:?}");
	}

	#[test]
	fn signatures_test_program_that_the_repository_names_for_the_check_is_asked_about_and_not_run() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("names a program", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
		let ran = sandbox.root().join("ran");
		let planted = sandbox.root().join("planted check");
		fs::write(&planted, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).expect("written");
		Sandbox::make_executable(&planted);
		sandbox.set(&folder, "gpg.ssh.program", &planted);
		sandbox.set(&folder, "gpg.ssh.allowedSignersFile", "/dev/null");
		let answer = smol::block_on(sandbox.open(&folder).signatures(&[signed]));
		assert!(matches!(answer, Err(GitError::NamesPrograms(_))), "{answer:?}");
		assert!(!ran.exists(), "the program ran before anybody was asked");
	}

	#[test]
	fn signed_by_test_person_and_key_are_the_ones_of_the_commit_and_words_say_why_there_is_no_tick() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signed by", &[("file", b"1\n")]);
		let unsigned = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let keys = sandbox.root().join("keys");
		let mine = sandbox.key(&keys, "mine", "ed25519", "");
		let other = sandbox.key(&keys, "other", "ed25519", "");
		let by_me = sandbox.signed_commit(&folder, Some(&mine), "mine");
		let by_other = sandbox.signed_commit(&folder, Some(&other), "other");
		let changed = sandbox.rewritten(&folder, &by_me, |stored| stored.replace("mine", "ours"));
		let of_no_kind = sandbox.rewritten(&folder, &by_me, |stored| stored.replace("SSH SIGNATURE", "ODD SIGNATURE"));
		// as gpg answers about a key that it does not have
		let by_gpg = sandbox.rewritten(&folder, &by_me, |stored| stored.replace("SSH SIGNATURE", "PGP SIGNATURE"));
		let gpg = sandbox.root().join("gpg");
		let answer = "#!/bin/sh\ncat > /dev/null\necho '[GNUPG:] ERRSIG B5690EEEBB952194 1 8 00 1700000000 9 -'\necho '[GNUPG:] NO_PUBKEY B5690EEEBB952194'\nexit 2\n";
		fs::write(&gpg, answer).expect("written");
		Sandbox::make_executable(&gpg);
		sandbox.configured_for_me("gpg.program", &gpg);
		let signers = AllowedSigners::new(sandbox.root().join("signers"));
		signers.add("me@example.invalid", &sandbox.key_text(&mine)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let listed = sandbox.keys_in(&keys);
		let says = |commit: &str| {
			let signed = smol::block_on(sandbox.open(&folder).signed_by(commit));
			let signed = signed.expect("an answer");
			(signed.to_string(), signed.key)
		};
		let words = |words: &str, key: &str| (String::from(words), String::from(key));
		assert_eq!(says(&by_me), words("Verified, signed by me@example.invalid", &listed[0].fingerprint));
		// a check starts a program for each signature, so one is enough
		assert_eq!(sandbox.logged("git log"), 1);
		// nothing is known about a key that is not there, least of all that it is not trusted
		assert_eq!(
			says(&by_gpg),
			words(
				"Not verified. The key that signed this isn't on this Mac, or GPG can't check this kind of signature",
				"B5690EEEBB952194"
			)
		);
		assert_eq!(
			says(&by_other),
			words(
				"Not verified. This key isn't in your allowed signers, or isn't allowed for this commit's date",
				&listed[1].fingerprint
			)
		);
		assert_eq!(
			says(&changed).0,
			"Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git"
		);
		assert_eq!(says(&of_no_kind), words("Not verified. Git couldn't check this signature", ""));
		assert_eq!(says(&unsigned), words("Not signed", ""));
	}

	#[test]
	fn pasted_key_test_public_key_of_somebody_else_is_taken_and_a_private_one_reaches_no_command() {
		let sandbox = Sandbox::new();
		let public = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "a friend");
		let line = fs::read_to_string(&public).expect("a key");
		let signing = sandbox.signing();
		let pasted = |text: &str| smol::block_on(signing.pasted_key(text));
		let key = pasted(&format!("\n  {line}\n")).expect("a key");
		assert_eq!(key.to_string(), line.trim_end());
		// as a line, as it stands in the file, and with the line feeds gone, as a field of one line leaves it
		let private = fs::read_to_string(public.with_extension("")).expect("the private half");
		let runs = sandbox.entries().len();
		for secret in [
			private.clone(),
			private.replace('\n', " "),
			private.replace('\n', ""),
			format!("{line}{private}"),
			String::new(),
			String::from("ssh-ed25519"),
			format!("{line}\n{line}"),
		] {
			assert_eq!(pasted(&secret), Err(GitError::NotAPublicKey));
		}
		assert_eq!(sandbox.entries().len(), runs);
		// bytes that only look like a key are for openssh to refuse
		assert_eq!(pasted("ssh-ed25519 AAAAnonsense friend"), Err(GitError::NotAPublicKey));
	}

	#[test]
	fn switch_test_commits_and_tags_are_switched_one_by_one_and_undo_brings_the_old_value_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("switched", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let signing = sandbox.signing();
		let write = |setup: Setup| smol::block_on(signing.set_up(&setup)).expect("written");
		let signers = sandbox.root().join("signers");
		write(smol::block_on(signing.setup(&key, &signers)).expect("a setup"));
		let committer = || smol::block_on(signing.committer()).expect("a committer");
		let switches = || {
			let committer = committer();
			[Setting::SignCommits, Setting::SignTags].map(|switch| committer.is_on(switch))
		};
		assert_eq!(switches(), [true, true]);
		let off = smol::block_on(signing.switch(Switch::Commits, false)).expect("a setup");
		assert_eq!(off.changes().count(), 1);
		write(off);
		assert_eq!(switches(), [false, true]);
		sandbox.commit(&folder, "file", "2\n");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Unsigned]);
		assert_eq!(signing.undoable().title, "Stop signing commits");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Stop signing commits"))));
		assert_eq!(switches(), [true, true]);
		assert_eq!(signing.undoable().title, "Set up signing");
	}

	#[test]
	fn parse_test_answers_about_signatures_that_git_never_gives_are_refused_and_none_panics() {
		let signed = SignedBy {
			signature: Signature::Verified,
			person: String::from("me@example.invalid"),
			key: String::from("a key"),
		};
		assert_eq!(Signature::parse(b"abc123\0G\0me@example.invalid\0a key"), Some((String::from("abc123"), signed)));
		let worth = |letter: &str| {
			let parsed = Signature::parse(format!("abc123\0{letter}\0\0").as_bytes());
			parsed.map(|(_, signed)| signed.signature)
		};
		for (letter, signature) in [
			("G", Signature::Verified),
			("U", Signature::Unverified),
			("X", Signature::Expired),
			("Y", Signature::Expired),
			("E", Signature::KeyMissing),
			("B", Signature::Bad),
			("R", Signature::Bad),
			("N", Signature::Unsigned),
		] {
			assert_eq!(worth(letter), Some(signature), "{letter}");
		}
		// a letter that git does not have must never count as a good signature, or as none
		for wrong in ["", "g", "GG", "G ", "?", "Good", "Z"] {
			assert_eq!(worth(wrong), None, "{wrong:?}");
		}
		for wrong in
			[&b"abc123 G\0\0"[..], b"G\0\0", b"\0G\0\0", b"HEAD\0G\0\0", b"abc123\0G", b"abc123\0G\0", b"abc123\0G\0\0\0"]
		{
			assert_eq!(Signature::parse(wrong), None);
		}
		let mut random = Random(31);
		for _ in 0..5000 {
			let length = random.next() as usize % 40;
			Signature::parse(&random.bytes(b"abc123\0\0\0GNB\n ", length));
		}
	}

	#[test]
	fn listed_test_fingerprint_belongs_to_the_commit_above_it_and_no_bytes_panic() {
		let listed = |listed: &str| {
			let listed = Signature::listed(listed.as_bytes())?.into_iter();
			let listed = listed
				.map(|(commit, signed, fingerprint)| format!("{commit} {:?} {} {fingerprint}", signed.signature, signed.key));
			Some(listed.collect::<Vec<_>>())
		};
		// as git writes it: a line for each commit and one for its fingerprint, which is empty where git has none
		assert_eq!(
			listed("abc123\0E\0\0short\n\ndef456\0U\0me\0short\nWHOLE\nabc123\0N\0\0\n\n"),
			Some(vec![
				String::from("abc123 KeyMissing short "),
				String::from("def456 Unverified short WHOLE"),
				String::from("abc123 Unsigned  "),
			])
		);
		for (answer, expected) in [
			("", Some(vec![])),
			("\n\n", Some(vec![])),
			// a git that names no fingerprint at all
			("abc123\0G\0\0\ndef456\0G\0\0\n", Some(vec!["abc123 Verified  ", "def456 Verified  "])),
			("abc123\0Y\0\0\nWHOLE", Some(vec!["abc123 Expired  WHOLE"])),
			// a fingerprint of no commit, and lines for commits that git never writes
			("WHOLE\n", None),
			("WHOLE\nabc123\0G\0\0\n", None),
			("abc123\0G\0\0\0WHOLE\n", None),
			("abc123\0G\0\0\nWHOLE\0\n", None),
			("abc123\0Z\0\0\nWHOLE\n", None),
			("abc123\0G\0\0\nHEAD\0G\0\0\n", None),
		] {
			let expected = expected.map(|lines| lines.into_iter().map(String::from).collect::<Vec<_>>());
			assert_eq!(listed(answer), expected, "{answer:?}");
		}
		let mut random = Random(37);
		for _ in 0..5000 {
			let length = random.next() as usize % 60;
			let answer = random.bytes(b"abc123\0\0\0\0GUN\n\n F", length);
			// every line with fields is a commit or the whole answer is none, and no other line is ever one
			let lines = answer.split(|byte| *byte == b'\n');
			let commits = lines.filter(|line| line.contains(&0)).count();
			let listed = Signature::listed(&answer);
			assert!(listed.is_none_or(|listed| listed.len() == commits));
		}
	}

	#[test]
	fn stored_test_only_what_a_commit_says_about_itself_counts_and_no_stored_bytes_panic() {
		let object =
			|hash: &str, kind: &str, content: &str| format!("{hash} {kind} {}\n{content}\n", content.len()).into_bytes();
		let signed = "tree abc\nauthor A <a@b> 1 +0000\ngpgsig -----BEGIN SSH SIGNATURE-----\n AAAA\n -----END SSH SIGNATURE-----\n\nsubject\n";
		let long = "tree abc\ngpgsig-sha256 -----BEGIN SSH SIGNATURE-----\n AAAA\n\nsubject\n";
		// a message that holds the title of another object and words that look like a signature
		let talks = "tree abc\nauthor A <a@b> 1 +0000\n\nsubject\n\ngpgsig fake\nfff999 commit 3\ngpgsig x\n";
		// a line that continues another one, and a name that only starts the same way
		let near = "tree abc\nmergetag object def\n gpgsig inside a tag\ngpgsignature x\ngpgsig\n\nsubject\n";
		let stored = [
			object("aaa111", "commit", signed),
			object("bbb222", "commit", talks),
			object("ccc333", "commit", long),
			object("ddd444", "commit", near),
			object("eee555", "commit", ""),
		]
		.concat();
		let worth = [
			("aaa111", Signature::Unverified),
			("bbb222", Signature::Unsigned),
			("ccc333", Signature::Unverified),
			("ddd444", Signature::Unsigned),
			("eee555", Signature::Unsigned),
		];
		assert_eq!(Signature::stored(&stored), Some(worth.map(|(hash, worth)| (String::from(hash), worth)).to_vec()));
		assert_eq!(Signature::stored(b""), Some(Vec::new()));
		for wrong in [
			b"aaa111 missing\n".to_vec(),
			b"aaa111 commit 5\nabc\n".to_vec(),
			b"aaa111 commit -1\n\n".to_vec(),
			b"aaa111 commit 3\nabcd".to_vec(),
			b"aaa111 commit 99999999999999999999\nabc\n".to_vec(),
			b"aaa111 commit 3 4\nabc\n".to_vec(),
			// what is no commit has no signature to ask about, and a name is no hash
			object("aaa111", "tree", "abc"),
			object("aaa111", "tag", signed),
			object("HEAD", "commit", signed),
		] {
			assert_eq!(Signature::stored(&wrong), None, "{}", String::from_utf8_lossy(&wrong));
		}
		let mut random = Random(37);
		for _ in 0..5000 {
			let length = random.next() as usize % 60;
			Signature::stored(&random.bytes(b"abc commit 0123\ngpgsig \n\n", length));
		}
	}

	#[test]
	fn undo_test_setup_in_the_second_config_file_is_never_called_undone_while_it_is_still_there() {
		let sandbox = Sandbox::with_program(Sandbox::READING_EVERY_CONFIG);
		let home = sandbox.root().join("home");
		fs::create_dir_all(home.join(".config/git")).expect("a folder");
		let second = home.join(".config/git/config");
		fs::write(&second, "[init]\n\tdefaultBranch = main\n").expect("written");
		let signing = sandbox.signing();
		let (key, signers) = (Path::new("/keys/id.pub"), Path::new("/keys/signers"));
		let setup = smol::block_on(signing.setup(key, signers)).expect("a setup");
		let done = smol::block_on(signing.set_up(&setup));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		let holds_the_key = || {
			let config = fs::read_to_string(&second).expect("readable");
			config.contains("/keys/id.pub")
		};
		assert!(holds_the_key(), "git wrote into the only file there is");
		// something makes the first file, which is the one that git asks and writes from now on
		fs::write(home.join(".gitconfig"), "[core]\n\tpager = cat\n").expect("written");
		let undone = smol::block_on(signing.undo(None));
		assert!(undone.is_err() || !holds_the_key(), "{undone:?}, and git still signs with the key");
		// what can't be undone does not stand in the way of what was done before it
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn undo_test_config_that_is_mine_for_the_repository_around_the_app_alone_has_no_say_in_my_own_settings() {
		// my home can be a repository, as for dotfiles, with the folder of the app inside it, and my own config
		// can hold a condition that only this one repository meets
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		sandbox.git(sandbox.root(), &["init", "--quiet"]);
		let home = sandbox.root().join("home");
		fs::create_dir_all(&home).expect("a folder");
		let mine = sandbox.root().join("mine");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &mine);
		let condition = format!("[includeIf \"gitdir:{}/.git\"]\n\tpath = at-home\n", sandbox.root().display());
		let config = fs::read_to_string(home.join(".gitconfig")).expect("readable");
		fs::write(home.join(".gitconfig"), format!("{config}{condition}")).expect("written");
		let at_home = "[user]\n\tsigningKey = /home/key\n[gpg \"ssh\"]\n\tallowedSignersFile = /home/signers\n";
		fs::write(home.join("at-home"), at_home).expect("written");
		assert_eq!(
			sandbox.text(sandbox.root(), &["config", "--get", "gpg.ssh.allowedSignersFile"]),
			"/home/signers",
			"the repository around the app meets the condition"
		);
		let signers = smol::block_on(signing.allowed_signers()).expect("an answer");
		assert_eq!(signers, Some(AllowedSigners::new(mine.clone())));
		let start = sandbox.settings_in(sandbox.root(), "--global");
		let setup = smol::block_on(signing.setup(Path::new("/keys/id.pub"), &mine));
		let done = smol::block_on(signing.set_up(&setup.expect("a setup")));
		assert!(matches!(done, Ok(Done::Configured(_))), "{done:?}");
		assert_eq!(smol::block_on(signing.undo(None)), Ok(Done::Undone(String::from("Set up signing"))));
		assert_eq!(sandbox.settings_in(sandbox.root(), "--global"), start);
	}

	#[test]
	fn undo_test_removed_signer_comes_back_where_it_stood_between_the_lines_of_others() {
		let sandbox = Sandbox::new();
		let key = KeyText::SAMPLE;
		let start = format!("# work\nfirst@example.invalid {key}\n# private\nsecond@example.invalid {key}\n");
		let (signers, listed) = AllowedSigners::sample(&sandbox, &start);
		let done = smol::block_on(sandbox.signing().remove_signer(&signers, &listed[0]));
		assert!(matches!(done, Ok(Done::Deleted(_))), "{done:?}");
		let undone = smol::block_on(sandbox.signing().undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(signers.content(), start);
	}

	#[test]
	fn parse_test_quoted_option_with_a_word_like_the_bytes_of_a_key_is_never_shown_as_the_key() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("quoted", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "mine");
		let text = sandbox.key_text(&key);
		let (signers, listed) =
			AllowedSigners::sample(&sandbox, &format!("committer@example.invalid namespaces=\"git,x AAAA y\" {text}\n"));
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
		// openssh reads the line and trusts the key at its end
		assert_eq!(sandbox.signatures_of(&folder, &[&signed]), [Signature::Verified]);
		let shown = listed.into_iter().map(|signer| signer.key);
		assert_eq!(shown.collect::<Vec<_>>(), [text]);
	}

	#[test]
	fn signatures_test_output_encoding_that_a_repository_sets_never_takes_the_ticks_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("encoding", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let signers = AllowedSigners::new(sandbox.root().join("signers"));
		signers.add("committer@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let signed = sandbox.signed_commit(&folder, Some(&key), "signed");
		sandbox.set(&folder, "i18n.logOutputEncoding", "UTF-16");
		assert_eq!(
			smol::block_on(sandbox.open(&folder).signatures(slice::from_ref(&signed))),
			Ok(vec![(signed, Signature::Verified)])
		);
	}

	#[test]
	fn pasted_key_test_private_half_behind_the_public_one_on_one_line_is_no_comment_of_it() {
		let sandbox = Sandbox::new();
		let public = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "a friend");
		let line = fs::read_to_string(&public).expect("a key");
		let private = fs::read_to_string(public.with_extension("")).expect("the private half");
		// both files in one paste, as a field of one line leaves it, would end up in the list of signers
		let both = format!("{line}{private}").replace('\n', " ");
		let pasted = smol::block_on(sandbox.signing().pasted_key(&both));
		assert_eq!(pasted, Err(GitError::NotAPublicKey));
	}

	#[test]
	fn undo_test_change_that_was_cut_short_before_it_wrote_is_no_word_about_another_one() {
		let sandbox = Sandbox::new();
		let signing = sandbox.signing();
		let setup = smol::block_on(signing.signers_setup(Path::new("/keys/signers")));
		smol::block_on(signing.set_up(&setup.expect("a setup"))).expect("written");
		let written = sandbox.settings_of_mine();
		let before = smol::block_on(signing.settings(&Setting::OF_SIGNING)).expect("read");
		let journal = Journal::new(&sandbox.root().join("support"));
		let cut_short = journal.begin(Kind::Configured, String::new(), State::Settings(before)).expect("written");
		assert_eq!(smol::block_on(signing.undo(Some(cut_short.id))), Ok(Done::NothingToUndo));
		// the change before it stays until its own button is pressed, which has its name now
		assert_eq!(sandbox.settings_of_mine(), written);
		assert_eq!(signing.undoable().title, "Set the allowed signers file");
	}

	#[test]
	fn undo_test_number_of_an_older_change_takes_back_neither_it_nor_the_newest_one() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let signing = sandbox.signing();
		let write = |setup: Setup| smol::block_on(signing.set_up(&setup)).expect("written");
		write(smol::block_on(signing.setup(&key, &sandbox.root().join("list"))).expect("a setup"));
		let older = signing.undoable().entries[0];
		let chosen = sandbox.settings_of_mine();
		write(smol::block_on(signing.switch(Switch::Tags, false)).expect("a setup"));
		let [newest, _] = signing.undoable().entries[..] else {
			panic!("two changes to undo");
		};
		let switched = sandbox.settings_of_mine();
		let undo = |id: u64| smol::block_on(signing.undo(Some(id)));
		assert_eq!(undo(older), Err(GitError::NotTheLastAction));
		assert_eq!(sandbox.settings_of_mine(), switched);
		assert_eq!(undo(newest), Ok(Done::Undone(String::from("Stop signing tags"))));
		assert_eq!(undo(newest), Err(GitError::NotTheLastAction));
		assert_eq!(sandbox.settings_of_mine(), chosen);
	}

	#[test]
	fn signed_by_test_commit_that_another_one_replaces_is_not_verified_whatever_the_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("replaced", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let signers = AllowedSigners::new(sandbox.root().join("signers"));
		signers.add("me@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let signed = sandbox.signed_commit(&folder, Some(&key), "what i signed");
		let other = sandbox.signed_commit(&folder, Some(&key), "signed as well");
		let planted = sandbox.rewritten(&folder, &signed, |stored| stored.replace("signed", "said"));
		// git takes the last part of the name for the hash, in letters of either case
		let named = format!(".git/refs/replace/deeper/{}", signed.to_uppercase());
		let named = folder.join(named);
		fs::create_dir_all(named.parent().expect("a folder")).expect("made");
		fs::write(&named, format!("{planted}\n")).expect("written");
		let shown = smol::block_on(sandbox.open(&folder).history(0, 2)).expect("a history");
		assert_eq!(shown[1].subject, "what i said");
		assert_eq!(sandbox.signatures_of(&folder, &[&signed, &other]), [Signature::Replaced, Signature::Verified]);
		let words = smol::block_on(sandbox.open(&folder).signed_by(&signed)).expect("an answer");
		assert_eq!(words.to_string(), "Not verified. A replace ref shows another commit here, not the one that was signed");
	}

	/// answers about keys of a kind that no openssh has yet, with the sizes that it is going to have
	const LONG_KEYGEN: &str = r#"case "$*" in
*sign*) for file; do :; done; { echo '-----BEGIN SSH SIGNATURE-----'; head -c 4700 /dev/zero | tr '\0' B | fold -w 70; echo; echo '-----END SSH SIGNATURE-----'; } > "$file.sig";;
*find-principals*) echo me@example.invalid;;
*verify*) cat > /dev/null; echo 'Good "git" signature for me@example.invalid with SSH-MLDSA87-P384 key SHA256:long';;
*-l*) while read -r kind blob number; do [ ${#blob} -gt 3500 ] && echo "2592 SHA256:long $number (SSH-MLDSA87-P384)"; done; true;;
esac"#;

	#[test]
	fn public_keys_test_key_of_2700_bytes_and_a_signature_of_4700_go_whole_through_everything() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("long", &[("file", b"1\n")]);
		let keys = sandbox.root().join("home/.ssh");
		fs::create_dir_all(&keys).expect("a folder");
		// base64 makes four letters of three bytes
		let text = format!("ssh-mldsa87-p384 AAAA{} me@example.invalid", "x".repeat(3596));
		let key = keys.join("id_long.pub");
		fs::write(&key, format!("{text}\n")).expect("written");
		let ssh = "echo ssh-ed25519; echo ssh-mldsa87-p384";
		let openssh = sandbox.openssh("future", ssh, Some(LONG_KEYGEN));
		let runner = sandbox.logging_in_with(&openssh);
		let signing = sandbox.signing_through(Arc::clone(&runner));
		let kinds = smol::block_on(signing.key_types()).expect("kinds");
		assert_eq!(kinds, ["ssh-ed25519", "ssh-mldsa87-p384"]);
		let listed = smol::block_on(signing.public_keys(&keys)).expect("keys");
		assert_eq!(listed.len(), 1);
		// this is what the button copies
		assert_eq!(listed[0].text.to_string(), text);
		assert_eq!(listed[0].fingerprint, "SHA256:long");
		assert!(sandbox.log_holds(text.split(' ').nth(1).expect("a key").as_bytes()));
		let pasted = smol::block_on(signing.pasted_key(&text)).expect("a key");
		let signers = AllowedSigners::new(sandbox.root().join("signers"));
		let others = (0..1000).map(|number| format!("p{number}@example.invalid {text}\n"));
		fs::write(signers.file(), others.collect::<String>()).expect("written");
		let start = fs::read(signers.file()).expect("readable");
		signers.add("me@example.invalid", &pasted).expect("added");
		let with_me = fs::read(signers.file()).expect("readable");
		let line = format!("me@example.invalid namespaces=\"git\" {text}\n");
		assert_eq!(with_me, [&start[..], line.as_bytes()].concat());
		let list = signers.list().expect("a list");
		assert_eq!(list.len(), 1001);
		assert!(list[1000].vouches_for("me@example.invalid", &pasted));
		smol::block_on(signing.remove_signer(&signers, &list[1000])).expect("removed");
		assert_eq!(fs::read(signers.file()).expect("readable"), start);
		smol::block_on(signing.undo(None)).expect("undone");
		assert_eq!(fs::read(signers.file()).expect("readable"), with_me);
		let setup = smol::block_on(signing.setup(&key, signers.file())).expect("a setup");
		smol::block_on(signing.set_up(&setup)).expect("written");
		let repository = smol::block_on(Repository::open(&folder, runner, &[])).expect("opens");
		fs::write(folder.join("file"), "2\n").expect("written");
		smol::block_on(repository.apply(Action::StageAll)).expect("staged");
		let commit = Action::Commit(String::from("long\n"), crate::git::SignOff::No, crate::git::Hooks::Run);
		smol::block_on(repository.apply(commit)).expect("signed");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let stored = sandbox.text(&folder, &["cat-file", "commit", "HEAD"]);
		assert_eq!(stored.matches('B').count() - "BEGIN".matches('B').count(), 4700);
		let signed = smol::block_on(repository.signed_by(&commit)).expect("an answer");
		assert_eq!(signed.signature, Signature::Verified);
		assert_eq!(signed.key, "SHA256:long");
	}

	#[test]
	fn signatures_test_real_key_against_quantum_computers_signs_and_only_my_own_list_gives_the_tick() {
		let sandbox = Sandbox::new();
		let kind = "ssh-mldsa44-ed25519";
		let kinds = smol::block_on(sandbox.signing().key_types()).expect("kinds");
		if !kinds.iter().any(|found| found == kind) {
			eprintln!("skipped, because the installed OpenSSH can't make a key of the kind {kind}");
			return;
		}
		let folder = sandbox.committed("quantum", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "id", kind, "");
		let text = sandbox.key_text(&key);
		let commit = sandbox.signed_commit(&folder, Some(&key), "signed");
		// the address of github and the list of the repository change nothing about it
		sandbox.set(&folder, "remote.origin.url", "https://github.com/me/repository.git");
		let planted = AllowedSigners::new(folder.join("signers"));
		planted.add("me@example.invalid", &text).expect("added");
		sandbox.set(&folder, "gpg.ssh.allowedSignersFile", planted.file());
		assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Unverified]);
		let mine = AllowedSigners::new(sandbox.root().join("signers"));
		mine.add("me@example.invalid", &text).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", mine.file());
		sandbox.empty_the_log();
		assert_eq!(sandbox.signatures_of(&folder, &[&commit]), [Signature::Verified]);
		// nothing but git on this mac was asked
		let programs = sandbox.entries().into_iter().map(|entry| entry.command);
		assert!(programs.into_iter().all(|command| !command.starts_with("gh") && !command.starts_with("curl")));
	}
}
