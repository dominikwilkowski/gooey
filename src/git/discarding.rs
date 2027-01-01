use {
	super::{
		Applied, Done, Field, FileDiff, GitError, IndexEntry, LineId, PartialError, Repository, Side, Take, Unreadable,
		Warnings,
	},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, FileCopy, JournalError, Kind, Own, State, WorkingCopy},
	},
	rustix::fs::OFlags,
	smol::{
		fs::{self, OpenOptions, unix::OpenOptionsExt},
		io::{AsyncReadExt, AsyncWriteExt},
	},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		fs::{Metadata, Permissions},
		io::ErrorKind,
		os::unix::{
			ffi::OsStrExt,
			fs::{MetadataExt, PermissionsExt},
		},
		path::{Component, Path, PathBuf},
		slice,
		sync::OnceLock,
		time::{SystemTime, UNIX_EPOCH},
	},
};

/// how far the changes of a file are thrown away
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upto {
	/// what is not staged goes, and what is staged stays
	Index,
	/// everything goes, staged or not, and the file is as the commit has it
	Commit,
}

/// one line of git's list of what differs: what each side has there, in git's mode for it, and the name
pub(super) struct Differing {
	before: Vec<u8>,
	after: Vec<u8>,
	/// the hash of what the first side has there
	blob: String,
	pub(super) path: PathBuf,
}

impl Differing {
	/// the mode of a side that has nothing there
	const NOTHING: &'static [u8] = b"000000";

	/// the hash of the plain file that the first side has there
	pub(super) fn file_before(&self) -> Option<&String> {
		self.before.starts_with(b"100").then_some(&self.blob)
	}

	/// whether the second side has something there that needs the place, where a submodule moves into the folder
	/// that is there
	pub(super) fn needs_the_place_of(&self, on_disk: Option<&Metadata>) -> bool {
		let is_folder = on_disk.is_some_and(Metadata::is_dir);
		let is_submodule = self.after == IndexEntry::SUBMODULE.as_bytes();
		!self.ends_as_nothing() && !(is_submodule && is_folder)
	}

	pub(super) fn is_submodule(&self) -> bool {
		let mut sides = [&self.before, &self.after].into_iter();
		sides.any(|mode| mode == IndexEntry::SUBMODULE.as_bytes())
	}

	/// whether a submodule, or any repository of its own, is on one side and a file or a link on the other
	/// git clears away what stands there to write the other: the repository with all it holds, or a file that it
	/// was never asked to save, because it leaves submodules out when it looks for changes to save
	fn is_swapped_with_a_submodule(&self) -> bool {
		// two sides that are the same are two submodules here
		self.is_submodule() && self.before != self.after && self.before != Self::NOTHING && self.after != Self::NOTHING
	}

	/// whether the second side has a plain file there, and no link, no submodule and nothing
	pub(super) fn ends_as_a_plain_file(&self) -> bool {
		self.after.starts_with(b"100")
	}

	/// whether the second side has nothing there
	pub(super) fn ends_as_nothing(&self) -> bool {
		self.after == Self::NOTHING
	}

	/// whether both sides have the same kind of thing there, which may be run on both or on neither
	fn keeps_its_mode(&self) -> bool {
		self.before == self.after
	}
}

/// what the disk says about what stands at a name, without reading it: nothing, or which file it is, how long it
/// is and when it was last changed
/// naming the bytes of files takes its time, and two of these that differ say that somebody wrote there meanwhile
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Glance(Option<(u64, u64, i64, i64)>);

impl Glance {
	pub(super) const NOTHING: Self = Self(None);

	pub(super) fn at(file: &Path) -> Self {
		let on_disk = file.symlink_metadata().ok();
		Self(on_disk.map(|file| (file.ino(), file.size(), file.ctime(), file.ctime_nsec())))
	}
}

impl Repository {
	/// what the disk says about each of some files of the working copy, in their order
	pub(super) fn glances<'path>(&self, paths: impl IntoIterator<Item = &'path PathBuf>) -> Vec<Glance> {
		let paths = paths.into_iter();
		paths.map(|path| Glance::at(&self.folder.join(path))).collect()
	}

	/// the first of some files about which the disk says something else than it did at a look before
	pub(super) fn written_since<'path>(
		&self,
		paths: impl IntoIterator<Item = &'path PathBuf>,
		seen: &[Glance],
	) -> Option<&'path PathBuf> {
		let mut paths = paths.into_iter().zip(seen);
		let written = paths.find(|(path, seen)| Glance::at(&self.folder.join(path)) != **seen);
		written.map(|(path, _)| path)
	}

	/// throws away the changes of some files that git tracks
	/// what the index and the files held is saved first, as trees that the undo entry keeps
	pub(super) async fn discard(&self, paths: &[PathBuf], upto: Upto) -> Result<Done, GitError> {
		if paths.is_empty() {
			return Ok(Done::Quietly);
		}
		// where nothing can be saved, that is said before git is asked about a commit that may not be there
		self.to_save_in().await?;
		let (written, in_the_way) = self.cleared_by(paths, upto).await?;
		if let Some(path) = in_the_way.into_iter().next() {
			return Err(GitError::UntrackedInTheWay(path));
		}
		// saved after the checks, so that it holds what an editor wrote while they ran
		let saved = self.working_copy().await?;
		let before = State::WorkingCopy(saved.clone());
		let commit = &saved.commit;
		// the names go to git on its input, where any number of them fits
		let options: &[&'static str] = match upto {
			Upto::Index => &["restore", "--quiet", "--worktree"],
			Upto::Commit => &["restore", "--quiet", "--staged", "--worktree"],
		};
		let options = [options, &Self::NAMES_ON_THE_INPUT].concat();
		let restore = |names: Vec<u8>| {
			let restore = Invocation::git(Effect::Writes, &self.folder, &options).input(names);
			match upto {
				Upto::Index => restore,
				// the commit that was saved, which both rounds go to, whatever is checked out by the second
				Upto::Commit => restore.option("--source", commit),
			}
		};
		let ended = OnceLock::new();
		let discard = async {
			// the first refusal is weighed below, and the next round runs all the same
			let mut refusal = None;
			let mut follows = false;
			for names in self.rounds_of(paths, upto, &written).await? {
				if names.is_empty() {
					continue;
				}
				if follows {
					// git compares content from here on, and a file that it just wrote can be one that the
					// settings of the repository read in
					self.check_programs().await?;
				}
				// only what is saved may go, and somebody can have written a file while the copies were kept or
				// while git wrote the rules
				// what git doesn't track is looked at first, which takes its time, so that the look at the files
				// of the round is the last thing before git writes, and it is said last, after a save beside it
				let as_saved = async {
					let unblocked = self.unblocked_since(paths, upto, &saved).await;
					self.unwritten_since(&names, &saved).await?;
					unblocked
				};
				match as_saved.await {
					// nothing is thrown away yet, so there is nothing to undo, and an entry would keep as the
					// work of the discard what somebody else wrote
					Err(GitError::WrittenMeanwhile(_) | GitError::UntrackedInTheWay(_)) if !follows => {
						return Err(GitError::ChangedSince);
					}
					// after a round the discard stops with the rules gone and every other file as it is
					as_saved => as_saved?,
				}
				follows = true;
				refusal = refusal.or(self.succeed(restore(names)).await.err());
			}
			let wrote_at = SystemTime::now();
			let gone = async {
				let looked = async {
					self.check_programs().await?;
					self.written_by(paths, upto).await
				};
				// git did its work by now, and a look that fails is repeated and reported by the change itself
				let Ok(left) = looked.await else {
					return refusal.map_or(Ok(Vec::new()), Err);
				};
				// a hook that runs after the files are written can fail, and then they are written all the same
				if let Some(refusal) = refusal
					&& (written.is_empty() || !left.is_empty())
				{
					return Err(refusal);
				}
				// a disk that has one name for `File` and `file` loses the file that came back when the other name
				// goes, and git brings it back when it is asked again
				// a file that is there and differs was written since, and is somebody's work
				let gone = left.into_iter().filter(|path| self.folder.join(path).symlink_metadata().is_err());
				Ok(gone.collect::<Vec<_>>())
			};
			match gone.await {
				Ok(gone) if !gone.is_empty() => self.succeed(restore(Self::names(&gone))).await.map(drop),
				// the looks since then take their time, and an editor can have saved a file meanwhile
				looked => {
					ended.get_or_init(|| wrote_at);
					looked.map(drop)
				}
			}
		};
		let title = match paths {
			[path] => format!("Discard changes in {}", path.display()),
			_ => format!("Discard changes in {} files", paths.len()),
		};
		let own = Some(Own::Files(Self::as_names(paths)));
		let entry = self.change_until(Kind::Discarded, title, before, own, &ended, discard).await?;
		Ok(entry.map_or(Done::Quietly, Done::Discarded))
	}

	/// what differs between the files and what is staged, and with one more word between the files and the commit
	const DIFFERING: [&'static str; 6] =
		["diff", "--raw", "-z", "--no-renames", "--no-abbrev", "--ignore-submodules=none"];

	/// the files that differ from what is staged, or from a commit, among some paths or among all files, and with
	/// two trees named what differs between those
	pub(super) async fn differing_from(&self, against: &[&str], paths: &[PathBuf]) -> Result<Vec<Differing>, GitError> {
		let mut differing = Invocation::git(Effect::Reads, &self.folder, &Self::DIFFERING);
		for tree in against {
			differing = differing.operand(*tree)?;
		}
		// the paths, or without them the word that ends the names of trees, keep git from stopping where a file has
		// the name of one
		differing = match paths {
			[] => differing.value("--"),
			paths => differing.paths(paths),
		};
		let differing = Self::read(&self.runner, differing, Warnings::AreBesideThePoint).await?;
		// git answers with a line of modes and hashes and then the name, each ended by a zero byte
		let mut parts = differing.split(|byte| *byte == 0);
		let mut files = Vec::new();
		while let (Some(sides), Some(name)) = (parts.next(), parts.next()) {
			// a colon, the mode of each side and the hash of the first come first, and a line without them says
			// nothing that a file could be judged by
			let sides = sides.strip_prefix(b":").unwrap_or(sides);
			let mut words = sides.split(|byte| *byte == b' ');
			let modes = words.by_ref().take(2).filter(|mode| Field::mode(mode).is_some());
			let modes = modes.collect::<Vec<_>>();
			let (&[before, after], Some(blob)) = (&modes[..], words.next().and_then(Field::hash)) else {
				return Err(GitError::Unreadable(Unreadable::Diff));
			};
			files.push(Differing { before: before.to_vec(), after: after.to_vec(), blob, path: Self::path(name) });
		}
		Ok(files)
	}

	/// the files that a discard of some paths writes
	async fn written_by(&self, paths: &[PathBuf], upto: Upto) -> Result<BTreeSet<PathBuf>, GitError> {
		let against = match upto {
			Upto::Index => &[][..],
			Upto::Commit => &["HEAD"],
		};
		let mut written = BTreeSet::new();
		for some in paths.chunks(Self::PATHS_AT_ONCE) {
			// what the discard writes is what differs
			for file in self.differing_from(against, some).await? {
				let is_written = some.contains(&file.path) || file.is_swapped_with_a_submodule();
				match (file.is_submodule(), is_written) {
					// what a submodule holds is in a repository of its own, where this discard changes nothing
					(true, true) => return Err(GitError::CanNotBeSaved(file.path)),
					(true, false) => {}
					(false, _) => {
						written.insert(file.path);
					}
				}
			}
		}
		Ok(written)
	}

	/// the files that git writes to give some paths what is staged or committed, and the files that it clears away
	/// for that and that no saved tree holds
	pub(super) async fn cleared_by(
		&self,
		paths: &[PathBuf],
		upto: Upto,
	) -> Result<(BTreeSet<PathBuf>, Vec<PathBuf>), GitError> {
		self.looks_at(paths).await?;
		let written = self.written_by(paths, upto).await?;
		// git clears what stands in the way of a file it writes: a folder where the file was, with all it holds,
		// or a file where the folder of the file was
		// a file at the very path is saved with the rest, where the index has just lost track of it
		let names = Self::names(&written);
		let mut in_the_way = self.untracked_at(names).await?;
		in_the_way.retain(|path| !written.contains(path));
		Ok((written, in_the_way))
	}

	/// the list of files with a mark for each
	const MARKS: [&'static str; 3] = ["ls-files", "-v", "-z"];

	/// every file in the index with git's mark for it: a small letter where git was told to take the file for
	/// unchanged, and an `S` where it was told to skip it
	pub(super) async fn marked(&self) -> Result<Vec<(u8, Vec<u8>)>, GitError> {
		let list = Invocation::git(Effect::Reads, &self.folder, &Self::MARKS);
		let marks = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		// a mark, a space and the name
		let marked = marks.split(|byte| *byte == 0).filter_map(|mark| Some((*mark.first()?, mark.get(2..)?.to_vec())));
		Ok(marked.collect())
	}

	/// the files that git was told not to look at: to take for unchanged, or to skip
	/// git overwrites such a file like any other, and what it holds was never looked at when the files were saved
	pub(super) async fn hidden(&self) -> Result<Vec<Vec<u8>>, GitError> {
		let marked = self.marked().await?.into_iter();
		let hidden = marked.filter(|(mark, name)| {
			// a file that is skipped and not there is how a checkout of a part of a repository looks, and there is
			// nothing in it to lose
			let is_there = || {
				let file = self.folder.join(OsStr::from_bytes(name));
				file.symlink_metadata().is_ok()
			};
			mark.is_ascii_lowercase() || (*mark == b'S' && is_there())
		});
		Ok(hidden.map(|(_, name)| name).collect())
	}

	/// refuses unless git looks at every file that stands where some files are about to be written: under the
	/// name of one of them, in a folder of that name, or as a file where the name needs a folder
	pub(super) async fn looks_at(&self, paths: &[PathBuf]) -> Result<(), GitError> {
		// a name can start with the folder it is in, written as a dot, and the dot alone means every file
		let plain = |path: &PathBuf| {
			let parts = path.components();
			PathBuf::from_iter(parts.filter(|part| *part != Component::CurDir))
		};
		let written = paths.iter().map(plain).collect::<Vec<_>>();
		let everything = written.iter().any(|path| path.as_os_str().is_empty());
		let names = written.iter().map(|path| path.as_os_str().as_bytes());
		let names = names.collect::<BTreeSet<_>>();
		let hidden = self.hidden().await?;
		let by_name = hidden.iter().find(|name| everything || Self::is_in_the_way(name, &names));
		// a disk that has one name for `File` and `file` keeps a hidden file where a name in other letters is
		// written, so the disk is asked where each name leads, and the same goes for every folder above a name
		// the top folder is above everything and says nothing
		let places = |path: &Path| {
			let parts = path.ancestors();
			let parts = parts.filter(|part| !part.as_os_str().is_empty());
			parts.map(|part| self.place(part)).collect::<Vec<_>>()
		};
		let by_place = || {
			let places_written = written.iter().map(|path| places(path));
			let places_written = places_written.collect::<Vec<_>>();
			let at = places_written.iter().filter_map(|places| *places.first()?);
			let at = at.collect::<BTreeSet<_>>();
			let above = places_written.iter().flat_map(|places| places.iter().skip(1));
			let above = above.flatten().collect::<BTreeSet<_>>();
			// a file with a second name on this disk is at one place under both, and git puts a new file in the
			// place of the one that it writes, so the other name keeps what it holds
			// the folder tells a second name from a name in other letters: it lists both, each as it is written,
			// while a name that only a folder above it writes in other letters is the same in both
			let is_second_name = |hidden: &Path, place| {
				let there = written.iter().zip(&places_written);
				let mut there = there.filter(|(_, places)| places.first() == Some(&Some(place)));
				self.is_listed(hidden) && there.all(|(path, _)| path.file_name() != hidden.file_name() && self.is_listed(path))
			};
			// a written name leads to a folder above the hidden file, needs a folder where the file is, or
			// leads to the file itself
			hidden.iter().find(|name| {
				let name = Path::new(OsStr::from_bytes(name));
				let hidden = places(name);
				let mut folders = hidden.iter().skip(1).flatten();
				let own = hidden.first().copied().flatten();
				folders.any(|place| at.contains(place))
					|| own.is_some_and(|place| above.contains(&place) || at.contains(&place) && !is_second_name(name, place))
			})
		};
		match by_name.or_else(by_place) {
			Some(name) => Err(GitError::CanNotBeSaved(Self::path(name))),
			None => Ok(()),
		}
	}

	/// where a name leads on this disk, which has one place for `File` and `file`, and a name without a file
	/// leads nowhere
	pub(super) fn place(&self, path: &Path) -> Option<(u64, u64)> {
		let metadata = self.folder.join(path).symlink_metadata().ok()?;
		Some((metadata.dev(), metadata.ino()))
	}

	/// whether the folder of a name lists it as it is written here, and not only in letters that this disk takes
	/// for the same
	pub(super) fn is_listed(&self, path: &Path) -> bool {
		let file = self.folder.join(path);
		let listed = file.parent().and_then(|folder| folder.read_dir().ok());
		let mut listed = listed.into_iter().flatten().flatten();
		listed.any(|entry| Some(entry.file_name().as_os_str()) == file.file_name())
	}

	/// refuses unless git looks at every file it tracks
	pub(super) async fn looks_at_everything(&self) -> Result<(), GitError> {
		self.looks_at(&[PathBuf::from(".")]).await
	}

	/// takes a discard back: the files get what the saved trees hold, and then the index does
	/// the caller has judged that the index is one that the undo may replace
	pub(super) async fn put_working_copy_back(&self, entry: &Entry, after: &State, now: &State) -> Result<(), GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let (State::WorkingCopy(saved), State::WorkingCopy(ended), State::WorkingCopy(found)) = (&entry.before, after, now)
		else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let WorkingCopy { index, files, copies, .. } = saved;
		let (index_left, files_left, copies_left) = (&ended.index, &ended.files, &ended.copies);
		let (index_now, files_now) = (&found.index, &found.files);
		// without what the entry saved it can never be undone, and without the trees that the action left nothing
		// tells what was written since
		let trees = [index, files, index_left, files_left];
		if !self.holds(trees.into_iter()).await? {
			return Err(stale());
		}
		// the undo writes the files that the action wrote, and no other file
		// a plain file that the action found and kept no copy of is one in which git saw no change, so the action
		// had nothing to write there, and where it differs since, the action wrote the rules that shape it, and
		// what it holds is nowhere else
		let kept = copies.iter().map(|copy| Self::path(&copy.path));
		let kept = kept.collect::<BTreeSet<_>>();
		let differing = self.differing_from(&[files_left, files], &[]).await?;
		let touched = differing.iter().map(|file| file.path.clone());
		let mut touched = touched.collect::<BTreeSet<_>>();
		let differing = differing.into_iter().filter(|file| !file.ends_as_a_plain_file() || kept.contains(&file.path));
		let mut written = differing.map(|file| file.path).collect::<BTreeSet<_>>();
		written.extend(Self::paths_in(&self.differing_in(index_left, index, &[]).await?));
		// an edit that a filter or a rule for line ends hides is in neither tree, and only other bytes in a file that
		// is now as the index has it say that the action wrote it
		let changed = self.differing_in(index_left, files_left, &[]).await?;
		let changed = Self::paths_in(&changed);
		// nor is a new mode, where git was told not to look at modes
		let held_left = |copy: &FileCopy| (copy.path.clone(), (copy.bytes.clone(), copy.mode));
		let copied_left = copies_left.iter().map(held_left);
		let copied_left = copied_left.collect::<BTreeMap<_, _>>();
		let hidden = copies.iter().filter(|copy| {
			let left = copied_left.get(&copy.path);
			left.is_some_and(|left| *left != (copy.bytes.clone(), copy.mode))
		});
		let hidden = hidden.map(|copy| Self::path(&copy.path));
		written.extend(hidden.filter(|path| !changed.contains(path)));
		// whatever else came to differ while a discard ran is the work of a hook or of an editor
		if let Some(own) = &entry.own {
			own.keep_named(&mut written);
		}
		// where this disk has one name for `README` and `readme`, the one takes the other along when it goes, so the
		// other one is written again, also where git sees no change in it
		let going = self.differing_in(files_left, files, &["--diff-filter=D"]);
		let going = Self::paths_in(&going.await?);
		let places = going.intersection(&written).filter_map(|path| self.entry(path));
		let places = places.collect::<BTreeSet<_>>();
		let mut taken_along = BTreeSet::new();
		if !places.is_empty() {
			let names = self.tracked().await?.into_iter();
			let names = names.chain(written.iter().cloned());
			let names = names.filter(|path| !going.contains(path));
			taken_along.extend(names.filter(|path| self.is_spelling_of(path, &places)));
		}
		written.extend(taken_along.iter().cloned());
		// work on any other file since is no reason to refuse, because the undo never writes there
		// a file without a copy counts too, because the undo of a stash writes the ones that a sparse checkout
		// leaves out
		touched.extend(written.iter().cloned());
		if !self.changed_since(entry, saved, ended, found, &written).await?.is_disjoint(&touched) {
			return Err(stale());
		}
		let needed = copies.iter().enumerate();
		let needed = needed.filter(|(_, copy)| written.contains(&Self::path(&copy.path)));
		let needed = needed.collect::<Vec<_>>();
		if !self.holds_copies(entry.id, &needed).await? {
			return Err(stale());
		}
		// git doesn't see a change in a file that it was told not to look at since, so the checks above pass for
		// such a file, and what the undo writes is asked about by name before anything moves
		self.looks_at(&Vec::from_iter(written.iter().cloned())).await?;
		// a file that holds what the undo gives it is not written: one that the action never touched, or one that
		// an undo brought back before it stopped halfway
		// nor is anything in a submodule, which is a repository of its own, and where its commit was staged that
		// comes back with the index
		let held = self.differing_in(files_now, files, &["--ignore-submodules=all"]);
		let held = Self::paths_in(&held.await?);
		let left = written.intersection(&held).chain(&taken_along).cloned();
		let left = left.collect::<BTreeSet<_>>();
		// git doesn't track a name that the saved files have and the index that the action left has not, as after
		// a file that was staged as new went, so what stands there is in no look at the files that git tracks
		let unseen = self.differing_in(index_left, files, &["--diff-filter=A"]);
		let unseen = Self::paths_in(&unseen.await?);
		let unseen = left.intersection(&unseen).cloned();
		let unseen = unseen.collect::<BTreeSet<_>>();
		// where git stopped halfway, a file that it doesn't track anymore can hold what the action wrote
		let known = [files.as_str(), files_left.as_str()];
		if let Some(path) = self.in_the_way_of(&known, &needed, &written, &left).await? {
			// said in the words for a file that git ignores where it is one
			let ignored = self.ignored_in_the_way(OsStr::new(index)).await?;
			return Err(if ignored.as_ref() == Some(&path) {
				GitError::IgnoredInTheWay(path)
			} else {
				GitError::UntrackedInTheWay(path)
			});
		}
		// the last look at the files that git tracks, because an editor can have saved one while all of the above
		// was asked, and from here on only the files that the undo writes count
		// the names that are written are the ones that were asked about above, so a file that came to differ in
		// between is left alone
		let fresh = self.working_copy_like(saved).await?;
		let index_fresh = &fresh.index;
		if index_fresh != index_now
			|| !self.changed_since(entry, saved, ended, &fresh, &written).await?.is_disjoint(&written)
		{
			return Err(stale());
		}
		// that look takes its time and sees nothing of what git doesn't track, which is looked at once more after
		// it, and while nothing stands there no command of git runs for that
		// each round then holds what the disk says about its names against the time that its own look takes
		if let Some(path) = self.in_the_way_of(&known, &needed, &written, &unseen).await? {
			return Err(GitError::UntrackedInTheWay(path));
		}
		// every file is written once, by one command and after the rules that shape it, and gets its bytes
		// git would take a name away after it wrote the same file under its other one, so those that go do so first
		let (first, left) =
			left.into_iter().partition::<BTreeSet<_>, _>(|path| !taken_along.is_empty() && going.contains(path));
		for some in [&first, &left].into_iter().filter(|some| !some.is_empty()) {
			self.restore_files(files, &known, &needed, &written, some, &fresh).await?;
		}
		self.restore_copies(entry.id, files, &needed).await?;
		// the index comes last, in one step that touches no file, so an undo that stops anywhere before it leaves
		// the index as the action left it, and what was staged never reaches a file
		// git takes the step from what the look above found staged, and refuses where that changed since
		if index_fresh != index {
			self.step_index(index_fresh, index).await?;
		}
		Ok(())
	}

	/// what git doesn't track and stands where an undo writes: a file under a name that is written, the files in a
	/// folder that stands there, or a file where a name needs a folder
	/// git asks no questions where it writes a file that the index doesn't know, as it does for a file that was
	/// staged as new while the index is not back yet
	/// a file that holds what one of the known trees has for it is in no way
	async fn in_the_way_of(
		&self,
		known: &[&str],
		copies: &[(usize, &FileCopy)],
		written: &BTreeSet<PathBuf>,
		left: &BTreeSet<PathBuf>,
	) -> Result<Option<PathBuf>, GitError> {
		let names = Self::names(left);
		let untracked = self.untracked_at(names).await?;
		// a disk that has one name for `File` and `file` shows a file that git tracks under the other name too,
		// and what that file holds is what the action left, while a second name of such a file is nobody's
		// spelling of it
		let tracked = written.iter().filter(|path| !untracked.contains(path));
		let tracked = tracked.filter_map(|path| self.entry(path));
		let tracked = tracked.collect::<BTreeSet<_>>();
		for path in untracked {
			if self.is_spelling_of(&path, &tracked) {
				continue;
			}
			// an undo that stopped before the index was back has left such a file, with what git writes for it
			// from the saved files or with its very bytes already, and it loses nothing when it is written again
			// a link has no bytes of its own, and git would name those of the file that it leads to, and anything
			// else than a file or a link is nothing that git writes
			let kind = self.folder.join(&path).symlink_metadata();
			let kind = kind.map(|metadata| metadata.file_type());
			let is_file = kind.as_ref().is_ok_and(|kind| kind.is_file());
			let has_its_bytes = is_file && {
				let bytes = self.bytes_of(slice::from_ref(&path)).await?;
				let saved = copies.iter();
				let mut saved = saved.filter(|(_, copy)| Self::path(&copy.path) == path);
				saved.any(|(_, copy)| bytes.first() == Some(&copy.bytes))
			};
			let mut given = has_its_bytes;
			if is_file || kind.is_ok_and(|kind| kind.is_symlink()) {
				for tree in known {
					given = given || self.is_as_git_writes(tree, &path).await?;
				}
			}
			if !given {
				return Ok(Some(path));
			}
		}
		Ok(None)
	}

	/// the files that hold something else than an action left, where the undo of the action must not write
	/// only what the action left is known to be saved, with one exception: an undo that stopped halfway, at a file
	/// that could not be written or because the app was killed, had given some files what the entry holds for
	/// them, and a file that holds that already loses nothing when the undo is tried again
	async fn changed_since(
		&self,
		entry: &Entry,
		before: &WorkingCopy,
		left: &WorkingCopy,
		found: &WorkingCopy,
		written: &BTreeSet<PathBuf>,
	) -> Result<BTreeSet<PathBuf>, GitError> {
		let (files, copies) = (&before.files, &before.copies);
		let (commit_left, files_left, copies_left) = (&left.commit, &left.files, &left.copies);
		let (commit_found, files_found, copies_found) = (&found.commit, &found.files, &found.copies);
		if commit_found != commit_left {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let [bytes_left, bytes_before, bytes_found] = [copies_left, copies, copies_found].map(|copies| {
			let copies = copies.iter();
			let copies = copies.map(|copy| (Self::path(&copy.path), &copy.bytes));
			copies.collect::<BTreeMap<_, _>>()
		});
		let mut changed = BTreeSet::new();
		if files_found != files_left {
			// to git, a file that the undo wrote holds what it held before the action, and so does a file that is
			// hidden again by rules which an undo brought back before it stopped
			let held = Self::paths_in(&self.differing_in(files_found, files, &[]).await?);
			let differing = self.differing_from(&[files_found, files_left], &[]).await?;
			let differing = differing.into_iter().filter(|file| {
				// a file with the very bytes that the action left is as the action left it, whatever git makes
				// of them under rules that came back since
				let bytes = bytes_found.get(&file.path);
				let as_left = bytes.is_some() && bytes == bytes_left.get(&file.path);
				// where git took a file away before it failed to write it anew, nothing is there to overwrite
				let is_gone = || self.folder.join(&file.path).symlink_metadata().is_err();
				held.contains(&file.path) && !(as_left && file.keeps_its_mode()) && !(written.contains(&file.path) && is_gone())
			});
			changed.extend(differing.map(|file| file.path));
		}
		// a file that holds other bytes than the action left was written since, also where git makes the same of
		// both, while a copy that only one side has is of a file that git stopped looking at, which is asked about
		// by name before an undo writes anything, or of a file that only an undo brought back
		for copy in copies_found {
			let path = Self::path(&copy.path);
			let is_given = written.contains(&path);
			let as_left = match bytes_left.get(&path) {
				Some(bytes) => **bytes == copy.bytes,
				None => !is_given,
			};
			// an undo gives a file what git writes for it from the saved files, and then its very bytes
			let from_the_entry = as_left
				|| is_given && (bytes_before.get(&path) == Some(&&copy.bytes) || self.is_as_git_writes(files, &path).await?);
			if !from_the_entry {
				changed.insert(path);
			}
		}
		Ok(changed)
	}

	/// the names of the files that differ between two trees, each ended by a zero byte
	pub(super) async fn differing_in(
		&self,
		tree: impl Into<OsString>,
		other: impl Into<OsString>,
		only: &[&'static str],
	) -> Result<Vec<u8>, GitError> {
		// a file of the repository can tell git to leave a submodule out, and a caller that wants that says so in the
		// last word, which is the one that counts
		let options = ["diff-tree", "-r", "--name-only", "--no-renames", "-z", "--ignore-submodules=none"];
		let differing = Invocation::git(Effect::Reads, &self.folder, &[&options[..], only].concat())
			.operand(tree)?
			.operand(other)?
			.value("--");
		Self::read(&self.runner, differing, Warnings::SpoilTheAnswer).await
	}

	/// throws away the picked lines of a diff of what is not staged, in the working file alone
	pub(super) async fn discard_lines(&self, diff: &FileDiff, picked: &BTreeSet<LineId>) -> Result<Done, GitError> {
		let (path, hunks) = Self::lines_of(diff)?;
		self.still_shows(Side::Unstaged, diff).await?;
		let blobs = diff.blobs.as_ref();
		let old = match (
			blobs.and_then(|blobs| blobs.old.as_ref()),
			blobs.and_then(|blobs| blobs.new.as_ref()),
			diff.mode(Side::Unstaged),
		) {
			(Some(old), Some(_), Some(mode)) if mode != IndexEntry::LINK && mode != IndexEntry::SUBMODULE => old,
			// lines of a file that git doesn't know yet, of a file that is gone, of a link or of a submodule
			// can't go one by one, and where every line was picked the file goes as a whole
			_ if Self::picks_everything(hunks, picked) => {
				// a file that is gone and has a link or another file in its place is shown as two changes, and
				// the one that took its name was not picked
				let taken = self.folder.join(path).symlink_metadata();
				if diff.new_path.is_none() && taken.is_ok_and(|taken| !taken.is_dir()) {
					return Err(GitError::OnlyAsAWhole);
				}
				return self.discard(&[path.to_path_buf()], Upto::Index).await;
			}
			_ => return Err(GitError::OnlyAsAWhole),
		};
		// what git would keep of the file once the picked changes are gone
		let kept = Applied::new(hunks, &self.blob(old).await?, picked, Take::Rest)?.content;
		let stored = self.store(&kept).await?;
		// the file itself loses the picked changes line by line, so that every other byte of it stays, where git
		// would write the whole file anew with its line ends and through the filters of the repository
		let file = self.folder.join(path);
		let read = Self::content_of(&file).await?;
		let written = match Applied::without(hunks, &read, picked) {
			// git must make of it what it would keep, or the lines of the file are not the lines of the diff
			Ok(written) if self.keeps(path, &written, &kept, &stored).await? => written,
			Ok(_) | Err(PartialError::Mismatch) => {
				// that is the work of a filter, unless an editor saved the file right after the look at the diff,
				// which is said as what it is
				self.still_shows(Side::Unstaged, diff).await?;
				return Err(GitError::OnlyAsAWhole);
			}
			Err(other) => return Err(GitError::from(other)),
		};
		let write = async {
			// an editor can have saved the file while git was asked all of this, and the lines were taken out of
			// what it held before, and a file that can't be read anymore was put away or swapped for a link
			if Self::content_of(&file).await.ok() != Some(read) {
				return Err(GitError::ChangedSince);
			}
			Self::overwrite(file, written).await
		};
		let title = format!("Discard lines in {}", path.display());
		let before = State::WorkingCopy(self.working_copy().await?);
		let own = Some(Own::Files(Self::as_names(&[path.to_path_buf()])));
		let entry = self.change_with(Kind::Discarded, title, before, own, write).await?;
		Ok(entry.map_or(Done::Quietly, Done::Discarded))
	}

	/// whether git makes of some content at a path what it should keep there, which is stored under a hash
	/// git answers without a look at the line ends that the index holds, which it leaves alone where they are
	/// those of windows, so its answer can also be what it should keep with every line end made a plain one
	async fn keeps(&self, path: &Path, content: &[u8], kept: &[u8], stored: &str) -> Result<bool, GitError> {
		let made = Invocation::git(Effect::Reads, &self.folder, &["hash-object", "--stdin"])
			.option("--path", path)
			.input(content.to_vec());
		// the hash is the answer, whatever a filter says on the side
		let made = Self::read(&self.runner, made, Warnings::AreBesideThePoint).await?;
		if made.trim_ascii_end() == stored.as_bytes() {
			return Ok(true);
		}
		let lines = kept.split_inclusive(|byte| *byte == b'\n');
		let plain = lines.flat_map(|line| match line.strip_suffix(b"\r\n") {
			Some(text) => [text, &b"\n"[..]],
			None => [line, &b""[..]],
		});
		let plain = plain.collect::<Vec<_>>().concat();
		Ok(made.trim_ascii_end() == self.store(&plain).await?.as_bytes())
	}

	/// has a file opened only where neither its name nor a folder on the way to it is a link
	pub(super) const NO_FOLLOW: i32 = OFlags::NOFOLLOW_ANY.bits().cast_signed();

	/// what a file holds, where a link that somebody put in its place, or in the place of a folder on the way to
	/// it, is not followed
	pub(super) async fn content_of(file: &Path) -> Result<Vec<u8>, GitError> {
		let mut open = OpenOptions::new();
		let opened = open.read(true).custom_flags(Self::NO_FOLLOW).open(file).await;
		let mut content = Vec::new();
		let mut file = opened.map_err(GitError::unreadable)?;
		file.read_to_end(&mut content).await.map_err(GitError::unreadable)?;
		Ok(content)
	}

	/// gives a file that is there new content, which keeps what the file may do
	/// a link that somebody put in its place since, or in the place of a folder on the way to it, is not followed,
	/// and a file that is gone is not made anew
	async fn overwrite(file: PathBuf, content: Vec<u8>) -> Result<(), GitError> {
		let mut open = OpenOptions::new();
		let mut file = open.write(true).custom_flags(Self::NO_FOLLOW).open(file).await.map_err(GitError::unwritable)?;
		// the same file under another name, anywhere on this disk, would get the new content too, where git
		// puts a new file in the place of the old one
		if file.metadata().await.map_err(GitError::unwritable)?.nlink() > 1 {
			return Err(GitError::HardLinked);
		}
		file.set_len(0).await.map_err(GitError::unwritable)?;
		file.write_all(&content).await.map_err(GitError::unwritable)?;
		file.flush().await.map_err(GitError::unwritable)
	}

	/// gives a file that is there new content and keeps what the file may do, unless it is said what that is, and
	/// then a file that is gone is made anew
	/// the content is written to a new file beside it, which then takes its name, so the name holds all of the
	/// old content or all of the new, whatever stops the app in between
	/// a link that somebody put in its place since, or in the place of a folder on the way to it, is not followed
	/// the caller says what stood at the name when it judged that this may be written over, and anything else
	/// that stands there by the time the content is written out is somebody's work, which stays
	pub(super) async fn replace(
		folder: &Path,
		path: &Path,
		content: Vec<u8>,
		mode: Option<u32>,
		seen: Glance,
	) -> Result<(), GitError> {
		let file = folder.join(path);
		let mut open = OpenOptions::new();
		let old = match open.read(true).custom_flags(Self::NO_FOLLOW).open(&file).await {
			Ok(old) => Some(old.metadata().await.map_err(GitError::unwritable)?),
			Err(error) if error.kind() == ErrorKind::NotFound && mode.is_some() => None,
			Err(error) => return Err(GitError::unwritable(error)),
		};
		// a second name that the file got since git wrote it would be left behind with what git wrote
		if old.as_ref().is_some_and(|old| old.nlink() > 1) {
			return Err(GitError::HardLinked);
		}
		// git takes the folder of a file away with the last file in it
		if let (None, Some(folder)) = (&old, file.parent()) {
			fs::create_dir_all(folder).await.map_err(GitError::unwritable)?;
		}
		let permissions = mode.map(Permissions::from_mode);
		let permissions = permissions.or(old.map(|old| old.permissions()));
		let mut drafts = Self::drafts(&file);
		let (beside, mut new) = loop {
			let Some(beside) = drafts.next() else {
				return Err(GitError::unwritable(ErrorKind::AlreadyExists.into()));
			};
			let mut open = OpenOptions::new();
			let new = open.write(true).create_new(true).mode(0o600);
			match new.custom_flags(Self::NO_FOLLOW).open(&beside).await {
				Ok(new) => break (beside, new),
				Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
				Err(error) => return Err(GitError::unwritable(error)),
			}
		};
		let written = async {
			new.write_all(&content).await?;
			new.flush().await?;
			if let Some(permissions) = permissions {
				new.set_permissions(permissions).await?;
			}
			let is_as_seen = Glance::at(&file) == seen;
			if is_as_seen {
				fs::rename(&beside, &file).await?;
			}
			Ok(is_as_seen)
		};
		let written = written.await;
		if !matches!(written, Ok(true)) {
			// what was made here and is no use goes again, and where it can't, the refusal below is the same
			fs::remove_file(&beside).await.ok();
		}
		match written.map_err(GitError::unwritable)? {
			true => Ok(()),
			false => Err(GitError::WrittenMeanwhile(path.to_path_buf())),
		}
	}

	/// the names beside a file that its new content can be written under, before it takes the name of the file
	/// the first that nothing has is the one to take, because what stands under a name may be somebody's file, which
	/// stays, and so does what a write that was stopped left there
	pub(super) fn drafts(file: &Path) -> impl Iterator<Item = PathBuf> {
		let drafts = (0_u32..).map(|taken| match taken {
			0 => file.with_file_name(".gooey-unfinished"),
			taken => file.with_file_name(format!(".gooey-unfinished-{taken}")),
		});
		drafts.filter(move |beside| beside != file)
	}

	/// the commit and the tree of the index that a saved working copy starts from, and a refusal where git can
	/// make no trees of what is there
	async fn to_save_in(&self) -> Result<(String, String), GitError> {
		let (Some(commit), Some(index)) = (self.commit_id().await?, self.index_tree().await?) else {
			return Err(GitError::NothingToSaveIn);
		};
		// a file that is only announced to git is the one thing that shows as new between the index and the
		// files, and git can't make a tree of it
		let options = ["diff", "--name-only", "--no-renames", "--diff-filter=A", "--ignore-submodules=all", "-z"];
		let announced = Invocation::git(Effect::Reads, &self.folder, &options);
		if !Self::read(&self.runner, announced, Warnings::AreBesideThePoint).await?.is_empty() {
			return Err(GitError::NothingToSaveIn);
		}
		Ok((commit, index))
	}

	/// the working copy as trees: what is checked out, what the index holds, what the files hold as git keeps
	/// them, and the changed files as they are on disk
	pub(super) async fn working_copy(&self) -> Result<WorkingCopy, GitError> {
		self.saved(Vec::new()).await
	}

	/// the working copy as it is now, with the bytes of every file named that an action could write which found
	/// the working copy as a recorded state has it
	/// a file that an action wrote is no changed file afterwards, and an edit of it that the filters of the
	/// repository or its rules for line ends hide would show in none of the trees
	pub(super) async fn working_copy_like(&self, recorded: &WorkingCopy) -> Result<WorkingCopy, GitError> {
		let WorkingCopy { commit, index, files, copies } = recorded;
		// what is gone names nothing, and the undo says that the entry can't be undone anymore
		if !self.holds([commit, index, files].into_iter()).await? {
			return self.working_copy().await;
		}
		let names = copies.iter().map(|copy| Self::path(&copy.path));
		let mut names = names.collect::<Vec<_>>();
		// a file that was gone, or that had a link in its place, has no copy, and an action writes it all the same
		for tree in [commit, index] {
			names.extend(Self::paths_in(&self.differing_in(files, tree, &[]).await?));
		}
		// only a file that git knows and looks at is compared this way: any other one is no file that an action
		// wrote, or is asked about by name before an undo writes anything
		let mut copied = Vec::new();
		for some in names.chunks(Self::PATHS_AT_ONCE) {
			let marks = Invocation::git(Effect::Reads, &self.folder, &Self::MARKS).paths(some);
			let marks = Self::read(&self.runner, marks, Warnings::SpoilTheAnswer).await?;
			let looked_at = marks.split(|byte| *byte == 0);
			let looked_at = looked_at.filter_map(|mark| mark.strip_prefix(b"H "));
			copied.extend(looked_at.map(Self::path));
		}
		self.saved(copied).await
	}

	pub(super) fn path(name: &[u8]) -> PathBuf {
		PathBuf::from(OsStr::from_bytes(name))
	}

	/// the working copy as it is now, with the bytes of some more files named besides those of the changed ones
	pub(super) async fn saved(&self, copied: Vec<PathBuf>) -> Result<WorkingCopy, GitError> {
		let (commit, index) = self.to_save_in().await?;
		// git before 2.98 takes a file that was only written anew for a changed one, finds nothing to save in it and
		// fails without a word
		self.refresh_index().await?;
		// git makes a commit of what the files hold without putting it anywhere, and says nothing when the files
		// hold what the index holds
		// the commit needs a name for who made it, which a new mac may not have yet
		let save = Invocation::git(Effect::Writes, &self.folder, &["stash", "create"]);
		let save = save.setting("user.name", "Gooey").setting("user.email", "gooey@localhost");
		let saved = self.succeed(save).await?.output;
		let saved = String::from_utf8_lossy(saved.trim_ascii_end()).into_owned();
		let mut files = match saved.as_str() {
			"" => index.clone(),
			saved => self.tree_of(saved).await?,
		};
		// the commit is named by its hash, which no file of the repository can be taken for
		let unstaged = self.differing_from(&[], &[]).await?;
		let uncommitted = self.differing_from(&[&commit], &[]).await?;
		// git saves what differs between the commit and the files, and a file that was staged as new and is gone
		// from disk is in neither, so the saved files keep it as if it were there, and an undo would write it
		// so they do with a file that has a folder in its place
		let seen = uncommitted.iter().map(|file| &file.path);
		let seen = seen.collect::<BTreeSet<_>>();
		let gone = unstaged.iter().filter(|file| file.ends_as_nothing());
		let is_kept = |path: &PathBuf| !seen.contains(path) || self.folder.join(path).is_dir();
		for file in gone.filter(|file| is_kept(&file.path)) {
			files = self.without(&files, &file.path).await?;
		}
		// the bytes are named last, so that the newest of two looks at a file is the one that is given back
		let changed = unstaged.into_iter().chain(uncommitted);
		let changed = copied.into_iter().chain(changed.map(|file| file.path));
		let copies = self.copies(changed.collect()).await?;
		Ok(WorkingCopy { commit, index, files, copies })
	}

	/// what a discard left that stopped between two rounds, because somebody wrote or staged something meanwhile:
	/// all that it is found to have left, and nothing where somebody else is seen to have written
	/// so whatever is staged there counts as changed since, and an undo brings the rules of the first round back and
	/// writes over nothing that somebody else wrote
	pub(super) async fn left_beside(&self, before: &State, left: State) -> Result<State, GitError> {
		let (
			State::WorkingCopy(WorkingCopy { commit: saved_on, index: saved, files: files_saved, copies: held }),
			State::WorkingCopy(WorkingCopy { commit, mut index, mut files, copies }),
		) = (before, left)
		else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// the one round that ran wrote and staged rules alone, as the commit has them, so what the index holds
		// otherwise is somebody's, and an undo that put the index back would take it out
		let uncommitted = Self::paths_in(&self.differing_in(saved_on, &index, &[]).await?);
		let staged = Self::paths_in(&self.differing_in(saved, &index, &[]).await?);
		let is_somebodys = |path: &PathBuf| !Self::holds_rules(path) || uncommitted.contains(path);
		for staged in staged.into_iter().filter(is_somebodys) {
			index = self.without(&index, &staged).await?;
		}
		// so is every other file that holds other bytes than it was saved with
		let held = held.iter().map(|copy| (&copy.path, &copy.bytes));
		let held = held.collect::<BTreeMap<_, _>>();
		let others = copies.iter().filter(|copy| {
			let saved = held.get(&copy.path);
			saved.is_some_and(|bytes| **bytes != copy.bytes)
		});
		let others = others.map(|copy| Self::path(&copy.path));
		// and so is a file or a link where none was, a link that leads elsewhere, and a file that may be run or not
		// unlike before, while a plain file that had no change and so has no copy is none that an undo writes
		let appeared = self.differing_from(&[files_saved, &files], &[]).await?;
		let appeared = appeared.into_iter().filter(|file| !(file.ends_as_a_plain_file() && file.keeps_its_mode()));
		let others = others.chain(appeared.map(|file| file.path));
		for written in others.collect::<BTreeSet<_>>() {
			// and so are rules that hold anything but what the round wrote, which is what the commit or the saved
			// index has for them: a file by its bytes and a link by where it leads, while nothing in their place
			// has nothing to tell by
			let mut left = copies.iter();
			let copy = left.find(|copy| Self::path(&copy.path) == written);
			let is_link = self.folder.join(&written).is_symlink();
			let mut is_of_the_round = false;
			if Self::holds_rules(&written) {
				for tree in [saved_on, saved] {
					is_of_the_round |= match copy {
						Some(copy) => self.is_from_git(tree, &written, &copy.bytes).await?,
						None => is_link && self.is_as_git_writes(tree, &written).await?,
					};
				}
			}
			if !is_of_the_round {
				files = self.without(&files, &written).await?;
			}
		}
		Ok(State::WorkingCopy(WorkingCopy { commit, index, files, copies }))
	}

	/// what an action left, without the files that were written once it had ended, before the app could note down
	/// what is in them
	/// such a file holds somebody's work, which an undo would take for the action's own and write over
	pub(super) async fn without_newer(
		&self,
		before: &State,
		mut after: State,
		ended: SystemTime,
	) -> Result<State, GitError> {
		let (found, left) = match (before, &mut after) {
			(State::Applied { files: found, .. }, State::Applied { files: left, .. }) => (&**found, &mut **left),
			(found, left) => (found, left),
		};
		let (State::WorkingCopy(found), State::WorkingCopy(left)) = (found, left) else {
			return Ok(after);
		};
		let differing = self.differing_in(&found.files, &left.files, &[]).await?;
		let copied = found.copies.iter().chain(&left.copies);
		let copied = copied.map(|copy| Self::path(&copy.path));
		let since_1970 = ended.duration_since(UNIX_EPOCH).unwrap_or_default();
		let is_newer = |path: &PathBuf| {
			let on_disk = self.folder.join(path).symlink_metadata();
			on_disk.is_ok_and(|file| {
				let changed = i128::from(file.ctime()) * 1_000_000_000 + i128::from(file.ctime_nsec());
				u128::try_from(changed).is_ok_and(|changed| changed > since_1970.as_nanos())
			})
		};
		let written = Self::paths_in(&differing).into_iter().chain(copied);
		for path in written.filter(is_newer).collect::<BTreeSet<_>>() {
			left.files = self.without(&left.files, &path).await?;
		}
		Ok(after)
	}

	/// a tree without one of its files, for which every folder above the file is made anew, from the one that
	/// holds it up to the top, and a folder that is left empty goes too, as git keeps none
	async fn without(&self, tree: &str, gone: &Path) -> Result<String, GitError> {
		// a path without a name is no file that a tree could hold
		let Some(mut name) = gone.file_name() else {
			return Ok(String::from(tree));
		};
		// nothing goes where nothing is, and the folder of such a file can be one that the tree doesn't have
		let there = Invocation::git(Effect::Reads, &self.folder, &["ls-tree", "-z", "--name-only"]);
		let there = there.operand(tree)?.paths([gone]);
		let there = Self::read(&self.runner, there, Warnings::SpoilTheAnswer).await?;
		if there.is_empty() {
			return Ok(String::from(tree));
		}
		// what stands under the name in the folder above: nothing for the file, and then each folder made anew
		let mut put = None::<String>;
		for folder in gone.ancestors().skip(1) {
			let mut holder = OsString::from(format!("{tree}:"));
			holder.push(folder);
			let listed = Invocation::git(Effect::Reads, &self.folder, &["ls-tree", "-z"]);
			let listed = listed.as_spelled().operand(holder)?;
			let listed = Self::read(&self.runner, listed, Warnings::SpoilTheAnswer).await?;
			// a mode, a kind and a hash, then a tab and the name, and a zero byte ends each
			let is_named = |entry: &&[u8]| {
				let named = entry.splitn(2, |byte| *byte == b'\t').nth(1);
				named.and_then(|named| named.strip_suffix(b"\0")) == Some(name.as_bytes())
			};
			let entries = listed.split_inclusive(|byte| *byte == 0);
			let kept = entries.filter(|entry| !is_named(entry));
			let mut kept = kept.collect::<Vec<_>>().concat();
			if let Some(made) = put {
				let made = [b"040000 tree ", made.as_bytes(), b"\t", name.as_bytes(), b"\0"];
				kept.extend(made.concat());
			}
			put = if kept.is_empty() {
				None
			} else {
				let make = Invocation::git(Effect::Writes, &self.folder, &["mktree", "-z"]);
				let made = self.succeed(make.input(kept)).await?.output;
				Some(String::from_utf8_lossy(made.trim_ascii_end()).into_owned())
			};
			name = folder.file_name().unwrap_or(name);
		}
		match put {
			Some(tree) => Ok(tree),
			None => self.empty_tree().await,
		}
	}

	/// every plain file among some files, each with a name for the bytes it holds on disk: the files that differ
	/// from what is staged or from the commit, and some more
	/// what git keeps of a file is what its filters and its rules for line ends make of it, and what they write
	/// back is not always what was there
	pub(super) async fn copies(&self, files: BTreeSet<PathBuf>) -> Result<Vec<FileCopy>, GitError> {
		// a link, a submodule and a name without a file have no bytes of their own
		let files = files.into_iter().filter_map(|path| {
			let metadata = self.folder.join(&path).symlink_metadata().ok()?;
			let mode = metadata.permissions().mode() & 0o7777;
			metadata.is_file().then_some((path, mode))
		});
		let (files, modes) = files.unzip::<_, _, Vec<_>, Vec<_>>();
		let bytes = self.bytes_of(&files).await?;
		let copies = files.iter().zip(modes).zip(bytes);
		let copies = copies.map(|((path, mode), bytes)| FileCopy {
			path: path.as_os_str().as_bytes().to_vec(),
			bytes,
			mode: Some(mode),
		});
		Ok(copies.collect())
	}

	/// the hash that git would give the bytes of each of some files as they are, which it is not given to keep
	pub(super) async fn bytes_of(&self, files: &[PathBuf]) -> Result<Vec<String>, GitError> {
		self.hashes_of(&["hash-object", "--no-filters"], files).await
	}

	/// the hash that git gives each of some files: of its bytes as they are, or of what git would keep of them
	pub(super) async fn hashes_of(&self, how: &[&'static str], files: &[PathBuf]) -> Result<Vec<String>, GitError> {
		let mut hashes = Vec::with_capacity(files.len());
		for some in files.chunks(Self::PATHS_AT_ONCE) {
			let named = Invocation::git(Effect::Reads, &self.folder, how).paths(some);
			// git warns about line ends that it would convert, which changes nothing about the hash
			let named = Self::read(&self.runner, named, Warnings::AreBesideThePoint).await?;
			hashes.extend(named.split(|byte| *byte == b'\n').filter_map(Field::hash));
		}
		if hashes.len() == files.len() { Ok(hashes) } else { Err(GitError::Unreadable(Unreadable::Index)) }
	}

	/// keeps the bytes of the files of a state beside an undo entry
	/// a file that was written since its bytes were named is not the file that the entry says it keeps
	pub(super) async fn keep_copies(&self, id: u64, copies: &[FileCopy]) -> Result<(), GitError> {
		let files = copies.iter().map(|copy| self.folder.join(Self::path(&copy.path)));
		let kept = self.journal().keep_copies(id, &files.collect::<Vec<_>>())?;
		if self.bytes_of(&kept).await?.iter().eq(copies.iter().map(|copy| &copy.bytes)) {
			Ok(())
		} else {
			Err(GitError::ChangedSince)
		}
	}

	/// whether the copies that an entry keeps of some files hold the bytes that the entry names, which are the
	/// only bytes that an undo may give a file
	/// a copy whose bytes never reached the disk before the power went is there and holds something else
	pub(super) async fn holds_copies(&self, id: u64, needed: &[(usize, &FileCopy)]) -> Result<bool, GitError> {
		let kept = needed.iter();
		let kept = kept.map(|(number, _)| self.journal().copy(id, *number));
		let kept = kept.collect::<Vec<_>>();
		// a link in the place of a copy could lead to a file that never ends
		let mut plain = kept.iter().map(|copy| copy.symlink_metadata());
		if !plain.all(|copy| copy.is_ok_and(|copy| copy.is_file())) {
			return Ok(false);
		}
		let bytes = self.bytes_of(&kept).await?;
		Ok(bytes.iter().eq(needed.iter().map(|(_, copy)| &copy.bytes)))
	}

	/// the names in a list of git, where each is ended by a zero byte
	pub(super) fn paths_in(names: &[u8]) -> BTreeSet<PathBuf> {
		let names = names.split(|byte| *byte == 0);
		names.filter(|name| !name.is_empty()).map(Self::path).collect()
	}

	/// whether a file holds rules by which git writes other files: their line ends, their filters and their
	/// encoding
	/// the disk decides which names git opens as `.gitattributes`, and this one has one name for capitals and
	/// small letters, and for the long s and the round one, while a name too many only costs a round
	fn holds_rules(path: &Path) -> bool {
		let name = path.file_name().and_then(OsStr::to_str);
		name.is_some_and(|name| name.to_uppercase() == ".GITATTRIBUTES")
	}

	/// the names of some files in two rounds: first the files of rules, and then all others
	/// a name belongs to one round only, or git would write the rules a second time, over what an editor saved
	/// after the first
	/// where a file and a folder swapped places, the name of the file stands for all that the folder holds too,
	/// and git refuses a name in the folder once it has the file
	fn in_rounds(files: &BTreeSet<PathBuf>) -> [Vec<u8>; 2] {
		let is_named_above = |path: &&PathBuf| {
			let mut above = path.ancestors().skip(1);
			above.any(|above| files.contains(above))
		};
		let files = files.iter().filter(|path| !is_named_above(path)).cloned();
		let (rules, others) = files.partition::<Vec<_>, _>(|path| Self::holds_rules(path));
		[Self::names(&rules), Self::names(&others)]
	}

	/// refuses the next round where something that git tracks, under a name of the round or in a folder of that
	/// name, was written or staged since a look at the files, of which the state says what each one held
	/// a round starts long after that look, when the copies are kept and compared or another round has run, with
	/// no other look in between, and what was written since is in no copy
	/// this look is the last thing before git writes the round, and it holds what the disk says about each named
	/// file against the time that it takes itself, so a file that appears under a name of the round stops it too
	async fn unwritten_since(&self, names: &[u8], seen: &WorkingCopy) -> Result<(), GitError> {
		let WorkingCopy { index, files, copies, .. } = seen;
		let named = Self::paths_in(names);
		// a name stands for all that a folder of that name holds, and the dot for all that the top folder holds,
		// which every path has as the last of what is above it, under no name at all
		let folders = named.iter();
		let folders = folders.map(|name| name.strip_prefix(".").unwrap_or(name));
		let folders = folders.collect::<BTreeSet<_>>();
		let held = copies.iter().filter_map(|copy| {
			let path = Self::path(&copy.path);
			let mut above = path.ancestors();
			let is_named = above.any(|above| folders.contains(above));
			is_named.then_some((path, &copy.bytes))
		});
		let held = held.collect::<BTreeMap<_, _>>();
		// naming the bytes of many files, or of a large one, takes its time, and so does asking where each link
		// leads, and a file that somebody writes or makes after its own turn shows only in what the disk says
		// about it, which is asked before all of that and once more after it
		// a folder is said to have changed whenever something is made in it, and what it holds has its own names
		let is_folder = |path: &&PathBuf| {
			let on_disk = self.folder.join(path).symlink_metadata();
			on_disk.is_ok_and(|on_disk| on_disk.is_dir())
		};
		let watched = held.keys().chain(&named).filter(|path| !is_folder(path));
		let watched = watched.cloned().collect::<BTreeSet<_>>();
		let glanced = self.glances(&watched);
		// git says what else differs from that look and has no copy: a link, or a file that was not there
		// what a submodule holds is in a repository of its own, where a round changes nothing
		let named = Vec::from_iter(named);
		let mut asked = held.keys().cloned().collect::<BTreeSet<_>>();
		let mut run_otherwise = BTreeSet::new();
		for some in named.chunks(Self::PATHS_AT_ONCE) {
			let differing = self.differing_from(&[files], some).await?;
			for file in differing.into_iter().filter(|file| !file.is_submodule()) {
				// git writes a file anew, so one that may be run since that look would lose that with the round,
				// while a name that the disk only leads to in other letters is listed as gone
				if file.ends_as_a_plain_file() && !file.keeps_its_mode() {
					run_otherwise.insert(file.path.clone());
				}
				asked.insert(file.path);
			}
		}
		let now = self.copies(asked.clone()).await?;
		let now = now.iter().map(|copy| (Self::path(&copy.path), &copy.bytes));
		let now = now.collect::<BTreeMap<_, _>>();
		for path in asked {
			let on_disk = self.folder.join(&path).symlink_metadata();
			let as_seen = match (on_disk, held.get(&path)) {
				// what is gone holds nothing that git could write over
				(Err(_), _) => true,
				// a file still holds the bytes of its copy, and may be run or not as before
				(Ok(_), Some(bytes)) => now.get(&path) == Some(bytes) && !run_otherwise.contains(&path),
				// a link has no bytes of its own, and still leads where the tree of that look says
				(Ok(on_disk), None) if on_disk.is_symlink() => self.is_as_git_writes(files, &path).await?,
				// a folder where git keeps a file holds nothing under this name, and nothing that git tracks, so
				// what stands in it is for the look at what is in the way of a round
				(Ok(on_disk), None) if on_disk.is_dir() => true,
				// anything else was not there
				(Ok(_), None) => false,
			};
			if !as_seen {
				return Err(GitError::WrittenMeanwhile(path));
			}
		}
		// what somebody staged since changes no file and is in no saved tree, and a round up to the commit would
		// take it out of the index, so git is asked about it last
		for some in named.chunks(Self::PATHS_AT_ONCE) {
			if let Some(path) = self.staged_otherwise(index, some).await?.pop_first() {
				return Err(GitError::WrittenMeanwhile(path));
			}
		}
		match self.written_since(&watched, &glanced) {
			Some(path) => Err(GitError::WrittenMeanwhile(path.clone())),
			None => Ok(()),
		}
	}

	/// refuses the next round of a discard where something that git doesn't track came to stand in its way since
	/// the files were saved: what stood there then is a file or a link under a written name that the index had
	/// lost track of, which is saved with the rest, the file by its copy and the link in the tree
	async fn unblocked_since(&self, paths: &[PathBuf], upto: Upto, saved: &WorkingCopy) -> Result<(), GitError> {
		let WorkingCopy { files, copies, .. } = saved;
		// what is still to be written is asked anew, which names no submodule, whose folder git leaves alone
		let written = self.written_by(paths, upto).await?;
		let copies = Vec::from_iter(copies.iter().enumerate());
		match self.in_the_way_of(&[files], &copies, &written, &written).await? {
			Some(path) => Err(GitError::UntrackedInTheWay(path)),
			None => Ok(()),
		}
	}

	/// what a discard of some paths names to git, in two rounds
	/// without rules among the files that it writes, the paths go to git as they were asked for, and with them
	/// every file goes by its own name: what the discard writes, and where everything goes also what differs in
	/// the index alone
	async fn rounds_of(
		&self,
		paths: &[PathBuf],
		upto: Upto,
		written: &BTreeSet<PathBuf>,
	) -> Result<[Vec<u8>; 2], GitError> {
		if !written.iter().any(|path| Self::holds_rules(path)) {
			return Ok([Vec::new(), Self::names(paths)]);
		}
		// the files are looked up anew, now that git has written down what each one is like while it saved them
		// before that, a file with another size or time than git remembers is listed as changed, also where a
		// filter hides all that changed in it, and named to git it would be written once the rules are gone
		let mut files = self.written_by(paths, upto).await?;
		if upto == Upto::Commit {
			for some in paths.chunks(Self::PATHS_AT_ONCE) {
				files.extend(self.staged_otherwise("HEAD", some).await?);
			}
		}
		Ok(Self::in_rounds(&files))
	}

	/// the names among some paths under which the index holds something else than a commit or tree
	async fn staged_otherwise(&self, than: &str, paths: &[PathBuf]) -> Result<BTreeSet<PathBuf>, GitError> {
		// my own settings for diffs can leave submodules out, and what is staged for one counts as well
		let options = ["diff", "--cached", "--name-only", "-z", "--no-renames", "--ignore-submodules=none"];
		let staged = Invocation::git(Effect::Reads, &self.folder, &options);
		let staged = staged.operand(than)?.paths(paths);
		let staged = Self::read(&self.runner, staged, Warnings::AreBesideThePoint);
		Ok(Self::paths_in(&staged.await?))
	}

	/// gives some files the content they have in a tree, and touches no other file, because a file that git
	/// only assumes to be unchanged, or whose line ends git would write anew, is in no saved tree
	/// the state is that of the last look at the files, and every round takes that look at the files that git
	/// tracks once more for what it writes, because the copies were compared since, or a round has run
	/// a second round first looks once more at what stands in the way, which goes by the copies of the entry, by
	/// the trees that are known to hold what stands there and by all the files that the undo writes
	/// the look at the files comes after that, as the last thing before git writes, and it also stops for a file
	/// that appears under a name of the round
	pub(super) async fn restore_files(
		&self,
		tree: &str,
		known: &[&str],
		copies: &[(usize, &FileCopy)],
		written: &BTreeSet<PathBuf>,
		left: &BTreeSet<PathBuf>,
		seen: &WorkingCopy,
	) -> Result<(), GitError> {
		let options = [&["restore", "--quiet", "--staged", "--worktree"][..], &Self::NAMES_ON_THE_INPUT].concat();
		let restore = |names: Vec<u8>| {
			let restore = Invocation::git(Effect::Writes, &self.folder, &options);
			restore.option("--source", tree).input(names)
		};
		// git goes by the rules in the index where none are on disk, so every round is staged as well, in an index
		// of the app's own, and rules that went in one round don't shape what the next one writes
		let own = self.with_own_index()?;
		let mut follows = false;
		for names in Self::in_rounds(left) {
			if names.is_empty() {
				continue;
			}
			let named = Self::paths_in(&names);
			// somebody can have written a file since those looks, so the undo stops here, with the rules back
			// where their round has run, and can be tried again
			// what stands in the way is looked at first, which takes its time, and said last, after a save
			let in_the_way = match follows {
				true => self.in_the_way_of(known, copies, written, &named).await?,
				false => None,
			};
			self.unwritten_since(&names, seen).await?;
			if let Some(path) = in_the_way {
				return Err(GitError::UntrackedInTheWay(path));
			}
			follows = true;
			let refused = own.repository.succeed(restore(names)).await.err();
			// git compares content from here on, and a file that it just wrote can be one that the settings of
			// the repository read in
			self.check_programs().await?;
			let Some(refusal) = refused else {
				continue;
			};
			// a hook that runs after the files are written can fail, and then they are written all the same
			// only then does the next round start: where the rules could not be written, git would write every
			// other file under the rules that are there, and a later try would take what it wrote for given
			let files = self.working_copy().await?.files;
			// a file that the index doesn't know yet is in no tree of the working copy, and is looked at by itself
			// a name of the round stands for all that a folder of that name holds
			let differing = Self::paths_in(&self.differing_in(&files, tree, &[]).await?);
			let of_the_round = differing.intersection(left).filter(|path| {
				let mut above = path.ancestors();
				above.any(|above| named.contains(above))
			});
			for path in of_the_round {
				if !matches!(self.is_as_git_writes(tree, path).await, Ok(true)) {
					return Err(refusal);
				}
			}
		}
		Ok(())
	}

	/// whether a file holds exactly what git writes for it from a tree, with the line ends and the filters of the
	/// repository, where a link holds the place that it leads to
	pub(super) async fn is_as_git_writes(&self, tree: &str, path: &Path) -> Result<bool, GitError> {
		// a folder that came back where the index still has a file is a change of that file to git, and it is
		// as git writes it where the tree has a folder, while what it holds is asked about under its own names
		if self.folder.join(path).symlink_metadata().is_ok_and(|metadata| metadata.is_dir()) {
			let folders = ["ls-tree", "-d", "-z", "--name-only"];
			let folders = Invocation::git(Effect::Reads, &self.folder, &folders);
			let folders = folders.operand(tree)?.paths([path]);
			let folders = Self::read(&self.runner, folders, Warnings::SpoilTheAnswer).await?;
			return Ok(!folders.is_empty());
		}
		let mut kept = OsString::from(format!("{tree}:"));
		kept.push(path);
		let by_git = Invocation::git(Effect::Reads, &self.folder, &["cat-file", "--filters"]);
		let by_git = self.runner.run(by_git.as_spelled().operand(kept)?).await;
		let by_git = by_git.map_err(GitError::Run)?;
		let file = self.folder.join(path);
		let content = match file.read_link() {
			Ok(leads_to) => leads_to.into_os_string().into_encoded_bytes(),
			Err(_) => Self::content_of(&file).await?,
		};
		Ok(by_git.succeeded() && content == by_git.output)
	}

	/// gives the files that git wrote over without a word their bytes back
	/// a file is only written over as the action left it or as git writes it from the tree that the undo goes to,
	/// because anything else was written since, which is nothing to refuse for in a file that the action left alone
	pub(super) async fn give_back(&self, entry: &Entry, after: &State, tree: &str) -> Result<(), GitError> {
		let mut wanted = Vec::new();
		let copies = entry.before.copies();
		let paths = copies.iter().map(|copy| Self::path(&copy.path));
		let paths = paths.collect::<Vec<_>>();
		// what stands at each name is judged below, which takes its time, and written over only while it is
		// still what stands there
		let seen = self.glances(&paths);
		let now = self.copies(paths.into_iter().collect()).await?;
		for ((number, copy), seen) in copies.iter().enumerate().zip(seen) {
			let path = Self::path(&copy.path);
			if let Ok(on_disk) = self.folder.join(&path).symlink_metadata() {
				// nothing is written over a folder or a link, whoever made it, and neither has a copy
				let now = now.iter().find(|now| now.path == copy.path);
				let is_nobodys = match now {
					Some(now) => after.copies().contains(now) || self.is_from_git(tree, &path, &now.bytes).await?,
					None => false,
				};
				if now == Some(copy) || !is_nobodys && after.copies().contains(copy) {
					continue;
				}
				if !is_nobodys {
					// only a file that git tracks can be committed or discarded
					let is_tracked = on_disk.is_file() && self.tracked().await?.contains(&path);
					return Err(if is_tracked { GitError::ChangedInTheWay(path) } else { GitError::UntrackedInTheWay(path) });
				}
			}
			wanted.push((self.journal().copy(entry.id, number), path, copy.mode, seen));
		}
		for (kept, path, mode, seen) in wanted {
			let content = Self::content_of(&kept).await?;
			Self::replace(&self.folder, &path, content, mode, seen).await?;
		}
		Ok(())
	}

	/// what git keeps of a file in a tree
	pub(super) async fn blob_in(&self, tree: &str, path: &Path) -> Result<Option<String>, GitError> {
		let mut kept_as = OsString::from(format!("{tree}:"));
		kept_as.push(path);
		let options = ["rev-parse", "--verify", "--quiet"];
		let kept = Invocation::git(Effect::Reads, &self.folder, &options);
		let kept = self.optional(kept.as_spelled().operand(kept_as)?).await?;
		Ok(kept.and_then(|kept| Field::hash(&kept)))
	}

	/// whether a file, given with the hash of its bytes, holds what git wrote for it from a tree
	/// git writes a file as it keeps it where the rule for the file is written after it, as a new `.gitattributes`
	/// that comes back from a stash, or is in no index, and what the tree holds is nobody's work
	pub(super) async fn is_from_git(&self, tree: &str, path: &Path, bytes: &str) -> Result<bool, GitError> {
		let Some(blob) = self.blob_in(tree, path).await? else {
			return Ok(false);
		};
		if blob == bytes {
			return Ok(true);
		}
		// an action goes by the rules that are staged, and its undo by those of the tree that it goes back to, before
		// what was staged is staged again
		let mut rules = vec![String::from(tree)];
		rules.extend(self.index_tree().await?);
		self.is_written_by_git(tree, path, &blob, &rules).await
	}

	/// gives every file that an undo wrote the bytes it had on disk, where git made other bytes of what it kept, and
	/// what it was allowed to do, of which git keeps no more than whether it can be run
	/// only these files are read, each with its place in the list of copies of the entry
	pub(super) async fn restore_copies(
		&self,
		id: u64,
		tree: &str,
		wanted: &[(usize, &FileCopy)],
	) -> Result<(), GitError> {
		// a link and a name without a file have no bytes of their own
		// what the disk says about each file comes before its bytes are named, which takes its time
		let files = wanted.iter().map(|(number, copy)| {
			let path = Self::path(&copy.path);
			let file = self.folder.join(&path);
			let seen = Glance::at(&file);
			let is_file = file.symlink_metadata().is_ok_and(|file| file.is_file());
			is_file.then_some((*number, *copy, path, seen))
		});
		let files = files.flatten().collect::<Vec<_>>();
		let paths = files.iter().map(|(_, _, path, _)| path.clone());
		let now = self.bytes_of(&paths.collect::<Vec<_>>()).await?;
		for ((number, copy, path, seen), now) in files.into_iter().zip(now) {
			let file = self.folder.join(&path);
			// a file that has its bytes back needs no more than its mode, which for a file that only i may read is
			// all that keeps others out
			if now == copy.bytes {
				if let (Some(mode), Ok(on_disk)) = (copy.mode, file.symlink_metadata())
					&& on_disk.permissions().mode() & 0o7777 != mode
				{
					// the same file under another name, anywhere on this disk, would be allowed the same
					if on_disk.nlink() > 1 {
						return Err(GitError::HardLinked);
					}
					let changed = fs::set_permissions(file, Permissions::from_mode(mode)).await;
					changed.map_err(GitError::unwritable)?;
				}
				continue;
			}
			// a file that holds anything but what git writes was written since, and is somebody's work
			if self.is_from_git(tree, &path, &now).await? {
				let content = Self::content_of(&self.journal().copy(id, number)).await?;
				match Self::replace(&self.folder, &path, content, copy.mode, seen).await {
					// and so is a file that was written while the others got their bytes, which stops nothing
					Err(GitError::WrittenMeanwhile(_)) => {}
					written => written?,
				}
			}
		}
		Ok(())
	}

	/// the options that make git read file names from its input, each ended by a zero byte
	pub(super) const NAMES_ON_THE_INPUT: [&'static str; 2] = ["--pathspec-from-file=-", "--pathspec-file-nul"];

	pub(super) fn names<'path>(paths: impl IntoIterator<Item = &'path PathBuf>) -> Vec<u8> {
		paths.into_iter().flat_map(|path| [path.as_os_str().as_bytes(), b"\0"].concat()).collect()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Glance, Upto},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, GitError, MergeCommit, Repository, Side, Unreadable},
			sandbox::{Random, Sandbox},
			vcs::LineKind,
		},
		std::{
			ffi::OsString,
			fs::{self, File},
			io::Read,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::{Duration, SystemTime},
		},
	};

	impl Sandbox {
		/// a repository with one commit, where one file has a staged change and another change on top, a second
		/// file has a change that is not staged, and a third is as committed
		fn with_changes(&self, name: &str) -> PathBuf {
			let files: [(&str, &[u8]); 3] =
				[("both", b"one\ntwo\nthree\n"), ("unstaged", b"one\ntwo\nthree\n"), ("clean", b"1\n")];
			let folder = self.committed(name, &files);
			fs::write(folder.join("both"), b"one\nTWO staged\nthree\n").expect("the file is written");
			self.git(&folder, &["add", "both"]);
			fs::write(folder.join("both"), b"one\nTWO staged\nthree\nfour on top\n").expect("the file is written");
			fs::write(folder.join("unstaged"), b"ONE\ntwo\nTHREE\n").expect("the file is written");
			folder
		}

		pub(crate) fn discard(paths: &[&str], upto: Upto) -> Action {
			Action::Discard(paths.iter().map(PathBuf::from).collect(), upto)
		}

		pub(crate) fn read(folder: &Path, file: &str) -> String {
			String::from_utf8_lossy(&fs::read(folder.join(file)).expect("readable")).into_owned()
		}
	}

	#[test]
	fn discard_test_file_goes_back_to_the_commit_or_to_what_is_staged_and_undo_brings_everything_back() {
		for upto in [Upto::Commit, Upto::Index] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_changes("discard");
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], upto));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{upto:?}: {discarded:?}");
			let (staged, on_disk) = match upto {
				Upto::Commit => ("one\ntwo\nthree\n", "one\ntwo\nthree\n"),
				Upto::Index => ("one\nTWO staged\nthree\n", "one\nTWO staged\nthree\n"),
			};
			assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "both")), staged, "{upto:?}");
			assert_eq!(Sandbox::read(&folder, "both"), on_disk, "{upto:?}");
			// what i didn't name stays
			assert_eq!(Sandbox::read(&folder, "unstaged"), "ONE\ntwo\nTHREE\n", "{upto:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in both"))), "{upto:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
	}

	#[test]
	fn discard_test_every_kind_of_change_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 6] = [
			("deleted", b"1\n"),
			("tool", b"#!/bin/sh\n"),
			("binary", b"\x00\x01\x02\xff"),
			("dos", b"one\r\ntwo\r\n"),
			("old name", b"long enough\nfor git to see\nthat it is the same file\n"),
			("replaced", b"a file\n"),
		];
		let folder = sandbox.committed("kinds", &files);
		symlink("deleted", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "link"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a link"]);
		// one change of every kind: gone, another mode, other bytes, other line ends, a new name, a new target,
		// a file that became a link, and a new file that is staged
		fs::remove_file(folder.join("deleted")).expect("removed");
		Sandbox::make_executable(&folder.join("tool"));
		fs::write(folder.join("binary"), b"\xff\x00other").expect("written");
		fs::write(folder.join("dos"), b"one\r\nTWO\r\nno end").expect("written");
		sandbox.git(&folder, &["mv", "old name", "new name"]);
		fs::remove_file(folder.join("link")).expect("removed");
		symlink("tool", folder.join("link")).expect("a link");
		fs::remove_file(folder.join("replaced")).expect("removed");
		symlink("tool", folder.join("replaced")).expect("a link");
		fs::write(folder.join("staged new"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "staged new"]);
		let start = sandbox.snapshot(&folder);
		let clean = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		let all = ["deleted", "tool", "binary", "dos", "old name", "new name", "link", "replaced", "staged new"];
		// one by one, and all at once
		for paths in [&all[..], &["."]] {
			for path in paths.chunks(if paths.len() == 1 { 1 } else { 3 }) {
				let discarded = sandbox.apply(&folder, Sandbox::discard(path, Upto::Commit));
				assert!(matches!(discarded, Ok(Done::Discarded(_))), "{path:?}: {discarded:?}");
			}
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{paths:?}");
			assert_eq!(sandbox.text(&folder, &["write-tree"]), clean, "{paths:?}");
			assert!(!folder.join("staged new").exists(), "{paths:?}");
			while matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))) {}
			assert_eq!(sandbox.snapshot(&folder), start, "{paths:?}");
		}
	}

	#[test]
	fn discard_test_names_that_git_could_read_as_something_else_discard_only_that_file() {
		let sandbox = Sandbox::new();
		let names = [
			"-dash",
			"with space",
			"line\nfeed",
			"caf\u{e9} \u{1f600}",
			"*",
			":(top)both",
			"--staged",
			"deep/er/file",
			"HEAD",
		];
		let folder = sandbox.repository("names");
		fs::create_dir_all(folder.join("deep/er")).expect("folders");
		for name in names.iter().chain(&["both"]) {
			fs::write(folder.join(name), b"committed\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		for name in names.iter().chain(&["both"]) {
			fs::write(folder.join(name), b"changed\n").expect("written");
		}
		for name in names {
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&[name], Upto::Commit));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{name:?}: {discarded:?}");
			assert_eq!(Sandbox::read(&folder, name), "committed\n", "{name:?}");
			let others = names.iter().chain(&["both"]).filter(|other| **other != name);
			for other in others {
				assert_eq!(Sandbox::read(&folder, other), "changed\n", "{name:?} took {other:?} along");
			}
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))), "{name:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name:?}");
		}
	}

	#[test]
	fn discard_test_what_git_does_not_track_or_can_not_save_is_refused_and_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("refused");
		fs::write(folder.join("untracked"), b"nowhere else\n").expect("written");
		Sandbox::ignoring(&folder, "ignored\n");
		fs::write(folder.join("ignored"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		for paths in [
			&["untracked"][..],
			&["ignored"],
			&["nothing of that name"],
			&["both", "untracked"],
			&[".."],
			&["/etc/hosts"],
			&[],
		] {
			for upto in [Upto::Commit, Upto::Index] {
				let refused = sandbox.apply(&folder, Sandbox::discard(paths, upto));
				// no file at all is nothing to do, and everything else is git's refusal
				match paths {
					[] => assert_eq!(refused, Ok(Done::Quietly)),
					_ => assert!(matches!(refused, Err(GitError::Refused(_))), "{paths:?}: {refused:?}"),
				}
				assert_eq!(sandbox.snapshot(&folder), start, "{paths:?} {upto:?}");
			}
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// before the first commit there is nothing to go back to, and nothing to save the files in
		let unborn = sandbox.repository("no commit");
		fs::write(unborn.join("file"), b"staged\n").expect("written");
		sandbox.git(&unborn, &["add", "file"]);
		fs::write(unborn.join("file"), b"changed again\n").expect("written");
		let start = sandbox.snapshot(&unborn);
		for upto in [Upto::Commit, Upto::Index] {
			let refused = sandbox.apply(&unborn, Sandbox::discard(&["file"], upto));
			assert_eq!(refused, Err(GitError::NothingToSaveIn), "{upto:?}");
			assert_eq!(sandbox.snapshot(&unborn), start, "{upto:?}");
		}
	}

	#[test]
	fn discard_test_untracked_files_that_stand_where_git_would_write_are_not_destroyed() {
		for upto in [Upto::Commit, Upto::Index] {
			for ignored in [false, true] {
				let sandbox = Sandbox::new();
				let folder = sandbox.with_changes("in the way");
				fs::create_dir(folder.join("folder")).expect("a folder");
				sandbox.commit(&folder, "folder/inside", "1\n");
				fs::write(folder.join("both"), b"changed again\n").expect("written");
				// a folder with a file of mine where a file of the repository was, and a file of mine where a
				// folder of the repository was
				fs::remove_file(folder.join("clean")).expect("removed");
				fs::create_dir(folder.join("clean")).expect("a folder");
				fs::write(folder.join("clean/mine"), b"nowhere else\n").expect("written");
				fs::remove_dir_all(folder.join("folder")).expect("removed");
				fs::write(folder.join("folder"), b"nowhere else\n").expect("written");
				if ignored {
					Sandbox::ignoring(&folder, "mine\nfolder\n");
				}
				let start = sandbox.snapshot(&folder);
				let cases = [
					(&["clean"][..], "clean/mine"),
					(&["folder/inside"], "folder"),
					(&["."], "clean/mine"),
					(&["both", "clean"], "clean/mine"),
				];
				for (paths, in_the_way) in cases {
					let refused = sandbox.apply(&folder, Sandbox::discard(paths, upto));
					assert_eq!(
						refused,
						Err(GitError::UntrackedInTheWay(PathBuf::from(in_the_way))),
						"{upto:?} {ignored} {paths:?}"
					);
					assert_eq!(sandbox.snapshot(&folder), start, "{upto:?} {ignored} {paths:?}");
				}
				assert_eq!(sandbox.undoable(&folder), Ok(None));
			}
		}
	}

	#[test]
	fn discard_test_file_that_left_the_index_and_is_still_on_disk_goes_back_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("left the index");
		// the index has lost track of the file, and the file holds a change
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "unstaged"]);
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["unstaged"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "unstaged"), "one\ntwo\nthree\n");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_link_that_stands_where_a_file_left_the_index_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("link where a file left the index");
		// the index has lost track of the file, and a link that git knows nothing of stands under its name, which
		// has no bytes that a copy could hold, so it must be in the tree that git saves of the files
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "unstaged"]);
		fs::remove_file(folder.join("unstaged")).expect("removed");
		symlink("nowhere else", folder.join("unstaged")).expect("a link");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["unstaged"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "unstaged"), "one\ntwo\nthree\n");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Discard changes in unstaged")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_undo_writes_no_file_that_was_not_discarded() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("neighbors");
		// git would write the second file with other line ends than it has, if it wrote it at all
		fs::write(folder.join("discarded"), b"one\n").expect("written");
		fs::write(folder.join("mixed"), b"two\r\nthree\n").expect("written");
		fs::write(folder.join("config"), b"committed\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		fs::write(folder.join(".gitattributes"), b"* text=auto eol=lf\n").expect("written");
		sandbox.git(&folder, &["add", ".gitattributes"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=line ends"]);
		// and git was told to take the third for unchanged, which holds settings of mine since
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "config"]);
		fs::write(folder.join("config"), b"nowhere else\n").expect("written");
		fs::write(folder.join("discarded"), b"ONE\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert!(matches!(sandbox.apply(&folder, Sandbox::discard(&["discarded"], Upto::Commit)), Ok(Done::Discarded(_))));
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Discard changes in discarded")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_file_that_git_takes_for_unchanged_or_a_submodule_is_not_touched() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.with_changes("not saved");
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=a submodule"]);
		sandbox.commit(&folder.join("inner"), "file", "work in the submodule\n");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "clean"]);
		fs::write(folder.join("clean"), b"nowhere else\n").expect("written");
		fs::write(folder.join("unstaged"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let inner = sandbox.text(&folder.join("inner"), &["rev-parse", "HEAD"]);
		for upto in [Upto::Commit, Upto::Index] {
			for paths in [&["clean"][..], &["."], &["unstaged", "clean"]] {
				let refused = sandbox.apply(&folder, Sandbox::discard(paths, upto));
				assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("clean"))), "{upto:?} {paths:?}");
			}
			let refused = sandbox.apply(&folder, Sandbox::discard(&["inner"], upto));
			assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("inner"))), "{upto:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
		// other files go, and the submodule that nobody named stays where it is
		sandbox.git(&folder, &["update-index", "--no-assume-unchanged", "clean"]);
		assert!(matches!(sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)), Ok(Done::Discarded(_))));
		assert_eq!(sandbox.text(&folder.join("inner"), &["rev-parse", "HEAD"]), inner);
		// as the last commit has it, which took the earlier change along
		assert_eq!(Sandbox::read(&folder, "unstaged"), "ONE\ntwo\nTHREE\n");
	}

	#[test]
	fn discard_test_file_that_git_was_told_to_skip_is_not_overwritten_but_a_missing_one_blocks_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("skipped");
		// git no longer looks at the file, which then gets content that is nowhere else
		sandbox.git(&folder, &["update-index", "--skip-worktree", "both"]);
		fs::write(folder.join("both"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		for upto in [Upto::Commit, Upto::Index] {
			for paths in [&["both"][..], &["."], &["unstaged", "both"]] {
				let refused = sandbox.apply(&folder, Sandbox::discard(paths, upto));
				assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("both"))), "{upto:?} {paths:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{upto:?} {paths:?}");
			}
		}
		// a file that is skipped and not on disk is how a checkout of a part of a repository looks
		sandbox.git(&folder, &["update-index", "--no-skip-worktree", "both"]);
		sandbox.git(&folder, &["update-index", "--skip-worktree", "clean"]);
		fs::remove_file(folder.join("clean")).expect("removed");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "unstaged"), "one\ntwo\nthree\n");
		assert!(!folder.join("clean").exists());
	}

	#[test]
	fn put_working_copy_back_test_file_that_git_stopped_looking_at_since_is_not_overwritten() {
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			for upto in [Upto::Index, Upto::Commit] {
				let sandbox = Sandbox::new();
				let folder = sandbox.with_changes("marked since");
				let start = sandbox.snapshot(&folder);
				// two files are discarded, and one of them is then hidden from git and edited
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["both", "unstaged"], upto));
				assert!(matches!(discarded, Ok(Done::Discarded(_))), "{mark} {upto:?}: {discarded:?}");
				let left = Sandbox::read(&folder, "unstaged");
				let hide = Invocation::git(Effect::Writes, &folder, &["update-index", mark, "unstaged"]);
				assert!(sandbox.run(hide).succeeded());
				fs::write(folder.join("unstaged"), b"nowhere else\n").expect("written");
				let hidden = sandbox.snapshot(&folder);
				// nothing moves, not even the file that could go back
				let refused = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("unstaged"))), "{mark} {upto:?}");
				assert_eq!(sandbox.snapshot(&folder), hidden, "{mark} {upto:?}");
				// and once the file is as the discard left it and git looks at it again, the undo still works
				fs::write(folder.join("unstaged"), left).expect("written");
				let show = if mark == "--skip-worktree" { "--no-skip-worktree" } else { "--no-assume-unchanged" };
				let show = Invocation::git(Effect::Writes, &folder, &["update-index", show, "unstaged"]);
				assert!(sandbox.run(show).succeeded());
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in 2 files"))), "{mark} {upto:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{mark} {upto:?}");
			}
		}
	}

	#[test]
	fn discard_test_file_that_is_only_announced_to_git_is_said_in_plain_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("announced");
		fs::write(folder.join("announced"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "--intent-to-add", "announced"]);
		let start = sandbox.snapshot(&folder);
		for paths in [&["both"][..], &["announced"], &["."]] {
			let refused = sandbox.apply(&folder, Sandbox::discard(paths, Upto::Commit));
			assert_eq!(refused, Err(GitError::NothingToSaveIn), "{paths:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{paths:?}");
		}
	}

	#[test]
	fn discard_test_more_files_than_fit_on_a_command_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("many");
		// together the names are longer than what a mac hands to a program as its words
		let names = (0..6000).map(|number| format!("{number:0200}")).collect::<Vec<_>>();
		for name in &names {
			fs::write(folder.join(name), b"committed\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		for name in &names {
			fs::write(folder.join(name), b"changed\n").expect("written");
		}
		let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
		let discarded = sandbox.apply(&folder, Sandbox::discard(&paths, Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(Sandbox::read(&folder, &names[5999]), "changed\n");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]).lines().count(), 6000);
	}

	#[test]
	fn discard_lines_test_lines_of_a_file_that_is_gone_can_not_go_one_by_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gone", &[("tool", b"one\ntwo\n")]);
		fs::remove_file(folder.join("tool")).expect("removed");
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "tool");
		let picked = diff.lines(&[(LineKind::Removed, b"one")]);
		assert_eq!(sandbox.apply(&folder, Action::DiscardLines(diff, picked)), Err(GitError::OnlyAsAWhole));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn overwrite_test_link_is_not_followed_and_file_that_is_gone_is_not_made() {
		let sandbox = Sandbox::new();
		let target = sandbox.root().join("target");
		fs::write(&target, b"outside\n").expect("written");
		let link = sandbox.root().join("link");
		symlink(&target, &link).expect("a link");
		let written = smol::block_on(Repository::overwrite(link, b"through the link".to_vec()));
		assert!(matches!(written, Err(GitError::FileUnwritable(_))), "{written:?}");
		assert_eq!(fs::read(&target).expect("readable"), b"outside\n");
		let gone = sandbox.root().join("gone");
		let written = smol::block_on(Repository::overwrite(gone.clone(), b"new".to_vec()));
		assert!(matches!(written, Err(GitError::FileUnwritable(_))), "{written:?}");
		assert!(!gone.exists());
		// a file that is there gets the content and keeps what it may do
		Sandbox::make_executable(&target);
		assert_eq!(smol::block_on(Repository::overwrite(target.clone(), b"new\n".to_vec())), Ok(()));
		assert_eq!(fs::read(&target).expect("readable"), b"new\n");
		assert_eq!(fs::metadata(&target).expect("there").permissions().mode() & 0o777, 0o755);
	}

	#[test]
	fn overwrite_test_link_in_the_place_of_a_folder_is_not_followed() {
		let sandbox = Sandbox::new();
		let outside = sandbox.root().join("outside");
		fs::create_dir(&outside).expect("a folder");
		fs::write(outside.join("file"), b"outside\n").expect("written");
		let folder = sandbox.root().join("folder");
		symlink(&outside, &folder).expect("a link");
		let written = smol::block_on(Repository::overwrite(folder.join("file"), b"through the link".to_vec()));
		assert!(matches!(written, Err(GitError::FileUnwritable(_))), "{written:?}");
		assert_eq!(fs::read(outside.join("file")).expect("readable"), b"outside\n");
	}

	#[test]
	fn discard_test_undo_overwrites_nothing_that_changed_since() {
		for what in ["the same file edited again", "something staged", "a commit"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_changes("changed since");
			assert!(matches!(sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit)), Ok(Done::Discarded(_))));
			match what {
				"the same file edited again" => fs::write(folder.join("both"), b"new work\n").expect("written"),
				"something staged" => {
					fs::write(folder.join("clean"), b"new work\n").expect("written");
					sandbox.git(&folder, &["add", "clean"]);
				}
				_ => sandbox.commit(&folder, "clean", "new work\n"),
			}
			let start = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::UndoStale(_))), "{what}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{what}");
		}
	}

	#[test]
	fn discard_test_work_on_another_file_since_stays_and_does_not_stop_the_undo() {
		for (upto, since) in
			[(Upto::Commit, "saved"), (Upto::Index, "saved"), (Upto::Commit, "gone"), (Upto::Index, "made")]
		{
			let sandbox = Sandbox::new();
			let folder = sandbox.with_changes("another file since");
			let mut start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], upto));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			let name = if since == "made" { "made since" } else { "clean" };
			match since {
				"gone" => fs::remove_file(folder.join(name)).expect("removed"),
				_ => fs::write(folder.join(name), b"new work\n").expect("written"),
			}
			let now = sandbox.snapshot(&folder).files.remove(Path::new(name));
			start.files.remove(Path::new(name));
			start.files.extend(now.map(|now| (PathBuf::from(name), now)));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{since}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?} {since}");
		}
	}

	#[test]
	fn discard_test_what_was_discarded_comes_back_after_git_has_cleaned_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("cleaned up");
		let start = sandbox.snapshot(&folder);
		assert!(matches!(sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)), Ok(Done::Discarded(_))));
		// the content is in no commit and in no file now, and git removes what nothing holds
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_undo_does_not_overwrite_an_ignored_file_where_a_discarded_file_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("ignored since");
		fs::write(folder.join("staged new"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "staged new"]);
		assert!(matches!(sandbox.apply(&folder, Sandbox::discard(&["staged new"], Upto::Commit)), Ok(Done::Discarded(_))));
		assert!(!folder.join("staged new").exists());
		Sandbox::ignoring(&folder, "staged new\n");
		fs::write(folder.join("staged new"), b"nowhere else\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "staged new"), "nowhere else\n", "{undone:?}");
		assert_eq!(undone, Err(GitError::IgnoredInTheWay(PathBuf::from("staged new"))));
	}

	#[test]
	fn discard_test_index_with_a_conflict_is_left_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("conflict");
		sandbox.commit(&folder, "file", "mine\n");
		assert!(
			sandbox.apply(&folder, Action::Merge(OsString::from("refs/heads/other"), MergeCommit::WhenNeeded)).is_err()
		);
		let start = sandbox.snapshot(&folder);
		for upto in [Upto::Commit, Upto::Index] {
			let refused = sandbox.apply(&folder, Sandbox::discard(&["file"], upto));
			assert_eq!(refused, Err(GitError::NothingToSaveIn), "{upto:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
	}

	#[test]
	fn discard_lines_test_only_the_picked_lines_go_and_undo_brings_them_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("lines");
		Sandbox::make_executable(&folder.join("unstaged"));
		let start = sandbox.snapshot(&folder);
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "unstaged");
		// the change of the first line goes, the change of the third stays
		let picked = diff.lines(&[(LineKind::Removed, b"one"), (LineKind::Added, b"ONE")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "unstaged"), "one\ntwo\nTHREE\n");
		assert_eq!(sandbox.staged(&folder, "unstaged"), b"one\ntwo\nthree\n");
		// the file is still the program it was made
		assert!(sandbox.snapshot(&folder).files[Path::new("unstaged")].ends_with(b"755"));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard lines in unstaged"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// lines on top of what is staged go without touching what is staged
		let diff = Sandbox::shown(&repository, Side::Unstaged, "both");
		let picked = diff.changes();
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "both"), "one\nTWO staged\nthree\n");
		assert_eq!(sandbox.staged(&folder, "both"), b"one\nTWO staged\nthree\n");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_discard_that_was_cut_off_says_where_the_exact_copies_are() {
		// a git that never answers anymore once the file is not as i left it, which is when the app is killed
		let dies = "[ -e ../mine ] && ! cmp -s page.txt ../mine && : > ../dead && exec sleep 20\nexec git \"$@\"";
		// git gives back other line ends than the file had, and the lines of the second file are cut off halfway
		for (mine, by_line) in [(&b"1\r\n2\r\n"[..], false), (b"1\n2\n3\n", true)] {
			let sandbox = Sandbox::with_program(dies);
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"*.txt text=auto\n"), ("page.txt", b"1\n")];
			let folder = sandbox.committed("cut off", &files);
			let page = folder.join("page.txt");
			fs::write(&page, mine).expect("written");
			let (action, title) = if by_line {
				let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "page.txt");
				let picked = diff.lines(&[(LineKind::Added, b"2")]);
				let discard = Action::DiscardLines(diff, picked);
				(discard, "Discard lines in page.txt")
			} else {
				let discard = Sandbox::discard(&["page.txt"], Upto::Commit);
				(discard, "Discard changes in page.txt")
			};
			let armed = sandbox.root().join("mine");
			fs::write(&armed, mine).expect("written");
			sandbox.cut_off(&folder, action);
			fs::remove_file(&armed).expect("removed");
			if by_line {
				// the file is emptied before it gets its new content, and the app can be gone in between
				fs::write(&page, b"").expect("written");
			}
			let id = sandbox.open(&folder).undoable().entries[0];
			let copies = folder.join(format!(".git/gooey/undo/{id:020}.copies"));
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::CopiesKept {
					refusal: Box::new(GitError::UndoInterrupted(String::from(title))),
					files: vec![PathBuf::from("page.txt")],
					copies: vec![PathBuf::from("0")],
					folder: copies.clone(),
				})
			);
			assert_eq!(fs::read(copies.join("0")).expect("a copy"), mine, "{title}");
		}
	}

	#[test]
	fn copies_kept_test_every_file_that_a_cut_off_discard_wrote_is_named_with_its_own_copy() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore\\ *) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let names = ["a", "b", "c"];
		let folder = sandbox.committed("several", &names.map(|name| (name, &b"1\n"[..])));
		for name in names {
			fs::write(folder.join(name), format!("mine in {name}\n")).expect("written");
		}
		sandbox.cut_off(&folder, Sandbox::discard(&names, Upto::Commit));
		// this one holds what it held, so the ones that are left don't begin with the first copy
		fs::write(folder.join("a"), b"mine in a\n").expect("written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		let Err(GitError::CopiesKept { files, copies, folder: kept, .. }) = &refused else { panic!("{refused:?}") };
		assert_eq!(files[..], ["b", "c"].map(PathBuf::from));
		let held = copies.iter().map(|copy| fs::read(kept.join(copy)).ok());
		let mine = ["mine in b\n", "mine in c\n"].map(|mine| Some(mine.into()));
		assert_eq!(held.collect::<Vec<_>>(), mine);
		let said = refused.expect_err("not undone").to_string();
		let places = "as \u{201c}1\u{201d} and \u{201c}2\u{201d}, in that order.";
		assert!(said.contains(places), "{said}");
	}

	#[test]
	fn undo_test_discard_that_was_cut_off_before_git_wrote_is_no_action_to_undo() {
		let sandbox =
			Sandbox::with_program("case \"$*\" in restore\\ *) : > ../dead; exec sleep 20;; esac\nexec git \"$@\"");
		let folder = sandbox.with_changes("cut off early");
		let start = sandbox.snapshot(&folder);
		sandbox.cut_off(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert_eq!(sandbox.open(&folder).undoable().entries.len(), 1);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::never_happened("Discard changes in both")));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_lines_test_file_that_changed_since_the_diff_was_shown_is_left_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("changed since");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "unstaged");
		let picked = diff.lines(&[(LineKind::Removed, b"one"), (LineKind::Added, b"ONE")]);
		fs::write(folder.join("unstaged"), b"ONE\ntwo\nTHREE\nwritten since\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(refused, Err(GitError::ChangedSince));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn discard_lines_test_line_ends_and_the_missing_last_line_feed_stay_as_the_file_has_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("line ends");
		// git keeps this file with plain line feeds and writes it with the line ends of windows
		fs::write(folder.join(".gitattributes"), b"dos text eol=crlf\n").expect("written");
		fs::write(folder.join("dos"), b"one\r\ntwo\r\nthree\r\n").expect("written");
		fs::write(folder.join("no end"), b"one\ntwo\nthree").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		fs::write(folder.join("dos"), b"ONE\r\ntwo\r\nTHREE\r\n").expect("written");
		fs::write(folder.join("no end"), b"ONE\ntwo\nthree").expect("written");
		let start = sandbox.snapshot(&folder);
		let repository = sandbox.open(&folder);
		for (file, expected) in [("dos", &b"one\r\ntwo\r\nTHREE\r\n"[..]), ("no end", b"one\ntwo\nthree")] {
			let diff = Sandbox::shown(&repository, Side::Unstaged, file);
			let picked = diff.lines(&[(LineKind::Removed, b"one"), (LineKind::Added, b"ONE")]);
			let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{file}: {discarded:?}");
			assert_eq!(fs::read(folder.join(file)).expect("readable"), expected, "{file}");
		}
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_lines_test_links_new_files_and_staged_diffs_have_no_lines_to_discard() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("no lines");
		symlink("clean", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "link"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a link"]);
		fs::remove_file(folder.join("link")).expect("removed");
		symlink("both", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "both"]);
		let start = sandbox.snapshot(&folder);
		let repository = sandbox.open(&folder);
		let link = Sandbox::shown(&repository, Side::Unstaged, "link");
		let half = link.lines(&[(LineKind::Added, b"both")]);
		assert_eq!(sandbox.apply(&folder, Action::DiscardLines(link, half)), Err(GitError::OnlyAsAWhole));
		// what is staged is unstaged, not discarded
		let staged = Sandbox::shown(&repository, Side::Staged, "both");
		let picked = staged.changes();
		let refused = sandbox.apply(&folder, Action::DiscardLines(staged, picked));
		assert_eq!(refused, Err(GitError::ChangedSince));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	impl Sandbox {
		/// my own config, which counts for every repository
		pub(crate) fn with_my_config(&self, config: &str) {
			fs::write(self.root().join("home/.gitconfig"), config).expect("the config is written");
		}

		/// my own filters: one that keeps the output of a run out of the repository, as people do for notebooks,
		/// and one that keeps the first line of a file to itself, and does so again with what it made
		const WITHOUT_OUTPUT: &'static str =
			"[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n[filter \"headless\"]\n\tclean = sed 1d\n";

		/// a repository with a file whose name holds an accent written as two signs, as other systems write it
		/// git on a mac turns such a name on its command line into one with a single sign
		fn with_accent_in_two_signs(&self) -> (PathBuf, &'static str) {
			let name = "cafe\u{301}";
			let folder = self.repository("accent");
			self.git(&folder, &["config", "core.precomposeUnicode", "false"]);
			self.commit(&folder, name, "committed\n");
			self.git(&folder, &["config", "core.precomposeUnicode", "true"]);
			assert_eq!(
				self.text(&folder, &["ls-files", "-z"]),
				format!("{name}\0"),
				"the test needs the two signs in the index"
			);
			(folder, name)
		}
	}

	#[test]
	fn discard_test_hidden_file_with_an_accent_in_two_signs_is_not_overwritten() {
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let (folder, name) = sandbox.with_accent_in_two_signs();
			// the name goes in on the input, where git leaves the two signs as they are
			let mark = Invocation::git(Effect::Writes, &folder, &["update-index", "--assume-unchanged", "-z", "--stdin"]);
			assert!(sandbox.run(mark.input(name.into())).succeeded());
			assert!(sandbox.text(&folder, &["ls-files", "-v"]).starts_with("h "), "the test needs the mark");
			fs::write(folder.join(name), b"nowhere else\n").expect("written");
			let refused = sandbox.apply(&folder, Sandbox::discard(&[name], upto));
			assert_eq!(Sandbox::read(&folder, name), "nowhere else\n", "{upto:?}: {refused:?}");
			assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from(name))), "{upto:?}");
		}
	}

	#[test]
	fn discard_test_untracked_files_in_place_of_a_file_with_an_accent_in_two_signs_are_not_destroyed() {
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let (folder, name) = sandbox.with_accent_in_two_signs();
			fs::remove_file(folder.join(name)).expect("removed");
			fs::create_dir(folder.join(name)).expect("a folder");
			let mine = folder.join(name).join("mine");
			fs::write(&mine, b"nowhere else\n").expect("written");
			let refused = sandbox.apply(&folder, Sandbox::discard(&[name], upto));
			assert_eq!(fs::read(&mine).ok(), Some(b"nowhere else\n".to_vec()), "{upto:?}: {refused:?}");
			assert!(matches!(refused, Err(GitError::UntrackedInTheWay(_))), "{upto:?}: {refused:?}");
		}
	}

	#[test]
	fn discard_test_hidden_file_that_stands_where_a_folder_of_the_commit_was_is_not_destroyed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("file over folder");
		fs::create_dir(folder.join("folder")).expect("a folder");
		sandbox.commit(&folder, "folder/inside", "committed\n");
		// a file takes the place of the folder in the index too, and git is then told not to look at it
		fs::remove_dir_all(folder.join("folder")).expect("removed");
		fs::write(folder.join("folder"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "folder"]);
		fs::write(folder.join("folder"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		// only the file of the commit is named, and the file in its way goes with it
		let refused = sandbox.apply(&folder, Sandbox::discard(&["folder/inside"], Upto::Commit));
		assert_eq!(sandbox.snapshot(&folder), start, "{refused:?}");
		assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("folder"))));
	}

	#[test]
	fn discard_test_undo_brings_back_the_bytes_that_were_on_disk() {
		let cases: [(&str, &[u8], &[u8]); 4] = [
			("file filter=without-output\n", b"code\noutput\n", b"CODE\noutput of a long run\n"),
			("file filter=headless\n", b"header\none\n", b"header\nONE\n"),
			// every line ends the way windows ends it, so nothing is mixed
			("file text=auto\n", b"one\ntwo\n", b"ONE\r\ntwo\r\n"),
			("file working-tree-encoding=UTF-16\n", b"\xfe\xff\0a\0\n", b"\xff\xfeA\0\n\0"),
		];
		let mut wrong = Vec::new();
		for (attributes, committed, on_disk) in cases {
			let sandbox = Sandbox::new();
			sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
			let folder = sandbox.committed("bytes", &[(".gitattributes", attributes.as_bytes()), ("file", committed)]);
			fs::write(folder.join("file"), on_disk).expect("written");
			assert!(matches!(sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)), Ok(Done::Discarded(_))));
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
			let back = fs::read(folder.join("file")).expect("readable");
			if back != on_disk {
				wrong.push((
					attributes,
					String::from_utf8_lossy(on_disk).into_owned(),
					String::from_utf8_lossy(&back).into_owned(),
				));
			}
		}
		assert_eq!(wrong, [], "attribute, what was on disk, what came back");
	}

	#[test]
	fn restore_copies_test_file_is_allowed_again_what_it_was_and_no_more() {
		// a file that only i may read, and one that can be run where git is told to keep nothing about that
		for (file_mode, mode) in [("true", 0o600), ("false", 0o755)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("modes", &[("file", b"1\n")]);
			sandbox.git(&folder, &["config", "core.fileMode", file_mode]);
			fs::write(folder.join("file"), b"mine\n").expect("written");
			fs::set_permissions(folder.join("file"), fs::Permissions::from_mode(mode)).expect("set");
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{mode:o}: {undone:?}");
		}
	}

	#[test]
	fn restore_files_test_rules_that_were_gone_from_disk_do_not_shape_what_comes_back() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"*.txt text eol=crlf\n"), ("page.txt", b"1\r\n")];
		let folder = sandbox.committed("rules", &files);
		fs::remove_file(folder.join(".gitattributes")).expect("removed");
		fs::write(folder.join("page.txt"), b"1\r\n2\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn discard_lines_test_nothing_but_the_picked_line_goes_from_a_file_with_a_filter() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox
			.committed("filtered", &[(".gitattributes", b"file filter=without-output\n"), ("file", b"one\ntwo\noutput\n")]);
		// the last line is not even part of the diff that i pick from
		fs::write(folder.join("file"), b"one\npicked\ntwo\nstays\noutput of a long run\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\ntwo\nstays\noutput of a long run\n", "{discarded:?}");
	}

	#[test]
	fn discard_test_edit_made_while_the_app_still_checks_is_not_lost() {
		// an editor saves the file at the moment the app asks git which files it was told not to look at
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'ls-files -v'*) printf 'saved meanwhile\\n' > file; : > ../saved;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("meanwhile", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"earlier\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit));
		assert!(sandbox.root().join("saved").exists(), "the test needs the edit to happen");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{discarded:?} {undone:?}");
	}

	#[test]
	fn discard_test_file_renamed_in_its_letters_alone_is_back_on_disk() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("File", b"committed\n")]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["File", "file"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "the file is as the commit has it");
		assert_eq!(Sandbox::read(&folder, "File"), "committed\n");
	}

	#[test]
	fn discard_test_repository_with_a_sparse_index() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("sparse");
		for part in ["inside", "outside"] {
			fs::create_dir(folder.join(part)).expect("a folder");
			fs::write(folder.join(part).join("file"), b"committed\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		sandbox.git(&folder, &["sparse-checkout", "set", "--cone", "--sparse-index", "inside"]);
		fs::write(folder.join("inside/file"), b"changed\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["inside/file"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "inside/file"), "committed\n");
	}

	#[test]
	fn put_working_copy_back_test_hook_that_fails_afterwards_does_not_make_it_a_failure() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("hook");
		let start = sandbox.snapshot(&folder);
		// as the hook of git lfs does where the app doesn't find that program
		Sandbox::with_hook(&folder, "post-checkout", "exit 2");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert_eq!(Sandbox::read(&folder, "both"), "one\ntwo\nthree\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in both"))));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
	}

	#[test]
	fn put_working_copy_back_test_entry_whose_content_is_gone_does_not_block_the_ones_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gone", &[("file", b"1\n"), ("other", b"1\n")]);
		fs::write(folder.join("other"), b"staged\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("other")])), Ok(Done::Quietly));
		fs::write(folder.join("file"), b"discarded\n").expect("written");
		let Ok(Done::Discarded(number)) = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)) else {
			panic!("the change is discarded")
		};
		// somebody removes the reference that holds the saved trees, and git cleans up
		let unpin =
			Invocation::git(Effect::Writes, &folder, &["update-ref", "-d"]).operand(format!("refs/gooey/undo/{number}"));
		assert!(sandbox.run(unpin.expect("a name")).succeeded());
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Discard changes in file")))
		);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage other"))));
	}

	#[test]
	fn put_working_copy_back_test_planted_entry_overwrites_no_ignored_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("planted", &[("file", b"1\n")]);
		Sandbox::ignoring(&folder, ".env\n");
		fs::write(folder.join(".env"), b"nowhere else\n").expect("written");
		fs::write(folder.join("file"), b"2\n").expect("written");
		let Ok(Done::Discarded(number)) = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)) else {
			panic!("the change is discarded")
		};
		// the entry names another tree for the files, one that also has a file of the ignored name
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
		let listing = format!("100644 blob {blob}\t.env\n100644 blob {blob}\tfile\n");
		let tree = Invocation::git(Effect::Writes, &folder, &["mktree"]).input(listing.into());
		let tree = String::from_utf8_lossy(&sandbox.run(tree).output).trim_end().to_owned();
		let entry = folder.join(format!(".git/gooey/undo/{number:020}.json"));
		let json = fs::read(&entry).expect("the entry is there");
		let mut json = serde_json::from_slice::<serde_json::Value>(&json).expect("json");
		json["before"]["working_copy"]["files"] = tree.into();
		fs::write(&entry, json.to_string()).expect("the entry is replaced");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, ".env"), "nowhere else\n", "{undone:?}");
	}

	#[test]
	fn looks_at_everything_test_refused_merge_leaves_untracked_files_where_a_file_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused", &[("file", b"1\n"), ("settings", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "1\n");
		// the merge has nothing to do with the folder, and is refused because of the other file
		fs::remove_file(folder.join("settings")).expect("removed");
		fs::create_dir(folder.join("settings")).expect("a folder");
		fs::write(folder.join("settings/mine"), b"nowhere else\n").expect("written");
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Merge(OsString::from("refs/heads/other"), MergeCommit::WhenNeeded));
		assert!(refused.is_err(), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start, "{refused:?}");
	}

	#[test]
	fn looks_at_everything_test_refused_merge_leaves_the_bytes_of_changed_files() {
		let mut wrong = Vec::new();
		for (attributes, on_disk) in
			[("notes filter=without-output\n", "CODE\noutput of a long run\n"), ("notes text=auto\n", "CODE\r\noutput\r\n")]
		{
			let sandbox = Sandbox::new();
			sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
			let folder = sandbox.committed(
				"bytes",
				&[(".gitattributes", attributes.as_bytes()), ("file", b"1\n"), ("notes", b"code\noutput\n")],
			);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "mine", "1\n");
			fs::write(folder.join("notes"), on_disk).expect("written");
			fs::write(folder.join("file"), b"changed\n").expect("written");
			let refused = sandbox.apply(&folder, Action::Merge(OsString::from("refs/heads/other"), MergeCommit::WhenNeeded));
			assert!(refused.is_err(), "{refused:?}");
			let left = Sandbox::read(&folder, "notes");
			if left != on_disk {
				wrong.push((attributes, on_disk, left));
			}
		}
		assert_eq!(wrong, [], "attribute, what was on disk, what is left");
	}

	#[test]
	fn looks_at_test_hidden_file_is_found_under_every_way_to_write_its_name() {
		for named in [".", "./deep/clean", "./", "deep", "deep/", "./deep", "deep/clean/."] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("ways to name");
			fs::create_dir(folder.join("deep")).expect("a folder");
			sandbox.commit(&folder, "deep/clean", "1\n");
			sandbox.commit(&folder, "deep/other", "1\n");
			sandbox.git(&folder, &["update-index", "--assume-unchanged", "deep/clean"]);
			fs::write(folder.join("deep/clean"), b"nowhere else\n").expect("written");
			fs::write(folder.join("deep/other"), b"changed\n").expect("written");
			let refused = sandbox.apply(&folder, Sandbox::discard(&[named], Upto::Commit));
			assert_eq!(Sandbox::read(&folder, "deep/clean"), "nowhere else\n", "{named}: {refused:?}");
			assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("deep/clean"))), "{named}");
		}
	}

	#[test]
	fn discard_test_edit_made_right_after_git_wrote_the_file_is_not_overwritten() {
		// an editor saves the file the moment git has put it back
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore*) git \"$@\"; status=$?; [ -e ../saved ] || printf 'typed after\\n' > file; : > ../saved; exit $status;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("right after", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"earlier\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit));
		assert_eq!(Sandbox::read(&folder, "file"), "typed after\n", "{discarded:?}");
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
	}

	#[test]
	fn put_working_copy_back_test_edit_made_right_after_git_wrote_the_file_is_not_overwritten() {
		// an editor saves the file the moment the undo has had git put it back, which a discard up to the index
		// asks for without a word for where the file is taken from
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore*--source\\ *) git \"$@\"; status=$?; printf 'typed after\\n' > file; exit $status;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("after the undo", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"earlier\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "file"), "committed\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "file"), "typed after\n", "{undone:?}");
	}

	#[test]
	fn discard_lines_test_file_whose_lines_are_not_the_lines_git_shows_is_left_alone() {
		let sandbox = Sandbox::new();
		// git keeps this file without its first line
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder =
			sandbox.committed("headless", &[(".gitattributes", b"file filter=headless\n"), ("file", b"header\none\ntwo\n")]);
		let on_disk = "header\none\npicked\ntwo\nstays\n";
		fs::write(folder.join("file"), on_disk).expect("written");
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		assert_eq!(sandbox.apply(&folder, Action::DiscardLines(diff, picked)), Err(GitError::OnlyAsAWhole));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_working_copy_back_test_planted_copy_of_a_file_that_was_not_discarded_is_not_written() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("planted copy");
		let Ok(Done::Discarded(number)) = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit)) else {
			panic!("the change is discarded")
		};
		// the entry says other bytes for a changed file that the discard never touched, and keeps them too
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:clean"]);
		let entry = folder.join(format!(".git/gooey/undo/{number:020}.json"));
		let json = fs::read(&entry).expect("the entry is there");
		let mut json = serde_json::from_slice::<serde_json::Value>(&json).expect("json");
		let copies = json["before"]["working_copy"]["copies"].as_array_mut().expect("a list");
		let name = serde_json::json!(b"unstaged");
		let place = copies.iter().position(|copy| copy["path"] == name);
		let place = place.expect("a copy of the file");
		copies[place]["bytes"] = blob.into();
		fs::write(&entry, json.to_string()).expect("the entry is replaced");
		let copy = folder.join(format!(".git/gooey/undo/{number:020}.copies/{place}"));
		fs::write(copy, b"1\n").expect("the copy is replaced");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in both"))));
		assert_eq!(Sandbox::read(&folder, "unstaged"), "ONE\ntwo\nTHREE\n");
	}

	#[test]
	fn discard_test_copies_are_kept_through_a_cleanup_of_git() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox
			.committed("kept copies", &[(".gitattributes", b"file filter=without-output\n"), ("file", b"code\noutput\n")]);
		let on_disk = "CODE\noutput of a long run\n";
		fs::write(folder.join("file"), on_disk).expect("written");
		assert!(matches!(sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)), Ok(Done::Discarded(_))));
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(Sandbox::read(&folder, "file"), on_disk);
	}

	#[test]
	fn put_working_copy_back_test_later_edit_that_git_does_not_see_is_not_overwritten() {
		let cases: [(&str, &[u8]); 2] =
			[("file filter=without-output\n", b"code\noutput of a later run\n"), ("file text=auto\n", b"code\r\noutput\r\n")];
		// what the discard finds: a changed file, no file, or a link where the file was
		let found = ["changed", "gone", "a link"];
		for ((attributes, later), found) in cases.into_iter().flat_map(|case| found.map(|found| (case, found))) {
			let sandbox = Sandbox::new();
			sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
			let folder =
				sandbox.committed("later", &[(".gitattributes", attributes.as_bytes()), ("file", b"code\noutput\n")]);
			fs::write(folder.join("file"), b"CODE\noutput\n").expect("written");
			if found != "changed" {
				fs::remove_file(folder.join("file")).expect("removed");
			}
			if found == "a link" {
				symlink("elsewhere", folder.join("file")).expect("a link");
			}
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{attributes} {found}: {discarded:?}");
			// to git the file is as the commit has it, before and after this
			fs::write(folder.join("file"), later).expect("written");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{attributes} {found}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Discard changes in file"))),
				"{attributes} {found}"
			);
			assert_eq!(fs::read(folder.join("file")).expect("readable"), later, "{attributes} {found}");
		}
	}

	#[test]
	fn put_working_copy_back_test_edit_right_after_git_wrote_the_file_that_git_does_not_see_stays() {
		// an editor saves the file the moment the undo has had git put it back, with other output alone
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore*--source\\ *) git \"$@\"; status=$?; printf 'CODE\\noutput typed after\\n' > file; exit $status;; esac\nexec git \"$@\"",
		);
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox
			.committed("hidden after", &[(".gitattributes", b"file filter=without-output\n"), ("file", b"code\noutput\n")]);
		fs::write(folder.join("file"), b"CODE\noutput of a long run\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "file"), "CODE\noutput typed after\n", "{undone:?}");
	}

	#[test]
	fn discard_lines_test_every_line_picked_still_leaves_what_git_never_showed() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox
			.committed("all picked", &[(".gitattributes", b"file filter=without-output\n"), ("file", b"one\noutput\n")]);
		fs::write(folder.join("file"), b"one\npicked\noutput of a long run\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.changes();
		assert_eq!(picked.len(), 1);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\noutput of a long run\n", "{discarded:?}");
	}

	#[test]
	fn discard_test_bytes_that_a_filter_keeps_out_of_git_stay_out_of_git() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox.committed(
			"kept out",
			&[(".gitattributes", b"file filter=without-output\n"), ("file", b"code\noutput\n"), ("other", b"code\n")],
		);
		let secret = "CODE\noutput with a secret\n";
		fs::write(folder.join("file"), secret).expect("written");
		fs::write(folder.join("other"), "changed\n").expect("written");
		let named = Invocation::git(Effect::Reads, &folder, &["hash-object", "--no-filters"]);
		let named = sandbox.run(named.paths(["file"])).output;
		let named = String::from_utf8_lossy(named.trim_ascii_end()).into_owned();
		let is_an_object = || {
			let asked = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]);
			sandbox.run(asked.operand(named.as_str()).expect("a hash")).succeeded()
		};
		// whether the file itself is discarded or another one
		for discarded in ["other", "file"] {
			let done = sandbox.apply(&folder, Sandbox::discard(&[discarded], Upto::Commit));
			assert!(matches!(done, Ok(Done::Discarded(_))), "{discarded}: {done:?}");
			assert!(!is_an_object(), "{discarded}: git keeps the bytes");
		}
		// and the bytes come back all the same
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(Sandbox::read(&folder, "file"), secret);
		assert!(!is_an_object());
	}

	#[test]
	fn put_working_copy_back_test_file_that_the_discard_never_wrote_is_not_written_by_the_undo() {
		// an editor saves another file while the undo asks git which files it was told not to look at, which is
		// after the undo has looked whether anything changed
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'ls-files -v -z') [ -e ../undoing ] && printf 'saved meanwhile\\n' > clean;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_changes("meanwhile");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::write(sandbox.root().join("undoing"), b"").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in both"))));
		assert_eq!(Sandbox::read(&folder, "clean"), "saved meanwhile\n");
		assert_eq!(Sandbox::read(&folder, "both"), "one\nTWO staged\nthree\nfour on top\n");
	}

	#[test]
	fn discard_test_file_that_left_the_index_comes_back_byte_for_byte() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox
			.committed("left the index", &[(".gitattributes", b"file filter=without-output\n"), ("file", b"code\noutput\n")]);
		let on_disk = "CODE\noutput of a long run\n";
		fs::write(folder.join("file"), on_disk).expect("written");
		sandbox.git(&folder, &["rm", "--cached", "--quiet", "file"]);
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "file"), "code\noutput\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in file"))));
		assert_eq!(Sandbox::read(&folder, "file"), on_disk);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_lines_test_file_with_a_second_name_on_this_disk_keeps_what_it_holds_under_that_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("second name");
		let backup = sandbox.root().join("backup");
		fs::hard_link(folder.join("unstaged"), &backup).expect("a second name");
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "unstaged");
		let picked = diff.lines(&[(LineKind::Added, b"ONE")]);
		assert_eq!(sandbox.apply(&folder, Action::DiscardLines(diff, picked)), Err(GitError::HardLinked));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// the whole file can go, because git puts a new file in its place
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["unstaged"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "unstaged"), "one\ntwo\nthree\n");
		assert_eq!(fs::read(&backup).expect("readable"), b"ONE\ntwo\nTHREE\n");
	}

	#[test]
	fn discard_lines_test_line_that_a_filter_moved_is_not_taken_for_the_picked_one() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder =
			sandbox.committed("moved", &[(".gitattributes", b"file filter=headless\n"), ("file", b"header\none\ntwo\n")]);
		// without the picked line and without the first one, git would make the same of the file
		fs::write(folder.join("file"), b"header\npicked\none\ntwo\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		assert_eq!(sandbox.apply(&folder, Action::DiscardLines(diff, picked)), Err(GitError::OnlyAsAWhole));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn discard_test_edit_made_between_naming_the_bytes_and_keeping_them_stops_the_discard() {
		// an editor saves the file while the app pins the saved trees, which is after it has named the bytes of
		// the file and before it copies them
		let sandbox =
			Sandbox::with_program("case \"$*\" in mktree*) printf 'saved meanwhile\\n' > file;; esac\nexec git \"$@\"");
		let folder = sandbox.committed("between", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"earlier\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)), Err(GitError::ChangedSince));
		assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// and nothing of the entry is left, not the copy that was made and not what kept the saved trees
		let left = fs::read_dir(folder.join(".git/gooey/undo")).expect("a folder");
		assert_eq!(left.count(), 0);
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/gooey"]), "");
	}

	#[test]
	fn put_working_copy_back_test_entry_whose_copies_are_gone_does_not_block_the_ones_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no copies", &[("file", b"1\n"), ("other", b"1\n")]);
		fs::write(folder.join("other"), b"staged\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("other")])), Ok(Done::Quietly));
		fs::write(folder.join("file"), b"discarded\n").expect("written");
		let Ok(Done::Discarded(number)) = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)) else {
			panic!("the change is discarded")
		};
		let copies = folder.join(format!(".git/gooey/undo/{number:020}.copies"));
		fs::remove_dir_all(copies).expect("removed");
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Discard changes in file")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage other"))));
	}

	#[test]
	fn discard_test_program_that_a_discarded_file_names_does_not_run_before_i_allowed_it() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let settings = format!("[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		let folder = sandbox.committed(
			"read in",
			&[(".gitattributes", b"other filter=new\n"), ("shared config", settings.as_bytes()), ("other", b"1\n")],
		);
		// the settings of the repository read a file of the working copy in, which names no program as it is now
		// and one in the commit
		fs::write(folder.join("shared config"), b"").expect("written");
		sandbox.git(&folder, &["config", "include.path", "../shared config"]);
		fs::write(folder.join("other"), b"2\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["shared config"], Upto::Commit));
		assert!(matches!(discarded, Err(GitError::NamesPrograms(_))), "{discarded:?}");
		assert!(!ran.exists(), "the program ran");
		// what the discard threw away is kept, and nothing is offered that would run the program either
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		let kept = fs::read_dir(folder.join(".git/gooey/undo")).expect("a folder");
		assert_eq!(kept.count(), 2);
	}

	impl Sandbox {
		/// a repository whose settings read a file of the working copy in, where a filter for another file that
		/// has changes makes a mark when it runs, and the mark
		/// the file of settings is committed with what is given first and holds what is given second
		fn reading_settings_in(&self, committed: &str, on_disk: &str) -> (PathBuf, PathBuf) {
			let folder = self.committed(
				"read in",
				&[(".gitattributes", b"other filter=new\n"), ("shared", committed.as_bytes()), ("other", b"1\n")],
			);
			fs::write(folder.join("shared"), on_disk).expect("written");
			self.git(&folder, &["config", "include.path", "../shared"]);
			fs::write(folder.join("other"), b"2\n").expect("written");
			(folder, self.root().join("ran"))
		}

		const HARMLESS: &'static str = "[core]\n\tautocrlf = false\n";

		fn naming_a_program(&self) -> String {
			let ran = self.root().join("ran");
			format!("{}[filter \"new\"]\n\tclean = touch '{}'; cat\n", Self::HARMLESS, ran.display())
		}
	}

	#[test]
	fn discard_lines_test_program_that_lines_which_come_back_name_does_not_run_before_i_allowed_it() {
		let sandbox = Sandbox::new();
		let (folder, ran) = sandbox.reading_settings_in(&sandbox.naming_a_program(), Sandbox::HARMLESS);
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "shared");
		let picked = diff.changes();
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(matches!(discarded, Err(GitError::NamesPrograms(_))), "{discarded:?}");
		assert!(!ran.exists(), "the program ran");
	}

	#[test]
	fn discard_lines_test_edit_made_after_the_file_was_read_is_not_overwritten() {
		// an editor saves the file while the app asks git what it would make of the result
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --stdin --path'*) printf 'one\\npicked\\ntwo\\nsaved meanwhile\\n' > file;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("read before", &[("file", b"one\ntwo\n")]);
		fs::write(folder.join("file"), b"one\npicked\ntwo\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\npicked\ntwo\nsaved meanwhile\n", "{discarded:?}");
		assert_eq!(discarded, Err(GitError::ChangedSince));
	}

	#[test]
	fn discard_lines_test_edit_made_after_the_copy_was_kept_is_not_lost_for_good() {
		// an editor saves the file while the app checks the copy it has just made for the undo
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../saved ] || printf 'one\\npicked\\ntwo\\nsaved meanwhile\\n' > file; : > ../saved;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("copied before", &[("file", b"one\ntwo\n")]);
		fs::write(folder.join("file"), b"one\npicked\ntwo\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(sandbox.root().join("saved").exists(), "the test needs the edit to happen");
		let left = Sandbox::read(&folder, "file");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			Sandbox::read(&folder, "file"),
			"one\npicked\ntwo\nsaved meanwhile\n",
			"{discarded:?} left {left:?}, then {undone:?}"
		);
	}

	#[test]
	fn discard_lines_test_file_swapped_for_a_link_after_the_copy_was_kept_leaves_no_undo() {
		// somebody puts a link in the place of the file while the app checks the copy it has just made for the undo
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../swapped ] || { rm file; ln -s ../elsewhere file; }; : > ../swapped;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("linked since", &[("file", b"one\ntwo\n")]);
		fs::write(sandbox.root().join("elsewhere"), b"not mine\n").expect("written");
		fs::write(folder.join("file"), b"one\npicked\ntwo\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(sandbox.root().join("swapped").exists(), "the test needs the swap to happen");
		assert_eq!(discarded, Err(GitError::ChangedSince));
		// an entry for a discard that wrote nothing would put the old file over the link
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(fs::read_link(folder.join("file")).expect("a link"), Path::new("../elsewhere"));
		assert_eq!(Sandbox::read(sandbox.root(), "elsewhere"), "not mine\n");
	}

	#[test]
	fn discard_lines_test_file_deleted_after_the_copy_was_kept_leaves_no_undo() {
		// somebody deletes the file while the app checks the copy it has just made for the undo
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../deleted ] || rm file; : > ../deleted;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("deleted since", &[("file", b"one\ntwo\n")]);
		fs::write(folder.join("file"), b"one\npicked\ntwo\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(sandbox.root().join("deleted").exists(), "the test needs the deletion to happen");
		assert_eq!(discarded, Err(GitError::ChangedSince));
		// an entry for a discard that wrote nothing would bring back a file that somebody deleted
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert!(!folder.join("file").exists());
	}

	#[test]
	fn discard_lines_test_line_ends_of_windows_where_my_settings_show_no_lines_around_a_change() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[diff]\n\tcontext = 0\n");
		let folder = sandbox
			.committed("no context", &[(".gitattributes", b"file text eol=crlf\n"), ("file", b"one\r\ntwo\r\nthree\r\n")]);
		fs::write(folder.join("file"), b"one\r\nthree\r\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.changes();
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "file"), "one\r\ntwo\r\nthree\r\n");
	}

	#[test]
	fn discard_lines_test_file_committed_with_crlf_where_git_now_converts_line_endings() {
		for attributes in ["* text=auto\n", "* text=auto eol=lf\n"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("crlf", &[("file", b"one\r\ntwo\r\nthree\r\n")]);
			fs::write(folder.join(".git/info/attributes"), attributes).expect("written");
			fs::write(folder.join("file"), b"one\r\n2\r\nthree\r\nfour\r\n").expect("written");
			let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
			let picked = diff.lines(&[(LineKind::Added, b"four\r")]);
			let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
			assert_eq!(Sandbox::read(&folder, "file"), "one\r\n2\r\nthree\r\n", "{attributes}: {discarded:?}");
		}
	}

	#[test]
	fn discard_lines_test_filter_that_says_something_on_the_side_does_not_stop_it() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[filter \"chatty\"]\n\tclean = \"cat && echo cleaned >&2\"\n");
		let folder = sandbox.committed("chatty", &[(".gitattributes", b"file filter=chatty\n"), ("file", b"one\ntwo\n")]);
		fs::write(folder.join("file"), b"one\npicked\ntwo\nstays\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\ntwo\nstays\n", "{discarded:?}");
	}

	#[test]
	fn discard_lines_test_chatty_filter_that_changes_bytes_does_not_stop_it() {
		// the file is not what git keeps of it, so git itself must say what it makes of the result
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[filter \"chatty\"]\n\tclean = \"sed s/output.*/output/ && echo cleaned >&2\"\n");
		let folder = sandbox.committed(
			"chatty and changing",
			&[(".gitattributes", b"file filter=chatty\n"), ("file", b"one\ntwo\noutput\n")],
		);
		fs::write(folder.join("file"), b"one\npicked\ntwo\nstays\noutput of a long run\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\ntwo\nstays\noutput of a long run\n", "{discarded:?}");
	}

	#[test]
	fn discard_lines_test_random_selections_then_the_rest_give_the_old_file_and_undo_the_new_one() {
		for config in ["", "[diff]\n\tcontext = 0\n"] {
			let sandbox = Sandbox::new();
			sandbox.with_my_config(config);
			let folder = sandbox.committed("random", &[("file", b"start\n")]);
			let mut random = Random(4242);
			let content = |random: &mut Random| {
				let lines = (0..random.next() % 14).map(|_| match random.next() % 5 {
					0 => "\n",
					1 => "same\r\n",
					2 => "caf\u{e9}\rmac\n",
					3 => "\\ No newline at end of file\n",
					_ => "same\n",
				});
				let mut content = lines.collect::<String>();
				if random.next() % 3 == 0 {
					content.push_str("same");
				}
				content
			};
			for round in 0..12 {
				let (old, new) = (content(&mut random), content(&mut random));
				fs::write(folder.join("file"), &old).expect("written");
				sandbox.git(&folder, &["add", "--all"]);
				sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=round"]);
				if old == new {
					continue;
				}
				fs::write(folder.join("file"), &new).expect("written");
				let start = sandbox.snapshot(&folder);
				let case = format!("{config:?} round {round}: {old:?} to {new:?}");
				let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
				let picked = diff.changes().into_iter();
				let picked = picked.filter(|_| random.next() % 2 == 0).collect();
				let some = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
				if some == Err(GitError::Inseparable) {
					assert_eq!(sandbox.snapshot(&folder), start, "{case}");
				} else {
					assert!(some.is_ok(), "{case}: {some:?}");
				}
				let rest = smol::block_on(sandbox.open(&folder).diff(Side::Unstaged, &[Path::new("file")]));
				if let Some(rest) = rest.expect("a diff").pop() {
					let all = rest.changes();
					let discarded = sandbox.apply(&folder, Action::DiscardLines(rest, all));
					assert!(matches!(discarded, Ok(Done::Discarded(_))), "{case}: {discarded:?}");
				}
				assert_eq!(Sandbox::read(&folder, "file"), old, "{case}");
				while matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))) {}
				assert_eq!(sandbox.snapshot(&folder), start, "{case}: undo");
			}
		}
	}

	#[test]
	fn discard_lines_test_folder_that_became_a_link_does_not_lead_outside() {
		// the folder of the file is swapped for a link while the app asks git what it would make of the result,
		// which is before the working copy is saved, and git's refusal to save it then is what stops the discard
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --stdin --path'*) mv dir ../outside; ln -s ../outside dir;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.repository("swapped");
		fs::create_dir(folder.join("dir")).expect("a folder");
		sandbox.commit(&folder, "dir/file", "one\n");
		fs::write(folder.join("dir/file"), b"one\npicked\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "dir/file");
		let picked = diff.changes();
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(sandbox.root(), "outside/file"), "one\npicked\n", "{discarded:?}");
		assert!(matches!(discarded, Err(GitError::Refused(_))), "{discarded:?}");
	}

	#[test]
	fn discard_lines_test_folder_swapped_for_a_link_after_the_copy_was_kept_writes_nothing_outside() {
		// the folder of the file is swapped for a link while the app checks the copy it has just made for the undo,
		// and the file is read through the link with the bytes it had, so only the path itself gives the swap away
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../moved ] || { mv dir ../outside; ln -s ../outside dir; }; : > ../moved;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.repository("linked folder");
		fs::create_dir(folder.join("dir")).expect("a folder");
		sandbox.commit(&folder, "dir/file", "one\n");
		fs::write(folder.join("dir/file"), b"one\npicked\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "dir/file");
		let picked = diff.changes();
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert!(sandbox.root().join("moved").exists(), "the test needs the swap to happen");
		assert_eq!(Sandbox::read(sandbox.root(), "outside/file"), "one\npicked\n", "{discarded:?}");
		assert_eq!(discarded, Err(GitError::ChangedSince));
		// with the folder back in its place, undo says of a discard that wrote nothing that it never happened
		fs::remove_file(folder.join("dir")).expect("the link is removed");
		fs::rename(sandbox.root().join("outside"), folder.join("dir")).expect("moved back");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::never_happened("Discard lines in dir/file")));
		assert_eq!(Sandbox::read(&folder, "dir/file"), "one\npicked\n");
	}

	#[test]
	fn discard_lines_test_names_long_lines_and_zero_bytes_that_git_could_take_for_something_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("odd");
		let long = "x".repeat(1024 * 1024);
		let names = ["-dash", ":(top)both", "line\nfeed", "caf\u{e9}", "a b/c", "*"];
		fs::create_dir(folder.join("a b")).expect("a folder");
		fs::write(folder.join(".gitattributes"), b"* diff\n").expect("written");
		for name in names {
			fs::write(folder.join(name), b"one\n\0two\nthree").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		let changed = format!("one\n\0{long}\n\0two\nthree\nfour");
		for name in names {
			fs::write(folder.join(name), &changed).expect("written");
		}
		for name in names {
			let start = sandbox.snapshot(&folder);
			let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, name);
			let line = format!("\0{long}");
			let picked = diff.lines(&[(LineKind::Added, line.as_bytes())]);
			let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{name:?}: {discarded:?}");
			assert_eq!(Sandbox::read(&folder, name), "one\n\0two\nthree\nfour", "{name:?}");
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
			assert!(sandbox.snapshot(&folder) == start, "{name:?}");
		}
	}

	#[test]
	fn discard_lines_test_line_that_comes_back_with_the_line_end_of_windows_gets_it_only_once() {
		// the file was committed with line ends of windows before the repository asked git to convert them, so
		// the lines of the index show their own and those of the file are hidden
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("text since", &[("file", b"one\r\ntwo\r\n")]);
		fs::write(folder.join(".git/info/attributes"), "* text\n").expect("written");
		fs::write(folder.join("file"), b"one\r\n2\r\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.changes();
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\r\ntwo\r\n", "{discarded:?}");
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
	}

	#[test]
	fn discard_lines_test_file_committed_with_crlf_that_has_a_filter_too() {
		// git leaves the line ends alone and takes the output out, so the picked line is a line of the file
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[filter \"strip\"]\n\tclean = \"sed s/output.*/output/\"\n");
		let folder = sandbox.committed("crlf and filter", &[("file", b"one\r\ntwo\r\noutput\r\n")]);
		fs::write(folder.join(".git/info/attributes"), "file text=auto filter=strip\n").expect("written");
		fs::write(folder.join("file"), b"one\r\npicked\r\ntwo\r\noutput of a long run\r\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked\r")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\r\ntwo\r\noutput of a long run\r\n", "{discarded:?}");
	}

	#[test]
	fn discard_lines_test_edit_made_right_after_the_look_at_the_diff_is_said_to_be_one() {
		// an editor saves the file after the app compared the diff and before it reads the file
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object -w --no-filters --stdin'*) printf 'one\\npicked\\ntwo\\nsaved meanwhile\\n' > file;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("read after", &[("file", b"one\ntwo\n")]);
		fs::write(folder.join("file"), b"one\npicked\ntwo\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"picked")]);
		let discarded = sandbox.apply(&folder, Action::DiscardLines(diff, picked));
		assert_eq!(Sandbox::read(&folder, "file"), "one\npicked\ntwo\nsaved meanwhile\n");
		assert_eq!(discarded, Err(GitError::ChangedSince));
	}

	#[test]
	fn discard_lines_test_line_of_windows_that_would_come_back_in_another_place_behind_a_filter_stays_out() {
		// git keeps this file without its first line, and with the line ends of windows that the index holds, so
		// its answer has plain line ends, and nothing but those may differ from what it should keep
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox.committed(
			"headless of windows",
			&[(".gitattributes", b"file filter=headless\n"), ("file", b"header\r\na\r\nb\r\nc\r\n")],
		);
		fs::write(folder.join(".git/info/attributes"), "file text=auto filter=headless\n").expect("written");
		fs::write(folder.join("file"), b"header\r\na\r\nc\r\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Removed, b"b\r")]);
		// the line would land above the first line that git shows, which is the second one of the file
		assert_eq!(sandbox.apply(&folder, Action::DiscardLines(diff, picked)), Err(GitError::OnlyAsAWhole));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn discard_lines_test_every_line_of_a_deletion_does_not_throw_away_what_took_its_name() {
		// git shows a file that became a link, or a link that became a file, as a deletion and a new file under
		// one name, and only the deletion is picked
		let sandbox = Sandbox::new();
		let link = sandbox.committed("link for file", &[("file", b"one\ntwo\n")]);
		fs::remove_file(link.join("file")).expect("removed");
		symlink("here and nowhere else", link.join("file")).expect("a link");
		let file = sandbox.repository("file for link");
		symlink("target", file.join("file")).expect("a link");
		sandbox.git(&file, &["add", "--all"]);
		sandbox.git(&file, &["commit", "--quiet", "--message=start"]);
		fs::remove_file(file.join("file")).expect("removed");
		fs::write(file.join("file"), b"here and nowhere else\n").expect("written");
		for folder in [link, file] {
			let repository = sandbox.open(&folder);
			let shown = smol::block_on(repository.diff(Side::Unstaged, &[Path::new("file")]));
			let shown = shown.expect("a diff");
			assert_eq!(shown.len(), 2, "the deletion and what took its name");
			let deletion = shown.into_iter().find(|file| file.new_path.is_none());
			let deletion = deletion.expect("the deletion");
			let start = sandbox.snapshot(&folder);
			let every = deletion.changes();
			let answer = sandbox.apply(&folder, Action::DiscardLines(deletion, every));
			assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
			assert_eq!(answer, Err(GitError::OnlyAsAWhole));
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn discard_lines_test_every_line_of_a_deletion_does_not_clear_files_of_mine_from_its_place() {
		// a folder with a file of mine where the file was, and a file of mine where the folder of the file was:
		// git shows only the deletion, and bringing the file back would clear what stands there
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("in its place", &[("file", b"one\ntwo\n")]);
		fs::create_dir(folder.join("folder")).expect("a folder");
		sandbox.commit(&folder, "folder/inside", "1\n");
		fs::remove_file(folder.join("file")).expect("removed");
		fs::create_dir(folder.join("file")).expect("a folder");
		fs::write(folder.join("file/mine"), b"nowhere else\n").expect("written");
		fs::remove_dir_all(folder.join("folder")).expect("removed");
		fs::write(folder.join("folder"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		for (gone, in_the_way) in [("file", "file/mine"), ("folder/inside", "folder")] {
			let repository = sandbox.open(&folder);
			let shown = smol::block_on(repository.diff(Side::Unstaged, &[Path::new(gone)]));
			let mut shown = shown.expect("a diff").into_iter();
			let deletion = shown.find(|file| file.new_path.is_none());
			let deletion = deletion.expect("the deletion");
			let every = deletion.changes();
			let answer = sandbox.apply(&folder, Action::DiscardLines(deletion, every));
			assert_eq!(sandbox.snapshot(&folder), start, "{gone}: {answer:?}");
			assert_eq!(answer, Err(GitError::UntrackedInTheWay(PathBuf::from(in_the_way))), "{gone}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{gone}");
		}
	}

	#[test]
	fn put_working_copy_back_test_program_that_a_file_which_comes_back_names_does_not_run_before_i_allowed_it() {
		let sandbox = Sandbox::new();
		let (folder, ran) = sandbox.reading_settings_in(Sandbox::HARMLESS, Sandbox::HARMLESS);
		// the file names the program while the settings don't read it in, and the discard takes that away
		sandbox.git(&folder, &["config", "--unset", "include.path"]);
		fs::write(folder.join("shared"), sandbox.naming_a_program()).expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["shared"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// the settings read the file in again, so the undo brings the program back into them
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		assert!(!ran.exists(), "the test itself ran the program");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::NamesPrograms(_))), "{undone:?}");
		assert!(!ran.exists(), "the program ran");
		// the file is back, and the entry is still there for when i have looked at the program
		assert_eq!(Sandbox::read(&folder, "shared"), sandbox.naming_a_program());
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Discard changes in shared"))));
	}

	#[test]
	fn put_working_copy_back_test_program_that_only_what_was_staged_names_never_reaches_a_file() {
		let sandbox = Sandbox::new();
		let (folder, ran) = sandbox.reading_settings_in(Sandbox::HARMLESS, Sandbox::HARMLESS);
		// the program is named in what is staged alone, which the discard takes away and the undo brings back
		// while the test stages it, the settings don't read the file in
		sandbox.git(&folder, &["config", "--unset", "include.path"]);
		fs::write(folder.join("shared"), sandbox.naming_a_program()).expect("written");
		sandbox.git(&folder, &["add", "shared"]);
		fs::write(folder.join("shared"), Sandbox::HARMLESS).expect("written");
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		assert!(!ran.exists(), "the test itself ran the program");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["shared"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// what was staged goes back into the index and into no file, so the settings never name the program
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in shared"))));
		assert!(!ran.exists(), "the program ran");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_bytes_that_git_does_not_see_as_a_change_are_not_thrown_away_without_a_trace() {
		// the only change is one that the filter or the rule for line ends hides from git, so git says that the
		// file is as committed and lists nothing to discard
		let cases = [
			("file filter=without-output\n", "code\noutput of a run that took all night\n"),
			// as long as what was there before
			("file filter=without-output\n", "code\noutput 2\n"),
			("file text=auto\n", "code\r\noutput\r\n"),
		];
		let mut lost = Vec::new();
		for (attributes, on_disk) in cases {
			for named in [&["."][..], &["file"]] {
				for upto in [Upto::Index, Upto::Commit] {
					let sandbox = Sandbox::new();
					sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
					let folder = sandbox.committed(
						"hidden bytes",
						&[(".gitattributes", attributes.as_bytes()), ("file", b"code\noutput 1\n"), ("other", b"1\n")],
					);
					// the file was committed a while ago, and the index knows its size and its time
					let committed = fs::File::options().write(true).open(folder.join("file")).expect("the file opens");
					committed
						.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
						.expect("a time that can be set");
					sandbox.git(&folder, &["update-index", "--refresh"]);
					fs::write(folder.join("file"), on_disk).expect("written");
					fs::write(folder.join("other"), b"2\n").expect("written");
					let discarded = sandbox.apply(&folder, Sandbox::discard(named, upto));
					let undone = sandbox.apply(&folder, Action::Undo(None));
					let left = Sandbox::read(&folder, "file");
					if left != on_disk {
						lost.push((attributes, named, upto, left, discarded, undone));
					}
				}
			}
		}
		assert_eq!(lost, [], "attribute, named, how far, what is left");
	}

	#[test]
	fn put_working_copy_back_test_copy_that_does_not_hold_the_bytes_the_entry_names_is_not_written() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox
			.committed("damaged copy", &[(".gitattributes", b"file filter=without-output\n"), ("file", b"code\noutput\n")]);
		fs::write(folder.join("file"), b"CODE\noutput of a long run\n").expect("written");
		let Ok(Done::Discarded(number)) = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)) else {
			panic!("the change is discarded")
		};
		// as a copy looks whose bytes never reached the disk before the power went
		let copy = folder.join(format!(".git/gooey/undo/{number:020}.copies/0"));
		assert_eq!(fs::read(&copy).expect("a copy"), b"CODE\noutput of a long run\n");
		fs::write(&copy, b"").expect("written");
		let start = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		assert_eq!(undone, Err(GitError::UndoStale(String::from("Discard changes in file"))));
	}

	#[test]
	fn put_working_copy_back_test_bytes_come_back_together_with_the_attributes_that_shape_them() {
		let mut wrong = Vec::new();
		for upto in [Upto::Index, Upto::Commit] {
			for (attributes, on_disk) in [
				("+page text eol=crlf\n", &b"ONE\r\ntwo\r\n"[..]),
				("+page working-tree-encoding=UTF-16\n", b"\xff\xfeA\0\n\0"),
			] {
				let sandbox = Sandbox::new();
				let folder = sandbox.committed("attributes", &[(".gitattributes", b"\n"), ("+page", b"one\ntwo\n")]);
				// the rule and the file that follows it are changed together, and neither is staged
				fs::write(folder.join(".gitattributes"), attributes).expect("written");
				fs::write(folder.join("+page"), on_disk).expect("written");
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
				assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				let back = fs::read(folder.join("+page")).expect("readable");
				if back != on_disk {
					wrong.push((upto, attributes, String::from_utf8_lossy(&back).into_owned(), undone));
				}
			}
		}
		assert_eq!(wrong, [], "how far, attribute, what came back, the undo");
	}

	#[test]
	fn put_working_copy_back_test_staged_bytes_come_back_under_rules_that_are_not_staged() {
		// a name before the file of rules and one after it, which is the order in which git writes files
		for name in ["+page", "zz"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("staged under rules", &[(".gitattributes", b"\n"), (name, b"one\ntwo\n")]);
			// the rule is not staged, and the file that follows it is, as a whole
			fs::write(folder.join(".gitattributes"), format!("{name} text eol=crlf\n")).expect("written");
			fs::write(folder.join(name), b"ONE\r\ntwo\r\n").expect("written");
			sandbox.git(&folder, &["add", name]);
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(fs::read(folder.join(name)).expect("readable"), b"ONE\r\ntwo\r\n", "{name}: {undone:?}");
			assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in ."))), "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
		}
	}

	#[test]
	fn put_working_copy_back_test_undo_that_could_not_write_a_file_can_be_tried_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("tried again");
		fs::create_dir(folder.join("folder")).expect("a folder");
		fs::write(folder.join("folder/inside"), b"1\n").expect("written");
		sandbox.commit(&folder, "file", "1\n");
		// one file has something staged and more on top, the other one is only changed
		fs::write(folder.join("file"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		fs::write(folder.join("file"), b"on top\n").expect("written");
		fs::write(folder.join("folder/inside"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// the folder can't be written for a moment, as with a program that holds it, and git gives up before it
		// touches the file in there
		let mode = |mode| {
			fs::set_permissions(folder.join("folder"), fs::Permissions::from_mode(mode)).expect("a mode that can be set")
		};
		mode(0o555);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		mode(0o755);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn put_working_copy_back_test_undo_that_could_not_write_a_staged_file_can_be_tried_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("staged and tried again");
		fs::create_dir(folder.join("folder")).expect("a folder");
		fs::write(folder.join("folder/inside"), b"1\n").expect("written");
		sandbox.commit(&folder, "file", "1\n");
		// both files are staged as they are on disk, so what the undo gives them is what was staged
		fs::write(folder.join("file"), b"staged\n").expect("written");
		fs::write(folder.join("folder/inside"), b"changed\n").expect("written");
		sandbox.git(&folder, &["add", "file", "folder/inside"]);
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let mode = |mode| {
			fs::set_permissions(folder.join("folder"), fs::Permissions::from_mode(mode)).expect("a mode that can be set")
		};
		mode(0o555);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		mode(0o755);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// one file is back and the other is not, and nothing is staged again yet
		assert_eq!(Sandbox::read(&folder, "file"), "staged\n");
		assert_eq!(Sandbox::read(&folder, "folder/inside"), "1\n");
		assert_eq!(sandbox.staged(&folder, "file"), b"1\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_new_file_that_git_wrote_before_the_undo_stopped_is_not_in_the_way_of_the_next_try() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox.repository("new and tried again");
		fs::create_dir(folder.join("folder")).expect("a folder");
		fs::write(folder.join("folder/inside"), b"1\n").expect("written");
		sandbox.commit(&folder, ".gitattributes", "new filter=without-output\n");
		// one file is changed, and another one is new and staged, with output that the filter keeps from git
		fs::write(folder.join("folder/inside"), b"changed\n").expect("written");
		fs::write(folder.join("new"), b"CODE\noutput of a long run\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let mode = |mode| {
			fs::set_permissions(folder.join("folder"), fs::Permissions::from_mode(mode)).expect("a mode that can be set")
		};
		mode(0o555);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		mode(0o755);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// git wrote the new file, without the output that only the copy holds, and doesn't track it yet
		assert_eq!(Sandbox::read(&folder, "new"), "CODE\noutput\n");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "?? new");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_hidden_file_that_this_disk_has_under_other_letters_is_not_overwritten() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("other letters", &[("File", b"committed\n")]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "file"]);
		fs::write(folder.join("file"), b"nowhere else\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["File"], Upto::Commit));
		assert_eq!(Sandbox::read(&folder, "file"), "nowhere else\n", "{discarded:?}");
		assert!(matches!(discarded, Err(GitError::CanNotBeSaved(_))), "{discarded:?}");
	}

	#[test]
	fn put_working_copy_back_test_file_renamed_in_its_letters_alone_gets_its_name_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters back", &[("File", b"committed\n")]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["File", "file"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_later_edit_under_a_name_with_two_signs_is_not_overwritten() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let (folder, name) = sandbox.with_accent_in_two_signs();
		sandbox.commit(&folder, ".gitattributes", "* filter=without-output\n");
		fs::write(folder.join(name), b"CODE\noutput 1\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&[name], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(Sandbox::read(&folder, name), "CODE\noutput 1\n");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&[name], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::write(folder.join(name), b"committed\r\n").expect("written");
		sandbox.git(&folder, &["config", "core.autocrlf", "input"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(folder.join(name)).expect("readable"), b"committed\r\n", "{undone:?}");
	}

	#[test]
	fn discard_test_marks_of_other_files_stay_through_the_discard_and_its_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("marks");
		sandbox.commit(&folder, "assumed", "1\n");
		sandbox.commit(&folder, "skipped", "1\n");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "assumed"]);
		sandbox.git(&folder, &["update-index", "--skip-worktree", "skipped"]);
		fs::write(folder.join("both"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "both"]);
		for file in ["assumed", "skipped", "both"] {
			fs::write(folder.join(file), b"nowhere else\n").expect("written");
		}
		let marks = sandbox.text(&folder, &["ls-files", "-v"]);
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.text(&folder, &["ls-files", "-v"]), marks);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		assert_eq!(sandbox.text(&folder, &["ls-files", "-v"]), marks);
	}

	#[test]
	fn discard_test_file_behind_a_link_to_a_folder_outside_is_not_touched() {
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("outside");
			fs::create_dir(folder.join("folder")).expect("a folder");
			sandbox.commit(&folder, "folder/file", "committed\n");
			let outside = sandbox.root().join("elsewhere");
			fs::rename(folder.join("folder"), &outside).expect("moved");
			fs::write(outside.join("file"), b"nowhere else\n").expect("written");
			symlink(&outside, folder.join("folder")).expect("a link");
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["folder/file"], upto));
			assert_eq!(Sandbox::read(&outside, "file"), "nowhere else\n");
			assert_eq!(discarded, Err(GitError::UntrackedInTheWay(PathBuf::from("folder"))), "{upto:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
	}

	#[test]
	fn discard_test_repository_of_its_own_that_stands_where_a_file_was_is_not_destroyed() {
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("nested", &[("file", b"1\n")]);
			fs::remove_file(folder.join("file")).expect("removed");
			let nested = sandbox.repository("inner");
			sandbox.commit(&nested, "work", "nowhere else\n");
			// the work is in its commits alone
			fs::remove_file(nested.join("work")).expect("removed");
			fs::rename(&nested, folder.join("file")).expect("moved");
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], upto));
			assert!(folder.join("file/.git/HEAD").exists(), "{upto:?}: {discarded:?}");
		}
	}

	#[test]
	fn put_working_copy_back_test_other_file_that_left_the_index_does_not_stop_the_undo() {
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_changes("beside");
			// a file that git is to stop tracking stays on disk, as i do with settings committed by mistake
			sandbox.git(&folder, &["rm", "--quiet", "--cached", "clean"]);
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], upto));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{upto:?}: {discarded:?}");
			// nothing happens in between
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in both"))), "{upto:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
	}

	#[test]
	fn discard_test_worktree_of_a_sha_256_repository_goes_back_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("sha256");
		fs::create_dir(&folder).expect("a folder");
		sandbox.git(&folder, &["init", "--quiet", "--object-format=sha256"]);
		sandbox.commit(&folder, "file", "1\n");
		sandbox.git(&folder, &["worktree", "add", "--quiet", "-b", "linked", "../linked"]);
		let linked = sandbox.root().join("linked");
		fs::write(linked.join("file"), b"staged\n").expect("written");
		sandbox.git(&linked, &["add", "file"]);
		fs::write(linked.join("file"), b"on top\0\xff").expect("written");
		let start = sandbox.snapshot(&linked);
		// opened the way the app does, which finds the git folder of the worktree
		let runner = Arc::clone(sandbox.runner());
		let opened = smol::block_on(Repository::open(&linked, runner, &[])).expect("it opens");
		let discarded = smol::block_on(opened.apply(Sandbox::discard(&["file"], Upto::Commit)));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&linked, "file"), "1\n");
		// the copies are private, whatever the file itself lets others do
		let undo = folder.join(".git/worktrees/linked/gooey/undo");
		let copies = fs::read_dir(undo).expect("a folder");
		let copies = copies.map(|entry| entry.expect("an entry").path());
		let copies = copies.filter(|path| path.is_dir()).collect::<Vec<_>>();
		assert_eq!(copies.len(), 1);
		let mode = |path: &Path| fs::metadata(path).expect("there").permissions().mode() & 0o777;
		assert_eq!(mode(&copies[0]), 0o700);
		assert_eq!(mode(&copies[0].join("0")), 0o600);
		let undone = smol::block_on(opened.apply(Action::Undo(None)));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&linked), start);
	}

	#[test]
	fn discard_test_undo_folder_that_can_not_be_written_stops_the_discard() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("read only");
		let first = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(first, Ok(Done::Discarded(_))), "{first:?}");
		let start = sandbox.snapshot(&folder);
		let mode = |mode| {
			fs::set_permissions(folder.join(".git/gooey/undo"), fs::Permissions::from_mode(mode))
				.expect("a mode that can be set")
		};
		mode(0o500);
		let refused = sandbox.apply(&folder, Sandbox::discard(&["unstaged"], Upto::Commit));
		mode(0o700);
		assert!(matches!(refused, Err(GitError::Journal(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_edit_of_the_discarded_file_during_the_undo_is_not_overwritten() {
		// an editor saves the file that the undo is about to write, while the undo asks git which files it was
		// told not to look at, which is after the undo has looked whether anything changed
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'ls-files -v -z') [ -e ../undoing ] && printf 'saved meanwhile\\n' > file;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("during the undo", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"earlier\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::write(sandbox.root().join("undoing"), b"").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{undone:?}");
	}

	#[test]
	fn put_working_copy_back_test_files_it_did_not_write_are_not_read_again_after_it_wrote() {
		// with thousands of other changed files, one more look at all of them is seconds that i wait for
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *restore*) : > ../written;; *) [ -e ../written ] && printf '%s\\n' \"$*\" >> ../asked;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("one of many", &[("file", b"1\n"), ("unrelated", b"1\n")]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		fs::write(folder.join("unrelated"), b"changed\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		for left_by_the_discard in ["written", "asked"] {
			fs::remove_file(sandbox.root().join(left_by_the_discard)).expect("the discard ran");
		}
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in file"))));
		assert_eq!(Sandbox::read(&folder, "file"), "changed\n");
		let asked = fs::read_to_string(sandbox.root().join("asked")).expect("git was asked");
		let about_all = asked
			.lines()
			.filter(|command| command.contains("unrelated") || command.contains("stash create"))
			.collect::<Vec<_>>();
		assert_eq!(about_all, Vec::<&str>::new());
	}

	#[test]
	fn discard_test_file_is_written_under_the_rules_that_are_discarded_with_it() {
		for upto in [Upto::Index, Upto::Commit] {
			for (attributes, on_disk) in [
				("+page text eol=crlf\n", &b"ONE\r\ntwo\r\n"[..]),
				("+page working-tree-encoding=UTF-16\n", b"\xff\xfeA\0\n\0"),
			] {
				let sandbox = Sandbox::new();
				let folder = sandbox.committed("rules go", &[(".gitattributes", b"\n"), ("+page", b"one\ntwo\n")]);
				fs::write(folder.join(".gitattributes"), attributes).expect("written");
				fs::write(folder.join("+page"), on_disk).expect("written");
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
				assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
				// as the commit has it, and not as the rule that went with it would have had git write it
				assert_eq!(fs::read(folder.join("+page")).expect("readable"), b"one\ntwo\n", "{upto:?} {attributes}");
				assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{upto:?} {attributes}");
			}
		}
	}

	#[test]
	fn looks_at_test_hidden_file_in_a_folder_that_this_disk_has_under_other_letters_is_not_overwritten() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("folder in other letters");
		fs::create_dir(folder.join("Deep")).expect("a folder");
		sandbox.commit(&folder, "Deep/clean", "committed\n");
		// the index gets the file under a folder in small letters, which is the same folder on this disk
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "Deep/clean"]);
		sandbox.git(&folder, &["add", "deep/clean"]);
		assert_eq!(sandbox.text(&folder, &["ls-files"]), "deep/clean", "the test needs the small letters in the index");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "deep/clean"]);
		fs::write(folder.join("deep/clean"), b"nowhere else\n").expect("written");
		for named in ["Deep", "Deep/clean"] {
			let discarded = sandbox.apply(&folder, Sandbox::discard(&[named], Upto::Commit));
			assert_eq!(Sandbox::read(&folder, "deep/clean"), "nowhere else\n", "{named}: {discarded:?}");
			assert_eq!(discarded, Err(GitError::CanNotBeSaved(PathBuf::from("deep/clean"))), "{named}");
		}
	}

	#[test]
	fn looks_at_test_hidden_file_where_a_name_in_other_letters_needs_a_folder_is_not_destroyed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("file over folder in other letters");
		fs::create_dir(folder.join("thing")).expect("a folder");
		sandbox.commit(&folder, "thing/inside", "committed\n");
		// a file in capital letters takes the place of the folder, in the index too, and git is told not to look
		fs::remove_dir_all(folder.join("thing")).expect("removed");
		fs::write(folder.join("Thing"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		assert_eq!(sandbox.text(&folder, &["ls-files"]), "Thing", "the test needs the capital letter in the index");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "Thing"]);
		fs::write(folder.join("Thing"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::discard(&["thing/inside"], Upto::Commit));
		assert_eq!(sandbox.snapshot(&folder), start, "{refused:?}");
		assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("Thing"))));
	}

	#[test]
	fn looks_at_test_hidden_file_beside_a_file_that_is_gone_is_not_in_its_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("beside a gone file");
		fs::create_dir(folder.join("deep")).expect("a folder");
		fs::write(folder.join("deep/hidden"), b"committed\n").expect("written");
		sandbox.commit(&folder, "deep/gone", "committed\n");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "deep/hidden"]);
		fs::write(folder.join("deep/hidden"), b"nowhere else\n").expect("written");
		// the name that is written leads nowhere on this disk, and that is not where its folder is
		fs::remove_file(folder.join("deep/gone")).expect("removed");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["deep/gone"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "deep/gone"), "committed\n");
		assert_eq!(Sandbox::read(&folder, "deep/hidden"), "nowhere else\n");
	}

	#[test]
	fn put_working_copy_back_test_undo_that_stopped_after_a_file_that_left_the_index_can_be_tried_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("beside again");
		fs::create_dir(folder.join("folder")).expect("a folder");
		fs::write(folder.join("folder/inside"), b"1\n").expect("written");
		sandbox.commit(&folder, "beside", "1\n");
		// git is to stop tracking one file, which stays on disk with a change, and another file is only changed
		fs::write(folder.join("beside"), b"kept\n").expect("written");
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "beside"]);
		fs::write(folder.join("folder/inside"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let mode = |mode| {
			fs::set_permissions(folder.join("folder"), fs::Permissions::from_mode(mode)).expect("a mode that can be set")
		};
		mode(0o555);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		mode(0o755);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// the first try gave the file back that git no longer tracks, and it is in the way of nothing
		assert_eq!(Sandbox::read(&folder, "beside"), "kept\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_files_changed_since_make_the_entry_stale_also_after_git_has_cleaned_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("cleaned up since");
		sandbox.commit(&folder, "earlier", "1\n");
		fs::write(folder.join("earlier"), b"staged\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("earlier")])), Ok(Done::Quietly));
		// another file stays changed, so what the discard leaves is in no commit
		fs::write(folder.join("both"), b"changed\n").expect("written");
		fs::write(folder.join("unstaged"), b"changed\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::write(folder.join("clean"), b"new work\n").expect("written");
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Discard changes in both")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		// and the entry is out of the way of the one before it
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage earlier"))));
	}

	#[test]
	fn put_working_copy_back_test_file_given_what_was_staged_by_hand_makes_the_entry_stale() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("by hand");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// what was staged, typed again, which is not what an undo gives the file: that had more on top
		fs::write(folder.join("both"), b"one\nTWO staged\nthree\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Discard changes in both")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	impl Sandbox {
		/// a git that stops, while a mark is there, the moment an undo has it put the index back, which is after
		/// the undo has given the files what they held, as when the app is killed there
		const STOPPED_BEFORE_THE_INDEX: &'static str =
			"case \"$*\" in read-tree\\ -i\\ -m\\ *) [ -e ../stopped ] && exit 1;; esac\nexec git \"$@\"";

		/// a repository with a file whose output a filter keeps from git, with something staged and more on top,
		/// where git knows the file from a commit or only since it was staged
		fn with_output(&self, committed: bool) -> PathBuf {
			self.with_my_config(Self::WITHOUT_OUTPUT);
			let attributes = b"file filter=without-output\n";
			let folder = self.committed("output", &[(".gitattributes", attributes)]);
			if committed {
				self.commit(&folder, "file", "old code\noutput 0\n");
			}
			fs::write(folder.join("file"), b"code\noutput 1\n").expect("written");
			self.git(&folder, &["add", "file"]);
			fs::write(folder.join("file"), b"CODE\noutput 2\n").expect("written");
			folder
		}

		/// discards a file and takes that back up to the moment where the index would come back
		fn stopped_before_the_index(&self, folder: &Path, file: &str) {
			let discarded = self.apply(folder, Self::discard(&[file], Upto::Commit));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			let stopped = self.root().join("stopped");
			fs::write(&stopped, b"").expect("written");
			let refused = self.apply(folder, Action::Undo(None));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			fs::remove_file(&stopped).expect("removed");
		}
	}

	#[test]
	fn put_working_copy_back_test_undo_that_stopped_before_the_index_was_back_can_be_tried_again() {
		let sandbox = Sandbox::with_program(Sandbox::STOPPED_BEFORE_THE_INDEX);
		let folder = sandbox.with_changes("undo stopped");
		let start = sandbox.snapshot(&folder);
		sandbox.stopped_before_the_index(&folder, "both");
		// the file holds what it held, and what was staged is not staged yet and never was in the file
		assert_eq!(Sandbox::read(&folder, "both"), "one\nTWO staged\nthree\nfour on top\n");
		assert_eq!(sandbox.staged(&folder, "both"), b"one\ntwo\nthree\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in both"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_file_that_a_stopped_undo_brought_back_is_not_in_the_way_of_the_next_try() {
		// a file that was staged as new is one that git doesn't track while the index is not back
		for (committed, status) in [(true, " M file"), (false, "?? file")] {
			let sandbox = Sandbox::with_program(Sandbox::STOPPED_BEFORE_THE_INDEX);
			let folder = sandbox.with_output(committed);
			let start = sandbox.snapshot(&folder);
			sandbox.stopped_before_the_index(&folder, "file");
			assert_eq!(Sandbox::read(&folder, "file"), "CODE\noutput 2\n");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), status);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Discard changes in file"))),
				"{committed}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{committed}");
		}
	}

	#[test]
	fn put_working_copy_back_test_later_edit_of_a_file_that_a_stopped_undo_brought_back_is_not_overwritten() {
		let stale = GitError::UndoStale(String::from("Discard changes in file"));
		let in_the_way = GitError::UntrackedInTheWay(PathBuf::from("file"));
		for (committed, refusal) in [(true, stale), (false, in_the_way)] {
			let sandbox = Sandbox::with_program(Sandbox::STOPPED_BEFORE_THE_INDEX);
			let folder = sandbox.with_output(committed);
			sandbox.stopped_before_the_index(&folder, "file");
			// to git the file still holds what the undo gave it
			let later = "CODE\noutput typed since\n";
			fs::write(folder.join("file"), later).expect("written");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(Sandbox::read(&folder, "file"), later, "{undone:?}");
			assert_eq!(undone, Err(refusal), "{committed}");
		}
	}

	#[test]
	fn put_working_copy_back_test_undo_that_stopped_between_the_bytes_of_two_files_can_be_tried_again() {
		// one file gets a second name the moment git has written it, and a file with two names is not written in
		// place, so the undo stops when the file before it has its bytes back and this one has not
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore*--source\\ *) git \"$@\"; status=$?; [ -e ../stopped ] && ln other ../second; exit $status;; esac\nexec git \"$@\"",
		);
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox.committed(
			"bytes of one",
			&[
				(".gitattributes", b"file filter=without-output\nother filter=without-output\n"),
				("file", b"code\noutput\n"),
				("other", b"code\noutput\n"),
			],
		);
		let on_disk = "CODE\noutput of a long run\n";
		for name in ["file", "other"] {
			fs::write(folder.join(name), on_disk).expect("written");
		}
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file", "other"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let stopped = sandbox.root().join("stopped");
		fs::write(&stopped, b"").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::HardLinked));
		assert_eq!(Sandbox::read(&folder, "file"), on_disk);
		assert_eq!(Sandbox::read(&folder, "other"), "CODE\noutput\n");
		fs::remove_file(&stopped).expect("removed");
		fs::remove_file(sandbox.root().join("second")).expect("removed");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Discard changes in 2 files")))
		);
		for name in ["file", "other"] {
			assert_eq!(Sandbox::read(&folder, name), on_disk, "{name}");
		}
	}

	#[test]
	fn put_working_copy_back_test_hook_that_fails_after_a_new_file_came_back_does_not_make_it_a_failure() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("hook and a new file");
		// git doesn't track the file yet at the moment at which the undo has written it
		fs::write(folder.join("new"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		let start = sandbox.snapshot(&folder);
		Sandbox::with_hook(&folder, "post-checkout", "exit 2");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_rules_that_an_editor_saves_between_the_rounds_are_not_written_again_by_it_or_by_its_undo() {
		// what git says about the files after the discard and after its undo, where one file differs from the
		// commit in the index alone
		let cases = [(Upto::Index, " M .gitattributes\nM  staged"), (Upto::Commit, " M .gitattributes")];
		for (upto, discarded) in cases {
			for undoing in [false, true] {
				// an editor saves the rules while a mark is there, right after git wrote them in their own round
				let sandbox = Sandbox::with_program(
					"case \"$*\" in restore\\ *) git \"$@\"; status=$?; [ -e ../armed ] && rm ../armed && printf 'saved meanwhile\\n' > .gitattributes; exit $status;; esac\nexec git \"$@\"",
				);
				let files: [(&str, &[u8]); 3] = [(".gitattributes", b"\n"), ("file", b"1\n"), ("staged", b"1\n")];
				let folder = sandbox.committed("rounds", &files);
				fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
				fs::write(folder.join("file"), b"2\n").expect("written");
				fs::write(folder.join("staged"), b"2\n").expect("written");
				sandbox.git(&folder, &["add", "staged"]);
				fs::write(folder.join("staged"), b"1\n").expect("written");
				let armed = sandbox.root().join("armed");
				if !undoing {
					fs::write(&armed, b"").expect("written");
				}
				let done = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
				assert!(matches!(done, Ok(Done::Discarded(_))), "{upto:?}: {done:?}");
				let mut left = discarded;
				if undoing {
					fs::write(&armed, b"").expect("written");
					assert_eq!(
						sandbox.apply(&folder, Action::Undo(None)),
						Ok(Done::Undone(String::from("Discard changes in ."))),
						"{upto:?}"
					);
					left = " M .gitattributes\n M file\nMM staged";
				}
				assert!(!armed.exists(), "{upto:?} {undoing}: no rules were written");
				assert_eq!(Sandbox::read(&folder, ".gitattributes"), "saved meanwhile\n", "{upto:?} {undoing}");
				// every other file went or came back all the same
				assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), left, "{upto:?} {undoing}");
			}
		}
	}

	impl Sandbox {
		/// a sandbox whose git does something in the folder of the repository right after one `git restore`: the
		/// one that follows the making of a mark, which goes with it
		/// with rules among the files, the first `git restore` of a discard and of its undo writes the rules, in a
		/// round of their own
		fn after_a_round(meanwhile: &str) -> Self {
			Self::with_program(&format!(
				"case \"$*\" in restore\\ *) git \"$@\"; status=$?; [ -e ../armed ] && rm ../armed && {{ {meanwhile}; }}; exit $status;; esac\nexec git \"$@\""
			))
		}

		fn arm(&self) {
			fs::write(self.root().join("armed"), b"").expect("written");
		}

		fn is_armed(&self) -> bool {
			self.root().join("armed").exists()
		}

		/// a repository with rules that changed, a file that changed, a file that is gone from disk, a file that
		/// was staged as new and is gone from disk, and a staged folder that makes room for a file of the commit
		fn with_rules_and_room_to_make(&self) -> PathBuf {
			let files: [(&str, &[u8]); 4] =
				[(".gitattributes", b"\n"), ("changed", b"1\n"), ("file", b"1\n"), ("thing", b"1\n")];
			let folder = self.committed("between rounds", &files);
			fs::remove_file(folder.join("thing")).expect("removed");
			fs::create_dir(folder.join("thing")).expect("a folder");
			fs::write(folder.join("thing/x"), b"mine\n").expect("written");
			fs::write(folder.join("new"), b"new\n").expect("written");
			self.git(&folder, &["add", "--all"]);
			fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
			fs::write(folder.join("changed"), b"2\n").expect("written");
			fs::remove_file(folder.join("file")).expect("removed");
			fs::remove_file(folder.join("new")).expect("removed");
			folder
		}

		/// what stands at a name: where a link leads, or what a file holds
		fn what_stands(folder: &Path, name: &str) -> String {
			match folder.join(name).read_link() {
				Ok(leads_to) => leads_to.to_string_lossy().into_owned(),
				Err(_) => Self::read(folder, name),
			}
		}
	}

	#[test]
	fn discard_test_file_that_an_editor_saves_between_the_rounds_is_not_written_over_by_it_or_by_its_undo() {
		for upto in [Upto::Index, Upto::Commit] {
			// an editor saves a file right after git wrote the rules in their own round, and before the round of
			// that file has started
			let sandbox = Sandbox::after_a_round("printf 'saved meanwhile\\n' > file");
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
			let folder = sandbox.committed("saved between rounds", &files);
			fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
			fs::write(folder.join("file"), b"2\n").expect("written");
			sandbox.arm();
			assert_eq!(
				sandbox.apply(&folder, Sandbox::discard(&["."], upto)),
				Err(GitError::WrittenMeanwhile(PathBuf::from("file"))),
				"{upto:?}"
			);
			assert!(!sandbox.is_armed(), "{upto:?}: no rules were written");
			assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{upto:?}");
			// the rules went before the save could be seen
			assert_eq!(Sandbox::read(&folder, ".gitattributes"), "\n", "{upto:?}");
			// an undo is offered for the rules, and takes the save for written since and not for what the discard
			// left, so it writes no older content over it, and what the discard threw away is kept: its entry and
			// the folder of its copies
			let title = String::from("Discard changes in .");
			assert_eq!(sandbox.undoable(&folder), Ok(Some(title.clone())), "{upto:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(title)), "{upto:?}");
			assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{upto:?}");
			let kept = fs::read_dir(folder.join(".git/gooey/undo")).expect("a folder");
			assert_eq!(kept.count(), 2, "{upto:?}");
		}
	}

	#[test]
	fn apply_test_change_ends_with_what_was_allowed_as_it_began_and_can_be_undone() {
		// another window takes the permission back between two rounds, each of which has git run the program
		let sandbox = Sandbox::after_a_round(&Sandbox::waits_for(Path::new("../goes on")));
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"* filter=mine\n"), ("file", b"1\n")];
		let folder = sandbox.committed("taken back", &files);
		sandbox.set(&folder, "filter.mine.clean", "cat");
		fs::write(folder.join(".gitattributes"), b"* filter=mine\n# mine\n").expect("written");
		fs::write(folder.join("file"), b"2\n").expect("written");
		let runner = Arc::clone(sandbox.runner());
		let asked = smol::block_on(Repository::open(&folder, Arc::clone(&runner), &[]));
		let Err(GitError::NamesPrograms(asked)) = asked else {
			panic!("no question");
		};
		let allowed = vec![asked];
		let repository = smol::block_on(Repository::open(&folder, runner, &allowed));
		let repository = repository.expect("allowed");
		let start = sandbox.snapshot(&folder);
		let discard = || repository.apply(Sandbox::discard(&["."], Upto::Commit));
		sandbox.arm();
		let discarded = thread::scope(|scope| {
			let discarding = scope.spawn(|| smol::block_on(discard()));
			while sandbox.is_armed() && !discarding.is_finished() {
				thread::sleep(Duration::from_millis(5));
			}
			repository.allow(Vec::new());
			fs::write(sandbox.root().join("goes on"), b"").expect("written");
			discarding.join().expect("an answer")
		});
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "file"), "1\n");
		let undone = smol::block_on(repository.apply(Action::Undo(None)));
		assert!(matches!(undone, Err(GitError::NamesPrograms(_))), "{undone:?}");
		repository.allow(allowed.clone());
		let undone = smol::block_on(repository.apply(Action::Undo(None)));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		// one that still waits for another change has not begun
		let alone = smol::block_on(repository.alone()).expect("nobody else");
		let refused = thread::scope(|scope| {
			let discarding = scope.spawn(|| smol::block_on(discard()));
			thread::sleep(Duration::from_millis(200));
			repository.allow(Vec::new());
			drop(alone);
			discarding.join().expect("an answer")
		});
		assert!(matches!(refused, Err(GitError::NamesPrograms(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn restore_files_test_file_that_an_editor_saves_between_the_rounds_of_an_undo_stops_it_and_the_entry_stays() {
		for upto in [Upto::Index, Upto::Commit] {
			// an editor saves a file right after the undo had git write the rules in their own round
			let sandbox = Sandbox::after_a_round("printf 'saved meanwhile\\n' > file");
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
			let folder = sandbox.committed("saved between rounds of an undo", &files);
			fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
			fs::write(folder.join("file"), b"2\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{upto:?}: {discarded:?}");
			sandbox.arm();
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::WrittenMeanwhile(PathBuf::from("file"))),
				"{upto:?}"
			);
			assert!(!sandbox.is_armed(), "{upto:?}: no rules were written");
			assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{upto:?}");
			// the rules are back, and the entry is still the one place that holds what the file held
			assert_eq!(Sandbox::read(&folder, ".gitattributes"), "# mine\n", "{upto:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Discard changes in ."))), "{upto:?}");
			// with the save moved away, the undo ends
			let moved = sandbox.root().join("moved");
			fs::rename(folder.join("file"), &moved).expect("moved");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Discard changes in ."))),
				"{upto:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
			assert_eq!(fs::read(&moved).expect("readable"), b"saved meanwhile\n", "{upto:?}");
		}
	}

	#[test]
	fn unwritten_since_test_file_that_appears_or_is_saved_in_a_folder_between_the_rounds_is_not_destroyed() {
		let saved = "printf 'saved meanwhile\\n' >";
		let cases = [
			// a file that has a copy
			(Upto::Index, format!("{saved} changed"), "changed"),
			(Upto::Commit, format!("{saved} changed"), "changed"),
			// a file that was gone from disk and has none
			(Upto::Index, format!("{saved} file"), "file"),
			(Upto::Commit, format!("{saved} file"), "file"),
			// a file in a folder that makes room for a file of the commit, where the name of that file stands for
			// all that the folder holds
			(Upto::Commit, format!("{saved} thing/x"), "thing/x"),
			// a link, which has no bytes that a copy could name
			(Upto::Index, String::from("ln -s 'saved meanwhile' file"), "file"),
			(Upto::Commit, String::from("ln -s 'saved meanwhile' file"), "file"),
			// a save beside something new that git doesn't track is said as the save that it is
			(Upto::Commit, format!("{saved} thing/new; {saved} changed"), "changed"),
		];
		for (upto, meanwhile, written) in cases {
			let sandbox = Sandbox::after_a_round(&meanwhile);
			let folder = sandbox.with_rules_and_room_to_make();
			sandbox.arm();
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
			assert!(!sandbox.is_armed(), "{upto:?} {meanwhile}: no rules were written");
			assert_eq!(
				Sandbox::what_stands(&folder, written).trim_end(),
				"saved meanwhile",
				"{upto:?} {meanwhile}: {discarded:?}"
			);
			assert_eq!(discarded, Err(GitError::WrittenMeanwhile(PathBuf::from(written))), "{upto:?} {meanwhile}");
			// the rules went before that, and nothing else did
			assert_eq!(Sandbox::read(&folder, ".gitattributes"), "\n", "{upto:?} {meanwhile}");
			assert_eq!(
				Sandbox::read(&folder, "thing/x").trim_end(),
				if written == "thing/x" { "saved meanwhile" } else { "mine" },
				"{upto:?} {meanwhile}"
			);
			// no undo takes what was written for what the discard left, and only the rules come back
			// the file that was gone before the discard is none that the undo writes
			let title = String::from("Discard changes in .");
			let expected = match written {
				"file" => Ok(Done::Undone(title)),
				_ => Err(GitError::UndoStale(title)),
			};
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), expected, "{upto:?} {meanwhile}");
			assert_eq!(Sandbox::what_stands(&folder, written).trim_end(), "saved meanwhile", "{upto:?} {meanwhile}");
		}
	}

	#[test]
	fn unwritten_since_test_link_and_submodule_that_nobody_touched_between_the_rounds_go_and_come_back() {
		for committed in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_submodule_added(committed);
			let link = folder.join("link");
			symlink("file", &link).expect("a link");
			sandbox.commit(&folder, ".gitattributes", "\n");
			// rules among the changes make two rounds, and the second one names a link that leads elsewhere now,
			// and a submodule that has a new commit, which is staged, and work in a file
			fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
			fs::remove_file(&link).expect("removed");
			symlink("elsewhere", &link).expect("a link");
			sandbox.commit(&folder.join("inner"), "file", "2\n");
			sandbox.git(&folder, &["add", "inner"]);
			fs::write(folder.join("inner/file"), b"work in the submodule\n").expect("written");
			let start = sandbox.snapshot(&folder);
			for upto in [Upto::Index, Upto::Commit] {
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
				assert!(matches!(discarded, Ok(Done::Discarded(_))), "{committed} {upto:?}: {discarded:?}");
				assert_eq!(Sandbox::what_stands(&folder, "link"), "file", "{committed} {upto:?}");
				assert_eq!(Sandbox::read(&folder, "inner/file"), "work in the submodule\n", "{committed} {upto:?}");
				assert_eq!(
					sandbox.apply(&folder, Action::Undo(None)),
					Ok(Done::Undone(String::from("Discard changes in ."))),
					"{committed} {upto:?}"
				);
				assert_eq!(sandbox.snapshot(&folder), start, "{committed} {upto:?}");
			}
		}
	}

	#[test]
	fn unblocked_since_test_file_that_appears_between_the_rounds_where_git_would_clear_a_folder_is_not_destroyed() {
		let saved = "printf 'saved meanwhile\\n' >";
		let cases = [
			// in a folder that makes room for a file of the commit
			(format!("{saved} thing/new"), "thing/new"),
			// in a new folder under the name of a file that was gone from disk
			(format!("mkdir file && {saved} file/new"), "file/new"),
		];
		for (meanwhile, arrived) in cases {
			let sandbox = Sandbox::after_a_round(&meanwhile);
			let folder = sandbox.with_rules_and_room_to_make();
			sandbox.arm();
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
			assert!(!sandbox.is_armed(), "{arrived}: no rules were written");
			assert_eq!(Sandbox::read(&folder, arrived), "saved meanwhile\n", "{arrived}: {discarded:?}");
			let refusal = Err(GitError::UntrackedInTheWay(PathBuf::from(arrived)));
			assert_eq!(discarded, refusal, "{arrived}");
			// the rules went before that, and an undo takes them back without a hand on what git doesn't track
			assert_eq!(Sandbox::read(&folder, ".gitattributes"), "\n", "{arrived}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Discard changes in ."))),
				"{arrived}"
			);
			assert_eq!(Sandbox::read(&folder, ".gitattributes"), "# mine\n", "{arrived}");
			assert_eq!(Sandbox::read(&folder, arrived), "saved meanwhile\n", "{arrived}");
		}
	}

	#[test]
	fn discard_test_folder_that_appears_between_the_rounds_under_the_name_of_a_staged_file_that_was_gone_stays() {
		// git has nothing to write under the name of a file that was staged as new and is gone from disk, and only
		// takes the name out of the index, so no look between the rounds asks about a folder that arrives there
		let sandbox = Sandbox::after_a_round("mkdir new && printf 'saved meanwhile\\n' > new/new");
		let folder = sandbox.with_rules_and_room_to_make();
		sandbox.arm();
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(!sandbox.is_armed(), "no rules were written");
		assert_eq!(Sandbox::read(&folder, "new/new"), "saved meanwhile\n");
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(Sandbox::read(&folder, "new/new"), "saved meanwhile\n");
	}

	#[test]
	fn restore_files_test_file_that_appears_between_the_rounds_of_an_undo_where_git_would_clear_a_folder_is_not_destroyed()
	 {
		// somebody puts a file into a folder right after the undo had git write the rules, and the next round
		// would clear the folder for a file that was staged in its place
		let sandbox = Sandbox::after_a_round("printf 'saved meanwhile\\n' > thing/new");
		let folder = sandbox.repository("appears in an undo");
		fs::create_dir(folder.join("thing")).expect("a folder");
		fs::write(folder.join("thing/x"), b"committed\n").expect("written");
		sandbox.commit(&folder, ".gitattributes", "\n");
		fs::remove_dir_all(folder.join("thing")).expect("removed");
		fs::write(folder.join("thing"), b"staged\n").expect("written");
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		sandbox.arm();
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UntrackedInTheWay(PathBuf::from("thing/new")))
		);
		assert!(!sandbox.is_armed(), "no rules were written");
		assert_eq!(Sandbox::read(&folder, "thing/new"), "saved meanwhile\n");
		// the rules are back, and with the file moved away the undo ends
		assert_eq!(Sandbox::read(&folder, ".gitattributes"), "# mine\n");
		fs::remove_file(folder.join("thing/new")).expect("removed");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn in_the_way_of_test_second_name_of_a_file_in_a_folder_that_the_undo_clears_is_not_destroyed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("second name in an undo");
		fs::create_dir(folder.join("d")).expect("a folder");
		sandbox.commit(&folder, "d/tracked", "committed\n");
		fs::remove_dir_all(folder.join("d")).expect("removed");
		fs::write(folder.join("d"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// git doesn't know this name, and the undo has git clear the folder for the file that was staged
		fs::hard_link(folder.join("d/tracked"), folder.join("d/local")).expect("a second name");
		let left = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), left, "{undone:?}");
		assert_eq!(undone, Err(GitError::UntrackedInTheWay(PathBuf::from("d/local"))));
	}

	#[test]
	fn unwritten_since_test_file_that_is_gone_between_the_rounds_of_an_undo_still_comes_back() {
		// somebody removes the file while a mark is there, right after the undo had git write the rules, and a file
		// that is gone holds nothing that could be written over
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore\\ *) git \"$@\"; status=$?; [ -e ../armed ] && rm ../armed file; exit $status;; esac\nexec git \"$@\"",
		);
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
		let folder = sandbox.committed("gone between rounds", &files);
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		fs::write(folder.join("file"), b"2\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let armed = sandbox.root().join("armed");
		fs::write(&armed, b"").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert!(!armed.exists(), "no rules were written");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn unwritten_since_test_file_renamed_in_its_letters_alone_comes_back_together_with_the_rules() {
		// the undo has a copy of the file under the name that the index has for it by then, and writes it under
		// the name that it had before, which this disk leads to the same file
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("File", b"committed\n")];
		let folder = sandbox.committed("letters and rules", &files);
		sandbox.git(&folder, &["mv", "File", "file"]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "File"), "committed\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_what_is_staged_alone_goes_too_where_rules_are_discarded_with_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged alone", &[(".gitattributes", b"\n")]);
		// with rules among them, the files go to git by their names, and git lists no name for a file that was
		// staged as new and is gone from disk
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		fs::write(folder.join("gone"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "gone"]);
		fs::remove_file(folder.join("gone")).expect("removed");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
	}

	#[test]
	fn discard_test_file_and_folder_that_swapped_places_go_back_and_come_back() {
		// with rules among the files, every file goes to git by its own name, and git takes the name of a file
		// for all that a folder of that name holds
		// and with a hook that fails after git wrote, the app looks itself whether every file is as git writes it
		let cases = [(false, false), (true, false), (false, true)];
		for (rules, hook) in cases {
			for [committed, staged] in [["thing/x", "thing"], ["thing", "thing/x"]] {
				let sandbox = Sandbox::new();
				let folder = sandbox.repository("swapped");
				let write = |name: &str, content: &str| {
					let file = folder.join(name);
					fs::create_dir_all(file.parent().expect("a folder")).expect("a folder");
					fs::write(file, content).expect("written");
				};
				write(".gitattributes", "\n");
				write(committed, "committed\n");
				sandbox.git(&folder, &["add", "--all"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
				match committed {
					"thing" => fs::remove_file(folder.join("thing")).expect("removed"),
					_ => fs::remove_dir_all(folder.join("thing")).expect("removed"),
				}
				write(staged, "staged\n");
				if rules {
					write(".gitattributes", "# mine\n");
				}
				sandbox.git(&folder, &["add", "--all"]);
				let start = sandbox.snapshot(&folder);
				if hook {
					Sandbox::with_hook(&folder, "post-checkout", "exit 2");
				}
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
				assert!(matches!(discarded, Ok(Done::Discarded(_))), "{rules} {hook} {committed}: {discarded:?}");
				assert_eq!(Sandbox::read(&folder, committed), "committed\n", "{rules} {hook} {committed}");
				assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{rules} {hook} {committed}");
				assert_eq!(
					sandbox.apply(&folder, Action::Undo(None)),
					Ok(Done::Undone(String::from("Discard changes in ."))),
					"{rules} {hook} {committed}"
				);
				assert_eq!(sandbox.snapshot(&folder), start, "{rules} {hook} {committed}");
			}
		}
	}

	#[test]
	fn put_working_copy_back_test_hook_that_fails_after_a_new_link_came_back_does_not_make_it_a_failure() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("hook and a new link");
		// git doesn't track the link yet at the moment at which the undo has written it
		symlink("both", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "link"]);
		let start = sandbox.snapshot(&folder);
		Sandbox::with_hook(&folder, "post-checkout", "exit 2");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_new_link_that_a_stopped_undo_brought_back_is_not_in_the_way_of_the_next_try() {
		let sandbox = Sandbox::with_program(Sandbox::STOPPED_BEFORE_THE_INDEX);
		let folder = sandbox.with_changes("link and tried again");
		symlink("both", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "link"]);
		let start = sandbox.snapshot(&folder);
		sandbox.stopped_before_the_index(&folder, ".");
		// the link is back, and git doesn't track it while the index is not
		assert_eq!(fs::read_link(folder.join("link")).expect("a link"), Path::new("both"));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_link_that_somebody_made_where_a_new_link_was_is_not_overwritten() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("link in the way");
		symlink("both", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "link"]);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// a link to another place is not the link that the undo gives back
		symlink("unstaged", folder.join("link")).expect("a link");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UntrackedInTheWay(PathBuf::from("link"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn replace_test_name_never_holds_a_part_of_the_file_and_nothing_else_is_written() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("folder");
		fs::create_dir(&folder).expect("a folder");
		let file = folder.join("file");
		fs::write(&file, b"as git wrote it\n").expect("written");
		Sandbox::make_executable(&file);
		// who opened the file before reads all that it held, so nothing ever cut it short
		let mut opened = File::open(&file).expect("opened");
		let replace = |file: &Path| {
			smol::block_on(Repository::replace(Path::new(""), file, b"exact\r\n".to_vec(), None, Glance::at(file)))
		};
		assert_eq!(replace(&file), Ok(()));
		let mut held = Vec::new();
		opened.read_to_end(&mut held).expect("readable");
		assert_eq!(held, b"as git wrote it\n");
		assert_eq!(fs::read(&file).expect("readable"), b"exact\r\n");
		let mode = |file: &Path| fs::metadata(file).expect("there").permissions().mode() & 0o777;
		assert_eq!(mode(&file), 0o755);
		// a link is not followed and stays, and a file that is gone is not made
		let outside = sandbox.root().join("outside");
		fs::write(&outside, b"outside\n").expect("written");
		let link = folder.join("link");
		symlink(&outside, &link).expect("a link");
		let written = replace(&link);
		assert!(matches!(written, Err(GitError::FileUnwritable(_))), "{written:?}");
		assert_eq!(fs::read(&outside).expect("readable"), b"outside\n");
		assert_eq!(fs::read_link(&link).expect("a link"), outside);
		let written = replace(&folder.join("gone"));
		assert!(matches!(written, Err(GitError::FileUnwritable(_))), "{written:?}");
		// a file that somebody gave a second name is theirs
		fs::write(&outside, b"twice\n").expect("written");
		let second = folder.join("second");
		fs::hard_link(&outside, &second).expect("a second name");
		assert_eq!(replace(&second), Err(GitError::HardLinked));
		assert_eq!(fs::read(&second).expect("readable"), b"twice\n");
		// and nothing is left beside the files, whether the content went in or not
		let names = fs::read_dir(&folder).expect("a folder");
		let mut names = names.map(|name| name.expect("a name").file_name()).collect::<Vec<_>>();
		names.sort();
		assert_eq!(names, ["file", "link", "second"]);
	}

	#[test]
	fn replace_test_draft_that_a_stopped_write_left_is_not_in_the_way() {
		let sandbox = Sandbox::new();
		let outside = sandbox.root().join("outside");
		fs::write(&outside, b"outside\n").expect("written");
		// what a write that was stopped left beside the file, and a link that somebody put under that name
		// nothing tells either from a file of mine, so both stay as they are
		for plants_a_link in [false, true] {
			let folder = sandbox.root().join(format!("folder {plants_a_link}"));
			fs::create_dir(&folder).expect("a folder");
			let file = folder.join("file");
			fs::write(&file, b"as git wrote it\n").expect("written");
			let draft = folder.join(".gooey-unfinished");
			match plants_a_link {
				true => symlink(&outside, &draft).expect("a link"),
				false => fs::write(&draft, b"half of what a write was to").expect("written"),
			}
			let replaced =
				smol::block_on(Repository::replace(Path::new(""), &file, b"exact\r\n".to_vec(), None, Glance::at(&file)));
			assert_eq!(replaced, Ok(()), "{plants_a_link}");
			assert_eq!(fs::read(&file).expect("readable"), b"exact\r\n");
			assert_eq!(fs::read(&outside).expect("readable"), b"outside\n");
			assert_eq!(Sandbox::names_in(&folder), [".gooey-unfinished", "file"], "{plants_a_link}");
			match plants_a_link {
				true => assert_eq!(fs::read_link(&draft).expect("a link"), outside),
				false => assert_eq!(fs::read(&draft).expect("readable"), b"half of what a write was to"),
			}
		}
	}

	#[test]
	fn replace_test_what_is_mine_under_the_names_of_the_draft_stays_whether_the_content_goes_in_or_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("folder");
		// a folder of mine under the first name, and a file of mine under the second
		fs::create_dir_all(folder.join(".gooey-unfinished")).expect("folders");
		fs::write(folder.join(".gooey-unfinished/mine"), b"mine\n").expect("written");
		fs::write(folder.join(".gooey-unfinished-1"), b"mine too\n").expect("written");
		fs::write(folder.join("file"), b"as git wrote it\n").expect("written");
		let seen = Glance::at(&folder.join("file"));
		let replace = || {
			let content = b"exact\n".to_vec();
			smol::block_on(Repository::replace(&folder, Path::new("file"), content, None, seen))
		};
		let mine = || {
			(
				Sandbox::names_in(&folder),
				Sandbox::read(&folder, ".gooey-unfinished/mine"),
				Sandbox::read(&folder, ".gooey-unfinished-1"),
			)
		};
		let start = mine();
		assert_eq!(replace(), Ok(()));
		assert_eq!(Sandbox::read(&folder, "file"), "exact\n");
		assert_eq!(mine(), start);
		// the file is another one by now, so the same write is refused, and it clears away only its own draft
		let refused = GitError::WrittenMeanwhile(PathBuf::from("file"));
		assert_eq!(replace(), Err(refused));
		assert_eq!(Sandbox::read(&folder, "file"), "exact\n");
		assert_eq!(mine(), start);
	}

	#[test]
	fn replace_test_file_that_was_written_or_made_since_it_was_looked_at_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("folder");
		fs::create_dir(&folder).expect("a folder");
		let replace = |name: &str, mode: Option<u32>, seen: Glance| {
			let content = b"from the copy\n".to_vec();
			smol::block_on(Repository::replace(&folder, Path::new(name), content, mode, seen))
		};
		let refused = |name: &str| Err(GitError::WrittenMeanwhile(PathBuf::from(name)));
		// a file that somebody saved since, with as many bytes as before
		fs::write(folder.join("saved"), b"as git wrote it\n").expect("written");
		let seen = Glance::at(&folder.join("saved"));
		fs::write(folder.join("saved"), b"saved meanwhile\n").expect("written");
		assert_eq!(replace("saved", None, seen), refused("saved"));
		assert_eq!(Sandbox::read(&folder, "saved"), "saved meanwhile\n");
		// a file that came where none was, and a file that somebody put in the place of another one
		fs::write(folder.join("made"), b"made meanwhile\n").expect("written");
		assert_eq!(replace("made", Some(0o644), Glance::NOTHING), refused("made"));
		assert_eq!(Sandbox::read(&folder, "made"), "made meanwhile\n");
		fs::write(folder.join("other"), b"moved meanwhile\n").expect("written");
		fs::rename(folder.join("other"), folder.join("saved")).expect("moved");
		assert_eq!(replace("saved", None, seen), refused("saved"));
		assert_eq!(Sandbox::read(&folder, "saved"), "moved meanwhile\n");
		// and nothing is left beside them, while a name where nothing stood and nothing stands gets its file
		assert_eq!(replace("gone", Some(0o600), Glance::NOTHING), Ok(()));
		assert_eq!(Sandbox::read(&folder, "gone"), "from the copy\n");
		assert_eq!(Sandbox::names_in(&folder), ["gone", "made", "saved"]);
	}

	#[test]
	fn replace_test_link_in_the_place_of_a_folder_is_not_followed() {
		let sandbox = Sandbox::new();
		let outside = sandbox.root().join("outside");
		fs::create_dir(&outside).expect("a folder");
		fs::write(outside.join("file"), b"outside\n").expect("written");
		let folder = sandbox.root().join("folder");
		symlink(&outside, &folder).expect("a link");
		let written = smol::block_on(Repository::replace(
			&folder,
			Path::new("file"),
			b"through the link".to_vec(),
			None,
			Glance::at(&folder.join("file")),
		));
		assert!(matches!(written, Err(GitError::FileUnwritable(_))), "{written:?}");
		assert_eq!(fs::read(outside.join("file")).expect("readable"), b"outside\n");
		// and the new file that would take its name is never made behind the link either
		let names = fs::read_dir(&outside).expect("a folder");
		let names = names.map(|name| name.expect("a name").file_name());
		assert_eq!(names.collect::<Vec<_>>(), ["file"]);
	}

	#[test]
	fn put_working_copy_back_test_file_that_git_left_half_written_is_not_taken_for_what_the_undo_gave_it() {
		// a git that writes a part of the file and gives up, as on a disk that is full
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore*--source\\ *) [ -e ../full ] && printf 'on' > file && exit 1;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("half", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"on disk\n").expect("written");
		let Ok(Done::Discarded(number)) = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit)) else {
			panic!("the change is discarded")
		};
		let full = sandbox.root().join("full");
		fs::write(&full, b"").expect("written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(&full).expect("removed");
		// nothing tells the half of a file from what somebody typed, so the next try leaves it alone, and the
		// bytes stay where the entry keeps them
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "file"), "on", "{undone:?}");
		assert_eq!(undone, Err(GitError::UndoStale(String::from("Discard changes in file"))));
		let copy = folder.join(format!(".git/gooey/undo/{number:020}.copies/0"));
		assert_eq!(fs::read(copy).expect("a copy"), b"on disk\n");
	}

	#[test]
	fn put_working_copy_back_test_edit_of_the_discarded_file_while_the_undo_looks_for_what_is_in_its_way_is_not_overwritten()
	 {
		// an editor saves the file while the undo asks git which of the files that stand where it writes are
		// tracked, which is the last thing that the undo asks before it writes
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'ls-files -z') [ -e ../undoing ] && printf 'saved meanwhile\\n' > file;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("in its way", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"earlier\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::write(sandbox.root().join("undoing"), b"").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{undone:?}");
		assert_eq!(undone, Err(GitError::UndoStale(String::from("Discard changes in file"))));
	}

	impl Sandbox {
		/// a repository with one commit and a submodule in it, which is committed too or only staged as new
		fn with_a_submodule_added(&self, committed: bool) -> PathBuf {
			self.with_my_config("[protocol \"file\"]\n\tallow = always\n");
			self.committed("inner", &[("file", b"1\n")]);
			let folder = self.committed("outer", &[("file", b"1\n")]);
			self.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			if committed {
				self.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			}
			folder
		}
	}

	#[test]
	fn put_working_copy_back_test_staged_commit_of_a_submodule_comes_back_with_the_file_beside_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_submodule_added(true);
		// the submodule has a new commit, which is staged, and a file beside it has a change
		sandbox.commit(&folder.join("inner"), "file", "2\n");
		sandbox.git(&folder, &["add", "inner"]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// nothing is staged anymore, and the submodule itself is where it was
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), " M inner");
		// nothing happens in between
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_submodule_that_was_staged_as_new_comes_back_with_the_file_beside_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_submodule_added(false);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// git no longer tracks the submodule, whose folder stays with all it holds
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "?? inner/");
		// nothing happens in between
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_edit_of_a_file_that_git_does_not_track_during_the_last_look_is_not_overwritten() {
		// a file that was staged as new is one that git doesn't track once it is discarded, so no look at the files
		// that git tracks sees an editor save it, as one does here while the undo takes its last look before it
		// writes, which is the second time that the undo has git save the files
		// the file is not there by then, or a first undo that stopped before the index was back has given it back
		for brought_back in [false, true] {
			let sandbox = Sandbox::with_program(
				"case \"$*\" in read-tree\\ -i\\ -m\\ *) [ -e ../stopped ] && exit 1;; *stash\\ create*) [ -e ../looked ] && rm ../looked && printf 'saved meanwhile\\n' > new; [ -e ../undoing ] && mv ../undoing ../looked;; esac\nexec git \"$@\"",
			);
			let folder = sandbox.committed("new meanwhile", &[("file", b"1\n")]);
			fs::write(folder.join("new"), b"earlier\n").expect("written");
			sandbox.git(&folder, &["add", "new"]);
			if brought_back {
				sandbox.stopped_before_the_index(&folder, "new");
				assert_eq!(Sandbox::read(&folder, "new"), "earlier\n");
			} else {
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["new"], Upto::Commit));
				assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
				assert!(!folder.join("new").exists());
			}
			let untracked = if brought_back { "?? new" } else { "" };
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), untracked);
			let [undoing, looked] = ["undoing", "looked"].map(|mark| sandbox.root().join(mark));
			fs::write(&undoing, b"").expect("written");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(
				!undoing.exists() && !looked.exists(),
				"{brought_back}: the test needs the edit to happen, and only once"
			);
			assert_eq!(Sandbox::read(&folder, "new"), "saved meanwhile\n", "{brought_back}: {undone:?}");
			assert_eq!(undone, Err(GitError::UntrackedInTheWay(PathBuf::from("new"))), "{brought_back}");
		}
	}

	#[test]
	fn discard_test_file_that_stands_where_a_submodule_was_is_not_thrown_away_with_everything_else() {
		// git leaves submodules out when it looks for changes to save, so no saved tree holds such a file where
		// nothing else is changed, and a discard of everything names no file by itself
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_submodule_added(true);
			fs::remove_dir_all(folder.join("inner")).expect("removed");
			fs::write(folder.join("inner"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Sandbox::discard(&["."], upto)),
				Err(GitError::CanNotBeSaved(PathBuf::from("inner"))),
				"{upto:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
	}

	#[test]
	fn discard_test_repository_of_its_own_that_stands_where_a_file_was_is_not_cleared_away_with_everything_else() {
		// git makes room for a file that it writes, and a discard of everything names no file by itself
		for staged in [false, true] {
			for upto in [Upto::Index, Upto::Commit] {
				let sandbox = Sandbox::new();
				sandbox.with_my_config("[protocol \"file\"]\n\tallow = always\n");
				sandbox.committed("inner", &[("file", b"1\n")]);
				let files: [(&str, &[u8]); 2] = [("file", b"1\n"), ("place", b"1\n")];
				let folder = sandbox.committed("outer", &files);
				// the file makes way for a submodule, which is staged, or for a clone that git was told nothing of
				if staged {
					sandbox.git(&folder, &["rm", "--quiet", "place"]);
					sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "place"]);
				} else {
					fs::remove_file(folder.join("place")).expect("removed");
					sandbox.git(&folder, &["clone", "--quiet", "../inner", "place"]);
				}
				fs::write(folder.join("place/file"), b"nowhere else\n").expect("written");
				fs::write(folder.join("file"), b"changed\n").expect("written");
				let start = sandbox.snapshot(&folder);
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
				assert_eq!(Sandbox::read(&folder, "place/file"), "nowhere else\n", "{staged} {upto:?}: {discarded:?}");
				assert!(folder.join("place/.git").exists(), "{staged} {upto:?}");
				// what is staged stays where only the rest goes, and then git has no file to write there
				if (staged, upto) == (true, Upto::Index) {
					assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
					assert_eq!(Sandbox::read(&folder, "file"), "1\n");
					continue;
				}
				assert_eq!(discarded, Err(GitError::CanNotBeSaved(PathBuf::from("place"))), "{staged} {upto:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{staged} {upto:?}");
			}
		}
	}

	#[test]
	fn put_working_copy_back_test_file_that_only_the_discarded_rules_hid_is_not_written() {
		// the rules that go are what made git take another file for unchanged, so the file shows as changed after
		// the discard, which never wrote it, and nothing happens before the undo
		let cases = [
			("file filter=without-output\n", "code\noutput of a run that took all night\n"),
			("file text=auto\n", "code\r\noutput\n"),
		];
		let mut lost = Vec::new();
		for (rules, on_disk) in cases {
			for named in [".", ".gitattributes"] {
				for upto in [Upto::Index, Upto::Commit] {
					let sandbox = Sandbox::new();
					sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
					let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"code\noutput\n")];
					let folder = sandbox.committed("hidden by rules", &files);
					fs::write(folder.join(".gitattributes"), rules).expect("written");
					fs::write(folder.join("file"), on_disk).expect("written");
					// git compares the bytes of a file that is not older than its own list of files, as one that a
					// run saves in the second in which git writes the list, and here the clock is not left to chance
					let saved = File::options().write(true).open(folder.join("file"));
					saved
						.expect("the file opens")
						.set_modified(SystemTime::now() + Duration::from_secs(3600))
						.expect("a time that can be set");
					assert_eq!(
						sandbox.text(&folder, &["status", "--porcelain"]),
						" M .gitattributes",
						"{rules}: the rules hide the file from git"
					);
					let discarded = sandbox.apply(&folder, Sandbox::discard(&[named], upto));
					assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
					assert_eq!(Sandbox::read(&folder, "file"), on_disk, "the discard wrote it");
					let undone = sandbox.apply(&folder, Action::Undo(None));
					let left = Sandbox::read(&folder, "file");
					if left != on_disk {
						lost.push((rules, named, upto, left, undone));
					}
				}
			}
		}
		assert_eq!(lost, [], "rules, named, how far, what is left, the undo");
	}

	#[test]
	fn put_working_copy_back_test_file_that_git_took_away_before_its_filter_failed_can_be_tried_again() {
		// git removes a file before it runs the filter that makes the new one, and the filter fails for a moment,
		// as one that fetches does without a network
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let offline = sandbox.root().join("offline");
			sandbox.with_my_config(&format!(
				"[filter \"fetching\"]\n\tclean = cat\n\tsmudge = test ! -e '{}' && cat\n\trequired = true\n",
				offline.display()
			));
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"file filter=fetching\n"), ("file", b"committed\n")];
			let folder = sandbox.committed("fetching", &files);
			fs::write(folder.join("file"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], upto));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			assert_eq!(Sandbox::read(&folder, "file"), "committed\n");
			fs::write(&offline, b"").expect("written");
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			assert!(!folder.join("file").exists(), "git took the file away");
			// the filter works again, and nobody touched anything in between
			fs::remove_file(&offline).expect("removed");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Discard changes in file"))),
				"{upto:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
	}

	#[test]
	fn looks_at_test_hidden_file_that_shares_its_bytes_with_a_discarded_one_is_not_in_its_way() {
		// git puts a new file in the place of the old one, so the hidden file keeps what it holds
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("shared bytes");
		fs::remove_file(folder.join("clean")).expect("removed");
		fs::hard_link(folder.join("unstaged"), folder.join("clean")).expect("a second name");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "clean"]);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["unstaged"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "unstaged"), "one\ntwo\nthree\n");
		assert_eq!(Sandbox::read(&folder, "clean"), "ONE\ntwo\nTHREE\n");
	}

	#[test]
	fn put_working_copy_back_test_undo_that_stopped_after_a_file_renamed_in_its_letters_can_be_tried_again() {
		let sandbox = Sandbox::with_program(Sandbox::STOPPED_BEFORE_THE_INDEX);
		let folder = sandbox.committed("letters again", &[("File", b"1\n")]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		sandbox.stopped_before_the_index(&folder, ".");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn put_working_copy_back_test_undo_that_stopped_after_a_file_and_a_folder_swapped_places_can_be_tried_again() {
		for [committed, staged] in [["thing/x", "thing"], ["thing", "thing/x"]] {
			let sandbox = Sandbox::with_program(Sandbox::STOPPED_BEFORE_THE_INDEX);
			let folder = sandbox.repository("swapped again");
			let write = |name: &str, content: &str| {
				let file = folder.join(name);
				fs::create_dir_all(file.parent().expect("a folder")).expect("a folder");
				fs::write(file, content).expect("written");
			};
			write(committed, "committed\n");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
			match committed {
				"thing" => fs::remove_file(folder.join("thing")).expect("removed"),
				_ => fs::remove_dir_all(folder.join("thing")).expect("removed"),
			}
			write(staged, "staged\n");
			sandbox.git(&folder, &["add", "--all"]);
			let start = sandbox.snapshot(&folder);
			sandbox.stopped_before_the_index(&folder, ".");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{committed} {undone:?}");
		}
	}

	#[test]
	fn put_working_copy_back_test_rules_that_came_back_before_the_undo_stopped_can_be_tried_again() {
		let mut wrong = Vec::new();
		for (rules, committed, on_disk) in [
			("page text eol=crlf\n", &b"one\r\n"[..], &b"ONE\r\n"[..]),
			("page text eol=crlf\n", b"one\n", b"ONE\r\n"),
			("page working-tree-encoding=UTF-16LE\n", b"one\n", b"A\0\n\0"),
			("page filter=without-output\n", b"code\noutput 1\n", b"CODE\noutput 2\n"),
		] {
			let sandbox = Sandbox::new();
			sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
			let folder = sandbox.repository("rules again");
			fs::create_dir(folder.join("folder")).expect("a folder");
			fs::write(folder.join("folder/page"), committed).expect("written");
			sandbox.commit(&folder, ".gitattributes", "\n");
			fs::write(folder.join(".gitattributes"), rules).expect("written");
			fs::write(folder.join("folder/page"), on_disk).expect("written");
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			// git compares the bytes of a file that is not older than its own list of files, as one that it wrote
			// in the same second as the list, and here the clock is not left to chance
			let left = File::options().write(true).open(folder.join("folder/page"));
			left
				.expect("the file opens")
				.set_modified(SystemTime::now() + Duration::from_secs(3600))
				.expect("a time that can be set");
			let mode = |mode| {
				fs::set_permissions(folder.join("folder"), fs::Permissions::from_mode(mode)).expect("a mode that can be set")
			};
			mode(0o555);
			let refused = sandbox.apply(&folder, Action::Undo(None));
			mode(0o755);
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if sandbox.snapshot(&folder) != start {
				wrong.push((rules, Sandbox::read(&folder, "folder/page"), undone));
			}
		}
		assert_eq!(wrong, [], "rules, what is left, the undo tried again");
	}

	#[test]
	fn put_working_copy_back_test_staged_new_file_that_was_gone_from_disk_is_gone_again() {
		let mut wrong = Vec::new();
		for alone in [true, false] {
			for upto in [Upto::Index, Upto::Commit] {
				let sandbox = Sandbox::new();
				let folder = sandbox.committed("gone", &[("file", b"1\n")]);
				fs::write(folder.join("new"), b"staged\n").expect("written");
				sandbox.git(&folder, &["add", "new"]);
				fs::remove_file(folder.join("new")).expect("removed");
				if !alone {
					fs::write(folder.join("file"), b"2\n").expect("written");
				}
				let start = sandbox.snapshot(&folder);
				let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
				let undone = sandbox.apply(&folder, Action::Undo(None));
				if sandbox.snapshot(&folder) != start {
					wrong.push((alone, upto, discarded, undone));
				}
			}
		}
		assert_eq!(wrong, [], "alone, how far, the discard, the undo");
	}

	#[test]
	fn put_working_copy_back_test_file_that_the_rules_hide_again_after_the_undo_stopped_does_not_stop_the_next_try() {
		// the rules that go hide what another file holds, which the discard never writes, and the undo brings the
		// rules back before it stops at a folder, so git takes that file for unchanged again
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox.repository("hidden again");
		fs::create_dir(folder.join("folder")).expect("a folder");
		fs::write(folder.join("folder/inside"), b"1\n").expect("written");
		fs::write(folder.join("file"), b"code\noutput\n").expect("written");
		sandbox.commit(&folder, ".gitattributes", "\n");
		fs::write(folder.join(".gitattributes"), b"file filter=without-output\n").expect("written");
		fs::write(folder.join("file"), b"code\noutput of a run that took all night\n").expect("written");
		fs::write(folder.join("folder/inside"), b"changed\n").expect("written");
		// git compares the bytes of a file that is not older than its own list of files, and here the clock is not
		// left to chance
		let saved = File::options().write(true).open(folder.join("file"));
		saved
			.expect("the file opens")
			.set_modified(SystemTime::now() + Duration::from_secs(3600))
			.expect("a time that can be set");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(
			sandbox.text(&folder, &["status", "--porcelain"]),
			" M file",
			"the rules are gone and hide the file no longer"
		);
		let mode = |mode| {
			fs::set_permissions(folder.join("folder"), fs::Permissions::from_mode(mode)).expect("a mode that can be set")
		};
		mode(0o555);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		mode(0o755);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(
			sandbox.text(&folder, &["status", "--porcelain"]),
			" M .gitattributes",
			"the rules are back and hide the file again"
		);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_file_that_only_looks_changed_is_not_written_once_the_rules_that_hide_it_are_gone() {
		// the file got other output since git last wrote down its size, which a filter hides, and nothing has had
		// git look at the file again before the discard
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"code\noutput\n")];
			let folder = sandbox.committed("looks changed", &files);
			fs::write(folder.join(".gitattributes"), b"file filter=without-output\n").expect("written");
			let on_disk = "code\noutput of a run that took all night\n";
			fs::write(folder.join("file"), on_disk).expect("written");
			// git compares the bytes of a file that is not older than its own list of files, as one that a run
			// saves in the second in which git writes the list, and here the clock is not left to chance
			let saved = File::options().write(true).open(folder.join("file"));
			saved
				.expect("the file opens")
				.set_modified(SystemTime::now() + Duration::from_secs(3600))
				.expect("a time that can be set");
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			assert_eq!(Sandbox::read(&folder, "file"), on_disk, "{upto:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in ."))));
			assert_eq!(Sandbox::read(&folder, "file"), on_disk, "{upto:?}");
		}
	}

	#[test]
	fn put_working_copy_back_test_file_that_only_the_rules_hid_which_a_stash_takes_away_is_not_written() {
		// the stash that comes back writes the rules alone, and its undo must not write what they had hidden
		let sandbox = Sandbox::new();
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"file filter=without-output\n"), ("file", b"code\noutput\n")];
		let folder = sandbox.committed("hidden from a stash", &files);
		fs::write(folder.join(".gitattributes"), b"\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let on_disk = "code\noutput of a run that took all night\n";
		fs::write(folder.join("file"), on_disk).expect("written");
		// git compares the bytes of a file that is not older than its own list of files, and here the clock is not
		// left to chance
		let saved = File::options().write(true).open(folder.join("file"));
		saved
			.expect("the file opens")
			.set_modified(SystemTime::now() + Duration::from_secs(3600))
			.expect("a time that can be set");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(
			sandbox.text(&folder, &["status", "--porcelain"]),
			" M .gitattributes\n M file",
			"the rules are gone and hide the file no longer"
		);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "file"), on_disk, "{undone:?}");
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
	}

	#[test]
	fn put_working_copy_back_test_file_that_may_be_run_since_makes_the_entry_stale() {
		// the file holds the bytes that the discard left, and what it may do is not what the discard left
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("run since");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::set_permissions(folder.join("both"), fs::Permissions::from_mode(0o755)).expect("a mode that can be set");
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Discard changes in both")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_other_file_that_is_gone_since_stays_gone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("gone since");
		let mut start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::remove_file(folder.join("clean")).expect("removed");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in both"))));
		start.files.remove(Path::new("clean"));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn looks_at_test_hidden_file_that_this_disk_lists_in_other_letters_is_not_taken_for_a_second_name() {
		// the index has the file in small letters, and the commit and the folder have it with a capital, so the
		// name that the discard writes is the one that the folder lists
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("listed in other letters", &[("File", b"committed\n")]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		fs::rename(folder.join("file"), folder.join("File")).expect("renamed");
		let listed = fs::read_dir(&folder).expect("a folder").flatten();
		let listed = listed.map(|entry| entry.file_name());
		assert!(listed.into_iter().any(|name| name == "File"), "the test needs the capital on disk");
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "file"]);
		fs::write(folder.join("file"), b"nowhere else\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["File"], Upto::Commit));
		assert_eq!(Sandbox::read(&folder, "file"), "nowhere else\n", "{discarded:?}");
		assert!(matches!(discarded, Err(GitError::CanNotBeSaved(_))), "{discarded:?}");
	}

	#[test]
	fn saved_test_file_that_git_lists_against_what_is_staged_alone_and_that_is_on_disk_stays_in_the_saved_files() {
		// a git that reads a file before it lists it, as git does where nothing tells it otherwise, leaves a file
		// out of the list against the commit that holds what the commit holds, while something else is staged
		let sandbox = Sandbox::with_program(
			"case \"$1\" in diff) exec git -c diff.autoRefreshIndex=true \"$@\";; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("back as committed", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		fs::write(folder.join("file"), b"committed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in file"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn without_test_tree_without_a_file_is_the_tree_that_git_makes_without_it() {
		// a file alone in its folder, files beside others, and names that a list of git could be misread at
		let names = [
			"top",
			"deep/alone/in a folder",
			"deep/beside\tone",
			"deep/beside\ttwo",
			"deep/beside",
			"-dash/new\nline",
			"co:lon/caf\u{e9}",
			"cafe\u{301}/two signs",
			"cafe\u{301}/beside",
			"last",
		];
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("without");
		// as from a commit that was made on another system
		sandbox.set(&folder, "core.precomposeUnicode", "false");
		for name in names {
			let file = folder.join(name);
			fs::create_dir_all(file.parent().expect("a folder")).expect("a folder");
			fs::write(file, name).expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.set(&folder, "core.precomposeUnicode", "true");
		let repository = sandbox.open(&folder);
		for gone in names {
			let whole = sandbox.text(&folder, &["write-tree"]);
			let forget = Invocation::git(Effect::Writes, &folder, &["rm", "--quiet", "--cached"]);
			assert!(sandbox.run(forget.paths([gone])).succeeded(), "{gone:?}");
			let expected = sandbox.text(&folder, &["write-tree"]);
			let made = smol::block_on(repository.without(&whole, Path::new(gone)));
			assert_eq!(made, Ok(expected), "{gone:?}");
			// and a name that no file has takes nothing away, also where a file has a longer one
			for none in ["", "las"] {
				let made = smol::block_on(repository.without(&whole, Path::new(none)));
				assert_eq!(made, Ok(whole.clone()), "{gone:?} {none:?}");
			}
		}
	}

	#[test]
	fn put_working_copy_back_test_undo_that_could_not_write_the_rules_writes_no_file_under_the_ones_that_are_there() {
		let mut wrong = Vec::new();
		// the rules that are committed and the ones that are discarded, and the file under each of them
		let cases: [(&str, &[u8], &str, &[u8]); 4] = [
			("\n", b"one\n", "page text eol=crlf\n", b"ONE\r\n"),
			("\n", b"one\n", "page working-tree-encoding=UTF-16LE\n", b"A\0\n\0"),
			("page text eol=crlf\n", b"one\r\n", "\n", b"ONE\n"),
			("page working-tree-encoding=UTF-16LE\n", b"a\0\n\0", "\n", b"A\n"),
		];
		for (committed, as_committed, rules, on_disk) in cases {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("rules that stay away");
			fs::create_dir(folder.join("folder")).expect("a folder");
			fs::write(folder.join("folder/page"), as_committed).expect("written");
			sandbox.commit(&folder, ".gitattributes", committed);
			fs::write(folder.join(".gitattributes"), rules).expect("written");
			fs::write(folder.join("folder/page"), on_disk).expect("written");
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			let left = fs::read(folder.join("folder/page")).expect("readable");
			// the top folder can't be written for a moment, so the rules can't come back, while the folder of
			// the file that they shape can be written all along
			let mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).expect("a mode that can be set");
			mode(0o555);
			let refused = sandbox.apply(&folder, Action::Undo(None));
			mode(0o755);
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			let between = fs::read(folder.join("folder/page")).expect("readable");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let back = fs::read(folder.join("folder/page")).expect("readable");
			if between != left || back != on_disk || sandbox.snapshot(&folder) != start {
				let [between, back] = [between, back].map(|bytes| bytes.escape_ascii().to_string());
				wrong.push((rules, between, back, undone));
			}
		}
		assert_eq!(wrong, [], "rules, the file after the try that stopped, at the end, the undo");
	}

	#[test]
	fn put_working_copy_back_test_bytes_come_back_under_rules_whose_file_is_named_in_other_letters() {
		// a disk that has one name for `File` and `file` gives git a file committed as `.GitAttributes` when it
		// opens `.gitattributes`, so its rules count like any other
		let mut wrong = Vec::new();
		let cases: [(&str, &[u8], &[u8]); 2] =
			[("+page text eol=crlf\n", b"one\r\n", b"ONE\n"), ("+page working-tree-encoding=UTF-16LE\n", b"a\0\n\0", b"A\n")];
		// capitals, and the long s that this disk takes for the round one
		for named in [".GitAttributes", ".gitattribute\u{17f}"] {
			for upto in [Upto::Index, Upto::Commit] {
				for (committed, as_committed, on_disk) in cases {
					let sandbox = Sandbox::new();
					let files = [(named, committed.as_bytes()), ("+page", as_committed)];
					let folder = sandbox.committed("rules in other letters", &files);
					// the rules are emptied and the file that followed them is written without them
					fs::write(folder.join(named), b"").expect("written");
					fs::write(folder.join("+page"), on_disk).expect("written");
					let start = sandbox.snapshot(&folder);
					let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
					assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
					let undone = sandbox.apply(&folder, Action::Undo(None));
					let back = fs::read(folder.join("+page")).expect("readable");
					if back != on_disk || sandbox.snapshot(&folder) != start {
						let back = back.escape_ascii().to_string();
						wrong.push((named, upto, committed, back, undone));
					}
				}
			}
		}
		assert_eq!(wrong, [], "name, how far, rules, what came back, the undo");
	}

	#[test]
	fn differing_from_test_line_without_the_modes_of_both_sides_is_not_taken_for_a_file_that_differs() {
		// a line that is cut short, one with a single mode, one without the colon's modes at all, and modes
		// that are none
		let lines = [
			"",
			":",
			":100644",
			":100644\\t100644 M",
			"M",
			": 100644 M",
			":100644  M",
			":10064 100644 M",
			":100644 1006444 M",
			":100644 10064x M",
			// and one that ends before the hash of the first side, or has something else in its place
			":100644 100644",
			":100644 100644 nohash",
		];
		for line in lines {
			let sandbox = Sandbox::with_program(&format!(
				"case \"$*\" in diff\\ --raw*) printf '{line}\\0file\\0'; exit 0;; esac\nexec git \"$@\""
			));
			let folder = sandbox.committed("no modes", &[("file", b"committed\n")]);
			fs::write(folder.join("file"), b"mine\n").expect("written");
			let repository = sandbox.open(&folder);
			let differing = smol::block_on(repository.differing_from(&[], &[]));
			let differing = differing.map(|files| files.len());
			assert_eq!(differing, Err(GitError::Unreadable(Unreadable::Diff)), "{line:?}");
			// and a discard that can't tell what it would write leaves the file alone
			let refused = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Commit));
			assert_eq!(refused, Err(GitError::Unreadable(Unreadable::Diff)), "{line:?}");
			assert_eq!(Sandbox::read(&folder, "file"), "mine\n", "{line:?}");
		}
	}

	#[test]
	fn discard_test_file_that_git_took_away_before_its_filter_failed_comes_back_with_the_undo() {
		// the same filter fails while the discard writes, so the discard is refused with the file gone from disk,
		// and what it held is only in what the entry saved
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::new();
			let offline = sandbox.root().join("offline");
			sandbox.with_my_config(&format!(
				"[filter \"fetching\"]\n\tclean = cat\n\tsmudge = test ! -e '{}' && cat\n\trequired = true\n",
				offline.display()
			));
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"file filter=fetching\n"), ("file", b"committed\n")];
			let folder = sandbox.committed("fetching and refused", &files);
			fs::write(folder.join("file"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			fs::write(&offline, b"").expect("written");
			let refused = sandbox.apply(&folder, Sandbox::discard(&["file"], upto));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			assert!(!folder.join("file").exists(), "git took the file away");
			// an undo while the filter still fails writes nothing and keeps the entry
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			fs::remove_file(&offline).expect("removed");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?} {undone:?}");
		}
	}

	#[test]
	fn unwritten_since_test_what_somebody_stages_between_the_rounds_is_not_thrown_away() {
		// a part of the file is staged in a terminal right after git wrote the rules, which changes no file on
		// disk, and the next round would take it out of the index with no saved tree that holds it
		let sandbox = Sandbox::after_a_round(
			"git update-index --cacheinfo \"100644,$(printf 'staged meanwhile\\n' | git hash-object -w --stdin),file\"",
		);
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
		let folder = sandbox.committed("staged between rounds", &files);
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.arm();
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(!sandbox.is_armed(), "no rules were written");
		assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "file")), "staged meanwhile\n", "{discarded:?}");
	}

	#[test]
	fn left_beside_test_second_file_that_an_editor_saved_between_the_rounds_is_not_written_over_by_an_undo() {
		let saved = "printf 'saved meanwhile\\n' >";
		let sandbox = Sandbox::after_a_round(&format!("{saved} first; {saved} second"));
		let files: [(&str, &[u8]); 3] = [(".gitattributes", b"\n"), ("first", b"1\n"), ("second", b"1\n")];
		let folder = sandbox.committed("two saved between rounds", &files);
		for file in [".gitattributes", "first", "second"] {
			fs::write(folder.join(file), b"2\n").expect("written");
		}
		sandbox.arm();
		assert_eq!(
			sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)),
			Err(GitError::WrittenMeanwhile(PathBuf::from("first")))
		);
		// the discard stopped at the first file that it saw, and the other one is as much somebody's work
		fs::rename(folder.join("first"), sandbox.root().join("moved")).expect("moved");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "second"), "saved meanwhile\n", "{undone:?}");
		assert_eq!(undone, Err(GitError::UndoStale(String::from("Discard changes in ."))));
	}

	#[test]
	fn left_beside_test_what_somebody_did_beside_the_name_that_stopped_the_discard_stays_through_an_undo() {
		let saved = "printf 'saved meanwhile\\n' >";
		// what is done to the second file, and whether that one was gone from disk before the discard
		let cases = [
			(format!("{saved} second"), true),
			(String::from("ln -s 'saved meanwhile' second"), true),
			(String::from("chmod 755 second"), false),
		];
		for (meanwhile, was_gone) in cases {
			let sandbox = Sandbox::after_a_round(&format!("{saved} first; {meanwhile}"));
			let files: [(&str, &[u8]); 3] = [(".gitattributes", b"\n"), ("first", b"1\n"), ("second", b"1\n")];
			let folder = sandbox.committed("beside the first", &files);
			for file in [".gitattributes", "first", "second"] {
				fs::write(folder.join(file), b"2\n").expect("written");
			}
			if was_gone {
				fs::remove_file(folder.join("second")).expect("removed");
			}
			sandbox.arm();
			assert_eq!(
				sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)),
				Err(GitError::WrittenMeanwhile(PathBuf::from("first"))),
				"{meanwhile}"
			);
			fs::rename(folder.join("first"), sandbox.root().join("moved")).expect("moved");
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let title = String::from("Discard changes in .");
			let now = sandbox.snapshot(&folder);
			let second = Path::new("second");
			assert_eq!(now.files.get(second), left.files.get(second), "{meanwhile}");
			if was_gone {
				// the undo has nothing to write there, and brings back the files that the discard did write
				assert_eq!(undone, Ok(Done::Undone(title)), "{meanwhile}");
				assert_eq!(Sandbox::read(&folder, "first"), "2\n", "{meanwhile}");
			} else {
				assert_eq!(undone, Err(GitError::UndoStale(title)), "{meanwhile}");
				assert_eq!(now, left, "{meanwhile}");
			}
		}
	}

	#[test]
	fn left_beside_test_edit_of_a_file_that_was_as_committed_blocks_no_undo_and_stays() {
		// the discard had nothing to write to the second file, so its undo has no business there either
		let saved = "printf 'saved meanwhile\\n' >";
		let sandbox = Sandbox::after_a_round(&format!("{saved} file; {saved} unchanged"));
		let files: [(&str, &[u8]); 3] = [(".gitattributes", b"\n"), ("file", b"1\n"), ("unchanged", b"1\n")];
		let folder = sandbox.committed("edited beside", &files);
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.arm();
		assert_eq!(
			sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)),
			Err(GitError::WrittenMeanwhile(PathBuf::from("file")))
		);
		fs::rename(folder.join("file"), sandbox.root().join("moved")).expect("moved");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		for (file, content) in [(".gitattributes", "# mine\n"), ("file", "2\n"), ("unchanged", "saved meanwhile\n")] {
			assert_eq!(Sandbox::read(&folder, file), content, "{file}");
		}
	}

	#[test]
	fn left_beside_test_file_alone_in_its_folder_that_left_the_index_between_the_rounds_is_undone() {
		// somebody has git forget the file and leaves it on disk, so its folder is in no tree of what is left
		let sandbox = Sandbox::after_a_round("git rm --quiet --cached d/file");
		let folder = sandbox.repository("forgotten between rounds");
		fs::create_dir(folder.join("d")).expect("a folder");
		sandbox.commit(&folder, "d/file", "1\n");
		sandbox.commit(&folder, ".gitattributes", "\n");
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		fs::write(folder.join("d/file"), b"2\n").expect("written");
		let start = sandbox.snapshot(&folder);
		sandbox.arm();
		assert_eq!(
			sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)),
			Err(GitError::WrittenMeanwhile(PathBuf::from("d/file")))
		);
		assert_eq!(Sandbox::read(&folder, "d/file"), "2\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn left_beside_test_rules_that_were_staged_come_back_staged_once_the_save_is_moved_away() {
		let sandbox = Sandbox::after_a_round("printf 'saved meanwhile\\n' > file");
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
		let folder = sandbox.committed("staged rules that went", &files);
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		sandbox.git(&folder, &["add", ".gitattributes"]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		let start = sandbox.snapshot(&folder);
		sandbox.arm();
		assert_eq!(
			sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)),
			Err(GitError::WrittenMeanwhile(PathBuf::from("file")))
		);
		// the round that ran took the rules out of the index, which is the discard's own doing and nobody else's
		assert_eq!(sandbox.staged(&folder, ".gitattributes"), b"\n");
		fs::rename(folder.join("file"), sandbox.root().join("moved")).expect("moved");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn left_beside_test_what_somebody_staged_between_the_rounds_stays_staged_through_an_undo() {
		for unstaged_again in [false, true] {
			let sandbox = Sandbox::after_a_round(
				"git update-index --cacheinfo \"100644,$(printf 'staged meanwhile\\n' | git hash-object -w --stdin),file\"",
			);
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
			let folder = sandbox.committed("staged and undone", &files);
			fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
			fs::write(folder.join("file"), b"2\n").expect("written");
			let start = sandbox.snapshot(&folder);
			sandbox.arm();
			assert_eq!(
				sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit)),
				Err(GitError::WrittenMeanwhile(PathBuf::from("file"))),
				"{unstaged_again}"
			);
			// the rules went before that, and an undo that put the index back would take out of it what no saved
			// tree holds, so it brings the rules back only once that is unstaged again
			let title = String::from("Discard changes in .");
			if unstaged_again {
				sandbox.git(&folder, &["reset", "--quiet", "--", "file"]);
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)));
				assert_eq!(sandbox.snapshot(&folder), start);
			} else {
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(title)));
				assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "file")), "staged meanwhile\n");
				assert_eq!(Sandbox::read(&folder, ".gitattributes"), "\n");
			}
		}
	}

	#[test]
	fn unwritten_since_test_file_that_may_be_run_since_the_rules_were_written_keeps_that() {
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::after_a_round("chmod 755 file");
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
			let folder = sandbox.committed("mode between rounds", &files);
			fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
			fs::write(folder.join("file"), b"2\n").expect("written");
			sandbox.arm();
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], upto));
			assert!(!sandbox.is_armed(), "{upto:?}: no rules were written");
			let mode = || {
				let metadata = fs::metadata(folder.join("file")).expect("a file");
				metadata.permissions().mode() & 0o777
			};
			assert_eq!(mode(), 0o755, "{upto:?}: {discarded:?}");
		}
	}

	#[test]
	fn discard_test_rules_that_went_before_an_editor_saved_a_file_come_back_with_an_undo() {
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::after_a_round("printf 'saved meanwhile\\n' > file");
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
			let folder = sandbox.committed("rules that went", &files);
			fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
			fs::write(folder.join("file"), b"2\n").expect("written");
			let start = sandbox.snapshot(&folder);
			sandbox.arm();
			assert_eq!(
				sandbox.apply(&folder, Sandbox::discard(&["."], upto)),
				Err(GitError::WrittenMeanwhile(PathBuf::from("file"))),
				"{upto:?}"
			);
			// with the save moved away, nothing is left that an undo could write over
			fs::rename(folder.join("file"), sandbox.root().join("moved")).expect("moved");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}: {undone:?}");
		}
	}

	#[test]
	fn in_the_way_of_test_file_with_a_second_name_elsewhere_and_other_letters_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters and a second name", &[("File", b"1\n")]);
		sandbox.git(&folder, &["mv", "File", "file"]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// a backup made of hard links gives the file a second name outside of the repository, and the one name
		// that it has in here is one that git tracks
		fs::hard_link(folder.join("File"), sandbox.root().join("backup")).expect("a second name");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn discard_test_undo_brings_back_an_edit_that_an_older_git_lists_and_does_not_save() {
		// an older git, as the one that apple ships, lists a file as changed and lets it be discarded where only
		// its line ends or what a filter takes out differ
		let filter = "[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n";
		let cases: [(&[u8], &[u8]); 2] = [
			(b"file text=auto\n", b"code\r\noutput\r\n"),
			(b"file filter=without-output\n", b"code\noutput of a later run\n"),
		];
		let mut lost = Vec::new();
		for git in ["git", "/usr/bin/git"] {
			for (attributes, mine) in cases {
				for upto in [Upto::Index, Upto::Commit] {
					let sandbox = Sandbox::with_git(PathBuf::from(git));
					fs::write(sandbox.root().join("home/.gitconfig"), filter).expect("written");
					let files = [(".gitattributes", attributes), ("file", b"code\noutput\n")];
					let folder = sandbox.committed("listed", &files);
					fs::write(folder.join("file"), mine).expect("written");
					let discard = Action::Discard(vec![PathBuf::from("file")], upto);
					let discarded = sandbox.apply(&folder, discard);
					let undone = sandbox.apply(&folder, Action::Undo(None));
					let left = fs::read(folder.join("file")).expect("readable");
					if left != mine {
						let left = String::from_utf8_lossy(&left).into_owned();
						lost.push((git, upto, discarded, undone, left));
					}
				}
			}
		}
		assert_eq!(lost, []);
	}

	impl Sandbox {
		/// a repository with changes in which a new file is staged that is gone from disk again: a plain file, or
		/// a link
		fn with_a_staged_file_that_is_gone(&self, name: &str, is_link: bool) -> PathBuf {
			let folder = self.with_changes(name);
			if is_link {
				symlink("clean", folder.join("new")).expect("a link");
			} else {
				fs::write(folder.join("new"), b"staged and nowhere else\n").expect("written");
			}
			self.git(&folder, &["add", "new"]);
			fs::remove_file(folder.join("new")).expect("removed");
			folder
		}
	}

	#[test]
	fn written_by_test_repository_and_file_that_swapped_places_stop_whatever_reaches_their_names() {
		let everything = [
			Sandbox::discard(&["."], Upto::Commit),
			Sandbox::discard(&["."], Upto::Index),
			Action::SaveStash { message: String::from("everything"), untracked: false, paths: Vec::new() },
		];
		for action in everything {
			let case = format!("{action:?}");
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("swapped", &[("was a file", b"1\n"), ("other", b"1\n")]);
			let was_a_submodule = sandbox.nested(&folder, "was a submodule");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			// a repository of its own with work in it where git has a file, and a file where it has a submodule
			fs::remove_file(folder.join("was a file")).expect("removed");
			let repository = sandbox.nested(&folder, "was a file");
			fs::write(repository.join("work"), b"nowhere else\n").expect("written");
			fs::rename(&was_a_submodule, sandbox.root().join("aside")).expect("moved");
			fs::write(&was_a_submodule, b"nowhere else\n").expect("written");
			fs::write(folder.join("other"), b"changed\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let inside = sandbox.snapshot(&repository);
			assert_eq!(sandbox.apply(&folder, action), Err(GitError::CanNotBeSaved(PathBuf::from("was a file"))), "{case}");
			assert!(repository.join(".git").is_dir(), "{case}: the repository is gone");
			assert_eq!(sandbox.snapshot(&repository), inside, "{case}");
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
		}
	}

	#[test]
	fn put_working_copy_back_test_bytes_come_back_where_the_rules_come_back_after_the_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("rules", &[(".gitattributes", b"file text eol=crlf\n"), ("file", b"one\n")]);
		// a staged change, which the undo has git write by the rules that are staged, and a change of the rules
		// that is not staged, which comes back only after that and leaves the line ends alone
		fs::write(folder.join("file"), b"two\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		fs::write(folder.join(".gitattributes"), b"file -text\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let discard = Sandbox::discard(&[".gitattributes", "file"], Upto::Commit);
		let discarded = sandbox.apply(&folder, discard);
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Discard changes in 2 files")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_file_that_the_undo_never_wrote_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_staged_file_that_is_gone("not written", false);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["unstaged"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// i bring the file back myself, with what is staged, which is no change to git
		fs::write(folder.join("new"), b"staged and nowhere else\n").expect("written");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Discard changes in unstaged")))
		);
		assert_eq!(Sandbox::read(&folder, "new"), "staged and nowhere else\n");
	}

	#[test]
	fn put_working_copy_back_test_file_or_link_that_was_staged_as_new_and_then_deleted_is_gone_again() {
		for is_link in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_staged_file_that_is_gone("gone", is_link);
			let start = sandbox.snapshot(&folder);
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["new"], Upto::Commit));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{is_link}: {discarded:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Discard changes in new"))),
				"{is_link}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{is_link}");
		}
	}

	#[test]
	fn put_working_copy_back_test_file_of_the_commit_that_a_hook_changed_meanwhile_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("changed meanwhile");
		let mut start = sandbox.snapshot(&folder);
		// a hook that writes into another file once, at the moment at which the discard has written its own
		Sandbox::with_hook(
			&folder,
			"post-index-change",
			"grep -q staged both && exit 0\nrm \"$0\"\nprintf 'hook\\n' >> clean",
		);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "clean"), "1\nhook\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in both"))));
		start.files.insert(PathBuf::from("clean"), b"1\nhook\n mode 100644".to_vec());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_changed_file_beside_the_discarded_one_that_a_hook_wrote_meanwhile_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes("beside");
		let mut start = sandbox.snapshot(&folder);
		// a hook that adds a line to another changed file once, when the discard has written its own
		Sandbox::with_hook(
			&folder,
			"post-index-change",
			"grep -q staged both && exit 0\nrm \"$0\"\nprintf 'hook\\n' >> unstaged",
		);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["both"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "unstaged"), "ONE\ntwo\nTHREE\nhook\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in both"))));
		start.files.insert(PathBuf::from("unstaged"), b"ONE\ntwo\nTHREE\nhook\n mode 100644".to_vec());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_working_copy_back_test_file_in_the_place_of_the_folder_of_a_discarded_one_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("folder and file", &[("clean", b"1\n")]);
		fs::create_dir(folder.join("a")).expect("a folder");
		fs::write(folder.join("a/b"), b"1\n").expect("written");
		sandbox.commit(&folder, "a/b", "1\n");
		fs::remove_dir_all(folder.join("a")).expect("removed");
		fs::write(folder.join("a"), b"in its place\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["a/b"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert!(folder.join("a/b").exists());
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in a/b"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_file_that_is_saved_or_staged_while_its_copies_are_kept_is_not_thrown_away() {
		// an editor saves a file, or somebody stages another version of it, while the app checks the copies that
		// it has just made for the undo, which is after the copy of that very file was made
		let saved = "printf 'saved meanwhile\\n' > file";
		let staged =
			"git update-index --cacheinfo \"100644,$(printf 'staged meanwhile\\n' | git hash-object -w --stdin),file\"";
		for (meanwhile, upto) in [(saved, Upto::Index), (saved, Upto::Commit), (staged, Upto::Commit)] {
			for name in ["file", "."] {
				let sandbox = Sandbox::with_program(&format!(
					"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../done ] || {{ {meanwhile}; }}; : > ../done;; esac\nexec git \"$@\""
				));
				let folder = sandbox.committed("written while copied", &[("file", b"1\n")]);
				fs::write(folder.join("file"), b"staged\n").expect("written");
				sandbox.git(&folder, &["add", "file"]);
				fs::write(folder.join("file"), b"2\n").expect("written");
				let discarded = sandbox.apply(&folder, Sandbox::discard(&[name], upto));
				let said = format!("{meanwhile} {upto:?} {name}: {discarded:?}");
				assert!(sandbox.root().join("done").exists(), "{said}");
				let (on_disk, in_the_index) = match meanwhile == saved {
					true => ("saved meanwhile\n", "staged\n"),
					false => ("2\n", "staged meanwhile\n"),
				};
				assert_eq!(Sandbox::read(&folder, "file"), on_disk, "{said}");
				assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "file")), in_the_index, "{said}");
				assert_eq!(discarded, Err(GitError::ChangedSince), "{said}");
				// a discard that threw nothing away leaves nothing to undo and nothing that is kept for it
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{said}");
				assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/gooey"]), "", "{said}");
			}
		}
	}

	impl Sandbox {
		/// a sandbox whose git has an editor save `file` right after git named its bytes, at the time that is
		/// given, counted from zero and from when the count is started
		fn saving_after_a_look(look: u32) -> Self {
			Self::with_program(&format!(
				"case \"$*\" in *.copies/*) ;; 'hash-object --no-filters'*file) if [ -e ../looks ]; then git \"$@\"; status=$?; read -r looks < ../looks; echo $((looks + 1)) > ../looks; [ \"$looks\" = {look} ] && printf 'saved meanwhile\\n' > file; exit $status; fi;; esac\nexec git \"$@\""
			))
		}

		fn count_looks(&self) {
			fs::write(self.root().join("looks"), b"0\n").expect("written");
		}

		/// how often the bytes were named since the count was started, which ends here
		fn looks(&self) -> u32 {
			let looks = Self::read(self.root(), "looks");
			fs::remove_file(self.root().join("looks")).expect("removed");
			looks.trim().parse().expect("a number")
		}
	}

	#[test]
	fn restore_files_test_file_that_is_saved_after_the_last_look_of_an_undo_is_not_written_over() {
		// an editor saves the file right after an undo named its bytes: for the second time, which is its last
		// look before the copies are compared, and for the third, which is the look right before git writes
		for look in [1, 2] {
			let sandbox = Sandbox::saving_after_a_look(look);
			let folder = sandbox.committed("saved after the last look", &[("file", b"1\n")]);
			fs::write(folder.join("file"), b"2\n").expect("written");
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
			assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
			sandbox.count_looks();
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(sandbox.looks() > look, "{look}: the test needs the save");
			assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{look}: {undone:?}");
			assert_eq!(undone, Err(GitError::WrittenMeanwhile(PathBuf::from("file"))), "{look}");
			// the entry is still the one place that holds what the file held, and gives it back once the save is
			// out of the way
			fs::write(folder.join("file"), b"1\n").expect("written");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Discard changes in file"))),
				"{look}"
			);
			assert_eq!(Sandbox::read(&folder, "file"), "2\n", "{look}");
		}
	}

	#[test]
	fn unwritten_since_test_file_that_is_saved_right_after_its_bytes_were_named_is_not_thrown_away() {
		// an editor saves the file right after the look before the round named its bytes, which is the second
		// time that a discard has them named
		let sandbox = Sandbox::saving_after_a_look(1);
		let folder = sandbox.committed("saved after its bytes", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.count_looks();
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
		assert!(sandbox.looks() > 1, "the test needs the save");
		assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{discarded:?}");
		assert_eq!(discarded, Err(GitError::ChangedSince));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn give_back_test_file_that_appears_while_the_others_are_judged_is_not_written_over() {
		// a program makes its file anew once it is gone, while the undo asks git about another file that it gives
		// back, which is after the undo saw that nothing stood there
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'rev-parse --verify --quiet'*:z) [ -e ../armed ] && [ ! -e a ] && rm ../armed && printf 'saved meanwhile\\n' > a;; esac\nexec git \"$@\"",
		);
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"z text=auto\n"), ("z", b"1\n")];
		let folder = sandbox.committed("appears meanwhile", &files);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		fs::write(folder.join("a"), b"committed there\n").expect("written");
		sandbox.commit(&folder, "z", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// git ignores the one, and sees no change in the line ends of the other
		Sandbox::ignoring(&folder, "a\n");
		fs::write(folder.join("a"), b"nowhere else\n").expect("written");
		fs::write(folder.join("z"), b"1\r\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let switched = sandbox.apply(&folder, Action::Switch(OsString::from("other")));
		assert!(matches!(switched, Ok(Done::WroteOver { .. })), "{switched:?}");
		let armed = sandbox.root().join("armed");
		fs::write(&armed, b"").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(!armed.exists(), "the test needs the file to appear");
		assert_eq!(Sandbox::read(&folder, "a"), "saved meanwhile\n", "{undone:?}");
		assert_eq!(undone, Err(GitError::WrittenMeanwhile(PathBuf::from("a"))));
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Check out other"))));
		// and once that file is out of the way, the same undo gives everything back
		fs::remove_file(folder.join("a")).expect("removed");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Check out other"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn restore_copies_test_file_that_is_saved_while_another_one_gets_its_bytes_stays() {
		// an editor saves one file while the undo asks git about the one before it, which is after the undo named
		// the bytes of both
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'rev-parse --verify --quiet'*:a) [ -e ../armed ] && rm ../armed && printf 'saved meanwhile\\n' > z;; esac\nexec git \"$@\"",
		);
		sandbox.with_my_config(Sandbox::WITHOUT_OUTPUT);
		let folder = sandbox.committed(
			"saved between two files",
			&[
				(".gitattributes", b"a filter=without-output\nz filter=without-output\n"),
				("a", b"code\noutput\n"),
				("z", b"code\noutput\n"),
			],
		);
		// something staged, and on top of it output that git doesn't see
		let on_disk = "CODE\noutput of a long run\n";
		for name in ["a", "z"] {
			fs::write(folder.join(name), b"CODE\noutput 1\n").expect("written");
			sandbox.git(&folder, &["add", name]);
			fs::write(folder.join(name), on_disk).expect("written");
		}
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["a", "z"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		let armed = sandbox.root().join("armed");
		fs::write(&armed, b"").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(!armed.exists(), "the test needs the save to happen");
		assert_eq!(Sandbox::read(&folder, "z"), "saved meanwhile\n", "{undone:?}");
		// the save is somebody's work and nothing to stop for, so everything else is back
		assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in 2 files"))));
		assert_eq!(Sandbox::read(&folder, "a"), on_disk);
		for name in ["a", "z"] {
			assert_eq!(sandbox.staged(&folder, name), b"CODE\noutput\n", "{name}");
		}
	}

	#[test]
	fn left_beside_test_rules_that_somebody_saved_or_staged_after_their_round_are_not_written_over_by_an_undo() {
		// somebody writes the rules and another file right after git wrote the rules in their own round, or stages
		// other rules there
		let saved = "printf 'saved meanwhile\\n' > .gitattributes";
		let staged = "git update-index --cacheinfo \"100644,$(printf 'staged meanwhile\\n' | git hash-object -w --stdin),.gitattributes\"";
		for upto in [Upto::Index, Upto::Commit] {
			for meanwhile in [saved, staged] {
				let sandbox = Sandbox::after_a_round(&format!("{meanwhile}; printf 'saved meanwhile\\n' > file"));
				let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
				let folder = sandbox.committed("rules saved between rounds", &files);
				fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
				fs::write(folder.join("file"), b"2\n").expect("written");
				sandbox.arm();
				let said = format!("{upto:?} {meanwhile}");
				assert_eq!(
					sandbox.apply(&folder, Sandbox::discard(&["."], upto)),
					Err(GitError::WrittenMeanwhile(PathBuf::from("file"))),
					"{said}"
				);
				assert!(!sandbox.is_armed(), "{said}: no rules were written");
				// with the file that is named out of the way, the rules are still somebody's work
				fs::rename(folder.join("file"), sandbox.root().join("aside")).expect("moved");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				let (on_disk, in_the_index) = match meanwhile == saved {
					true => ("saved meanwhile\n", "\n"),
					false => ("\n", "staged meanwhile\n"),
				};
				assert_eq!(Sandbox::read(&folder, ".gitattributes"), on_disk, "{said}: {undone:?}");
				assert_eq!(
					String::from_utf8_lossy(&sandbox.staged(&folder, ".gitattributes")),
					in_the_index,
					"{said}: {undone:?}"
				);
				assert_eq!(undone, Err(GitError::UndoStale(String::from("Discard changes in ."))), "{said}");
			}
		}
	}

	#[test]
	fn put_working_copy_back_test_file_beside_the_discarded_one_keeps_the_line_ends_that_a_hook_gave_it() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 3] = [(".gitattributes", b"b text eol=lf\n"), ("a", b"1\n"), ("b", b"1\n")];
		let folder = sandbox.committed("line ends beside", &files);
		fs::write(folder.join("a"), b"2\n").expect("written");
		// a staged change, with line ends on disk that git doesn't see
		fs::write(folder.join("b"), b"1\n2\n").expect("written");
		sandbox.git(&folder, &["add", "b"]);
		fs::write(folder.join("b"), b"1\r\n2\r\n").expect("written");
		// a hook that writes the other file as git keeps it, once, when the discard has written its own
		Sandbox::with_hook(&folder, "post-index-change", "grep -q 2 a && exit 0\nrm \"$0\"\nprintf '1\\n2\\n' > b");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["a"], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "b"), "1\n2\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in a"))));
		assert_eq!(Sandbox::read(&folder, "a"), "2\n");
		assert_eq!(Sandbox::read(&folder, "b"), "1\n2\n");
	}

	#[test]
	fn restore_copies_test_file_with_a_second_name_is_not_opened_to_others() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("second name", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file"], Upto::Index));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// somebody puts a file of their own under the name, which holds the very bytes that were thrown away and
		// which only they may read
		let private = sandbox.root().join("private");
		fs::write(&private, b"2\n").expect("written");
		fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).expect("private");
		fs::remove_file(folder.join("file")).expect("removed");
		fs::hard_link(&private, folder.join("file")).expect("a second name");
		let mode = || fs::metadata(&private).expect("there").permissions().mode() & 0o777;
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(mode(), 0o600, "{undone:?}");
		assert_eq!(undone, Err(GitError::HardLinked));
		// and the entry is there for when the second name is gone
		fs::remove_file(&private).expect("removed");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in file"))));
		assert_eq!(Sandbox::read(&folder, "file"), "2\n");
	}

	#[test]
	fn discard_test_both_rounds_restore_the_same_commit_where_somebody_moves_the_branch_between_them() {
		// a terminal moves the branch to another commit right after git wrote the rules in their own round
		let sandbox = Sandbox::after_a_round("git reset --quiet --soft later");
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"first\n")];
		let folder = sandbox.committed("moved between rounds", &files);
		fs::write(folder.join(".gitattributes"), b"# later\n").expect("written");
		sandbox.commit(&folder, "file", "later\n");
		sandbox.git(&folder, &["branch", "later"]);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		sandbox.arm();
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(!sandbox.is_armed(), "no rules were written");
		assert_eq!([".gitattributes", "file"].map(|name| Sandbox::read(&folder, name)), ["\n", "first\n"], "{discarded:?}");
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		let back = sandbox.snapshot(&folder);
		assert_eq!((back.files, back.index), (start.files, start.index));
	}

	#[test]
	fn unblocked_since_test_file_that_is_saved_or_staged_while_another_one_is_looked_at_is_not_thrown_away() {
		// before git writes, the bytes of a large file that the index lost track of are named once more by
		// themselves, which takes its time, and an editor or a terminal writes another file meanwhile
		let saved = "printf 'saved meanwhile\\n' > file";
		let staged =
			"git update-index --cacheinfo \"100644,$(printf 'staged meanwhile\\n' | git hash-object -w --stdin),file\"";
		for meanwhile in [saved, staged] {
			let sandbox = Sandbox::with_program(&format!(
				"case \"$*\" in *.copies/*) ;; 'hash-object --no-filters'*' big') [ -e ../armed ] && rm ../armed && {{ {meanwhile}; }};; esac\nexec git \"$@\""
			));
			let files: [(&str, &[u8]); 2] = [("big", b"1\n"), ("file", b"1\n")];
			let folder = sandbox.committed("large file beside", &files);
			sandbox.git(&folder, &["rm", "--quiet", "--cached", "big"]);
			fs::write(folder.join("big"), b"2\n").expect("written");
			fs::write(folder.join("file"), b"2\n").expect("written");
			sandbox.arm();
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
			assert!(!sandbox.is_armed(), "the test needs the look");
			if meanwhile == saved {
				assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{discarded:?}");
			} else {
				assert_eq!(sandbox.staged(&folder, "file"), b"staged meanwhile\n", "{discarded:?}");
			}
		}
	}

	#[test]
	fn restore_files_test_file_that_appears_while_the_others_are_looked_at_once_more_is_not_written_over() {
		// a program makes a file anew where a discard took one away, while the undo names the bytes of a large
		// file for the last time before git writes, which is the third time that it does
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *.copies/*) ;; 'hash-object --no-filters'*file) if [ -e ../looks ]; then read -r looks < ../looks; echo $((looks + 1)) > ../looks; [ \"$looks\" = 2 ] && printf 'made meanwhile\\n' > new; fi;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("appears during the look", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		fs::write(folder.join("new"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert!(!folder.join("new").exists());
		sandbox.count_looks();
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(sandbox.looks() > 2, "the test needs the file to appear");
		assert_eq!(Sandbox::read(&folder, "new"), "made meanwhile\n", "{undone:?}");
	}

	#[test]
	fn left_beside_test_rules_that_the_commit_has_as_a_link_still_come_back_with_an_undo() {
		// somebody saves another file right after git wrote the link in the round of the rules, and moves it away,
		// so nothing that anybody made is where the undo writes
		for upto in [Upto::Index, Upto::Commit] {
			let sandbox = Sandbox::after_a_round("printf 'saved meanwhile\\n' > file");
			let folder = sandbox.committed("rules by a link", &[("file", b"1\n"), ("to", b"\n")]);
			let rules = folder.join(".gitattributes");
			symlink("to", &rules).expect("a link");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a link"]);
			fs::remove_file(&rules).expect("removed");
			fs::write(&rules, b"# mine\n").expect("written");
			fs::write(folder.join("file"), b"2\n").expect("written");
			let start = sandbox.snapshot(&folder);
			sandbox.arm();
			assert_eq!(
				sandbox.apply(&folder, Sandbox::discard(&["."], upto)),
				Err(GitError::WrittenMeanwhile(PathBuf::from("file"))),
				"{upto:?}"
			);
			fs::rename(folder.join("file"), sandbox.root().join("aside")).expect("moved");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Discard changes in ."))),
				"{upto:?}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{upto:?}");
		}
	}

	#[test]
	fn unwritten_since_test_file_that_is_saved_or_staged_while_a_link_is_asked_about_is_not_thrown_away() {
		// git is asked where a changed link leads after the bytes of the files were named, which takes its time
		// with many links, and an editor or a terminal writes one of those files meanwhile
		let saved = "printf 'saved meanwhile\\n' > file";
		let staged =
			"git update-index --cacheinfo \"100644,$(printf 'staged meanwhile\\n' | git hash-object -w --stdin),file\"";
		for meanwhile in [saved, staged] {
			let sandbox = Sandbox::with_program(&format!(
				"case \"$*\" in 'cat-file --filters'*:link) [ -e ../armed ] && rm ../armed && {{ {meanwhile}; }};; esac\nexec git \"$@\""
			));
			let folder = sandbox.committed("link beside", &[("file", b"1\n")]);
			let link = folder.join("link");
			symlink("file", &link).expect("a link");
			sandbox.git(&folder, &["add", "link"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a link"]);
			fs::write(folder.join("file"), b"2\n").expect("written");
			fs::remove_file(&link).expect("removed");
			symlink("elsewhere", &link).expect("a link");
			sandbox.arm();
			let discarded = sandbox.apply(&folder, Sandbox::discard(&["file", "link"], Upto::Commit));
			assert!(!sandbox.is_armed(), "the test needs the look");
			let (on_disk, in_the_index) = match meanwhile == saved {
				true => ("saved meanwhile\n", "1\n"),
				false => ("2\n", "staged meanwhile\n"),
			};
			assert_eq!(Sandbox::read(&folder, "file"), on_disk, "{meanwhile}: {discarded:?}");
			assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "file")), in_the_index, "{meanwhile}: {discarded:?}");
			assert_eq!(discarded, Err(GitError::ChangedSince), "{meanwhile}");
			assert_eq!(Sandbox::what_stands(&folder, "link"), "elsewhere");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{meanwhile}");
		}
	}

	#[test]
	fn unwritten_since_test_file_that_appears_under_a_name_of_the_round_while_another_one_is_named_is_not_written_over() {
		// a program makes a file anew that was gone from disk, while the round names the bytes of the other file,
		// which is the second time that a discard has them named, and git would write the file that is gone
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *.copies/*) ;; 'hash-object --no-filters'*file) if [ -e ../looks ]; then read -r looks < ../looks; echo $((looks + 1)) > ../looks; [ \"$looks\" = 1 ] && printf 'made meanwhile\\n' > gone; fi;; esac\nexec git \"$@\"",
		);
		let files: [(&str, &[u8]); 2] = [("file", b"1\n"), ("gone", b"1\n")];
		let folder = sandbox.committed("appears under a name", &files);
		fs::write(folder.join("file"), b"2\n").expect("written");
		fs::remove_file(folder.join("gone")).expect("removed");
		sandbox.count_looks();
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["file", "gone"], Upto::Index));
		assert!(sandbox.looks() > 1, "the test needs the file to appear");
		assert_eq!(Sandbox::read(&folder, "gone"), "made meanwhile\n", "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "file"), "2\n");
		assert_eq!(discarded, Err(GitError::ChangedSince));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn unwritten_since_test_file_that_somebody_makes_in_a_named_folder_meanwhile_stops_nothing() {
		// a program makes a file of its own in the folder that is discarded, while the round names the bytes of
		// the changed file, and git writes over nothing that is new there
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *.copies/*) ;; 'hash-object --no-filters'*file) if [ -e ../looks ]; then read -r looks < ../looks; echo $((looks + 1)) > ../looks; [ \"$looks\" = 1 ] && printf 'made meanwhile\\n' > other; fi;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("made beside", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.count_looks();
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Index));
		assert!(sandbox.looks() > 1, "the test needs the file to appear");
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(Sandbox::read(&folder, "file"), "1\n");
		assert_eq!(Sandbox::read(&folder, "other"), "made meanwhile\n");
	}

	#[test]
	fn restore_files_test_file_that_is_saved_while_a_second_round_looks_at_what_stands_in_its_way_is_not_written_over() {
		// an undo that stopped has left a file that was staged as new, which git doesn't track until the index is
		// back, so the next try names its bytes to see that it is the one: three times, and the last time in the
		// round after the rules, where an editor saves another file of that round meanwhile
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*' new') if [ -e ../looks ]; then read -r looks < ../looks; echo $((looks + 1)) > ../looks; [ \"$looks\" = 2 ] && printf 'saved meanwhile\\n' > file; fi;; esac\nexec git \"$@\"",
		);
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"\n"), ("file", b"1\n")];
		let folder = sandbox.committed("saved during the second round", &files);
		fs::write(folder.join(".gitattributes"), b"# mine\n").expect("written");
		fs::write(folder.join("file"), b"2\n").expect("written");
		fs::write(folder.join("new"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		let discarded = sandbox.apply(&folder, Sandbox::discard(&["."], Upto::Commit));
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		fs::write(folder.join("new"), b"new\n").expect("written");
		sandbox.count_looks();
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(sandbox.looks() > 2, "the test needs the save");
		assert_eq!(Sandbox::read(&folder, "file"), "saved meanwhile\n", "{undone:?}");
		assert_eq!(undone, Err(GitError::WrittenMeanwhile(PathBuf::from("file"))));
		// the rules are back, and the entry is still the one place that holds what the file held
		assert_eq!(Sandbox::read(&folder, ".gitattributes"), "# mine\n");
		fs::write(folder.join("file"), b"1\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in ."))));
		assert_eq!(Sandbox::read(&folder, "file"), "2\n");
	}

	impl Sandbox {
		/// a repository with two files, one of them with an accent that is written as two signs in its name, as a
		/// clone of a server that is no mac can have
		pub(crate) fn with_accent_in_a_name(&self, name: &str, rules: &[u8]) -> PathBuf {
			let folder = self.repository(name);
			self.git(&folder, &["config", "core.precomposeUnicode", "false"]);
			fs::write(folder.join(".gitattributes"), rules).expect("written");
			for file in ["cafe\u{301}.txt", "page.txt"] {
				fs::write(folder.join(file), b"1\r\n").expect("written");
			}
			self.git(&folder, &["add", "--all"]);
			self.git(&folder, &["commit", "--quiet", "--message=accent"]);
			// git writes this into every new repository on a mac
			self.git(&folder, &["config", "core.precomposeUnicode", "true"]);
			folder
		}
	}

	#[test]
	fn is_written_by_git_test_file_whose_name_has_an_accent_of_two_signs_gets_its_very_bytes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_accent_in_a_name("accent", b"*.txt text eol=crlf\n");
		// git writes other line ends than i did
		let names = ["cafe\u{301}.txt", "page.txt"];
		for name in names {
			fs::write(folder.join(name), b"1\nmine\n").expect("written");
		}
		// git asks for a file by its name before it reads the settings of the repository, so mine count there
		sandbox.git(&folder, &["config", "--global", "core.precomposeUnicode", "true"]);
		let done = sandbox.apply(&folder, Sandbox::discard(&names, Upto::Commit));
		assert!(matches!(done, Ok(Done::Discarded(_))), "{done:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Discard changes in 2 files"))));
		for name in names {
			let held = fs::read(folder.join(name)).expect("readable");
			assert_eq!(held, b"1\nmine\n", "{name}");
		}
	}

	#[test]
	fn is_as_git_writes_test_undo_that_was_cut_off_goes_on_where_a_name_has_an_accent_of_two_signs() {
		// the app is killed when git has written the files again and before they get their line ends
		let sandbox = Sandbox::with_program(
			"case \"$*\" in restore\\ *) [ -e ../armed ] && rm ../armed && git \"$@\" && : > ../dead && exec sleep 20;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_accent_in_a_name("accent cut off", b"*.txt text=auto\n");
		let names = ["cafe\u{301}.txt", "page.txt"];
		for name in names {
			fs::write(folder.join(name), b"1\r\nmine\r\n").expect("written");
		}
		let start = sandbox.snapshot(&folder);
		let done = sandbox.apply(&folder, Sandbox::discard(&names, Upto::Commit));
		assert!(matches!(done, Ok(Done::Discarded(_))), "{done:?}");
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		sandbox.cut_off(&folder, Action::Undo(None));
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Discard changes in 2 files")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn without_newer_test_edit_right_after_git_wrote_is_not_written_over_by_an_undo() {
		// a new file that is staged has git asked once more whether everything went, and so does a hook that fails
		for (is_new_beside, hook_fails) in [(false, false), (true, false), (false, true)] {
			let label = format!("{is_new_beside} {hook_fails}");
			let sandbox = Sandbox::with_program(
				"case \"$*\" in *'restore --quiet'*) touch ../wrote; exec git \"$@\";; esac\nif [ -e ../wrote ]; then rm ../wrote; sleep 0.02; echo typed since > page; fi\nexec git \"$@\"",
			);
			let folder = sandbox.committed("right after", &[("page", b"1\n")]);
			fs::write(folder.join("page"), "mine\n").expect("written");
			let mut names = vec![PathBuf::from("page")];
			if is_new_beside {
				fs::write(folder.join("new"), "new\n").expect("written");
				sandbox.git(&folder, &["add", "new"]);
				names.push(PathBuf::from("new"));
			}
			if hook_fails {
				Sandbox::with_hook(&folder, "post-checkout", "exit 1");
			}
			let discarded = sandbox.apply(&folder, Action::Discard(names, Upto::Commit));
			assert_eq!(discarded.is_err(), hook_fails, "{discarded:?}");
			let typed = || fs::read_to_string(folder.join("page")).expect("readable");
			assert_eq!(typed(), "typed since\n", "nothing was typed meanwhile");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::UndoStale(_))), "{label}: {undone:?}");
			assert_eq!(typed(), "typed since\n", "{label}");
		}
	}

	#[test]
	fn saved_test_empty_folder_in_the_place_of_a_deleted_file_leaves_the_discard_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("an empty folder", &[("name", b"1\n"), ("file", b"1\n")]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		let start = sandbox.snapshot(&folder);
		let discard = Action::Discard(vec![PathBuf::from("name")], Upto::Index);
		let discarded = sandbox.apply(&folder, discard);
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read(folder.join("name")).expect("a file"), b"1\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}
}
