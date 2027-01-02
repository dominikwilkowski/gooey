use {
	crate::undo::{Journal, JournalError},
	std::{
		fs,
		io::Write,
		path::{Path, PathBuf},
		sync::{Mutex, PoisonError},
	},
};

/// a message that no commit has yet, in a file of its own inside the git directory, so that each working tree has
/// its own and it moves with the repository
/// written down while i type, off the thread of the interface, for the day the app ends without a word
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DraftFile(PathBuf);

impl DraftFile {
	pub fn new(git_directory: &Path, name: &str) -> Self {
		Self(git_directory.join("gooey").join(name))
	}

	/// the subject and the description, which are empty where none was kept or where it can't be read
	pub fn read(&self) -> (String, String) {
		// a link that came with the repository could bring a secret of mine into the message, or never end
		let is_own = self.0.parent().is_some_and(|folder| folder.symlink_metadata().is_ok_and(|about| about.is_dir()))
			&& self.0.symlink_metadata().is_ok_and(|about| about.is_file());
		let kept = is_own.then(|| fs::read_to_string(&self.0).ok()).flatten();
		let kept = kept.unwrap_or_default();
		// a subject is one line, so everything after the first line end is the description to the letter
		let (subject, description) = kept.split_once('\n').unwrap_or((&kept, ""));
		(String::from(subject), String::from(description))
	}

	/// puts a draft in the place of another one, and takes that away where nothing is left of it
	/// where another window has written since, an empty draft takes nothing away
	pub fn keep(&self, was: &(String, String), now: &(String, String)) -> Result<(), JournalError> {
		// one at a time, because each write goes through the same unfinished file
		static WRITING: Mutex<()> = Mutex::new(());
		let _alone = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
		if *now == Default::default() {
			return match self.read() == *was {
				true => fs::remove_file(&self.0).map_err(Journal::write_error),
				false => Ok(()),
			};
		}
		if let Some(folder) = self.0.parent() {
			Journal::prepare_folder(folder)?;
		}
		let unfinished = self.0.with_extension("unfinished");
		fs::remove_file(&unfinished).ok();
		Journal::new_file(&unfinished)
			.and_then(|mut written| written.write_all(format!("{}\n{}", now.0, now.1).as_bytes()))
			.and_then(|()| fs::rename(unfinished, &self.0))
			.map_err(Journal::write_error)
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{git::Repository, sandbox::Sandbox},
		std::{
			fs::{self, Permissions},
			os::unix::fs::{PermissionsExt, symlink},
			path::Path,
			sync::Arc,
		},
	};

	impl Sandbox {
		pub fn draft(subject: &str, description: &str) -> (String, String) {
			(String::from(subject), String::from(description))
		}
	}

	#[test]
	fn keep_test_message_comes_back_to_the_letter_and_only_i_can_read_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("file", b"1\n")]);
		let mut was = Sandbox::draft("", "");
		assert_eq!(sandbox.open(&folder).draft().read(), was);
		for (subject, description) in [
			("Subject", ""),
			("Subject", "\n\n\tindented\n\n # no comment \n\n"),
			("", "only a description"),
			("caf\u{e9} \u{1f600}", "one\r\ntwo\nthree"),
			(" ", ""),
		] {
			let now = Sandbox::draft(subject, description);
			let kept = sandbox.open(&folder).draft().keep(&was, &now);
			assert!(kept.is_ok(), "{kept:?}");
			assert_eq!(sandbox.open(&folder).draft().read(), now);
			was = now;
		}
		for (name, expected) in [("gooey", 0o700), ("gooey/draft", 0o600)] {
			let metadata = fs::metadata(folder.join(".git").join(name)).expect("kept");
			assert_eq!(metadata.permissions().mode() & 0o777, expected, "{name}");
		}
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
	}

	#[test]
	fn keep_test_empty_one_takes_only_the_draft_away_that_it_follows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("two windows", &[("file", b"1\n")]);
		let repository = sandbox.open(&folder);
		let [empty, mine, other] = ["", "mine", "other"].map(|subject| Sandbox::draft(subject, ""));
		repository.draft().keep(&empty, &mine).expect("written");
		// the second window was the last one that i typed in
		repository.draft().keep(&mine, &other).expect("written");
		repository.draft().keep(&mine, &empty).expect("left alone");
		assert_eq!(repository.draft().read(), other);
		repository.draft().keep(&other, &empty).expect("removed");
		assert_eq!(repository.draft().read(), empty);
		assert!(!folder.join(".git/gooey/draft").exists());
	}

	#[test]
	fn keep_test_worktree_has_its_own_and_a_repository_that_moved_away_is_not_brought_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("before", &[("file", b"1\n")]);
		sandbox.git(&folder, &["worktree", "add", "--quiet", "../tree"]);
		let tree = sandbox.root().join("tree");
		let there = |folder: &Path| {
			let opened = Repository::open(folder, Arc::clone(sandbox.runner()), &[]);
			smol::block_on(opened).expect("a repository")
		};
		let (main, linked) = (there(&folder), there(&tree));
		let [empty, mine, other] = ["", "mine", "other"].map(|subject| Sandbox::draft(subject, ""));
		main.draft().keep(&empty, &mine).expect("written");
		assert_eq!(linked.draft().read(), empty);
		linked.draft().keep(&empty, &other).expect("written");
		assert_eq!((main.draft().read(), linked.draft().read()), (mine.clone(), other.clone()));
		let moved = sandbox.root().join("after");
		fs::rename(&folder, &moved).expect("moved");
		assert_eq!(there(&moved).draft().read(), mine);
		// a window that still writes to the old place
		assert!(main.draft().keep(&mine, &other).is_err());
		assert!(!folder.exists());
	}

	#[test]
	fn keep_test_folder_that_came_open_to_others_is_closed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("open", &[("file", b"1\n")]);
		let kept = folder.join(".git/gooey");
		fs::create_dir(&kept).expect("made");
		fs::set_permissions(&kept, Permissions::from_mode(0o755)).expect("open");
		let [empty, mine] = ["", "mine"].map(|subject| Sandbox::draft(subject, ""));
		sandbox.open(&folder).draft().keep(&empty, &mine).expect("written");
		let mode = fs::metadata(&kept).expect("kept").permissions().mode();
		assert_eq!(mode & 0o777, 0o700);
	}

	#[test]
	fn read_test_link_that_came_with_the_repository_brings_no_file_of_mine_into_the_fields() {
		let sandbox = Sandbox::new();
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("made");
		fs::write(elsewhere.join("draft"), "my secret\nabc").expect("written");
		let file = sandbox.committed("linked file", &[("file", b"1\n")]);
		fs::create_dir(file.join(".git/gooey")).expect("made");
		symlink(elsewhere.join("draft"), file.join(".git/gooey/draft")).expect("a link");
		let folder = sandbox.committed("linked folder", &[("file", b"1\n")]);
		symlink(&elsewhere, folder.join(".git/gooey")).expect("a link");
		for repository in [file, folder] {
			let draft = sandbox.open(&repository).draft().read();
			assert_eq!(draft, Sandbox::draft("", ""), "{}", repository.display());
		}
	}

	#[test]
	fn keep_test_link_leads_nothing_i_typed_out_of_the_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked", &[("file", b"1\n")]);
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("made");
		symlink(&elsewhere, folder.join(".git/gooey")).expect("a link");
		let [empty, mine] = ["", "mine"].map(|subject| Sandbox::draft(subject, ""));
		assert!(sandbox.open(&folder).draft().keep(&empty, &mine).is_err());
		assert_eq!(fs::read_dir(&elsewhere).expect("readable").count(), 0);
		// and one in the place of the unfinished file is not written through
		fs::remove_file(folder.join(".git/gooey")).expect("removed");
		fs::create_dir(folder.join(".git/gooey")).expect("made");
		let other = elsewhere.join("other");
		fs::write(&other, "my work").expect("written");
		symlink(&other, folder.join(".git/gooey/draft.unfinished")).expect("a link");
		sandbox.open(&folder).draft().keep(&empty, &mine).expect("written");
		assert_eq!(fs::read_to_string(&other).expect("readable"), "my work");
	}
}
