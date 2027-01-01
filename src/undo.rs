use {
	crate::{
		command::Redacted,
		git::{HostName, HostUse, IndexEntry, PatternFile, Setting, StagedPath, Stop},
		settings::UndoKept,
		vcs::Field,
	},
	rustix::fs::{OFlags, fsync},
	serde::{Deserialize, Serialize},
	std::{
		cmp::Reverse,
		collections::{BTreeMap, BTreeSet},
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError},
		hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
		io::{self, ErrorKind, Write},
		iter,
		os::unix::{
			ffi::OsStrExt,
			fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
		},
		path::{Component, Path, PathBuf},
		time::{Duration, SystemTime, UNIX_EPOCH},
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalError {
	Write(ErrorKind),
	Read(ErrorKind),
	/// an entry is on disk that the app can't read or that says something no entry of the app says
	Damaged,
	/// where the undo information belongs, the repository has a link to somewhere else
	Linked,
}

impl Display for JournalError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Write(kind) => write!(formatter, "Couldn't write the undo history: {kind}"),
			Self::Read(kind) => write!(formatter, "Couldn't read the undo history: {kind}"),
			Self::Damaged => formatter.write_str("An undo entry is damaged and can't be read"),
			Self::Linked => {
				formatter.write_str("There's a symlink where Gooey keeps its undo history, so Gooey won't write there")
			}
		}
	}
}

impl std::error::Error for JournalError {}

/// a local branch as an action finds it or leaves it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchState {
	/// the name in full, as in `refs/heads/main`
	pub name: Vec<u8>,
	/// missing when there is no branch of this name
	pub commit: Option<String>,
	/// what the repository's own config says about the branch, such as the branch it follows
	pub settings: Vec<SectionSetting>,
}

/// a setting that belongs to a remote, or that says which remote a branch uses, by its name in full, as git lists
/// it, such as `remote.origin.url`
pub type RemoteSetting = OwnSetting<Vec<u8>>;

/// a setting of one section, such as `branch.main`, by the last part of its name
pub type SectionSetting = OwnSetting<String>;

/// one setting of the repository's own config
/// older versions wrote one of a section down as a list of its name and its value, which is read as well
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OwnSetting<Name> {
	pub name: Name,
	/// the value in full, also where it holds a password or a token, because an undo writes it back
	pub value: Vec<u8>,
	/// a number that builds before 2026-12-28 wrote here where the value held a password or a token, of which they
	/// left only the mark of the activity log in the value
	/// no build sets it since, and an entry that has one holds a mark where an undo needs the value
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret: Option<u64>,
}

impl<Name: AsRef<[u8]>> OwnSetting<Name> {
	/// a setting as the undo journal keeps it, which is as it stands in the config
	pub fn recorded(name: Name, value: &[u8]) -> Self {
		Self { name, value: value.to_vec(), secret: None }
	}

	/// the value, and the number that a build before 2026-12-28 wrote beside a mark in its place
	fn marked_mut(&mut self) -> (&mut Vec<u8>, &mut Option<u64>) {
		(&mut self.value, &mut self.secret)
	}

	/// the value as a window may show it, with the mark of the activity log in place of a password or a token,
	/// which the journal keeps and nobody needs to read
	pub fn shown(&self) -> Redacted {
		let name = self.name.as_ref();
		// the description of a branch is prose, in which words like `token: refresh it` hide nothing
		if name == b"description" {
			return Redacted { bytes: self.value.clone(), removed: false };
		}
		let shown = Redacted::from_arguments(&self.value);
		// the last part of a name can say that the value is a secret, which shows in the form of git's own list
		// the part before it is the name of a remote or of a branch, and says nothing about the value
		let key = name.rsplit(|byte| *byte == b'.').next().unwrap_or(name);
		let listed = [b"\0", key, b"\n", &self.value[..], b"\0"].concat();
		match shown.removed || !Redacted::from_bytes(&listed).removed {
			true => shown,
			false => Redacted { bytes: Redacted::MARKER.to_vec(), removed: true },
		}
	}
}

impl SectionSetting {
	/// whether git calls the name one, because it is given to git as it is
	fn is_sound(&self) -> bool {
		let mut name = self.name.bytes();
		!self.name.is_empty() && name.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') && !self.value.contains(&0)
	}
}

impl RemoteSetting {
	/// what a branch says about the remote that it uses, as the last part of the name of a setting
	const OF_A_BRANCH: [&'static [u8]; 3] = [b".remote", b".pushremote", b".merge"];
	/// the remote that a push goes to where a branch names none
	const PUSH_DEFAULT: &'static [u8] = b"remote.pushdefault";

	/// the last part of the name of a setting of this remote, and nothing for a setting of anything else
	pub fn key_of<'name>(name: &'name [u8], remote: &[u8]) -> Option<&'name [u8]> {
		let key = name.strip_prefix(b"remote.")?.strip_prefix(remote)?.strip_prefix(b".")?;
		// the last part of a name has no dot, so a remote named `a` never takes the settings of one named `a.b`
		(!key.contains(&b'.')).then_some(key)
	}

	/// the branch that a setting, by its name, says something about
	pub fn branch_of(name: &[u8]) -> Option<&[u8]> {
		let parts = Field::split_setting(name.strip_prefix(b"branch.")?);
		parts.map(|(branch, _)| branch)
	}

	/// whether a setting, by its name, is one of these remotes themselves, which is all that an edit can change
	pub fn is_of(name: &[u8], remotes: &[Vec<u8>]) -> bool {
		let mut remotes = remotes.iter();
		remotes.any(|remote| Self::key_of(name, remote).is_some())
	}

	/// whether a setting, by its name, is one that adding, renaming or removing these remotes can change
	pub fn is_about(name: &[u8], remotes: &[Vec<u8>]) -> bool {
		let of_a_branch = name.strip_prefix(b"branch.").is_some_and(|rest| {
			let mut lasts = Self::OF_A_BRANCH.iter();
			lasts.any(|last| rest.ends_with(last))
		});
		name == Self::PUSH_DEFAULT || of_a_branch || Self::is_of(name, remotes)
	}
}

/// a remote branch as an action finds it or leaves it
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RemoteReference {
	/// the name in full, as in `refs/remotes/origin/main`
	pub name: Vec<u8>,
	pub commit: String,
	/// the remote branch that this one only points at, as `origin/HEAD` does, and nothing for one of its own
	pub points_at: Vec<u8>,
}

impl RemoteReference {
	/// whether a name in full is that of a remote branch of one of these remotes
	pub fn is_under(name: &[u8], remotes: &[impl AsRef<[u8]>]) -> bool {
		let rest = name.strip_prefix(b"refs/remotes/");
		rest.is_some_and(|rest| {
			let mut remotes = remotes.iter();
			remotes.any(|remote| {
				let branch = rest.strip_prefix(remote.as_ref());
				branch.is_some_and(|branch| branch.starts_with(b"/"))
			})
		})
	}
}

/// a file of the working copy together with a name for the bytes it holds on disk
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileCopy {
	pub path: Vec<u8>,
	/// the hash git would give the bytes as they are, which no filter of the repository has touched
	pub bytes: String,
	/// what the file may do, and nothing in an entry from before this was written down
	#[serde(default)]
	pub mode: Option<u32>,
}

/// a stash as the list of stashes has it
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ListedStash {
	/// the commit that holds the changes, which stays the same while the place in the list moves
	pub commit: String,
	/// what git wrote down for it in the list, which is not always the first line of what the commit says
	pub words: Vec<u8>,
}

/// the working copy as far as git tracks it: the commit that is checked out, and what the index and the
/// files hold, each as a tree in the repository, so that all of it can be told from what is there later and
/// put back
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingCopy {
	pub commit: String,
	pub index: String,
	pub files: String,
	/// every changed file with a name for its bytes on disk, because what git keeps of a file is what its
	/// filters and its rules for line ends make of it, and what they write back is not always what was there
	/// the bytes themselves are kept beside the entry and never among git's objects, where they would undo a
	/// filter that keeps secrets out of the repository
	pub copies: Vec<FileCopy>,
}

/// the part of a repository that an action changes, in a form that can be compared and put back
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
	/// everything that is staged: every path whose index entries differ from the commit that is checked out,
	/// under the name the index has for it
	/// that commit is part of the state, because the same entries mean something else on another commit
	Index {
		staged: Vec<StagedPath>,
		commit: Option<String>,
		/// the one file that an action writes along with its entries, by its path, and the state of files that says
		/// what stands there, which can be nothing
		/// missing for an action that leaves the files alone, and in the entries of older versions
		#[serde(default, skip_serializing_if = "Option::is_none")]
		file: Option<(Vec<u8>, Box<State>)>,
	},
	/// what is checked out: the branch, missing when detached, and its commit, missing before the first one
	Head {
		branch: Option<Vec<u8>>,
		commit: Option<String>,
		/// the tree that the index makes, recorded by the actions that move the files along with the branch,
		/// so that an undo can tell whether something was staged since and can put back what was staged before
		index: Option<String>,
		/// the files that git writes over without a word on the way, each with a name for its bytes on disk, kept
		/// beside the entry because they are in no commit
		#[serde(default)]
		copies: Vec<FileCopy>,
		/// the other branches that the action moves along, each named in full with its commit, which is missing where
		/// there is no branch of the name
		#[serde(default)]
		along: Vec<(Vec<u8>, Option<String>)>,
	},
	/// the branches that an action makes, renames or deletes, whatever is checked out
	Branches(Vec<BranchState>),
	/// a tag by its name in full, with the object it points at: a commit, or a tag with words of its own
	/// it is missing when there is no tag of this name
	Tag {
		name: Vec<u8>,
		object: Option<String>,
	},
	WorkingCopy(WorkingCopy),
	/// the stashes, the newest first
	Stashes {
		list: Vec<ListedStash>,
		/// the files that a save clears away, each with a name for its bytes on disk, kept beside the entry as
		/// for a working copy, because a stash holds a file the way git keeps it
		/// they belong to the entry and not to what the list holds, so every later look at the list carries them along
		copies: Vec<FileCopy>,
		/// the files that were staged as new and were gone from disk, which a stash holds as if they were there
		#[serde(default)]
		gone: Vec<Vec<u8>>,
		/// what git kept of a merge, a pick or a revert that waited for its commit, which clearing the files ends,
		/// and which belongs to the entry like the copies
		#[serde(default)]
		waiting: Vec<(String, Vec<u8>)>,
		/// the files that git clears away without a word and that the stash doesn't hold, as far as they still hold
		/// what their copies hold
		#[serde(default)]
		in_the_way: Vec<Vec<u8>>,
	},
	/// the working copy that a stash is applied to
	Applied {
		/// the working copy as an index of the app's own counts it, which also has the files that git didn't track
		/// and the stash took along, and every file in conflict as it is on disk
		files: Box<State>,
		/// the tree of my own index, missing while it holds a conflict
		index: Option<String>,
		/// a name for everything that my index lists, a conflict included
		entries: String,
		stash: ListedStash,
		/// whether the stash is in the list of stashes, which it leaves where it is deleted once it is applied
		is_listed: bool,
		/// what git keeps of a merge, a pick or a revert that waits for its commit
		waiting: Vec<(String, Vec<u8>)>,
		/// the files that git doesn't track and that stand where the stash writes, as far as they still hold what
		/// their copies hold
		in_the_way: Vec<Vec<u8>>,
	},
	/// some files, as far as they are there, whatever git knows of them
	Files {
		/// the plain ones, each with a name for its bytes, which are kept beside the entry
		copies: Vec<FileCopy>,
		/// the links, each with where it leads
		links: Vec<(Vec<u8>, Vec<u8>)>,
	},
	/// one of the files of patterns for what git leaves alone, with everything it holds, missing when there is no
	/// such file
	/// an action only adds a line to its end, so an undo can see that nothing else changed and cut that line off
	Patterns {
		file: PatternFile,
		bytes: Option<Vec<u8>>,
		/// the line that the action adds, as it is before and after, so that an undo never takes a line that
		/// somebody else wrote for it
		line: Vec<u8>,
	},
	/// some settings of git, each with every value that one config file has for it, in the order of the file
	/// which file is not said here: the journal of a repository holds what its own config had, and never what
	/// my own config had, because an entry that came along with a repository could then write there
	Settings(Vec<(Setting, Vec<Vec<u8>>)>),
	/// how often one line stands in my file of allowed signers, which is what taking the line out changes
	/// only the journal of the app holds this, and never that of a repository, because an entry that came
	/// along with one could then put a key among the keys that i trust
	Signer {
		file: Vec<u8>,
		line: Vec<u8>,
		times: usize,
		/// how many lines stand in front of the first of them, which is where a line that was taken out goes
		/// back to, and none where the file has no such line
		place: Option<usize>,
	},
	/// the key that one host logs in or signs with, as the whole small file that names it, which is missing where
	/// the host has no key of its own
	/// only the journal of the app holds this, as for a signer, because the file is one that openssh and git read
	/// in my home
	HostKey {
		host: HostName,
		used: HostUse,
		content: Option<Vec<u8>>,
	},
	/// the names that a fetch can clear away, such as branches here and of the remotes, tags and notes, as it finds
	/// them, each in full with its object
	/// only whether a name is still there is looked at later, because a fetch moves what it keeps
	Fetched(Vec<(Vec<u8>, String)>),
	/// what the repository knows about some remotes: their own settings, what the branches say about the remote
	/// that they use, and their remote branches
	Remotes {
		/// the remotes by their names, of which a rename has two: the old name and the new one
		names: Vec<Vec<u8>>,
		settings: Vec<RemoteSetting>,
		/// the branches that these settings say something about, as far as there is a branch of the name
		branches: Vec<Vec<u8>>,
		/// missing for an edit, which changes the settings of the remote itself and nothing else, so that its
		/// state has no remote branch and nothing of what the branches say
		references: Option<Vec<RemoteReference>>,
	},
	/// a working tree that was added to the repository, by the folder it stands in
	Worktree {
		path: Vec<u8>,
		/// whether a working tree of the repository stands there
		is_there: bool,
		/// the branch that is checked out there, named in full, or that an action checks out there, and missing
		/// where a commit is checked out without one
		branch: Option<Vec<u8>>,
		/// what is checked out there, and while nothing stands there, the commit of the branch
		commit: Option<String>,
		/// the words it was locked with, missing while it is not locked
		locked: Option<Vec<u8>>,
		/// what the repository's own config says about the branch, which goes with a branch that an undo deletes,
		/// and nothing while no working tree stands there
		settings: Vec<SectionSetting>,
		/// the subject and the description that were typed there for a commit that was not made yet, which git
		/// deletes with the working tree
		/// empty in the entries of older versions
		#[serde(default)]
		draft: (String, String),
	},
	/// what the repository's own config says about a submodule, under the name `.gitmodules` gives it
	SubmoduleSettings {
		name: Vec<u8>,
		settings: Vec<SectionSetting>,
	},
	/// what is checked out in the folder of a submodule, which is nothing where the folder holds no repository
	Submodule {
		/// the folder from the top of the repository, as the index names it
		path: Vec<u8>,
		/// what is checked out there, in the form that the repository itself has for it
		checkout: Option<Box<State>>,
	},
}

impl State {
	/// the marks that git makes for a pick and for a revert that waits for its commit
	pub const PICKS: [&'static str; 2] = ["CHERRY_PICK_HEAD", "REVERT_HEAD"];
	/// the files that git needs in its own folder to end a merge, a pick or a revert that waits for its commit,
	/// and removes when that is over
	pub const WAITING: [&'static str; 8] = [
		"MERGE_HEAD",
		"MERGE_MODE",
		"MERGE_MSG",
		"SQUASH_MSG",
		"sequencer/abort-safety",
		"sequencer/head",
		"sequencer/opts",
		"sequencer/todo",
	];

	/// whether a fetch which clears away what is gone writes a name down before
	/// the names that hold what the entries need come and go with the entries, and are none to bring back
	pub fn is_fetched(name: &[u8]) -> bool {
		name.starts_with(b"refs/") && !name.starts_with(b"refs/gooey/")
	}

	/// whether the state holds only what git itself could have said, because a repository that comes from
	/// somewhere else can bring entries along, and what they hold is given to git commands
	fn is_sound(&self) -> bool {
		let is_hash = |hash: &String| Field::hash(hash.as_bytes()).is_some();
		let is_entry =
			|entry: &IndexEntry| Field::mode(entry.mode.as_bytes()).is_some() && is_hash(&entry.blob) && entry.stage <= 3;
		let is_file = |path: &Vec<u8>| {
			// an undo makes a file that is gone anew, which must not land outside the files of the repository
			let mut parts = Path::new(OsStr::from_bytes(path)).components();
			let is_inside = parts.all(|part| matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".git")));
			!path.is_empty() && is_inside && !path.contains(&0)
		};
		let is_copy = |copy: &FileCopy| is_file(&copy.path) && is_hash(&copy.bytes);
		let is_stash = |stash: &ListedStash| is_hash(&stash.commit) && !stash.words.contains(&0);
		// each is a file that is written into the folder of git, or the hash of a commit
		let is_waiting = |(name, content): &(String, Vec<u8>)| {
			let is_pick = Self::PICKS.contains(&name.as_str());
			Self::WAITING.contains(&name.as_str()) || is_pick && Field::hash(content).is_some()
		};
		let is_name = |name: &Vec<u8>| !name.is_empty() && !name.contains(&0);
		let is_branch = |name: &Vec<u8>| name.starts_with(b"refs/heads/") && !name.contains(&0);
		match self {
			Self::Index { staged, commit, file } => {
				let paths = staged.iter().all(|path| {
					let mut entries = path.committed.iter().chain(&path.entries);
					!path.path.is_empty() && !path.path.contains(&0) && entries.all(is_entry)
				});
				let is_one_file = |(path, stands): &(Vec<u8>, Box<Self>)| {
					is_file(path) && matches!(**stands, Self::Files { .. }) && stands.is_sound()
				};
				paths && commit.iter().all(is_hash) && file.iter().all(is_one_file)
			}
			Self::Head { branch, commit, index, copies, along } => {
				let along_names = along.iter().map(|(name, _)| name);
				let along_commits = along.iter().filter_map(|(_, commit)| commit.as_ref());
				branch.iter().chain(along_names).all(is_branch)
					&& commit.iter().chain(index).chain(along_commits).all(is_hash)
					&& copies.iter().all(is_copy)
			}
			Self::WorkingCopy(WorkingCopy { commit, index, files, copies }) => {
				[commit, index, files].into_iter().all(is_hash) && copies.iter().all(is_copy)
			}
			// the words go to git as the value of an option, which takes any sign but the one that ends it
			Self::Stashes { list, copies, gone, waiting, in_the_way } => {
				list.iter().all(is_stash)
					&& copies.iter().all(is_copy)
					&& gone.iter().chain(in_the_way).all(is_name)
					&& waiting.iter().all(is_waiting)
			}
			Self::Applied { files, index, entries, stash, waiting, in_the_way, .. } => {
				matches!(**files, Self::WorkingCopy(_))
					&& files.is_sound()
					&& index.iter().chain([entries]).all(is_hash)
					&& is_stash(stash)
					&& waiting.iter().all(is_waiting)
					&& in_the_way.iter().all(is_name)
			}
			Self::Files { copies, links } => {
				let is_link = |(path, target): &(Vec<u8>, Vec<u8>)| is_file(path) && is_name(target);
				copies.iter().all(is_copy) && links.iter().all(is_link)
			}
			// the bytes are given to no command, and an undo compares them with the file before it cuts anything
			Self::Patterns { .. } => true,
			Self::Fetched(found) => {
				found.iter().all(|(name, object)| Self::is_fetched(name) && !name.contains(&0) && is_hash(object))
			}
			Self::Tag { name, object } => name.starts_with(b"refs/tags/") && !name.contains(&0) && object.iter().all(is_hash),
			// the settings and the references are written back as they stand, so each must be one that an action
			// on these remotes could have recorded, and none of anything else in the repository
			Self::Remotes { names, settings, references, .. } => {
				let is_reference = |reference: &RemoteReference| {
					let points_at = &reference.points_at;
					// the names go to git on its input, where a zero byte ends one and starts the next command
					RemoteReference::is_under(&reference.name, names)
						&& !reference.name.contains(&0)
						&& is_hash(&reference.commit)
						&& (points_at.is_empty() || RemoteReference::is_under(points_at, names))
				};
				let mut settings = settings.iter();
				settings.all(|setting| RemoteSetting::is_about(&setting.name, names))
					&& references.iter().flatten().all(is_reference)
			}
			Self::Worktree { path, branch, commit, locked, .. } => {
				// git lists a working tree by its whole path from the top of the disk
				path.starts_with(b"/")
					&& !path.contains(&0)
					&& branch.iter().all(is_branch)
					&& commit.iter().all(is_hash)
					&& locked.iter().all(|words| !words.contains(&0))
			}
			Self::Branches(branches) => branches.iter().all(|branch| {
				is_branch(&branch.name)
					&& branch.commit.iter().all(is_hash)
					&& branch.settings.iter().all(SectionSetting::is_sound)
			}),
			// a value goes to git as one word of a command, which a zero byte would cut short
			Self::Settings(settings) => {
				let mut values = settings.iter().flat_map(|(_, values)| values);
				values.all(|value| !value.contains(&0))
			}
			// the line is written back as it is, and with a line feed in it, it would be two
			Self::Signer { line, .. } => !line.contains(&b'\n'),
			// the name of the host is checked as it is read, and a file to log in with goes to openssh before it
			// counts
			// one to sign with is written back as it is, because whoever can write this journal can write my own
			// config as well
			Self::HostKey { .. } => true,
			// a name is one line of a config file, and a line feed in it would end the name of a setting early
			Self::SubmoduleSettings { name, settings } => {
				let is_name = !name.is_empty() && !name.iter().any(|byte| b"\0\n".contains(byte));
				is_name && settings.iter().all(SectionSetting::is_sound)
			}
			Self::Submodule { path, checkout } => {
				// the folder is joined to the top of the repository, so it must be a way down from there
				let leads_down = path.split(|byte| *byte == b'/').all(|part| !part.is_empty() && part != b"." && part != b"..");
				let is_checkout = |checkout: &State| matches!(checkout, Self::Head { .. }) && checkout.is_sound();
				leads_down && !path.contains(&0) && checkout.iter().all(|checkout| is_checkout(checkout))
			}
		}
	}

	/// whether a build before 2026-12-28 wrote the mark of the activity log into this state in place of a password
	/// or a token
	fn holds_a_mark(&self) -> bool {
		let is_marked = |settings: &[SectionSetting]| {
			let mut settings = settings.iter();
			settings.any(|setting| setting.secret.is_some())
		};
		match self {
			Self::Branches(branches) => {
				let mut branches = branches.iter();
				branches.any(|branch| is_marked(&branch.settings))
			}
			Self::Worktree { settings, .. } | Self::SubmoduleSettings { settings, .. } => is_marked(settings),
			Self::Remotes { settings, .. } => {
				let mut settings = settings.iter();
				settings.any(|setting| setting.secret.is_some())
			}
			_ => false,
		}
	}

	/// the value of every setting in this state, each with the number that a build before 2026-12-28 wrote beside
	/// its mark
	fn values_mut(&mut self) -> Vec<(&mut Vec<u8>, &mut Option<u64>)> {
		match self {
			Self::Branches(branches) => {
				let settings = branches.iter_mut().flat_map(|branch| &mut branch.settings);
				settings.map(OwnSetting::marked_mut).collect()
			}
			Self::Worktree { settings, .. } | Self::SubmoduleSettings { settings, .. } => {
				settings.iter_mut().map(OwnSetting::marked_mut).collect()
			}
			Self::Remotes { settings, .. } => settings.iter_mut().map(OwnSetting::marked_mut).collect(),
			_ => Vec::new(),
		}
	}

	/// whether the same branch is checked out at the same commit in both states, whatever the index holds
	pub fn has_the_checkout_of(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Head { branch, commit, .. }, Self::Head { branch: other_branch, commit: other_commit, .. }) => {
				(branch, commit) == (other_branch, other_commit)
			}
			_ => false,
		}
	}

	/// whether the same is checked out in both states, the index holds the same and the branches that were moved
	/// along are at the same commits, whatever became of the files that git wrote over
	pub fn has_the_index_of(&self, other: &Self) -> bool {
		let has_the_index = matches!(
			(self, other),
			(
				Self::Head { index, along, .. },
				Self::Head { index: other_index, along: other_along, .. },
			) if (index, along) == (other_index, other_along)
		);
		has_the_index && self.has_the_checkout_of(other)
	}

	/// the files whose bytes are kept beside the entry of an action that finds this state
	pub fn copies(&self) -> &[FileCopy] {
		match self {
			Self::Head { copies, .. }
			| Self::WorkingCopy(WorkingCopy { copies, .. })
			| Self::Stashes { copies, .. }
			| Self::Files { copies, .. } => copies,
			Self::Applied { files, .. } | Self::Index { file: Some((_, files)), .. } => files.copies(),
			Self::Index { .. }
			| Self::Branches(_)
			| Self::Tag { .. }
			| Self::Patterns { .. }
			| Self::Settings(_)
			| Self::Signer { .. }
			| Self::HostKey { .. }
			| Self::Fetched(_)
			| Self::Remotes { .. }
			| Self::Worktree { .. }
			| Self::SubmoduleSettings { .. }
			| Self::Submodule { .. } => &[],
		}
	}

	/// the copied files of this state that are not in another one as they are in this one
	pub fn changed_in(&self, other: &Self) -> impl Iterator<Item = PathBuf> {
		let copies = self.copies().iter();
		let changed = copies.filter(|copy| !other.copies().contains(copy));
		changed.map(|copy| PathBuf::from(OsStr::from_bytes(&copy.path)))
	}

	/// the files that git wrote over or cleared away without a word between this state and another one
	pub fn written_over_in(&self, other: &Self) -> BTreeSet<PathBuf> {
		match (self, other) {
			(Self::Head { .. }, _) => self.changed_in(other).collect(),
			(
				Self::Applied { in_the_way, .. } | Self::Stashes { in_the_way, .. },
				Self::Applied { in_the_way: left, .. } | Self::Stashes { in_the_way: left, .. },
			) => {
				let left = left.iter().collect::<BTreeSet<_>>();
				let over = in_the_way.iter().filter(|name| !left.contains(name));
				over.map(|name| PathBuf::from(OsStr::from_bytes(name))).collect()
			}
			// a discard is asked for to do just that, and what one that was cut off left is looked at where its undo is
			// given up, and no other action writes files
			_ => BTreeSet::new(),
		}
	}

	/// whether the index holds a conflict, which fits in no tree
	pub fn has_a_conflict(&self) -> bool {
		matches!(self, Self::Head { index: None, .. })
	}

	/// the paths that are staged in this state, which a state of what is checked out doesn't say
	pub fn staged(&self) -> &[StagedPath] {
		match self {
			Self::Index { staged, .. } => staged,
			Self::Head { .. }
			| Self::Branches(_)
			| Self::WorkingCopy(_)
			| Self::Tag { .. }
			| Self::Stashes { .. }
			| Self::Applied { .. }
			| Self::Files { .. }
			| Self::Patterns { .. }
			| Self::Settings(_)
			| Self::Signer { .. }
			| Self::HostKey { .. }
			| Self::Fetched(_)
			| Self::Remotes { .. }
			| Self::Worktree { .. }
			| Self::SubmoduleSettings { .. }
			| Self::Submodule { .. } => &[],
		}
	}
}

/// what an action did to the repository, which decides how it is taken back
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
	/// index entries were written, and the old ones are written back
	Staged,
	/// a commit was added to the branch, which moves back while the index and the files stay
	Committed,
	/// the last commit was replaced by another one, and the branch moves back to the one it replaced
	Amended,
	/// another branch was checked out, and the one before is checked out again
	Switched,
	/// the branch moved to other commits by a pull or a merge, and moves back together with the files
	Moved,
	/// the branch was set to another commit, alone or with the index and the files, and goes back with what was
	/// staged
	Reset,
	/// a branch, a tag or a remote was made, and is deleted again, a branch after the one before is checked out again
	/// if it was left for it
	/// or a working tree was added, and is removed again while it holds nothing of its own
	Created,
	/// a branch or a remote got another name, and gets its old one back
	Renamed,
	/// a branch, a tag, a stash or a remote was deleted, and is made again where it was, a branch or a remote with its
	/// settings
	/// or a line of allowed signers was taken out, and is put back where it stood in its file
	/// or a working tree was removed, and is added again in its folder
	Deleted,
	/// changes of files were thrown away, and the index and the files get back what they held
	Discarded,
	/// changes were put aside as a stash, and come back from it
	Stashed,
	/// a stash was applied to the files, and the index and the files get back what they held
	Applied,
	/// files were moved to the trash, and are made again from what was kept of them
	Trashed,
	/// a line was added to a file of patterns, and is cut off again
	Ignored,
	/// settings of git were written, and get back the values they had
	Configured,
	/// the address of a submodule was written into the settings, and what was written is taken out again
	Initialized,
	/// a submodule was checked out at the commit the repository records, and gets back what was checked out there
	Updated,
}

impl Kind {
	/// whether a state is of the part of the repository that this kind of action changes
	fn records(self, state: &State) -> bool {
		match state {
			State::Index { .. } => self == Self::Staged,
			State::Head { .. } => {
				matches!(self, Self::Committed | Self::Amended | Self::Switched | Self::Moved | Self::Reset | Self::Created)
			}
			State::Branches(_) => matches!(self, Self::Created | Self::Renamed | Self::Deleted | Self::Configured),
			// builds before 2026-12-27 wrote an applied stash down in this way too
			State::WorkingCopy(_) => matches!(self, Self::Discarded | Self::Applied),
			State::Applied { .. } => self == Self::Applied,
			State::Stashes { .. } => matches!(self, Self::Stashed | Self::Deleted),
			State::Tag { .. } | State::Worktree { .. } => {
				matches!(self, Self::Created | Self::Deleted)
			}
			State::Fetched(_) => self == Self::Deleted,
			State::Files { .. } => self == Self::Trashed,
			State::Patterns { .. } => self == Self::Ignored,
			State::Settings(_) => self == Self::Configured,
			State::Signer { .. } => self == Self::Deleted,
			State::HostKey { .. } => self == Self::Configured,
			State::SubmoduleSettings { .. } => self == Self::Initialized,
			State::Submodule { .. } => self == Self::Updated,
			State::Remotes { .. } => matches!(self, Self::Created | Self::Configured | Self::Renamed | Self::Deleted),
		}
	}
}

/// the change that an action was a step of, all of which one undo takes back
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Whole {
	/// the number of the first step, which knows nothing of the others
	pub first: u64,
	/// what the change was, in the words the undo menu shows
	pub title: String,
}

/// what tells the work of an action from what a hook or somebody else did meanwhile, where the two states of the
/// repository don't say it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Own {
	/// the tree that git staged without a commit
	Tree(String),
	/// the files and folders that a discard was asked for, the files that git writes for a stash, or the ones that
	/// it writes where it was to stage a tree and failed on the way
	Files(Vec<Vec<u8>>),
	/// the tree that git is about to stage and the files that it writes for it, of which an entry gets the one that
	/// fits how the action ended
	#[serde(skip)]
	Staging { tree: String, files: Vec<Vec<u8>> },
	/// what the settings said about a branch before the action made it, which git takes away with the branch
	Settings(Vec<SectionSetting>),
	/// an undo has begun to write the settings, so some of them can be gone and that is no change of mine
	Undoing,
	/// where git had stopped when something was staged while files were in conflict
	Stopped(Box<Stop>),
}

impl Own {
	/// whether git could have said it, as for a state
	fn is_sound(&self) -> bool {
		match self {
			Self::Tree(tree) | Self::Staging { tree, .. } => Field::hash(tree.as_bytes()).is_some(),
			// these are only compared
			Self::Files(_) | Self::Undoing | Self::Stopped(_) => true,
			Self::Settings(settings) => settings.iter().all(SectionSetting::is_sound),
		}
	}

	/// leaves of some paths the ones that a discard was asked for: a named one, what lies below it, and a file that
	/// stands where a named one needs a folder, because that went with it
	/// an action that named no files leaves them all
	pub fn keep_named(&self, paths: &mut BTreeSet<PathBuf>) {
		let Self::Files(named) = self else {
			return;
		};
		let named = named.iter().map(|name| {
			// the top of the repository is named with a dot, which no path below it begins with
			let parts = Path::new(OsStr::from_bytes(name)).components();
			parts.filter(|part| *part != Component::CurDir).collect::<PathBuf>()
		});
		let named = named.collect::<BTreeSet<_>>();
		let above = named.iter().flat_map(|name| name.ancestors());
		let above = above.collect::<BTreeSet<_>>();
		paths.retain(|path| {
			let mut within = path.ancestors();
			above.contains(&**path) || within.any(|folder| named.contains(folder))
		});
	}
}

/// one action that can be undone, written down before it starts
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
	/// microseconds since 1970 when the action began, which also orders the entries
	pub id: u64,
	pub kind: Kind,
	/// what the action was, in the words the undo menu shows
	pub title: String,
	pub before: State,
	/// missing when the app stopped before the action ended, and then nobody knows what state it left
	pub after: Option<State>,
	/// the names that shared a file or a folder on this disk with the branch or the tag that the action took away,
	/// so that an undo doesn't take one of them for a name that was made since
	#[serde(default)]
	pub beside: Vec<Vec<u8>>,
	/// missing for most actions, and in the entries of older versions
	#[serde(default)]
	pub own: Option<Own>,
	/// the entry of the step before in the same rebase, where the action goes on with a rebase that waited
	#[serde(default)]
	pub goes_on_from: Option<u64>,
	/// missing for an action of its own, and also for a step until the whole change is over, so that whatever a
	/// crash leaves can be taken back step by step
	#[serde(default)]
	pub part_of: Option<Whole>,
	/// the lines of the config file that held the settings, as they were written, for what the values alone don't say
	#[serde(default)]
	pub lines: Vec<(Setting, Vec<Vec<u8>>)>,
}

impl Entry {
	/// whether everything can be back as it was without an undo, because the app stopped before the action did
	/// anything, or because of an abort in a terminal, which leaves an entry where it keeps copies of files
	/// where a branch moved or a pick only staged, the entry stands for work that was done, so once that is back it
	/// counts as undone, and an undo never says that nothing was left of it
	pub fn can_be_void(&self) -> bool {
		let Some(after) = &self.after else {
			return true;
		};
		let has_staged = matches!(self.own, Some(Own::Tree(_)));
		let has_moved = matches!(
			(&self.before, after),
			(
				State::Head { branch, commit, .. },
				State::Head { branch: there, commit: made, .. },
			) if branch == there && commit != made
		);
		let is_done = has_staged || has_moved;
		self.kind == Kind::Moved && !self.before.copies().is_empty() && !is_done
	}

	/// whether a build before 2026-12-28 wrote this entry, with the mark of the activity log where a setting held a
	/// password or a token
	/// an undo would write the mark back as if it were the value, so the entry goes through `filled_from` first, and
	/// there is no undo where a mark is left after that
	pub fn lacks_a_secret(&self) -> bool {
		let own = match &self.own {
			Some(Own::Settings(settings)) => &settings[..],
			_ => &[],
		};
		let mut states = iter::once(&self.before).chain(&self.after);
		states.any(State::holds_a_mark) || own.iter().any(|setting| setting.secret.is_some())
	}

	/// this entry of a build before 2026-12-28 with a value for every mark, as far as the value still stands in the
	/// settings as they are now, which the number beside the mark tells
	/// a mark that stays where the action began is a value that an undo can't write back, so a setting of a
	/// section is taken out and named with what is known of it, and the rest of the section comes back
	/// any other mark stays, and then there is no undo, because the settings of a remote are compared name by name
	/// this can go with `secret` once no entry of such a build is kept anymore, which is a year at the longest
	pub fn filled_from(&self, now: &State) -> (Self, Vec<(Vec<u8>, String)>) {
		let numbers = BuildHasherDefault::<DefaultHasher>::default();
		let mut now = now.clone();
		let standing = now.values_mut().into_iter();
		let standing = standing.map(|(value, _)| (numbers.hash_one(&value[..]), value.clone()));
		let standing = standing.collect::<BTreeMap<_, _>>();
		let mut entry = self.clone();
		let own = match &mut entry.own {
			Some(Own::Settings(settings)) => &mut settings[..],
			_ => &mut [],
		};
		let own = own.iter_mut().map(OwnSetting::marked_mut);
		let states = iter::once(&mut entry.before).chain(&mut entry.after);
		for (value, secret) in states.flat_map(State::values_mut).chain(own) {
			if let Some(stands) = secret.and_then(|number| standing.get(&number)) {
				(*value, *secret) = (stands.clone(), None);
			}
		}
		let sections = match &mut entry.before {
			State::Branches(branches) => {
				let branches = branches.iter_mut();
				branches.map(|branch| &mut branch.settings).collect()
			}
			State::Worktree { settings, .. } | State::SubmoduleSettings { settings, .. } => {
				vec![settings]
			}
			_ => Vec::new(),
		};
		let left_out = sections.into_iter().flat_map(|settings| {
			let marked = settings.extract_if(.., |setting| setting.secret.is_some());
			marked.map(|setting| {
				let known = String::from_utf8_lossy(&setting.value).into_owned();
				(setting.name.into_bytes(), known)
			})
		});
		let left_out = left_out.collect();
		(entry, left_out)
	}

	/// this entry once its undo begins to write settings
	pub fn undoing(&self) -> Self {
		Self { own: Some(Own::Undoing), ..self.clone() }
	}

	/// a title as a window may show it, with the mark of the activity log in place of a password or a token, which
	/// the journal keeps as it was typed
	pub fn shown(title: &str) -> Redacted {
		Redacted::from_bytes(title.as_bytes())
	}

	/// what an undo takes back that begins with this entry
	pub fn name(&self) -> &str {
		self.part_of.as_ref().map_or(&self.title, |whole| &whole.title)
	}
}

/// the undo entries of one working tree, kept inside its git directory so they move with the repository, or
/// those of my own settings, kept in the folder of the app
#[derive(Clone, Debug)]
pub struct Journal {
	/// the folder of the app inside the git directory
	folder: PathBuf,
	/// how long an entry is kept, in which git has no say, because every entry holds what it needs by a reference
	/// of its own
	kept: Duration,
}

impl Journal {
	/// the file whose time says when the remotes were last asked for their default branches, and how long that lasts
	const DEFAULTS: &'static str = "defaults";
	const A_DAY: Duration = Duration::from_secs(24 * 60 * 60);
	/// an entry that can be undone
	const LIVE: &'static str = "json";
	/// an entry that can't be undone anymore and only keeps what it protects until it is too old
	const RETIRED: &'static str = "retired";
	/// the flag that keeps an open file out of every program the app starts, for a file whose lock must be free
	/// the moment the app lets go of it
	/// macos calls it `O_CLOFORK`, and the crates of the app have no name for it
	pub const CLOSED_IN_CHILDREN: i32 = 0x0800_0000;

	pub fn new(git_directory: &Path) -> Self {
		Self { folder: git_directory.join("gooey"), kept: UndoKept::default().duration() }
	}

	/// the same journal, whose entries are kept for as long as i chose
	pub fn keeping(self, kept: Duration) -> Self {
		Self { kept, ..self }
	}

	/// takes the lock that keeps two changes of one repository apart, also between windows and running apps
	/// it is held for as long as the returned file is open
	pub fn lock(&self) -> Result<File, JournalError> {
		// held only until it is this one's turn, which tells the holder of the lock that somebody waits
		let waiting = self.lock_file("waiting")?;
		waiting.lock().map_err(Self::write_error)?;
		let lock = self.lock_file("lock")?;
		lock.lock().map_err(Self::write_error)?;
		Ok(lock)
	}

	/// whether a change waits for the lock, for a holder that can give way
	pub fn is_waited_for(&self) -> Result<bool, JournalError> {
		Ok(self.try_file("waiting")?.is_none())
	}

	/// takes the same lock without waiting for it, and nothing while a change holds it
	/// for what must not start behind a change that is running, such as taking the whole repository elsewhere
	pub fn try_lock(&self) -> Result<Option<File>, JournalError> {
		self.try_file("lock")
	}

	/// whether the remotes were asked within the last day which branch is their default
	/// the time is the one of an empty file, which is there after a restart as well
	pub fn asked_for_defaults(&self) -> bool {
		let asked = fs::symlink_metadata(self.folder.join(Self::DEFAULTS));
		let asked = asked.and_then(|asked| asked.modified());
		// a time that is still to come says nothing
		asked.is_ok_and(|asked| asked.elapsed().is_ok_and(|since| since < Self::A_DAY))
	}

	/// remembers that the remotes are asked for it now
	pub fn remember_asking_for_defaults(&self) -> Result<(), JournalError> {
		let asked = self.lock_file(Self::DEFAULTS)?;
		asked.set_modified(SystemTime::now()).map_err(Self::write_error)
	}

	fn try_file(&self, name: &str) -> Result<Option<File>, JournalError> {
		let lock = self.lock_file(name)?;
		match lock.try_lock() {
			Ok(()) => Ok(Some(lock)),
			Err(TryLockError::WouldBlock) => Ok(None),
			Err(TryLockError::Error(error)) => Err(Self::write_error(error)),
		}
	}

	fn lock_file(&self, name: &str) -> Result<File, JournalError> {
		self.prepare()?;
		let lock = self.folder.join(name);
		// a program that the app starts meanwhile must not get the open file, or it would hold the lock for an
		// instant after the app let go of it, and whoever asks without waiting would be told that a change runs
		let mut kept_to_the_app = OpenOptions::new();
		// a link in this place would have the app open, or with less care empty, a file somewhere else
		let no_link = OFlags::NOFOLLOW.bits().cast_signed();
		kept_to_the_app.write(true).create(true).mode(0o600).custom_flags(Self::CLOSED_IN_CHILDREN | no_link);
		let opened = match fs::symlink_metadata(&lock) {
			Ok(metadata) if !metadata.is_file() => return Err(JournalError::Linked),
			Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
			// where there is none yet, another window can make it at this moment, and then both open the same one
			_ => kept_to_the_app.open(&lock),
		};
		opened.map_err(Self::write_error)
	}

	/// writes down what is about to change, and only then may the action start
	pub fn begin(&self, kind: Kind, title: String, before: State) -> Result<Entry, JournalError> {
		self.prepare()?;
		let newest = self.files(&[Self::LIVE, Self::RETIRED])?;
		let newest = newest.into_iter().max().unwrap_or_default();
		// ids order the entries, so a clock that jumped back must not put a new entry behind an old one, nor in the
		// place of a retired one, which still keeps what it saved
		// a number that came with the repository can be the last one there is, and then no entry can come after it
		let next = newest.checked_add(1).ok_or(JournalError::Damaged)?;
		let entry = Entry {
			id: Self::now().max(next),
			kind,
			title,
			before,
			after: None,
			beside: Vec::new(),
			own: None,
			goes_on_from: None,
			part_of: None,
			lines: Vec::new(),
		};
		self.write(&entry)?;
		Ok(entry)
	}

	pub fn finish(&self, mut entry: Entry, after: State) -> Result<(), JournalError> {
		entry.after = Some(after);
		self.write(&entry)
	}

	/// the ids of the entries that can be undone, newest first, read from the file names so that a damaged entry
	/// is still counted
	pub fn ids(&self) -> Result<Vec<u64>, JournalError> {
		let mut ids = self.files(&[Self::LIVE])?;
		ids.sort_unstable_by_key(|id| Reverse(*id));
		Ok(ids)
	}

	pub fn read(&self, id: u64) -> Result<Entry, JournalError> {
		self.read_from(id, self.file(id, Self::LIVE))
	}

	/// makes everything since an entry the steps of one change
	/// the change has the name of its newest step that is no stash going or coming back, because that is what it was
	/// made for, and the title that is given where that step had nothing to do
	pub fn join(&self, first: u64, title: String) -> Result<(), JournalError> {
		let steps = self.since(first)?;
		let mut named = steps.iter();
		let named = named.find(|step| !matches!(step.kind, Kind::Stashed | Kind::Applied));
		let title = named.map_or(title, |named| named.title.clone());
		self.make_part_of(steps, first, Some(Whole { first, title }))
	}

	/// makes everything since the first step of a change actions of their own again
	pub fn split(&self, first: u64) -> Result<(), JournalError> {
		self.make_part_of(self.since(first)?, first, None)
	}

	/// an entry and all that came after it, the newest first
	fn since(&self, first: u64) -> Result<Vec<Entry>, JournalError> {
		let ids = self.ids()?.into_iter().take_while(|id| *id >= first);
		ids.map(|id| self.read(id)).collect()
	}

	fn make_part_of(&self, steps: Vec<Entry>, first: u64, whole: Option<Whole>) -> Result<(), JournalError> {
		for mut step in steps.into_iter().filter(|step| step.id > first) {
			step.part_of.clone_from(&whole);
			self.write(&step)?;
		}
		Ok(())
	}

	/// the steps of the same change that came before an entry, the newest first
	pub fn steps_before(&self, entry: &Entry) -> Result<Vec<Entry>, JournalError> {
		let Some(whole) = &entry.part_of else {
			return Ok(Vec::new());
		};
		let ids = self.ids()?.into_iter();
		let ids = ids.filter(|id| (whole.first..entry.id).contains(id));
		ids.map(|id| self.read(id)).collect()
	}

	/// when an entry came or went last, which is told by the folder alone and without a look at any of them
	pub fn changed(&self) -> Option<SystemTime> {
		let folder = fs::metadata(self.entries_folder());
		folder.and_then(|folder| folder.modified()).ok()
	}

	/// when an entry was last written, which is at the end of its action,
	/// or later where it became a step of a larger change
	pub fn written(&self, id: u64) -> Option<SystemTime> {
		[Self::LIVE, Self::RETIRED].into_iter().find_map(|state| {
			let written = fs::metadata(self.file(id, state)).ok()?;
			written.modified().ok()
		})
	}

	/// the newest entry of a kind that was written since a moment, whether it can still be undone or not
	pub fn last_since(&self, kind: Kind, moment: SystemTime) -> Result<Option<u64>, JournalError> {
		let last = self.kept()?.into_iter().find(|id| {
			let is_since = self.written(*id).is_some_and(|written| written >= moment);
			is_since && self.kept_entry(*id).is_some_and(|(entry, _)| entry.kind == kind)
		});
		Ok(last)
	}

	/// every entry of one rebase that can be read, from the one of one of its steps back to the one of its start,
	/// each with whether it can still be undone
	fn steps_of_the_rebase(&self, newest: Option<u64>) -> impl Iterator<Item = (Entry, bool)> {
		let newest = newest.and_then(|id| self.kept_entry(id));
		iter::successors(newest, |(entry, _)| {
			// an entry that came with the repository must not lead around in a circle
			let older = entry.goes_on_from.filter(|older| *older < entry.id)?;
			self.kept_entry(older)
		})
	}

	/// the entries that still keep files which one rebase wrote over, the newest first
	pub fn of_the_rebase(&self, newest: Option<u64>) -> Vec<Entry> {
		self
			.steps_of_the_rebase(newest)
			.filter(|(entry, is_live)| *is_live && !entry.before.copies().is_empty())
			.map(|(entry, _)| entry)
			.collect()
	}

	/// the oldest entry that one of the steps of a rebase leads back to, which is the one of its start where all of
	/// them can be read
	pub fn start_of_the_rebase(&self, newest: Option<u64>) -> Option<Entry> {
		self.steps_of_the_rebase(newest).last().map(|(entry, _)| entry)
	}

	/// an entry with whether it can still be undone, and none where it can't be read, which is left for an undo to
	/// speak of
	pub fn kept_entry(&self, id: u64) -> Option<(Entry, bool)> {
		if let Ok(live) = self.read(id) {
			return Some((live, true));
		}
		let retired = self.read_from(id, self.file(id, Self::RETIRED)).ok()?;
		Some((retired, false))
	}

	fn read_from(&self, id: u64, file: PathBuf) -> Result<Entry, JournalError> {
		// a link could lead to a file that never ends
		if !fs::symlink_metadata(&file).map_err(Self::read_error)?.is_file() {
			return Err(JournalError::Damaged);
		}
		let json = fs::read(&file).map_err(Self::read_error)?;
		// an entry is written whole or not at all, so one that doesn't parse was damaged afterwards
		let entry = serde_json::from_slice::<Entry>(&json).map_err(|_| JournalError::Damaged)?;
		let states = || iter::once(&entry.before).chain(&entry.after);
		let is_sound = entry.id == id
			&& entry.own.iter().all(Own::is_sound)
			&& states().all(|state| state.is_sound() && entry.kind.records(state));
		if is_sound { Ok(entry) } else { Err(JournalError::Damaged) }
	}

	/// takes an entry out of the entries that can be undone, while what it protects stays protected until it is
	/// too old, because it may be the only trace of something that was staged
	pub fn retire(&self, id: u64) -> Result<(), JournalError> {
		let retired = self.file(id, Self::RETIRED);
		fs::rename(self.file(id, Self::LIVE), retired).map_err(Self::write_error)
	}

	/// the number that an entry has at least while it is young enough to be kept, counted like every number of an
	/// entry in microseconds
	fn oldest_kept(&self) -> u64 {
		let kept = u64::try_from(self.kept.as_micros()).unwrap_or(u64::MAX);
		Self::now().saturating_sub(kept)
	}

	/// whether an entry is young enough to be kept, which one that never ended is at any age until an undo gives it
	/// up, because what it protects may be nowhere else
	fn is_kept(&self, id: u64, oldest_kept: u64) -> bool {
		id >= oldest_kept || self.read(id).is_ok_and(|entry| entry.after.is_none())
	}

	/// the entries, retired or not, that are older than entries are kept and are let go of
	pub fn expired(&self) -> Result<Vec<u64>, JournalError> {
		let oldest_kept = self.oldest_kept();
		let mut ids = self.files(&[Self::LIVE, Self::RETIRED])?;
		ids.retain(|id| !self.is_kept(*id, oldest_kept));
		Ok(ids)
	}

	/// the entries, retired or not, that are young enough to still keep what they saved, newest first
	pub fn kept(&self) -> Result<Vec<u64>, JournalError> {
		let oldest_kept = self.oldest_kept();
		let mut ids = self.files(&[Self::LIVE, Self::RETIRED])?;
		ids.retain(|id| self.is_kept(*id, oldest_kept));
		ids.sort_unstable_by_key(|id| Reverse(*id));
		Ok(ids)
	}

	pub fn remove(&self, id: u64) -> Result<(), JournalError> {
		// the copies of files go first, so that none is left behind without its entry
		match fs::remove_dir_all(self.copies_folder(id)) {
			Err(error) if error.kind() != ErrorKind::NotFound => {
				return Err(Self::write_error(error));
			}
			_ => {}
		}
		// what a write that broke left of it stands in no list, and would stay for good
		fs::remove_file(self.file(id, "unfinished")).ok();
		let removed = [Self::LIVE, Self::RETIRED].map(|kind| fs::remove_file(self.file(id, kind)));
		match removed {
			[Err(error), Err(_)] => Err(Self::write_error(error)),
			_ => Ok(()),
		}
	}

	/// keeps the bytes of some files beside an entry, in a folder that only i can read, and says where each
	/// copy is
	/// they are not given to git to keep, because a filter of the repository may be there to keep exactly these
	/// bytes out of it
	pub fn keep_copies(&self, id: u64, files: &[PathBuf]) -> Result<Vec<PathBuf>, JournalError> {
		let folder = self.copies_folder(id);
		DirBuilder::new().mode(0o700).create(&folder).map_err(Self::write_error)?;
		let copies = (0..files.len()).map(|number| self.copy(id, number));
		let copies = copies.collect::<Vec<_>>();
		for (file, copy) in files.iter().zip(&copies) {
			// the bytes alone are copied, and nothing else that the file carries: a file that is locked or that
			// others may read would give a copy that can't be removed or that is not private
			let mut from = File::open(file).map_err(Self::read_error)?;
			let mut to = Self::new_file(copy).map_err(Self::write_error)?;
			io::copy(&mut from, &mut to).map_err(Self::write_error)?;
			// the action that follows destroys the file, so its bytes are handed to the drive first, which is
			// quick, and the drive writes out all that it holds when the folders are flushed below
			fsync(&to).map_err(|error| Self::write_error(error.into()))?;
		}
		// a new name is only safe once the folder that holds it is on disk too: those of the copies, and that of
		// their folder
		for holding in [folder, self.entries_folder()] {
			let holding = File::open(holding).map_err(Self::write_error)?;
			holding.sync_all().map_err(Self::write_error)?;
		}
		Ok(copies)
	}

	/// where an entry keeps the bytes of the file at a place in its list of copies
	pub fn copy(&self, id: u64, number: usize) -> PathBuf {
		self.copies_folder(id).join(number.to_string())
	}

	/// the folder with the copies of an entry
	pub fn copies_folder(&self, id: u64) -> PathBuf {
		self.entries_folder().join(format!("{id:020}.copies"))
	}

	/// whether this disk keeps two names in one file
	/// it has one name for upper and lower case, for an accent written as one sign or as two, and more of that
	/// kind, and only the disk knows them all, so a file is made under the one name and looked for under the other
	pub fn has_one_name_for(&self, one: &OsStr, other: &OsStr) -> Result<bool, JournalError> {
		self.prepare()?;
		let scratch = self.folder.join("names");
		// what a crash left there is nothing to build on, and a link in its place is removed, not followed
		match fs::remove_dir_all(&scratch) {
			Err(error) if error.kind() != ErrorKind::NotFound => {
				return Err(Self::write_error(error));
			}
			_ => {}
		}
		DirBuilder::new().mode(0o700).create(&scratch).map_err(Self::write_error)?;
		let made = Self::new_file(&scratch.join(one));
		let found = made.map(|_| scratch.join(other).symlink_metadata().is_ok());
		fs::remove_dir_all(&scratch).map_err(Self::write_error)?;
		found.map_err(Self::write_error)
	}

	/// a copy of an index in the folder of the app, for commands that must leave the index itself as it is
	/// its name is new each time, because git puts a lock beside an index, which a crash leaves there, and the app
	/// never deletes a lock of git
	pub fn copied_index(&self, index: &Path) -> Result<PathBuf, JournalError> {
		self.prepare()?;
		let copy = self.folder.join(format!("index.{}", Self::now()));
		let mut from = File::open(index).map_err(Self::read_error)?;
		let mut to = Self::new_file(&copy).map_err(Self::write_error)?;
		io::copy(&mut from, &mut to).map_err(Self::write_error)?;
		// git reads a file again that is as young as the index, and of one that looks older than a newer copy it
		// would miss an edit of the same second
		let made = from.metadata().and_then(|index| index.modified());
		made.and_then(|made| to.set_modified(made)).map_err(Self::write_error)?;
		Ok(copy)
	}

	/// makes sure the folders of the app exist inside the git directory
	fn prepare(&self) -> Result<(), JournalError> {
		Self::prepare_folder(&self.folder)?;
		Self::prepare_folder(&self.entries_folder())
	}

	/// makes sure a folder of the app exists, as one that only i can read, also where it came from somewhere else
	/// the folders above it are never made, or this would bring back a repository that has moved away
	pub(crate) fn prepare_folder(folder: &Path) -> Result<(), JournalError> {
		match fs::symlink_metadata(folder) {
			// the entries hold passwords in full, so a folder that came open to others, as from an archive, is closed
			Ok(metadata) if metadata.is_dir() => match metadata.permissions().mode() & 0o077 {
				0 => Ok(()),
				_ => fs::set_permissions(folder, Permissions::from_mode(0o700)).map_err(Self::write_error),
			},
			// a link here would send everything the app writes to another place
			Ok(_) => Err(JournalError::Linked),
			Err(error) if error.kind() == ErrorKind::NotFound => {
				match DirBuilder::new().mode(0o700).create(folder) {
					// another window made it since the look above, and it is looked at like any other
					Err(error) if error.kind() == ErrorKind::AlreadyExists => Self::prepare_folder(folder),
					made => made.map_err(Self::write_error),
				}
			}
			Err(error) => Err(Self::write_error(error)),
		}
	}

	/// the ids of the files of some kinds
	fn files(&self, kinds: &[&str]) -> Result<Vec<u64>, JournalError> {
		let files = match fs::read_dir(self.entries_folder()) {
			Ok(files) => files,
			// a repository where nothing was done yet has no folder
			Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
			Err(error) => return Err(Self::read_error(error)),
		};
		let mut ids = Vec::new();
		for file in files {
			let path = file.map_err(Self::read_error)?.path();
			let is_wanted = path.extension().is_some_and(|extension| kinds.iter().any(|kind| extension == *kind));
			let id = path.file_stem().and_then(|stem| stem.to_str()).and_then(|stem| stem.parse::<u64>().ok());
			ids.extend(id.filter(|_| is_wanted));
		}
		Ok(ids)
	}

	/// the whole entry lands on disk or none of it, also when the power goes
	fn write(&self, entry: &Entry) -> Result<(), JournalError> {
		let json = serde_json::to_vec(entry).map_err(|error| Self::write_error(io::Error::from(error)))?;
		let unfinished = self.file(entry.id, "unfinished");
		// what a write that broke left there is nothing to build on, and a link of this name is removed, not followed
		fs::remove_file(&unfinished).ok();
		let mut file = Self::new_file(&unfinished).map_err(Self::write_error)?;
		file.write_all(&json).map_err(Self::write_error)?;
		file.sync_all().map_err(Self::write_error)?;
		fs::rename(&unfinished, self.file(entry.id, Self::LIVE)).map_err(Self::write_error)?;
		// the new name is only safe once the folder that holds it is on disk too
		let folder = File::open(self.entries_folder()).map_err(Self::write_error)?;
		folder.sync_all().map_err(Self::write_error)
	}

	/// a file that was not there before and that only i can read, which never follows a link that waits in its place
	pub(crate) fn new_file(path: &Path) -> io::Result<File> {
		OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
	}

	fn entries_folder(&self) -> PathBuf {
		self.folder.join("undo")
	}

	fn file(&self, id: u64, kind: &str) -> PathBuf {
		self.entries_folder().join(format!("{id:020}.{kind}"))
	}

	/// when the action of an entry began, which is what its number says
	pub fn moment(id: u64) -> SystemTime {
		UNIX_EPOCH + Duration::from_micros(id)
	}

	fn now() -> u64 {
		let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
		u64::try_from(since_1970.as_micros()).unwrap_or(u64::MAX)
	}

	pub(crate) fn write_error(error: io::Error) -> JournalError {
		JournalError::Write(error.kind())
	}

	fn read_error(error: io::Error) -> JournalError {
		JournalError::Read(error.kind())
	}
}

#[cfg(test)]
impl Journal {
	/// lets an entry that was put away be undone again, as when the app dies right before it goes
	pub fn revive(&self, id: u64) {
		let live = self.file(id, Self::LIVE);
		fs::rename(self.file(id, Self::RETIRED), live).expect("an entry that was put away");
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{
			BranchState, Entry, FileCopy, Journal, JournalError, Kind, ListedStash, Own, RemoteReference, RemoteSetting,
			SectionSetting, State, WorkingCopy,
		},
		crate::{
			git::{IndexEntry, Setting, StagedPath},
			sandbox::Sandbox,
		},
		std::{
			cmp::Reverse,
			env,
			ffi::OsStr,
			fs::{self, File, Permissions},
			hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::Path,
			process::Command,
			sync::Barrier,
			thread,
			time::Duration,
		},
	};

	impl State {
		fn sample(text: &str) -> Self {
			let entry = IndexEntry { mode: String::from("100644"), blob: String::from("abc123"), stage: 0 };
			let path = StagedPath { path: text.as_bytes().to_vec(), committed: None, entries: vec![entry] };
			Self::Index { staged: vec![path], commit: None, file: None }
		}
	}

	impl IndexEntry {
		/// a state in which this entry is staged at a path
		fn at(self, path: &[u8]) -> State {
			let path = StagedPath { path: path.to_vec(), committed: None, entries: vec![self] };
			State::Index { staged: vec![path], commit: None, file: None }
		}
	}

	impl Journal {
		/// every entry that can be undone, newest first
		fn entries(&self) -> Result<Vec<Entry>, JournalError> {
			self.ids()?.into_iter().map(|id| self.read(id)).collect()
		}
	}

	#[test]
	fn begin_test_entry_is_on_disk_before_the_action_and_survives_a_crash() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let begun = journal.begin(Kind::Staged, String::from("Stage file"), State::sample("file")).expect("written");
		// a second journal object stands for the app after a crash
		let after_crash = Journal::new(sandbox.root()).entries().expect("readable");
		assert_eq!(after_crash, std::slice::from_ref(&begun));
		assert_eq!(after_crash[0].after, None, "an action that never finished must not look finished");
		journal.finish(begun, State::sample("after")).expect("written");
		let finished = Journal::new(sandbox.root()).entries().expect("readable");
		assert_eq!(finished[0].after, Some(State::sample("after")));
		assert_eq!(finished.len(), 1);
	}

	#[test]
	fn begin_test_entries_and_their_folders_are_for_my_eyes_only() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let begun = journal
			.begin(Kind::Staged, String::from("Commit with a secret in its subject"), State::sample("file"))
			.expect("written");
		let mode = |path: &str| {
			let metadata = fs::metadata(sandbox.root().join(path)).expect("it exists");
			metadata.permissions().mode() & 0o777
		};
		assert_eq!(mode("gooey"), 0o700);
		assert_eq!(mode("gooey/undo"), 0o700);
		assert_eq!(mode(&format!("gooey/undo/{:020}.json", begun.id)), 0o600);
	}

	#[test]
	fn lock_test_link_in_its_place_is_refused_and_what_it_points_to_is_untouched() {
		let sandbox = Sandbox::new();
		let precious = sandbox.root().join("precious");
		fs::write(&precious, b"nowhere else\n").expect("written");
		// the lock itself is a link
		let planted = sandbox.root().join("planted lock");
		fs::create_dir_all(planted.join("gooey/undo")).expect("folders");
		symlink(&precious, planted.join("gooey/lock")).expect("a link");
		assert_eq!(Journal::new(&planted).lock().map(drop), Err(JournalError::Linked));
		// the folder of the app is a link, and so is the folder of the entries
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a folder");
		for linked in ["gooey", "gooey/undo"] {
			let planted = sandbox.root().join(linked.replace('/', " "));
			fs::create_dir_all(planted.join("gooey")).expect("folders");
			fs::remove_dir(planted.join(linked)).ok();
			symlink(&elsewhere, planted.join(linked)).expect("a link");
			let journal = Journal::new(&planted);
			assert_eq!(journal.lock().map(drop), Err(JournalError::Linked), "{linked}");
			let begun = journal.begin(Kind::Staged, String::from("Stage"), State::sample("file"));
			assert_eq!(begun, Err(JournalError::Linked), "{linked}");
		}
		assert_eq!(fs::read(&precious).expect("readable"), b"nowhere else\n");
		assert_eq!(fs::read_dir(&elsewhere).expect("readable").count(), 0, "something was written through a link");
	}

	#[test]
	fn lock_test_second_taker_waits_until_the_first_lets_go() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let first = journal.lock().expect("locked");
		let second = std::thread::spawn({
			let journal = journal.clone();
			move || journal.lock().map(drop)
		});
		std::thread::sleep(std::time::Duration::from_millis(200));
		assert!(!second.is_finished(), "two changes would run at once");
		drop(first);
		assert_eq!(second.join().expect("no panic"), Ok(()));
	}

	#[test]
	fn is_waited_for_test_only_a_change_that_stands_behind_the_lock_counts_and_only_until_its_turn() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let first = journal.lock().expect("locked");
		assert_eq!(journal.is_waited_for(), Ok(false), "the holder itself");
		let second = std::thread::spawn({
			let journal = journal.clone();
			move || journal.lock()
		});
		let began = std::time::Instant::now();
		while journal.is_waited_for() == Ok(false) {
			assert!(began.elapsed().as_secs() < 60, "never seen");
			std::thread::sleep(std::time::Duration::from_millis(5));
		}
		drop(first);
		let second = second.join().expect("no panic").expect("locked");
		assert_eq!(journal.is_waited_for(), Ok(false), "it has its turn");
		drop(second);
	}

	#[test]
	fn try_lock_test_change_that_is_running_is_never_waited_for_and_never_joined() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let running = journal.lock().expect("locked");
		assert!(matches!(journal.try_lock(), Ok(None)), "two at once");
		drop(running);
		let held = journal.try_lock().expect("a lock that can be asked for");
		assert!(held.is_some(), "nobody holds it");
		assert!(matches!(journal.try_lock(), Ok(None)), "two at once");
		// and what it holds is the lock that every change waits for
		let waiting = std::thread::spawn({
			let journal = journal.clone();
			move || journal.lock().map(drop)
		});
		std::thread::sleep(std::time::Duration::from_millis(200));
		assert!(!waiting.is_finished(), "a change started beside it");
		drop(held);
		assert_eq!(waiting.join().expect("no panic"), Ok(()));
		// a link where the lock belongs is as little followed as by a change
		let precious = sandbox.root().join("precious");
		fs::write(&precious, b"nowhere else\n").expect("written");
		let planted = sandbox.root().join("planted");
		fs::create_dir_all(planted.join("gooey/undo")).expect("folders");
		symlink(&precious, planted.join("gooey/lock")).expect("a link");
		assert!(matches!(Journal::new(&planted).try_lock(), Err(JournalError::Linked)));
		assert_eq!(fs::read(&precious).expect("readable"), b"nowhere else\n");
	}

	#[test]
	fn try_lock_test_lock_that_was_let_go_is_free_at_once_also_while_the_app_starts_programs() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let done = std::sync::atomic::AtomicBool::new(false);
		let mut still_held = 0;
		std::thread::scope(|scope| {
			// a program that is being started has for an instant every file that the app has open
			for _ in 0..4 {
				scope.spawn(|| {
					while !done.load(std::sync::atomic::Ordering::Relaxed) {
						sandbox.git(sandbox.root(), &["version"]);
					}
				});
			}
			for _ in 0..500 {
				let held = journal.lock().expect("locked");
				std::thread::sleep(std::time::Duration::from_micros(300));
				drop(held);
				still_held += usize::from(matches!(journal.try_lock(), Ok(None)));
			}
			done.store(true, std::sync::atomic::Ordering::Relaxed);
		});
		assert_eq!(still_held, 0, "times that a lock nobody holds was not free");
	}

	#[test]
	fn ids_test_newest_first_even_when_started_in_the_same_instant() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let titles = (0..50).map(|number| format!("Action {number}")).collect::<Vec<_>>();
		for title in &titles {
			journal.begin(Kind::Staged, title.clone(), State::sample(title)).expect("written");
		}
		let read = journal.entries().expect("readable").into_iter().map(|entry| entry.title).collect::<Vec<_>>();
		assert_eq!(read, titles.into_iter().rev().collect::<Vec<_>>());
	}

	#[test]
	fn read_test_damaged_entry_is_reported_alone_and_other_files_are_left_alone() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let kept = journal.begin(Kind::Staged, String::from("Kept"), State::sample("kept")).expect("written");
		let folder = sandbox.root().join("gooey/undo");
		fs::write(folder.join("00000000000000000002.unfinished"), b"{}").expect("a write that never finished");
		fs::write(folder.join("notes.txt"), b"not ours").expect("a foreign file");
		fs::write(folder.join("not a number.json"), b"{}").expect("a foreign file");
		assert_eq!(journal.entries().expect("readable"), std::slice::from_ref(&kept));
		// an entry that was damaged after it was written hides nothing, and the entries around it stay readable
		fs::write(folder.join(format!("{:020}.json", kept.id - 1)), b"{\"id\":1,\"at\":17").expect("a damaged entry");
		let next = journal.begin(Kind::Staged, String::from("Next"), State::sample("next")).expect("written");
		assert_eq!(journal.ids(), Ok(vec![next.id, kept.id, kept.id - 1]));
		assert_eq!(journal.read(next.id), Ok(next));
		assert_eq!(journal.read(kept.id - 1), Err(JournalError::Damaged));
		assert!(folder.join("notes.txt").exists() && folder.join("not a number.json").exists());
	}

	#[test]
	fn has_one_name_for_test_the_disk_is_asked_and_nothing_is_left_behind() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let same = |one: &str, other: &str| journal.has_one_name_for(OsStr::new(one), OsStr::new(other));
		assert_eq!(same("caf\u{e9}", "caf\u{e9}"), Ok(true));
		assert_eq!(same("caf\u{e9}", "tea"), Ok(false));
		// whatever this disk says about these two, it says the same in both directions
		assert_eq!(same("caf\u{e9}", "cafe\u{301}"), same("cafe\u{301}", "caf\u{e9}"));
		assert!(!sandbox.root().join("gooey/names").exists());
		// a link that somebody put where the app tries names leads nowhere
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a folder");
		fs::write(elsewhere.join("kept"), b"kept").expect("written");
		symlink(&elsewhere, sandbox.root().join("gooey/names")).expect("a link");
		assert_eq!(same("a\u{e9}", "b\u{e9}"), Ok(false));
		assert_eq!(fs::read(elsewhere.join("kept")).expect("still there"), b"kept");
		assert_eq!(fs::read_dir(&elsewhere).expect("readable").count(), 1);
	}

	#[test]
	fn read_test_copy_that_an_undo_would_make_outside_of_the_files_is_damaged() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		// a repository from somewhere else can bring such an entry along, together with the bytes for the file
		for (path, is_fine) in [
			("deep/file", true),
			("../outside", false),
			("/etc/hosts", false),
			(".git/hooks/post-checkout", false),
			("inner/.GIT/config", false),
			("deep/../../outside", false),
		] {
			let head = State::Head {
				branch: None,
				commit: Some(String::from("abc123")),
				index: Some(String::from("abc123")),
				copies: vec![FileCopy { path: path.as_bytes().to_vec(), bytes: String::from("abc123"), mode: Some(0o755) }],
				along: Vec::new(),
			};
			let entry = journal.begin(Kind::Switched, String::from("Planted"), head);
			let entry = entry.expect("written");
			assert_eq!(journal.read(entry.id).is_ok(), is_fine, "{path}");
		}
	}

	#[test]
	fn read_test_entry_that_says_what_no_entry_of_the_app_says_is_damaged() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let entry = |mode: &str, blob: &str, stage: u8, path: &[u8]| {
			IndexEntry { mode: String::from(mode), blob: String::from(blob), stage }.at(path)
		};
		let head = |branch: &[u8], commit: &str| State::Head {
			branch: Some(branch.to_vec()),
			commit: Some(String::from(commit)),
			index: None,
			copies: Vec::new(),
			along: Vec::new(),
		};
		let branch = |name: &[u8], commit: Option<&str>, setting: &str, value: &[u8]| {
			State::Branches(vec![BranchState {
				name: name.to_vec(),
				commit: commit.map(String::from),
				settings: vec![SectionSetting::recorded(String::from(setting), value)],
			}])
		};
		let working_copy = |commit: &str, index: &str, files: &str, copy: (&[u8], &str)| {
			State::WorkingCopy(WorkingCopy {
				commit: String::from(commit),
				index: String::from(index),
				files: String::from(files),
				copies: vec![FileCopy { path: copy.0.to_vec(), bytes: String::from(copy.1), mode: None }],
			})
		};
		let stashes = |commits: &[&str], words: &[u8], copy: (&[u8], &str)| State::Stashes {
			list: Vec::from_iter(
				commits.iter().map(|commit| ListedStash { commit: String::from(*commit), words: words.to_vec() }),
			),
			copies: vec![FileCopy { path: copy.0.to_vec(), bytes: String::from(copy.1), mode: None }],
			gone: Vec::new(),
			waiting: Vec::new(),
			in_the_way: Vec::new(),
		};
		let waiting = |name: &str, content: &[u8]| State::Stashes {
			list: Vec::new(),
			copies: Vec::new(),
			gone: Vec::new(),
			waiting: vec![(String::from(name), content.to_vec())],
			in_the_way: Vec::new(),
		};
		let applied = |files: &str, index: &str, stash: &str, waits: &str| State::Applied {
			files: Box::new(working_copy(files, "abc123", "abc123", (b"file", "abc123"))),
			index: Some(String::from(index)),
			entries: String::from("abc123"),
			stash: ListedStash { commit: String::from(stash), words: b"words".to_vec() },
			is_listed: true,
			waiting: vec![(String::from(waits), b"abc123\n".to_vec())],
			in_the_way: Vec::new(),
		};
		let signer =
			|line: &[u8]| State::Signer { file: b"/keys/signers".to_vec(), line: line.to_vec(), times: 1, place: Some(0) };
		let fetched = |name: &[u8], commit: &str| State::Fetched(vec![(name.to_vec(), String::from(commit))]);
		let remote = |setting: &[u8], reference: &[u8], commit: &str, points_at: &[u8]| {
			let setting = RemoteSetting { name: setting.to_vec(), value: b"value".to_vec(), secret: None };
			let reference =
				RemoteReference { name: reference.to_vec(), commit: String::from(commit), points_at: points_at.to_vec() };
			State::Remotes {
				names: vec![b"origin".to_vec()],
				settings: vec![setting],
				branches: Vec::new(),
				references: Some(vec![reference]),
			}
		};
		let (of_origin, on_origin) = (&b"remote.origin.url"[..], &b"refs/remotes/origin/main"[..]);
		let tree = |path: &[u8], branch: &[u8], commit: &str, locked: &[u8]| State::Worktree {
			path: path.to_vec(),
			is_there: true,
			branch: Some(branch.to_vec()),
			commit: Some(String::from(commit)),
			locked: Some(locked.to_vec()),
			settings: Vec::new(),
			draft: Default::default(),
		};
		let settings = |name: &[u8], setting: &str, value: &[u8]| State::SubmoduleSettings {
			name: name.to_vec(),
			settings: vec![SectionSetting::recorded(String::from(setting), value)],
		};
		let submodule = |path: &[u8], branch: &[u8], commit: &str, index: &str| State::Submodule {
			path: path.to_vec(),
			checkout: Some(Box::new(State::Head {
				branch: Some(branch.to_vec()),
				commit: Some(String::from(commit)),
				index: Some(String::from(index)),
				copies: Vec::new(),
				along: Vec::new(),
			})),
		};
		let files = |path: &[u8], bytes: &str, link: &[u8], target: &[u8]| State::Files {
			copies: vec![FileCopy { path: path.to_vec(), bytes: String::from(bytes), mode: None }],
			links: vec![(link.to_vec(), target.to_vec())],
		};
		let resolved = |path: &[u8], beside: State| State::Index {
			staged: Vec::new(),
			commit: None,
			file: Some((path.to_vec(), Box::new(beside))),
		};
		// each of these would put words of its own into a git command, a line of its own into a file, or a file
		// into another place
		let planted = [
			resolved(b"../file", files(b"file", "abc123", b"link", b"file")),
			resolved(b".git/config", files(b"file", "abc123", b"link", b"file")),
			resolved(b"file", files(b"../file", "abc123", b"link", b"file")),
			resolved(b"file", files(b"file", "--stdin", b"link", b"file")),
			resolved(b"file", State::sample("file")),
			files(b"../file", "abc123", b"link", b"file"),
			files(b"/file", "abc123", b"link", b"file"),
			files(b"inner/.GIT/config", "abc123", b"link", b"file"),
			files(b"file", "--stdin", b"link", b"file"),
			files(b"file", "abc123", b"../link", b"file"),
			files(b"file", "abc123", b"/link", b"file"),
			files(b"file", "abc123", b".git/hooks", b"file"),
			files(b"file", "abc123", b"", b"file"),
			files(b"file", "abc123", b"link", b""),
			files(b"file", "abc123", b"link", b"file\x00"),
			tree(b"tree", b"refs/heads/main", "abc123", b"why"),
			tree(b"--force", b"refs/heads/main", "abc123", b"why"),
			tree(b"", b"refs/heads/main", "abc123", b"why"),
			tree(b"/tree\x00--force", b"refs/heads/main", "abc123", b"why"),
			tree(b"/tree", b"refs/tags/v1", "abc123", b"why"),
			tree(b"/tree", b"--detach", "abc123", b"why"),
			tree(b"/tree", b"refs/heads/main", "--force", b"why"),
			tree(b"/tree", b"refs/heads/main", "abc123", b"why\x00--force"),
			entry("100644", "abc123 0\tother", 0, b"file"),
			entry("100644 abc 0\tother\x00", "abc123", 0, b"file"),
			entry("100644", "abc123", 9, b"file"),
			entry("100644", "abc123", 0, b"file\x00100644 abc123 0\tother"),
			entry("100644", "", 0, b"file"),
			head(b"refs/remotes/origin/main", "abc123"),
			head(b"refs/heads/main", "--force"),
			head(b"-d", "abc123"),
			branch(b"refs/tags/v1", Some("abc123"), "remote", b"origin"),
			branch(b"-d", Some("abc123"), "remote", b"origin"),
			branch(b"refs/heads/main", Some("--force"), "remote", b"origin"),
			branch(b"refs/heads/main", None, "remote.x", b"origin"),
			branch(b"refs/heads/main", None, "remote=x", b"origin"),
			branch(b"refs/heads/main", None, "", b"origin"),
			branch(b"refs/heads/main", None, "remote", b"origin\x00--global"),
			working_copy("abc123", "--force", "abc123", (b"file", "abc123")),
			working_copy("abc123", "abc123", "HEAD", (b"file", "abc123")),
			working_copy("", "abc123", "abc123", (b"file", "abc123")),
			working_copy("abc123", "abc123", "abc123", (b"file", "refs/heads/main")),
			working_copy("abc123", "abc123", "abc123", (b"", "abc123")),
			working_copy("abc123", "abc123", "abc123", (b"file\x00other", "abc123")),
			stashes(&["abc123", "stash@{0}"], b"words", (b"file", "abc123")),
			stashes(&["--all"], b"words", (b"file", "abc123")),
			stashes(&["abc123"], b"words\x00--all", (b"file", "abc123")),
			stashes(&["abc123"], b"words", (b"file", "refs/heads/main")),
			stashes(&["abc123"], b"words", (b"file\x00other", "abc123")),
			waiting("../outside", b"abc123"),
			waiting("hooks/pre-commit", b"abc123"),
			waiting("CHERRY_PICK_HEAD", b"--stdin"),
			applied("--all", "abc123", "abc123", "MERGE_HEAD"),
			applied("abc123", "--all", "abc123", "MERGE_HEAD"),
			applied("abc123", "abc123", "--all", "MERGE_HEAD"),
			applied("abc123", "abc123", "abc123", "config"),
			State::Tag { name: b"refs/heads/main".to_vec(), object: None },
			State::Tag { name: b"-d".to_vec(), object: None },
			State::Tag { name: b"refs/tags/v1".to_vec(), object: Some(String::from("--force")) },
			settings(b"", "url", b"../lib"),
			settings(b"lib\nother", "url", b"../lib"),
			settings(b"lib\x00other", "url", b"../lib"),
			settings(b"lib", "url.other", b"../lib"),
			settings(b"lib", "", b"../lib"),
			settings(b"lib", "url", b"../lib\x00--global"),
			// a folder that leads out of the repository would have git check something out somewhere else
			submodule(b"../outside", b"refs/heads/main", "abc123", "abc123"),
			submodule(b"/outside", b"refs/heads/main", "abc123", "abc123"),
			submodule(b"inner/../../outside", b"refs/heads/main", "abc123", "abc123"),
			submodule(b"inner/./deeper", b"refs/heads/main", "abc123", "abc123"),
			submodule(b"", b"refs/heads/main", "abc123", "abc123"),
			submodule(b"inner\x00other", b"refs/heads/main", "abc123", "abc123"),
			submodule(b"inner", b"-d", "abc123", "abc123"),
			submodule(b"inner", b"refs/tags/v1", "abc123", "abc123"),
			submodule(b"inner", b"refs/heads/main", "--force", "abc123"),
			submodule(b"inner", b"refs/heads/main", "abc123", "HEAD"),
			// what is checked out in a submodule is a state of its own, and only one kind of state says that
			State::Submodule { path: b"inner".to_vec(), checkout: Some(Box::new(State::Fetched(Vec::new()))) },
			State::Settings(vec![(Setting::SigningKey, vec![b"/key\x00--global".to_vec()])]),
			signer(b"a@b ssh-ed25519 AAAA\n* cert-authority ssh-ed25519 AAAA"),
			fetched(b"HEAD", "abc123"),
			fetched(b"refs/gooey/undo/1", "abc123"),
			fetched(b"refs/heads/main\x00", "abc123"),
			fetched(b"refs/remotes/origin/main", "abc123\x00delete refs/heads/main"),
			// a setting or a reference that belongs to no remote of the entry is not the entry's to write
			remote(b"core.worktree", on_origin, "abc123", b""),
			remote(b"core.hooksPath", on_origin, "abc123", b""),
			remote(b"remote.other.url", on_origin, "abc123", b""),
			remote(b"remote.origin.sub.url", on_origin, "abc123", b""),
			remote(b"remote.origin", on_origin, "abc123", b""),
			remote(b"branch.main.description", on_origin, "abc123", b""),
			remote(b"branch.remote", on_origin, "abc123", b""),
			remote(of_origin, b"refs/heads/main", "abc123", b""),
			remote(of_origin, b"refs/remotes/other/main", "abc123", b""),
			remote(of_origin, b"refs/remotes/origin", "abc123", b""),
			remote(of_origin, b"refs/remotes/origin/main\0abc123\0delete refs/heads/main\0", "abc123", b""),
			remote(of_origin, on_origin, "--force", b""),
			remote(of_origin, on_origin, "abc123", b"refs/heads/main"),
		];
		for state in planted {
			// each state is planted in an entry of the kind it belongs to, so that only its content is wrong
			let (kind, sound) = match state {
				State::Index { .. } => (Kind::Staged, State::sample("file")),
				State::Head { .. } => (Kind::Committed, head(b"refs/heads/main", "abc123")),
				State::Branches(_) => (Kind::Deleted, branch(b"refs/heads/main", Some("abc123"), "remote", b"origin")),
				State::WorkingCopy(_) => (Kind::Discarded, working_copy("abc123", "abc123", "abc123", (b"file", "abc123"))),
				State::Tag { .. } => {
					(Kind::Deleted, State::Tag { name: b"refs/tags/v1".to_vec(), object: Some(String::from("abc123")) })
				}
				State::Stashes { .. } => (Kind::Deleted, stashes(&["abc123"], b"words", (b"file", "abc123"))),
				State::Applied { .. } => (Kind::Applied, applied("abc123", "abc123", "abc123", "MERGE_HEAD")),
				State::Fetched(_) => (Kind::Deleted, fetched(b"refs/remotes/a/b", "abc123")),
				State::Files { .. } => (Kind::Trashed, files(b"file", "abc123", b"link", b"../file")),
				// a file of patterns holds no words for a git command, so none is planted above
				State::Patterns { .. } => (Kind::Ignored, state.clone()),
				State::Settings(_) => (Kind::Configured, State::Settings(vec![(Setting::SigningKey, vec![b"/key".to_vec()])])),
				State::Signer { .. } => (Kind::Deleted, signer(b"a@b ssh-ed25519 AAAA")),
				// its host is refused as it is read, which a test of its own proves
				State::HostKey { .. } => (Kind::Configured, state.clone()),
				State::Remotes { .. } => (Kind::Deleted, remote(of_origin, on_origin, "abc123", b"refs/remotes/origin/next")),
				State::Worktree { .. } => (Kind::Deleted, tree(b"/tree", b"refs/heads/main", "abc123", b"why")),
				State::SubmoduleSettings { .. } => (Kind::Initialized, settings(b"lib", "url", b"../lib")),
				State::Submodule { .. } => (Kind::Updated, submodule(b"inner/deeper", b"refs/heads/main", "abc123", "abc123")),
			};
			let begun = journal.begin(kind, String::from("Planted"), sound.clone()).expect("written");
			assert_eq!(journal.read(begun.id), Ok(begun.clone()), "the entry is sound before it is tampered with");
			let file = sandbox.root().join(format!("gooey/undo/{:020}.json", begun.id));
			let entry = Entry { before: state.clone(), ..begun.clone() };
			fs::write(&file, serde_json::to_vec(&entry).expect("json")).expect("written");
			assert_eq!(journal.read(begun.id), Err(JournalError::Damaged), "{state:?}");
			// and as the state an action is said to have left
			let entry = Entry { after: Some(state.clone()), ..begun.clone() };
			fs::write(&file, serde_json::to_vec(&entry).expect("json")).expect("written");
			assert_eq!(journal.read(begun.id), Err(JournalError::Damaged), "{state:?}");
		}
		// a state of the wrong sort for the kind of action
		let begun = journal.begin(Kind::Staged, String::from("Planted"), State::sample("file")).expect("written");
		let file = sandbox.root().join(format!("gooey/undo/{:020}.json", begun.id));
		for kind in [Kind::Committed, Kind::Switched, Kind::Moved, Kind::Reset, Kind::Initialized, Kind::Updated] {
			let entry = Entry { kind, ..begun.clone() };
			fs::write(&file, serde_json::to_vec(&entry).expect("json")).expect("written");
			assert_eq!(journal.read(begun.id), Err(JournalError::Damaged), "{kind:?}");
		}
		for before in [
			head(b"refs/heads/main", "abc123"),
			State::Settings(vec![(Setting::SigningKey, vec![b"/key".to_vec()])]),
			signer(b"a@b ssh-ed25519 AAAA"),
			remote(of_origin, on_origin, "abc123", b""),
		] {
			let entry = Entry { before, ..begun.clone() };
			fs::write(&file, serde_json::to_vec(&entry).expect("json")).expect("written");
			assert_eq!(journal.read(begun.id), Err(JournalError::Damaged));
		}
		// a working tree is added or removed, and nothing else
		for kind in [Kind::Renamed, Kind::Switched, Kind::Discarded] {
			let entry = Entry { kind, before: tree(b"/tree", b"refs/heads/main", "abc123", b"why"), ..begun.clone() };
			fs::write(&file, serde_json::to_vec(&entry).expect("json")).expect("written");
			assert_eq!(journal.read(begun.id), Err(JournalError::Damaged), "{kind:?}");
		}
		// what a submodule holds is changed by the two kinds of action that are made for it and by no other
		for (kind, before) in [
			(Kind::Updated, settings(b"lib", "url", b"../lib")),
			(Kind::Initialized, submodule(b"inner", b"refs/heads/main", "abc123", "abc123")),
			(Kind::Switched, submodule(b"inner", b"refs/heads/main", "abc123", "abc123")),
			(Kind::Renamed, settings(b"lib", "url", b"../lib")),
		] {
			let entry = Entry { kind, before, ..begun.clone() };
			fs::write(&file, serde_json::to_vec(&entry).expect("json")).expect("written");
			assert_eq!(journal.read(begun.id), Err(JournalError::Damaged), "{kind:?}");
		}
		// an entry under the name of another one
		let first = journal.begin(Kind::Staged, String::from("First"), State::sample("file")).expect("written");
		let second = journal.begin(Kind::Staged, String::from("Second"), State::sample("file")).expect("written");
		let folder = sandbox.root().join("gooey/undo");
		fs::copy(folder.join(format!("{:020}.json", first.id)), folder.join(format!("{:020}.json", second.id)))
			.expect("copied");
		assert_eq!(journal.read(second.id), Err(JournalError::Damaged));
		// a link where an entry should be
		fs::remove_file(folder.join(format!("{:020}.json", second.id))).expect("removed");
		symlink("/dev/zero", folder.join(format!("{:020}.json", second.id))).expect("a link");
		assert_eq!(journal.read(second.id), Err(JournalError::Damaged));
	}

	#[test]
	fn expired_test_only_entries_older_than_two_weeks_retired_or_not() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let fresh = journal.begin(Kind::Staged, String::from("Fresh"), State::sample("fresh")).expect("written");
		let day = 24 * 60 * 60 * 1_000_000;
		let (old, old_and_retired, almost_old) = (fresh.id - 15 * day, fresh.id - 16 * day, fresh.id - 13 * day);
		let folder = sandbox.root().join("gooey/undo");
		for id in [old, old_and_retired, almost_old] {
			let entry = Entry { id, after: Some(State::sample("left")), ..fresh.clone() };
			fs::write(folder.join(format!("{id:020}.json")), serde_json::to_vec(&entry).expect("json")).expect("an entry");
		}
		journal.retire(old_and_retired).expect("retired");
		journal.retire(almost_old).expect("retired");
		let mut expired = journal.expired().expect("readable");
		expired.sort_unstable();
		assert_eq!(expired, [old_and_retired, old]);
		for id in expired {
			journal.remove(id).expect("removed");
		}
		// a retired entry is no longer offered, and stays on disk until it is old
		assert_eq!(journal.ids(), Ok(vec![fresh.id]));
		assert!(folder.join(format!("{almost_old:020}.retired")).exists());
		assert!(!folder.join(format!("{old_and_retired:020}.retired")).exists());
	}

	#[test]
	fn kept_test_retired_entries_count_and_entries_older_than_two_weeks_do_not() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		assert_eq!(journal.kept(), Ok(Vec::new()));
		let fresh = journal.begin(Kind::Staged, String::from("Fresh"), State::sample("fresh")).expect("written");
		let day = 24 * 60 * 60 * 1_000_000;
		let (old, old_and_retired, almost_old, young) =
			(fresh.id - 15 * day, fresh.id - 16 * day, fresh.id - 13 * day, fresh.id - day);
		let folder = sandbox.root().join("gooey/undo");
		for id in [old, old_and_retired, almost_old, young] {
			let entry = Entry { id, after: Some(State::sample("left")), ..fresh.clone() };
			fs::write(folder.join(format!("{id:020}.json")), serde_json::to_vec(&entry).expect("json")).expect("an entry");
		}
		journal.retire(old_and_retired).expect("retired");
		journal.retire(almost_old).expect("retired");
		// a file that is no entry, and the copies of one, are not counted
		fs::write(folder.join(format!("{:020}.unfinished", fresh.id + 1)), b"{}").expect("written");
		journal.keep_copies(young, &[]).expect("kept");
		assert_eq!(journal.kept(), Ok(vec![fresh.id, young, almost_old]));
		// every entry is either still kept or too old, and none is both
		let mut expired = journal.expired().expect("readable");
		expired.sort_unstable();
		assert_eq!(expired, [old_and_retired, old]);
	}

	#[test]
	fn keeping_test_every_entry_is_kept_or_too_old_by_the_chosen_length_and_never_both() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		// one that never ended, as the app leaves it when it stops in the middle
		let fresh = journal.begin(Kind::Staged, String::from("Fresh"), State::sample("fresh")).expect("written");
		assert_eq!(fresh.after, None);
		let day = 24 * 60 * 60 * 1_000_000;
		let ages = [13, 15, 29, 31, 89, 91, 364, 366];
		let folder = sandbox.root().join("gooey/undo");
		let aged = |age: u64, after: Option<State>| {
			let id = fresh.id - age * day;
			let entry = Entry { id, after, ..fresh.clone() };
			fs::write(folder.join(format!("{id:020}.json")), serde_json::to_vec(&entry).expect("json")).expect("an entry");
			id
		};
		for age in ages {
			let id = aged(age, Some(State::sample("left")));
			if age % 2 == 0 {
				journal.retire(id).expect("retired");
			}
		}
		// and one that stopped in the middle longer ago than any choice reaches, which no length lets go of
		let stopped = aged(500, None);
		// without a choice it is the two weeks that it always was
		assert_eq!(journal.expired().map(|expired| expired.len()), Ok(ages.len() - 1));
		for (days, young) in [(14, 1), (30, 3), (90, 5), (365, 7), (400, 8)] {
			let journal = journal.clone().keeping(Duration::from_secs(days * 24 * 60 * 60));
			let (kept, too_old) = ages.split_at(young);
			let ids = |ages: &[u64]| {
				let ids = ages.iter().map(|age| fresh.id - age * day);
				ids.collect::<Vec<_>>()
			};
			let kept = [vec![fresh.id], ids(kept), vec![stopped]].concat();
			assert_eq!(journal.kept(), Ok(kept), "{days}");
			let mut expired = journal.expired().expect("readable");
			expired.sort_unstable_by_key(|id| Reverse(*id));
			assert_eq!(expired, ids(too_old), "{days}");
		}
	}

	#[test]
	fn read_test_names_that_are_not_valid_text_come_back_exactly() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let staged = |path: &[u8]| {
			let path = StagedPath { path: path.to_vec(), committed: None, entries: Vec::new() };
			State::Index { staged: vec![path], commit: None, file: None }
		};
		let (before, after) = (staged(b"caf\xE9 \xFF\n\"quoted\"\\"), staged(b"\xFF\xFE"));
		let begun = journal.begin(Kind::Staged, String::from("Odd names"), before).expect("written");
		journal.finish(begun.clone(), after.clone()).expect("written");
		let branch = |name: &[u8]| State::Head {
			branch: Some(name.to_vec()),
			commit: None,
			index: None,
			copies: Vec::new(),
			along: Vec::new(),
		};
		let switched = journal.begin(Kind::Switched, String::from("Odd branch"), branch(b"refs/heads/feature/\xFF"));
		let switched = switched.expect("written");
		let expected = [switched, Entry { after: Some(after), ..begun }];
		assert_eq!(journal.entries().expect("readable"), expected);
	}

	#[test]
	fn begin_test_failure_to_write_is_an_error_so_the_action_can_be_stopped() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		journal.begin(Kind::Staged, String::from("First"), State::sample("first")).expect("written");
		let folder = sandbox.root().join("gooey/undo");
		fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("read-only folder");
		let refused = journal.begin(Kind::Staged, String::from("Second"), State::sample("second"));
		fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert_eq!(refused, Err(JournalError::Write(ErrorKind::PermissionDenied)));
		assert_eq!(journal.entries().expect("readable").len(), 1);
	}

	#[test]
	fn remove_test_only_the_given_entry_goes() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let first = journal.begin(Kind::Staged, String::from("First"), State::sample("first")).expect("written");
		let second = journal.begin(Kind::Staged, String::from("Second"), State::sample("second")).expect("written");
		journal.remove(second.id).expect("removed");
		assert_eq!(journal.entries().expect("readable"), [first]);
		assert_eq!(journal.remove(second.id), Err(JournalError::Write(ErrorKind::NotFound)));
	}

	#[test]
	fn copied_index_test_copy_is_as_old_as_the_index_or_git_misses_an_edit_of_the_same_second() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("old", &[("file", b"1\n")]);
		let index = folder.join(".git/index");
		let made = |file: &Path| {
			let metadata = file.metadata().expect("a file");
			metadata.modified().expect("a time")
		};
		let long_ago = made(&index) - Duration::from_secs(60);
		let opened = File::options().write(true).open(&index).expect("an index");
		opened.set_modified(long_ago).expect("set");
		let journal = Journal::new(&folder.join(".git"));
		let copy = journal.copied_index(&index).expect("a copy");
		assert_eq!(made(&copy), long_ago);
		assert_eq!(fs::read(&copy).ok(), fs::read(&index).ok());
	}

	#[test]
	fn read_test_branch_that_an_undo_would_move_along_is_a_branch_or_the_entry_is_damaged() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		for (name, commit, is_fine) in [
			(&b"refs/heads/middle"[..], "abc123", true),
			(b"refs/heads/middle", "main", false),
			(b"refs/heads/middle\0abc123\0\0delete refs/heads/main", "abc123", false),
			(b"refs/tags/v1", "abc123", false),
			(b"HEAD", "abc123", false),
		] {
			let head = State::Head {
				branch: None,
				commit: Some(String::from("abc123")),
				index: None,
				copies: Vec::new(),
				along: vec![(name.to_vec(), Some(String::from(commit)))],
			};
			let entry = journal.begin(Kind::Moved, String::from("Planted"), head);
			let entry = entry.expect("written");
			let name = String::from_utf8_lossy(name);
			assert_eq!(journal.read(entry.id).is_ok(), is_fine, "{name:?} {commit}");
		}
	}

	#[test]
	fn of_the_rebase_test_planted_entries_that_lead_around_in_a_circle_come_to_an_end() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let head = State::Head {
			branch: None,
			commit: Some(String::from("abc123")),
			index: None,
			copies: vec![FileCopy { path: b"file".to_vec(), bytes: String::from("abc123"), mode: None }],
			along: Vec::new(),
		};
		let planted = || journal.begin(Kind::Moved, String::from("Planted"), head.clone());
		let mut older = planted().expect("written");
		let mut newer = planted().expect("written");
		older.goes_on_from = Some(newer.id);
		newer.goes_on_from = Some(older.id);
		for entry in [&older, &newer] {
			journal.write(entry).expect("written");
		}
		assert_eq!(journal.of_the_rebase(Some(newer.id)), [newer, older]);
	}

	#[test]
	fn keep_copies_test_bytes_are_for_my_eyes_only_and_go_with_their_entry() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let (kept, other) = (State::sample("kept"), State::sample("other"));
		let kept = journal.begin(Kind::Staged, String::from("Kept"), kept).expect("written");
		let other = journal.begin(Kind::Staged, String::from("Other"), other).expect("written");
		let files = [sandbox.root().join("one"), sandbox.root().join("two")];
		fs::write(&files[0], b"one\r\n\xff").expect("written");
		fs::write(&files[1], b"").expect("written");
		// a file that nobody may write, and that everybody may read
		fs::set_permissions(&files[0], Permissions::from_mode(0o444)).expect("set");
		for entry in [&kept, &other] {
			let copies = journal.keep_copies(entry.id, &files).expect("kept");
			assert_eq!(copies, [journal.copy(entry.id, 0), journal.copy(entry.id, 1)]);
			assert_eq!(fs::read(&copies[0]).expect("readable"), b"one\r\n\xff");
			assert_eq!(fs::read(&copies[1]).expect("readable"), b"");
			let folder = copies[0].parent().expect("a folder");
			let mode = fs::metadata(folder).expect("there").permissions().mode();
			assert_eq!(mode & 0o777, 0o700);
			let mode = fs::metadata(&copies[0]).expect("there").permissions().mode();
			assert_eq!(mode & 0o777, 0o600);
		}
		// a second set under the same entry would mix two states
		assert_eq!(journal.keep_copies(kept.id, &files), Err(JournalError::Write(ErrorKind::AlreadyExists)));
		// retired, an entry goes on keeping its copies, and removed, it takes them along and no others
		journal.retire(kept.id).expect("retired");
		assert!(journal.copy(kept.id, 0).exists());
		journal.remove(kept.id).expect("removed");
		assert!(!journal.copy(kept.id, 0).exists());
		assert!(journal.copy(other.id, 1).exists());
		assert_eq!(journal.entries().expect("readable"), [other]);
	}

	impl Sandbox {
		/// a library that stands in front of the system and writes down every file and folder that is handed to
		/// the drive, and every one after which the drive is told to write out all that it holds
		const LISTENER: &'static str = r#"
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
static void heard(const char *how, int file) {
	char path[1024];
	if (fcntl(file, F_GETPATH, path) == 0) {
		FILE *flushed = fopen(getenv("FLUSHED"), "a");
		fprintf(flushed, "%s %s\n", how, path);
		fclose(flushed);
	}
}
static int handing(int file) {
	heard("handed", file);
	return fsync(file);
}
static int flushing(int file, int command, ...) {
	va_list rest;
	va_start(rest, command);
	void *argument = va_arg(rest, void *);
	va_end(rest);
	if (command == F_FULLFSYNC) {
		heard("flushed", file);
	}
	return fcntl(file, command, argument);
}
__attribute__((used, section("__DATA,__interpose")))
static void *both[] = {(void *)handing, (void *)fsync, (void *)flushing, (void *)fcntl};
"#;

		/// what a test of this file hands to the drive and what it has the drive write out, in the order in
		/// which it does
		/// nothing that a program can read tells bytes on disk from bytes that a power cut takes along, so the test
		/// runs once more with the library that listens
		fn flushed_by(&self, test: &str) -> String {
			let source = self.root().join("listener.c");
			let library = self.root().join("listener.dylib");
			let flushed = self.root().join("flushed");
			fs::write(&source, Self::LISTENER).expect("written");
			let built = Command::new("cc").args(["-dynamiclib", "-o"]).args([&library, &source]).status();
			assert!(built.expect("the compiler starts").success());
			let ran = Command::new(env::current_exe().expect("this program"))
				.args(["--exact", test])
				.env("DYLD_INSERT_LIBRARIES", &library)
				.env("FLUSHED", &flushed)
				.output()
				.expect("the test starts");
			assert!(ran.status.success(), "{ran:?}");
			fs::read_to_string(&flushed).expect("the entries at least are flushed")
		}
	}

	#[test]
	fn keep_copies_test_bytes_and_names_are_on_disk_before_the_action_may_start() {
		let sandbox = Sandbox::new();
		let flushed =
			sandbox.flushed_by("undo::tests::keep_copies_test_bytes_are_for_my_eyes_only_and_go_with_their_entry");
		// what follows the number of the entry in each name, where the folder of the entries has none
		let heard = flushed.lines().filter_map(|line| {
			let (how, path) = line.split_once(' ')?;
			let (_, name) = path.rsplit_once("/undo")?;
			let name = name.trim_start_matches('/');
			Some((how, name.trim_start_matches(|sign: char| sign.is_ascii_digit())))
		});
		// each of the two entries is written first, and then gets its copies: the bytes of both are handed to the
		// drive, which writes out all that it holds when the folder of the copies is flushed, and the folder that
		// holds the name of that one is flushed last, or a power cut takes the copies along with it
		let entry = [("flushed", ".unfinished"), ("flushed", "")];
		let copies = [("handed", ".copies/0"), ("handed", ".copies/1"), ("flushed", ".copies"), ("flushed", "")];
		assert_eq!(heard.collect::<Vec<_>>(), [&entry[..], &entry, &copies, &copies].concat(), "{flushed}");
	}

	#[test]
	fn begin_test_clock_that_went_back_gives_no_entry_the_number_of_a_retired_one() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let begin = |title: &str| {
			let entry = journal.begin(Kind::Staged, String::from(title), State::sample("file"));
			entry.expect("written")
		};
		let ahead = begin("Ahead");
		let folder = sandbox.root().join("gooey/undo");
		let day = 24 * 60 * 60 * 1_000_000;
		let named = |id: u64| folder.join(format!("{id:020}.json"));
		fs::rename(named(ahead.id), named(ahead.id + day)).expect("a day ahead");
		let first = begin("First");
		let file = sandbox.root().join("file");
		fs::write(&file, b"nowhere else\n").expect("written");
		journal.keep_copies(first.id, &[file]).expect("kept");
		journal.retire(first.id).expect("retired");
		let second = begin("Second");
		assert_eq!(second.id, first.id + 1);
		journal.remove(second.id).expect("removed");
		assert_eq!(fs::read(journal.copy(first.id, 0)).ok(), Some(b"nowhere else\n".to_vec()));
		assert_eq!(
			journal.kept_entry(first.id).map(|(entry, is_live)| (entry.title, is_live)),
			Some((String::from("First"), false))
		);
	}

	#[test]
	fn read_test_entry_of_an_older_build_has_no_copy() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let begun = journal.begin(Kind::Staged, String::from("Older"), State::sample("file")).expect("written");
		let file = sandbox.root().join(format!("gooey/undo/{:020}.json", begun.id));
		// what the last version wrote for it, letter by letter
		let state = r#"{"index":{"staged":[{"path":[102,105,108,101],"committed":null,"entries":[{"mode":"100644","blob":"abc123","stage":0}]}],"commit":null}}"#;
		let written = fs::read_to_string(&file).expect("readable");
		assert!(written.contains(state), "{written}");
		assert_eq!(journal.read(begun.id), Ok(begun.clone()));
		assert_eq!(begun.before.copies(), []);
	}

	#[test]
	fn read_test_settings_of_an_older_version_are_read_with_the_password_that_they_hold() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let address = b"https://somebody:HUNTER2@example.com/some.git";
		let state = |settings: Vec<SectionSetting>| State::SubmoduleSettings { name: b"inner".to_vec(), settings };
		let entry = journal.begin(Kind::Initialized, String::from("Older"), state(Vec::new())).expect("written");
		let id = entry.id;
		journal.finish(entry.clone(), state(Vec::new())).expect("written");
		let file = sandbox.root().join("gooey/undo").join(format!("{id:020}.json"));
		let written = fs::read_to_string(&file).expect("readable");
		// a list of the name and the value, and no word about what tells the work of the action from other work
		let listed = format!("\"settings\":[[\"url\",{:?}]]", address).replace(' ', "");
		let older = written.replace("\"settings\":[]", &listed);
		let older = older.replace("\"own\":null,", "");
		assert_ne!(older, written);
		assert!(!older.contains("own"), "{older}");
		fs::write(&file, older).expect("written");
		let found = SectionSetting { name: String::from("url"), value: address.to_vec(), secret: None };
		let read = journal.read(id).expect("readable");
		assert_eq!(read, Entry { before: state(vec![found.clone()]), after: Some(state(vec![found])), ..entry });
		assert!(!read.lacks_a_secret());
	}

	#[test]
	fn recorded_test_password_is_kept_to_the_byte_and_only_what_a_window_shows_has_the_mark() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let state = |settings: Vec<SectionSetting>| State::SubmoduleSettings { name: b"inner".to_vec(), settings };
		for (name, value, shown) in [
			("url", &b"https://somebody:HUNTER2@example.com/some.git"[..], "https://somebody:[removed]@example.com/some.git"),
			("apitoken", b"HUNTER2", "[removed]"),
			("sshcommand", b"GIT_PASSWORD=HUNTER2 ssh", "GIT_PASSWORD=[removed]"),
			// prose, in which such a word hides nothing
			("description", b"token: refresh it", "token: refresh it"),
			("url", b"../plain.git", "../plain.git"),
			("url", b"no text \xff", "no text \u{fffd}"),
		] {
			let setting = SectionSetting::recorded(String::from(name), value);
			assert_eq!(setting.value, value, "{name}");
			assert_eq!(setting.shown().to_string(), shown, "{name}");
			let entry = journal.begin(Kind::Initialized, String::from("Kept"), state(Vec::new())).expect("written");
			let id = entry.id;
			journal.finish(entry, state(vec![setting.clone()])).expect("written");
			let read = journal.read(id).expect("readable");
			assert_eq!(read.after, Some(state(vec![setting])), "{name}");
			assert!(!read.lacks_a_secret(), "{name}");
		}
	}

	#[test]
	fn lacks_a_secret_test_entry_that_an_older_version_wrote_with_a_mark_for_a_password_is_told_apart() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let marked = b"https://somebody:[removed]@example.com/some.git";
		let section = |secret| SectionSetting { name: String::from("url"), value: marked.to_vec(), secret };
		let of_a_remote = |secret| RemoteSetting { name: b"remote.origin.url".to_vec(), value: marked.to_vec(), secret };
		let branch = |secret| {
			State::Branches(vec![BranchState {
				name: b"refs/heads/topic".to_vec(),
				commit: None,
				settings: vec![section(secret)],
			}])
		};
		let submodule = |secret| State::SubmoduleSettings { name: b"inner".to_vec(), settings: vec![section(secret)] };
		let tree = |secret| State::Worktree {
			path: b"/tree".to_vec(),
			is_there: false,
			branch: None,
			commit: None,
			locked: None,
			settings: vec![section(secret)],
			draft: Default::default(),
		};
		let remote = |secret| State::Remotes {
			names: vec![b"origin".to_vec()],
			settings: vec![of_a_remote(secret)],
			branches: Vec::new(),
			references: None,
		};
		let kinds = [Kind::Created, Kind::Initialized, Kind::Created, Kind::Configured];
		for (number, kind) in kinds.into_iter().enumerate() {
			let state = |secret| match number {
				0 => branch(secret),
				1 => submodule(secret),
				2 => tree(secret),
				_ => remote(secret),
			};
			// the mark is where the action began, where it ended, and in neither
			for (before, after, lacks) in [(Some(7), None, true), (None, Some(7), true), (None, None, false)] {
				let entry = journal.begin(kind, String::from("Older"), state(before)).expect("written");
				let id = entry.id;
				journal.finish(entry, state(after)).expect("written");
				let read = journal.read(id).expect("readable");
				assert_eq!(read.lacks_a_secret(), lacks, "{number}: {before:?}");
				// writing the entry anew, as joining steps does, must not make a value of the mark
				journal.split(id - 1).expect("written");
				let again = journal.read(id).expect("readable");
				assert_eq!(again.lacks_a_secret(), lacks, "{number}: {before:?}");
			}
		}
		// and in what the settings said before a branch was made
		let entry = journal.begin(Kind::Staged, String::from("Older"), State::sample("file")).expect("written");
		let id = entry.id;
		let entry = Entry { own: Some(Own::Settings(vec![section(Some(7))])), ..entry };
		journal.finish(entry, State::sample("left")).expect("written");
		assert!(journal.read(id).expect("readable").lacks_a_secret());
	}

	#[test]
	fn filled_from_test_mark_gets_only_the_value_that_has_its_number_and_is_never_left_where_it_would_be_written() {
		let numbers = BuildHasherDefault::<DefaultHasher>::default();
		let password = &b"https://somebody:HUNTER2@example.com/some.git"[..];
		let marked = "https://somebody:[removed]@example.com/some.git";
		let plain = |name: &str, value: &[u8]| SectionSetting::recorded(String::from(name), value);
		let old =
			|name: &str| SectionSetting { secret: Some(numbers.hash_one(password)), ..plain(name, marked.as_bytes()) };
		let branch = |name: &str, settings| {
			State::Branches(vec![BranchState { name: format!("refs/heads/{name}").into_bytes(), commit: None, settings }])
		};
		let entry = |before, after| Entry {
			id: 1,
			kind: Kind::Renamed,
			title: String::from("Older"),
			before,
			after: Some(after),
			beside: Vec::new(),
			own: None,
			goes_on_from: None,
			part_of: None,
			lines: Vec::new(),
		};
		// the password stands under another name now, as after a rename, and both marks get it
		let merge = plain("merge", b"refs/heads/main");
		let renamed = entry(
			branch("other", vec![old("pushremote"), merge.clone()]),
			branch("topic", vec![old("pushremote"), merge.clone()]),
		);
		let now = branch("topic", vec![plain("pushremote", password), merge.clone()]);
		let whole = entry(branch("other", vec![plain("pushremote", password), merge.clone()]), now.clone());
		assert_eq!(renamed.filled_from(&now), (whole, Vec::new()));
		// the password went with the branch, so the setting is taken out and named, and the others stay
		let description = plain("description", b"mine");
		let gone = branch("other", Vec::new());
		let deleted = entry(branch("other", vec![old("remote"), description.clone()]), gone.clone());
		let (filled, left_out) = deleted.filled_from(&gone);
		assert_eq!(filled, entry(branch("other", vec![description]), gone.clone()));
		assert_eq!(left_out, [(b"remote".to_vec(), String::from(marked))]);
		// another password under the same name leaves the same mark, and is not the one that the action left
		let other = branch("topic", vec![plain("pushremote", b"https://somebody:HUNTER3@example.com/some.git")]);
		let changed = entry(gone.clone(), branch("topic", vec![old("pushremote")]));
		assert_eq!(changed.filled_from(&other), (changed.clone(), Vec::new()));
		assert!(changed.filled_from(&other).0.lacks_a_secret());
		// a setting of a remote is written back name by name, so its mark stays, and so does one that stood under
		// the name of a new branch
		let of_a_remote =
			|settings| State::Remotes { names: vec![b"origin".to_vec()], settings, branches: Vec::new(), references: None };
		let address = RemoteSetting {
			name: b"remote.origin.url".to_vec(),
			value: marked.as_bytes().to_vec(),
			secret: Some(numbers.hash_one(password)),
		};
		let edited = of_a_remote(vec![RemoteSetting::recorded(b"remote.origin.url".to_vec(), b"../plain.git")]);
		let edit = entry(of_a_remote(vec![address]), edited.clone());
		assert_eq!(edit.filled_from(&edited), (edit.clone(), Vec::new()));
		let made = Entry {
			own: Some(Own::Settings(vec![old("pushremote")])),
			..entry(State::sample("file"), State::sample("left"))
		};
		let found = made.filled_from(&State::sample("left"));
		assert_eq!(found, (made, Vec::new()));
	}

	#[test]
	fn begin_test_folders_that_came_open_to_others_are_closed_before_an_entry_is_written() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		// as an archive or a copy by hand can leave them
		fs::create_dir_all(sandbox.root().join("gooey/undo")).expect("folders");
		for folder in ["gooey", "gooey/undo"] {
			let open = Permissions::from_mode(0o755);
			fs::set_permissions(sandbox.root().join(folder), open).expect("opened");
		}
		let begun = journal.begin(Kind::Staged, String::from("Kept"), State::sample("file")).expect("written");
		let mode = |path: &str| {
			let metadata = fs::metadata(sandbox.root().join(path)).expect("it exists");
			metadata.permissions().mode() & 0o777
		};
		assert_eq!(mode("gooey"), 0o700);
		assert_eq!(mode("gooey/undo"), 0o700);
		assert_eq!(mode(&format!("gooey/undo/{:020}.json", begun.id)), 0o600);
		// an entry that is written anew stays for my eyes only
		journal.finish(begun.clone(), State::sample("after")).expect("written");
		assert_eq!(mode(&format!("gooey/undo/{:020}.json", begun.id)), 0o600);
	}

	#[test]
	fn finish_test_write_that_was_cut_off_before_does_not_stand_in_the_way_of_the_next() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let entry = journal.begin(Kind::Staged, String::from("Cut off"), State::sample("file")).expect("written");
		let id = entry.id;
		let folder = sandbox.root().join("gooey/undo");
		let json = fs::read(folder.join(format!("{id:020}.json"))).expect("readable");
		let unfinished = folder.join(format!("{id:020}.unfinished"));
		fs::write(&unfinished, &json[..json.len() / 2]).expect("written");
		assert_eq!(journal.finish(entry, State::sample("left")), Ok(()));
		let read = journal.read(id).expect("readable");
		assert_eq!(read.after, Some(State::sample("left")));
		// a link under that name is removed and never written through
		let precious = sandbox.root().join("precious");
		fs::write(&precious, b"nowhere else\n").expect("written");
		symlink(&precious, &unfinished).expect("a link");
		assert_eq!(journal.finish(read, State::sample("again")), Ok(()));
		assert_eq!(fs::read(&precious).ok(), Some(b"nowhere else\n".to_vec()));
		// and what one more cut left goes with the entry
		fs::write(&unfinished, &json[..json.len() / 2]).expect("written");
		assert_eq!(journal.remove(id), Ok(()));
		let left = Sandbox::names_in(&folder);
		let number = format!("{id:020}");
		assert!(left.iter().all(|name| !name.to_string_lossy().starts_with(&number)), "{left:?}");
	}

	#[test]
	fn begin_test_planted_entry_with_the_last_number_there_is_refuses_the_action() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let begin = || journal.begin(Kind::Staged, String::from("Next"), State::sample("file"));
		begin().expect("written");
		let folder = sandbox.root().join("gooey/undo");
		fs::write(folder.join("18446744073709551615.json"), "{}").expect("planted");
		let start = Sandbox::names_in(&folder);
		assert_eq!(begin(), Err(JournalError::Damaged));
		assert_eq!(Sandbox::names_in(&folder), start);
	}

	#[test]
	fn read_test_words_of_an_action_that_git_could_never_have_said_are_damaged() {
		let sandbox = Sandbox::new();
		let journal = Journal::new(sandbox.root());
		let setting = |name: &str, value: &[u8]| Own::Settings(vec![SectionSetting::recorded(String::from(name), value)]);
		for (own, is_fine) in [
			(Own::Tree(String::from("abc123")), true),
			(Own::Tree(String::from("--reset")), false),
			(setting("description", b"mine"), true),
			(setting("x.y", b"mine"), false),
			(setting("", b"mine"), false),
			(setting("description", b"mine\0--unset"), false),
		] {
			let entry = journal.begin(Kind::Staged, String::from("Planted"), State::sample("file")).expect("written");
			let id = entry.id;
			let said = format!("{own:?}");
			let entry = Entry { own: Some(own), ..entry };
			journal.finish(entry, State::sample("file")).expect("written");
			assert_eq!(journal.read(id).is_ok(), is_fine, "{said}");
		}
	}

	#[test]
	fn lock_file_test_first_actions_of_two_windows_at_once_both_get_their_turn() {
		for round in 0..100 {
			let sandbox = Sandbox::new();
			let journal = Journal::new(sandbox.root());
			let together = Barrier::new(2);
			thread::scope(|scope| {
				let window = || {
					together.wait();
					journal.lock().map(drop)
				};
				for asked in [scope.spawn(window), scope.spawn(window)] {
					let asked = asked.join().expect("no panic");
					assert_eq!(asked, Ok(()), "round {round}");
				}
			});
		}
	}
}
