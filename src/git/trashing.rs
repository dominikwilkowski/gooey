use {
	super::{Done, Failure, Repository, discarding::Glance},
	crate::{
		command::Invocation,
		undo::{Entry, JournalError, Kind, State},
	},
	std::{
		collections::BTreeSet,
		fs,
		os::unix::{ffi::OsStrExt, fs::symlink},
		path::{Path, PathBuf},
		pin::Pin,
	},
};

impl State {
	/// the files that a state of files names, the plain ones and the links
	pub(super) fn files(&self) -> Vec<PathBuf> {
		let links = match self {
			Self::Files { links, .. } => &links[..],
			_ => &[],
		};
		let copied = self.copies().iter().map(|copy| &copy.path);
		let named = copied.chain(links.iter().map(|(path, _)| path));
		named.map(|path| Repository::path(path)).collect()
	}
}

impl Repository {
	/// moves files to the trash of macos, each link itself and not what it leads to
	/// git has no part in it, so what is staged of them stays staged
	pub(super) async fn trash(&self, paths: &[PathBuf]) -> Result<Done, Failure> {
		let before = self.files_at(paths.to_vec()).await?;
		let files = before.files();
		let title = match &files[..] {
			// what is gone already needs no trash
			[] => return Ok(Done::Quietly),
			[file] => format!("Move {} to Trash", file.display()),
			files => format!("Move {} files to Trash", files.len()),
		};
		self.change(Kind::Trashed, title, before, self.move_to_trash(&files)).await?;
		Ok(Done::Quietly)
	}

	/// moves them without keeping anything, which jj has done before
	pub(crate) async fn move_to_trash(&self, files: &[PathBuf]) -> Result<(), Failure> {
		for some in files.chunks(Self::PATHS_AT_ONCE) {
			match self.succeed(Invocation::trash(&self.folder, some)).await {
				Ok(_) => {}
				// the disk says better than the exit code what became of each file
				Err(Failure::Refused(_)) => break,
				Err(error) => return Err(error),
			}
		}
		let stayed = files.iter();
		let stayed = stayed.filter(|file| self.folder.join(file).symlink_metadata().is_ok());
		let stayed = stayed.cloned().collect::<Vec<_>>();
		match &stayed[..] {
			[] => Ok(()),
			_ => Err(Failure::NotTrashed(stayed)),
		}
	}

	/// the plain files and the links among some paths, as far as they are there
	/// every action looks at what it left in one place, which is a long chain already, so this is kept off its stack
	pub(super) fn files_at(
		&self,
		paths: Vec<PathBuf>,
	) -> Pin<Box<dyn Future<Output = Result<State, Failure>> + Send + '_>> {
		Box::pin(async move {
			let links = paths.iter().filter_map(|path| {
				let target = fs::read_link(self.folder.join(path)).ok()?;
				let bytes = |name: &Path| name.as_os_str().as_bytes().to_vec();
				Some((bytes(path), bytes(&target)))
			});
			Ok(State::Files { links: links.collect(), copies: self.copies(BTreeSet::from_iter(paths)).await? })
		})
	}

	/// makes the files again that went to the trash, where they stay as well, because nothing says under which name
	/// the trash has them
	pub(super) async fn put_files_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, Failure> {
		let (State::Files { copies, links }, State::Files { copies: copies_now, links: links_now }) = (&entry.before, now)
		else {
			return Err(Failure::Journal(JournalError::Damaged));
		};
		let left = after.files();
		// one that i took out of the trash myself is back already
		let is_missing = |path: &[u8], is_back: bool| !is_back && !left.contains(&Self::path(path));
		let copies = copies.iter().enumerate();
		let copies = copies.filter(|(_, copy)| is_missing(&copy.path, copies_now.contains(copy)));
		let copies = copies.collect::<Vec<_>>();
		let links = links.iter();
		let links = links.filter(|link| is_missing(&link.0, links_now.contains(link)));
		let links = links.collect::<Vec<_>>();
		if !self.holds_copies(entry.id, &copies).await? {
			return Err(Failure::UndoStale(entry.title.clone()));
		}
		let missing = copies.iter().map(|(_, copy)| &copy.path);
		let missing = missing.chain(links.iter().map(|(path, _)| path));
		let mut missing = missing.map(|path| Self::path(path));
		if let Some(path) = missing.find(|path| self.is_taken(path)) {
			return Err(Failure::StandsThereAgain(path));
		}
		for (number, copy) in copies {
			let content = Self::content_of(&self.journal().copy(entry.id, number)).await?;
			let path = Self::path(&copy.path);
			// nothing stood there at the look above, and what was made there since is refused in the same words
			let nothing = Glance::NOTHING;
			let made = Self::replace(&self.folder, &path, content, copy.mode, nothing).await;
			made.map_err(|refusal| match refusal {
				Failure::WrittenMeanwhile(path) => Failure::StandsThereAgain(path),
				refusal => refusal,
			})?;
		}
		for (path, target) in links {
			let link = self.folder.join(Self::path(path));
			if let Some(folder) = link.parent() {
				fs::create_dir_all(folder).map_err(Failure::unwritable)?;
			}
			symlink(Self::path(target), link).map_err(Failure::unwritable)?;
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, RunError},
			git::{Action, Done, Failure},
			sandbox::Sandbox,
		},
		std::{
			ffi::OsStr,
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
		},
	};

	fn trash(files: &[&str]) -> Action {
		Action::Trash(files.iter().map(PathBuf::from).collect())
	}

	fn undone(title: &str) -> Result<Done, Failure> {
		Ok(Done::Undone(String::from(title)))
	}

	#[test]
	fn trash_test_files_of_every_kind_go_there_and_one_undo_brings_all_of_them_back() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("kinds", &[("changed", b"1\n"), ("target", b"1\n")]);
		let content = b"mine\r\nno end \xff\x00";
		fs::create_dir(folder.join("deep")).expect("made");
		let plain = ["changed", "staged", "--verbose", "two words", "line\nfeed", "\u{fc}", "deep/file"];
		for name in plain {
			fs::write(folder.join(name), content).expect("written");
		}
		sandbox.git(&folder, &["add", "staged"]);
		fs::set_permissions(folder.join("two words"), Permissions::from_mode(0o700)).expect("set");
		symlink("target", folder.join("link")).expect("a link");
		symlink("../nowhere", folder.join("deep/dangling")).expect("a link");
		let start = sandbox.snapshot(&folder);
		let every = [&plain[..], &["link", "deep/dangling"]].concat();
		assert_eq!(sandbox.apply(&folder, trash(&every)), Ok(Done::Quietly));
		let left = sandbox.snapshot(&folder);
		assert_eq!(left.index, start.index);
		// what the link leads to is still here
		assert_eq!(left.files.keys().collect::<Vec<_>>(), [Path::new("target")],);
		let trashed = sandbox.root().join("trashed");
		assert_eq!(Sandbox::names_in(&trashed).len(), every.len());
		assert_eq!(fs::read(trashed.join("file")).expect("there"), content);
		assert!(trashed.join("link").is_symlink());
		let entries = sandbox.entries().into_iter();
		let mut ran = entries.filter(|entry| entry.command.starts_with("trash "));
		let ran = ran.next().expect("the log has it");
		assert_eq!(ran.effect, Effect::Writes);
		let file = folder.join("--verbose").display().to_string();
		assert!(ran.command.starts_with("trash --stopOnError /") && ran.command.contains(&file), "{}", ran.command);
		let back = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(back, undone("Move 9 files to Trash"));
		assert_eq!(sandbox.snapshot(&folder), start);
		// the undo has no say in the trash
		assert_eq!(Sandbox::names_in(&trashed).len(), every.len());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_files_back_test_file_of_mine_that_has_the_name_of_the_draft_is_not_deleted() {
		for tracked in [false, true] {
			let sandbox = Sandbox::with_trash();
			let folder = sandbox.committed("taken name", &[("file", b"1\n")]);
			let mine = folder.join(".gooey-unfinished");
			fs::write(&mine, b"nowhere else\n").expect("written");
			if tracked {
				sandbox.git(&folder, &["add", "--all"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=mine"]);
				fs::write(&mine, b"nowhere else, edited\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, trash(&["file"])), Ok(Done::Quietly));
			let back = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{tracked}: {back:?}");
		}
	}

	#[test]
	fn put_files_back_test_file_with_the_name_of_the_draft_comes_back_itself() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("draft in the trash", &[("file", b"1\n")]);
		// what a stopped write left there, and what i then move to the trash
		fs::write(folder.join(".gooey-unfinished"), b"left behind\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, trash(&[".gooey-unfinished"])), Ok(Done::Quietly));
		let back = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{back:?}");
	}

	#[test]
	fn trash_test_file_that_stays_is_named_whatever_the_program_says_and_the_others_come_back() {
		let one = "shift; mv \"$1\" \"$(dirname \"$0\")/trashed/\"; echo no >&2; exit ";
		for (script, went) in [(format!("{one}1"), "a"), (format!("{one}0"), "a"), (String::from("exit 0"), "")] {
			let sandbox = Sandbox::with_trash();
			sandbox.set_trash(&script);
			let folder = sandbox.committed("stays", &[("a", b"1\n"), ("b", b"1\n")]);
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, trash(&["a", "b", "gone"]));
			let stayed = ["a", "b"].into_iter().filter(|name| *name != went);
			let stayed = stayed.map(PathBuf::from).collect::<Vec<_>>();
			assert_eq!(refused, Err(Failure::NotTrashed(stayed)), "{script}");
			for name in ["a", "b"] {
				assert_eq!(folder.join(name).exists(), name != went, "{script}");
			}
			if went.is_empty() {
				assert_eq!(sandbox.undoable(&folder), Ok(None));
				continue;
			}
			let back = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(back, undone("Move 2 files to Trash"));
			assert_eq!(sandbox.snapshot(&folder), start);
		}
		let said = Failure::NotTrashed(vec![PathBuf::from("b")]).to_string();
		assert_eq!(
			said,
			"macOS didn't move \u{201c}b\u{201d} to the Trash. What's named here is still where it was, and the activity log says why"
		);
	}

	#[test]
	fn trash_test_program_that_ends_badly_after_every_file_went_has_not_failed() {
		let sandbox = Sandbox::with_trash();
		sandbox.set_trash("shift; mv \"$1\" \"$(dirname \"$0\")/trashed/\"; exit 1");
		let folder = sandbox.committed("went", &[("a", b"1\n")]);
		assert_eq!(sandbox.apply(&folder, trash(&["a"])), Ok(Done::Quietly));
		assert!(!folder.join("a").exists());
	}

	#[test]
	fn trash_test_nothing_to_move_and_a_mac_without_the_program_leave_nothing_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no program", &[("a", b"1\n")]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, trash(&["gone"])), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, trash(&["a"])), Err(Failure::Run(RunError::Start(ErrorKind::NotFound))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_files_back_test_what_stands_there_again_is_never_written_over() {
		// the file itself, tracked or not, a link in its place, and a file where its folder was
		for (file, stands) in [("tracked", "tracked"), ("deep/new", "deep/new"), ("deep/new", "deep"), ("link", "link")] {
			for by_link in [false, true] {
				let sandbox = Sandbox::with_trash();
				let folder = sandbox.committed("again", &[("tracked", b"1\n"), ("other", b"1\n")]);
				fs::create_dir(folder.join("deep")).expect("made");
				fs::write(folder.join("deep/new"), b"mine\n").expect("written");
				symlink("tracked", folder.join("link")).expect("a link");
				let start = sandbox.snapshot(&folder);
				let every = ["other", file];
				assert_eq!(sandbox.apply(&folder, trash(&every)), Ok(Done::Quietly));
				let again = folder.join(stands);
				if stands == "deep" {
					fs::remove_dir(&again).expect("empty by now");
				}
				match by_link {
					true => symlink("nowhere", &again).expect("a link"),
					false => fs::write(&again, b"since\n").expect("written"),
				}
				let since = sandbox.snapshot(&folder);
				assert_eq!(
					sandbox.apply(&folder, Action::Undo(None)),
					Err(Failure::StandsThereAgain(PathBuf::from(file))),
					"{file} {stands} {by_link}"
				);
				assert_eq!(sandbox.snapshot(&folder), since);
				// once it is out of the way the same undo works
				fs::remove_file(&again).expect("removed");
				let back = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(back, undone("Move 2 files to Trash"));
				assert_eq!(sandbox.snapshot(&folder), start);
			}
		}
	}

	#[test]
	fn put_files_back_test_file_that_i_took_out_of_the_trash_myself_is_back_already() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("put back", &[("a", b"1\n"), ("b", b"1\n")]);
		symlink("a", folder.join("link")).expect("a link");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, trash(&["a", "b", "link"])), Ok(Done::Quietly));
		for name in ["a", "link"] {
			let trashed = sandbox.root().join("trashed").join(name);
			fs::rename(trashed, folder.join(name)).expect("put back");
		}
		let back = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(back, undone("Move 3 files to Trash"));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_files_back_test_copy_that_was_tampered_with_is_never_given_to_a_file() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("tampered", &[("a", b"1\n")]);
		assert_eq!(sandbox.apply(&folder, trash(&["a"])), Ok(Done::Quietly));
		let entries = folder.join(".git/gooey/undo");
		let names = Sandbox::names_in(&entries);
		let copies = names.iter().find(|name| Path::new(name).extension() == Some(OsStr::new("copies")));
		let copy = entries.join(copies.expect("copies")).join("0");
		fs::write(copy, b"evil\n").expect("written");
		let title = String::from("Move a to Trash");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(title)));
		assert!(!folder.join("a").exists());
	}

	#[test]
	fn trash_test_more_files_than_one_command_takes_all_go() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("many", &[("a", b"1\n")]);
		let names = (0..501).map(|number| format!("file {number}"));
		let names = names.collect::<Vec<_>>();
		for name in &names {
			fs::write(folder.join(name), b"").expect("written");
		}
		let every = names.iter().map(String::as_str).collect::<Vec<_>>();
		assert_eq!(sandbox.apply(&folder, trash(&every)), Ok(Done::Quietly));
		assert_eq!(Sandbox::names_in(&folder), [".git", "a"]);
	}

	#[test]
	fn put_files_back_test_undo_that_stops_at_a_folder_it_may_not_write_keeps_what_it_gave_back_and_a_second_one_brings_the_rest()
	 {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("halfway", &[("a", b"1\n")]);
		let locked = folder.join("locked");
		fs::create_dir(&locked).expect("made");
		fs::write(locked.join("b"), b"mine\n").expect("written");
		let open = fs::metadata(&locked).expect("there").permissions();
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, trash(&["a", "locked/b"])), Ok(Done::Quietly));
		fs::set_permissions(&locked, Permissions::from_mode(0o555)).expect("set");
		let stopped = sandbox.apply(&folder, Action::Undo(None));
		// the test's own folder is opened again before anything can fail, so that the sandbox can go
		let left = (fs::read(folder.join("a")).ok(), Sandbox::names_in(&locked), sandbox.undoable(&folder));
		fs::set_permissions(&locked, open).expect("set");
		assert_eq!(stopped, Err(Failure::FileUnwritable(ErrorKind::PermissionDenied)));
		let title = "Move 2 files to Trash";
		assert_eq!(left, (Some(b"1\n".to_vec()), Vec::new(), Ok(Some(String::from(title)))));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), undone(title));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}
}
