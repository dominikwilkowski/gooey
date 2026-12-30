use {
	super::GitError,
	std::{
		ffi::OsString,
		fs::{self, DirBuilder, OpenOptions, Permissions},
		io::{ErrorKind, Write},
		os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
		path::{Path, PathBuf},
	},
};

/// a file of mine that the app writes whole: the new content is written beside it first, and takes its place in
/// one step, so that a crash leaves the old bytes or the new ones and never half of them
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WholeFile {
	file: PathBuf,
	/// whether only i may read it whatever it was before, where a file that stays keeps its mode
	is_mine_alone: bool,
}

impl WholeFile {
	/// more than a file with the keys of a large company, and little enough to hold in memory
	pub(super) const LARGEST: u64 = 16 * 1024 * 1024;
	/// what the unfinished new file is called behind a dot and the name of the old one
	/// the dot keeps it away from every pattern that reads the files beside it, such as `config.*` and `*.conf`
	const UNFINISHED: &'static str = ".gooey-unfinished";
	/// what a new file is for, like everything else beside my keys
	const MINE_ALONE: u32 = 0o600;

	pub fn new(file: PathBuf) -> Self {
		Self { file, is_mine_alone: false }
	}

	/// a file that openssh refuses for every host once somebody else can write it
	pub fn mine_alone(file: PathBuf) -> Self {
		Self { file, is_mine_alone: true }
	}

	pub fn file(&self) -> &Path {
		&self.file
	}

	/// what the file holds, and nothing where there is no file
	pub fn read(&self) -> Result<Option<Vec<u8>>, GitError> {
		// a setting can name anything as this file, and a pipe or a device would never end
		match fs::metadata(&self.file) {
			Ok(metadata) if !metadata.is_file() => Err(GitError::FileUnreadable(ErrorKind::InvalidInput)),
			Ok(metadata) if metadata.len() > Self::LARGEST => Err(GitError::TooLargeToShow),
			Ok(_) => fs::read(&self.file).map(Some).map_err(GitError::unreadable),
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
			Err(error) => Err(GitError::unreadable(error)),
		}
	}

	/// makes the folder of the file where it is missing, for my eyes only
	pub fn make_folder(&self) -> Result<(), GitError> {
		let Some(folder) = self.file.parent() else {
			return Ok(());
		};
		let made = DirBuilder::new().recursive(true).mode(0o700).create(folder);
		made.map_err(GitError::unwritable)
	}

	/// writes new content beside the file, where nothing reads it until it is swapped in
	pub fn draft(&self, content: &[u8]) -> Result<Draft, GitError> {
		// a link is written through to the file it stands for, which would otherwise keep the old lines
		let (file, mode) = match fs::canonicalize(&self.file) {
			Ok(real) => {
				let mode = fs::metadata(&real).map_err(GitError::unwritable)?.permissions().mode();
				(real, mode)
			}
			// a link that leads nowhere is no new file, and is never replaced by one
			Err(error) if error.kind() == ErrorKind::NotFound && !self.file.is_symlink() => {
				(self.file.clone(), Self::MINE_ALONE)
			}
			Err(error) => return Err(GitError::unwritable(error)),
		};
		let mode = match self.is_mine_alone {
			true => Self::MINE_ALONE,
			false => mode,
		};
		let mut name = OsString::from(".");
		name.push(file.file_name().unwrap_or_default());
		name.push(Self::UNFINISHED);
		let unfinished = file.with_file_name(name);
		// what a crash left there is in the way, and a link in its place is removed and never followed
		match fs::remove_file(&unfinished) {
			Err(error) if error.kind() != ErrorKind::NotFound => {
				return Err(GitError::unwritable(error));
			}
			_ => {}
		}
		let mut written =
			OpenOptions::new().write(true).create_new(true).mode(mode).open(&unfinished).map_err(GitError::unwritable)?;
		// from here on the draft goes with whatever fails
		let draft = Draft { whole: self.clone(), file, unfinished };
		// the mode a file is made with goes through the mask of the app, and the old mode must come out whole
		written.set_permissions(Permissions::from_mode(mode)).map_err(GitError::unwritable)?;
		written.write_all(content).map_err(GitError::unwritable)?;
		written.sync_all().map_err(GitError::unwritable)?;
		Ok(draft)
	}

	/// takes the file away, only while it still holds what was read
	pub fn remove(&self, is_as_read: impl FnOnce(Option<&[u8]>) -> bool) -> Result<(), GitError> {
		if !is_as_read(self.read()?.as_deref()) {
			return Err(GitError::FileChangedSince(self.file.clone()));
		}
		match fs::remove_file(&self.file) {
			Err(error) if error.kind() != ErrorKind::NotFound => Err(GitError::FileUnwritable(error.kind())),
			_ => Ok(()),
		}
	}
}

/// new content that lies beside its file, and goes away again unless it is swapped in
#[derive(Debug)]
pub struct Draft {
	whole: WholeFile,
	/// the file that the new content is for, which is where a link leads
	file: PathBuf,
	unfinished: PathBuf,
}

impl Draft {
	/// where the new content lies, for a program that is asked what it makes of it
	pub fn place(&self) -> &Path {
		&self.unfinished
	}

	/// puts the new content in the place of the file, only while the file still holds what the new content was
	/// made from
	/// what an editor, a terminal or another program saved since the file was read is in no other place, and the
	/// new file would take it away
	pub fn swap(self, is_as_read: impl FnOnce(Option<&[u8]>) -> bool) -> Result<(), GitError> {
		if !is_as_read(self.whole.read()?.as_deref()) {
			return Err(GitError::FileChangedSince(self.whole.file.clone()));
		}
		fs::rename(&self.unfinished, &self.file).map_err(GitError::unwritable)
	}
}

impl Drop for Draft {
	fn drop(&mut self) {
		// after a swap nothing is there, and a draft that can't be removed is in nobody's way until the next write
		fs::remove_file(&self.unfinished).ok();
	}
}

#[cfg(test)]
mod tests {
	use {
		super::WholeFile,
		crate::{git::GitError, sandbox::Sandbox},
		std::{
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::Path,
		},
	};

	#[test]
	fn read_test_no_file_is_told_apart_from_an_empty_one_and_a_folder_is_neither() {
		let sandbox = Sandbox::new();
		let file = WholeFile::new(sandbox.root().join("file"));
		assert_eq!(file.read(), Ok(None));
		fs::write(file.file(), b"").expect("written");
		assert_eq!(file.read(), Ok(Some(Vec::new())));
		let folder = WholeFile::new(sandbox.root().to_path_buf());
		assert_eq!(folder.read(), Err(GitError::FileUnreadable(ErrorKind::InvalidInput)));
	}

	#[test]
	fn draft_test_nothing_reads_it_by_a_pattern_and_it_goes_unless_it_is_swapped() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("made/for me");
		let file = WholeFile::mine_alone(folder.join("github.com.conf"));
		file.make_folder().expect("made");
		let mode = |file: &Path| fs::metadata(file).expect("there").permissions().mode() & 0o7777;
		assert_eq!(mode(&folder), 0o700);
		let draft = file.draft(b"new\n").expect("a draft");
		assert_eq!(draft.place(), folder.join(".github.com.conf.gooey-unfinished"));
		assert_eq!(file.read(), Ok(None));
		drop(draft);
		assert_eq!(Sandbox::names_in(&folder), [""; 0]);
		let draft = file.draft(b"new\n").expect("a draft");
		draft.swap(|read| read.is_none()).expect("swapped");
		assert_eq!(Sandbox::names_in(&folder), ["github.com.conf"]);
		assert_eq!((file.read(), mode(file.file())), (Ok(Some(b"new\n".to_vec())), 0o600));
	}

	#[test]
	fn draft_test_file_that_others_could_write_is_mine_alone_afterwards_only_where_it_has_to_be() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("file");
		for (file, expected) in [(WholeFile::mine_alone(path.clone()), 0o600), (WholeFile::new(path.clone()), 0o664)] {
			fs::write(&path, b"old\n").expect("written");
			fs::set_permissions(&path, Permissions::from_mode(0o664)).expect("a mode");
			let draft = file.draft(b"new\n").expect("a draft");
			draft.swap(|read| read == Some(b"old\n")).expect("swapped");
			let mode = fs::metadata(&path).expect("there").permissions().mode();
			assert_eq!(mode & 0o7777, expected);
		}
	}

	#[test]
	fn swap_test_what_was_saved_since_the_read_stays_and_the_draft_goes() {
		let sandbox = Sandbox::new();
		let file = WholeFile::new(sandbox.root().join("config"));
		fs::write(file.file(), b"old\n").expect("written");
		let draft = file.draft(b"new\n").expect("a draft");
		fs::write(file.file(), b"saved in an editor\n").expect("written");
		assert_eq!(draft.swap(|read| read == Some(b"old\n")), Err(GitError::FileChangedSince(file.file().to_path_buf())));
		assert_eq!(file.read(), Ok(Some(b"saved in an editor\n".to_vec())));
		assert_eq!(Sandbox::names_in(sandbox.root()).len(), 3, "home, log, config");
		assert_eq!(file.remove(|read| read == Some(b"old\n")), Err(GitError::FileChangedSince(file.file().to_path_buf())));
		assert!(file.file().exists());
		file.remove(|read| read == Some(b"saved in an editor\n")).expect("removed");
		assert_eq!(file.read(), Ok(None));
		// what is gone already is as removed as it gets
		assert_eq!(file.remove(|read| read.is_none()), Ok(()));
	}

	#[test]
	fn draft_test_link_is_written_through_and_one_that_leads_nowhere_stays_as_it_is() {
		let sandbox = Sandbox::new();
		let kept = sandbox.root().join("dotfiles");
		fs::create_dir(&kept).expect("a folder");
		fs::write(kept.join("config"), b"old\n").expect("written");
		let link = sandbox.root().join("config");
		symlink(kept.join("config"), &link).expect("a link");
		let file = WholeFile::new(link.clone());
		let draft = file.draft(b"new\n").expect("a draft");
		assert_eq!(draft.place(), kept.join(".config.gooey-unfinished"));
		draft.swap(|read| read == Some(b"old\n")).expect("swapped");
		assert!(fs::symlink_metadata(&link).expect("there").is_symlink());
		assert_eq!(fs::read(kept.join("config")).expect("readable"), b"new\n");
		let dangling = sandbox.root().join("dangling");
		symlink(sandbox.root().join("not there"), &dangling).expect("a link");
		let refused = WholeFile::new(dangling.clone()).draft(b"new\n");
		assert_eq!(refused.map(|_| ()), Err(GitError::FileUnwritable(ErrorKind::NotFound)));
		assert!(fs::symlink_metadata(&dangling).expect("there").is_symlink());
		assert!(!sandbox.root().join("not there").exists());
	}
}
