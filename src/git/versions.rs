use {
	super::{Field, FileDiff, GitError, Repository, Warnings},
	crate::command::{Effect, Invocation, Passage},
	smol::fs,
	std::{
		ffi::OsStr,
		io::ErrorKind,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// where one version of a changed file is
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Version {
	/// in git under this hash
	Stored(String),
	/// in the working tree, with the hash that it had when git looked at it last, and none where git never does
	OnDisk { path: PathBuf, hash: Option<String> },
}

/// what a diff compares, where one side is missing for a file that is new or deleted
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Versions {
	pub old: Option<Version>,
	pub new: Option<Version>,
}

/// one version of a file as it was read
#[derive(Debug, PartialEq, Eq)]
pub enum VersionContent {
	Bytes(Vec<u8>),
	/// more bytes than were asked for at most, of which none was read
	TooLarge(u64),
}

impl Versions {
	/// both versions as git has them, and nothing where the content is the same or the file is in conflict
	pub fn stored(diff: &FileDiff) -> Option<Self> {
		let blobs = diff.blobs.clone()?;
		Some(Self { old: blobs.old.map(Version::Stored), new: blobs.new.map(Version::Stored) })
	}

	/// the versions of a change that is not staged, whose new one git does not have
	pub fn unstaged(diff: &FileDiff, path: &Path) -> Option<Self> {
		let on_disk = |hash| Version::OnDisk { path: path.to_path_buf(), hash };
		match (diff.blobs.clone(), &diff.new_path) {
			(Some(blobs), _) => {
				Some(Self { old: blobs.old.map(Version::Stored), new: blobs.new.map(|hash| on_disk(Some(hash))) })
			}
			// a file that git doesn't track has no names in its diff
			(None, None) => Some(Self { old: None, new: Some(on_disk(None)) }),
			(None, Some(_)) => None,
		}
	}

	/// whether versions that are equal to these hold the same bytes
	pub fn are_certain(&self) -> bool {
		!matches!(self.new, Some(Version::OnDisk { hash: None, .. }))
	}
}

impl Repository {
	/// one version of a file, byte for byte
	pub async fn content(&self, version: &Version) -> Result<VersionContent, GitError> {
		self.content_up_to(version, Passage::LIMIT).await
	}

	/// a larger one is only measured, because git would write all of it to the drive first
	pub async fn content_up_to(&self, version: &Version, limit: usize) -> Result<VersionContent, GitError> {
		let limit = limit as u64;
		match version {
			Version::Stored(hash) => {
				let size = Invocation::git(Effect::Reads, &self.folder, &["cat-file", "-s"]);
				let size = size.operand(hash)?;
				let size = Self::read(&self.runner, size, Warnings::SpoilTheAnswer).await?;
				let size = Field::number(size.trim_ascii_end());
				let size = size.ok_or(GitError::FileUnreadable(ErrorKind::InvalidData))? as u64;
				if size > limit {
					return Ok(VersionContent::TooLarge(size));
				}
				let passage = self.runner.passage();
				let passage = passage.map_err(GitError::unwritable)?;
				let into = passage.folder();
				let unpack = Invocation::unpack(&self.folder, &self.git_directory, into, hash)?;
				let name = Self::read(&self.runner, unpack, Warnings::SpoilTheAnswer).await?;
				let file = into.join(OsStr::from_bytes(name.trim_ascii_end()));
				Ok(VersionContent::Bytes(fs::read(file).await.map_err(GitError::unreadable)?))
			}
			Version::OnDisk { path, .. } => {
				let (file, metadata) = self.file_on_disk(path).await?;
				if metadata.is_symlink() {
					// git stores a link as the path it points to
					let target = fs::read_link(&file).await.map_err(GitError::unreadable)?;
					let target = target.into_os_string().into_encoded_bytes();
					return Ok(VersionContent::Bytes(target));
				}
				if !metadata.is_file() {
					// reading a pipe or a device would wait forever or never end
					return Err(GitError::FileUnreadable(ErrorKind::InvalidInput));
				}
				if metadata.len() > limit {
					return Ok(VersionContent::TooLarge(metadata.len()));
				}
				Ok(VersionContent::Bytes(Self::content_of(&file).await?))
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Version, VersionContent, Versions},
		crate::{
			command::Passage,
			git::{FileDiff, GitError, Side},
			sandbox::Sandbox,
		},
		std::{
			ffi::OsStr,
			fs::{self, File},
			io::ErrorKind,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		fn version_content(&self, folder: &Path, version: &Version) -> Result<VersionContent, GitError> {
			smol::block_on(self.open(folder).content(version))
		}
	}

	impl Version {
		fn on_disk(path: &str) -> Self {
			Self::OnDisk { path: PathBuf::from(path), hash: None }
		}
	}

	#[test]
	fn content_test_stored_version_is_exact_and_neither_the_log_nor_the_disk_keeps_it() {
		let sandbox = Sandbox::new();
		let sha256 = sandbox.root().join("sha256");
		fs::create_dir(&sha256).expect("a new folder");
		sandbox.git(&sha256, &["init", "--quiet", "--object-format=sha256"]);
		let first = sandbox.repository("sha1");
		// a rule for line ends changes what git writes into the working tree, and never what an image holds
		let content = b"\x89PNG\r\n\x1a\nPIXELS\0\r\n\xff\n\n";
		for folder in [&first, &sha256] {
			fs::write(folder.join(".gitattributes"), "* text eol=crlf ident\n").expect("written");
			fs::write(folder.join("image"), content).expect("written");
			let hash = sandbox.text(folder, &["hash-object", "-w", "--no-filters", "image"]);
			let before = sandbox.snapshot(folder);
			let read = sandbox.version_content(folder, &Version::Stored(hash));
			assert_eq!(read, Ok(VersionContent::Bytes(content.to_vec())));
			assert_eq!(sandbox.snapshot(folder), before);
		}
		assert!(!sandbox.log_holds(b"PIXELS"));
		assert_eq!(sandbox.left_behind(), 0);
		// both commands stand in the log with the repository that they are about
		let entries = sandbox.entries();
		let folders = entries.iter().rev().take(2).map(|entry| &entry.folder[..]);
		assert!(folders.into_iter().all(|folder| Path::new(folder) == sha256));
	}

	#[test]
	fn content_test_empty_version_and_one_that_git_does_not_have() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("versions", &[("empty", b"")]);
		let hash = sandbox.text(&folder, &["rev-parse", "HEAD:empty"]);
		let read = sandbox.version_content(&folder, &Version::Stored(hash));
		assert_eq!(read, Ok(VersionContent::Bytes(Vec::new())));
		let missing = Version::Stored("1".repeat(40));
		let read = sandbox.version_content(&folder, &missing);
		assert!(matches!(read, Err(GitError::Refused(_))), "{read:?}");
		// a commit is no file, and is what a diff names for a submodule
		let commit = Version::Stored(sandbox.text(&folder, &["rev-parse", "HEAD"]));
		let read = sandbox.version_content(&folder, &commit);
		assert!(matches!(read, Err(GitError::Refused(_))), "{read:?}");
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn content_test_version_in_a_linked_working_tree_and_in_a_submodule_is_found() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("outer");
		sandbox.git(&folder, &["branch", "other"]);
		let linked = sandbox.linked_tree(&folder, "linked", "other");
		for (folder, content) in [(&linked, "outer\n"), (&folder.join("inner"), "inner\n")] {
			let hash = sandbox.text(folder, &["rev-parse", "HEAD:file"]);
			let runner = std::sync::Arc::clone(sandbox.runner());
			let opened = super::Repository::open(folder, runner, &[]);
			let repository = smol::block_on(opened).expect("it opens");
			let read = smol::block_on(repository.content(&Version::Stored(hash)));
			assert_eq!(read, Ok(VersionContent::Bytes(Vec::from(content))));
		}
	}

	#[test]
	fn content_test_repository_whose_files_surround_the_folder_of_the_app_gets_no_file_of_its_own() {
		let sandbox = Sandbox::new();
		// as with a home folder that is a repository, whose config names it
		let home = sandbox.root();
		sandbox.git(home, &["init", "--quiet"]);
		sandbox.set(home, "core.worktree", home);
		let image = home.join("home/image");
		fs::write(&image, b"\x89PNG").expect("written");
		let hash = sandbox.text(home, &["hash-object", "-w", "home/image"]);
		let runner = std::sync::Arc::clone(sandbox.runner());
		let repository = smol::block_on(super::Repository::open(home, runner, &[]));
		let repository = repository.expect("it opens");
		let read = smol::block_on(repository.content(&Version::Stored(hash)));
		assert_eq!(read, Ok(VersionContent::Bytes(b"\x89PNG".to_vec())));
		assert_eq!(sandbox.left_behind(), 0);
		let names = Sandbox::names_in(home);
		let new = names.iter().filter(|name| name.as_encoded_bytes().starts_with(b".merge_file"));
		assert_eq!(new.count(), 0, "{names:?}");
	}

	#[test]
	fn content_test_version_above_the_limit_is_measured_and_never_read() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("versions");
		let limit = Passage::LIMIT as u64;
		for (size, is_read) in [(limit, true), (limit + 1, false)] {
			let file = File::create(folder.join("image")).expect("a file");
			file.set_len(size).expect("a size");
			let hash = sandbox.text(&folder, &["hash-object", "-w", "image"]);
			let commands = sandbox.entries().len();
			for version in [Version::Stored(hash), Version::on_disk("image")] {
				match sandbox.version_content(&folder, &version) {
					Ok(VersionContent::Bytes(bytes)) => {
						assert_eq!((bytes.len() as u64, is_read), (size, true))
					}
					Ok(VersionContent::TooLarge(bytes)) => {
						assert_eq!((bytes, is_read), (size, false))
					}
					Err(error) => panic!("{error}"),
				}
			}
			// git is asked for the size, and only then for the file
			assert_eq!(sandbox.entries().len() - commands, 1 + usize::from(is_read));
		}
	}

	#[test]
	fn content_test_link_is_never_followed_and_a_pipe_is_never_waited_for() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("versions");
		let secret = sandbox.root().join("secret");
		fs::create_dir(&secret).expect("a folder");
		fs::write(secret.join("image"), "SECRET").expect("written");
		symlink("../secret/image", folder.join("link")).expect("a link");
		symlink("../secret", folder.join("folder")).expect("a link");
		let made = std::process::Command::new("mkfifo").arg(folder.join("pipe")).status();
		assert!(made.expect("mkfifo runs").success());
		let read = |path: &str| sandbox.version_content(&folder, &Version::on_disk(path));
		assert_eq!(read("link"), Ok(VersionContent::Bytes(Vec::from("../secret/image"))));
		let unreadable = |kind| Err(GitError::FileUnreadable(kind));
		assert_eq!(read("folder/image"), unreadable(ErrorKind::NotADirectory));
		assert_eq!(read("../secret/image"), unreadable(ErrorKind::InvalidInput));
		assert_eq!(read("pipe"), unreadable(ErrorKind::InvalidInput));
		assert_eq!(read("gone"), unreadable(ErrorKind::NotFound));
	}

	#[test]
	fn unstaged_test_new_version_is_on_the_disk_and_a_missing_side_stays_missing() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 3] = [("changed", b"\0old"), ("gone", b"\0gone"), ("mode", b"\0")];
		let folder = sandbox.committed("versions", &files);
		let repository = sandbox.open(&folder);
		let stored = |name| Some(Version::Stored(sandbox.text(&folder, &["rev-parse", name])));
		fs::write(folder.join("changed"), b"\0new").expect("written");
		fs::remove_file(folder.join("gone")).expect("removed");
		Sandbox::make_executable(&folder.join("mode"));
		fs::write(folder.join("untracked"), b"\0new").expect("written");
		let unstaged = |path: &str| Versions::unstaged(&Sandbox::shown(&repository, Side::Unstaged, path), Path::new(path));
		let changed = unstaged("changed").expect("two versions");
		assert_eq!(changed.old, stored("HEAD:changed"));
		let hash = sandbox.text(&folder, &["hash-object", "changed"]);
		let on_disk = |path: &str, hash| Version::OnDisk { path: PathBuf::from(path), hash };
		assert_eq!(changed.new, Some(on_disk("changed", Some(hash))));
		assert!(changed.are_certain());
		let gone = unstaged("gone").expect("one version");
		assert_eq!((gone.old, gone.new), (stored("HEAD:gone"), None));
		// only its mode changed, so there is nothing to compare
		assert_eq!(unstaged("mode"), None);
		let untracked = smol::block_on(repository.untracked_diff(Path::new("untracked")));
		let untracked = untracked.expect("a diff");
		let untracked = Versions::unstaged(&untracked, Path::new("untracked")).expect("a version");
		// nobody knows what an equal diff would hold the next time
		assert!(!untracked.are_certain());
		assert_eq!((untracked.old, untracked.new), (None, Some(on_disk("untracked", None))));
		// staged, both versions are in git
		sandbox.git(&folder, &["add", "changed"]);
		let staged = Versions::stored(&Sandbox::shown(&repository, Side::Staged, "changed"));
		let index = sandbox.text(&folder, &["rev-parse", ":changed"]);
		let staged = staged.expect("two versions");
		assert_eq!((staged.old, staged.new), (stored("HEAD:changed"), Some(Version::Stored(index))));
	}

	#[test]
	fn stored_test_file_in_conflict_has_no_two_versions() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("versions", &[("image", b"\0start")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "image", "\0theirs");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "image", "\0ours");
		let merge = crate::command::Invocation::git(crate::command::Effect::Writes, &folder, &["merge", "other"]);
		assert!(!sandbox.run(merge).succeeded());
		let diffs = smol::block_on(sandbox.open(&folder).diff(Side::Unstaged, &[Path::new("image")]));
		for diff in diffs.expect("a diff") {
			assert_eq!(Versions::unstaged(&diff, Path::new("image")), None, "{diff:?}");
		}
		let merged = smol::block_on(sandbox.open(&folder).changes_of(OsStr::new("main"), &[]));
		let merged: Vec<FileDiff> = merged.expect("the changes");
		assert!(Versions::stored(&merged[0]).is_some());
	}
}
