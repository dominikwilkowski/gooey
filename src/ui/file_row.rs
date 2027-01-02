use {
	super::{
		file_order::FileOrder,
		tree::{TreeKind, TreeRow},
	},
	crate::{
		git::{Action, NewPattern},
		jj,
		settings::FileView,
		vcs::{self, FileState, FileStatus, Tool},
	},
	gpui::SharedString,
	std::{
		cmp::Ordering,
		collections::BTreeSet,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// one changed file of the file list, which a path alone does not name: after `git rm --cached` a file is listed
/// twice, once as deleted and once as not tracked
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Shown {
	pub path: PathBuf,
	pub untracked: bool,
}

impl Shown {
	pub fn of(file: &FileStatus) -> Self {
		Self { path: file.path.clone(), untracked: file.state == FileState::Untracked }
	}
}

/// one line of the file list
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileRow {
	Folder {
		depth: usize,
		label: String,
		/// the whole name of the folder, by which it is remembered as closed
		path: String,
		is_open: bool,
	},
	File {
		depth: usize,
		label: String,
		/// what changed in the file, and nothing for a file that is listed although nothing did
		change: Option<FileStatus>,
	},
	/// a file that jj leaves out of the change, which is only there to be seen
	LeftOut {
		path: PathBuf,
		label: String,
		/// why it does
		reason: String,
	},
}

impl FileRow {
	/// the lines of the list: the changed files by their whole names, or in their folders, where every file that
	/// git tracks stands beside them when all files are asked for
	/// the tracked files come in the order of a tree, and only the folders that are open show what is in them
	pub fn of(
		view: FileView,
		order: Option<FileOrder>,
		changed: &[FileStatus],
		tracked: &[PathBuf],
		is_open: impl Fn(&str) -> bool,
	) -> Vec<Self> {
		if view == FileView::List {
			let mut changed = Vec::from_iter(changed);
			if let Some(order) = order {
				changed.sort_by(|one, other| order.in_list((&one.path, Some(one)), (&other.path, Some(other))));
			}
			let files = changed.into_iter().map(|file| Self::File {
				depth: 0,
				label: file.path.to_string_lossy().into_owned(),
				change: Some(file.clone()),
			});
			return files.collect();
		}
		let mut changed = Vec::from_iter(changed);
		changed.sort_by(|one, other| Self::in_tree(&one.path, &other.path));
		let mut changed = changed.into_iter().peekable();
		let mut listed = Vec::<(&Path, Option<&FileStatus>)>::new();
		for path in tracked.iter().filter(|_| view == FileView::AllFiles) {
			// a tracked file that has a change is listed as that change, and only once
			let mut has_change = false;
			while let Some(file) = changed.next_if(|file| Self::in_tree(&file.path, path).is_le()) {
				has_change |= file.path == *path;
				listed.push((&file.path, Some(file)));
			}
			if !has_change {
				listed.push((path, None));
			}
		}
		listed.extend(changed.map(|file| (file.path.as_path(), Some(file))));
		if let Some(order) = order {
			listed.sort_by(|one, other| order.in_tree(*one, *other));
		}
		// a repository of its own that git doesn't track is one line with a slash at its end, and no folder here
		let names = listed.iter().map(|(path, _)| String::from(path.to_string_lossy().trim_end_matches('/')));
		let rows = TreeRow::of(&names.collect::<Vec<_>>(), is_open).into_iter();
		let rows = rows.map(|row| match row.kind {
			TreeKind::Folder { is_open } => Self::Folder { depth: row.depth, label: row.label, path: row.path, is_open },
			TreeKind::Name(place) => {
				Self::File { depth: row.depth, label: row.label, change: listed.get(place).and_then(|(_, file)| file.cloned()) }
			}
		});
		rows.collect()
	}

	/// a name for drawing only, because the parts of one with line feeds would be drawn over the lines around it
	pub fn one_line(name: &str) -> SharedString {
		SharedString::from(name.replace('\n', "\u{21b5}"))
	}

	/// the order of names in a tree: part by part and by letters first, whatever their case, so that the names of
	/// one folder follow each other and no two names are taken for the same
	pub fn in_tree(one: &Path, other: &Path) -> Ordering {
		let pairs = Self::parts(one).zip(Self::parts(other));
		let mut orders = pairs.map(|(one, other)| {
			let folded = one.iter().map(u8::to_ascii_lowercase);
			let by_letters = folded.cmp(other.iter().map(u8::to_ascii_lowercase));
			by_letters.then_with(|| one.cmp(other))
		});
		let differing = orders.find(|order| order.is_ne());
		// a name that is the start of another one stands above it, as a folder above what is in it
		differing.unwrap_or_else(|| Self::parts(one).count().cmp(&Self::parts(other).count()))
	}

	/// the folders of a name and its last part
	fn parts(path: &Path) -> impl Iterator<Item = &[u8]> {
		path.as_os_str().as_bytes().split(|byte| *byte == b'/')
	}

	/// what changed in the file of this line, and nothing for a folder or a file without a change
	pub fn change(&self) -> Option<&FileStatus> {
		match self {
			Self::File { change, .. } => change.as_ref(),
			Self::Folder { .. } | Self::LeftOut { .. } => None,
		}
	}

	/// the changed files in sight, in the order of the list
	pub fn shown(rows: &[Self]) -> impl Iterator<Item = Shown> {
		rows.iter().filter_map(Self::change).map(Shown::of)
	}

	/// the line that the arrow keys go to from a file: the changed file after or before it, and the first one
	/// from nowhere
	pub fn neighbor(rows: &[Self], from: Option<&Shown>, forward: bool) -> Option<usize> {
		let changed = rows.iter().enumerate();
		let changed = changed.filter_map(|(index, row)| Some((index, Shown::of(row.change()?))));
		let changed = changed.collect::<Vec<_>>();
		let at = from.and_then(|from| changed.iter().position(|(_, shown)| shown == from));
		let next = match (at, forward) {
			(None, _) => 0,
			(Some(at), true) => at + 1,
			(Some(at), false) => at.saturating_sub(1),
		};
		changed.get(next).map(|(index, _)| *index)
	}
}

/// the changed files that a key, a tick box or a menu means
#[derive(Debug, PartialEq, Eq)]
pub struct Meant<'rows> {
	pub files: Vec<&'rows FileStatus>,
}

impl<'rows> Meant<'rows> {
	/// the file of the row that was clicked, and every picked file when that row is picked or when a key was
	/// pressed, which belongs to no row
	pub fn of(rows: &'rows [FileRow], picked: &BTreeSet<Shown>, on: Option<&Shown>) -> Self {
		let every_picked = on.is_none_or(|on| picked.contains(on));
		let files = rows.iter().filter_map(FileRow::change);
		// one that git lists no change of has none that could be staged, thrown away or stashed
		let files = files.filter(|file| file.state != FileState::UNCHANGED);
		let files = files.filter(|file| {
			let shown = Shown::of(file);
			match every_picked {
				true => picked.contains(&shown),
				false => Some(&shown) == on,
			}
		});
		Self { files: files.collect() }
	}

	/// stages the files whose box is not ticked, or takes all of them out again when every box is, and says what
	/// the boxes show from then on
	/// decided from what the boxes show, so that a second click before git is done takes the first one back
	pub fn toggled(&self, ticking: impl Fn(&Path) -> Option<bool>) -> Option<(bool, Action)> {
		let is_ticked = |file: &&FileStatus| ticking(&file.path).unwrap_or(file.state.is_staged_whole());
		let files = self.files.iter().copied();
		let (ticked, open) = files.partition::<Vec<&FileStatus>, _>(is_ticked);
		match (open.is_empty(), ticked.is_empty()) {
			(true, true) => None,
			(false, _) => {
				// a box that a click unticked takes its file out under every name it was staged under, so the
				// file goes back in under all of them, while git turns down a name that is staged as gone
				let names = open.iter().flat_map(|file| {
					let taken_out = ticking(&file.path).is_some();
					let names = file.staged_names();
					names.filter(move |name| taken_out || **name == file.path)
				});
				Some((true, Action::Stage(names.cloned().collect())))
			}
			(true, false) => {
				let names = ticked.iter().flat_map(|file| file.staged_names());
				Some((false, Action::Unstage(names.cloned().collect())))
			}
		}
	}

	/// stages what is not staged yet of the files, where there is something
	pub fn staging(&self) -> Option<Action> {
		let open = self.files.iter();
		let open = open.filter(|file| !file.state.is_staged_whole());
		let paths = open.map(|file| file.path.clone()).collect::<Vec<_>>();
		(!paths.is_empty()).then_some(Action::Stage(paths))
	}

	/// takes what is staged of the files out again, where there is something
	pub fn unstaging(&self) -> Option<Action> {
		let staged = self.files.iter().filter(|file| file.state.has_staged());
		let names = staged.flat_map(|file| file.staged_names());
		let names = names.cloned().collect::<Vec<_>>();
		(!names.is_empty()).then_some(Action::Unstage(names))
	}

	/// whether this is how git lists a folder with a repository of its own that it doesn't track
	fn is_folder(file: &FileStatus) -> bool {
		file.path.as_os_str().as_bytes().ends_with(b"/")
	}

	/// the files that are on the disk, of which a folder with a repository of its own is none
	pub fn there(&self) -> Vec<PathBuf> {
		let there = self.files.iter();
		let there = there.filter(|file| !file.is_gone && !file.submodule && !Self::is_folder(file));
		there.map(|file| file.path.clone()).collect()
	}

	/// moves the files that are on the disk to the trash, where there is one
	/// a folder with a repository of its own stays, as no undo could bring all of it back
	pub fn trashing(&self, tool: Tool) -> Option<vcs::Action> {
		let paths = Some(self.there()).filter(|paths| !paths.is_empty())?;
		Some(match tool {
			Tool::Git => Action::Trash(paths).into(),
			Tool::Jj => jj::Action::Trash(paths).into(),
		})
	}

	/// what git can be told to leave alone for one file: the file itself, the folder that it is in, and every file with
	/// its ending
	/// nothing for several files, because a pattern is one line for one of these, and nothing that no line can say
	pub fn patterns(&self) -> Vec<NewPattern> {
		let [file] = self.files[..] else {
			return Vec::new();
		};
		let patterns = if Self::is_folder(file) {
			// a pattern has a slash of its own at the end of a folder
			let folder = NewPattern::Folder(file.path.components().collect());
			[Some(folder), None, None]
		} else {
			let folder = file.path.parent();
			let folder = folder.map(|folder| NewPattern::Folder(folder.to_path_buf()));
			let ending = file.path.extension();
			let ending = ending.map(|ending| NewPattern::Extension(ending.to_os_string()));
			[Some(NewPattern::File(file.path.clone())), folder, ending]
		};
		let patterns = patterns.into_iter().flatten();
		patterns.filter(|pattern| pattern.pattern().is_some()).collect()
	}

	/// the name under which the commits have the file, for its history, which a new one has none of and several files
	/// don't share
	pub fn committed(&self) -> Option<&PathBuf> {
		match self.files[..] {
			[file] if !file.state.is_new() => Some(file.committed_name()),
			_ => None,
		}
	}

	/// how a menu or a question calls the files: one by the last part of its name, more by their number
	pub fn called(&self) -> String {
		match self.files[..] {
			[file] => {
				let name = file.path.file_name().unwrap_or(file.path.as_os_str());
				format!("\u{201c}{}\u{201d}", FileRow::one_line(&name.to_string_lossy()))
			}
			_ => format!("{} Files", self.files.len()),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{FileRow, Meant, Shown},
		crate::{
			command::{Effect, Invocation},
			git::{Action, NewPattern},
			sandbox::{Random, Sandbox},
			settings::FileView,
			vcs::{self, Change, Conflict, FileState, FileStatus, Tool},
		},
		std::{
			collections::{BTreeMap, BTreeSet},
			ffi::OsStr,
			fs,
			os::unix::ffi::OsStrExt,
			path::PathBuf,
		},
	};

	#[test]
	fn of_test_solved_file_without_a_change_is_never_meant() {
		let mut solved = FileRow::file("solved", None, None);
		solved.is_gone = true;
		let changed = [FileRow::modified("changed"), solved.clone()];
		let rows = FileRow::of(FileView::List, None, &changed, &[], |_| true);
		let picked = changed.iter().map(Shown::of).collect::<BTreeSet<_>>();
		for on in [None, Some(Shown::of(&changed[0])), Some(Shown::of(&solved))] {
			assert_eq!(Meant::of(&rows, &picked, on.as_ref()).files, [&changed[0]]);
		}
		let alone = BTreeSet::from([Shown::of(&solved)]);
		let meant = Meant::of(&rows, &alone, None);
		assert_eq!(meant.toggled(|_| None).map(|(ticked, _)| ticked), None);
		assert!(meant.staging().is_none() && meant.unstaging().is_none());
		assert!(meant.trashing(Tool::Git).is_none() && meant.patterns().is_empty());
	}

	impl<'rows> Meant<'rows> {
		fn these(files: &[&'rows FileStatus]) -> Self {
			Self { files: files.to_vec() }
		}
	}

	impl FileRow {
		pub fn file(path: &str, staged: Option<Change>, unstaged: Option<Change>) -> FileStatus {
			FileStatus {
				path: PathBuf::from(path),
				original: None,
				state: FileState::Changed { staged, unstaged },
				submodule: false,
				is_gone: [staged, unstaged].contains(&Some(Change::Deleted)),
			}
		}

		pub fn modified(path: &str) -> FileStatus {
			Self::file(path, None, Some(Change::Modified))
		}

		pub fn untracked(path: &str) -> FileStatus {
			FileStatus {
				path: PathBuf::from(path),
				original: None,
				state: FileState::Untracked,
				submodule: false,
				is_gone: false,
			}
		}

		/// the list as lines of text: two spaces for each folder around a line, a sign in front of a folder and
		/// a star behind a file that has a change
		fn drawn(view: FileView, changed: &[FileStatus], tracked: &[&str], closed: &[&str]) -> Vec<String> {
			let mut tracked = tracked.iter().map(PathBuf::from).collect::<Vec<_>>();
			tracked.sort_by(|one, other| Self::in_tree(one, other));
			let rows = Self::of(view, None, changed, &tracked, |folder| !closed.contains(&folder));
			let drawn = rows.iter().map(|row| match row {
				Self::Folder { depth, label, is_open, .. } => {
					let sign = if *is_open { "v" } else { ">" };
					format!("{}{sign} {label}", "  ".repeat(*depth))
				}
				Self::File { depth, label, change } => {
					let star = if change.is_some() { " *" } else { "" };
					format!("{}{label}{star}", "  ".repeat(*depth))
				}
				Self::LeftOut { label, .. } => format!("- {label}"),
			});
			drawn.collect()
		}

		fn paths(action: Option<Action>) -> Option<(&'static str, Vec<String>)> {
			let (verb, paths) = match action? {
				Action::Stage(paths) => ("stage", paths),
				Action::Unstage(paths) => ("unstage", paths),
				other => panic!("neither stages nor unstages: {other:?}"),
			};
			let paths = paths.iter().map(|path| path.to_string_lossy().into_owned());
			Some((verb, paths.collect()))
		}
	}

	#[test]
	fn trashing_test_every_file_on_the_disk_goes_and_no_folder_and_nothing_that_is_gone() {
		let (added, deleted) = (Some(Change::Added), Some(Change::Deleted));
		let conflict =
			|path: &str, conflict| FileStatus { state: FileState::Conflicted(conflict), ..FileRow::untracked(path) };
		let there = [
			FileRow::untracked("new"),
			FileRow::modified("changed"),
			FileRow::file("staged", added, None),
			conflict("in conflict", Conflict::BothModified),
			conflict("deleted there", Conflict::DeletedByThem),
		];
		let not = [
			FileRow::file("gone", None, deleted),
			FileRow::file("staged and gone", added, deleted),
			FileRow::file("staged as gone", deleted, None),
			FileStatus { is_gone: true, ..conflict("gone on both sides", Conflict::BothDeleted) },
			// this is how git lists a repository of its own that it doesn't track
			FileRow::untracked("inner/"),
			FileStatus { submodule: true, ..FileRow::modified("submodule") },
		];
		for file in &not {
			assert!(Meant::these(&[file]).trashing(Tool::Git).is_none(), "{file:?}");
		}
		let every = there.iter().chain(&not).collect::<Vec<_>>();
		let Some(vcs::Action::Git(Action::Trash(paths))) = Meant::these(&every).trashing(Tool::Git) else {
			panic!("nothing would go");
		};
		assert_eq!(paths, there.map(|file| file.path));
	}

	#[test]
	fn patterns_test_file_its_folder_and_its_ending_each_where_there_is_one_and_none_for_several() {
		let patterns = |path: &str| {
			let file = FileRow::untracked(path);
			let patterns = Meant::these(&[&file]).patterns().into_iter();
			patterns.map(|pattern| pattern.to_string()).collect::<Vec<_>>()
		};
		assert_eq!(patterns("a/b/old.tar.gz"), ["a/b/old.tar.gz", "a/b/", "*.gz"]);
		// the top folder is everything, and no name begins with its ending
		assert_eq!(patterns("Makefile"), ["Makefile"]);
		assert_eq!(patterns(".env"), [".env"]);
		assert_eq!(patterns("sub/.env"), ["sub/.env", "sub/"]);
		// this is how git lists a repository of its own that it doesn't track
		assert_eq!(patterns("libs/inner/"), ["libs/inner/"]);
		assert_eq!(
			Meant::these(&[&FileRow::untracked("libs/inner/")]).patterns(),
			[NewPattern::Folder(PathBuf::from("libs/inner"))]
		);
		let (one, other) = (FileRow::untracked("a.txt"), FileRow::untracked("b.txt"));
		assert_eq!(Meant::these(&[&one, &other]).patterns(), []);
		assert_eq!(Meant::these(&[]).patterns(), []);
	}

	#[test]
	fn patterns_test_name_that_ends_in_a_dot_has_no_ending_to_offer() {
		let patterns = |path: &str| {
			let file = FileRow::untracked(path);
			let patterns = Meant::these(&[&file]).patterns().into_iter();
			patterns.map(|pattern| pattern.to_string()).collect::<Vec<_>>()
		};
		// "*." is refused, so an item for it would only lead to an error
		assert_eq!(patterns("notes."), ["notes."]);
		assert_eq!(patterns("sub/etc..."), ["sub/etc...", "sub/"]);
	}

	#[test]
	fn patterns_test_name_with_a_line_break_is_not_offered() {
		let patterns = |path: &str| {
			let file = FileRow::untracked(path);
			let patterns = Meant::these(&[&file]).patterns().into_iter();
			patterns.map(|pattern| pattern.to_string()).collect::<Vec<_>>()
		};
		// one line can't say it, so the submenu has nothing and is gray
		assert_eq!(patterns("one\ntwo"), [""; 0]);
		assert_eq!(patterns("one\ntwo/three.txt"), ["*.txt"]);
		assert_eq!(patterns("sub/one\ntwo.txt"), ["sub/", "*.txt"]);
	}

	#[test]
	fn of_test_list_shows_every_changed_file_by_its_whole_name_in_the_order_given() {
		let changed = [FileRow::modified("src/ui/b.rs"), FileRow::untracked("a file"), FileRow::modified("src/a.rs")];
		// the tracked files and the folders that are closed are nobody's business in a list
		assert_eq!(
			FileRow::drawn(FileView::List, &changed, &["other", "src/a.rs"], &["src"]),
			["src/ui/b.rs *", "a file *", "src/a.rs *"]
		);
		assert_eq!(FileRow::drawn(FileView::List, &[], &["other"], &[]), [""; 0]);
	}

	#[test]
	fn of_test_tree_puts_changed_files_into_their_folders_whatever_order_they_come_in() {
		let changed = [
			FileRow::modified("src/ui/b.rs"),
			FileRow::untracked("Zebra"),
			FileRow::modified("apple"),
			FileRow::modified("src/a.rs"),
			FileRow::modified("SRC/other.rs"),
			FileRow::modified("src/ui/A.rs"),
		];
		assert_eq!(
			FileRow::drawn(FileView::Tree, &changed, &["never listed"], &[]),
			["apple *", "v SRC", "  other.rs *", "v src", "  a.rs *", "  v ui", "    A.rs *", "    b.rs *", "Zebra *"]
		);
		// a closed folder hides what is in it, also the folders, and a folder of the same name elsewhere stays open
		assert_eq!(
			FileRow::drawn(FileView::Tree, &changed, &[], &["src"]),
			["apple *", "v SRC", "  other.rs *", "> src", "Zebra *"]
		);
		assert_eq!(
			FileRow::drawn(FileView::Tree, &changed, &[], &["src/ui"]),
			["apple *", "v SRC", "  other.rs *", "v src", "  a.rs *", "  > ui", "Zebra *"]
		);
	}

	#[test]
	fn of_test_all_files_lists_every_tracked_file_once_and_the_changed_ones_as_changed() {
		let tracked = ["README", "src/a.rs", "src/b.rs", "docs/guide"];
		let gone = FileRow::file("src/gone.rs", Some(Change::Deleted), None);
		let changed = [
			FileRow::modified("src/b.rs"),
			// a file that left the index and is still in the folder is listed twice, and no tracked file anymore
			gone.clone(),
			FileRow::untracked("src/gone.rs"),
			FileRow::untracked("new/file"),
		];
		assert_eq!(
			FileRow::drawn(FileView::AllFiles, &changed, &tracked, &[]),
			["v docs", "  guide", "v new", "  file *", "README", "v src", "  a.rs", "  b.rs *", "  gone.rs *", "  gone.rs *"]
		);
		// the two lines of the file that is listed twice are its two changes, in the order they came in
		let tracked = tracked.map(PathBuf::from);
		let rows = FileRow::of(FileView::AllFiles, None, &changed, &tracked, |_| true);
		let twice = rows.iter().filter_map(FileRow::change);
		let twice = twice.filter(|file| file.path.ends_with("gone.rs"));
		assert_eq!(twice.collect::<Vec<_>>(), [&gone, &FileRow::untracked("src/gone.rs")]);
		// nothing tracked yet, as before the first commit, and nothing at all
		assert_eq!(FileRow::drawn(FileView::AllFiles, &changed[3..], &[], &["docs"]), ["v new", "  file *"]);
		assert_eq!(FileRow::drawn(FileView::AllFiles, &[], &[], &[]), [""; 0]);
	}

	#[test]
	fn of_test_repository_of_its_own_that_git_does_not_track_is_one_line_with_its_name() {
		let inner = [FileRow::untracked("libs/inner/")];
		for view in [FileView::Tree, FileView::AllFiles] {
			let rows = FileRow::of(view, None, &inner, &[], |_| true);
			assert_eq!(FileRow::drawn(view, &inner, &[], &[]), ["v libs", "  inner *"]);
			// what is done with it still goes by the name that git has for it
			let change = rows.iter().find_map(FileRow::change).expect("a line");
			assert!(Meant::is_folder(change));
		}
	}

	#[test]
	fn committed_test_only_a_single_file_that_git_tracks_has_a_history_to_show() {
		let (tracked, other) = (FileRow::modified("a"), FileRow::modified("b"));
		let gone = FileRow::file("gone", None, Some(Change::Deleted));
		let untracked = FileRow::untracked("new");
		let committed = |files: &[&FileStatus]| Meant::these(files).committed().cloned();
		assert_eq!(committed(&[&tracked]), Some(PathBuf::from("a")));
		assert_eq!(committed(&[&gone]), Some(PathBuf::from("gone")));
		assert_eq!(committed(&[&untracked]), None);
		assert_eq!(committed(&[&tracked, &other]), None);
	}

	#[test]
	fn committed_test_new_file_has_no_history_and_one_that_the_commits_know_keeps_its_own() {
		let staged = |change| FileRow::file("file", Some(change), None);
		let copied = FileStatus { original: Some(PathBuf::from("source")), ..staged(Change::Copied) };
		let [modified, deleted] = [Change::Modified, Change::Deleted].map(Some);
		for new in [
			staged(Change::Added),
			copied,
			FileRow::file("file", Some(Change::Added), modified),
			FileRow::file("file", Some(Change::Added), deleted),
			// git add --intent-to-add stages the name alone
			FileRow::file("file", None, Some(Change::Added)),
			FileRow::file("file", None, Some(Change::Renamed)),
		] {
			assert_eq!(Meant::these(&[&new]).committed(), None, "{new:?}");
		}
		let renamed = FileStatus { original: Some(PathBuf::from("old")), ..staged(Change::Renamed) };
		let clash = FileStatus { state: FileState::Conflicted(Conflict::BothAdded), ..staged(Change::Added) };
		for (known, name) in [(renamed, "old"), (clash, "file")] {
			let committed = Meant::these(&[&known]).committed().cloned();
			assert_eq!(committed, Some(PathBuf::from(name)), "{known:?}");
		}
	}

	#[test]
	fn of_test_file_and_folder_of_one_name_and_odd_names_each_get_their_line() {
		let changed = [
			FileRow::file("name", None, Some(Change::Deleted)),
			FileRow::untracked("name/inside"),
			FileRow::untracked("-dash"),
			FileRow::untracked("line\nfeed/a b"),
			FileRow::untracked("caf\u{e9}"),
		];
		assert_eq!(
			FileRow::drawn(FileView::Tree, &changed, &[], &[]),
			["-dash *", "caf\u{e9} *", "v line\nfeed", "  a b *", "name *", "v name", "  inside *"]
		);
	}

	#[test]
	fn of_test_every_file_has_one_line_and_no_folder_stands_twice_whatever_the_names() {
		let mut random = Random(0xf11e);
		for round in 0..300 {
			let mut names = BTreeSet::new();
			for _ in 0..random.next() % 14 {
				let length = 1 + random.next() as usize % 7;
				let name = random.bytes(b"aAb/\xff. -", length);
				// only a repository of its own has an empty part, at its end, and that has a test of its own
				let parts = name.split(|byte| *byte == b'/');
				if parts.clone().all(|part| !part.is_empty()) {
					names.insert(PathBuf::from(OsStr::from_bytes(&name)));
				}
			}
			// no name is a folder of another one, as in a real index
			let files = names.iter().filter(|name| !names.iter().any(|other| other != *name && other.starts_with(name)));
			let files = files.cloned().collect::<Vec<_>>();
			let (changed, tracked) = files.split_at(files.len() / 3);
			let changed = changed.iter().map(|path| FileStatus {
				path: path.clone(),
				original: None,
				state: FileState::Conflicted(Conflict::BothModified),
				submodule: false,
				is_gone: false,
			});
			let changed = changed.collect::<Vec<_>>();
			let mut tracked = tracked.to_vec();
			tracked.sort_by(|one, other| FileRow::in_tree(one, other));
			for view in [FileView::List, FileView::Tree, FileView::AllFiles] {
				let rows = FileRow::of(view, None, &changed, &tracked, |_| true);
				let with_change = rows.iter().filter_map(FileRow::change);
				let with_change = with_change.map(|file| &file.path).collect::<BTreeSet<_>>();
				assert_eq!(with_change, changed.iter().map(|file| &file.path).collect(), "{round} {view:?}");
				let lines = rows.iter().filter(|row| matches!(row, FileRow::File { .. }));
				let expected = match view {
					FileView::AllFiles => files.len(),
					FileView::List | FileView::Tree => changed.len(),
				};
				assert_eq!(lines.count(), expected, "{round} {view:?} {names:?}");
				// a folder whose files were torn apart by the order would stand in the list twice, but two
				// folders can look the same where a part of a name is no text
				let folders = rows.iter().filter_map(|row| match row {
					FileRow::Folder { path, .. } if !path.contains('\u{fffd}') => Some(path),
					_ => None,
				});
				let folders = folders.collect::<Vec<_>>();
				assert_eq!(folders.len(), folders.iter().collect::<BTreeSet<_>>().len(), "{round} {view:?} {folders:?}");
			}
		}
	}

	#[test]
	fn of_test_a_hundred_thousand_files_get_a_line_each_and_every_folder_one() {
		let tracked = (0..100_000)
			.map(|number| PathBuf::from(format!("folder {}/sub {}/file {number}.rs", number / 5000, number / 100)));
		let mut tracked = tracked.collect::<Vec<_>>();
		tracked.sort_by(|one, other| FileRow::in_tree(one, other));
		let changed = (0..2000).map(|number| FileRow::modified(&format!("new {number}/file")));
		let changed = changed.collect::<Vec<_>>();
		let rows = FileRow::of(FileView::AllFiles, None, &changed, &tracked, |_| true);
		// the tracked files, their 20 folders with 1000 folders in them, and the changed files with a folder each
		assert_eq!(rows.len(), 100_000 + 20 + 1000 + 2000 + 2000);
	}

	#[test]
	fn of_test_tick_box_of_a_picked_file_means_every_picked_file_and_any_other_only_its_own() {
		let changed =
			[FileRow::modified("a"), FileRow::modified("dir/b"), FileRow::untracked("dir/b"), FileRow::modified("dir/c")];
		let rows = FileRow::of(FileView::Tree, None, &changed, &[], |_| true);
		let shown = |index: usize| Shown::of(&changed[index]);
		let picked = BTreeSet::from([shown(0), shown(2)]);
		let paths = |on: Option<usize>, picked: &BTreeSet<Shown>| {
			let on = on.map(shown);
			let meant = Meant::of(&rows, picked, on.as_ref());
			let meant = meant.files.into_iter().map(Shown::of);
			meant.collect::<Vec<_>>()
		};
		// the space bar means what is picked
		assert_eq!(paths(None, &picked), [shown(0), shown(2)]);
		// the box of a picked file too, and of the two lines of one name only the picked one
		assert_eq!(paths(Some(2), &picked), [shown(0), shown(2)]);
		// the box of a file that is not picked means that file alone, and leaves the picked ones out
		assert_eq!(paths(Some(1), &picked), [shown(1)]);
		assert_eq!(paths(Some(3), &picked), [shown(3)]);
		// with nothing picked a key means nothing
		assert_eq!(paths(None, &BTreeSet::new()), []);
		// a picked file that is out of sight in a closed folder is never meant
		let closed = FileRow::of(FileView::Tree, None, &changed, &[], |_| false);
		let meant = Meant::of(&closed, &picked, None);
		assert_eq!(meant.files, [&changed[0]]);
	}

	#[test]
	fn neighbor_test_arrow_keys_stop_at_changed_files_only_and_at_both_ends() {
		let changed = [FileRow::modified("dir/b"), FileRow::modified("z"), FileRow::modified("dir/sub/c")];
		let tracked = [PathBuf::from("a"), PathBuf::from("dir/sub/d")];
		// a, dir, b, sub, c, d, z
		let rows = FileRow::of(FileView::AllFiles, None, &changed, &tracked, |_| true);
		let shown = |index: usize| Shown::of(&changed[index]);
		let neighbor = |from: Option<usize>, forward: bool| {
			let from = from.map(shown);
			FileRow::neighbor(&rows, from.as_ref(), forward)
		};
		// from nowhere to the first changed file, in both directions
		assert_eq!(neighbor(None, true), Some(2));
		assert_eq!(neighbor(None, false), Some(2));
		// past the folder and the file without a change
		assert_eq!(neighbor(Some(0), true), Some(4));
		assert_eq!(neighbor(Some(2), true), Some(6));
		assert_eq!(neighbor(Some(1), false), Some(4));
		// at the ends the keys stay where they are or go nowhere
		assert_eq!(neighbor(Some(1), true), None);
		assert_eq!(neighbor(Some(0), false), Some(2));
		// a file that is no longer listed counts as nowhere
		let gone = Shown::of(&FileRow::modified("gone"));
		assert_eq!(FileRow::neighbor(&rows, Some(&gone), true), Some(2));
		assert_eq!(FileRow::neighbor(&[], None, true), None);
	}

	#[test]
	fn toggled_test_only_files_with_something_to_stage_are_staged_and_all_go_out_when_all_are_in() {
		let whole = FileRow::file("whole", Some(Change::Modified), None);
		let gone = FileRow::file("gone", Some(Change::Deleted), None);
		let half = FileRow::file("half", Some(Change::Modified), Some(Change::Modified));
		let open = FileRow::modified("open");
		let new = FileRow::untracked("new");
		let renamed = FileStatus {
			original: Some(PathBuf::from("old name")),
			..FileRow::file("new name", Some(Change::Renamed), None)
		};
		let conflict = FileStatus { state: FileState::Conflicted(Conflict::BothModified), ..FileRow::modified("conflict") };
		let toggled = |files: &[&FileStatus], ticking: &[(&str, bool)]| {
			let ticking = ticking.iter().map(|(path, ticked)| (PathBuf::from(path), *ticked)).collect::<BTreeMap<_, _>>();
			let (ticked, action) = Meant::these(files).toggled(|path| ticking.get(path).copied())?;
			let (verb, paths) = FileRow::paths(Some(action))?;
			Some((ticked, verb, paths))
		};
		let names = |names: &[&str]| names.iter().map(|name| String::from(*name)).collect::<Vec<_>>();
		// git would turn down a file that is gone and staged as gone, and with it every other file
		assert_eq!(
			toggled(&[&whole, &gone, &half, &open, &new, &conflict], &[]),
			Some((true, "stage", names(&["half", "open", "new", "conflict"])))
		);
		// all of them staged whole: out they go, a renamed file under both of its names
		assert_eq!(
			toggled(&[&whole, &gone, &renamed], &[]),
			Some((false, "unstage", names(&["whole", "gone", "old name", "new name"])))
		);
		// a second press before git is done takes the first one back, whatever the old status still says
		assert_eq!(
			toggled(&[&open, &new], &[("open", true), ("new", true)]),
			Some((false, "unstage", names(&["open", "new"])))
		);
		assert_eq!(toggled(&[&whole], &[("whole", false)]), Some((true, "stage", names(&["whole"]))));
		assert_eq!(toggled(&[], &[("open", true)]), None);
	}

	#[test]
	fn staging_test_menu_offers_only_what_would_change_something() {
		let whole = FileRow::file("whole", Some(Change::Added), None);
		let half = FileRow::file("half", Some(Change::Modified), Some(Change::Deleted));
		let open = FileRow::modified("-open");
		let new = FileRow::untracked("new\nline");
		let names = |names: &[&str]| names.iter().map(|name| String::from(*name)).collect::<Vec<_>>();
		let staging = |files: &[&FileStatus]| FileRow::paths(Meant::these(files).staging());
		let unstaging = |files: &[&FileStatus]| FileRow::paths(Meant::these(files).unstaging());
		assert_eq!(staging(&[&whole]), None);
		assert_eq!(staging(&[&whole, &half, &open, &new]), Some(("stage", names(&["half", "-open", "new\nline"]))));
		assert_eq!(unstaging(&[&open, &new]), None);
		assert_eq!(unstaging(&[&whole, &half, &open, &new]), Some(("unstage", names(&["whole", "half"]))));
		assert_eq!(staging(&[]), None);
		assert_eq!(unstaging(&[]), None);
	}

	#[test]
	fn called_test_one_file_by_its_name_and_more_by_their_number() {
		let deep = FileRow::modified("src/ui/main window.rs");
		let odd = FileRow::untracked("..");
		let called = |files: &[&FileStatus]| Meant::these(files).called();
		assert_eq!(called(&[&deep]), "\u{201c}main window.rs\u{201d}");
		// a name without a last part is shown as it is and never as nothing
		assert_eq!(called(&[&odd]), "\u{201c}..\u{201d}");
		let two_lines = FileRow::untracked("src/a\nb");
		assert_eq!(called(&[&two_lines]), "\u{201c}a\u{21b5}b\u{201d}");
		assert_eq!(called(&[&deep, &odd]), "2 Files");
		assert_eq!(called(&[]), "0 Files");
	}

	#[test]
	fn one_line_test_name_with_line_feeds_has_none_left_and_every_other_name_stays() {
		assert_eq!(FileRow::one_line("a\nb\n\nc"), "a\u{21b5}b\u{21b5}\u{21b5}c");
		assert_eq!(FileRow::one_line("src/a b\t.rs"), "src/a b\t.rs");
	}

	#[test]
	fn in_tree_test_letters_come_before_their_case_and_a_folder_before_what_is_in_it() {
		let mut names = ["b", "B/x", "a/y", "A", "a/Y", "a", "a.b", "a/"].map(PathBuf::from);
		names.sort_by(|one, other| FileRow::in_tree(one, other));
		assert_eq!(
			names.map(|name| name.to_string_lossy().into_owned()),
			["A", "a", "a/", "a/Y", "a/y", "a.b", "B/x", "b"]
		);
	}

	#[test]
	fn toggled_test_second_press_on_a_renamed_file_stages_both_of_its_names_again() {
		let sandbox = Sandbox::new();
		let content = &b"long enough\nfor git to see\nthat it is the same file\n"[..];
		let folder = sandbox.committed("renamed", &[("old name", content)]);
		sandbox.git(&folder, &["mv", "old name", "new name"]);
		let start = sandbox.snapshot(&folder);
		let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
		let meant = Meant::these(&[&status.files[0]]);
		let (ticked, unstage) = meant.toggled(|_| None).expect("a change");
		assert!(!ticked);
		// pressed again before git has said what the first press did, as two quick presses of the space bar are
		let ticking = BTreeMap::from([(PathBuf::from("new name"), ticked)]);
		let (ticked, stage) = meant.toggled(|path| ticking.get(path).copied()).expect("a change");
		assert!(ticked);
		for action in [unstage, stage] {
			assert!(sandbox.apply(&folder, action).is_ok());
		}
		// the box shows the file as staged, so the whole rename has to be
		assert_eq!(sandbox.snapshot(&folder).index, start.index);
	}

	#[test]
	fn toggled_test_renamed_file_with_more_to_stage_goes_in_under_its_new_name_alone() {
		let sandbox = Sandbox::new();
		let content = &b"long enough\nfor git to see\nthat it is the same file\n"[..];
		let folder = sandbox.committed("renamed and changed", &[("old name", content)]);
		sandbox.git(&folder, &["mv", "old name", "new name"]);
		fs::write(folder.join("new name"), [content, b"and one more line\n"].concat()).expect("written");
		let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
		let meant = Meant::these(&[&status.files[0]]);
		// the old name is staged as gone, and git would turn the whole change down for it
		assert_eq!(
			FileRow::paths(meant.toggled(|_| None).map(|(_, action)| action)),
			Some(("stage", vec![String::from("new name")]))
		);
		let (ticked, stage) = meant.toggled(|_| None).expect("a change");
		assert!(ticked);
		assert!(sandbox.apply(&folder, stage).is_ok());
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "R  \"old name\" -> \"new name\"");
	}

	#[test]
	fn trashing_test_file_in_conflict_that_is_not_on_the_disk_anymore_is_not_offered() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("conflict", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "3\n");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "other"]);
		assert!(!sandbox.run(merge).succeeded(), "a conflict");
		fs::remove_file(folder.join("file")).expect("removed");
		let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
		let files = Vec::from_iter(&status.files);
		assert_eq!(files.len(), 1);
		assert!(Meant::these(&files).trashing(Tool::Git).is_none());
	}
}
