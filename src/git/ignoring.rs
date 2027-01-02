use {
	super::{Done, Failure, Repository, Warnings},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, JournalError, Kind, State},
	},
	serde::{Deserialize, Serialize},
	smol::fs::{canonicalize, symlink_metadata},
	std::{
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		fs::{self, OpenOptions},
		io::{self, ErrorKind, Read, Write},
		os::unix::{
			ffi::OsStrExt,
			fs::{MetadataExt, OpenOptionsExt},
		},
		path::{Component, Path, PathBuf},
	},
};

/// what a new pattern tells git to leave alone
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewPattern {
	/// one file, by its path from the top of the working tree
	File(PathBuf),
	/// a folder with everything in it, by its path from the top of the working tree
	Folder(PathBuf),
	/// every file whose name ends in a dot and these letters, in whatever folder it is
	Extension(OsString),
}

impl NewPattern {
	/// the signs that git reads as more than themselves wherever they stand in a pattern
	const WILDCARDS: &[u8] = b"\\*?[";

	/// the line that makes git leave alone exactly what this names, and none for a name that no line can say
	pub fn pattern(&self) -> Option<Vec<u8>> {
		let mut pattern = Vec::new();
		match self {
			Self::File(path) | Self::Folder(path) => {
				// the slash in front ties the pattern to the top of the working tree, and it keeps a number sign
				// or an exclamation mark at the start of a name from being the first sign of the line, where
				// they would make it a comment or the opposite of a pattern
				for part in path.components() {
					let Component::Normal(name) = part else {
						return None;
					};
					pattern.push(b'/');
					pattern.extend(Self::literal(name));
				}
				if pattern.is_empty() {
					return None;
				}
				// with a slash at its end a pattern names folders only
				if matches!(self, Self::Folder(_)) {
					pattern.push(b'/');
				}
			}
			Self::Extension(extension) => {
				if extension.is_empty() || extension.as_bytes().contains(&b'/') {
					return None;
				}
				pattern.extend(b"*.");
				pattern.extend(Self::literal(extension));
			}
		}
		// a line ends at a line feed and git stops reading at a zero byte, and no pattern can say either of them
		if pattern.iter().any(|byte| matches!(byte, b'\n' | 0)) {
			return None;
		}
		// git drops the spaces at the end of a line unless each of them has a backslash in front
		let spaces = pattern.iter().rev().take_while(|byte| **byte == b' ').count();
		pattern.truncate(pattern.len() - spaces);
		pattern.extend(b"\\ ".repeat(spaces));
		Some(pattern)
	}

	/// a name with a backslash in front of every sign that git would read as a wildcard
	fn literal(name: &OsStr) -> impl Iterator<Item = u8> {
		name.as_bytes().iter().flat_map(|byte| {
			let backslash = Self::WILDCARDS.contains(byte).then_some(b'\\');
			backslash.into_iter().chain([*byte])
		})
	}
}

/// what a new pattern names, in the words of the undo menu
impl Display for NewPattern {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::File(path) => write!(formatter, "{}", path.display()),
			Self::Folder(path) => write!(formatter, "{}/", path.display()),
			Self::Extension(extension) => write!(formatter, "*.{}", extension.display()),
		}
	}
}

/// the file that a new pattern is added to
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatternFile {
	/// `.gitignore` at the top of the working tree, which is committed like every other file
	Gitignore,
	/// `info/exclude` in the git directory, which never leaves this mac
	Exclude,
}

impl Repository {
	/// more than any file of patterns that somebody wrote holds, and as much as an undo entry is made to keep
	const LARGEST_PATTERN_FILE: usize = 1 << 20;

	/// adds a pattern to one of the two files that tell git what to leave alone
	/// a file that git tracks stays tracked whatever is ignored, and nothing here takes it out of the index, so
	/// the files of the index that the pattern names are given back for the interface to say so
	pub(super) async fn ignore(&self, new: &NewPattern, file: PatternFile) -> Result<Done, Failure> {
		let pattern = new.pattern().ok_or(Failure::NotAPattern)?;
		let path = self.pattern_file(file).await?;
		// git is asked everything before the file is looked at, so that an editor has no whole command to save in
		// between the look and the new line
		let tracked = self.tracked_by(&pattern).await?;
		let left_out = file == PatternFile::Gitignore && self.leaves_patterns_out().await?;
		let bytes = Self::content_of_patterns(&path).await?;
		// the undo entry keeps what the file holds
		if bytes.as_ref().is_some_and(|bytes| bytes.len() > Self::LARGEST_PATTERN_FILE) {
			return Err(Failure::PatternFileTooLarge);
		}
		if left_out && bytes.is_none() {
			return Err(Failure::PatternsNotCheckedOut);
		}
		let before = State::Patterns { file, bytes: bytes.clone(), line: pattern.clone() };
		let title = format!("Ignore {new}");
		let add = Self::add_line(path, bytes, pattern);
		let entry = self.change(Kind::Ignored, title, before, add).await?;
		Ok(match entry {
			Some(entry) if !tracked.is_empty() => Done::StillTracked { entry, files: tracked },
			_ => Done::Quietly,
		})
	}

	/// adds a pattern without a way back of its own, for jj, which brings a `.gitignore` back with everything else
	pub(crate) async fn add_pattern(&self, new: &NewPattern, file: PatternFile) -> Result<(), Failure> {
		let pattern = new.pattern().ok_or(Failure::NotAPattern)?;
		let path = self.pattern_file(file).await?;
		let bytes = Self::content_of_patterns(&path).await?;
		Self::add_line(path, bytes, pattern).await
	}

	/// the files of the index that a pattern names
	async fn tracked_by(&self, pattern: &[u8]) -> Result<Vec<PathBuf>, Failure> {
		// a file in conflict is in the index up to three times
		let options = ["ls-files", "-z", "--cached", "--ignored", "--deduplicate"];
		let listed = Invocation::git(Effect::Reads, &self.folder, &options)
			.option("--exclude", OsStr::from_bytes(pattern))
			.as_spelled();
		self.listed_names(listed).await
	}

	/// whether a sparse checkout leaves the `.gitignore` at the top out, which has git read its patterns from the
	/// index for as long as no file stands there, so that a new file would be all that counts
	async fn leaves_patterns_out(&self) -> Result<bool, Failure> {
		let marks = Invocation::git(Effect::Reads, &self.folder, &["ls-files", "-t", "-z"]);
		let marks = marks.paths([".gitignore"]);
		let marks = Self::read(&self.runner, marks, Warnings::SpoilTheAnswer).await?;
		// a mark, a space and the name, with an `S` where git skips the file
		Ok(marks == b"S .gitignore\0")
	}

	/// where a file of patterns is
	async fn pattern_file(&self, file: PatternFile) -> Result<PathBuf, Failure> {
		match file {
			PatternFile::Gitignore => Ok(self.folder.join(".gitignore")),
			// all working trees of a repository share this one, and only git knows where that puts it
			PatternFile::Exclude => {
				// asked for as git has it, from this folder or from the top of the disk, because the full path that
				// git can be asked for is the one behind a link
				let options = ["rev-parse", "--git-path", "info/exclude"];
				let asked = Invocation::git(Effect::Reads, &self.folder, &options);
				let path = Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await?;
				let path = path.strip_suffix(b"\n").unwrap_or(&path);
				let path = self.folder.join(OsStr::from_bytes(path));
				// the file is opened in a way that follows no link on the way to it, and git has its directory
				// behind one where `.git` is a link, so the way to that directory is taken once, here
				let Some(shared) = path.parent().and_then(Path::parent) else {
					return Err(Failure::NoPlainPatternFile);
				};
				let shared = canonicalize(shared).await;
				let folder = shared.map_err(Failure::unreadable)?.join("info");
				// a link in the place of the folder of the file would lead every line to a file outside the
				// repository, and is said plainly before the file is opened
				if symlink_metadata(&folder).await.is_ok_and(|folder| folder.is_symlink()) {
					return Err(Failure::NoPlainPatternFile);
				}
				Ok(folder.join("exclude"))
			}
		}
	}

	/// a file of patterns as it is now, in the form the undo journal compares, for the action that adds this line
	pub(super) async fn patterns(&self, file: PatternFile, line: &[u8]) -> Result<State, Failure> {
		let path = self.pattern_file(file).await?;
		let bytes = Self::content_of_patterns(&path).await?;
		let line = line.to_vec();
		Ok(State::Patterns { file, bytes, line })
	}

	/// what a file of patterns holds, and nothing where there is no such file
	async fn content_of_patterns(path: &Path) -> Result<Option<Vec<u8>>, Failure> {
		match symlink_metadata(path).await {
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
			Err(error) => Err(Failure::FileUnreadable(error.kind())),
			// git reads no `.gitignore` through a link, and a line added through one, or to a file that has a
			// second name on this disk, would land in a file somewhere else, while a folder has no lines and a
			// pipe never ends
			Ok(metadata) if !metadata.is_file() || metadata.nlink() > 1 => Err(Failure::NoPlainPatternFile),
			// a link that takes the place of the file after this look leads to a file somewhere else, whose
			// content would end up in the undo entry
			Ok(_) => Self::content_of(path).await.map(Some),
		}
	}

	/// adds one line to the end of a file of patterns, which is made where the look at it found none
	/// what the file holds is never written anew, so nothing of it can get lost or change its place, and a link
	/// that somebody put where the file was, or in the place of a folder on the way to it, is not followed
	/// a file that no longer holds what the look found, and what the undo entry says, gets no line, because an undo
	/// could not tell what was edited from what the line brought along, and neither does a file that came or went
	/// since the look, or that got a second name
	async fn add_line(file: PathBuf, held: Option<Vec<u8>>, pattern: Vec<u8>) -> Result<(), Failure> {
		let added = smol::unblock(move || {
			// the folder of the private patterns is missing in a repository that was made without git's templates
			// where it can't be made for a reason that matters, the file can't be opened for the same one
			if let Some(folder) = file.parent() {
				fs::create_dir(folder).ok();
			}
			// a file that came since the look is not taken for the new one, and one that went is not made anew
			let made = held.is_none();
			let since = if made { ErrorKind::AlreadyExists } else { ErrorKind::NotFound };
			let mut open = OpenOptions::new();
			let open = open.read(true).append(true).create_new(made);
			let mut file = match open.custom_flags(Self::NO_FOLLOW).open(&file) {
				Err(error) if error.kind() == since => return Ok(false),
				opened => opened?,
			};
			// read through the handle that writes, which leaves an editor only the instant up to the write
			let mut content = Vec::new();
			file.read_to_end(&mut content)?;
			// under a second name that the file got since the look, a file somewhere else would get the line too
			if content != held.unwrap_or_default() || file.metadata()?.nlink() > 1 {
				return Ok(false);
			}
			file.write_all(&Self::addition(&content, &pattern))?;
			file.sync_all()?;
			Ok::<_, io::Error>(true)
		});
		match added.await {
			Ok(true) => Ok(()),
			Ok(false) => Err(Failure::PatternFileChanged),
			Err(error) => Err(Failure::FileUnwritable(error.kind())),
		}
	}

	/// what goes at the end of a file of patterns to give it one more line
	fn addition(content: &[u8], pattern: &[u8]) -> Vec<u8> {
		// the new line ends as every line of the file ends, and with a line feed where they differ
		let feeds = content.iter().filter(|byte| **byte == b'\n').count();
		let pairs = content.windows(2).filter(|pair| *pair == b"\r\n");
		let end = if feeds > 0 && pairs.count() == feeds { &b"\r\n"[..] } else { b"\n" };
		// git reads a last line without an end as if a line feed followed, and takes one carriage return in front
		// of a line feed for a part of the line end, so the line feed alone leaves a cut off line what it was to git
		let unfinished = match content.last() {
			None | Some(b'\n') => &b""[..],
			Some(b'\r') => b"\n",
			Some(_) => end,
		};
		// for the same reason a name that ends in a carriage return, as the icon of a folder on a mac does, needs a
		// second one in front of the line feed
		let end = if pattern.ends_with(b"\r") { b"\r\n" } else { end };
		[unfinished, pattern, end].concat()
	}

	/// takes back a pattern that was added, by cutting the line that the action wrote off the end of the file
	pub(super) async fn put_patterns_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, Failure> {
		let stale = || Failure::UndoStale(entry.title.clone());
		let (State::Patterns { file, bytes: before, line }, State::Patterns { bytes: left, .. }) = (&entry.before, after)
		else {
			return Err(Failure::Journal(JournalError::Damaged));
		};
		// a file that was edited since holds something that the cut would take along or leave half
		if now != after {
			return Err(stale());
		}
		// what goes is the line that the action wrote, with the line end that a cut off last line was given before
		// it: never a line of somebody else that stands where it would, as when an editor saved over it before the
		// app looked at what it left, and never more than one line, whatever the entry says
		let kept = before.as_deref().unwrap_or_default();
		let left = left.clone().ok_or_else(stale)?;
		if line.contains(&b'\n') || left != [kept, &Self::addition(kept, line)].concat() {
			return Err(stale());
		}
		let path = self.pattern_file(*file).await?;
		let length = before.as_ref().map(|kept| kept.len() as u64);
		let cut = smol::unblock(move || {
			let mut open = OpenOptions::new();
			let open = open.read(true).write(true).custom_flags(Self::NO_FOLLOW);
			let mut file = open.open(&path)?;
			// the look that the caller took is out of date by now, so the file is read again through the handle
			// that cuts it, and an edit made since stays whole
			let mut content = Vec::new();
			file.read_to_end(&mut content)?;
			if content != left {
				return Ok(false);
			}
			match length {
				// the action made the file, and its one line is all it holds
				// a file is removed by its name alone, which leaves the instant since the look above open
				None => fs::remove_file(path)?,
				Some(length) => {
					file.set_len(length)?;
					file.sync_all()?;
				}
			}
			Ok::<_, io::Error>(true)
		});
		let cut = cut.await;
		if !cut.map_err(Failure::unwritable)? {
			return Err(stale());
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{NewPattern, PatternFile},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, Failure, Repository},
			sandbox::{Random, Sandbox},
			undo::{Entry, Journal, Kind, State},
		},
		rustix::{
			fs::{CWD, Mode, mkfifoat},
			io::Errno,
		},
		std::{
			collections::BTreeSet,
			ffi::{OsStr, OsString},
			fs::{self, Permissions},
			io::{self, ErrorKind},
			os::unix::{
				ffi::{OsStrExt, OsStringExt},
				fs::{PermissionsExt, symlink},
			},
			path::{Path, PathBuf},
			sync::{
				Arc,
				atomic::{AtomicBool, Ordering},
			},
			thread,
		},
	};

	impl NewPattern {
		fn file(path: &str) -> Self {
			Self::File(PathBuf::from(path))
		}

		fn folder(path: &str) -> Self {
			Self::Folder(PathBuf::from(path))
		}

		fn extension(letters: &str) -> Self {
			Self::Extension(OsString::from(letters))
		}
	}

	impl PatternFile {
		/// where the file is in a repository that has its git directory in itself
		fn inside(self, folder: &Path) -> PathBuf {
			match self {
				Self::Gitignore => folder.join(".gitignore"),
				Self::Exclude => folder.join(".git/info/exclude"),
			}
		}
	}

	impl Sandbox {
		/// adds a pattern to the file that is committed
		fn ignore(&self, folder: &Path, new: NewPattern) -> Result<Done, Failure> {
			self.apply(folder, Action::Ignore(new, PatternFile::Gitignore))
		}

		/// files that git doesn't track, each in its folders
		fn untracked(folder: &Path, names: &[&str]) {
			for name in names {
				let file = folder.join(name);
				fs::create_dir_all(file.parent().expect("a file in the repository")).expect("folders");
				fs::write(file, "nowhere else\n").expect("written");
			}
		}

		/// every file that git leaves alone because a pattern says so, in git's own order
		fn ignored(&self, folder: &Path) -> Vec<String> {
			let options = ["ls-files", "-z", "--others", "--ignored", "--exclude-standard"];
			let listed = self.git(folder, &options).output;
			let files = listed.split(|byte| *byte == 0).filter(|name| !name.is_empty());
			files.map(|name| String::from_utf8_lossy(name).into_owned()).collect()
		}

		/// what the system answers when a link stands where a file is opened that must be none, a kind of failure
		/// that this version of rust has no name for
		fn link_not_followed() -> Failure {
			Failure::FileUnwritable(io::Error::from(Errno::LOOP).kind())
		}

		/// the newest undo entry of a repository, as the file that holds it and as what it says
		fn newest_entry(folder: &Path) -> (PathBuf, serde_json::Value) {
			let entries = fs::read_dir(folder.join(".git/gooey/undo")).expect("the journal");
			let entries = entries.map(|entry| entry.expect("an entry").path());
			let newest = entries
				.filter(|entry| entry.extension() == Some(OsStr::new("json")))
				.max()
				.expect("an entry that can be undone");
			let json = fs::read(&newest).expect("readable");
			(newest, serde_json::from_slice(&json).expect("json"))
		}

		/// the newest undo entry of a repository and the state its action left, as the undo is handed them
		fn finished_entry(folder: &Path) -> (Entry, State) {
			let journal = Journal::new(&folder.join(".git"));
			let newest = journal.ids().expect("listed").first().copied();
			let entry = journal.read(newest.expect("an entry")).expect("sound");
			let after = entry.after.clone().expect("finished");
			(entry, after)
		}

		/// what the newest action of a repository must say when its pattern names these files of the index
		fn still_tracked(folder: &Path, files: &[impl AsRef<Path>]) -> Done {
			Done::StillTracked {
				entry: Self::finished_entry(folder).0.id,
				files: files.iter().map(|file| file.as_ref().to_path_buf()).collect(),
			}
		}
	}

	#[test]
	fn ignore_test_only_the_named_file_folder_or_extension_is_left_alone_and_undo_leaves_no_trace() {
		let sandbox = Sandbox::new();
		for file in [PatternFile::Gitignore, PatternFile::Exclude] {
			let folder = sandbox.committed(&format!("{file:?}"), &[("committed", b"1\n")]);
			let files = ["notes.txt", "sub/notes.txt", "build/out", "sub/build/out", "a.log", "sub/b.log", "log", "alog"];
			Sandbox::untracked(&folder, &files);
			let start = sandbox.snapshot(&folder);
			let held = fs::read(file.inside(&folder)).ok();
			let steps = [
				(NewPattern::file("notes.txt"), "Ignore notes.txt", vec!["notes.txt"]),
				(NewPattern::folder("build"), "Ignore build/", vec!["build/out", "notes.txt"]),
				(NewPattern::extension("log"), "Ignore *.log", vec!["a.log", "build/out", "notes.txt", "sub/b.log"]),
			];
			for (new, title, ignored) in &steps {
				let done = sandbox.apply(&folder, Action::Ignore(new.clone(), file));
				assert_eq!(done, Ok(Done::Quietly), "{title} in {file:?}");
				assert_eq!(sandbox.ignored(&folder), *ignored, "{title} in {file:?}");
			}
			let mut expected = held.clone().unwrap_or_default();
			expected.extend(b"/notes.txt\n/build/\n*.log\n");
			assert_eq!(fs::read(file.inside(&folder)).expect("written"), expected, "{file:?}");
			for (_, title, _) in steps.iter().rev() {
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(*title))), "{file:?}");
			}
			assert_eq!(sandbox.snapshot(&folder), start, "{file:?}");
			assert_eq!(fs::read(file.inside(&folder)).ok(), held, "{file:?}");
			assert_eq!(sandbox.ignored(&folder), [""; 0], "{file:?}");
		}
	}

	#[test]
	fn ignore_test_name_with_signs_that_mean_something_to_git_names_that_one_thing_only() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("signs");
		// what is named, the files it stands for, files that a pattern read with other eyes would take along,
		// and the line
		let cases: [(NewPattern, &[&str], &[&str], &str); 17] = [
			(NewPattern::file("#comment"), &["#comment"], &["comment"], "/#comment"),
			(NewPattern::file("!not"), &["!not"], &["not"], "/!not"),
			(NewPattern::file("-dash"), &["-dash"], &["dash"], "/-dash"),
			(NewPattern::file("--cached"), &["--cached"], &["cached"], "/--cached"),
			(NewPattern::file("star*"), &["star*"], &["star", "starry", "star*s"], "/star\\*"),
			(NewPattern::file("what?"), &["what?"], &["what!", "what"], "/what\\?"),
			(NewPattern::file("[ab]"), &["[ab]"], &["a", "b"], "/\\[ab]"),
			(NewPattern::file("back\\slash"), &["back\\slash"], &["backslash", "back\\\\slash"], "/back\\\\slash"),
			(NewPattern::file("**"), &["**"], &["anything"], "/\\*\\*"),
			(NewPattern::file("space at the end "), &["space at the end "], &["space at the end"], "/space at the end\\ "),
			(NewPattern::file("two of them  "), &["two of them  "], &["two of them", "two of them "], "/two of them\\ \\ "),
			(NewPattern::file(" leads"), &[" leads"], &["leads"], "/ leads"),
			(NewPattern::file("caf\u{e9} \u{1f980}"), &["caf\u{e9} \u{1f980}"], &["cafe"], "/caf\u{e9} \u{1f980}"),
			(
				NewPattern::file("deep/in a folder /name "),
				&["deep/in a folder /name "],
				&["deep/in a folder /name", "name "],
				"/deep/in a folder /name\\ ",
			),
			(
				NewPattern::folder("out put "),
				&["out put /one", "out put /two/three"],
				&["out put/one", "sub/out put /one"],
				"/out put /",
			),
			(NewPattern::extension("o*"), &["x.o*", "sub/y.o*"], &["x.o", "x.out", "o*"], "*.o\\*"),
			(NewPattern::extension("bak "), &["x.bak ", "sub/y.bak "], &["x.bak", "bak "], "*.bak\\ "),
		];
		for (_, named, others, _) in &cases {
			Sandbox::untracked(&folder, named);
			Sandbox::untracked(&folder, others);
		}
		let mut expected = BTreeSet::new();
		let mut lines = String::new();
		for (new, named, _, line) in cases {
			assert_eq!(sandbox.ignore(&folder, new.clone()), Ok(Done::Quietly), "{new}");
			expected.extend(named.iter().map(|name| String::from(*name)));
			let ignored = BTreeSet::from_iter(sandbox.ignored(&folder));
			assert_eq!(ignored, expected, "{new}");
			lines = format!("{lines}{line}\n");
			assert_eq!(fs::read_to_string(folder.join(".gitignore")).expect("written"), lines, "{new}");
		}
	}

	#[test]
	fn pattern_test_random_names_are_each_ignored_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("random");
		let mut random = Random(0x1907_0d15_ea5e);
		let mut names = BTreeSet::new();
		while names.len() < 30 {
			let length = 1 + random.next() as usize % 5;
			let name = random.bytes(b" #!*?[]\\-\ra.{~:^", length);
			// the two names that every folder has are no files
			if name != b"." && name != b".." {
				names.insert(String::from_utf8(name).expect("signs of one byte"));
			}
		}
		for name in &names {
			fs::write(folder.join(name), "nowhere else\n").expect("written");
		}
		let mut expected = BTreeSet::new();
		for name in &names {
			assert_eq!(sandbox.ignore(&folder, NewPattern::file(name)), Ok(Done::Quietly), "{name:?}");
			expected.insert(name.clone());
			// every name that has no pattern yet is one that a wrong pattern could have taken along
			let ignored = BTreeSet::from_iter(sandbox.ignored(&folder));
			assert_eq!(ignored, expected, "after {name:?}");
		}
	}

	#[test]
	fn ignore_test_name_that_no_pattern_can_say_is_refused_and_nothing_is_written() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unsayable", &[("committed", b"1\n")]);
		fs::write(folder.join(".gitignore"), "kept\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let held = fs::read(folder.join(".git/info/exclude")).ok();
		let with_zero = OsString::from_vec(b"zero\0byte".to_vec());
		let unsayable = [
			NewPattern::file(""),
			NewPattern::file("/etc/hosts"),
			NewPattern::file("../outside"),
			NewPattern::file("in/../side"),
			NewPattern::file("./here"),
			NewPattern::file("line\nfeed"),
			NewPattern::file("folder\n/file"),
			NewPattern::File(PathBuf::from(with_zero.clone())),
			NewPattern::folder(""),
			NewPattern::folder("/"),
			NewPattern::folder(".."),
			NewPattern::folder("line\nfeed"),
			NewPattern::extension(""),
			NewPattern::extension("of/folder"),
			NewPattern::extension("line\nfeed"),
			NewPattern::Extension(with_zero),
		];
		for new in unsayable {
			for file in [PatternFile::Gitignore, PatternFile::Exclude] {
				assert_eq!(sandbox.apply(&folder, Action::Ignore(new.clone(), file)), Err(Failure::NotAPattern), "{new:?}");
			}
		}
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(fs::read(folder.join(".git/info/exclude")).ok(), held);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn ignore_test_every_byte_of_the_file_stays_where_it_is_and_the_new_line_ends_like_the_others() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("line ends");
		let file = folder.join(".gitignore");
		let cases: [(Option<&[u8]>, &[u8]); 15] = [
			(None, b"/x\n"),
			(Some(b""), b"/x\n"),
			(Some(b"a\n"), b"a\n/x\n"),
			(Some(b"a"), b"a\n/x\n"),
			(Some(b"a\r\nb\r\n"), b"a\r\nb\r\n/x\r\n"),
			(Some(b"a\r\nb"), b"a\r\nb\r\n/x\r\n"),
			// cut off in the middle of a line end, where a whole one would make another pattern of the line
			(Some(b"a\r\nb\r"), b"a\r\nb\r\n/x\r\n"),
			(Some(b"b\r"), b"b\r\n/x\n"),
			(Some(b"a\nb\r"), b"a\nb\r\n/x\n"),
			(Some(b"a\nb\r\n"), b"a\nb\r\n/x\n"),
			// two carriage returns are how a name that ends in one is written in a file of line feeds
			(Some(b"Icon\r\r\na\n"), b"Icon\r\r\na\n/x\n"),
			(Some(b"\n\n# words\n\n\n"), b"\n\n# words\n\n\n/x\n"),
			(Some(b"!x\n/x\n  \n"), b"!x\n/x\n  \n/x\n"),
			(Some(b"\0\xff\xfe\n\0"), b"\0\xff\xfe\n\0\n/x\n"),
			(Some(b"ends in a backslash\\"), b"ends in a backslash\\\n/x\n"),
		];
		for (held, expected) in cases {
			match held {
				Some(held) => fs::write(&file, held).expect("written"),
				None => assert!(!file.exists()),
			}
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly), "{held:?}");
			assert_eq!(fs::read(&file).expect("written"), expected, "{held:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Ignore x"))), "{held:?}");
			assert_eq!(fs::read(&file).ok().as_deref(), held);
			assert_eq!(sandbox.snapshot(&folder), start, "{held:?}");
			fs::remove_file(&file).ok();
		}
	}

	#[test]
	fn ignore_test_name_that_ends_in_a_carriage_return_is_ignored_in_a_file_of_either_line_end() {
		let sandbox = Sandbox::new();
		for (number, held) in ["a\n", "a\r\n", ""].into_iter().enumerate() {
			let folder = sandbox.repository(&format!("icon {number}"));
			Sandbox::untracked(&folder, &["Icon\r", "Icon", "sub/Icon\r", "x.old\r", "x.old"]);
			fs::write(folder.join(".gitignore"), held).expect("written");
			assert_eq!(sandbox.ignore(&folder, NewPattern::file("Icon\r")), Ok(Done::Quietly));
			assert_eq!(sandbox.ignored(&folder), ["Icon\r"], "{held:?}");
			assert_eq!(sandbox.ignore(&folder, NewPattern::extension("old\r")), Ok(Done::Quietly));
			assert_eq!(sandbox.ignored(&folder), ["Icon\r", "x.old\r"], "{held:?}");
			assert_eq!(
				fs::read_to_string(folder.join(".gitignore")).expect("written"),
				format!("{held}/Icon\r\r\n*.old\r\r\n")
			);
		}
	}

	#[test]
	fn ignore_test_file_that_git_tracks_is_named_and_stays_tracked() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 3] = [("kept.log", b"1\n"), ("other.log", b"1\n"), ("plain", b"1\n")];
		let folder = sandbox.committed("tracked", &files);
		Sandbox::untracked(&folder, &["dir/staged", "dir/deeper/staged", "new.log", "dir/new"]);
		// staged a moment ago, after the list on screen was made
		sandbox.git(&folder, &["add", "dir/staged", "dir/deeper/staged"]);
		let index = sandbox.snapshot(&folder).index;
		let cases: [(NewPattern, &[&str]); 7] = [
			(NewPattern::file("kept.log"), &["kept.log"]),
			(NewPattern::file("new.log"), &[]),
			(NewPattern::folder("dir"), &["dir/deeper/staged", "dir/staged"]),
			(NewPattern::folder("dir/deeper"), &["dir/deeper/staged"]),
			(NewPattern::extension("log"), &["kept.log", "other.log"]),
			(NewPattern::extension("txt"), &[]),
			(NewPattern::file("dir/new"), &[]),
		];
		for (new, tracked) in cases {
			let done = sandbox.ignore(&folder, new.clone());
			let expected = match tracked {
				[] => Done::Quietly,
				tracked => Sandbox::still_tracked(&folder, tracked),
			};
			assert_eq!(done, Ok(expected), "{new}");
		}
		assert_eq!(sandbox.snapshot(&folder).index, index);
		assert_eq!(
			fs::read_to_string(folder.join(".gitignore")).expect("written"),
			"/kept.log\n/new.log\n/dir/\n/dir/deeper/\n*.log\n*.txt\n/dir/new\n"
		);
		assert_eq!(sandbox.ignored(&folder), ["dir/new", "new.log"]);
		assert_eq!(
			Sandbox::still_tracked(&folder, &["kept.log"]).to_string(),
			"Added the pattern, but it does nothing for \u{201c}kept.log\u{201d}. Git already tracks it, and never ignores a tracked file"
		);
		assert_eq!(
			Sandbox::still_tracked(&folder, &["kept.log", "other.log"]).to_string(),
			"Added the pattern, but it does nothing for 2 of these files. Git already tracks them, and never ignores a tracked file"
		);
	}

	#[test]
	fn ignore_test_tracked_name_that_is_no_text_or_has_an_accent_in_two_signs_is_still_found() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("bytes", &[("file", b"1\n")]);
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
		let names: [&[u8]; 3] = [b"caf\xe9 ", b"cafe\xcc\x81", b"\xff*\xfe"];
		for name in names {
			let entry = [format!("100644,{blob},").as_bytes(), name].concat();
			let add = Invocation::git(Effect::Writes, &folder, &["update-index", "--add"])
				.option("--cacheinfo", OsStr::from_bytes(&entry))
				.setting("core.precomposeUnicode", "false");
			assert!(sandbox.run(add).succeeded());
		}
		let mut lines = Vec::<u8>::new();
		for (name, line) in names.into_iter().zip([&b"/caf\xe9\\ \n"[..], b"/cafe\xcc\x81\n", b"/\xff\\*\xfe\n"]) {
			let path = PathBuf::from(OsStr::from_bytes(name));
			let done = sandbox.ignore(&folder, NewPattern::File(path.clone()));
			let expected = Sandbox::still_tracked(&folder, &[path]);
			assert_eq!(done, Ok(expected), "{name:?}");
			lines.extend(line);
			assert_eq!(fs::read(folder.join(".gitignore")).expect("written"), lines);
		}
	}

	#[test]
	fn ignore_test_submodule_or_link_that_git_tracks_is_named_and_stays_tracked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		let inner = folder.join("inner");
		fs::create_dir(&inner).expect("a new folder");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&inner, "file", "1\n");
		symlink("file", folder.join("link")).expect("a link");
		sandbox.commit(&folder, "other", "1\n");
		let start = sandbox.snapshot(&folder);
		let cases = [
			(NewPattern::folder("inner"), "inner"),
			(NewPattern::file("inner"), "inner"),
			(NewPattern::file("link"), "link"),
		];
		for (new, tracked) in cases {
			let done = sandbox.ignore(&folder, new.clone());
			let expected = Sandbox::still_tracked(&folder, &[tracked]);
			assert_eq!(done, Ok(expected), "{new}");
		}
		assert_eq!(sandbox.snapshot(&folder).index, start.index);
	}

	#[test]
	fn ignore_test_number_in_the_report_of_a_tracked_file_takes_back_that_pattern_and_no_other() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("reported", &[("kept.log", b"1\n")]);
		let start = sandbox.snapshot(&folder);
		let first = sandbox.ignore(&folder, NewPattern::file("kept.log"));
		let Ok(Done::StillTracked { entry: first, .. }) = first else { panic!("first: {first:?}") };
		let second = sandbox.ignore(&folder, NewPattern::extension("log"));
		let Ok(Done::StillTracked { entry: second, .. }) = second else { panic!("second: {second:?}") };
		// the button of the older report must not take back the newer pattern
		assert_eq!(sandbox.apply(&folder, Action::Undo(Some(first))), Err(Failure::NotTheLastAction));
		assert_eq!(fs::read_to_string(folder.join(".gitignore")).expect("written"), "/kept.log\n*.log\n");
		for (entry, title) in [(second, "Ignore *.log"), (first, "Ignore kept.log")] {
			assert_eq!(sandbox.apply(&folder, Action::Undo(Some(entry))), Ok(Done::Undone(String::from(title))));
		}
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn ignore_test_file_in_conflict_while_a_merge_waits_is_named_once_and_the_merge_goes_on() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("merging");
		sandbox.commit(&folder, "file", "3\n");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "other"]);
		assert!(!sandbox.run(merge).succeeded(), "a conflict");
		let start = sandbox.snapshot(&folder);
		let done = sandbox.ignore(&folder, NewPattern::file("file"));
		assert_eq!(done, Ok(Sandbox::still_tracked(&folder, &["file"])));
		assert_eq!(sandbox.snapshot(&folder).index, start.index);
		assert!(folder.join(".git/MERGE_HEAD").exists());
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Ignore file"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(folder.join(".git/MERGE_HEAD").exists());
	}

	#[test]
	fn ignore_test_link_folder_or_pipe_where_the_file_belongs_is_refused_and_nothing_is_written() {
		let sandbox = Sandbox::new();
		for file in [PatternFile::Gitignore, PatternFile::Exclude] {
			let folder = sandbox.repository(&format!("no plain file {file:?}"));
			Sandbox::untracked(&folder, &["x"]);
			let place = file.inside(&folder);
			let elsewhere = sandbox.root().join(format!("elsewhere {file:?}"));
			fs::write(&elsewhere, "not of this repository\n").expect("written");
			fs::remove_file(&place).ok();
			// a link to a file, a second name of a file, a link to nothing, a folder and a pipe
			let stand_ins: [&dyn Fn(); 5] = [
				&|| symlink(&elsewhere, &place).expect("a link"),
				&|| fs::hard_link(&elsewhere, &place).expect("a second name"),
				&|| symlink(sandbox.root().join("missing"), &place).expect("a link"),
				&|| fs::create_dir(&place).expect("a folder"),
				&|| mkfifoat(CWD, &place, Mode::from_raw_mode(0o600)).expect("a pipe"),
			];
			for (number, stand_in) in stand_ins.into_iter().enumerate() {
				stand_in();
				let kind = |place: &Path| place.symlink_metadata().expect("there").file_type();
				let (start, target) = (kind(&place), place.read_link().ok());
				assert_eq!(
					sandbox.apply(&folder, Action::Ignore(NewPattern::file("x"), file)),
					Err(Failure::NoPlainPatternFile),
					"{number} as {file:?}"
				);
				assert_eq!(kind(&place), start, "{number} as {file:?}");
				assert_eq!(place.read_link().ok(), target, "{number} as {file:?}");
				assert_eq!(fs::read_to_string(&elsewhere).expect("readable"), "not of this repository\n");
				assert!(!sandbox.root().join("missing").exists());
				assert_eq!(sandbox.undoable(&folder), Ok(None));
				if start.is_dir() {
					fs::remove_dir(&place).expect("removed");
				} else {
					fs::remove_file(&place).expect("removed");
				}
			}
		}
	}

	#[test]
	fn content_of_patterns_test_link_that_takes_the_place_of_the_file_after_the_look_is_not_read_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("swapped under the look");
		let place = folder.join(".gitignore");
		let spare = sandbox.root().join("spare");
		let elsewhere = sandbox.root().join("elsewhere");
		fs::write(&place, "mine\n").expect("written");
		fs::write(&elsewhere, "not of this repository\n").expect("written");
		// the file, a link that the look saw, and a link that came after the look
		let allowed = [
			Ok(Some(b"mine\n".to_vec())),
			Err(Failure::NoPlainPatternFile),
			Err(Failure::FileUnreadable(io::Error::from(Errno::LOOP).kind())),
		];
		let stop = AtomicBool::new(false);
		let other = thread::scope(|scope| {
			// a link and the file take the place in turns, each in one step, so the place is never empty
			scope.spawn(|| {
				while !stop.load(Ordering::Relaxed) {
					symlink(&elsewhere, &spare).expect("a link");
					fs::rename(&spare, &place).expect("the link takes the place");
					fs::write(&spare, "mine\n").expect("written");
					fs::rename(&spare, &place).expect("the file takes the place");
				}
			});
			let mut reads = (0..2000).map(|_| smol::block_on(Repository::content_of_patterns(&place)));
			let other = reads.find(|read| !allowed.contains(read));
			stop.store(true, Ordering::Relaxed);
			other
		});
		assert_eq!(other, None);
	}

	#[test]
	fn add_line_test_link_that_took_the_place_of_the_file_after_the_look_is_not_written_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("swapped");
		let elsewhere = sandbox.root().join("elsewhere");
		fs::write(&elsewhere, "not of this repository\n").expect("written");
		for target in [elsewhere.clone(), sandbox.root().join("missing")] {
			let place = folder.join(".gitignore");
			symlink(&target, &place).expect("a link");
			let looked_at = Some(b"mine\n".to_vec());
			let added = Repository::add_line(place.clone(), looked_at, b"/x".to_vec());
			assert_eq!(smol::block_on(added), Err(Sandbox::link_not_followed()));
			assert_eq!(fs::read_to_string(&elsewhere).expect("readable"), "not of this repository\n");
			assert!(!sandbox.root().join("missing").exists());
			fs::remove_file(place).expect("removed");
		}
	}

	#[test]
	fn add_line_test_link_that_took_the_place_of_the_folder_after_the_look_is_not_written_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("swapped folder");
		let info = folder.join(".git/info");
		let held = "not of this repository\n";
		// what the look found is what the file of the same name holds somewhere else, or no file in either place
		for looked_at in [Some(held), None] {
			let elsewhere = sandbox.root().join(format!("elsewhere {looked_at:?}"));
			fs::create_dir(&elsewhere).expect("a new folder");
			if let Some(held) = looked_at {
				fs::write(elsewhere.join("exclude"), held).expect("written");
			}
			fs::remove_dir_all(&info).expect("removed");
			symlink(&elsewhere, &info).expect("a link");
			let looked_at = looked_at.map(|held| held.as_bytes().to_vec());
			let added = Repository::add_line(info.join("exclude"), looked_at.clone(), b"/x".to_vec());
			assert_eq!(smol::block_on(added), Err(Sandbox::link_not_followed()));
			assert_eq!(fs::read(elsewhere.join("exclude")).ok(), looked_at);
			fs::remove_file(&info).expect("removed");
			fs::create_dir(&info).expect("a new folder");
		}
	}

	#[test]
	fn add_line_test_file_that_was_edited_made_or_removed_after_the_look_gets_no_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("edited under the look");
		let file = folder.join(".gitignore");
		// what the look found and what stands there when the line is added
		let cases: [(Option<&str>, Option<&str>); 8] = [
			(Some("kept\n"), Some("kept\nwritten by hand\n")),
			(Some("kept\nmore\n"), Some("kept\n")),
			(Some("kept\n"), Some("")),
			// only the line end that the new line would have brought along, which an undo would cut off with it
			(Some("kept"), Some("kept\n")),
			// a file that was made since is none that the action made, and an undo would remove it
			(None, Some("")),
			(None, Some("written by hand\n")),
			// and a file that was removed since is not made anew
			(Some("kept\n"), None),
			(Some(""), None),
		];
		for (looked_at, edited) in cases {
			fs::remove_file(&file).ok();
			if let Some(edited) = edited {
				fs::write(&file, edited).expect("written");
			}
			let held = looked_at.map(|held| held.as_bytes().to_vec());
			let added = Repository::add_line(file.clone(), held, b"/x".to_vec());
			assert_eq!(smol::block_on(added), Err(Failure::PatternFileChanged), "{looked_at:?} became {edited:?}");
			assert_eq!(fs::read_to_string(&file).ok().as_deref(), edited, "after {looked_at:?}");
		}
	}

	#[test]
	fn add_line_test_second_name_that_the_file_got_after_the_look_gets_no_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("second name under the look");
		let file = folder.join(".gitignore");
		let elsewhere = sandbox.root().join("elsewhere");
		fs::write(&file, "kept\n").expect("written");
		// the same file under a name outside the repository, which the look of a moment ago could not see
		fs::hard_link(&file, &elsewhere).expect("a second name");
		let added = Repository::add_line(file, Some(b"kept\n".to_vec()), b"/x".to_vec());
		assert_eq!(smol::block_on(added), Err(Failure::PatternFileChanged));
		assert_eq!(fs::read_to_string(&elsewhere).expect("readable"), "kept\n");
	}

	#[test]
	fn ignore_test_file_or_folder_that_takes_no_writing_is_said_plainly_and_leaves_no_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("read only");
		Sandbox::untracked(&folder, &["x"]);
		let file = folder.join(".gitignore");
		fs::write(&file, "kept\n").expect("written");
		fs::set_permissions(&file, Permissions::from_mode(0o444)).expect("read only");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.ignore(&folder, NewPattern::file("x"));
		assert_eq!(refused, Err(Failure::FileUnwritable(ErrorKind::PermissionDenied)));
		assert_eq!(sandbox.snapshot(&folder), start, "also the mode is as it was");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// and where there is no file yet and the folder takes no new one
		fs::remove_file(&file).expect("removed");
		fs::set_permissions(&folder, Permissions::from_mode(0o555)).expect("read only");
		let refused = sandbox.ignore(&folder, NewPattern::file("x"));
		fs::set_permissions(&folder, Permissions::from_mode(0o755)).expect("writable for cleanup");
		assert_eq!(refused, Err(Failure::FileUnwritable(ErrorKind::PermissionDenied)));
		assert!(!file.exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// a file that became read only after the pattern was added keeps the undo for later
		fs::write(&file, "kept\n").expect("written");
		assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
		fs::set_permissions(&file, Permissions::from_mode(0o444)).expect("read only");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::FileUnwritable(ErrorKind::PermissionDenied)));
		assert_eq!(fs::read_to_string(&file).expect("readable"), "kept\n/x\n");
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Ignore x"))));
	}

	#[test]
	fn ignore_test_private_patterns_whose_folder_is_missing_get_their_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("no folder");
		Sandbox::untracked(&folder, &["x", "y"]);
		fs::remove_dir_all(folder.join(".git/info")).ok();
		let exclude = Action::Ignore(NewPattern::file("x"), PatternFile::Exclude);
		assert_eq!(sandbox.apply(&folder, exclude), Ok(Done::Quietly));
		assert_eq!(fs::read_to_string(folder.join(".git/info/exclude")).expect("written"), "/x\n");
		assert_eq!(sandbox.ignored(&folder), ["x"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Ignore x"))));
		assert!(!folder.join(".git/info/exclude").exists());
		assert_eq!(sandbox.ignored(&folder), [""; 0]);
	}

	#[test]
	fn ignore_test_linked_working_tree_shares_the_private_patterns_and_has_its_own_gitignore() {
		let sandbox = Sandbox::new();
		let main = sandbox.committed("main tree", &[("file", b"1\n")]);
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &main, &["worktree", "add", "--quiet", "-b", "side"]);
		assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
		for tree in [&main, &linked] {
			Sandbox::untracked(tree, &["private", "shared"]);
		}
		let held = fs::read(main.join(".git/info/exclude")).ok();
		let repository = smol::block_on(Repository::open(&linked, Arc::clone(sandbox.runner()), &[])).expect("opens");
		let apply = |action: Action| smol::block_on(repository.apply(action));
		let exclude = Action::Ignore(NewPattern::file("private"), PatternFile::Exclude);
		assert_eq!(apply(exclude), Ok(Done::Quietly));
		let mut expected = held.clone().unwrap_or_default();
		expected.extend(b"/private\n");
		assert_eq!(fs::read(main.join(".git/info/exclude")).expect("written"), expected);
		assert_eq!(sandbox.ignored(&linked), ["private"]);
		assert_eq!(sandbox.ignored(&main), ["private"]);
		let ignore = Action::Ignore(NewPattern::file("shared"), PatternFile::Gitignore);
		assert_eq!(apply(ignore), Ok(Done::Quietly));
		assert_eq!(fs::read_to_string(linked.join(".gitignore")).expect("written"), "/shared\n");
		assert!(!main.join(".gitignore").exists());
		assert_eq!(sandbox.ignored(&linked), ["private", "shared"]);
		assert_eq!(sandbox.ignored(&main), ["private"]);
		for title in ["Ignore shared", "Ignore private"] {
			assert_eq!(apply(Action::Undo(None)), Ok(Done::Undone(String::from(title))));
		}
		assert!(!linked.join(".gitignore").exists());
		assert_eq!(fs::read(main.join(".git/info/exclude")).ok(), held);
	}

	#[test]
	fn ignore_test_git_directory_behind_a_link_gets_its_private_patterns_and_undo_stands_in_no_way() {
		let sandbox = Sandbox::new();
		for held in [Some("kept\n"), None] {
			let folder = sandbox.repository(&format!("behind a link {held:?}"));
			Sandbox::untracked(&folder, &["first", "x"]);
			// the git directory is somewhere else, and a link stands where git looks for it
			let directory = sandbox.root().join(format!("directory {held:?}"));
			fs::rename(folder.join(".git"), &directory).expect("moved");
			symlink(&directory, folder.join(".git")).expect("a link");
			let file = directory.join("info/exclude");
			fs::remove_dir_all(directory.join("info")).ok();
			if let Some(held) = held {
				fs::create_dir(directory.join("info")).expect("a new folder");
				fs::write(&file, held).expect("written");
			}
			let repository = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[])).expect("opens");
			let apply = |action: Action| smol::block_on(repository.apply(action));
			// an action from before, which must stay within reach whatever becomes of the next one
			let ignore = Action::Ignore(NewPattern::file("first"), PatternFile::Gitignore);
			assert_eq!(apply(ignore), Ok(Done::Quietly));
			let exclude = Action::Ignore(NewPattern::file("x"), PatternFile::Exclude);
			assert_eq!(apply(exclude), Ok(Done::Quietly), "{held:?}");
			assert_eq!(fs::read_to_string(&file).expect("written"), format!("{}/x\n", held.unwrap_or_default()));
			assert_eq!(sandbox.ignored(&folder), ["first", "x"]);
			for title in ["Ignore x", "Ignore first"] {
				assert_eq!(apply(Action::Undo(None)), Ok(Done::Undone(String::from(title))), "{held:?}");
			}
			assert_eq!(fs::read_to_string(&file).ok().as_deref(), held);
			assert_eq!(sandbox.ignored(&folder), [""; 0]);
		}
	}

	#[test]
	fn change_test_pattern_that_a_file_edited_made_or_removed_since_did_not_get_leaves_nothing_to_undo() {
		let sandbox = Sandbox::new();
		// what the look found, and what an editor left between the look at the file and the new line
		let cases =
			[(Some("kept\n"), Some("kept\nwritten by hand\n")), (None, Some("written by hand\n")), (Some("kept\n"), None)];
		for (number, (looked_at, saved)) in cases.into_iter().enumerate() {
			let folder = sandbox.repository(&format!("changed in between {number}"));
			let file = folder.join(".gitignore");
			if let Some(held) = looked_at {
				fs::write(&file, held).expect("written");
			}
			let repository = sandbox.open(&folder);
			let before = smol::block_on(repository.patterns(PatternFile::Gitignore, b"/x"));
			match saved {
				Some(saved) => fs::write(&file, saved).expect("written"),
				None => fs::remove_file(&file).expect("removed"),
			}
			let held = looked_at.map(|held| held.as_bytes().to_vec());
			let add = Repository::add_line(file.clone(), held, b"/x".to_vec());
			let title = String::from("Ignore x");
			let refused = repository.change(Kind::Ignored, title, before.expect("read"), add);
			assert_eq!(smol::block_on(refused), Err(Failure::PatternFileChanged), "{looked_at:?} became {saved:?}");
			// nothing was added, so nothing is listed to take back, and what the editor left is no pattern of the app
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{looked_at:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{looked_at:?}");
			assert_eq!(fs::read_to_string(&file).ok().as_deref(), saved);
		}
	}

	#[test]
	fn ignore_test_submodule_opened_as_its_own_repository_gets_its_own_patterns_and_no_other() {
		let sandbox = Sandbox::new();
		sandbox.committed("inner", &[("file", b"1\n")]);
		let outer = sandbox.committed("outer", &[("file", b"1\n")]);
		sandbox.git(&outer, &["config", "--global", "protocol.file.allow", "always"]);
		sandbox.git(&outer, &["submodule", "--quiet", "add", "../inner", "inner"]);
		// git keeps the directory of a submodule in the one of the repository around it, and a file stands where
		// `.git` would be
		let inner = outer.join("inner");
		let private = outer.join(".git/modules/inner/info/exclude");
		for tree in [&outer, &inner] {
			Sandbox::untracked(tree, &["private", "shared"]);
		}
		let start = sandbox.snapshot(&outer);
		let held = fs::read(&private).ok();
		let around = fs::read(outer.join(".git/info/exclude")).ok();
		let repository = smol::block_on(Repository::open(&inner, Arc::clone(sandbox.runner()), &[])).expect("opens");
		let apply = |action: Action| smol::block_on(repository.apply(action));
		let exclude = Action::Ignore(NewPattern::file("private"), PatternFile::Exclude);
		assert_eq!(apply(exclude), Ok(Done::Quietly));
		let ignore = Action::Ignore(NewPattern::file("shared"), PatternFile::Gitignore);
		assert_eq!(apply(ignore), Ok(Done::Quietly));
		let mut expected = held.clone().unwrap_or_default();
		expected.extend(b"/private\n");
		assert_eq!(fs::read(&private).expect("written"), expected);
		assert_eq!(fs::read_to_string(inner.join(".gitignore")).expect("written"), "/shared\n");
		assert_eq!(sandbox.ignored(&inner), ["private", "shared"]);
		// the repository around it has files of the same names, and none of its patterns changed
		assert_eq!(fs::read(outer.join(".git/info/exclude")).ok(), around);
		assert!(!outer.join(".gitignore").exists());
		assert_eq!(sandbox.ignored(&outer), [""; 0]);
		for title in ["Ignore shared", "Ignore private"] {
			assert_eq!(apply(Action::Undo(None)), Ok(Done::Undone(String::from(title))));
		}
		assert_eq!(fs::read(&private).ok(), held);
		assert!(!inner.join(".gitignore").exists());
		assert_eq!(sandbox.snapshot(&outer), start);
	}

	#[test]
	fn ignore_test_repository_without_a_commit_without_a_branch_or_with_long_hashes() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		let detached = sandbox.committed("detached", &[("file", b"1\n")]);
		sandbox.git(&detached, &["checkout", "--quiet", "--detach"]);
		let long = sandbox.root().join("long hashes");
		fs::create_dir(&long).expect("a new folder");
		sandbox.git(&long, &["init", "--quiet", "--object-format=sha256"]);
		sandbox.commit(&long, "file", "1\n");
		for folder in [empty, detached, long] {
			Sandbox::untracked(&folder, &["local.env", "sub/local.env"]);
			for file in [PatternFile::Gitignore, PatternFile::Exclude] {
				let start = sandbox.snapshot(&folder);
				let held = fs::read(file.inside(&folder)).ok();
				let ignore = Action::Ignore(NewPattern::extension("env"), file);
				assert_eq!(sandbox.apply(&folder, ignore), Ok(Done::Quietly), "{}", folder.display());
				assert_eq!(sandbox.ignored(&folder), ["local.env", "sub/local.env"]);
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Ignore *.env"))));
				assert_eq!(sandbox.snapshot(&folder), start, "{}", folder.display());
				assert_eq!(fs::read(file.inside(&folder)).ok(), held);
			}
		}
	}

	#[test]
	fn put_patterns_back_test_file_that_was_edited_since_is_left_as_the_edit_left_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("edited");
		let file = folder.join(".gitignore");
		let edits = [
			Some("a\n/x\n# written by hand\n"),
			Some("b\n/x\n"),
			Some("a\n/x"),
			Some("a\n/y\n"),
			Some("a\n"),
			Some(""),
			None,
		];
		for edit in edits {
			fs::write(&file, "a\n").expect("written");
			assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
			match edit {
				Some(edit) => fs::write(&file, edit).expect("written"),
				None => fs::remove_file(&file).expect("removed"),
			}
			let title = String::from("Ignore x");
			let expected = match edit {
				// what the file held before the action looks the same as an undo that the app died after
				Some("a\n") => Ok(Done::Undone(title)),
				_ => Err(Failure::UndoStale(title)),
			};
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), expected, "{edit:?}");
			assert_eq!(fs::read_to_string(&file).ok().as_deref(), edit);
			// and the entry stands in the way of nothing that was done before
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{edit:?}");
		}
	}

	#[test]
	fn undo_test_link_second_name_or_folder_where_the_file_was_is_left_alone_and_stands_in_no_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("stand in");
		let place = folder.join(".gitignore");
		let elsewhere = sandbox.root().join("elsewhere");
		let held = fs::read(folder.join(".git/info/exclude")).ok();
		// each leaves the bytes that the action left within reach, where an undo that took them for the file
		// would cut them
		let stand_ins: [&dyn Fn(); 3] = [
			&|| {
				fs::rename(&place, &elsewhere).expect("moved");
				symlink(&elsewhere, &place).expect("a link");
			},
			&|| fs::hard_link(&place, &elsewhere).expect("a second name"),
			&|| {
				fs::rename(&place, &elsewhere).expect("moved");
				fs::create_dir(&place).expect("a folder");
			},
		];
		for (number, stand_in) in stand_ins.into_iter().enumerate() {
			fs::write(&place, "kept\n").expect("written");
			let exclude = Action::Ignore(NewPattern::file("first"), PatternFile::Exclude);
			assert_eq!(sandbox.apply(&folder, exclude), Ok(Done::Quietly));
			assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
			stand_in();
			let kind = |place: &Path| place.symlink_metadata().expect("there").file_type();
			let (start, target) = (kind(&place), place.read_link().ok());
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoStale(String::from("Ignore x"))),
				"{number}"
			);
			// the pattern that was added before is still one to take back
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Ignore first"))),
				"{number}"
			);
			assert_eq!(fs::read(folder.join(".git/info/exclude")).ok(), held, "{number}");
			assert_eq!(kind(&place), start, "{number}");
			assert_eq!(place.read_link().ok(), target, "{number}");
			assert_eq!(fs::read_to_string(&elsewhere).expect("readable"), "kept\n/x\n", "{number}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo), "{number}");
			if start.is_dir() {
				fs::remove_dir(&place).expect("removed");
			} else {
				fs::remove_file(&place).expect("removed");
			}
			fs::remove_file(&elsewhere).expect("removed");
		}
	}

	#[test]
	fn put_patterns_back_test_link_that_took_the_place_of_the_file_after_the_look_is_not_cut_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("swapped back");
		let file = folder.join(".gitignore");
		fs::write(&file, "kept\n").expect("written");
		assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
		let (entry, after) = Sandbox::finished_entry(&folder);
		// the same bytes in a file somewhere else, which the look of a moment ago took for the file itself
		let elsewhere = sandbox.root().join("elsewhere");
		fs::rename(&file, &elsewhere).expect("moved");
		symlink(&elsewhere, &file).expect("a link");
		let repository = sandbox.open(&folder);
		let undone = smol::block_on(repository.put_patterns_back(&entry, &after, &after));
		assert_eq!(undone, Err(Sandbox::link_not_followed()));
		assert_eq!(fs::read_to_string(&elsewhere).expect("readable"), "kept\n/x\n");
	}

	#[test]
	fn put_patterns_back_test_edit_made_after_the_look_is_neither_cut_nor_removed() {
		let sandbox = Sandbox::new();
		// a file that was there and a file that the action made
		for (number, held) in [Some("kept\n"), None].into_iter().enumerate() {
			let folder = sandbox.repository(&format!("edited after the look {number}"));
			let file = folder.join(".gitignore");
			if let Some(held) = held {
				fs::write(&file, held).expect("written");
			}
			assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
			let (entry, after) = Sandbox::finished_entry(&folder);
			// shorter and longer than what the action left, and in no undo entry
			let edit = "written by hand\nand more\n";
			fs::write(&file, edit).expect("written");
			let repository = sandbox.open(&folder);
			let undone = smol::block_on(repository.put_patterns_back(&entry, &after, &after));
			assert_eq!(undone, Err(Failure::UndoStale(String::from("Ignore x"))), "{held:?}");
			assert_eq!(fs::read_to_string(&file).ok().as_deref(), Some(edit));
			assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Ignore x"))), "{held:?}");
		}
	}

	#[test]
	fn put_patterns_back_test_planted_entry_cuts_no_more_than_one_line_off_the_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("planted");
		let file = folder.join(".gitignore");
		let planted = [
			serde_json::json!(b"keep\n"),
			serde_json::json!(b"keep\nm"),
			serde_json::json!(b""),
			serde_json::json!(b"other\nme\n"),
			serde_json::json!(b"keep\nme\n/x\n"),
			serde_json::Value::Null,
		];
		for before in planted {
			fs::write(&file, "keep\nme\n").expect("written");
			assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
			let (entry, mut json) = Sandbox::newest_entry(&folder);
			json["before"]["patterns"]["bytes"] = before.clone();
			fs::write(&entry, json.to_string()).expect("the entry is replaced");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Err(Failure::UndoStale(String::from("Ignore x"))), "{before}");
			assert_eq!(fs::read_to_string(&file).expect("still there"), "keep\nme\n/x\n", "{before}");
		}
		// and a file that the entry says the action made is not removed while it holds more than the one line
		fs::remove_file(&file).expect("removed");
		assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
		let (entry, mut json) = Sandbox::newest_entry(&folder);
		fs::write(&file, "mine\n/x\n").expect("written");
		json["after"]["patterns"]["bytes"] = serde_json::json!(b"mine\n/x\n");
		fs::write(&entry, json.to_string()).expect("the entry is replaced");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Ignore x"))));
		assert_eq!(fs::read_to_string(&file).expect("still there"), "mine\n/x\n");
	}

	#[test]
	fn put_patterns_back_test_planted_line_that_is_two_lines_cuts_nothing_off_the_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("planted line");
		let file = folder.join(".gitignore");
		fs::write(&file, "keep\nme\n").expect("written");
		assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
		// an entry that agrees with itself and with the file, and says that the action wrote the last two lines
		let (entry, mut json) = Sandbox::newest_entry(&folder);
		json["before"]["patterns"]["bytes"] = serde_json::json!(b"keep\n");
		for state in ["before", "after"] {
			json[state]["patterns"]["line"] = serde_json::json!(b"me\n/x");
		}
		fs::write(&entry, json.to_string()).expect("the entry is replaced");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Ignore x"))));
		assert_eq!(fs::read_to_string(&file).expect("still there"), "keep\nme\n/x\n");
	}

	#[test]
	fn undo_test_pattern_that_the_app_died_over_is_not_guessed_at() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("died");
		let file = folder.join(".gitignore");
		fs::write(&file, "a\n").expect("written");
		let journal = Journal::new(&folder.join(".git"));
		let before = State::Patterns { file: PatternFile::Gitignore, bytes: Some(b"a\n".to_vec()), line: b"/x".to_vec() };
		let begin = || journal.begin(Kind::Ignored, String::from("Ignore x"), before.clone()).expect("written");
		// before it wrote anything
		begin();
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::never_happened("Ignore x")));
		assert_eq!(journal.ids(), Ok(Vec::new()));
		// and after it wrote the line
		begin();
		fs::write(&file, "a\n/x\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoInterrupted(String::from("Ignore x"))));
		assert_eq!(fs::read_to_string(&file).expect("readable"), "a\n/x\n");
	}

	#[test]
	fn ignore_test_file_that_is_larger_than_an_undo_entry_keeps_is_refused_untouched() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("huge");
		Sandbox::untracked(&folder, &["x"]);
		let file = folder.join(".gitignore");
		let largest = "# words\n".repeat((1 << 20) / 8);
		fs::write(&file, format!("{largest}\n")).expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Err(Failure::PatternFileTooLarge));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// the largest file that is taken gets its line and loses it again
		fs::write(&file, &largest).expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.ignore(&folder, NewPattern::file("x")), Ok(Done::Quietly));
		assert_eq!(fs::read_to_string(&file).expect("readable"), format!("{largest}/x\n"));
		assert_eq!(sandbox.ignored(&folder), ["x"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Ignore x"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_line_of_an_editor_that_saved_over_the_new_pattern_is_not_taken_for_the_pattern() {
		// an editor that had the file open since before the action saves its own version right after the pattern was
		// written, and before the app looks at what it left
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *--git-path*) grep -q '^/x$' .git/info/exclude && [ ! -e ../saved ] && printf 'kept\\nwritten by hand\\n' > .git/info/exclude && : > ../saved;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.repository("saved over");
		Sandbox::ignoring(&folder, "kept\n");
		let exclude = Action::Ignore(NewPattern::file("x"), PatternFile::Exclude);
		sandbox.apply(&folder, exclude).ok();
		let file = folder.join(".git/info/exclude");
		let saved = "kept\nwritten by hand\n";
		assert_eq!(fs::read_to_string(&file).expect("readable"), saved);
		// whatever the undo answers, the line is none that the app wrote
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read_to_string(&file).expect("readable"), saved, "{undone:?}");
	}

	#[test]
	fn undo_test_line_of_an_editor_is_kept_when_the_pattern_was_refused() {
		// the editor adds a line and the file is locked after the app read it and before it adds the pattern
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *'--exclude '*) printf 'written by hand\\n' >> .gitignore; chmod 444 .gitignore;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.repository("refused");
		let file = folder.join(".gitignore");
		fs::write(&file, "kept\n").expect("written");
		assert_eq!(
			sandbox.ignore(&folder, NewPattern::file("x")),
			Err(Failure::FileUnwritable(ErrorKind::PermissionDenied))
		);
		fs::set_permissions(&file, Permissions::from_mode(0o644)).expect("writable again");
		// nothing was added, so there is nothing to take back
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read_to_string(&file).expect("readable"), "kept\nwritten by hand\n", "{undone:?}");
	}

	#[test]
	fn undo_test_line_end_that_an_editor_added_before_the_pattern_was_written_is_kept() {
		// the editor saves after the app read the file and before it adds the line, while git lists the tracked files
		let sandbox =
			Sandbox::with_program("case \"$*\" in *'--exclude '*) printf '\\n' >> .gitignore;; esac\nexec git \"$@\"");
		let folder = sandbox.repository("line end");
		let file = folder.join(".gitignore");
		for held in ["kept\n", "kept"] {
			fs::write(&file, held).expect("written");
			sandbox.ignore(&folder, NewPattern::file("x")).ok();
			let saved = format!("{held}\n");
			let added = format!("{saved}/x\n");
			assert_eq!(fs::read_to_string(&file).expect("readable"), added);
			// an undo that is refused leaves the new pattern, and one that is not takes nothing but that
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let left = fs::read_to_string(&file).expect("readable");
			assert!([&saved, &added].contains(&&left), "{held:?} became {left:?} after {undone:?}");
		}
	}

	#[test]
	fn ignore_test_patterns_outside_a_sparse_checkout_go_on_counting() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 2] = [(".gitignore", b"secret\n"), ("inside", b"1\n")];
		let folder = sandbox.committed("sparse", &files);
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/inside"]);
		Sandbox::untracked(&folder, &["secret", "x"]);
		// git reads the patterns from the index where the checkout leaves their file out
		assert!(!folder.join(".gitignore").exists());
		assert_eq!(sandbox.ignored(&folder), ["secret"]);
		let done = sandbox.ignore(&folder, NewPattern::file("x"));
		let ignored = sandbox.ignored(&folder);
		assert!(ignored.contains(&String::from("secret")), "only {ignored:?} after {done:?}");
	}

	#[test]
	fn ignore_test_only_a_gitignore_that_a_sparse_checkout_leaves_out_is_refused() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 2] = [(".gitignore", b"secret\n"), ("inside", b"1\n")];
		// git reads a file that was only deleted from nowhere, so a new one takes no pattern away
		let deleted = sandbox.committed("deleted", &files);
		fs::remove_file(deleted.join(".gitignore")).expect("removed");
		assert_eq!(sandbox.ignore(&deleted, NewPattern::file("x")), Ok(Done::Quietly));
		assert_eq!(fs::read_to_string(deleted.join(".gitignore")).expect("written"), "/x\n");
		let sparse = sandbox.committed("left out", &files);
		sandbox.git(&sparse, &["sparse-checkout", "set", "--no-cone", "/inside"]);
		Sandbox::untracked(&sparse, &["secret", "x", "y"]);
		let start = sandbox.snapshot(&sparse);
		assert_eq!(sandbox.ignore(&sparse, NewPattern::file("x")), Err(Failure::PatternsNotCheckedOut));
		assert_eq!(sandbox.snapshot(&sparse), start);
		assert_eq!(sandbox.undoable(&sparse), Ok(None));
		// the private patterns are no file of the checkout, and count beside the ones in the index
		let exclude = Action::Ignore(NewPattern::file("x"), PatternFile::Exclude);
		assert_eq!(sandbox.apply(&sparse, exclude), Ok(Done::Quietly));
		assert_eq!(sandbox.ignored(&sparse), ["secret", "x"]);
		// a file that stands there is the one that git reads, whatever the checkout leaves out
		fs::write(sparse.join(".gitignore"), "mine\n").expect("written");
		assert_eq!(sandbox.ignore(&sparse, NewPattern::file("y")), Ok(Done::Quietly));
		assert_eq!(fs::read_to_string(sparse.join(".gitignore")).expect("written"), "mine\n/y\n");
		assert_eq!(sandbox.ignored(&sparse), ["x", "y"]);
	}

	#[test]
	fn ignore_test_link_in_place_of_the_folder_of_the_private_patterns_is_not_written_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("linked folder");
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		fs::write(elsewhere.join("exclude"), "not of this repository\n").expect("written");
		let info = folder.join(".git/info");
		fs::remove_dir_all(&info).ok();
		symlink(&elsewhere, &info).expect("a link");
		let exclude = Action::Ignore(NewPattern::file("x"), PatternFile::Exclude);
		let done = sandbox.apply(&folder, exclude);
		assert_eq!(
			fs::read_to_string(elsewhere.join("exclude")).expect("readable"),
			"not of this repository\n",
			"{done:?}"
		);
	}

	#[test]
	fn undo_test_link_in_place_of_the_folder_of_the_private_patterns_is_not_cut_through() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("linked folder since");
		let exclude = || Action::Ignore(NewPattern::file("x"), PatternFile::Exclude);
		assert_eq!(sandbox.apply(&folder, exclude()), Ok(Done::Quietly));
		// the folder goes somewhere else with the bytes that the action left, and a link stands where it was
		let info = folder.join(".git/info");
		let elsewhere = sandbox.root().join("elsewhere");
		fs::rename(&info, &elsewhere).expect("moved");
		symlink(&elsewhere, &info).expect("a link");
		let held = fs::read(elsewhere.join("exclude")).expect("readable");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Ignore x"))));
		assert_eq!(sandbox.apply(&folder, exclude()), Err(Failure::NoPlainPatternFile));
		assert_eq!(fs::read(elsewhere.join("exclude")).expect("readable"), held);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}
}
