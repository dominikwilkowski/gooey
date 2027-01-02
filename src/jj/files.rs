use {
	super::{Repository, Step},
	crate::{
		command::{Effect, Invocation},
		git::{self, NewPattern, PatternFile},
		vcs::{Change, Done, Failure, FileState},
	},
	std::{
		ffi::OsString,
		fs::File,
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// the files that go back to what the parents of the current change have of them
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restored {
	/// every name that is to go back, which are two for a renamed file, and nothing for the whole change
	pub names: Option<Vec<PathBuf>>,
	/// how a sentence calls them
	pub what: String,
}

impl Repository {
	/// how many files one command gets, because a list of arguments has an end
	const FILES_AT_ONCE: usize = git::Repository::PATHS_AT_ONCE;
	/// how many operations are looked at to find an edit that was saved since a command was about to run
	const LOOKS_BACK: usize = 50;

	pub(super) fn filesets(asked: Invocation, files: &[PathBuf]) -> Result<Invocation, Failure> {
		Ok(files.iter().try_fold(asked, |asked, file| asked.operand(Self::fileset(file)))?)
	}

	/// what some commands in a row did to these files, or to all of them, as one step back to where the first one began
	pub(super) async fn steps_since(
		&self,
		before: String,
		own: Option<&[PathBuf]>,
		title: String,
		note: String,
	) -> Result<Done, Failure> {
		let seen = self.latest_operation().await?;
		if seen == before {
			return Ok(Done::NothingChanged);
		}
		let has_more = match own {
			Some(own) => self.others_changed(&before, own).await?,
			// what an editor saved in between would go with a way back to the beginning
			None => {
				let since = self.operations("@", Self::LOOKS_BACK).await?;
				since.iter().take_while(|operation| operation.id != before).any(|operation| operation.is_save)
			}
		};
		if has_more {
			return Ok(Done::GitSays(String::from(Self::SAVED_MEANWHILE)));
		}
		Ok(Done::Made { back: Step { title, leaves: None, seen, to: before, keeps_remotes: false }, note })
	}

	pub(super) async fn restore_files(&self, restored: &Restored, alone: &Arc<File>) -> Result<Done, Failure> {
		let before = self.latest_operation().await?;
		let restore = || Invocation::jj(Effect::Writes, self.folder(), &["restore"]);
		let asked = match &restored.names {
			None => vec![restore()],
			Some(names) => {
				let some = names.chunks(Self::FILES_AT_ONCE);
				some.map(|some| Self::filesets(restore(), some)).collect::<Result<Vec<_>, _>>()?
			}
		};
		for asked in asked {
			match self.run_on_files(asked.clone(), alone).await {
				// a file whose name only differs in its capitals was still in the way, and is gone by now
				Err(Failure::Warned(_)) => self.run_on_files(asked, alone).await?,
				done => done?,
			}
		}
		// an edit that was saved before the first command is what the way back has to bring
		let since = self.operations("@", Self::LOOKS_BACK).await?;
		let since = since.iter().rev().skip_while(|operation| operation.id != before).skip(1);
		let saved = since.take_while(|operation| operation.is_save).last().map(|saved| saved.id.clone());
		let before = saved.unwrap_or(before);
		let title = format!("Restore {}", restored.what);
		self.steps_since(before, restored.names.as_deref(), title, String::new()).await
	}

	/// the files stay in the trash when an undo brings them back, as for git
	pub(super) async fn trash_files(&self, files: &[PathBuf], alone: &Arc<File>) -> Result<Done, Failure> {
		let before = self.latest_operation().await?;
		let trashed = self.git.move_to_trash(files).await;
		// what did go is saved also where something stayed, so that there is a way back to it
		self.save_alone(alone).await?;
		trashed?;
		let what = match files {
			[file] => file.display().to_string(),
			files => format!("{} files", files.len()),
		};
		self.steps_since(before, Some(files), format!("Move {what} to Trash"), String::new()).await
	}

	/// adds a pattern and takes the files that are new in the current change out of it
	/// one that an older change has stays, because jj would put its deletion into the current change, for everybody
	/// who gets that
	pub(super) async fn ignore_files(
		&self,
		new: &NewPattern,
		file: PatternFile,
		alone: &Arc<File>,
	) -> Result<Done, Failure> {
		let before = self.latest_operation().await?;
		let is_new = |state| matches!(state, FileState::InChange { change: Some(Change::Added | Change::Copied), .. });
		let changed = self.status("@").await?.files.into_iter().filter(|file| is_new(file.state));
		let (mut made, all) = (changed.map(|file| file.path).collect::<Vec<_>>(), self.files_of_the_current().await?);
		made.retain(|file| new.names(file));
		let older = all.into_iter().filter(|file| new.names(file) && !made.contains(file)).collect::<Vec<_>>();
		self.git.add_pattern(new, file).await?;
		let mut kept = Vec::new();
		for some in made.chunks(Self::FILES_AT_ONCE) {
			let untrack = Invocation::jj(Effect::Writes, self.folder(), &["file", "untrack"]);
			match self.run_quietly(Self::filesets(untrack, some)?, alone).await {
				// another line can have the last word about a file, and this one stands there by now
				Err(Failure::Refused(_)) => kept.extend_from_slice(some),
				done => drop(done?),
			}
		}
		self.save_alone(alone).await?;
		let stay = |files: &[PathBuf], [one, more]: [&str; 2]| match files {
			[] => None,
			[file] => Some(format!("\u{201c}{}\u{201d} is still tracked, because {one}", file.display())),
			files => Some(format!("{} files are still tracked, because {more}", files.len())),
		};
		let stay = [
			stay(&older, ["it isn't new in this change", "they aren't new in this change"]),
			stay(&kept, ["another ignore pattern keeps it", "another ignore pattern keeps one of them"]),
		];
		let stay = stay.into_iter().flatten().collect::<Vec<_>>().join(". ");
		let note = if stay.is_empty() { String::new() } else { format!(". {stay}") };
		made.push(PathBuf::from(".gitignore"));
		Ok(match self.steps_since(before, Some(&made), format!("Ignore {new}"), note).await? {
			Done::Made { back, note } if file == PatternFile::Exclude => {
				let leaves = Some("The line in .git/info/exclude is still there");
				Done::Made { back: Step { leaves, ..back }, note }
			}
			// what only this mac ignores is no change for jj
			Done::NothingChanged if stay.is_empty() => Done::Quietly,
			Done::NothingChanged => Done::GitSays(stay),
			done => done,
		})
	}

	pub(super) async fn files_of_the_current(&self) -> Result<Vec<PathBuf>, Failure> {
		let list =
			|folder: &Path| Invocation::jj(Effect::Reads, folder, &["file", "list"]).option("--template", "path ++ \"\\0\"");
		let listed = self.ask(list).await?;
		let names = listed.split(|byte| *byte == 0).filter(|name| !name.is_empty());
		Ok(names.map(|name| PathBuf::from(OsString::from_vec(name.to_vec()))).collect())
	}
}

impl NewPattern {
	/// whether it is about a file, by its path from the top of the working copy
	fn names(&self, file: &Path) -> bool {
		match self {
			Self::File(path) => file == path,
			Self::Folder(folder) => file != folder && file.starts_with(folder),
			// as git reads it, a folder of that name goes with all that is in it
			Self::Extension(extension) => file.iter().any(|name| {
				let name = name.as_bytes().strip_suffix(extension.as_bytes());
				name.is_some_and(|name| name.ends_with(b"."))
			}),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::*,
		crate::{
			jj::Action,
			sandbox::Sandbox,
			vcs::{FileStatus, Status},
		},
		std::fs,
	};

	impl Sandbox {
		/// what the card says, and the files of the change afterwards
		fn jj_files(&self, folder: &Path, action: Action) -> (String, Vec<String>) {
			let done = self.jj_apply(folder, action).expect("done");
			let words = match done {
				Done::Made { note, .. } => note,
				done => done.to_string(),
			};
			(words, self.jj_changed(folder))
		}

		fn jj_changed(&self, folder: &Path) -> Vec<String> {
			let Status { files, .. } = smol::block_on(self.open_jj(folder).reading(false)).status.expect("a status");
			let letter = |file: &FileStatus| match file.state {
				FileState::InChange { change: Some(change), .. } => format!("{change:?}"),
				state => format!("{state:?}"),
			};
			files.iter().map(|file| format!("{} {}", letter(file), file.path.display())).collect()
		}

		/// a repository of jj whose current change edits, renames, adds and deletes a file
		fn with_changed_files(&self) -> PathBuf {
			let folder = self.jj_repository("files");
			for name in ["edited", "old name", "deleted", "older.log"] {
				fs::write(folder.join(name), format!("the content of {name}\nin two lines\n")).expect("written");
			}
			self.jj(&folder, &["commit", "--message=first"]);
			fs::write(folder.join("edited"), "other\n").expect("written");
			fs::rename(folder.join("old name"), folder.join("new \"name\"")).expect("renamed");
			fs::remove_file(folder.join("deleted")).expect("gone");
			fs::create_dir(folder.join("-sub")).expect("a folder");
			for name in ["added", "-sub/new.log", "-sub/.log"] {
				fs::write(folder.join(name), "new\n").expect("written");
			}
			folder
		}
	}

	const CHANGED: [&str; 6] = [
		"Added -sub/.log",
		"Added -sub/new.log",
		"Added added",
		"Deleted deleted",
		"Modified edited",
		"Renamed new \"name\"",
	];

	#[test]
	fn restore_files_test_each_kind_of_change_goes_back_and_an_undo_brings_it_all_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changed_files();
		assert_eq!(sandbox.jj_changed(&folder), CHANGED);
		let restore = |names: &[&str]| {
			let names = names.iter().map(PathBuf::from).collect();
			Action::Restore(Restored { names: Some(names), what: String::from("some") })
		};
		let (_, left) = sandbox.jj_files(&folder, restore(&["old name", "new \"name\"", "added", "-sub/new.log"]));
		assert_eq!(left, ["Added -sub/.log", "Deleted deleted", "Modified edited"]);
		assert!(folder.join("old name").exists() && !folder.join("added").exists());
		// an edit that nobody saved yet comes back as well
		fs::write(folder.join("edited"), "the latest\n").expect("written");
		let (_, left) = sandbox.jj_files(&folder, restore(&["edited"]));
		assert_eq!(left, ["Added -sub/.log", "Deleted deleted"]);
		sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		assert_eq!(fs::read_to_string(folder.join("edited")).expect("there"), "the latest\n");
		let all = Action::Restore(Restored { names: None, what: String::from("all files") });
		assert_eq!(sandbox.jj_files(&folder, all.clone()).1, [""; 0]);
		assert!(folder.join("deleted").exists() && !folder.join("-sub/.log").exists());
		assert_eq!(sandbox.jj_apply(&folder, all), Ok(Done::NothingChanged));
	}

	#[test]
	fn ignore_files_test_new_files_leave_the_change_and_stay_on_the_disk() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changed_files();
		let mut gone = Vec::new();
		for (new, went, still) in [
			(NewPattern::File(PathBuf::from("added")), &["added"][..], None),
			(NewPattern::Extension(OsString::from("log")), &["-sub/.log", "-sub/new.log"], Some("older.log")),
			(NewPattern::Folder(PathBuf::from("-sub")), &[], None),
		] {
			let ignore = Action::Ignore(new.clone(), PatternFile::Gitignore);
			let (words, left) = sandbox.jj_files(&folder, ignore);
			gone.extend(went.iter().map(|file| format!("Added {file}")));
			let mut expected = CHANGED.map(String::from).to_vec();
			expected.retain(|line| !gone.contains(line));
			expected.push(String::from("Added .gitignore"));
			expected.sort_by_key(|line| line.split_once(' ').map(|(_, file)| String::from(file)));
			assert_eq!(left, expected, "{new}");
			assert!(folder.join("added").exists() && folder.join("-sub/new.log").exists());
			let note =
				still.map(|file| format!(". \u{201c}{file}\u{201d} is still tracked, because it isn't new in this change"));
			assert_eq!(words, note.unwrap_or_default());
		}
	}

	#[test]
	fn ignore_files_test_undo_of_the_card_takes_the_line_and_the_files_back_at_once() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changed_files();
		let new = NewPattern::Extension(OsString::from("log"));
		for file in [PatternFile::Gitignore, PatternFile::Exclude] {
			let done = sandbox.jj_apply(&folder, Action::Ignore(new.clone(), file)).expect("ignored");
			let Done::Made { back, .. } = done else { panic!("no step: {done:?}") };
			assert_eq!(back.title, "Ignore *.log");
			assert_eq!(back.leaves.is_some(), file == PatternFile::Exclude);
			sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
			assert_eq!(sandbox.jj_changed(&folder), CHANGED);
			assert!(!folder.join(".gitignore").exists());
		}
		// the line for this mac stands in no change, and a file of an older one leaves it alone
		let older = Action::Ignore(NewPattern::File(PathBuf::from("older.log")), PatternFile::Exclude);
		let (words, left) = sandbox.jj_files(&folder, older);
		assert_eq!(words, "\u{201c}older.log\u{201d} is still tracked, because it isn't new in this change");
		assert_eq!(left, CHANGED);
	}

	#[test]
	fn ignore_files_test_file_that_another_pattern_keeps_is_told_and_the_line_has_its_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changed_files();
		fs::write(folder.join("-sub/.gitignore"), "!*.log\n").expect("written");
		let new = NewPattern::File(PathBuf::from("-sub/new.log"));
		let done = sandbox.jj_apply(&folder, Action::Ignore(new, PatternFile::Gitignore)).expect("ignored");
		let Done::Made { back, note } = done else { panic!("no step: {done:?}") };
		assert_eq!(note, ". \u{201c}-sub/new.log\u{201d} is still tracked, because another ignore pattern keeps it");
		assert!(folder.join(".gitignore").exists());
		sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
		assert!(!folder.join(".gitignore").exists());
	}

	#[test]
	fn restore_files_test_name_that_only_changed_its_capitals_is_there_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changed_files();
		sandbox.jj(&folder, &["new"]);
		fs::rename(folder.join("edited"), folder.join("aside")).expect("renamed");
		fs::rename(folder.join("aside"), folder.join("EDITED")).expect("renamed");
		let names = Some(["edited", "EDITED"].map(PathBuf::from).to_vec());
		sandbox.jj_files(&folder, Action::Restore(Restored { names, what: String::from("edited") }));
		assert_eq!(fs::read_to_string(folder.join("edited")).expect("there"), "other\n");
		assert_eq!(sandbox.jj_changed(&folder), [""; 0]);
	}

	#[test]
	fn others_changed_test_edit_of_another_file_is_never_part_of_the_way_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changed_files();
		let repository = sandbox.open_jj(&folder);
		sandbox.jj(&folder, &["status"]);
		let before = smol::block_on(repository.latest_operation()).expect("an operation");
		fs::write(folder.join("added"), "edited\n").expect("written");
		sandbox.jj(&folder, &["status"]);
		let own = [PathBuf::from("added")];
		assert_eq!(smol::block_on(repository.others_changed(&before, &own)), Ok(false));
		assert_eq!(smol::block_on(repository.others_changed(&before, &[])), Ok(true));
	}

	#[test]
	fn trash_files_test_undo_brings_back_what_went_to_the_trash() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.with_changed_files();
		let gone = Action::Trash(vec![PathBuf::from("added"), PathBuf::from("edited")]);
		let done = sandbox.jj_apply(&folder, gone).expect("moved");
		let Done::Made { back, .. } = done else { panic!("no step: {done:?}") };
		assert_eq!(back.title, "Move 2 files to Trash");
		assert!(!folder.join("added").exists() && !folder.join("edited").exists());
		sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
		assert_eq!(sandbox.jj_changed(&folder), CHANGED);
	}
}
