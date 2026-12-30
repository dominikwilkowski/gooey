use {
	super::{Commit, Field, Repository},
	std::{
		ffi::OsString,
		fmt::{self, Display, Formatter},
		path::{Path, PathBuf},
	},
};

/// how one side of a file, staged or not staged, differs from what it is compared with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
	Modified,
	TypeChanged,
	Added,
	Deleted,
	Renamed,
	Copied,
}

/// why git could not merge a file by itself
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
	BothModified,
	BothAdded,
	BothDeleted,
	AddedByUs,
	AddedByThem,
	DeletedByUs,
	DeletedByThem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
	Changed { staged: Option<Change>, unstaged: Option<Change> },
	Conflicted(Conflict),
	Untracked,
}

impl FileState {
	/// what a file has whose conflict was solved with what the commit holds, which git has nothing to say about
	pub const UNCHANGED: Self = Self::Changed { staged: None, unstaged: None };

	/// whether the index holds a change of the file that the next commit would take
	pub fn has_staged(self) -> bool {
		matches!(self, Self::Changed { staged: Some(_), .. })
	}

	/// whether the file can be staged without saying more than that: a file in conflict is left out,
	/// because staging it tells git that the conflict is solved
	pub fn has_unstaged(self) -> bool {
		matches!(self, Self::Untracked | Self::Changed { unstaged: Some(_), .. })
	}

	/// whether the commit that is checked out has no such file, also where only the name is staged so far
	/// a new name that is staged is told by where the file came from, and the sides of a conflict have commits of it
	pub fn is_new(self) -> bool {
		matches!(
			self,
			Self::Untracked
				| Self::Changed { staged: Some(Change::Added | Change::Copied), .. }
				| Self::Changed { staged: None, unstaged: Some(Change::Added | Change::Copied | Change::Renamed) }
		)
	}

	/// whether the next commit takes the file as it is in the folder, which is when its box is ticked
	pub fn is_staged_whole(self) -> bool {
		self.has_staged() && !self.has_unstaged()
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
	pub path: PathBuf,
	/// where a renamed or copied file came from
	pub original: Option<PathBuf>,
	pub state: FileState,
	/// whether a repository of its own stands there, or stood there, whose files are not files of this one
	pub submodule: bool,
	/// whether git found no file on the disk, which for one in conflict its state doesn't say
	pub is_gone: bool,
}

impl FileStatus {
	/// what lists of files are sorted by: the name, whatever the case
	pub fn by_name(path: &Path) -> String {
		path.to_string_lossy().to_lowercase()
	}

	/// the names under which the staged change of the file is in the index: a renamed file has two of them,
	/// while the source of a copy is a file of its own with changes of its own
	pub fn staged_names(&self) -> impl Iterator<Item = &PathBuf> {
		let renamed = matches!(self.state, FileState::Changed { staged: Some(Change::Renamed), .. });
		self.original.iter().filter(move |_| renamed).chain([&self.path])
	}

	/// the name under which the commits have the file, which is still the old one while a new name is only
	/// staged, so that is where its history is
	pub fn committed_name(&self) -> &PathBuf {
		self.staged_names().next().unwrap_or(&self.path)
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Head {
	/// a branch without a commit yet, as in a new repository
	Unborn {
		branch: OsString,
	},
	Branch {
		branch: OsString,
		commit: String,
	},
	Detached {
		commit: String,
	},
}

/// what is checked out in words: the name of the branch, or the start of the hash without one
impl Display for Head {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Unborn { branch } | Self::Branch { branch, .. } => {
				write!(formatter, "{}", branch.display())
			}
			Self::Detached { commit } => write!(formatter, "{} (detached)", Commit::short(commit)),
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
	pub name: OsString,
	/// commits to push and to pull, missing when the upstream branch no longer exists
	pub ahead_behind: Option<(usize, usize)>,
}

/// what git answers to the status options below
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
	pub head: Head,
	pub upstream: Option<Upstream>,
	pub stashes: usize,
	pub files: Vec<FileStatus>,
}

impl Status {
	pub const OPTIONS: [&'static str; 7] = [
		"status",
		"--porcelain=v2",
		"--branch",
		"--show-stash",
		"--untracked-files=all",
		// what happens inside a submodule is shown when it is opened by itself, and its own config stays out of this
		"--ignore-submodules=dirty",
		"-z",
	];

	/// the mode that git gives a file where there is none
	const NO_FILE: &'static [u8] = b"000000";

	pub fn parse(output: &[u8]) -> Option<Self> {
		let mut records = output.split(|byte| *byte == 0).filter(|record| !record.is_empty());
		let (mut commit, mut branch, mut upstream, mut ahead_behind) = (None, None, None, None);
		let mut stashes = 0;
		let mut files = Vec::new();
		while let Some(record) = records.next() {
			let (kind, rest) = record.split_at_checked(2)?;
			match kind {
				b"# " => {
					let (name, value) = Field::split_once(rest, b" ")?;
					match name {
						b"branch.oid" => commit = Some(value),
						b"branch.head" => branch = Some(value),
						b"branch.upstream" => upstream = Some(value),
						b"branch.ab" => ahead_behind = Some(Self::ahead_behind(value)?),
						b"stash" => stashes = Field::number(value)?,
						// git may add headers, and one we don't know is no reason to show no status at all
						_ => {}
					}
				}
				b"1 " => files.push(Self::changed(rest, 7, None)?),
				b"2 " => files.push(Self::changed(rest, 8, Some(records.next()?))?),
				b"u " => files.push(Self::conflicted(rest)?),
				b"? " => files.push(FileStatus {
					path: Repository::path(rest),
					original: None,
					state: FileState::Untracked,
					submodule: false,
					is_gone: false,
				}),
				_ => return None,
			}
		}
		let commit = commit?;
		let branch = branch?;
		let head = match (commit, branch) {
			(b"(initial)", branch) => Head::Unborn { branch: Field::name(branch)? },
			(commit, b"(detached)") => Head::Detached { commit: Field::hash(commit)? },
			(commit, branch) => Head::Branch { branch: Field::name(branch)?, commit: Field::hash(commit)? },
		};
		let upstream = match upstream {
			Some(name) => Some(Upstream { name: Field::name(name)?, ahead_behind }),
			None => None,
		};
		Some(Self { head, upstream, stashes, files })
	}

	/// an ordinary or renamed entry, where the path follows a fixed number of fields
	fn changed(rest: &[u8], fields_before_path: usize, original: Option<&[u8]>) -> Option<FileStatus> {
		let mut fields = rest.splitn(fields_before_path + 1, |byte| *byte == b' ');
		let (staged, unstaged) = match fields.next() {
			Some([staged, unstaged]) => (Self::change(*staged)?, Self::change(*unstaged)?),
			_ => return None,
		};
		// git marks a submodule with this letter, whichever of head, index and folder has it
		let submodule = fields.next()?.starts_with(b"S");
		let is_gone = fields.nth(2)? == Self::NO_FILE;
		let path = fields.nth(fields_before_path - 5).filter(|path| !path.is_empty())?;
		Some(FileStatus {
			path: Repository::path(path),
			original: original.map(Repository::path),
			state: FileState::Changed { staged, unstaged },
			submodule,
			is_gone,
		})
	}

	/// an unmerged entry, where the path follows nine fields
	fn conflicted(rest: &[u8]) -> Option<FileStatus> {
		let mut fields = rest.splitn(10, |byte| *byte == b' ');
		let conflict = match fields.next() {
			Some(b"UU") => Conflict::BothModified,
			Some(b"AA") => Conflict::BothAdded,
			Some(b"DD") => Conflict::BothDeleted,
			Some(b"AU") => Conflict::AddedByUs,
			Some(b"UA") => Conflict::AddedByThem,
			Some(b"DU") => Conflict::DeletedByUs,
			Some(b"UD") => Conflict::DeletedByThem,
			_ => return None,
		};
		let submodule = fields.next()?.starts_with(b"S");
		let is_gone = fields.nth(3)? == Self::NO_FILE;
		let path = fields.nth(3).filter(|path| !path.is_empty())?;
		Some(FileStatus {
			path: Repository::path(path),
			original: None,
			state: FileState::Conflicted(conflict),
			submodule,
			is_gone,
		})
	}

	fn change(letter: u8) -> Option<Option<Change>> {
		Some(Some(match letter {
			b'.' => return Some(None),
			b'M' => Change::Modified,
			b'T' => Change::TypeChanged,
			b'A' => Change::Added,
			b'D' => Change::Deleted,
			b'R' => Change::Renamed,
			b'C' => Change::Copied,
			_ => return None,
		}))
	}

	/// `+ahead -behind`
	fn ahead_behind(value: &[u8]) -> Option<(usize, usize)> {
		let (ahead, behind) = Field::split_once(value, b" ")?;
		let ahead = ahead.strip_prefix(b"+")?;
		let behind = behind.strip_prefix(b"-")?;
		Some((Field::number(ahead)?, Field::number(behind)?))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Change, Conflict, FileState, FileStatus, Head, Status, Upstream},
		crate::{
			command::{Effect, Invocation},
			git::Search,
			sandbox::{Random, Sandbox},
		},
		std::{
			ffi::{OsStr, OsString},
			fs,
			os::unix::{
				ffi::{OsStrExt, OsStringExt},
				fs::{PermissionsExt, symlink},
			},
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		fn status(&self, folder: &Path) -> Status {
			smol::block_on(self.open(folder).status()).expect("status is readable")
		}

		fn state_of(&self, folder: &Path, path: &str) -> FileState {
			let status = self.status(folder);
			let file = status.files.iter().find(|file| file.path == Path::new(path));
			file.unwrap_or_else(|| panic!("{path} is missing from {:?}", status.files)).state
		}
	}

	impl FileState {
		fn staged(change: Change) -> Self {
			Self::Changed { staged: Some(change), unstaged: None }
		}

		fn unstaged(change: Change) -> Self {
			Self::Changed { staged: None, unstaged: Some(change) }
		}
	}

	#[test]
	fn staged_names_test_source_of_a_copy_is_not_one_of_the_names() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("copies");
		let content = "long enough\nfor git to see\nthat it is the same file\n";
		sandbox.commit(&folder, "source", content);
		// my own settings can make git look for copies, which the status then reports like renames
		sandbox.git(&folder, &["config", "status.renames", "copies"]);
		fs::write(folder.join("copy"), content).expect("write");
		fs::write(folder.join("source"), format!("{content}changed\n")).expect("write");
		sandbox.git(&folder, &["add", "--all"]);
		let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
		let copy = status.files.iter().find(|file| file.path == Path::new("copy")).expect("listed");
		assert_eq!(copy.staged_names().collect::<Vec<_>>(), [Path::new("copy")], "{copy:?}");
		// a renamed file is in the index under both names
		sandbox.git(&folder, &["commit", "--quiet", "--message=copy"]);
		fs::rename(folder.join("copy"), folder.join("moved")).expect("rename");
		sandbox.git(&folder, &["add", "--all"]);
		let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
		let moved = status.files.iter().find(|file| file.path == Path::new("moved")).expect("listed");
		assert_eq!(moved.staged_names().collect::<Vec<_>>(), [Path::new("copy"), Path::new("moved")]);
	}

	#[test]
	fn committed_name_test_file_staged_under_a_new_name_has_its_history_under_the_old_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("renamed");
		let content = "long enough\nfor git to see\nthat it is the same file\n";
		sandbox.commit(&folder, "old name", content);
		let source = "other lines\nof a file\nthat is copied\n";
		sandbox.commit(&folder, "source", source);
		// my own settings can make git look for copies, which the status then reports like renames
		sandbox.git(&folder, &["config", "status.renames", "copies"]);
		sandbox.git(&folder, &["mv", "--", "old name", "-new\nname"]);
		fs::write(folder.join("copy"), source).expect("write");
		fs::write(folder.join("source"), format!("{source}changed\n")).expect("write");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("unknown"), "new\n").expect("write");
		let status = sandbox.status(&folder);
		let names = status.files.iter();
		let names = names.map(|file| (file.path.as_path(), file.committed_name().as_path()));
		// a copy is a new file, and the history of its source is not its own
		assert_eq!(
			names.collect::<Vec<_>>(),
			[
				(Path::new("-new\nname"), Path::new("old name")),
				(Path::new("copy"), Path::new("copy")),
				(Path::new("source"), Path::new("source")),
				(Path::new("unknown"), Path::new("unknown")),
			]
		);
		assert_eq!(status.files[1].original, Some(PathBuf::from("source")));
		// no commit has the new name yet, so the history of the file is found under the old one alone
		let repository = sandbox.open(&folder);
		for (name, commits) in [("old name", 1), ("-new\nname", 0)] {
			let search = Search::File(PathBuf::from(name));
			let found = smol::block_on(repository.search(&search, 0, 10)).expect("a list");
			assert_eq!(found.len(), commits, "{name:?}");
		}
	}

	#[test]
	fn parse_test_new_repository_without_commits() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("empty");
		let expected =
			Status { head: Head::Unborn { branch: OsString::from("main") }, upstream: None, stashes: 0, files: Vec::new() };
		assert_eq!(sandbox.status(&repository), expected);
	}

	#[test]
	fn parse_test_names_that_break_naive_parsers() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("names");
		let names = [
			"with space",
			" leading and trailing ",
			"line\nbreak",
			"tab\there",
			"-leading-dash",
			"--option=like",
			"ünï cödé 日本語 🙂",
			"quote\"and'apostrophe",
			"back\\slash",
			"arrow -> target",
			"1 .M N... 100644 100644 100644 fake entry",
			"? question",
			"# branch.oid fake",
		];
		for name in names {
			fs::write(repository.join(name), "content").expect("the file system takes the name");
		}
		let mut expected = names.map(|name| FileStatus {
			path: PathBuf::from(name),
			original: None,
			state: FileState::Untracked,
			submodule: false,
			is_gone: false,
		});
		expected.sort_by(|one, other| one.path.cmp(&other.path));
		let mut files = sandbox.status(&repository).files;
		files.sort_by(|one, other| one.path.cmp(&other.path));
		assert_eq!(files, expected);
	}

	#[test]
	fn parse_test_name_that_is_not_valid_text() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("invalid");
		// macos refuses such a file name, but a repository made on linux can hold one, so it goes straight into the index
		let blob = sandbox
			.run(Invocation::git(Effect::Writes, &repository, &["hash-object", "-w", "--stdin"]).input(b"content".to_vec()));
		let mut entry = format!("100644,{},", String::from_utf8_lossy(&blob.output).trim_end()).into_bytes();
		entry.extend_from_slice(b"caf\xE9 \xFF\xFE");
		let added = sandbox.run(
			Invocation::git(Effect::Writes, &repository, &["update-index", "--add"])
				.option("--cacheinfo", OsString::from_vec(entry)),
		);
		assert!(added.succeeded(), "{}", String::from_utf8_lossy(&added.errors));
		let files = sandbox.status(&repository).files;
		assert_eq!(files.len(), 1);
		assert_eq!(files[0].path.as_os_str().as_bytes(), b"caf\xE9 \xFF\xFE");
		assert_eq!(files[0].state, FileState::Changed { staged: Some(Change::Added), unstaged: Some(Change::Deleted) });
	}

	#[test]
	fn parse_test_staged_and_unstaged_changes_of_one_file() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("both");
		sandbox.commit(&repository, "file", "one\n");
		fs::write(repository.join("file"), "two\n").expect("write");
		sandbox.git(&repository, &["add", "file"]);
		assert_eq!(sandbox.state_of(&repository, "file"), FileState::staged(Change::Modified));
		fs::write(repository.join("file"), "three\n").expect("write");
		let both = FileState::Changed { staged: Some(Change::Modified), unstaged: Some(Change::Modified) };
		assert_eq!(sandbox.state_of(&repository, "file"), both);
	}

	#[test]
	fn parse_test_rename_keeps_both_names() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("rename");
		sandbox.commit(&repository, "old name", "some content that is long enough to be recognized\n");
		sandbox.git(&repository, &["mv", "old name", "new\nname"]);
		let files = sandbox.status(&repository).files;
		let expected = FileStatus {
			path: PathBuf::from("new\nname"),
			original: Some(PathBuf::from("old name")),
			state: FileState::staged(Change::Renamed),
			submodule: false,
			is_gone: false,
		};
		assert_eq!(files, [expected]);
	}

	#[test]
	fn parse_test_deletions_mode_and_type_changes() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("kinds");
		for file in ["removed", "staged removal", "executable", "becomes link", "added"] {
			fs::write(repository.join(file), file).expect("write");
		}
		sandbox.git(&repository, &["add", "removed", "staged removal", "executable", "becomes link"]);
		sandbox.git(&repository, &["commit", "--quiet", "--message=commit"]);
		fs::remove_file(repository.join("removed")).expect("remove");
		sandbox.git(&repository, &["rm", "--quiet", "staged removal"]);
		fs::set_permissions(repository.join("executable"), fs::Permissions::from_mode(0o755)).expect("chmod");
		fs::remove_file(repository.join("becomes link")).expect("remove");
		symlink("executable", repository.join("becomes link")).expect("symlink");
		sandbox.git(&repository, &["add", "added"]);
		for (file, expected) in [
			("removed", FileState::unstaged(Change::Deleted)),
			("staged removal", FileState::staged(Change::Deleted)),
			("executable", FileState::unstaged(Change::Modified)),
			("becomes link", FileState::unstaged(Change::TypeChanged)),
			("added", FileState::staged(Change::Added)),
		] {
			assert_eq!(sandbox.state_of(&repository, file), expected, "{file}");
		}
	}

	#[test]
	fn parse_test_merge_conflicts() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("conflict");
		sandbox.commit(&repository, "both", "base\n");
		sandbox.commit(&repository, "gone here", "base\n");
		sandbox.commit(&repository, "gone there", "base\n");
		sandbox.git(&repository, &["switch", "--quiet", "--create", "other"]);
		sandbox.commit(&repository, "both", "theirs\n");
		sandbox.commit(&repository, "gone here", "theirs\n");
		sandbox.git(&repository, &["rm", "--quiet", "gone there"]);
		sandbox.commit(&repository, "added twice", "theirs\n");
		sandbox.git(&repository, &["switch", "--quiet", "main"]);
		sandbox.commit(&repository, "both", "ours\n");
		sandbox.git(&repository, &["rm", "--quiet", "gone here"]);
		sandbox.commit(&repository, "gone there", "ours\n");
		sandbox.commit(&repository, "added twice", "ours\n");
		let merge = sandbox.run(Invocation::git(Effect::Writes, &repository, &["merge", "other"]));
		assert_eq!(merge.exit, Some(1), "the merge must stop with conflicts");
		for (file, conflict) in [
			("both", Conflict::BothModified),
			("gone here", Conflict::DeletedByUs),
			("gone there", Conflict::DeletedByThem),
			("added twice", Conflict::BothAdded),
		] {
			assert_eq!(sandbox.state_of(&repository, file), FileState::Conflicted(conflict), "{file}");
		}
	}

	#[test]
	fn parse_test_file_is_gone_only_where_the_disk_has_none_whatever_became_of_it_in_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("gone");
		let long = "some content that is long enough to be recognized\n";
		for file in ["edited", "removed", "replaced", "deleted there", "untracked", "unstaged"] {
			sandbox.commit(&folder, file, "base\n");
		}
		for file in ["moved twice", "moved"] {
			sandbox.commit(&folder, file, &format!("{file}: {long}"));
		}
		sandbox.git(&folder, &["switch", "--quiet", "--create", "other"]);
		sandbox.git(&folder, &["rm", "--quiet", "deleted there"]);
		sandbox.git(&folder, &["mv", "moved twice", "their name"]);
		for file in ["edited", "removed", "replaced"] {
			sandbox.commit(&folder, file, "theirs\n");
		}
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		sandbox.git(&folder, &["mv", "moved twice", "my name"]);
		for file in ["edited", "removed", "replaced", "deleted there"] {
			sandbox.commit(&folder, file, "mine\n");
		}
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "other"]);
		assert_eq!(sandbox.run(merge).exit, Some(1), "a conflict");
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "untracked"]);
		sandbox.git(&folder, &["mv", "moved", "moved and removed"]);
		for file in ["removed", "replaced", "unstaged", "moved and removed"] {
			fs::remove_file(folder.join(file)).expect("removed");
		}
		// a folder at its place is not the file
		fs::create_dir(folder.join("replaced")).expect("made");
		let files = sandbox.status(&folder).files;
		let mut files = files.iter().map(|file| (file.path.to_str().expect("a name"), file.is_gone)).collect::<Vec<_>>();
		files.sort();
		assert_eq!(
			files,
			[
				("deleted there", false),
				("edited", false),
				("moved and removed", true),
				("moved twice", true),
				("my name", false),
				("removed", true),
				("replaced", true),
				("their name", false),
				("unstaged", true),
				// git lists it twice: deleted from the index, and as a file that it doesn't track
				("untracked", false),
				("untracked", true),
			]
		);
	}

	#[test]
	fn parse_test_detached_head() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("detached");
		sandbox.commit(&repository, "file", "content");
		sandbox.git(&repository, &["checkout", "--quiet", "--detach"]);
		let commit = sandbox.text(&repository, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.status(&repository).head, Head::Detached { commit });
	}

	#[test]
	fn fmt_test_what_is_checked_out_is_a_name_or_eight_digits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("checked out");
		sandbox.git(&folder, &["symbolic-ref", "HEAD", "refs/heads/f\u{fc}r/x(y)"]);
		assert_eq!(sandbox.status(&folder).head.to_string(), "f\u{fc}r/x(y)");
		sandbox.commit(&folder, "file", "one");
		assert_eq!(sandbox.status(&folder).head.to_string(), "f\u{fc}r/x(y)");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(sandbox.status(&folder).head.to_string(), format!("{} (detached)", &commit[..8]));
		// a name that is no valid text is shown as far as it can be
		let branch = OsString::from_vec(b"caf\xE9".to_vec());
		assert_eq!(Head::Unborn { branch }.to_string(), "caf\u{FFFD}");
	}

	#[test]
	fn parse_test_sha256_repository_has_a_longer_hash() {
		let sandbox = Sandbox::new();
		let repository = sandbox.root().join("sha256");
		fs::create_dir(&repository).expect("folder");
		sandbox.git(&repository, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
		sandbox.commit(&repository, "file", "content");
		let Head::Branch { branch, commit } = sandbox.status(&repository).head else {
			panic!("a branch is checked out");
		};
		assert_eq!((branch.as_os_str(), commit.len()), (OsStr::new("main"), 64));
		assert_eq!(commit, sandbox.text(&repository, &["rev-parse", "HEAD"]));
	}

	#[test]
	fn parse_test_ahead_behind_and_a_vanished_upstream() {
		let sandbox = Sandbox::new();
		let remote = sandbox.root().join("remote.git");
		fs::create_dir(&remote).expect("folder");
		sandbox.git(&remote, &["init", "--quiet", "--bare", "--initial-branch=main"]);
		let repository = sandbox.repository("local");
		sandbox.git(&repository, &["remote", "add", "origin", "../remote.git"]);
		sandbox.commit(&repository, "file", "one");
		sandbox.commit(&repository, "file", "two");
		sandbox.git(&repository, &["push", "--quiet", "--set-upstream", "origin", "main"]);
		let upstream = |ahead_behind| Some(Upstream { name: OsString::from("origin/main"), ahead_behind });
		assert_eq!(sandbox.status(&repository).upstream, upstream(Some((0, 0))));
		sandbox.git(&repository, &["reset", "--quiet", "--hard", "HEAD~1"]);
		sandbox.commit(&repository, "file", "three");
		sandbox.commit(&repository, "file", "four");
		assert_eq!(sandbox.status(&repository).upstream, upstream(Some((2, 1))));
		sandbox.git(&repository, &["update-ref", "-d", "refs/remotes/origin/main"]);
		assert_eq!(sandbox.status(&repository).upstream, upstream(None));
	}

	#[test]
	fn parse_test_stashes_are_counted() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("stashes");
		sandbox.commit(&repository, "file", "one");
		for content in ["two", "three"] {
			fs::write(repository.join("file"), content).expect("write");
			sandbox.git(&repository, &["stash", "--quiet"]);
		}
		assert_eq!(sandbox.status(&repository).stashes, 2);
	}

	#[test]
	fn parse_test_malformed_output_is_an_error() {
		let header = "# branch.oid 1234abcd\0# branch.head main\0";
		for body in [
			"1 M.\0",
			"1 M. N... 100644 100644 100644 aaa bbb\0",
			"1 M. N... 100644 100644 100644 aaa bbb \0",
			"1 Q. N... 100644 100644 100644 aaa bbb file\0",
			"1 MMM N... 100644 100644 100644 aaa bbb file\0",
			"2 R. N... 100644 100644 100644 aaa bbb R100 new\0",
			"u XX N... 100644 100644 100644 100644 aaa bbb ccc file\0",
			"u UU N... 100644 100644 100644 100644 aaa bbb ccc\0",
			"x unknown\0",
			"?\0",
			"# branch.ab +1\0",
			"# branch.ab 1 2\0",
			"# branch.ab +x -y\0",
			"# stash many\0",
			"# stash 99999999999999999999999999\0",
		] {
			let output = format!("{header}{body}");
			assert_eq!(Status::parse(output.as_bytes()), None, "{body:?}");
		}
		for output in ["", "# branch.head main\0", "# branch.oid 12ab\0", "# branch.oid zzzz\0# branch.head main\0"] {
			assert_eq!(Status::parse(output.as_bytes()), None, "{output:?}");
		}
	}

	#[test]
	fn parse_test_new_repository_whose_branch_is_named_like_the_word_for_no_branch() {
		// a head without a commit is always a branch, so this can only be its name
		let status = Status::parse(b"# branch.oid (initial)\0# branch.head (detached)\0").expect("readable");
		assert_eq!(status.head, Head::Unborn { branch: OsString::from("(detached)") });
	}

	#[test]
	fn parse_test_random_and_cut_off_output_never_panics() {
		let records: [&[u8]; 10] = [
			b"# branch.oid 1234abcd",
			b"# branch.head main",
			b"# branch.upstream origin/main",
			b"# branch.ab +1 -2",
			b"# stash 3",
			b"1 .M N... 100644 100644 100644 aaa bbb file one",
			b"2 R. N... 100644 100644 100644 aaa bbb R100 new",
			b"old",
			b"u UU N... 100644 100644 100644 100644 aaa bbb ccc conflict",
			b"? untracked",
		];
		let real = &records.join(&0)[..];
		assert!(Status::parse(real).is_some());
		for length in 0..real.len() {
			Status::parse(&real[..length]);
		}
		let mut random = Random(7);
		for _ in 0..5000 {
			let mut damaged = real.to_vec();
			for _ in 0..=random.next() % 4 {
				let position = random.next() as usize % damaged.len();
				damaged[position] = random.next() as u8;
			}
			Status::parse(&damaged);
			let length = random.next() as usize % 120;
			Status::parse(&random.bytes(b"12u?!# .MADRCUT\0\n+-abz", length));
		}
	}

	#[test]
	fn parse_test_branch_whose_name_is_the_word_git_prints_for_no_branch() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("crafted");
		sandbox.commit(&repository, "file", "content");
		sandbox.git(&repository, &["switch", "--quiet", "--create", "(detached)"]);
		let commit = sandbox.text(&repository, &["rev-parse", "HEAD"]);
		let expected = Head::Branch { branch: OsString::from("(detached)"), commit };
		assert_eq!(sandbox.status(&repository).head, expected);
	}

	#[test]
	fn parse_test_submodule_is_marked_whatever_changed_in_it_and_no_file_beside_it_is() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[protocol \"file\"]\n\tallow = always\n");
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n"), ("S file", b"1\n")]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
		let marked = || {
			let files = sandbox.status(&folder).files.into_iter();
			let mut files = files.map(|file| (file.path, file.state, file.submodule));
			files.find(|(path, ..)| path == Path::new("inner"))
		};
		let inner = |state: FileState| Some((PathBuf::from("inner"), state, true));
		assert_eq!(marked(), inner(FileState::staged(Change::Added)));
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		assert_eq!(marked(), None);
		// at another commit, which is then staged, and gone
		sandbox.commit(&folder.join("inner"), "file", "2\n");
		assert_eq!(marked(), inner(FileState::unstaged(Change::Modified)));
		sandbox.git(&folder, &["add", "inner"]);
		assert_eq!(marked(), inner(FileState::staged(Change::Modified)));
		fs::remove_dir_all(folder.join("inner")).expect("removed");
		let gone = FileState::Changed { staged: Some(Change::Modified), unstaged: Some(Change::Deleted) };
		assert_eq!(marked(), inner(gone));
		// a file is none, also where its name starts like the mark
		for file in ["file", "S file", ".gitmodules"] {
			fs::write(folder.join(file), b"changed\n").expect("write");
		}
		let files = sandbox.status(&folder).files.into_iter();
		let files = files.filter(|file| file.submodule);
		assert_eq!(files.map(|file| file.path).collect::<Vec<_>>(), [PathBuf::from("inner")]);
	}

	#[test]
	fn parse_test_submodule_in_conflict_is_marked_as_one() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[protocol \"file\"]\n\tallow = always\n");
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		sandbox.git(&outer, &["switch", "--quiet", "--create", "other"]);
		// both sides record a commit of their own, and neither holds the other
		for (branch, name) in [("other", "theirs"), ("main", "mine")] {
			sandbox.git(&outer, &["switch", "--quiet", branch]);
			sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
			sandbox.commit(&inner, name, "1\n");
			sandbox.git(&outer, &["commit", "--quiet", "--all", "--message=inner"]);
		}
		let merge = Invocation::git(Effect::Writes, &outer, &["merge", "--quiet", "other"]);
		assert_eq!(sandbox.run(merge).exit, Some(1), "a conflict");
		assert_eq!(
			sandbox.status(&outer).files,
			[FileStatus {
				path: PathBuf::from("inner"),
				original: None,
				state: FileState::Conflicted(Conflict::BothModified),
				submodule: true,
				is_gone: false,
			}]
		);
	}

	#[test]
	fn status_test_folder_whose_gitignore_is_a_link_still_lists_every_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("shared", &[("rules", b"*.log\n")]);
		fs::create_dir(folder.join("sub")).expect("a folder");
		fs::write(folder.join("sub/file"), b"1\n").expect("written");
		symlink("../rules", folder.join("sub/.gitignore")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=link"]);
		fs::write(folder.join("sub/file"), b"2\n").expect("written");
		fs::write(folder.join("sub/new"), b"new\n").expect("written");
		// git follows no such link and says so in a warning, and its list is whole all the same
		let status = smol::block_on(sandbox.open(&folder).status());
		let status = status.expect("a status");
		let files = status.files.iter().map(|file| file.path.as_path());
		assert_eq!(files.collect::<Vec<_>>(), [Path::new("sub/file"), Path::new("sub/new")]);
	}
}
