use {
	super::{Field, GitError, IndexEntry, IndexPath, Repository, Unreadable, Warnings},
	crate::{
		command::{Effect, Invocation},
		query::Query,
	},
	smol::fs,
	std::{
		ffi::OsStr,
		io::ErrorKind,
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::{Path, PathBuf},
	},
};

/// what stands under a name in a commit or in the working copy
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
	File(Vec<u8>),
	/// the path that a link points to, which is never followed
	Link(Vec<u8>),
	/// the commit of another repository
	Submodule(String),
	TooLarge,
}

impl Content {
	/// more than a text may have that is shown line by line, because an image is a larger file
	const LIMIT: u64 = 64 * 1024 * 1024;
}

impl IndexEntry {
	/// one file of a commit in the very words in which git lists the ones of the index
	const OF_COMMIT: [&'static str; 5] =
		["ls-tree", "-r", "-z", "--full-tree", "--format=%(objectmode) %(objectname) 0%x09%(path)"];
}

impl Repository {
	/// every file of a commit, or without one every file that git tracks in the working copy, in git's own order
	/// only the names, because the log keeps the whole list and looks through it for passwords
	pub async fn files_of(&self, commit: Option<&str>) -> Result<Vec<PathBuf>, GitError> {
		let Some(commit) = commit else {
			return self.tracked().await;
		};
		let options = ["ls-tree", "-r", "-z", "--full-tree", "--name-only"];
		let list = Invocation::git(Effect::Reads, &self.folder, &options).hash(commit)?;
		self.listed_names(list).await
	}

	/// the files that have every one of some words somewhere in them, in a commit, or without one in the working copy
	/// as it is on the disk
	/// no program of the repository runs for it, and what is no text is left out
	pub async fn files_holding(&self, words: &Query, commit: Option<&str>) -> Result<Vec<PathBuf>, GitError> {
		let (kind, texts) = words.for_git(false);
		let options = [
			"grep",
			kind,
			"--ignore-case",
			"--all-match",
			"--files-with-matches",
			"--null",
			"-I",
			"--full-name",
			"--no-color",
			"--no-textconv",
			"--no-recurse-submodules",
		];
		let grep = Invocation::git(Effect::Reads, &self.folder, &options).as_spelled();
		let grep = texts.into_iter().fold(grep, |grep, text| grep.option("-e", text));
		let grep = match commit {
			Some(commit) => grep.hash(commit)?,
			None => grep,
		};
		let found = match Self::read(&self.runner, grep, Warnings::SpoilTheAnswer).await {
			// this is how git says that there is none, which it also does after a file that it could not read
			Err(GitError::Refused(none)) if none.exit == Some(1) && none.errors.is_empty() => Vec::new(),
			found => found?,
		};
		// a name follows the commit and a colon
		let before = commit.map_or(0, |commit| commit.len() + 1);
		let names = found.split(|byte| *byte == 0);
		let names = names.filter_map(|name| name.get(before..).filter(|name| !name.is_empty()));
		Ok(names.map(|name| PathBuf::from(OsStr::from_bytes(name))).collect())
	}

	/// what one of these files holds, in the commit it was listed in or on the disk
	pub async fn file_content(&self, path: &Path, commit: Option<&str>) -> Result<Content, GitError> {
		let list = match commit {
			Some(commit) => Invocation::git(Effect::Reads, &self.folder, &IndexEntry::OF_COMMIT).hash(commit)?,
			None => Invocation::git(Effect::Reads, &self.folder, &IndexPath::LIST),
		};
		let list = list.paths([path]);
		let output = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let found = IndexPath::parse(&output).ok_or(GitError::Unreadable(Unreadable::Files))?;
		// a folder that took the name of the file is listed with what is in it
		let found = found.iter().find(|file| Path::new(OsStr::from_bytes(&file.path)) == path);
		let entry = found.and_then(|file| file.entries.first());
		let entry = entry.ok_or(GitError::FileUnreadable(ErrorKind::NotFound))?;
		if entry.mode == IndexEntry::SUBMODULE {
			return Ok(Content::Submodule(entry.blob.clone()));
		}
		if commit.is_none() {
			return self.content_on_disk(path).await;
		}
		let asked = |options: &[&'static str]| Invocation::git(Effect::Reads, &self.folder, options).hash(&entry.blob);
		// asked first, because a file of any size would come into the memory as a whole
		let size = asked(&["cat-file", "-s"])?;
		let size = Self::read(&self.runner, size, Warnings::AreBesideThePoint).await?;
		let size = Field::number(size.trim_ascii_end());
		if size.ok_or(GitError::Unreadable(Unreadable::Files))? as u64 > Content::LIMIT {
			return Ok(Content::TooLarge);
		}
		let content = asked(&["cat-file", "blob"])?;
		let content = Self::read(&self.runner, content, Warnings::AreBesideThePoint).await?;
		Ok(match entry.mode == IndexEntry::LINK {
			true => Content::Link(content),
			false => Content::File(content),
		})
	}

	/// a text of the working copy as git takes it in for a diff or a blame, with a line feed behind every line
	/// the disk can hold it in another encoding, or with words in it that git filled in at the checkout
	pub async fn converted(&self, path: &Path) -> Result<Vec<u8>, GitError> {
		// git runs the content filters of the repository on the file
		self.check_programs().await?;
		// compared with nothing at all, the whole file is new
		let options = ["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--text"];
		let diff = Invocation::git(Effect::Reads, &self.folder, &options).hash(&self.empty_tree().await?)?.paths([path]);
		let output = Self::read(&self.runner, diff, Warnings::AreBesideThePoint).await?;
		let lines = output.split_inclusive(|byte| *byte == b'\n');
		// the header names the file behind plus signs too, so only what follows it counts
		let lines = lines.skip_while(|line| !line.starts_with(b"@@"));
		let lines = lines.filter_map(|line| line.strip_prefix(b"+"));
		Ok(lines.collect::<Vec<_>>().concat())
	}

	async fn content_on_disk(&self, path: &Path) -> Result<Content, GitError> {
		let (file, metadata) = self.file_on_disk(path).await?;
		if metadata.is_symlink() {
			let target = fs::read_link(&file).await.map_err(GitError::unreadable)?;
			Ok(Content::Link(target.into_os_string().into_vec()))
		} else if metadata.is_dir() {
			// the file is gone, and a folder took its name
			Err(GitError::FileUnreadable(ErrorKind::IsADirectory))
		} else if !metadata.is_file() {
			// reading a pipe or a device would wait forever or never end
			Err(GitError::FileUnreadable(ErrorKind::InvalidInput))
		} else if metadata.len() > Content::LIMIT {
			Ok(Content::TooLarge)
		} else {
			Self::content_of(&file).await.map(Content::File)
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Content,
		crate::{
			command::{Effect, Invocation},
			git::GitError,
			query::Query,
			sandbox::Sandbox,
		},
		std::{
			fs,
			io::ErrorKind,
			os::unix::{ffi::OsStrExt, fs::symlink},
			path::{Path, PathBuf},
			process::Command,
		},
	};

	impl Sandbox {
		fn browsed(&self, folder: &Path, commit: Option<&str>) -> Vec<PathBuf> {
			smol::block_on(self.open(folder).files_of(commit)).expect("a list")
		}

		fn content(&self, folder: &Path, commit: Option<&str>, name: &str) -> Result<Content, GitError> {
			smol::block_on(self.open(folder).file_content(Path::new(name), commit))
		}
	}

	#[test]
	fn files_holding_test_every_word_is_in_the_file_and_only_in_texts_of_that_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("holding");
		fs::create_dir(folder.join("sub")).expect("a folder");
		for (name, content) in [
			("both", &b"one Time_Wall_Clock\n\nand a.c\n"[..]),
			("sub/-x", b"time_wall_clock"),
			("line\nfeed", b"abc time_wall_clock"),
			("caf\u{e9}", "u\u{308}ber".as_bytes()),
			("latin", b"\xE9 time_wall_clock\n"),
			("binary", b"time_wall_clock\0"),
			("empty", b""),
		] {
			fs::write(folder.join(name), content).expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "all");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		fs::write(folder.join("empty"), "time_wall_clock is new").expect("written");
		fs::write(folder.join("untracked"), "time_wall_clock").expect("written");
		let found = |words: &str, commit: Option<&str>| {
			let repository = sandbox.open(&folder);
			let query = Query::new(words);
			let found = smol::block_on(repository.files_holding(&query, commit));
			let mut found = found.expect("a list");
			found.sort();
			found
		};
		let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
		let clock = ["both", "latin", "line\nfeed", "sub/-x"];
		assert_eq!(found("time_wall_CLOCK", Some(&commit)), paths(&clock));
		let on_disk = ["both", "empty", "latin", "line\nfeed", "sub/-x"];
		assert_eq!(found("time_wall_clock", None), paths(&on_disk));
		// on lines of their own, in any order, and a sign is only itself
		for commit in [Some(&commit[..]), None] {
			assert_eq!(found("a.c TIME_wall", commit), paths(&["both"]));
			assert_eq!(found("\u{dc}ber", commit), paths(&["caf\u{e9}"]));
			assert_eq!(found("--all", commit), paths(&[]));
			assert_eq!(found("one gone", commit), paths(&[]));
		}
		let missing = "1".repeat(commit.len());
		let repository = sandbox.open(&folder);
		let query = Query::new("one");
		let refused = smol::block_on(repository.files_holding(&query, Some(&missing)));
		assert!(matches!(refused, Err(GitError::Refused(_))));
	}

	#[test]
	fn files_holding_test_nothing_that_the_repository_names_is_run() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("programs", &[("file", b"words\n")]);
		let ran = sandbox.root().join("ran");
		let program = &*format!("touch '{}'; cat", ran.display()).leak();
		for name in [
			"filter.x.clean",
			"filter.x.smudge",
			"filter.x.process",
			"diff.x.textconv",
			"diff.x.command",
			"core.fsmonitor",
			"core.pager",
			"pager.grep",
		] {
			sandbox.git(&folder, &["config", name, program]);
		}
		// with a setting of the repository that would put colors or numbers into the names
		for (name, value) in [("color.grep", "always"), ("grep.lineNumber", "true")] {
			sandbox.git(&folder, &["config", name, value]);
		}
		fs::write(folder.join(".gitattributes"), "* filter=x diff=x\n").expect("written");
		fs::write(folder.join("file"), "words changed\n").expect("written");
		let repository = sandbox.open(&folder);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		for commit in [Some(&commit[..]), None] {
			let query = Query::new("words");
			let found = smol::block_on(repository.files_holding(&query, commit));
			let found = found.expect("a list");
			assert_eq!(found, [PathBuf::from("file")]);
		}
		assert!(!ran.exists());
	}

	#[test]
	fn files_of_test_commit_and_index_list_the_same_files_whatever_their_names_and_kinds() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("odd");
		fs::create_dir_all(folder.join("sub/deep")).expect("a folder");
		let names = ["-dash", "a b", "line\nfeed", "quote\"d", "sub/deep/file", "sub/tab\there", "\u{fc}ml\u{e4}ut"];
		for name in names {
			fs::write(folder.join(name), name).expect("written");
		}
		symlink("nowhere", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		// a name that is no text, which only the index of a repository from elsewhere can hold on this disk
		let blob = sandbox.text(&folder, &["rev-parse", ":a b"]);
		let line = [format!("100644 {blob}\t").as_bytes(), b"caf\xE9\0"].concat();
		let add = &["update-index", "-z", "--index-info"];
		let add = Invocation::git(Effect::Writes, &folder, add).input(line);
		assert!(sandbox.run(add).succeeded());
		sandbox.git(&folder, &["commit", "--quiet", "--message=odd"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let listed = sandbox.browsed(&folder, Some(&commit));
		assert_eq!(listed, sandbox.browsed(&folder, None));
		let found = listed.iter().map(|file| file.as_os_str().as_bytes());
		let expected: [&[u8]; 12] = [
			b"-dash",
			b".gitmodules",
			b"a b",
			b"caf\xE9",
			b"file",
			b"inner",
			b"line\nfeed",
			b"link",
			b"quote\"d",
			b"sub/deep/file",
			b"sub/tab\there",
			"\u{fc}ml\u{e4}ut".as_bytes(),
		];
		assert_eq!(found.collect::<Vec<_>>(), expected);
		// every one of them is found under its name, and no sign in a name stands for something else
		for commit in [Some(&commit[..]), None] {
			for name in names {
				let content = Ok(Content::File(Vec::from(name)));
				assert_eq!(sandbox.content(&folder, commit, name), content, "{name:?}");
			}
			for name in ["*", "sub", "sub/deep/f*", "nothing"] {
				assert_eq!(
					sandbox.content(&folder, commit, name),
					Err(GitError::FileUnreadable(ErrorKind::NotFound)),
					"{name} {commit:?}"
				);
			}
		}
		// the files of an older commit are the ones it had
		let first = sandbox.text(&folder, &["rev-parse", "HEAD~2"]);
		let first = sandbox.browsed(&folder, Some(&first));
		assert_eq!(first, [PathBuf::from("file")]);
		// a word that is no hash never gets to git
		let word = smol::block_on(sandbox.open(&folder).files_of(Some("--output=x")));
		assert!(matches!(word, Err(GitError::Invocation(_))), "{word:?}");
	}

	#[test]
	fn files_of_test_repository_without_a_commit_and_one_with_longer_hashes() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		assert_eq!(sandbox.browsed(&empty, None), Vec::<PathBuf>::new());
		let folder = sandbox.root().join("sha256");
		fs::create_dir(&folder).expect("a new folder");
		sandbox.git(&folder, &["init", "--quiet", "--object-format=sha256"]);
		sandbox.commit(&folder, "file", "one\n");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(commit.len(), 64);
		assert_eq!(sandbox.content(&folder, Some(&commit), "file"), Ok(Content::File(b"one\n".to_vec())));
	}

	#[test]
	fn file_content_test_commit_gives_what_it_holds_and_the_working_copy_what_is_on_the_disk() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("kinds");
		fs::write(folder.join("binary"), b"\0\xff\r\n").expect("written");
		symlink("../elsewhere", folder.join("link")).expect("a link");
		for name in ["gone", "folder", "pipe"] {
			fs::write(folder.join(name), "1\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=kinds"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let inner = sandbox.text(&folder, &["rev-parse", "HEAD:inner"]);
		fs::write(folder.join("binary"), "text now").expect("written");
		for name in ["gone", "folder", "pipe", "link"] {
			fs::remove_file(folder.join(name)).expect("removed");
		}
		fs::create_dir(folder.join("folder")).expect("a folder");
		symlink("/etc/hosts", folder.join("link")).expect("a link");
		let made = Command::new("mkfifo").arg(folder.join("pipe")).status();
		assert!(made.expect("mkfifo runs").success());
		let file = |content: &[u8]| Ok(Content::File(content.to_vec()));
		let link = |target: &[u8]| Ok(Content::Link(target.to_vec()));
		let unreadable = |kind: ErrorKind| Err(GitError::FileUnreadable(kind));
		for (name, in_commit, on_disk) in [
			("binary", file(b"\0\xff\r\n"), file(b"text now")),
			("link", link(b"../elsewhere"), link(b"/etc/hosts")),
			("gone", file(b"1\n"), unreadable(ErrorKind::NotFound)),
			("folder", file(b"1\n"), unreadable(ErrorKind::IsADirectory)),
			// which would never end if it was read
			("pipe", file(b"1\n"), unreadable(ErrorKind::InvalidInput)),
			("inner", Ok(Content::Submodule(inner.clone())), Ok(Content::Submodule(inner))),
		] {
			assert_eq!(sandbox.content(&folder, Some(&commit), name), in_commit, "{name}");
			assert_eq!(sandbox.content(&folder, None, name), on_disk, "{name}");
		}
	}

	#[test]
	fn converted_test_lines_are_the_ones_that_git_takes_in_whatever_they_look_like() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("converted");
		let attributes = "dos text\nident ident\nquiet -diff\n";
		// each as the disk holds it and as git takes it in
		let files: [(&str, &[u8], &[u8]); 9] = [
			("-dash", b"@@ -1 +1 @@\n", b"@@ -1 +1 @@\n"),
			("line\n@@\n+feed", b"1\n", b"1\n"),
			("signs", b"+++ b/x\n--- a/x\n\\ No newline\n\n-\n+", b"+++ b/x\n--- a/x\n\\ No newline\n\n-\n+\n"),
			("dos", b"1\r\n2\r\n", b"1\n2\n"),
			("ident", b"$Id: something $\n", b"$Id$\n"),
			("quiet", b"1\n", b"1\n"),
			("binary", b"a\0b\n\xff", b"a\0b\n\xff\n"),
			("empty", b"", b""),
			("caf\u{e9}", b"caf\xe9\n", b"caf\xe9\n"),
		];
		fs::write(folder.join(".gitattributes"), attributes).expect("written");
		for (name, content, _) in files {
			fs::write(folder.join(name), content).expect("written");
		}
		let repository = sandbox.open(&folder);
		let holds = |when: &str| {
			for (name, _, expected) in files {
				let converted = smol::block_on(repository.converted(Path::new(name)));
				assert_eq!(converted.as_deref(), Ok(expected), "{name:?} {when}");
			}
		};
		// known to git without any content, then staged without a commit, then committed
		sandbox.git(&folder, &["add", "--intent-to-add", "--all"]);
		holds("intended");
		sandbox.git(&folder, &["add", "--all"]);
		holds("staged");
		sandbox.git(&folder, &["commit", "--quiet", "--message=files"]);
		holds("committed");
	}

	#[test]
	fn converted_test_file_in_conflict_shows_what_stands_in_the_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("conflict", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "ours\n");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "other"]);
		assert!(!sandbox.run(merge).succeeded());
		let on_disk = fs::read(folder.join("file")).expect("a file");
		assert!(on_disk.starts_with(b"<<<<<<<"));
		let converted = smol::block_on(sandbox.open(&folder).converted(Path::new("file")));
		assert_eq!(converted, Ok(on_disk));
	}

	#[test]
	fn file_content_test_folder_that_became_a_link_never_leads_outside() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("inside");
		fs::create_dir(folder.join("sub")).expect("a folder");
		sandbox.commit(&folder, "sub/file", "mine\n");
		let outside = sandbox.root().join("outside");
		fs::create_dir(&outside).expect("a folder");
		fs::write(outside.join("file"), "secret\n").expect("written");
		fs::remove_dir_all(folder.join("sub")).expect("removed");
		symlink(&outside, folder.join("sub")).expect("a link");
		assert_eq!(sandbox.content(&folder, None, "sub/file"), Err(GitError::FileUnreadable(ErrorKind::NotADirectory)));
	}

	#[test]
	fn file_content_test_file_of_any_size_is_measured_before_it_is_read() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("large");
		// a file with nothing in it takes no room on the disk, and git packs it to next to nothing
		let large = fs::File::create(folder.join("large")).expect("a file");
		large.set_len(Content::LIMIT + 1).expect("a length");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=large"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		for commit in [Some(&commit[..]), None] {
			assert_eq!(sandbox.content(&folder, commit, "large"), Ok(Content::TooLarge));
		}
		let commands = sandbox.entries().into_iter().map(|entry| entry.command);
		let mut commands = commands.collect::<Vec<_>>();
		commands.retain(|command| command.contains("cat-file blob"));
		assert_eq!(commands, [""; 0]);
	}
}
