use {
	super::Repository,
	crate::undo::{Journal, JournalError},
	std::{
		fs,
		io::Write,
		path::{Path, PathBuf},
		sync::{Mutex, PoisonError},
	},
};

/// the message of a commit that was not made yet, kept inside the git directory of its working tree, so that each
/// working tree has its own and it moves with the repository
/// written down while i type, off the thread of the interface, for the day the app ends without a word
impl Repository {
	fn drafts_folder(&self) -> PathBuf {
		self.git_directory.join("gooey")
	}

	/// the subject and the description, which are empty where none was kept or where it can't be read
	pub fn draft(&self) -> (String, String) {
		Self::draft_in(&self.git_directory)
	}

	/// the same for the working tree that a git directory belongs to
	pub(super) fn draft_in(git_directory: &Path) -> (String, String) {
		let folder = git_directory.join("gooey");
		let file = folder.join("draft");
		// a link that came with the repository could bring a secret of mine into the message, or never end
		let is_own = folder.symlink_metadata().is_ok_and(|about| about.is_dir())
			&& file.symlink_metadata().is_ok_and(|about| about.is_file());
		let kept = is_own.then(|| fs::read_to_string(file).ok()).flatten();
		let kept = kept.unwrap_or_default();
		// a subject is one line, so everything after the first line end is the description to the letter
		let (subject, description) = kept.split_once('\n').unwrap_or((&kept, ""));
		(String::from(subject), String::from(description))
	}

	/// puts a draft in the place of another one, and takes that away where nothing is left of it
	/// where another window has written since, an empty draft takes nothing away
	pub fn keep_draft(&self, was: &(String, String), now: &(String, String)) -> Result<(), JournalError> {
		// one at a time, because each write goes through the same unfinished file
		static WRITING: Mutex<()> = Mutex::new(());
		let _alone = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
		let folder = self.drafts_folder();
		let file = folder.join("draft");
		if *now == Default::default() {
			return match self.draft() == *was {
				true => fs::remove_file(file).map_err(Journal::write_error),
				false => Ok(()),
			};
		}
		Journal::prepare_folder(&folder)?;
		let unfinished = file.with_extension("unfinished");
		fs::remove_file(&unfinished).ok();
		Journal::new_file(&unfinished)
			.and_then(|mut written| written.write_all(format!("{}\n{}", now.0, now.1).as_bytes()))
			.and_then(|()| fs::rename(unfinished, file))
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
	fn keep_draft_test_message_comes_back_to_the_letter_and_only_i_can_read_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("file", b"1\n")]);
		let mut was = Sandbox::draft("", "");
		assert_eq!(sandbox.open(&folder).draft(), was);
		for (subject, description) in [
			("Subject", ""),
			("Subject", "\n\n\tindented\n\n # no comment \n\n"),
			("", "only a description"),
			("caf\u{e9} \u{1f600}", "one\r\ntwo\nthree"),
			(" ", ""),
		] {
			let now = Sandbox::draft(subject, description);
			let kept = sandbox.open(&folder).keep_draft(&was, &now);
			assert!(kept.is_ok(), "{kept:?}");
			assert_eq!(sandbox.open(&folder).draft(), now);
			was = now;
		}
		for (name, expected) in [("gooey", 0o700), ("gooey/draft", 0o600)] {
			let metadata = fs::metadata(folder.join(".git").join(name)).expect("kept");
			assert_eq!(metadata.permissions().mode() & 0o777, expected, "{name}");
		}
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
	}

	#[test]
	fn keep_draft_test_empty_one_takes_only_the_draft_away_that_it_follows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("two windows", &[("file", b"1\n")]);
		let repository = sandbox.open(&folder);
		let [empty, mine, other] = ["", "mine", "other"].map(|subject| Sandbox::draft(subject, ""));
		repository.keep_draft(&empty, &mine).expect("written");
		// the second window was the last one that i typed in
		repository.keep_draft(&mine, &other).expect("written");
		repository.keep_draft(&mine, &empty).expect("left alone");
		assert_eq!(repository.draft(), other);
		repository.keep_draft(&other, &empty).expect("removed");
		assert_eq!(repository.draft(), empty);
		assert!(!folder.join(".git/gooey/draft").exists());
	}

	#[test]
	fn keep_draft_test_worktree_has_its_own_and_a_repository_that_moved_away_is_not_brought_back() {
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
		main.keep_draft(&empty, &mine).expect("written");
		assert_eq!(linked.draft(), empty);
		linked.keep_draft(&empty, &other).expect("written");
		assert_eq!((main.draft(), linked.draft()), (mine.clone(), other.clone()));
		let moved = sandbox.root().join("after");
		fs::rename(&folder, &moved).expect("moved");
		assert_eq!(there(&moved).draft(), mine);
		// a window that still writes to the old place
		assert!(main.keep_draft(&mine, &other).is_err());
		assert!(!folder.exists());
	}

	#[test]
	fn keep_draft_test_folder_that_came_open_to_others_is_closed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("open", &[("file", b"1\n")]);
		let kept = folder.join(".git/gooey");
		fs::create_dir(&kept).expect("made");
		fs::set_permissions(&kept, Permissions::from_mode(0o755)).expect("open");
		let [empty, mine] = ["", "mine"].map(|subject| Sandbox::draft(subject, ""));
		sandbox.open(&folder).keep_draft(&empty, &mine).expect("written");
		let mode = fs::metadata(&kept).expect("kept").permissions().mode();
		assert_eq!(mode & 0o777, 0o700);
	}

	#[test]
	fn draft_test_link_that_came_with_the_repository_brings_no_file_of_mine_into_the_fields() {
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
			let draft = sandbox.open(&repository).draft();
			assert_eq!(draft, Sandbox::draft("", ""), "{}", repository.display());
		}
	}

	#[test]
	fn keep_draft_test_link_leads_nothing_i_typed_out_of_the_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked", &[("file", b"1\n")]);
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("made");
		symlink(&elsewhere, folder.join(".git/gooey")).expect("a link");
		let [empty, mine] = ["", "mine"].map(|subject| Sandbox::draft(subject, ""));
		assert!(sandbox.open(&folder).keep_draft(&empty, &mine).is_err());
		assert_eq!(fs::read_dir(&elsewhere).expect("readable").count(), 0);
		// and one in the place of the unfinished file is not written through
		fs::remove_file(folder.join(".git/gooey")).expect("removed");
		fs::create_dir(folder.join(".git/gooey")).expect("made");
		let other = elsewhere.join("other");
		fs::write(&other, "my work").expect("written");
		symlink(&other, folder.join(".git/gooey/draft.unfinished")).expect("a link");
		sandbox.open(&folder).keep_draft(&empty, &mine).expect("written");
		assert_eq!(fs::read_to_string(&other).expect("readable"), "my work");
	}
}
